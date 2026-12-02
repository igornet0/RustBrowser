//! Windows named-pipe transport.
//!
//! Each content session owns one duplex pipe instance in byte mode:
//!
//! ```text
//! browser (server)                      content (client)
//! CreateNamedPipeW(\\.\pipe\rb-...)  <--  CreateFileW(...)
//! ConnectNamedPipe (blocking)            SetNamedPipeHandleState(BYTE)
//! ReadFile / WriteFile (overlapped)      ReadFile / WriteFile (overlapped)
//! DisconnectNamedPipe on shutdown        process exit closes the handle
//! ```
//!
//! The pipe name is derived from the `PathBuf` the rest of the browser already
//! passes around (`ContentProcessManager::socket_for`), so no new CLI argument
//! or session API is needed. The pipe is local-only (`PIPE_REJECT_REMOTE_CLIENTS`)
//! and uses the default DACL of the creating process.
//!
//! Reads and writes use overlapped I/O with a per-operation timeout. The
//! blocking `IpcReader` API maps a timeout to `io::ErrorKind::TimedOut`, which
//! the session already treats as "no message yet" during polling.
//!
//! Reader and writer are separate `PipeStream` clones that share one pipe
//! handle (and therefore one pipe instance). Each clone owns its own auto-reset
//! event so a pending read and a pending write can be waited on independently.

use super::IpcError;
use std::cell::Cell;
use std::io::{self, Read, Write};
use std::path::Path;
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_NO_DATA,
    ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED,
    HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, SetNamedPipeHandleState,
    WaitNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

/// Server-side pipe factory. One instance == one content connection.
pub struct PipeListener {
    handle: HANDLE,
}

