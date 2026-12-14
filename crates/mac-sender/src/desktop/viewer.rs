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
    desktop::{ClipboardSync, Cursor, Message},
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
    clipboard_count: Cell<Option<isize>>,
    blocked_since: Cell<Option<Instant>>,
    last_active: Cell<bool>,
    last_frame: Cell<Option<Instant>>,
    /// The status a stall replaced, restored when frames resume.
    stalled_status: RefCell<Option<String>>,
    last_connection: Cell<u64>,
    last_target: Cell<u64>,
    last_clipboard: Cell<bool>,
    cursor: Cell<Option<Cursor>>,
    align_on_open: Cell<bool>,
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
            clipboard_count: Cell::new(None),
            blocked_since: Cell::new(None),
            last_active: Cell::new(false),
            last_frame: Cell::new(None),
            stalled_status: RefCell::new(None),
            last_connection: Cell::new(0),
            last_target: Cell::new(0),
            last_clipboard: Cell::new(true),
            cursor: Cell::new(None),
            align_on_open: Cell::new(false),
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
                    minimum: 60.,
                    maximum: 120.,
                    preferred: 120.,
                });
                link.setPaused(true);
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
    fn cursor(&self, next: Option<Cursor>) {
        let last = self.ivars().cursor.replace(next);
        if last == next {
            return;
        }
        if last == Some(Cursor::Embedded) {
            NSCursor::unhide();
        }
        // Use the native pointer for immediate motion. Older hosts and custom
        // Windows cursors still draw into the video and need a balanced hide.
        #[allow(deprecated)] // The newer axis resize APIs require macOS 15.
        match next {
            Some(Cursor::Embedded) => NSCursor::hide(),
            Some(Cursor::Text) => NSCursor::IBeamCursor().set(),
            Some(Cursor::Hand) => NSCursor::pointingHandCursor().set(),
            Some(Cursor::Crosshair) => NSCursor::crosshairCursor().set(),
            Some(Cursor::Horizontal) => NSCursor::resizeLeftRightCursor().set(),
            Some(Cursor::Vertical) => NSCursor::resizeUpDownCursor().set(),
            Some(Cursor::Arrow) | None => NSCursor::arrowCursor().set(),
        }
    }
    fn pointer(&self, screen_point: NSPoint) -> Option<(u16, u16)> {
        let iv = self.ivars();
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
    fn reset_clipboard(&self) {
        let iv = self.ivars();
        let baseline = if shared().clipboard.load(Ordering::SeqCst) {
            iv.clipboard_count
                .set(Some(NSPasteboard::generalPasteboard().changeCount()));
            read_clipboard()
        } else {
            iv.clipboard_count.set(None);
            None
        };
        iv.clipboard.borrow_mut().reset(baseline);
    }
    fn deactivate(&self) {
        self.cursor(None);
        set_visible(false);
        let iv = self.ivars();
        if let Some(link) = iv.display_link.borrow().as_ref() {
            link.setPaused(true);
        }
        iv.last_active.set(false);
        iv.align_on_open.set(false);
        iv.last_frame.set(None);
        iv.blocked_since.set(None);
        iv.stalled_status.take();
        FN.with(|state| *state.borrow_mut() = (false, None));
        // Never request promised pasteboard contents inside the event tap.
        // Compare the change count on return so copies made away still sync.
        if shared().clipboard.load(Ordering::SeqCst) {
            iv.clipboard_count
                .set(Some(NSPasteboard::generalPasteboard().changeCount()));
        }
        // Retain the last rendered image for Mission Control's Space thumbnail;
        // ready=false still prevents input until a fresh frame arrives on return.
    }
    fn present_frame(&self) {
        let s = shared();
        if !s.visible.load(Ordering::SeqCst) || !self.focused() {
            return;
        }
        let iv = self.ivars();
        // Shape records may arrive with the mouse stationary and no video.
        // Apply them at the next refresh, independently of the 100 ms UI timer.
        if let Some(current) = iv.cursor.get() {
            let snap = s.snapshot.lock().unwrap();
            let next = (snap.connected
                && snap.ready
                && s.input_enabled.load(Ordering::SeqCst)
                && s.allow_input.load(Ordering::SeqCst))
            .then_some(snap.cursor);
            drop(snap);
            if next != Some(current) {
                self.cursor(next);
            }
        }
        let revision = s.view_revision.load(Ordering::SeqCst);
        if s.frame.lock().unwrap().is_none() {
            return;
        }
        // Brief backpressure: leave the replaceable slot intact until next
        // refresh. Flush only a failed renderer or a persistently full one.
        unsafe {
            let ready: bool = msg_send![&*iv.layer, isReadyForMoreMediaData];
            if !ready {
                let status: isize = msg_send![&*iv.layer, status];
                let since = iv.blocked_since.get().unwrap_or_else(Instant::now);
                iv.blocked_since.set(Some(since));
                if status != 2 && since.elapsed() < Duration::from_millis(100) {
                    return;
                }
                let _: () = msg_send![&*iv.layer, flush];
            }
        }
        iv.blocked_since.set(None);
        let sample = s.frame.lock().unwrap().take();
        let Some(sample) = sample else { return };
        if !s.view_is_current(revision) {
            return;
        }
        let queued_us = sample.1.elapsed().as_micros() as u64;
        unsafe {
            let _: () = msg_send![&*iv.layer, enqueueSampleBuffer:sample.0];
        }
        s.metrics.lock().unwrap().presented(queued_us);
        let mut snap = s.snapshot.lock().unwrap();
        if snap.connected && s.view_is_current(revision) {
            iv.last_frame.set(Some(Instant::now()));
            snap.ready = true;
            resume_after_stall(&mut snap, &mut iv.stalled_status.borrow_mut());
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
            self.reset_clipboard();
            FN.with(|state| *state.borrow_mut() = (false, None));
            iv.window.setTitle(ns_string!("Uzak cihaz — keyboard-it"));
        }
        let active = self.focused()
            && s.viewer_armed.load(Ordering::SeqCst)
            && s.allow_screen.load(Ordering::SeqCst)
            && s.desktop_mode.load(Ordering::SeqCst)
            && !s.paused.load(Ordering::SeqCst);
        if active != iv.last_active.replace(active) {
            s.snapshot.lock().unwrap().received_clipboard = None;
            if active {
                set_visible(true);
                if let Some(link) = iv.display_link.borrow().as_ref() {
                    link.setPaused(false);
                }
            } else {
                self.deactivate();
            }
        }
        let epoch = s.snapshot.lock().unwrap().epoch;
        let share = s.clipboard.load(Ordering::SeqCst);
        let connection_changed = iv.last_connection.replace(epoch) != epoch;
        let sharing_changed = iv.last_clipboard.replace(share) != share;
        if connection_changed || sharing_changed {
            self.reset_clipboard();
            s.snapshot.lock().unwrap().received_clipboard = None;
            iv.last_frame.set(None);
            iv.stalled_status.take();
        }
        let bounds = iv.view.bounds();
        if iv.layer.frame() != bounds {
            iv.layer.setFrame(bounds);
        }
        let stats_frame = NSRect::new(
            NSPoint::new(20., 48.),
            NSSize::new((bounds.size.width - 40.).max(100.), 62.),
        );
        if iv.stats_label.frame() != stats_frame {
            iv.stats_label.setFrame(stats_frame);
        }
        let d = s.snapshot.lock().unwrap().display.clone();
        let settings = *s.settings.lock().unwrap();
        if let Some(d) = d {
            let mut metrics = s.metrics.lock().unwrap();
            metrics.cursor = iv.cursor.get();
            metrics.tick(d.width, d.height, settings.fps, active);
        }
        iv.stats_label
            .setHidden(!active || !s.stats_visible.load(Ordering::SeqCst));
        if s.stats_visible.load(Ordering::SeqCst) {
            let status = s.snapshot.lock().unwrap().status.clone();
            let summary = s.metrics.lock().unwrap().summary.clone();
            let text = format!("{status}\n{summary}");
            if iv.stats_label.stringValue().to_string() != text {
                iv.stats_label.setStringValue(&NSString::from_str(&text));
            }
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
                        self.reset_clipboard();
                    }
                }
                let count = NSPasteboard::generalPasteboard().changeCount();
                let changed = if iv.clipboard_count.get() != Some(count) {
                    let text = read_clipboard();
                    if text.is_some() {
                        iv.clipboard_count.set(Some(count));
                    }
                    iv.clipboard.borrow_mut().local_change(text)
                } else {
                    None
                };
                if let Some(text) = changed {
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
        let title = snap.display.as_ref().map(|d| {
            format!(
                "{} — {} × {} — keyboard-it",
                snap.device_name, d.width, d.height
            )
        });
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
        let hide_label = active && snap.ready && s.input_enabled.load(Ordering::SeqCst);
        let text = text.to_owned();
        let cursor = snap.cursor;
        // An explicit open may be the only mouse action until the next click.
        // Align once on a fresh, focused picture, never on background reconnect.
        let align = snap.ready && iv.align_on_open.replace(false) && snap.local_cursor;
        drop(snap);
        if let Some(title) = title {
            if iv.window.title().to_string() != title {
                iv.window.setTitle(&NSString::from_str(&title));
            }
        }
        if !hide_label && iv.label.stringValue().to_string() != text {
            iv.label.setStringValue(&NSString::from_str(&text));
        }
        iv.label.setHidden(hide_label);
        let position = if cursor_active && s.visible.load(Ordering::SeqCst) {
            self.pointer(NSEvent::mouseLocation())
        } else {
            None
        };
        self.cursor(position.map(|_| cursor));
        if let Some((x, y)) = position {
            if align && self.focused() {
                send(Message::Absolute { x, y });
            }
        }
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
    if cfg.android_selected() {
        crate::android::open_viewer(mtm);
        return;
    }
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
    viewer.ivars().align_on_open.set(true);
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
                        v.cursor(None);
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
        let cursor = {
            let snap = s.snapshot.lock().unwrap();
            (snap.ready
                && snap.connected
                && s.visible.load(Ordering::SeqCst)
                && s.allow_input.load(Ordering::SeqCst)
                && s.input_enabled.load(Ordering::SeqCst))
            .then_some(snap.cursor)
        };
        if cursor.is_none() {
            v.cursor(None);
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
                // A delayed tap must use this event's coordinates, not the
                // latest pointer position (possibly past a click or drag).
                let point = event.location();
                let height = core_graphics::display::CGDisplay::main()
                    .bounds()
                    .size
                    .height;
                let Some((x, y)) = v.pointer(NSPoint::new(point.x, height - point.y)) else {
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
                    v.cursor(None);
                    return CallbackResult::Keep;
                };
                v.ivars().align_on_open.set(false);
                v.cursor(cursor);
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
    for shape in [
        Cursor::Embedded,
        Cursor::Arrow,
        Cursor::Text,
        Cursor::Hand,
        Cursor::Crosshair,
        Cursor::Horizontal,
        Cursor::Vertical,
        Cursor::Embedded,
    ] {
        viewer.cursor(Some(shape));
        viewer.cursor(Some(shape));
    }
    viewer.cursor(None);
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
