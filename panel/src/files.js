import { WebSocket } from 'ws';

export const FRAME_FILE_DATA = 0x10;
export const FILE_FRAME_HEADER_LEN = 9;
/** Chunk size for chunked upload (8 MiB). The protocol has no hard upload cap. */
export const FILE_CHUNK_SIZE = 8 * 1024 * 1024;
/** Pull size for range streaming. Bounded so each HTTP stream uses small memory. */
export const FILE_RANGE_CHUNK = 256 * 1024;
export const FILE_LIST_DEFAULT_LIMIT = 100;
export const FILE_LIST_MAX_LIMIT = 1000;
export const FILE_TEXT_MAX_BYTES = 2 * 1024 * 1024;
export const UPLOAD_ID_RE = /^[A-Za-z0-9_-]{1,64}$/;

export class FileError extends Error {
  constructor(code, message, extra = {}) {
    super(message || code);
    this.name = 'FileError';
    this.code = code;
    this.extra = extra;
  }
}

export function encodeFileFrame(transferId, seq, payload = Buffer.alloc(0)) {
  const body = Buffer.isBuffer(payload) ? payload : Buffer.from(payload);
  const out = Buffer.allocUnsafe(FILE_FRAME_HEADER_LEN + body.length);
  out[0] = FRAME_FILE_DATA;
  out.writeUInt32BE(transferId >>> 0, 1);
  out.writeUInt32BE(seq >>> 0, 5);
  body.copy(out, FILE_FRAME_HEADER_LEN);
  return out;
}

export function decodeFileFrame(data) {
  const buf = Buffer.isBuffer(data) ? data : Buffer.from(data);
  if (buf.length < FILE_FRAME_HEADER_LEN || buf[0] !== FRAME_FILE_DATA) return null;
  return {
    transferId: buf.readUInt32BE(1),
    seq: buf.readUInt32BE(5),
    payload: buf.subarray(FILE_FRAME_HEADER_LEN),
  };
}

/**
 * Relays file protocol messages between panel HTTP handlers and the node socket
 * for each machine. Requests are correlated by panel-generated `request_id`;
 * range/zip data chunks carry a numeric `transfer_id` in JSON plus a binary frame.
 */
export class FileHub {
  constructor({ now = () => Date.now(), requestTimeoutMs = 30_000 } = {}) {
    this.now = now;
    this.requestTimeoutMs = requestTimeoutMs;
    this.nodeSockets = new Map();
    this.pending = new Map();
    this.transfers = new Map();
    this.requestCounter = 0;
    this.transferCounter = 1;
  }

  attachNode(machineId, ws) {
    this.nodeSockets.set(machineId, ws);
  }

