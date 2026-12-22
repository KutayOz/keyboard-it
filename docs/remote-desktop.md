# Remote desktop

## Install and use

1. Install the updated `.dmg` on the Mac and `.msi` on Windows. Keep both computers on the
   same LAN. Windows must be awake, signed in, with its primary display active.
2. Finish the Mac permissions guide. In **Cihazlarım…** choose a discovered Windows PC and Pair & Connect.
   Compare all eight fingerprint groups displayed on both computers, then approve on Windows.
3. Start at login is selected by default during first setup. Windows asks for the scheduled
   task's permission once; declining it leaves the current pairing usable. Retry from
   Windows Settings if needed. The task runs in the interactive user session.
4. Select a saved PC with **Bu Cihaza Geç**, then choose **Ekranı Aç** in the Mac menu bar. This first action opens a native full-screen
   Space visible in Mission Control. The green window button switches between full screen
   and a normal resizable window.
5. While the viewer is focused and a current frame is visible, input goes to Windows.
   Change Spaces, switch applications, close the viewer, or double-tap Fn to release input.
   Ctrl+arrow Space shortcuts remain local. Double-tap Fn again to resume input.
6. Copy plain text normally. **Metin panosunu paylaş** turns automatic text sharing on/off.
   Sharing pauses when the viewer loses focus. Images/files and text above 1 MiB are ignored.

The connection is maintained in the background even before opening the viewer. Reconnection
keeps an existing viewer/Space in place and never activates it. **Bağlantıyı duraklat** stops
connection attempts until unchecked. **Yalnız klavye/fare modu** restores the original
relative-pointer, double-Fn workflow, including with an older Windows receiver.

The Windows physical screen remains the same interactive desktop: this does not create a
separate Windows account/session or blank the physical monitor. Login, UAC's secure desktop,
and a missing active monitor cannot be controlled. The viewer shows a status and retries
capture when the normal desktop is restored. No additional Mac Screen Recording permission
is required because the captured screen is on Windows.

The shared host runtime now lives in `crates/device-host`; the Windows tray delegates
to it. Updated peers negotiate authenticated capabilities before enabling screen/input/
clipboard actions, and each newly approved controller has its own revocable key. Existing
0.5.0 peers retain their original handshake. The macOS/Linux console adapters currently
support input only; see [Universal device support](universal-devices.md).

## Picture quality and performance

Both applications must be updated to 0.5.0 for desktop protocol v2. Saved pairing keys
are preserved. Older receivers still support **Yalnız klavye/fare modu**.

The Mac menu **Görüntü kalitesi** offers:

| Profile | Maximum dimensions | Target | Bitrate |
| --- | --- | --- | --- |
| Doğal çözünürlük · 60 FPS (default) | Source, capped proportionally at 4096 | 60 FPS | Automatic, based on actual dimensions/FPS |
| Doğal çözünürlük · 120 FPS | Same | 120 FPS | Automatic |
| 1080p60 · 20 Mbps | 1920×1080, no upscaling | 60 FPS | 20 Mbps |
| 1440p60 · 40 Mbps | 2560×1440, no upscaling | 60 FPS | 40 Mbps |

Changing a profile reconnects without replacing or focusing the viewer. Hardware, active
Windows monitor refresh rate, Mac display refresh rate and network throughput limit usable
FPS. In particular, sending 120 FPS to a 60 Hz display cannot show 120 distinct frames.
Unsupported encoder FPS fall back to 60/30 before reducing resolution. The connection
status reports effective dimensions, effective encoder FPS, target bitrate and processing path.

In 0.8.0, automatic 1080p60 targets about 15 Mbps. Windows limits its TCP send
buffer to 64 KiB. Every rate, including the fixed 20 and 40 Mbps profiles, is a ceiling:
when pictures leave more slowly than their size explains, the host lowers the encoder
bitrate (down to a sixth, at least 2 Mbps) so a slow link costs sharpness before frame rate.
It climbs back about 10% per second, but stays under a rate that just failed for 10–40
seconds, because another device's download congests Wi-Fi in bursts. A link with almost no
capacity left still drops frames.

When you open a focused viewer with input enabled and the pointer inside the video,
the Mac aligns it once on the first fresh picture. Otherwise it waits for a move.
After Windows acknowledges a standard shape, the Mac draws the pointer locally.
The Windows host continues to composite custom shapes and the cursor for older
or view-only clients. A focus change or release returns control to Windows.

