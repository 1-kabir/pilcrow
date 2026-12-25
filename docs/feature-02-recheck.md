# Feature 2 recheck — Persistent terminal (backend / protocol / tests)

## Recall proof

The real spec was recalled from Hindsight bank `pilcrow`, document
`pilcrow-02-terminal` (tags `source:muse`, `spec`, content hash
`2aa2055004d1bb5c273e438f1bbb9679b81167f15daff98b0d62111f7ddb0f2b`).
The first build used Kabir's inline brief because that bank was not reachable then.

## Base proof

- Base: `feat/files` head `e91921219c2435bd1c1fe9e076c4c43c9bb6e2f5` (verified with
  `git rev-parse HEAD` before branching).
- Branch: `feat/terminal-recheck`, stacked on the base above.
- `main` stays `07ee23b21270a41e48531b6a2f0be5c24bf77ed0`; nothing merged or deployed.

## Gap list (spec vs code)

| # | Spec requirement | State found | Action |
|---|---|---|---|
| 1 | Sessions named/renamable | **Missing**: no rename message or operation | **Fixed**: `terminal_rename` (panel -> node), `terminal_renamed` (node -> panel), node `TerminalManager::rename` (trim, unique per machine, `invalid_name` / `name_taken` / `session_not_found`, persisted to manifest), panel cache update + broadcast, invalid type rejected by panel. Tests: node + panel. |
| 2 | Max concurrent sessions per machine (Kabir default: 32) | **Missing**: no cap | **Fixed**: `MAX_SESSIONS_PER_MACHINE = 32`, create returns `too_many_sessions`, error passes through panel. Tests: node + panel. |
| 3 | Node restart reports owned sessions honestly (survived or lost), never silently vanished | **Missing**: panel `terminal_sync` on reconnect wiped cached rows with no report | **Fixed**: node persists a session manifest at `<state_dir>/terminals.json` (atomic write on create/rename/exit/close); on startup it reads the old manifest, reports every prior session as lost (`reason: node_restart`) through `terminal_lost` after the first sync, and resets the manifest. Panel removes stale rows, cancels pending attaches with `session_lost`, and broadcasts `terminal_lost`. Node startup still kills tracked orphan trees (`cleanup_strays`). Tests: node manifest/lost test + existing orphan cleanup test; panel restart test. |
| 4 | Scrollback bounded node-side | **Partial**: ring capped at 10,000 lines, but an unterminated line (`pending`) could grow without limit | **Fixed**: `MAX_PENDING_BYTES = 1 MiB`; oversized unterminated output is split into bounded lines. Test: node. |
| 5 | Special keys as proper sequences | **Partial**: core keys worked; `page_up`/`page-down`/`pg-up`/`pg-dn`/`arrow-*` aliases missing, `ctrl+l` untested | **Fixed**: aliases added, `ctrl+l` and aliases tested. |
| 6 | Close kills whole process tree, verified; never assume | **Partial**: Unix verified and tested; Windows `close` returned success without verification | **Fixed (honesty)**: Windows `taskkill /T /F` is still issued but close now returns `kill_not_verified` because tree death is not verified there. Windows live proof remains **unproven**. |
| 7 | Never run shell as a different user than node | Rule followed (direct PTY spawn, no su/sudo) but untested | **Fixed (test)**: shell `id -u` compared with node uid. |
| 8 | Flush latency <=16ms, no perceptible batching | Engine already forwards each PTY read immediately; test only checked a constant | **Fixed (test + docs)**: real live-output latency test (chunk received in <=500ms from a PTY write), plus `OUTPUT_FLUSH_INTERVAL_MS == 16` bound test; no timer batching in code. |
| 9 | Panel browses scrollback of an attached session | **Bug**: `terminal_scrollback` frame was routed only to browsers with a pending attach, so an attached browser never got it | **Fixed**: panel routes scrollback binary frames to attached browsers too. Test: panel. |

### Checked against spec and already satisfied (no code change)

- Offline machine: cached sessions stay listed with `reachable: false`; never deleted;
  create/attach/input return `machine_offline`; reconnect syncs and reattaches.
- Shell exit: session marked `exited` with exit code; scrollback stays readable until
  explicit close; leftover background process group is killed.
- Scrollback >= 10,000 lines node-side; retained across panel detach/reattach.
- Panel is a viewer: browser disconnect sends `terminal_detach` at most, never close.
- Close removes the session, kills the whole process tree and verifies it is gone on
  Unix; node startup cleans orphan trees from the registry (PID reuse guarded).
- Resize reaches the PTY (`stty size` test); multiple independent named sessions.
- Core special keys (Ctrl+C/Z/D/L, arrows, Home/End, PgUp/Dn, Tab, Esc, F1-F12) encoded
  as standard terminal sequences.

### Deferred / unproven

- **Session survival across node restart**: not implemented. Per Kabir's default,
  v1 uses honest loss: sessions are reported via `terminal_lost` with reason
  `node_restart`, and orphan processes are killed on startup. Scrollback of lost
  sessions is not recoverable.
- **Windows ConPTY live proof**: PowerShell/cmd/WSL launch, input, resize and
  verified tree kill are not run here. Windows close reports `kill_not_verified`.
- **vim/htop live redraw** not run here; resize signal is proven via `stty size`.
- **5-minute wall-clock survival** not waited out; shorter disconnect/reattach tests
  cover the same mechanism.
- Full node binary to running panel end-to-end over TCP was not run here (node and
  panel protocol paths tested separately, as before).
- Out of scope: panel UI, sharing/recording/SSH, MCP (feature 6).

## Tests (full output in `docs/feature-02-recheck-test-output/`)

- Rust `cargo test --no-fail-fast`: **60 passed, 0 failed** (53 before this recheck,
  including 10 feature-3 file tests; 7 new: key aliases, bounded unterminated
  scrollback, rename + manifest, session cap, restart lost reporting, same-user uid,
  live output latency).
- Panel `npm test`: **21 passed, 0 failed** (19 before; 2 new: rename/scrollback/cap
  error, node restart lost reporting).
- Files: `docs/feature-02-recheck-test-output/rust.txt`,
  `docs/feature-02-recheck-test-output/panel.txt`.
