import crypto from 'node:crypto';
import { WebSocket } from 'ws';

export const FRAME_OUTPUT = 0x01;
export const FRAME_INPUT = 0x02;
export const FRAME_SCROLLBACK = 0x03;
export const FRAME_HEADER_LEN = 5;
// Drop live output for a browser that is not reading, instead of buffering without limit.
export const MAX_BROWSER_BUFFERED_BYTES = 4 * 1024 * 1024;

export function encodeBinaryFrame(kind, sessionId, payload = Buffer.alloc(0)) {
  const body = Buffer.isBuffer(payload) ? payload : Buffer.from(payload);
  const out = Buffer.allocUnsafe(FRAME_HEADER_LEN + body.length);
  out[0] = kind;
  out.writeUInt32BE(sessionId >>> 0, 1);
  body.copy(out, FRAME_HEADER_LEN);
  return out;
}

export function decodeBinaryFrame(data) {
  const buf = Buffer.isBuffer(data) ? data : Buffer.from(data);
  if (buf.length < FRAME_HEADER_LEN) return null;
  const kind = buf[0];
  if (kind !== FRAME_OUTPUT && kind !== FRAME_INPUT && kind !== FRAME_SCROLLBACK) return null;
  return {
    kind,
    sessionId: buf.readUInt32BE(1),
    payload: buf.subarray(FRAME_HEADER_LEN),
  };
}

const FORWARDED_BROWSER_TYPES = new Set([
  'terminal_create',
  'terminal_attach',
  'terminal_detach',
  'terminal_resize',
  'terminal_close',
  'terminal_rename',
  'terminal_key',
  'terminal_scrollback',
]);

/**
 * Relays terminal protocol messages between the panel's browser sockets and the node
 * socket for each machine. Session metadata is cached in SQLite so sessions stay
 * listed (and marked unreachable) while a machine is offline.
 */
export class TerminalHub {
  constructor(db, { now = () => Date.now() } = {}) {
    this.db = db;
    this.now = now;
    this.nodeSockets = new Map();
    // browser ws -> { machineId, attached: Set<sessionId>, pending: Map<attachId, sessionId> }
    this.browsers = new Map();
    this.attachCounter = 0;
  }

  // ---- cache -------------------------------------------------------------

  listCached(machineId) {
    return this.db
      .prepare(
        `SELECT session_id, name, shell, state, exit_code, cols, rows, created_at_ms
         FROM terminals WHERE machine_id = ? ORDER BY session_id ASC`
      )
      .all(machineId)
      .map((r) => ({
        session_id: r.session_id,
        name: r.name,
        shell: r.shell,
        state: r.state,
        exit_code: r.exit_code,
        cols: r.cols,
        rows: r.rows,
        created_at_ms: r.created_at_ms,
      }));
  }

  upsertCached(machineId, info) {
    if (!info || typeof info.session_id !== 'number') return;
    this.db
      .prepare(
        `INSERT INTO terminals
           (machine_id, session_id, name, shell, state, exit_code, cols, rows, created_at_ms, updated_at_ms)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(machine_id, session_id) DO UPDATE SET
           name = excluded.name,
           shell = excluded.shell,
           state = excluded.state,
           exit_code = excluded.exit_code,
           cols = excluded.cols,
           rows = excluded.rows,
           updated_at_ms = excluded.updated_at_ms`
      )
      .run(
        machineId,
        info.session_id,
        String(info.name ?? ''),
        String(info.shell ?? ''),
        String(info.state ?? 'running'),
        info.exit_code ?? null,
        Number(info.cols ?? 80),
        Number(info.rows ?? 24),
        Number(info.created_at_ms ?? this.now()),
        this.now()
      );
  }

  replaceCached(machineId, sessions) {
    this.db.exec('BEGIN IMMEDIATE');
    try {
      this.db.prepare('DELETE FROM terminals WHERE machine_id = ?').run(machineId);
      for (const session of sessions || []) this.upsertCached(machineId, session);
      this.db.exec('COMMIT');
    } catch (err) {
      this.db.exec('ROLLBACK');
      throw err;
    }
  }

