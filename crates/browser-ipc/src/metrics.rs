//! Frame-pipeline metrics (P1.3).
//!
//! The frame path has five separable costs: Servo paint, GPU→CPU readback,
//! damage diff/extract, shared-memory publish, and browser-side consume/upload
//! plus presentation. [`FrameTimings`] travels with the `FrameReady`
//! notification (additive, `serde(default)`) so the browser can attribute an
//! end-to-end latency to each phase without a second IPC round-trip.
//!
//! All timestamps are Unix-epoch microseconds: Browser and Content are separate
//! processes, so a process-relative `Instant` cannot be compared across the
//! boundary. A wall-clock jump only distorts one sample; samples outside a sane
//! range are discarded by the consumer.
//!
//! Collection is always on (a few arithmetic ops and a bounded ring buffer per
//! frame). Reporting is log-based (`RUST_LOG=debug`) and exposed through
//! snapshots for the end-to-end tests.

use std::collections::VecDeque;
use std::fmt;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Samples retained per phase for percentiles. At 60 fps this is ~17 s of
/// history; the buffer is fixed, so metrics never grow with session length.
const SAMPLE_CAP: usize = 1024;

/// Wall-clock timestamp in microseconds since the Unix epoch.
pub fn unix_now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// Duration since `start` in whole microseconds, saturating at `u32::MAX`.
pub fn elapsed_us(start: Instant) -> u32 {
    start.elapsed().as_micros().min(u128::from(u32::MAX)) as u32
}

/// Per-frame phase timings. `captured_unix_us` is taken before `paint()`, so
/// `now - captured_unix_us` is the full capture→presentation latency.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FrameTimings {
    /// Unix-epoch microseconds at the start of capture (0 = not reported).
    #[serde(default)]
    pub captured_unix_us: u64,
    /// Servo `WebView::paint()` (render + WebRender scene build).
    #[serde(default)]
    pub paint_us: u32,
    /// `RenderingContext::read_to_image` (GPU→CPU copy).
    #[serde(default)]
    pub readback_us: u32,
    /// Damage detection + rect extraction (Content thread).
    #[serde(default)]
    pub diff_us: u32,
    /// `FrameRing::publish` (copy into the shared slot).
    #[serde(default)]
    pub publish_us: u32,
    /// `FrameReady` notification write (socket), or the whole frame write on the
    /// binary fallback.
    ///
    /// Measured **after** the notification is written, so the copy carried by
    /// that same `FrameReady` is always 0; Content logs the real value locally
    /// (the end-to-end latency on the Browser side already covers the write).
    #[serde(default)]
    pub notify_us: u32,
}

impl FrameTimings {
    /// Time spent inside the Content Process before the notification is sent.
    pub fn content_us(&self) -> u64 {
        u64::from(self.paint_us)
            + u64::from(self.readback_us)
            + u64::from(self.diff_us)
            + u64::from(self.publish_us)
            + u64::from(self.notify_us)
    }
}

/// Bounded latency histogram (count, mean, p50/p95/p99, max).
#[derive(Debug, Clone, Default)]
pub struct LatencyStats {
    samples: VecDeque<u64>,
    count: u64,
    total: u64,
    max: u64,
}

impl LatencyStats {
    pub fn record(&mut self, us: u64) {
        self.count = self.count.saturating_add(1);
        self.total = self.total.saturating_add(us);
        self.max = self.max.max(us);
        if self.samples.len() == SAMPLE_CAP {
            self.samples.pop_front();
        }
        self.samples.push_back(us);
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    pub fn mean_us(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.total as f64 / self.count as f64
        }
    }

    pub fn max_us(&self) -> u64 {
        self.max
    }

    fn percentile(&self, p: f64) -> u64 {
        if self.samples.is_empty() {
            return 0;
        }
        let mut sorted: Vec<u64> = self.samples.iter().copied().collect();
        sorted.sort_unstable();
        let idx = ((sorted.len() as f64 - 1.0) * p).floor() as usize;
        sorted[idx.min(sorted.len() - 1)]
    }

    pub fn p50_us(&self) -> u64 {
        self.percentile(0.50)
    }

    pub fn p95_us(&self) -> u64 {
        self.percentile(0.95)
    }

    pub fn p99_us(&self) -> u64 {
        self.percentile(0.99)
    }
}

