# Feature 06 — MCP server + work sessions

Branch: `feat/mcp-work-sessions`, stacked on `feat/browser`.
Backend, protocol and tests only. No panel UI is built. The Sessions page and the
"agent attached" indicator are held for Kabir's layout description. This feature
exposes the API and state that UI will read.

## Step 0 — base and spec proof

- Base proof before any code: `feat/browser` local HEAD and
  `git ls-remote origin refs/heads/feat/browser` were both
  `363173ccb812ce236e8626a57418fa48901aec9c`. `main` stayed at
  `07ee23b21270a41e48531b6a2f0be5c24bf77ed0`. Working tree was clean.
- Created `feat/mcp-work-sessions` at that commit and wrote code only on it.
- Hindsight `pilcrow` bank document `pilcrow-06-mcp-work-sessions` was recalled.
  Content hash `eec9797792e8636886e60a56f6e98c2bff7d52f898c94fc254fe2304a17f5b49`,
  tags `source:muse`, `spec`. The recalled text matches the spec pasted in the
  brief.

## What was built

### Node (Rust)

One protocol addition, no parallel terminal/file/browser implementation:

- `PanelMessage::BrowserScreenshot { request_id, tab_id? }` and
  `NodeMessage::BrowserScreenshotResult { request_id, tab_id, format, data_b64 }`.
- `BrowserService::screenshot(tab_id)` calls CDP `Page.captureScreenshot`
  (`format: "jpeg"`, `quality: 80`) on the target tab session and returns the
  base64 JPEG. It reuses the existing CDP connection, tab session map and
  `tab_not_found` / `not_running` / `no_tabs` errors.
- Browser command routing includes the new message in `browser_request_id`,
  `route()` and `handle_browser_panel_message`.
- Tests: protocol roundtrip for the screenshot messages; fake CDP answers
  `Page.captureScreenshot`; the browser lifecycle test asserts the screenshot
  reply, the CDP call parameters/session, and `tab_not_found`.

Everything else (terminals, scrollback, special keys, files CRUD, browser input
and tabs/navigation) already existed in features 02/03/05 and is reused through
the panel hubs and node protocol.

### Panel (Node.js)

New modules:

- `panel/src/agent-tokens.js` — per-agent MCP tokens issued through the panel
  API. Token shown once (`pc_ag_...`), stored as SHA-256 hash, revocable.
  `validateAgentToken` rejects missing/revoked tokens.
- `panel/src/work-sessions.js` — `WorkSessionHub`:
  - Sessions expire exactly 14 days (`WORK_SESSION_TTL_MS = 14 * 24h`) after
    creation. There is no renewal API. Expiry is enforced on every tool call
    and by the periodic sweep. Expired sessions are archived with reason
    `expired`.
  - Ownership tables record every terminal and browser created through a
    session, plus machines touched. Terminals live in the node and are tracked
    by `(work_session_id, 'terminal', machine_id, session_id)`. Browser
    ownership is one browser per machine (`kind = 'browser'`).
  - `archiveSession(sessionId, reason)` (manual or expired) detaches main-session
    attaches and closes every owned terminal and browser through `TerminalHub`
    and `BrowserHub`. A terminal close waits for the node's `terminal_closed`
    event; a browser close waits for `browser_closed` with `closed`/`verified`.
    Results are stored as `archive_cleanup`. Resources on offline machines stay
    listed; `cleanupForMachine` retries them when the node reconnects.
  - `sweep()` archives expired sessions and prunes archived session metadata
    and resources older than 90 days. The two clocks are different, not a
    conflict: 14 days is the active session lifetime from spec pilcrow-06;
    90 days is retention of already-archived metadata (spec open question,
    defaulted by brief). API exposes both as `active_ttl_days: 14` and
    `archived_retention_days: 90`.
  - Main-session attach requests: `requestMainAttach`, `approveAttach`,
    `denyAttach`, `detachAttach`, `checkMainAccess`, `mainSessionState`.
    Approval is per attach, only from `pending`, and only by panel API (user
    cookie). There is no standing grant.
  - Bounded audit log (`AUDIT_MAX_ROWS = 5000`) for agent tool calls, attach
    requests, approvals, denials, detaches and denied main-session use.
