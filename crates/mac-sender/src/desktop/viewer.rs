//! All AppKit access stays on the main thread. A focus check is also made on
//! every captured event, not just the timer, to avoid leaking keys across Spaces.
use super::{send, set_visible, shared};
use core_graphics::event::CallbackResult;
use core_graphics::event::{CGEvent, CGEventFlags, CGEventType, EventField};
use objc2::{
    class, define_class, msg_send, rc::Retained, runtime::ProtocolObject, sel, DefinedClass,
    MainThreadOnly,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSCursor, NSEvent,
    NSPasteboard, NSPasteboardTypeString, NSSavePanel, NSTextField, NSView, NSWindow,
    NSWindowCollectionBehavior, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{
    ns_string, MainThreadMarker, NSNotification, NSObject, NSObjectProtocol, NSPoint, NSRect,
    NSRunLoop, NSRunLoopCommonModes, NSSize, NSString, NSTimer,
};
use objc2_quartz_core::{CADisplayLink, CAFrameRateRange, CALayer};
use protocol::{
    desktop::{ClipboardSync, Message},
    InputEvent, KeyEvent, MsgType,
};
use std::{
    cell::{Cell, RefCell},
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

/// Input pauses once the picture is this old; the session itself stays up.
const FROZEN: Duration = Duration::from_secs(3);
/// No picture despite keyframe requests: the host's stream is stuck.
const GIVE_UP: Duration = Duration::from_secs(15);
const STALLED: &str = "Görüntü bekleniyor — son görüntü korunuyor…";

/// Marks a stall once. True means input was live and must be released.
fn pause_for_stall(snap: &mut super::Snapshot, saved: &mut Option<String>) -> bool {
    if !std::mem::replace(&mut snap.ready, false) {
        return false;
    }
    *saved = Some(std::mem::replace(&mut snap.status, STALLED.into()));
    true
}
/// A presented frame ends a stall. Host status that arrived meanwhile wins.
fn resume_after_stall(snap: &mut super::Snapshot, saved: &mut Option<String>) {
    if let Some(before) = saved.take() {
        if snap.status == STALLED {
            snap.status = before;
        }
    }
}

thread_local! { static VIEWER:RefCell<Option<Retained<Viewer>>>=const {RefCell::new(None)}; static FN:RefCell<(bool,Option<Instant>)>=const {RefCell::new((false,None))}; }
struct Ivars {
    window: Retained<NSWindow>,
    view: Retained<NSView>,
    layer: Retained<CALayer>,
    label: Retained<NSTextField>,
    clipboard: RefCell<ClipboardSync>,
    last_active: Cell<bool>,
    last_frame: Cell<Option<Instant>>,
    /// The status a stall replaced, restored when frames resume.
    stalled_status: RefCell<Option<String>>,
    last_connection: Cell<u64>,
    last_target: Cell<u64>,
    last_clipboard: Cell<bool>,
    cursor_hidden: Cell<bool>,
    display_link: RefCell<Option<Retained<CADisplayLink>>>,
    stats_label: Retained<NSTextField>,
}
define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind=MainThreadOnly]
    #[name="KbItDesktopViewer"]
    #[ivars=Ivars]
    struct Viewer;
    unsafe impl NSObjectProtocol for Viewer {}
    unsafe impl NSWindowDelegate for Viewer {
        #[unsafe(method(windowDidResignKey:))]
        fn resigned(&self,_n:&NSNotification) { self.deactivate(); }
        #[unsafe(method(windowWillClose:))]
        fn closing(&self,_n:&NSNotification) {
            self.deactivate();
            NSApplication::sharedApplication(self.mtm()).setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        }
    }
    impl Viewer {
        #[unsafe(method(tick:))]
        fn tick(&self,_timer:&NSTimer) { self.update(); }
        #[unsafe(method(displayTick:))]
        fn display_tick(&self, _link: &CADisplayLink) { self.present_frame(); }
        #[unsafe(method(fallbackTick:))]
        fn fallback_tick(&self, _timer: &NSTimer) { self.present_frame(); }
    }
);
impl Viewer {
    fn create(mtm: MainThreadMarker) -> Retained<Self> {
        let rect = NSRect::new(NSPoint::new(0., 0.), NSSize::new(1280., 800.));
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::Resizable;
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect,
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(ns_string!("Uzak cihaz — keyboard-it"));
        window.center();
        window.setAcceptsMouseMovedEvents(true);
        window.setCollectionBehavior(NSWindowCollectionBehavior::FullScreenPrimary);
        window.setBackgroundColor(Some(&NSColor::blackColor()));
        let view = NSView::initWithFrame(NSView::alloc(mtm), rect);
        view.setWantsLayer(true);
        let layer: Retained<CALayer> =
            unsafe { msg_send![class!(AVSampleBufferDisplayLayer), new] };
        unsafe {
            let _: () =
                msg_send![&*layer,setVideoGravity:ns_string!("AVLayerVideoGravityResizeAspect")];
        }
        view.setLayer(Some(&layer));
        window.setContentView(Some(&view));
        let label = NSTextField::labelWithString(ns_string!("Cihaz bağlantısı hazırlanıyor…"), mtm);
        label.setTextColor(Some(&NSColor::whiteColor()));
        label.setFrame(NSRect::new(NSPoint::new(20., 20.), NSSize::new(1100., 22.)));
        view.addSubview(&label);
        let stats_label = NSTextField::labelWithString(ns_string!(""), mtm);
        stats_label.setTextColor(Some(&NSColor::whiteColor()));
        stats_label.setBackgroundColor(Some(&NSColor::blackColor()));
        stats_label.setDrawsBackground(true);
        stats_label.setMaximumNumberOfLines(3);
        stats_label.setFrame(NSRect::new(NSPoint::new(20., 48.), NSSize::new(1220., 44.)));
        stats_label.setHidden(true);
        view.addSubview(&stats_label);
        let this = Self::alloc(mtm).set_ivars(Ivars {
            window: window.clone(),
            view,
            layer,
            label,
            clipboard: RefCell::new(ClipboardSync::default()),
            last_active: Cell::new(false),
            last_frame: Cell::new(None),
            stalled_status: RefCell::new(None),
            last_connection: Cell::new(0),
            last_target: Cell::new(0),
            last_clipboard: Cell::new(true),
            cursor_hidden: Cell::new(false),
            display_link: RefCell::new(None),
            stats_label,
        });
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        window.setDelegate(Some(ProtocolObject::from_ref(&*this)));
        unsafe {
            // NSView display links follow the window's current display (including
            // ProMotion). Keep the older macOS deployment target with a timer fallback.
            if this
                .ivars()
                .view
                .respondsToSelector(sel!(displayLinkWithTarget:selector:))
            {
                let link = this
                    .ivars()
                    .view
                    .displayLinkWithTarget_selector(&this, sel!(displayTick:));
                link.setPreferredFrameRateRange(CAFrameRateRange {
                    minimum: 30.,
                    maximum: 120.,
                    preferred: 120.,
                });
                link.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes);
                *this.ivars().display_link.borrow_mut() = Some(link);
            }
            if this.ivars().display_link.borrow().is_none() {
                let timer =
                    NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                        1. / 120.,
                        &this,
                        sel!(fallbackTick:),
                        None,
                        true,
                    );
                NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
            }
            let timer = NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
                0.1,
                &this,
                sel!(tick:),
                None,
                true,
            );
            NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
        }
        this
    }
    fn focused(&self) -> bool {
        let w = &self.ivars().window;
        w.isVisible()
            && !w.isMiniaturized()
            && w.isKeyWindow()
            && w.isOnActiveSpace()
            && NSApplication::sharedApplication(self.mtm()).isActive()
    }
    fn cursor(&self, hidden: bool) {
        if self.ivars().cursor_hidden.replace(hidden) != hidden {
            if hidden {
                NSCursor::hide();
            } else {
                NSCursor::unhide();
            }
        }
    }
    fn pointer(&self) -> Option<(u16, u16)> {
        let iv = self.ivars();
        let screen_point = NSEvent::mouseLocation();
        if NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(screen_point, 0, self.mtm())
            != iv.window.windowNumber()
        {
            return None;
        }
        let point = iv
            .view
            .convertPoint_fromView(iv.window.convertPointFromScreen(screen_point), None);
        let bounds = iv.view.bounds();
        let display = shared().snapshot.lock().unwrap().display.clone();
        display.and_then(|d| {
            protocol::desktop::map_pointer(
                point.x,
                point.y,
                bounds.size.width,
                bounds.size.height,
                d.width,
                d.height,
            )
        })
    }
    fn deactivate(&self) {
        self.cursor(false);
        set_visible(false);
        self.ivars().last_active.set(false);
        self.ivars().last_frame.set(None);
        self.ivars().clipboard.borrow_mut().reset(read_clipboard());
        // Retain the last rendered image for Mission Control's Space thumbnail;
        // ready=false still prevents input until a fresh frame arrives on return.
    }
    fn present_frame(&self) {
        let s = shared();
        if !self.focused() || !s.visible.load(Ordering::SeqCst) {
            return;
        }
        let iv = self.ivars();
        if let Some(frame) = s.frame.lock().unwrap().take() {
            match frame.sample() {
                Ok(sample) => unsafe {
                    let ready: bool = msg_send![&*iv.layer, isReadyForMoreMediaData];
                    if !ready {
                        let _: () = msg_send![&*iv.layer, flush];
                    }
                    let _: () = msg_send![&*iv.layer,enqueueSampleBuffer:sample.0];
                    s.metrics
                        .lock()
                        .unwrap()
                        .presented(frame.1.elapsed().as_micros() as u64);
                    iv.last_frame.set(Some(Instant::now()));
                    let mut snap = s.snapshot.lock().unwrap();
                    if snap.connected {
                        snap.ready = true;
                    }
                    resume_after_stall(&mut snap, &mut iv.stalled_status.borrow_mut());
                },
                Err(e) => {
                    s.snapshot.lock().unwrap().status = e;
                    s.snapshot.lock().unwrap().ready = false;
                }
            }
        }
    }
    fn update(&self) {
        let s = shared();
        let iv = self.ivars();
        let generation = s.generation.load(Ordering::SeqCst);
        if iv.last_target.replace(generation) != generation {
            unsafe {
                let _: () = msg_send![&*iv.layer, flushAndRemoveImage];
            }
            iv.last_frame.set(None);
            iv.stalled_status.take();
            iv.clipboard.borrow_mut().reset(read_clipboard());
            FN.with(|state| *state.borrow_mut() = (false, None));
            iv.window.setTitle(ns_string!("Uzak cihaz — keyboard-it"));
        }
        let active = self.focused()
            && s.viewer_armed.load(Ordering::SeqCst)
            && s.allow_screen.load(Ordering::SeqCst)
            && s.desktop_mode.load(Ordering::SeqCst)
            && !s.paused.load(Ordering::SeqCst);
        if active != iv.last_active.replace(active) {
            // Remember the clipboard on departure. A NEW copy made in a Mac
            // app while this Space is inactive is sent after returning (never
            // while inactive). Reconnects reset the baseline separately below.
            if !active {
                iv.clipboard.borrow_mut().reset(read_clipboard());
            }
            s.snapshot.lock().unwrap().received_clipboard = None;
            set_visible(active);
            if !active {
                self.deactivate();
            }
        }
        let epoch = s.snapshot.lock().unwrap().epoch;
        let share = s.clipboard.load(Ordering::SeqCst);
        let connection_changed = iv.last_connection.replace(epoch) != epoch;
        let sharing_changed = iv.last_clipboard.replace(share) != share;
        if connection_changed || sharing_changed {
            iv.clipboard.borrow_mut().reset(read_clipboard());
            s.snapshot.lock().unwrap().received_clipboard = None;
            iv.last_frame.set(None);
            iv.stalled_status.take();
        }
        iv.layer.setFrame(iv.view.bounds());
        iv.stats_label.setFrame(NSRect::new(
            NSPoint::new(20., 48.),
            NSSize::new((iv.view.bounds().size.width - 40.).max(100.), 62.),
        ));
        let d = s.snapshot.lock().unwrap().display.clone();
        let settings = *s.settings.lock().unwrap();
        if let Some(d) = d {
            s.metrics
                .lock()
                .unwrap()
                .tick(d.width, d.height, settings.fps, active);
        }
        iv.stats_label
            .setHidden(!active || !s.stats_visible.load(Ordering::SeqCst));
        if s.stats_visible.load(Ordering::SeqCst) {
            let status = s.snapshot.lock().unwrap().status.clone();
            let summary = s.metrics.lock().unwrap().summary.clone();
            iv.stats_label
                .setStringValue(&NSString::from_str(&format!("{status}\n{summary}")));
        }
        if active {
            // A live TCP connection is not enough: never type into a frozen picture.
            // Reconnecting after 3 s hard-dropped brief network stalls and idle
            // screens on older hosts, so first keep the last picture and ask for
            // a keyframe. A 0.7.1 host answers pings from a thread of its own, so
            // a stuck stream never hits the socket timeout: reconnect after
            // GIVE_UP, which rebuilds the host session.
            match iv.last_frame.get().map(|t| t.elapsed()) {
                Some(age) if age > GIVE_UP => {
                    s.snapshot.lock().unwrap().status =
                        "Görüntü gelmiyor — yeniden bağlanılıyor…".into();
                    super::disconnect();
                    iv.last_frame.set(None);
                    iv.stalled_status.take();
                }
                Some(age) if age > FROZEN => {
                    let paused = pause_for_stall(
                        &mut s.snapshot.lock().unwrap(),
                        &mut iv.stalled_status.borrow_mut(),
                    );
                    if paused {
                        send(Message::ReleaseAll);
                    }
                    super::request_keyframe();
                }
                _ => {}
            }
            if s.clipboard.load(Ordering::SeqCst) && s.snapshot.lock().unwrap().ready {
                let remote = s.snapshot.lock().unwrap().received_clipboard.take();
                if let Some((id, text)) = remote {
                    if iv.clipboard.borrow_mut().remote(id, &text) && !write_clipboard(&text) {
                        iv.clipboard.borrow_mut().reset(read_clipboard());
                    }
                }
                if let Some(text) = iv.clipboard.borrow_mut().local_change(read_clipboard()) {
                    static ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
                    if let Ok(chunks) = protocol::desktop::clipboard_chunks(
                        ID.fetch_add(1, Ordering::Relaxed),
                        &text,
                    ) {
                        for c in chunks {
                            send(c);
                        }
                    }
                }
            }
        }
        let snap = s.snapshot.lock().unwrap();
        let cursor_active = active
            && snap.ready
            && snap.connected
            && s.input_enabled.load(Ordering::SeqCst)
            && s.allow_input.load(Ordering::SeqCst);
        if let Some(d) = &snap.display {
            iv.window.setTitle(&NSString::from_str(&format!(
                "{} — {} × {} — keyboard-it",
                snap.device_name, d.width, d.height
            )));
        }
        let text = if !s.viewer_armed.load(Ordering::SeqCst) {
            "Menüden Ekranı Aç ile seçili cihazı açın"
        } else if !s.allow_screen.load(Ordering::SeqCst) {
            &snap.status
        } else if !s.allow_input.load(Ordering::SeqCst) {
            "Klavye / fare izni kapalı — yalnız görüntüleme"
        } else if !s.input_enabled.load(Ordering::SeqCst) {
            "Kontrol bırakıldı — çift Fn ile geri al"
        } else {
            &snap.status
        };
        iv.label.setStringValue(&NSString::from_str(text));
        iv.label
            .setHidden(active && snap.ready && s.input_enabled.load(Ordering::SeqCst));
        drop(snap);
        self.cursor(cursor_active && self.pointer().is_some());
    }
}
pub fn release_ui() {
    VIEWER.with(|slot| {
        if let Some(v) = slot.borrow().as_ref() {
            v.deactivate();
        }
    });
}
pub fn reset_target() {
    release_ui();
    FN.with(|state| *state.borrow_mut() = (false, None));
    VIEWER.with(|slot| {
        if let Some(v) = slot.borrow().as_ref() {
            unsafe {
                let _: () = msg_send![&*v.ivars().layer, flushAndRemoveImage];
            }
            v.ivars()
                .window
                .setTitle(ns_string!("Uzak cihaz — keyboard-it"));
        }
    });
}
pub fn open(mtm: MainThreadMarker) {
    if crate::host::running() {
        crate::menubar::show_alert(mtm, "Mac alıcısı etkin", "Önce Mac alıcısını kapatın.");
        return;
    }

    let cfg = protocol::config::Config::load()
        .ok()
        .flatten()
        .unwrap_or_default();
    if cfg.android_selected() { crate::android::open_viewer(mtm); return; }
    if !cfg.permissions().screen {
        crate::menubar::show_alert(
            mtm,
            "Ekran izni kapalı",
            "Cihazlarım ekranından bu cihazın ekran iznini açın.",
        );
        return;
    }
    shared().input_enabled.store(
        cfg.permissions().input && shared().allow_input.load(Ordering::SeqCst),
        Ordering::SeqCst,
    );
    shared().viewer_armed.store(true, Ordering::SeqCst);
    if !shared().desktop_mode.load(Ordering::SeqCst) {
        super::toggle_mode();
    }
    let viewer = VIEWER.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Some(Viewer::create(mtm));
        }
        slot.as_ref().unwrap().clone()
    });
    let w = &viewer.ivars().window;
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    unsafe {
        let _: () = msg_send![&*app,activateIgnoringOtherApps:true];
    }
    w.makeKeyAndOrderFront(None);
    if !w.styleMask().contains(NSWindowStyleMask::FullScreen) {
        w.toggleFullScreen(None);
    }
}
pub fn export_metrics(mtm: MainThreadMarker) {
    let panel = NSSavePanel::savePanel(mtm);
    panel.setNameFieldStringValue(ns_string!("keyboard-it-performance.csv"));
    panel.setTitle(Some(ns_string!("Performans ölçümlerini kaydet")));
    if panel.runModal() == 1 {
        if let Some(path) = panel.URL().and_then(|url| url.path()) {
            if let Err(e) = std::fs::write(path.to_string(), shared().metrics.lock().unwrap().csv())
            {
                crate::menubar::show_alert(mtm, "Ölçümler kaydedilemedi", &e.to_string());
            }
        }
    }
}
fn read_clipboard() -> Option<String> {
    unsafe {
        NSPasteboard::generalPasteboard()
            .stringForType(NSPasteboardTypeString)
            .map(|s| s.to_string())
            .filter(|s| s.len() <= protocol::desktop::MAX_CLIPBOARD)
    }
}
fn write_clipboard(text: &str) -> bool {
    if text.contains('\0') {
        return false;
    }
    let p = NSPasteboard::generalPasteboard();
    p.clearContents();
    unsafe { p.setString_forType(&NSString::from_str(text), NSPasteboardTypeString) }
}
/// Desktop mode owns event routing. Legacy Fn capture is used only in input-only mode.
pub fn handle_event(kind: CGEventType, event: &CGEvent) -> Option<CallbackResult> {
    let s = shared();
    if s.paused.load(Ordering::SeqCst) {
        return Some(CallbackResult::Keep);
    }
    if !s.desktop_mode.load(Ordering::SeqCst) {
        return None;
    }
    Some(VIEWER.with(|slot| {
        let slot = slot.borrow();
        let Some(v) = slot.as_ref() else {
            return CallbackResult::Keep;
        };
        if !v.focused() || !s.viewer_armed.load(Ordering::SeqCst) || s.paused.load(Ordering::SeqCst)
        {
            if s.visible.load(Ordering::SeqCst) {
                v.deactivate();
            }
            return CallbackResult::Keep;
        }
        let kc = event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE);
        if matches!(kind, CGEventType::FlagsChanged) && kc == 0x3f {
            let down = event
                .get_flags()
                .contains(CGEventFlags::CGEventFlagSecondaryFn);
            FN.with(|state| {
                let mut st = state.borrow_mut();
                if down && !st.0 {
                    if st
                        .1
                        .is_some_and(|t| t.elapsed() < Duration::from_millis(400))
                    {
                        let enabled = !s.input_enabled.load(Ordering::SeqCst)
                            && s.allow_input.load(Ordering::SeqCst);
                        s.input_enabled.store(enabled, Ordering::SeqCst);
                        send(Message::ReleaseAll);
                        st.1 = None;
                    } else {
                        st.1 = Some(Instant::now());
                    }
                }
                st.0 = down;
            });
            return CallbackResult::Drop;
        }
        if !s.allow_input.load(Ordering::SeqCst)
            || !s.input_enabled.load(Ordering::SeqCst)
            || !{
                let snap = s.snapshot.lock().unwrap();
                snap.ready && snap.connected
            }
        {
            return CallbackResult::Keep;
        }
        // Mission Control and Space-switch keyboard shortcuts stay on the Mac.
        if event.get_flags().contains(CGEventFlags::CGEventFlagControl) && matches!(kc, 123..=126) {
            send(Message::ReleaseAll);
            return CallbackResult::Keep;
        }
        match kind {
            CGEventType::KeyDown | CGEventType::KeyUp => {
                if let Some(hid) = crate::keymap::mac_keycode_to_hid(kc) {
                    let msg = if matches!(kind, CGEventType::KeyUp) {
                        MsgType::Up
                    } else {
                        MsgType::Down
                    };
                    send(Message::Input(InputEvent::Key(KeyEvent {
                        msg,
                        hid_usage: hid,
                        modifiers: 0,
                    })));
                }
                CallbackResult::Drop
            }
            CGEventType::FlagsChanged => {
                if let Some(hid) = crate::keymap::mac_keycode_to_hid(kc) {
                    if kc == 0x39 {
                        for msg in [MsgType::Down, MsgType::Up] {
                            send(Message::Input(InputEvent::Key(KeyEvent {
                                msg,
                                hid_usage: hid,
                                modifiers: 0,
                            })));
                        }
                    } else if let Some(mask) = crate::capture::modifier_mask(kc) {
                        let msg = if event.get_flags().contains(mask) {
                            MsgType::Down
                        } else {
                            MsgType::Up
                        };
                        send(Message::Input(InputEvent::Key(KeyEvent {
                            msg,
                            hid_usage: hid,
                            modifiers: 0,
                        })));
                    }
                }
                CallbackResult::Drop
            }
            _ => {
                let Some((x, y)) = v.pointer() else {
                    // A drag may end in the letterbox or titlebar. Its release
                    // must still reach Windows even though the pointer is outside.
                    let button = match kind {
                        CGEventType::LeftMouseUp => Some(0),
                        CGEventType::RightMouseUp => Some(1),
                        CGEventType::OtherMouseUp => Some(2),
                        _ => None,
                    };
                    if let Some(button) = button {
                        send(Message::Input(InputEvent::MouseButton {
                            button,
                            down: false,
                        }));
                    }
                    v.cursor(false);
                    return CallbackResult::Keep;
                };
                v.cursor(true);
                send(Message::Absolute { x, y });
                match kind {
                    CGEventType::LeftMouseDown | CGEventType::LeftMouseUp => {
                        send(Message::Input(InputEvent::MouseButton {
                            button: 0,
                            down: matches!(kind, CGEventType::LeftMouseDown),
                        }))
                    }
                    CGEventType::RightMouseDown | CGEventType::RightMouseUp => {
                        send(Message::Input(InputEvent::MouseButton {
                            button: 1,
                            down: matches!(kind, CGEventType::RightMouseDown),
                        }))
                    }
                    CGEventType::OtherMouseDown | CGEventType::OtherMouseUp
                        if event.get_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER)
                            == 2 =>
                    {
                        send(Message::Input(InputEvent::MouseButton {
                            button: 2,
                            down: matches!(kind, CGEventType::OtherMouseDown),
                        }))
                    }
                    CGEventType::ScrollWheel => {
                        let dx = event
                            .get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2)
                            .clamp(-128, 127) as i8;
                        let dy = event
                            .get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1)
                            .clamp(-128, 127) as i8;
                        send(Message::Input(InputEvent::Scroll { dx, dy }));
                    }
                    _ => {}
                }
                // Keep pointer movement local so titlebar, Dock and menu bar remain
                // reachable. Clicks in the video belong only to Windows.
                if matches!(
                    kind,
                    CGEventType::MouseMoved
                        | CGEventType::LeftMouseDragged
                        | CGEventType::RightMouseDragged
                        | CGEventType::OtherMouseDragged
                ) {
                    CallbackResult::Keep
                } else {
                    CallbackResult::Drop
                }
            }
        }
    }))
}