/// Sliding 1-second frame-rate estimate.
#[derive(Debug, Clone)]
struct FpsWindow {
    window_started: Instant,
    window_frames: u64,
    fps: f64,
}

impl Default for FpsWindow {
    fn default() -> Self {
        Self {
            window_started: Instant::now(),
            window_frames: 0,
            fps: 0.0,
        }
    }
}

impl FpsWindow {
    fn note(&mut self) {
        self.window_frames = self.window_frames.saturating_add(1);
        let elapsed = self.window_started.elapsed();
        if elapsed >= std::time::Duration::from_secs(1) {
            self.fps = self.window_frames as f64 / elapsed.as_secs_f64();
            self.window_started = Instant::now();
            self.window_frames = 0;
        }
    }

    fn fps(&self) -> f64 {
        self.fps
    }
}

/// Browser-side transport metrics: notifications resolved from the ring, stale
/// slots, consume (copy-out) time and end-to-end capture→resolve time.
#[derive(Debug, Clone, Default)]
pub struct FrameMetrics {
    resolved: u64,
    stale: u64,
    mismatched: u64,
    consume_us: LatencyStats,
    end_to_end_us: LatencyStats,
    fps: FpsWindow,
}

impl FrameMetrics {
    /// Record a frame that reached the UI queue.
    ///
    /// `consume_us` is `None` on the binary fallback (the reader thread owns
    /// decoding); `end_to_end_us` is `None` when the peer did not send a
    /// capture timestamp (older content build / binary frames).
    pub fn note_resolved(&mut self, consume_us: Option<u64>, end_to_end_us: Option<u64>) {
        self.resolved = self.resolved.saturating_add(1);
        if let Some(us) = consume_us {
            self.consume_us.record(us);
        }
        if let Some(us) = end_to_end_us {
            self.end_to_end_us.record(us);
        }
        self.fps.note();
    }

    /// Notification arrived but the slot had been reused or torn.
    pub fn note_stale(&mut self) {
        self.stale = self.stale.saturating_add(1);
    }

    /// Notification metadata did not match the slot (protocol violation).
    pub fn note_mismatched(&mut self) {
        self.mismatched = self.mismatched.saturating_add(1);
    }

    /// Frames delivered to the UI queue so far (cheap; no percentile sorting).
    pub fn resolved_count(&self) -> u64 {
        self.resolved
    }

    /// Clear all samples (used between benchmark phases).
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn snapshot(&self) -> FrameMetricsSnapshot {
        FrameMetricsSnapshot {
            resolved: self.resolved,
            stale: self.stale,
            mismatched: self.mismatched,
            fps: self.fps.fps(),
            consume_p50_us: self.consume_us.p50_us(),
            consume_p95_us: self.consume_us.p95_us(),
            consume_max_us: self.consume_us.max_us(),
            e2e_p50_us: self.end_to_end_us.p50_us(),
            e2e_p95_us: self.end_to_end_us.p95_us(),
            e2e_max_us: self.end_to_end_us.max_us(),
            e2e_samples: self.end_to_end_us.count(),
        }
    }
}

/// Copyable transport metrics for logging and tests.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FrameMetricsSnapshot {
    pub resolved: u64,
    pub stale: u64,
    pub mismatched: u64,
    pub fps: f64,
    pub consume_p50_us: u64,
    pub consume_p95_us: u64,
    pub consume_max_us: u64,
    pub e2e_p50_us: u64,
    pub e2e_p95_us: u64,
    pub e2e_max_us: u64,
    pub e2e_samples: u64,
}

impl fmt::Display for FrameMetricsSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "resolved={} fps={:.1} stale={} mismatch={} consume p50/p95/max={}/{}/{}us e2e p50/p95/max={}/{}/{}us (n={})",
            self.resolved,
            self.fps,
            self.stale,
            self.mismatched,
            self.consume_p50_us,
            self.consume_p95_us,
            self.consume_max_us,
            self.e2e_p50_us,
            self.e2e_p95_us,
            self.e2e_max_us,
            self.e2e_samples,
        )
    }
}

/// UI-side metrics: texture upload time, capture→upload ("presentation") time,
/// and full frames superseded before the UI painted them.
#[derive(Debug, Clone, Default)]
pub struct UiMetrics {
    uploads: u64,
    partial_uploads: u64,
    dropped: u64,
    upload_us: LatencyStats,
    present_us: LatencyStats,
    fps: FpsWindow,
}

