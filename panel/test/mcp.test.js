import test from 'node:test';
import assert from 'node:assert/strict';
import { WebSocket } from 'ws';
import { openDb } from '../src/db.js';
import { createUser } from '../src/auth.js';
import { createPanel } from '../src/server.js';
import { createEnrolmentToken, exchangeEnrolmentToken } from '../src/tokens.js';
import { WORK_SESSION_TTL_MS, AUDIT_MAX_ROWS } from '../src/work-sessions.js';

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

function idleBrowserSession() {
  return {
    state: 'idle',
    browser_id: null,
    browser_name: null,
    profile_id: null,
    profile_name: null,
    profile_path: null,
    profile_mode: 'none',
    profile_note: null,
    requested_profile_id: null,
    profile_locked: false,
    display: 'none',
    display_note: null,
    attached: false,
    pid: null,
    cdp: null,
    quality_mode: 'balanced',
    quality_preset: 'balanced',
    quality: { fps: 20, max_width: 1920, max_height: 1080, jpeg_quality: 72 },
    audio: false,
    tabs: [],
    active_tab_id: null,
    screencast: false,
  };
}

const FAKE_SCREENSHOT_B64 = Buffer.from('fake-jpeg-bytes').toString('base64');

function attachFakeNode(ws, state) {
  state.node = ws;
  const reply = (obj) => ws.send(JSON.stringify(obj));
  const replyBinary = (kind, sessionId, payload) => {
    const header = Buffer.alloc(5);
    header[0] = kind;
    header.writeUInt32BE(sessionId >>> 0, 1);
    ws.send(Buffer.concat([header, payload]), { binary: true });
  };
  const emitOutput = (sessionId, text) => replyBinary(0x01, sessionId, Buffer.from(text, 'utf8'));
  ws.on('message', (data, isBinary) => {
    if (isBinary) {
      const buf = Buffer.from(data);
      if (buf.length >= 5 && buf[0] === 0x02) {
        const sessionId = buf.readUInt32BE(1);
        const text = buf.subarray(5).toString('utf8');
        state.terminalInputs.push({ sessionId, text });
        const term = state.terminals.get(sessionId);
        if (term) {
          term.output += text;
          emitOutput(sessionId, text);
        }
      }
      return;
    }
    const msg = JSON.parse(data.toString('utf8'));
    state.messages.push(msg);
    const parentOf = (p) => p.slice(0, p.lastIndexOf('/')) || '/';
    const baseOf = (p) => p.slice(p.lastIndexOf('/') + 1);
    const fileError = (request_id, code, message, path) =>
      reply({ type: 'file_error', request_id, code, message, path });
    switch (msg.type) {
      case 'terminal_create': {
        const id = ++state.nextTerminalId;
        const info = {
          session_id: id,
          name: msg.name || 'shell',
          shell: msg.shell || 'bash',
          state: 'running',
          exit_code: null,
          cols: msg.cols,
          rows: msg.rows,
          created_at_ms: state.baseTime,
        };
        state.terminals.set(id, { info, output: '' });
        reply({ type: 'terminal_created', request_id: msg.request_id, session: info });
        break;
      }
      case 'terminal_attach': {
        const term = state.terminals.get(msg.session_id);
        if (!term) {
          reply({
            type: 'terminal_error',
            attach_id: msg.attach_id,
            session_id: msg.session_id,
            error: 'session_not_found',
          });
          break;
        }
        replyBinary(0x03, msg.session_id, Buffer.from(term.output, 'utf8'));
        reply({
          type: 'terminal_attached',
          session_id: msg.session_id,
          attach_id: msg.attach_id,
          state: term.info.state,
          exit_code: null,
          cols: term.info.cols,
          rows: term.info.rows,
        });
        break;
      }
      case 'terminal_detach':
        break;
      case 'terminal_scrollback': {
        const term = state.terminals.get(msg.session_id);
        if (!term) {
          reply({ type: 'terminal_error', session_id: msg.session_id, error: 'session_not_found' });
          break;
        }
        state.scrollbackRequests.push(msg);
        replyBinary(0x03, msg.session_id, Buffer.from(term.output, 'utf8'));
        break;
      }
      case 'terminal_close': {
        state.terminalCloseRequests.push(msg);
        if (!state.terminals.has(msg.session_id)) {
          reply({ type: 'terminal_error', session_id: msg.session_id, error: 'session_not_found' });
          break;
        }
        state.terminals.delete(msg.session_id);
        reply({ type: 'terminal_closed', session_id: msg.session_id });
        break;
      }
      case 'terminal_key': {
        state.terminalKeys.push(msg);
        const term = state.terminals.get(msg.session_id);
        if (!term) {
          reply({ type: 'terminal_error', session_id: msg.session_id, error: 'session_not_found' });
          break;
        }
        const norm = String(msg.key).trim().toLowerCase();
        let bytes = '';
        if (norm === 'ctrl+c') bytes = '\x03';
        else if (norm === 'enter') bytes = '\r';
        else bytes = `<${norm}>`;
        term.output += bytes;
        emitOutput(msg.session_id, bytes);
        break;
      }
      case 'terminal_resize':
        state.resizes.push(msg);
        break;
      case 'terminal_rename': {
        const term = state.terminals.get(msg.session_id);
        if (!term) {
          reply({
            type: 'terminal_error',
            request_id: msg.request_id,
            session_id: msg.session_id,
            error: 'session_not_found',
          });
          break;
        }
        term.info.name = msg.name;
        reply({
          type: 'terminal_renamed',
          request_id: msg.request_id,
          session_id: msg.session_id,
          name: msg.name,
        });
        break;
      }
      case 'terminal_list':
        reply({
          type: 'terminal_list_result',
          request_id: msg.request_id,
          sessions: [...state.terminals.values()].map((t) => t.info),
        });
        break;

      // ---- files ----
      case 'file_list': {
        state.fileRequests.push(msg);
        const offset = msg.offset || 0;
        const limit = msg.limit || 100;
        const entries = [];
        for (const f of state.folders) {
          if (f !== '/' && parentOf(f) === msg.path) {
            entries.push({ name: baseOf(f), path: f, size: 0, mtime_ms: state.baseTime, kind: 'dir', hidden: false, is_symlink: false });
          }
        }
        for (const [p, f] of state.files) {
          if (parentOf(p) === msg.path) {
            entries.push({
              name: baseOf(p),
              path: p,
              size: Buffer.byteLength(f.content, 'utf8'),
              mtime_ms: f.mtime,
              kind: 'file',
              hidden: false,
              is_symlink: false,
            });
          }
        }
        entries.sort((a, b) => a.name.localeCompare(b.name));
        const slice = entries.slice(offset, offset + limit);
        reply({
          type: 'file_list_result',
          request_id: msg.request_id,
          path: msg.path,
          entries: slice,
          offset,
          limit,
          total: entries.length,
          has_more: offset + limit < entries.length,
          truncated: false,
        });
        break;
      }
      case 'file_create': {
        state.fileRequests.push(msg);
        if (state.files.has(msg.path) || state.folders.has(msg.path)) {
          fileError(msg.request_id, 'already_exists', `already exists: ${msg.path}`, msg.path);
          break;
        }
        if (msg.kind === 'folder') state.folders.add(msg.path);
        else state.files.set(msg.path, { content: '', mtime: ++state.mtime });
        reply({ type: 'file_create_result', request_id: msg.request_id, path: msg.path, kind: msg.kind });
        break;
      }
      case 'file_read': {
        state.fileRequests.push(msg);
        const f = state.files.get(msg.path);
        if (!f) {
          fileError(msg.request_id, 'not_found', `file not found: ${msg.path}`, msg.path);
          break;
        }
        reply({
          type: 'file_read_result',
          request_id: msg.request_id,
          path: msg.path,
          content: f.content,
          mtime_ms: f.mtime,
          hash: `h${f.mtime}`,
          size: Buffer.byteLength(f.content, 'utf8'),
        });
        break;
      }
      case 'file_save': {
        state.fileRequests.push(msg);
        const mtime = ++state.mtime;
        state.files.set(msg.path, { content: msg.content, mtime });
        reply({
          type: 'file_save_result',
          request_id: msg.request_id,
          path: msg.path,
          mtime_ms: mtime,
          hash: `h${mtime}`,
          size: Buffer.byteLength(msg.content, 'utf8'),
        });
        break;
      }
      case 'file_stat': {
        state.fileRequests.push(msg);
        const f = state.files.get(msg.path);
        if (f) {
          reply({
            type: 'file_stat_result',
            request_id: msg.request_id,
            path: msg.path,
            size: Buffer.byteLength(f.content, 'utf8'),
            mtime_ms: f.mtime,
            kind: 'file',
            hidden: false,
            is_symlink: false,
          });
        } else if (state.folders.has(msg.path)) {
          reply({
            type: 'file_stat_result',
            request_id: msg.request_id,
            path: msg.path,
            size: 0,
            mtime_ms: state.baseTime,
            kind: 'dir',
            hidden: false,
            is_symlink: false,
          });
        } else {
          fileError(msg.request_id, 'not_found', `not found: ${msg.path}`, msg.path);
        }
        break;
      }
      case 'file_rename': {
        state.fileRequests.push(msg);
        const newPath = `${parentOf(msg.path)}/${msg.new_name}`;
        if (state.files.has(msg.path)) {
          const f = state.files.get(msg.path);
          state.files.delete(msg.path);
          state.files.set(newPath, f);
        } else if (!state.folders.has(msg.path)) {
          fileError(msg.request_id, 'not_found', `not found: ${msg.path}`, msg.path);
          break;
        }
        reply({
          type: 'file_rename_result',
          request_id: msg.request_id,
          path: msg.path,
          new_path: newPath,
        });
        break;
      }
      case 'file_move': {
        state.fileRequests.push(msg);
        if (!state.files.has(msg.src)) {
          fileError(msg.request_id, 'not_found', `not found: ${msg.src}`, msg.src);
          break;
        }
        state.files.set(msg.dest, state.files.get(msg.src));
        state.files.delete(msg.src);
        reply({
          type: 'file_move_result',
          request_id: msg.request_id,
          src: msg.src,
          dest: msg.dest,
        });
        break;
      }
      case 'file_copy': {
        state.fileRequests.push(msg);
        if (!state.files.has(msg.src)) {
          fileError(msg.request_id, 'not_found', `not found: ${msg.src}`, msg.src);
          break;
        }
        state.files.set(msg.dest, { ...state.files.get(msg.src) });
        reply({
          type: 'file_copy_result',
          request_id: msg.request_id,
          src: msg.src,
          dest: msg.dest,
          copied_files: 1,
          copied_dirs: 0,
        });
        break;
      }
      case 'file_delete': {
        state.fileRequests.push(msg);
        const existed = state.files.delete(msg.path) || state.folders.delete(msg.path);
        if (!existed) {
          fileError(msg.request_id, 'not_found', `not found: ${msg.path}`, msg.path);
          break;
        }
        reply({
          type: 'file_delete_result',
          request_id: msg.request_id,
          path: msg.path,
          deleted_count: 1,
          symlinks_not_followed: 0,
        });
        break;
      }

      // ---- browser ----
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
                  is_last_used: true,
                  locked: false,
                  lock_pid: null,
                  is_fallback: false,
                },
              ],
            },
          ],
        });
        break;
      case 'browser_status':
        reply({
          type: 'browser_status_result',
          request_id: msg.request_id,
          session: state.browserSession,
        });
        break;
      case 'browser_launch': {
        state.launchRequests.push(msg);
        state.browserSession = {
          ...idleBrowserSession(),
          state: 'running',
          browser_id: msg.browser_id,
          browser_name: 'Brave',
          profile_id: msg.profile_id || 'Default',
          profile_name: 'Personal',
          profile_path: '/home/k/.config/BraveSoftware/Brave-Browser/Default',
          profile_mode: 'real',
          display: 'headless',
          display_note: 'no display detected; headless',
          pid: 4242,
          cdp: { host: '127.0.0.1', port: 9222, loopback_only: true },
          tabs: [{ tab_id: 'tab-1', title: 'Example', url: 'https://example.com', active: true }],
          active_tab_id: 'tab-1',
        };
        reply({
          type: 'browser_launched',
          request_id: msg.request_id,
          session: state.browserSession,
        });
        break;
      }
      case 'browser_screenshot':
        state.screenshotRequests.push(msg);
        reply({
          type: 'browser_screenshot_result',
          request_id: msg.request_id,
          tab_id: msg.tab_id || state.browserSession.active_tab_id || 'tab-1',
          format: 'jpeg',
          data_b64: FAKE_SCREENSHOT_B64,
        });
        break;
      case 'browser_input':
        state.inputRequests.push(msg);
        reply({ type: 'browser_input_result', request_id: msg.request_id, ok: true });
        break;
      case 'browser_tabs': {
        state.tabsRequests.push(msg);
        if (msg.action === 'open') {
          const tab = { tab_id: `tab-${++state.nextTab}`, title: '', url: msg.url || 'about:blank', active: true };
          state.browserSession = {
            ...state.browserSession,
            tabs: [...state.browserSession.tabs.map((t) => ({ ...t, active: false })), tab],
            active_tab_id: tab.tab_id,
          };
        } else if (msg.action === 'switch') {
          state.browserSession = {
            ...state.browserSession,
            tabs: state.browserSession.tabs.map((t) => ({ ...t, active: t.tab_id === msg.tab_id })),
            active_tab_id: msg.tab_id,
          };
        } else if (msg.action === 'close') {
          state.browserSession = {
            ...state.browserSession,
            tabs: state.browserSession.tabs.filter((t) => t.tab_id !== msg.tab_id),
          };
        }
        reply({
          type: 'browser_tabs_result',
          request_id: msg.request_id,
          tabs: state.browserSession.tabs,
          active_tab_id: state.browserSession.active_tab_id,
        });
        break;
      }
      case 'browser_navigate':
        state.navRequests.push(msg);
        reply({
          type: 'browser_navigated',
          request_id: msg.request_id,
          tab_id: msg.tab_id || state.browserSession.active_tab_id || 'tab-1',
          action: msg.action,
          url: msg.url || 'https://example.com',
          can_go_back: true,
          can_go_forward: false,
        });
        break;
      case 'browser_close':
        state.browserCloseRequests.push(msg);
        state.browserSession = idleBrowserSession();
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
      default:
        break;
    }
  });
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

