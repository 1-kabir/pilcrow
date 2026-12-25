import { WebSocket } from 'ws';

export const FRAME_BROWSER = 0x20;
export const BROWSER_FRAME_HEADER_LEN = 17;
export const BROWSER_QUALITY_MODES = ['smooth', 'balanced', 'sharp', 'auto'];
export const BROWSER_QUALITY_PRESETS = {
  smooth: { fps: 30, max_width: 1280, max_height: 720, jpeg_quality: 55 },
  balanced: { fps: 20, max_width: 1920, max_height: 1080, jpeg_quality: 72 },
  sharp: { fps: 10, max_width: 0, max_height: 0, jpeg_quality: 90 },
};
/** A viewer socket above this send buffer skips frames; frames are never queued. */
export const BROWSER_MAX_BUFFERED_BYTES = 512 * 1024;

export class BrowserError extends Error {
  constructor(code, message, extra = {}) {
    super(message || code);
    this.name = 'BrowserError';
    this.code = code;
    this.extra = extra;
  }
}

/** Decodes a node->panel browser screencast binary frame, or returns null. */
export function decodeBrowserFrame(data) {
  const buf = Buffer.isBuffer(data) ? data : Buffer.from(data);
  if (buf.length < BROWSER_FRAME_HEADER_LEN || buf[0] !== FRAME_BROWSER) return null;
  return {
    seq: buf.readUInt32BE(1),
    ts_ms: Number(buf.readBigUInt64BE(5)),
    width: buf.readUInt16BE(13),
    height: buf.readUInt16BE(15),
    data: buf.subarray(BROWSER_FRAME_HEADER_LEN),
    raw: buf,
  };
}

const SESSION_RESULT_TYPES = new Set([
  'browser_launched',
  'browser_attached',
  'browser_relaunched',
  'browser_status_result',
]);

/**
 * Relays browser commands and screencast frames between panel HTTP/WS clients
 * and the node socket. The browser itself is owned by the node; the panel only
 * caches the last reported session state and labels it stale when the node is
 * offline. Frames go only to browser viewer sockets, newest frame wins.
 */
export class BrowserHub {
  constructor({ now = () => Date.now(), requestTimeoutMs = 20_000 } = {}) {
    this.now = now;
    this.requestTimeoutMs = requestTimeoutMs;
    this.nodeSockets = new Map();
    /** machineId -> { session, received_at_ms } */
    this.latest = new Map();
    /** ws -> { ws, machineId, framesSent, framesDropped } */
    this.viewers = new Map();
    /** request_id -> { machineId, resolve, reject, timer } */
    this.pending = new Map();
    this.requestCounter = 0;
  }

  // ---- node side ---------------------------------------------------------

  attachNode(machineId, ws) {
    this.nodeSockets.set(machineId, ws);
    // Refresh cached status from the node. On reconnect with viewers waiting,
    // resume the screencast relay as well.
    const statusId = this.nextRequestId();
    this.request(machineId, { type: 'browser_status', request_id: statusId })
      .then((msg) => {
        if (msg && msg.type === 'browser_status_result' && msg.session) {
          this.recordStatus(machineId, msg.session);
        }
      })
      .catch(() => {});
    if (this.hasViewers(machineId)) {
      this.sendToNode(machineId, {
        type: 'browser_screencast',
        enabled: true,
        request_id: this.nextRequestId(),
      });
    }
    this.broadcastStatus(machineId);
  }

  detachNode(machineId, ws) {
    if (this.nodeSockets.get(machineId) !== ws) return;
    this.nodeSockets.delete(machineId);
    for (const [id, p] of this.pending) {
      if (p.machineId !== machineId) continue;
      clearTimeout(p.timer);
      this.pending.delete(id);
      p.reject(new BrowserError('machine_offline', `machine ${machineId} is offline`));
    }
    // Keep the last known session state. It is served labelled stale /
    // node_online:false until the node reconnects.
    this.broadcastStatus(machineId);
  }

  isOnline(machineId) {
    const ws = this.nodeSockets.get(machineId);
    return Boolean(ws && ws.readyState === WebSocket.OPEN);
  }

