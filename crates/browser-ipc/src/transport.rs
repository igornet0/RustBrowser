use crate::protocol::{Envelope, FrameBuffer, PROTOCOL_VERSION};
use crate::validate::{
    checked_frame_bytes, validate_browser_to_content, validate_content_to_browser,
    validate_envelope_meta, MAX_MESSAGE_SIZE,
};
use crate::BrowserToContent;
use crate::ContentToBrowser;
use browser_core::TabId;
use serde::{de::DeserializeOwned, Serialize};
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::Duration;
use thiserror::Error;
use tracing::{error, info};
use uuid::Uuid;

/// Marks a binary frame body. JSON envelopes always start with `{` (0x7B), so
/// both formats can share one length-prefixed stream without a type tag.
pub const FRAME_MAGIC: [u8; 4] = *b"RBFR";

/// Marks a binary frame-rect (damage-tracked sub-rect) body.
pub const RECT_MAGIC: [u8; 4] = *b"RBRR";

/// Fixed binary frame header (everything before the raw RGBA payload).
///
/// ```text
/// magic(4) | version(4) | generation(8) | request_id(8) | sequence(8)
///          | tab_uuid(16) | width(4) | height(4) | rgba_len(4)
/// ```
pub const FRAME_HEADER_LEN: usize = 4 + 4 + 8 + 8 + 8 + 16 + 4 + 4 + 4;

/// Fixed binary frame-rect header (adds origin x,y to the frame header).
///
/// ```text
/// magic(4) | version(4) | generation(8) | request_id(8) | sequence(8)
///          | tab_uuid(16) | x(4) | y(4) | width(4) | height(4) | rgba_len(4)
/// ```
pub const RECT_HEADER_LEN: usize = 4 + 4 + 8 + 8 + 8 + 16 + 4 + 4 + 4 + 4 + 4;

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialize: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("protocol version mismatch: expected {expected}, got {got}")]
    VersionMismatch { expected: u32, got: u32 },
    #[error("message too large: {0} bytes")]
    TooLarge(usize),
    #[error("validation: {0}")]
    Validation(String),
    #[error("disconnected")]
    Disconnected,
}

pub fn listen_unix(path: &Path) -> Result<UnixListener, IpcError> {
    // Darwin `sockaddr_un.sun_path` is 104 bytes (incl. NUL). Fail early with context.
    const MAX_UNIX_PATH: usize = 103;
    let path_bytes = path.as_os_str().as_encoded_bytes();
    if path_bytes.len() > MAX_UNIX_PATH {
        return Err(IpcError::Validation(format!(
            "unix socket path too long ({} > {MAX_UNIX_PATH}): {}",
            path_bytes.len(),
            path.display()
        )));
    }
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let listener = UnixListener::bind(path)?;
    info!(path = %path.display(), "ipc listen");
    Ok(listener)
}

