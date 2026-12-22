//! TOC: Tick (was the last frame slower than its size explains?) · Bitrate (encoder
//! rate that follows the link: cut when frames cannot leave, climb back, probe above
//! a rate that failed only rarely) · tests with a simulated bursty Wi-Fi link.
use std::time::{Duration, Instant};

/// A decision needs both: four ticks of a 15 FPS stream say nothing about the link.
const WINDOW: Duration = Duration::from_millis(250);
const WINDOW_TICKS: u32 = 15;
/// Share of due pictures that found the previous one still leaving. A collapse
/// shows within one window; a rate slightly above the link leaks a few frames in
/// each, which only the longer count can tell from an occasional large frame.
const HEAVY: f64 = 0.3;
const HEAVY_CUT: f64 = 0.7;
const LEAK: f64 = 0.04;
const LEAK_TICKS: u32 = 60;
const LEAK_CUT: f64 = 0.85;
const CLIMB_EVERY: Duration = Duration::from_millis(500);
const CLIMB: f64 = 1.05;
/// Another device's download congests Wi-Fi in bursts seconds apart. Climbing
/// straight back between them would turn every burst into a new freeze.
const PATIENCE: Duration = Duration::from_secs(10);
const PATIENCE_MAX: Duration = Duration::from_secs(40);

/// What one capture tick could do with the newest picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tick {
    /// Nothing worth sending.
    Idle,
    Sent,
    /// The previous frame is still leaving, but no slower than its size explains.
    Late,
    /// The link carries less than the current rate.
    Blocked,
}
impl Tick {
    /// Page changes and keyframes are many times the average picture and keep a
    /// good link busy for a while, so a frame only counts as stuck once it waited
    /// most of the time its own size takes at the current rate. The writer thread
    /// itself needs a moment too, hence the quarter interval.
    pub fn of(due: bool, busy: Option<Leaving>, kbps: u32, fps: u32) -> Self {
        let Some(frame) = busy.filter(|_| due) else {
            return if due { Self::Sent } else { Self::Idle };
        };
        let expected = frame.bytes as f64 * 8.0 / (kbps.max(1) as f64 * 1000.0);
        let allowed = (expected * 0.75).max(0.25 / fps.max(1) as f64);
        if frame.waited.as_secs_f64() < allowed {
            Self::Late
        } else {
            Self::Blocked
        }
    }
}
/// The oldest frame that has not been handed to the network completely.
#[derive(Clone, Copy, Debug)]
pub struct Leaving {
    pub waited: Duration,
    pub bytes: usize,
}

#[derive(Clone, Copy, Default)]
struct Count {
    due: u32,
    blocked: u32,
    /// Separate frames that got stuck.
    stuck: u32,
}
impl Count {
    fn add(&mut self, tick: Tick, last: Tick) {
        self.due += (tick != Tick::Idle) as u32;
        self.blocked += (tick == Tick::Blocked) as u32;
        self.stuck += (tick == Tick::Blocked && last != Tick::Blocked) as u32;
    }
    fn share(&self) -> f64 {
        self.blocked as f64 / self.due.max(1) as f64
    }
}

