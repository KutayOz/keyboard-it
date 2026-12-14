//! Persistent LAN connection and main-thread native viewer. Network workers never
//! activate AppKit windows, so reconnecting cannot steal focus or create Spaces.
mod metrics;
mod video;
mod viewer;
use crate::desktop_queue::DesktopQueue;
use protocol::{
    config::Config,
    desktop::{self, Assembly, Channel, Message},
};
use std::{
    io,
    net::{SocketAddr, TcpStream, ToSocketAddrs},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};
#[cfg(debug_assertions)]
pub use viewer::check_viewer;
pub use viewer::{export_metrics, handle_event, open, release_ui};

#[derive(Default)]
pub struct Snapshot {
    pub device_name: String,
    pub epoch: u64,
    pub status: String,
    pub display: Option<desktop::Display>,
    pub cursor: desktop::Cursor,
    local_cursor: bool,
    pub connected: bool,
    pub ready: bool,
    pub received_clipboard: Option<(u64, String)>,
}
pub struct Shared {
    /// Serializes publication of a session/message against target changes.
    routing: Mutex<()>,
    generation: AtomicU64,
    view_revision: AtomicU64,
    pub snapshot: Mutex<Snapshot>,
    frame: Mutex<Option<video::Sample>>,
    pub metrics: Mutex<metrics::Metrics>,
    pub stats_visible: AtomicBool,
    pub settings: Mutex<protocol::stream::StreamSettings>,
    outgoing: Mutex<Option<Arc<DesktopQueue>>>,
    socket: Mutex<Option<TcpStream>>,
    pub visible: AtomicBool,
    pub viewer_armed: AtomicBool,
    pub allow_screen: AtomicBool,
    pub allow_input: AtomicBool,
    pub allow_clipboard: AtomicBool,
    pub paused: AtomicBool,
    pub input_enabled: AtomicBool,
    pub desktop_mode: AtomicBool,
    pub clipboard: AtomicBool,
    /// Serializes `Active` records, so a keyframe request racing a hide cannot
    /// leave the host streaming to a hidden viewer.
    active: Mutex<()>,
    keyframe_requested: Mutex<Option<Instant>>,
}
/// Minimum gap between keyframe requests. The 0.7.1 host's own keyframe gate
/// retries every second, and a 0.7.0 host rebuilds its whole capture/encoder
/// pipeline for each request, so asking faster would only add load.
const KEYFRAME_RETRY: Duration = Duration::from_secs(4);
impl Shared {
    /// False means overflow/disconnection; close the socket so held inputs are released.
    fn enqueue(&self, msg: Message) -> bool {
        let _route = self.routing.lock().unwrap();
        if (matches!(msg, Message::Input(_) | Message::Absolute { .. })
            && !self.allow_input.load(Ordering::SeqCst))
            || (matches!(msg, Message::Clipboard { .. })
                && !self.allow_clipboard.load(Ordering::SeqCst))
        {
            return true;
        }
        self.outgoing
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(|queue| queue.push(msg))
    }
    fn new(cfg: &Config) -> Self {
        let permissions = cfg.permissions();
        Self {
            routing: Mutex::new(()),
            generation: AtomicU64::new(0),
            view_revision: AtomicU64::new(0),
            snapshot: Mutex::new(Snapshot {
                status: "Cihaz bağlantısı hazırlanıyor…".into(),
                ..Default::default()
            }),
            frame: Mutex::new(None),
            metrics: Mutex::new(Default::default()),
            settings: Mutex::new(cfg.stream.normalized()),
            stats_visible: AtomicBool::new(cfg.show_stream_stats),
            outgoing: Mutex::new(None),
            socket: Mutex::new(None),
            visible: AtomicBool::new(false),
            viewer_armed: AtomicBool::new(false),
            allow_screen: AtomicBool::new(permissions.screen),
            allow_input: AtomicBool::new(permissions.input),
            allow_clipboard: AtomicBool::new(permissions.clipboard),
            paused: AtomicBool::new(false),
            input_enabled: AtomicBool::new(permissions.input),
            desktop_mode: AtomicBool::new(cfg.desktop_mode),
            clipboard: AtomicBool::new(cfg.clipboard_enabled && permissions.clipboard),
            active: Mutex::new(()),
            keyframe_requested: Mutex::new(None),
        }
    }