impl PipeListener {
    pub fn bind(path: &Path) -> Result<Self, IpcError> {
        let name = pipe_name(path);
        // A restarted content session may still be tearing down the previous
        // instance, so a name that is momentarily fully connected is retried
        // instead of failing the whole restart.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            // 1 MiB in each direction keeps small control messages from ever
            // blocking the writer; frames are streamed and consumed continuously.
            let handle = unsafe {
                CreateNamedPipeW(
                    name.as_ptr(),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    1024 * 1024,
                    1024 * 1024,
                    0,
                    ptr::null(),
                )
            };
            if handle != INVALID_HANDLE_VALUE {
                return Ok(Self { handle });
            }
            let err = io::Error::last_os_error();
            let busy = err.raw_os_error().map(|c| c as u32) == Some(ERROR_PIPE_BUSY);
            if !busy || Instant::now() >= deadline {
                return Err(IpcError::Io(err));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Block until the content process opens the other end.
    pub fn accept(mut self) -> Result<PipeStream, IpcError> {
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        let ok = unsafe { ConnectNamedPipe(self.handle, &mut overlapped) };
        if ok == 0 {
            let err = io::Error::last_os_error();
            match err.raw_os_error().map(|c| c as u32) {
                Some(ERROR_PIPE_CONNECTED) => {}
                Some(ERROR_IO_PENDING) => {
                    // The handle is signalled when the pending connect completes.
                    let rc = unsafe { WaitForSingleObject(self.handle, INFINITE) };
                    if rc != WAIT_OBJECT_0 {
                        return Err(IpcError::Io(io::Error::last_os_error()));
                    }
                    let mut transferred = 0u32;
                    if unsafe { GetOverlappedResult(self.handle, &overlapped, &mut transferred, 0) }
                        == 0
                    {
                        return Err(IpcError::Io(io::Error::last_os_error()));
                    }
                }
                _ => return Err(IpcError::Io(err)),
            }
        }
        let handle = self.handle;
        self.handle = INVALID_HANDLE_VALUE;
        PipeStream::from_handle(handle)
    }
}

impl Drop for PipeListener {
    fn drop(&mut self) {
        if self.handle != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

/// Shared owner of the pipe instance handle.
struct PipeHandle {
    handle: HANDLE,
}

impl Drop for PipeHandle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

/// Connected duplex named-pipe instance (one handle shared by its clones).
pub struct PipeStream {
    pipe: Arc<PipeHandle>,
    /// Auto-reset event used by this clone's overlapped operations.
    event: HANDLE,
    read_timeout: Cell<Option<Duration>>,
    write_timeout: Cell<Option<Duration>>,
}

// The handle is owned through `Arc<PipeHandle>`; each `PipeStream` is used by
// one thread at a time, and the event is per clone, so moving it is sound.
unsafe impl Send for PipeStream {}

impl PipeStream {
    fn from_handle(handle: HANDLE) -> Result<Self, IpcError> {
        let event = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
        if event.is_null() {
            let err = io::Error::last_os_error();
            unsafe {
                CloseHandle(handle);
            }
            return Err(IpcError::Io(err));
        }
        Ok(Self {
            pipe: Arc::new(PipeHandle { handle }),
            event,
            read_timeout: Cell::new(None),
            write_timeout: Cell::new(None),
        })
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        let event = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            pipe: Arc::clone(&self.pipe),
            event,
            read_timeout: Cell::new(self.read_timeout.get()),
            write_timeout: Cell::new(self.write_timeout.get()),
        })
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) {
        self.read_timeout.set(timeout);
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) {
        self.write_timeout.set(timeout);
    }

    /// Cancel pending I/O on the shared handle and disconnect the instance.
    /// The reader thread sees `ERROR_PIPE_NOT_CONNECTED`, which maps to EOF.
    pub fn shutdown_read(&self) -> io::Result<()> {
        unsafe {
            CancelIoEx(self.pipe.handle, ptr::null());
            if DisconnectNamedPipe(self.pipe.handle) == 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error().map(|c| c as u32) != Some(ERROR_PIPE_NOT_CONNECTED) {
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    /// Wait for an overlapped operation and return the byte count.
    ///
    /// On timeout the operation is cancelled and reaped before the caller's
    /// `OVERLAPPED` goes out of scope. Bytes that were transferred before the
    /// cancellation are returned so a partial read/write is never dropped:
    /// `read_exact`/`write_all` then continue from the right offset.
    fn wait(&self, overlapped: &mut OVERLAPPED, timeout: Option<Duration>) -> io::Result<u32> {
        let millis = timeout
            .map(|d| d.as_millis().min(u128::from(u32::MAX)) as u32)
            .unwrap_or(INFINITE);
        match unsafe { WaitForSingleObject(self.event, millis) } {
            WAIT_OBJECT_0 => {
                let mut transferred = 0u32;
                if unsafe { GetOverlappedResult(self.pipe.handle, overlapped, &mut transferred, 0) }
                    == 0
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(transferred)
            }
            WAIT_TIMEOUT => {
                unsafe {
                    CancelIoEx(self.pipe.handle, overlapped);
                }
                let mut transferred = 0u32;
                unsafe {
                    GetOverlappedResult(self.pipe.handle, overlapped, &mut transferred, 1);
                }
                if transferred > 0 {
                    Ok(transferred)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "named pipe i/o timeout",
                    ))
                }
            }
            _ => Err(io::Error::last_os_error()),
        }
    }
}

impl Read for PipeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = self.event;
        let mut read = 0u32;
        let len = buf.len().min(u32::MAX as usize) as u32;
        let ok = unsafe {
            ReadFile(
                self.pipe.handle,
                buf.as_mut_ptr(),
                len,
                &mut read,
                &mut overlapped,
            )
        };
        if ok != 0 {
            return Ok(read as usize);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error().map(|c| c as u32) == Some(ERROR_IO_PENDING) {
            return match self.wait(&mut overlapped, self.read_timeout.get()) {
                Ok(transferred) => Ok(transferred as usize),
                // A cancelled read (timeout or shutdown) is reported as EOF by
                // `eof_or_error`; only real errors survive.
                Err(err) => eof_or_error(err),
            };
        }
        eof_or_error(err)
    }
}

impl Write for PipeStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = self.event;
        let mut written = 0u32;
        let len = buf.len().min(u32::MAX as usize) as u32;
        let ok = unsafe {
            WriteFile(
                self.pipe.handle,
                buf.as_ptr(),
                len,
                &mut written,
                &mut overlapped,
            )
        };
        if ok != 0 {
            return Ok(written as usize);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error().map(|c| c as u32) == Some(ERROR_IO_PENDING) {
            let transferred = self.wait(&mut overlapped, self.write_timeout.get())?;
            return Ok(transferred as usize);
        }
        Err(err)
    }

    fn flush(&mut self) -> io::Result<()> {
        // Byte-mode pipes are unbuffered from the caller's point of view.
        Ok(())
    }
}

impl Drop for PipeStream {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.event);
        }
    }
}

