//! TOC: Handle/start_with_access (stoppable desktop listener; unauthenticated sockets
//! never replace live sessions) · host_capabilities · run (Windows: session.rs;
//! macOS/Linux: input-only) · tests.
#[cfg(not(windows))]
use protocol::desktop::Message;
use protocol::{
    access::AccessStore,
    capabilities::Capabilities,
    config::Config,
    desktop::{self, Channel},
};
use std::{
    io,
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};
#[cfg(any(windows, test))]
mod bitrate;
#[cfg(windows)]
mod capture;
#[cfg(windows)]
mod clipboard;
#[cfg(windows)]
mod encode;
#[cfg(windows)]
mod gpu;
#[cfg(any(windows, test))]
mod outbox;
#[cfg(windows)]
mod pipeline;
#[cfg(all(test, windows))]
mod probe;
#[cfg(any(windows, test))]
mod schedule;
#[cfg(windows)]
mod session;
#[cfg(windows)]
use session::run;

pub struct Handle {
    pub port: u16,
    stop: Arc<AtomicBool>,
    live: Arc<Mutex<Option<TcpStream>>>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Drop for Handle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(s) = self.live.lock().unwrap().take() {
            desktop::shutdown(&s);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
#[cfg(all(test, not(windows)))]
pub fn start(
    cfg: &Config,
    on_conn: Arc<dyn Fn(crate::serve::ConnStatus) + Send + Sync>,
) -> io::Result<Handle> {
    start_with_access(cfg, AccessStore::in_memory(&cfg.shared_secret), on_conn)
}

pub fn start_with_access(
    cfg: &Config,
    access: Arc<AccessStore>,
    on_conn: Arc<dyn Fn(crate::serve::ConnStatus) + Send + Sync>,
) -> io::Result<Handle> {
    let listener = TcpListener::bind(("0.0.0.0", cfg.desktop_port))
        .or_else(|_| TcpListener::bind(("0.0.0.0", 0)))?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let live = Arc::new(Mutex::new(None::<TcpStream>));
    let s = stop.clone();
    let l = live.clone();
    let cfg = cfg.clone();
    // Bound concurrent unauthenticated handshakes, each with a five-second timeout.
    let pending = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let t = thread::spawn(move || {
        while !s.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((socket, _)) => {
                    if pending.fetch_add(1, Ordering::SeqCst) >= 4 {
                        pending.fetch_sub(1, Ordering::SeqCst);
                        continue;
                    }
                    let cfg = cfg.clone();
                    let s = s.clone();
                    let l = l.clone();
                    let pending = pending.clone();
                    let on_conn = on_conn.clone();
                    let access = access.clone();
                    thread::spawn(move || {
                        let keys = access.authentication_keys();
                        let psks: Vec<_> = keys.iter().map(|k| k.key).collect();
                        let capabilities = host_capabilities();
                        let authenticated =
                            Channel::accept(socket, &psks, &cfg.device_id, &capabilities);
                        pending.fetch_sub(1, Ordering::SeqCst);
                        let (channel, peer_id, key_index) = match authenticated {
                            Ok(v) => v,
                            Err(e) => {
                                crate::diag::plog!("desktop authentication failed: {e}");
                                return;
                            }
                        };
                        if !keys[key_index].device_id.is_empty()
                            && keys[key_index].device_id != peer_id
                        {
                            return;
                        }
                        // The slot stays locked until ownership has transferred, preventing
                        // the old cleanup from touching keys belonging to this connection.
                        let authorized =
                            access.attach_with(&keys[key_index], &channel.shutdown, || {
                                let mut slot = l.lock().unwrap();
                                if s.load(Ordering::SeqCst) {
                                    return Err(io::Error::other("Listener stopped"));
                                }
                                if let Some(old) = slot.take() {
                                    desktop::shutdown(&old);
                                }
                                let clone = channel.shutdown.try_clone()?;
                                *slot = Some(clone);
                                Ok(crate::inject::acquire())
                            });
                        let Ok((lease, generation)) = authorized else {
                            return;
                        };
                        crate::diag::plog!("desktop session started");
                        on_conn(crate::serve::ConnStatus::Connected);
                        let socket = channel.shutdown.try_clone().ok();
                        if let Err(e) = run(channel, &s, generation, lease) {
                            crate::diag::plog!("desktop session ended: {e}");
                        }
                        if crate::inject::owned(generation) {
                            on_conn(crate::serve::ConnStatus::Disconnected);
                        }
                        crate::inject::retire(generation);
                        if let Some(socket) = socket {
                            desktop::shutdown(&socket);
                        }
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(50))
                }
                Err(_) => thread::sleep(Duration::from_millis(100)),
            }
        }
    });
    Ok(Handle {
        port,
        stop,
        live,
        thread: Some(t),
    })
}

fn host_capabilities() -> Capabilities {
    #[cfg(windows)]
    {
        let mut caps = Capabilities::host(protocol::devices::Platform::Windows);
        let input = crate::inject::capabilities();
        caps.receive_input = input.receive_input;
        caps.text_input = input.text_input;
        caps.local_cursor = input.receive_input;
        caps
    }
    #[cfg(not(windows))]
    {
        crate::inject::capabilities()
    }
}

#[cfg(not(windows))]
fn run(
    mut channel: Channel,
    stop: &AtomicBool,
    owner: u64,
    lease: Arc<protocol::access::SessionLease>,
) -> io::Result<()> {
    channel.writer.send(&Message::Status(
        "Bu cihaz yalnız klavye/fare alıcısıdır; ekran ve pano aktarımı yok.".into(),
    ))?;
    let mut active = false;
    while !stop.load(Ordering::SeqCst) && crate::inject::owned(owner) {
        match channel.reader.recv()? {
            Message::Active {visible, ..} => {
                active = visible;
                if !active { crate::inject::release(owner); }
            }
            Message::Input(event) if active && channel.negotiated.input => {
                if !lease.dispatch(|| crate::inject::event(owner, event))? { break; }
            }
            Message::TextInput(text) if active && channel.negotiated.text_input => {
                if !lease.dispatch(|| crate::inject::text(owner, &text))?? { break; }
            }
            Message::Input(_) | Message::TextInput(_) => {},
            Message::ReleaseAll => crate::inject::release(owner),
            Message::Heartbeat => {},
            Message::Ping(id) => channel.writer.send(&Message::Pong(id))?,
            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "Unsupported input-only record")),
        }
        channel.writer.send(&Message::Heartbeat)?;
    }
    Ok(())
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;
    #[test]
    fn mobile_input_only_session_dispatches_and_revocation_releases_the_backend() {
        use std::time::Instant;
        use protocol::{InputEvent, KeyEvent, MsgType};
        struct Recording(Arc<Mutex<Vec<String>>>);
        impl crate::input::InputBackend for Recording {
            fn platform(&self) -> protocol::devices::Platform { protocol::devices::Platform::Macos }
            fn event(&mut self, event: InputEvent) -> io::Result<()> {self.0.lock().unwrap().push(format!("{event:?}"));Ok(())}
            fn supports_text(&self) -> bool {true}
            fn text(&mut self, text: &str) -> io::Result<()> {self.0.lock().unwrap().push(text.into());Ok(())}
        }
        let _guard=crate::inject::TEST_CONTROLLER.lock().unwrap();
        crate::inject::disconnect();
        let records=Arc::new(Mutex::new(Vec::new()));
        crate::inject::set_backend(Box::new(Recording(records.clone()))).unwrap();
        let access=AccessStore::in_memory("");let secret=access.grant("Android","android-id").unwrap();
        let cfg=Config{desktop_port:0,device_id:"mac-id".into(),..Default::default()};
        let host=start_with_access(&cfg,access.clone(),Arc::new(|_|{})).unwrap();
        let target=controller_client::Target{name:"Mac".into(),host:"127.0.0.1".into(),port:5599,desktop_port:host.port,device_id:"mac-id".into(),secret};
        let session=controller_client::Session::connect(&target,"android-id").unwrap();
        session.input(InputEvent::Key(KeyEvent{msg:MsgType::Down,hid_usage:4,modifiers:0})).unwrap();
        session.text("Türkçe 👋").unwrap();
        let deadline=Instant::now()+Duration::from_secs(2);
        while !records.lock().unwrap().iter().any(|s|s=="Türkçe 👋") {
            assert!(Instant::now()<deadline,"input-only host did not dispatch");thread::sleep(Duration::from_millis(5));
        }
        assert!(records.lock().unwrap().iter().any(|s|s.contains("Up")),"text must release held shortcut keys");
        access.revoke_all().unwrap();
        let count=records.lock().unwrap().len();
        let _=session.input(InputEvent::MouseMove{dx:123,dy:456});
        thread::sleep(Duration::from_millis(30));assert_eq!(records.lock().unwrap().len(),count);
        session.close();drop(session);drop(host);crate::inject::disconnect();
        crate::inject::set_backend(Box::new(crate::input::DryRun)).unwrap();
    }

    #[test]
    fn revocation_and_identity_binding_cannot_displace_another_authenticated_controller() {
        let _guard = crate::inject::TEST_CONTROLLER.lock().unwrap();
        let access = AccessStore::in_memory("");
        let key_a = protocol::secure::psk_from_secret(&access.grant("Mac A", "a").unwrap());
        let key_b = protocol::secure::psk_from_secret(&access.grant("Mac B", "b").unwrap());
        let credentials = access.authentication_keys();
        let cfg = Config {
            device_id: "pc".into(),
            desktop_port: 0,
            ..Default::default()
        };
        let handle = start_with_access(&cfg, access.clone(), Arc::new(|_| {})).unwrap();
        let addr = ("127.0.0.1", handle.port);
        let (mut a, _) =
            Channel::connect(TcpStream::connect(addr).unwrap(), &key_a, "a", true).unwrap();
        assert!(matches!(a.reader.recv().unwrap(), Message::Status(_)));
        let (mut b, _) =
            Channel::connect(TcpStream::connect(addr).unwrap(), &key_b, "b", true).unwrap();
        assert!(matches!(b.reader.recv().unwrap(), Message::Status(_)));
        assert!(a.reader.recv().is_err());
        access
            .revoke(&credentials.iter().find(|k| k.device_id == "a").unwrap().id)
            .unwrap();
        assert!(Channel::connect(TcpStream::connect(addr).unwrap(), &key_a, "a", true).is_err());
        let (mut forged, _) = Channel::connect(
            TcpStream::connect(addr).unwrap(),
            &key_b,
            "wrong-identity",
            true,
        )
        .unwrap();
        assert!(forged.reader.recv().is_err());
        b.writer.send(&Message::Heartbeat).unwrap();
        assert_eq!(b.reader.recv().unwrap(), Message::Heartbeat);
        access
            .revoke(&credentials.iter().find(|k| k.device_id == "b").unwrap().id)
            .unwrap();
        assert!(b.reader.recv().is_err());
        drop(handle);
    }
    #[test]
    fn authenticated_reconnect_survives_bad_key_and_port_collision_then_stops() {
        let _guard = crate::inject::TEST_CONTROLLER.lock().unwrap();
        let busy = TcpListener::bind("0.0.0.0:0").unwrap();
        let cfg = Config {
            device_id: "test-pc".into(),
            shared_secret: "session-test".into(),
            desktop_port: busy.local_addr().unwrap().port(),
            ..Config::default()
        };
        let handle = start(&cfg, Arc::new(|_| {})).unwrap();
        assert_ne!(handle.port, cfg.desktop_port);
        let addr = ("127.0.0.1", handle.port);
        let psk = protocol::secure::psk_from_secret(&cfg.shared_secret);
        let (mut first, id) =
            Channel::connect(TcpStream::connect(addr).unwrap(), &psk, "test-mac", true).unwrap();
        assert_eq!(id, cfg.device_id);
        assert!(matches!(first.reader.recv().unwrap(), Message::Status(_)));
        let idle = TcpStream::connect(addr).unwrap();
        assert!(Channel::connect(
            TcpStream::connect(addr).unwrap(),
            &[0; 32],
            "wrong-key",
            true
        )
        .is_err());
        first.writer.send(&Message::Heartbeat).unwrap();
        assert_eq!(first.reader.recv().unwrap(), Message::Heartbeat);
        let (mut second, _) =
            Channel::connect(TcpStream::connect(addr).unwrap(), &psk, "test-mac", true).unwrap();
        assert!(matches!(second.reader.recv().unwrap(), Message::Status(_)));
        assert!(first.reader.recv().is_err());
        second.writer.send(&Message::Heartbeat).unwrap();
        assert_eq!(second.reader.recv().unwrap(), Message::Heartbeat);
        drop(idle);
        drop(handle);
        assert!(second.reader.recv().is_err());
    }
}
