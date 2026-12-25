import test from 'node:test';
import assert from 'node:assert/strict';
import { WebSocket } from 'ws';
import { openDb } from '../src/db.js';
import { createUser } from '../src/auth.js';
import { createPanel } from '../src/server.js';
import { createEnrolmentToken, exchangeEnrolmentToken } from '../src/tokens.js';
import { SYSTEM_HISTORY_MAX_SAMPLES } from '../src/system.js';

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function login(base) {
  const res = await fetch(`${base}/login`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ username: 'kabir', password: 'hunter2' }),
  });
  assert.equal(res.status, 200);
  return res.headers.get('set-cookie').split(';')[0];
}

function openWs(url, headers) {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(url, { headers });
    ws.once('open', () => resolve(ws));
    ws.once('error', reject);
    ws.once('unexpected-response', (_req, res) =>
      reject(new Error(`upgrade failed: ${res.statusCode}`))
    );
  });
}

function sampleMetrics(overrides = {}) {
  return {
    ts_ms: 1_700_000_000_000,
    cpu: { aggregate_pct: 12.5, per_core_pct: [10, 15], cores: 2 },
    memory: {
      total_bytes: 8_000_000_000,
      used_bytes: 3_000_000_000,
      available_bytes: 5_000_000_000,
      used_pct: 37.5,
      swap_total_bytes: 1_000_000_000,
      swap_used_bytes: 0,
      swap_used_pct: 0,
    },
    disks: [
      {
        mount: '/',
        name: '/dev/sda1',
        total_bytes: 100_000_000_000,
        used_bytes: 40_000_000_000,
        available_bytes: 60_000_000_000,
        used_pct: 40,
        removable: false,
      },
    ],
    network: {
      rx_bytes_per_sec: 1000,
      tx_bytes_per_sec: 500,
      total_received_bytes: 1_000_000,
      total_transmitted_bytes: 500_000,
      sampled_secs: 2,
    },
    uptime_secs: 12345,
    os: {
      name: 'Linux',
      os_version: '6.1',
      kernel_version: '6.1.0',
      hostname: 'box',
    },
    node_version: '0.1.0',
    ...overrides,
  };
}

function attachFakeNode(ws, state) {
  state.node = ws;
  ws.on('message', (data, isBinary) => {
    if (isBinary) return;
    const msg = JSON.parse(data.toString('utf8'));
    state.messages.push(msg);
    const reply = (obj) => ws.send(JSON.stringify(obj));
    switch (msg.type) {
      case 'system_subscribe':
        state.subscribes.push(msg);
        reply({
          type: 'system_subscribed',
          request_id: msg.request_id,
          interval_ms: Math.min(60_000, Math.max(250, msg.interval_ms ?? 2000)),
        });
        break;
      case 'system_unsubscribe':
        state.unsubscribes.push(msg);
        reply({ type: 'system_unsubscribed', request_id: msg.request_id });
        break;
      case 'process_list':
        state.processListRequests.push(msg);
        if (msg.search === 'forbidden') {
          reply({
            type: 'system_error',
            request_id: msg.request_id,
            code: 'not_subscribed',
            message: 'process list requires an active system subscription',
          });
          break;
        }
        reply({
          type: 'process_list_result',
          request_id: msg.request_id,
          processes: [
            {
              pid: 42,
              name: 'sshd',
              user: 'root',
              cpu_pct: 1.5,
              memory_bytes: 2048,
              parent_pid: 1,
            },
          ],
          total: 350,
          returned: 1,
          sampled_at_ms: 1_700_000_000_123,
          sort: msg.sort || 'cpu',
          order: msg.order || 'desc',
          search: msg.search ?? null,
        });
        break;
      case 'process_kill':
        state.killRequests.push(msg);
        if (msg.pid === 1) {
          reply({
            type: 'system_error',
            request_id: msg.request_id,
            pid: 1,
            code: 'self_tree_blocked',
            message: 'process 1 is the Pilcrow node or part of its own process tree',
          });
        } else if (msg.pid === 2) {
          reply({
            type: 'system_error',
            request_id: msg.request_id,
            pid: 2,
            code: 'permission_denied',
            message: 'permission denied: cannot signal process 2',
          });
        } else if (msg.pid === 3) {
          reply({
            type: 'system_error',
            request_id: msg.request_id,
            pid: 3,
            code: 'process_exited',
            message: 'process 3 is no longer running',
          });
        } else if (msg.pid === 4 && !msg.force) {
          reply({
            type: 'process_kill_result',
            request_id: msg.request_id,
            pid: 4,
            mode: 'graceful',
            exited: false,
            verified: true,
            message: 'process 4 did not exit after a graceful signal; use force kill',
          });
        } else {
          reply({
            type: 'process_kill_result',
            request_id: msg.request_id,
            pid: msg.pid,
            mode: msg.force ? 'force' : 'graceful',
            exited: true,
            verified: true,
          });
        }
        break;
      default:
        break;
    }
  });
}