pub fn connect_unix(path: &Path) -> Result<UnixStream, IpcError> {
    let stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(Duration::from_millis(250)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    info!(path = %path.display(), "ipc connected");
    Ok(stream)
}

pub struct IpcWriter {
    stream: UnixStream,
    pub generation: u64,
}

pub struct IpcReader {
    stream: UnixStream,
    /// When set, inbound envelopes must match this generation.
    pub expected_generation: Option<u64>,
    /// Idle timeout applied while waiting for the next frame header.
    read_timeout: Option<Duration>,
}

impl IpcWriter {
    pub fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            generation: 0,
        }
    }

    pub fn send<T: Serialize>(&mut self, env: &Envelope<T>) -> Result<(), IpcError> {
        if env.version != PROTOCOL_VERSION {
            return Err(IpcError::VersionMismatch {
                expected: PROTOCOL_VERSION,
                got: env.version,
            });
        }
        let bytes = serde_json::to_vec(env)?;
        if bytes.len() > MAX_MESSAGE_SIZE {
            return Err(IpcError::TooLarge(bytes.len()));
        }
        let len = (bytes.len() as u32).to_le_bytes();
        self.stream.write_all(&len)?;
        self.stream.write_all(&bytes)?;
        self.stream.flush()?;
        Ok(())
    }

    pub fn send_payload<T: Serialize>(
        &mut self,
        request_id: u64,
        sequence: u64,
        payload: T,
    ) -> Result<(), IpcError> {
        self.send(&Envelope::full(
            request_id,
            self.generation,
            sequence,
            payload,
        ))
    }

    /// Send a frame as a binary message: fixed header + raw RGBA, no JSON and
    /// no base64. The RGBA buffer is written directly from `frame.rgba`.
    pub fn send_frame(
        &mut self,
        request_id: u64,
        generation: u64,
        sequence: u64,
        tab_id: TabId,
        frame: &FrameBuffer,
    ) -> Result<(), IpcError> {
        let expected = checked_frame_bytes(frame.width, frame.height)?;
        if frame.rgba.len() != expected {
            return Err(IpcError::Validation(format!(
                "frame rgba len {} != width*height*4 ({expected})",
                frame.rgba.len()
            )));
        }
        let body_len = FRAME_HEADER_LEN
            .checked_add(frame.rgba.len())
            .ok_or(IpcError::TooLarge(usize::MAX))?;
        if body_len > MAX_MESSAGE_SIZE {
            return Err(IpcError::TooLarge(body_len));
        }
        let mut header = [0u8; FRAME_HEADER_LEN];
        header[0..4].copy_from_slice(&FRAME_MAGIC);
        header[4..8].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
        header[8..16].copy_from_slice(&generation.to_le_bytes());
        header[16..24].copy_from_slice(&request_id.to_le_bytes());
        header[24..32].copy_from_slice(&sequence.to_le_bytes());
        header[32..48].copy_from_slice(tab_id.0.as_bytes());
        header[48..52].copy_from_slice(&frame.width.to_le_bytes());
        header[52..56].copy_from_slice(&frame.height.to_le_bytes());
        header[56..60].copy_from_slice(&(frame.rgba.len() as u32).to_le_bytes());

        let len = (body_len as u32).to_le_bytes();
        self.stream.write_all(&len)?;
        self.stream.write_all(&header)?;
        self.stream.write_all(&frame.rgba)?;
        self.stream.flush()?;
        Ok(())
    }

    /// Send a damage-tracked sub-rect as a binary message: fixed header + raw
    /// RGBA for exactly the `width * height` region at origin `(x, y)`.
    pub fn send_frame_rect(
        &mut self,
        request_id: u64,
        generation: u64,
        sequence: u64,
        tab_id: TabId,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), IpcError> {
        let expected = checked_frame_bytes(width, height)?;
        if rgba.len() != expected {
            return Err(IpcError::Validation(format!(
                "frame rect rgba len {} != width*height*4 ({expected})",
                rgba.len()
            )));
        }
        let body_len = RECT_HEADER_LEN
            .checked_add(rgba.len())
            .ok_or(IpcError::TooLarge(usize::MAX))?;
        if body_len > MAX_MESSAGE_SIZE {
            return Err(IpcError::TooLarge(body_len));
        }
        let mut header = [0u8; RECT_HEADER_LEN];
        header[0..4].copy_from_slice(&RECT_MAGIC);
        header[4..8].copy_from_slice(&PROTOCOL_VERSION.to_le_bytes());
        header[8..16].copy_from_slice(&generation.to_le_bytes());
        header[16..24].copy_from_slice(&request_id.to_le_bytes());
        header[24..32].copy_from_slice(&sequence.to_le_bytes());
        header[32..48].copy_from_slice(tab_id.0.as_bytes());
        header[48..52].copy_from_slice(&x.to_le_bytes());
        header[52..56].copy_from_slice(&y.to_le_bytes());
        header[56..60].copy_from_slice(&width.to_le_bytes());
        header[60..64].copy_from_slice(&height.to_le_bytes());
        header[64..68].copy_from_slice(&(rgba.len() as u32).to_le_bytes());

        let len = (body_len as u32).to_le_bytes();
        self.stream.write_all(&len)?;
        self.stream.write_all(&header)?;
        self.stream.write_all(rgba)?;
        self.stream.flush()?;
        Ok(())
    }

    pub fn try_clone_reader(&self) -> Result<IpcReader, IpcError> {
        Ok(IpcReader {
            stream: self.stream.try_clone()?,
            expected_generation: Some(self.generation).filter(|g| *g > 0),
            read_timeout: Some(Duration::from_millis(250)),
        })
    }
}

