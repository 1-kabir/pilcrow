# Feature 1 — Node core + enrolment foundation

Minimal but real foundation for the Pilcrow master spec (`docs/spec.md`).

## Node (`node/`, Rust single binary `pilcrow-node`)

- **Enrolment exchange**: `pilcrow-node enroll --panel <url> --token <one-time-token> --name <name>`
  POSTs `{token, name, hostname, os, node_version}` to `POST /api/enrol`, receives
  `{machine_id, machine_key, ws_url}`, and saves credentials to `~/.pilcrow/node.json` (0600 on Unix).
- **Dial-out WebSocket client**: connects to `ws_url` with `x-pilcrow-machine-id` and
  `Authorization: Bearer <machine_key>` headers. Sends `hello`, then `heartbeat` every interval
  (default 15s, honouring `heartbeat_interval_ms` from the panel's `welcome`). If no panel message
  arrives for 3× the heartbeat interval, the connection is treated as dead.
- **Reconnect backoff**: exponential 1s×2^attempt capped at 60s, jittered in `[cap/2, cap]`,
  reset after a successful connection. A revoked/rejected machine key (panel close 4001 or HTTP 401)
  stops the reconnect loop, logs the reason, runs local cleanup and exits 0. Shutdown on Ctrl-C.
- **Stray-process registry**: `~/.pilcrow/stray-processes.json` stores `{pid, start_time, command,
  registered_at_ms}`. On start and shutdown the node kills still-live tracked processes that match
  the recorded start time (Linux `/proc/<pid>/stat` field 22) so recycled PIDs are never killed.
  `pilcrow-node spawn -- <cmd...>` exercises it; `cleanup-strays` runs it manually.

## Panel (`panel/`, Node 22 + built-in SQLite + `ws`)

One deployable unit: `npm start` serves the login page, the machine list, the JSON API and the
node WebSocket endpoint on a single port. SQLite schema (`panel/data/pilcrow.sqlite`):

- `users` — scrypt password hashes; `sessions` — hashed session tokens with expiry.
- `enrol_tokens` — only SHA-256 hashes stored; one-time use, expiry enforced (default TTL 15 min
  per spec pilcrow-01; `ttl_hours` may request longer).
- `machines` — machine id, name, SHA-256 key hash, node info, `last_seen_at`, `online`.

Endpoints:

| Route | Auth | Purpose |
| --- | --- | --- |
| `GET /login`, `POST /login`, `POST /logout` | — / session | Own panel login (cookie session) |
| `GET /machines`, `GET /api/machines` | session | Machine list, online/offline + last seen |
| `POST /tokens`, `POST /api/enrolment-tokens` | session | Create one-time enrolment token (plaintext returned once) |
| `POST /api/enrol` | enrolment token | Exchange token → machine id + revocable key |
| `DELETE /api/machines/:id` | session | Revoke machine key, disconnect socket |
| `GET /node/ws` (upgrade) | machine key headers | Node relay; heartbeat, presence |

Presence logic: connect/heartbeat marks online and updates `last_seen_at`; disconnect marks offline
immediately; a periodic sweep marks machines offline if no heartbeat arrived within
`PILCROW_OFFLINE_AFTER_MS` (default 45s; heartbeat interval default 15s) and closes their sockets. Offline machines keep last-known
state and last-seen timestamp.

## Tests

- `panel/test/tokens.test.js` — one-time token lifecycle: create/hash, exchange, reuse rejected,
  expiry, invalid, key validation, revocation.
- `panel/test/presence.test.js` — heartbeat keeps online, staleness sweep marks offline, disconnect,
  threshold boundary, revocation closes sockets.
- `panel/test/auth.test.js` — password hashing, login, session expiry/logout.
- `panel/test/server.test.js` — end-to-end HTTP + WebSocket: login, token exchange, bad key
  rejection, welcome/heartbeat/ack, hello metadata, offline after missed heartbeats, revoke, logout.
- `node/src/backoff.rs` — exponential cap, jitter bounds, reset.
- `node/src/protocol.rs` — message wire format.
- `node/src/registry.rs` — registry persistence, PID-reuse safety, killing a real tracked child.
- `node/src/credentials.rs`, `node/src/enrol.rs` — credential storage/permissions and ws URL
  derivation.

## Deferred (later feature specs)

Terminal, files, system info, browser; Windows service installers; multi-user panel UI; Tailscale
opportunistic direct path; queued actions expiry. Node currently targets Unix for stray-process
verification (Windows support is a later feature per spec).