- `panel/src/mcp.js` — MCP server over HTTP (`POST /mcp`), JSON-RPC 2.0,
  stateless. Bearer agent token auth. Methods: `initialize`, `ping`,
  `tools/list`, `tools/call`, `notifications/*` (202). Batches supported.
  - Tool schema version is `1`: every tool has `_meta.schema_version = "1"`,
    `tools/list` returns `schema_version: "1"`, `initialize.serverInfo` has
    `schema_version` and `tool_schema_version`.
  - Every tool except `create_work_session` requires `session_id`.
  - Errors are distinct tool errors (`isError: true`, `structuredContent.error`):
    `session_id_missing`, `session_id_invalid`, `session_expired`,
    `session_archived`, `machine_offline` (message names machine name + id),
    `machine_not_found`, `terminal_not_in_session`, `browser_not_in_session`,
    `main_attach_denied`, `main_attach_pending`, `confirmation_required`,
    `invalid_key`, `invalid_request`, plus pass-through feature 02/03/05 codes.
  - Main-session targeting uses `target: "main"` plus `main_attach_id` on
    capability tools. Unapproved/pending/detached calls are rejected and logged
    (`main_attach_use_denied`).
  - `terminal_end` and `browser_close` refuse to destroy main-session resources
    (`invalid_request`) even after approval.

Tools (schema version 1):

| Area | Tools |
| --- | --- |
| Session | `create_work_session`, `get_work_session`, `archive_work_session` |
| Machines | `list_machines` |
| Files | `files_list`, `files_stat`, `files_read`, `files_save`, `files_create`, `files_rename`, `files_move`, `files_copy`, `files_delete` |
| Terminals | `terminal_start`, `terminal_list`, `terminal_type`, `terminal_key`, `terminal_read_output`, `terminal_resize`, `terminal_rename`, `terminal_end` |
| Browser | `browser_detect`, `browser_launch`, `browser_status`, `browser_screenshot`, `browser_click`, `browser_type`, `browser_key`, `browser_scroll`, `browser_tabs`, `browser_navigate`, `browser_close` |
| Main attach | `main_session_attach_request`, `main_session_attach_status`, `main_session_detach` |

`TerminalHub` (`panel/src/terminals.js`) gained panel-initiated request/reply
helpers used by MCP: `createTerminal`, `closeTerminal`, `readTerminal`,
`sendInput`, `sendKey`, `resizeTerminal`, `renameTerminal`, plus scrollback and
close waiters. Existing browser-socket relay behaviour is unchanged.

`panel/src/db.js` adds tables: `agent_tokens`, `work_sessions`,
`work_session_machines`, `work_session_resources`, `main_attach_requests`,
`audit_log`.

### Panel HTTP API (cookie auth; UI unbuilt)

- Agent tokens: `POST /api/agent-tokens {agent_name}` → 201 with token once;
  `GET /api/agent-tokens` (no secret); `DELETE /api/agent-tokens/:id` → revokes
  token and detaches its main-session attaches.
- Work sessions: `GET /api/work-sessions?status=all|active|archived` (includes
  `ui_built: false`, `archived_retention_days: 90`);
  `GET /api/work-sessions/:id`; `POST /api/work-sessions/:id/archive` (manual
  archive, returns cleanup results and `cleanup_verified`).
- Main session state for the future indicator: `GET /api/main-session/state` →
  `{ attached_agents, pending_requests, agent_attached, detach_guarantee_seconds: 5, ui_built: false }`.
- Attach requests: `GET /api/main-session/attach-requests?status=...`;
  `POST /api/main-session/attach-requests/:id/approve|deny|detach`.
- Audit: `GET /api/audit?limit=N` → newest entries and `max_rows`.

### Session and scope rules

- Main session means the user's live terminals and browser tabs that are not
  owned by any work session. It has no work-session row, so it never expires
  and is never archived. Panel login-cookie TTL is a separate feature-01
  setting.
- A work-session agent only sees and controls terminals/browsers recorded as
  its resources. `terminal_list` for a session lists only its resources.
- With an approved attach, `target: "main"` lists/uses only terminals and
  browsers not owned by a work session. Work-session resources are not exposed
  and return `terminal_not_in_session` / `browser_not_in_session`.
- Terminal type sends `FRAME_INPUT` binary to the node PTY; special keys use
  the existing `terminal_key` protocol (`ctrl+c` etc.); output is read from the
  node scrollback through `terminal_scrollback`. Input and output use the same
  node terminal, so the user and agent share one live PTY.
- Browser control reuses `BrowserHub.request` (`browser_input`, `browser_tabs`,
  `browser_navigate`, `browser_screenshot`, ...). Screenshot returns an MCP
  image content block (`image/jpeg` base64).

## Tests

Saved full output:

- `docs/feature-06-test-output/rust.txt` — `cargo test --no-fail-fast`:
  **83 passed, 0 failed, 1 ignored** (84 total; same count as feature 05,
  screenshot assertions added to existing browser and protocol tests).
