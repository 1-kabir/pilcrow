import test from 'node:test';
import assert from 'node:assert/strict';
import { WebSocket } from 'ws';
import { openDb } from '../src/db.js';
import { createUser } from '../src/auth.js';
import { createPanel } from '../src/server.js';
import { createEnrolmentToken, exchangeEnrolmentToken } from '../src/tokens.js';
import {
  encodeBinaryFrame,
  decodeBinaryFrame,
  FRAME_OUTPUT,
  FRAME_INPUT,
  FRAME_SCROLLBACK,
} from '../src/terminals.js';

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
    const queue = [];
    ws.on('message', (data, isBinary) => {
      if (isBinary) {
        queue.push({ binary: Buffer.from(data) });
      } else {
        const text = data.toString('utf8');
        let msg = null;
        try {
          msg = JSON.parse(text);
        } catch {
          // keep raw text only
        }
        queue.push({ text, msg });
      }
    });
    ws.once('open', () =>
      resolve({
        ws,
        queue,
        sendJson: (obj) => ws.send(JSON.stringify(obj)),
        sendBinary: (buf) => ws.send(buf, { binary: true }),
        async waitFor(predicate, timeoutMs = 3000) {
          const deadline = Date.now() + timeoutMs;
          while (Date.now() < deadline) {
            for (let i = 0; i < queue.length; i++) {
              if (predicate(queue[i])) {
                return queue.splice(i, 1)[0];
              }
            }
            await sleep(5);
          }
          throw new Error(
            `timed out waiting for message; queue=${JSON.stringify(
              queue.map((e) => (e.binary ? `bin:${e.binary[0]}` : e.msg ?? e.text))
            )}`
          );
        },
      })
    );
    ws.once('error', reject);
    ws.once('unexpected-response', (_req, res) =>
      reject(new Error(`upgrade failed: ${res.statusCode}`))
    );
  });
}

async function setup() {
  const db = openDb(':memory:');
  createUser(db, 'kabir', 'hunter2');
  const panel = createPanel({ db, heartbeatIntervalMs: 5000, offlineAfterMs: 30_000 });
  const { port } = await panel.listen(0, '127.0.0.1');
  const base = `http://127.0.0.1:${port}`;
  const cookie = await login(base);
  const tok = createEnrolmentToken(db, { label: 'test' });
  const enrolled = exchangeEnrolmentToken(
    db,
    tok.token,
    { name: 'Test Box', hostname: 'box', os: 'linux', nodeVersion: '0.1.0' },
    { wsUrl: `ws://127.0.0.1:${port}/node/ws` }
  );
  assert.equal(enrolled.ok, true);
  const machineId = enrolled.machine.machine_id ?? enrolled.machine.id;
  const connectNode = async () => {
    const node = await openWs(enrolled.wsUrl, {
      'x-pilcrow-machine-id': machineId,
      authorization: `Bearer ${enrolled.machine.key}`,
    });
    await node.waitFor((e) => e.msg?.type === 'welcome');
    return node;
  };
  const connectBrowser = () =>
    openWs(`ws://127.0.0.1:${port}/terminal/ws?machine_id=${machineId}`, { cookie });
  const cleanup = async () => {
    // Let socket close handlers run before closing the database.
    await sleep(50);
    await panel.close();
    await sleep(20);
    db.close();
  };
  return { db, panel, port, base, cookie, machineId, enrolled, connectNode, connectBrowser, cleanup };
}

function sessionInfo(overrides = {}) {
  return {
    session_id: 1,
    name: 'work',
    shell: 'login',
    state: 'running',
    exit_code: null,
    cols: 80,
    rows: 24,
    created_at_ms: 1000,
    ...overrides,
  };
}

