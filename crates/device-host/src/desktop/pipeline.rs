//! TOC: Pipeline (one capture + encoder pair, reused across ticks, viewer hides and
//! capture loss) · tick (change-driven encode, keepalive, keyframe gating, bitrate
//! that follows the link) · capture
//! recovery on the same device · stall detection · status and trace lines.
use super::{
    bitrate::{Bitrate, Leaving, Tick},
    capture::Capture,
    encode::Encoder,
    schedule::{Cadence, KeyGate, Path, Policy, Reopen},
};
use protocol::{desktop::Display, stream::StreamSettings};
use std::time::{Duration, Instant};

const STALL: Duration = Duration::from_secs(2);
/// A pipeline that emits one frame and then fails must not reset the fallback
/// strikes, or a broken path would be rebuilt forever without backoff.
const PROVEN: Duration = Duration::from_secs(5);
/// The trace file is small and shared with pairing; a flapping link must not fill it.
const CONGESTION_LOG: Duration = Duration::from_secs(600);

pub enum Failure {
    Capture(windows::core::Error),
    Encoder(windows::core::Error),
    Stalled,
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Capture(e) => write!(f, "capture: {e}"),
            Self::Encoder(e) => write!(f, "encoder: {e}"),
            Self::Stalled => write!(f, "encoder: no usable output for {} s", STALL.as_secs()),
        }
    }
}

#[derive(Default)]
pub struct Counters {
    pub ticks: u64,
    pub attempts: u64,
    pub capture_us: u64,
    pub encode_us: u64,
    pub skipped: u32,
}