**Performans bilgilerini göster** displays measured decode/presentation-submission rates,
bitrate, decode CPU duration and application ping/pong RTT. **Performans ölçümlerini kaydet…**
saves up to 300 one-second samples as CSV using a native save dialog. Samples stay in memory;
a new connection/profile resets them. No keys, clipboard, images, addresses or pairing secrets
are logged. “submitted_fps” counts display-layer submissions, not physical monitor scanout.
Host capture/encode/send durations measure CPU wall time, not GPU completion. RTT includes
application scheduling and video TCP backpressure; it is not input-to-photon latency.

For a repeatable test, start with 1080p60/20 Mbps, wait 10 seconds after connecting, then
scroll text, drag a window and play a moving test pattern for 60 seconds. Export the CSV,
repeat at 1440p60/40 Mbps and native 60/120, and record Windows GPU/driver, both displays'
refresh rates, network type, effective encoder path and resolution. A high-speed external
camera measuring a physical input and resulting display change is required for true
input-to-visible-response latency. Results on the user's physical PC are not yet measured.

To inspect a local Mac build, launch it with `--viewer` to open the configured
desktop on startup. Normal launches stay in the menu bar. The optional environment
variable `KEYBOARD_IT_STREAM_DIAGNOSTICS=1` prints authenticated cursor negotiation
and up to three minutes of active performance samples per session to stderr.
Each line prefixes the CSV fields with the applied AppKit cursor mode.

## Implementation

- Existing pairing and input protocol v1 remain unchanged. The desktop protocol has its own
  versioned Hello exchange on a separate Noise channel; its PSK is domain-separated from the
  legacy channel. Existing config files receive defaults, not a new pairing key.
- Windows advertises `device_id`, `desktop_version`, and `desktop_port` in the existing mDNS
  service. The desktop listener prefers 5601 and falls back to a dynamically assigned port.
  The installer's program firewall rule also covers that port.
- mDNS and stored hostname/IP are address hints. A saved identity is matched during rediscovery;
  the PSK and authenticated Hello must verify before a new address/identity is persisted.
  On migration, the first authenticated desktop session learns the identity.
- Desktop Duplication keeps an owned D3D11 copy before releasing the captured frame.
  A compute shader rotates, scales and composites color/masked/monochrome cursor shapes.
  The D3D11 video processor converts to limited-range BT.709 NV12 on the GPU. A shared
  DXGI device manager supplies those surfaces directly to a D3D11-aware Media Foundation
  hardware encoder, without reading desktop pixels back to system memory.
- Encoder-owned samples use a bounded 2–4-surface allocator. Captures are skipped when
  surfaces/input credits are unavailable; in-flight textures are not overwritten. Async MFT
  events are polled without the former 100 ms waits. Monotonic timestamps describe actual
  submission time. Capture pacing skips missed deadlines and recovers target FPS after load.
- Hardware encoders that renegotiate their output type on the first output
  (`MF_E_TRANSFORM_STREAM_CHANGE`, e.g. Intel Quick Sync) are renegotiated and continue. Up to
  0.7.0 this was treated as a failure, so every session fell back to CPU encoding, and each
  discarded async transform (never shut down) kept its threads and ~90 MB for the life of the
  receiver. Encoders are now released with `IMFShutdown`/`ShutdownObject`. Media Foundation
  stays started for the process, so a reconnect does not repeat the cold encoder enumeration.
- The bitrate change needs no encoder restart and no keyframe. Quick Sync accepts a live
  change in every rate mode but silently keeps its first rate in CBR, so Intel encoders run
  in unconstrained VBR; the software encoder follows changes in CBR. Other vendors stay on
  CBR and their live changes are unverified. `pairing.log` records a reduction at most
  once every ten minutes.
- Encoding follows screen changes: a change (picture or embedded pointer) is encoded, followed by a
  quarter second of refinement frames; an unchanged screen is refreshed every 500 ms, well
  inside the Mac's three-second frozen-picture watchdog. Keyframes are requested on start,
  reveal, capture recovery and after discarded frames instead of every second; output is
  dropped until the keyframe arrives, the request is repeated every second, and a pipeline
  whose submitted pictures yield no usable output for two seconds is rebuilt.
  The deadline begins when the encoder receives a picture and resets on resync.
  Initialization and time spent hidden do not count toward a stall.
