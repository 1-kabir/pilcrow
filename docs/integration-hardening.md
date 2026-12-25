# Integration hardening — features 1–6

Branch: `feat/integration-hardening`, stacked on `feat/mcp-work-sessions`.
Base proof: working copy and remote `feat/mcp-work-sessions` both at
`df4984a676bb822e201f0a4a351731c27e6dffaa`. `main` stayed at
`07ee23b21270a41e48531b6a2f0be5c24bf77ed0`; `feat/browser` at
`363173ccb812ce236e8626a57418fa48901aec9c`. No merge, no deploy, no panel UI work.

## What the harness proves

`panel/test/integration.test.js` boots the compiled Rust `pilcrow-node` process with an
in-process panel (`createPanel` from `panel/src/server.js` on a real HTTP/WebSocket port).
Two tests:

1. **Happy path across all six features**: panel login, enrolment token, node enrol + connect,
   MCP initialize/tools list, work session (14-day active TTL), file CRUD on the real
   filesystem, system metrics subscribe/history, process list + kill confirm gate + self-tree
   block, real PTY terminal (printf, background child, Ctrl+C), browser detection and launch
   through a **fake Chromium** wrapper, user main terminal + main browser, agent browser
   hijack refused, main-session attach denied → pending → user approves → shared output,
   detach ≤5 s with main terminal still alive, user close of main browser, agent browser
   tools (screenshot/click/type/key/scroll/navigate/tabs) and `/browser/ws` screencast frame,
   user close of agent browser, archive killing real child + browser PIDs, audit entries,
   14/90-day fields.
2. **Failure paths**: node `SIGSTOP` + socket drop mid-terminal (offline labels consistent
   across machines/system/browser/terminals, active session stays alive, `SIGCONT` reconnect
   keeps scrollback and same node PID); 9 MB chunked upload dropped mid-transfer (no target
   name, `.pilcrow-upload-<id>.part` holds 8 MiB, offline chunk rejected 503, resume after
   reconnect matches hash and removes the part); download dropped mid-stream (no leaked
   transfer state, retry hash matches); panel close + reopen on the same DB/port (immediate
   offline labels with same `lastSeenAt`, old session cookie still valid, node reconnects same
   PID, terminal scrollback + input work); token revocation archives the session, kills real
   terminal child and browser, returns `cleanup_verified`, MCP returns 401; node `SIGKILL`
   crash with registered stray + orphan terminal child + orphan browser, restart cleans all
   three, lost terminal reported `state:'lost'`, typed input rejected `terminal_not_found`,
   and end/close return `already_gone`, archive verifies, no live PID remains; machine key revocation
   stops the node reconnect loop with a clear log, node exits 0, machine gone.

### Fake browser label

The sandbox has no browser and no `DISPLAY`. The harness writes a temporary `chromium`
wrapper that runs `panel/test/fixtures/fake-browser.mjs`: a **fake loopback CDP server**
that writes `DevToolsActivePort`, answers CDP Target/Page/Input/Browser commands and emits
synthetic screencast frames (`fake-jpeg-bytes`). It is not Brave/Chrome/Edge and does not
prove real browser, real profile, rendering, input fidelity or frame quality. Those stay
unproven.

### Run

From `panel/`: `npm test` (runs `node --test test/*.test.js`, includes
`integration.test.js`; needs Node ≥22 and either `node/target/debug/pilcrow-node` or a
Rust toolchain to build it). The integration test sets `PILCROW_INT_DEBUG=1` to dump node
logs.

Full outputs: `docs/integration-test-output/rust.txt` (`cargo test --no-fail-fast`) and
`docs/integration-test-output/panel.txt` (`npm test`), plus `hygiene.txt` (post-run process
check).

## Integration bugs exposed and fixed

- **Node welcome race**: panel sent browser-status/system cleanup frames before `welcome`;
  the node consumed the first text frame as the greeting, so early messages could be lost.
  Panel now sends `welcome` first.
- **Panel restart stale online**: after a panel restart, machines could show `online=1`
  with stale state. Panel now calls `presence.markAllOffline()` at startup; labels are
  consistent across machines/system/browser/terminals.
- **Token revocation leak**: deleting an agent token removed rows but could leave live
  session processes/browsers. Revocation now awaits session archive, kills processes,
  detaches attaches with `token_revoked`, and reports `archived_session_ids` +
  `cleanup_verified`.
- **Browser hijack**: an agent could launch a browser while the user's main browser was
  running, taking over ownership. Launch now takes a per-machine lock and refuses with
  `browser_not_in_session`.
- **Stale `DevToolsActivePort`**: relaunch with the same profile could read a dead port
  from the previous run and fail `cdp_unreachable`. Node removes the stale file before
  launch.
- **Closed terminal/browser resources stayed in work sessions**: user close of browser or
  terminal close now removes the corresponding session resource; MCP `browser_close` /
  `terminal_end` treat already-gone resources as `already_gone`.
- **Lost terminals**: after a node crash/restart, MCP now reports `state:'lost'` for a
  terminal that is offline-or-missing from sync and rejects input with
  `terminal_not_found` instead of pretending it exists.
- **Archive/sweep races**: token revoke + expiry + sweep could double-clean or double-kill;
  guarded with in-flight sets and re-reading the row to choose `session_expired` vs
  `session_archived`.