    /// Hosts have no keyframe-request record. Every desktop-capable host answers
    /// a hidden → visible `Active` pair with a resync keyframe (its epoch
    /// changes), so a broken decoder or a frozen picture can recover without a
    /// reconnect; a new record would need a feature bit and end sessions with
    /// 0.7.1 and older hosts. The host also releases held input on the hidden
    /// half, which is the safe side. False means the queue overflowed.
    fn request_keyframe(&self, now: Instant) -> bool {
        let _active = self.active.lock().unwrap();
        if !self.visible.load(Ordering::SeqCst) {
            return true;
        }
        {
            let mut last = self.keyframe_requested.lock().unwrap();
            if last.is_some_and(|t| now.saturating_duration_since(t) < KEYFRAME_RETRY) {
                return true;
            }
            *last = Some(now);
        }
        let clipboard = self.clipboard.load(Ordering::SeqCst);
        self.enqueue(Message::Active {
            visible: false,
            clipboard,
        }) && self.enqueue(Message::Active {
            visible: true,
            clipboard,
        })
    }

    fn view_is_current(&self, revision: u64) -> bool {
        self.visible.load(Ordering::SeqCst)
            && self.view_revision.load(Ordering::SeqCst) == revision
    }

    fn current_generation(&self, generation: u64) -> io::Result<std::sync::MutexGuard<'_, ()>> {
        let guard = self.routing.lock().unwrap();
        if self.generation.load(Ordering::SeqCst) != generation {
            return Err(io::Error::other("Cihaz seçimi değişti"));
        }
        Ok(guard)
    }

    pub(crate) fn invalidate_target(&self) {
        let _route = self.routing.lock().unwrap();
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.view_revision.fetch_add(1, Ordering::SeqCst);
        self.visible.store(false, Ordering::SeqCst);
        self.viewer_armed.store(false, Ordering::SeqCst);
        self.input_enabled.store(false, Ordering::SeqCst);
        self.outgoing.lock().unwrap().take();
        if let Some(socket) = self.socket.lock().unwrap().take() {
            desktop::shutdown(&socket);
        }
        self.frame.lock().unwrap().take();
        let mut snap = self.snapshot.lock().unwrap();
        snap.epoch += 1;
        snap.connected = false;
        snap.local_cursor = false;
        snap.ready = false;
        snap.display = None;
        snap.cursor = desktop::Cursor::Embedded;
        snap.device_name.clear();
        snap.received_clipboard = None;
        snap.status = "Cihaz değiştiriliyor…".into();
    }
}
static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();
pub fn shared() -> &'static Arc<Shared> {
    SHARED.get_or_init(|| {
        Arc::new(Shared::new(
            &Config::load().ok().flatten().unwrap_or_default(),
        ))
    })
}
pub fn send(msg: Message) {
    // Never discard a key-up or ReleaseAll silently. Closing the session makes
    // the receiver release held inputs and allows a clean reconnect.
    if !shared().enqueue(msg) {
        disconnect();
    }
}

