// Integration harness: a real compiled pilcrow-node process + a real panel
// HTTP/WebSocket server (in-process, same src/server.js) in one flow.
// The browser is a FAKE Chromium wrapper + fake loopback CDP server
// (test/fixtures/fake-browser.mjs) because this sandbox has no real browser
// and no DISPLAY. Everything else (PTY, files, system metrics/processes,
// MCP work sessions, main-session attach, process cleanup) is real.
import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { WebSocket } from 'ws';
import { openDb } from '../src/db.js';
import { createUser } from '../src/auth.js';
import { createPanel } from '../src/server.js';
import {
  encodeBinaryFrame,
  decodeBinaryFrame,
  FRAME_INPUT,
  FRAME_OUTPUT,
  FRAME_SCROLLBACK,
} from '../src/terminals.js';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const PANEL_ROOT = path.resolve(HERE, '..');
const REPO_ROOT = path.resolve(PANEL_ROOT, '..');
const FAKE_BROWSER = path.join(HERE, 'fixtures', 'fake-browser.mjs');
const FAKE_JPEG_B64 = Buffer.from('fake-jpeg-bytes').toString('base64');

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function waitFor(fn, timeoutMs = 10_000, label = 'condition') {
  const end = Date.now() + timeoutMs;
  let last;
  while (Date.now() < end) {
    try {
      const value = await fn();
      if (value) return value;
      last = value;
    } catch (err) {
      last = err.message;
    }
    await sleep(25);
  }
  throw new Error(`timed out waiting for ${label} (last=${String(last)})`);
}

function isAlive(pid) {
  if (!pid) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (err) {
    return err.code === 'EPERM';
  }
}

function findNodeBin() {
  const candidates = [
    process.env.PILCROW_NODE_BIN,
    path.join(REPO_ROOT, 'node', 'target', 'debug', 'pilcrow-node'),
    path.join(REPO_ROOT, 'node', 'target', 'release', 'pilcrow-node'),
  ].filter(Boolean);
  for (const c of candidates) {
    if (fs.existsSync(c)) return c;
  }
  // Build on demand if the binary is missing (first run may take a while).
  const env = { ...process.env, PATH: `${path.join(os.homedir(), '.cargo', 'bin')}:${process.env.PATH}` };
  spawnSyncCargoBuild(env);
  for (const c of candidates) {
    if (fs.existsSync(c)) return c;
  }
  throw new Error('pilcrow-node binary not found after build');
}

function spawnSyncCargoBuild(env) {
  const proc = spawnSync('cargo', ['build', '--manifest-path', path.join(REPO_ROOT, 'node', 'Cargo.toml')], {
    stdio: 'inherit',
    env,
  });
  if (proc.status !== 0) throw new Error('cargo build failed');
}