async function attachSession(node, browser, sessionId, scrollbackText) {
  browser.sendJson({ type: 'terminal_attach', session_id: sessionId });
  const attach = await node.waitFor((e) => e.msg?.type === 'terminal_attach');
  assert.equal(attach.msg.session_id, sessionId);
  assert.match(attach.msg.attach_id, /^a_/);
  node.sendBinary(encodeBinaryFrame(FRAME_SCROLLBACK, sessionId, Buffer.from(scrollbackText)));
  node.sendJson({
    type: 'terminal_attached',
    session_id: sessionId,
    attach_id: attach.msg.attach_id,
    state: 'running',
    exit_code: null,
    cols: 80,
    rows: 24,
  });
  const scroll = await browser.waitFor((e) => e.binary);
  assert.equal(decodeBinaryFrame(scroll.binary).kind, FRAME_SCROLLBACK);
  assert.equal(decodeBinaryFrame(scroll.binary).payload.toString(), scrollbackText);
  const attached = await browser.waitFor((e) => e.msg?.type === 'terminal_attached');
  assert.equal(attached.msg.session_id, sessionId);
}

test('panel terminal relay: create, attach, scrollback, binary output/input, resize, key, exit, close', async () => {
  const ctx = await setup();
  try {
    const node = await ctx.connectNode();
    const browser = await ctx.connectBrowser();

    browser.sendJson({ type: 'terminal_create', request_id: 'r1', name: 'work', cols: 80, rows: 24 });
    const create = await node.waitFor((e) => e.msg?.type === 'terminal_create');
    assert.equal(create.msg.request_id, 'r1');
    assert.equal(create.msg.name, 'work');
    node.sendJson({
      type: 'terminal_created',
      request_id: 'r1',
      session: sessionInfo(),
    });
    const created = await browser.waitFor((e) => e.msg?.type === 'terminal_created');
    assert.equal(created.msg.session.session_id, 1);
    assert.equal(created.msg.session.name, 'work');

    await attachSession(node, browser, 1, 'old output\n');

    node.sendBinary(encodeBinaryFrame(FRAME_OUTPUT, 1, Buffer.from('new output\n')));
    const out = await browser.waitFor((e) => e.binary);
    const outFrame = decodeBinaryFrame(out.binary);
    assert.equal(outFrame.kind, FRAME_OUTPUT);
    assert.equal(outFrame.sessionId, 1);
    assert.equal(outFrame.payload.toString(), 'new output\n');

    browser.sendBinary(encodeBinaryFrame(FRAME_INPUT, 1, Buffer.from('echo hi\n')));
    const input = await node.waitFor((e) => e.binary);
    const inFrame = decodeBinaryFrame(input.binary);
    assert.equal(inFrame.kind, FRAME_INPUT);
    assert.equal(inFrame.sessionId, 1);
    assert.equal(inFrame.payload.toString(), 'echo hi\n');

    browser.sendJson({ type: 'terminal_resize', session_id: 1, cols: 120, rows: 40 });
    const resize = await node.waitFor((e) => e.msg?.type === 'terminal_resize');
    assert.deepEqual([resize.msg.cols, resize.msg.rows], [120, 40]);

    browser.sendJson({ type: 'terminal_key', session_id: 1, key: 'ctrl+c' });
    const key = await node.waitFor((e) => e.msg?.type === 'terminal_key');
    assert.equal(key.msg.key, 'ctrl+c');

    node.sendJson({ type: 'terminal_exited', session_id: 1, exit_code: 3 });
    const exited = await browser.waitFor((e) => e.msg?.type === 'terminal_exited');
    assert.equal(exited.msg.exit_code, 3);

    browser.sendJson({ type: 'terminal_list', request_id: 'l1' });
    const list = await browser.waitFor((e) => e.msg?.type === 'terminal_list_result');
    assert.equal(list.msg.reachable, true);
    assert.equal(list.msg.sessions.length, 1);
    assert.equal(list.msg.sessions[0].state, 'exited');
    assert.equal(list.msg.sessions[0].exit_code, 3);

    browser.sendJson({ type: 'terminal_close', session_id: 1 });
    const close = await node.waitFor((e) => e.msg?.type === 'terminal_close');
    assert.equal(close.msg.session_id, 1);
    node.sendJson({ type: 'terminal_closed', session_id: 1 });
    await browser.waitFor((e) => e.msg?.type === 'terminal_closed');

    browser.sendJson({ type: 'terminal_list', request_id: 'l2' });
    const list2 = await browser.waitFor((e) => e.msg?.type === 'terminal_list_result');
    assert.equal(list2.msg.sessions.length, 0);
    browser.ws.close();
    node.ws.close();
  } finally {
    await ctx.cleanup();
  }
});

