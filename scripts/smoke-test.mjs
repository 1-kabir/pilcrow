#!/usr/bin/env node
// End-to-end assembly smoke test: boots the real panel server and the real
// pilcrow-node binary on ephemeral ports in a temp data dir, exercises auth and
// one real call per feature area, then tears everything down and asserts no
// stray processes or ports remain. No panel UI and no real browser is used.
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function waitFor(fn, timeoutMs = 10_000, label = 'condition') {
  const deadline = Date.now() + timeoutMs;
  let last;
  while (Date.now() < deadline) {
    try {
      const value = await fn();
      if (value) return value;
      last = value;
    } catch (err) {
      last = err.message;
    }
    await sleep(50);
  }
  throw new Error(`timed out waiting for ${label} (last=${String(last)})`);
}

function isPidAlive(pid) {
  if (!pid) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (err) {
    return err.code === 'EPERM';
  }
}

function isGroupAlive(pgid) {
  if (!pgid) return false;
  try {
    process.kill(-pgid, 0);
    return true;
  } catch (err) {
    return err.code === 'EPERM';
  }
}

function canBind(port, host = '127.0.0.1') {
  return new Promise((resolve) => {
    const server = net.createServer();
    let done = false;
    const finish = (value) => {
      if (done) return;
      done = true;
      resolve(value);
    };
    server.once('error', () => finish(false));
    server.listen(port, host, () => {
      server.close(() => finish(true));
    });
  });
}

function findNodeBin() {
  const candidates = [
    process.env.PILCROW_NODE_BIN,
    path.join(ROOT, 'node', 'target', 'debug', 'pilcrow-node'),
    path.join(ROOT, 'node', 'target', 'release', 'pilcrow-node'),
  ].filter(Boolean);
  for (const c of candidates) {
    if (fs.existsSync(c)) return c;
  }
  const env = { ...process.env, PATH: `${path.join(os.homedir(), '.cargo', 'bin')}:${process.env.PATH}` };
  const proc = spawnSync('cargo', ['build', '--manifest-path', path.join(ROOT, 'node', 'Cargo.toml')], {
    stdio: 'inherit',
    env,
  });
  if (proc.status !== 0) throw new Error('cargo build failed and pilcrow-node binary is missing');
  for (const c of candidates) {
    if (fs.existsSync(c)) return c;
  }
  throw new Error('pilcrow-node binary not found after build');
}

async function stopGroup(proc, label, logs) {
  if (!proc || proc.exitCode !== null || proc.signalCode) return;
  try {
    process.kill(-proc.pid, 'SIGTERM');
  } catch {
    try {
      proc.kill('SIGTERM');
    } catch {
      // already gone
    }
  }
  try {
    await waitFor(() => proc.exitCode !== null || proc.signalCode !== null, 5000, `${label} exit`);
  } catch {
    try {
      process.kill(-proc.pid, 'SIGKILL');
    } catch {
      try {
        proc.kill('SIGKILL');
      } catch {
        // already gone
      }
    }
    await waitFor(() => proc.exitCode !== null || proc.signalCode !== null, 3000, `${label} kill`);
  }
  if (isGroupAlive(proc.pid)) {
    try {
      process.kill(-proc.pid, 'SIGKILL');
    } catch {
      // gone
    }
    await waitFor(() => !isGroupAlive(proc.pid), 3000, `${label} process group gone`);
  }
}

const NODE_BIN = findNodeBin();
const tempRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'pilcrow-smoke-'));
const tempHome = path.join(tempRoot, 'home');
const panelData = path.join(tempRoot, 'panel-data');
const nodeState = path.join(tempRoot, 'node-state');
const workRoot = path.join(tempRoot, 'work');
fs.mkdirSync(tempHome, { recursive: true });
fs.mkdirSync(workRoot, { recursive: true });

const baseEnv = { ...process.env };
for (const key of Object.keys(baseEnv)) {
  if (key.startsWith('PILCROW_')) delete baseEnv[key];
}
delete baseEnv.DISPLAY;
delete baseEnv.WAYLAND_DISPLAY;

