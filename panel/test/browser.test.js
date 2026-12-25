import test from 'node:test';
import assert from 'node:assert/strict';
import { WebSocket } from 'ws';
import { openDb } from '../src/db.js';
import { createUser } from '../src/auth.js';
import { createPanel } from '../src/server.js';
import { createEnrolmentToken, exchangeEnrolmentToken } from '../src/tokens.js';
import {
  BrowserHub,
  FRAME_BROWSER,
  BROWSER_MAX_BUFFERED_BYTES,
  BROWSER_QUALITY_PRESETS,
} from '../src/browser.js';

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function waitFor(fn, timeoutMs = 3000) {
  const end = Date.now() + timeoutMs;
  while (Date.now() < end) {
    const value = fn();
    if (value) return value;
    await sleep(10);
  }
  throw new Error('timed out waiting for condition');
}

function collect(ws) {
  const messages = [];
  ws.on('message', (data, isBinary) => {
    if (isBinary) messages.push({ binary: true, data: Buffer.from(data) });
    else messages.push({ binary: false, json: JSON.parse(data.toString('utf8')) });
  });
  return messages;
}

function encodeBrowserFrame({ seq, ts_ms, width, height, data }) {
  const header = Buffer.alloc(17);
  header[0] = FRAME_BROWSER;
  header.writeUInt32BE(seq, 1);
  header.writeBigUInt64BE(BigInt(ts_ms), 5);
  header.writeUInt16BE(width, 13);
  header.writeUInt16BE(height, 15);
  return Buffer.concat([header, data]);
}

function browserSession(overrides = {}) {
  return {
    state: 'running',
    browser_id: 'brave',
    browser_name: 'Brave',
    profile_id: 'Default',
    profile_name: 'Personal',
    profile_path: '/home/k/.config/BraveSoftware/Brave-Browser/Default',
    profile_mode: 'real',
    profile_note: null,
    requested_profile_id: null,
    profile_locked: false,
    display: 'headless',
    display_note: 'no display detected; headless',
    attached: false,
    pid: 4242,
    cdp: { host: '127.0.0.1', port: 9222, loopback_only: true },
    quality_mode: 'balanced',
    quality_preset: 'balanced',
    quality: { ...BROWSER_QUALITY_PRESETS.balanced },
    audio: false,
    tabs: [
      { tab_id: 'tab-1', title: 'Example', url: 'https://example.com', active: true },
      { tab_id: 'tab-2', title: 'Docs', url: 'https://example.com/docs', active: false },
    ],
    active_tab_id: 'tab-1',
    screencast: false,
    crashed_reason: null,
    crashed_message: null,
    crashed_at_ms: null,
    exit_code: null,
    ...overrides,
  };
}

async function login(base) {
  const res = await fetch(`${base}/login`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ username: 'kabir', password: 'hunter2' }),
  });
  assert.equal(res.status, 200);
  return res.headers.get('set-cookie').split(';')[0];
}