async function setup() {
  const db = openDb(':memory:');
  createUser(db, 'kabir', 'hunter2');
  let clock = 1_700_000_000_000;
  const panel = createPanel({
    db,
    heartbeatIntervalMs: 5000,
    offlineAfterMs: 30_000,
    systemStaleAfterMs: 5000,
    now: () => clock,
  });
  const { port } = await panel.listen(0, '127.0.0.1');
  const base = `http://127.0.0.1:${port}`;
  const cookie = await login(base);
  const tok = createEnrolmentToken(db, { label: 'system-test' });
  const enrolled = exchangeEnrolmentToken(
    db,
    tok.token,
    { name: 'System Box', hostname: 'box', os: 'linux', nodeVersion: '0.1.0' },
    { wsUrl: `ws://127.0.0.1:${port}/node/ws` }
  );
  assert.equal(enrolled.ok, true);
  const machineId = enrolled.machine.machine_id ?? enrolled.machine.id;
  const state = {
    node: null,
    messages: [],
    subscribes: [],
    unsubscribes: [],
    processListRequests: [],
    killRequests: [],
  };
  const connectNode = async () => {
    // Attach listeners before open so an immediate reconnect resubscribe is not missed.
    const ws = new WebSocket(enrolled.wsUrl, {
      headers: {
        'x-pilcrow-machine-id': machineId,
        authorization: `Bearer ${enrolled.machine.key}`,
      },
    });
    attachFakeNode(ws, state);
    await new Promise((resolve, reject) => {
      ws.once('open', resolve);
      ws.once('error', reject);
      ws.once('unexpected-response', (_req, res) =>
        reject(new Error(`upgrade failed: ${res.statusCode}`))
      );
    });
    return ws;
  };
  const pushMetrics = (overrides = {}) => {
    state.node.send(
      JSON.stringify({ type: 'system_metrics', metrics: sampleMetrics(overrides) })
    );
  };
  const request = async (method, pathname, body) => {
    const headers = { cookie };
    let payload;
    if (body !== undefined) {
      headers['content-type'] = 'application/json';
      payload = JSON.stringify(body);
    }
    return fetch(`${base}${pathname}`, { method, headers, body: payload });
  };
  const cleanup = async () => {
    await sleep(50);
    await panel.close();
    await sleep(20);
    db.close();
  };
  return {
    db,
    panel,
    port,
    base,
    cookie,
    machineId,
    state,
    connectNode,
    pushMetrics,
    request,
    cleanup,
    setClock: (ms) => {
      clock = ms;
    },
    advanceClock: (ms) => {
      clock += ms;
    },
    getClock: () => clock,
  };
}

