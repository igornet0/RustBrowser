//! Shared-memory frame ring (P1.2).
//!
//! Frames are the only high-volume traffic between Content and Browser, so
//! instead of copying megabytes through the socket they are written into a
//! small ring of fixed-size slots in a POSIX shared-memory segment. The socket
//! then only carries a ~100 byte [`crate::ContentToBrowser::FrameReady`]
//! notification, which keeps ordering, validation and acknowledgement on the
//! existing v8 protocol.
//!
//! # Layout
//!
//! ```text
//! 0    magic u32 | version u32 | slots u32 | slot_capacity u32
//! 16   header_len u32 | slot_meta_len u32 | data_off u64 | total_len u64
//! 40   writer_pid u32 | flags u32
//! 64   write_counter AtomicU64 | read_counter AtomicU64
//! 128  slot table: slots × 64 bytes
//! 4096 slot payloads: slots × slot_capacity
//! ```
//!
//! # Synchronisation
//!
//! One writer (Content) and one reader (Browser) exchange frames through a
//! bounded ring with `slots >= 2`:
//!
//! * The writer picks `counter = write_counter + 1`, waits while
//!   `write_counter - read_counter >= slots` (backpressure), fills the slot,
//!   then publishes it by storing `slot.counter = counter` with `Release`.
//! * The reader locates the slot from the notification (`counter % slots`),
//!   checks `slot.counter == counter`, copies the payload and re-checks the
//!   marker (seqlock-style) to detect a torn read. It then advances
//!   `read_counter` with `fetch_max`.
//!
//! Because the writer only reuses a slot after `read_counter` moved past it,
//! and the reader only advances `read_counter` after copying, a slot cannot be
//! overwritten mid-copy. The re-check makes a protocol violation detectable
//! instead of silently delivering torn pixels.
//!
//! A restarted Content process reattaches by name (the segment outlives the
//! process) and rewinds `write_counter` to `read_counter`, so counters never
//! collide across generations.

use std::ffi::CString;
use std::io;
use std::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use browser_core::TabId;

use crate::validate::{MAX_FRAME_BYTES, MAX_IPC_FRAME_PIXELS};

/// Marks a shared-memory frame segment.
pub const SHM_MAGIC: u32 = 0x4D53_4252; // "RBSM" (little-endian)
/// Bumped when the segment layout changes.
pub const SHM_VERSION: u32 = 1;
/// Page-sized header: fixed fields, counters and the slot table.
pub const SHM_HEADER_LEN: usize = 4096;
/// Fixed per-slot metadata size.
pub const SLOT_META_LEN: usize = 64;
/// Default ring depth. Two slots are enough for the single-frame-in-flight
/// policy and keep resident memory at ~2 frames.
pub const DEFAULT_SLOTS: usize = 2;
/// Upper bound accepted from the environment / header validation.
pub const MAX_SLOTS: usize = 4;
/// Default slot payload size: the default 3 MP frame budget (12 MB). The
/// Browser sizes slots from `RUST_BROWSER_FRAME_MAX_PIXELS`; this constant is
/// the fallback for tests and callers that do not configure a budget.
pub const DEFAULT_SLOT_CAPACITY: usize = MAX_IPC_FRAME_PIXELS as usize * 4;

const OFF_MAGIC: usize = 0;
const OFF_VERSION: usize = 4;
const OFF_SLOTS: usize = 8;
const OFF_CAP: usize = 12;
const OFF_HEADER_LEN: usize = 16;
const OFF_META_LEN: usize = 20;
const OFF_DATA_OFF: usize = 24;
const OFF_TOTAL: usize = 32;
const OFF_WRITER_PID: usize = 40;
const OFF_FLAGS: usize = 44;
const OFF_WRITE_COUNTER: usize = 64;
const OFF_READ_COUNTER: usize = 72;
const OFF_SLOT_TABLE: usize = 128;

const SM_COUNTER: usize = 0;
const SM_GENERATION: usize = 8;
const SM_TAB_HI: usize = 16;
const SM_TAB_LO: usize = 24;
const SM_KIND: usize = 32;
const SM_X: usize = 36;
const SM_Y: usize = 40;
const SM_W: usize = 44;
const SM_H: usize = 48;
const SM_LEN: usize = 52;
const SM_SEQ: usize = 56;