async function setup() {
  const db = openDb(':memory:');
  createUser(db, 'kabir', 'hunter2');
  let clock = 1_700_000_000_000;
  const panel = createPanel({
    db,
    heartbeatIntervalMs: 5000,
    offlineAfterMs: 30_000,
    sweepIntervalMs: 60_000,
    browserRequestTimeoutMs: 500,
    now: () => clock,
  });
  const { port } = await panel.listen(0, '127.0.0.1');
  const base = `http://127.0.0.1:${port}`;
  const cookie = await login(base);
  const tok = createEnrolmentToken(db, { label: 'mcp-test', now: clock });
  const enrolled = exchangeEnrolmentToken(
    db,
    tok.token,
    { name: 'Work Box', hostname: 'workbox', os: 'linux', nodeVersion: '0.1.0' },
    { wsUrl: `ws://127.0.0.1:${port}/node/ws`, now: clock }
  );
  assert.equal(enrolled.ok, true);
  const machineId = enrolled.machine.id;
  const state = {
    node: null,
    baseTime: clock,
    nextTerminalId: 0,
    nextTab: 1,
    mtime: 0,
    terminals: new Map(),
    folders: new Set(['/', '/work']),
    files: new Map(),
    browserSession: idleBrowserSession(),
    messages: [],
    terminalInputs: [],
    terminalKeys: [],
    terminalCloseRequests: [],
    scrollbackRequests: [],
    resizes: [],
    fileRequests: [],
    detectRequests: [],
    launchRequests: [],
    screenshotRequests: [],
    inputRequests: [],
    tabsRequests: [],
    navRequests: [],
    browserCloseRequests: [],
  };
  const connectNode = async () => {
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
  const request = async (method, pathname, body) => {
    const headers = { cookie };
    let payload;
    if (body !== undefined) {
      headers['content-type'] = 'application/json';
      payload = JSON.stringify(body);
    }
    return fetch(`${base}${pathname}`, { method, headers, body: payload });
  };
  const createAgent = async (agentName) => {
    const res = await request('POST', '/api/agent-tokens', { agent_name: agentName });
    assert.equal(res.status, 201);
    return res.json();
  };
  const rpc = async (token, method, params, id = 1) => {
    const res = await fetch(`${base}/mcp`, {
      method: 'POST',
      headers: {
        ...(token ? { authorization: `Bearer ${token}` } : {}),
        'content-type': 'application/json',
      },
      body: JSON.stringify({ jsonrpc: '2.0', id, method, params }),
    });
    const text = await res.text();
    return { status: res.status, body: text ? JSON.parse(text) : null };
  };
  const tool = async (token, name, args = {}) => {
    const { body } = await rpc(token, 'tools/call', { name, arguments: args }, 2);
    assert.ok(body?.result, `expected a tool result for ${name}: ${JSON.stringify(body)}`);
    return body.result;
  };
  const openTerminalViewer = () =>
    new Promise((resolve, reject) => {
      const ws = new WebSocket(`ws://127.0.0.1:${port}/terminal/ws?machine_id=${machineId}`, {
        headers: { cookie },
      });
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
    createAgent,
    rpc,
    tool,
    openTerminalViewer,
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

const sc = (result) => result.structuredContent;
const errOf = (result) => result.structuredContent?.error;

test('MCP protocol: auth, versioned tool schemas, create session with exact 14-day expiry and distinct ID errors', async () => {
  const ctx = await setup();
  await ctx.connectNode();
  try {
    // No token / bad token -> 401.
    assert.equal((await ctx.rpc(null, 'initialize', {})).status, 401);
    assert.equal((await ctx.rpc('pc_ag_bogus', 'initialize', {})).status, 401);

    const agent = await ctx.createAgent('muse');
    assert.match(agent.token, /^pc_ag_/);
    assert.equal(agent.agent_name, 'muse');

    // Initialize carries server info and schema version.
    const init = await ctx.rpc(agent.token, 'initialize', { protocolVersion: '2025-03-26' });
    assert.equal(init.status, 200);
    assert.equal(init.body.result.protocolVersion, '2025-03-26');
    assert.equal(init.body.result.serverInfo.name, 'pilcrow');
    assert.equal(init.body.result.serverInfo.schema_version, '1');
    assert.equal(init.body.result.capabilities.tools.listChanged, false);

    // Tool schemas are versioned; every tool except create_work_session requires session_id.
    const listed = await ctx.rpc(agent.token, 'tools/list', {});
    assert.equal(listed.body.result.schema_version, '1');
    const tools = listed.body.result.tools;
    assert.ok(tools.length >= 25);
    for (const t of tools) {
      assert.equal(t._meta.schema_version, '1', `${t.name} schema version`);
      assert.equal(t.inputSchema.type, 'object');
      if (t.name === 'create_work_session') continue;
      assert.ok(
        t.inputSchema.required.includes('session_id'),
        `${t.name} must require session_id`
      );
    }
    for (const name of [
      'list_machines', 'files_list', 'files_read', 'files_save', 'files_delete',
      'terminal_start', 'terminal_type', 'terminal_key', 'terminal_read_output',
      'browser_launch', 'browser_screenshot', 'browser_click', 'browser_tabs',
      'main_session_attach_request', 'main_session_attach_status',
    ]) {
      assert.ok(tools.some((t) => t.name === name), `tool ${name} present`);
    }

    // Notification gets 202 with no body.
    const notif = await fetch(`${ctx.base}/mcp`, {
      method: 'POST',
      headers: { authorization: `Bearer ${agent.token}`, 'content-type': 'application/json' },
      body: JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized' }),
    });
    assert.equal(notif.status, 202);

    // Create a session: ID + expiry exactly 14 days after creation.
    const created = await ctx.tool(agent.token, 'create_work_session', {});
    assert.equal(created.isError, undefined);
    const session = sc(created);
    assert.match(session.session_id, /^ws_/);
    assert.equal(session.ttl_days, 14);
    assert.equal(session.created_at, ctx.getClock());
    assert.equal(session.expires_at, ctx.getClock() + WORK_SESSION_TTL_MS);
    assert.equal(session.expires_at - session.created_at, 14 * 24 * 60 * 60 * 1000);

    // No ID -> session_id_missing; wrong ID -> session_id_invalid; another agent's ID -> session_id_invalid.
    const missing = await ctx.tool(agent.token, 'list_machines', {});
    assert.equal(missing.isError, true);
    assert.equal(errOf(missing), 'session_id_missing');
    const wrong = await ctx.tool(agent.token, 'list_machines', { session_id: 'ws_does_not_exist' });
    assert.equal(wrong.isError, true);
    assert.equal(errOf(wrong), 'session_id_invalid');
    const otherAgent = await ctx.createAgent('buffy');
    const otherSession = sc(await ctx.tool(otherAgent.token, 'create_work_session', {}));
    const crossed = await ctx.tool(agent.token, 'list_machines', { session_id: otherSession.session_id });
    assert.equal(crossed.isError, true);
    assert.equal(errOf(crossed), 'session_id_invalid');

    // Valid call lists the enrolled machine.
    const machines = sc(await ctx.tool(agent.token, 'list_machines', { session_id: session.session_id }));
    assert.equal(machines.machines.length, 1);
    assert.equal(machines.machines[0].machine_id, ctx.machineId);
    assert.equal(machines.machines[0].name, 'Work Box');
    assert.equal(machines.machines[0].online, true);

    // Panel API lists the active sessions (UI unbuilt, state exposed).
    const listedSessions = await (await ctx.request('GET', '/api/work-sessions?status=active')).json();
    assert.equal(listedSessions.ui_built, false);
    assert.equal(listedSessions.archived_retention_days, 90);
    assert.equal(listedSessions.work_sessions.length, 2);
    assert.ok(listedSessions.work_sessions.some((s) => s.session_id === session.session_id));

    // Expiry: 1 ms before the 14-day mark the session can still act.
    ctx.setClock(session.expires_at - 1);
    const stillValid = sc(await ctx.tool(agent.token, 'list_machines', { session_id: session.session_id }));
    assert.equal(stillValid.machines[0].online, true);

    // At the expiry mark it can no longer act: distinct session_expired error.
    ctx.setClock(session.expires_at);
    const expired = await ctx.tool(agent.token, 'list_machines', { session_id: session.session_id });
    assert.equal(expired.isError, true);
    assert.equal(errOf(expired), 'session_expired');
    const view = ctx.panel.workSessions.getView(session.session_id);
    assert.equal(view.archived, true);
    assert.equal(view.archive_reason, 'expired');
    assert.equal(view.status, 'expired');
    // A later call stays distinct and cannot renew.
    const again = await ctx.tool(agent.token, 'list_machines', { session_id: session.session_id });
    assert.equal(errOf(again), 'session_expired');

    // Manual archive: distinct session_archived error and read-only metadata.
    const s2 = sc(await ctx.tool(agent.token, 'create_work_session', {}));
    const archived = sc(await ctx.tool(agent.token, 'archive_work_session', { session_id: s2.session_id }));
    assert.equal(archived.cleanup_verified, true);
    const afterArchive = await ctx.tool(agent.token, 'list_machines', { session_id: s2.session_id });
    assert.equal(afterArchive.isError, true);
    assert.equal(errOf(afterArchive), 'session_archived');
    assert.equal(archived.session.status, 'archived');

    // Archived metadata is retained 90 days, then pruned by sweep.
    ctx.advanceClock(90 * 24 * 60 * 60 * 1000 + 1);
    const sweep = await ctx.panel.workSessions.sweep();
    assert.ok(sweep.pruned >= 1);
    assert.equal(ctx.panel.workSessions.getView(s2.session_id), null);
    // Audit log survives pruning (read the hub directly: the panel login cookie
    // expired when the clock advanced past its 7-day TTL).
    const auditRows = ctx.panel.workSessions.listAudit({ limit: 20 });
    assert.ok(auditRows.length > 0);
  } finally {
    await ctx.cleanup();
  }
});

test('agent e2e: list machines, file CRUD, terminal type + Ctrl+C + read output, browser launch + screenshot + CDP click; offline + isolation', async () => {
  const ctx = await setup();
  const node = await ctx.connectNode();
  try {
    const agentA = await ctx.createAgent('muse');
    const agentB = await ctx.createAgent('other-agent');
    const sessionA = sc(await ctx.tool(agentA.token, 'create_work_session', {}));
    const sidA = sessionA.session_id;
    const addrA = { session_id: sidA };

    // 1. List machines.
    const machines = sc(await ctx.tool(agentA.token, 'list_machines', addrA));
    assert.equal(machines.machines[0].name, 'Work Box');
    assert.equal(machines.machines[0].online, true);

    // 2. File CRUD on the machine (all through the feature 03 FileHub).
    const mkdir = sc(
      await ctx.tool(agentA.token, 'files_create', {
        ...addrA,
        machine_id: ctx.machineId,
        path: '/work/dir',
        kind: 'folder',
      })
    );
    assert.equal(mkdir.kind, 'folder');
    const created = sc(
      await ctx.tool(agentA.token, 'files_create', {
        ...addrA,
        machine_id: ctx.machineId,
        path: '/work/hello.txt',
        kind: 'file',
      })
    );
    assert.equal(created.path, '/work/hello.txt');
    const saved = sc(
      await ctx.tool(agentA.token, 'files_save', {
        ...addrA,
        machine_id: ctx.machineId,
        path: '/work/hello.txt',
        content: 'hello pilcrow',
      })
    );
    assert.equal(saved.size, 13);
    const read = sc(
      await ctx.tool(agentA.token, 'files_read', {
        ...addrA,
        machine_id: ctx.machineId,
        path: '/work/hello.txt',
      })
    );
    assert.equal(read.content, 'hello pilcrow');
    const stat = sc(
      await ctx.tool(agentA.token, 'files_stat', {
        ...addrA,
        machine_id: ctx.machineId,
        path: '/work/hello.txt',
      })
    );
    assert.equal(stat.kind, 'file');
    const list = sc(
      await ctx.tool(agentA.token, 'files_list', {
        ...addrA,
        machine_id: ctx.machineId,
        path: '/work',
      })
    );
    assert.deepEqual(list.entries.map((e) => e.name), ['dir', 'hello.txt']);
    const renamed = sc(
      await ctx.tool(agentA.token, 'files_rename', {
        ...addrA,
        machine_id: ctx.machineId,
        path: '/work/hello.txt',
        new_name: 'renamed.txt',
      })
    );
    assert.equal(renamed.new_path, '/work/renamed.txt');
    const copied = sc(
      await ctx.tool(agentA.token, 'files_copy', {
        ...addrA,
        machine_id: ctx.machineId,
        src: '/work/renamed.txt',
        dest: '/work/dir/copy.txt',
      })
    );
    assert.equal(copied.copied_files, 1);
    const moved = sc(
      await ctx.tool(agentA.token, 'files_move', {
        ...addrA,
        machine_id: ctx.machineId,
        src: '/work/renamed.txt',
        dest: '/work/dir/moved.txt',
      })
    );
    assert.equal(moved.dest, '/work/dir/moved.txt');
    const noConfirm = await ctx.tool(agentA.token, 'files_delete', {
      ...addrA,
      machine_id: ctx.machineId,
      path: '/work/dir/copy.txt',
      confirm: false,
    });
    assert.equal(noConfirm.isError, true);
    assert.equal(errOf(noConfirm), 'confirmation_required');
    const deleted = sc(
      await ctx.tool(agentA.token, 'files_delete', {
        ...addrA,
        machine_id: ctx.machineId,
        path: '/work/dir/copy.txt',
        confirm: true,
      })
    );
    assert.equal(deleted.deleted_count, 1);
    assert.equal(ctx.state.files.has('/work/dir/copy.txt'), false);
    assert.ok(ctx.state.fileRequests.length >= 10, 'node handled file requests through FileHub');

    // 3. Terminal: start, type a command, Ctrl+C, read output.
    const started = sc(
      await ctx.tool(agentA.token, 'terminal_start', {
        ...addrA,
        machine_id: ctx.machineId,
        name: 'agent-shell',
        cols: 100,
        rows: 30,
      })
    );
    const terminalId = started.terminal_id;
    assert.equal(started.terminal.name, 'agent-shell');
    const typed = sc(
      await ctx.tool(agentA.token, 'terminal_type', {
        ...addrA,
        machine_id: ctx.machineId,
        terminal_id: terminalId,
        text: 'sleep 100\n',
      })
    );
    assert.equal(typed.bytes, 10);
    assert.deepEqual(ctx.state.terminalInputs.at(-1), { sessionId: terminalId, text: 'sleep 100\n' });
    const key = sc(
      await ctx.tool(agentA.token, 'terminal_key', {
        ...addrA,
        machine_id: ctx.machineId,
        terminal_id: terminalId,
        key: 'ctrl+c',
      })
    );
    assert.equal(key.key, 'ctrl+c');
    assert.equal(ctx.state.terminalKeys.at(-1).key, 'ctrl+c');
    assert.equal(ctx.state.terminalKeys.at(-1).session_id, terminalId);
    const badKey = await ctx.tool(agentA.token, 'terminal_key', {
      ...addrA,
      machine_id: ctx.machineId,
      terminal_id: terminalId,
      key: 'not-a-key',
    });
    assert.equal(badKey.isError, true);
    assert.equal(errOf(badKey), 'invalid_key');
    const output = sc(
      await ctx.tool(agentA.token, 'terminal_read_output', {
        ...addrA,
        machine_id: ctx.machineId,
        terminal_id: terminalId,
      })
    );
    assert.match(output.output, /sleep 100/);
    assert.ok(output.output.includes('\u0003'), 'Ctrl+C byte is in the terminal output');
    assert.ok(ctx.state.scrollbackRequests.length >= 1, 'read via feature 02 terminal scrollback');

    // 4. Browser: detect, launch, screenshot, CDP click, navigate, tabs, close.
    const detected = sc(
      await ctx.tool(agentA.token, 'browser_detect', { ...addrA, machine_id: ctx.machineId })
    );
    assert.equal(detected.browsers[0].id, 'brave');
    const launched = sc(
      await ctx.tool(agentA.token, 'browser_launch', {
        ...addrA,
        machine_id: ctx.machineId,
        browser_id: 'brave',
        window_width: 1280,
        window_height: 720,
      })
    );
    assert.equal(launched.session.state, 'running');
    assert.equal(launched.session.audio, false);
    assert.equal(ctx.state.launchRequests.at(-1).window_width, 1280);

    const shot = await ctx.tool(agentA.token, 'browser_screenshot', {
      ...addrA,
      machine_id: ctx.machineId,
    });
    assert.equal(shot.isError, undefined);
    const image = shot.content.find((c) => c.type === 'image');
    assert.ok(image, 'screenshot returns an MCP image content block');
    assert.equal(image.mimeType, 'image/jpeg');
    assert.equal(image.data, FAKE_SCREENSHOT_B64);
    assert.equal(sc(shot).bytes, Buffer.from('fake-jpeg-bytes').length);
    assert.equal(sc(shot).tab_id, 'tab-1');
    // Fake CDP/node, no real browser binary here: label honestly in the result.
    assert.ok(ctx.state.screenshotRequests.length >= 1);

    const clicked = sc(
      await ctx.tool(agentA.token, 'browser_click', {
        ...addrA,
        machine_id: ctx.machineId,
        x: 50,
        y: 60,
        button: 'left',
        click_count: 1,
      })
    );
    assert.equal(clicked.action, 'click');
    assert.deepEqual(ctx.state.inputRequests.at(-1).event, {
      kind: 'click',
      x: 50,
      y: 60,
      button: 'left',
      click_count: 1,
      modifiers: [],
    });
    await ctx.tool(agentA.token, 'browser_type', {
      ...addrA,
      machine_id: ctx.machineId,
      text: 'hello',
    });
    await ctx.tool(agentA.token, 'browser_key', {
      ...addrA,
      machine_id: ctx.machineId,
      key: 'Enter',
    });
    const nav = sc(
      await ctx.tool(agentA.token, 'browser_navigate', {
        ...addrA,
        machine_id: ctx.machineId,
        action: 'goto',
        url: 'https://example.com/page',
      })
    );
    assert.equal(nav.url, 'https://example.com/page');
    const tabs = sc(
      await ctx.tool(agentA.token, 'browser_tabs', {
        ...addrA,
        machine_id: ctx.machineId,
        action: 'open',
        url: 'https://example.com/new',
      })
    );
    assert.equal(tabs.tabs.length, 2);
    const status = sc(
      await ctx.tool(agentA.token, 'browser_status', { ...addrA, machine_id: ctx.machineId })
    );
    assert.equal(status.session.state, 'running');

    // 5. Cross-session isolation: agent B cannot touch A's terminal or browser.
    const sidB = sc(await ctx.tool(agentB.token, 'create_work_session', {})).session_id;
    const addrB = { session_id: sidB };
    const bList = sc(await ctx.tool(agentB.token, 'terminal_list', addrB));
    assert.equal(bList.terminals.length, 0, 'session B sees only its own terminals');
    const bType = await ctx.tool(agentB.token, 'terminal_type', {
      ...addrB,
      machine_id: ctx.machineId,
      terminal_id: terminalId,
      text: 'echo leak\n',
    });
    assert.equal(bType.isError, true);
    assert.equal(errOf(bType), 'terminal_not_in_session');
    const bRead = await ctx.tool(agentB.token, 'terminal_read_output', {
      ...addrB,
      machine_id: ctx.machineId,
      terminal_id: terminalId,
    });
    assert.equal(errOf(bRead), 'terminal_not_in_session');
    const bClick = await ctx.tool(agentB.token, 'browser_click', {
      ...addrB,
      machine_id: ctx.machineId,
      x: 1,
      y: 2,
    });
    assert.equal(bClick.isError, true);
    assert.match(errOf(bClick), /browser_not_in_session/);
    const bShot = await ctx.tool(agentB.token, 'browser_screenshot', {
      ...addrB,
      machine_id: ctx.machineId,
    });
    assert.equal(errOf(bShot), 'browser_not_in_session');
    const bLaunch = await ctx.tool(agentB.token, 'browser_launch', {
      ...addrB,
      machine_id: ctx.machineId,
      browser_id: 'brave',
    });
    assert.equal(bLaunch.isError, true);
    assert.equal(errOf(bLaunch), 'browser_not_in_session');
    assert.equal(ctx.state.terminalInputs.some((i) => i.text === 'echo leak\n'), false);

    // 6. Machine offline: tool error names the machine; session stays active.
    node.close();
    await waitFor(() => !ctx.panel.terminals.isOnline(ctx.machineId));
    const offlineFiles = await ctx.tool(agentB.token, 'files_stat', {
      ...addrB,
      machine_id: ctx.machineId,
      path: '/work/dir/moved.txt',
    });
    assert.equal(offlineFiles.isError, true);
    assert.equal(errOf(offlineFiles), 'machine_offline');
    assert.match(sc(offlineFiles).message, /Work Box/);
    assert.match(sc(offlineFiles).message, new RegExp(ctx.machineId));
    const offlineTerm = await ctx.tool(agentB.token, 'terminal_type', {
      ...addrB,
      machine_id: ctx.machineId,
      terminal_id: 999,
      text: 'x',
    });
    assert.equal(errOf(offlineTerm), 'machine_offline');
    assert.match(sc(offlineTerm).message, /Work Box/);
    const bView = sc(await ctx.tool(agentB.token, 'get_work_session', addrB));
    assert.equal(bView.status, 'active', 'machine offline does not affect the session');
    const machinesOffline = sc(await ctx.tool(agentB.token, 'list_machines', addrB));
    assert.equal(machinesOffline.machines[0].online, false);

    // 7. Session B can still archive itself; its cleanup reports honestly (nothing owned).
    const bid = sc(await ctx.tool(agentB.token, 'archive_work_session', addrB));
    assert.equal(bid.cleanup_verified, true);

    // 8. Reconnect the node: agent A's session/terminal/browser persisted.
    const node2 = await ctx.connectNode();
    await ctx.panel.workSessions.cleanupForMachine(ctx.machineId);
    assert.ok(ctx.panel.terminals.isOnline(ctx.machineId));
    const persisted = sc(await ctx.tool(agentA.token, 'terminal_list', addrA));
    assert.equal(persisted.terminals.length, 1);
    assert.equal(persisted.terminals[0].terminal_id, terminalId);
    const stillOwned = sc(await ctx.tool(agentA.token, 'browser_status', { ...addrA, machine_id: ctx.machineId }));
    assert.equal(stillOwned.session.state, 'running');

    // 9. Agent archives its own session: terminals and browser close, verified.
    const archived = sc(await ctx.tool(agentA.token, 'archive_work_session', addrA));
    assert.equal(archived.cleanup_verified, true);
    assert.equal(archived.cleanup.length, 2);
    assert.ok(archived.cleanup.every((c) => c.closed === true && c.verified === true));
    assert.equal(ctx.state.terminals.has(terminalId), false, 'node terminal is gone');
    assert.ok(ctx.state.terminalCloseRequests.some((r) => r.session_id === terminalId));
    assert.equal(ctx.state.browserSession.state, 'idle', 'browser closed');
    assert.ok(ctx.state.browserCloseRequests.length >= 1);
    const after = await ctx.tool(agentA.token, 'terminal_type', {
      ...addrA,
      machine_id: ctx.machineId,
      terminal_id: terminalId,
      text: 'x',
    });
    assert.equal(errOf(after), 'session_archived');
    node2.close();
  } finally {
    await ctx.cleanup();
  }
});

test('main-session attach: denied without approval, approved shares live terminal + tab, detach revokes fast, main untouched', async () => {
  const ctx = await setup();
  await ctx.connectNode();
  try {
    const agent = await ctx.createAgent('muse');
    const sid = sc(await ctx.tool(agent.token, 'create_work_session', {})).session_id;
    const addr = { session_id: sid };

    // --- The user's live terminal and browser (main session, not owned by any work session).
    const viewer = await ctx.openTerminalViewer();
    viewer.ws.send(JSON.stringify({ type: 'terminal_create', request_id: 'u1', name: 'user-shell', cols: 120, rows: 30 }));
    const createdMsg = await waitFor(() =>
      viewer.messages.find((m) => !m.binary && m.json.type === 'terminal_created')
    );
    const userTerminalId = createdMsg.json.session.session_id;
    viewer.ws.send(JSON.stringify({ type: 'terminal_attach', session_id: userTerminalId }));
    await waitFor(() =>
      viewer.messages.find((m) => !m.binary && m.json.type === 'terminal_attached')
    );
    const userLaunch = await ctx.request('POST', '/api/browser/launch', {
      machine_id: ctx.machineId,
      browser_id: 'brave',
    });
    assert.equal(userLaunch.status, 200);
    assert.equal(ctx.panel.workSessions.browserOwner(ctx.machineId), null, 'user browser is main-session owned');

    // --- No attach request: main target is denied and logged.
    const noAttach = await ctx.tool(agent.token, 'terminal_list', { ...addr, target: 'main' });
    assert.equal(noAttach.isError, true);
    assert.equal(errOf(noAttach), 'main_attach_denied');
    const pendingReq = sc(await ctx.tool(agent.token, 'main_session_attach_request', { ...addr, reason: 'inspect build' }));
    assert.match(pendingReq.attach_id, /^ma_/);
    assert.equal(pendingReq.status, 'pending');

    // --- Pending attach (not yet approved) is still denied distinctly and logged.
    const pendingUse = await ctx.tool(agent.token, 'terminal_list', {
      ...addr,
      target: 'main',
      main_attach_id: pendingReq.attach_id,
    });
    assert.equal(pendingUse.isError, true);
    assert.equal(errOf(pendingUse), 'main_attach_pending');
    const bogusAttach = await ctx.tool(agent.token, 'terminal_list', {
      ...addr,
      target: 'main',
      main_attach_id: 'ma_bogus',
    });
    assert.equal(errOf(bogusAttach), 'main_attach_denied');
    assert.equal(ctx.state.terminalInputs.some((i) => i.sessionId === userTerminalId), false);

    // --- Panel state for the future indicator: pending shown, no agent attached yet.
    let indicator = await (await ctx.request('GET', '/api/main-session/state')).json();
    assert.equal(indicator.ui_built, false);
    assert.equal(indicator.detach_guarantee_seconds, 5);
    assert.equal(indicator.agent_attached, false);
    assert.equal(indicator.pending_requests.length, 1);
    assert.equal(indicator.pending_requests[0].agent_name, 'muse');
    assert.equal(indicator.attached_agents.length, 0);
    const pendingList = await (await ctx.request('GET', '/api/main-session/attach-requests?status=pending')).json();
    assert.equal(pendingList.requests.length, 1);

    // --- The agent cannot end or close main-session resources.
    const endDenied = await ctx.tool(agent.token, 'terminal_end', {
      ...addr,
      machine_id: ctx.machineId,
      terminal_id: userTerminalId,
      target: 'main',
      main_attach_id: pendingReq.attach_id,
    });
    assert.equal(endDenied.isError, true);
    assert.equal(errOf(endDenied), 'main_attach_pending');

    // --- Explicit per-attach approval by the user.
    const approvedRes = await ctx.request(
      'POST',
      `/api/main-session/attach-requests/${pendingReq.attach_id}/approve`
    );
    assert.equal(approvedRes.status, 200);
    const approved = await approvedRes.json();
    assert.equal(approved.status, 'approved');
    indicator = await (await ctx.request('GET', '/api/main-session/state')).json();
    assert.equal(indicator.agent_attached, true);
    assert.equal(indicator.attached_agents.length, 1);
    assert.equal(indicator.attached_agents[0].attach_id, pendingReq.attach_id);
    assert.equal(indicator.attached_agents[0].agent_name, 'muse');

    const mainCtx = { ...addr, target: 'main', main_attach_id: pendingReq.attach_id };

    // --- Shared live terminal: agent list sees the user's terminal, agent input reaches the same PTY,
    //     and the user's attached viewer sees the output in the same terminal.
    const mainTerminals = sc(await ctx.tool(agent.token, 'terminal_list', mainCtx));
    assert.equal(mainTerminals.target, 'main');
    assert.ok(mainTerminals.terminals.some((t) => t.terminal_id === userTerminalId));
    const typedMain = sc(
      await ctx.tool(agent.token, 'terminal_type', {
        ...mainCtx,
        machine_id: ctx.machineId,
        terminal_id: userTerminalId,
        text: 'echo from-agent\n',
      })
    );
    assert.equal(typedMain.ok, true);
    assert.deepEqual(ctx.state.terminalInputs.at(-1), {
      sessionId: userTerminalId,
      text: 'echo from-agent\n',
    });
    const userOutput = await waitFor(() =>
      viewer.messages.find(
        (m) => m.binary && m.data[0] === 0x01 && m.data.subarray(5).toString('utf8') === 'echo from-agent\n'
      )
    );
    assert.ok(userOutput, 'user terminal socket received the same output from the shared terminal');
    const mainOut = sc(
      await ctx.tool(agent.token, 'terminal_read_output', {
        ...mainCtx,
        machine_id: ctx.machineId,
        terminal_id: userTerminalId,
      })
    );
    assert.match(mainOut.output, /echo from-agent/);
    // Agent cannot end the user's main-session terminal.
    const mainEnd = await ctx.tool(agent.token, 'terminal_end', {
      ...mainCtx,
      machine_id: ctx.machineId,
      terminal_id: userTerminalId,
    });
    assert.equal(mainEnd.isError, true);
    assert.equal(errOf(mainEnd), 'invalid_request');

    // --- Shared live tab: agent sees and controls the user's browser tabs.
    const mainTabs = sc(
      await ctx.tool(agent.token, 'browser_tabs', { ...mainCtx, machine_id: ctx.machineId, action: 'list' })
    );
    assert.equal(mainTabs.tabs.length, 1);
    assert.equal(mainTabs.tabs[0].tab_id, 'tab-1');
    await ctx.tool(agent.token, 'browser_click', {
      ...mainCtx,
      machine_id: ctx.machineId,
      x: 10,
      y: 20,
    });
    assert.equal(ctx.state.inputRequests.at(-1).event.kind, 'click');
    const mainShot = sc(
      await ctx.tool(agent.token, 'browser_screenshot', { ...mainCtx, machine_id: ctx.machineId })
    );
    assert.equal(mainShot.format, 'jpeg');
    const mainClose = await ctx.tool(agent.token, 'browser_close', { ...mainCtx, machine_id: ctx.machineId });
    assert.equal(mainClose.isError, true);
    assert.equal(errOf(mainClose), 'invalid_request');

    // --- A main-session terminal cannot leak a work session's terminal: create one owned by the session.
    const ownTerm = sc(
      await ctx.tool(agent.token, 'terminal_start', { ...addr, machine_id: ctx.machineId, name: 'agent-only' })
    );
    const mainTermList = sc(await ctx.tool(agent.token, 'terminal_list', mainCtx));
    assert.equal(
      mainTermList.terminals.some((t) => t.terminal_id === ownTerm.terminal_id),
      false,
      'main attach does not expose work-session terminals'
    );
    const mainTouchOwn = await ctx.tool(agent.token, 'terminal_type', {
      ...mainCtx,
      machine_id: ctx.machineId,
      terminal_id: ownTerm.terminal_id,
      text: 'x',
    });
    assert.equal(mainTouchOwn.isError, true);
    assert.equal(errOf(mainTouchOwn), 'terminal_not_in_session');

    // --- User detaches: revoked immediately (well within 5 s), next call denied and logged.
    const detachStart = Date.now();
    const detachedRes = await ctx.request(
      'POST',
      `/api/main-session/attach-requests/${pendingReq.attach_id}/detach`
    );
    assert.equal(detachedRes.status, 200);
    assert.equal((await detachedRes.json()).status, 'detached');
    const revoked = await ctx.tool(agent.token, 'terminal_type', {
      ...mainCtx,
      machine_id: ctx.machineId,
      terminal_id: userTerminalId,
      text: 'after-detach\n',
    });
    const detachMs = Date.now() - detachStart;
    assert.ok(detachMs <= 5000, `detach revoked in ${detachMs}ms (must be <= 5000ms)`);
    assert.equal(revoked.isError, true);
    assert.equal(errOf(revoked), 'main_attach_denied');
    assert.equal(ctx.state.terminalInputs.some((i) => i.text === 'after-detach\n'), false);

    // --- Main session is unaffected by detach: user's terminal and browser stay alive.
    assert.equal(ctx.state.terminals.has(userTerminalId), true);
    assert.equal(ctx.state.browserSession.state, 'running');
    assert.equal(
      ctx.state.terminalCloseRequests.some((r) => r.session_id === userTerminalId),
      false
    );
    assert.equal(ctx.state.browserCloseRequests.some((r) => r.mode === 'main'), false);
    // The user's terminal still receives output.
    viewer.ws.send(Buffer.concat([Buffer.from([0x02, 0, 0, 0, userTerminalId]), Buffer.from('still-live\n')]));
    await waitFor(() =>
      viewer.messages.find(
        (m) => m.binary && m.data[0] === 0x01 && m.data.subarray(5).toString('utf8') === 'still-live\n'
      )
    );
    indicator = await (await ctx.request('GET', '/api/main-session/state')).json();
    assert.equal(indicator.agent_attached, false);
    assert.equal(indicator.attached_agents.length, 0);

    // --- A second request must be approved again (per-attach approval, no standing grant).
    const second = sc(await ctx.tool(agent.token, 'main_session_attach_request', { ...addr }));
    const secondUse = await ctx.tool(agent.token, 'terminal_list', {
      ...addr,
      target: 'main',
      main_attach_id: second.attach_id,
    });
    assert.equal(errOf(secondUse), 'main_attach_pending');
    // Deny path.
    const deniedRes = await ctx.request(
      'POST',
      `/api/main-session/attach-requests/${second.attach_id}/deny`
    );
    assert.equal((await deniedRes.json()).status, 'denied');
    const deniedUse = await ctx.tool(agent.token, 'terminal_list', {
      ...addr,
      target: 'main',
      main_attach_id: second.attach_id,
    });
    assert.equal(errOf(deniedUse), 'main_attach_denied');

    // --- Audit log recorded tool calls and attach attempts; panel can read it.
    const audit = await (await ctx.request('GET', '/api/audit?limit=200')).json();
    const actions = audit.entries.map((e) => `${e.action}:${e.tool || ''}:${e.outcome}`);
    assert.ok(audit.entries.some((e) => e.action === 'tool_call' && e.tool === 'terminal_list'));
    assert.ok(audit.entries.some((e) => e.action === 'main_attach_request'));
    assert.ok(audit.entries.some((e) => e.action === 'main_attach_approved'));
    assert.ok(
      audit.entries.some((e) => e.action === 'main_attach_use_denied' && e.outcome === 'denied'),
      'unapproved main-session use is logged'
    );
    assert.ok(audit.entries.some((e) => e.action === 'main_attach_denied'));
    assert.ok(audit.entries.some((e) => e.action === 'main_attach_detached'));
    assert.ok(actions.length > 5);

    // --- Revoking an agent token blocks MCP access and detaches active attaches.
    const third = sc(await ctx.tool(agent.token, 'main_session_attach_request', { ...addr }));
    await ctx.request('POST', `/api/main-session/attach-requests/${third.attach_id}/approve`);
    const revokeRes = await ctx.request('DELETE', `/api/agent-tokens/${agent.id}`);
    assert.equal(revokeRes.status, 200);
    const afterRevoke = await ctx.rpc(agent.token, 'tools/list', {});
    assert.equal(afterRevoke.status, 401);
    const attachAfter = ctx.panel.workSessions.getAttachView(third.attach_id);
    assert.equal(attachAfter.status, 'detached');
    assert.equal(attachAfter.detach_reason, 'token_revoked');
    viewer.ws.close();
  } finally {
    await ctx.cleanup();
  }
});

test('work-session archive on node expiry is verified; audit log is bounded; archived cleanup retries on reconnect', async () => {
  const ctx = await setup();
  let node = await ctx.connectNode();
  try {
    const agent = await ctx.createAgent('muse');
    const sid = sc(await ctx.tool(agent.token, 'create_work_session', {})).session_id;
    const addr = { session_id: sid };
    const term = sc(
      await ctx.tool(agent.token, 'terminal_start', { ...addr, machine_id: ctx.machineId, name: 'expiring' })
    );
    await ctx.tool(agent.token, 'browser_launch', {
      ...addr,
      machine_id: ctx.machineId,
      browser_id: 'brave',
    });

    // Node goes offline before expiry: expiry still archives the session, cleanup is
    // recorded as unverified, and resources stay listed for retry.
    node.close();
    await waitFor(() => !ctx.panel.terminals.isOnline(ctx.machineId));
    const row = ctx.panel.workSessions.getRow(sid);
    ctx.setClock(row.expires_at);
    const expired = await ctx.tool(agent.token, 'list_machines', { session_id: sid });
    assert.equal(errOf(expired), 'session_expired');
    let view = ctx.panel.workSessions.getView(sid);
    assert.equal(view.archived, true);
    assert.equal(view.archive_reason, 'expired');
    assert.equal(view.archive_cleanup.length, 2);
    assert.ok(view.archive_cleanup.every((c) => c.closed === false && c.error === 'machine_offline'));
    assert.equal(view.resources.length, 2, 'unclosed resources are kept for retry');

    // Node reconnects: cleanupForMachine (wired on node connect) closes both resources.
    node = await ctx.connectNode();
    await waitFor(() => {
      const v = ctx.panel.workSessions.getView(sid);
      return v.resources.length === 0;
    });
    assert.equal(ctx.state.terminals.has(term.terminal_id), false);
    assert.equal(ctx.state.browserSession.state, 'idle');
    view = ctx.panel.workSessions.getView(sid);
    assert.equal(view.resources.length, 0);

    // Audit log is bounded to AUDIT_MAX_ROWS rows.
    for (let i = 0; i < AUDIT_MAX_ROWS + 25; i++) {
      ctx.panel.workSessions.audit({
        agentTokenId: agent.id,
        agentName: 'muse',
        workSessionId: sid,
        action: 'tool_call',
        tool: 'list_machines',
        outcome: 'ok',
        detail: `row ${i}`,
      });
    }
    const count = ctx.db.prepare('SELECT COUNT(*) AS n FROM audit_log').get().n;
    assert.equal(count, AUDIT_MAX_ROWS);
    const newest = ctx.panel.workSessions.listAudit({ limit: 5 });
    assert.equal(newest.length, 5);
    assert.match(newest[0].detail, /row 5024/);
    node.close();
  } finally {
    await ctx.cleanup();
  }
});