- `docs/feature-06-test-output/panel.txt` — `npm test`:
  **30 passed, 0 failed** (26 existing + 4 new in `panel/test/mcp.test.js`).

New panel tests (`panel/test/mcp.test.js`, fake node WebSocket plus fake CDP
browser replies on the real panel HTTP and `/node/ws` paths):

1. **MCP protocol / session lifecycle / ID errors**: bearer auth (missing/bad =
   401), `initialize` schema version, `tools/list` versioned schemas and
   required `session_id`, 202 notification, `create_work_session` returns ID and
   expiry exactly `created_at + 14 days`; missing / wrong / another agent's ID
   rejected as `session_id_missing` / `session_id_invalid` (distinct); valid at
   expiry − 1 ms, `session_expired` at expiry with clock manipulation (no
   renewal); manual archive gives `session_archived`; panel API lists active
   sessions; 90-day prune via sweep; audit survives prune.
2. **Agent end-to-end in one session**: list machines → folder/file create,
   save, read, stat, list, rename, copy, move, delete (confirm required) →
   terminal start, type `sleep 100`, `ctrl+c` key, read scrollback output
   containing typed text and Ctrl+C byte, invalid key rejected → browser
   detect, launch, MCP image screenshot, CDP click/type/key, navigate, tabs
   open, status → cross-session isolation (agent B denied on A's terminal and
   browser, launch denied) → node offline gives `machine_offline` naming
   "Work Box" and machine id while session stays active → node reconnect keeps
   A's terminal/browser → archive closes both with `cleanup_verified: true`,
   verified against fake node state.
3. **Main-session attach**: denied without approval (logged), pending vs bogus
   attach errors, indicator state (`agent_attached`, pending list), user
   approval via API, shared live terminal (agent list sees user's terminal,
   agent input reaches same PTY session and user's attached terminal socket
   receives the output frame, agent reads output), agent cannot end user's
   terminal, shared browser tab list/click/screenshot, agent cannot close user's
   browser, work-session terminal not visible through main target; user detach
   revokes immediately (measured ≤ 5000 ms; next call `main_attach_denied`),
   user terminal and browser unaffected and still live; second request needs
   fresh approval; deny path; audit entries for tool calls, attach request,
   approval, denial, detach, denied use; token revoke blocks MCP (401) and
   detaches active attaches.
4. **Expiry cleanup offline + retry + audit bound**: node offline at expiry,
   session archived with cleanup recorded `closed: false, error: machine_offline`
   and resources kept; node reconnect triggers `cleanupForMachine` and closes
   terminal + browser; audit log capped at `AUDIT_MAX_ROWS` with newest kept.

## Acceptance checklist

| Spec criterion | State | Evidence |
| --- | --- | --- |
| Create session returns ID + 14-day expiry | Proven (tests) | test 1: `expires_at - created_at == 14 * 24 * 60 * 60 * 1000` |
| No-ID / wrong-ID / expired-ID each rejected distinctly, clock manipulation | Proven (tests) | test 1: `session_id_missing`, `session_id_invalid`, `session_expired` with fake clock; `session_archived` distinct for manual archive |
| Agent e2e: list machines → file CRUD → terminal type + Ctrl+C + read output → browser launch + screenshot + CDP click in one session | Proven against fake node/CDP; real browser not run | test 2; browser screenshot uses fake CDP `Page.captureScreenshot` reply, no browser binary in sandbox |
| Terminals persist across agent disconnect/reconnect | Proven at protocol/state level (tests) | MCP is stateless HTTP; test 2 creates terminal, re-requests after fresh HTTP calls and after node reconnect, terminal still listed/owned |
| Archive (manual + expiry) kills session processes, verified | Proven with fake node replies | test 2 manual archive, test 1/4 expiry; fake node removes terminals and verifies close requests + browser idle; real OS process kill is feature 02/05 behaviour tested in Rust |
| Panel shows active + archived sessions; manual archive | API/state proven; **UI unbuilt** | `GET /api/work-sessions`, `GET /api/work-sessions/:id`, `POST /api/work-sessions/:id/archive`; `ui_built: false` |
| Main attach denied without approval | Proven (tests) | tests 3: `main_attach_denied` / `main_attach_pending`, audit `main_attach_use_denied` |
| Approved attach shares live terminal + tab | Proven with fake node | test 3: same PTY input, user viewer receives output frame, same browser tab controls |
| Indicator visible | State API proven; **UI unbuilt** | `GET /api/main-session/state` with `agent_attached`, `attached_agents`; `ui_built: false` |
| Detach revokes ≤ 5 s | Proven (tests) | test 3 asserts elapsed ≤ 5000 ms and next call denied |
| Main session/terminals unaffected after detach | Proven (tests) | test 3: user terminal and browser still live, output still relays, no close sent |
| Existing suites pass | Proven | panel 30/30, Rust 83 passed + 1 ignored |
| Tool schemas versioned | Proven (tests) | `_meta.schema_version: "1"`, `tools/list.schema_version: "1"`, `serverInfo.schema_version` |
| Auth = per-agent tokens via panel API, hashed, revocable | Proven (tests + code) | `agent_tokens.token_hash`, test 1/3 issue + 401 after revoke |
| Archived metadata retained 90 days then pruned | Proven (tests) | test 1 advance clock 90d+1ms → sweep prunes |
| Audit log of tool calls + attach attempts, bounded | Proven (tests) | test 3 audit entries; test 4 cap at 5000 |
| Must never: unapproved main attach, expired session acting, hidden attached agent, cross-session terminal leakage | Proven (tests) | tests 1–3 cover each |
| Out of scope respected | Yes | no agent-to-agent sharing, no per-path scopes, no stdio transport, no billing, no ACP/agent management, no UI |