test('session persists across panel browser disconnect and machine offline; explicit close is the only delete', async () => {
  const ctx = await setup();
  try {
    const node = await ctx.connectNode();
    const browser1 = await ctx.connectBrowser();

    browser1.sendJson({ type: 'terminal_create', request_id: 'r1', name: 'persist', cols: 80, rows: 24 });
    await node.waitFor((e) => e.msg?.type === 'terminal_create');
    node.sendJson({ type: 'terminal_created', request_id: 'r1', session: sessionInfo({ name: 'persist' }) });
    await browser1.waitFor((e) => e.msg?.type === 'terminal_created');
    await attachSession(node, browser1, 1, 'early output\n');

    // Browser disconnects. The node may be told to stop streaming, but never to close.
    browser1.ws.close();
    const detach = await node.waitFor((e) => e.msg?.type === 'terminal_detach');
    assert.equal(detach.msg.session_id, 1);
    await sleep(50);
    assert.equal(
      node.queue.some((e) => e.msg?.type === 'terminal_close'),
      false,
      'browser disconnect must not close the session'
    );

    // A new browser connection still sees the session and can reattach with scrollback.
    const browser2 = await ctx.connectBrowser();
    browser2.sendJson({ type: 'terminal_list', request_id: 'l1' });
    const list1 = await browser2.waitFor((e) => e.msg?.type === 'terminal_list_result');
    assert.equal(list1.msg.reachable, true);
    assert.equal(list1.msg.sessions.length, 1);
    assert.equal(list1.msg.sessions[0].name, 'persist');
    await attachSession(node, browser2, 1, 'retained scrollback\n');

    // Node disconnects: machine offline. Sessions are unreachable, not deleted.
    node.ws.close();
    await browser2.waitFor((e) => e.msg?.type === 'terminal_unreachable');
    browser2.sendJson({ type: 'terminal_list', request_id: 'l2' });
    const list2 = await browser2.waitFor((e) => e.msg?.type === 'terminal_list_result');
    assert.equal(list2.msg.reachable, false);
    assert.equal(list2.msg.sessions.length, 1);
    assert.equal(list2.msg.sessions[0].session_id, 1);

    browser2.sendJson({ type: 'terminal_create', request_id: 'r9', name: 'offline' });
    const offlineErr = await browser2.waitFor((e) => e.msg?.type === 'terminal_error');
    assert.equal(offlineErr.msg.error, 'machine_offline');

    browser2.sendJson({ type: 'terminal_list', request_id: 'l3' });
    const list3 = await browser2.waitFor((e) => e.msg?.type === 'terminal_list_result');
    assert.equal(list3.msg.sessions.length, 1, 'offline must not delete cached session');

    // Node reconnects and syncs existing sessions; browser can attach and reattach.
    const node2 = await ctx.connectNode();
    node2.sendJson({ type: 'terminal_sync', sessions: [sessionInfo({ name: 'persist' })] });
    const sync = await browser2.waitFor((e) => e.msg?.type === 'terminal_sync');
    assert.equal(sync.msg.reachable, true);
    assert.equal(sync.msg.sessions.length, 1);

    browser2.sendJson({ type: 'terminal_attach', session_id: 1 });
    const attach2 = await node2.waitFor((e) => e.msg?.type === 'terminal_attach');
    node2.sendBinary(encodeBinaryFrame(FRAME_SCROLLBACK, 1, Buffer.from('retained scrollback\n')));
    node2.sendJson({
      type: 'terminal_attached',
      session_id: 1,
      attach_id: attach2.msg.attach_id,
      state: 'running',
      exit_code: null,
      cols: 80,
      rows: 24,
    });
    await browser2.waitFor((e) => e.msg?.type === 'terminal_attached');

    // Shell exit updates state + exit code; session and scrollback remain readable.
    node2.sendJson({ type: 'terminal_exited', session_id: 1, exit_code: 0 });
    await browser2.waitFor((e) => e.msg?.type === 'terminal_exited');
    browser2.sendJson({ type: 'terminal_list', request_id: 'l4' });
    const list4 = await browser2.waitFor((e) => e.msg?.type === 'terminal_list_result');
    assert.equal(list4.msg.sessions.length, 1);
    assert.equal(list4.msg.sessions[0].state, 'exited');
    assert.equal(list4.msg.sessions[0].exit_code, 0);

    browser2.ws.close();
    node2.ws.close();
  } finally {
    await ctx.cleanup();
  }
});

