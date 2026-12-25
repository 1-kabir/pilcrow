# Assembly readiness — features 1–6 without panel UI

Branch: `feat/assembly-readiness`, stacked on `feat/integration-hardening`.
Base proof: working copy and remote `feat/integration-hardening` at
`32d10773e1b4c2da7fd6e92cb9e80b202ffd2ba4` before any code. `main` and other
feature branches were not touched. No merge, no deploy, no PR into main, no panel UI work.

Checkpoint push: `6bef39af70d4d12d50541be27fb3e4eb05f185ea`.
Final push head is recorded in the batch report and in the Hindsight results doc
(`pilcrow-assembly-readiness-results-buffy-2026-12-25`).

## 1. Prerequisites and install

- Linux (tested in the sandbox; Windows is unproven).
- Node.js >= 22.5 (`node:sqlite`), npm.
- Rust toolchain (`cargo`) or a prebuilt `pilcrow-node` via `PILCROW_NODE_BIN`.
- No browser is needed for the smoke test.

```sh
npm --prefix panel ci
cargo build --manifest-path node/Cargo.toml
```

## 2. Unified configuration surface

Both programs validate their `PILCROW_*` environment variables at startup and
fail fast with a clear `invalid Pilcrow configuration` error before binding a
port or opening the database. No secrets are stored in the repo. `.gitignore`
excludes `panel/data/`, `panel/node_modules/`, `node/target/` and `.pilcrow-dev/`.

Panel (`panel/src/config.js`, `loadConfig()`):

| Variable | Default | Validation / notes |
| --- | --- | --- |
| `PILCROW_HOST` | `127.0.0.1` | Non-empty, no whitespace. Set `0.0.0.0` to expose. |
| `PILCROW_PORT` (fallback `PORT`) | `8787` | Integer 0..65535; 0 = ephemeral. |
| `PILCROW_DATA_DIR` | `panel/data` | Panel data directory. |
| `PILCROW_DB` | `<data_dir>/pilcrow.sqlite` | DB path override. |
| `PILCROW_ADMIN_USER`, `PILCROW_ADMIN_PASSWORD` | unset | Bootstrap the first login only when the DB has no users. Must be set together; password >= 8 chars. Never committed. |
| `PILCROW_LOG_LEVEL` | `info` | `error`, `warn`, `info`, `debug`. Panel operational logs use `panel/src/log.js`. |
| `PILCROW_HEARTBEAT_INTERVAL_MS` | `15000` | Integer 100..600000. |
| `PILCROW_OFFLINE_AFTER_MS` | `45000` | Integer 200..3600000; must be greater than heartbeat. |
| `PILCROW_SWEEP_INTERVAL_MS` | `5000` | Integer 50..600000. |

Node (`PILCROW_STATE_DIR` / `--state-dir`, `PILCROW_LOG_LEVEL`, and enroll
environment defaults):

| Variable / flag | Default | Validation / notes |
| --- | --- | --- |
| `PILCROW_STATE_DIR` / `--state-dir` | `~/.pilcrow` | Must not be empty. Holds `node.json` (0600), `node-health.json`, stray registry. |
| `PILCROW_LOG_LEVEL` | `info` | `error`, `warn`, `info`, `debug`; invalid value exits with a clear message. Node client logs use `logging.rs`. |
| `PILCROW_PANEL_URL` / `--panel` | — | Must start with `http://` or `https://`. |
| `PILCROW_NODE_NAME` / `--name` | — | Must not be empty. |

Auth/token setup: panel login (session cookie, scrypt password hashes);
enrolment tokens are single use, SHA-256 hashed at rest, default TTL 15 min
(`--ttl-hours` / API `ttl_hours` can change it); per-machine keys are revocable;
per-agent MCP tokens are shown once, hashed, revocable via panel API. CLI:
`node panel/src/cli.js add-user|list-users|create-token|list-tokens|list-machines|revoke-machine`.

Default bind host changed from `0.0.0.0` to `127.0.0.1` so local dev is not
exposed by accident; `PILCROW_HOST=0.0.0.0` restores network exposure.

## 3. One-command local run

```sh
./scripts/run-local.sh
```

What it does:

1. Checks Node >= 22.5, panel dependencies and the node binary (builds the debug
   binary with cargo if missing; uses `PILCROW_NODE_BIN` if set).
2. Uses `PILCROW_DEV_DIR` (default `.pilcrow-dev/`) for panel data/DB, node state,
   `panel.log` and `node.log`. Fails clearly if the port is held or the panel
   does not become ready.
3. If the DB has no users, bootstraps login `admin` with `PILCROW_ADMIN_PASSWORD`
   or a random password printed once. Does not touch an existing DB's users.
4. Starts the panel with `setsid` in its own process group, waits for `/healthz`,
   creates a one-time enrolment token with the panel CLI, enrols the node and
   starts `pilcrow-node run`, then waits for `pilcrow-node health` to report ok.
5. Prints the panel URL, health URL, MCP endpoint, node state, login info (empty
   DB only), log paths, and `PILCROW_DEV_READY panel=... node_pid=... panel_pid=...`.
6. On Ctrl-C/SIGTERM it sends SIGTERM to both process groups, escalates to
   SIGKILL after 5 s if needed, waits for both, runs `cleanup-strays`, verifies
   the process groups are gone and re-binds the panel port to prove it is free.
   It exits 0 only when cleanup is verified.

`scripts/run-local.sh` is tested by `panel/test/assembly.test.js` (start,
readiness, `/healthz`, `/readyz` online=1, SIGTERM, exit 0, port free, PIDs gone,
stray registry clean).

## 4. Health and readiness

- Panel `GET /healthz`: `{ok, status, service:'pilcrow-panel', version, protocol_version, supported_protocol_majors, started_at, uptime_ms, features}`. `features` reports `terminal`, `files`, `system`, `browser`, `mcp`, `work_sessions` = true and `ui` = false.
- Panel `GET /readyz`: adds `ready`, `machines.total`, `machines.online`; returns 503 with a clear error if SQLite is unavailable.
- Node `pilcrow-node health [--json]`: reads `node-health.json`, checks pid liveness, reports `version`, `protocol_version`, `uptime_ms`, `connected`, `panel.reachable`, `panel.version`, `panel.protocol_version`, `panel.compatible`, `features` (`terminal`, `files`, `system`, `browser`), and `status` (`ok`, `not_running`, `process_not_alive`, `disconnected`, `panel_unreachable`, `protocol_mismatch`). Exit 0 only when alive, connected, panel reachable and protocol compatible. No health file contains the machine key, and the node opens no inbound port.
- Protocol compatibility (`panel/src/protocol.js`, `node/src/protocol.rs`): protocol `1.0`, major must match. Node sends `x-pilcrow-protocol: 1.0` on the WebSocket upgrade and `protocol_version` in `hello`; panel sends `protocol_version` and `panel_version` in `welcome`.
  - Panel rejects an incompatible upgrade header with HTTP 426 and a `protocol_version_mismatch` body/log line.
  - Panel rejects a missing/incompatible `hello.protocol_version` with an `error` frame (`code: protocol_mismatch`), logs the machine and versions, closes with 4002 and never marks the machine online.
  - Node exits nonzero with `protocol mismatch: ...` on HTTP 426, incompatible/missing welcome version, or close 4002; it does not enter the reconnect loop.
  - `pilcrow-node health` reports `protocol_mismatch` if the panel's `/healthz` version is incompatible.
- Log level: panel routes its operational `console` calls through `panel/src/log.js` (`setLogLevel` from config); node routes client logs through `node/src/logging.rs` (`log_error!/log_warn!/log_info!/log_debug!`). CLI output still prints.

## 5. Smoke test

```sh
node scripts/smoke-test.mjs
```

Automated, self-contained, ephemeral ports (`PILCROW_PORT=0` parsed from the
panel startup line), temp home/data/state/work dirs, no repo writes:

1. Boots real `panel/src/server.js` with isolated `PILCROW_*` env and bootstrap admin.
2. Checks `/healthz` (version `0.1.0`, protocol `1.0`, uptime, feature flags, `ui:false`) and `/readyz` (`ready`, machines 0).
3. Auth: unauthenticated `/api/machines` is 401; login cookie works; creates an enrolment token (checks ~15 min default TTL).
4. Enrols with the real node CLI and starts `pilcrow-node run`; waits for online machine and `pilcrow-node health --json` (`ok`, versions compatible, features).
5. Creates an agent token; MCP `initialize`, `tools/list`, `create_work_session` (14-day TTL) and `get_work_session` (active).
6. Real PTY terminal via MCP: `terminal_start`, `terminal_type`, `terminal_key` enter, polls `terminal_read_output` for `SMOKE_TERMINAL_OK`.
7. Real filesystem via MCP: `files_save`, verifies the file on disk, `files_read`, `files_list`.
8. System info/process list via panel API: subscribe, live metrics, `sleep` process appears in process list, unsubscribe.
9. Browser relay status via `GET /api/browser/status` (`node_online`, not stale, `session` field); no browser is launched.
10. Archives the work session and asserts `cleanup_verified: true` and zero resources.
11. Teardown: SIGTERM to both process groups, waits, escalates if needed, asserts PIDs and process groups are gone, re-binds the panel port, runs `cleanup-strays` and asserts `no stray processes`, then removes the temp dir.

It prints one `PASS ...` line per stage and exits 0 only if all checks and
teardown checks pass.

## 6. Spec reconciliation (Hindsight `pilcrow` bank)

Specs re-read: `pilcrow-master-spec`, `pilcrow-01-agent-core-enrolment`,
`pilcrow-02-terminal`, `pilcrow-03-files`, `pilcrow-04-system-info`,
`pilcrow-05-browser`, `pilcrow-06-mcp-work-sessions`.

### Assembly-level drift fixed

- **Protocol versioned from day one (feature 01 technical notes)** was not on the wire. Added protocol `1.0` header/hello/welcome fields, major compatibility checks, HTTP 426 / close 4002 / node fatal exit, and health fields. Tested for both panel and node.
- **Node health/config/log surface** was missing. Added `pilcrow-node health`, `PILCROW_LOG_LEVEL`, config validation, and node health file.
- **Panel health/readiness** was only `{ok:true}`. Now reports version, protocol, uptime, feature availability, DB readiness and machine counts.
- **Panel config validation** did not exist (bad ports silently became `NaN`, admin vars unchecked). Now validated with clear errors before DB/port use; enrolment-token bootstrap and default TTL align with spec 15 min (already fixed in integration slice).
- **Revoked key/exit and local run hygiene**: node now handles SIGTERM for graceful local shutdown; `run-local.sh` uses process groups, verifies port release and stray cleanup.
- **Browser stale `DevToolsActivePort`** and other cross-feature fixes from the integration slice remain in place; the smoke/session path exercises them indirectly on Linux.

### Drift left, with reasons

- **Panel UI and PWA** (master spec item 5; feature 01 login/machine list; feature 06 Sessions page and "agent attached" indicator): out of scope by this brief, held for Kabir's layout. Backend APIs exist (`/api/work-sessions`, attach requests, etc.), health reports `ui:false`.
- **Auto-start service / installer** (feature 01: systemd unit, Windows service, install command, kill-restart): not built. It needs OS-specific service work and real machines; flagged unproven.
- **Single static binary / idle RAM <30 MB** (feature 01): not built/measured here; release/musl and memory profiling are not part of this slice.
- **Passwords use scrypt, not argon2/bcrypt** (feature 01 stated argon2/bcrypt; scrypt is a memory-hard KDF and no plaintext is stored): accepted and flagged rather than adding a dependency.
- **Real browser, real profile, fps/latency, locked-profile UI labels** (feature 05): unproven; only fake loopback CDP is available in the sandbox.
- **Windows ConPTY, PowerShell/cmd/WSL, Windows paths** (features 02/03/04): unproven; tests ran on Linux as root.
- **Tailscale opportunistic direct path** (master spec): not implemented; all traffic uses the panel relay over plain HTTP/WS locally. Production TLS termination is not set up in this slice.
- **External MCP client / multi-machine concurrency / deployment**: tests use HTTP JSON-RPC to `/mcp` and a single node; live external agent and multi-node load are unproven.
- **Node health pid liveness on non-Unix**: returns false on non-Unix builds; Windows liveness is unproven.
- **Feature 06 archived retention vs 14-day active TTL**: already explained and exposed as `active_ttl_days: 14` / `archived_retention_days: 90` in the integration slice; unchanged.