  nextRequestId() {
    this.requestCounter += 1;
    return `br_${this.requestCounter}`;
  }

  sendToNode(machineId, msg) {
    const ws = this.nodeSockets.get(machineId);
    if (!ws || ws.readyState !== WebSocket.OPEN) return false;
    ws.send(JSON.stringify(msg));
    return true;
  }

  request(machineId, msg, { timeoutMs = this.requestTimeoutMs } = {}) {
    if (!this.isOnline(machineId)) {
      return Promise.reject(
        new BrowserError('machine_offline', `machine ${machineId} is offline`)
      );
    }
    const request_id = msg.request_id ?? this.nextRequestId();
    const payload = { ...msg, request_id };
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        if (!this.pending.has(request_id)) return;
        this.pending.delete(request_id);
        reject(new BrowserError('timeout', `node did not answer ${msg.type}`));
      }, timeoutMs);
      timer.unref?.();
      this.pending.set(request_id, { machineId, resolve, reject, timer });
      if (!this.sendToNode(machineId, payload)) {
        clearTimeout(timer);
        this.pending.delete(request_id);
        reject(new BrowserError('machine_offline', `machine ${machineId} is offline`));
      }
    });
  }

  recordStatus(machineId, session) {
    this.latest.set(machineId, { session, received_at_ms: this.now() });
    this.broadcastStatus(machineId);
  }

  statusFor(machineId) {
    const entry = this.latest.get(machineId);
    const online = this.isOnline(machineId);
    return {
      machine_id: machineId,
      node_online: online,
      stale: !online,
      stale_reason: online ? null : 'machine_offline',
      updated_at_ms: entry ? entry.received_at_ms : null,
      session: entry ? entry.session : null,
    };
  }

  hasViewers(machineId) {
    for (const viewer of this.viewers.values()) {
      if (viewer.machineId === machineId) return true;
    }
    return false;
  }

  // ---- viewer side (panel UI socket, UI not built yet) -------------------

  attachViewer(machineId, ws) {
    const viewer = { ws, machineId, framesSent: 0, framesDropped: 0 };
    this.viewers.set(ws, viewer);
    this.sendJson(ws, { type: 'browser_status', ...this.statusFor(machineId) });
    if (this.isOnline(machineId)) {
      // Start (or resume) the screencast relay for the current browser.
      this.sendToNode(machineId, {
        type: 'browser_screencast',
        enabled: true,
        request_id: this.nextRequestId(),
      });
    }
    return viewer;
  }

  detachViewer(ws) {
    const viewer = this.viewers.get(ws);
    if (!viewer) return;
    this.viewers.delete(ws);
    if (!this.hasViewers(viewer.machineId) && this.isOnline(viewer.machineId)) {
      // Relay stops; the browser keeps running with its tabs.
      this.sendToNode(viewer.machineId, {
        type: 'browser_screencast',
        enabled: false,
        request_id: this.nextRequestId(),
      });
    }
  }

  sendJson(ws, msg) {
    if (ws && ws.readyState === WebSocket.OPEN) ws.send(JSON.stringify(msg));
  }

  broadcastStatus(machineId) {
    const status = { type: 'browser_status', ...this.statusFor(machineId) };
    for (const viewer of this.viewers.values()) {
      if (viewer.machineId === machineId) this.sendJson(viewer.ws, status);
    }
  }

  broadcastEvent(machineId, msg) {
    for (const viewer of this.viewers.values()) {
      if (viewer.machineId === machineId) this.sendJson(viewer.ws, msg);
    }
  }

  sendFrame(viewer, raw) {
    const ws = viewer.ws;
    if (!ws || ws.readyState !== WebSocket.OPEN) return false;
    // Bounded: drop the frame for a backed-up viewer, never queue unlimited.
    if ((ws.bufferedAmount || 0) > BROWSER_MAX_BUFFERED_BYTES) {
      viewer.framesDropped += 1;
      return false;
    }
    ws.send(raw, { binary: true });
    viewer.framesSent += 1;
    return true;
  }

  handleNodeBinary(machineId, ws, data) {
    if (this.nodeSockets.get(machineId) !== ws) return false;
    const buf = Buffer.isBuffer(data) ? data : Buffer.from(data);
    if (!buf.length || buf[0] !== FRAME_BROWSER) return false;
    const frame = decodeBrowserFrame(buf);
    if (!frame) return true; // browser frame kind but malformed: consume, never relay
    for (const viewer of this.viewers.values()) {
      if (viewer.machineId === machineId) this.sendFrame(viewer, frame.raw);
    }
    return true;
  }

  handleNodeMessage(machineId, ws, msg) {
    if (this.nodeSockets.get(machineId) !== ws) return;
    if (!msg || typeof msg.type !== 'string') return;

    if (msg.type === 'browser_crashed') {
      const entry = this.latest.get(machineId);
      if (entry && entry.session) {
        this.latest.set(machineId, {
          session: {
            ...entry.session,
            state: 'crashed',
            crashed_reason: msg.reason,
            crashed_message: msg.message,
            exit_code: msg.exit_code ?? null,
            screencast: false,
          },
          received_at_ms: this.now(),
        });
      }
      this.broadcastEvent(machineId, {
        type: 'browser_crashed',
        machine_id: machineId,
        reason: msg.reason,
        message: msg.message,
        exit_code: msg.exit_code ?? null,
      });
      this.broadcastStatus(machineId);
      return;
    }

    if (msg.type === 'browser_quality_changed') {
      const entry = this.latest.get(machineId);
      if (entry && entry.session) {
        this.latest.set(machineId, {
          session: {
            ...entry.session,
            quality_mode: msg.mode,
            quality_preset: msg.preset,
            quality: msg.quality,
          },
          received_at_ms: this.now(),
        });
      }
      this.broadcastEvent(machineId, {
        type: 'browser_quality_changed',
        machine_id: machineId,
        mode: msg.mode,
        preset: msg.preset,
        quality: msg.quality,
        reason: msg.reason,
      });
      this.broadcastStatus(machineId);
      return;
    }

    if (msg.type === 'browser_closed' && msg.request_id) {
      const entry = this.latest.get(machineId);
      if (entry && entry.session) {
        this.latest.set(machineId, {
          session: {
            ...entry.session,
            state: 'idle',
            attached: false,
            pid: null,
            cdp: null,
            tabs: [],
            active_tab_id: null,
            screencast: false,
            profile_mode: 'none',
            crashed_reason: null,
            crashed_message: null,
            crashed_at_ms: null,
            exit_code: null,
          },
          received_at_ms: this.now(),
        });
      }
      this.broadcastStatus(machineId);
    } else if (SESSION_RESULT_TYPES.has(msg.type) && msg.session) {
      this.recordStatus(machineId, msg.session);
    }

    if (msg.type === 'browser_error') {
      const pending = msg.request_id ? this.pending.get(msg.request_id) : null;
      if (pending && pending.machineId === machineId) {
        clearTimeout(pending.timer);
        this.pending.delete(msg.request_id);
        pending.reject(
          new BrowserError(msg.code || 'browser_error', msg.message || 'browser error')
        );
      }
      return;
    }

    if (msg.request_id) {
      const pending = this.pending.get(msg.request_id);
      if (pending && pending.machineId === machineId) {
        clearTimeout(pending.timer);
        this.pending.delete(msg.request_id);
        pending.resolve(msg);
      }
    }
  }

  revokeMachine(machineId) {
    this.latest.delete(machineId);
    this.nodeSockets.delete(machineId);
    for (const [id, p] of this.pending) {
      if (p.machineId !== machineId) continue;
      clearTimeout(p.timer);
      this.pending.delete(id);
      p.reject(new BrowserError('machine_offline', `machine ${machineId} was revoked`));
    }
    for (const [ws, viewer] of [...this.viewers]) {
      if (viewer.machineId !== machineId) continue;
      this.viewers.delete(ws);
      try {
        ws.close(4001, 'machine revoked');
      } catch {
        // already closed
      }
    }
  }

  closeAll() {
    for (const [id, p] of this.pending) {
      clearTimeout(p.timer);
      this.pending.delete(id);
      p.reject(new BrowserError('machine_offline', 'panel closing'));
    }
    this.viewers.clear();
  }
}