## Proven vs unproven

Proven in this sandbox (automated tests):

- MCP JSON-RPC endpoint, bearer token auth, tool schemas and versioning.
- Session create, exact 14-day expiry with fake clock, distinct ID errors,
  manual archive, 90-day prune.
- File CRUD, terminal create/type/key/read/close, browser launch/screenshot/
  click/tabs/navigate/close through the panel MCP layer against a fake node
  that speaks the real node protocol and fake CDP replies for screenshot/input.
- Cross-session isolation and main-attach approval gate, sharing, detach speed
  and main-session survival.
- Archive/expiry cleanup verification against node replies, offline retry on
  reconnect, bounded audit log.

Unproven here (label honestly):

- No real Chromium-family browser or `DISPLAY` exists in the sandbox. The
  screenshot path was tested through the fake CDP server in Rust and fake node
  in panel tests. A real Brave/Chrome/Edge `Page.captureScreenshot` reply was
  not observed.
- No real external MCP client library (Claude/Muse/etc.) was connected. Tests
  send raw JSON-RPC 2.0 requests. Client-specific handshake details such as
  `Accept: text/event-stream` or `MCP-Protocol-Version` headers are not
  negotiated because the endpoint returns plain JSON.
- Windows paths, process trees and locks were not exercised; Linux-only sandbox.
- Real OS process kill verification for work-session archive reuses feature 02
  terminal close and feature 05 browser close, which have Rust tests; the MCP
  tests verify the panel/node protocol handshake and fake node state, not live
  child processes.
- Multi-machine concurrent sessions were not stress-tested; tests use one fake
  node. Concurrency relies on SQLite sync writes and per-hub maps.
- The panel Sessions page and attach indicator UI are not built (held for
  Kabir's layout description). The API/state exists and is labelled
  `ui_built: false`.
- Live agent e2e with Kabir watching the panel is still required by the spec.

## Recheck vs spec (before reporting)

- Spec §1/§3: agents create work sessions; every subsequent tool call carries a
  session ID; create returns ID + 14-day expiry; missing/wrong/expired rejected
  clearly; list/traverse machines; file/folder CRUD; start/manage/end terminal
  and browser; type + special keys incl Ctrl+C; read output; screenshot + CDP
  control; scoped per session; reuses feature 02/03/05 internals — checked in
  `mcp.js`, `work-sessions.js`, `terminals.js`, `server.js`, `browser.rs`.
- Spec §4: expiry exactly 14 days, no silent renewal; no ambient session;
  terminals persistent for session life; main session never expires; per-attach
  explicit approval; visible indicator state via API (UI held); archived =
  read-only metadata; must-never list covered by tests — checked.
- Spec §5: out-of-scope items absent — checked.
- Spec §6: branch, base proof, MCP in panel reusing hubs, versioned tool
  schemas, token auth tied to panel accounts/agent tokens, UI left unbuilt per
  brief — checked.
- Spec §7 acceptance table above — each row has evidence or an honest
  unproven/UI-unbuilt label.
- Defaults from the brief: per-agent tokens issued via panel API, stored
  hashed, revocable (yes); per-attach approval only, detach revokes immediately,
  attach state exposed via API (yes); archived metadata retained 90 days then
  pruned (yes); basic bounded audit log of tool calls + attach attempts (yes).