/// Native main-thread smoke check; no windows are shown, no input tap or real
/// configuration is opened. Kept out of distribution builds.
#[cfg(debug_assertions)]
pub fn check_viewer() -> std::io::Result<()> {
    let mtm = MainThreadMarker::new()
        .ok_or_else(|| std::io::Error::other("AppKit requires main thread"))?;
    let _app = NSApplication::sharedApplication(mtm);
    let viewer = Viewer::create(mtm);
    let mut decoder = super::video::Decoder::default();
    let frame = decoder
        .decode(include_bytes!("../../tests/fixtures/desktop.h264"))
        .map_err(std::io::Error::other)?
        .ok_or_else(|| std::io::Error::other("No decoded frame"))?;
    let sample = frame.sample().map_err(std::io::Error::other)?;
    unsafe {
        let _: () = msg_send![&*viewer.ivars().layer,enqueueSampleBuffer:sample.0];
        let status: isize = msg_send![&*viewer.ivars().layer, status];
        if status == 2 {
            return Err(std::io::Error::other("AVSampleBufferDisplayLayer failed"));
        }
        let _: () = msg_send![&*viewer.ivars().layer, flushAndRemoveImage];
    }
    if !viewer
        .ivars()
        .window
        .collectionBehavior()
        .contains(NSWindowCollectionBehavior::FullScreenPrimary)
    {
        return Err(std::io::Error::other(
            "Window cannot create a full-screen Space",
        ));
    }
    println!("Native viewer, VideoToolbox and display layer smoke check passed.");
    Ok(())
}