test('session rename, scrollback request delivery and cap error pass-through', async () => {
  const ctx = await setup();
  try {
    const node = await ctx.connectNode();
    const browser = await ctx.connectBrowser();

    browser.sendJson({ type: 'terminal_create', request_id: 'r1', name: 'old', cols: 80, rows: 24 });
    const create = await node.waitFor((e) => e.msg?.type === 'terminal_create');
    node.sendJson({
      type: 'terminal_created',
      request_id: create.msg.request_id,
      session: sessionInfo({ name: 'old' }),
    });
    await browser.waitFor((e) => e.msg?.type === 'terminal_created');
    await attachSession(node, browser, 1, 'line one\n');

    // A scrollback request from an attached browser is delivered to it.
    browser.sendJson({ type: 'terminal_scrollback', session_id: 1 });
    await node.waitFor((e) => e.msg?.type === 'terminal_scrollback');
    node.sendBinary(encodeBinaryFrame(FRAME_SCROLLBACK, 1, Buffer.from('snapshot\n')));
    const scroll = await browser.waitFor((e) => e.binary);
    assert.equal(decodeBinaryFrame(scroll.binary).payload.toString(), 'snapshot\n');

    // Rename goes browser -> node -> panel cache -> browser.
    browser.sendJson({ type: 'terminal_rename', request_id: 'rn1', session_id: 1, name: 'new name' });
    const rename = await node.waitFor((e) => e.msg?.type === 'terminal_rename');
    assert.deepEqual([rename.msg.session_id, rename.msg.name], [1, 'new name']);
    node.sendJson({
      type: 'terminal_renamed',
      request_id: rename.msg.request_id,
      session_id: 1,
      name: 'new name',
    });
    const renamed = await browser.waitFor((e) => e.msg?.type === 'terminal_renamed');
    assert.equal(renamed.msg.name, 'new name');
    browser.sendJson({ type: 'terminal_list', request_id: 'l1' });
    const list = await browser.waitFor((e) => e.msg?.type === 'terminal_list_result');
    assert.equal(list.msg.sessions[0].name, 'new name');

    // An invalid rename is rejected by the panel without reaching the node.
    browser.sendJson({ type: 'terminal_rename', session_id: 1, name: 42 });
    const bad = await browser.waitFor((e) => e.msg?.type === 'terminal_error');
    assert.equal(bad.msg.error, 'invalid_request');

    // A node-side cap error reaches the browser with the request id.
    browser.sendJson({ type: 'terminal_create', request_id: 'r2', name: 'extra', cols: 80, rows: 24 });
    const create2 = await node.waitFor((e) => e.msg?.type === 'terminal_create');
    node.sendJson({
      type: 'terminal_error',
      request_id: create2.msg.request_id,
      error: 'too_many_sessions',
    });
    const capErr = await browser.waitFor(
      (e) => e.msg?.type === 'terminal_error' && e.msg.request_id === create2.msg.request_id
    );
    assert.equal(capErr.msg.error, 'too_many_sessions');

    browser.ws.close();
    node.ws.close();
  } finally {
    await ctx.cleanup();
  }
});

