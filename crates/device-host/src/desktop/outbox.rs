//! TOC: Outbox (the only writer of one desktop session) · control lane that preempts
//! video, with only reassembly-neutral records interleaved between chunks · Display
//! as a frame barrier · bounded frame queue · idle heartbeat · wire timing · tests.
use super::bitrate::Leaving;
use protocol::desktop::{self, Message, Writer};
use std::{
    collections::VecDeque,
    io,
    net::TcpStream,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

const CONTROL_LIMIT: usize = 256;
// busy() only observes writes handed to TCP. A growing kernel queue can
// therefore hide a stalled link for many frames. Allow about two average
// 1080p60 frames before the writer applies backpressure to capture.
const SEND_BUFFER: usize = 64 * 1024;
/// Encoded frames are never dropped mid-stream by the capture loop: it stops
/// encoding while a frame is still on the wire. Only an async encoder's few
/// in-flight outputs can queue behind it.
pub const FRAME_LIMIT: usize = 3;

#[derive(Default)]
struct State {
    control: VecDeque<Message>,
    frames: VecDeque<Vec<Message>>,
    sending: bool,
    /// Start and size of the oldest frame that has not left yet.
    leaving: Option<(Instant, usize)>,
    closed: Option<String>,
    wire_frames: u64,
    wire_us: u64,
}
impl State {
    /// Call after every change to `frames` or `sending`.
    fn track(&mut self, restart: bool) {
        let next = self.frames.front().map(|chunks| (Instant::now(), video_bytes(chunks)));
        if restart || self.leaving.is_none() {
            self.leaving = next;
        } else if !self.sending && next.is_none() {
            self.leaving = None;
        }
    }
}
fn video_bytes(chunks: &[Message]) -> usize {
    chunks
        .iter()
        .map(|chunk| match chunk {
            Message::Video { data, .. } => data.len(),
            _ => 0,
        })
        .sum()
}
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}
impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
    fn close(&self, reason: String, socket: &TcpStream) {
        self.lock().closed.get_or_insert(reason);
        self.wake.notify_all();
        desktop::shutdown(socket);
    }
}