/// Called on the main thread before changing selection or access. Old queues,
/// frames and clipboard cannot be reused by the next authenticated session.
pub fn prepare_target_change() {
    crate::android::stop();
    viewer::reset_target();
    crate::capture::release_input();
    shared().invalidate_target();
    crate::capture::CONFIG_DIRTY.store(true, Ordering::SeqCst);
}
pub fn disconnect() {
    shared().view_revision.fetch_add(1, Ordering::SeqCst);
    if let Some(s) = shared().socket.lock().unwrap().as_ref() {
        desktop::shutdown(s);
    }
    shared().frame.lock().unwrap().take();
    let mut snap = shared().snapshot.lock().unwrap();
    snap.ready = false;
    snap.connected = false;
    snap.local_cursor = false;
    snap.cursor = desktop::Cursor::Embedded;
}
/// Takes the `active` lock, then the routing lock: never call it while holding
/// the routing lock or the snapshot.
pub fn request_keyframe() {
    if !shared().request_keyframe(Instant::now()) {
        disconnect();
    }
}
pub fn set_visible(visible: bool) {
    let s = shared();
    let _active = s.active.lock().unwrap();
    let visible =
        visible && s.allow_screen.load(Ordering::SeqCst) && s.viewer_armed.load(Ordering::SeqCst);
    if s.visible.swap(visible, Ordering::SeqCst) != visible {
        s.view_revision.fetch_add(1, Ordering::SeqCst);
        if !visible {
            send(Message::ReleaseAll);
            s.frame.lock().unwrap().take();
            let mut snap = s.snapshot.lock().unwrap();
            snap.ready = false;
            snap.cursor = desktop::Cursor::Embedded;
        }
        send(Message::Active {
            visible,
            clipboard: visible && s.clipboard.load(Ordering::SeqCst),
        });
    }
}
pub fn toggle_mode() {
    let s = shared();
    let enabled = !s.desktop_mode.load(Ordering::SeqCst);
    s.desktop_mode.store(enabled, Ordering::SeqCst);
    set_visible(false);
    disconnect();
    let _ = Config::update(|c| c.desktop_mode = enabled);
    crate::capture::CONFIG_DIRTY.store(true, Ordering::SeqCst);
}
pub fn toggle_clipboard() {
    let s = shared();
    // A keyframe request racing this must not resend the old clipboard flag.
    let _active = s.active.lock().unwrap();
    let enabled = !s.clipboard.load(Ordering::SeqCst) && s.allow_clipboard.load(Ordering::SeqCst);
    s.clipboard.store(enabled, Ordering::SeqCst);
    let _ = Config::update(|c| c.clipboard_enabled = enabled);
    send(Message::Active {
        visible: s.visible.load(Ordering::SeqCst),
        clipboard: enabled,
    });
}
pub fn set_profile(index: usize) {
    if let Some((_, settings)) = protocol::stream::StreamSettings::PROFILES.get(index) {
        crate::android::stop();
        let _ = Config::update(|c| c.stream = *settings);
        *shared().settings.lock().unwrap() = *settings;
        shared().snapshot.lock().unwrap().ready = false;
        send(Message::ReleaseAll);
        disconnect();
        shared().frame.lock().unwrap().take();
        shared().metrics.lock().unwrap().reset();
    }
}
pub fn toggle_stats() {
    let enabled = !shared().stats_visible.load(Ordering::SeqCst);
    shared().stats_visible.store(enabled, Ordering::SeqCst);
    let _ = Config::update(|c| c.show_stream_stats = enabled);
}
pub fn toggle_connection() {
    let s = shared();
    let pause = !s.paused.load(Ordering::SeqCst);
    s.paused.store(pause, Ordering::SeqCst);
    if pause {
        crate::android::stop();
        set_visible(false);
        disconnect();
    }
    crate::capture::CONFIG_DIRTY.store(true, Ordering::SeqCst);
}
pub fn start() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    thread::spawn(|| loop {
        let s = shared();
        let cfg = Config::load().ok().flatten().unwrap_or_default();
        crate::android::update_selection(&cfg);
        if cfg.android_selected() {
            s.allow_input.store(false, Ordering::SeqCst);
            s.allow_clipboard.store(false, Ordering::SeqCst);
            s.clipboard.store(false, Ordering::SeqCst);
            let status = crate::android::status();
            let mut snap = s.snapshot.lock().unwrap();
            snap.connected = status.running;
            snap.ready = false;
            snap.status = if status.message.is_empty() { "Android seçildi — Ekranı Aç".into() } else { status.message };
            drop(snap);
            thread::sleep(Duration::from_millis(200));
            continue;
        }
        let permissions = cfg.permissions();
        s.allow_screen.store(permissions.screen, Ordering::SeqCst);
        s.allow_input.store(permissions.input, Ordering::SeqCst);
        s.allow_clipboard
            .store(permissions.clipboard, Ordering::SeqCst);
        s.desktop_mode.store(cfg.desktop_mode, Ordering::SeqCst);
        s.clipboard.store(
            cfg.clipboard_enabled && cfg.permissions().clipboard,
            Ordering::SeqCst,
        );
        let generation = s.generation.load(Ordering::SeqCst);
        let configured =
            !cfg.peer_addrs().is_empty() && protocol::secure::psk_from_config_or_env(&cfg).is_ok();
        if !configured || !cfg.desktop_mode || s.paused.load(Ordering::SeqCst) {
            s.snapshot.lock().unwrap().status = if s.paused.load(Ordering::SeqCst) {
                "Bağlantı duraklatıldı"
            } else if !cfg.desktop_mode {
                "Yalnız klavye/fare modu"
            } else {
                "Önce Ayarlar’dan Windows PC’nizi eşleştirin"
            }
            .into();
            thread::sleep(Duration::from_millis(200));
            continue;
        }
        crate::discovery::start();
        let result = connect(&cfg).and_then(|(channel, id, host, port)| {
            let _route = s.routing.lock().unwrap();
            let current = Config::load()?.unwrap_or_default();
            if generation != s.generation.load(Ordering::SeqCst)
                || current.session_target() != cfg.session_target()
            {
                return Err(io::Error::other("Cihaz seçimi değişti"));
            }
            if !cfg.peer_device_id.is_empty() && cfg.peer_device_id != id {
                return Err(io::Error::other(
                    "Eşleşmiş cihaz kimliği değişti; yeniden eşleştirin",
                ));
            }
            // Only an authenticated peer may update addresses. Never overwrite
            // a pairing the user changed while this connection was in flight.
            let capabilities = channel.peer_capabilities.clone();
            let _ = Config::update(|c| {
                if c.session_target() == cfg.session_target() {
                    c.peer_device_id = id;
                    c.peer_ip = host;
                    c.desktop_port = port;
                    let active = c.active_device_id.clone();
                    if let Some(device) = c.devices.iter_mut().find(|d| d.id == active) {
                        if let Some(caps) = &capabilities {
                            device.platform = caps.platform.clone();
                        }
                        device.capabilities = capabilities;
                    }
                }
            });
            drop(_route);
            session(channel, &cfg, generation)
        });
        {
            let mut snap = s.snapshot.lock().unwrap();
            snap.connected = false;
            snap.ready = false;
            snap.received_clipboard = None;
            snap.status = result
                .err()
                .map(|e| format!("Yeniden bağlanılıyor — {e}"))
                .unwrap_or_else(|| "Yeniden bağlanılıyor…".into());
        }
        s.outgoing.lock().unwrap().take();
        s.socket.lock().unwrap().take();
        s.frame.lock().unwrap().take();
        thread::sleep(Duration::from_millis(500));
    });
}
fn connect(cfg: &Config) -> io::Result<(Channel, String, String, u16)> {
    let key = protocol::secure::psk_from_config_or_env(cfg)?;
    let mut capabilities =
        protocol::capabilities::Capabilities::controller(protocol::devices::Platform::Macos);
    capabilities.local_cursor = cfg.permissions().screen && cfg.permissions().input;
    let candidates = connection_candidates(cfg, &crate::discovery::peers())?;
    let mut last = io::Error::other("PC aynı ağda görünmüyor");
    for (host, port) in candidates {
        if shared().paused.load(Ordering::SeqCst) || !shared().desktop_mode.load(Ordering::SeqCst) {
            return Err(io::Error::other("Bağlantı duraklatıldı"));
        }
        let addr = format!("{}:{}", host.trim_end_matches('.'), port);
        // Discovery yields literal IPv4 addresses first. Stored names are only
        // fallback candidates, with per-address connection deadlines.
        let addresses: Vec<SocketAddr> = match addr.to_socket_addrs() {
            Ok(a) => a.filter(|v| v.is_ipv4()).collect(),
            Err(e) => {
                last = e;
                continue;
            }
        };
        for addr in addresses {
            match TcpStream::connect_timeout(&addr, Duration::from_millis(750)).and_then(|stream| {
                // Apply backpressure to the coalescing queue on a congested LAN.
                socket2::SockRef::from(&stream).set_send_buffer_size(64 * 1024)?;
                *shared().socket.lock().unwrap() = Some(stream.try_clone()?);
                Channel::connect_with_capabilities(stream, &key, &cfg.device_id, &capabilities).map_err(|e| {
                    if e.kind() == io::ErrorKind::UnexpectedEof || e.to_string().contains("version mismatch") {
                        io::Error::other(format!("Windows uygulamasının da 0.5.0 olduğundan emin olun; eski sürümde yalnız klavye/fare modunu kullanın ({e})"))
                    } else { e }
                })
            }) {
                Ok((channel, id)) => return Ok((channel, id, addr.ip().to_string(), port)),
                Err(e) => last = e,
            }
        }
    }
    Err(last)
}
fn session(channel: Channel, cfg: &Config, generation: u64) -> io::Result<()> {
    let negotiated = channel.negotiated;
    let Channel {
        mut reader,
        mut writer,
        shutdown,
        ..
    } = channel;
    let route = shared().current_generation(generation)?;
    let permissions = cfg.permissions();
    shared()
        .allow_screen
        .store(permissions.screen && negotiated.screen, Ordering::SeqCst);
    shared()
        .allow_input
        .store(permissions.input && negotiated.input, Ordering::SeqCst);
    shared().allow_clipboard.store(
        permissions.clipboard && negotiated.clipboard,
        Ordering::SeqCst,
    );
    shared().clipboard.store(
        cfg.clipboard_enabled && permissions.clipboard && negotiated.clipboard,
        Ordering::SeqCst,
    );
    if !negotiated.input {
        shared().input_enabled.store(false, Ordering::SeqCst);
    }
    let queue = Arc::new(DesktopQueue::default());
    *shared().outgoing.lock().unwrap() = Some(queue.clone());
    *shared().socket.lock().unwrap() = Some(shutdown.try_clone()?);
    {
        let mut snap = shared().snapshot.lock().unwrap();
        snap.epoch += 1;
        snap.connected = true;
        snap.local_cursor = negotiated.local_cursor;
        snap.display = None;
        snap.cursor = desktop::Cursor::Embedded;
        snap.device_name = cfg
            .active_device()
            .map(|d| d.name.clone())
            .unwrap_or_else(|| cfg.peer_host.clone());
        snap.ready = false;
        snap.status = if !negotiated.screen {
            "Bu cihaz ekran paylaşımını desteklemiyor"
        } else if !negotiated.input {
            "Bağlandı — yalnız görüntüleme destekleniyor"
        } else {
            "Bağlandı — Ekranı Aç"
        }
        .into();
    }
    shared().metrics.lock().unwrap().reset();
    // The first resync of a new session must not wait out the last one's request.
    *shared().keyframe_requested.lock().unwrap() = None;
    drop(route);
    let settings = cfg.stream.normalized();
    *shared().settings.lock().unwrap() = settings;
    let running = Arc::new(AtomicBool::new(true));
    metrics::diagnostics(negotiated.local_cursor, running.clone());
    let alive = running.clone();
    let target = cfg.session_target();
    let writer_thread = thread::spawn(move || {
        let mut beat = Instant::now() - Duration::from_secs(2);
        let visible = shared().visible.load(Ordering::SeqCst);
        let mut ping_id = 0u64;
        let mut result = writer.send(&Message::Configure(settings)).and_then(|_| {
            writer.send(&Message::Active {
                visible,
                clipboard: shared().clipboard.load(Ordering::SeqCst),
            })
        });
        while result.is_ok() && alive.load(Ordering::SeqCst) {
            if generation != shared().generation.load(Ordering::SeqCst)
                || shared().paused.load(Ordering::SeqCst)
                || !shared().desktop_mode.load(Ordering::SeqCst)
            {
                break;
            }
            if beat.elapsed() >= Duration::from_secs(1) {
                let current = Config::load().ok().flatten().unwrap_or_default();
                if current.session_target() != target {
                    shared().invalidate_target();
                    crate::capture::release_input();
                    break;
                }
                ping_id = ping_id.wrapping_add(1);
                shared().metrics.lock().unwrap().ping(ping_id);
                result = writer.send(&Message::Ping(ping_id));
                beat = Instant::now();
                if result.is_err() {
                    break;
                }
            }
            // Input and ReleaseAll preempt bulk clipboard fragments.
            if let Some(msg) = queue.next(Duration::from_millis(50)) {
                result = writer.send(&msg);
            }
        }
        desktop::shutdown(&shutdown);
        result
    });
    let result = (|| -> io::Result<()> {
        let mut video_assembly = Assembly::default();
        let mut frame_revision = 0;
        let mut clip_assembly = Assembly::default();
        let mut decoder = video::RecoveringDecoder::default();
        let mut resync_pending = false;
        loop {
            let msg = reader.recv()?;
            let mut route = shared().current_generation(generation)?;
            match msg {
                Message::Heartbeat => {}
                Message::Pong(id) => shared().metrics.lock().unwrap().pong(id),
                Message::Stats(stats) => shared().metrics.lock().unwrap().host(stats),
                Message::Cursor(cursor) if negotiated.local_cursor => {
                    if shared().visible.load(Ordering::SeqCst) {
                        shared().snapshot.lock().unwrap().cursor = cursor;
                    }
                }
                Message::Display(d) => {
                    shared().view_revision.fetch_add(1, Ordering::SeqCst);
                    let old = shared().frame.lock().unwrap().take();
                    {
                        let mut snap = shared().snapshot.lock().unwrap();
                        snap.display = Some(d);
                        snap.cursor = desktop::Cursor::Embedded;
                        snap.ready = false;
                    }
                    // Invalidating a VideoToolbox session can itself block.
                    drop(route);
                    drop(old);
                    decoder.reset();
                    video_assembly.clear();
                    route = shared().current_generation(generation)?;
                }
                Message::Status(text) => {
                    if text.contains("durakladı") || text.contains("kullanılamıyor") {
                        shared().snapshot.lock().unwrap().ready = false;
                    }
                    shared().snapshot.lock().unwrap().status = text;
                }
                Message::Video {
                    id,
                    total,
                    offset,
                    data,
                    ..
                } => {
                    if offset == 0 {
                        frame_revision = shared().view_revision.load(Ordering::SeqCst);
                    }
                    if let Some(data) =
                        video_assembly.push(id, total, offset, &data, desktop::MAX_VIDEO)?
                    {
                        let revision = frame_revision;
                        if shared().view_is_current(revision) {
                            // The event tap needs the routing lock to enqueue a
                            // move. Never make it wait on synchronous VideoToolbox.
                            drop(route);
                            let started = Instant::now();
                            let decoded = decoder.decode(&data);
                            route = shared().current_generation(generation)?;
                            if !shared().view_is_current(revision) {
                                continue;
                            }
                            // The last good picture stays up while the host
                            // sends a keyframe to restart from.
                            match decoded.map_err(io::Error::other)? {
                                video::Decoded::Frame(frame) => {
                                    let replaced =
                                        shared().frame.lock().unwrap().replace(frame).is_some();
                                    shared()
                                        .metrics
                                        .lock()
                                        .unwrap()
                                        .decoded(started.elapsed().as_micros() as u64, replaced);
                                    resync_pending = false;
                                }
                                video::Decoded::Pending => {}
                                video::Decoded::Resync(e) => {
                                    resync_pending = true;
                                    shared().snapshot.lock().unwrap().status =
                                        format!("Görüntü çözülemedi, yeni kare isteniyor — {e}");
                                }
                            }
                        }
                    }
                }
                Message::Clipboard {
                    id,
                    total,
                    offset,
                    data,
                } => {
                    if shared().visible.load(Ordering::SeqCst)
                        && shared().clipboard.load(Ordering::SeqCst)
                    {
                        if let Some(bytes) =
                            clip_assembly.push(id, total, offset, &data, desktop::MAX_CLIPBOARD)?
                        {
                            let text = String::from_utf8(bytes).map_err(io::Error::other)?;
                            shared().snapshot.lock().unwrap().received_clipboard = Some((id, text));
                        }
                    } else {
                        clip_assembly.clear();
                    }
                }
                _ => return Err(io::Error::other("Beklenmeyen masaüstü mesajı")),
            }
            drop(route);
            // Retried on every record until a frame decodes: heartbeats and pongs
            // arrive at least every second, while the viewer's watchdog only
            // covers a picture it has already shown. A hidden viewer gets its
            // keyframe from the reveal instead.
            if resync_pending {
                if shared().visible.load(Ordering::SeqCst) {
                    request_keyframe();
                } else {
                    resync_pending = false;
                }
            }
        }
    })();
    running.store(false, Ordering::SeqCst);
    disconnect();
    let _ = writer_thread.join();
    result
}