impl UiMetrics {
    /// A full-frame texture upload (counts toward the UI frame rate).
    pub fn note_upload(&mut self, upload_us: u64, present_us: Option<u64>) {
        self.uploads = self.uploads.saturating_add(1);
        self.upload_us.record(upload_us);
        if let Some(us) = present_us {
            self.present_us.record(us);
        }
        self.fps.note();
    }

    /// A damage-rect upload. It costs texture time but is not a frame, so it
    /// must not inflate the UI frame rate.
    pub fn note_partial_upload(&mut self, upload_us: u64, present_us: Option<u64>) {
        self.partial_uploads = self.partial_uploads.saturating_add(1);
        self.upload_us.record(upload_us);
        if let Some(us) = present_us {
            self.present_us.record(us);
        }
    }

    /// A newer full frame replaced one the UI never uploaded.
    pub fn note_dropped(&mut self) {
        self.dropped = self.dropped.saturating_add(1);
    }

    pub fn snapshot(&self) -> UiMetricsSnapshot {
        UiMetricsSnapshot {
            uploads: self.uploads,
            partial_uploads: self.partial_uploads,
            dropped: self.dropped,
            fps: self.fps.fps(),
            upload_p50_us: self.upload_us.p50_us(),
            upload_p95_us: self.upload_us.p95_us(),
            present_p50_us: self.present_us.p50_us(),
            present_p95_us: self.present_us.p95_us(),
            present_samples: self.present_us.count(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct UiMetricsSnapshot {
    pub uploads: u64,
    pub partial_uploads: u64,
    pub dropped: u64,
    pub fps: f64,
    pub upload_p50_us: u64,
    pub upload_p95_us: u64,
    pub present_p50_us: u64,
    pub present_p95_us: u64,
    pub present_samples: u64,
}

impl fmt::Display for UiMetricsSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "uploads={} partial={} fps={:.1} dropped={} upload p50/p95={}/{}us present p50/p95={}/{}us (n={})",
            self.uploads,
            self.partial_uploads,
            self.fps,
            self.dropped,
            self.upload_p50_us,
            self.upload_p95_us,
            self.present_p50_us,
            self.present_p95_us,
            self.present_samples,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_and_cap() {
        let mut stats = LatencyStats::default();
        for i in 1..=2000u64 {
            stats.record(i);
        }
        assert_eq!(stats.count(), 2000);
        // Percentiles are over the retained window (977..=2000).
        assert_eq!(stats.p50_us(), 1488);
        assert_eq!(stats.p95_us(), 1948);
        assert_eq!(stats.p99_us(), 1989);
        assert_eq!(stats.max_us(), 2000);
        // Samples are capped, totals are not.
        assert_eq!(stats.samples.len(), SAMPLE_CAP);
        assert!((stats.mean_us() - 1000.5).abs() < 1e-9);
    }

    #[test]
    fn frame_metrics_counts_stale_and_e2e() {
        let mut m = FrameMetrics::default();
        m.note_resolved(Some(120), Some(8_000));
        m.note_resolved(None, None);
        m.note_stale();
        m.note_mismatched();
        let s = m.snapshot();
        assert_eq!(s.resolved, 2);
        assert_eq!(s.stale, 1);
        assert_eq!(s.mismatched, 1);
        assert_eq!(s.e2e_samples, 1);
        assert_eq!(s.e2e_p50_us, 8_000);
        assert_eq!(s.consume_p50_us, 120);
    }

    #[test]
    fn ui_metrics_track_drops_and_presentation() {
        let mut m = UiMetrics::default();
        m.note_upload(300, Some(9_000));
        m.note_partial_upload(100, Some(8_500));
        m.note_dropped();
        let s = m.snapshot();
        assert_eq!(s.uploads, 1);
        assert_eq!(s.partial_uploads, 1);
        assert_eq!(s.dropped, 1);
        // Both upload kinds contribute to the upload histogram.
        assert_eq!(s.upload_p50_us, 100);
        assert_eq!(s.present_p50_us, 8_500);
    }

    #[test]
    fn timings_content_total() {
        let t = FrameTimings {
            paint_us: 1,
            readback_us: 2,
            diff_us: 3,
            publish_us: 4,
            notify_us: 5,
            ..Default::default()
        };
        assert_eq!(t.content_us(), 15);
    }
}
