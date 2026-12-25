// Assembly-readiness tests: unified config validation, panel health/readiness,
// protocol mismatch rejection (panel and node), and the one-command local dev
// script (start panel + node, readiness output, clean shutdown, port freed).
import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { WebSocket } from 'ws';
import { loadConfig, ConfigError, PANEL_VERSION, PANEL_PROTOCOL_VERSION } from '../src/config.js';
import { openDb } from '../src/db.js';
import { createEnrolmentToken, exchangeEnrolmentToken } from '../src/tokens.js';
import { createPanel } from '../src/server.js';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const PANEL_ROOT = path.resolve(HERE, '..');
const REPO_ROOT = path.resolve(PANEL_ROOT, '..');
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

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
    await sleep(40);
  }
  throw new Error(`timed out waiting for ${label} (last=${String(last)})`);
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
  const env = { ...process.env, PATH: `${path.join(os.homedir(), '.cargo', 'bin')}:${process.env.PATH}` };
  const proc = spawnSync('cargo', ['build', '--manifest-path', path.join(REPO_ROOT, 'node', 'Cargo.toml')], {
    stdio: 'inherit',
    env,
  });
  if (proc.status !== 0) throw new Error('cargo build failed');
  for (const c of candidates) {
    if (fs.existsSync(c)) return c;
  }
  throw new Error('pilcrow-node binary not found after build');
}

const NODE_BIN = findNodeBin();

function freePort() {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.once('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const { port } = server.address();
      server.close(() => resolve(port));
    });
  });
}

function canBind(port, host = '127.0.0.1') {
  return new Promise((resolve) => {
    const server = net.createServer();
    server.once('error', () => resolve(false));
    server.listen(port, host, () => server.close(() => resolve(true)));
  });
}

function openWs(url, headers = {}) {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(url, { headers });
    const messages = [];
    ws.on('message', (data) => {
      const text = data.toString();
      try {
        messages.push(JSON.parse(text));
      } catch {
        messages.push({ raw: text });
      }
    });
    ws.once('open', () => resolve({ ws, messages }));
    ws.once('error', reject);
    ws.once('unexpected-response', (_req, res) => {
      let body = '';
      res.on('data', (chunk) => (body += chunk.toString()));
      res.on('end', () => {
        const err = new Error(`upgrade failed: ${res.statusCode}`);
        err.statusCode = res.statusCode;
        err.body = body;
        reject(err);
      });
    });
  });
}

test('unified config: sane defaults, env overrides, fail-fast validation', () => {
  const defaults = loadConfig({});
  assert.equal(defaults.host, '127.0.0.1');
  assert.equal(defaults.port, 8787);
  assert.equal(defaults.logLevel, 'info');
  assert.equal(defaults.heartbeatIntervalMs, 15000);
  assert.equal(defaults.offlineAfterMs, 45000);
  assert.equal(defaults.sweepIntervalMs, 5000);
  assert.equal(defaults.adminUser, null);
  assert.equal(defaults.adminPassword, null);
  assert.equal(defaults.dbPath, path.join(PANEL_ROOT, 'data', 'pilcrow.sqlite'));

  const custom = loadConfig({
    PILCROW_HOST: '0.0.0.0',
    PILCROW_PORT: '0',
    PILCROW_DATA_DIR: '/tmp/pilcrow-test-data',
    PILCROW_LOG_LEVEL: 'debug',
    PILCROW_ADMIN_USER: 'kabir',
    PILCROW_ADMIN_PASSWORD: 'longenoughpassword',
  });
  assert.equal(custom.host, '0.0.0.0');
  assert.equal(custom.port, 0);
  assert.equal(custom.dataDir, '/tmp/pilcrow-test-data');
  assert.equal(custom.dbPath, path.join('/tmp/pilcrow-test-data', 'pilcrow.sqlite'));
  assert.equal(custom.logLevel, 'debug');
  assert.equal(custom.adminUser, 'kabir');

  const dbOverride = loadConfig({ PILCROW_DB: '/tmp/pilcrow-test-data/custom.sqlite' });
  assert.equal(dbOverride.dbPath, '/tmp/pilcrow-test-data/custom.sqlite');

  const bad = [
    [{ PILCROW_PORT: 'abc' }, /PILCROW_PORT must be an integer/],
    [{ PILCROW_PORT: '70000' }, /PILCROW_PORT must be between 0 and 65535/],
    [{ PILCROW_LOG_LEVEL: 'trace' }, /PILCROW_LOG_LEVEL must be one of/],
    [{ PILCROW_ADMIN_USER: 'kabir' }, /PILCROW_ADMIN_PASSWORD is required/],
    [{ PILCROW_ADMIN_PASSWORD: 'longenoughpassword' }, /PILCROW_ADMIN_USER is required/],
    [{ PILCROW_ADMIN_USER: 'kabir', PILCROW_ADMIN_PASSWORD: 'short' }, /at least 8 characters/],
    [{ PILCROW_HEARTBEAT_INTERVAL_MS: '2000', PILCROW_OFFLINE_AFTER_MS: '1000' }, /must be greater than/],
    [{ PILCROW_HOST: 'bad host' }, /PILCROW_HOST must not contain whitespace/],
  ];
  for (const [env, pattern] of bad) {
    assert.throws(() => loadConfig(env), (err) => {
      assert.ok(err instanceof ConfigError, `expected ConfigError for ${JSON.stringify(env)}`);
      assert.match(err.message, pattern);
      return true;
    });
  }
});