fn host_name(host: &str) -> String {
    if let Ok(addr) = host.parse::<SocketAddr>() {
        return addr.ip().to_string();
    }
    let host = host
        .rsplit_once(':')
        .filter(|(head, port)| !head.contains(':') && port.parse::<u16>().is_ok())
        .map(|v| v.0)
        .unwrap_or(host);
    host.trim_end_matches('.').into()
}
fn connection_candidates(
    cfg: &Config,
    peers: &[crate::discovery::DiscoveredPeer],
) -> io::Result<Vec<(String, u16)>> {
    let mut candidates = vec![];
    for p in peers.iter().filter(|p| {
        (!cfg.peer_device_id.is_empty() && p.device_id == cfg.peer_device_id)
            || (cfg.peer_device_id.is_empty()
                && (p.hostname.trim_end_matches('.') == host_name(&cfg.peer_host)
                    || p.host == cfg.peer_ip
                    || p.host == host_name(&cfg.peer_host)))
    }) {
        if let Some(port) = p.desktop_port {
            candidates.push((p.host.clone(), port));
        } else {
            return Err(io::Error::other(
                "Windows uygulamasını güncelleyin; yalnız klavye/fare modu kullanılabilir",
            ));
        }
    }
    for host in [&cfg.peer_ip, &cfg.peer_host] {
        let host = host_name(host);
        if !host.is_empty() && !candidates.contains(&(host.clone(), cfg.desktop_port)) {
            candidates.push((host, cfg.desktop_port));
        }
    }
    Ok(candidates)
}
#[cfg(test)]
mod switching_tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn switching_closes_old_socket_and_discards_queues_clipboard_and_display() {
        let s = Shared::new(&Config::default());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        *s.socket.lock().unwrap() = Some(client);
        *s.outgoing.lock().unwrap() = Some(Arc::new(DesktopQueue::default()));
        s.visible.store(true, Ordering::SeqCst);
        s.viewer_armed.store(true, Ordering::SeqCst);
        {
            let mut snap = s.snapshot.lock().unwrap();
            snap.connected = true;
            snap.ready = true;
            snap.received_clipboard = Some((1, "private clipboard".into()));
        }
        s.invalidate_target();
        assert!(matches!(server.read(&mut [0]), Ok(0)));
        assert!(s.outgoing.lock().unwrap().is_none());
        assert!(!s.visible.load(Ordering::SeqCst));
        assert!(!s.viewer_armed.load(Ordering::SeqCst));
        assert!(!s.input_enabled.load(Ordering::SeqCst));
        let snap = s.snapshot.lock().unwrap();
        assert!(!snap.ready && !snap.connected);
        assert!(snap.received_clipboard.is_none() && snap.display.is_none());
    }

    #[test]
    fn delayed_sessions_cannot_publish_after_a_target_change_or_a_return_to_it() {
        let s = Shared::new(&Config::default());
        let generation = s.generation.load(Ordering::SeqCst);
        assert!(s.current_generation(generation).is_ok());
        s.invalidate_target();
        assert!(s.current_generation(generation).is_err());
        s.invalidate_target();
        assert!(s.current_generation(generation).is_err());
        assert!(s
            .current_generation(s.generation.load(Ordering::SeqCst))
            .is_ok());
    }

    #[test]
    fn a_delayed_frame_cannot_rearm_input_after_hide_and_reveal() {
        let s = Shared::new(&Config::default());
        s.visible.store(true, Ordering::SeqCst);
        let revision = s.view_revision.load(Ordering::SeqCst);
        assert!(s.view_is_current(revision));
        s.visible.store(false, Ordering::SeqCst);
        assert!(!s.view_is_current(revision));
        s.view_revision.fetch_add(2, Ordering::SeqCst);
        s.visible.store(true, Ordering::SeqCst);
        assert!(!s.view_is_current(revision));
        assert!(s.view_is_current(revision + 2));
        s.invalidate_target();
        assert!(!s.view_is_current(revision + 2));
    }

    #[test]
    fn permissions_block_input_and_clipboard_but_still_allow_release_all() {
        let s = Shared::new(&Config::default());
        let queue = Arc::new(DesktopQueue::default());
        *s.outgoing.lock().unwrap() = Some(queue.clone());
        s.allow_input.store(false, Ordering::SeqCst);
        s.allow_clipboard.store(false, Ordering::SeqCst);
        assert!(s.enqueue(Message::Absolute { x: 1, y: 2 }));
        assert!(s.enqueue(Message::Input(protocol::InputEvent::MouseMove {
            dx: 1,
            dy: 1
        })));
        assert!(s.enqueue(Message::Clipboard {
            id: 1,
            total: 1,
            offset: 0,
            data: vec![1]
        }));
        assert!(queue.next(Duration::ZERO).is_none());
        assert!(s.enqueue(Message::ReleaseAll));
        assert_eq!(queue.next(Duration::ZERO), Some(Message::ReleaseAll));
    }

    #[test]
    fn keyframe_requests_toggle_active_only_while_visible_and_are_rate_limited() {
        let s = Shared::new(&Config::default());
        let queue = Arc::new(DesktopQueue::default());
        *s.outgoing.lock().unwrap() = Some(queue.clone());
        let t = Instant::now();
        assert!(s.request_keyframe(t));
        assert!(
            queue.next(Duration::ZERO).is_none(),
            "a hidden viewer must stay hidden on the host"
        );
        s.visible.store(true, Ordering::SeqCst);
        assert!(s.request_keyframe(t));
        assert!(matches!(
            queue.next(Duration::ZERO).unwrap(),
            Message::Active { visible: false, .. }
        ));
        assert!(matches!(
            queue.next(Duration::ZERO).unwrap(),
            Message::Active { visible: true, .. }
        ));
        assert!(s.request_keyframe(t + KEYFRAME_RETRY / 2));
        assert!(queue.next(Duration::ZERO).is_none());
        assert!(s.request_keyframe(t + KEYFRAME_RETRY));
        assert!(matches!(
            queue.next(Duration::ZERO).unwrap(),
            Message::Active { visible: false, .. }
        ));
    }

    #[test]
    fn a_full_queue_reports_overflow_so_the_session_restarts() {
        let s = Shared::new(&Config::default());
        let queue = Arc::new(DesktopQueue::default());
        while queue.push(Message::ReleaseAll) {}
        *s.outgoing.lock().unwrap() = Some(queue);
        s.visible.store(true, Ordering::SeqCst);
        assert!(!s.request_keyframe(Instant::now()));
    }
}