const NODE_BIN = findNodeBin();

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
          // keep raw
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
        async waitFor(predicate, timeoutMs = 5000, label = 'ws message') {
          const deadline = Date.now() + timeoutMs;
          while (Date.now() < deadline) {
            for (let i = 0; i < queue.length; i++) {
              if (predicate(queue[i])) return queue.splice(i, 1)[0];
            }
            await sleep(10);
          }
          throw new Error(
            `timed out waiting for ${label}; queue=${JSON.stringify(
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

function cookieFrom(res) {
  return res.headers.get('set-cookie').split(';')[0];
}

async function login(base) {
  const res = await fetch(`${base}/login`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ username: 'kabir', password: 'hunter2' }),
  });
  assert.equal(res.status, 200);
  return cookieFrom(res);
}

async function startPanel(db, port, overrides = {}) {
  const panel = createPanel({
    db,
    heartbeatIntervalMs: 200,
    offlineAfterMs: 1500,
    sweepIntervalMs: 100,
    ...overrides,
  });
  const addr = await panel.listen(port, '127.0.0.1');
  return { panel, port: addr.port };
}

async function bootHarness({ dbFile = ':memory:' } = {}) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'pilcrow-int-'));
  const home = path.join(root, 'home');
  const fakeBin = path.join(root, 'bin');
  const stateDir = path.join(root, 'node-state');
  const workRoot = path.join(root, 'work');
  fs.mkdirSync(path.join(home, '.config', 'chromium', 'Default'), { recursive: true });
  fs.writeFileSync(
    path.join(home, '.config', 'chromium', 'Default', 'Preferences'),
    JSON.stringify({ profile: { name: 'Default' } })
  );
  fs.mkdirSync(fakeBin, { recursive: true });
  fs.mkdirSync(workRoot, { recursive: true });
  const wrapper = path.join(fakeBin, 'chromium');
  fs.writeFileSync(
    wrapper,
    `#!/bin/sh\nexec "${process.execPath}" "${FAKE_BROWSER}" "$@"\n`
  );
  fs.chmodSync(wrapper, 0o755);

  const env = {
    ...process.env,
    HOME: home,
    PATH: `${fakeBin}:${process.env.PATH}`,
    PILCROW_STATE_DIR: stateDir,
  };
  delete env.DISPLAY;
  delete env.WAYLAND_DISPLAY;

  const db = openDb(dbFile === ':memory:' ? ':memory:' : path.join(root, dbFile));
  createUser(db, 'kabir', 'hunter2');
  let { panel, port } = await startPanel(db, 0);
  let base = `http://127.0.0.1:${port}`;
  let cookie = await login(base);

  const api = async (method, pathname, body, extraHeaders = {}) => {
    const headers = { cookie, ...extraHeaders };
    let payload;
    if (body !== undefined) {
      if (Buffer.isBuffer(body)) {
        payload = body;
      } else if (typeof body === 'string') {
        payload = body;
      } else {
        headers['content-type'] = 'application/json';
        payload = JSON.stringify(body);
      }
    }
    return fetch(`${base}${pathname}`, { method, headers, body: payload });
  };
  const apiJson = async (method, pathname, body) => {
    const res = await api(method, pathname, body);
    const text = await res.text();
    let json = null;
    try {
      json = text ? JSON.parse(text) : null;
    } catch {
      json = { raw: text };
    }
    return { status: res.status, body: json };
  };

  const mcpRpc = async (token, method, params = {}, id = 1) => {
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
    const { body } = await mcpRpc(token, 'tools/call', { name, arguments: args }, 2);
    assert.ok(body?.result, `expected tool result for ${name}: ${JSON.stringify(body)}`);
    return body.result;
  };
  const sc = (result) => result.structuredContent;
  const toolOk = async (token, name, args = {}) => {
    const result = await tool(token, name, args);
    assert.equal(result.isError, undefined, `unexpected tool error for ${name}: ${JSON.stringify(result)}`);
    return sc(result);
  };
  const toolErr = async (token, name, args = {}) => {
    const result = await tool(token, name, args);
    assert.equal(result.isError, true, `expected tool error for ${name}: ${JSON.stringify(result)}`);
    return sc(result);
  };

  const nodeLogs = [];
  let nodeProc = null;
  const runNodeCli = (args) =>
    new Promise((resolve, reject) => {
      const proc = spawn(NODE_BIN, args, { env, stdio: ['ignore', 'pipe', 'pipe'] });
      let out = '';
      let err = '';
      proc.stdout.on('data', (d) => (out += d.toString()));
      proc.stderr.on('data', (d) => (err += d.toString()));
      proc.on('error', reject);
      proc.on('close', (code) => {
        if (code === 0) resolve(out);
        else reject(new Error(`node cli ${args.join(' ')} failed (${code}): ${err || out}`));
      });
    });
  const enrollNode = async (token, name = 'Integration Box') => {
    await runNodeCli([
      '--state-dir',
      stateDir,
      'enroll',
      '--panel',
      base,
      '--token',
      token,
      '--name',
      name,
    ]);
  };
  const startNode = () => {
    const proc = spawn(NODE_BIN, ['--state-dir', stateDir, 'run'], {
      env,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    proc.stdout.on('data', (d) => nodeLogs.push(d.toString()));
    proc.stderr.on('data', (d) => nodeLogs.push(d.toString()));
    nodeProc = proc;
    return proc;
  };
  const stopNode = async (proc = nodeProc, signal = 'SIGINT') => {
    if (!proc || proc.exitCode !== null || proc.signalCode) return;
    proc.kill(signal);
    await waitFor(() => proc.exitCode !== null || proc.signalCode !== null, 5000, 'node exit');
  };
  const connectNode = async () => {
    const tok = await apiJson('POST', '/api/enrolment-tokens', { label: 'integration', ttl_hours: 1 });
    assert.equal(tok.status, 201);
    await enrollNode(tok.body.token);
    const proc = startNode();
    await waitFor(async () => {
      const res = await apiJson('GET', '/api/machines');
      const m = res.body.machines[0];
      return m && m.online && m.hostname;
    }, 10_000, 'node online');
    const machines = (await apiJson('GET', '/api/machines')).body.machines;
    const machineId = machines[0].id;
    return { machineId, proc };
  };
  const createAgent = async (agentName) => {
    const res = await apiJson('POST', '/api/agent-tokens', { agent_name: agentName });
    assert.equal(res.status, 201);
    return res.body;
  };
  const openTerminalViewer = () =>
    openWs(`ws://127.0.0.1:${port}/terminal/ws?machine_id=${machineIdRef.value}`, { cookie });
  const machineIdRef = { value: null };

  const cleanup = async () => {
    try {
      if (nodeProc && nodeProc.exitCode === null && !nodeProc.signalCode) {
        await stopNode(nodeProc, 'SIGINT');
      }
    } catch {
      try {
        nodeProc?.kill('SIGKILL');
      } catch {
        // ignore
      }
    }
    // Even after a failed assertion: kill any process listed in the stray
    // registry (browser, shell) so tests never leak processes.
    try {
      await runNodeCli(['--state-dir', stateDir, 'cleanup-strays']);
    } catch {
      // best effort
    }
    try {
      const regFile = path.join(stateDir, 'stray-processes.json');
      if (fs.existsSync(regFile)) {
        const reg = fs.readFileSync(regFile, 'utf8');
        for (const m of reg.matchAll(/"pid":\s*(\d+)/g)) {
          const pid = Number(m[1]);
          if (isAlive(pid)) {
            try {
              process.kill(pid, 'SIGKILL');
            } catch {
              // ignore
            }
          }
        }
      }
    } catch {
      // best effort
    }
    try {
      await panel.close();
    } catch {
      // ignore
    }
    try {
      db.close();
    } catch {
      // ignore
    }
    if (process.env.PILCROW_INT_DEBUG) {
      console.error('--- node logs ---\n' + nodeLogs.join(''));
    }
    fs.rmSync(root, { recursive: true, force: true });
  };

  const restartPanel = async (nextPort = port) => {
    await panel.close();
    const started = await startPanel(db, nextPort);
    panel = started.panel;
    port = started.port;
    base = `http://127.0.0.1:${port}`;
    cookie = await login(base);
    return { panel, port, base, cookie };
  };

  return {
    root,
    home,
    fakeBin,
    stateDir,
    workRoot,
    env,
    db,
    get panel() {
      return panel;
    },
    set panel(p) {
      panel = p;
    },
    get port() {
      return port;
    },
    set port(p) {
      port = p;
    },
    get base() {
      return base;
    },
    set base(b) {
      base = b;
    },
    get cookie() {
      return cookie;
    },
    set cookie(c) {
      cookie = c;
    },
    get nodeProc() {
      return nodeProc;
    },
    set nodeProc(p) {
      nodeProc = p;
    },
    nodeLogs,
    api,
    apiJson,
    mcpRpc,
    tool,
    sc,
    toolOk,
    toolErr,
    enrollNode,
    startNode,
    stopNode,
    connectNode,
    createAgent,
    openTerminalViewer,
    machineIdRef,
    restartPanel,
    cleanup,
    login,
  };
}

async function waitTerminalOutput(h, token, addr, terminalId, needle, timeoutMs = 8000) {
  let last = '';
  await waitFor(
    async () => {
      const out = await h.toolOk(token, 'terminal_read_output', {
        ...addr,
        machine_id: h.machineIdRef.value,
        terminal_id: terminalId,
      });
      last = out.output;
      return last.includes(needle);
    },
    timeoutMs,
    `terminal output ${needle} (last=${JSON.stringify(last.slice(-200))})`
  );
  return last;
}

async function sendLine(h, token, addr, terminalId, text) {
  await h.toolOk(token, 'terminal_type', {
    ...addr,
    machine_id: h.machineIdRef.value,
    terminal_id: terminalId,
    text,
  });
  await h.toolOk(token, 'terminal_key', {
    ...addr,
    machine_id: h.machineIdRef.value,
    terminal_id: terminalId,
    key: 'enter',
  });
}

function parsePidFromOutput(output, prefix) {
  const m = output.match(new RegExp(`${prefix}=(\\d+)`));
  assert.ok(m, `expected ${prefix}=<pid> in output: ${output.slice(-400)}`);
  return Number(m[1]);
}

test('integration: real node + panel full flow (enrol, auth, files, system/processes, terminal, fake-CDP browser, MCP work session, main attach)', async () => {
  const h = await bootHarness();
  try {
    const { machineId, proc } = await h.connectNode();
    h.machineIdRef.value = machineId;
    const nodePid = proc.pid;

    // --- auth / machine presence ---
    assert.equal((await fetch(`${h.base}/api/machines`)).status, 401);
    const machineList = (await h.apiJson('GET', '/api/machines')).body.machines;
    assert.equal(machineList.length, 1);
    assert.equal(machineList[0].online, true);
    assert.equal(machineList[0].name, 'Integration Box');

    const agent = await h.createAgent('harness');
    assert.match(agent.token, /^pc_ag_/);
    const init = await h.mcpRpc(agent.token, 'initialize', {});
    assert.equal(init.body.result.serverInfo.tool_schema_version, '1');
    const listed = await h.mcpRpc(agent.token, 'tools/list', {});
    assert.ok(listed.body.result.tools.length >= 28);
    assert.equal(listed.body.result.schema_version, '1');

    // --- work session ---
    const created = await h.toolOk(agent.token, 'create_work_session', {});
    const sid = created.session_id;
    const addr = { session_id: sid };
    assert.equal(created.expires_at - created.created_at, 14 * 24 * 60 * 60 * 1000);
    const machines = await h.toolOk(agent.token, 'list_machines', addr);
    assert.equal(machines.machines[0].id, machineId);
    assert.equal(machines.machines[0].online, true);

    // --- files (real filesystem on the node) ---
    const dir = path.join(h.workRoot, 'int');
    await h.toolOk(agent.token, 'files_create', { ...addr, machine_id: machineId, path: dir, kind: 'folder' });
    const filePath = path.join(dir, 'hello.txt');
    const saved = await h.toolOk(agent.token, 'files_save', {
      ...addr,
      machine_id: machineId,
      path: filePath,
      content: 'hello integration\n',
    });
    assert.ok(saved.hash);
    assert.equal(fs.readFileSync(filePath, 'utf8'), 'hello integration\n');
    const read = await h.toolOk(agent.token, 'files_read', { ...addr, machine_id: machineId, path: filePath });
    assert.equal(read.content, 'hello integration\n');
    const stat = await h.toolOk(agent.token, 'files_stat', { ...addr, machine_id: machineId, path: filePath });
    assert.equal(stat.kind, 'file');
    const listing = await h.toolOk(agent.token, 'files_list', {
      ...addr,
      machine_id: machineId,
      path: dir,
      search: 'hello',
    });
    assert.ok(listing.entries.some((e) => e.name === 'hello.txt'));
    const copyPath = path.join(dir, 'copy.txt');
    await h.toolOk(agent.token, 'files_copy', { ...addr, machine_id: machineId, src: filePath, dest: copyPath });
    assert.equal(fs.readFileSync(copyPath, 'utf8'), 'hello integration\n');
    const movedPath = path.join(dir, 'moved.txt');
    await h.toolOk(agent.token, 'files_move', { ...addr, machine_id: machineId, src: copyPath, dest: movedPath });
    assert.equal(fs.existsSync(copyPath), false);
    const deletePreview = await h.toolErr(agent.token, 'files_delete', {
      ...addr,
      machine_id: machineId,
      path: movedPath,
    });
    assert.equal(deletePreview.error, 'confirmation_required');
    assert.equal(fs.existsSync(movedPath), true);
    const deleted = await h.toolOk(agent.token, 'files_delete', {
      ...addr,
      machine_id: machineId,
      path: movedPath,
      confirm: true,
    });
    assert.equal(deleted.deleted_count, 1);
    assert.equal(fs.existsSync(movedPath), false);

    // --- system info + processes (real node sampler) ---
    const sub = await h.apiJson('POST', '/api/system/subscribe', { machine_id: machineId, interval_ms: 250 });
    assert.equal(sub.status, 200);
    await waitFor(async () => {
      const m = await h.apiJson('GET', `/api/system/metrics?machine_id=${machineId}`);
      return m.body.live && m.body.metrics;
    }, 8000, 'live system metrics');
    const metrics = await h.apiJson('GET', `/api/system/metrics?machine_id=${machineId}`);
    assert.equal(metrics.body.stale, false);
    assert.equal(metrics.body.online, true);
    assert.ok(metrics.body.metrics.memory.total_bytes > 0);
    const hist = await h.apiJson('GET', `/api/system/history?machine_id=${machineId}`);
    assert.ok(hist.body.samples.length >= 1);

    const sleeper = spawn('sleep', ['600'], { stdio: 'ignore' });
    try {
      const procs = await waitFor(async () => {
        const p = await h.apiJson('GET', `/api/system/processes?machine_id=${machineId}&search=${sleeper.pid}`);
        return p.status === 200 && p.body.processes.some((x) => x.pid === sleeper.pid) ? p.body : null;
      }, 8000, 'sleeper in process list');
      assert.ok(procs.returned >= 1);
      const noConfirm = await h.apiJson('POST', '/api/system/kill', {
        machine_id: machineId,
        pid: sleeper.pid,
        confirm: false,
      });
      assert.equal(noConfirm.status, 400);
      assert.equal(noConfirm.body.error, 'confirmation_required');
      const selfKill = await h.apiJson('POST', '/api/system/kill', {
        machine_id: machineId,
        pid: nodePid,
        confirm: true,
      });
      assert.equal(selfKill.status, 403);
      assert.equal(selfKill.body.error, 'self_tree_blocked');
      const killed = await h.apiJson('POST', '/api/system/kill', {
        machine_id: machineId,
        pid: sleeper.pid,
        confirm: true,
      });
      assert.equal(killed.status, 200);
      assert.equal(killed.body.exited, true);
      assert.equal(killed.body.verified, true);
      await waitFor(() => !isAlive(sleeper.pid), 5000, 'sleeper killed');
    } finally {
      try {
        sleeper.kill('SIGKILL');
      } catch {
        // ignore
      }
    }
    await h.apiJson('POST', '/api/system/unsubscribe', { subscription_id: sub.body.subscription_id });

    // --- terminal (real PTY on the node) ---
    const term = await h.toolOk(agent.token, 'terminal_start', {
      ...addr,
      machine_id: machineId,
      name: 'agent-shell',
      cols: 80,
      rows: 24,
    });
    const terminalId = term.terminal_id;
    await sendLine(h, agent.token, addr, terminalId, "printf 'HARNESS_TERM_OK\\n'");
    await waitTerminalOutput(h, agent.token, addr, terminalId, 'HARNESS_TERM_OK');
    // background child for archive cleanup verification
    await sendLine(h, agent.token, addr, terminalId, 'sleep 600 & echo BGPID=$!');
    let bgPid = null;
    await waitFor(async () => {
      const out = await h.toolOk(agent.token, 'terminal_read_output', {
        ...addr,
        machine_id: machineId,
        terminal_id: terminalId,
      });
      const m = out.output.match(/BGPID=(\d+)/);
      if (m) {
        bgPid = Number(m[1]);
        return true;
      }
      return false;
    }, 8000, 'background pid');
    assert.ok(isAlive(bgPid));
    // Ctrl+C interrupts a foreground sleep and the shell stays usable
    await sendLine(h, agent.token, addr, terminalId, 'sleep 600');
    await sleep(150);
    await h.toolOk(agent.token, 'terminal_key', {
      ...addr,
      machine_id: machineId,
      terminal_id: terminalId,
      key: 'ctrl+c',
    });
    await sendLine(h, agent.token, addr, terminalId, "printf 'AFTER_CTRL_C\\n'");
    await waitTerminalOutput(h, agent.token, addr, terminalId, 'AFTER_CTRL_C');
    const tlist = await h.toolOk(agent.token, 'terminal_list', addr);
    assert.ok(tlist.terminals.some((t) => t.terminal_id === terminalId && t.machine_online));

    // --- browser detect + main session (user's terminal + user's browser) ---
    const detected = await h.toolOk(agent.token, 'browser_detect', { ...addr, machine_id: machineId });
    const chromium = detected.browsers.find((b) => b.id === 'chromium');
    assert.ok(chromium && chromium.installed, 'fake chromium wrapper is detected');
    assert.equal(chromium.profiles[0].id, 'Default');

    // User's main terminal via the panel terminal socket.
    const viewer = await h.openTerminalViewer();
    viewer.sendJson({ type: 'terminal_create', name: 'main-shell', shell: 'bash', cols: 80, rows: 24, request_id: 'main-1' });
    const createdMain = await viewer.waitFor((e) => e.msg?.type === 'terminal_created', 5000, 'main terminal_created');
    const mainTermId = createdMain.msg.session.session_id;
    viewer.sendJson({ type: 'terminal_attach', session_id: mainTermId });
    await viewer.waitFor((e) => e.msg?.type === 'terminal_attached' && e.msg.session_id === mainTermId, 5000, 'main attached');
    // Drain any scrollback frame from attach.
    await sleep(50);

    // User launches the machine's browser through the panel API (fake CDP).
    const userLaunch = await h.apiJson('POST', '/api/browser/launch', {
      machine_id: machineId,
      browser_id: 'chromium',
      headless: true,
    });
    assert.equal(userLaunch.status, 200);
    const userBrowserPid = userLaunch.body.session.pid;
    assert.ok(userBrowserPid && isAlive(userBrowserPid));
    assert.equal(userLaunch.body.session.state, 'running');

    // Agent must NOT hijack the running main-session browser by launching.
    const hijack = await h.toolErr(agent.token, 'browser_launch', {
      ...addr,
      machine_id: machineId,
      browser_id: 'chromium',
    });
    assert.equal(hijack.error, 'browser_not_in_session');
    assert.match(hijack.message, /main session/i);
    assert.equal((await h.apiJson('GET', `/api/browser/status?machine_id=${machineId}`)).body.session.pid, userBrowserPid);

    // Main-session attach: denied/pending until explicit approval.
    const noAttach = await h.toolErr(agent.token, 'terminal_list', { ...addr, target: 'main' });
    assert.equal(noAttach.error, 'main_attach_denied');
    const req = await h.toolOk(agent.token, 'main_session_attach_request', { ...addr, reason: 'integration test' });
    const attachId = req.attach_id;
    const pending = await h.toolErr(agent.token, 'terminal_list', {
      ...addr,
      target: 'main',
      main_attach_id: attachId,
    });
    assert.equal(pending.error, 'main_attach_pending');
    const approved = await h.apiJson('POST', `/api/main-session/attach-requests/${attachId}/approve`);
    assert.equal(approved.status, 200);
    const state = (await h.apiJson('GET', '/api/main-session/state')).body;
    assert.equal(state.agent_attached, true);
    const attachArgs = { ...addr, target: 'main', main_attach_id: attachId };
    const mainTerms = await h.toolOk(agent.token, 'terminal_list', attachArgs);
    assert.ok(mainTerms.terminals.some((t) => t.terminal_id === mainTermId));
    assert.equal(mainTerms.terminals.some((t) => t.terminal_id === terminalId), false, 'work-session terminals are not main-session');
    await h.toolOk(agent.token, 'terminal_type', {
      ...attachArgs,
      machine_id: machineId,
      terminal_id: mainTermId,
      text: "printf 'MAIN_SHARED_OK\\n'",
    });
    await h.toolOk(agent.token, 'terminal_key', {
      ...attachArgs,
      machine_id: machineId,
      terminal_id: mainTermId,
      key: 'enter',
    });
    await waitFor(async () => {
      const out = await h.toolOk(agent.token, 'terminal_read_output', {
        ...attachArgs,
        machine_id: machineId,
        terminal_id: mainTermId,
      });
      return out.output.includes('MAIN_SHARED_OK');
    }, 8000, 'agent sees shared main output');
    // The user's attached viewer also receives the same live output.
    await waitFor(() => {
      const idx = viewer.queue.findIndex(
        (e) =>
          e.binary &&
          decodeBinaryFrame(e.binary)?.kind === FRAME_OUTPUT &&
          decodeBinaryFrame(e.binary)?.payload.toString().includes('MAIN_SHARED_OK')
      );
      if (idx !== -1) viewer.queue.splice(idx, 1);
      return idx !== -1;
    }, 5000, 'user viewer sees shared output');

    const mainStatus = await h.toolOk(agent.token, 'browser_status', { ...attachArgs, machine_id: machineId });
    assert.equal(mainStatus.session.state, 'running');
    assert.equal(mainStatus.session.pid, userBrowserPid);
    const mainShot = await h.tool(agent.token, 'browser_screenshot', { ...attachArgs, machine_id: machineId });
    assert.equal(mainShot.isError, undefined);
    assert.equal(mainShot.content[0].type, 'image');
    assert.equal(mainShot.content[0].data, FAKE_JPEG_B64);
    const mainClose = await h.toolErr(agent.token, 'browser_close', { ...attachArgs, machine_id: machineId });
    assert.equal(mainClose.error, 'invalid_request');
    const mainEnd = await h.toolErr(agent.token, 'terminal_end', {
      ...attachArgs,
      machine_id: machineId,
      terminal_id: mainTermId,
    });
    assert.equal(mainEnd.error, 'invalid_request');

    const detachStart = Date.now();
    const detached = await h.apiJson('POST', `/api/main-session/attach-requests/${attachId}/detach`);
    assert.equal(detached.status, 200);
    assert.equal(detached.body.status, 'detached');
    const afterDetach = await h.toolErr(agent.token, 'terminal_list', attachArgs);
    assert.equal(afterDetach.error, 'main_attach_denied');
    assert.ok(Date.now() - detachStart <= 5000, 'detach revokes within 5 s');
    // Main terminal still works for the user after detach.
    viewer.sendBinary(encodeBinaryFrame(FRAME_INPUT, mainTermId, Buffer.from("printf 'MAIN_AFTER_DETACH\\n'\n")));
    await waitFor(() => {
      const idx = viewer.queue.findIndex(
        (e) =>
          e.binary &&
          decodeBinaryFrame(e.binary)?.kind === FRAME_OUTPUT &&
          decodeBinaryFrame(e.binary)?.payload.toString().includes('MAIN_AFTER_DETACH')
      );
      if (idx !== -1) viewer.queue.splice(idx, 1);
      return idx !== -1;
    }, 5000, 'main terminal alive after detach');
    viewer.ws.close();

    // User closes the main browser; then the work session can launch its own.
    const userClosed = await h.apiJson('POST', '/api/browser/close', { machine_id: machineId });
    assert.equal(userClosed.status, 200);
    await waitFor(() => !isAlive(userBrowserPid), 5000, 'user browser closed');

    // --- agent browser launch/screenshot/input/tabs/navigate over fake CDP ---
    const launch = await h.toolOk(agent.token, 'browser_launch', {
      ...addr,
      machine_id: machineId,
      browser_id: 'chromium',
      headless: true,
    });
    assert.equal(launch.audio, false);
    assert.equal(launch.session.profile_mode, 'real');
    let browserPid = launch.session.pid;
    assert.ok(browserPid && isAlive(browserPid));
    const shot = await h.tool(agent.token, 'browser_screenshot', { ...addr, machine_id: machineId });
    assert.equal(shot.isError, undefined);
    assert.equal(shot.content[0].type, 'image');
    assert.equal(shot.content[0].mimeType, 'image/jpeg');
    assert.equal(shot.content[0].data, FAKE_JPEG_B64);
    assert.equal(h.sc(shot).format, 'jpeg');
    await h.toolOk(agent.token, 'browser_click', { ...addr, machine_id: machineId, x: 10, y: 20 });
    await h.toolOk(agent.token, 'browser_type', { ...addr, machine_id: machineId, text: 'hi' });
    await h.toolOk(agent.token, 'browser_key', { ...addr, machine_id: machineId, key: 'Enter' });
    await h.toolOk(agent.token, 'browser_scroll', {
      ...addr,
      machine_id: machineId,
      x: 120,
      y: 120,
      delta_y: 120,
    });
    const nav = await h.toolOk(agent.token, 'browser_navigate', {
      ...addr,
      machine_id: machineId,
      action: 'goto',
      url: 'https://example.test/harness',
    });
    assert.equal(nav.url, 'https://example.test/harness');
    const tabs = await h.toolOk(agent.token, 'browser_tabs', {
      ...addr,
      machine_id: machineId,
      action: 'open',
      url: 'https://example.test/second',
    });
    assert.ok(tabs.tabs.length >= 2);
    const bstatus = await h.toolOk(agent.token, 'browser_status', { ...addr, machine_id: machineId });
    assert.equal(bstatus.session.state, 'running');

    // Browser relay: panel /browser/ws viewer receives fake screencast frames (kind 0x20).
    const bviewer = await openWs(`ws://127.0.0.1:${h.port}/browser/ws?machine_id=${machineId}`, {
      cookie: h.cookie,
    });
    try {
      const frame = await bviewer.waitFor(
        (e) => e.binary && e.binary[0] === 0x20 && e.binary.subarray(17).toString() === 'fake-jpeg-bytes',
        8000,
        'browser screencast frame'
      );
      assert.equal(frame.binary[0], 0x20);
    } finally {
      bviewer.ws.close();
    }

    // User closes the agent's browser through the panel API: ownership clears.
    const userCloseWork = await h.apiJson('POST', '/api/browser/close', { machine_id: machineId });
    assert.equal(userCloseWork.status, 200);
    await waitFor(() => !isAlive(browserPid), 5000, 'first agent browser closed');
    const statusAfterUserClose = await h.toolErr(agent.token, 'browser_status', { ...addr, machine_id: machineId });
    assert.equal(statusAfterUserClose.error, 'browser_not_in_session');

    // Relaunch for archive cleanup verification.
    const launch2 = await h.toolOk(agent.token, 'browser_launch', {
      ...addr,
      machine_id: machineId,
      browser_id: 'chromium',
      headless: true,
    });
    browserPid = launch2.session.pid;
    assert.ok(browserPid && isAlive(browserPid));

    // --- archive: terminal/browser processes really end ---
    const archived = await h.toolOk(agent.token, 'archive_work_session', addr);
    assert.equal(archived.cleanup_verified, true);
    assert.ok(archived.cleanup.some((c) => c.kind === 'terminal' && c.closed && c.verified));
    assert.ok(archived.cleanup.some((c) => c.kind === 'browser' && c.closed && c.verified));
    await waitFor(() => !isAlive(bgPid), 8000, 'terminal background child killed');
    await waitFor(() => !isAlive(browserPid), 8000, 'fake browser process killed');
    const archivedView = (await h.apiJson('GET', `/api/work-sessions/${sid}`)).body;
    assert.equal(archivedView.status, 'archived');
    assert.equal(archivedView.resources.length, 0);
    assert.equal(archivedView.active_ttl_days, 14);
    assert.equal(archivedView.archived_retention_days, 90);
    const audit = await h.apiJson('GET', '/api/audit?limit=200');
    assert.ok(audit.body.entries.some((e) => e.action === 'tool_call' && e.tool === 'archive_work_session'));
    assert.ok(audit.body.entries.some((e) => e.action === 'main_attach_used' || e.action === 'tool_call'));
  } finally {
    await h.cleanup();
  }
});

test('integration failure paths: node drop/reconnect mid-terminal and mid-file-transfer, panel restart with live session, token revocation, stale labels, crash orphan cleanup', async () => {
  const h = await bootHarness({ dbFile: 'integration.sqlite' });
  let straySleepPid = null;
  try {
    const { machineId, proc: nodeProc } = await h.connectNode();
    h.machineIdRef.value = machineId;
    const agent = await h.createAgent('resilience');
    const created = await h.toolOk(agent.token, 'create_work_session', {});
    const sid = created.session_id;
    const addr = { session_id: sid };
    const term = await h.toolOk(agent.token, 'terminal_start', {
      ...addr,
      machine_id: machineId,
      name: 'persist-shell',
    });
    const terminalId = term.terminal_id;
    await sendLine(h, agent.token, addr, terminalId, "printf 'PERSIST_A\\n'");
    await waitTerminalOutput(h, agent.token, addr, terminalId, 'PERSIST_A');

    // subscribe for system metrics so stale labels can be checked while offline
    const sub = await h.apiJson('POST', '/api/system/subscribe', { machine_id: machineId, interval_ms: 250 });
    assert.equal(sub.status, 200);
    await waitFor(async () => {
      const m = await h.apiJson('GET', `/api/system/metrics?machine_id=${machineId}`);
      return m.body.live && m.body.metrics;
    }, 8000, 'live metrics before drop');
    await waitFor(async () => {
      const b = await h.apiJson('GET', `/api/browser/status?machine_id=${machineId}`);
      return b.body.session && b.body.session.state === 'idle';
    }, 5000, 'cached idle browser status');

    // --- (1) node socket drop mid-terminal (node process stays alive) ---
    // Freeze the node around the drop so the offline checks are not raced by
    // its immediate reconnect; the node process is the same one afterwards.
    const nodePid = nodeProc.pid;
    nodeProc.kill('SIGSTOP');
    for (const ws of [...h.panel.wss.clients]) ws.terminate();
    await waitFor(() => !h.panel.terminals.isOnline(machineId), 3000, 'node offline after drop');
    const machinesOffline = (await h.apiJson('GET', '/api/machines')).body.machines[0];
    assert.equal(machinesOffline.online, false);
    assert.ok(machinesOffline.lastSeenAt > 0);
    const sysOffline = await h.apiJson('GET', `/api/system/metrics?machine_id=${machineId}`);
    assert.equal(sysOffline.body.online, false);
    assert.equal(sysOffline.body.live, false);
    assert.equal(sysOffline.body.stale, true);
    assert.equal(sysOffline.body.stale_reason, 'machine_offline');
    const browserOffline = await h.apiJson('GET', `/api/browser/status?machine_id=${machineId}`);
    assert.equal(browserOffline.body.node_online, false);
    assert.equal(browserOffline.body.stale, true);
    assert.equal(browserOffline.body.stale_reason, 'machine_offline');
    const offlineTermList = await h.toolOk(agent.token, 'terminal_list', addr);
    assert.equal(offlineTermList.terminals[0].machine_online, false);
    const offlineErr = await h.toolErr(agent.token, 'files_list', { ...addr, machine_id: machineId, path: '/tmp' });
    assert.equal(offlineErr.error, 'machine_offline');
    assert.match(offlineErr.message, /Integration Box/);
    assert.equal(h.panel.workSessions.getView(sid).status, 'active', 'offline machine does not affect the session');
    nodeProc.kill('SIGCONT');

    await waitFor(() => h.panel.terminals.isOnline(machineId), 8000, 'node reconnected');
    assert.equal(h.panel.terminals.isOnline(machineId), true);
    assert.equal(h.panel.workSessions.getView(sid).status, 'active');
    assert.equal(h.nodeProc.pid, nodePid);
    await h.toolOk(agent.token, 'terminal_type', {
      ...addr,
      machine_id: machineId,
      terminal_id: terminalId,
      text: "printf 'PERSIST_B\\n'",
    });
    await h.toolOk(agent.token, 'terminal_key', {
      ...addr,
      machine_id: machineId,
      terminal_id: terminalId,
      key: 'enter',
    });
    await waitTerminalOutput(h, agent.token, addr, terminalId, 'PERSIST_B');
    const persistedOut = await h.toolOk(agent.token, 'terminal_read_output', {
      ...addr,
      machine_id: machineId,
      terminal_id: terminalId,
    });
    assert.ok(persistedOut.output.includes('PERSIST_A'), 'scrollback survived node disconnect');

    // --- (2) node socket drop mid-file-transfer (upload + download) ---
    const CHUNK = 8 * 1024 * 1024;
    const totalSize = CHUNK + 1024 * 1024;
    const payload = crypto.randomBytes(totalSize);
    const uploadPath = path.join(h.workRoot, 'upload.bin');
    const start = await h.apiJson('POST', '/api/files/upload/start', {
      machine_id: machineId,
      path: uploadPath,
      total_size: totalSize,
    });
    assert.equal(start.status, 200);
    assert.equal(start.body.chunk_size, CHUNK);
    const uploadId = start.body.upload_id;
    const chunkUrl = (offset, last) =>
      `/api/files/upload/chunk?machine_id=${machineId}&upload_id=${uploadId}&path=${encodeURIComponent(
        uploadPath
      )}&offset=${offset}&total_size=${totalSize}&last=${last}`;
    const firstChunk = await h.api('POST', chunkUrl(0, false), payload.subarray(0, CHUNK), {
      'content-type': 'application/octet-stream',
    });
    assert.equal(firstChunk.status, 200);
    assert.equal((await firstChunk.json()).received_bytes, CHUNK);
    // Drop the node socket between/while the transfer is in flight.
    nodeProc.kill('SIGSTOP');
    for (const ws of [...h.panel.wss.clients]) ws.terminate();
    await waitFor(() => !h.panel.terminals.isOnline(machineId), 3000, 'node offline mid-upload');
    assert.equal(fs.existsSync(uploadPath), false, 'incomplete upload never uses the target name');
    const part = path.join(path.dirname(uploadPath), `.pilcrow-upload-${uploadId}.part`);
    assert.equal(fs.statSync(part).size, CHUNK, 'partial upload is kept honestly as .part');
    const offlineChunk = await h.api('POST', chunkUrl(CHUNK, true), payload.subarray(CHUNK), {
      'content-type': 'application/octet-stream',
    });
    assert.equal(offlineChunk.status, 503);
    assert.equal((await offlineChunk.json()).error, 'machine_offline');
    nodeProc.kill('SIGCONT');
    await waitFor(() => h.panel.terminals.isOnline(machineId), 8000, 'node reconnected mid-upload');
    const statusMid = await h.apiJson(
      'GET',
      `/api/files/upload/status?machine_id=${machineId}&upload_id=${uploadId}&path=${encodeURIComponent(uploadPath)}&total_size=${totalSize}`
    );
    assert.equal(statusMid.status, 200);
    assert.equal(statusMid.body.state, 'incomplete');
    assert.equal(statusMid.body.received_bytes, CHUNK);
    const resumeStart = await h.apiJson('POST', '/api/files/upload/start', {
      machine_id: machineId,
      path: uploadPath,
      total_size: totalSize,
      upload_id: uploadId,
    });
    assert.equal(resumeStart.status, 200);
    assert.equal(resumeStart.body.resumed, true);
    assert.equal(resumeStart.body.received_bytes, CHUNK);
    const finalChunk = await h.api(
      'POST',
      chunkUrl(CHUNK, true),
      payload.subarray(CHUNK),
      { 'content-type': 'application/octet-stream' }
    );
    assert.equal(finalChunk.status, 200);
    const finalBody = await finalChunk.json();
    assert.equal(finalBody.size, totalSize);
    assert.equal(fs.existsSync(part), false, 'completed upload removes the .part file');
    const uploadedHash = crypto.createHash('sha256').update(fs.readFileSync(uploadPath)).digest('hex');
    assert.equal(uploadedHash, crypto.createHash('sha256').update(payload).digest('hex'));

    // Mid-download drop: start a download, abort after the first bytes, drop node.
    await new Promise((resolve, reject) => {
      import('node:http').then(({ default: http }) => {
        const req = http.get(
          `${h.base}/api/files/download?machine_id=${machineId}&path=${encodeURIComponent(uploadPath)}`,
          { headers: { cookie: h.cookie } },
          (res) => {
            assert.equal(res.statusCode, 200);
            res.once('data', () => {
              nodeProc.kill('SIGSTOP');
              for (const ws of [...h.panel.wss.clients]) ws.terminate();
              req.destroy();
              res.destroy();
              resolve();
            });
          }
        );
        req.on('error', (err) => {
          if (err.code === 'ECONNRESET' || err.code === 'ERR_STREAM_PREMATURE_CLOSE') resolve();
          else reject(err);
        });
        req.on('close', () => resolve());
      });
    });
    await waitFor(() => !h.panel.terminals.isOnline(machineId), 3000, 'node offline mid-download');
    await waitFor(
      () => h.panel.files.pending.size === 0 && h.panel.files.transfers.size === 0,
      5000,
      'no leaked file transfers after drop'
    );
    nodeProc.kill('SIGCONT');
    await waitFor(() => h.panel.terminals.isOnline(machineId), 8000, 'node reconnected mid-download');
    const downloaded = await h.api('GET', `/api/files/download?machine_id=${machineId}&path=${encodeURIComponent(uploadPath)}`);
    assert.equal(downloaded.status, 200);
    const dlBuf = Buffer.from(await downloaded.arrayBuffer());
    assert.equal(dlBuf.length, totalSize);
    assert.equal(crypto.createHash('sha256').update(dlBuf).digest('hex'), uploadedHash);

    // --- (3) panel restart with a live work session ---
    const lastSeenBefore = (await h.apiJson('GET', '/api/machines')).body.machines[0].lastSeenAt;
    const oldCookie = h.cookie;
    const oldPort = h.port;
    await h.panel.close();
    await sleep(150);
    const restarted = await startPanel(h.db, oldPort);
    h.panel = restarted.panel;
    h.port = restarted.port;
    h.base = `http://127.0.0.1:${restarted.port}`;
    h.cookie = oldCookie;
    // Immediately after restart no node is connected: labels must say offline,
    // not keep online=1 from the DB row.
    const machinesAfterRestart = (await h.apiJson('GET', '/api/machines')).body.machines[0];
    assert.equal(machinesAfterRestart.online, false);
    assert.equal(machinesAfterRestart.lastSeenAt, lastSeenBefore);
    const sysAfterRestart = await h.apiJson('GET', `/api/system/metrics?machine_id=${machineId}`);
    assert.equal(sysAfterRestart.body.online, false);
    assert.equal(sysAfterRestart.body.stale, true);
    assert.equal(sysAfterRestart.body.stale_reason, 'machine_offline');
    const browserAfterRestart = await h.apiJson('GET', `/api/browser/status?machine_id=${machineId}`);
    assert.equal(browserAfterRestart.body.node_online, false);
    assert.equal(browserAfterRestart.body.stale, true);
    // Old panel login cookie still works (sessions live in SQLite).
    const cookieOk = await fetch(`${h.base}/api/machines`, { headers: { cookie: oldCookie } });
    assert.equal(cookieOk.status, 200);
    h.cookie = oldCookie;
    await waitFor(() => h.panel.terminals.isOnline(machineId), 10_000, 'node reconnects after panel restart');
    assert.equal(h.nodeProc.pid, nodePid, 'node process survived panel restart');
    assert.equal(h.panel.workSessions.getView(sid).status, 'active');
    const afterRestartList = await h.toolOk(agent.token, 'terminal_list', addr);
    assert.ok(afterRestartList.terminals.some((t) => t.terminal_id === terminalId && t.machine_online));
    const scrollAfterRestart = await h.toolOk(agent.token, 'terminal_read_output', {
      ...addr,
      machine_id: machineId,
      terminal_id: terminalId,
    });
    assert.ok(scrollAfterRestart.output.includes('PERSIST_A'));
    assert.ok(scrollAfterRestart.output.includes('PERSIST_B'));
    await sendLine(h, agent.token, addr, terminalId, "printf 'PANEL_RESTART_OK\\n'");
    await waitTerminalOutput(h, agent.token, addr, terminalId, 'PANEL_RESTART_OK');

    // --- (4) token revocation ends the session and its live processes ---
    const agent2 = await h.createAgent('revoked-agent');
    const created2 = await h.toolOk(agent2.token, 'create_work_session', {});
    const addr2 = { session_id: created2.session_id };
    const term2 = await h.toolOk(agent2.token, 'terminal_start', {
      ...addr2,
      machine_id: machineId,
      name: 'revoke-shell',
    });
    await sendLine(h, agent2.token, addr2, term2.terminal_id, 'sleep 600 & echo RBG=$!');
    let revokeBgPid = null;
    await waitFor(async () => {
      const out = await h.toolOk(agent2.token, 'terminal_read_output', {
        ...addr2,
        machine_id: machineId,
        terminal_id: term2.terminal_id,
      });
      const m = out.output.match(/RBG=(\d+)/);
      if (m) {
        revokeBgPid = Number(m[1]);
        return true;
      }
      return false;
    }, 8000, 'revoke bg pid');
    const launchRevoke = await h.toolOk(agent2.token, 'browser_launch', {
      ...addr2,
      machine_id: machineId,
      browser_id: 'chromium',
      headless: true,
    });
    const revokeBrowserPid = launchRevoke.session.pid;
    assert.ok(isAlive(revokeBgPid) && isAlive(revokeBrowserPid));
    const revoked = await h.apiJson('DELETE', `/api/agent-tokens/${agent2.id}`);
    assert.equal(revoked.status, 200);
    assert.equal(revoked.body.revoked, true);
    assert.deepEqual(revoked.body.archived_session_ids, [created2.session_id]);
    assert.equal(revoked.body.cleanup_verified, true);
    const revokedSession = h.panel.workSessions.getView(created2.session_id);
    assert.equal(revokedSession.archived, true);
    assert.equal(revokedSession.archive_reason, 'token_revoked');
    assert.equal(revokedSession.resources.length, 0);
    await waitFor(() => !isAlive(revokeBgPid), 8000, 'revoked session terminal child killed');
    await waitFor(() => !isAlive(revokeBrowserPid), 8000, 'revoked session browser killed');
    assert.equal((await h.mcpRpc(agent2.token, 'tools/list', {})).status, 401);

    // --- (5) node crash (SIGKILL): orphan processes cleaned on node restart ---
    await sendLine(h, agent.token, addr, terminalId, 'sleep 600 & echo ORPHAN=$!');
    let orphanChildPid = null;
    await waitFor(async () => {
      const out = await h.toolOk(agent.token, 'terminal_read_output', {
        ...addr,
        machine_id: machineId,
        terminal_id: terminalId,
      });
      const m = out.output.match(/ORPHAN=(\d+)/);
      if (m) {
        orphanChildPid = Number(m[1]);
        return true;
      }
      return false;
    }, 8000, 'orphan child pid');
    const launchCrash = await h.toolOk(agent.token, 'browser_launch', {
      ...addr,
      machine_id: machineId,
      browser_id: 'chromium',
      headless: true,
    });
    const crashBrowserPid = launchCrash.session.pid;
    // Spawn a tracked stray process through the node CLI, then SIGKILL the CLI
    // parent so the child is a guaranteed orphan listed in the stray registry.
    const strayCli = spawn(
      NODE_BIN,
      ['--state-dir', h.stateDir, 'spawn', '--', 'sleep', '583'],
      { env: h.env, stdio: ['ignore', 'pipe', 'pipe'] }
    );
    let strayOut = '';
    strayCli.stdout.on('data', (d) => (strayOut += d.toString()));
    await waitFor(() => /spawned pid (\d+)/.test(strayOut), 5000, 'stray spawn output');
    straySleepPid = Number(strayOut.match(/spawned pid (\d+)/)[1]);
    strayCli.kill('SIGKILL');
    await waitFor(() => strayCli.exitCode !== null || strayCli.signalCode !== null, 3000, 'stray cli exit');
    assert.ok(isAlive(straySleepPid), 'stray sleep survives its CLI parent');
    const registryFile = path.join(h.stateDir, 'stray-processes.json');
    const registryBefore = fs.existsSync(registryFile) ? fs.readFileSync(registryFile, 'utf8') : '';
    const registeredPids = [...registryBefore.matchAll(/"pid":\s*(\d+)/g)].map((m) => Number(m[1]));
    assert.ok(registeredPids.includes(crashBrowserPid), 'browser is in the stray registry');
    assert.ok(registeredPids.includes(straySleepPid), 'spawned stray is in the stray registry');
    assert.ok(isAlive(crashBrowserPid));
    // Crash the node process harshly.
    h.nodeProc.kill('SIGKILL');
    await waitFor(() => h.nodeProc.exitCode !== null || h.nodeProc.signalCode !== null, 5000, 'node crashed');
    await waitFor(() => !h.panel.terminals.isOnline(machineId), 3000, 'panel sees crashed node offline');
    assert.ok(isAlive(straySleepPid), 'registered stray outlives the crashed node');
    assert.ok(isAlive(crashBrowserPid), 'orphan browser outlives the crashed node');

    // Restart the node with the same state dir: startup stray cleanup must kill orphans.
    const proc2 = h.startNode();
    await waitFor(() => h.panel.terminals.isOnline(machineId), 10_000, 'restarted node online');
    await waitFor(() => !isAlive(orphanChildPid), 8000, 'orphan terminal child cleaned on node restart');
    await waitFor(() => !isAlive(straySleepPid), 8000, 'registered stray cleaned on node restart');
    await waitFor(() => !isAlive(crashBrowserPid), 8000, 'orphan browser cleaned on node restart');
    for (const pid of registeredPids) {
      assert.equal(isAlive(pid), false, `registered stray pid ${pid} must be dead after restart cleanup`);
    }
    await waitFor(async () => {
      const out = await h.toolOk(agent.token, 'terminal_list', addr);
      const t = out.terminals.find((x) => x.terminal_id === terminalId);
      return t && t.state === 'lost';
    }, 5000, 'lost terminal reported honestly to MCP');
    const lostType = await h.toolErr(agent.token, 'terminal_type', {
      ...addr,
      machine_id: machineId,
      terminal_id: terminalId,
      text: 'echo ghost',
    });
    assert.equal(lostType.error, 'terminal_not_found');
    const lostEnd = await h.toolOk(agent.token, 'terminal_end', {
      ...addr,
      machine_id: machineId,
      terminal_id: terminalId,
    });
    assert.equal(lostEnd.already_gone, true);
    const staleBrowserClose = await h.toolOk(agent.token, 'browser_close', {
      ...addr,
      machine_id: machineId,
    });
    assert.equal(staleBrowserClose.already_gone, true);
    const archivedAfterCrash = await h.toolOk(agent.token, 'archive_work_session', addr);
    assert.equal(archivedAfterCrash.cleanup_verified, true);
    assert.equal(archivedAfterCrash.session.resources.length, 0);
    assert.ok(!isAlive(orphanChildPid));

    await h.stopNode(proc2, 'SIGINT');
    // After a clean node stop nothing from the registry may remain alive.
    for (const pid of registeredPids) assert.equal(isAlive(pid), false);
    assert.ok(!isAlive(orphanChildPid));
    assert.ok(!isAlive(crashBrowserPid));

    // Feature-01 revocation contract: a revoked machine key stops the reconnect
    // loop and exits with a clear log line instead of retrying forever.
    const proc3 = h.startNode();
    await waitFor(() => h.panel.terminals.isOnline(machineId), 10_000, 'node online before revoke');
    const logStart = h.nodeLogs.length;
    const revokeRes = await h.api('DELETE', `/api/machines/${machineId}`);
    assert.equal(revokeRes.status, 200);
    await waitFor(() => proc3.exitCode !== null || proc3.signalCode !== null, 5000, 'revoked node exits');
    assert.equal(proc3.exitCode, 0, 'revoked node exits cleanly after local cleanup');
    const revokeLog = h.nodeLogs.slice(logStart).join('');
    assert.match(revokeLog, /revoked or rejected/);
    assert.doesNotMatch(revokeLog, /reconnecting in/);
    const machinesAfterRevoke = (await h.apiJson('GET', '/api/machines')).body.machines;
    assert.equal(machinesAfterRevoke.length, 0);
  } finally {
    if (straySleepPid && isAlive(straySleepPid)) {
      try {
        process.kill(straySleepPid, 'SIGKILL');
      } catch {
        // ignore
      }
    }
    await h.cleanup();
  }
});
