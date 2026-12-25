import http from 'node:http';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { WebSocketServer, WebSocket } from 'ws';
import { openDb } from './db.js';
import {
  authenticate,
  createSession,
  getSessionUser,
  deleteSession,
  hasAnyUser,
  createUser,
} from './auth.js';
import {
  createEnrolmentToken,
  exchangeEnrolmentToken,
  validateMachineKey,
  updateMachineInfo,
  revokeMachine,
  getMachine,
} from './tokens.js';
import { Presence } from './presence.js';
import { TerminalHub } from './terminals.js';
import { loginPage, machinesPage, tokenPage } from './pages.js';
import { defaultDbPath, defaultPort, defaultHost } from './config.js';

const COOKIE_NAME = 'pilcrow_session';
const DEFAULT_SESSION_TTL_MS = 7 * 24 * 60 * 60 * 1000;
const MAX_BODY_BYTES = 1024 * 1024;

function parseCookies(header = '') {
  const out = {};
  for (const part of header.split(';')) {
    const idx = part.indexOf('=');
    if (idx === -1) continue;
    const k = part.slice(0, idx).trim();
    const v = part.slice(idx + 1).trim();
    if (k) out[k] = decodeURIComponent(v);
  }
  return out;
}

function readBody(req) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    let size = 0;
    req.on('data', (chunk) => {
      size += chunk.length;
      if (size > MAX_BODY_BYTES) {
        reject(new Error('body too large'));
        req.destroy();
        return;
      }
      chunks.push(chunk);
    });
    req.on('end', () => resolve(Buffer.concat(chunks).toString('utf8')));
    req.on('error', reject);
  });
}

function parseBody(req, raw) {
  const type = (req.headers['content-type'] || '').toLowerCase();
  if (type.includes('application/json')) {
    if (!raw) return {};
    try {
      return JSON.parse(raw);
    } catch {
      return null;
    }
  }
  return Object.fromEntries(new URLSearchParams(raw));
}

function sendJson(res, status, body) {
  const payload = JSON.stringify(body);
  res.writeHead(status, {
    'content-type': 'application/json; charset=utf-8',
    'content-length': Buffer.byteLength(payload),
    'cache-control': 'no-store',
  });
  res.end(payload);
}

function sendHtml(res, status, html) {
  res.writeHead(status, {
    'content-type': 'text/html; charset=utf-8',
    'content-length': Buffer.byteLength(html),
    'cache-control': 'no-store',
  });
  res.end(html);
}

function redirect(res, location, headers = {}) {
  res.writeHead(303, { location, ...headers });
  res.end();
}