  deleteCached(machineId, sessionId) {
    this.db
      .prepare('DELETE FROM terminals WHERE machine_id = ? AND session_id = ?')
      .run(machineId, sessionId);
  }

  // ---- node side ---------------------------------------------------------

  attachNode(machineId, ws) {
    this.nodeSockets.set(machineId, ws);
  }

  detachNode(machineId, ws) {
    if (this.nodeSockets.get(machineId) !== ws) return;
    this.nodeSockets.delete(machineId);
    for (const [bws, browser] of this.browsers) {
      if (browser.machineId !== machineId) continue;
      for (const [attachId, sessionId] of browser.pending) {
        this.sendJson(bws, {
          type: 'terminal_error',
          attach_id: attachId,
          session_id: sessionId,
          error: 'machine_offline',
        });
      }
      browser.pending.clear();
      this.sendJson(bws, { type: 'terminal_unreachable', machine_id: machineId });
    }
  }

  isOnline(machineId) {
    const ws = this.nodeSockets.get(machineId);
    return Boolean(ws && ws.readyState === WebSocket.OPEN);
  }

  sendToNode(machineId, msg) {
    const ws = this.nodeSockets.get(machineId);
    if (!ws || ws.readyState !== WebSocket.OPEN) return false;
    ws.send(JSON.stringify(msg));
    return true;
  }

  sendBinaryToNode(machineId, buf) {
    const ws = this.nodeSockets.get(machineId);
    if (!ws || ws.readyState !== WebSocket.OPEN) return false;
    ws.send(buf, { binary: true });
    return true;
  }

  handleNodeMessage(machineId, ws, msg) {
    if (this.nodeSockets.get(machineId) !== ws) return;
    switch (msg.type) {
      case 'terminal_sync':
        this.replaceCached(machineId, msg.sessions || []);
        this.broadcast(machineId, {
          type: 'terminal_sync',
          machine_id: machineId,
          reachable: true,
          sessions: this.listCached(machineId),
        });
        break;
      case 'terminal_created':
        this.upsertCached(machineId, msg.session);
        this.broadcast(machineId, { ...msg, machine_id: machineId });
        break;
      case 'terminal_attached': {
        const target = this.findPendingBrowser(machineId, msg.attach_id, msg.session_id);
        if (target) {
          target.browser.pending.delete(msg.attach_id);
          target.browser.attached.add(msg.session_id);
          this.sendJson(target.ws, { ...msg, machine_id: machineId });
        }
        break;
      }
      case 'terminal_state':
      case 'terminal_exited': {
        const rows = this.listCached(machineId);
        const existing = rows.find((r) => r.session_id === msg.session_id);
        if (existing) {
          this.upsertCached(machineId, {
            ...existing,
            state: msg.type === 'terminal_exited' ? 'exited' : (msg.state ?? existing.state),
            exit_code: msg.exit_code ?? existing.exit_code,
          });
        }
        this.broadcast(machineId, { ...msg, machine_id: machineId });
        break;
      }
      case 'terminal_renamed': {
        const rows = this.listCached(machineId);
        const existing = rows.find((r) => r.session_id === msg.session_id);
        if (existing) {
          this.upsertCached(machineId, { ...existing, name: msg.name });
        }
        this.broadcast(machineId, { ...msg, machine_id: machineId });
        break;
      }
      case 'terminal_lost': {
        // Node restarted and could not keep these sessions. Remove them from the
        // cache and tell browsers explicitly, so they never vanish silently.
        const lost = Array.isArray(msg.sessions) ? msg.sessions : [];
        for (const lostSession of lost) {
          this.deleteCached(machineId, lostSession.session_id);
          for (const [bws, browser] of this.browsers) {
            if (browser.machineId !== machineId) continue;
            browser.attached.delete(lostSession.session_id);
            for (const [attachId, sessionId] of browser.pending) {
              if (sessionId === lostSession.session_id) {
                browser.pending.delete(attachId);
                this.sendJson(bws, {
                  type: 'terminal_error',
                  attach_id: attachId,
                  session_id: lostSession.session_id,
                  error: 'session_lost',
                });
              }
            }
          }
        }
        this.broadcast(machineId, { ...msg, machine_id: machineId, sessions: lost });
        break;
      }
      case 'terminal_closed':
        this.deleteCached(machineId, msg.session_id);
        for (const [bws, browser] of this.browsers) {
          if (browser.machineId !== machineId) continue;
          browser.attached.delete(msg.session_id);
          for (const [attachId, sessionId] of browser.pending) {
            if (sessionId === msg.session_id) browser.pending.delete(attachId);
          }
          this.sendJson(bws, { ...msg, machine_id: machineId });
        }
        break;
      case 'terminal_error': {
        if (msg.attach_id) {
          const target = this.findPendingBrowser(machineId, msg.attach_id, msg.session_id);
          if (target) {
            target.browser.pending.delete(msg.attach_id);
            this.sendJson(target.ws, { ...msg, machine_id: machineId });
            break;
          }
        }
        this.broadcast(machineId, { ...msg, machine_id: machineId });
        break;
      }
      case 'terminal_list_result':
        this.broadcast(machineId, { ...msg, machine_id: machineId });
        break;
      default:
        break;
    }
  }