const adminUser = 'smoke';
const adminPassword = crypto.randomBytes(12).toString('base64url');
const panelLogs = [];
const nodeLogs = [];
let panelProc = null;
let nodeProc = null;
let panelPort = null;
let machineId = null;
let sleeper = null;
let agentToken = null;
let sessionId = null;
let terminalId = null;

function tail(logs) {
  return logs.join('').slice(-4000);
}

let exitCode = 0;
try {
  // --- start panel on an ephemeral port ---
  panelProc = spawn(process.execPath, [path.join(ROOT, 'panel', 'src', 'server.js')], {
    env: {
      ...baseEnv,
      HOME: tempHome,
      PILCROW_HOST: '127.0.0.1',
      PILCROW_PORT: '0',
      PILCROW_DATA_DIR: panelData,
      PILCROW_DB: path.join(panelData, 'smoke.sqlite'),
      PILCROW_ADMIN_USER: adminUser,
      PILCROW_ADMIN_PASSWORD: adminPassword,
      PILCROW_LOG_LEVEL: 'info',
      PILCROW_HEARTBEAT_INTERVAL_MS: '200',
      PILCROW_OFFLINE_AFTER_MS: '1500',
      PILCROW_SWEEP_INTERVAL_MS: '100',
    },
    detached: true,
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  const collectPanel = (data) => {
    panelLogs.push(data.toString());
    const match = /listening on http:\/\/[^:]+:(\d+)/.exec(panelLogs.join(''));
    if (match) panelPort = Number(match[1]);
  };
  panelProc.stdout.on('data', collectPanel);
  panelProc.stderr.on('data', collectPanel);

  await waitFor(
    () => {
      if (panelProc.exitCode !== null) throw new Error(`panel exited (${panelProc.exitCode}): ${tail(panelLogs)}`);
      return panelPort;
    },
    10_000,
    'panel listening'
  );
  const base = `http://127.0.0.1:${panelPort}`;
  console.log(`PASS panel listening on ephemeral port ${panelPort} (data dir ${tempRoot})`);

  // --- panel health/readiness ---
  const healthRes = await fetch(`${base}/healthz`);
  assert.equal(healthRes.status, 200);
  const health = await healthRes.json();
  assert.equal(health.ok, true);
  assert.equal(health.service, 'pilcrow-panel');
  assert.equal(health.version, '0.1.0');
  assert.equal(health.protocol_version, '1.0');
  assert.equal(typeof health.uptime_ms, 'number');
  assert.equal(health.features.terminal, true);
  assert.equal(health.features.files, true);
  assert.equal(health.features.system, true);
  assert.equal(health.features.browser, true);
  assert.equal(health.features.mcp, true);
  assert.equal(health.features.work_sessions, true);
  assert.equal(health.features.ui, false);
  const readyRes = await fetch(`${base}/readyz`);
  assert.equal(readyRes.status, 200);
  const ready = await readyRes.json();
  assert.equal(ready.ready, true);
  assert.equal(ready.machines.total, 0);
  console.log(`PASS panel /healthz + /readyz report version ${health.version}, protocol ${health.protocol_version}, features`);

  // --- auth ---
  assert.equal((await fetch(`${base}/api/machines`)).status, 401);
  const loginRes = await fetch(`${base}/login`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ username: adminUser, password: adminPassword }),
  });
  assert.equal(loginRes.status, 200);
  const cookie = loginRes.headers.get('set-cookie').split(';')[0];
  const api = async (method, pathname, body) => {
    const headers = { cookie };
    let payload;
    if (body !== undefined) {
      headers['content-type'] = 'application/json';
      payload = JSON.stringify(body);
    }
    const res = await fetch(`${base}${pathname}`, { method, headers, body: payload });
    const text = await res.text();
    let parsed = null;
    try {
      parsed = text ? JSON.parse(text) : null;
    } catch {
      parsed = { raw: text };
    }
    return { status: res.status, body: parsed };
  };
  const machinesUnauth = await fetch(`${base}/api/machines`);
  assert.equal(machinesUnauth.status, 401);
  const tokenRes = await api('POST', '/api/enrolment-tokens', { label: 'smoke' });
  assert.equal(tokenRes.status, 201);
  assert.match(tokenRes.body.token, /^pc_enr_/);
  const ttlApprox = tokenRes.body.expires_at - Date.now();
  assert.ok(ttlApprox > 14 * 60 * 1000 && ttlApprox <= 15 * 60 * 1000 + 5000, 'default enrolment token TTL is 15 min');
  console.log('PASS auth: login cookie, unauth rejected, 15-minute one-time enrolment token issued');

  // --- enrol + start node ---
  const nodeEnv = { ...baseEnv, HOME: tempHome, PILCROW_LOG_LEVEL: 'info' };
  const enroll = spawnSync(
    NODE_BIN,
    ['--state-dir', nodeState, 'enroll', '--panel', base, '--token', tokenRes.body.token, '--name', 'smoke-box'],
    { env: nodeEnv, encoding: 'utf8' }
  );
  assert.equal(enroll.status, 0, `enroll failed: ${enroll.stderr || enroll.stdout}`);
  nodeProc = spawn(NODE_BIN, ['--state-dir', nodeState, 'run'], {
    env: nodeEnv,
    detached: true,
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  nodeProc.stdout.on('data', (d) => nodeLogs.push(d.toString()));
  nodeProc.stderr.on('data', (d) => nodeLogs.push(d.toString()));

  const machines = await waitFor(
    async () => {
      if (nodeProc.exitCode !== null) throw new Error(`node exited (${nodeProc.exitCode}): ${tail(nodeLogs)}`);
      const r = await api('GET', '/api/machines');
      const list = r.body?.machines || [];
      return list.length === 1 && list[0].online ? list : null;
    },
    10_000,
    'node online'
  );
  machineId = machines[0].id;
  assert.equal(machines[0].name, 'smoke-box');

  const nodeHealth = await waitFor(() => {
    const r = spawnSync(NODE_BIN, ['--state-dir', nodeState, 'health', '--json'], {
      env: nodeEnv,
      encoding: 'utf8',
    });
    if (r.status !== 0) return null;
    try {
      const parsed = JSON.parse(r.stdout);
      return parsed.ok ? parsed : null;
    } catch {
      return null;
    }
  }, 10_000, 'node health ok');
  assert.equal(nodeHealth.connected, true);
  assert.equal(nodeHealth.version, '0.1.0');
  assert.equal(nodeHealth.protocol_version, '1.0');
  assert.equal(nodeHealth.panel.reachable, true);
  assert.equal(nodeHealth.panel.version, '0.1.0');
  assert.equal(nodeHealth.panel.protocol_version, '1.0');
  assert.equal(nodeHealth.panel.compatible, true);
  assert.equal(typeof nodeHealth.uptime_ms, 'number');
  assert.deepEqual(nodeHealth.features, ['terminal', 'files', 'system', 'browser']);
  console.log(`PASS node enrolled and online; node health: version ${nodeHealth.version}, protocol ${nodeHealth.protocol_version}, panel compatible`);

  // --- MCP + work session ---
  const agentRes = await api('POST', '/api/agent-tokens', { agent_name: 'smoke-agent' });
  assert.equal(agentRes.status, 201);
  agentToken = agentRes.body.token;
  assert.match(agentToken, /^pc_ag_/);
  let rpcId = 1;
  const mcpRpc = async (method, params = {}) => {
    const res = await fetch(`${base}/mcp`, {
      method: 'POST',
      headers: { authorization: `Bearer ${agentToken}`, 'content-type': 'application/json' },
      body: JSON.stringify({ jsonrpc: '2.0', id: rpcId++, method, params }),
    });
    const text = await res.text();
    return { status: res.status, body: text ? JSON.parse(text) : null };
  };
  const tool = async (name, args = {}) => {
    const r = await mcpRpc('tools/call', { name, arguments: args });
    assert.equal(r.status, 200);
    assert.ok(r.body?.result, `tool ${name} failed: ${JSON.stringify(r.body)}`);
    assert.equal(r.body.result.isError, undefined, `tool ${name} error: ${JSON.stringify(r.body.result)}`);
    return r.body.result.structuredContent;
  };
  const init = await mcpRpc('initialize', { protocolVersion: '2025-03-26', clientInfo: { name: 'smoke', version: '0.1.0' } });
  assert.equal(init.status, 200);
  assert.equal(init.body.result.serverInfo.name, 'pilcrow');
  const listed = await mcpRpc('tools/list', {});
  assert.ok(listed.body.result.tools.length >= 28);
  const session = await tool('create_work_session', {});
  sessionId = session.session_id;
  assert.match(sessionId, /^ws_/);
  assert.equal(session.ttl_days, 14);
  assert.equal(session.expires_at - session.created_at, 14 * 24 * 60 * 60 * 1000);
  const sessionView = await tool('get_work_session', { session_id: sessionId });
  assert.equal(sessionView.status, 'active');
  assert.equal(sessionView.active_ttl_days, 14);
  console.log(`PASS MCP initialize + tools/list (${listed.body.result.tools.length} tools) + active work session ${sessionId} (14-day TTL)`);

  // --- terminal (real PTY on node through MCP) ---
  const term = await tool('terminal_start', {
    session_id: sessionId,
    machine_id: machineId,
    name: 'smoke-term',
    cols: 80,
    rows: 24,
  });
  terminalId = term.terminal_id;
  await tool('terminal_type', {
    session_id: sessionId,
    machine_id: machineId,
    terminal_id: terminalId,
    text: 'echo SMOKE_TERMINAL_OK',
  });
  await tool('terminal_key', {
    session_id: sessionId,
    machine_id: machineId,
    terminal_id: terminalId,
    key: 'enter',
  });
  await waitFor(async () => {
    const out = await tool('terminal_read_output', {
      session_id: sessionId,
      machine_id: machineId,
      terminal_id: terminalId,
    });
    return out.output.includes('SMOKE_TERMINAL_OK');
  }, 8000, 'terminal output');
  console.log(`PASS terminal relay: PTY terminal ${terminalId} typed command and read output`);

  // --- files (real filesystem on node through MCP) ---
  const smokeFile = path.join(workRoot, 'smoke.txt');
  const saved = await tool('files_save', {
    session_id: sessionId,
    machine_id: machineId,
    path: smokeFile,
    content: 'smoke file content\n',
  });
  assert.ok(saved.hash);
  assert.equal(fs.readFileSync(smokeFile, 'utf8'), 'smoke file content\n');
  const readBack = await tool('files_read', {
    session_id: sessionId,
    machine_id: machineId,
    path: smokeFile,
  });
  assert.equal(readBack.content, 'smoke file content\n');
  const ls = await tool('files_list', {
    session_id: sessionId,
    machine_id: machineId,
    path: workRoot,
    search: 'smoke',
  });
  assert.ok(ls.entries.some((e) => e.name === 'smoke.txt'));
  console.log('PASS files relay: save/read/list on the node filesystem');

  // --- system info + processes (real node sampler) ---
  const sub = await api('POST', '/api/system/subscribe', { machine_id: machineId, interval_ms: 200 });
  assert.equal(sub.status, 200);
  const metrics = await waitFor(async () => {
    const r = await api('GET', `/api/system/metrics?machine_id=${machineId}`);
    return r.status === 200 && r.body.live && r.body.metrics ? r.body : null;
  }, 8000, 'live system metrics');
  assert.ok(metrics.metrics.memory.total_bytes > 0);
  sleeper = spawn('sleep', ['30'], { stdio: 'ignore' });
  const sleeperPid = sleeper.pid;
  const procs = await waitFor(async () => {
    const r = await api('GET', `/api/system/processes?machine_id=${machineId}&search=${sleeperPid}`);
    return r.status === 200 && r.body.processes?.some((p) => p.pid === sleeperPid) ? r.body : null;
  }, 8000, 'process list contains sleeper');
  assert.ok(procs.returned >= 1);
  process.kill(sleeperPid, 'SIGKILL');
  await waitFor(() => !isPidAlive(sleeperPid), 3000, 'sleeper exited');
  sleeper = null;
  const unsub = await api('POST', '/api/system/unsubscribe', { subscription_id: sub.body.subscription_id });
  assert.equal(unsub.status, 200);
  console.log(`PASS system info + processes: live CPU/RAM metrics and process list (saw pid ${sleeperPid})`);

  // --- browser relay status (no browser launch; fake/real browser is out of scope here) ---
  const browserStatus = await api('GET', `/api/browser/status?machine_id=${machineId}`);
  assert.equal(browserStatus.status, 200);
  assert.equal(browserStatus.body.machine_id, machineId);
  assert.equal(browserStatus.body.node_online, true);
  assert.equal(browserStatus.body.stale, false);
  assert.ok('session' in browserStatus.body);
  console.log('PASS browser relay status: /api/browser/status answered from the live node (no browser launched)');

  // --- archive the work session (verified cleanup kills the PTY) ---
  const archived = await tool('archive_work_session', { session_id: sessionId });
  assert.equal(archived.cleanup_verified, true);
  assert.equal(archived.session.status, 'archived');
  assert.equal(archived.session.resources.length, 0);
  sessionId = null;
  console.log('PASS work session archive: cleanup verified, terminal ended');

  assert.equal(panelProc.exitCode, null);
  assert.equal(nodeProc.exitCode, null);
} catch (err) {
  exitCode = 1;
  console.error(`FAIL smoke test: ${err.message}`);
  if (panelLogs.length) console.error(`--- panel log tail ---\n${tail(panelLogs)}`);
  if (nodeLogs.length) console.error(`--- node log tail ---\n${tail(nodeLogs)}`);
  if (sleeper && isPidAlive(sleeper.pid)) {
    try {
      process.kill(sleeper.pid, 'SIGKILL');
    } catch {
      // ignore
    }
  }
} finally {
  // --- teardown: stop both, verify no strays and ports freed ---
  const teardownErrors = [];
  try {
    await stopGroup(nodeProc, 'node', nodeLogs);
  } catch (err) {
    teardownErrors.push(`node stop failed: ${err.message}`);
  }
  try {
    await stopGroup(panelProc, 'panel', panelLogs);
  } catch (err) {
    teardownErrors.push(`panel stop failed: ${err.message}`);
  }
  if (nodeProc?.pid && isGroupAlive(nodeProc.pid)) teardownErrors.push(`node process group ${nodeProc.pid} still alive`);
  if (panelProc?.pid && isGroupAlive(panelProc.pid)) teardownErrors.push(`panel process group ${panelProc.pid} still alive`);
  if (nodeProc?.pid && isPidAlive(nodeProc.pid)) teardownErrors.push(`node pid ${nodeProc.pid} still alive`);
  if (panelProc?.pid && isPidAlive(panelProc.pid)) teardownErrors.push(`panel pid ${panelProc.pid} still alive`);
  if (panelPort) {
    if (!(await canBind(panelPort))) teardownErrors.push(`panel port ${panelPort} is still bound`);
  }
  const strays = spawnSync(NODE_BIN, ['--state-dir', nodeState, 'cleanup-strays'], {
    env: { ...baseEnv, HOME: tempHome },
    encoding: 'utf8',
  });
  if (strays.status !== 0 || !/no stray processes/.test(strays.stdout || '')) {
    teardownErrors.push(`stray cleanup not clean: ${strays.stdout || strays.stderr}`);
  }
  if (teardownErrors.length) {
    exitCode = 1;
    for (const msg of teardownErrors) console.error(`FAIL teardown: ${msg}`);
  } else {
    console.log(`PASS teardown: panel + node stopped, port ${panelPort} freed, no child process group alive, stray registry clean`);
    fs.rmSync(tempRoot, { recursive: true, force: true });
  }
}
if (exitCode === 0) console.log('PASS smoke test: all checks passed');
process.exit(exitCode);
