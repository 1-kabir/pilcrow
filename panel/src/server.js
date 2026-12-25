import crypto from 'node:crypto';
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
import { SystemHub, SystemError } from './system.js';
import { BrowserHub, BrowserError, BROWSER_QUALITY_MODES } from './browser.js';
import {
  createAgentToken,
  listAgentTokens,
  revokeAgentToken,
  validateAgentToken,
} from './agent-tokens.js';
import {
  WorkSessionHub,
  WorkSessionError,
  AUDIT_MAX_ROWS,
  ARCHIVED_RETENTION_DAYS,
  WORK_SESSION_TTL_DAYS,
} from './work-sessions.js';
import { createMcpServer, MCP_TOOL_SCHEMA_VERSION } from './mcp.js';
import {
  FileHub,
  FileError,
  FILE_CHUNK_SIZE,
  FILE_RANGE_CHUNK,
  FILE_LIST_DEFAULT_LIMIT,
  FILE_TEXT_MAX_BYTES,
  UPLOAD_ID_RE,
} from './files.js';
import { loginPage, machinesPage, tokenPage } from './pages.js';
import {
  loadConfig,
  ConfigError,
  PANEL_VERSION,
  PANEL_PROTOCOL_VERSION,
  PANEL_FEATURES,
} from './config.js';
import {
  PROTOCOL_VERSION,
  isProtocolCompatible,
  protocolMismatchMessage,
} from './protocol.js';
import { setLogLevel, logInfo, logError, logDebug } from './log.js';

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

const FILE_ERROR_STATUS = {
  not_found: 404,
  machine_not_found: 404,
  permission_denied: 403,
  conflict: 409,
  already_exists: 409,
  path_traversal: 400,
  invalid_path: 400,
  invalid_destination: 400,
  invalid_request: 400,
  is_directory: 400,
  not_directory: 400,
  offset_mismatch: 409,
  incomplete_upload: 409,
  too_large: 413,
  not_text: 415,
  range_not_satisfiable: 416,
  machine_offline: 503,
  timeout: 504,
};

function sendFileError(res, err) {
  const code = err instanceof FileError ? err.code : 'internal_error';
  const status = FILE_ERROR_STATUS[code] || 500;
  sendJson(res, status, {
    error: code,
    code,
    message: err?.message ?? 'file error',
    path: err?.extra?.path ?? null,
    expected_offset: err?.extra?.expected_offset ?? null,
  });
}

const SYSTEM_ERROR_STATUS = {
  machine_not_found: 404,
  machine_offline: 503,
  timeout: 504,
  invalid_request: 400,
  confirmation_required: 400,
  too_large: 413,
  subscription_not_found: 404,
  not_subscribed: 409,
  process_exited: 409,
  self_tree_blocked: 403,
  permission_denied: 403,
  kill_not_verified: 500,
  kill_failed: 500,
  kill_not_supported: 501,
};

function sendSystemError(res, err) {
  const code = err?.code || 'internal_error';
  const status = SYSTEM_ERROR_STATUS[code] || 500;
  sendJson(res, status, {
    error: code,
    code,
    message: err?.message ?? 'system error',
    pid: err?.extra?.pid ?? null,
  });
}

const BROWSER_ERROR_STATUS = {
  machine_not_found: 404,
  browser_not_found: 404,
  browser_not_installed: 404,
  profile_not_found: 404,
  tab_not_found: 404,
  invalid_request: 400,
  invalid_url: 400,
  invalid_input: 400,
  profile_locked: 409,
  already_running: 409,
  already_closing: 409,
  not_running: 409,
  no_history: 409,
  no_tabs: 409,
  relaunch_unavailable: 409,
  cdp_not_local: 403,
  machine_offline: 503,
  cdp_unreachable: 503,
  queue_full: 503,
  launch_failed: 500,
  navigation_failed: 502,
  cdp_error: 502,
  close_not_verified: 500,
  timeout: 504,
  unsupported: 501,
};

function sendBrowserError(res, err) {
  const code = err?.code || 'internal_error';
  const status = BROWSER_ERROR_STATUS[code] || 500;
  sendJson(res, status, {
    error: code,
    code,
    message: err?.message ?? 'browser error',
  });
}

function readRawBody(req, maxBytes) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    let size = 0;
    let failed = false;
    req.on('data', (chunk) => {
      if (failed) return;
      size += chunk.length;
      if (size > maxBytes) {
        failed = true;
        reject(new FileError('too_large', `request body exceeds ${maxBytes} bytes`));
        req.destroy();
        return;
      }
      chunks.push(chunk);
    });
    req.on('end', () => {
      if (!failed) resolve(Buffer.concat(chunks));
    });
    req.on('error', (err) => {
      if (!failed) reject(err);
    });
  });
}

async function readJsonBody(req, maxBytes = FILE_TEXT_MAX_BYTES + 64 * 1024) {
  const raw = await readRawBody(req, maxBytes);
  if (!raw.length) return {};
  let parsed;
  try {
    parsed = JSON.parse(raw.toString('utf8'));
  } catch {
    throw new FileError('invalid_request', 'invalid JSON body');
  }
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
    throw new FileError('invalid_request', 'JSON body must be an object');
  }
  return parsed;
}

const FILE_MIME = {
  '.txt': 'text/plain; charset=utf-8',
  '.md': 'text/markdown; charset=utf-8',
  '.markdown': 'text/markdown; charset=utf-8',
  '.json': 'application/json; charset=utf-8',
  '.yaml': 'text/plain; charset=utf-8',
  '.yml': 'text/plain; charset=utf-8',
  '.toml': 'text/plain; charset=utf-8',
  '.ini': 'text/plain; charset=utf-8',
  '.conf': 'text/plain; charset=utf-8',
  '.log': 'text/plain; charset=utf-8',
  '.csv': 'text/csv; charset=utf-8',
  '.png': 'image/png',
  '.jpg': 'image/jpeg',
  '.jpeg': 'image/jpeg',
  '.gif': 'image/gif',
  '.webp': 'image/webp',
  '.bmp': 'image/bmp',
  '.ico': 'image/x-icon',
  '.mp4': 'video/mp4',
  '.m4v': 'video/mp4',
  '.webm': 'video/webm',
  '.mov': 'video/quicktime',
  '.mkv': 'video/x-matroska',
  '.mp3': 'audio/mpeg',
  '.m4a': 'audio/mp4',
  '.wav': 'audio/wav',
  '.ogg': 'audio/ogg',
  '.flac': 'audio/flac',
  '.pdf': 'application/pdf',
};
// Types that can execute script in the panel origin are never served inline.
const UNSAFE_INLINE_EXT = new Set([
  '.html',
  '.htm',
  '.xhtml',
  '.xht',
  '.svg',
  '.svgz',
  '.js',
  '.mjs',
  '.cjs',
  '.xml',
  '.xsl',
  '.xslt',
  '.css',
  '.swf',
]);