impl IpcReader {
    pub fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            expected_generation: None,
            read_timeout: Some(Duration::from_millis(250)),
        }
    }

    /// Set the idle read timeout (used by polling loops). The body of a message
    /// that has already started arriving is read with a generous timeout so a
    /// slow link never truncates a frame mid-message.
    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        self.read_timeout = timeout;
        let _ = self.stream.set_read_timeout(timeout);
    }

    pub fn recv<T: DeserializeOwned>(&mut self) -> Result<Envelope<T>, IpcError> {
        // Header: may idle-wait under the polling timeout.
        let mut len_buf = [0u8; 4];
        read_exact_retry(&mut self.stream, &mut len_buf)?;
        let len = u32::from_le_bytes(len_buf) as usize;
        if len > MAX_MESSAGE_SIZE {
            return Err(IpcError::TooLarge(len));
        }
        if len == 0 {
            return Err(IpcError::Validation("empty message".into()));
        }
        // Body: once a header is in, finish the message without the short idle
        // timeout — otherwise a partially-read body would desync framing.
        let _ = self.stream.set_read_timeout(Some(Duration::from_secs(30)));
        let mut buf = vec![0u8; len];
        let read_result = read_exact_retry(&mut self.stream, &mut buf);
        let _ = self.stream.set_read_timeout(self.read_timeout);
        read_result?;
        let env: Envelope<T> = serde_json::from_slice(&buf)?;
        validate_envelope_meta(&env, self.expected_generation)?;
        Ok(env)
    }

    /// Non-blocking-ish recv: returns None on timeout / WouldBlock.
    pub fn try_recv<T: DeserializeOwned>(&mut self) -> Result<Option<Envelope<T>>, IpcError> {
        match self.recv() {
            Ok(env) => Ok(Some(env)),
            Err(IpcError::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                Ok(None)
            }
            Err(IpcError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                Err(IpcError::Disconnected)
            }
            Err(e) => Err(e),
        }
    }

    pub fn recv_browser_to_content(&mut self) -> Result<Envelope<BrowserToContent>, IpcError> {
        let env = self.recv::<BrowserToContent>()?;
        validate_browser_to_content(&env.payload)?;
        Ok(env)
    }

    pub fn recv_content_to_browser(&mut self) -> Result<Envelope<ContentToBrowser>, IpcError> {
        let env = self.recv_content_frame_aware()?;
        validate_content_to_browser(&env.payload)?;
        Ok(env)
    }

    pub fn try_recv_content_to_browser(
        &mut self,
    ) -> Result<Option<Envelope<ContentToBrowser>>, IpcError> {
        match self.recv_content_to_browser() {
            Ok(env) => Ok(Some(env)),
            Err(IpcError::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                Ok(None)
            }
            Err(IpcError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                Err(IpcError::Disconnected)
            }
            Err(e) => Err(e),
        }
    }

    /// Read one Content→Browser message, accepting either a JSON envelope or a
    /// binary frame. Frames are parsed straight into a `Vec<u8>` with no base64
    /// or intermediate body copy.
    fn recv_content_frame_aware(&mut self) -> Result<Envelope<ContentToBrowser>, IpcError> {
        let mut len_buf = [0u8; 4];
        read_exact_retry(&mut self.stream, &mut len_buf)?;
        let len = u32::from_le_bytes(len_buf) as usize;
        if len > MAX_MESSAGE_SIZE {
            return Err(IpcError::TooLarge(len));
        }
        if len < 4 {
            return Err(IpcError::Validation("message too short".into()));
        }
        // Once a header is in, finish the message without the short idle timeout.
        let _ = self.stream.set_read_timeout(Some(Duration::from_secs(30)));
        let result = (|| {
            let mut prefix = [0u8; 4];
            read_exact_retry(&mut self.stream, &mut prefix)?;
            if prefix == FRAME_MAGIC {
                self.recv_binary_frame(len)
            } else if prefix == RECT_MAGIC {
                self.recv_binary_rect(len)
            } else {
                let mut buf = Vec::with_capacity(len);
                buf.extend_from_slice(&prefix);
                buf.resize(len, 0);
                read_exact_retry(&mut self.stream, &mut buf[4..])?;
                let env: Envelope<ContentToBrowser> = serde_json::from_slice(&buf)?;
                validate_envelope_meta(&env, self.expected_generation)?;
                Ok(env)
            }
        })();
        let _ = self.stream.set_read_timeout(self.read_timeout);
        result
    }

    fn recv_binary_frame(&mut self, body_len: usize) -> Result<Envelope<ContentToBrowser>, IpcError> {
        let mut rest = [0u8; FRAME_HEADER_LEN - 4];
        read_exact_retry(&mut self.stream, &mut rest)?;
        let version = u32::from_le_bytes(rest[0..4].try_into().expect("4 bytes"));
        if version != PROTOCOL_VERSION {
            return Err(IpcError::VersionMismatch {
                expected: PROTOCOL_VERSION,
                got: version,
            });
        }
        let generation = u64::from_le_bytes(rest[4..12].try_into().expect("8 bytes"));
        let request_id = u64::from_le_bytes(rest[12..20].try_into().expect("8 bytes"));
        let sequence = u64::from_le_bytes(rest[20..28].try_into().expect("8 bytes"));
        let tab_bytes: [u8; 16] = rest[28..44].try_into().expect("16 bytes");
        let width = u32::from_le_bytes(rest[44..48].try_into().expect("4 bytes"));
        let height = u32::from_le_bytes(rest[48..52].try_into().expect("4 bytes"));
        let rgba_len = u32::from_le_bytes(rest[52..56].try_into().expect("4 bytes")) as usize;

        let expected = checked_frame_bytes(width, height)?;
        if rgba_len != expected {
            return Err(IpcError::Validation(format!(
                "binary frame rgba len {rgba_len} != expected {expected}"
            )));
        }
        if FRAME_HEADER_LEN + rgba_len != body_len {
            return Err(IpcError::Validation(format!(
                "binary frame length mismatch: header+rgba {} != body {body_len}",
                FRAME_HEADER_LEN + rgba_len
            )));
        }
        let mut rgba = vec![0u8; rgba_len];
        read_exact_retry(&mut self.stream, &mut rgba)?;
        let env = Envelope {
            version,
            request_id,
            generation,
            sequence,
            payload: ContentToBrowser::Frame {
                tab_id: TabId(Uuid::from_bytes(tab_bytes)),
                frame: FrameBuffer {
                    width,
                    height,
                    rgba,
                },
            },
        };
        validate_envelope_meta(&env, self.expected_generation)?;
        Ok(env)
    }

    fn recv_binary_rect(&mut self, body_len: usize) -> Result<Envelope<ContentToBrowser>, IpcError> {
        let mut rest = [0u8; RECT_HEADER_LEN - 4];
        read_exact_retry(&mut self.stream, &mut rest)?;
        let version = u32::from_le_bytes(rest[0..4].try_into().expect("4 bytes"));
        if version != PROTOCOL_VERSION {
            return Err(IpcError::VersionMismatch {
                expected: PROTOCOL_VERSION,
                got: version,
            });
        }
        let generation = u64::from_le_bytes(rest[4..12].try_into().expect("8 bytes"));
        let request_id = u64::from_le_bytes(rest[12..20].try_into().expect("8 bytes"));
        let sequence = u64::from_le_bytes(rest[20..28].try_into().expect("8 bytes"));
        let tab_bytes: [u8; 16] = rest[28..44].try_into().expect("16 bytes");
        let x = u32::from_le_bytes(rest[44..48].try_into().expect("4 bytes"));
        let y = u32::from_le_bytes(rest[48..52].try_into().expect("4 bytes"));
        let width = u32::from_le_bytes(rest[52..56].try_into().expect("4 bytes"));
        let height = u32::from_le_bytes(rest[56..60].try_into().expect("4 bytes"));
        let rgba_len = u32::from_le_bytes(rest[60..64].try_into().expect("4 bytes")) as usize;

        let expected = checked_frame_bytes(width, height)?;
        if rgba_len != expected {
            return Err(IpcError::Validation(format!(
                "binary frame rect rgba len {rgba_len} != expected {expected}"
            )));
        }
        if RECT_HEADER_LEN + rgba_len != body_len {
            return Err(IpcError::Validation(format!(
                "binary frame rect length mismatch: header+rgba {} != body {body_len}",
                RECT_HEADER_LEN + rgba_len
            )));
        }
        let mut rgba = vec![0u8; rgba_len];
        read_exact_retry(&mut self.stream, &mut rgba)?;
        let env = Envelope {
            version,
            request_id,
            generation,
            sequence,
            payload: ContentToBrowser::FrameRect {
                tab_id: TabId(Uuid::from_bytes(tab_bytes)),
                x,
                y,
                width,
                height,
                rgba,
            },
        };
        validate_envelope_meta(&env, self.expected_generation)?;
        Ok(env)
    }
}