test('node restart reports lost sessions honestly and clears stale cache rows', async () => {
  const ctx = await setup();
  try {
    const node = await ctx.connectNode();
    const browser = await ctx.connectBrowser();

    browser.sendJson({ type: 'terminal_create', request_id: 'r1', name: 'build', cols: 80, rows: 24 });
    const create = await node.waitFor((e) => e.msg?.type === 'terminal_create');
    node.sendJson({
      type: 'terminal_created',
      request_id: create.msg.request_id,
      session: sessionInfo({ name: 'build' }),
    });
    await browser.waitFor((e) => e.msg?.type === 'terminal_created');

    // Node drops. While offline the cached session stays listed as unreachable.
    node.ws.close();
    await browser.waitFor((e) => e.msg?.type === 'terminal_unreachable');
    browser.sendJson({ type: 'terminal_list', request_id: 'l1' });
    const offline = await browser.waitFor((e) => e.msg?.type === 'terminal_list_result');
    assert.equal(offline.msg.reachable, false);
    assert.equal(offline.msg.sessions.length, 1);

    // Node restarts with no live sessions and reports the old one as lost.
    const node2 = await ctx.connectNode();
    node2.sendJson({ type: 'terminal_sync', sessions: [] });
    node2.sendJson({
      type: 'terminal_lost',
      sessions: [
        {
          session_id: 1,
          name: 'build',
          shell: 'login',
          state: 'running',
          exit_code: null,
          reason: 'node_restart',
        },
      ],
    });
    const sync = await browser.waitFor((e) => e.msg?.type === 'terminal_sync');
    assert.equal(sync.msg.reachable, true);
    assert.equal(sync.msg.sessions.length, 0);
    const lost = await browser.waitFor((e) => e.msg?.type === 'terminal_lost');
    assert.equal(lost.msg.sessions.length, 1);
    assert.equal(lost.msg.sessions[0].session_id, 1);
    assert.equal(lost.msg.sessions[0].name, 'build');
    assert.equal(lost.msg.sessions[0].reason, 'node_restart');

    browser.sendJson({ type: 'terminal_list', request_id: 'l2' });
    const list = await browser.waitFor((e) => e.msg?.type === 'terminal_list_result');
    assert.equal(list.msg.reachable, true);
    assert.equal(list.msg.sessions.length, 0);

    browser.ws.close();
    node2.ws.close();
  } finally {
    await ctx.cleanup();
  }
});

test('terminal binary frame encoding is bounded and rejects unknown frames', () => {
  const frame = encodeBinaryFrame(FRAME_OUTPUT, 7, Buffer.from('abc'));
  assert.equal(frame.length, 5 + 3);
  assert.equal(frame[0], FRAME_OUTPUT);
  assert.equal(frame.readUInt32BE(1), 7);
  const decoded = decodeBinaryFrame(frame);
  assert.equal(decoded.kind, FRAME_OUTPUT);
  assert.equal(decoded.sessionId, 7);
  assert.equal(decoded.payload.toString(), 'abc');
  assert.equal(decodeBinaryFrame(Buffer.from([1, 2])), null);
  assert.equal(decodeBinaryFrame(Buffer.from([9, 0, 0, 0, 1])), null);
  assert.equal(decodeBinaryFrame(encodeBinaryFrame(FRAME_INPUT, 1, Buffer.alloc(0))).kind, FRAME_INPUT);
});

test('terminal websocket requires panel login and a known machine', async () => {
  const ctx = await setup();
  try {
    await assert.rejects(
      openWs(`ws://127.0.0.1:${ctx.port}/terminal/ws?machine_id=${ctx.machineId}`, {}),
      /upgrade failed: 401/
    );
    await assert.rejects(
      openWs(`ws://127.0.0.1:${ctx.port}/terminal/ws?machine_id=m_missing`, { cookie: ctx.cookie }),
      /upgrade failed: 404/
    );
  } finally {
    await ctx.cleanup();
  }
});