## 7. Troubleshooting

| Symptom | Cause / action |
| --- | --- |
| `invalid Pilcrow configuration: ...` | A `PILCROW_*` value failed validation; the message names the variable and range. |
| `Pilcrow panel could not listen on host:port: listen EADDRINUSE` | Port in use; change `PILCROW_PORT` or stop the holder. |
| `panel dependencies are missing` | `npm --prefix panel ci`. |
| `Node >= 22.5 is required` | Upgrade Node; `node:sqlite` is required. |
| `protocol mismatch` / `HTTP 426` / close `4002` | Panel/node builds have different protocol majors or the node omits the version. Use matching builds; the node logs the reason and exits 1, the panel logs the rejected connection. |
| Node not online | `pilcrow-node --state-dir <dir> health --json` shows `not_running`, `disconnected`, `panel_unreachable` or `protocol_mismatch`; inspect `.pilcrow-dev/node.log` and `panel.log`. |
| Enrolment fails | Token expired (15 min default) or already used; create a new token. |
| `run-local.sh` reports port still bound / process group alive | It attempted SIGTERM then SIGKILL and printed panel/node log tails; check for an externally started process on that port. |
| Smoke teardown fails | Output lists the leftover pid/group/port; the script's `finally` still stops groups it started. |

## 8. Proven vs unproven matrix

| Area | Status | Evidence / limit |
| --- | --- | --- |
| Unified config validation (panel) | Proven | `panel/test/assembly.test.js` defaults, overrides, bad port/admin/log/offline values; CLI exits nonzero with clear message. |
| Node config/log validation | Proven (startup error path code; tested for 426/protocol) | `logging.rs` validation and `health.rs` roundtrip unit tests. |
| Panel `/healthz` + `/readyz` | Proven | Assembly test and smoke test check version, protocol, uptime, features, ready, machine counts. |
| Node `health --json` | Proven on Linux | Smoke test checks ok, connected, versions compatible, features; health file has no machine key. |
| Protocol compatibility + loud mismatch | Proven (panel 426/4002/log, node 426 exit nonzero) | Assembly test; raw WS mismatch; fake 426 server for node. |
| `run-local.sh` readiness/clean stop | Proven on Linux (script test) | Assembly test: ready line, health, online=1, SIGTERM exit 0, port re-bind, pids gone, stray cleanup. Interactive Ctrl-C not separately scripted (same trap path). |
| Smoke test end-to-end | Proven on Linux | `docs/assembly-test-output/smoke.txt`: auth, MCP/work session, real PTY, files, system/processes, browser relay status, archive cleanup, teardown. |
| Browser relay status | Proven (status only) | Live node `/api/browser/status`; no browser launched. Fake CDP browser paths are covered by the integration harness (`docs/integration-hardening.md`). |
| Real Brave/Chrome/Edge profile, rendering, fps/latency, input fidelity, DISPLAY/GPU | Unproven | No browser/DISPLAY in sandbox; fake CDP only. |
| Windows ConPTY / PowerShell / cmd / WSL / paths | Unproven | Linux-only runs. |
| Panel UI / PWA / Sessions UI / attached indicator | Not built (held) | Brief excludes UI; APIs and `ui:false` only. |
| Auto-start service/installer, kill-restart, static musl binary, idle RAM | Not built / unproven | Flagged; no OS service work in slice. |
| External MCP client, multi-machine concurrency, Tailscale, TLS/deploy | Unproven | HTTP JSON-RPC test client, single node, plain local HTTP/WS. |
| Full suites | Proven | Final outputs in `docs/assembly-test-output/rust.txt` and `panel.txt` (no fail-fast). |

## 9. Saved outputs

- `docs/assembly-test-output/build.txt` — final `cargo build` output.
- `docs/assembly-test-output/rust.txt` — full `cargo test --no-fail-fast` output.
- `docs/assembly-test-output/panel.txt` — full `npm test` output (all panel tests, including integration and assembly).
- `docs/assembly-test-output/smoke.txt` — full `node scripts/smoke-test.mjs` output.
- `docs/assembly-test-output/hygiene.txt` — post-run process/port check.
