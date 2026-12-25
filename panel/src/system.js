import { WebSocket } from 'ws';

export const SYSTEM_DEFAULT_INTERVAL_MS = 2000;
export const SYSTEM_MIN_INTERVAL_MS = 250;
export const SYSTEM_MAX_INTERVAL_MS = 60_000;
export const PROCESS_MAX_LIMIT = 200;
/** Metrics received longer ago than this are labelled stale even if the node is online. */
export const SYSTEM_STALE_AFTER_MS = 10_000;
/** Panel keeps at least 5 minutes of graph history in memory (bounded). */
export const SYSTEM_HISTORY_MS = 5 * 60 * 1000;
export const SYSTEM_HISTORY_MAX_SAMPLES = 600;

export class SystemError extends Error {
  constructor(code, message, extra = {}) {
    super(message || code);
    this.name = 'SystemError';
    this.code = code;
    this.extra = extra;
  }
}

export function clampSystemInterval(ms) {
  if (!Number.isFinite(ms)) return SYSTEM_DEFAULT_INTERVAL_MS;
  return Math.min(SYSTEM_MAX_INTERVAL_MS, Math.max(SYSTEM_MIN_INTERVAL_MS, Math.trunc(ms)));
}

/**
 * Relays system metrics/process requests between panel HTTP endpoints and the
 * node socket. Sampling at the node starts on `system_subscribe` (first active
 * panel subscription) and stops on `system_unsubscribe` (last one removed).
 * Latest metrics and a bounded 5+ minute history are cached in memory so an
 * offline machine's last-known values can be returned labelled stale.
 */
export class SystemHub {
  constructor({
    now = () => Date.now(),
    requestTimeoutMs = 10_000,
    staleAfterMs = SYSTEM_STALE_AFTER_MS,
    historyMs = SYSTEM_HISTORY_MS,
  } = {}) {
    this.now = now;
    this.requestTimeoutMs = requestTimeoutMs;
    this.staleAfterMs = staleAfterMs;
    this.historyMs = historyMs;
    this.nodeSockets = new Map();
    /** machineId -> { metrics, received_at_ms } */
    this.latest = new Map();
    /** machineId -> compact sample ring (bounded by time and count) */
    this.history = new Map();
    /** subscriptionId -> { machineId, intervalMs } */
    this.subscriptions = new Map();
    /** machineId -> { ids: Set<subscriptionId>, intervalMs } */
    this.machineSubs = new Map();
    /** request_id -> { machineId, resolve, reject, timer } */
    this.pending = new Map();
    this.requestCounter = 0;
    this.subCounter = 0;
  }

  // ---- node side ---------------------------------------------------------

  attachNode(machineId, ws) {
    this.nodeSockets.set(machineId, ws);
    // Resume sampling after a reconnect if the panel still has subscribers.
    const entry = this.machineSubs.get(machineId);
    if (entry && entry.ids.size > 0) {
      this.sendToNode(machineId, {
        type: 'system_subscribe',
        request_id: this.nextRequestId(),
        interval_ms: entry.intervalMs,
      });
    }
  }

  detachNode(machineId, ws) {
    if (this.nodeSockets.get(machineId) !== ws) return;
    this.nodeSockets.delete(machineId);
    for (const [id, p] of this.pending) {
      if (p.machineId !== machineId) continue;
      clearTimeout(p.timer);
      this.pending.delete(id);
      p.reject(new SystemError('machine_offline', `machine ${machineId} is offline`));
    }
    // Keep latest metrics and subscriptions: cached data becomes stale-labelled
    // and sampling resumes automatically on reconnect.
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
    return `s_${this.requestCounter}`;
  }

