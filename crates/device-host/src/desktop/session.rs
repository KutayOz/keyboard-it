//! TOC: run (one authenticated Windows desktop session; every end returns a reason) ·
//! control (reader thread: input, settings, visibility, pings) · stream (pipeline
//! lifecycle, hidden grace, failure policy, clipboard) · Rates (per-second stats).
use super::{
    clipboard::Clipboard,
    encode::Encoder,
    outbox::Outbox,
    pipeline::{Failure, Pipeline},
    schedule::Policy,
};
use protocol::{
    access::SessionLease,
    capabilities::SessionCapabilities,
    desktop::{self, Assembly, Channel, ClipboardSync, Display, Message, Reader, MAX_CLIPBOARD},
    stream::{FramePacer, StreamSettings},
};
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

const HEARTBEAT: Duration = Duration::from_secs(1);
/// Switching Mac Spaces hides and shows the viewer constantly. Rebuilding capture
/// and encoder each time blanked the picture and leaked driver handles.
const HIDDEN_GRACE: Duration = Duration::from_secs(15);
const STAT_PERIOD: Duration = Duration::from_secs(1);

struct Activity {
    visible: bool,
    clipboard: bool,
    epoch: u64,
    owner: u64,
    display: Option<Display>,
    ready: bool,
    local_cursor: bool,
    settings: StreamSettings,
}
type ClipboardRecord = (u64, Message);

pub fn run(
    channel: Channel,
    stop: &AtomicBool,
    owner: u64,
    lease: Arc<SessionLease>,
) -> io::Result<()> {
    let negotiated = channel.negotiated;
    let Channel {
        reader,
        writer,
        shutdown,
        ..
    } = channel;
    let outbox = Arc::new(Outbox::start(writer, shutdown.try_clone()?, HEARTBEAT)?);
    let activity = Arc::new(Mutex::new(Activity {
        visible: false,
        clipboard: false,
        epoch: 0,
        owner,
        display: None,
        ready: false,
        local_cursor: false,
        settings: Default::default(),
    }));
    let alive = Arc::new(AtomicBool::new(true));
    let (clip_tx, clip_rx) = mpsc::sync_channel(32);
    let control_thread = {
        let (activity, alive, outbox, lease) = (
            activity.clone(),
            alive.clone(),
            outbox.clone(),
            lease.clone(),
        );
        thread::spawn(move || {
            control(
                reader, &activity, &alive, &outbox, &lease, negotiated, clip_tx,
            )
        })
    };
    let result = stream(&activity, &alive, stop, &outbox, &lease, &clip_rx);
    alive.store(false, Ordering::SeqCst);
    desktop::shutdown(&shutdown);
    let control_end = control_thread
        .join()
        .unwrap_or_else(|_| "control thread panicked".into());
    crate::inject::release(activity.lock().unwrap().owner);
    match result {
        Err(e) => Err(e),
        Ok(()) if stop.load(Ordering::SeqCst) => Ok(()),
        // Reader-side endings used to return Ok and were never traced.
        Ok(()) => Err(io::Error::other(control_end)),
    }
}