test('panel /healthz + /readyz and protocol mismatch rejection are loud', async () => {
  const db = openDb(':memory:');
  const now = 1_700_000_000_000;
  const panel = createPanel({ db, now: () => now });
  const { port } = await panel.listen(0, '127.0.0.1');
  const base = `http://127.0.0.1:${port}`;
  const token = createEnrolmentToken(db, { label: 'assembly', now });
  const exchanged = exchangeEnrolmentToken(
    db,
    token.token,
    { name: 'Assembly Box', hostname: 'asm', os: 'linux', nodeVersion: '0.1.0' },
    { now, wsUrl: `ws://127.0.0.1:${port}/node/ws` }
  );
  assert.equal(exchanged.ok, true);
  const auth = {
    'x-pilcrow-machine-id': exchanged.machine.id,
    authorization: `Bearer ${exchanged.machine.key}`,
  };

  try {
    const healthRes = await fetch(`${base}/healthz`);
    assert.equal(healthRes.status, 200);
    const health = await healthRes.json();
    assert.equal(health.ok, true);
    assert.equal(health.version, PANEL_VERSION);
    assert.equal(health.protocol_version, PANEL_PROTOCOL_VERSION);
    assert.equal(health.features.terminal, true);
    assert.equal(health.features.ui, false);
    assert.equal(typeof health.uptime_ms, 'number');

    const readyRes = await fetch(`${base}/readyz`);
    assert.equal(readyRes.status, 200);
    const ready = await readyRes.json();
    assert.equal(ready.ready, true);
    assert.equal(ready.machines.total, 1);
    assert.equal(ready.machines.online, 0);

    // Incompatible header is rejected before the WebSocket upgrade with 426.
    await assert.rejects(
      openWs(`ws://127.0.0.1:${port}/node/ws`, { ...auth, 'x-pilcrow-protocol': '2.0' }),
      (err) => {
        assert.equal(err.statusCode, 426);
        assert.match(err.body, /protocol_version_mismatch/);
        assert.match(err.body, /Upgrade panel and node/);
        return true;
      }
    );

    // A compatible handshake that sends an incompatible hello is closed 4002
    // with a clear error and is not marked online.
    const opened = await openWs(`ws://127.0.0.1:${port}/node/ws`, {
      ...auth,
      'x-pilcrow-protocol': '1.0',
    });
    const welcome = await waitFor(
      () => opened.messages.find((m) => m.type === 'welcome'),
      3000,
      'welcome'
    );
    assert.equal(welcome.protocol_version, '1.0');
    assert.equal(welcome.panel_version, PANEL_VERSION);
    const closed = new Promise((resolve) => {
      opened.ws.once('close', (code, reason) => resolve({ code, reason: reason.toString() }));
    });
    opened.ws.send(
      JSON.stringify({
        type: 'hello',
        hostname: 'old-node',
        os: 'linux',
        node_version: '0.0.1',
        protocol_version: '2.0',
      })
    );
    const closeInfo = await closed;
    assert.equal(closeInfo.code, 4002);
    assert.match(closeInfo.reason, /protocol_mismatch/);
    assert.ok(opened.messages.some((m) => m.type === 'error' && m.code === 'protocol_mismatch'));

    // Missing protocol_version (older node) is also rejected loudly.
    const legacy = await openWs(`ws://127.0.0.1:${port}/node/ws`, auth);
    await waitFor(() => legacy.messages.find((m) => m.type === 'welcome'), 3000, 'legacy welcome');
    const legacyClosed = new Promise((resolve) => {
      legacy.ws.once('close', (code) => resolve(code));
    });
    legacy.ws.send(JSON.stringify({ type: 'hello', hostname: 'legacy', os: 'linux', node_version: '0.0.1' }));
    assert.equal(await legacyClosed, 4002);
    await waitFor(() => panel.presence.listMachines()[0]?.online === false, 2000, 'machine offline after mismatch close');
    const machines = panel.presence.listMachines();
    assert.equal(machines[0].online, false);
  } finally {
    await panel.close();
    db.close();
  }
});