test('system metrics/process/kill relay, stale semantics, offline cache and reconnect resubscribe', async () => {
  const ctx = await setup();
  let node = await ctx.connectNode();
  try {
    // Auth and machine checks.
    const unauth = await fetch(
      `${ctx.base}/api/system/metrics?machine_id=${ctx.machineId}`
    );
    assert.equal(unauth.status, 401);
    const unknown = await ctx.request('GET', '/api/system/metrics?machine_id=m_missing');
    assert.equal(unknown.status, 404);
    assert.equal((await unknown.json()).code, 'machine_not_found');

    // Online but never sampled: not live, labelled stale, no metrics yet.
    const before = await ctx.request('GET', `/api/system/metrics?machine_id=${ctx.machineId}`);
    assert.equal(before.status, 200);
    const beforeBody = await before.json();
    assert.equal(beforeBody.online, true);
    assert.equal(beforeBody.live, false);
    assert.equal(beforeBody.stale, true);
    assert.equal(beforeBody.stale_reason, 'no_sample_yet');
    assert.equal(beforeBody.metrics, null);
    assert.equal(ctx.state.subscribes.length, 0, 'no sampling before subscription');

    // Subscribe: panel clamps interval and tells the node.
    const subRes = await ctx.request('POST', '/api/system/subscribe', {
      machine_id: ctx.machineId,
      interval_ms: 100,
    });
    assert.equal(subRes.status, 200);
    const sub = await subRes.json();
    assert.equal(sub.machine_id, ctx.machineId);
    assert.equal(sub.interval_ms, 250, 'interval clamped to minimum');
    assert.equal(sub.active_subscriptions, 1);
    assert.equal(ctx.state.subscribes.length, 1);
    assert.equal(ctx.state.subscribes[0].interval_ms, 250);

    // First metrics frame makes the snapshot live.
    ctx.pushMetrics();
    await sleep(30);
    const liveRes = await ctx.request('GET', `/api/system/metrics?machine_id=${ctx.machineId}`);
    const live = await liveRes.json();
    assert.equal(live.online, true);
    assert.equal(live.live, true);
    assert.equal(live.stale, false);
    assert.equal(live.stale_reason, null);
    assert.equal(live.metrics.cpu.aggregate_pct, 12.5);
    assert.equal(live.metrics.memory.total_bytes, 8_000_000_000);
    assert.equal(live.metrics.disks[0].mount, '/');
    assert.equal(live.metrics.network.rx_bytes_per_sec, 1000);
    assert.equal(live.metrics.os.kernel_version, '6.1.0');
    assert.equal(live.last_seen_ms, ctx.getClock());
    assert.deepEqual(live.connection, {
      type: 'relay',
      online: true,
      last_seen_ms: ctx.getClock(),
    });

    // History retains the sample.
    const histRes = await ctx.request('GET', `/api/system/history?machine_id=${ctx.machineId}`);
    const hist = await histRes.json();
    assert.equal(hist.samples.length, 1);
    assert.equal(hist.samples[0].cpu_pct, 12.5);
    assert.equal(hist.samples[0].memory_used_pct, 37.5);

    // Process list relay carries sort/order/search/limit and reports total vs returned.
    const listRes = await ctx.request(
      'GET',
      `/api/system/processes?machine_id=${ctx.machineId}&sort=memory&order=desc&search=ss&limit=5`
    );
    assert.equal(listRes.status, 200);
    const list = await listRes.json();
    assert.equal(list.processes[0].pid, 42);
    assert.equal(list.total, 350);
    assert.equal(list.returned, 1);
    const listMsg = ctx.state.processListRequests.at(-1);
    assert.deepEqual(
      {
        sort: listMsg.sort,
        order: listMsg.order,
        search: listMsg.search,
        limit: listMsg.limit,
      },
      { sort: 'memory', order: 'desc', search: 'ss', limit: 5 }
    );

    // Node `not_subscribed` error maps to 409 honest error.
    const notSub = await ctx.request(
      'GET',
      `/api/system/processes?machine_id=${ctx.machineId}&search=forbidden`
    );
    assert.equal(notSub.status, 409);
    assert.equal((await notSub.json()).code, 'not_subscribed');

    // Kill requires an explicit confirm flag: no confirm, no node message.
    const killCountBefore = ctx.state.killRequests.length;
    const noConfirm = await ctx.request('POST', '/api/system/kill', {
      machine_id: ctx.machineId,
      pid: 42,
    });
    assert.equal(noConfirm.status, 400);
    assert.equal((await noConfirm.json()).code, 'confirmation_required');
    assert.equal(ctx.state.killRequests.length, killCountBefore);

    // Graceful kill of a normal process.
    const graceful = await ctx.request('POST', '/api/system/kill', {
      machine_id: ctx.machineId,
      pid: 42,
      confirm: true,
    });
    assert.equal(graceful.status, 200);
    const gracefulBody = await graceful.json();
    assert.equal(gracefulBody.mode, 'graceful');
    assert.equal(gracefulBody.exited, true);
    assert.equal(gracefulBody.verified, true);
    const killMsg = ctx.state.killRequests.at(-1);
    assert.equal(killMsg.pid, 42);
    assert.equal(killMsg.force, false);
    assert.equal(killMsg.confirm, true);

    // Graceful kill of a stubborn process reports still running; force is a second action.
    const stubborn = await ctx.request('POST', '/api/system/kill', {
      machine_id: ctx.machineId,
      pid: 4,
      confirm: true,
    });
    assert.equal(stubborn.status, 200);
    const stubbornBody = await stubborn.json();
    assert.equal(stubbornBody.mode, 'graceful');
    assert.equal(stubbornBody.exited, false);
    assert.match(stubbornBody.message, /force kill/);
    const forced = await ctx.request('POST', '/api/system/kill', {
      machine_id: ctx.machineId,
      pid: 4,
      force: true,
      confirm: true,
    });
    assert.equal(forced.status, 200);
    const forcedBody = await forced.json();
    assert.equal(forcedBody.mode, 'force');
    assert.equal(forcedBody.exited, true);
    assert.equal(ctx.state.killRequests.at(-1).force, true);

    // Honest error mapping for self-tree, permission and already-exited.
    const selfKill = await ctx.request('POST', '/api/system/kill', {
      machine_id: ctx.machineId,
      pid: 1,
      confirm: true,
    });
    assert.equal(selfKill.status, 403);
    const selfBody = await selfKill.json();
    assert.equal(selfBody.code, 'self_tree_blocked');
    assert.match(selfBody.message, /own process tree/);

    const denied = await ctx.request('POST', '/api/system/kill', {
      machine_id: ctx.machineId,
      pid: 2,
      confirm: true,
    });
    assert.equal(denied.status, 403);
    assert.equal((await denied.json()).code, 'permission_denied');

    const exited = await ctx.request('POST', '/api/system/kill', {
      machine_id: ctx.machineId,
      pid: 3,
      confirm: true,
    });
    assert.equal(exited.status, 409);
    assert.equal((await exited.json()).code, 'process_exited');

    // Data that is too old is labelled stale (never live) even while online.
    const lastSeenBefore = live.last_seen_ms;
    ctx.advanceClock(6000);
    const oldRes = await ctx.request('GET', `/api/system/metrics?machine_id=${ctx.machineId}`);
    const old = await oldRes.json();
    assert.equal(old.online, true);
    assert.equal(old.live, false);
    assert.equal(old.stale, true);
    assert.equal(old.stale_reason, 'data_old');
    assert.equal(old.last_seen_ms, lastSeenBefore);
    assert.equal(old.metrics.cpu.aggregate_pct, 12.5, 'last-known metrics kept');

    // Fresh sample clears stale again.
    ctx.pushMetrics({ ts_ms: 1_700_000_006_000 });
    await sleep(30);
    const fresh = await (
      await ctx.request('GET', `/api/system/metrics?machine_id=${ctx.machineId}`)
    ).json();
    assert.equal(fresh.live, true);
    assert.equal(fresh.stale, false);

    // Node goes offline: cached metrics stay but are labelled stale with last-seen.
    node.close();
    await sleep(60);
    const offRes = await ctx.request('GET', `/api/system/metrics?machine_id=${ctx.machineId}`);
    const off = await offRes.json();
    assert.equal(off.online, false);
    assert.equal(off.live, false);
    assert.equal(off.stale, true);
    assert.equal(off.stale_reason, 'machine_offline');
    assert.equal(off.metrics.cpu.aggregate_pct, 12.5);
    assert.equal(off.last_seen_ms, ctx.getClock());
    const offProcesses = await ctx.request(
      'GET',
      `/api/system/processes?machine_id=${ctx.machineId}`
    );
    assert.equal(offProcesses.status, 503);
    assert.equal((await offProcesses.json()).code, 'machine_offline');
    const offKill = await ctx.request('POST', '/api/system/kill', {
      machine_id: ctx.machineId,
      pid: 42,
      confirm: true,
    });
    assert.equal(offKill.status, 503);

    // Reconnect: panel resubscribes automatically and metrics go live quickly (<5s).
    const start = Date.now();
    const subsBefore = ctx.state.subscribes.length;
    node = await ctx.connectNode();
    for (let i = 0; i < 100 && ctx.state.subscribes.length === subsBefore; i++) {
      await sleep(10);
    }
    assert.ok(
      ctx.state.subscribes.length > subsBefore,
      'panel must resubscribe the node after reconnect'
    );
    assert.equal(ctx.state.subscribes.at(-1).interval_ms, 250);
    ctx.pushMetrics({ ts_ms: 1_700_000_007_000 });
    let reconnected = null;
    for (let i = 0; i < 100; i++) {
      reconnected = await (
        await ctx.request('GET', `/api/system/metrics?machine_id=${ctx.machineId}`)
      ).json();
      if (reconnected.live) break;
      await sleep(10);
    }
    assert.equal(reconnected.live, true);
    assert.equal(reconnected.stale, false);
    assert.ok(Date.now() - start < 5000, 'reconnect must update within 5 seconds');

    // Last subscriber leaving stops node sampling; reconnect then does not resubscribe.
    const unsub = await ctx.request('DELETE', `/api/system/subscribe?subscription_id=${sub.subscription_id}`);
    assert.equal(unsub.status, 200);
    assert.equal(ctx.state.unsubscribes.length, 1);
    const unknownUnsub = await ctx.request('POST', '/api/system/unsubscribe', {
      subscription_id: 'sysub_missing',
    });
    assert.equal(unknownUnsub.status, 404);
    assert.equal((await unknownUnsub.json()).code, 'subscription_not_found');

    node.close();
    await sleep(40);
    const subsAfterUnsub = ctx.state.subscribes.length;
    node = await ctx.connectNode();
    await sleep(80);
    assert.equal(
      ctx.state.subscribes.length,
      subsAfterUnsub,
      'no sampling subscription while idle'
    );

    // Panel still responds after all the errors above.
    const health = await fetch(`${ctx.base}/healthz`);
    assert.equal(health.status, 200);
  } finally {
    node.close();
    await ctx.cleanup();
  }
});