/// What a slot holds: a whole frame or a damage rect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    Full,
    Rect,
}

impl FrameKind {
    fn as_u32(self) -> u32 {
        match self {
            Self::Full => 0,
            Self::Rect => 1,
        }
    }

    fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::Full),
            1 => Some(Self::Rect),
            _ => None,
        }
    }
}

/// Slot contents returned by [`FrameRing::take`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadFrame {
    pub kind: FrameKind,
    pub tab: TabId,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    /// Payload length in bytes (already copied into the caller's buffer).
    pub len: usize,
    /// Envelope sequence of the frame (diagnostics only).
    pub sequence: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishError {
    /// Frame does not fit into a slot — fall back to the socket path.
    TooLarge(usize),
    /// Every slot is still unread and the wait budget expired. The frame is
    /// stale by definition: the reader will get a newer one.
    Busy,
    /// Segment header does not match this build (or was corrupted).
    Poisoned(&'static str),
}

impl std::fmt::Display for PublishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge(n) => write!(f, "frame too large for shm slot: {n} bytes"),
            Self::Busy => f.write_str("frame ring full"),
            Self::Poisoned(why) => write!(f, "frame ring poisoned: {why}"),
        }
    }
}

/// A mapped frame ring. `create` owns the segment name and unlinks it on drop;
/// `open` attaches to an existing segment.
pub struct FrameRing {
    base: *mut u8,
    len: usize,
    slots: usize,
    cap: usize,
    /// `Some` for the owner (Browser) only.
    name: Option<CString>,
}

// The mapping is shared memory with explicit atomic handshakes; the handle is
// moved between threads but never aliased for non-atomic payload writes by the
// same role.
unsafe impl Send for FrameRing {}
unsafe impl Sync for FrameRing {}

