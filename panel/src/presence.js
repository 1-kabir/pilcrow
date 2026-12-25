export class Presence {
  constructor(db, { offlineAfterMs = 30_000, now = () => Date.now() } = {}) {
    this.db = db;
    this.offlineAfterMs = offlineAfterMs;
    this.now = now;
    this.connections = new Map();
  }

  isStale(lastSeenAt, now = this.now()) {
    return lastSeenAt === null || lastSeenAt === undefined || now - lastSeenAt > this.offlineAfterMs;
  }

  attach(machineId, ws) {
    let set = this.connections.get(machineId);
    if (!set) {
      set = new Set();
      this.connections.set(machineId, set);
    }
    set.add(ws);
    this.heartbeat(machineId);
  }

  detach(machineId, ws) {
    const set = this.connections.get(machineId);
    if (!set) return;
    set.delete(ws);
    if (set.size === 0) {
      this.connections.delete(machineId);
      this.db.prepare('UPDATE machines SET online = 0 WHERE id = ?').run(machineId);
    }
  }

  heartbeat(machineId, at = this.now()) {
    const res = this.db
      .prepare('UPDATE machines SET online = 1, last_seen_at = ? WHERE id = ?')
      .run(at, machineId);
    return res.changes === 1;
  }

  sweep(now = this.now()) {
    const cutoff = now - this.offlineAfterMs;
    const stale = this.db
      .prepare(
        'SELECT id FROM machines WHERE online = 1 AND (last_seen_at IS NULL OR last_seen_at < ?)'
      )
      .all(cutoff)
      .map((r) => r.id);
    for (const id of stale) {
      this.db.prepare('UPDATE machines SET online = 0 WHERE id = ?').run(id);
      const set = this.connections.get(id);
      if (set) {
        for (const ws of set) {
          try {
            ws.close(4000, 'heartbeat timeout');
          } catch {
            // already closed
          }
        }
        this.connections.delete(id);
      }
    }
    return stale;
  }

  closeAll(machineId) {
    const set = this.connections.get(machineId);
    if (!set) return;
    for (const ws of set) {
      try {
        ws.close(4001, 'machine revoked');
      } catch {
        // already closed
      }
    }
    this.connections.delete(machineId);
    this.db.prepare('UPDATE machines SET online = 0 WHERE id = ?').run(machineId);
  }

  /** On panel start no node socket is connected yet: never show stale online=1. */
  markAllOffline() {
    this.db.prepare('UPDATE machines SET online = 0').run();
  }

  listMachines() {
    return this.db
      .prepare(
        `SELECT id, name, hostname, os, node_version, created_at, last_seen_at, online
         FROM machines ORDER BY created_at ASC, name ASC`
      )
      .all()
      .map((r) => ({
        id: r.id,
        name: r.name,
        hostname: r.hostname,
        os: r.os,
        nodeVersion: r.node_version,
        createdAt: r.created_at,
        lastSeenAt: r.last_seen_at,
        online: Boolean(r.online),
      }));
  }
}