  detachNode(machineId, ws) {
    if (this.nodeSockets.get(machineId) !== ws) return;
    this.nodeSockets.delete(machineId);
    const offline = () =>
      new FileError('machine_offline', `machine ${machineId} is offline`);
    for (const [id, p] of this.pending) {
      if (p.machineId !== machineId) continue;
      clearTimeout(p.timer);
      this.pending.delete(id);
      p.reject(offline());
    }
    for (const [id, t] of this.transfers) {
      if (t.machineId !== machineId) continue;
      clearTimeout(t.timer);
      this.transfers.delete(id);
      t.reject(offline());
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

  nextRequestId() {
    this.requestCounter += 1;
    return `f_${this.requestCounter}`;
  }

  nextTransferId() {
    const id = this.transferCounter;
    this.transferCounter += 1;
    if (this.transferCounter > 0xffffffff) this.transferCounter = 1;
    return id;
  }

  request(machineId, msg, { timeoutMs = this.requestTimeoutMs } = {}) {
    if (!this.isOnline(machineId)) {
      return Promise.reject(
        new FileError('machine_offline', `machine ${machineId} is offline`)
      );
    }
    const request_id = msg.request_id ?? this.nextRequestId();
    const payload = { ...msg, request_id };
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        if (!this.pending.has(request_id)) return;
        this.pending.delete(request_id);
        reject(new FileError('timeout', `node did not answer ${msg.type}`));
      }, timeoutMs);
      timer.unref?.();
      this.pending.set(request_id, { resolve, reject, timer, machineId });
      if (!this.sendToNode(machineId, payload)) {
        clearTimeout(timer);
        this.pending.delete(request_id);
        reject(new FileError('machine_offline', `machine ${machineId} is offline`));
      }
    });
  }

  /** One node chunk read, bounded to FILE_RANGE_CHUNK by the node. */
  rangeRead(machineId, path, offset, length, { timeoutMs = this.requestTimeoutMs } = {}) {
    return this.transferRequest(
      machineId,
      (transferId) => ({
        type: 'file_read_range',
        transfer_id: transferId,
        path,
        offset,
        length,
      }),
      timeoutMs
    );
  }

  async startZip(machineId, path) {
    const transferId = this.nextTransferId();
    const ready = await this.request(machineId, {
      type: 'file_zip_start',
      transfer_id: transferId,
      path,
    });
    return {
      transferId,
      size: ready.size,
      entry_count: ready.entry_count,
    };
  }

  /** One chunk read from a prepared zip; uses a fresh chunk id per pull. */
  readZipRange(machineId, zipTransferId, offset, length, { timeoutMs = this.requestTimeoutMs } = {}) {
    return this.transferRequest(
      machineId,
      (chunkId) => ({
        type: 'file_zip_range',
        transfer_id: zipTransferId,
        chunk_id: chunkId,
        offset,
        length,
      }),
      timeoutMs
    );
  }

  closeZip(machineId, zipTransferId) {
    this.sendToNode(machineId, { type: 'file_zip_close', transfer_id: zipTransferId });
  }

  transferRequest(machineId, buildMessage, timeoutMs) {
    if (!this.isOnline(machineId)) {
      return Promise.reject(
        new FileError('machine_offline', `machine ${machineId} is offline`)
      );
    }
    const transferId = this.nextTransferId();
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        if (!this.transfers.has(transferId)) return;
        const t = this.transfers.get(transferId);
        this.transfers.delete(transferId);
        t.reject(new FileError('timeout', 'node did not answer range read'));
      }, timeoutMs);
      timer.unref?.();
      this.transfers.set(transferId, {
        machineId,
        timer,
        resolve,
        reject,
        meta: null,
        data: null,
      });
      if (!this.sendToNode(machineId, buildMessage(transferId))) {
        clearTimeout(timer);
        this.transfers.delete(transferId);
        reject(new FileError('machine_offline', `machine ${machineId} is offline`));
      }
    });
  }

  handleNodeMessage(machineId, ws, msg) {
    if (this.nodeSockets.get(machineId) !== ws) return;
    if (!msg || typeof msg.type !== 'string') return;
    if (msg.type === 'file_error') {
      if (typeof msg.transfer_id === 'number' && this.transfers.has(msg.transfer_id)) {
        const t = this.transfers.get(msg.transfer_id);
        clearTimeout(t.timer);
        this.transfers.delete(msg.transfer_id);
        t.reject(
          new FileError(msg.code || 'io_error', msg.message, {
            path: msg.path ?? null,
            expected_offset: msg.expected_offset ?? null,
          })
        );
        return;
      }
      const pending = msg.request_id ? this.pending.get(msg.request_id) : null;
      if (pending) {
        clearTimeout(pending.timer);
        this.pending.delete(msg.request_id);
        pending.reject(
          new FileError(msg.code || 'io_error', msg.message, {
            path: msg.path ?? null,
            expected_offset: msg.expected_offset ?? null,
          })
        );
      }
      return;
    }
    if (msg.type === 'file_range_data') {
      const t = this.transfers.get(msg.transfer_id);
      if (!t || t.machineId !== machineId) return;
      t.meta = {
        offset: msg.offset,
        bytes: msg.bytes,
        eof: Boolean(msg.eof),
      };
      this.maybeResolveTransfer(msg.transfer_id);
      return;
    }
    if (msg.request_id && this.pending.has(msg.request_id)) {
      const pending = this.pending.get(msg.request_id);
      clearTimeout(pending.timer);
      this.pending.delete(msg.request_id);
      pending.resolve(msg);
    }
  }

  handleNodeBinary(machineId, data) {
    const frame = decodeFileFrame(data);
    if (!frame) return false;
    const t = this.transfers.get(frame.transferId);
    if (!t || t.machineId !== machineId) return true;
    t.data = frame.payload;
    t.seq = frame.seq;
    this.maybeResolveTransfer(frame.transferId);
    return true;
  }

  maybeResolveTransfer(transferId) {
    const t = this.transfers.get(transferId);
    if (!t || !t.meta || t.data === null) return;
    clearTimeout(t.timer);
    this.transfers.delete(transferId);
    if (t.data.length !== t.meta.bytes) {
      t.reject(
        new FileError(
          'io_error',
          `range chunk size mismatch: declared ${t.meta.bytes}, got ${t.data.length}`
        )
      );
      return;
    }
    t.resolve({ ...t.meta, data: t.data });
  }

  /** Reject pending requests (used when the panel shuts down). */
  closeAll() {
    for (const [, p] of this.pending) {
      clearTimeout(p.timer);
      p.reject(new FileError('machine_offline', 'panel closing'));
    }
    this.pending.clear();
    for (const [, t] of this.transfers) {
      clearTimeout(t.timer);
      t.reject(new FileError('machine_offline', 'panel closing'));
    }
    this.transfers.clear();
  }
}
