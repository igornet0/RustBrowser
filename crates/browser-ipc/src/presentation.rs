//! Presentation-aware frame acknowledgement (P1.4).
//!
//! P1.3 sent `FrameAck` as soon as the Browser reader thread resolved a frame.
//! That bounds frames *in transport*, not frames *un-presented*: a slow egui
//! upload could fall behind while Content kept producing damage rects, and
//! `pending_rects` grew without bound.
//!
//! This tracker defers the ack until the UI actually applied the frame to its
//! texture. Content already keeps at most one frame in flight per tab, so with
//! a deferred ack there is at most one un-applied frame per tab — the queue is
//! bounded by construction. A watchdog expires a frame that the UI never
//! presents (hidden window, background tab) so Content cannot wait forever;
//! when the expired frame was a damage rect, it also asks for a full resync so
//! the un-applied change is not lost.

use browser_core::TabId;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How long an un-presented frame may hold the single in-flight slot before
/// the watchdog acks it. Content's own 500 ms expiry is the hard backstop.
pub const DEFAULT_ACK_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy)]
struct Pending {
    sequence: u64,
    rect: bool,
    since: Instant,
}

/// What the session must send on the wire in response to the tracker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentationAction {
    /// Release Content's single in-flight slot for this frame.
    Ack { tab: TabId, sequence: u64 },
    /// The UI missed a damage rect; ask for a full frame so the change is
    /// recovered instead of silently lost.
    RequestFull { tab: TabId },
}

/// Counters for logs and tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PresentationStats {
    pub resolved: u64,
    pub presented: u64,
    pub superseded: u64,
    pub timed_out: u64,
    pub resyncs: u64,
    pub discarded: u64,
}

/// Bounded, per-tab deferred-ack state. At most one entry per tab.
#[derive(Debug)]
pub struct PresentationTracker {
    pending: HashMap<TabId, Pending>,
    timeout: Duration,
    stats: PresentationStats,
}

impl Default for PresentationTracker {
    fn default() -> Self {
        Self::with_timeout(DEFAULT_ACK_TIMEOUT)
    }
}

