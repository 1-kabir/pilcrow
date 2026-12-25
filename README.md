# Pilcrow ¶

One panel for all your machines: files, persistent terminal, your real Chromium profile, and system info — from anywhere. A lightweight Rust node runs on each machine and dials out to a central panel you host yourself. No inbound ports, no cloud middleman.

GPL-3.0. Early development. Backend, protocol, tests, scripts and docs only — the panel UI is held for Kabir's layout description.

## Layout

- `node/` — Rust node, single binary `pilcrow-node` (dials out to the panel, heartbeats, reconnects with backoff, owns a stray-process registry, terminal/file/system/browser relay, MCP-driven session support).
- `panel/` — Node 22+ panel (built-in SQLite, own login, machine list, enrolment tokens, relay, MCP server + work sessions).
- `scripts/run-local.sh` — one-command local dev: panel + node together, readiness wait, clean Ctrl-C shutdown.
- `scripts/smoke-test.mjs` — automated end-to-end smoke test on ephemeral ports in a temp data dir.
- `docs/spec.md` — master spec. `docs/feature-01-foundation.md` … `docs/feature-06-mcp-work-sessions.md` — feature records.
- `docs/assembly.md` — full assembly runbook, spec drift reconciliation and proven-vs-unproven matrix.

## Prerequisites