fn control(
    mut reader: Reader,
    activity: &Mutex<Activity>,
    alive: &AtomicBool,
    outbox: &Outbox,
    lease: &SessionLease,
    negotiated: SessionCapabilities,
    clip: mpsc::SyncSender<ClipboardRecord>,
) -> String {
    let reason = loop {
        if !alive.load(Ordering::SeqCst) {
            break "session stopped".to_string();
        }
        let msg = match reader.recv() {
            Ok(msg) => msg,
            Err(e) => break format!("controller connection: {e}"),
        };
        let mut a = activity.lock().unwrap();
        if !crate::inject::owned(a.owner) {
            break "a newer session owns input".into();
        }
        match msg {
            Message::Heartbeat => {}
            Message::Ping(id) => {
                if let Err(e) = outbox.send(Message::Pong(id)) {
                    break e.to_string();
                }
            }
            Message::Configure(settings) => {
                if a.settings != settings {
                    a.settings = settings;
                    a.epoch += 1;
                    a.ready = false;
                    a.local_cursor = false;
                    crate::inject::release(a.owner);
                }
            }
            Message::Active { visible, clipboard } => {
                let visible = visible && negotiated.screen;
                let clipboard = clipboard && negotiated.clipboard;
                if visible != a.visible || clipboard != a.clipboard {
                    a.epoch += 1;
                }
                if !visible {
                    crate::inject::release(a.owner);
                    a.ready = false;
                    a.local_cursor = false;
                }
                a.visible = visible;
                a.clipboard = clipboard;
            }
            Message::ReleaseAll => {
                a.local_cursor = false;
                crate::inject::release(a.owner);
            }
            Message::Input(ev) if a.visible && a.ready && negotiated.input => {
                if !lease
                    .dispatch(|| crate::inject::event(a.owner, ev))
                    .unwrap_or(false)
                {
                    break "input access revoked or rejected".into();
                }
            }
            Message::TextInput(text) if a.visible && a.ready && negotiated.text_input => {
                if !lease
                    .dispatch(|| crate::inject::text(a.owner, &text))
                    .unwrap_or(Ok(false))
                    .unwrap_or(false)
                {
                    break "text input access revoked or rejected".into();
                }
            }
            Message::Absolute { x, y } if a.visible && a.ready && negotiated.input => {
                if let Some(d) = &a.display {
                    if lease
                        .dispatch(|| crate::inject::absolute(a.owner, x, y, d))
                        .is_err()
                    {
                        break "pointer access revoked".into();
                    }
                    // View-only sessions and the physical PC keep the Windows
                    // pointer until the viewer actually takes pointer control.
                    a.local_cursor = negotiated.local_cursor;
                }
            }
            msg @ Message::Clipboard { .. } if a.visible && a.ready && a.clipboard => {
                if clip.try_send((a.epoch, msg)).is_err() {
                    break "clipboard queue overflow".into();
                }
            }
            Message::Input(_)
            | Message::TextInput(_)
            | Message::Absolute { .. }
            | Message::Clipboard { .. } => {}
            _ => break "unexpected desktop record from controller".into(),
        }
    };
    crate::inject::release(activity.lock().unwrap().owner);
    alive.store(false, Ordering::SeqCst);
    reason
}