impl PresentationTracker {
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            pending: HashMap::new(),
            timeout,
            stats: PresentationStats::default(),
        }
    }

    /// A frame was resolved into a UI payload. If an older frame for the same
    /// tab was still un-presented, it is superseded: return its ack so Content
    /// is not left waiting on a sequence the UI will never present.
    pub fn resolve(
        &mut self,
        tab: TabId,
        sequence: u64,
        rect: bool,
        now: Instant,
    ) -> Option<PresentationAction> {
        self.stats.resolved = self.stats.resolved.saturating_add(1);
        let superseded = self.pending.insert(
            tab,
            Pending {
                sequence,
                rect,
                since: now,
            },
        );
        superseded.map(|old| {
            self.stats.superseded = self.stats.superseded.saturating_add(1);
            PresentationAction::Ack {
                tab,
                sequence: old.sequence,
            }
        })
    }

    /// The UI applied the newest frame for `tab` to its texture. Returns the
    /// ack to send; a second call without a new frame is a no-op.
    pub fn presented(&mut self, tab: TabId) -> Option<PresentationAction> {
        let pending = self.pending.remove(&tab)?;
        self.stats.presented = self.stats.presented.saturating_add(1);
        Some(PresentationAction::Ack {
            tab,
            sequence: pending.sequence,
        })
    }

    /// The frame will never be presented (tab closed / view dropped). Ack it so
    /// Content can reuse the slot, but do not count it as presented.
    pub fn discard(&mut self, tab: TabId) -> Option<PresentationAction> {
        let pending = self.pending.remove(&tab)?;
        self.stats.discarded = self.stats.discarded.saturating_add(1);
        Some(PresentationAction::Ack {
            tab,
            sequence: pending.sequence,
        })
    }

    /// Ack frames the UI has held longer than the timeout. A timed-out rect
    /// also requests a full frame: the rect was never applied, so its pixels
    /// would otherwise be lost.
    pub fn expire(&mut self, now: Instant) -> Vec<PresentationAction> {
        let mut actions = Vec::new();
        let expired: Vec<TabId> = self
            .pending
            .iter()
            .filter(|(_, p)| now.saturating_duration_since(p.since) >= self.timeout)
            .map(|(tab, _)| *tab)
            .collect();
        for tab in expired {
            if let Some(pending) = self.pending.remove(&tab) {
                self.stats.timed_out = self.stats.timed_out.saturating_add(1);
                actions.push(PresentationAction::Ack {
                    tab,
                    sequence: pending.sequence,
                });
                if pending.rect {
                    self.stats.resyncs = self.stats.resyncs.saturating_add(1);
                    actions.push(PresentationAction::RequestFull { tab });
                }
            }
        }
        actions
    }

    pub fn pending_sequence(&self, tab: TabId) -> Option<u64> {
        self.pending.get(&tab).map(|p| p.sequence)
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn stats(&self) -> PresentationStats {
        self.stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn tab() -> TabId {
        TabId(Uuid::new_v4())
    }

    #[test]
    fn ack_only_after_presentation() {
        let mut t = PresentationTracker::default();
        let id = tab();
        let now = Instant::now();
        assert_eq!(t.resolve(id, 1, false, now), None);
        // Resolving does not ack or count as presented.
        assert_eq!(t.pending_count(), 1);
        assert_eq!(t.stats().presented, 0);
        assert_eq!(t.pending_sequence(id), Some(1));
    }

    #[test]
    fn presented_returns_sequence_once() {
        let mut t = PresentationTracker::default();
        let id = tab();
        let now = Instant::now();
        t.resolve(id, 7, false, now);
        assert_eq!(
            t.presented(id),
            Some(PresentationAction::Ack {
                tab: id,
                sequence: 7
            })
        );
        assert_eq!(t.presented(id), None);
        assert_eq!(t.pending_count(), 0);
        assert_eq!(t.stats().presented, 1);
    }

    #[test]
    fn newer_frame_supersedes_older() {
        let mut t = PresentationTracker::default();
        let id = tab();
        let now = Instant::now();
        assert_eq!(t.resolve(id, 1, true, now), None);
        assert_eq!(
            t.resolve(id, 2, false, now),
            Some(PresentationAction::Ack {
                tab: id,
                sequence: 1
            })
        );
        assert_eq!(t.pending_count(), 1, "still one frame per tab");
        assert_eq!(
            t.presented(id),
            Some(PresentationAction::Ack {
                tab: id,
                sequence: 2
            })
        );
    }

    #[test]
    fn timeout_acks_and_resyncs_rect() {
        let mut t = PresentationTracker::with_timeout(Duration::from_millis(100));
        let id = tab();
        let start = Instant::now();
        t.resolve(id, 5, true, start);
        // Before the deadline nothing is emitted.
        assert!(t.expire(start + Duration::from_millis(50)).is_empty());
        let actions = t.expire(start + Duration::from_millis(101));
        assert_eq!(
            actions,
            vec![
                PresentationAction::Ack {
                    tab: id,
                    sequence: 5
                },
                PresentationAction::RequestFull { tab: id },
            ]
        );
        assert_eq!(t.pending_count(), 0);
        assert_eq!(t.stats().timed_out, 1);
        assert_eq!(t.stats().resyncs, 1);
    }

    #[test]
    fn timeout_full_does_not_resync() {
        let mut t = PresentationTracker::with_timeout(Duration::from_millis(10));
        let id = tab();
        let start = Instant::now();
        t.resolve(id, 9, false, start);
        assert_eq!(
            t.expire(start + Duration::from_millis(11)),
            vec![PresentationAction::Ack {
                tab: id,
                sequence: 9
            }]
        );
        assert_eq!(t.stats().resyncs, 0);
    }

    #[test]
    fn discard_releases_without_counting_presentation() {
        let mut t = PresentationTracker::default();
        let id = tab();
        t.resolve(id, 3, false, Instant::now());
        assert_eq!(
            t.discard(id),
            Some(PresentationAction::Ack {
                tab: id,
                sequence: 3
            })
        );
        assert_eq!(t.discard(id), None);
        assert_eq!(t.stats().presented, 0);
        assert_eq!(t.stats().discarded, 1);
    }

    #[test]
    fn slow_ui_never_accumulates() {
        // Simulate a UI that presents every 50 ms while frames resolve every
        // 10 ms: the tracker must stay at one entry per tab.
        let mut t = PresentationTracker::with_timeout(Duration::from_millis(200));
        let id = tab();
        let start = Instant::now();
        let mut now = start;
        for seq in 1..=20 {
            t.resolve(id, seq, seq % 2 == 0, now);
            assert!(t.pending_count() <= 1);
            if seq % 5 == 0 {
                now += Duration::from_millis(50);
                t.presented(id);
            }
            now += Duration::from_millis(10);
        }
        assert!(t.pending_count() <= 1);
        assert!(t.stats().superseded > 0);
    }

    #[test]
    fn slow_ui_never_stalls_content() {
        // Model the Content loop: it may send a frame only when its single
        // in-flight slot is free. The UI presents slowly (every 80 ms), which
        // is inside the 250 ms watchdog, so Content must keep making progress
        // and must never be left waiting on a sequence the UI forgot.
        let mut t = PresentationTracker::default();
        let id = tab();
        let mut now = Instant::now();
        let mut in_flight: Option<u64> = None;
        let mut sent = 0u64;
        let mut last_present = now;
        for _ in 0..50 {
            // Content: emit a frame if the slot is free.
            if in_flight.is_none() {
                sent += 1;
                let seq = sent;
                in_flight = Some(seq);
                if let Some(PresentationAction::Ack { sequence, .. }) =
                    t.resolve(id, seq, true, now)
                {
                    // Superseded an older frame; Content's slot is the newest.
                    assert_ne!(sequence, seq);
                }
            }
            // UI: present every 80 ms.
            if now.saturating_duration_since(last_present) >= Duration::from_millis(80) {
                if let Some(PresentationAction::Ack { sequence, .. }) = t.presented(id) {
                    assert_eq!(in_flight, Some(sequence));
                    in_flight = None;
                }
                last_present = now;
            }
            // Watchdog: a stalled UI releases Content instead of blocking it.
            for action in t.expire(now) {
                if let PresentationAction::Ack { sequence, .. } = action {
                    if in_flight == Some(sequence) {
                        in_flight = None;
                    }
                }
            }
            now += Duration::from_millis(10);
        }
        assert!(sent > 1, "content made progress");
        assert!(t.stats().presented > 0);
        // At most one pending entry for the tab throughout.
        assert!(t.pending_count() <= 1);
    }
}
