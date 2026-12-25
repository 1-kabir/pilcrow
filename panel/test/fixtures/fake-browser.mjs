#!/usr/bin/env node
// Fake Chromium-family browser for the integration harness.
// NOT a real browser: it speaks just enough CDP over loopback for the node's
// browser service. Tests label it as fake/loopback CDP everywhere.
import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const { WebSocketServer } = require('ws');

const userDataDirArg = process.argv.find((a) => a.startsWith('--user-data-dir='));
const userDataDir = userDataDirArg ? userDataDirArg.slice('--user-data-dir='.length) : null;
const FAKE_JPEG = Buffer.from('fake-jpeg-bytes');

const state = {
  targets: [{ id: 'tab-1', url: 'about:blank', title: 'about:blank', session: 'sess-tab-1' }],
  active: 'tab-1',
  nav: new Map([['tab-1', { entries: [{ id: 1, url: 'about:blank' }], index: 0 }]]),
  nextTarget: 1,
  nextEntry: 1,
  nextAck: 1,
  closing: false,
};

const screencasts = new Map(); // ws -> { timers: Map<sessionKey, interval> }

function send(ws, obj) {
  if (ws.readyState === 1) ws.send(JSON.stringify(obj));
}

function sendEvent(ws, method, sessionId, params) {
  send(ws, { method, sessionId, params });
}

function stopScreencast(ws, sessionKey) {
  const entry = screencasts.get(ws);
  if (!entry) return;
  const timer = entry.timers.get(sessionKey);
  if (timer) {
    clearInterval(timer);
    entry.timers.delete(sessionKey);
  }
}

function stopAllScreencasts(ws) {
  const entry = screencasts.get(ws);
  if (!entry) return;
  for (const timer of entry.timers.values()) clearInterval(timer);
  entry.timers.clear();
}