#[cfg(test)]
mod rediscovery_tests {
    use super::*;
    fn peer(id: &str, host: &str) -> crate::discovery::DiscoveredPeer {
        crate::discovery::DiscoveredPeer {
            fullname: "pc._keyboard-it._tcp.local.".into(),
            name: "PC".into(),
            host: host.into(),
            hostname: "pc.local".into(),
            port: 5599,
            pair_port: Some(5600),
            desktop_port: Some(6000),
            device_id: id.into(),
        }
    }
    #[test]
    fn dhcp_change_uses_identity_before_stale_address() {
        let cfg = Config {
            peer_device_id: "trusted-id".into(),
            peer_host: "old-name.local".into(),
            peer_ip: "192.168.0.2".into(),
            ..Default::default()
        };
        let found = connection_candidates(
            &cfg,
            &[
                peer("other", "192.168.0.99"),
                peer("trusted-id", "192.168.0.8"),
            ],
        )
        .unwrap();
        assert_eq!(found[0], ("192.168.0.8".into(), 6000));
        assert!(!found.iter().any(|p| p.0 == "192.168.0.99"));
    }
    #[test]
    fn old_host_with_explicit_input_port_can_migrate_without_pairing() {
        let cfg = Config {
            peer_host: "pc.local:5599".into(),
            ..Default::default()
        };
        assert_eq!(
            connection_candidates(&cfg, &[peer("new-id", "192.168.0.8")]).unwrap()[0],
            ("192.168.0.8".into(), 6000)
        );
        assert_eq!(
            connection_candidates(&cfg, &[]).unwrap(),
            vec![("pc.local".into(), 5601)]
        );
    }
}