pub struct Pipeline {
    capture: Capture,
    encoder: Encoder,
    pub settings: StreamSettings,
    pub display: Display,
    cadence: Cadence,
    gate: KeyGate,
    bitrate: Bitrate,
    congestion_logged: Option<Instant>,
    reopen: Reopen,
    pending: Option<Instant>,
    produced: bool,
    born: Instant,
    pub counters: Counters,
}
impl Pipeline {
    pub fn build(settings: StreamSettings, policy: &Policy) -> windows::core::Result<Self> {
        let capture = Capture::new()?;
        let encoder = Encoder::new(
            capture.display.width,
            capture.display.height,
            settings,
            policy.allow_gpu.then_some(&capture.device),
            policy.allow_hardware,
        )?;
        let mut display = capture.display.clone();
        display.width = encoder.width;
        display.height = encoder.height;
        encoder.force_keyframe();
        let now = Instant::now();
        Ok(Self {
            cadence: Cadence::new(encoder.fps),
            bitrate: Bitrate::new(encoder.bitrate_kbps, now),
            congestion_logged: None,
            capture,
            encoder,
            settings,
            display,
            gate: KeyGate::new(now),
            reopen: Reopen::default(),
            pending: None,
            produced: false,
            born: now,
            counters: Counters::default(),
        })
    }
    pub fn path(&self) -> Path {
        if self.encoder.uses_gpu_surfaces() {
            Path::GpuSurfaces
        } else if self.encoder.hardware {
            Path::Hardware
        } else {
            Path::Software
        }
    }
    pub fn fps(&self) -> u32 {
        self.encoder.fps
    }
    pub fn status(&self) -> String {
        format!(
            "{} × {} · {} FPS · {} Mbps · H.264 · {}",
            self.display.width,
            self.display.height,
            self.encoder.fps,
            self.encoder.bitrate_kbps / 1000,
            match self.path() {
                Path::GpuSurfaces => "GPU yüzeyleri",
                Path::Hardware => "GPU kodlayıcı / CPU dönüşümü",
                Path::Software => "CPU",
            }
        )
    }
    pub fn describe(&self) -> String {
        format!(
            "{} ({:?}) {}x{} {} FPS {} kbps",
            self.encoder.name,
            self.path(),
            self.display.width,
            self.display.height,
            self.encoder.fps,
            self.encoder.bitrate_kbps
        )
    }
    /// Next output starts a fresh decodable stream: used on reveal, after the
    /// outbox discarded frames and after capture recovery.
    pub fn resync(&mut self) {
        // On reveal the old picture may have spent seconds in a deliberately
        // suspended pipeline. Give the new keyframe its own output deadline.
        self.pending = None;
        self.encoder.force_keyframe();
        self.gate.request(Instant::now());
        self.cadence.changed();
    }
    pub fn proven(&self, now: Instant) -> bool {
        self.produced && now.saturating_duration_since(self.born) >= PROVEN
    }
    pub fn healthy(&self) -> bool {
        !self.reopen.lost()
    }
    pub fn stalled(&self, now: Instant) -> bool {
        self.pending
            .is_some_and(|t| now.saturating_duration_since(t) > STALL)
    }
    pub fn take_skipped(&mut self) -> u32 {
        std::mem::take(&mut self.counters.skipped)
            .saturating_add(std::mem::take(&mut self.encoder.skipped))
    }
    pub fn cursor(&self) -> protocol::desktop::Cursor {
        self.capture.cursor
    }
    /// While `busy` holds a frame still on the wire nothing new is encoded, so
    /// a slow link never grows the latency. The bitrate then drops until frames
    /// leave in time again, so a slow link costs sharpness before frame rate.
    pub fn tick(
        &mut self,
        busy: Option<Leaving>,
        local_cursor: bool,
        now: Instant,
    ) -> Result<Vec<Vec<u8>>, Failure> {
        let started = Instant::now();
        let can_send = busy.is_none();
        let changed = self.capture_step(now)?;
        if self.capture.update_cursor(local_cursor && !self.reopen.lost()) || changed {
            self.cadence.changed();
        }
        self.counters.ticks += 1;
        self.counters.capture_us += started.elapsed().as_micros() as u64;
        let due = self.cadence.due(now);
        if due && !can_send {
            self.counters.skipped += 1;
        }
        self.follow_link(due, busy, now);
        let mut frames = if due && can_send {
            let started = Instant::now();
            self.cadence.encoded(now);
            self.counters.attempts += 1;
            let (frames, offered) = self.encode(now).map_err(Failure::Encoder)?;
            if offered {
                // The loop timestamp can predate slow capture or driver setup.
                // Start the watchdog only once the encoder has had a picture.
                self.pending.get_or_insert_with(Instant::now);
            }
            self.counters.encode_us += started.elapsed().as_micros() as u64;
            frames
        } else {
            self.encoder.poll().map_err(Failure::Encoder)?
        };
        if self.gate.filter(&mut frames, now) {
            self.encoder.force_keyframe();
        }
        if !frames.is_empty() {
            self.produced = true;
            self.pending = None;
        }
        Ok(frames)
    }
    fn follow_link(&mut self, due: bool, busy: Option<Leaving>, now: Instant) {
        let tick = Tick::of(due, busy, self.encoder.live_kbps, self.encoder.fps);
        let Some(kbps) = self.bitrate.observe(tick, now) else {
            return;
        };
        let followed = self.encoder.set_bitrate(kbps);
        let quiet = self
            .congestion_logged
            .is_some_and(|t| now.saturating_duration_since(t) < CONGESTION_LOG);
        if !quiet {
            self.congestion_logged = Some(now);
            crate::diag::plog!(
                "desktop link congested; bitrate {} -> {kbps} kbps{}",
                self.encoder.bitrate_kbps,
                if followed { "" } else { " (encoder refused)" }
            );
        }
    }
    /// Only a picture handed to the encoder can stall it; capture gaps are
    /// handled by the reopen path and must not cost the GPU path a strike.
    fn encode(&mut self, now: Instant) -> windows::core::Result<(Vec<Vec<u8>>, bool)> {
        if self.encoder.uses_gpu_surfaces() {
            return match self.capture.gpu_frame() {
                Some(frame) => Ok((self.encoder.encode_gpu(&frame)?, true)),
                None => Ok((self.encoder.poll()?, false)),
            };
        }
        let (sw, sh) = (
            self.capture.display.source_width,
            self.capture.display.source_height,
        );
        match self.capture.pixels() {
            Ok(Some(pixels)) => return Ok((self.encoder.encode(pixels, sw, sh)?, true)),
            Ok(None) => return Ok((self.encoder.poll()?, false)),
            Err(_) => {}
        }
        self.reopen.lose(now);
        Ok((self.encoder.poll()?, false))
    }
    /// The last picture keeps being refreshed while duplication is unavailable,
    /// so the viewer's frozen-picture watchdog neither blocks input nor, in older
    /// viewers, tears the session down.
    fn capture_step(&mut self, now: Instant) -> Result<bool, Failure> {
        if self.reopen.lost() {
            if !self.reopen.due(now) {
                return Ok(false);
            }
            return match self.capture.reopen() {
                Ok(true) => {
                    self.reopen.restored(now);
                    self.resync();
                    Ok(true)
                }
                Ok(false) => {
                    self.reopen.unavailable(now);
                    Ok(false)
                }
                Err(e) => Err(Failure::Capture(e)),
            };
        }
        match self.capture.poll() {
            Ok(changed) => Ok(changed),
            Err(_) => {
                self.reopen.lose(now);
                Ok(false)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "needs an interactive Windows desktop"]
    fn slow_setup_and_hidden_time_do_not_expire_the_output_watchdog() {
        let _desktop = super::super::probe::exclusive();
        let _runtime = Encoder::initialize().unwrap();
        let mut pipeline = Pipeline::build(StreamSettings::default(), &Policy::default()).unwrap();
        let before_setup = Instant::now() - STALL - Duration::from_secs(1);
        pipeline
            .tick(None, false, before_setup)
            .unwrap_or_else(|error| panic!("{error}"));
        assert!(!pipeline.stalled(Instant::now()), "first frame was just offered");
        // A real missing output still trips the watchdog while visible.
        pipeline.pending = Some(before_setup);
        assert!(pipeline.stalled(Instant::now()));
        pipeline.resync();
        assert!(!pipeline.stalled(Instant::now()), "old deadline survived reveal");
    }

    /// Every link slowdown used to cost frames because nothing told the encoder.
    #[test]
    #[ignore = "needs an interactive Windows desktop"]
    fn a_blocked_link_lowers_the_running_encoder_and_recovers() {
        let _desktop = super::super::probe::exclusive();
        let _runtime = Encoder::initialize().unwrap();
        let mut pipeline = Pipeline::build(StreamSettings::default(), &Policy::default()).unwrap();
        let mut now = Instant::now();
        let stuck = Leaving { waited: Duration::from_secs(1), bytes: 31_250 };
        let mut run = |pipeline: &mut Pipeline, blocked: bool, seconds: u64| {
            let mut keys = 0;
            for _ in 0..seconds * 60 {
                now += Duration::from_micros(16_667);
                pipeline.cadence.changed();
                let frames = pipeline
                    .tick(blocked.then_some(stuck), false, now)
                    .unwrap_or_else(|error| panic!("{error}"));
                keys += frames.iter().filter(|f| protocol::desktop::h264_keyframe(f)).count();
                std::thread::sleep(Duration::from_millis(2));
            }
            keys
        };
        assert_eq!(run(&mut pipeline, false, 3), 1);
        let full = pipeline.encoder.bitrate_kbps;
        assert_eq!(pipeline.encoder.live_kbps, full);
        let mut keys = run(&mut pipeline, true, 1);
        assert!(pipeline.encoder.live_kbps < full, "the encoder kept its rate");
        keys += run(&mut pipeline, false, 9);
        assert!(pipeline.encoder.live_kbps < full);
        assert_eq!(keys, 0, "a rate change must not cost a keyframe");
        run(&mut pipeline, false, 50);
        assert_eq!(pipeline.encoder.live_kbps, full);
    }
}
