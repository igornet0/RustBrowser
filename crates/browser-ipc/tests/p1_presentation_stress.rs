//! Deterministic presentation-backpressure stress model (P1.4).
//!
//! The GUI cannot run in the agent session, so this models the Content
//! single-in-flight loop, the real [`PresentationTracker`], a lossy and
//! reordering wire, and a slow / hidden UI. It asserts the invariants P1.4
//! depends on:
//!
//! * at most one un-presented frame per tab (bounded state),
//! * at most `MAX_PENDING_RECTS` queued damage rects per tab,
//! * forward progress when the UI is slower than Content (no deadlock),
//! * no lost change after a quiet convergence phase (UI texture == page).
//!
//! It is a model, not the production code: `content_runtime` and
//! `page_backend` own the real loops, but both are private and need Servo.
//! The tracker and the bounded-rect helper are the real implementation.
//!
//! ```text
//! cargo test -p browser-ipc --test p1_presentation_stress -- --nocapture
//! ```

use browser_core::TabId;
use browser_ipc::{
    queue_rect_bounded, PresentationAction, PresentationTracker, MAX_PENDING_RECTS,
};
use std::time::{Duration, Instant};
use uuid::Uuid;

const W: usize = 16;
const H: usize = 16;
const TABS: usize = 2;
const CONTENT_EXPIRY_US: u64 = 500_000;

fn lcg(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *state >> 33
}

fn blank() -> Vec<u8> {
    vec![0u8; W * H * 4]
}

/// Change a random horizontal band, like a small animation/scroll.
fn mutate(page: &mut [u8], seed: u64) {
    let y0 = (seed as usize) % H;
    let h = 1 + (seed as usize / 7) % 4;
    for y in y0..(y0 + h).min(H) {
        for x in 0..W {
            let i = (y * W + x) * 4;
            page[i] = seed as u8;
            page[i + 1] = (seed >> 8) as u8;
        }
    }
}

