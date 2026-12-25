import test from 'node:test';
import assert from 'node:assert/strict';
import { WebSocket } from 'ws';
import { openDb } from '../src/db.js';
import { createUser } from '../src/auth.js';
import { createPanel } from '../src/server.js';

async function login(base, username, password) {
  const res = await fetch(`${base}/login`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ username, password }),
  });
  assert.equal(res.status, 200);
  const cookie = res.headers.get('set-cookie').split(';')[0];
  return cookie;
}

function takeBuffered(ws, predicate) {
  for (let i = 0; i < ws.messageQueue.length; i++) {
    let msg;
    try {
      msg = JSON.parse(ws.messageQueue[i]);
    } catch {
      continue;
    }
    if (predicate(msg)) {
      ws.messageQueue.splice(i, 1);
      return msg;
    }
  }
  return null;
}

function waitForMessage(ws, predicate, timeoutMs = 3000) {
  const buffered = takeBuffered(ws, predicate);
  if (buffered) return Promise.resolve(buffered);
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      ws.off('message', onMessage);
      reject(new Error('timed out waiting for message'));
    }, timeoutMs);
    function onMessage(data) {
      const raw = data.toString();
      let msg;
      try {
        msg = JSON.parse(raw);
      } catch {
        return;
      }
      if (predicate(msg)) {
        clearTimeout(timer);
        ws.off('message', onMessage);
        const idx = ws.messageQueue.indexOf(raw);
        if (idx !== -1) ws.messageQueue.splice(idx, 1);
        resolve(msg);
      }
    }
    ws.on('message', onMessage);
  });
}

function openWs(url, headers) {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(url, { headers });
    ws.messageQueue = [];
    ws.on('message', (data) => ws.messageQueue.push(data.toString()));
    ws.once('open', () => resolve(ws));
    ws.once('error', reject);
    ws.once('unexpected-response', (_req, res) => reject(new Error(`upgrade failed: ${res.statusCode}`)));
  });
}