fn stream(
    activity: &Mutex<Activity>,
    alive: &AtomicBool,
    stop: &AtomicBool,
    outbox: &Outbox,
    lease: &SessionLease,
    clip_rx: &mpsc::Receiver<ClipboardRecord>,
) -> io::Result<()> {
    let _runtime = Encoder::initialize().map_err(io::Error::other)?;
    let clipboard = Clipboard::new().ok();
    let mut sync = ClipboardSync::default();
    let mut clip_seq = None;
    let mut assembly = Assembly::default();
    let mut clipboard_id = 0u64;
    let mut epoch = u64::MAX;
    let mut frame_id = 0u64;
    let mut pipeline: Option<Pipeline> = None;
    let mut policy = Policy::default();
    let mut retry = Instant::now();
    let mut hidden_since = None;
    let mut announced = false;
    let mut cursor = desktop::Cursor::Embedded;
    let mut sent_in_epoch = false;
    let mut pacer = FramePacer::new(StreamSettings::default(), Instant::now());
    let mut rates = Rates::new(Instant::now());
    while alive.load(Ordering::SeqCst) && !stop.load(Ordering::SeqCst) {
        if let Some(reason) = outbox.closed() {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, reason));
        }
        if let Some(c) = &clipboard {
            c.pump();
        }
        let (visible, share, now_epoch, settings, local_cursor) = {
            let a = activity.lock().unwrap();
            (a.visible, a.clipboard, a.epoch, a.settings, a.local_cursor)
        };
        let mut now = Instant::now();
        if epoch != now_epoch {
            epoch = now_epoch;
            assembly.clear();
            sync.reset(clipboard.as_ref().and_then(|c| c.read()));
            clip_seq = clipboard.as_ref().map(|c| c.sequence());
            while clip_rx.try_recv().is_ok() {}
            announced = false;
            sent_in_epoch = false;
            if pipeline.as_ref().is_some_and(|p| p.settings != settings) {
                pipeline = None;
                retry = now;
            }
            if visible {
                if let Some(p) = pipeline.as_mut() {
                    p.resync();
                }
            }
        }
        if !visible {
            let since = *hidden_since.get_or_insert(now);
            if pipeline.is_some() && now.duration_since(since) >= HIDDEN_GRACE {
                pipeline = None;
                crate::diag::plog!("desktop pipeline released: viewer hidden");
            }
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        hidden_since = None;
        if pipeline.is_none() && now >= retry {
            match Pipeline::build(settings, &policy) {
                Ok(p) => {
                    crate::diag::plog!("desktop pipeline: {}", p.describe());
                    // Cold Quick Sync initialization can outlast the entire
                    // stall timeout. It is neither frame time nor send time.
                    now = Instant::now();
                    pacer = FramePacer::new(
                        StreamSettings {
                            fps: p.fps(),
                            ..settings
                        },
                        now,
                    );
                    rates = Rates::new(now);
                    announced = false;
                    pipeline = Some(p);
                }
                Err(e) => {
                    crate::diag::plog!("desktop pipeline unavailable: {e}");
                    retry = Instant::now() + policy.retry_delay();
                    outbox.send(Message::Status(format!(
                        "Windows ekranı kullanılamıyor. Kilidi veya ekran bağlantısını kontrol edin. ({})",
                        e.code()
                    )))?;
                }
            }
        }
        let mut failed = None;
        if let Some(p) = pipeline.as_mut() {
            if !announced {
                outbox.announce(Message::Display(p.display.clone()))?;
                cursor = desktop::Cursor::Embedded;
                outbox.send(Message::Status(p.status()))?;
                activity.lock().unwrap().display = Some(p.display.clone());
                announced = true;
            }
            let was_healthy = p.healthy();
            match p.tick(outbox.busy(), local_cursor, now) {
                Ok(_) if p.stalled(now) => failed = Some(Failure::Stalled),
                Ok(frames) => {
                    if cursor != p.cursor() {
                        cursor = p.cursor();
                        outbox.send(Message::Cursor(cursor))?;
                    }
                    for data in frames {
                        frame_id += 1;
                        rates.frame(data.len());
                        let chunks =
                            desktop::video_chunks(frame_id, desktop::h264_keyframe(&data), &data)?;
                        if !outbox.frame(chunks)? {
                            rates.dropped += 1;
                            p.resync();
                            break;
                        }
                        sent_in_epoch = true;
                    }
                    if p.proven(now) {
                        policy.succeeded();
                    }
                    if was_healthy != p.healthy() {
                        if p.healthy() {
                            crate::diag::plog!("desktop capture restored");
                            outbox.send(Message::Status(p.status()))?;
                        } else {
                            crate::diag::plog!("desktop capture lost; refreshing the last picture");
                            outbox.send(Message::Status(
                                "Windows ekranı şu an kullanılamıyor — son görüntü korunuyor…"
                                    .into(),
                            ))?;
                        }
                    }
                    let mut a = activity.lock().unwrap();
                    if !p.healthy() {
                        if a.ready {
                            a.ready = false;
                            crate::inject::release(a.owner);
                        }
                    } else if sent_in_epoch && a.epoch == epoch && a.visible {
                        a.ready = true;
                    }
                }
                Err(failure) => failed = Some(failure),
            }
            if failed.is_none() && rates.due(now) {
                outbox.send(Message::Stats(rates.take(now, p, outbox)))?;
            }
        }
        if let Some(failure) = failed {
            crate::diag::plog!("desktop pipeline error: {failure}");
            if let (Failure::Encoder(_) | Failure::Stalled, Some(p)) = (&failure, &pipeline) {
                policy.encoder_failed(p.path());
            }
            pipeline = None;
            retry = now + policy.retry_delay();
            let mut a = activity.lock().unwrap();
            a.ready = false;
            crate::inject::release(a.owner);
            drop(a);
            outbox.send(Message::Status(
                "Windows ekranı durakladı — yeniden bağlanılıyor…".into(),
            ))?;
        }
        if share {
            while let Ok((
                msg_epoch,
                Message::Clipboard {
                    id,
                    total,
                    offset,
                    data,
                },
            )) = clip_rx.try_recv()
            {
                if msg_epoch != epoch {
                    continue;
                }
                if let Some(bytes) = assembly.push(id, total, offset, &data, MAX_CLIPBOARD)? {
                    let text = String::from_utf8(bytes).map_err(io::Error::other)?;
                    if let Some(c) = &clipboard {
                        if sync.remote(id, &text) && !lease.dispatch(|| c.write(&text))? {
                            sync.reset(c.read());
                        }
                    }
                }
            }
            if let Some(c) = &clipboard {
                let seq = c.sequence();
                if clip_seq != Some(seq) {
                    if !c.has_text() {
                        clip_seq = Some(seq);
                    } else if let Some(text) = c.read() {
                        clip_seq = Some(seq);
                        if let Some(text) = sync.local_change(Some(text)) {
                            clipboard_id += 1;
                            for msg in desktop::clipboard_chunks(clipboard_id, &text)? {
                                outbox.send(msg)?;
                            }
                        }
                    }
                }
            }
        }
        if pipeline.is_some() {
            thread::sleep(pacer.finish(Instant::now()));
        } else {
            thread::sleep(Duration::from_millis(10));
        }
    }
    Ok(())
}