- Linux (tested in a Linux sandbox; Windows paths/ConPTY are unproven).
- Node.js >= 22.5 (panel uses built-in `node:sqlite`).
- `npm` (only for the panel's one dependency, `ws`).
- Rust toolchain with `cargo` to build `pilcrow-node` (or set `PILCROW_NODE_BIN` to a prebuilt binary).
- A Chromium-family browser is **not** needed for the smoke test. Real browser use is unproven; see the matrix below.

## Install

```sh
npm --prefix panel ci
cargo build --manifest-path node/Cargo.toml
```

## One-command local run

```sh
./scripts/run-local.sh
```

The script:

- checks prerequisites and builds `pilcrow-node` if the debug binary is missing;
- uses `.pilcrow-dev/` by default for panel data, SQLite DB, node state and logs (gitignored);
- starts the panel on `http://127.0.0.1:8787` with a fresh one-time token, enrols and starts the node;
- waits for panel and node readiness, then prints the panel URL, health URL, MCP endpoint, node state dir and logs;
- on an empty database, creates login `admin` with a randomly generated password printed once (or uses `PILCROW_ADMIN_USER` / `PILCROW_ADMIN_PASSWORD`);
- on Ctrl-C, tree-kills both process groups, verifies the port is free and runs stray cleanup.

Override with environment variables: `PILCROW_PORT`, `PILCROW_HOST`, `PILCROW_DEV_DIR`, `PILCROW_LOG_LEVEL`, `PILCROW_NODE_NAME`, `PILCROW_NODE_BIN`, `PILCROW_ADMIN_USER`, `PILCROW_ADMIN_PASSWORD`. Do not commit credentials.

## Smoke test

```sh
node scripts/smoke-test.mjs
```

It boots the real panel server and real `pilcrow-node` on ephemeral ports in a temp data dir, checks panel/node health and protocol compatibility, logs in, enrols the node, exercises MCP initialize + work session, a real PTY terminal, files on the real filesystem, system metrics + process list, browser relay status (no browser launch), archives the session with verified cleanup, then tears everything down and asserts ports are free, no process groups remain and the stray registry is clean. It writes no files into the repo.

## Health and readiness

- Panel: `GET /healthz` (liveness + version, protocol version, uptime, feature availability) and `GET /readyz` (DB ready + machine counts).
- Node: `pilcrow-node --state-dir <dir> health --json` (pid liveness, version, protocol version, uptime, connection state, panel `/healthz` version/protocol compatibility, feature availability).
- Protocol compatibility: panel and node speak protocol `1.0` (major must match). The node sends `x-pilcrow-protocol` on upgrade and `protocol_version` in `hello`; the panel sends `protocol_version` in `welcome`. A mismatch is rejected loudly (HTTP 426 or close 4002 + clear log), and the node exits nonzero with a clear "protocol mismatch" message instead of retrying silently.

## Configuration (environment)

Panel (`panel/src/config.js`, validated at startup; invalid values fail fast with a clear error):

| Variable | Default | Meaning |
| --- | --- | --- |
| `PILCROW_HOST` | `127.0.0.1` | Bind host. Set `0.0.0.0` to expose on a network. |
| `PILCROW_PORT` | `8787` (fallback `PORT`) | Bind port. `0` picks an ephemeral port. |
| `PILCROW_DATA_DIR` | `panel/data` | Panel data directory. |
| `PILCROW_DB` | `<data_dir>/pilcrow.sqlite` | SQLite DB path override. |
| `PILCROW_ADMIN_USER` / `PILCROW_ADMIN_PASSWORD` | unset | Bootstrap first login only when the DB has no users. Must be set together; password >= 8 chars. |
| `PILCROW_LOG_LEVEL` | `info` | `error`, `warn`, `info` or `debug`. |
| `PILCROW_HEARTBEAT_INTERVAL_MS` | `15000` | Panel asks node to heartbeat at this interval. |
| `PILCROW_OFFLINE_AFTER_MS` | `45000` | Mark machine offline after this silence; must be greater than heartbeat. |
| `PILCROW_SWEEP_INTERVAL_MS` | `5000` | Presence/work-session sweep period. |

Node:

| Variable / flag | Default | Meaning |
| --- | --- | --- |
| `PILCROW_STATE_DIR` / `--state-dir` | `~/.pilcrow` | Credentials (`node.json`, 0600), health file, stray registry. |
| `PILCROW_LOG_LEVEL` | `info` | `error`, `warn`, `info` or `debug`. |
| `PILCROW_PANEL_URL` / `enroll --panel` | — | Panel base URL (`http://` or `https://`). |
| `PILCROW_NODE_NAME` / `enroll --name` | — | Display name for this machine. |

Enrolment token: single use, default expiry 15 minutes (`create-token --ttl-hours N` or panel API `ttl_hours` to change). Panel login password hashes use scrypt.

## Panel and node CLI

```sh
# Panel CLI (uses the same PILCROW_DB / PILCROW_DATA_DIR config)
node panel/src/cli.js add-user <username> <password>
node panel/src/cli.js list-users
node panel/src/cli.js create-token --label laptop --ttl-hours 0.25
node panel/src/cli.js list-tokens
node panel/src/cli.js list-machines
node panel/src/cli.js revoke-machine <machine-id>

# Node CLI
node/target/debug/pilcrow-node --state-dir ~/.pilcrow enroll --panel http://localhost:8787 --token <pc_enr_...> --name laptop
node/target/debug/pilcrow-node --state-dir ~/.pilcrow run
node/target/debug/pilcrow-node --state-dir ~/.pilcrow health --json
node/target/debug/pilcrow-node --state-dir ~/.pilcrow status
node/target/debug/pilcrow-node --state-dir ~/.pilcrow cleanup-strays
```

## Tests

Run without fail-fast and save full output when you need a record:

```sh
cargo test --manifest-path node/Cargo.toml --no-fail-fast
cd panel && npm test
node scripts/smoke-test.mjs
```

`panel` tests include the in-process feature tests, the real node + panel integration harness (`test/integration.test.js`, fake loopback CDP browser labelled), and assembly readiness tests (`test/assembly.test.js`: config validation, health, protocol mismatch, `run-local.sh` clean shutdown). The smoke test needs the node binary built or a Rust toolchain.

## Troubleshooting

| Symptom | Check / fix |
| --- | --- |
| `invalid Pilcrow configuration: ...` | Fix the named `PILCROW_*` variable; panel and CLI exit before opening the DB or port. |
| `EADDRINUSE` / `could not listen` | Another process holds `PILCROW_PORT`; pick another port or stop it. `run-local.sh` reports if the port is still bound after shutdown. |
| `panel dependencies are missing` | Run `npm --prefix panel ci`. |
| `pilcrow-node binary not found` | Run `cargo build --manifest-path node/Cargo.toml` or set `PILCROW_NODE_BIN`. |
| `protocol mismatch` / HTTP 426 | Panel and node protocol majors differ (or the node is too old to send a version). Deploy matching builds; do not ignore this error. |
| Node does not connect | Run `pilcrow-node --state-dir <dir> health --json`; look at panel/node logs under `.pilcrow-dev/` when using `run-local.sh`. |
| Token error on enrol | Tokens are single use and expire (default 15 min). Create a new one. |
| Smoke test fails | It prints panel and node log tails and verifies teardown; check `PILCROW_NODE_BIN` and free temp space. |

## Proven vs unproven

Proven on Linux (real panel HTTP/WS + real compiled node; browser-only paths use a clearly labelled fake loopback CDP fixture):

- Unified config validation and fail-fast errors; panel `/healthz` + `/readyz`; node `health --json`; protocol `1.0` compatibility with loud mismatch failures.
- `scripts/run-local.sh` starts panel + node, waits for readiness, prints URLs, stops cleanly on signal, frees the port and leaves no stray churn.
- `scripts/smoke-test.mjs` passes end-to-end: auth, enrolment, MCP + 14-day work session, real PTY terminal, files, system metrics/process list, browser relay status, archive cleanup, teardown.
- Full Rust and panel suites pass without fail-fast.

Unproven / not built (do not claim):

- Real Brave/Chrome/Edge, real user profile, canvas rendering, screencast fps/latency, input fidelity and `DISPLAY`/GPU behaviour — only fake loopback CDP is tested.
- Windows ConPTY, PowerShell/cmd/WSL shells, Windows paths and Windows installer/service.
- Panel UI for any feature (held for Kabir's layout), including the Sessions page and agent-attached indicator; only backend APIs exist.
- External MCP client over the network (tests use HTTP JSON-RPC to `/mcp`); multi-machine concurrency; real network/Tailscale direct path; HTTPS/TLS termination; deploy.
- OS auto-start service/installer, kill-restart recovery, single static musl binary and idle RAM <30 MB.
- Tests ran as root in a Linux sandbox.

See [docs/assembly.md](docs/assembly.md) for the full runbook, spec drift reconciliation and saved test outputs.