export function createPanel({
  db,
  offlineAfterMs = Number(process.env.PILCROW_OFFLINE_AFTER_MS || 30_000),
  heartbeatIntervalMs = Number(process.env.PILCROW_HEARTBEAT_INTERVAL_MS || 10_000),
  sweepIntervalMs = Number(process.env.PILCROW_SWEEP_INTERVAL_MS || 5_000),
  sessionTtlMs = DEFAULT_SESSION_TTL_MS,
  now = () => Date.now(),
} = {}) {
  if (!db) throw new Error('createPanel requires a db');
  const presence = new Presence(db, { offlineAfterMs, now });
  const terminals = new TerminalHub(db, { now });
  const wss = new WebSocketServer({ noServer: true });
  const browserWss = new WebSocketServer({ noServer: true });

  function sessionFromReq(req) {
    const cookies = parseCookies(req.headers.cookie);
    const token = cookies[COOKIE_NAME];
    const user = getSessionUser(db, token, now());
    return { token, user };
  }

  function wsSend(ws, msg) {
    if (ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(msg));
  }

  async function handleRequest(req, res) {
    const url = new URL(req.url, 'http://localhost');
    const pathname = url.pathname;
    const method = req.method;

    if (pathname === '/healthz' && method === 'GET') {
      return sendJson(res, 200, { ok: true });
    }

    if (pathname === '/login' && method === 'GET') {
      const { user } = sessionFromReq(req);
      if (user) return redirect(res, '/machines');
      return sendHtml(res, 200, loginPage());
    }

    if (pathname === '/login' && method === 'POST') {
      const raw = await readBody(req);
      const body = parseBody(req, raw);
      const isJson = (req.headers['content-type'] || '').includes('application/json');
      if (!body) return sendJson(res, 400, { error: 'invalid_body' });
      const user = authenticate(db, String(body.username || ''), String(body.password || ''));
      if (!user) {
        if (isJson) return sendJson(res, 401, { error: 'invalid_credentials' });
        return sendHtml(res, 401, loginPage('Invalid username or password'));
      }
      const session = createSession(db, user.id, { now: now(), ttlMs: sessionTtlMs });
      const cookie = `${COOKIE_NAME}=${encodeURIComponent(session.token)}; Path=/; HttpOnly; SameSite=Lax; Max-Age=${Math.floor(sessionTtlMs / 1000)}`;
      if (isJson) {
        res.setHeader('set-cookie', cookie);
        return sendJson(res, 200, { ok: true, username: user.username });
      }
      return redirect(res, '/machines', { 'set-cookie': cookie });
    }

    if (pathname === '/logout' && method === 'POST') {
      const { token } = sessionFromReq(req);
      deleteSession(db, token);
      return redirect(res, '/login', {
        'set-cookie': `${COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0`,
      });
    }

    if (pathname === '/') {
      const { user } = sessionFromReq(req);
      return redirect(res, user ? '/machines' : '/login');
    }

    if (pathname === '/machines' && method === 'GET') {
      const { user } = sessionFromReq(req);
      if (!user) return redirect(res, '/login');
      return sendHtml(res, 200, machinesPage(user, presence.listMachines()));
    }

    if (pathname === '/tokens' && method === 'POST') {
      const { user } = sessionFromReq(req);
      if (!user) return redirect(res, '/login');
      const raw = await readBody(req);
      const body = parseBody(req, raw);
      if (!body) return sendHtml(res, 400, loginPage('Bad request'));
      const hours = Math.min(Math.max(Number(body.ttl_hours) || 24, 1), 720);
      const created = createEnrolmentToken(db, {
        label: body.label ? String(body.label).slice(0, 80) : null,
        ttlMs: hours * 60 * 60 * 1000,
        now: now(),
      });
      return sendHtml(res, 200, tokenPage(user, created.token, created.expiresAt));
    }

    if (pathname === '/api/machines' && method === 'GET') {
      const { user } = sessionFromReq(req);
      if (!user) return sendJson(res, 401, { error: 'unauthorized' });
      return sendJson(res, 200, { machines: presence.listMachines() });
    }

    if (pathname.startsWith('/api/machines/') && method === 'DELETE') {
      const { user } = sessionFromReq(req);
      if (!user) return sendJson(res, 401, { error: 'unauthorized' });
      const id = decodeURIComponent(pathname.slice('/api/machines/'.length));
      const revoked = revokeMachine(db, id);
      if (!revoked) return sendJson(res, 404, { error: 'not_found' });
      terminals.revokeMachine(id);
      presence.closeAll(id);
      return sendJson(res, 200, { ok: true });
    }

    if (pathname === '/api/enrolment-tokens' && method === 'POST') {
      const { user } = sessionFromReq(req);
      if (!user) return sendJson(res, 401, { error: 'unauthorized' });
      const raw = await readBody(req);
      const body = parseBody(req, raw);
      if (!body) return sendJson(res, 400, { error: 'invalid_body' });
      const ttlMs =
        body.ttl_hours !== undefined
          ? Math.min(Math.max(Number(body.ttl_hours) || 1, 0.01), 720) * 60 * 60 * 1000
          : undefined;
      const created = createEnrolmentToken(db, {
        label: body.label ? String(body.label).slice(0, 80) : null,
        ...(ttlMs !== undefined ? { ttlMs } : {}),
        now: now(),
      });
      return sendJson(res, 201, {
        id: created.id,
        token: created.token,
        label: created.label,
        expires_at: created.expiresAt,
      });
    }

    if (pathname === '/api/enrol' && method === 'POST') {
      const raw = await readBody(req);
      const body = parseBody(req, raw);
      if (!body) return sendJson(res, 400, { error: 'invalid_body' });
      const proto = (req.headers['x-forwarded-proto'] || (req.socket.encrypted ? 'https' : 'http'))
        .toString()
        .split(',')[0]
        .trim();
      const host = req.headers.host || `localhost:${server.address()?.port ?? 8787}`;
      const wsUrl = `${proto === 'https' ? 'wss' : 'ws'}://${host}/node/ws`;
      const result = exchangeEnrolmentToken(
        db,
        body.token,
        {
          name: body.name,
          hostname: body.hostname ?? null,
          os: body.os ?? null,
          nodeVersion: body.node_version ?? null,
        },
        { now: now(), wsUrl }
      );
      if (!result.ok) {
        const status =
          result.error === 'invalid_request'
            ? 400
            : result.error === 'invalid_token'
              ? 401
              : result.error === 'token_used'
                ? 409
                : result.error === 'token_expired'
                  ? 410
                  : 400;
        return sendJson(res, status, { error: result.error });
      }
      return sendJson(res, 201, {
        machine_id: result.machine.id,
        machine_name: result.machine.name,
        machine_key: result.machine.key,
        ws_url: result.wsUrl,
      });
    }

    return sendJson(res, 404, { error: 'not_found' });
  }

  const server = http.createServer((req, res) => {
    handleRequest(req, res).catch((err) => {
      console.error('request error:', err);
      if (!res.headersSent) sendJson(res, 500, { error: 'internal_error' });
      else res.end();
    });
  });

  server.on('upgrade', (req, socket, head) => {
    const url = new URL(req.url, 'http://localhost');
    if (url.pathname === '/terminal/ws') {
      const { user } = sessionFromReq(req);
      if (!user) {
        socket.write('HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n');
        socket.destroy();
        return;
      }
      const machine = getMachine(db, url.searchParams.get('machine_id'));
      if (!machine) {
        socket.write('HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n');
        socket.destroy();
        return;
      }
      browserWss.handleUpgrade(req, socket, head, (ws) => {
        browserWss.emit('connection', ws, machine.id);
      });
      return;
    }
    if (url.pathname !== '/node/ws') {
      socket.write('HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n');
      socket.destroy();
      return;
    }
    const machineId = req.headers['x-pilcrow-machine-id'];
    const authHeader = String(req.headers['authorization'] || '');
    const key = authHeader.startsWith('Bearer ') ? authHeader.slice(7).trim() : null;
    const machine = validateMachineKey(db, machineId, key);
    if (!machine) {
      socket.write('HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n');
      socket.destroy();
      return;
    }
    wss.handleUpgrade(req, socket, head, (ws) => {
      wss.emit('connection', ws, req, machine);
    });
  });

  wss.on('connection', (ws, _req, machine) => {
    const machineId = machine.id;
    presence.attach(machineId, ws);
    terminals.attachNode(machineId, ws);
    wsSend(ws, {
      type: 'welcome',
      machine_id: machineId,
      heartbeat_interval_ms: heartbeatIntervalMs,
    });

    ws.on('message', (data, isBinary) => {
      if (isBinary) {
        terminals.handleNodeBinary(machineId, data);
        return;
      }
      let msg;
      try {
        msg = JSON.parse(data.toString('utf8'));
      } catch {
        wsSend(ws, { type: 'error', message: 'invalid_json' });
        return;
      }
      if (!msg || typeof msg !== 'object') return;
      if (typeof msg.type === 'string' && msg.type.startsWith('terminal_')) {
        terminals.handleNodeMessage(machineId, ws, msg);
        return;
      }
      if (msg.type === 'heartbeat') {
        presence.heartbeat(machineId);
        wsSend(ws, { type: 'heartbeat_ack', ts: msg.ts ?? now() });
      } else if (msg.type === 'hello') {
        updateMachineInfo(db, machineId, {
          hostname: typeof msg.hostname === 'string' ? msg.hostname : null,
          os: typeof msg.os === 'string' ? msg.os : null,
          nodeVersion: typeof msg.node_version === 'string' ? msg.node_version : null,
        });
        presence.heartbeat(machineId);
        wsSend(ws, { type: 'hello_ack' });
      } else {
        wsSend(ws, { type: 'error', message: 'unknown_type' });
      }
    });

    ws.on('close', () => {
      terminals.detachNode(machineId, ws);
      presence.detach(machineId, ws);
    });
    ws.on('error', () => {});
  });

  browserWss.on('connection', (ws, machineId) => {
    terminals.attachBrowser(machineId, ws);
    ws.on('message', (data, isBinary) => {
      if (isBinary) {
        terminals.handleBrowserBinary(ws, data);
        return;
      }
      let msg;
      try {
        msg = JSON.parse(data.toString('utf8'));
      } catch {
        terminals.sendJson(ws, { type: 'terminal_error', error: 'invalid_json' });
        return;
      }
      terminals.handleBrowserMessage(ws, msg);
    });
    ws.on('close', () => terminals.detachBrowser(ws));
    ws.on('error', () => {});
  });

  const sweepTimer = setInterval(() => {
    try {
      presence.sweep();
    } catch (err) {
      console.error('sweep error:', err);
    }
  }, sweepIntervalMs);
  sweepTimer.unref();

  function listen(port = 0, host = '127.0.0.1') {
    return new Promise((resolve, reject) => {
      server.once('error', reject);
      server.listen(port, host, () => {
        server.off('error', reject);
        const addr = server.address();
        resolve({ port: addr.port, host: addr.address });
      });
    });
  }

  function close() {
    clearInterval(sweepTimer);
    for (const ws of [...wss.clients, ...browserWss.clients]) {
      try {
        ws.terminate();
      } catch {
        // ignore
      }
    }
    return new Promise((resolve) => {
      if (!server.listening) return resolve();
      server.close(() => resolve());
      server.closeAllConnections?.();
    });
  }

  return { server, wss, browserWss, presence, terminals, db, listen, close, heartbeatIntervalMs };
}

async function main() {
  const db = openDb(defaultDbPath());
  if (!hasAnyUser(db)) {
    const username = process.env.PILCROW_ADMIN_USER;
    const password = process.env.PILCROW_ADMIN_PASSWORD;
    if (username && password) {
      createUser(db, username, password);
      console.log(`Created initial panel user ${username}`);
    } else {
      console.log(
        'No panel users yet. Create one with: node src/cli.js add-user <username> <password>'
      );
    }
  }
  const panel = createPanel({ db });
  const host = defaultHost();
  const port = defaultPort();
  await panel.listen(port, host);
  console.log(`Pilcrow panel listening on http://${host}:${port}`);
  const shutdown = async () => {
    await panel.close();
    db.close();
    process.exit(0);
  };
  process.on('SIGINT', shutdown);
  process.on('SIGTERM', shutdown);
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main().catch((err) => {
    console.error(err);
    process.exit(1);
  });
}