/// Socket writes used to happen inside the capture loop, so a slow Wi-Fi link
/// blocked capture, heartbeats and pongs together, and every frame produced in
/// the meantime queued up as seconds of latency.
pub struct Outbox {
    shared: Arc<Shared>,
    socket: TcpStream,
    thread: Option<thread::JoinHandle<()>>,
}
impl Outbox {
    pub fn start(writer: Writer, socket: TcpStream, heartbeat: Duration) -> io::Result<Self> {
        socket2::SockRef::from(&socket).set_send_buffer_size(SEND_BUFFER)?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
        });
        let worker = shared.clone();
        let worker_socket = socket.try_clone()?;
        let thread = thread::spawn(move || {
            let reason = pump(&worker, writer, heartbeat);
            worker.close(reason, &worker_socket);
            let mut state = worker.lock();
            state.control.clear();
            state.frames.clear();
            state.sending = false;
            state.leaving = None;
        });
        Ok(Self {
            shared,
            socket,
            thread: Some(thread),
        })
    }
    pub fn send(&self, msg: Message) -> io::Result<()> {
        self.push(msg, false)
    }
    /// Display clears the peer's video reassembly, so it must never land between
    /// the chunks of a frame; frames queued for the previous picture are dropped
    /// so a stale keyframe cannot follow the new Display.
    pub fn announce(&self, display: Message) -> io::Result<()> {
        self.push(display, true)
    }
    fn push(&self, msg: Message, barrier: bool) -> io::Result<()> {
        let mut state = self.shared.lock();
        if let Some(reason) = &state.closed {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, reason.clone()));
        }
        if barrier {
            state.frames.clear();
            state.track(false);
        }
        if state.control.len() >= CONTROL_LIMIT {
            drop(state);
            self.shared
                .close("desktop control queue overflow".into(), &self.socket);
            return Err(io::Error::other("desktop control queue overflow"));
        }
        state.control.push_back(msg);
        drop(state);
        self.shared.wake.notify_all();
        Ok(())
    }
    /// None when no frame is queued or being written.
    pub fn busy(&self) -> Option<Leaving> {
        let leaving = self.shared.lock().leaving;
        leaving.map(|(since, bytes)| Leaving { waited: since.elapsed(), bytes })
    }
    /// False means the queue was full: every frame not yet on the wire was
    /// discarded and the stream must restart from a keyframe.
    pub fn frame(&self, chunks: Vec<Message>) -> io::Result<bool> {
        let mut state = self.shared.lock();
        if let Some(reason) = &state.closed {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, reason.clone()));
        }
        if state.frames.len() >= FRAME_LIMIT {
            state.frames.clear();
            state.track(false);
            return Ok(false);
        }
        state.frames.push_back(chunks);
        state.track(false);
        drop(state);
        self.shared.wake.notify_all();
        Ok(true)
    }
    pub fn closed(&self) -> Option<String> {
        self.shared.lock().closed.clone()
    }
    /// Frames fully written and their summed wire time since the last call.
    pub fn take_wire_stats(&self) -> (u64, u64) {
        let mut state = self.shared.lock();
        (
            std::mem::take(&mut state.wire_frames),
            std::mem::take(&mut state.wire_us),
        )
    }
}
impl Drop for Outbox {
    fn drop(&mut self) {
        self.shared
            .close("desktop session closed".into(), &self.socket);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

enum Next {
    Control(Message),
    Frame(Vec<Message>),
}
fn pump(shared: &Shared, mut writer: Writer, heartbeat: Duration) -> String {
    let mut last = Instant::now();
    loop {
        let next = {
            let mut state = shared.lock();
            loop {
                if let Some(reason) = &state.closed {
                    return reason.clone();
                }
                if let Some(msg) = state.control.pop_front() {
                    break Next::Control(msg);
                }
                if let Some(frame) = state.frames.pop_front() {
                    state.sending = true;
                    break Next::Frame(frame);
                }
                let wait = heartbeat.saturating_sub(last.elapsed());
                if wait.is_zero() {
                    break Next::Control(Message::Heartbeat);
                }
                state = shared.wake.wait_timeout(state, wait).unwrap().0;
            }
        };
        let result = match next {
            Next::Control(msg) => writer.send(&msg),
            Next::Frame(chunks) => {
                let started = Instant::now();
                let result = chunks.iter().try_for_each(|chunk| {
                    writer.send(chunk)?;
                    control(shared, &mut writer)
                });
                let mut state = shared.lock();
                state.sending = false;
                state.track(true);
                state.wire_frames += 1;
                state.wire_us += started.elapsed().as_micros() as u64;
                drop(state);
                shared.wake.notify_all();
                result
            }
        };
        if let Err(e) = result {
            return format!("desktop write: {e}");
        }
        last = Instant::now();
    }
}
/// Both clients reset video reassembly on Display, and clipboard chunks would
/// stretch a frame past the peer's transfer deadline on a slow link.
fn interleavable(msg: &Message) -> bool {
    matches!(
        msg,
        Message::Pong(_) | Message::Heartbeat | Message::Status(_) | Message::Stats(_)
    )
}
/// Pongs and status go out between the chunks of a large keyframe instead of
/// waiting behind it; anything else keeps its place until the frame ends.
fn control(shared: &Shared, writer: &mut Writer) -> io::Result<()> {
    loop {
        let msg = {
            let mut state = shared.lock();
            if let Some(reason) = &state.closed {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, reason.clone()));
            }
            let urgent = state.control.iter().position(interleavable);
            urgent.and_then(|i| state.control.remove(i))
        };
        match msg {
            Some(msg) => writer.send(&msg)?,
            None => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::desktop::{video_chunks, Channel, Reader};
    use std::net::TcpListener;

    /// Small socket buffers make a stalled peer block the writer deterministically.
    fn pair(heartbeat: Duration) -> (Outbox, Reader, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let host = thread::spawn(move || {
            let socket = listener.accept().unwrap().0;
            Channel::connect(socket, &[5; 32], "pc", false).unwrap()
        });
        let client =
            socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        client.set_recv_buffer_size(32 * 1024).unwrap();
        client.connect(&addr.into()).unwrap();
        let (client, _) = Channel::connect(client.into(), &[5; 32], "mac", true).unwrap();
        let (host, _) = host.join().unwrap();
        let socket = host.shutdown.try_clone().unwrap();
        let outbox = Outbox::start(host.writer, host.shutdown, heartbeat).unwrap();
        (outbox, client.reader, socket)
    }

    #[test]
    fn idle_session_heartbeats_without_a_capture_loop() {
        let (_outbox, mut reader, _) = pair(Duration::from_millis(40));
        let started = Instant::now();
        assert_eq!(reader.recv().unwrap(), Message::Heartbeat);
        assert_eq!(reader.recv().unwrap(), Message::Heartbeat);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn control_records_interleave_with_a_large_keyframe() {
        let (outbox, mut reader, _) = pair(Duration::from_secs(60));
        let data = vec![9; 64 * desktop::CHUNK];
        outbox.frame(video_chunks(1, true, &data).unwrap()).unwrap();
        thread::sleep(Duration::from_millis(100));
        outbox.send(Message::Pong(7)).unwrap();
        let mut order = vec![];
        let mut video = 0;
        while video < 64 {
            match reader.recv().unwrap() {
                Message::Video { .. } => {
                    video += 1;
                    order.push('v');
                }
                Message::Pong(7) => order.push('p'),
                other => panic!("unexpected {other:?}"),
            }
        }
        let pong = order
            .iter()
            .position(|c| *c == 'p')
            .expect("pong delivered");
        assert!(
            pong < order.len() - 1,
            "pong waited for the whole frame: {order:?}"
        );
    }

    #[test]
    fn display_and_clipboard_never_split_a_frame_and_stale_frames_are_dropped() {
        let (outbox, mut reader, _) = pair(Duration::from_secs(60));
        let data = vec![9; 64 * desktop::CHUNK];
        outbox.frame(video_chunks(1, true, &data).unwrap()).unwrap();
        outbox
            .frame(video_chunks(2, true, &[0, 0, 1, 0x65]).unwrap())
            .unwrap();
        thread::sleep(Duration::from_millis(100));
        let display = desktop::Display {
            width: 1280,
            height: 720,
            left: 0,
            top: 0,
            source_width: 1280,
            source_height: 720,
        };
        let clip = desktop::clipboard_chunks(1, "x").unwrap().remove(0);
        outbox.send(clip).unwrap();
        outbox.announce(Message::Display(display.clone())).unwrap();
        outbox.send(Message::Pong(3)).unwrap();
        outbox
            .frame(video_chunks(3, true, &[0, 0, 1, 0x65]).unwrap())
            .unwrap();
        let mut order: Vec<String> = vec![];
        loop {
            match reader.recv().unwrap() {
                Message::Video {
                    id,
                    offset,
                    data,
                    total,
                    ..
                } => {
                    let last = offset as usize + data.len() == total as usize;
                    order.push(format!("v{id}{}", if last { "!" } else { "" }));
                    if id == 3 {
                        break;
                    }
                }
                Message::Display(d) => {
                    assert_eq!(d, display);
                    order.push("d".into());
                }
                Message::Clipboard { .. } => order.push("c".into()),
                Message::Pong(3) => order.push("p".into()),
                other => panic!("unexpected {other:?}"),
            }
        }
        let at = |tag: &str| order.iter().position(|t| t == tag).unwrap();
        assert!(
            !order.iter().any(|t| t.starts_with("v2")),
            "stale frame sent: {order:?}"
        );
        assert!(at("v1!") < at("c"), "clipboard split the frame: {order:?}");
        assert!(at("c") < at("d") && at("d") < at("v3!"), "{order:?}");
        assert!(
            at("p") < at("v1!"),
            "pong waited behind the frame: {order:?}"
        );
    }

    #[test]
    fn stalled_peer_bounds_the_queue_and_reports_busy() {
        let (outbox, mut reader, _) = pair(Duration::from_secs(60));
        let big = vec![1; desktop::MAX_VIDEO];
        outbox.frame(video_chunks(1, true, &big).unwrap()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while outbox.busy().is_none() {
            assert!(Instant::now() < deadline, "writer never became busy");
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(100));
        assert!(
            outbox
                .busy()
                .is_some_and(|f| f.waited >= Duration::from_millis(100) && f.bytes == big.len()),
            "a blocked write must keep the outbox busy"
        );
        let small = video_chunks(2, false, &[0, 0, 1, 0x41]).unwrap();
        for _ in 0..FRAME_LIMIT {
            assert!(outbox.frame(small.clone()).unwrap());
        }
        assert!(
            !outbox.frame(small).unwrap(),
            "overflow must ask for a keyframe"
        );
        loop {
            if let Message::Video {
                id,
                total,
                offset,
                data,
                ..
            } = reader.recv().unwrap()
            {
                assert_eq!(id, 1, "discarded frames must never reach the peer");
                if offset as usize + data.len() == total as usize {
                    break;
                }
            }
        }
        outbox.send(Message::Pong(1)).unwrap();
        assert_eq!(reader.recv().unwrap(), Message::Pong(1));
        assert!(outbox.busy().is_none());
        assert_eq!(outbox.take_wire_stats().0, 1);
    }

    #[test]
    fn write_failure_closes_with_a_reason() {
        let (outbox, reader, socket) = pair(Duration::from_millis(20));
        drop(reader);
        desktop::shutdown(&socket);
        let deadline = Instant::now() + Duration::from_secs(2);
        while outbox.closed().is_none() {
            assert!(Instant::now() < deadline, "closed socket not detected");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(outbox.send(Message::Heartbeat).is_err());
        assert!(outbox.frame(vec![]).is_err());
    }
}