struct Rates {
    since: Instant,
    frames: u64,
    bytes: u64,
    dropped: u32,
}
impl Rates {
    fn new(now: Instant) -> Self {
        Self {
            since: now,
            frames: 0,
            bytes: 0,
            dropped: 0,
        }
    }
    fn frame(&mut self, len: usize) {
        self.frames += 1;
        self.bytes += len as u64;
    }
    fn due(&self, now: Instant) -> bool {
        now.duration_since(self.since) >= STAT_PERIOD
    }
    /// Capture time is per loop tick, encode time per submitted picture, send
    /// time per frame on the wire (the outbox thread), not per enqueue.
    fn take(&mut self, now: Instant, p: &mut Pipeline, outbox: &Outbox) -> desktop::StreamStats {
        let seconds = now.duration_since(self.since).as_secs_f64().max(1e-3);
        let skipped = p.take_skipped().saturating_add(self.dropped);
        let c = std::mem::take(&mut p.counters);
        let (wire_frames, wire_us) = outbox.take_wire_stats();
        let clamp = |v: u64| v.min(u32::MAX as u64) as u32;
        let stats = desktop::StreamStats {
            fps_milli: (self.frames as f64 * 1000.0 / seconds) as u32,
            bitrate_kbps: (self.bytes as f64 * 8.0 / seconds / 1000.0) as u32,
            capture_us: clamp(c.capture_us / c.ticks.max(1)),
            encode_us: clamp(c.encode_us / c.attempts.max(1)),
            send_us: clamp(wire_us / wire_frames.max(1)),
            skipped,
        };
        *self = Self::new(now);
        stats
    }
}