function attachFakeBrowserNode(ws, state) {
  state.node = ws;
  ws.on('message', (data, isBinary) => {
    if (isBinary) return;
    const msg = JSON.parse(data.toString('utf8'));
    state.messages.push(msg);
    const reply = (obj) => ws.send(JSON.stringify(obj));
    switch (msg.type) {
      case 'browser_status':
        state.statusRequests.push(msg);
        reply({ type: 'browser_status_result', request_id: msg.request_id, session: state.session });
        break;
      case 'browser_detect':
        state.detectRequests.push(msg);
        reply({
          type: 'browser_detected',
          request_id: msg.request_id,
          browsers: [
            {
              id: 'brave',
              name: 'Brave',
              family: 'brave',
              path: '/usr/bin/brave-browser',
              installed: true,
              profile_root: '/home/k/.config/BraveSoftware/Brave-Browser',
              profiles: [
                {
                  id: 'Default',
                  name: 'Personal',
                  path: '/home/k/.config/BraveSoftware/Brave-Browser/Default',
                  is_default: true,
                  is_last_used: false,
                  locked: true,
                  lock_pid: 4242,
                  is_fallback: false,
                },
                {
                  id: 'Default',
                  name: 'Fallback profile (not your real profile)',
                  path: '/home/k/.config/BraveSoftware/Brave-Browser-pilcrow-fallback/Default',
                  is_default: false,
                  is_last_used: false,
                  locked: false,
                  lock_pid: null,
                  is_fallback: true,
                },
              ],
            },
            {
              id: 'chrome',
              name: 'Google Chrome',
              family: 'chrome',
              installed: false,
              profiles: [],
            },
          ],
        });
        break;
      case 'browser_launch':
        state.launchRequests.push(msg);
        if (msg.browser_id === 'edge') {
          reply({
            type: 'browser_error',
            request_id: msg.request_id,
            code: 'browser_not_installed',
            message: 'Microsoft Edge is not installed on this machine',
          });
          break;
        }
        if (msg.profile_id === 'Locked' && !msg.allow_fallback) {
          reply({
            type: 'browser_error',
            request_id: msg.request_id,
            code: 'profile_locked',
            message:
              "profile 'Locked' is locked by pid 4242 and no localhost CDP endpoint answered; pass allow_fallback=true to start a clearly labelled fallback profile",
          });
          break;
        }
        state.session =
          msg.profile_id === 'Locked'
            ? browserSession({
                profile_id: 'Default',
                profile_name: 'Fallback profile (not your real profile)',
                profile_path:
                  '/home/k/.config/BraveSoftware/Brave-Browser-pilcrow-fallback/Default',
                profile_mode: 'fallback',
                profile_note:
                  "real profile 'Locked' is locked (pid 4242); started a labelled FALLBACK profile because allow_fallback was set and CDP attach was not available. This fallback is a fresh profile and is not signed in to your accounts.",
                requested_profile_id: 'Locked',
                profile_locked: true,
              })
            : browserSession({ profile_id: msg.profile_id || 'Default' });
        reply({ type: 'browser_launched', request_id: msg.request_id, session: state.session });
        break;
      case 'browser_attach':
        state.attachRequests.push(msg);
        state.session = browserSession({
          state: 'attached',
          attached: true,
          pid: null,
          profile_locked: true,
          profile_note:
            "profile 'Default' is locked; attached to the already-running Brave through localhost CDP",
        });
        reply({ type: 'browser_attached', request_id: msg.request_id, session: state.session });
        break;
      case 'browser_tabs':
        state.tabsRequests.push(msg);
        if (msg.action === 'open') {
          const tab = {
            tab_id: 'tab-3',
            title: '',
            url: msg.url || 'about:blank',
            active: true,
          };
          state.session = {
            ...state.session,
            tabs: [...state.session.tabs.map((t) => ({ ...t, active: false })), tab],
            active_tab_id: 'tab-3',
          };
        } else if (msg.action === 'close') {
          state.session = {
            ...state.session,
            tabs: state.session.tabs.filter((t) => t.tab_id !== msg.tab_id),
            active_tab_id:
              state.session.active_tab_id === msg.tab_id
                ? state.session.tabs.find((t) => t.tab_id !== msg.tab_id)?.tab_id ?? null
                : state.session.active_tab_id,
          };
        } else if (msg.action === 'switch') {
          state.session = {
            ...state.session,
            tabs: state.session.tabs.map((t) => ({ ...t, active: t.tab_id === msg.tab_id })),
            active_tab_id: msg.tab_id,
          };
        }
        reply({
          type: 'browser_tabs_result',
          request_id: msg.request_id,
          tabs: state.session.tabs,
          active_tab_id: state.session.active_tab_id,
        });
        break;
      case 'browser_navigate':
        state.navRequests.push(msg);
        if (msg.url && msg.url.includes('localonly')) {
          reply({
            type: 'browser_error',
            request_id: msg.request_id,
            code: 'cdp_not_local',
            message: 'CDP URL host is not loopback',
          });
          break;
        }
        if (msg.url && msg.url.includes('fail')) {
          reply({
            type: 'browser_error',
            request_id: msg.request_id,
            code: 'navigation_failed',
            message: 'navigation failed: net::ERR_FAILED',
          });
          break;
        }
        if (msg.url && msg.url.includes('hang')) break; // no reply: timeout test
        reply({
          type: 'browser_navigated',
          request_id: msg.request_id,
          tab_id: msg.tab_id || state.session.active_tab_id,
          action: msg.action,
          url: msg.url || 'https://example.com/docs',
          can_go_back: msg.action !== 'back',
          can_go_forward: msg.action === 'back',
        });
        break;
      case 'browser_input':
        state.inputRequests.push(msg);
        reply({ type: 'browser_input_result', request_id: msg.request_id, ok: true });
        break;
      case 'browser_quality': {
        state.qualityRequests.push(msg);
        const preset = msg.mode === 'auto' ? msg.preset || 'balanced' : msg.mode;
        const quality = { ...BROWSER_QUALITY_PRESETS[preset] };
        state.session = {
          ...state.session,
          quality_mode: msg.mode,
          quality_preset: preset,
          quality,
        };
        reply({
          type: 'browser_quality_result',
          request_id: msg.request_id,
          mode: msg.mode,
          preset,
          quality,
          auto: msg.mode === 'auto',
        });
        break;
      }
      case 'browser_screencast':
        state.screencastRequests.push(msg);
        state.session = { ...state.session, screencast: msg.enabled };
        reply({
          type: 'browser_screencast_result',
          request_id: msg.request_id,
          enabled: msg.enabled,
        });
        break;
      case 'browser_close':
        state.closeRequests.push(msg);
        state.session = {
          ...state.session,
          state: 'idle',
          attached: false,
          pid: null,
          cdp: null,
          tabs: [],
          active_tab_id: null,
          screencast: false,
          profile_mode: 'none',
        };
        reply({
          type: 'browser_closed',
          request_id: msg.request_id,
          closed: true,
          verified: true,
          mode: 'launched',
          pid: 4242,
          message: null,
        });
        break;
      case 'browser_relaunch':
        state.relaunchRequests.push(msg);
        state.session = browserSession({
          state: 'running',
          crashed_reason: null,
          crashed_message: null,
          crashed_at_ms: null,
          exit_code: null,
        });
        reply({ type: 'browser_relaunched', request_id: msg.request_id, session: state.session });
        break;
      default:
        break;
    }
  });
}