#[cfg(test)]
mod stall_tests {
    use super::*;
    use crate::desktop::Snapshot;

    fn live(status: &str) -> Snapshot {
        Snapshot {
            ready: true,
            status: status.into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_stall_releases_input_once_and_a_frame_restores_the_status() {
        let mut snap = live("1920 × 1080 · 60 FPS");
        let mut saved = None;
        assert!(pause_for_stall(&mut snap, &mut saved));
        assert!(!snap.ready);
        assert_eq!(snap.status, STALLED);
        assert!(
            !pause_for_stall(&mut snap, &mut saved),
            "ReleaseAll goes out once per stall"
        );
        snap.ready = true;
        resume_after_stall(&mut snap, &mut saved);
        assert_eq!(snap.status, "1920 × 1080 · 60 FPS");
        assert!(saved.is_none());
    }

    #[test]
    fn host_status_that_arrives_during_a_stall_is_kept() {
        let mut snap = live("1920 × 1080 · 60 FPS");
        let mut saved = None;
        pause_for_stall(&mut snap, &mut saved);
        snap.status = "Windows ekranı şu an kullanılamıyor — son görüntü korunuyor…".into();
        resume_after_stall(&mut snap, &mut saved);
        assert!(snap.status.starts_with("Windows ekranı"));
    }
}
