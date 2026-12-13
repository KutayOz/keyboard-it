//! TOC: Cadence (encode on change, short refinement tail, keepalive) · KeyGate (drop
//! output until an IDR, re-ask on a miss) · Reopen (capture-loss backoff that survives
//! flapping) · Path (encoder route) · Policy (strike-based fallback, rebuild backoff) ·
//! tests.
use protocol::desktop::h264_keyframe;
use std::time::{Duration, Instant};

/// The Mac viewer blocks input after three seconds without a new picture and
/// asks for a keyframe; older viewers drop the session. Re-encoding an unchanged desktop at full rate cost ~14 Mbps, so
/// an idle screen sends one refresh per keepalive instead.
pub const KEEPALIVE: Duration = Duration::from_millis(500);
const BACKOFF: [Duration; 5] = [
    Duration::ZERO,
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
];

pub struct Cadence {
    dirty: bool,
    refine: u32,
    tail: u32,
    last: Option<Instant>,
}
impl Cadence {
    /// After a change, a quarter second of extra frames lets a constant-bitrate
    /// encoder sharpen the picture before the stream goes quiet.
    pub fn new(fps: u32) -> Self {
        Self {
            dirty: true,
            refine: 0,
            tail: (fps / 4).max(2),
            last: None,
        }
    }
    pub fn changed(&mut self) {
        self.dirty = true;
        self.refine = self.tail;
    }
    pub fn due(&self, now: Instant) -> bool {
        self.dirty
            || self.refine > 0
            || self
                .last
                .is_none_or(|t| now.saturating_duration_since(t) >= KEEPALIVE)
    }
    pub fn encoded(&mut self, now: Instant) {
        if self.dirty {
            self.dirty = false;
        } else if self.refine > 0 {
            self.refine -= 1;
        }
        self.last = Some(now);
    }
}

/// An encoder that ignores one forced-keyframe request would otherwise leave a
/// revealed viewer black until the natural IDR, minutes away at keepalive rate.
pub const KEY_RETRY: Duration = Duration::from_secs(1);

pub struct KeyGate {
    asked: Option<Instant>,
}
impl KeyGate {
    pub fn new(now: Instant) -> Self {
        Self { asked: Some(now) }
    }
    pub fn request(&mut self, now: Instant) {
        self.asked = Some(now);
    }
    /// Keeps outputs from the first keyframe on. True means the encoder must be
    /// asked for a keyframe again.
    pub fn filter(&mut self, frames: &mut Vec<Vec<u8>>, now: Instant) -> bool {
        let Some(asked) = self.asked else {
            return false;
        };
        if let Some(i) = frames.iter().position(|f| h264_keyframe(f)) {
            frames.drain(..i);
            self.asked = None;
            return false;
        }
        frames.clear();
        if now.saturating_duration_since(asked) < KEY_RETRY {
            return false;
        }
        self.asked = Some(now);
        true
    }
}

pub const REOPEN_FIRST: Duration = Duration::from_millis(50);
pub const REOPEN_MAX: Duration = Duration::from_secs(1);
/// Full-screen mode flips can lose a duplication right after it was reopened;
/// restarting the backoff each time turned that into a keyframe storm.
pub const STABLE: Duration = Duration::from_secs(2);