test('system history keeps five minutes bounded, and subscriptions are refcounted', async () => {
  const ctx = await setup();
  const node = await ctx.connectNode();
  try {
    const first = await ctx.request('POST', '/api/system/subscribe', {
      machine_id: ctx.machineId,
      interval_ms: 2000,
    });
    const firstBody = await first.json();
    assert.equal(firstBody.interval_ms, 2000);
    assert.equal(ctx.state.subscribes.length, 1);

    // Second subscription on the same machine reuses the node sampler.
    const second = await ctx.request('POST', '/api/system/subscribe', {
      machine_id: ctx.machineId,
      interval_ms: 500,
    });
    const secondBody = await second.json();
    assert.equal(secondBody.interval_ms, 2000, 'existing sampler interval kept');
    assert.equal(secondBody.active_subscriptions, 2);
    assert.equal(ctx.state.subscribes.length, 1, 'no duplicate node subscription');

    const t0 = ctx.getClock();
    ctx.pushMetrics({ ts_ms: t0 });
    await sleep(20);
    ctx.advanceClock(2 * 60 * 1000);
    ctx.pushMetrics({ ts_ms: ctx.getClock() });
    await sleep(20);
    ctx.advanceClock(2 * 60 * 1000);
    ctx.pushMetrics({ ts_ms: ctx.getClock() });
    await sleep(20);

    let hist = await (
      await ctx.request('GET', `/api/system/history?machine_id=${ctx.machineId}`)
    ).json();
    assert.equal(hist.samples.length, 3);
    assert.equal(hist.history_ms, 5 * 60 * 1000);

    // Advance past 5 minutes: the oldest sample is pruned (bounded history).
    ctx.advanceClock(2 * 60 * 1000);
    ctx.pushMetrics({ ts_ms: ctx.getClock() });
    await sleep(20);
    hist = await (
      await ctx.request('GET', `/api/system/history?machine_id=${ctx.machineId}`)
    ).json();
    assert.equal(hist.samples.length, 3);
    const cutoff = ctx.getClock() - 5 * 60 * 1000;
    assert.ok(hist.samples.every((s) => s.received_at_ms >= cutoff));
    assert.ok(hist.samples[0].received_at_ms > t0);

    // since_ms filters older samples.
    const since = ctx.getClock() - 60 * 1000;
    const recent = await (
      await ctx.request(
        'GET',
        `/api/system/history?machine_id=${ctx.machineId}&since_ms=${since}`
      )
    ).json();
    assert.equal(recent.samples.length, 1);
    assert.equal(recent.samples[0].received_at_ms, ctx.getClock());

    // Sample count is bounded even with a burst.
    for (let i = 0; i < SYSTEM_HISTORY_MAX_SAMPLES + 40; i++) {
      ctx.pushMetrics({ ts_ms: ctx.getClock() });
    }
    await sleep(80);
    hist = await (
      await ctx.request('GET', `/api/system/history?machine_id=${ctx.machineId}`)
    ).json();
    assert.ok(hist.samples.length <= SYSTEM_HISTORY_MAX_SAMPLES);
    assert.ok(SYSTEM_HISTORY_MAX_SAMPLES >= 150, 'must cover 5 min at the 2s default');

    // Refcounted unsubscribe: removing the first keeps sampling, second stops it.
    const un1 = await ctx.request('POST', '/api/system/unsubscribe', {
      subscription_id: firstBody.subscription_id,
    });
    assert.equal(un1.status, 200);
    assert.equal(ctx.state.unsubscribes.length, 0);
    const un2 = await ctx.request('POST', '/api/system/unsubscribe', {
      subscription_id: secondBody.subscription_id,
    });
    assert.equal(un2.status, 200);
    assert.equal(ctx.state.unsubscribes.length, 1);

    // After the last unsubscribe, cached data ages into the stale label.
    ctx.advanceClock(6000);
    const stale = await (
      await ctx.request('GET', `/api/system/metrics?machine_id=${ctx.machineId}`)
    ).json();
    assert.equal(stale.online, true);
    assert.equal(stale.live, false);
    assert.equal(stale.stale, true);
    assert.equal(stale.stale_reason, 'data_old');
  } finally {
    node.close();
    await ctx.cleanup();
  }
});