/// Bounding box of changed bytes, or `None` when identical.
fn diff(prev: &[u8], cur: &[u8]) -> Option<(usize, usize, usize, usize)> {
    let mut min_x = W;
    let mut min_y = H;
    let mut max_x = 0;
    let mut max_y = 0;
    let mut changed = false;
    for y in 0..H {
        for x in 0..W {
            let i = (y * W + x) * 4;
            if prev[i..i + 4] != cur[i..i + 4] {
                changed = true;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    changed.then(|| (min_x, min_y, max_x - min_x + 1, max_y - min_y + 1))
}

fn extract(cur: &[u8], x: usize, y: usize, w: usize, h: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(w * h * 4);
    for row in y..y + h {
        let start = (row * W + x) * 4;
        out.extend_from_slice(&cur[start..start + w * 4]);
    }
    out
}

fn apply_rect(tex: &mut [u8], x: usize, y: usize, w: usize, h: usize, data: &[u8]) {
    for row in 0..h {
        let dst = ((y + row) * W + x) * 4;
        let src = row * w * 4;
        tex[dst..dst + w * 4].copy_from_slice(&data[src..src + w * 4]);
    }
}

#[derive(Clone)]
enum Update {
    Full(Vec<u8>),
    Rect {
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        data: Vec<u8>,
    },
}

impl Update {
    fn is_rect(&self) -> bool {
        matches!(self, Self::Rect { .. })
    }
}

#[derive(Clone)]
enum Event {
    Frame {
        tab: usize,
        seq: u64,
        update: Update,
        at: u64,
    },
    Ack {
        tab: usize,
        seq: u64,
        at: u64,
    },
    RequestFull {
        tab: usize,
        at: u64,
    },
}

struct Content {
    page: [Vec<u8>; TABS],
    /// Single damage baseline, like `content_runtime::prev_frame`.
    prev: Option<(usize, Vec<u8>)>,
    in_flight: Option<(usize, u64, u64)>,
    seq: u64,
    dirty: [bool; TABS],
    focused: usize,
}

struct Ui {
    tex: [Option<Vec<u8>>; TABS],
    full: [Option<(u64, Vec<u8>)>; TABS],
    rects: [Vec<(usize, usize, usize, usize, Vec<u8>)>; TABS],
    version: [u64; TABS],
    applied: [u64; TABS],
    last_present: u64,
    period: u64,
    hidden: bool,
}

struct Sim {
    tracker: PresentationTracker,
    base: Instant,
    now: u64,
    rng: u64,
    tabs: [TabId; TABS],
    content: Content,
    ui: Ui,
    wire: Vec<Event>,
    sent: u64,
    presented: u64,
    lost_frames: u64,
    lost_acks: u64,
    resyncs: u64,
}

impl Sim {
    fn new(seed: u64) -> Self {
        Self {
            tracker: PresentationTracker::default(),
            base: Instant::now(),
            now: 0,
            rng: seed,
            tabs: [TabId(Uuid::new_v4()), TabId(Uuid::new_v4())],
            content: Content {
                page: [blank(), blank()],
                prev: None,
                in_flight: None,
                seq: 0,
                dirty: [true, true],
                focused: 0,
            },
            ui: Ui {
                tex: [None, None],
                full: [None, None],
                rects: [Vec::new(), Vec::new()],
                version: [0, 0],
                applied: [0, 0],
                last_present: 0,
                period: 33_000,
                hidden: false,
            },
            wire: Vec::new(),
            sent: 0,
            presented: 0,
            lost_frames: 0,
            lost_acks: 0,
            resyncs: 0,
        }
    }

    fn instant(&self, us: u64) -> Instant {
        self.base + Duration::from_micros(us)
    }

    fn next(&mut self) -> u64 {
        lcg(&mut self.rng)
    }

    fn tab_index(&self, tab: TabId) -> usize {
        self.tabs.iter().position(|t| *t == tab).unwrap()
    }

    fn classify(&mut self, tab: usize) -> Option<Update> {
        let page = &self.content.page[tab];
        let prev = self.content.prev.take();
        match prev {
            Some((ptab, prev)) if ptab == tab && prev.len() == page.len() => match diff(&prev, page) {
                None => {
                    self.content.prev = Some((tab, page.clone()));
                    None
                }
                Some((x, y, w, h)) if w * h < (W * H) / 2 => {
                    let data = extract(page, x, y, w, h);
                    self.content.prev = Some((tab, page.clone()));
                    Some(Update::Rect { x, y, w, h, data })
                }
                Some(_) => {
                    self.content.prev = Some((tab, page.clone()));
                    Some(Update::Full(page.clone()))
                }
            },
            _ => {
                self.content.prev = Some((tab, page.clone()));
                Some(Update::Full(page.clone()))
            }
        }
    }

    fn content_tick(&mut self, drop_frame: bool) {
        // Content's own hard backstop: a lost ack/frame must not freeze it.
        if let Some((_, _, at)) = self.content.in_flight {
            if self.now.saturating_sub(at) >= CONTENT_EXPIRY_US {
                self.content.in_flight = None;
            }
        }
        if self.content.in_flight.is_some() {
            return;
        }
        let tab = self.content.focused;
        if !self.content.dirty[tab] {
            return;
        }
        let Some(update) = self.classify(tab) else {
            self.content.dirty[tab] = false;
            return;
        };
        self.content.seq += 1;
        let seq = self.content.seq;
        self.content.in_flight = Some((tab, seq, self.now));
        self.content.dirty[tab] = false;
        self.sent += 1;
        let at = self.now + 1_000 + self.next() % 40_000;
        if drop_frame {
            // Lost notify: Content believes it sent; only its 500 ms expiry
            // releases the slot.
            self.lost_frames += 1;
        } else {
            self.wire.push(Event::Frame {
                tab,
                seq,
                update,
                at,
            });
        }
    }

    fn schedule_ack(&mut self, tab: usize, seq: u64, drop: bool) {
        if drop {
            self.lost_acks += 1;
        } else {
            let at = self.now + 1_000 + self.next() % 20_000;
            self.wire.push(Event::Ack { tab, seq, at });
        }
    }

    fn deliver(&mut self, drop_ack: bool) {
        let now = self.now;
        let mut due = Vec::new();
        let mut keep = Vec::new();
        for event in self.wire.drain(..) {
            let at = match &event {
                Event::Frame { at, .. } | Event::Ack { at, .. } | Event::RequestFull { at, .. } => *at,
            };
            if at <= now {
                due.push(event);
            } else {
                keep.push(event);
            }
        }
        self.wire = keep;
        // Frames stay in send order: the reader/`InboundOrder` drops stale
        // sequence numbers. ACKs already arrive out of order because each one
        // gets an independent delay, which is the reordering we want to model.
        for event in due {
            self.apply_event(event, drop_ack);
        }
    }

    fn apply_event(&mut self, event: Event, drop_ack: bool) {
        match event {
            Event::Frame { tab, seq, update, .. } => {
                let rect = update.is_rect();
                if let Some(PresentationAction::Ack { tab: t, sequence }) =
                    self.tracker
                        .resolve(self.tabs[tab], seq, rect, self.instant(self.now))
                {
                    self.schedule_ack(self.tab_index(t), sequence, drop_ack);
                }
                match update {
                    Update::Full(data) => {
                        self.ui.version[tab] += 1;
                        self.ui.full[tab] = Some((self.ui.version[tab], data));
                        self.ui.rects[tab].clear();
                    }
                    Update::Rect { x, y, w, h, data } => {
                        let overflow = queue_rect_bounded(
                            &mut self.ui.rects[tab],
                            (x, y, w, h, data),
                            MAX_PENDING_RECTS,
                        );
                        if overflow {
                            // Mirror page_backend: release the slot, then ask
                            // for a full frame.
                            if let Some(PresentationAction::Ack { tab: t, sequence }) =
                                self.tracker.discard(self.tabs[tab])
                            {
                                self.schedule_ack(self.tab_index(t), sequence, drop_ack);
                            }
                            self.resyncs += 1;
                            self.wire.push(Event::RequestFull {
                                tab,
                                at: self.now,
                            });
                        }
                    }
                }
            }
            Event::Ack { tab, seq, .. } => {
                if let Some((pending_tab, pending_seq, _)) = self.content.in_flight {
                    if pending_tab == tab && pending_seq == seq {
                        self.content.in_flight = None;
                    }
                }
            }
            Event::RequestFull { tab, .. } => {
                // Content drops its damage baseline for the next capture.
                self.content.prev = None;
                self.content.dirty[tab] = true;
            }
        }
    }

    fn ui_tick(&mut self, drop_ack: bool) {
        if self.ui.hidden || self.now < self.ui.last_present + self.ui.period {
            return;
        }
        self.ui.last_present = self.now;
        let tab = self.content.focused;
        let mut applied = false;
        if self.ui.full[tab]
            .as_ref()
            .is_some_and(|(v, _)| *v > self.ui.applied[tab])
        {
            let (v, data) = self.ui.full[tab].take().unwrap();
            self.ui.tex[tab] = Some(data);
            self.ui.applied[tab] = v;
            applied = true;
        } else if self.ui.applied[tab] == self.ui.version[tab] {
            let mut rects = std::mem::take(&mut self.ui.rects[tab]);
            if !rects.is_empty() {
                let tex = self.ui.tex[tab]
                    .as_mut()
                    .expect("a rect can only apply on a full base");
                for (x, y, w, h, data) in rects.drain(..) {
                    apply_rect(tex, x, y, w, h, &data);
                }
                applied = true;
            }
            self.ui.rects[tab] = rects;
        }
        if applied {
            if let Some(PresentationAction::Ack { tab: t, sequence }) =
                self.tracker.presented(self.tabs[tab])
            {
                self.presented += 1;
                self.schedule_ack(self.tab_index(t), sequence, drop_ack);
            }
        }
    }

    fn watchdog(&mut self) {
        let actions = self.tracker.expire(self.instant(self.now));
        for action in actions {
            match action {
                PresentationAction::Ack { tab, sequence } => {
                    self.schedule_ack(self.tab_index(tab), sequence, false);
                }
                PresentationAction::RequestFull { tab } => {
                    self.resyncs += 1;
                    self.wire.push(Event::RequestFull {
                        tab: self.tab_index(tab),
                        at: self.now,
                    });
                }
            }
        }
    }

    fn invariants(&self) {
        assert!(
            self.tracker.pending_count() <= TABS,
            "more pending frames than tabs"
        );
        for (t, rects) in self.ui.rects.iter().enumerate() {
            assert!(
                rects.len() <= MAX_PENDING_RECTS,
                "tab {t} rect queue grew to {}",
                rects.len()
            );
        }
    }

    fn random_step(&mut self) {
        // Animation/scroll.
        if self.next() % 7 == 0 {
            let t = (self.next() as usize) % TABS;
            let seed = self.next();
            mutate(&mut self.content.page[t], seed);
            self.content.dirty[t] = true;
        }
        // Tab switch.
        if self.next() % 400 == 0 {
            self.content.focused = (self.content.focused + 1) % TABS;
            self.content.dirty[self.content.focused] = true;
        }
        // Layout change / resize: content must emit a full frame.
        if self.next() % 900 == 0 {
            let t = self.content.focused;
            let seed = self.next();
            for (i, b) in self.content.page[t].iter_mut().enumerate() {
                *b = (seed.wrapping_add(i as u64) & 0xff) as u8;
            }
            self.content.prev = None;
            self.content.dirty[t] = true;
        }
        // Hide/show the window.
        if self.next() % 1_500 == 0 {
            self.ui.hidden = !self.ui.hidden;
        }
        // Jitter the UI paint period between 5 ms and 125 ms.
        if self.next() % 100 == 0 {
            self.ui.period = 5_000 + self.next() % 120_000;
        }
    }

    fn step(&mut self, drop_frame: bool, drop_ack: bool) {
        self.content_tick(drop_frame);
        self.deliver(drop_ack);
        self.watchdog();
        self.ui_tick(drop_ack);
        self.invariants();
        self.now += 1_000;
    }

    /// Stop the chaos, present every tab at full speed and require the texture
    /// to match the page exactly.
    fn converge(&mut self) {
        self.ui.hidden = false;
        self.ui.period = 1_000;
        for t in 0..TABS {
            self.content.focused = t;
            self.content.prev = None;
            self.content.dirty[t] = true;
            let mut converged = false;
            for _ in 0..30_000 {
                self.step(false, false);
                if self.content.in_flight.is_none()
                    && self.tracker.pending_count() == 0
                    && self.ui.tex[t].as_deref() == Some(&self.content.page[t][..])
                {
                    converged = true;
                    break;
                }
            }
            assert!(
                converged,
                "tab {t} did not converge (sent={}, presented={}, resyncs={})",
                self.sent, self.presented, self.resyncs
            );
            assert_eq!(
                self.ui.tex[t].as_deref(),
                Some(&self.content.page[t][..]),
                "tab {t} lost a change"
            );
        }
    }
}

#[test]
fn lossy_reordering_slow_ui_converges_without_growth() {
    for seed in [1u64, 0xDEAD_BEEF, 42, 7, 0x1234_5678] {
        let mut sim = Sim::new(seed);
        // 20 s of simulated chaos at 1 ms ticks.
        for _ in 0..20_000 {
            sim.random_step();
            // 4 % of frames and 8 % of acks are lost on the wire.
            let drop_frame = sim.next() % 25 == 0;
            let drop_ack = sim.next() % 12 == 0;
            sim.step(drop_frame, drop_ack);
        }
        assert!(sim.sent > 10, "content made progress (seed {seed})");
        assert!(
            sim.presented > 0,
            "the UI presented at least one frame (seed {seed})"
        );
        assert!(
            sim.lost_frames + sim.lost_acks > 0,
            "the run exercised loss (seed {seed})"
        );
        sim.converge();
        eprintln!(
            "seed={seed:#x} sent={} presented={} lost_frames={} lost_acks={} resyncs={} superseded={} timed_out={}",
            sim.sent,
            sim.presented,
            sim.lost_frames,
            sim.lost_acks,
            sim.resyncs,
            sim.tracker.stats().superseded,
            sim.tracker.stats().timed_out,
        );
    }
}

#[test]
fn hidden_window_does_not_deadlock_or_grow() {
    let mut sim = Sim::new(99);
    sim.ui.hidden = true;
    // 10 s hidden: no paint, so the watchdog is the only release path.
    for _ in 0..10_000 {
        sim.random_step();
        sim.ui.hidden = true;
        sim.step(false, false);
    }
    assert!(sim.tracker.stats().timed_out > 0, "watchdog fired");
    // Advance the watchdog past every pending deadline directly: stepping
    // would let `RequestFull` re-dirty the tab and start a new frame.
    let actions = sim.tracker.expire(sim.instant(sim.now + 300_000));
    assert!(!actions.is_empty(), "watchdog emitted actions");
    assert_eq!(sim.tracker.pending_count(), 0, "watchdog drained pending");
    // Show the window again and converge.
    sim.converge();
}