fn read_exact_retry(stream: &mut UnixStream, buf: &mut [u8]) -> Result<(), IpcError> {
    match stream.read_exact(buf) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            error!("ipc eof");
            Err(IpcError::Disconnected)
        }
        Err(e) => Err(IpcError::Io(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{BrowserToContent, ContentToBrowser};
    use crate::validate::MAX_MESSAGE_SIZE;
    use tempfile::tempdir;

    #[test]
    fn roundtrip_hello() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sock");
        let listener = listen_unix(&path).unwrap();
        let client = std::thread::spawn({
            let path = path.clone();
            move || {
                let stream = connect_unix(&path).unwrap();
                let mut w = IpcWriter::new(stream.try_clone().unwrap());
                w.generation = 1;
                let mut r = IpcReader::new(stream);
                r.expected_generation = Some(1);
                w.send(&Envelope::with_generation(
                    1,
                    1,
                    BrowserToContent::Hello {
                        protocol_version: PROTOCOL_VERSION,
                    },
                ))
                .unwrap();
                let env: Envelope<ContentToBrowser> = r.recv().unwrap();
                matches!(env.payload, ContentToBrowser::HelloAck { .. })
            }
        });
        let (stream, _) = listener.accept().unwrap();
        let mut r = IpcReader::new(stream.try_clone().unwrap());
        r.expected_generation = Some(1);
        let mut w = IpcWriter::new(stream);
        w.generation = 1;
        let env: Envelope<BrowserToContent> = r.recv().unwrap();
        assert!(matches!(env.payload, BrowserToContent::Hello { .. }));
        w.send(&Envelope::with_generation(
            env.request_id,
            1,
            ContentToBrowser::HelloAck {
                protocol_version: PROTOCOL_VERSION,
                pid: 1,
            },
        ))
        .unwrap();
        assert!(client.join().unwrap());
    }

    #[test]
    fn rejects_oversized_length_prefix() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("big.sock");
        let listener = listen_unix(&path).unwrap();
        let client = std::thread::spawn({
            let path = path.clone();
            move || {
                let mut stream = connect_unix(&path).unwrap();
                let len = ((MAX_MESSAGE_SIZE as u32) + 1).to_le_bytes();
                stream.write_all(&len).unwrap();
            }
        });
        let (stream, _) = listener.accept().unwrap();
        let mut r = IpcReader::new(stream);
        let err = r.recv::<BrowserToContent>().unwrap_err();
        assert!(matches!(err, IpcError::TooLarge(_)));
        let _ = client.join();
    }

    #[test]
    fn rejects_version_mismatch() {
        use std::io::Write;
        let mut env = Envelope::new(1, BrowserToContent::Heartbeat);
        env.version = PROTOCOL_VERSION + 99;
        let dir = tempdir().unwrap();
        let path = dir.path().join("ver.sock");
        let listener = listen_unix(&path).unwrap();
        let client = std::thread::spawn({
            let path = path.clone();
            let env = env.clone();
            move || {
                let mut stream = connect_unix(&path).unwrap();
                let bytes = serde_json::to_vec(&env).unwrap();
                let len = (bytes.len() as u32).to_le_bytes();
                stream.write_all(&len).unwrap();
                stream.write_all(&bytes).unwrap();
                stream.flush().unwrap();
            }
        });
        let (stream, _) = listener.accept().unwrap();
        let mut r = IpcReader::new(stream);
        let err = r.recv::<BrowserToContent>().unwrap_err();
        assert!(matches!(err, IpcError::VersionMismatch { .. }));
        let _ = client.join();
    }

    #[test]
    fn heartbeat_roundtrip_latency_sample() {
        use std::time::Instant;
        let dir = tempdir().unwrap();
        let path = dir.path().join("ipc.sock");
        let listener = listen_unix(&path).unwrap();
        let client = std::thread::spawn({
            let path = path.clone();
            move || {
                let stream = connect_unix(&path).unwrap();
                let mut w = IpcWriter::new(stream.try_clone().unwrap());
                w.generation = 1;
                let mut r = IpcReader::new(stream);
                r.expected_generation = Some(1);
                let mut samples = Vec::new();
                for i in 0..50u64 {
                    let t0 = Instant::now();
                    w.send(&Envelope::with_generation(i, 1, BrowserToContent::Heartbeat))
                        .unwrap();
                    let env: Envelope<ContentToBrowser> = r.recv().unwrap();
                    assert!(matches!(env.payload, ContentToBrowser::HeartbeatAck));
                    samples.push(t0.elapsed());
                }
                samples
            }
        });
        let (stream, _) = listener.accept().unwrap();
        let mut r = IpcReader::new(stream.try_clone().unwrap());
        r.expected_generation = Some(1);
        let mut w = IpcWriter::new(stream);
        w.generation = 1;
        for _ in 0..50 {
            let env: Envelope<BrowserToContent> = r.recv().unwrap();
            assert!(matches!(env.payload, BrowserToContent::Heartbeat));
            w.send(&Envelope::with_generation(
                env.request_id,
                1,
                ContentToBrowser::HeartbeatAck,
            ))
            .unwrap();
        }
        let samples = client.join().unwrap();
        let sum: std::time::Duration = samples.iter().copied().sum();
        let avg = sum / samples.len() as u32;
        let max = samples.iter().max().copied().unwrap();
        eprintln!(
            "IPC Heartbeat RTT n={} avg={:?} max={:?}",
            samples.len(),
            avg,
            max
        );
        assert!(avg < std::time::Duration::from_millis(50));
    }

    #[test]
    fn frame_ipc_throughput_sample() {
        use crate::protocol::FrameBuffer;
        use browser_core::TabId;
        use std::time::Instant;

        let sizes = [(800u32, 600u32), (1280, 720), (1920, 1080)];
        for (w, h) in sizes {
            let pixels = (w as usize) * (h as usize) * 4;
            let frame = FrameBuffer {
                width: w,
                height: h,
                rgba: vec![0x7F; pixels],
            };
            let payload = ContentToBrowser::Frame {
                tab_id: TabId::new(),
                frame: frame.clone(),
            };
            let env = Envelope::full(1, 1, 1, payload);
            let encoded = serde_json::to_vec(&env).unwrap();
            eprintln!(
                "Frame encode {w}x{h}: raw={} JSON={} ({:.1}x)",
                pixels,
                encoded.len(),
                encoded.len() as f64 / pixels as f64
            );
            if encoded.len() > MAX_MESSAGE_SIZE {
                eprintln!(
                    "Frame IPC {w}x{h}: SKIP send — JSON {} > MAX_MESSAGE_SIZE {MAX_MESSAGE_SIZE}",
                    encoded.len()
                );
                continue;
            }

            let dir = tempdir().unwrap();
            let path = dir.path().join(format!("f{w}x{h}.sock"));
            let listener = listen_unix(&path).unwrap();
            let n = 5u32;
            let client = std::thread::spawn({
                let path = path.clone();
                let frame = frame.clone();
                move || {
                    let stream = connect_unix(&path).unwrap();
                    stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
                    stream.set_write_timeout(Some(Duration::from_secs(30))).unwrap();
                    let mut wri = IpcWriter::new(stream.try_clone().unwrap());
                    wri.generation = 1;
                    let mut r = IpcReader::new(stream);
                    r.expected_generation = Some(1);
                    let mut latencies = Vec::new();
                    let t_all = Instant::now();
                    for i in 0..n {
                        let t0 = Instant::now();
                        wri.send(&Envelope::full(
                            i as u64,
                            1,
                            i as u64 + 1,
                            ContentToBrowser::Frame {
                                tab_id: TabId::new(),
                                frame: frame.clone(),
                            },
                        ))
                        .unwrap();
                        let env: Envelope<BrowserToContent> = r.recv().unwrap();
                        assert!(matches!(env.payload, BrowserToContent::Heartbeat));
                        latencies.push(t0.elapsed());
                    }
                    (t_all.elapsed(), latencies, pixels)
                }
            });
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
            stream.set_write_timeout(Some(Duration::from_secs(30))).unwrap();
            let mut r = IpcReader::new(stream.try_clone().unwrap());
            r.expected_generation = Some(1);
            let mut wr = IpcWriter::new(stream);
            wr.generation = 1;
            for _ in 0..n {
                let env: Envelope<ContentToBrowser> = r.recv().unwrap();
                assert!(matches!(env.payload, ContentToBrowser::Frame { .. }));
                wr.send(&Envelope::with_generation(
                    env.request_id,
                    1,
                    BrowserToContent::Heartbeat,
                ))
                .unwrap();
            }
            let (total, latencies, pixels) = client.join().unwrap();
            let mut sorted = latencies.clone();
            sorted.sort();
            let p95 = sorted[sorted.len().saturating_sub(1).min((sorted.len() as f32 * 0.95) as usize)];
            let avg: std::time::Duration =
                latencies.iter().copied().sum::<std::time::Duration>() / n;
            let bytes_total = pixels * n as usize;
            let secs = total.as_secs_f64().max(1e-9);
            let mbps = (bytes_total as f64 / (1024.0 * 1024.0)) / secs;
            let fps = n as f64 / secs;
            eprintln!(
                "Frame IPC {w}x{h}: bytes/frame={pixels} fps≈{fps:.2} MB/s≈{mbps:.1} avg={avg:?} p95={p95:?} copies=JSON serde+socket"
            );
        }
    }

    #[test]
    fn binary_frame_ipc_throughput() {
        use crate::protocol::FrameBuffer;
        use browser_core::TabId;
        use std::time::Instant;

        let sizes = [(1280u32, 720u32), (1920, 1080), (2560, 1440)];
        for (w, h) in sizes {
            let pixels = (w as usize) * (h as usize) * 4;
            let frame = FrameBuffer {
                width: w,
                height: h,
                rgba: vec![0x7F; pixels],
            };
            let dir = tempdir().unwrap();
            let path = dir.path().join(format!("bin{w}x{h}.sock"));
            let listener = listen_unix(&path).unwrap();
            let n = 5u64;
            let client = std::thread::spawn({
                let path = path.clone();
                let frame = frame.clone();
                move || {
                    let stream = connect_unix(&path).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(60)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(60)))
                        .unwrap();
                    let mut wri = IpcWriter::new(stream.try_clone().unwrap());
                    wri.generation = 1;
                    let mut r = IpcReader::new(stream);
                    r.expected_generation = Some(1);
                    let mut latencies = Vec::new();
                    let t_all = Instant::now();
                    for i in 0..n {
                        let t0 = Instant::now();
                        wri.send_frame(i, 1, i + 1, TabId::new(), &frame).unwrap();
                        let env: Envelope<BrowserToContent> = r.recv().unwrap();
                        assert!(matches!(env.payload, BrowserToContent::Heartbeat));
                        latencies.push(t0.elapsed());
                    }
                    (t_all.elapsed(), latencies)
                }
            });
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(60)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(60)))
                .unwrap();
            let mut r = IpcReader::new(stream.try_clone().unwrap());
            r.expected_generation = Some(1);
            let mut wr = IpcWriter::new(stream);
            wr.generation = 1;
            for _ in 0..n {
                let env = r.recv_content_to_browser().unwrap();
                match env.payload {
                    ContentToBrowser::Frame { frame: got, .. } => {
                        assert_eq!((got.width, got.height), (w, h));
                        assert_eq!(got.rgba.len(), pixels);
                    }
                    other => panic!("expected binary frame, got {other:?}"),
                }
                wr.send(&Envelope::with_generation(
                    env.request_id,
                    1,
                    BrowserToContent::Heartbeat,
                ))
                .unwrap();
            }
            let (total, latencies) = client.join().unwrap();
            let mut sorted = latencies.clone();
            sorted.sort();
            let p95 = sorted[sorted.len().saturating_sub(1).min(
                (sorted.len() as f32 * 0.95) as usize,
            )];
            let avg: std::time::Duration =
                latencies.iter().copied().sum::<std::time::Duration>() / n as u32;
            let bytes_total = pixels * n as usize;
            let secs = total.as_secs_f64().max(1e-9);
            let mbps = (bytes_total as f64 / (1024.0 * 1024.0)) / secs;
            let fps = n as f64 / secs;
            eprintln!(
                "Binary Frame IPC {w}x{h}: bytes/frame={pixels} fps≈{fps:.2} MB/s≈{mbps:.1} avg={avg:?} p95={p95:?} (raw RGBA, no base64)"
            );
            assert!(avg < std::time::Duration::from_millis(200));
        }
    }

    #[test]
    fn binary_frame_rect_roundtrip() {
        use browser_core::TabId;

        let dir = tempdir().unwrap();
        let path = dir.path().join("rect.sock");
        let listener = listen_unix(&path).unwrap();
        let tab = TabId::new();
        let (x, y, w, h) = (17u32, 23u32, 64u32, 32u32);
        let pixels: Vec<u8> = (0..(w * h * 4) as usize).map(|i| (i % 251) as u8).collect();

        let client = std::thread::spawn({
            let path = path.clone();
            let pixels = pixels.clone();
            move || {
                let stream = connect_unix(&path).unwrap();
                let mut wri = IpcWriter::new(stream);
                wri.generation = 1;
                wri.send_frame_rect(7, 1, 42, tab, x, y, w, h, &pixels)
                    .unwrap();
            }
        });
        let (stream, _) = listener.accept().unwrap();
        let mut r = IpcReader::new(stream);
        r.expected_generation = Some(1);
        let env = r.recv_content_to_browser().unwrap();
        client.join().unwrap();

        assert_eq!(env.request_id, 7);
        assert_eq!(env.generation, 1);
        assert_eq!(env.sequence, 42);
        match env.payload {
            ContentToBrowser::FrameRect {
                tab_id,
                x: gx,
                y: gy,
                width: gw,
                height: gh,
                rgba,
            } => {
                assert_eq!(tab_id, tab);
                assert_eq!((gx, gy, gw, gh), (x, y, w, h));
                assert_eq!(rgba, pixels);
            }
            other => panic!("expected FrameRect, got {other:?}"),
        }
    }

}