#[derive(Default)]
pub struct Reopen {
    lost: Option<(Instant, Duration)>,
    restored: Option<(Instant, Duration)>,
}
impl Reopen {
    pub fn lost(&self) -> bool {
        self.lost.is_some()
    }
    pub fn lose(&mut self, now: Instant) {
        if self.lost.is_some() {
            return;
        }
        let flapping = self
            .restored
            .take()
            .filter(|(at, _)| now.saturating_duration_since(*at) < STABLE);
        self.lost = Some(match flapping {
            Some((_, delay)) => {
                let delay = (delay * 2).min(REOPEN_MAX);
                (now + delay, delay)
            }
            None => (now, REOPEN_FIRST),
        });
    }
    pub fn due(&self, now: Instant) -> bool {
        self.lost.is_some_and(|(retry, _)| now >= retry)
    }
    pub fn unavailable(&mut self, now: Instant) {
        if let Some((retry, delay)) = &mut self.lost {
            *delay = (*delay * 2).min(REOPEN_MAX);
            *retry = now + *delay;
        }
    }
    pub fn restored(&mut self, now: Instant) {
        if let Some((_, delay)) = self.lost.take() {
            self.restored = Some((now, delay));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Path {
    GpuSurfaces,
    Hardware,
    Software,
}

/// One failed attempt used to disable the GPU path for the whole session, so a
/// single transient error left every later frame on the CPU.
pub struct Policy {
    pub allow_gpu: bool,
    pub allow_hardware: bool,
    strikes: u32,
    failures: usize,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            allow_gpu: true,
            allow_hardware: true,
            strikes: 0,
            failures: 0,
        }
    }
}
impl Policy {
    pub fn encoder_failed(&mut self, path: Path) {
        self.strikes += 1;
        if self.strikes < 2 {
            return;
        }
        self.strikes = 0;
        match path {
            Path::GpuSurfaces => self.allow_gpu = false,
            Path::Hardware => self.allow_hardware = false,
            Path::Software => {}
        }
    }
    pub fn succeeded(&mut self) {
        self.strikes = 0;
        self.failures = 0;
    }
    pub fn retry_delay(&mut self) -> Duration {
        let delay = BACKOFF[self.failures.min(BACKOFF.len() - 1)];
        self.failures += 1;
        delay
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_screen_sends_tail_then_only_keepalives() {
        let t = Instant::now();
        let mut c = Cadence::new(60);
        assert!(c.due(t));
        c.encoded(t);
        assert!(!c.due(t + Duration::from_millis(16)));
        assert!(c.due(t + KEEPALIVE));
        c.changed();
        let mut sent = 0;
        while c.due(t) {
            c.encoded(t);
            sent += 1;
        }
        assert_eq!(sent, 1 + 15);
        assert!(!c.due(t + KEEPALIVE - Duration::from_millis(1)));
        assert!(c.due(t + KEEPALIVE));
    }

    #[test]
    fn change_seen_while_busy_is_not_lost() {
        let t = Instant::now();
        let mut c = Cadence::new(60);
        c.encoded(t);
        while c.due(t) {
            c.encoded(t);
        }
        c.changed();
        assert!(c.due(t + Duration::from_millis(1)));
        assert!(c.due(t + Duration::from_millis(40)));
    }

    const IDR: [u8; 5] = [0, 0, 0, 1, 0x65];
    const P: [u8; 5] = [0, 0, 0, 1, 0x41];

    #[test]
    fn key_gate_drops_until_idr_then_passes_everything() {
        let t = Instant::now();
        let mut g = KeyGate::new(t);
        let mut frames = vec![P.to_vec(), IDR.to_vec(), P.to_vec()];
        assert!(!g.filter(&mut frames, t));
        assert_eq!(frames, vec![IDR.to_vec(), P.to_vec()]);
        let mut frames = vec![P.to_vec()];
        assert!(!g.filter(&mut frames, t + Duration::from_secs(9)));
        assert_eq!(frames.len(), 1);
    }

    #[test]
    fn key_gate_asks_again_when_the_encoder_ignores_a_request() {
        let t = Instant::now();
        let mut g = KeyGate::new(t);
        let mut frames = vec![P.to_vec()];
        assert!(!g.filter(&mut frames, t + KEY_RETRY / 2));
        assert!(frames.is_empty());
        assert!(g.filter(&mut vec![P.to_vec()], t + KEY_RETRY));
        assert!(!g.filter(&mut vec![], t + KEY_RETRY + KEY_RETRY / 2));
        assert!(g.filter(&mut vec![], t + KEY_RETRY * 2));
        g.request(t + KEY_RETRY * 3);
        assert!(!g.filter(&mut vec![], t + KEY_RETRY * 3));
    }

    #[test]
    fn capture_reopen_backs_off_across_flapping_and_resets_when_stable() {
        let t = Instant::now();
        let mut r = Reopen::default();
        r.lose(t);
        assert!(r.due(t));
        r.unavailable(t);
        assert!(!r.due(t + REOPEN_FIRST));
        assert!(r.due(t + REOPEN_FIRST * 2));
        let mut now = t + REOPEN_FIRST * 2;
        let mut waits = vec![];
        for _ in 0..6 {
            r.restored(now);
            now += Duration::from_millis(10);
            r.lose(now);
            let wait = (0..)
                .map(|ms| Duration::from_millis(ms * 10))
                .find(|d| r.due(now + *d))
                .unwrap();
            waits.push(wait);
            now += wait;
        }
        assert!(waits.windows(2).all(|w| w[0] <= w[1]), "{waits:?}");
        assert!(waits[0] > Duration::ZERO);
        assert_eq!(*waits.last().unwrap(), REOPEN_MAX);
        r.restored(now);
        r.lose(now + STABLE);
        assert!(r.due(now + STABLE), "a stable capture starts over");
        assert!(r.lost());
        r.restored(now + STABLE);
        assert!(!r.lost() && !r.due(now + STABLE * 2));
    }

    #[test]
    fn two_strikes_downgrade_one_path_and_success_forgives() {
        let mut p = Policy::default();
        p.encoder_failed(Path::GpuSurfaces);
        assert!(p.allow_gpu);
        p.succeeded();
        p.encoder_failed(Path::GpuSurfaces);
        assert!(p.allow_gpu);
        p.encoder_failed(Path::GpuSurfaces);
        assert!(!p.allow_gpu && p.allow_hardware);
        p.encoder_failed(Path::Hardware);
        p.encoder_failed(Path::Hardware);
        assert!(!p.allow_hardware);
        p.encoder_failed(Path::Software);
        p.encoder_failed(Path::Software);
        assert!(!p.allow_gpu && !p.allow_hardware);
    }

    #[test]
    fn rebuild_backoff_starts_immediately_caps_and_resets() {
        let mut p = Policy::default();
        let delays: Vec<_> = (0..7).map(|_| p.retry_delay()).collect();
        assert_eq!(delays[0], Duration::ZERO);
        assert!(delays.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(delays[6], Duration::from_secs(2));
        p.succeeded();
        assert_eq!(p.retry_delay(), Duration::ZERO);
    }
}