impl FrameRing {
    /// Create a new segment and initialise its header.
    pub fn create(name: &str, slots: usize, slot_capacity: usize) -> io::Result<Self> {
        let cname = CString::new(name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "shm name has NUL"))?;
        if !name.starts_with('/') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "POSIX shm name must start with '/'",
            ));
        }
        // Darwin: PSHMNAMLEN is 31 bytes including the NUL.
        if name.len() > 30 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shm name too long for Darwin",
            ));
        }
        let slots = slots.clamp(2, MAX_SLOTS);
        if slot_capacity == 0 || slot_capacity > MAX_FRAME_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid shm slot capacity",
            ));
        }
        let total = SHM_HEADER_LEN + slots * slot_capacity;

        // SAFETY: plain libc calls with owned, NUL-terminated name.
        let mut fd = unsafe {
            libc::shm_open(
                cname.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                0o600,
            )
        };
        if fd < 0 && io::Error::last_os_error().kind() == io::ErrorKind::AlreadyExists {
            // Stale segment from a crashed browser with a recycled pid.
            unsafe {
                libc::shm_unlink(cname.as_ptr());
            }
            fd = unsafe {
                libc::shm_open(
                    cname.as_ptr(),
                    libc::O_CREAT | libc::O_EXCL | libc::O_RDWR,
                    0o600,
                )
            };
        }
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let result = (|| -> io::Result<Self> {
            if unsafe { libc::ftruncate(fd, total as libc::off_t) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let base = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    total,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    0,
                )
            };
            if base == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            let ring = Self {
                base: base as *mut u8,
                len: total,
                slots,
                cap: slot_capacity,
                name: Some(cname.clone()),
            };
            ring.write_u32(OFF_MAGIC, SHM_MAGIC);
            ring.write_u32(OFF_VERSION, SHM_VERSION);
            ring.write_u32(OFF_SLOTS, slots as u32);
            ring.write_u32(OFF_CAP, slot_capacity as u32);
            ring.write_u32(OFF_HEADER_LEN, SHM_HEADER_LEN as u32);
            ring.write_u32(OFF_META_LEN, SLOT_META_LEN as u32);
            ring.write_u64(OFF_DATA_OFF, SHM_HEADER_LEN as u64);
            ring.write_u64(OFF_TOTAL, total as u64);
            ring.write_u32(OFF_WRITER_PID, std::process::id());
            ring.write_u32(OFF_FLAGS, 0);
            ring.atomic_u64(OFF_WRITE_COUNTER).store(0, Ordering::Release);
            ring.atomic_u64(OFF_READ_COUNTER).store(0, Ordering::Release);
            // Zero the slot table so stale counters never match.
            unsafe {
                std::ptr::write_bytes(
                    ring.base.add(OFF_SLOT_TABLE),
                    0,
                    slots * SLOT_META_LEN,
                );
            }
            fence(Ordering::SeqCst);
            Ok(ring)
        })();
        unsafe {
            libc::close(fd);
        }
        if result.is_err() {
            unsafe {
                libc::shm_unlink(cname.as_ptr());
            }
        }
        result
    }

    /// Attach to a segment created by [`FrameRing::create`].
    pub fn open(name: &str) -> io::Result<Self> {
        let cname = CString::new(name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "shm name has NUL"))?;
        let fd = unsafe { libc::shm_open(cname.as_ptr(), libc::O_RDWR, 0o600) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let result = (|| -> io::Result<Self> {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(fd, &mut st) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let len = st.st_size as usize;
            if len < SHM_HEADER_LEN {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "shm segment smaller than header",
                ));
            }
            let base = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    0,
                )
            };
            if base == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            let mut ring = Self {
                base: base as *mut u8,
                len,
                slots: 0,
                cap: 0,
                name: None,
            };
            ring.validate_header()?;
            ring.slots = ring.read_u32(OFF_SLOTS) as usize;
            ring.cap = ring.read_u32(OFF_CAP) as usize;
            // A restarted Content process reuses the segment: continue the
            // counter sequence where the reader left off so no live slot is
            // mistaken for a fresh one.
            let read = ring.atomic_u64(OFF_READ_COUNTER).load(Ordering::Acquire);
            let write = ring.atomic_u64(OFF_WRITE_COUNTER).load(Ordering::Acquire);
            if write > read {
                ring.atomic_u64(OFF_WRITE_COUNTER).store(read, Ordering::Release);
            }
            ring.atomic_u32(OFF_WRITER_PID)
                .store(std::process::id(), Ordering::Relaxed);
            Ok(ring)
        })();
        unsafe {
            libc::close(fd);
        }
        result
    }

    fn validate_header(&self) -> io::Result<()> {
        let magic = self.read_u32(OFF_MAGIC);
        let version = self.read_u32(OFF_VERSION);
        let slots = self.read_u32(OFF_SLOTS) as usize;
        let cap = self.read_u32(OFF_CAP) as usize;
        let header_len = self.read_u32(OFF_HEADER_LEN) as usize;
        let meta_len = self.read_u32(OFF_META_LEN) as usize;
        let data_off = self.read_u64(OFF_DATA_OFF) as usize;
        let total = self.read_u64(OFF_TOTAL) as usize;
        if magic != SHM_MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "shm magic mismatch"));
        }
        if version != SHM_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("shm version {version} != {SHM_VERSION}"),
            ));
        }
        if !(2..=MAX_SLOTS).contains(&slots) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "shm slot count"));
        }
        if cap == 0 || cap > MAX_FRAME_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "shm slot capacity"));
        }
        if header_len != SHM_HEADER_LEN || meta_len != SLOT_META_LEN {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "shm header layout"));
        }
        if data_off != SHM_HEADER_LEN || total > self.len {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "shm data layout"));
        }
        if total != SHM_HEADER_LEN + slots * cap {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "shm total size"));
        }
        Ok(())
    }

    pub fn slots(&self) -> usize {
        self.slots
    }

    pub fn slot_capacity(&self) -> usize {
        self.cap
    }

    /// Total mapped bytes (header + slots).
    pub fn byte_len(&self) -> usize {
        self.len
    }

    /// `(write_counter, read_counter)` for metrics.
    pub fn counters(&self) -> (u64, u64) {
        (
            self.atomic_u64(OFF_WRITE_COUNTER).load(Ordering::Acquire),
            self.atomic_u64(OFF_READ_COUNTER).load(Ordering::Acquire),
        )
    }

    /// Publish one frame. Returns the ring counter that must be passed to the
    /// reader (via [`crate::ContentToBrowser::FrameReady`]).
    #[allow(clippy::too_many_arguments)]
    pub fn publish(
        &self,
        generation: u64,
        sequence: u64,
        kind: FrameKind,
        tab: TabId,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        pixels: &[u8],
        wait: Duration,
    ) -> Result<u64, PublishError> {
        if pixels.len() > self.cap {
            return Err(PublishError::TooLarge(pixels.len()));
        }
        let deadline = Instant::now() + wait;
        let write = loop {
            let read = self.atomic_u64(OFF_READ_COUNTER).load(Ordering::Acquire);
            let write = self.atomic_u64(OFF_WRITE_COUNTER).load(Ordering::Acquire);
            if write.saturating_sub(read) < self.slots as u64 {
                break write;
            }
            if Instant::now() >= deadline {
                return Err(PublishError::Busy);
            }
            std::thread::yield_now();
        };

        let counter = write + 1;
        let slot = (counter as usize) % self.slots;
        let meta = OFF_SLOT_TABLE + slot * SLOT_META_LEN;
        // Invalidate first: a half-written slot must never look published.
        self.atomic_u64(meta + SM_COUNTER).store(0, Ordering::Relaxed);
        self.atomic_u64(meta + SM_GENERATION).store(generation, Ordering::Relaxed);
        let tab = tab.0.as_bytes();
        let hi = u64::from_be_bytes(tab[0..8].try_into().expect("8 bytes"));
        let lo = u64::from_be_bytes(tab[8..16].try_into().expect("8 bytes"));
        self.atomic_u64(meta + SM_TAB_HI).store(hi, Ordering::Relaxed);
        self.atomic_u64(meta + SM_TAB_LO).store(lo, Ordering::Relaxed);
        self.atomic_u32(meta + SM_KIND).store(kind.as_u32(), Ordering::Relaxed);
        self.atomic_u32(meta + SM_X).store(x, Ordering::Relaxed);
        self.atomic_u32(meta + SM_Y).store(y, Ordering::Relaxed);
        self.atomic_u32(meta + SM_W).store(width, Ordering::Relaxed);
        self.atomic_u32(meta + SM_H).store(height, Ordering::Relaxed);
        self.atomic_u32(meta + SM_LEN).store(pixels.len() as u32, Ordering::Relaxed);
        self.atomic_u64(meta + SM_SEQ).store(sequence, Ordering::Relaxed);

        let dst = self.data_ptr(slot);
        // SAFETY: slot is not visible to the reader until the release-store
        // below, and the reader cannot reuse it before advancing read_counter.
        unsafe {
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), dst, pixels.len());
        }
        fence(Ordering::Release);
        self.atomic_u64(meta + SM_COUNTER).store(counter, Ordering::Release);
        self.atomic_u64(OFF_WRITE_COUNTER).store(counter, Ordering::Release);
        Ok(counter)
    }

    /// Read the frame published as `counter` into `out`.
    ///
    /// Returns `None` when the slot was already reused (stale notification),
    /// was published by another generation, or the read was torn. In all of
    /// those cases the notification must be acknowledged but the pixels are
    /// dropped — a newer frame supersedes them.
    pub fn take(
        &self,
        counter: u64,
        generation: u64,
        out: &mut Vec<u8>,
    ) -> Option<ReadFrame> {
        if counter == 0 {
            return None;
        }
        let slot = (counter as usize) % self.slots;
        let meta = OFF_SLOT_TABLE + slot * SLOT_META_LEN;
        if self.atomic_u64(meta + SM_COUNTER).load(Ordering::Acquire) != counter {
            return None;
        }
        if self.atomic_u64(meta + SM_GENERATION).load(Ordering::Relaxed) != generation {
            return None;
        }
        let kind = FrameKind::from_u32(self.atomic_u32(meta + SM_KIND).load(Ordering::Relaxed))?;
        let hi = self.atomic_u64(meta + SM_TAB_HI).load(Ordering::Relaxed);
        let lo = self.atomic_u64(meta + SM_TAB_LO).load(Ordering::Relaxed);
        let mut bytes = [0u8; 16];
        bytes[0..8].copy_from_slice(&hi.to_be_bytes());
        bytes[8..16].copy_from_slice(&lo.to_be_bytes());
        let tab = TabId(uuid::Uuid::from_bytes(bytes));
        let x = self.atomic_u32(meta + SM_X).load(Ordering::Relaxed);
        let y = self.atomic_u32(meta + SM_Y).load(Ordering::Relaxed);
        let width = self.atomic_u32(meta + SM_W).load(Ordering::Relaxed);
        let height = self.atomic_u32(meta + SM_H).load(Ordering::Relaxed);
        let len = self.atomic_u32(meta + SM_LEN).load(Ordering::Relaxed) as usize;
        let sequence = self.atomic_u64(meta + SM_SEQ).load(Ordering::Relaxed);
        if len > self.cap {
            return None;
        }
        out.resize(len, 0);
        // SAFETY: the writer cannot reuse this slot until `read_counter` is
        // advanced below, and it is not advanced until the copy is complete.
        unsafe {
            std::ptr::copy_nonoverlapping(self.data_ptr(slot), out.as_mut_ptr(), len);
        }
        fence(Ordering::Acquire);
        if self.atomic_u64(meta + SM_COUNTER).load(Ordering::Acquire) != counter {
            // Torn read (protocol violation or a crashed writer mid-copy).
            return None;
        }
        self.atomic_u64(OFF_READ_COUNTER)
            .fetch_max(counter, Ordering::Release);
        Some(ReadFrame {
            kind,
            tab,
            x,
            y,
            width,
            height,
            len,
            sequence,
        })
    }

    fn data_ptr(&self, slot: usize) -> *mut u8 {
        // SAFETY: `slot < slots` and the mapping covers header + slots * cap.
        unsafe { self.base.add(SHM_HEADER_LEN + slot * self.cap) }
    }

    fn read_u32(&self, off: usize) -> u32 {
        debug_assert!(off + 4 <= self.len);
        unsafe { std::ptr::read_unaligned(self.base.add(off) as *const u32) }
    }

    fn write_u32(&self, off: usize, value: u32) {
        debug_assert!(off + 4 <= self.len);
        unsafe { std::ptr::write_unaligned(self.base.add(off) as *mut u32, value) }
    }

    fn read_u64(&self, off: usize) -> u64 {
        debug_assert!(off + 8 <= self.len);
        unsafe { std::ptr::read_unaligned(self.base.add(off) as *const u64) }
    }

    fn write_u64(&self, off: usize, value: u64) {
        debug_assert!(off + 8 <= self.len);
        unsafe { std::ptr::write_unaligned(self.base.add(off) as *mut u64, value) }
    }

    fn atomic_u64(&self, off: usize) -> &AtomicU64 {
        debug_assert!(off + 8 <= self.len);
        unsafe { &*(self.base.add(off) as *const AtomicU64) }
    }

    fn atomic_u32(&self, off: usize) -> &AtomicU32 {
        debug_assert!(off + 4 <= self.len);
        unsafe { &*(self.base.add(off) as *const AtomicU32) }
    }
}

impl Drop for FrameRing {
    fn drop(&mut self) {
        if !self.base.is_null() {
            unsafe {
                libc::munmap(self.base as *mut libc::c_void, self.len);
            }
            self.base = std::ptr::null_mut();
        }
        if let Some(name) = self.name.take() {
            unsafe {
                libc::shm_unlink(name.as_ptr());
            }
        }
    }
}

impl std::fmt::Debug for FrameRing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (w, r) = self.counters();
        f.debug_struct("FrameRing")
            .field("slots", &self.slots)
            .field("slot_capacity", &self.cap)
            .field("bytes", &self.len)
            .field("write", &w)
            .field("read", &r)
            .finish()
    }
}

/// Segment name for a content session. Kept under Darwin's 31-byte limit.
pub fn segment_name(browser_pid: u32, serial: u64) -> String {
    format!("/rb-fr-{browser_pid}-{serial}")
}