/// A fixed rate turned every Wi-Fi slowdown into missing frames: the capture loop
/// skips pictures while one is on the wire. Smaller pictures keep the frame rate.
pub struct Bitrate {
    ceiling: f64,
    floor: f64,
    current: f64,
    applied: u32,
    window: Instant,
    recent: Count,
    long: Count,
    last: Tick,
    /// Nothing has been sent since the last cut, so its effect is still unknown.
    untested: bool,
    climb_at: Instant,
    /// A rate the link is believed to carry, not exceeded until this time.
    knee: Option<(f64, Instant)>,
    patience: Duration,
}
impl Bitrate {
    pub fn new(kbps: u32, now: Instant) -> Self {
        let ceiling = kbps as f64;
        Self {
            ceiling,
            floor: (ceiling / 6.0).clamp(2_000.0, 8_000.0).min(ceiling),
            current: ceiling,
            applied: kbps,
            window: now,
            recent: Count::default(),
            long: Count::default(),
            last: Tick::Idle,
            untested: false,
            climb_at: now,
            knee: None,
            patience: PATIENCE,
        }
    }
    /// Called once per capture tick. Some(kbps) is a new rate for the encoder.
    pub fn observe(&mut self, tick: Tick, now: Instant) -> Option<u32> {
        if self.untested {
            // One stuck frame would otherwise be punished again in every window.
            if tick == Tick::Sent {
                self.untested = false;
                self.window = now;
                self.recent = Count::default();
                self.long = Count::default();
            }
        } else {
            self.recent.add(tick, self.last);
            self.long.add(tick, self.last);
            if self.recent.due >= WINDOW_TICKS
                && now.saturating_duration_since(self.window) >= WINDOW
            {
                self.judge(now);
            }
        }
        self.last = tick;
        if !self.untested && now >= self.climb_at && self.current < self.ceiling {
            self.climb(now);
        }
        let kbps = self.current.round() as u32;
        (kbps != self.applied).then(|| {
            self.applied = kbps;
            kbps
        })
    }
    fn judge(&mut self, now: Instant) {
        let (recent, long) = (self.recent, self.long);
        self.window = now;
        self.recent = Count::default();
        // One stuck frame is a hiccup unless nothing left for the whole window.
        let several = recent.stuck >= 2 || recent.blocked == recent.due;
        if several && recent.share() >= HEAVY {
            self.cut(HEAVY_CUT, now);
        } else if long.due >= LEAK_TICKS {
            self.long = Count::default();
            if long.stuck >= 3 && long.share() >= LEAK {
                self.cut(LEAK_CUT, now);
            }
        }
    }
    fn cut(&mut self, by: f64, now: Instant) {
        // Failing after the wait means the probe above the knee came too early.
        if self.knee.is_some_and(|(_, until)| now >= until) {
            self.patience = (self.patience * 2).min(PATIENCE_MAX);
        }
        self.knee = Some((self.current * LEAK_CUT, now + self.patience));
        self.current = (self.current * by).max(self.floor);
        self.climb_at = now + CLIMB_EVERY;
        self.untested = true;
    }
    fn climb(&mut self, now: Instant) {
        let limit = match self.knee {
            Some((rate, until)) if now < until => rate.max(self.floor),
            _ => self.ceiling,
        };
        self.current = (self.current * CLIMB).min(limit).max(self.current);
        self.climb_at = now + CLIMB_EVERY;
        if self.current >= self.ceiling {
            self.knee = None;
            self.patience = PATIENCE;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sender over a link with a 64 KiB send buffer, like the real outbox.
    struct Link {
        now: Instant,
        start: Instant,
        fps: u32,
        queued: f64,
        frame: (Instant, usize),
        rate: Bitrate,
        kbps: u32,
        adaptive: bool,
        cuts: u32,
    }
    impl Link {
        fn new(adaptive: bool, fps: u32) -> Self {
            let now = Instant::now();
            Self {
                now,
                start: now,
                fps,
                queued: 0.0,
                frame: (now, 0),
                rate: Bitrate::new(15_000, now),
                kbps: 15_000,
                adaptive,
                cuts: 0,
            }
        }
        /// `capacity` is the link in kbps at a time; `picture` the size of the
        /// picture at a tick relative to the average, None for an unchanged screen.
        /// Returns the share of due pictures sent and the longest run without one.
        fn play(
            &mut self,
            seconds: u32,
            capacity: impl Fn(f64) -> f64,
            picture: impl Fn(u32) -> Option<f64>,
        ) -> (f64, Duration) {
            let interval = Duration::from_secs(1) / self.fps;
            let (mut due, mut sent, mut gap, mut worst) = (0, 0, 0, 0);
            for i in 0..seconds * self.fps {
                let t = (self.now - self.start).as_secs_f64();
                self.queued = (self.queued - capacity(t) * 125.0 / self.fps as f64).max(0.0);
                let busy = (self.queued > 65_536.0).then(|| Leaving {
                    waited: self.now - self.frame.0,
                    bytes: self.frame.1,
                });
                let size = picture(i);
                if let Some(size) = size {
                    due += 1;
                    gap += 1;
                    if busy.is_none() {
                        let bytes = size * self.kbps as f64 * 125.0 / self.fps as f64;
                        self.queued += bytes;
                        self.frame = (self.now, bytes as usize);
                        sent += 1;
                        gap = 0;
                    }
                }
                worst = worst.max(gap);
                let tick = Tick::of(size.is_some(), busy, self.kbps, self.fps);
                let change = self.rate.observe(tick, self.now);
                if let (true, Some(kbps)) = (self.adaptive, change) {
                    self.cuts += (kbps < self.kbps) as u32;
                    self.kbps = kbps;
                }
                self.now += interval;
            }
            (sent as f64 / due as f64, interval * worst)
        }
        fn run(&mut self, seconds: u32, capacity: impl Fn(f64) -> f64) -> (f64, Duration) {
            self.play(seconds, capacity, |_| Some(1.0))
        }
    }
    /// Measured on the real link: about 1.8 s of every 3.5 s left ~4 Mbps.
    fn bursts(t: f64) -> f64 {
        if t % 3.5 < 1.8 {
            4_000.0
        } else {
            25_000.0
        }
    }

    #[test]
    fn a_fixed_rate_loses_frames_in_bursts_and_an_adaptive_one_does_not() {
        let (fixed, _) = Link::new(false, 60).run(40, bursts);
        assert!(fixed < 0.75, "the simulated link must reproduce the freeze: {fixed}");
        let mut link = Link::new(true, 60);
        let (first, _) = link.run(4, bursts);
        assert!(first > 0.75, "the first burst was handled too slowly: {first}");
        link.run(10, bursts);
        let (sent, gap) = link.run(60, bursts);
        assert!(sent > 0.98, "adaptive stream sent {sent}");
        assert!(gap < Duration::from_millis(100), "longest gap {gap:?}");
    }

    #[test]
    fn a_rate_that_keeps_failing_is_retried_rarely() {
        let mut link = Link::new(true, 60);
        link.run(60, bursts);
        link.cuts = 0;
        link.run(120, bursts);
        assert!(link.cuts <= 6, "{} cuts in two minutes", link.cuts);
    }

    #[test]
    fn full_quality_returns_after_the_congestion_ends() {
        let mut link = Link::new(true, 60);
        link.run(30, bursts);
        assert!(link.rate.current < link.rate.ceiling);
        link.run(75, |_| 25_000.0);
        assert_eq!(link.kbps, 15_000);
    }

    #[test]
    fn a_link_just_below_the_rate_is_noticed_at_every_frame_rate() {
        for fps in [15, 30, 60, 120] {
            let mut link = Link::new(true, fps);
            link.run(20, |_| 12_000.0);
            let (sent, _) = link.run(60, |_| 12_000.0);
            assert!(sent > 0.92, "{sent} at {fps} fps");
        }
    }

    #[test]
    fn a_faster_link_is_used_even_if_a_lower_rate_was_known_to_work() {
        let mut link = Link::new(true, 60);
        link.run(60, |_| 4_000.0);
        assert!(link.kbps < 5_000);
        link.run(70, |_| 10_000.0);
        assert!(link.kbps > 7_500, "{} kbps", link.kbps);
    }

    #[test]
    fn one_short_blackout_costs_one_step_of_quality() {
        let mut link = Link::new(true, 60);
        link.run(5, |_| 25_000.0);
        link.run(2, |t| if t < 6.5 { 0.0 } else { 25_000.0 });
        assert!(link.kbps > 10_000, "{} kbps", link.kbps);
        assert_eq!(link.cuts, 1);
    }

    /// Reading and paging: ~400 KiB for a new page, a quarter second of small
    /// refinement pictures, then nothing until the next page.
    #[test]
    fn page_changes_on_a_healthy_link_keep_full_quality() {
        for every in [18, 40, 120] {
            let mut link = Link::new(true, 60);
            link.play(60, |_| 25_000.0, |i| match i % every {
                0 => Some(13.0),
                1..=17 => Some(0.2),
                _ => None,
            });
            assert_eq!((link.kbps, link.cuts), (15_000, 0), "a page every {every} ticks");
        }
    }

    #[test]
    fn a_hiccup_on_a_quiet_screen_or_a_slow_encoder_keeps_full_quality() {
        let feed = |ticks: &mut dyn Iterator<Item = Tick>| {
            let now = Instant::now();
            let mut rate = Bitrate::new(15_000, now);
            ticks
                .enumerate()
                .filter_map(|(i, t)| rate.observe(t, now + Duration::from_millis(16) * i as u32))
                .last()
        };
        for offset in 0..40 {
            let mut hiccup = (0..200).map(|i: i32| match i - offset {
                0 => Tick::Sent,
                1..=6 => Tick::Blocked,
                _ => Tick::Idle,
            });
            assert_eq!(feed(&mut hiccup), None, "offset {offset}");
        }
        let mut overruns = (0..6000).map(|i| if i % 2 == 0 { Tick::Sent } else { Tick::Late });
        assert_eq!(feed(&mut overruns), None);
        let mut hiccups = (0..6000).map(|i| if i % 60 < 8 { Tick::Blocked } else { Tick::Sent });
        assert_eq!(feed(&mut hiccups), None);
    }

    #[test]
    fn only_a_frame_slower_than_the_rate_counts_against_the_link() {
        let tick = |ms, bytes, fps| {
            let waited = Duration::from_micros((ms * 1000.0) as u64);
            Tick::of(true, Some(Leaving { waited, bytes }), 15_000, fps)
        };
        assert_eq!(Tick::of(false, None, 15_000, 60), Tick::Idle);
        assert_eq!(Tick::of(true, None, 15_000, 60), Tick::Sent);
        assert_eq!(tick(0.2, 500, 60), Tick::Late, "the writer has just woken up");
        assert_eq!(tick(15.5, 31_250, 60), Tick::Blocked, "average picture, next tick");
        assert_eq!(tick(7.5, 15_600, 120), Tick::Blocked);
        assert_eq!(tick(100.0, 400_000, 60), Tick::Late, "a page at 32 Mbps");
        assert_eq!(tick(200.0, 400_000, 60), Tick::Blocked, "a page at 16 Mbps");
    }

    #[test]
    fn a_nearly_dead_link_stops_at_the_floor_and_idle_time_restores_the_rate() {
        let now = Instant::now();
        let step = Duration::from_millis(16);
        for (ceiling, floor) in [(15_000, 2_500), (40_000, 6_667), (120_000, 8_000), (2_000, 2_000)] {
            let mut rate = Bitrate::new(ceiling, now);
            let mut run = |ticks: std::ops::Range<u32>, busy: bool| {
                ticks
                    .filter_map(|i| {
                        let tick = match (busy, i % 5) {
                            (false, _) => Tick::Idle,
                            (true, 0) => Tick::Sent,
                            _ => Tick::Blocked,
                        };
                        rate.observe(tick, now + step * i)
                    })
                    .last()
                    .unwrap_or(ceiling)
            };
            assert_eq!(run(0..1201, true), floor);
            assert_eq!(run(1201..9000, false), ceiling);
        }
    }
}
