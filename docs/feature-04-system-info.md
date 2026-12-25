# Feature 4 — System info + processes (backend / protocol / tests)

Scope: node sampler, process list and kill engine, panel relay + HTTP API, and
tests. No panel System/process UI (layout is held for Kabir's UI session).
No merge, nothing to `main`, nothing public.

## Spec recall proof

Recalled from Hindsight bank `pilcrow`, document `pilcrow-04-system-info`:

- content_hash: `9cb84e6d2d798c9163cd46ace19808f0450c49da766360d104745960f6b9b17c`
- tags: `source:muse`, `spec`
- created 2026-12-23T18:00:31Z, updated 2026-12-25T04:26:39Z
- acceptance criteria (§7):
  1. Linux + Windows: CPU/RAM/disk/network values match OS tools within ±5% at
     sample time.
  2. Process list sortable by CPU/RAM; kill a test process gracefully,
     force-kill a stubborn one; agent self-kill blocked.
  3. Offline machine shows greyed last-known + last-seen, updates within 5s of
     reconnect.
  4. Monitoring overhead <1% CPU on idle VPS measured over 5 min.
  5. Tests: metric parsing, kill permission errors, stale-state rendering;
     existing suites pass.

## Base and branch proof

- Base: `feat/terminal-recheck` at
  `c7bfe81b4adaabdc44e380ff261b6eac154e8806` (verified `git rev-parse HEAD`
  before code was written).
- Branch: `feat/system-info`, stacked on that base.

## Node side (`node/src/system.rs`, protocol in `node/src/protocol.rs`)

Uses the `sysinfo` crate (0.40) for portable CPU/RAM/disk/network/process data,
with explicit platform signal handling for kill (`libc::kill` on Unix,
`taskkill` on Windows) so permission and already-exited errors are honest.

- **Metrics sample (`system_metrics` push)**: `ts_ms`, CPU aggregate + per-core
  percentages + core count, RAM total/used/available/percent, swap
  total/used/percent, disks per mount (mount, device name, total/used/available/
  percent, removable), network rx/tx bytes/sec plus lifetime received/transmitted
  totals and sample wall time, uptime seconds, OS name/version, kernel version,
  hostname, node version. CPU% and network rates are deltas between refreshes;
  the sampler warms up for `MINIMUM_CPU_UPDATE_INTERVAL` (200ms) before the
  first sample. All percentages name their denominator via total fields.
- **Sampling gating (`SystemSession`)**: only a `system_subscribe` starts a
  sampler task. Default interval 2000ms, clamped to 250..60000ms; the ack
  (`system_subscribed`) returns the effective interval. `system_unsubscribe`
  aborts the task and acks (`system_unsubscribed`). Dropping the connection
  aborts the task. An idle node runs only heartbeats; `SystemService` creates
  its process sampler lazily on the first process list or kill.
- **Process list (`process_list` -> `process_list_result`)**: PID, name, user,
  CPU%, RAM bytes, parent PID, plus `total` (matched count before the cap),
  `returned`, sample time, normalised `sort`/`order`/`search`. Sort keys:
  `cpu` (default, desc), `memory`/`ram`/`mem` (desc), `pid`, `name`, `user`;
  order `asc`/`desc`. Search is a case-insensitive substring on name/user and
  exact PID match. Result is capped at top **200** (`MAX_PROCESSES`) after
  sorting; `limit` is clamped to 1..200. Process listing requires an active
  subscription (`not_subscribed` error otherwise).
- **Kill (`process_kill` -> `process_kill_result` / `system_error`)**:
  - `confirm` must be `true`; without it the node returns `confirmation_required`
    and sends no signal. The panel API enforces the same before relaying.
  - `force: false` (default) sends `SIGTERM` and waits up to 500ms; if the
    process exits, result is `mode: "graceful", exited: true, verified: true`;
    if it is still running, result is `exited: false, verified: true` with a
    message telling the caller force kill is required (explicit second action).
  - `force: true` sends `SIGKILL` and waits up to 1500ms; verified exit is
    `mode: "force", exited: true, verified: true`; still alive is the honest
    error `kill_not_verified`.
  - **Self-tree block**: the node's own pid, any ancestor of the node, and any
    descendant of the node (including terminal shells) return
    `self_tree_blocked` with an explanation and are never signalled.
  - **Honest errors**: `permission_denied` (EPERM / access denied),
    `process_exited` (ESRCH / already gone before or at signal time),
    `invalid_request` (pid 0), `kill_failed`/`kill_not_verified`.
- **Overhead**: sampling refreshes CPU, memory, disks and networks only; no
  process scan happens for metrics. Bounded memory: fixed-size metrics frame,
  200-row process cap, bounded per-connection WebSocket queue (1024) with
  backpressure.

### Protocol messages

Panel -> node: `system_subscribe { request_id?, interval_ms? }`,
`system_unsubscribe { request_id? }`,
`process_list { request_id?, sort?, order?, search?, limit? }`,
`process_kill { request_id?, pid, force, confirm }`.

Node -> panel: `system_subscribed { request_id?, interval_ms }`,
`system_unsubscribed { request_id? }`, `system_metrics { metrics }`,
`process_list_result { request_id?, processes, total, returned, sampled_at_ms,
sort, order, search? }`,
`process_kill_result { request_id?, pid, mode, exited, verified, message? }`,
`system_error { request_id?, pid?, code, message }`.

## Panel side (`panel/src/system.js`, routes in `panel/src/server.js`)

- **`SystemHub`** relays system messages on `/node/ws` per machine.
  Subscriptions are refcounted per machine: the first `POST
  /api/system/subscribe` sends `system_subscribe`; extra subscribers reuse the
  same sampler; the last unsubscribe sends `system_unsubscribe`. On node
  reconnect with active subscribers the panel automatically sends
  `system_subscribe` again, so metrics go live quickly. Pending requests are
  rejected with `machine_offline` on disconnect; revoked machines clear cache
  and subscriptions.
- **Stale semantics**: latest sample is cached per machine with panel receive
  time. `GET /api/system/metrics` always returns `online`, `live`, `stale`,
  `stale_reason`, `last_seen_ms`, `connection { type: "relay", online,
  last_seen_ms }` and `metrics` (last known, or `null`). `stale` is `true` and
  `live` is `false` whenever the node is offline (`machine_offline`), data is
  older than `systemStaleAfterMs` (default 10s; `data_old`), or nothing has been
  sampled yet (`no_sample_yet`). Stale last-known values are always returned
  with the stale label and last-seen time, never as live. (Greying them out is
  UI scope and is not built.)
- **History**: compact samples (cpu aggregate/per-core, memory/swap percent,
  rx/tx rate, timestamps) are kept in memory per machine for at least 5 minutes
  (`SYSTEM_HISTORY_MS = 300000`, bounded at 600 samples) and served by
  `GET /api/system/history`.
- **API routes** (panel session cookie required; known machine id required;
  offline -> 503 `machine_offline`):
  - `POST /api/system/subscribe` `{ machine_id, interval_ms? }` -> `{
    subscription_id, machine_id, interval_ms, active_subscriptions }`
  - `DELETE /api/system/subscribe?subscription_id=` or `POST
    /api/system/unsubscribe` `{ subscription_id }`
  - `GET /api/system/metrics?machine_id=` -> snapshot with stale/live/
    last_seen/connection labels and last-known metrics
  - `GET /api/system/history?machine_id=&since_ms=`
  - `GET /api/system/processes?machine_id=&sort=&order=&search=&limit=` ->
    relayed process list; panel caps rows at 200 and reports `total`/`returned`
  - `POST /api/system/kill` `{ machine_id, pid, force?, confirm }` -> requires
    `confirm: true`; returns `process_kill_result` (`mode`, `exited`,
    `verified`, `message?`)
- **Error status mapping**: `machine_not_found`/`subscription_not_found` 404,
  `invalid_request`/`confirmation_required` 400, `self_tree_blocked`/
  `permission_denied` 403, `not_subscribed`/`process_exited` 409,
  `machine_offline` 503, `timeout` 504, `kill_not_verified`/`kill_failed` 500,
  `kill_not_supported` 501.

## Tests

- `node` (`cargo test --no-fail-fast`): **71 passed, 0 failed, 1 ignored**
  (60 previous + 11 new passed; the ignored test is the 5-minute overhead
  measurement). New tests:
  - `protocol::tests::system_and_process_messages_roundtrip` — wire format and
    defaults (confirm defaults false).
  - `system::tests::interval_is_clamped_around_the_default`
  - `system::tests::kill_rules_require_confirm_block_self_tree_and_report_errors`
    — confirmation required, self-tree block sends no signal, exited,
    permission-denied propagation, graceful still-running, force
    `kill_not_verified`, verified graceful exit.
  - `system::tests::self_tree_detection_covers_self_ancestors_and_descendants`
  - `system::tests::linux_metrics_match_os_tools_within_5_percent` — compares
    CPU vs `/proc/stat`, RAM total/used vs `/proc/meminfo`, uptime vs
    `/proc/uptime`, network lifetime bytes vs `/proc/net/dev`, each disk mount
    vs `statvfs`, kernel vs `/proc/sys/kernel/osrelease`, hostname, node version.
  - `system::tests::cpu_usage_rises_with_load`
  - `system::tests::process_list_sorts_searches_and_caps_results` — sorts by
    pid/cpu/memory/name/user, search by name and PID, missing search, limit and
    top-200 cap, total count reporting.
  - `system::tests::kill_graceful_force_and_self_tree_blocked_with_real_processes`
    — real external process gracefully killed and verified gone; stubborn
    `SIGTERM`-ignoring process reported still running on graceful then force
    killed and verified; node pid and a child blocked; dead pid `process_exited`;
    live EPERM check against a root-owned pid when the test user is non-root.
  - `system::tests::kill_errno_mapping_is_honest`
  - `system::tests::subscription_samples_only_while_active` — ack, metrics,
    repeated samples at the configured interval, unsubscribe ack, no samples
    after unsubscribe.
  - `system::tests::subscription_interval_is_clamped_and_restart_replaces_old_task`
  - `system::tests::overhead_idle_5min` (ignored by default) — 5-minute idle
    sampler loop including JSON encoding.
- `panel` (`npm test`): **23 passed, 0 failed** (21 previous + 2 new
  `panel/test/system.test.js`):
  - system metrics/process/kill relay, API auth/machine checks, interval
    clamp/subscribe, history sample, process sort/search/limit relay and
    `not_subscribed` error, kill confirm gate, graceful/force results,
    self-tree/permission/exited error mapping, data-old stale labelling,
    offline cached data labelled stale with last-seen, offline process/kill
    503, reconnect auto-resubscribe and live update <5s, last-unsubscribe stops
    sampling and idle reconnect does not subscribe.
  - 5-minute bounded history pruning and `since_ms` filter, burst cap, refcounted
    duplicate subscriptions, stale after last unsubscribe.
- Full saved output: `docs/feature-04-test-output/rust.txt` and `panel.txt`.
  Linux OS-tool comparison output: `docs/feature-04-test-output/os-compare.txt`.
  Overhead measurement: `docs/feature-04-test-output/overhead-5min.txt`.

## Acceptance evidence

| Criterion | Status | Evidence |
| --- | --- | --- |
| Linux CPU/RAM/disk/network sane vs OS tools ±5% | Proven | `linux_metrics_match_os_tools_within_5_percent` + `os-compare.txt`: RAM total exact / used diff 0.1MB, uptime exact, network lifetime rx/tx exact, all 3 disks exact vs `statvfs`, CPU sampler 0.71% vs `/proc/stat` 0.00–0.99% across runs (<=1 percentage point, within ±5) |
| Windows values match OS tools | **Unproven** | No Windows machine/run here; Windows code paths are best-effort only |
| Process list sortable CPU/RAM, searchable, cap 200 + total | Proven | Rust process test + panel relay test |
| Graceful kill real test process | Proven | Rust real-process test (SIGTERM, verified gone) |
| Force-kill stubborn process, explicit second action | Proven | Rust real process ignoring SIGTERM: graceful `exited:false`, force `exited:true` verified |
| Self-kill blocked with explanation | Proven | Rust self + descendant blocked, no signal sent; panel 403 mapping |
| Kill permission/exited errors honest | Proven | errno unit test, injected EPERM test, live EPERM against root pid (non-root test user), `process_exited` tests |
| Offline stale + last-seen, never live; reconnect <5s | Proven (backend) | Panel tests: offline snapshot stale/live false with cached metrics + last_seen; reconnect auto-resubscribe and live within 5s; `data_old` stale test. Greyed rendering is UI, not built |
| Sampling only while subscribed, default 2s, configurable | Proven | Rust `SystemSession` tests + panel subscribe/unsubscribe/idle-reconnect tests |
| Idle monitoring overhead <1% CPU over 5 min | Proven | `overhead-5min.txt`: 150 samples over 300.1s, process CPU 0.0785s, **0.0262%** overhead (release build, includes JSON encoding) |
| Windows live behaviour/kill/process list | **Unproven** | Never run on Windows here; docs label it unproven |
| Real node binary to panel TCP end-to-end | **Unproven** | Node and panel protocol logic tested separately with a scripted node socket (same approach as features 2/3) |
| UI rendering (gauges, graphs, greyed stale rows, confirm dialog) | Not built (scope) | UI held for Kabir's layout session |

## Recheck vs spec and open gaps

- Spec open questions: per-core CPU graph is exposed in protocol (per-core array)
  so per-core display is possible; disk/network are totals only (no per-interface
  breakdown); no temperature/sensor data (post-v1).
- Graceful kill on Windows: `taskkill /PID <pid>` without `/F` (asks GUI windows
  to close) is issued, force uses `/F`; never run on Windows here -> unproven.
- "WM_CLOSE equivalent" for console processes does not exist in Windows; any
  process that refuses graceful close is reported `exited:false` so the caller
  can use explicit force kill (same as Unix stubborn processes).
- No historical storage/alerts/service management/log viewer (out of scope).
- Node sends metrics over the existing WebSocket as JSON text; downsampling is
  simply the subscription interval (default 2s), and no samples are produced
  when nobody is subscribed.