#[cfg(test)]
mod tests {
    use protocol::{
        access::AccessStore,
        capabilities::Capabilities,
        config::Config,
        desktop::{h264_keyframe, Assembly, Channel, Message, Reader, Writer, MAX_VIDEO},
        devices::Platform,
        stream::StreamSettings,
    };
    use std::{
        net::TcpStream,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex,
        },
        thread,
        time::{Duration, Instant},
    };

    #[derive(Default)]
    struct Seen {
        display: Vec<Duration>,
        status: Vec<String>,
        frames: Vec<(Duration, bool)>,
        pongs: Vec<(Duration, Duration)>,
    }
    struct Client {
        reader: Reader,
        writer: Arc<Mutex<Writer>>,
        socket: TcpStream,
        assembly: Assembly,
        origin: Instant,
        seen: Seen,
        pinging: Arc<AtomicBool>,
    }
    impl Client {
        fn connect(port: u16, psk: &[u8; 32]) -> Self {
            let (channel, _) = Channel::connect_with_capabilities(
                TcpStream::connect(("127.0.0.1", port)).unwrap(),
                psk,
                "mac-id",
                &Capabilities::controller(Platform::Macos),
            )
            .unwrap();
            assert!(channel.negotiated.screen);
            let origin = Instant::now();
            let writer = Arc::new(Mutex::new(channel.writer));
            let pinging = Arc::new(AtomicBool::new(true));
            let (w, p) = (writer.clone(), pinging.clone());
            thread::spawn(move || {
                while p.load(Ordering::SeqCst) {
                    let id = origin.elapsed().as_micros() as u64;
                    if w.lock().unwrap().send(&Message::Ping(id)).is_err() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            });
            let client = Self {
                reader: channel.reader,
                writer,
                socket: channel.shutdown,
                assembly: Assembly::default(),
                origin,
                seen: Seen::default(),
                pinging,
            };
            client.send(Message::Configure(StreamSettings::default()));
            client.send(Message::Active {
                visible: true,
                clipboard: false,
            });
            client
        }
        fn send(&self, msg: Message) {
            self.writer.lock().unwrap().send(&msg).unwrap();
        }
        fn now(&self) -> Duration {
            self.origin.elapsed()
        }
        fn read_for(&mut self, span: Duration) {
            let end = self.now() + span;
            while self.now() < end {
                let msg = self.reader.recv().unwrap();
                let at = self.now();
                match msg {
                    Message::Display(_) => {
                        self.seen.display.push(at);
                        self.assembly.clear();
                    }
                    Message::Status(text) => self.seen.status.push(text),
                    Message::Pong(id) => self
                        .seen
                        .pongs
                        .push((at, at.saturating_sub(Duration::from_micros(id)))),
                    Message::Video {
                        id,
                        total,
                        offset,
                        data,
                        ..
                    } => {
                        if let Some(bytes) = self
                            .assembly
                            .push(id, total, offset, &data, MAX_VIDEO)
                            .unwrap()
                        {
                            self.seen.frames.push((at, h264_keyframe(&bytes)));
                        }
                    }
                    Message::Heartbeat | Message::Stats(_) => {}
                    other => panic!("unexpected host record {other:?}"),
                }
            }
        }
        fn frames_since(&self, t: Duration) -> Vec<(Duration, bool)> {
            self.seen
                .frames
                .iter()
                .copied()
                .filter(|f| f.0 >= t)
                .collect()
        }
        fn close(self) {
            self.pinging.store(false, Ordering::SeqCst);
            protocol::desktop::shutdown(&self.socket);
        }
    }
    fn max_gap(frames: &[(Duration, bool)]) -> Duration {
        frames
            .windows(2)
            .map(|w| w[1].0 - w[0].0)
            .max()
            .unwrap_or_default()
    }

    /// Exercise the full authenticated transition with a dummy input backend.
    /// inject::absolute is a no-op in test builds, so this never moves the mouse.
    #[test]
    #[ignore = "needs an interactive Windows desktop with a separate standard pointer"]
    fn negotiated_cursor_starts_on_motion_and_stops_on_release() {
        use protocol::desktop::Cursor;
        struct TestInput;
        impl crate::input::InputBackend for TestInput {
            fn platform(&self) -> Platform {
                Platform::Windows
            }
            fn event(&mut self, _: protocol::InputEvent) -> std::io::Result<()> {
                Ok(())
            }
        }
        let _desktop = super::super::probe::exclusive();
        let _guard = crate::inject::TEST_CONTROLLER.lock().unwrap();
        crate::inject::set_backend(Box::new(TestInput)).unwrap();
        let access = AccessStore::in_memory("");
        let psk = protocol::secure::psk_from_secret(&access.grant("Mac", "mac-id").unwrap());
        let cfg = Config {
            device_id: "pc".into(),
            desktop_port: 0,
            ..Default::default()
        };
        let host = super::super::start_with_access(&cfg, access, Arc::new(|_| {})).unwrap();
        let mut caps = Capabilities::controller(Platform::Macos);
        caps.local_cursor = true;
        let (mut c, _) = Channel::connect_with_capabilities(
            TcpStream::connect(("127.0.0.1", host.port)).unwrap(),
            &psk,
            "mac-id",
            &caps,
        )
        .unwrap();
        assert!(c.negotiated.local_cursor);
        c.writer.send(&Message::Active { visible: true, clipboard: false }).unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            assert!(Instant::now() < deadline, "no initial picture");
            match c.reader.recv().unwrap() {
                Message::Cursor(_) => panic!("cursor changed before input"),
                Message::Video { .. } => break,
                _ => {}
            }
        }
        for (msg, local) in [
            (Message::Absolute { x: 100, y: 200 }, true),
            (Message::ReleaseAll, false),
        ] {
            let start = Instant::now();
            c.writer.send(&msg).unwrap();
            loop {
                assert!(start.elapsed() < Duration::from_secs(2), "missing cursor change");
                if let Message::Cursor(cursor) = c.reader.recv().unwrap() {
                    eprintln!("cursor {cursor:?} after {:?}", start.elapsed());
                    assert_eq!(cursor != Cursor::Embedded, local);
                    break;
                }
            }
        }
        protocol::desktop::shutdown(&c.shutdown);
        drop(host);
        crate::inject::disconnect();
        crate::inject::set_backend(Box::new(crate::input::DryRun)).unwrap();
    }

    /// Older Mac viewers disconnect after 3 s without a picture (newer ones block
    /// input and ask for a keyframe), and all read with a 5 s timeout. This drives the real host the way the Mac does and checks every
    /// condition that used to turn into a reconnect storm.
    #[test]
    #[ignore = "needs an interactive Windows desktop"]
    fn mac_style_session_streams_steadily_and_cleans_up() {
        let _desktop = super::super::probe::exclusive();
        let _guard = crate::inject::TEST_CONTROLLER.lock().unwrap();
        let access = AccessStore::in_memory("");
        let psk = protocol::secure::psk_from_secret(&access.grant("Mac", "mac-id").unwrap());
        let cfg = Config {
            device_id: "pc".into(),
            desktop_port: 0,
            ..Default::default()
        };
        let host = super::super::start_with_access(&cfg, access, Arc::new(|_| {})).unwrap();

        let mut c = Client::connect(host.port, &psk);
        c.read_for(Duration::from_secs(4));
        let first = c.seen.frames.first().copied().expect("no video within 4 s");
        assert!(first.1, "stream must start with a keyframe");
        assert!(
            first.0 < Duration::from_secs(3),
            "first frame after {:?}",
            first.0
        );
        assert!(c.seen.display.first().is_some_and(|d| *d <= first.0));
        assert!(
            c.seen.status.iter().any(|s| s.contains("H.264")),
            "{:?}",
            c.seen.status
        );
        assert!(
            max_gap(&c.seen.frames) < Duration::from_millis(800),
            "gap {:?}",
            max_gap(&c.seen.frames)
        );
        let rtt = c.seen.pongs.iter().map(|p| p.1).max().unwrap();
        assert!(rtt < Duration::from_millis(300), "pong rtt {rtt:?}");
        eprintln!(
            "steady: {} frames in 3 s, max pong rtt {rtt:?}, {:?}",
            c.seen.frames.len(),
            c.seen.status
        );

        c.send(Message::Active {
            visible: false,
            clipboard: false,
        });
        c.read_for(Duration::from_millis(500));
        let shown = c.now();
        c.send(Message::Active {
            visible: true,
            clipboard: false,
        });
        c.read_for(Duration::from_millis(1500));
        let key = c
            .frames_since(shown)
            .into_iter()
            .find(|f| f.1)
            .expect("no keyframe after reveal");
        assert!(
            key.0 - shown < Duration::from_millis(500),
            "reveal keyframe after {:?}",
            key.0 - shown
        );
        assert!(c.seen.display.iter().any(|d| *d >= shown));
        eprintln!("reveal: keyframe after {:?}", key.0 - shown);

        thread::sleep(Duration::from_secs(3));
        let resumed = c.now();
        c.read_for(Duration::from_secs(2));
        let fresh = c
            .seen
            .pongs
            .iter()
            .find(|p| p.0 >= resumed && p.1 < Duration::from_millis(200))
            .expect("no fresh pong after a 3 s reader stall");
        assert!(
            fresh.0 - resumed < Duration::from_secs(1),
            "backlog drained after {:?}",
            fresh.0 - resumed
        );
        let after = c.frames_since(resumed + Duration::from_millis(500));
        assert!(after.len() >= 2 && max_gap(&after) < Duration::from_millis(800));
        eprintln!("stall: fresh after {:?}", fresh.0 - resumed);
        c.close();

        thread::sleep(Duration::from_millis(500));
        let (threads, private) = super::super::probe::usage();
        for _ in 0..3 {
            let mut c = Client::connect(host.port, &psk);
            c.read_for(Duration::from_millis(1500));
            assert!(c.seen.frames.first().is_some_and(|f| f.1));
            c.close();
            thread::sleep(Duration::from_millis(500));
        }
        let (threads_after, private_after) = super::super::probe::usage();
        eprintln!("reconnects: threads {threads} -> {threads_after}, private MiB {private} -> {private_after}");
        assert!(
            threads_after <= threads + 1,
            "threads {threads} -> {threads_after}"
        );
        assert!(
            private_after < private + 96,
            "private MiB {private} -> {private_after}"
        );
        drop(host);
    }
}