function fileExtension(filePath) {
  const base = String(filePath).split(/[\\/]/).pop() || '';
  const idx = base.lastIndexOf('.');
  return idx > 0 ? base.slice(idx).toLowerCase() : '';
}

function safeDisposition(kind, name) {
  const clean = String(name)
    .replace(/[^\x20-\x7e]/g, '_')
    .replace(/[\r\n"\\]/g, '_');
  return `${kind}; filename="${clean}"`;
}

function previewTypeFor(filePath) {
  const ext = fileExtension(filePath);
  const base = String(filePath).split(/[\\/]/).pop() || 'file';
  if (UNSAFE_INLINE_EXT.has(ext)) {
    return {
      contentType: 'application/octet-stream',
      disposition: safeDisposition('attachment', base),
    };
  }
  return {
    contentType: FILE_MIME[ext] || 'application/octet-stream',
    disposition: safeDisposition('inline', base),
  };
}

function parseRangeHeader(header, size) {
  if (!header) return { start: 0, end: Math.max(0, size - 1), status: 200 };
  const match = /^bytes=(\d*)-(\d*)$/.exec(String(header).trim());
  if (!match || (match[1] === '' && match[2] === '')) {
    throw new FileError('range_not_satisfiable', 'unsupported range header');
  }
  if (size === 0) {
    throw new FileError('range_not_satisfiable', 'file is empty');
  }
  if (match[1] === '') {
    const suffix = Number(match[2]);
    if (!Number.isSafeInteger(suffix) || suffix <= 0) {
      throw new FileError('range_not_satisfiable', 'invalid suffix range');
    }
    return { start: Math.max(0, size - suffix), end: size - 1, status: 206 };
  }
  const start = Number(match[1]);
  const end = match[2] === '' ? size - 1 : Math.min(Number(match[2]), size - 1);
  if (!Number.isSafeInteger(start) || start >= size || end < start) {
    throw new FileError('range_not_satisfiable', 'range out of bounds');
  }
  return { start, end, status: 206 };
}

export function createPanel({
  db,
  offlineAfterMs = Number(process.env.PILCROW_OFFLINE_AFTER_MS || 45_000),
  heartbeatIntervalMs = Number(process.env.PILCROW_HEARTBEAT_INTERVAL_MS || 15_000),
  sweepIntervalMs = Number(process.env.PILCROW_SWEEP_INTERVAL_MS || 5_000),
  sessionTtlMs = DEFAULT_SESSION_TTL_MS,
  systemStaleAfterMs,
  browserRequestTimeoutMs,
  now = () => Date.now(),
} = {}) {
  if (!db) throw new Error('createPanel requires a db');
  const startedAt = now();
  const presence = new Presence(db, { offlineAfterMs, now });
  // No node socket is connected in a fresh panel process. Clear any online
  // flag left in the database by a previous process so labels stay honest.
  presence.markAllOffline();
  const terminals = new TerminalHub(db, { now });
  const files = new FileHub({ now });
  const system = new SystemHub({
    now,
    ...(systemStaleAfterMs !== undefined ? { staleAfterMs: systemStaleAfterMs } : {}),
  });
  const browser = new BrowserHub({
    now,
    ...(browserRequestTimeoutMs !== undefined
      ? { requestTimeoutMs: browserRequestTimeoutMs }
      : {}),
  });
  const workSessions = new WorkSessionHub({ db, terminals, browser, now });
  terminals.onTerminalClosed = (machineId, sessionId) => {
    db.prepare(
      `DELETE FROM work_session_resources
       WHERE kind = 'terminal' AND machine_id = ? AND resource_id = ?`
    ).run(machineId, String(sessionId));
  };
  const mcp = createMcpServer({ db, workSessions, terminals, browser, files, presence, now });
  const wss = new WebSocketServer({ noServer: true });
  const browserWss = new WebSocketServer({ noServer: true });
  const browserFrameWss = new WebSocketServer({ noServer: true });

  function sessionFromReq(req) {
    const cookies = parseCookies(req.headers.cookie);
    const token = cookies[COOKIE_NAME];
    const user = getSessionUser(db, token, now());
    return { token, user };
  }

  function wsSend(ws, msg) {
    if (ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(msg));
  }

  async function streamChunks(res, start, end, pull) {
    let pos = start;
    let closed = false;
    const onClose = () => {
      closed = true;
    };
    res.on('close', onClose);
    try {
      while (pos <= end && !res.destroyed && !closed) {
        const len = Math.min(FILE_RANGE_CHUNK, end - pos + 1);
        const chunk = await pull(pos, len);
        if (!chunk || !chunk.data || chunk.data.length === 0) break;
        pos += chunk.data.length;
        if (!res.write(chunk.data)) {
          await new Promise((resolve) => {
            const done = () => {
              res.off('drain', done);
              res.off('close', done);
              resolve();
            };
            res.once('drain', done);
            res.once('close', done);
          });
        }
        if (chunk.eof) break;
      }
    } finally {
      res.off('close', onClose);
    }
  }

  async function handleFileRequest(req, res, url, method) {
    const pathname = url.pathname;
    const requireMachineId = (id) => {
      if (!id || typeof id !== 'string') {
        throw new FileError('invalid_request', 'machine_id required');
      }
      const machine = getMachine(db, id);
      if (!machine) throw new FileError('machine_not_found', `unknown machine: ${id}`);
      return id;
    };

    if (pathname === '/api/files/list' && method === 'GET') {
      const machineId = requireMachineId(url.searchParams.get('machine_id'));
      const filePath = url.searchParams.get('path');
      if (!filePath) throw new FileError('invalid_request', 'path required');
      const offset = Math.max(0, Number.parseInt(url.searchParams.get('offset') || '0', 10) || 0);
      const limit = Math.max(
        0,
        Number.parseInt(url.searchParams.get('limit') || String(FILE_LIST_DEFAULT_LIMIT), 10) || 0
      );
      const hiddenParam = url.searchParams.get('hidden');
      const result = await files.request(machineId, {
        type: 'file_list',
        path: filePath,
        offset,
        limit,
        sort: url.searchParams.get('sort') || 'name',
        order: url.searchParams.get('order') || 'asc',
        hidden: hiddenParam === '1' || hiddenParam === 'true',
        search: url.searchParams.get('search') || null,
      });
      return sendJson(res, 200, result);
    }

    if (pathname === '/api/files/stat' && method === 'GET') {
      const machineId = requireMachineId(url.searchParams.get('machine_id'));
      const filePath = url.searchParams.get('path');
      if (!filePath) throw new FileError('invalid_request', 'path required');
      return sendJson(
        res,
        200,
        await files.request(machineId, { type: 'file_stat', path: filePath })
      );
    }

    if (pathname === '/api/files/read' && method === 'GET') {
      const machineId = requireMachineId(url.searchParams.get('machine_id'));
      const filePath = url.searchParams.get('path');
      if (!filePath) throw new FileError('invalid_request', 'path required');
      return sendJson(
        res,
        200,
        await files.request(machineId, { type: 'file_read', path: filePath })
      );
    }

    if (pathname === '/api/files/save' && method === 'POST') {
      const body = await readJsonBody(req);
      const machineId = requireMachineId(body.machine_id);
      if (typeof body.path !== 'string' || !body.path) {
        throw new FileError('invalid_request', 'path required');
      }
      if (typeof body.content !== 'string') {
        throw new FileError('invalid_request', 'content must be a string');
      }
      if (Buffer.byteLength(body.content, 'utf8') > FILE_TEXT_MAX_BYTES) {
        throw new FileError('too_large', `content exceeds ${FILE_TEXT_MAX_BYTES} bytes`, {
          path: body.path,
        });
      }
      const expectedMtime =
        body.expected_mtime_ms === undefined || body.expected_mtime_ms === null
          ? null
          : Number(body.expected_mtime_ms);
      if (expectedMtime !== null && !Number.isSafeInteger(expectedMtime)) {
        throw new FileError('invalid_request', 'expected_mtime_ms must be an integer');
      }
      const expectedHash =
        body.expected_hash === undefined || body.expected_hash === null
          ? null
          : String(body.expected_hash);
      const result = await files.request(machineId, {
        type: 'file_save',
        path: body.path,
        content: body.content,
        expected_mtime_ms: expectedMtime,
        expected_hash: expectedHash,
        force: Boolean(body.force),
      });
      return sendJson(res, 200, result);
    }

    if (pathname === '/api/files/create' && method === 'POST') {
      const body = await readJsonBody(req);
      const machineId = requireMachineId(body.machine_id);
      if (typeof body.path !== 'string' || !body.path) {
        throw new FileError('invalid_request', 'path required');
      }
      const kind = body.kind === 'folder' || body.kind === 'dir' ? 'folder' : 'file';
      return sendJson(
        res,
        200,
        await files.request(machineId, { type: 'file_create', path: body.path, kind })
      );
    }

    if (pathname === '/api/files/rename' && method === 'POST') {
      const body = await readJsonBody(req);
      const machineId = requireMachineId(body.machine_id);
      if (typeof body.path !== 'string' || !body.path || typeof body.new_name !== 'string') {
        throw new FileError('invalid_request', 'path and new_name required');
      }
      return sendJson(
        res,
        200,
        await files.request(machineId, {
          type: 'file_rename',
          path: body.path,
          new_name: body.new_name,
        })
      );
    }

    if (pathname === '/api/files/move' && method === 'POST') {
      const body = await readJsonBody(req);
      const machineId = requireMachineId(body.machine_id);
      if (typeof body.src !== 'string' || !body.src || typeof body.dest !== 'string' || !body.dest) {
        throw new FileError('invalid_request', 'src and dest required');
      }
      return sendJson(
        res,
        200,
        await files.request(machineId, { type: 'file_move', src: body.src, dest: body.dest })
      );
    }

    if (pathname === '/api/files/copy' && method === 'POST') {
      const body = await readJsonBody(req);
      const machineId = requireMachineId(body.machine_id);
      if (typeof body.src !== 'string' || !body.src || typeof body.dest !== 'string' || !body.dest) {
        throw new FileError('invalid_request', 'src and dest required');
      }
      return sendJson(
        res,
        200,
        await files.request(machineId, {
          type: 'file_copy',
          src: body.src,
          dest: body.dest,
          recursive: Boolean(body.recursive),
        })
      );
    }

    if (pathname === '/api/files/delete' && method === 'POST') {
      const body = await readJsonBody(req);
      const machineId = requireMachineId(body.machine_id);
      if (typeof body.path !== 'string' || !body.path) {
        throw new FileError('invalid_request', 'path required');
      }
      return sendJson(
        res,
        200,
        await files.request(machineId, {
          type: 'file_delete',
          path: body.path,
          recursive: Boolean(body.recursive),
          confirm: Boolean(body.confirm),
          follow_symlinks: Boolean(body.follow_symlinks),
        })
      );
    }

    if (pathname === '/api/files/upload/start' && method === 'POST') {
      const body = await readJsonBody(req);
      const machineId = requireMachineId(body.machine_id);
      if (typeof body.path !== 'string' || !body.path) {
        throw new FileError('invalid_request', 'path required');
      }
      if (!Number.isSafeInteger(body.total_size) || body.total_size < 0) {
        throw new FileError('invalid_request', 'total_size must be a non-negative integer');
      }
      let uploadId = body.upload_id;
      if (uploadId === undefined || uploadId === null || uploadId === '') {
        uploadId = crypto.randomBytes(12).toString('hex');
      }
      uploadId = String(uploadId);
      if (!UPLOAD_ID_RE.test(uploadId)) {
        throw new FileError('invalid_request', 'invalid upload_id');
      }
      const result = await files.request(machineId, {
        type: 'file_upload_start',
        upload_id: uploadId,
        path: body.path,
        total_size: body.total_size,
        overwrite: Boolean(body.overwrite),
      });
      return sendJson(res, 200, { ...result, chunk_size: FILE_CHUNK_SIZE });
    }

    if (pathname === '/api/files/upload/chunk' && method === 'POST') {
      const machineId = requireMachineId(url.searchParams.get('machine_id'));
      const uploadId = url.searchParams.get('upload_id') || '';
      if (!UPLOAD_ID_RE.test(uploadId)) {
        throw new FileError('invalid_request', 'invalid upload_id');
      }
      const filePath = url.searchParams.get('path');
      if (!filePath) throw new FileError('invalid_request', 'path required');
      const offset = Number(url.searchParams.get('offset'));
      const totalSize = Number(url.searchParams.get('total_size'));
      if (!Number.isSafeInteger(offset) || offset < 0) {
        throw new FileError('invalid_request', 'offset must be a non-negative integer');
      }
      if (!Number.isSafeInteger(totalSize) || totalSize < 0) {
        throw new FileError('invalid_request', 'total_size must be a non-negative integer');
      }
      const lastParam = url.searchParams.get('last');
      const raw = await readRawBody(req, FILE_CHUNK_SIZE);
      const result = await files.request(machineId, {
        type: 'file_upload_chunk',
        upload_id: uploadId,
        path: filePath,
        offset,
        total_size: totalSize,
        data_b64: raw.toString('base64'),
        last: lastParam === '1' || lastParam === 'true',
      });
      return sendJson(res, 200, result);
    }

    if (pathname === '/api/files/upload/abort' && method === 'POST') {
      const body = await readJsonBody(req);
      const machineId = requireMachineId(body.machine_id);
      const uploadId = String(body.upload_id || '');
      if (!UPLOAD_ID_RE.test(uploadId)) {
        throw new FileError('invalid_request', 'invalid upload_id');
      }
      if (typeof body.path !== 'string' || !body.path) {
        throw new FileError('invalid_request', 'path required');
      }
      return sendJson(
        res,
        200,
        await files.request(machineId, {
          type: 'file_upload_abort',
          upload_id: uploadId,
          path: body.path,
        })
      );
    }

    if (pathname === '/api/files/upload/status' && method === 'GET') {
      const machineId = requireMachineId(url.searchParams.get('machine_id'));
      const uploadId = url.searchParams.get('upload_id') || '';
      if (!UPLOAD_ID_RE.test(uploadId)) {
        throw new FileError('invalid_request', 'invalid upload_id');
      }
      const filePath = url.searchParams.get('path');
      if (!filePath) throw new FileError('invalid_request', 'path required');
      const totalSize = Number(url.searchParams.get('total_size') || '0');
      if (!Number.isSafeInteger(totalSize) || totalSize < 0) {
        throw new FileError('invalid_request', 'total_size must be a non-negative integer');
      }
      return sendJson(
        res,
        200,
        await files.request(machineId, {
          type: 'file_upload_status',
          upload_id: uploadId,
          path: filePath,
          total_size: totalSize,
        })
      );
    }

    if (pathname === '/api/files/download' && method === 'GET') {
      const machineId = requireMachineId(url.searchParams.get('machine_id'));
      const filePath = url.searchParams.get('path');
      if (!filePath) throw new FileError('invalid_request', 'path required');
      const stat = await files.request(machineId, { type: 'file_stat', path: filePath });
      if (stat.kind === 'dir') {
        throw new FileError('is_directory', `is a directory: ${filePath}`, { path: filePath });
      }
      const size = stat.size;
      let range;
      try {
        range = parseRangeHeader(req.headers.range, size);
      } catch (err) {
        if (err instanceof FileError) {
          res.writeHead(416, {
            'content-type': 'application/json; charset=utf-8',
            'content-range': `bytes */${size}`,
            'accept-ranges': 'bytes',
          });
          res.end(JSON.stringify({ error: err.code, message: err.message }));
          return;
        }
        throw err;
      }
      const { contentType, disposition } = previewTypeFor(filePath);
      const headers = {
        'content-type': contentType,
        'content-disposition': disposition,
        'accept-ranges': 'bytes',
        'cache-control': 'no-store',
        'x-content-type-options': 'nosniff',
        'content-length': String(size === 0 ? 0 : range.end - range.start + 1),
      };
      if (range.status === 206) {
        headers['content-range'] = `bytes ${range.start}-${range.end}/${size}`;
      }
      res.writeHead(range.status, headers);
      if (size === 0) {
        res.end();
        return;
      }
      await streamChunks(res, range.start, range.end, (offset, length) =>
        files.rangeRead(machineId, filePath, offset, length)
      );
      if (!res.writableEnded) res.end();
      return;
    }

    if (pathname === '/api/files/zip' && method === 'GET') {
      const machineId = requireMachineId(url.searchParams.get('machine_id'));
      const folderPath = url.searchParams.get('path');
      if (!folderPath) throw new FileError('invalid_request', 'path required');
      const zip = await files.startZip(machineId, folderPath);
      const base = String(folderPath).split(/[\\/]/).filter(Boolean).pop() || 'folder';
      try {
        res.writeHead(200, {
          'content-type': 'application/zip',
          'content-disposition': safeDisposition('attachment', `${base}.zip`),
          'content-length': String(zip.size),
          'cache-control': 'no-store',
          'x-content-type-options': 'nosniff',
        });
        if (zip.size === 0) {
          res.end();
          return;
        }
        await streamChunks(res, 0, zip.size - 1, (offset, length) =>
          files.readZipRange(machineId, zip.transferId, offset, length)
        );
        if (!res.writableEnded) res.end();
      } finally {
        files.closeZip(machineId, zip.transferId);
      }
      return;
    }

    return sendJson(res, 404, { error: 'not_found' });
  }

  async function handleSystemRequest(req, res, url, method) {
    const pathname = url.pathname;
    const requireMachineId = (id) => {
      if (!id || typeof id !== 'string') {
        throw new SystemError('invalid_request', 'machine_id required');
      }
      const machine = getMachine(db, id);
      if (!machine) throw new SystemError('machine_not_found', `unknown machine: ${id}`);
      return id;
    };

    if (pathname === '/api/system/metrics' && method === 'GET') {
      const machineId = requireMachineId(url.searchParams.get('machine_id'));
      const machine = getMachine(db, machineId);
      return sendJson(
        res,
        200,
        system.snapshot(machineId, { lastSeenMs: machine?.last_seen_at ?? null })
      );
    }

    if (pathname === '/api/system/history' && method === 'GET') {
      const machineId = requireMachineId(url.searchParams.get('machine_id'));
      const sinceRaw = url.searchParams.get('since_ms');
      let sinceMs = null;
      if (sinceRaw !== null && sinceRaw !== '') {
        sinceMs = Number(sinceRaw);
        if (!Number.isFinite(sinceMs)) {
          throw new SystemError('invalid_request', 'since_ms must be a number');
        }
      }
      return sendJson(res, 200, system.historyFor(machineId, sinceMs));
    }

    if (pathname === '/api/system/subscribe' && method === 'POST') {
      const body = await readJsonBody(req);
      const machineId = requireMachineId(body.machine_id);
      let intervalMs = null;
      if (body.interval_ms !== undefined && body.interval_ms !== null) {
        if (
          typeof body.interval_ms !== 'number' ||
          !Number.isFinite(body.interval_ms) ||
          body.interval_ms <= 0
        ) {
          throw new SystemError('invalid_request', 'interval_ms must be a positive number');
        }
        intervalMs = body.interval_ms;
      }
      return sendJson(res, 200, await system.subscribe(machineId, intervalMs));
    }

    if (
      (pathname === '/api/system/unsubscribe' && method === 'POST') ||
      (pathname === '/api/system/subscribe' && method === 'DELETE')
    ) {
      let subscriptionId;
      if (method === 'DELETE') {
        subscriptionId = url.searchParams.get('subscription_id');
      } else {
        const body = await readJsonBody(req);
        subscriptionId = body.subscription_id;
      }
      if (typeof subscriptionId !== 'string' || !subscriptionId) {
        throw new SystemError('invalid_request', 'subscription_id required');
      }
      return sendJson(res, 200, system.unsubscribe(subscriptionId));
    }

    if (pathname === '/api/system/processes' && method === 'GET') {
      const machineId = requireMachineId(url.searchParams.get('machine_id'));
      const limitRaw = url.searchParams.get('limit');
      let limit = null;
      if (limitRaw !== null && limitRaw !== '') {
        limit = Number(limitRaw);
        if (!Number.isSafeInteger(limit) || limit <= 0) {
          throw new SystemError('invalid_request', 'limit must be a positive integer');
        }
      }
      const search = url.searchParams.get('search');
      return sendJson(
        res,
        200,
        await system.listProcesses(machineId, {
          sort: url.searchParams.get('sort') || 'cpu',
          order: url.searchParams.get('order') || '',
          search: search || null,
          limit,
        })
      );
    }

    if (pathname === '/api/system/kill' && method === 'POST') {
      const body = await readJsonBody(req);
      const machineId = requireMachineId(body.machine_id);
      const pid = body.pid;
      if (!Number.isSafeInteger(pid) || pid <= 0) {
        throw new SystemError('invalid_request', 'pid must be a positive integer');
      }
      return sendJson(
        res,
        200,
        await system.kill(machineId, {
          pid,
          force: Boolean(body.force),
          confirm: body.confirm === true,
        })
      );
    }

    return sendJson(res, 404, { error: 'not_found' });
  }

  async function handleBrowserRequest(req, res, url, method) {
    const pathname = url.pathname;
    const requireMachineId = (id) => {
      if (!id || typeof id !== 'string') {
        throw new BrowserError('invalid_request', 'machine_id required');
      }
      const machine = getMachine(db, id);
      if (!machine) throw new BrowserError('machine_not_found', `unknown machine: ${id}`);
      return id;
    };
    const relay = async (machineId, msg) => {
      const result = await browser.request(machineId, msg);
      return sendJson(res, 200, { ...result, machine_id: machineId });
    };
    const optionalString = (body, key, msg) => {
      if (body[key] === undefined || body[key] === null) return;
      if (typeof body[key] !== 'string') {
        throw new BrowserError('invalid_request', `${key} must be a string`);
      }
      if (body[key] !== '') msg[key] = body[key];
    };

    if (pathname === '/api/browser/detect' && method === 'GET') {
      const machineId = requireMachineId(url.searchParams.get('machine_id'));
      return relay(machineId, { type: 'browser_detect' });
    }

    if (pathname === '/api/browser/status' && method === 'GET') {
      const machineId = requireMachineId(url.searchParams.get('machine_id'));
      if (!browser.isOnline(machineId)) return sendJson(res, 200, browser.statusFor(machineId));
      try {
        const msg = await browser.request(machineId, { type: 'browser_status' });
        return sendJson(res, 200, { ...browser.statusFor(machineId), session: msg.session ?? null });
      } catch (err) {
        if (err instanceof BrowserError && err.code === 'machine_offline') {
          return sendJson(res, 200, browser.statusFor(machineId));
        }
        throw err;
      }
    }

    if (pathname === '/api/browser/launch' && method === 'POST') {
      const body = await readJsonBody(req);
      const machineId = requireMachineId(body.machine_id);
      if (typeof body.browser_id !== 'string' || !body.browser_id.trim()) {
        throw new BrowserError('invalid_request', 'browser_id required');
      }
      if (
        body.profile_id !== undefined &&
        body.profile_id !== null &&
        typeof body.profile_id !== 'string'
      ) {
        throw new BrowserError('invalid_request', 'profile_id must be a string');
      }
      if (
        body.headless !== undefined &&
        body.headless !== null &&
        typeof body.headless !== 'boolean'
      ) {
        throw new BrowserError('invalid_request', 'headless must be a boolean');
      }
      for (const key of ['window_width', 'window_height']) {
        if (
          body[key] !== undefined &&
          body[key] !== null &&
          (!Number.isSafeInteger(body[key]) || body[key] <= 0)
        ) {
          throw new BrowserError('invalid_request', `${key} must be a positive integer`);
        }
      }
      const msg = {
        type: 'browser_launch',
        browser_id: body.browser_id.trim(),
        allow_fallback: body.allow_fallback === true,
      };
      if (body.profile_id) msg.profile_id = body.profile_id;
      if (body.headless !== undefined && body.headless !== null) msg.headless = body.headless;
      if (body.window_width) msg.window_width = body.window_width;
      if (body.window_height) msg.window_height = body.window_height;
      return relay(machineId, msg);
    }

    if (pathname === '/api/browser/attach' && method === 'POST') {
      const body = await readJsonBody(req);
      const machineId = requireMachineId(body.machine_id);
      const msg = { type: 'browser_attach' };
      if (body.port !== undefined && body.port !== null) {
        if (!Number.isSafeInteger(body.port) || body.port < 1 || body.port > 65535) {
          throw new BrowserError('invalid_request', 'port must be an integer in 1..65535');
        }
        msg.port = body.port;
      }
      optionalString(body, 'ws_url', msg);
      optionalString(body, 'browser_id', msg);
      optionalString(body, 'profile_id', msg);
      return relay(machineId, msg);
    }

    if (pathname === '/api/browser/relaunch' && method === 'POST') {
      const body = await readJsonBody(req);
      const machineId = requireMachineId(body.machine_id);
      return relay(machineId, { type: 'browser_relaunch' });
    }

    if (pathname === '/api/browser/close' && method === 'POST') {
      const body = await readJsonBody(req);
      const machineId = requireMachineId(body.machine_id);
      try {
        const result = await browser.request(machineId, { type: 'browser_close' });
        // The user closed the browser: no work session owns it any more.
        workSessions.removeBrowserResource(machineId);
        return sendJson(res, 200, { ...result, machine_id: machineId });
      } catch (err) {
        if (err instanceof BrowserError && err.code === 'not_running') {
          workSessions.removeBrowserResource(machineId);
        }
        throw err;
      }
    }

    if (pathname === '/api/browser/tabs' && method === 'POST') {
      const body = await readJsonBody(req);
      const machineId = requireMachineId(body.machine_id);
      const action = typeof body.action === 'string' ? body.action.trim().toLowerCase() : '';
      if (!['list', 'switch', 'open', 'close'].includes(action)) {
        throw new BrowserError('invalid_request', 'action must be list, switch, open or close');
      }
      if ((action === 'switch' || action === 'close') && (typeof body.tab_id !== 'string' || !body.tab_id)) {
        throw new BrowserError('invalid_request', 'tab_id required');
      }
      if (body.url !== undefined && body.url !== null && typeof body.url !== 'string') {
        throw new BrowserError('invalid_request', 'url must be a string');
      }
      if (body.tab_id !== undefined && body.tab_id !== null && typeof body.tab_id !== 'string') {
        throw new BrowserError('invalid_request', 'tab_id must be a string');
      }
      const msg = { type: 'browser_tabs', action };
      if (body.tab_id) msg.tab_id = body.tab_id;
      if (body.url) msg.url = body.url;
      return relay(machineId, msg);
    }

    if (pathname === '/api/browser/navigate' && method === 'POST') {
      const body = await readJsonBody(req);
      const machineId = requireMachineId(body.machine_id);
      const action = typeof body.action === 'string' ? body.action.trim().toLowerCase() : '';
      if (!['goto', 'navigate', 'back', 'forward', 'reload'].includes(action)) {
        throw new BrowserError('invalid_request', 'action must be goto, back, forward or reload');
      }
      if ((action === 'goto' || action === 'navigate') && (typeof body.url !== 'string' || !body.url.trim())) {
        throw new BrowserError('invalid_request', 'url required for goto');
      }
      if (body.tab_id !== undefined && body.tab_id !== null && typeof body.tab_id !== 'string') {
        throw new BrowserError('invalid_request', 'tab_id must be a string');
      }
      const msg = { type: 'browser_navigate', action };
      if (body.tab_id) msg.tab_id = body.tab_id;
      if (body.url) msg.url = body.url;
      return relay(machineId, msg);
    }

    if (pathname === '/api/browser/input' && method === 'POST') {
      const body = await readJsonBody(req);
      const machineId = requireMachineId(body.machine_id);
      if (
        !body.event ||
        typeof body.event !== 'object' ||
        Array.isArray(body.event) ||
        typeof body.event.kind !== 'string'
      ) {
        throw new BrowserError('invalid_request', 'event object with kind required');
      }
      if (body.tab_id !== undefined && body.tab_id !== null && typeof body.tab_id !== 'string') {
        throw new BrowserError('invalid_request', 'tab_id must be a string');
      }
      const msg = { type: 'browser_input', event: body.event };
      if (body.tab_id) msg.tab_id = body.tab_id;
      return relay(machineId, msg);
    }

    if (pathname === '/api/browser/quality' && method === 'POST') {
      const body = await readJsonBody(req);
      const machineId = requireMachineId(body.machine_id);
      const mode = typeof body.mode === 'string' ? body.mode.trim().toLowerCase() : '';
      if (!BROWSER_QUALITY_MODES.includes(mode)) {
        throw new BrowserError('invalid_request', 'mode must be smooth, balanced, sharp or auto');
      }
      const msg = { type: 'browser_quality', mode };
      if (body.preset !== undefined && body.preset !== null) {
        const preset = typeof body.preset === 'string' ? body.preset.trim().toLowerCase() : '';
        if (!['smooth', 'balanced', 'sharp'].includes(preset)) {
          throw new BrowserError('invalid_request', 'preset must be smooth, balanced or sharp');
        }
        msg.preset = preset;
      }
      return relay(machineId, msg);
    }

    if (pathname === '/api/browser/screencast' && method === 'POST') {
      const body = await readJsonBody(req);
      const machineId = requireMachineId(body.machine_id);
      if (typeof body.enabled !== 'boolean') {
        throw new BrowserError('invalid_request', 'enabled must be a boolean');
      }
      return relay(machineId, { type: 'browser_screencast', enabled: body.enabled });
    }

    return sendJson(res, 404, { error: 'not_found' });
  }

  const WORK_ERROR_STATUS = {
    not_found: 404,
    invalid_request: 400,
    invalid_state: 409,
    machine_not_found: 404,
    machine_offline: 503,
    timeout: 504,
    too_large: 413,
  };

  function sendWorkError(res, err) {
    const code = err?.code || 'internal_error';
    sendJson(res, WORK_ERROR_STATUS[code] || 500, {
      error: code,
      code,
      message: err?.message ?? 'work session error',
    });
  }

  /** MCP Streamable HTTP endpoint (JSON-RPC 2.0, stateless) for agent tokens. */
  async function handleMcpHttp(req, res) {
    const authHeader = String(req.headers.authorization || '');
    const token = authHeader.startsWith('Bearer ') ? authHeader.slice(7).trim() : '';
    const agent = validateAgentToken(db, token);
    if (!agent) {
      return sendJson(res, 401, { error: 'unauthorized', message: 'valid agent token required' });
    }
    if (req.method !== 'POST') {
      return sendJson(res, 405, { error: 'method_not_allowed', message: 'POST JSON-RPC to /mcp' });
    }
    let raw;
    try {
      raw = await readRawBody(req, 4 * 1024 * 1024);
    } catch (err) {
      return sendJson(res, 413, { error: 'too_large', message: err.message });
    }
    let parsed;
    try {
      parsed = JSON.parse(raw.toString('utf8'));
    } catch {
      return sendJson(res, 200, {
        jsonrpc: '2.0',
        id: null,
        error: { code: -32700, message: 'Parse error' },
      });
    }
    if (Array.isArray(parsed)) {
      const out = [];
      for (const item of parsed) {
        const reply = await mcp.handleRpc(agent, item);
        if (reply !== undefined) out.push(reply);
      }
      if (out.length === 0) {
        res.writeHead(202);
        res.end();
        return;
      }
      return sendJson(res, 200, out);
    }
    const reply = await mcp.handleRpc(agent, parsed);
    if (reply === undefined) {
      res.writeHead(202);
      res.end();
      return;
    }
    return sendJson(res, 200, reply);
  }

  /** Panel API for agent tokens, work sessions, main-session attach and audit. */
  async function handleWorkRequest(req, res, url, method) {
    const p = url.pathname;
    if (p === '/api/agent-tokens' && method === 'GET') {
      return sendJson(res, 200, { agent_tokens: listAgentTokens(db) });
    }
    if (p === '/api/agent-tokens' && method === 'POST') {
      const body = await readJsonBody(req);
      let created;
      try {
        created = createAgentToken(db, { agentName: body.agent_name, now: now() });
      } catch (err) {
        throw new WorkSessionError(err.code || 'invalid_request', err.message);
      }
      return sendJson(res, 201, created);
    }
    if (p.startsWith('/api/agent-tokens/') && method === 'DELETE') {
      const id = decodeURIComponent(p.slice('/api/agent-tokens/'.length));
      const revoked = revokeAgentToken(db, id, { now: now() });
      if (!revoked) return sendJson(res, 404, { error: 'not_found' });
      // End every active work session of this token and clean up its
      // terminals/browsers; a revoked agent must not leave live processes.
      const archived = await workSessions.archiveSessionsForToken(id, 'token_revoked');
      workSessions.detachTokenAttaches(id, 'token_revoked');
      return sendJson(res, 200, {
        ok: true,
        id,
        revoked: true,
        archived_session_ids: archived.map((a) => a.session.session_id),
        cleanup_verified: archived.every((a) => a.cleanup.every((c) => c.closed && c.verified)),
      });
    }
    if (p === '/api/work-sessions' && method === 'GET') {
      const status = url.searchParams.get('status') || 'all';
      return sendJson(res, 200, {
        work_sessions: workSessions.listSessions({ status }),
        active_ttl_days: WORK_SESSION_TTL_DAYS,
        archived_retention_days: ARCHIVED_RETENTION_DAYS,
        ui_built: false,
      });
    }
    if (p.startsWith('/api/work-sessions/')) {
      const rest = p.slice('/api/work-sessions/'.length).split('/');
      const id = decodeURIComponent(rest[0] || '');
      if (rest.length === 1 && method === 'GET') {
        const view = workSessions.getView(id);
        if (!view) return sendJson(res, 404, { error: 'not_found' });
        return sendJson(res, 200, view);
      }
      if (rest.length === 2 && rest[1] === 'archive' && method === 'POST') {
        const result = await workSessions.archiveSession(id, 'manual');
        if (!result) return sendJson(res, 404, { error: 'not_found' });
        return sendJson(res, 200, {
          ...result,
          cleanup_verified: result.cleanup.every((c) => c.closed && c.verified),
        });
      }
    }
    if (p === '/api/main-session/state' && method === 'GET') {
      return sendJson(res, 200, workSessions.mainSessionState());
    }
    if (p === '/api/main-session/attach-requests' && method === 'GET') {
      const status = url.searchParams.get('status') || null;
      return sendJson(res, 200, { requests: workSessions.listAttachRequests({ status }) });
    }
    if (p.startsWith('/api/main-session/attach-requests/') && method === 'POST') {
      const rest = p.slice('/api/main-session/attach-requests/'.length).split('/');
      const id = decodeURIComponent(rest[0] || '');
      const action = rest[1];
      if (action === 'approve') return sendJson(res, 200, workSessions.approveAttach(id));
      if (action === 'deny') return sendJson(res, 200, workSessions.denyAttach(id));
      if (action === 'detach') {
        return sendJson(res, 200, workSessions.detachAttach(id, 'user_detach'));
      }
    }
    if (p === '/api/audit' && method === 'GET') {
      const limitRaw = url.searchParams.get('limit');
      const limit = limitRaw ? Number(limitRaw) : 100;
      return sendJson(res, 200, {
        entries: workSessions.listAudit({ limit }),
        max_rows: AUDIT_MAX_ROWS,
      });
    }
    return sendJson(res, 404, { error: 'not_found' });
  }

  async function handleRequest(req, res) {
    const url = new URL(req.url, 'http://localhost');
    const pathname = url.pathname;
    const method = req.method;

    if ((pathname === '/healthz' || pathname === '/readyz') && method === 'GET') {
      const base = {
        ok: true,
        status: 'ok',
        service: 'pilcrow-panel',
        version: PANEL_VERSION,
        protocol_version: PROTOCOL_VERSION,
        supported_protocol_majors: [PROTOCOL_VERSION.split('.')[0]],
        started_at: new Date(startedAt).toISOString(),
        uptime_ms: Math.max(0, now() - startedAt),
        features: PANEL_FEATURES,
      };
      if (pathname === '/healthz') return sendJson(res, 200, base);
      try {
        db.prepare('SELECT 1 AS ok').get();
        const counts = db
          .prepare(
            'SELECT COUNT(*) AS total, COALESCE(SUM(CASE WHEN online = 1 THEN 1 ELSE 0 END), 0) AS online FROM machines'
          )
          .get();
        return sendJson(res, 200, {
          ...base,
          ready: true,
          machines: { total: counts.total, online: counts.online },
        });
      } catch (err) {
        return sendJson(res, 503, {
          ok: false,
          status: 'unavailable',
          ready: false,
          service: 'pilcrow-panel',
          version: PANEL_VERSION,
          protocol_version: PROTOCOL_VERSION,
          error: err?.message ?? 'database unavailable',
        });
      }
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
      const hours = Math.min(Math.max(Number(body.ttl_hours) || 0.25, 0.01), 720);
      const created = createEnrolmentToken(db, {
        label: body.label ? String(body.label).slice(0, 80) : null,
        ttlMs: hours * 60 * 60 * 1000,
        now: now(),
      });
      return sendHtml(res, 200, tokenPage(user, created.token, created.expiresAt));
    }

    if (pathname === '/mcp') {
      return handleMcpHttp(req, res);
    }

    if (
      pathname.startsWith('/api/agent-tokens') ||
      pathname.startsWith('/api/work-sessions') ||
      pathname.startsWith('/api/main-session') ||
      pathname === '/api/audit'
    ) {
      const { user } = sessionFromReq(req);
      if (!user) return sendJson(res, 401, { error: 'unauthorized' });
      try {
        return await handleWorkRequest(req, res, url, method);
      } catch (err) {
        if (res.headersSent) {
          logError('work request error after headers:', err);
          if (!res.writableEnded) res.end();
          return;
        }
        if (!(err instanceof WorkSessionError) && !(err instanceof FileError)) {
          logError('work request error:', err);
        }
        return sendWorkError(res, err);
      }
    }

    if (pathname.startsWith('/api/browser')) {
      const { user } = sessionFromReq(req);
      if (!user) return sendJson(res, 401, { error: 'unauthorized' });
      try {
        return await handleBrowserRequest(req, res, url, method);
      } catch (err) {
        if (res.headersSent) {
          logError('browser request error after headers:', err);
          if (!res.writableEnded) res.end();
          return;
        }
        if (!(err instanceof BrowserError)) logError('browser request error:', err);
        return sendBrowserError(res, err);
      }
    }

    if (pathname.startsWith('/api/system')) {
      const { user } = sessionFromReq(req);
      if (!user) return sendJson(res, 401, { error: 'unauthorized' });
      try {
        return await handleSystemRequest(req, res, url, method);
      } catch (err) {
        if (res.headersSent) {
          logError('system request error after headers:', err);
          if (!res.writableEnded) res.end();
          return;
        }
        if (!(err instanceof SystemError)) logError('system request error:', err);
        return sendSystemError(res, err);
      }
    }

    if (pathname.startsWith('/api/files')) {
      const { user } = sessionFromReq(req);
      if (!user) return sendJson(res, 401, { error: 'unauthorized' });
      try {
        return await handleFileRequest(req, res, url, method);
      } catch (err) {
        if (res.headersSent) {
          logError('file request error after headers:', err);
          if (!res.writableEnded) res.end();
          return;
        }
        if (!(err instanceof FileError)) logError('file request error:', err);
        return sendFileError(res, err);
      }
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
      system.revokeMachine(id);
      browser.revokeMachine(id);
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
      logError('request error:', err);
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
    if (url.pathname === '/browser/ws') {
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
      browserFrameWss.handleUpgrade(req, socket, head, (ws) => {
        browserFrameWss.emit('connection', ws, machine.id);
      });
      return;
    }
    if (url.pathname !== '/node/ws') {
      socket.write('HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n');
      socket.destroy();
      return;
    }
    const offeredProtocol = req.headers['x-pilcrow-protocol'];
    if (offeredProtocol !== undefined && !isProtocolCompatible(String(offeredProtocol), PROTOCOL_VERSION)) {
      const message = protocolMismatchMessage(offeredProtocol, PROTOCOL_VERSION);
      logError(`rejected node websocket: ${message}`);
      socket.write(
        `HTTP/1.1 426 Upgrade Required\r\nConnection: close\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: ${Buffer.byteLength(message)}\r\nX-Pilcrow-Protocol: ${PROTOCOL_VERSION}\r\n\r\n${message}`
      );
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
    // Welcome must be the first frame on the wire: the node reads it during
    // handshake and ignores any other first text frame. Hub-initiated messages
    // (browser_status, system_subscribe) and archived-session cleanup go after.
    wsSend(ws, {
      type: 'welcome',
      machine_id: machineId,
      heartbeat_interval_ms: heartbeatIntervalMs,
      protocol_version: PROTOCOL_VERSION,
      panel_version: PANEL_VERSION,
    });
    presence.attach(machineId, ws);
    terminals.attachNode(machineId, ws);
    files.attachNode(machineId, ws);
    system.attachNode(machineId, ws);
    browser.attachNode(machineId, ws);
    // Finish any cleanup for archived work sessions that could not reach this
    // machine while it was offline.
    workSessions.cleanupForMachine(machineId).catch((err) => {
      logError('work session cleanup on reconnect failed:', err);
    });

    ws.on('message', (data, isBinary) => {
      if (isBinary) {
        if (browser.handleNodeBinary(machineId, ws, data)) return;
        if (files.handleNodeBinary(machineId, data)) return;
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
      if (typeof msg.type === 'string' && msg.type.startsWith('browser_')) {
        browser.handleNodeMessage(machineId, ws, msg);
        return;
      }
      if (typeof msg.type === 'string' && msg.type.startsWith('file_')) {
        files.handleNodeMessage(machineId, ws, msg);
        return;
      }
      if (typeof msg.type === 'string' && msg.type.startsWith('terminal_')) {
        terminals.handleNodeMessage(machineId, ws, msg);
        return;
      }
      if (
        typeof msg.type === 'string' &&
        (msg.type.startsWith('system_') || msg.type.startsWith('process_'))
      ) {
        system.handleNodeMessage(machineId, ws, msg);
        return;
      }
      if (msg.type === 'heartbeat') {
        presence.heartbeat(machineId);
        wsSend(ws, { type: 'heartbeat_ack', ts: msg.ts ?? now() });
      } else if (msg.type === 'hello') {
        if (!isProtocolCompatible(msg.protocol_version, PROTOCOL_VERSION)) {
          const message = protocolMismatchMessage(msg.protocol_version, PROTOCOL_VERSION);
          logError(`protocol mismatch for machine ${machineId}: ${message}`);
          wsSend(ws, { type: 'error', code: 'protocol_mismatch', message });
          ws.close(4002, 'protocol_mismatch');
          return;
        }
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
      browser.detachNode(machineId, ws);
      files.detachNode(machineId, ws);
      terminals.detachNode(machineId, ws);
      system.detachNode(machineId, ws);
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

  browserFrameWss.on('connection', (ws, machineId) => {
    browser.attachViewer(machineId, ws);
    ws.on('message', (data, isBinary) => {
      if (isBinary) return;
      let msg;
      try {
        msg = JSON.parse(data.toString('utf8'));
      } catch {
        browser.sendJson(ws, {
          type: 'browser_error',
          code: 'invalid_request',
          message: 'invalid JSON',
        });
        return;
      }
      if (msg && msg.type === 'browser_ping') {
        browser.sendJson(ws, { type: 'browser_pong', ts: now() });
        return;
      }
      // Control uses the authenticated /api/browser endpoints; this socket is
      // for status pushes and binary screencast frames only.
      browser.sendJson(ws, {
        type: 'browser_error',
        code: 'invalid_request',
        message: 'use /api/browser endpoints for browser control',
      });
    });
    ws.on('close', () => browser.detachViewer(ws));
    ws.on('error', () => {});
  });

  const sweepTimer = setInterval(() => {
    try {
      presence.sweep();
    } catch (err) {
      logError('sweep error:', err);
    }
    workSessions.sweep().catch((err) => {
      logError('work session sweep error:', err);
    });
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
    files.closeAll();
    system.closeAll();
    browser.closeAll();
    for (const ws of [...wss.clients, ...browserWss.clients, ...browserFrameWss.clients]) {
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

  return {
    server,
    wss,
    browserWss,
    browserFrameWss,
    presence,
    terminals,
    files,
    system,
    browser,
    workSessions,
    mcp,
    mcpToolSchemaVersion: MCP_TOOL_SCHEMA_VERSION,
    db,
    listen,
    close,
    heartbeatIntervalMs,
  };
}

let shuttingDown = false;
async function main() {
  let config;
  try {
    config = loadConfig();
  } catch (err) {
    if (err instanceof ConfigError) {
      console.error(err.message);
      process.exit(1);
    }
    throw err;
  }
  setLogLevel(config.logLevel);
  const db = openDb(config.dbPath);
  if (!hasAnyUser(db)) {
    const { adminUser: username, adminPassword: password } = config;
    if (username && password) {
      createUser(db, username, password);
      logInfo(`Created initial panel user ${username}`);
    } else {
      logInfo(
        'No panel users yet. Create one with: node src/cli.js add-user <username> <password> (or set PILCROW_ADMIN_USER and PILCROW_ADMIN_PASSWORD)'
      );
    }
  }
  const panel = createPanel({
    db,
    offlineAfterMs: config.offlineAfterMs,
    heartbeatIntervalMs: config.heartbeatIntervalMs,
    sweepIntervalMs: config.sweepIntervalMs,
  });
  const host = config.host;
  const port = config.port;
  let bound;
  try {
    bound = await panel.listen(port, host);
  } catch (err) {
    db.close();
    console.error(`Pilcrow panel could not listen on ${host}:${port}: ${err.message}`);
    process.exit(1);
  }
  logDebug(
    `config: data_dir=${config.dataDir} db=${config.dbPath} log_level=${config.logLevel}`
  );
  logInfo(
    `Pilcrow panel ${PANEL_VERSION} (protocol ${PANEL_PROTOCOL_VERSION}) listening on http://${host}:${bound.port}`
  );
  const shutdown = async (signal) => {
    if (shuttingDown) return;
    shuttingDown = true;
    logInfo(`panel shutting down (${signal})`);
    try {
      await panel.close();
      db.close();
    } catch (err) {
      logError('panel shutdown error:', err);
    }
    process.exit(0);
  };
  process.on('SIGINT', () => shutdown('SIGINT'));
  process.on('SIGTERM', () => shutdown('SIGTERM'));
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main().catch((err) => {
    console.error(err);
    process.exit(1);
  });
}