  request(machineId, msg, { timeoutMs = this.requestTimeoutMs } = {}) {
    if (!this.isOnline(machineId)) {
      return Promise.reject(new SystemError('machine_offline', `machine ${machineId} is offline`));
    }
    const request_id = msg.request_id ?? this.nextRequestId();
    const payload = { ...msg, request_id };
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        if (!this.pending.has(request_id)) return;
        this.pending.delete(request_id);
        reject(new SystemError('timeout', `node did not answer ${msg.type}`));
      }, timeoutMs);
      timer.unref?.();
      this.pending.set(request_id, { machineId, resolve, reject, timer });
      if (!this.sendToNode(machineId, payload)) {
        clearTimeout(timer);
        this.pending.delete(request_id);
        reject(new SystemError('machine_offline', `machine ${machineId} is offline`));
      }
    });
  }

  handleNodeMessage(machineId, ws, msg) {
    if (this.nodeSockets.get(machineId) !== ws) return;
    if (!msg || typeof msg.type !== 'string') return;
    if (msg.type === 'system_metrics') {
      if (msg.metrics && typeof msg.metrics === 'object') {
        this.recordMetrics(machineId, msg.metrics);
      }
      return;
    }
    if (msg.type === 'system_error') {
      const pending = msg.request_id ? this.pending.get(msg.request_id) : null;
      if (pending && pending.machineId === machineId) {
        clearTimeout(pending.timer);
        this.pending.delete(msg.request_id);
        pending.reject(
          new SystemError(msg.code || 'system_error', msg.message || 'system error', {
            pid: msg.pid ?? null,
          })
        );
      }
      return;
    }
    if (
      msg.type === 'system_subscribed' ||
      msg.type === 'system_unsubscribed' ||
      msg.type === 'process_list_result' ||
      msg.type === 'process_kill_result'
    ) {
      const pending = msg.request_id ? this.pending.get(msg.request_id) : null;
      if (pending && pending.machineId === machineId) {
        clearTimeout(pending.timer);
        this.pending.delete(msg.request_id);
        pending.resolve(msg);
      }
    }
  }

  recordMetrics(machineId, metrics) {
    const received_at_ms = this.now();
    this.latest.set(machineId, { metrics, received_at_ms });
    const sample = {
      ts_ms: typeof metrics.ts_ms === 'number' ? metrics.ts_ms : received_at_ms,
      received_at_ms,
      cpu_pct: metrics.cpu?.aggregate_pct ?? null,
      per_core_pct: Array.isArray(metrics.cpu?.per_core_pct)
        ? metrics.cpu.per_core_pct.slice(0, 256)
        : [],
      memory_used_pct: metrics.memory?.used_pct ?? null,
      swap_used_pct: metrics.memory?.swap_used_pct ?? null,
      rx_bytes_per_sec: metrics.network?.rx_bytes_per_sec ?? null,
      tx_bytes_per_sec: metrics.network?.tx_bytes_per_sec ?? null,
    };
    const list = this.history.get(machineId) || [];
    list.push(sample);
    const cutoff = received_at_ms - this.historyMs;
    while (list.length > 0 && list[0].received_at_ms < cutoff) list.shift();
    while (list.length > SYSTEM_HISTORY_MAX_SAMPLES) list.shift();
    this.history.set(machineId, list);
  }

  // ---- panel API ---------------------------------------------------------

  subscribe(machineId, intervalMs) {
    if (!this.isOnline(machineId)) {
      return Promise.reject(new SystemError('machine_offline', `machine ${machineId} is offline`));
    }
    const entry = this.machineSubs.get(machineId);
    const id = `sysub_${++this.subCounter}`;
    if (entry && entry.ids.size > 0) {
      entry.ids.add(id);
      this.subscriptions.set(id, { machineId, intervalMs: entry.intervalMs });
      return Promise.resolve({
        subscription_id: id,
        machine_id: machineId,
        interval_ms: entry.intervalMs,
        active_subscriptions: entry.ids.size,
      });
    }
    const requested = clampSystemInterval(intervalMs);
    return this.request(machineId, { type: 'system_subscribe', interval_ms: requested }).then(
      (ack) => {
        const effective =
          typeof ack.interval_ms === 'number' ? ack.interval_ms : requested;
        const next = this.machineSubs.get(machineId) || { ids: new Set(), intervalMs: effective };
        if (next.ids.size === 0) next.intervalMs = effective;
        next.ids.add(id);
        this.machineSubs.set(machineId, next);
        this.subscriptions.set(id, { machineId, intervalMs: next.intervalMs });
        return {
          subscription_id: id,
          machine_id: machineId,
          interval_ms: next.intervalMs,
          active_subscriptions: next.ids.size,
        };
      }
    );
  }

  unsubscribe(subscriptionId) {
    const sub = this.subscriptions.get(subscriptionId);
    if (!sub) {
      throw new SystemError('subscription_not_found', `unknown subscription: ${subscriptionId}`);
    }
    this.subscriptions.delete(subscriptionId);
    const entry = this.machineSubs.get(sub.machineId);
    if (entry) {
      entry.ids.delete(subscriptionId);
      if (entry.ids.size === 0) {
        this.machineSubs.delete(sub.machineId);
        if (this.isOnline(sub.machineId)) {
          this.sendToNode(sub.machineId, {
            type: 'system_unsubscribe',
            request_id: this.nextRequestId(),
          });
        }
      }
    }
    return { ok: true, subscription_id: subscriptionId, machine_id: sub.machineId };
  }

  snapshot(machineId, { lastSeenMs = null } = {}) {
    const entry = this.latest.get(machineId);
    const online = this.isOnline(machineId);
    const now = this.now();
    let reason = null;
    if (!entry) {
      reason = online ? 'no_sample_yet' : 'machine_offline';
    } else if (!online) {
      reason = 'machine_offline';
    } else if (now - entry.received_at_ms > this.staleAfterMs) {
      reason = 'data_old';
    }
    const stale = reason !== null;
    const lastSeen = entry ? entry.received_at_ms : (lastSeenMs ?? null);
    return {
      machine_id: machineId,
      online,
      live: !stale,
      stale,
      stale_reason: reason,
      last_seen_ms: lastSeen,
      received_at_ms: entry ? entry.received_at_ms : null,
      // Nodes dial out to the panel, so the current path is always the relay;
      // a direct path is not implemented yet.
      connection: { type: 'relay', online, last_seen_ms: lastSeen },
      metrics: entry ? entry.metrics : null,
    };
  }

  historyFor(machineId, sinceMs = null) {
    const list = this.history.get(machineId) || [];
    const since = Number.isFinite(sinceMs) ? sinceMs : null;
    const samples = since === null ? list.slice() : list.filter((s) => s.received_at_ms >= since);
    return {
      machine_id: machineId,
      history_ms: this.historyMs,
      stale: !this.isOnline(machineId),
      samples,
    };
  }

  listProcesses(machineId, { sort = 'cpu', order = '', search = null, limit = null } = {}) {
    if (!this.isOnline(machineId)) {
      return Promise.reject(new SystemError('machine_offline', `machine ${machineId} is offline`));
    }
    const req = { type: 'process_list', sort, order };
    if (search) req.search = String(search);
    if (limit !== null && limit !== undefined) req.limit = limit;
    return this.request(machineId, req).then((msg) => {
      // Node caps at 200; cap again here so the panel never serves more than 200 rows.
      const processes = Array.isArray(msg.processes)
        ? msg.processes.slice(0, PROCESS_MAX_LIMIT)
        : [];
      return {
        type: 'process_list_result',
        request_id: msg.request_id ?? null,
        machine_id: machineId,
        processes,
        total: typeof msg.total === 'number' ? msg.total : 0,
        returned: processes.length,
        sampled_at_ms: msg.sampled_at_ms ?? null,
        sort: msg.sort ?? sort,
        order: msg.order ?? order,
        search: msg.search ?? (search || null),
      };
    });
  }

  kill(machineId, { pid, force = false, confirm = false } = {}) {
    if (!Number.isSafeInteger(pid) || pid <= 0) {
      return Promise.reject(
        new SystemError('invalid_request', 'pid must be a positive integer')
      );
    }
    if (confirm !== true) {
      return Promise.reject(
        new SystemError('confirmation_required', 'kill requires confirm=true; show a confirmation first')
      );
    }
    if (!this.isOnline(machineId)) {
      return Promise.reject(new SystemError('machine_offline', `machine ${machineId} is offline`));
    }
    return this.request(machineId, {
      type: 'process_kill',
      pid,
      force: Boolean(force),
      confirm: true,
    }).then((msg) => ({
      type: 'process_kill_result',
      request_id: msg.request_id ?? null,
      machine_id: machineId,
      pid: typeof msg.pid === 'number' ? msg.pid : pid,
      mode: msg.mode ?? (force ? 'force' : 'graceful'),
      exited: Boolean(msg.exited),
      verified: Boolean(msg.verified),
      message: msg.message ?? null,
    }));
  }

  revokeMachine(machineId) {
    this.latest.delete(machineId);
    this.history.delete(machineId);
    for (const [id, sub] of this.subscriptions) {
      if (sub.machineId === machineId) this.subscriptions.delete(id);
    }
    this.machineSubs.delete(machineId);
    for (const [id, p] of this.pending) {
      if (p.machineId !== machineId) continue;
      clearTimeout(p.timer);
      this.pending.delete(id);
      p.reject(new SystemError('machine_offline', `machine ${machineId} was revoked`));
    }
  }

  closeAll() {
    for (const [id, p] of this.pending) {
      clearTimeout(p.timer);
      this.pending.delete(id);
      p.reject(new SystemError('machine_offline', 'panel closing'));
    }
    this.subscriptions.clear();
    this.machineSubs.clear();
  }
}