function handleCommand(ws, msg) {
  const id = msg.id ?? null;
  const method = msg.method || '';
  const params = msg.params || {};
  const session = msg.sessionId || null;
  const tabId = session && session.startsWith('sess-') ? session.slice('sess-'.length) : '';
  const ok = (result) => send(ws, { id, result });
  const fail = (message) => send(ws, { id, error: { code: -32000, message } });

  switch (method) {
    case 'Browser.getVersion':
      return ok({ product: 'FakeChromium/1.0', revision: '1' });
    case 'Target.setDiscoverTargets':
      return ok({});
    case 'Target.getTargets':
      return ok({
        targetInfos: state.targets.map((t) => ({
          targetId: t.id,
          type: 'page',
          title: t.title,
          url: t.url,
          attached: false,
        })),
      });
    case 'Target.createTarget': {
      state.nextTarget += 1;
      const targetId = `tab-${state.nextTarget}`;
      const url = typeof params.url === 'string' ? params.url : 'about:blank';
      state.nextEntry += 1;
      state.nav.set(targetId, { entries: [{ id: state.nextEntry, url }], index: 0 });
      state.targets.push({ id: targetId, url, title: url, session: `sess-${targetId}` });
      return ok({ targetId });
    }
    case 'Target.attachToTarget': {
      const target = state.targets.find((t) => t.id === params.targetId);
      return target ? ok({ sessionId: target.session }) : fail('No target with given id');
    }
    case 'Target.activateTarget':
      if (params.targetId) state.active = params.targetId;
      return ok({});
    case 'Target.closeTarget': {
      const targetId = params.targetId;
      state.targets = state.targets.filter((t) => t.id !== targetId);
      state.nav.delete(targetId);
      if (state.active === targetId) state.active = state.targets[0]?.id ?? null;
      return ok({ success: true });
    }
    case 'Page.startScreencast': {
      const key = session || 'default';
      const entry = screencasts.get(ws);
      if (entry) {
        stopScreencast(ws, key);
        const timer = setInterval(() => {
          if (ws.readyState !== 1) return;
          const ackId = state.nextAck++;
          sendEvent(ws, 'Page.screencastFrame', session, {
            data: FAKE_JPEG.toString('base64'),
            metadata: {
              deviceWidth: 1280,
              deviceHeight: 720,
              pageScaleFactor: 1,
              offsetTop: 0,
              scrollOffsetX: 0,
              scrollOffsetY: 0,
            },
            sessionId: ackId,
          });
        }, 40);
        timer.unref?.();
        entry.timers.set(key, timer);
      }
      return ok({});
    }
    case 'Page.stopScreencast':
      stopScreencast(ws, session || 'default');
      return ok({});
    case 'Page.navigate': {
      const url = typeof params.url === 'string' ? params.url : '';
      if (url.includes('fail')) return ok({ errorText: 'net::ERR_FAILED' });
      state.nextEntry += 1;
      const entry = state.nextEntry;
      const nav = state.nav.get(tabId) ?? { entries: [{ id: 0, url: 'about:blank' }], index: 0 };
      nav.entries = nav.entries.slice(0, nav.index + 1);
      nav.entries.push({ id: entry, url });
      nav.index = nav.entries.length - 1;
      state.nav.set(tabId, nav);
      const target = state.targets.find((t) => t.id === tabId);
      if (target) {
        target.url = url;
        target.title = url;
      }
      return ok({ frameId: 'frame-1' });
    }
    case 'Page.getNavigationHistory': {
      const nav = state.nav.get(tabId) ?? { entries: [], index: 0 };
      return ok({
        currentIndex: nav.index,
        entries: nav.entries.map((e) => ({ id: e.id, url: e.url, title: e.url })),
      });
    }
    case 'Page.navigateToHistoryEntry': {
      const nav = state.nav.get(tabId);
      const pos = nav ? nav.entries.findIndex((e) => e.id === params.entryId) : -1;
      if (pos !== -1) {
        nav.index = pos;
        const target = state.targets.find((t) => t.id === tabId);
        if (target) target.url = nav.entries[pos].url;
      }
      return ok({});
    }
    case 'Page.reload':
    case 'Page.bringToFront':
      return ok({});
    case 'Page.captureScreenshot':
      // Clearly fake image bytes; tests assert the bytes are these exact ones.
      return ok({ data: FAKE_JPEG.toString('base64') });
    case 'Input.dispatchMouseEvent':
    case 'Input.dispatchTouchEvent':
    case 'Input.insertText':
    case 'Input.dispatchKeyEvent':
      return ok({});
    case 'Runtime.evaluate':
      return ok({ result: { type: 'number', value: 1 } });
    case 'Page.screencastFrameAck':
      return ok({});
    case 'Browser.close':
      state.closing = true;
      ok({});
      setTimeout(() => {
        for (const client of wss.clients) {
          try {
            client.close();
          } catch {
            // ignore
          }
        }
        server.close(() => process.exit(0));
        setTimeout(() => process.exit(0), 100).unref();
      }, 20);
      return undefined;
    default:
      return fail(`unknown method ${method}`);
  }
}

const server = http.createServer((req, res) => {
  if (req.url && req.url.startsWith('/json')) {
    if (state.closing) {
      res.writeHead(503, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ error: 'closed' }));
      return;
    }
    const wsUrl = `ws://127.0.0.1:${server.address().port}/devtools/browser/fake`;
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ Browser: 'FakeChromium/1.0', webSocketDebuggerUrl: wsUrl }));
    return;
  }
  res.writeHead(404);
  res.end();
});

const wss = new WebSocketServer({ noServer: true });
server.on('upgrade', (req, socket, head) => {
  wss.handleUpgrade(req, socket, head, (ws) => wss.emit('connection', ws));
});
wss.on('connection', (ws) => {
  screencasts.set(ws, { timers: new Map() });
  ws.on('message', (data) => {
    let msg;
    try {
      msg = JSON.parse(data.toString('utf8'));
    } catch {
      return;
    }
    handleCommand(ws, msg);
  });
  ws.on('close', () => {
    stopAllScreencasts(ws);
    screencasts.delete(ws);
  });
  ws.on('error', () => {});
});

server.listen(0, '127.0.0.1', () => {
  const port = server.address().port;
  if (userDataDir) {
    fs.mkdirSync(userDataDir, { recursive: true });
    fs.writeFileSync(path.join(userDataDir, 'DevToolsActivePort'), `${port}\n/devtools/browser/fake\n`);
  }
  // Stay alive until killed or Browser.close.
});

process.on('SIGTERM', () => process.exit(0));
process.on('SIGINT', () => process.exit(0));
