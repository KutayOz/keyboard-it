//! macOS keyboard capture + double-tap-Fn toggle (M3).
//!
//! State machine:
//!   - INACTIVE (initial): keys work normally on the Mac and are NOT sent to Windows.
//!   - ACTIVE: every key is translated to HID, sent to Windows, AND suppressed on the Mac (Drop).
//! Toggle: press Fn twice within ~400 ms (double-tap).
//!
//! PERMISSIONS (both required):
//!   - Input Monitoring: to observe events.
//!   - Accessibility: to suppress keys (Drop) while ACTIVE.
//! On first run the permissions window (crate::permissions) walks through these and
//! Local Network in one pass, firing the official system prompts as each one lands and
//! asking for a single restart at the end (CGEventTap evaluates permissions at process
//! start). When both are already granted nothing is shown.
//! PREREQUISITE: System Settings > Keyboard > set "Press fn (globe) key to" to "Do Nothing"
//!   (otherwise macOS may reserve double-Fn for Dictation and swallow the toggle).
//!
//! SAFETY: while ACTIVE the Mac keyboard is suppressed; if you get stuck, the mouse still
//! works —  menu > Force Quit. Double-tap Fn always returns to INACTIVE.

use std::cell::RefCell;
use std::collections::HashSet;
use std::io;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use core_foundation::base::TCFType;
use core_foundation::runloop::{kCFRunLoopCommonModes, CFRunLoop};
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventType, CallbackResult, EventField,
};

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;

use objc2_app_kit::NSApplication;
use objc2_foundation::MainThreadMarker;

use protocol::{mousebtn, InputEvent, KeyEvent, MsgType};

use crate::keymap::mac_keycode_to_hid;
use crate::menubar::{self, ConnStatus};
use crate::net::connect_retry;
use crate::permissions;

const FN_KEYCODE: i64 = 0x3F; // kVK_Function (Fn / Globe)
const CAPSLOCK_KEYCODE: i64 = 0x39; // kVK_CapsLock — acts as a TOGGLE in flagsChanged
const DOUBLE_TAP: Duration = Duration::from_millis(400);

// Raw FFI to re-enable the tap from inside the callback when the system disables it
// (TapDisabledByTimeout/ByUserInput). The core-graphics wrapper's enable() is called on
// the tap handle, but the handle cannot move into the callback (CFMachPort is !Send and
// CGEventTap::new wants a Send closure), so the CFMachPortRef is carried in an
// AtomicUsize and the call is made manually here. The callback runs on the main thread.
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventTapEnable(tap: *mut std::ffi::c_void, enable: bool);
}

/// Channel capacity: while disconnected, callback events above this limit are DROPPED
/// (try_send). The send thread also drains the queue once the connection is up, so a
/// reconnect does not replay a flood of stale keys.
const EVENT_QUEUE_CAP: usize = 128;

/// Set by the settings window's Save (settings.rs). The connection thread polls it
/// about once a second and drops the current connection so the just-saved
/// address/key applies immediately instead of when the old connection happens to die.
pub static CONFIG_DIRTY: AtomicBool = AtomicBool::new(false);
static INPUT_EPOCH: AtomicU64 = AtomicU64::new(0);
static LEGACY_SOCKET: std::sync::Mutex<Option<std::net::TcpStream>> = std::sync::Mutex::new(None);
static ACTIVE_FLAG: std::sync::OnceLock<Arc<AtomicBool>> = std::sync::OnceLock::new();

pub fn release_input() {
    INPUT_EPOCH.fetch_add(1, Ordering::SeqCst);
    if let Some(flag) = ACTIVE_FLAG.get() {
        flag.store(false, Ordering::SeqCst);
    }
    if let Some(socket) = LEGACY_SOCKET.lock().unwrap().take() {
        let _ = socket.shutdown(std::net::Shutdown::Both);
    }
    set_mouse_captured(false);
}

/// CGEventFlags mask that determines the down/up state of a modifier keycode.
pub(crate) fn modifier_mask(kc: i64) -> Option<CGEventFlags> {
    let m = match kc {
        0x37 | 0x36 => CGEventFlags::CGEventFlagCommand,
        0x38 | 0x3C => CGEventFlags::CGEventFlagShift,
        0x3A | 0x3D => CGEventFlags::CGEventFlagAlternate,
        0x3B | 0x3E => CGEventFlags::CGEventFlagControl,
        0x39 => CGEventFlags::CGEventFlagAlphaShift,
        _ => return None,
    };
    Some(m)
}