- **Spec drift (pilcrow-01)**:
  - Defaults aligned to spec: heartbeat 15 s, offline after 45 s, reconnect backoff
    1 s doubling to 60 s, enrolment token default TTL 15 min (was 10 s/30 s/500 ms→30 s/24 h).
  - Revoked machine key now stops reconnecting: node treats close 4001 / HTTP 401 as fatal,
    logs "machine key was revoked or rejected", runs local cleanup and exits 0 (was retrying
    every backoff).
  - Password hashing uses Node built-in **scrypt** (memory-hard KDF), not argon2/bcrypt as
    named in the spec; plaintext passwords are never stored. Flagged, not changed, because
    scrypt meets the "never plaintext" rule and avoids a new dependency — Kabir to accept or
    request argon2/bcrypt.
- **Hygiene**: the harness now runs `pilcrow-node cleanup-strays` in `finally` and kills any
  registered PID still alive, so a failed assertion cannot leak a fake browser or child.

## Spec reconciliation (Hindsight `pilcrow` bank)

Specs recalled: `pilcrow-01-agent-core-enrolment` (found after recall; earlier candidate ids
missed), `pilcrow-02-terminal`, `pilcrow-03-files`, `pilcrow-04-system-info`,
`pilcrow-05-browser`, `pilcrow-06-mcp-work-sessions`, plus `pilcrow-master-spec`.

### 14-day active TTL vs 90-day archive retention (feature 6)

Not a conflict. Spec pilcrow-06 says an active work session expires **after exactly 14 days**
(and is archived). The **90 days** is the retention window for archived session metadata, from
the spec's open question defaulted by the batch brief ("archived metadata retained 90 days then
pruned"). Both are now explicit in code and API: `/api/work-sessions` returns
`active_ttl_days: 14` and `archived_retention_days: 90`; docs/feature-06-mcp-work-sessions.md
states both. An expired session archives at day 14; its archive row is pruned 90 days later.

### Drift and gaps, flagged clearly

- **Feature 06 UI**: spec requires a Sessions page, attach indicator and manual archive UI.
  The brief holds all panel UI for Kabir's layout description, so only the API exists
  (`/api/work-sessions`, archive route, attach approve/deny). This is an open spec gap, not
  claimed done.
- **Feature 06 node restart**: spec says session terminals live for the session's life;
  feature-02 rule says a node restart reports terminals lost honestly. Resolution: the work
  session stays active, its terminals become `lost` (never silently vanished), and explicit
  end/archive cleans them. Open question default.
- **Feature 01 service/installer**: spec's auto-start service, per-OS install command, UI
  "Add machine" and "service restarts killed agent" are not built (systemd/Windows service
  deferred; harness restarts the node manually). Flagged as unbuilt.
- **Feature 01 single static binary / RAM <30 MB**: release binary is not built as musl
  static here and idle RAM is not measured. Unproven.
- **Feature 01 password KDF**: scrypt vs argon2/bcrypt named in spec (see above).
- **Feature 05 browser**: real Brave/Chrome/Edge, real profile, smooth/sharp presets and
  screenshot/input fidelity are unproven; only fake loopback CDP is exercised.
- **Feature 02/03/04 acceptance**: backend paths are now proven against a real node on Linux;
  Windows ConPTY/paths and real machines remain unproven. Some spec acceptance items are UI
  (panel display of last-seen/labels, screenshot self-review) and are held with the UI.
- **Feature 03 large/zip/range**: harness covers chunked upload, download drop and file CRUD;
  zip/range streaming and symlink edge cases rely on existing feature tests (Linux only).

## Proven vs unproven

Proven (Linux sandbox, real node binary + real panel HTTP/WS, fake CDP browser labelled):

- Enrolment/auth, token single-use, agent token MCP 401, machine key revocation exits node.
- Terminal create/output/input/Ctrl+C/scrollback/reattach across node disconnect and panel
  restart; main session attach gate approve/deny; detach ≤5 s.
- Files CRUD, chunked upload drop/resume/hash, download drop/retry, no `.part` or transfer leak.
- System metrics/history, process list/kill confirm/self-tree block, offline labels.
- Browser launch/screenshot/click/type/key/scroll/navigate/tabs/screencast through fake
  Chromium; ownership rules (user main browser, agent hijack refused, user close clears
  resource); archive kills real child + fake browser.
- Work session 14-day expiry/archive, token revoke archive, crash orphan cleanup, no leaks.

Unproven / not built:

- Real Brave/Chrome/Edge, real profile, DISPLAY/GPU, screencast quality/latency, Windows
  ConPTY and Windows/macOS paths.
- Panel UI for any feature (held for Kabir layout), including Sessions/attach UI.
- Auto-start service/installer and kill-restart recovery; musl static binary; idle RAM.
- Live external MCP client (harness uses HTTP JSON-RPC to the MCP endpoint); multi-machine
  concurrency; real network/Tailscale; panel deploy.
- Tests were run as root in the sandbox; file permission edge cases under a normal user are
  unverified.

## Recheck

- `cargo test --no-fail-fast` (Rust): see `docs/integration-test-output/rust.txt`.
- `npm test` (panel + integration): see `docs/integration-test-output/panel.txt`.
- Stray check after runs: `docs/integration-test-output/hygiene.txt` (no `pilcrow-node`,
  fake browser, or test `sleep` processes alive).
