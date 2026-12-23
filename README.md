# Pilcrow ¶

One panel for all your machines: files, persistent terminal, your real Chromium profile, and system info — from anywhere. A lightweight Rust agent runs on each machine and dials out to a central panel you host yourself. No inbound ports, no cloud middleman.

GPL-3.0. Early development.

## Layout

- `agent/` — Rust agent, single binary `pilcrow-agent` (dials out to the panel, heartbeats, reconnects with backoff, owns a stray-process registry).
- `panel/` — Node 22 panel (built-in SQLite, own login, machine list, enrolment tokens, agent WebSocket endpoint). One deployable unit.
- `docs/spec.md` — master spec; `docs/feature-01-foundation.md` — this foundation's design.

## Panel quick start

```sh
cd panel
npm install
node src/cli.js add-user admin <password>
npm start                       # http://0.0.0.0:8787 (override with PILCROW_PORT/PILCROW_HOST)
```

Or set `PILCROW_ADMIN_USER` / `PILCROW_ADMIN_PASSWORD` on first start to bootstrap the first login.
Create an enrolment token in the UI (or `node src/cli.js create-token --label laptop --ttl-hours 24`),
then log in to see the machine list.

State lives in `panel/data/pilcrow.sqlite` by default (`PILCROW_DB` overrides).

## Agent quick start

```sh
cd agent
cargo build --release
./target/release/pilcrow-agent enroll --panel http://localhost:8787 --token <pc_enr_...> --name laptop
./target/release/pilcrow-agent run
```

Credentials and the stray-process registry live in `~/.pilcrow` (`--state-dir` / `PILCROW_STATE_DIR` overrides).
`pilcrow-agent status`, `spawn -- <cmd...>` and `cleanup-strays` are also available.

## Tests

```sh
cd panel && npm test
cd agent && cargo test
```