  handleNodeBinary(machineId, data) {
    const frame = decodeBinaryFrame(data);
    if (!frame) return;
    const buf = Buffer.isBuffer(data) ? data : Buffer.from(data);
    if (frame.kind === FRAME_OUTPUT) {
      for (const [bws, browser] of this.browsers) {
        if (browser.machineId === machineId && browser.attached.has(frame.sessionId)) {
          this.sendBinary(bws, buf);
        }
      }
    } else if (frame.kind === FRAME_SCROLLBACK) {
      for (const [bws, browser] of this.browsers) {
        if (browser.machineId !== machineId) continue;
        let wants = browser.attached.has(frame.sessionId);
        if (!wants) {
          for (const sessionId of browser.pending.values()) {
            if (sessionId === frame.sessionId) {
              wants = true;
              break;
            }
          }
        }
        if (wants) this.sendBinary(bws, buf);
      }
    }
  }

  // ---- browser side ------------------------------------------------------

  attachBrowser(machineId, ws) {
    this.browsers.set(ws, {
      machineId,
      attached: new Set(),
      pending: new Map(),
    });
  }

  detachBrowser(ws) {
    const browser = this.browsers.get(ws);
    if (!browser) return;
    const { machineId } = browser;
    const sessions = new Set([...browser.attached, ...browser.pending.values()]);
    this.browsers.delete(ws);
    for (const sessionId of sessions) this.maybeDetachNode(machineId, sessionId);
  }