async function setup(initialSession = browserSession({ state: 'idle', tabs: [], active_tab_id: null })) {
  const db = openDb(':memory:');
  createUser(db, 'kabir', 'hunter2');
  let clock = 1_700_000_000_000;
  const panel = createPanel({
    db,
    heartbeatIntervalMs: 5000,
    offlineAfterMs: 30_000,
    browserRequestTimeoutMs: 80,
    now: () => clock,
  });
  const { port } = await panel.listen(0, '127.0.0.1');
  const base = `http://127.0.0.1:${port}`;
  const cookie = await login(base);
  const tok = createEnrolmentToken(db, { label: 'browser-test' });
  const enrolled = exchangeEnrolmentToken(
    db,
    tok.token,
    { name: 'Browser Box', hostname: 'box', os: 'linux', nodeVersion: '0.1.0' },
    { wsUrl: `ws://127.0.0.1:${port}/node/ws` }
  );
  assert.equal(enrolled.ok, true);
  const machineId = enrolled.machine.machine_id ?? enrolled.machine.id;
  const state = {
    node: null,
    session: initialSession,
    messages: [],
    statusRequests: [],
    detectRequests: [],
    launchRequests: [],
    attachRequests: [],
    tabsRequests: [],
    navRequests: [],
    inputRequests: [],
    qualityRequests: [],
    screencastRequests: [],
    closeRequests: [],
    relaunchRequests: [],
  };
  const connectNode = async () => {
    const ws = new WebSocket(enrolled.wsUrl, {
      headers: {
        'x-pilcrow-machine-id': machineId,
        authorization: `Bearer ${enrolled.machine.key}`,
      },
    });
    attachFakeBrowserNode(ws, state);
    await new Promise((resolve, reject) => {
      ws.once('open', resolve);
      ws.once('error', reject);
      ws.once('unexpected-response', (_req, res) =>
        reject(new Error(`upgrade failed: ${res.statusCode}`))
      );
    });
    return ws;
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
  const openViewer = (machine = machineId, withCookie = true) =>
    new Promise((resolve, reject) => {
      const ws = new WebSocket(
        `ws://127.0.0.1:${port}/browser/ws?machine_id=${machine}`,
        { headers: withCookie ? { cookie } : {} }
      );
      // Collect before open so an immediate initial status message is not missed.
      const messages = collect(ws);
      ws.once('open', () => resolve({ ws, messages }));
      ws.once('error', reject);
      ws.once('unexpected-response', (_req, res) =>
        reject(new Error(`upgrade failed: ${res.statusCode}`))
      );
    });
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
    request,
    openViewer,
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

test('browser API relay: detect, launch, locked-profile labels, tabs, navigation, input, quality, errors and offline', async () => {
  const ctx = await setup();
  let node = await ctx.connectNode();
  try {
    // Auth and machine checks.
    const unauth = await fetch(`${ctx.base}/api/browser/detect?machine_id=${ctx.machineId}`);
    assert.equal(unauth.status, 401);
    const unknown = await ctx.request('GET', '/api/browser/detect?machine_id=m_missing');
    assert.equal(unknown.status, 404);
    assert.equal((await unknown.json()).code, 'machine_not_found');

    // Initial status comes from the node.
    const status = await (await ctx.request('GET', `/api/browser/status?machine_id=${ctx.machineId}`)).json();
    assert.equal(status.node_online, true);
    assert.equal(status.stale, false);
    assert.equal(status.stale_reason, null);
    assert.equal(status.session.state, 'idle');
    assert.equal(status.session.audio, false);

    // Detection lists installed browsers + profiles + labelled fallback profile.
    const detect = await (await ctx.request('GET', `/api/browser/detect?machine_id=${ctx.machineId}`)).json();
    const brave = detect.browsers.find((b) => b.id === 'brave');
    assert.equal(brave.installed, true);
    const real = brave.profiles.find((p) => !p.is_fallback);
    assert.equal(real.locked, true);
    assert.equal(real.lock_pid, 4242);
    const fallback = brave.profiles.find((p) => p.is_fallback);
    assert.equal(fallback.is_fallback, true);
    assert.match(fallback.name, /not your real profile/);
    assert.equal(detect.browsers.find((b) => b.id === 'chrome').installed, false);

    // Locked profile without allow_fallback -> 409 profile_locked; node was asked, no fallback.
    const locked = await ctx.request('POST', '/api/browser/launch', {
      machine_id: ctx.machineId,
      browser_id: 'brave',
      profile_id: 'Locked',
    });
    assert.equal(locked.status, 409);
    assert.equal((await locked.json()).code, 'profile_locked');
    assert.equal(ctx.state.launchRequests.at(-1).allow_fallback, false);
    assert.equal(ctx.state.launchRequests.at(-1).profile_id, 'Locked');

    // Locked profile with allow_fallback -> labelled fallback, never silently real.
    const launchedRes = await ctx.request('POST', '/api/browser/launch', {
      machine_id: ctx.machineId,
      browser_id: 'brave',
      profile_id: 'Locked',
      allow_fallback: true,
      window_width: 1280,
      window_height: 720,
    });
    assert.equal(launchedRes.status, 200);
    const launched = await launchedRes.json();
    assert.equal(launched.type, 'browser_launched');
    assert.equal(launched.machine_id, ctx.machineId);
    assert.equal(launched.session.profile_mode, 'fallback');
    assert.equal(launched.session.requested_profile_id, 'Locked');
    assert.equal(launched.session.profile_locked, true);
    assert.match(launched.session.profile_note, /FALLBACK/);
    assert.match(launched.session.profile_note, /not signed in/);
    assert.match(launched.session.profile_path, /-pilcrow-fallback/);
    assert.equal(ctx.state.launchRequests.at(-1).allow_fallback, true);
    assert.equal(ctx.state.launchRequests.at(-1).window_width, 1280);
    // The panel cache keeps the fallback label; it never rewrites it to real.
    assert.equal(ctx.panel.browser.latest.get(ctx.machineId).session.profile_mode, 'fallback');
    const statusAfter = await (await ctx.request('GET', `/api/browser/status?machine_id=${ctx.machineId}`)).json();
    assert.equal(statusAfter.session.profile_mode, 'fallback');
    assert.equal(statusAfter.session.profile_note.includes('FALLBACK'), true);

    // Browser not installed -> honest 404.
    const edge = await ctx.request('POST', '/api/browser/launch', {
      machine_id: ctx.machineId,
      browser_id: 'edge',
    });
    assert.equal(edge.status, 404);
    assert.equal((await edge.json()).code, 'browser_not_installed');
    // Validation.
    const missingBrowser = await ctx.request('POST', '/api/browser/launch', {
      machine_id: ctx.machineId,
    });
    assert.equal(missingBrowser.status, 400);
    assert.equal((await missingBrowser.json()).code, 'invalid_request');
    const badHeadless = await ctx.request('POST', '/api/browser/launch', {
      machine_id: ctx.machineId,
      browser_id: 'brave',
      headless: 'yes',
    });
    assert.equal(badHeadless.status, 400);

    // Attach (locked-profile attach path) relay.
    const attachRes = await ctx.request('POST', '/api/browser/attach', {
      machine_id: ctx.machineId,
      port: 9222,
    });
    assert.equal(attachRes.status, 200);
    const attached = await attachRes.json();
    assert.equal(attached.session.state, 'attached');
    assert.equal(attached.session.profile_mode, 'real');
    assert.equal(attached.session.profile_locked, true);
    assert.equal(ctx.state.attachRequests.at(-1).port, 9222);
    const badPort = await ctx.request('POST', '/api/browser/attach', {
      machine_id: ctx.machineId,
      port: 70000,
    });
    assert.equal(badPort.status, 400);

    // Tabs relay: list, open, switch, close.
    const listRes = await ctx.request('POST', '/api/browser/tabs', {
      machine_id: ctx.machineId,
      action: 'list',
    });
    const list = await listRes.json();
    assert.equal(list.tabs.length, 2);
    assert.equal(list.active_tab_id, 'tab-1');
    const openRes = await ctx.request('POST', '/api/browser/tabs', {
      machine_id: ctx.machineId,
      action: 'open',
      url: 'https://example.com/new',
    });
    const opened = await openRes.json();
    assert.equal(opened.active_tab_id, 'tab-3');
    assert.equal(ctx.state.tabsRequests.at(-1).action, 'open');
    assert.equal(ctx.state.tabsRequests.at(-1).url, 'https://example.com/new');
    const switchRes = await ctx.request('POST', '/api/browser/tabs', {
      machine_id: ctx.machineId,
      action: 'switch',
      tab_id: 'tab-1',
    });
    assert.equal((await switchRes.json()).active_tab_id, 'tab-1');
    const closeTabRes = await ctx.request('POST', '/api/browser/tabs', {
      machine_id: ctx.machineId,
      action: 'close',
      tab_id: 'tab-3',
    });
    assert.equal((await closeTabRes.json()).tabs.length, 2);
    const missingTabId = await ctx.request('POST', '/api/browser/tabs', {
      machine_id: ctx.machineId,
      action: 'switch',
    });
    assert.equal(missingTabId.status, 400);
    const badAction = await ctx.request('POST', '/api/browser/tabs', {
      machine_id: ctx.machineId,
      action: 'explode',
    });
    assert.equal(badAction.status, 400);

    // Navigation relay: goto, back, reload; errors map honestly.
    const gotoRes = await ctx.request('POST', '/api/browser/navigate', {
      machine_id: ctx.machineId,
      action: 'goto',
      url: 'https://example.com/page',
      tab_id: 'tab-1',
    });
    assert.equal(gotoRes.status, 200);
    const goto = await gotoRes.json();
    assert.equal(goto.type, 'browser_navigated');
    assert.equal(goto.action, 'goto');
    assert.equal(goto.url, 'https://example.com/page');
    assert.equal(goto.tab_id, 'tab-1');
    assert.deepEqual(
      {
        action: ctx.state.navRequests.at(-1).action,
        url: ctx.state.navRequests.at(-1).url,
        tab_id: ctx.state.navRequests.at(-1).tab_id,
      },
      { action: 'goto', url: 'https://example.com/page', tab_id: 'tab-1' }
    );
    const backRes = await ctx.request('POST', '/api/browser/navigate', {
      machine_id: ctx.machineId,
      action: 'back',
    });
    assert.equal(backRes.status, 200);
    assert.equal((await backRes.json()).can_go_forward, true);
    const reloadRes = await ctx.request('POST', '/api/browser/navigate', {
      machine_id: ctx.machineId,
      action: 'reload',
    });
    assert.equal(reloadRes.status, 200);
    const noUrl = await ctx.request('POST', '/api/browser/navigate', {
      machine_id: ctx.machineId,
      action: 'goto',
    });
    assert.equal(noUrl.status, 400);
    const failNav = await ctx.request('POST', '/api/browser/navigate', {
      machine_id: ctx.machineId,
      action: 'goto',
      url: 'https://fail.example',
    });
    assert.equal(failNav.status, 502);
    assert.equal((await failNav.json()).code, 'navigation_failed');
    const nonLocal = await ctx.request('POST', '/api/browser/navigate', {
      machine_id: ctx.machineId,
      action: 'goto',
      url: 'https://localonly.example',
    });
    assert.equal(nonLocal.status, 403);
    assert.equal((await nonLocal.json()).code, 'cdp_not_local');
    // Node silence maps to 504 timeout (short test timeout configured).
    const hang = await ctx.request('POST', '/api/browser/navigate', {
      machine_id: ctx.machineId,
      action: 'goto',
      url: 'https://hang.example',
    });
    assert.equal(hang.status, 504);
    assert.equal((await hang.json()).code, 'timeout');

    // Input relay: event is forwarded unchanged for the node to encode.
    const inputRes = await ctx.request('POST', '/api/browser/input', {
      machine_id: ctx.machineId,
      tab_id: 'tab-1',
      event: { kind: 'click', x: 10, y: 20, button: 'left' },
    });
    assert.equal(inputRes.status, 200);
    assert.equal((await inputRes.json()).ok, true);
    assert.deepEqual(ctx.state.inputRequests.at(-1).event, {
      kind: 'click',
      x: 10,
      y: 20,
      button: 'left',
    });
    assert.equal(ctx.state.inputRequests.at(-1).tab_id, 'tab-1');
    const noEvent = await ctx.request('POST', '/api/browser/input', {
      machine_id: ctx.machineId,
    });
    assert.equal(noEvent.status, 400);

    // Quality modes.
    const smoothRes = await ctx.request('POST', '/api/browser/quality', {
      machine_id: ctx.machineId,
      mode: 'smooth',
    });
    const smooth = await smoothRes.json();
    assert.equal(smooth.preset, 'smooth');
    assert.equal(smooth.quality.fps, 30);
    assert.equal(smooth.quality.jpeg_quality, 55);
    assert.equal(smooth.auto, false);
    assert.equal(ctx.state.qualityRequests.at(-1).mode, 'smooth');
    const autoRes = await ctx.request('POST', '/api/browser/quality', {
      machine_id: ctx.machineId,
      mode: 'auto',
      preset: 'sharp',
    });
    const auto = await autoRes.json();
    assert.equal(auto.auto, true);
    assert.equal(auto.preset, 'sharp');
    assert.equal(ctx.state.qualityRequests.at(-1).preset, 'sharp');
    const badQuality = await ctx.request('POST', '/api/browser/quality', {
      machine_id: ctx.machineId,
      mode: 'ultra',
    });
    assert.equal(badQuality.status, 400);

    // Screencast start/stop relay.
    const scRes = await ctx.request('POST', '/api/browser/screencast', {
      machine_id: ctx.machineId,
      enabled: true,
    });
    assert.equal(scRes.status, 200);
    assert.equal((await scRes.json()).enabled, true);
    assert.equal(ctx.state.screencastRequests.at(-1).enabled, true);
    const badSc = await ctx.request('POST', '/api/browser/screencast', {
      machine_id: ctx.machineId,
      enabled: 'yes',
    });
    assert.equal(badSc.status, 400);

    // Node offline: cached session served with stale / node_online:false labels.
    node.close();
    await sleep(60);
    const off = await (
      await ctx.request('GET', `/api/browser/status?machine_id=${ctx.machineId}`)
    ).json();
    assert.equal(off.node_online, false);
    assert.equal(off.stale, true);
    assert.equal(off.stale_reason, 'machine_offline');
    assert.equal(off.session.state, 'attached');
    assert.ok(off.updated_at_ms);
    const offLaunch = await ctx.request('POST', '/api/browser/launch', {
      machine_id: ctx.machineId,
      browser_id: 'brave',
    });
    assert.equal(offLaunch.status, 503);
    assert.equal((await offLaunch.json()).code, 'machine_offline');
    const offTabs = await ctx.request('POST', '/api/browser/tabs', {
      machine_id: ctx.machineId,
      action: 'list',
    });
    assert.equal(offTabs.status, 503);

    // Reconnect: panel asks the node for status and the cache goes live again.
    const statusBefore = ctx.state.statusRequests.length;
    node = await ctx.connectNode();
    await waitFor(() => ctx.state.statusRequests.length > statusBefore);
    await sleep(30);
    const onlineAgain = await (
      await ctx.request('GET', `/api/browser/status?machine_id=${ctx.machineId}`)
    ).json();
    assert.equal(onlineAgain.node_online, true);
    assert.equal(onlineAgain.stale, false);
    assert.equal(onlineAgain.session.state, 'attached');

    // Relaunch relay after a crash state.
    ctx.state.session = browserSession({
      state: 'crashed',
      crashed_reason: 'browser_exited',
      crashed_message: 'browser process exited unexpectedly (exit code 139)',
      crashed_at_ms: 1_700_000_000_000,
      exit_code: 139,
    });
    const relaunchRes = await ctx.request('POST', '/api/browser/relaunch', {
      machine_id: ctx.machineId,
    });
    assert.equal(relaunchRes.status, 200);
    const relaunched = await relaunchRes.json();
    assert.equal(relaunched.type, 'browser_relaunched');
    assert.equal(relaunched.session.state, 'running');
    assert.equal(ctx.state.relaunchRequests.length, 1);

    // Explicit close relay + cached state becomes idle.
    const closeRes = await ctx.request('POST', '/api/browser/close', {
      machine_id: ctx.machineId,
    });
    assert.equal(closeRes.status, 200);
    const closed = await closeRes.json();
    assert.equal(closed.type, 'browser_closed');
    assert.equal(closed.closed, true);
    assert.equal(closed.verified, true);
    assert.equal(closed.mode, 'launched');
    const afterClose = ctx.panel.browser.latest.get(ctx.machineId).session;
    assert.equal(afterClose.state, 'idle');
    assert.equal(afterClose.screencast, false);

    // Panel still responds.
    const health = await fetch(`${ctx.base}/healthz`);
    assert.equal(health.status, 200);
  } finally {
    node.close();
    await ctx.cleanup();
  }
});

test('browser frames stream to viewer websocket; status pushes, crash, reconnect and relay stop', async () => {
  const ctx = await setup(browserSession({ state: 'running', screencast: false }));
  let node = await ctx.connectNode();
  let viewer = null;
  try {
    // Viewer websocket requires login and a known machine.
    await assert.rejects(ctx.openViewer(ctx.machineId, false), /401/);
    await assert.rejects(ctx.openViewer('m_missing', true), /404/);

    const before = ctx.state.screencastRequests.length;
    const opened = await ctx.openViewer();
    viewer = opened.ws;
    const frames = opened.messages;
    // Initial status message for the viewer.
    const initial = await waitFor(() => frames.find((m) => !m.binary && m.json.type === 'browser_status'));
    assert.equal(initial.json.machine_id, ctx.machineId);
    assert.equal(initial.json.node_online, true);
    assert.equal(initial.json.session.state, 'running');
    // Node is asked to start the screencast relay.
    await waitFor(() => ctx.state.screencastRequests.length > before);
    assert.equal(ctx.state.screencastRequests.at(-1).type, 'browser_screencast');
    assert.equal(ctx.state.screencastRequests.at(-1).enabled, true);

    // Node binary browser frame is relayed unchanged to the viewer.
    const jpeg1 = Buffer.from([0xff, 0xd8, 0x11, 0x22, 0xff, 0xd9]);
    const raw1 = encodeBrowserFrame({
      seq: 1,
      ts_ms: 1_700_000_000_123,
      width: 1280,
      height: 720,
      data: jpeg1,
    });
    ctx.state.node.send(raw1);
    const firstBinary = await waitFor(() => frames.find((m) => m.binary));
    assert.deepEqual(firstBinary.data, raw1);
    assert.equal(firstBinary.data.readUInt32BE(1), 1);
    assert.equal(firstBinary.data.subarray(17).toString('hex'), jpeg1.toString('hex'));

    // Terminal binary frames are not relayed to browser viewers; browser frames still are.
    const terminalFrame = Buffer.concat([
      Buffer.from([0x01, 0, 0, 0, 7]),
      Buffer.from('terminal-output'),
    ]);
    ctx.state.node.send(terminalFrame);
    const jpeg2 = Buffer.from([0xff, 0xd8, 0x33, 0xff, 0xd9]);
    const raw2 = encodeBrowserFrame({
      seq: 2,
      ts_ms: 1_700_000_000_456,
      width: 1280,
      height: 720,
      data: jpeg2,
    });
    ctx.state.node.send(raw2);
    await waitFor(() => frames.filter((m) => m.binary).length >= 2);
    const binaries = frames.filter((m) => m.binary);
    assert.equal(binaries.length, 2);
    assert.deepEqual(binaries[1].data, raw2);
    assert.equal(binaries.some((b) => b.data.equals(terminalFrame)), false);

    // Auto quality change push updates cache and reaches the viewer.
    const qBefore = frames.filter((m) => !m.binary && m.json.type === 'browser_quality_changed').length;
    ctx.state.node.send(
      JSON.stringify({
        type: 'browser_quality_changed',
        mode: 'auto',
        preset: 'smooth',
        quality: { ...BROWSER_QUALITY_PRESETS.smooth },
        reason: 'throughput_or_latency_high',
      })
    );
    await waitFor(
      () => frames.filter((m) => !m.binary && m.json.type === 'browser_quality_changed').length > qBefore
    );
    const changed = frames.find((m) => !m.binary && m.json.type === 'browser_quality_changed');
    assert.equal(changed.json.preset, 'smooth');
    assert.equal(changed.json.quality.fps, 30);
    const cachedAfterQuality = ctx.panel.browser.latest.get(ctx.machineId).session;
    assert.equal(cachedAfterQuality.quality_mode, 'auto');
    assert.equal(cachedAfterQuality.quality_preset, 'smooth');
    assert.equal(cachedAfterQuality.quality.fps, 30);

    // Crash push marks cached state crashed and notifies the viewer.
    const crashBefore = frames.filter((m) => !m.binary && m.json.type === 'browser_crashed').length;
    ctx.state.node.send(
      JSON.stringify({
        type: 'browser_crashed',
        reason: 'browser_exited',
        message: 'browser process exited unexpectedly (exit code 139)',
        exit_code: 139,
      })
    );
    await waitFor(
      () => frames.filter((m) => !m.binary && m.json.type === 'browser_crashed').length > crashBefore
    );
    const crash = frames.find((m) => !m.binary && m.json.type === 'browser_crashed');
    assert.equal(crash.json.reason, 'browser_exited');
    assert.equal(crash.json.exit_code, 139);
    const crashed = ctx.panel.browser.latest.get(ctx.machineId).session;
    assert.equal(crashed.state, 'crashed');
    assert.equal(crashed.crashed_reason, 'browser_exited');
    assert.equal(crashed.screencast, false);

    // Node disconnect: viewer gets a stale status; cached state is kept, not deleted.
    const staleBefore = frames.filter(
      (m) => !m.binary && m.json.type === 'browser_status' && m.json.node_online === false
    ).length;
    node.close();
    await waitFor(
      () =>
        frames.filter(
          (m) => !m.binary && m.json.type === 'browser_status' && m.json.node_online === false
        ).length > staleBefore
    );
    const stale = frames
      .filter((m) => !m.binary && m.json.type === 'browser_status' && m.json.node_online === false)
      .at(-1);
    assert.equal(stale.json.stale, true);
    assert.equal(stale.json.stale_reason, 'machine_offline');
    assert.equal(stale.json.session.state, 'crashed');
    const offStatus = await (
      await ctx.request('GET', `/api/browser/status?machine_id=${ctx.machineId}`)
    ).json();
    assert.equal(offStatus.node_online, false);
    assert.equal(offStatus.stale, true);
    assert.equal(offStatus.session.crashed_reason, 'browser_exited');

    // Reconnect while a viewer waits: panel refreshes status and resumes screencast.
    ctx.state.session = browserSession({ state: 'running', screencast: false });
    const statusBefore = ctx.state.statusRequests.length;
    const scBefore = ctx.state.screencastRequests.length;
    node = await ctx.connectNode();
    await waitFor(() => ctx.state.statusRequests.length > statusBefore);
    await waitFor(() => ctx.state.screencastRequests.length > scBefore);
    assert.equal(ctx.state.screencastRequests.at(-1).enabled, true);
    await waitFor(() =>
      frames.find(
        (m) => !m.binary && m.json.type === 'browser_status' && m.json.node_online === true && m.json.session?.state === 'running'
      )
    );
    const liveAgain = frames
      .filter(
        (m) => !m.binary && m.json.type === 'browser_status' && m.json.node_online === true && m.json.session?.state === 'running'
      )
      .at(-1);
    assert.equal(liveAgain.json.stale, false);
    assert.equal(liveAgain.json.stale_reason, null);

    // Closing the last viewer stops the relay; the browser is not closed.
    const closeReqBefore = ctx.state.closeRequests.length;
    viewer.close();
    await waitFor(() =>
      ctx.state.screencastRequests.some((m) => m.enabled === false && m.type === 'browser_screencast')
    );
    assert.equal(ctx.state.closeRequests.length, closeReqBefore, 'viewer close must not close the browser');
    viewer = null;
  } finally {
    if (viewer) viewer.close();
    node.close();
    await ctx.cleanup();
  }
});

test('browser frame relay drops frames for a backed-up viewer and never buffers', async () => {
  const hub = new BrowserHub({ now: () => 1_700_000_000_000 });
  try {
    const nodeWs = { readyState: 1, sent: [], send(s) { this.sent.push(s); } };
    hub.attachNode('m1', nodeWs);
    const slow = {
      readyState: 1,
      bufferedAmount: BROWSER_MAX_BUFFERED_BYTES + 1,
      sent: [],
      send() { this.sent.push('x'); },
    };
    const fast = {
      readyState: 1,
      bufferedAmount: 0,
      sent: [],
      send(buf, opts) { this.sent.push({ buf, opts }); },
    };
    hub.viewers.set(slow, { ws: slow, machineId: 'm1', framesSent: 0, framesDropped: 0 });
    hub.viewers.set(fast, { ws: fast, machineId: 'm1', framesSent: 0, framesDropped: 0 });

    const jpeg = Buffer.from([0xff, 0xd8, 0xff, 0xd9]);
    const raw = encodeBrowserFrame({
      seq: 7,
      ts_ms: 1_700_000_000_000,
      width: 1280,
      height: 720,
      data: jpeg,
    });
    assert.equal(hub.handleNodeBinary('m1', nodeWs, raw), true);
    assert.equal(slow.sent.length, 0, 'backed-up viewer drops the frame');
    assert.equal(hub.viewers.get(slow).framesDropped, 1);
    assert.equal(hub.viewers.get(slow).framesSent, 0);
    assert.equal(fast.sent.length, 1);
    assert.equal(fast.sent[0].opts.binary, true);
    assert.deepEqual(Buffer.from(fast.sent[0].buf), raw);
    assert.equal(hub.viewers.get(fast).framesSent, 1);

    // Frames from an unknown node socket are ignored.
    const otherNode = { readyState: 1 };
    assert.equal(hub.handleNodeBinary('m1', otherNode, raw), false);
    assert.equal(fast.sent.length, 1);

    // Terminal binary frames are not consumed by the browser relay.
    const terminalFrame = Buffer.from([0x01, 0, 0, 0, 1, 65]);
    assert.equal(hub.handleNodeBinary('m1', nodeWs, terminalFrame), false);
    // Malformed browser frame is consumed and never relayed.
    assert.equal(hub.handleNodeBinary('m1', nodeWs, Buffer.from([FRAME_BROWSER, 1, 2])), true);
    assert.equal(fast.sent.length, 1);
  } finally {
    hub.closeAll();
  }
});