struct State {
    epoch: u64,
    active: bool,
    fn_down: bool,
    last_fn_press: Option<Instant>,
    held: HashSet<u16>, // HID usages sent Down to Windows while ACTIVE
}

/// Detach/attach the Mac cursor from the physical mouse. With `captured=true` the cursor
/// FREEZES (WindowServer stops moving it for physical mouse input) but the CGEventTap
/// still sees deltas — needed because dropping the event does not stop the cursor.
/// Edge clamping is lifted too, so deltas keep flowing even at screen edges. Re-attached
/// when INACTIVE.
#[cfg(target_os = "macos")]
fn set_mouse_captured(captured: bool) {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        // boolean_t (= int): connected=1 normal (attached), 0 = detached (cursor freezes).
        fn CGAssociateMouseAndMouseCursorPosition(connected: i32) -> i32;
    }
    unsafe {
        let _ = CGAssociateMouseAndMouseCursorPosition(if captured { 0 } else { 1 });
    }
}

/// Is sender-side first-run setup complete? (Key in config or env AND at least
/// one address to try.)
fn config_ready(cfg: &protocol::config::Config) -> bool {
    protocol::secure::psk_from_config_or_env(cfg).is_ok() && !cfg.peer_addrs().is_empty()
}

pub fn run(
    cfg: protocol::config::Config,
    open_devices: bool,
    open_viewer: bool,
) -> io::Result<()> {
    // Menu bar + event tap FIRST (main thread), connection in the BACKGROUND: the app
    // must not die silently when Windows is off or the config is empty.
    let mtm = MainThreadMarker::new()
        .expect("run() must be called on the main thread (AppKit requires it)");
    let initial_conn = if config_ready(&cfg) {
        ConnStatus::Connecting
    } else {
        ConnStatus::ConfigNeeded
    };
    crate::desktop::start();
    if cfg.is_complete() {
        crate::discovery::start();
    }
    let menu_bar = menubar::setup(mtm, false, initial_conn);

    // State flags: the tap callback and the connection thread (must be Send) write here;
    // a main-thread timer reads them and updates the menu bar title (objc2 objects are !Send).
    let active_flag = Arc::new(AtomicBool::new(false));
    let _ = ACTIVE_FLAG.set(active_flag.clone());
    let conn_status = Arc::new(AtomicU8::new(initial_conn as u8));
    let permission_needed = Arc::new(AtomicBool::new(false));
    // Set only by install_permission_watcher: the permissions are there, the process
    // just predates them.
    let restart_needed = Arc::new(AtomicBool::new(false));
    menubar::install_status_updater(
        mtm,
        menu_bar.status_item.clone(),
        menu_bar.permissions_item.clone(),
        active_flag.clone(),
        conn_status.clone(),
        permission_needed.clone(),
        restart_needed.clone(),
    );
    // The settings window's status line mirrors the same connection state.
    crate::settings::set_conn_status_source(conn_status.clone());
    let flag_cb = active_flag.clone();
    let conn_capture = conn_status.clone();

    println!("State: INACTIVE. Double-tap Fn to toggle.");
    println!("(Permissions: Input Monitoring + Accessibility. Prerequisite: fn key set to 'Do Nothing'.)");
    println!("(Quit: Ctrl-C — or  > Force Quit with the mouse if stuck.)");

    // Keep the callback light: push events into a BOUNDED channel (try_send — drop when
    // full); a separate thread writes them framed to TCP. An unbounded queue let stale
    // events pile up during an outage and flood the peer on reconnect.
    let (tx, rx) = mpsc::sync_channel::<InputEvent>(EVENT_QUEUE_CAP);
    let conn_bg = conn_status.clone();
    // Consecutive rounds in which every stored address was unreachable. One round
    // costs roughly connect_retry's 4 s budget per candidate plus the 1 s sleep, so
    // the threshold is ~30-45 s of nothing — long enough not to fire on a PC that is
    // rebooting, short enough that a user staring at the menu bar gets an answer.
    // Declared out here purely so the loop body below keeps its indentation.
    const UNREACHABLE_AFTER: u32 = 5;
    let mut failed_rounds: u32 = 0;
    thread::spawn(move || loop {
        LEGACY_SOCKET.lock().unwrap().take();
        let input_epoch = INPUT_EPOCH.load(Ordering::SeqCst);
        // Clear the dirty flag BEFORE reading the config: if a Save lands after this
        // point the flag stays set and the send loop below drops the connection within
        // a second — no Save is ever missed (worst case one redundant reconnect).
        CONFIG_DIRTY.store(false, Ordering::Relaxed);
        // Re-read the config on EVERY attempt: an address/key changed via 'Settings...'
        // takes effect on the next attempt without a restart. Broken/missing file =
        // 'Setup needed'.
        let cfg = protocol::config::Config::load()
            .ok()
            .flatten()
            .unwrap_or_default();
        crate::android::update_selection(&cfg);
        if cfg.android_selected() {
            let status = crate::android::status();
            conn_bg.store(if status.running { ConnStatus::Connected } else if status.starting { ConnStatus::Connecting } else { ConnStatus::Disconnected } as u8, Ordering::Relaxed);
            for _ in rx.try_iter() {}
            thread::sleep(Duration::from_millis(200));
            continue;
        }
        if cfg.desktop_mode
            || !cfg.permissions().input
            || crate::desktop::shared().paused.load(Ordering::SeqCst)
        {
            let snap = crate::desktop::shared().snapshot.lock().unwrap();
            let status = if !config_ready(&cfg) {
                ConnStatus::ConfigNeeded
            } else if snap.connected {
                ConnStatus::Connected
            } else {
                ConnStatus::Disconnected
            };
            conn_bg.store(status as u8, Ordering::Relaxed);
            drop(snap);
            for _ in rx.try_iter() {}
            thread::sleep(Duration::from_millis(200));
            continue;
        }
        let mut addrs = cfg.peer_addrs();
        for p in crate::discovery::peers() {
            if (!cfg.peer_device_id.is_empty() && p.device_id == cfg.peer_device_id)
                || p.hostname == cfg.peer_host
            {
                addrs.insert(0, format!("{}:{}", p.host, p.port));
            }
        }
        let psk = match protocol::secure::psk_from_config_or_env(&cfg) {
            Ok(p) if !addrs.is_empty() => p,
            _ => {
                conn_bg.store(ConnStatus::ConfigNeeded as u8, Ordering::Relaxed);
                for _ in rx.try_iter() {} // drop events while disconnected
                thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        conn_bg.store(ConnStatus::Connecting as u8, Ordering::Relaxed);
        // Pairing stores the PC's ".local" name first and its IP as a fallback,
        // so a PC that moved to a new DHCP lease still reconnects, and so does one
        // on a network where .local resolution is unavailable.
        let mut connected = None;
        for candidate in &addrs {
            match connect_retry(candidate) {
                Ok(s) => {
                    connected = Some((s, candidate.clone()));
                    break;
                }
                Err(e) => eprintln!("connect failed ({candidate}): {e}"),
            }
        }
        let Some((mut stream, addr)) = connected else {
            eprintln!("no reachable address for the PC — will retry.");
            failed_rounds = failed_rounds.saturating_add(1);
            let state = if failed_rounds >= UNREACHABLE_AFTER {
                ConnStatus::Unreachable
            } else {
                ConnStatus::Disconnected
            };
            conn_bg.store(state as u8, Ordering::Relaxed);
            for _ in rx.try_iter() {}
            thread::sleep(Duration::from_secs(1));
            continue;
        };
        // Reached it — whatever was wrong is over, including a re-pairing that
        // replaced an address left behind by a network the user is no longer on.
        failed_rounds = 0;
        let mut transport = match protocol::secure::handshake_initiator(&mut stream, &psk) {
            Ok(t) => t,
            Err(e) => {
                // secure.rs reports a wrong key as the peer rejecting the handshake and
                // asks whether the pairing key matches on both sides.
                eprintln!("handshake failed: {e}");
                conn_bg.store(ConnStatus::HandshakeFailed as u8, Ordering::Relaxed);
                for _ in rx.try_iter() {}
                thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        // Confirm the fresh transport key before the host transfers input ownership.
        // Zero relative motion also works with older input-only receivers.
        if protocol::secure::send_event(&mut transport, &mut stream,
            &protocol::InputEvent::MouseMove { dx: 0, dy: 0 }).is_err() {
            conn_bg.store(ConnStatus::Disconnected as u8, Ordering::Relaxed);
            continue;
        }
        let target = cfg.session_target();
        {
            let mut socket = LEGACY_SOCKET.lock().unwrap();
            if input_epoch != INPUT_EPOCH.load(Ordering::SeqCst) {
                continue;
            }
            *socket = stream.try_clone().ok();
        }
        if protocol::config::Config::load()
            .ok()
            .flatten()
            .is_none_or(|c| c.session_target() != target)
        {
            continue;
        }
        println!("connected (encrypted, Noise NNpsk0): {addr}");
        conn_bg.store(ConnStatus::Connected as u8, Ordering::Relaxed);
        // Anything queued during the outage is stale — drain before sending.
        for _ in rx.try_iter() {}
        // Send loop — until the connection drops or the settings change.
        loop {
            // 'Save' in the settings window flips CONFIG_DIRTY. It must take effect
            // even when no keys are flowing, so recv() below has a ~1 s timeout
            // instead of blocking forever, and the flag is checked every pass.
            if CONFIG_DIRTY.swap(false, Ordering::Relaxed) {
                println!("settings changed — reconnecting.");
                conn_bg.store(ConnStatus::Connecting as u8, Ordering::Relaxed);
                break; // outer loop re-reads the config and reconnects
            }
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(ev) => {
                    if CONFIG_DIRTY.load(Ordering::SeqCst) {
                        break;
                    }
                    if protocol::secure::send_event(&mut transport, &mut stream, &ev).is_err() {
                        eprintln!("connection lost — reconnecting...");
                        conn_bg.store(ConnStatus::Disconnected as u8, Ordering::Relaxed);
                        break; // outer loop reconnects
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {} // idle tick: re-check the flag
                Err(mpsc::RecvTimeoutError::Disconnected) => return, // main thread gone
            }
        }
    });

    // Permissions FIRST (before the setup alert). Unlike the old alert chain this is
    // NOT modal: run() has to reach app.run() below, because the window is driven by
    // its own timer. When both tap permissions are already granted nothing opens and
    // startup stays silent — no window, no dialog, no mDNS browse.
    let permissions_ok = permissions::tap_permissions_granted();
    if !permissions_ok && !cfg.android_selected() {
        permissions::open(mtm);
    }

    // First launch with an empty config: show VISIBLE instructions (stderr is invisible
    // in an LSUIElement .app) and take the user straight to the settings window.
    // Gated on permissions: this alert is modal, so without the gate it would land on
    // TOP of the permissions window and the user would face two things at once. A
    // launch with missing permissions ends in a restart anyway, and initial_conn is
    // still ConfigNeeded after it — the alert simply arrives one launch later, with a
    // working app behind it.
    if permissions_ok && initial_conn == ConnStatus::ConfigNeeded && !open_devices {
        let open = menubar::show_setup_alert(
            mtm,
            "keyboard-it — first-run setup",
            "Nothing to type. Make sure keyboard-it is running on your Windows PC and \
             both machines are on the same network, then:\n\n\
             \u{2022} Pick your PC from the discovered list.\n\
             \u{2022} Click Pair & Connect.\n\
             \u{2022} On the PC, click Allow when it asks.\n\n\
             The app connects on its own from there (no restart needed).",
        );
        if open {
            crate::settings::open(mtm);
        }
    }

    let state = RefCell::new(State {
        epoch: INPUT_EPOCH.load(Ordering::SeqCst),
        active: false,
        fn_down: false,
        last_fn_press: None,
        held: HashSet::new(),
    });

    // The tap's mach port: when the callback sees TapDisabled* it re-enables the tap via
    // CGEventTapEnable — without this the toggle dies silently and the app becomes
    // unusable. Filled in AFTER the tap is created (0 = not yet).
    let tap_port = Arc::new(AtomicUsize::new(0));
    let tap_port_cb = tap_port.clone();

    let tap = CGEventTap::new(
        CGEventTapLocation::HID,
        CGEventTapPlacement::HeadInsertEventTap,
        // ACTIVE tap: returning Drop from the callback swallows the key (needs Accessibility).
        CGEventTapOptions::Default,
        vec![
            CGEventType::KeyDown,
            CGEventType::KeyUp,
            CGEventType::FlagsChanged,
            // mouse: movement (plain + dragging with a button held)
            CGEventType::MouseMoved,
            CGEventType::LeftMouseDragged,
            CGEventType::RightMouseDragged,
            CGEventType::OtherMouseDragged,
            // mouse: buttons
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseUp,
            CGEventType::RightMouseDown,
            CGEventType::RightMouseUp,
            CGEventType::OtherMouseDown,
            CGEventType::OtherMouseUp,
            // mouse: scroll
            CGEventType::ScrollWheel,
        ],
        move |_proxy, event_type, event: &CGEvent| -> CallbackResult {
            // If the system disabled the tap (timeout/user input), re-enable at once:
            // otherwise the double-Fn toggle dies silently and the app is unusable.
            if matches!(
                event_type,
                CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput
            ) {
                let port = tap_port_cb.load(Ordering::Relaxed);
                if port != 0 {
                    unsafe { CGEventTapEnable(port as *mut std::ffi::c_void, true) };
                    eprintln!(
                        "warning: event tap had been disabled ({event_type:?}) — re-enabled."
                    );
                } else {
                    eprintln!("warning: event tap disabled ({event_type:?}).");
                }
                // A release may have been missed while the tap was disabled.
                if crate::desktop::shared().visible.load(Ordering::SeqCst) {
                    crate::desktop::send(protocol::desktop::Message::ReleaseAll);
                }
                return CallbackResult::Keep;
            }

            if event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA) == protocol::INJECTED_EVENT_TAG {
                return CallbackResult::Keep;
            }
            {
                let mut st = state.borrow_mut();
                let epoch = INPUT_EPOCH.load(Ordering::SeqCst);
                if st.epoch != epoch {
                    st.epoch = epoch;
                    st.active = false;
                    st.fn_down = false;
                    st.last_fn_press = None;
                    st.held.clear();
                    set_mouse_captured(false);
                    flag_cb.store(false, Ordering::SeqCst);
                }
            }
            if let Some(result) = crate::desktop::handle_event(event_type, event) {
                let mut st = state.borrow_mut();
                if st.active {
                    st.active = false;
                    st.held.clear();
                    set_mouse_captured(false);
                    flag_cb.store(false, Ordering::Relaxed);
                }
                return result;
            }
            if crate::android::SELECTED.load(Ordering::SeqCst) {
                let mut st = state.borrow_mut();
                if st.active { set_mouse_captured(false); }
                st.active = false; st.held.clear(); st.last_fn_press = None;
                flag_cb.store(false, Ordering::Relaxed);
                return CallbackResult::Keep;
            }
            let kc = event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE);
            let mut st = state.borrow_mut();
            if conn_capture.load(Ordering::Relaxed) != ConnStatus::Connected as u8 {
                if st.active {
                    set_mouse_captured(false);
                }
                st.active = false;
                st.held.clear();
                st.last_fn_press = None;
                flag_cb.store(false, Ordering::Relaxed);
                return CallbackResult::Keep;
            }

            // --- Fn key: double-tap toggle detection (always, regardless of state) ---
            if kc == FN_KEYCODE {
                let now_down = event
                    .get_flags()
                    .contains(CGEventFlags::CGEventFlagSecondaryFn);
                if now_down && !st.fn_down {
                    // rising edge = one "tap"
                    let is_double =
                        matches!(st.last_fn_press, Some(t) if t.elapsed() <= DOUBLE_TAP);
                    if is_double {
                        st.last_fn_press = None;
                        st.active = !st.active;
                        if st.active {
                            set_mouse_captured(true); // freeze the Mac cursor
                            println!(">>> ACTIVE — keyboard+mouse go to Windows (suppressed on the Mac).");
                        } else {
                            set_mouse_captured(false); // re-attach the Mac cursor
                                                       // Returning to INACTIVE: release keys still held down on Windows.
                            let held: Vec<u16> = st.held.drain().collect();
                            for hid in held {
                                let _ = tx.try_send(InputEvent::Key(KeyEvent {
                                    msg: MsgType::Up,
                                    hid_usage: hid,
                                    modifiers: 0,
                                }));
                            }
                            println!("<<< INACTIVE — keyboard+mouse back on the Mac.");
                        }
                        // Update the state flag; the main-thread timer reflects it in the menu bar.
                        flag_cb.store(st.active, Ordering::Relaxed);
                    } else {
                        st.last_fn_press = Some(Instant::now());
                    }
                }
                st.fn_down = now_down;
                // Fn itself never goes to Windows (no HID usage). Consume while ACTIVE,
                // pass through while INACTIVE.
                return if st.active {
                    CallbackResult::Drop
                } else {
                    CallbackResult::Keep
                };
            }

            // --- INACTIVE: let the Mac work normally; do not send, do not suppress ---
            if !st.active {
                return CallbackResult::Keep;
            }

            // --- ACTIVE: translate + send + suppress ---
            match event_type {
                CGEventType::KeyDown => {
                    let repeat =
                        event.get_integer_value_field(EventField::KEYBOARD_EVENT_AUTOREPEAT);
                    if repeat == 0 {
                        if let Some(hid) = mac_keycode_to_hid(kc) {
                            st.held.insert(hid);
                            let _ = tx.try_send(InputEvent::Key(KeyEvent {
                                msg: MsgType::Down,
                                hid_usage: hid,
                                modifiers: 0,
                            }));
                        }
                    }
                }
                CGEventType::KeyUp => {
                    if let Some(hid) = mac_keycode_to_hid(kc) {
                        st.held.remove(&hid);
                        let _ = tx.try_send(InputEvent::Key(KeyEvent {
                            msg: MsgType::Up,
                            hid_usage: hid,
                            modifiers: 0,
                        }));
                    }
                }
                CGEventType::FlagsChanged => {
                    if kc == CAPSLOCK_KEYCODE {
                        // CapsLock: in flagsChanged the AlphaShift flag is a TOGGLE, not a
                        // physical down/up — mapping the flag to Down/Up desynchronized
                        // the two sides. Send one Down+Up pair per change instead:
                        // Windows toggles exactly once. Not tracked in `held` (released
                        // immediately).
                        if let Some(hid) = mac_keycode_to_hid(kc) {
                            let _ = tx.try_send(InputEvent::Key(KeyEvent {
                                msg: MsgType::Down,
                                hid_usage: hid,
                                modifiers: 0,
                            }));
                            let _ = tx.try_send(InputEvent::Key(KeyEvent {
                                msg: MsgType::Up,
                                hid_usage: hid,
                                modifiers: 0,
                            }));
                        }
                    } else if let (Some(hid), Some(mask)) =
                        (mac_keycode_to_hid(kc), modifier_mask(kc))
                    {
                        let down = event.get_flags().contains(mask);
                        if down {
                            st.held.insert(hid);
                        } else {
                            st.held.remove(&hid);
                        }
                        let msg = if down { MsgType::Down } else { MsgType::Up };
                        let _ = tx.try_send(InputEvent::Key(KeyEvent {
                            msg,
                            hid_usage: hid,
                            modifiers: 0,
                        }));
                    }
                }

                // --- mouse: RELATIVE movement (deltas are only meaningful for move/drag) ---
                CGEventType::MouseMoved
                | CGEventType::LeftMouseDragged
                | CGEventType::RightMouseDragged
                | CGEventType::OtherMouseDragged => {
                    let dx = event.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_X);
                    let dy = event.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y);
                    let dx = dx.clamp(i16::MIN as i64, i16::MAX as i64) as i16;
                    let dy = dy.clamp(i16::MIN as i64, i16::MAX as i64) as i16;
                    if dx != 0 || dy != 0 {
                        let _ = tx.try_send(InputEvent::MouseMove { dx, dy });
                    }
                }

                // --- mouse: left/right buttons (dedicated event types) ---
                CGEventType::LeftMouseDown => {
                    let _ = tx.try_send(InputEvent::MouseButton {
                        button: mousebtn::LEFT,
                        down: true,
                    });
                }
                CGEventType::LeftMouseUp => {
                    let _ = tx.try_send(InputEvent::MouseButton {
                        button: mousebtn::LEFT,
                        down: false,
                    });
                }
                CGEventType::RightMouseDown => {
                    let _ = tx.try_send(InputEvent::MouseButton {
                        button: mousebtn::RIGHT,
                        down: true,
                    });
                }
                CGEventType::RightMouseUp => {
                    let _ = tx.try_send(InputEvent::MouseButton {
                        button: mousebtn::RIGHT,
                        down: false,
                    });
                }

                // --- mouse: other buttons (middle = number 2; extras skipped for now) ---
                CGEventType::OtherMouseDown | CGEventType::OtherMouseUp => {
                    let num = event.get_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER);
                    let down = matches!(event_type, CGEventType::OtherMouseDown);
                    if num == 2 {
                        let _ = tx.try_send(InputEvent::MouseButton {
                            button: mousebtn::MIDDLE,
                            down,
                        });
                    }
                }

                // --- mouse: scroll. Axis1=vertical, Axis2=horizontal (integer ticks). ---
                CGEventType::ScrollWheel => {
                    let v =
                        event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1);
                    let h =
                        event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2);
                    let dy = v.clamp(i8::MIN as i64, i8::MAX as i64) as i8;
                    let dx = h.clamp(i8::MIN as i64, i8::MAX as i64) as i8;
                    if dx != 0 || dy != 0 {
                        let _ = tx.try_send(InputEvent::Scroll { dx, dy });
                    }
                }

                _ => {}
            }
            CallbackResult::Drop // while ACTIVE, suppress all keyboard+mouse events on the Mac
        },
    );

    // If the tap cannot be created (typical cause: missing Input Monitoring or
    // Accessibility permission), do NOT exit: the .app is LSUIElement, so stderr is
    // invisible and a silent exit looks like the app never launched. Show a visible
    // dialog instead; the app stays open with a 'Permission needed' menu bar title
    // (Settings/Quit keep working).
    let _tap = match tap {
        Ok(tap) => match tap.mach_port().create_runloop_source(0) {
            Ok(source) => {
                unsafe {
                    CFRunLoop::get_current().add_source(&source, kCFRunLoopCommonModes);
                }
                // Hand the port to the callback (TapDisabled* recovery).
                tap_port.store(
                    tap.mach_port().as_concrete_TypeRef() as usize,
                    Ordering::Relaxed,
                );
                tap.enable();
                println!("ready. Double-tap Fn → ACTIVE; double-tap again → INACTIVE. (Quit via the menu bar.)");
                Some(tap)
            }
            Err(_) => {
                permission_needed.store(true, Ordering::Relaxed);
                menubar::show_alert(
                    mtm,
                    "keyboard-it — error",
                    "Keyboard capture could not start (failed to create the run loop source).\n\
                     Try quitting and reopening the app.",
                );
                None
            }
        },
        Err(_) => {
            permission_needed.store(true, Ordering::Relaxed);
            // When a permission was already missing at startup the window is on screen
            // saying so — nothing to add. The case worth surfacing is the one that
            // looks like the app is lying: both checks pass and the tap still failed,
            // because the System Settings entry belongs to an earlier version of the
            // binary. Hand that to the window rather than a modal alert: an NSAlert
            // opened here runs a nested modal session that suppresses the very window
            // its own button would go on to open.
            if permissions_ok && !cfg.android_selected() {
                permissions::note_stale_grant();
                permissions::open(mtm);
            }
            None
        }
    };

    // The tap failed, so the app is sitting there useless until a permission changes.
    // Nothing else notices that change, because macOS only re-reads permissions at
    // process start — so watch for it here rather than leaving the user to guess that
    // a relaunch is what turns their grant into a working app.
    if permission_needed.load(Ordering::Relaxed) {
        permissions::install_watcher(permission_needed.clone(), restart_needed.clone());
    }

    // Run AppKit AFTER the tap source is added to the main run loop. app.run() drives
    // the same main-thread CFRunLoop; the source is in kCFRunLoopCommonModes, so the tap
    // also fires under NSApp.
    let app = NSApplication::sharedApplication(mtm);
    if open_devices {
        crate::settings::open(mtm);
    } else if open_viewer && permissions_ok && _tap.is_some() && cfg.desktop_mode
        && !cfg.android_selected() && config_ready(&cfg) && cfg.permissions().screen
    {
        crate::desktop::open(mtm);
    }
    app.run();

    drop(menu_bar); // keep the handles alive up to this point
    Ok(())
}
