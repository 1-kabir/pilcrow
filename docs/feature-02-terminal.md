# Feature 2 — Persistent terminal (backend / protocol / tests)

Scope: node-side PTY engine, panel relay/protocol and tests. Panel terminal UI is not
included (Kabir gives UI layout separately).

Note: Hindsight `kabir-build` holds `pilcrow-master-spec` but no `pilcrow-02-terminal`
document. This build follows the feature brief supplied directly by Kabir.

## Node engine (`node/`)

- **PTY sessions** via `portable-pty` (Unix PTY, Windows ConPTY). Each session has a
  unique numeric `session_id`, a `name`, shell kind, cols/rows, state (`running` /
  `exited`) and `exit_code`.
- **Shells** (`src/shell.rs`): Linux/macOS uses the login shell (`$SHELL`, fallback
  `bash`, `zsh`, `sh`) with `-l`. Windows defaults to PowerShell (`powershell.exe`,
  fallback `pwsh.exe`), and also supports `cmd` (`cmd.exe`) and `wsl` (`wsl.exe`).
  Shell selection is tested as pure logic; live Windows shells are not yet tested.
- **Multiple named sessions** per machine; duplicate names are rejected with `name_taken`.
- **Scrollback** (`src/scrollback.rs`): node-side ring buffer, default and minimum
  10,000 lines. Retained after shell exit and after panel disconnects.
- **Resize** propagates to the PTY (`MasterPty::resize`) and updates session metadata.
- **Special keys** (`src/keys.rs`): named keys encode to standard terminal sequences
  (arrows, Home/End, PageUp/Down, Insert/Delete, F1–F12, Tab/Backtab, Enter, Escape,
  Backspace, Ctrl+letter, Alt+char). `terminal_key` writes those bytes to the PTY.
- **Transport**: existing `/node/ws` WebSocket. Control messages are JSON text frames
  (`terminal_*`). Data frames are binary: 5-byte header `[kind u8][session_id u32 BE]`
  plus payload, kinds `0x01` output, `0x02` input, `0x03` scrollback.
- **Flush**: node output is sent immediately from the forwarder; `OUTPUT_FLUSH_INTERVAL_MS`
  constant is 16 ms (max wait bound). Test asserts the constant is <= 16.
- **Panel disconnect**: sessions live in `TerminalManager` outside the connection loop.
  Dropping a connection detaches output only; sessions keep running and keep scrollback.

### Process hygiene

- Every spawned terminal process is registered in `~/.pilcrow/stray-processes.json`
  with owner `terminal:<session_id>:<name>`, PID, start time and process group.
- Explicit close removes the session, kills the whole tree (process group, session and
  all descendants discovered via `/proc`) and **verifies** it is gone before returning
  `ok`. If verification fails, close returns `kill_not_verified`.
- Shell exit kills any remaining background process group before reporting
  `exited` + exit code.
- Node start runs orphan cleanup from the registry (`cleanup_strays`); recycled PIDs
  are skipped using the recorded start time. Only verified kills are reported.
- Buffers are bounded: scrollback 10,000 lines; node output broadcast 1024 chunks;
  node-to-panel WebSocket queue 1024 messages (output uses backpressure); panel drops
  live binary output for a browser whose buffered amount exceeds 4 MiB.
- Tests verify a real background child PID is dead after close, after shell exit and
  after simulated restart orphan cleanup.

## Panel relay (`panel/`)

- `TerminalHub` (`src/terminals.js`) relays protocol messages between node sockets and
  browser terminal sockets on `/terminal/ws?machine_id=<id>` (panel session cookie auth).
- Session metadata is cached in SQLite table `terminals`. Node `terminal_sync` on
  connect/reconnect refreshes the cache (node is authoritative while online).
- **Offline machine**: cached sessions stay listed with `reachable: false`; they are
  not deleted. Create/attach/input return `machine_offline`. On reconnect, sessions
  sync again and can be attached.
- **Explicit close** (`terminal_close` -> node `terminal_closed`) deletes the cached row.
- Browser `terminal_list` is answered locally from the cache with `reachable`.
- Attach flow: panel assigns `attach_id`; node sends scrollback binary frame then
  `terminal_attached`; output binary frames route to browsers attached to that session.

## Tests

- `node` (`cargo test`): 42 tests — PTY lifecycle (spawn/input/output/exit/exit code),
  multiple named sessions, resize via `stty size`, scrollback cap (unit + live PTY),
  special-key encoding, panel-disconnect reattach, close kills real process tree,
  shell-exit cleanup, orphan cleanup on restart, PID-reuse safety, protocol frames,
  shell selection.
- `panel` (`npm test`): 15 tests — 11 existing baseline tests plus terminal relay
  create/attach/scrollback/output/input/resize/key/exit/close, browser-disconnect +
  offline persistence/reconnect, binary frame validation, auth/unknown-machine rejection.

## Unproven / gaps

- Windows ConPTY live behaviour (PowerShell/cmd/WSL spawn, resize, taskkill `/T` tree
  kill verification) is **unproven** until Kabir tests on Windows. Registry termination
  on Windows returns false (not assumed killed).
- Full node binary to running panel end-to-end over a real TCP process was not run here;
  node and panel protocol logic are unit/integration tested separately.
- Panel terminal UI is intentionally not built.