/// Client side: open the pipe the browser created, waiting for it to appear.
pub fn connect(path: &Path) -> Result<PipeStream, IpcError> {
    let name = pipe_name(path);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            let mode = PIPE_READMODE_BYTE;
            if unsafe { SetNamedPipeHandleState(handle, &mode, ptr::null(), ptr::null()) } == 0 {
                let err = io::Error::last_os_error();
                unsafe {
                    CloseHandle(handle);
                }
                return Err(IpcError::Io(err));
            }
            let stream = PipeStream::from_handle(handle)?;
            stream.set_read_timeout(Some(Duration::from_millis(250)));
            stream.set_write_timeout(Some(Duration::from_secs(5)));
            return Ok(stream);
        }

        let err = io::Error::last_os_error();
        match err.raw_os_error().map(|c| c as u32) {
            Some(ERROR_PIPE_BUSY) => {
                // All instances are connected; wait for one to become free.
                unsafe {
                    WaitNamedPipeW(name.as_ptr(), 1000);
                }
            }
            Some(ERROR_FILE_NOT_FOUND) => {
                // The browser may not have created the first instance yet.
                if Instant::now() >= deadline {
                    return Err(IpcError::Io(err));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            _ => return Err(IpcError::Io(err)),
        }
        if Instant::now() >= deadline {
            return Err(IpcError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "named pipe connect timeout",
            )));
        }
    }
}

fn eof_or_error(err: io::Error) -> io::Result<usize> {
    match err.raw_os_error().map(|c| c as u32) {
        Some(ERROR_BROKEN_PIPE)
        | Some(ERROR_PIPE_NOT_CONNECTED)
        | Some(ERROR_NO_DATA)
        | Some(ERROR_OPERATION_ABORTED) => Ok(0),
        _ => Err(err),
    }
}

/// Map the session path to a stable local pipe name.
///
/// `ContentProcessManager::socket_for` yields a short unique file name under a
/// per-process directory; the full path is hashed as well so two managers that
/// happen to pick the same short id cannot collide.
fn pipe_name(path: &Path) -> Vec<u16> {
    let full = path.to_string_lossy();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in full.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let stem = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "ipc".into());
    let stem: String = stem
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    let name = format!(r"\\.\pipe\rb-{stem}-{hash:016x}");
    wide(&name)
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name_of(path: &str) -> String {
        let wide = pipe_name(Path::new(path));
        assert_eq!(wide.last(), Some(&0), "pipe name must be NUL-terminated");
        String::from_utf16(&wide[..wide.len() - 1]).unwrap()
    }

    #[test]
    fn pipe_name_is_stable_for_the_same_path() {
        assert_eq!(name_of(r"C:\tmp\rb-1\sock"), name_of(r"C:\tmp\rb-1\sock"));
    }

    #[test]
    fn pipe_name_differs_for_different_paths() {
        assert_ne!(name_of(r"C:\tmp\rb-1\sock"), name_of(r"C:\tmp\rb-2\sock"));
        assert_ne!(name_of(r"C:\tmp\rb-1\sock"), name_of(r"D:\tmp\rb-1\sock"));
    }

    #[test]
    fn pipe_name_stays_in_local_pipe_namespace() {
        let name = name_of(r"C:\Users\User\AppData\Local\Temp\rb-ipc-42\7.sock");
        assert!(name.starts_with(r"\\.\pipe\rb-"));
        // No path separators after the namespace, otherwise CreateNamedPipeW
        // treats the name as a file path.
        let rest = name.trim_start_matches(r"\\.\pipe\");
        assert!(!rest.contains('\\') && !rest.contains('/'));
    }
}
