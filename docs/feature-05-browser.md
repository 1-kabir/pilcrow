# Feature 5 — Real browser via CDP screencast (backend / protocol / tests)

Scope: node browser control over localhost CDP, protocol messages and binary
frame format, panel relay + HTTP API + `/browser/ws` viewer socket, and tests.
No panel UI (layout is held for Kabir's UI session). No merge, nothing to
`main`, nothing public, no deploy.

## Spec recall proof

Recalled from Hindsight bank `pilcrow`, document `pilcrow-05-browser` (Step 0b):

- content_hash: `c1ef69d1ecac3694a136f7a660284c24668c9daa04b26628f99bfce6cab7926c`
- tags: `source:muse`, `spec`
- Re-read before reporting; the code was rechecked against it (see
  "Recheck vs spec" below).

## Base and branch proof

- Required base: `feat/system-info` at
  `e16cac10a46aae4457444941d0589c281f7d3234`.
- Proved before building: `git rev-parse HEAD feat/system-info` and
  `git ls-remote` both returned `e16cac10a46aae4457444941d0589c281f7d3234`.
- Branch: `feat/browser`, created from that commit. Stacked diff only; `main`
  was not touched.

## Node side (`node/src/browser.rs`, protocol in `node/src/protocol.rs`)

New crates: `base64 = "0.22"`, `url = "2"`, Tokio `net` feature
(`node/Cargo.toml`, `Cargo.lock` updated). No browser binary and no `DISPLAY`
exist in the Linux sandbox, so all live-browser behavior below is exercised
against an in-process fake CDP WebSocket+HTTP server on `127.0.0.1` and a fake
launcher (`sh -c 'sleep 60'` in its own process group).

- **Detection**: finds Chromium-family browsers (Brave, Chrome, Chromium, Edge)
  and their profiles on Linux paths (`~/.config/BraveSoftware/Brave-Browser`,
  `google-chrome`, `chromium`, `microsoft-edge`). Profile names come from
  `Preferences.profile.name`, then `Local State.profile.info_cache`, then the
  directory name. Default profile = `last_used` else `Default` else first.
- **Locked profiles**: lock detected from `SingletonLock` symlink (`host-pid`,
  pid parsed) or `lockfile`. Launch of a locked profile first probes localhost
  CDP ports (`9222..9224`, overridable in tests) and attaches to the running
  browser if one answers. Otherwise: `allow_fallback` not set -> error
  `profile_locked`; `allow_fallback` set -> launch a separate fallback profile
  under `<profile-root>-pilcrow-fallback/Default`, labelled
  `profile_mode: "fallback"`, `is_fallback: true`, `requested_profile_id`,
  `profile_locked: true`, and a `profile_note` that says FALLBACK and not
  signed in. The panel never rewrites those labels. A real profile is never
  silently swapped for a fallback.
- **CDP binding (localhost only)**: launched browsers get
  `--user-data-dir=<real profile>`, `--remote-debugging-port=0`,
  `--remote-debugging-address=127.0.0.1`, `--no-first-run`,
  `--no-default-browser-check`, plus `--headless=new` or `--new-window`,
  `--window-size=W,H`, and `about:blank`. The port is read from
  `<user-data-dir>/DevToolsActivePort`. `validate_cdp_url` accepts only `ws://`
  with a loopback IP literal (`127.0.0.0/8`, `::1`) and a port; it rejects
  `localhost`, LAN/public IPs, `0.0.0.0`, non-ws URLs and URLs without a port.
  The `/json/version` probe and the WebSocket client use `reqwest` with
  `.no_proxy()` and only loopback addresses.
- **Display mode**: headful when a display exists, else headless. The chosen
  mode and reason are labelled in the session (`display`, `display_note`).
- **Quality modes**: presets Smooth `{30fps, 1280x720, JPEG 55}`, Balanced
  `{20fps, 1920x1080, JPEG 72}`, Sharp `{10fps, full-res (no max size), JPEG
  90}`. Auto starts at the current/balanced preset, degrades one step when one
  sample is bad (bytes > 2.5 MB/s, latency > 250 ms, fps < 8, drop > 0.5) and
  recovers one step after 3 healthy 1 s windows (bytes < 800 KB/s, latency <
  80 ms, fps >= 18, drop < 0.15). Auto measures latency with a
  `Runtime.evaluate` ping. Changes are pushed as `browser_quality_changed`.
- **Frame policy**: the CDP reader acks every `Page.screencastFrame`
  immediately on a priority ack channel. `FrameThrottle` enforces the preset
  minimum interval (`1000/fps` ms). `LatestSlot` holds at most one frame; a
  newer frame replaces an older one and counts the old one as dropped. The
  per-connection pump takes the latest frame and `try_send`s binary; if the
  viewer-bound queue has less than 256 free slots or the send fails, the frame
  is dropped and counted. Frames never enter the command queue; input uses a
  separate biased channel in the session actor, so input is never queued
  behind a frame backlog.
- **Frame format**: `FRAME_BROWSER = 0x20`, 17-byte header
  `[kind u8][seq u32 BE][ts_ms u64 BE][width u16 BE][height u16 BE]` + JPEG
  bytes. `encode_browser_frame` / `decode_browser_frame` live in
  `protocol.rs`.
- **Input encoding (CDP Input domain)**:
  - click -> `mousePressed` + `mouseReleased` (left/right/middle, buttons
    1/2/4 then 0, clickCount clamp 1..3, modifiers Alt=1 Ctrl=2 Meta=4
    Shift=8); move -> `mouseMoved`; scroll -> `mouseWheel` with deltaX/deltaY;
    touch -> `touchStart`/`touchMove`/`touchEnd`/`touchCancel` with point ids;
    type -> `Input.insertText`; key -> `keyDown` with text for printable keys,
    `rawKeyDown` for special keys or with Ctrl/Alt/Meta, then `keyUp`.
  - Special keys: Enter, Backspace, Tab, Escape, Delete, Insert, Home, End,
    PageUp, PageDown, arrows, Space, Shift, Control, Alt, Meta, F1..F12.
    Single-character Shift input uppercases. Unknown key, bad coordinates,
    empty touch points and unknown buttons return `invalid_input`.
- **Tabs and navigation**: list, switch, open, close tabs; navigate (`goto`),
  back/forward via `Page.getNavigationHistory` + `Page.navigateToHistoryEntry`
  (`no_history` when unavailable), reload via `Page.reload`. Address-bar URLs
  are normalised and limited to `http`, `https` and `about:blank`; a scheme
  without `://` gets `https://`; other schemes return `invalid_url`. CDP
  `errorText` maps to `navigation_failed`.
- **Lifecycle**: single browser instance/profile per machine in v1. Launch
  with the same browser+profile while running returns the current session
  (idempotent); a different browser/profile returns `already_running`. The
  browser runs in its own process group, is registered in the process registry
  under owner `browser`, and keeps running when the panel disconnects; tabs
  stay intact and a reattach returns them. Explicit close sends
  `Browser.close` (500 ms), then kills the whole tree and verifies it is gone;
  for an attached browser it verifies the CDP port stops answering after
  `Browser.close`. Node shutdown closes launched trees and leaves attached
  browsers running. `Shared::drop` is a best-effort kill of a launched tree.
- **Crash and relaunch**: crash is detected from process exit, CDP disconnect
  or `Target.targetCrashed`. The session enters `crashed` and keeps its tabs
  and labels. `browser_relaunch` kills any old tree and relaunches with the
  previous config (or reattaches). A fallback stays a labelled fallback.
  Explicit close clears the last launch/attach config.
- **Audio**: none. The protocol always reports `audio: false`, and no audio
  path is implemented. Clipboard sync is deferred to the UI stage.
- **Error codes**: `browser_not_found`, `browser_not_installed`,
  `profile_not_found`, `profile_locked`, `already_running`,
  `relaunch_unavailable`, `not_running`, `no_tabs`, `no_history`,
  `cdp_not_local`, `cdp_unreachable`, `navigation_failed`, `invalid_input`,
  `invalid_url`, `invalid_request`, `queue_full`, `timeout`, `cdp_error`,
  `launch_failed`, `close_not_verified`, `unsupported`, `machine_offline`.

### Protocol additions (`node/src/protocol.rs`)

- Shared types: `BrowserInfo`, `BrowserProfileInfo`, `BrowserTab`,
  `BrowserQualitySettings`, `BrowserCdpInfo`, `BrowserSessionInfo`,
  `BrowserTouchPoint`, `BrowserInputEvent` (tagged by `kind`), plus
  `encode_browser_frame` / `decode_browser_frame`.
- Panel -> node: `BrowserDetect`, `BrowserLaunch`, `BrowserAttach`,
  `BrowserRelaunch`, `BrowserClose`, `BrowserStatus`, `BrowserTabs`
  (list/switch/open/close), `BrowserNavigate` (goto/back/forward/reload),
  `BrowserInput`, `BrowserQuality`, `BrowserScreencast`.
- Node -> panel: `BrowserDetected`, `BrowserLaunched`, `BrowserAttached`,
  `BrowserRelaunched`, `BrowserStatusResult`, `BrowserClosed`,
  `BrowserTabsResult`, `BrowserNavigated`, `BrowserInputResult`,
  `BrowserQualityResult`, `BrowserScreencastResult`, `BrowserCrashed`,
  `BrowserQualityChanged`, `BrowserError`.
- `PanelMessage` now derives `PartialEq` instead of `Eq` (f64 input fields).

## Panel side (`panel/src/browser.js`, `panel/src/server.js`)

- **`BrowserHub`**: tracks node sockets, cached latest `{session,
  received_at_ms}`, viewer sockets (`/browser/ws`), and pending requests with
  timeouts. On node attach it sends `browser_status`; if viewers exist it also
  sends `browser_screencast {enabled: true}`. On node detach it rejects
  pending requests with `machine_offline` and keeps the cache with
  `node_online: false`, `stale: true`, `stale_reason: 'machine_offline'`. On
  revoke it clears the cache and closes viewers. On close it rejects pending
  requests.
- **Frames**: `handleNodeBinary` consumes only `FRAME_BROWSER` (`0x20`)
  frames, relays them to viewers, and drops a frame for any viewer whose
  `bufferedAmount > 512 KB` (counted as dropped, never buffered). Non-browser
  binary frames are left to the files/terminal handlers.
- **Pushes**: `browser_crashed`, `browser_quality_changed`, session results
  and `browser_closed` update the cache and broadcast to viewers.
- **Viewers**: attaching a viewer sends the current status and starts the
  screencast; detaching the last viewer sends `enabled: false` and never closes
  the browser. `/browser/ws` requires panel login (401) and a known machine
  (404). The viewer socket carries status pushes and binary frames; it accepts
  `browser_ping` -> `browser_pong` and rejects control messages.
- **HTTP API** (all require panel login; `machine_id` required):
  - `GET /api/browser/detect?machine_id=`
  - `GET /api/browser/status?machine_id=` — fresh node status when online;
    cached status with stale labels when offline.
  - `POST /api/browser/launch` — `browser_id`, optional `profile_id`,
    `allow_fallback`, `headless`, `window_width`, `window_height`.
  - `POST /api/browser/attach` — optional `port`, `ws_url`, `browser_id`,
    `profile_id`.
  - `POST /api/browser/relaunch`, `POST /api/browser/close`.
  - `POST /api/browser/tabs` — `action` list/switch/open/close, `tab_id`,
    `url`.
  - `POST /api/browser/navigate` — `action` goto/back/forward/reload,
    `tab_id`, `url`.
  - `POST /api/browser/input` — `event` object, optional `tab_id`.
  - `POST /api/browser/quality` — `mode`, optional `preset`.
  - `POST /api/browser/screencast` — `enabled` boolean.
- **Error status mapping**: 400 `invalid_request`/`invalid_url`/
  `invalid_input`; 403 `cdp_not_local`; 404 `machine_not_found`/
  `browser_not_found`/`browser_not_installed`/`profile_not_found`/
  `tab_not_found`/`not_found`; 409 `profile_locked`/`already_running`/
  `already_closing`/`not_running`/`no_history`/`no_tabs`/`relaunch_unavailable`;
  500 `launch_failed`/`close_not_verified`; 501 `unsupported`; 502
  `navigation_failed`/`cdp_error`; 503 `machine_offline`/`cdp_unreachable`/
  `queue_full`; 504 `timeout`; 401 `unauthorized`.

## Tests

Full saved output: `docs/feature-05-test-output/rust.txt` and
`docs/feature-05-test-output/panel.txt`.

- Rust (`cd node && cargo test --no-fail-fast`): **84 tests, 83 passed,
  0 failed, 1 ignored** (the pre-existing ignored overhead benchmark).
  - `protocol::tests::browser_messages_and_frames_roundtrip`
  - `browser::tests::quality_presets_differ_and_auto_adapts_and_recovers`
  - `browser::tests::frame_throttle_and_latest_slot_drop_stale_frames_never_buffer`
  - `browser::tests::input_encoding_click_type_scroll_touch_and_special_keys`
  - `browser::tests::profile_detection_reads_profiles_names_locks_and_fallback_label`
  - `browser::tests::launch_args_use_real_profile_and_loopback_and_display_modes`
  - `browser::tests::cdp_url_must_be_loopback_and_devtools_port_parses`
  - `browser::tests::address_bar_urls_are_normalised_and_limited_to_web_schemes`
  - `browser::tests::process_tree_cleanup_kills_children_and_verifies`
  - `browser::tests::locked_profile_attaches_or_uses_explicit_labelled_fallback`
  - `browser::tests::cdp_session_lifecycle_tabs_navigation_input_screencast_and_close`
  - `browser::tests::crash_is_reported_and_relaunch_recovers_tabs_and_process`
- Panel (`cd panel && npm test`): **26 tests, 26 passed, 0 failed**, including 3
  new browser tests:
  - `browser API relay: detect, launch, locked-profile labels, tabs,
    navigation, input, quality, errors and offline`
  - `browser frames stream to viewer websocket; status pushes, crash,
    reconnect and relay stop`
  - `browser frame relay drops frames for a backed-up viewer and never buffers`
- Existing-test stability fix: `system::tests::linux_metrics_match_os_tools_within_5_percent`
  failed once in the first full parallel run (sampler baseline did not line up
  with the `/proc/stat` window). The test now takes an aligning baseline sample
  right before the `/proc/stat` snapshot and uses a 1 s window; the ±5 %
  tolerance is unchanged. The full suite then passed.
- After both suites: no stray `sleep 60`, node or browser test processes were
  found (`ps` check).

## Acceptance table (spec vs proof)

| Spec item | Status | Evidence |
| --- | --- | --- |
| Detect installed browsers and profiles | Proven in unit test | `profile_detection_reads_profiles_names_locks_and_fallback_label`, panel detect relay test (fake node) |
| Launch or attach with real profile | Code + fake-CDP tests only; live browser unproven | `launch_args_use_real_profile_and_loopback_and_display_modes`, `cdp_session_lifecycle...` |
| CDP localhost WebSocket only; port never beyond localhost; verified in tests | Code + unit tests; live LAN scan unproven | `--remote-debugging-address=127.0.0.1`, `--remote-debugging-port=0`, `validate_cdp_url` test, fake CDP bound to `127.0.0.1` |
| `Page.startScreencast` frames relayed node -> panel | Proven with fake CDP + panel viewer test; live browser unproven | lifecycle test, panel frames test, stall/drop test |
| Input via CDP Input domain (click/type/scroll/touch/key/special keys) | Encoding proven against fake CDP; live browser unproven | `input_encoding_click_type_scroll_touch_and_special_keys`, panel input relay |
| Tabs/address/navigation (list/switch/open/close, navigate, back/forward/reload) | Proven against fake CDP; live browser unproven | lifecycle test, panel tabs/navigate tests |
| Quality Smooth/Balanced/Sharp/Auto presets and Auto adapt/recovers | Presets + Auto state machine proven in unit test; live fps measurement and UI debug line unproven (no UI) | `quality_presets_differ_and_auto_adapts_and_recovers`, panel quality relay |
| Stale frames dropped, never buffered; bounded frame queues | Proven in unit + panel tests | `frame_throttle_and_latest_slot_drop_stale_frames_never_buffer`, panel backed-up-viewer test |
| Input never queued behind frame backlog | By construction (separate command/input channel, frames never enter command queue; capacity check `queue_full`); no dedicated stress test | code review only — listed as a gap |
| Browser keeps running on panel disconnect; reattach with tabs intact | Proven in node lifecycle test and panel relay/reconnect test; live browser unproven | `cdp_session_lifecycle...` (stop screencast keeps process/tabs, reattach), panel frames test |
| Explicit close ends it | Proven against fake browser + fake CDP | `cdp_session_lifecycle...`, panel close relay |
| Crash -> crashed state + relaunch protocol | Proven against fake browser + fake CDP | `crash_is_reported_and_relaunch_recovers_tabs_and_process`, panel crash/relaunch tests |
| Locked profile: attach via CDP if available else labelled fallback; never silently switch | Proven against fake CDP + fixture; live Chrome profile lock unproven | `locked_profile_attaches_or_uses_explicit_labelled_fallback`, panel locked-profile test (409 without flag, labelled fallback with flag) |
| No audio | Proven in protocol/relay (`audio: false`) | panel status assertion; no audio code |
| Whole-tree cleanup, no stray processes/leaks | Proven with fake launcher tree + `ps` check; Windows kill path unproven | `process_tree_cleanup_kills_children_and_verifies`, lifecycle close verification |
| Headful when display else headless, labelled | Proven in unit test; real display unproven | `launch_args_use_real_profile_and_loopback_and_display_modes` |
| Existing suites pass | Proven; full output saved | `docs/feature-05-test-output/rust.txt`, `panel.txt` |

## Unproven / gaps (honest)

- **Live Brave/Chrome/Edge end-to-end is unproven.** The sandbox has no
  Chromium-family browser and no display. No real browser was launched, no real
  profile was opened, no real page was screenshotted, clicked, typed into or
  navigated.
- **Windows is unproven**: paths, profile lock detection, process-tree kill
  (`taskkill`), headful display detection and real-browser metrics were not
  run. Only Linux code paths and fixtures were exercised.
- **Real CDP compatibility is unproven**: tests use an in-process fake CDP
  server. Real Chrome may differ in target/session handshake details,
  screencast parameter support, or `Browser.close` timing.
- **Sustained frame rate (e.g. >= 24 fps at 720p over 60 s) was not
  measured.** No live browser and no video capture in this sandbox.
- **LAN reachability of the CDP port was not scanned from a second host.**
  Loopback binding is enforced in launch args and URL validation, and the fake
  CDP server binds `127.0.0.1` only.
- **UI is not built** (firm rule): no browser view, address bar, tabs bar,
  quality selector or debug fps line. The panel exposes only the relay/API and
  `/browser/ws` frame socket for the later UI stage.
- **Clipboard sync** is deferred by spec.
- **Input-behind-frame-backlog isolation** is a design property, not a
  dedicated stress test.

## Recheck vs spec (before reporting)

- Rechecked spec points: detect browsers/profiles; CDP over localhost only;
  `Page.startScreencast` relay; CDP Input click/type/scroll/touch/key incl.
  special keys; tabs/address/navigation list/switch/open/close + navigate +
  back/forward/reload; four quality modes with Auto adapt; stale frames dropped
  never buffered; input independent of frame backlog; browser survives panel
  disconnect with tabs intact; explicit close ends it; crash state + relaunch;
  locked profile attach-or-labelled-fallback, no silent switch; no audio;
  whole-tree cleanup; bounded queues; presets Smooth 30 fps lower-res, Balanced
  20 fps native-ish, Sharp 10 fps full-res high JPEG; headful/headless label;
  single instance/profile v1.
- All items are implemented or explicitly listed above as unproven/gap. No
  panel UI work was done. Nothing was merged, deployed, launched publicly, or
  pushed to `main`.