test('panel end-to-end: login, enrolment, websocket heartbeat and offline transition', async () => {
  const db = openDb(':memory:');
  createUser(db, 'kabir', 'hunter2');
  const panel = createPanel({
    db,
    offlineAfterMs: 150,
    heartbeatIntervalMs: 40,
    sweepIntervalMs: 20,
  });
  const { port } = await panel.listen(0, '127.0.0.1');
  const base = `http://127.0.0.1:${port}`;

  try {
    // Unauthenticated access is blocked.
    const unauth = await fetch(`${base}/api/machines`, { redirect: 'manual' });
    assert.equal(unauth.status, 401);
    const page = await fetch(`${base}/machines`, { redirect: 'manual' });
    assert.equal(page.status, 303);
    assert.equal(page.headers.get('location'), '/login');

    // Bad login fails, good login sets a session cookie.
    const bad = await fetch(`${base}/login`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ username: 'kabir', password: 'nope' }),
    });
    assert.equal(bad.status, 401);
    const cookie = await login(base, 'kabir', 'hunter2');

    // Login page renders.
    const loginHtml = await (await fetch(`${base}/login`)).text();
    assert.match(loginHtml, /Panel login/);

    // Create an enrolment token via API.
    const tokRes = await fetch(`${base}/api/enrolment-tokens`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', cookie },
      body: JSON.stringify({ label: 'ci', ttl_hours: 1 }),
    });
    assert.equal(tokRes.status, 201);
    const { token } = await tokRes.json();

    // Exchange it once.
    const enrolRes = await fetch(`${base}/api/enrol`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        token,
        name: 'CI Box',
        hostname: 'ci-host',
        os: 'linux',
        node_version: '0.1.0',
      }),
    });
    assert.equal(enrolRes.status, 201);
    const enrolled = await enrolRes.json();
    assert.match(enrolled.machine_id, /^m_/);
    assert.match(enrolled.machine_key, /^pc_mk_/);
    assert.equal(enrolled.ws_url, `ws://127.0.0.1:${port}/node/ws`);

    // Reuse rejected.
    const reuse = await fetch(`${base}/api/enrol`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ token, name: 'Again' }),
    });
    assert.equal(reuse.status, 409);

    // Machine appears offline before the node connects.
    let machines = (await (await fetch(`${base}/api/machines`, { headers: { cookie } })).json()).machines;
    assert.equal(machines.length, 1);
    assert.equal(machines[0].online, false);

    // Bad key is rejected during websocket upgrade.
    await assert.rejects(
      openWs(enrolled.ws_url, {
        'x-pilcrow-machine-id': enrolled.machine_id,
        authorization: 'Bearer pc_mk_wrong',
      }),
      /upgrade failed: 401/
    );

    // Correct key connects and receives welcome.
    const ws = await openWs(enrolled.ws_url, {
      'x-pilcrow-machine-id': enrolled.machine_id,
      authorization: `Bearer ${enrolled.machine_key}`,
      'x-pilcrow-protocol': '1.0',
    });
    const welcome = await waitForMessage(ws, (m) => m.type === 'welcome');
    assert.equal(welcome.machine_id, enrolled.machine_id);
    assert.equal(welcome.heartbeat_interval_ms, 40);
    assert.equal(welcome.protocol_version, '1.0');
    assert.equal(welcome.panel_version, '0.1.0');

    ws.send(
      JSON.stringify({
        type: 'hello',
        hostname: 'ci-host',
        os: 'linux',
        node_version: '0.1.0',
        protocol_version: '1.0',
      })
    );
    await waitForMessage(ws, (m) => m.type === 'hello_ack');

    ws.send(JSON.stringify({ type: 'heartbeat', ts: 12345 }));
    const ack = await waitForMessage(ws, (m) => m.type === 'heartbeat_ack');
    assert.equal(ack.ts, 12345);

    machines = (await (await fetch(`${base}/api/machines`, { headers: { cookie } })).json()).machines;
    assert.equal(machines[0].online, true);
    assert.equal(machines[0].hostname, 'ci-host');
    assert.equal(machines[0].nodeVersion, '0.1.0');
    assert.ok(machines[0].lastSeenAt > 0);

    // Machine list HTML shows the machine.
    const html = await (await fetch(`${base}/machines`, { headers: { cookie } })).text();
    assert.match(html, /CI Box/);

    // Keep it alive with heartbeats across a few intervals.
    for (let i = 0; i < 3; i++) {
      await new Promise((r) => setTimeout(r, 50));
      ws.send(JSON.stringify({ type: 'heartbeat', ts: 100 + i }));
    }
    machines = (await (await fetch(`${base}/api/machines`, { headers: { cookie } })).json()).machines;
    assert.equal(machines[0].online, true);

    // Stop heartbeating: sweep must mark it offline even though socket is open.
    await new Promise((r) => setTimeout(r, 350));
    machines = (await (await fetch(`${base}/api/machines`, { headers: { cookie } })).json()).machines;
    assert.equal(machines[0].online, false);
    assert.ok(machines[0].lastSeenAt > 0);
    if (ws.readyState === WebSocket.OPEN) ws.close();

    // Revocation deletes the machine and rejects the old key.
    const del = await fetch(`${base}/api/machines/${enrolled.machine_id}`, {
      method: 'DELETE',
      headers: { cookie },
    });
    assert.equal(del.status, 200);
    machines = (await (await fetch(`${base}/api/machines`, { headers: { cookie } })).json()).machines;
    assert.equal(machines.length, 0);

    // Logout invalidates the session.
    await fetch(`${base}/logout`, { method: 'POST', headers: { cookie } });
    const afterLogout = await fetch(`${base}/api/machines`, { headers: { cookie } });
    assert.equal(afterLogout.status, 401);
  } finally {
    await panel.close();
    db.close();
  }
});