  handleBrowserMessage(ws, msg) {
    const browser = this.browsers.get(ws);
    if (!browser || !msg || typeof msg.type !== 'string') return;
    const { machineId } = browser;

    if (msg.type === 'terminal_list') {
      this.sendJson(ws, {
        type: 'terminal_list_result',
        request_id: msg.request_id ?? null,
        machine_id: machineId,
        reachable: this.isOnline(machineId),
        sessions: this.listCached(machineId),
      });
      return;
    }

    if (!FORWARDED_BROWSER_TYPES.has(msg.type)) {
      this.sendJson(ws, {
        type: 'terminal_error',
        request_id: msg.request_id ?? null,
        error: 'unknown_type',
      });
      return;
    }

    if (!this.isOnline(machineId)) {
      this.sendJson(ws, {
        type: 'terminal_error',
        request_id: msg.request_id ?? null,
        session_id: msg.session_id,
        machine_id: machineId,
        error: 'machine_offline',
      });
      return;
    }

    if (msg.type === 'terminal_create') {
      this.sendToNode(machineId, {
        ...msg,
        request_id: msg.request_id ?? `r_${crypto.randomBytes(4).toString('hex')}`,
      });
      return;
    }

    if (msg.type === 'terminal_rename') {
      if (typeof msg.session_id !== 'number' || typeof msg.name !== 'string') {
        this.sendJson(ws, {
          type: 'terminal_error',
          request_id: msg.request_id ?? null,
          session_id: msg.session_id,
          error: 'invalid_request',
        });
        return;
      }
      this.sendToNode(machineId, msg);
      return;
    }

    if (msg.type === 'terminal_attach') {
      if (typeof msg.session_id !== 'number') {
        this.sendJson(ws, { type: 'terminal_error', error: 'invalid_request' });
        return;
      }
      const attachId = `a_${++this.attachCounter}`;
      browser.pending.set(attachId, msg.session_id);
      this.sendToNode(machineId, {
        type: 'terminal_attach',
        session_id: msg.session_id,
        attach_id: attachId,
      });
      return;
    }

    if (msg.type === 'terminal_detach') {
      browser.attached.delete(msg.session_id);
      for (const [attachId, sessionId] of browser.pending) {
        if (sessionId === msg.session_id) browser.pending.delete(attachId);
      }
      this.maybeDetachNode(machineId, msg.session_id);
      this.sendToNode(machineId, msg);
      return;
    }

    this.sendToNode(machineId, msg);
  }

  handleBrowserBinary(ws, data) {
    const browser = this.browsers.get(ws);
    if (!browser) return;
    const frame = decodeBinaryFrame(data);
    if (!frame || frame.kind !== FRAME_INPUT) return;
    if (!browser.attached.has(frame.sessionId)) {
      this.sendJson(ws, { type: 'terminal_error', session_id: frame.sessionId, error: 'not_attached' });
      return;
    }
    if (!this.isOnline(browser.machineId)) {
      this.sendJson(ws, { type: 'terminal_error', session_id: frame.sessionId, error: 'machine_offline' });
      return;
    }
    const buf = Buffer.isBuffer(data) ? data : Buffer.from(data);
    this.sendBinaryToNode(browser.machineId, buf);
  }

  revokeMachine(machineId) {
    this.db.prepare('DELETE FROM terminals WHERE machine_id = ?').run(machineId);
    this.nodeSockets.delete(machineId);
    this.broadcast(machineId, {
      type: 'terminal_error',
      machine_id: machineId,
      error: 'machine_revoked',
    });
  }

  // ---- helpers -----------------------------------------------------------

  maybeDetachNode(machineId, sessionId) {
    for (const [, browser] of this.browsers) {
      if (browser.machineId !== machineId) continue;
      if (browser.attached.has(sessionId)) return;
      for (const pendingSession of browser.pending.values()) {
        if (pendingSession === sessionId) return;
      }
    }
    this.sendToNode(machineId, { type: 'terminal_detach', session_id: sessionId });
  }

  findPendingBrowser(machineId, attachId, sessionId) {
    if (!attachId) return null;
    for (const [ws, browser] of this.browsers) {
      if (browser.machineId !== machineId) continue;
      if (browser.pending.get(attachId) === sessionId) return { ws, browser };
    }
    return null;
  }

  broadcast(machineId, msg) {
    for (const [ws, browser] of this.browsers) {
      if (browser.machineId === machineId) this.sendJson(ws, msg);
    }
  }

  sendJson(ws, msg) {
    if (ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(msg));
  }

  sendBinary(ws, buf) {
    if (ws.readyState !== WebSocket.OPEN) return;
    // Bounded: skip live output for a slow browser, never queue without limit.
    if (ws.bufferedAmount > MAX_BROWSER_BUFFERED_BYTES) return;
    ws.send(buf, { binary: true });
  }
}