- One capture/encoder pipeline is reused for the session. It survives hiding the viewer for
  15 seconds (Space switches), and desktop-duplication loss (UAC, lock screen, mode switches)
  is recovered on the same device with up to 1 s backoff while the last picture keeps being
  refreshed. The backoff keeps growing when a reopened duplication is lost again within two
  seconds. Only new display geometry or a lost device rebuilds the pipeline.
- The fallback order is GPU surfaces, hardware encoding with CPU conversion, then software.
  A path is abandoned only after two consecutive failures without output; rebuilds back off
  0/250/500/1000/2000 ms.
  The compatibility path preserves cursor/rotation handling and uses row copies for unrotated
  displays. Software conversion uses BT.601 with matching metadata. H.264 remains the codec;
  HEVC/AV1, 4:4:4 and a datagram video transport are not implemented in this version.
- H.264 access units are chunked into at most 60 KiB payloads and assembled with a 16 MiB
  frame bound. The receiver requires contiguous chunks and a five-second transfer deadline.
  Encoded reference frames are decoded in order; only already decoded images are replaced
  in the latest-frame slot. There is no unbounded video queue.
- VideoToolbox produces retained immutable pixel buffers off the main thread. AppKit presents
  ready samples through AVSampleBufferDisplayLayer. The worker prepares them
  without holding the input routing lock. A change of target, display or visibility
  invalidates pending frames. The latest decoded sample replaces any waiting for
  the next display refresh. On macOS 14+, NSView's display link
  follows the current display with a preferred rate up to 120 Hz. Older systems use a 120 Hz
  timer in common run-loop modes, including during dragging/menu tracking. All windows,
  focus, Spaces and cursor visibility changes stay on the main thread.
- Each input event checks focus; a timer is not the only gate. Pointer coordinates account
  for letterboxing and the Windows primary display's position inside the virtual desktop.
  Mouse-up outside the image still releases its Windows button. Menu bar/Dock overlays retain
  local pointer access. Legacy and desktop connections share one generation-based input owner.
- Desktop v2 uses optional capability bit 8 (0x0100) for local cursors. Only
  authenticated peers with negotiated screen and input support may switch modes.
  Tag 16 carries one byte for embedded (0), arrow (1), text (2), hand (3),
  crosshair (4), horizontal resize (5) or vertical resize (6). The Mac coalesces
  adjacent unsent absolute positions and keeps button, key, scroll and release
  boundaries. Each encrypted record and length prefix share one write.
- Heartbeats are sent after one idle second; reads/writes time out after five seconds. If no
  new picture arrives for three seconds while viewing, the Mac releases input, keeps the last
  picture and asks for a keyframe. There is no keyframe record: a hidden → visible `Active`
  pair changes the host's epoch, which every desktop host answers with a resync keyframe. The
  Mac reconnects only after fifteen seconds without a picture. A decode error resets the
  decoder and asks for a keyframe; eight in a row without a good frame still restart the session.
  Receiver socket closure/timeout also releases held inputs. The bounded input queue fails
  closed on overflow; input/control preempt outgoing clipboard fragments.
- On Windows a single writer thread owns the socket. Control records preempt queued video;
  pongs, status, statistics and heartbeats are also interleaved between the chunks of a
  large frame. Display and clipboard records wait for the frame on the wire, because both
  clients reset video reassembly on Display; a new Display also drops frames queued for the
  previous picture. The capture
  loop does not encode while a frame is still being written, so a slow link lowers the frame
  rate instead of accumulating latency; at most three encoded frames queue, and an overflow
  discards unsent frames and restarts from a keyframe. Every session end is written to
  `pairing.log` with its reason, together with the selected encoder.
- Clipboard synchronization baselines are reset on focus loss, connection and sharing changes.
  New Mac text copied while the Space is inactive is shared only after returning to it;
  reconnecting still discards pending old clipboard content.
  Remote transfer IDs and content tracking suppress echoes. Local clipboard text is never
  replayed merely because a connection was re-established. Text is UTF-8 on the wire,
  Unicode text on Windows and a native string on macOS; limit 1 MiB, no NUL characters.

## Validation

Automated commands:

```sh
cargo test --workspace --locked
cargo check --workspace --locked
# macOS-only: exercise AppKit + VideoToolbox + AVSampleBufferDisplayLayer on the main thread
cargo run -p mac-sender --locked -- --check-viewer
cargo run -p mac-sender --locked -- --check-devices
# Optional cross-platform type checking from macOS (install this Rust target first):
cargo check -p win-receiver --target x86_64-pc-windows-gnu --tests --locked
```

The suite covers protocol limits/reassembly, mismatched versions/keys, authenticated
reconnection, unauthenticated socket isolation, port collision fallback, stale-owner cleanup,
clipboard echo/reconnect behavior, pointer mapping, and real VideoToolbox decoding using a
small generated H.264 test-pattern fixture. A main-thread native viewer smoke check also
validates full-screen window configuration and the Objective-C display-layer calls without
showing a window or requesting input permissions. Windows-native tests also exercise the software
Media Foundation encoder without requiring screen capture. WARP compute tests compile and
execute the production cursor/rotation shader for four orientations and color, masked and
monochrome cursor operations without requiring a physical GPU. Settings bounds, deadline
recovery, telemetry wire records and bounded CSV reporting also have automated tests. Native macOS and Windows CI jobs
run tests before packaging `.dmg` and `.msi` artifacts. The Windows writer queue (preemption,
interleaving, Display as a frame barrier, bounded overflow, idle heartbeat, write failure),
encode cadence, keyframe gate retries, capture-reopen backoff and fallback policy run on every
platform.

Seven Windows tests require an interactive desktop and are skipped in CI. The hardware
encoder test requires a compatible GPU. The cursor negotiation test requires a standard
pointer that DXGI reports separately from the image. Run them on Windows with

```sh
cargo test -p device-host --lib --locked -- --ignored
```

`hardware_encoder_streams_and_releases_its_resources` fails on the 0.7.0 encoder (stream
change error; threads grew 13 → 23 over five encoders). `mac_style_session_streams_steadily_and_cleans_up`
drives the real listener over loopback with the Mac's handshake and checks the first keyframe,
frame gaps under the watchdog, pong latency, reveal keyframe, recovery after a three-second
reader stall, and flat thread/memory use over reconnects. On an Intel UHD (Quick Sync) +
RTX 3060 laptop at 1920×1080 it used GPU surfaces, sent 16–34 frames in three static seconds
instead of 180, and kept 12 threads and ~110 MiB private memory across 12 reconnects. Loopback
results are not a substitute for the physical Mac/Windows acceptance below.

Manual acceptance on a real Mac/Windows pair is still required:

| Scenario | Expected result |
| --- | --- |
| First pairing and restart of both apps/OS sessions | One approval; reconnect without IP/key entry |
| Sleep/wake, Wi-Fi reconnect, DHCP address change | Rediscover and authenticate the same PC |
| Switch Spaces/applications or close/minimize viewer | Mac input restored; no stuck Windows keys/buttons |
| Network cut while dragging or holding modifiers | Input released; viewer retained; fresh frame before resuming |
| Copy Turkish/emoji text in both directions | Correct text, no echo, no sharing while unfocused |
| Disable/re-enable sharing or reconnect | Existing clipboard not replayed |
| Letterboxing, Retina scaling, rotated primary display | Pointer/cursor and clicks align; outside-image release works |
| Hardware encoder unavailable/fails | Software fallback or a clear capture status |
| Lock/UAC and return to desktop | No frozen-screen input; capture automatically recovers |
| Older receiver | Clear update message; input-only mode remains usable |

Performance acceptance targets on a healthy LAN: reconnect within 10 seconds of the PC
becoming reachable; at 1080p/60 FPS, input-to-visible-response at or below 150 ms. These are
measurement targets, not verified guarantees. Record hardware, effective resolution, encoder,
network conditions and observed latency during physical-device validation. Headless/virtual
monitors, WAN connectivity, audio, files and monitor selection are outside this version.

## 0.6.2 pairing security

New pairings use pairing v2 and require both apps at 0.6.2. Compare the entire fingerprint,
not just the first group. Input/desktop versions and saved pairing credentials are unchanged.
The input listener now waits for a valid transport event before replacing an active session.
Updated controllers send a zero-motion event immediately. Older controllers only acquire
ownership on their first event and may reconnect after a five-second idle proof timeout.
See [security review](security-review.md) for reproducible evidence and remaining limits.