test('node exits loudly on protocol 426 instead of retrying silently', async () => {
  const server = http.createServer((_req, res) => {
    res.writeHead(426, { 'content-type': 'text/plain' });
    res.end('protocol_version_mismatch: panel supports 2.0, peer offered 1.0');
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address();
  const stateDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pilcrow-proto-mismatch-'));
  fs.writeFileSync(
    path.join(stateDir, 'node.json'),
    JSON.stringify({
      panel_url: `http://127.0.0.1:${port}`,
      machine_id: 'm_proto_test',
      machine_key: 'pc_mk_proto_test',
      ws_url: `ws://127.0.0.1:${port}/node/ws`,
      enrolled_at: Date.now(),
    })
  );
  try {
    const proc = spawn(NODE_BIN, ['--state-dir', stateDir, 'run'], {
      env: { ...process.env, PILCROW_LOG_LEVEL: 'info' },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let output = '';
    proc.stdout.on('data', (d) => (output += d.toString()));
    proc.stderr.on('data', (d) => (output += d.toString()));
    const code = await new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        proc.kill('SIGKILL');
        reject(new Error(`node did not exit on 426; output=${output}`));
      }, 5000);
      proc.once('exit', (exitCode) => {
        clearTimeout(timer);
        resolve(exitCode);
      });
    });
    assert.notEqual(code, 0, 'node must exit nonzero on protocol mismatch');
    assert.match(output, /protocol mismatch/i);
    assert.match(output, /426/);
    assert.doesNotMatch(output, /reconnecting in/);
    assert.match(output, /Upgrade panel and node|upgrade panel and node/);
  } finally {
    await new Promise((resolve) => server.close(resolve));
    fs.rmSync(stateDir, { recursive: true, force: true });
  }
});

test('run-local script starts panel + node, prints readiness, and stops cleanly', async () => {
  const port = await freePort();
  const devDir = fs.mkdtempSync(path.join(os.tmpdir(), 'pilcrow-run-local-'));
  const env = { ...process.env };
  for (const key of Object.keys(env)) {
    if (key.startsWith('PILCROW_')) delete env[key];
  }
  Object.assign(env, {
    PILCROW_PORT: String(port),
    PILCROW_DEV_DIR: devDir,
    PILCROW_NODE_BIN: NODE_BIN,
    PILCROW_ADMIN_PASSWORD: 'assemblylocalpass1',
    PILCROW_LOG_LEVEL: 'info',
  });
  const proc = spawn('bash', [path.join(REPO_ROOT, 'scripts', 'run-local.sh')], {
    env,
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  let output = '';
  proc.stdout.on('data', (d) => (output += d.toString()));
  proc.stderr.on('data', (d) => (output += d.toString()));
  try {
    const readyLine = await waitFor(() => {
      if (proc.exitCode !== null) throw new Error(`run-local exited early (${proc.exitCode}): ${output}`);
      const line = output.split('\n').find((l) => l.startsWith('PILCROW_DEV_READY '));
      return line || null;
    }, 20_000, 'run-local readiness');
    assert.match(output, /Pilcrow local dev is ready\./);
    assert.match(output, new RegExp(`Panel URL:\\s+http://127\\.0\\.0\\.1:${port}`));
    assert.match(output, /Login:\s+admin \/ assemblylocalpass1/);
    const panelPid = Number(/panel_pid=(\d+)/.exec(readyLine)[1]);
    const nodePid = Number(/node_pid=(\d+)/.exec(readyLine)[1]);
    assert.ok(panelPid > 0 && nodePid > 0);

    const health = await (await fetch(`http://127.0.0.1:${port}/healthz`)).json();
    assert.equal(health.ok, true);
    assert.equal(health.protocol_version, '1.0');
    const ready = await (await fetch(`http://127.0.0.1:${port}/readyz`)).json();
    assert.equal(ready.machines.online, 1);

    proc.kill('SIGTERM');
    await waitFor(() => proc.exitCode !== null || proc.signalCode !== null, 10_000, 'run-local exit');
    assert.equal(proc.exitCode, 0, `expected clean exit 0, got ${proc.exitCode} signal ${proc.signalCode}: ${output}`);
    assert.match(output, /stopped cleanly; port \d+ freed, no orphan processes/);
    assert.equal(await canBind(port), true, 'panel port must be free after cleanup');
    for (const pid of [panelPid, nodePid]) {
      assert.throws(() => process.kill(pid, 0), /ESRCH/, `pid ${pid} must be gone`);
    }
    const strays = spawnSync(NODE_BIN, ['--state-dir', path.join(devDir, 'node'), 'cleanup-strays'], {
      encoding: 'utf8',
    });
    assert.equal(strays.status, 0);
    assert.match(strays.stdout, /no stray processes/);
  } finally {
    if (proc.exitCode === null && proc.signalCode === null) {
      proc.kill('SIGKILL');
      await new Promise((resolve) => proc.once('exit', resolve));
    }
    fs.rmSync(devDir, { recursive: true, force: true });
  }
});
