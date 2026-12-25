import crypto from 'node:crypto';

export const WORK_SESSION_TTL_DAYS = 14;
export const WORK_SESSION_TTL_MS = WORK_SESSION_TTL_DAYS * 24 * 60 * 60 * 1000;
/** Archived work-session metadata is kept for 90 days, then pruned. */
export const ARCHIVED_RETENTION_DAYS = 90;
export const ARCHIVED_RETENTION_MS = ARCHIVED_RETENTION_DAYS * 24 * 60 * 60 * 1000;
/** Bounded audit log: only the newest N rows are kept. */
export const AUDIT_MAX_ROWS = 5000;

export class WorkSessionError extends Error {
  constructor(code, message, extra = {}) {
    super(message || code);
    this.name = 'WorkSessionError';
    this.code = code;
    this.extra = extra;
  }
}

function newId(prefix, bytes = 12) {
  return `${prefix}_${crypto.randomBytes(bytes).toString('hex')}`;
}

/**
 * Work sessions own agent terminals and browsers through the existing
 * TerminalHub and BrowserHub. The hub only stores metadata, ownership and
 * cleanup state in SQLite; all node traffic goes through those hubs.
 */
export class WorkSessionHub {
  constructor({ db, terminals, browser, now = () => Date.now() } = {}) {
    if (!db) throw new Error('WorkSessionHub requires a db');
    this.db = db;
    this.terminals = terminals;
    this.browser = browser;
    this.now = now;
    /** session_id -> in-flight archive promise (stops double cleanup). */
    this.archiving = new Map();
    /** shared in-flight sweep promise (stops overlapping sweeps). */
    this.sweepInFlight = null;
  }

  // ---- sessions ----------------------------------------------------------

  createSession(agent) {
    const at = this.now();
    const id = newId('ws');
    const expiresAt = at + WORK_SESSION_TTL_MS;
    this.db
      .prepare(
        `INSERT INTO work_sessions (id, agent_token_id, agent_name, created_at, expires_at)
         VALUES (?, ?, ?, ?, ?)`
      )
      .run(id, agent.id, agent.agent_name, at, expiresAt);
    return this.getView(id);
  }

  getRow(id) {
    return this.db.prepare('SELECT * FROM work_sessions WHERE id = ?').get(id) || null;
  }

  resourcesFor(sessionId) {
    return this.db
      .prepare(
        `SELECT kind, machine_id, resource_id, created_at
         FROM work_session_resources WHERE work_session_id = ?
         ORDER BY created_at ASC, resource_id ASC`
      )
      .all(sessionId)
      .map((r) => ({
        kind: r.kind,
        machine_id: r.machine_id,
        resource_id: r.resource_id,
        terminal_id: r.kind === 'terminal' ? Number(r.resource_id) : null,
        created_at: r.created_at,
      }));
  }

  machinesFor(sessionId) {
    return this.db
      .prepare(
        `SELECT machine_id, first_touched_at FROM work_session_machines
         WHERE work_session_id = ? ORDER BY first_touched_at ASC, machine_id ASC`
      )
      .all(sessionId)
      .map((r) => ({ machine_id: r.machine_id, first_touched_at: r.first_touched_at }));
  }

  getView(id) {
    const row = this.getRow(id);
    if (!row) return null;
    const resources = this.resourcesFor(id);
    const at = this.now();
    let status = 'active';
    if (row.archived_at !== null) {
      status = row.archive_reason === 'expired' ? 'expired' : 'archived';
    } else if (row.expires_at <= at) {
      status = 'expired';
    }
    let cleanup = null;
    if (row.archive_cleanup) {
      try {
        cleanup = JSON.parse(row.archive_cleanup);
      } catch {
        cleanup = null;
      }
    }
    return {
      session_id: row.id,
      agent_token_id: row.agent_token_id,
      agent_name: row.agent_name,
      created_at: row.created_at,
      expires_at: row.expires_at,
      ttl_days: WORK_SESSION_TTL_DAYS,
      status,
      archived: row.archived_at !== null,
      archived_at: row.archived_at,
      archive_reason: row.archive_reason,
      archive_cleanup: cleanup,
      machines_touched: this.machinesFor(id),
      resources,
      terminals_open: resources.filter((r) => r.kind === 'terminal').length,
      browsers_open: resources.filter((r) => r.kind === 'browser').length,
      active_ttl_days: WORK_SESSION_TTL_DAYS,
      archived_retention_days: ARCHIVED_RETENTION_DAYS,
    };
  }

  listSessions({ status = 'all' } = {}) {
    const rows = this.db
      .prepare('SELECT id FROM work_sessions ORDER BY created_at DESC, id DESC')
      .all();
    const views = rows.map((r) => this.getView(r.id)).filter(Boolean);
    if (status === 'active') return views.filter((v) => !v.archived);
    if (status === 'archived') return views.filter((v) => v.archived);
    return views;
  }

  touchMachine(sessionId, machineId) {
    this.db
      .prepare(
        `INSERT INTO work_session_machines (work_session_id, machine_id, first_touched_at)
         VALUES (?, ?, ?)
         ON CONFLICT(work_session_id, machine_id) DO NOTHING`
      )
      .run(sessionId, machineId, this.now());
  }

  // ---- resource ownership ------------------------------------------------

  addResource(sessionId, kind, machineId, resourceId) {
    this.db
      .prepare(
        `INSERT INTO work_session_resources
           (work_session_id, kind, machine_id, resource_id, created_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(work_session_id, kind, machine_id, resource_id) DO NOTHING`
      )
      .run(sessionId, kind, machineId, String(resourceId), this.now());
  }

  removeResource(sessionId, kind, machineId, resourceId) {
    this.db
      .prepare(
        `DELETE FROM work_session_resources
         WHERE work_session_id = ? AND kind = ? AND machine_id = ? AND resource_id = ?`
      )
      .run(sessionId, kind, machineId, String(resourceId));
  }

  hasResource(sessionId, kind, machineId, resourceId) {
    const row = this.db
      .prepare(
        `SELECT 1 AS x FROM work_session_resources
         WHERE work_session_id = ? AND kind = ? AND machine_id = ? AND resource_id = ?`
      )
      .get(sessionId, kind, machineId, String(resourceId));
    return Boolean(row);
  }

  terminalOwner(machineId, terminalId) {
    const row = this.db
      .prepare(
        `SELECT work_session_id FROM work_session_resources
         WHERE kind = 'terminal' AND machine_id = ? AND resource_id = ?`
      )
      .get(machineId, String(terminalId));
    return row ? row.work_session_id : null;
  }

  browserOwner(machineId) {
    const row = this.db
      .prepare(
        `SELECT work_session_id FROM work_session_resources
         WHERE kind = 'browser' AND machine_id = ? ORDER BY created_at ASC LIMIT 1`
      )
      .get(machineId);
    return row ? row.work_session_id : null;
  }

  ownedTerminalIds() {
    const rows = this.db
      .prepare(`SELECT machine_id, resource_id FROM work_session_resources WHERE kind = 'terminal'`)
      .all();
    return new Set(rows.map((r) => `${r.machine_id}:${r.resource_id}`));
  }

  // ---- archive and expiry ------------------------------------------------

  /**
   * Archive a session and end its terminals and browsers. Cleanup results are
   * recorded per resource. Resources on offline machines stay listed so the
   * cleanup is retried when the node reconnects.
   */
  async archiveSession(sessionId, reason = 'manual') {
    const existing = this.archiving.get(sessionId);
    if (existing) return existing;
    const promise = this.archiveSessionInner(sessionId, reason).finally(() => {
      if (this.archiving.get(sessionId) === promise) this.archiving.delete(sessionId);
    });
    this.archiving.set(sessionId, promise);
    return promise;
  }

  async archiveSessionInner(sessionId, reason) {
    const row = this.getRow(sessionId);
    if (!row) return null;
    const at = this.now();
    if (row.archived_at === null) {
      this.db
        .prepare(
          `UPDATE work_sessions SET archived_at = ?, archive_reason = ? WHERE id = ?`
        )
        .run(at, reason, sessionId);
    }
    // Main-session attaches end with the work session.
    const detachReason =
      reason === 'expired'
        ? 'session_expired'
        : reason === 'token_revoked'
          ? 'token_revoked'
          : 'session_archived';
    this.detachSessionAttaches(sessionId, detachReason);
    const cleanup = await this.cleanupResourcesForSession(sessionId);
    this.db
      .prepare('UPDATE work_sessions SET archive_cleanup = ? WHERE id = ?')
      .run(JSON.stringify(cleanup), sessionId);
    return { session: this.getView(sessionId), cleanup };
  }

  /** Archive every active work session owned by a revoked agent token. */
  async archiveSessionsForToken(tokenId, reason = 'token_revoked') {
    const rows = this.db
      .prepare(
        `SELECT id FROM work_sessions
         WHERE agent_token_id = ? AND archived_at IS NULL
         ORDER BY created_at ASC, id ASC`
      )
      .all(tokenId);
    const archived = [];
    for (const row of rows) {
      const result = await this.archiveSession(row.id, reason);
      if (result) archived.push(result);
    }
    return archived;
  }

  /** Drop browser ownership for a machine (e.g. the user closed it in the panel). */
  removeBrowserResource(machineId) {
    this.db
      .prepare(`DELETE FROM work_session_resources WHERE kind = 'browser' AND machine_id = ?`)
      .run(machineId);
  }

  async cleanupResourcesForSession(sessionId) {
    const resources = this.resourcesFor(sessionId);
    const results = [];
    for (const res of resources) {
      const result = await this.closeResource(res);
      results.push(result);
      if (result.closed) {
        this.removeResource(sessionId, res.kind, res.machine_id, res.resource_id);
      }
    }
    return results;
  }

  async closeResource(res) {
    const base = {
      kind: res.kind,
      machine_id: res.machine_id,
      resource_id: res.resource_id,
    };
    if (res.kind === 'terminal') {
      try {
        await this.terminals.closeTerminal(res.machine_id, Number(res.resource_id));
        return { ...base, closed: true, verified: true };
      } catch (err) {
        if (err?.code === 'session_not_found') {
          // The node confirms the terminal is already gone.
          return { ...base, closed: true, verified: true, already_gone: true };
        }
        return {
          ...base,
          closed: false,
          verified: false,
          error: err?.code || 'cleanup_failed',
          message: err?.message ?? 'terminal cleanup failed',
        };
      }
    }
    if (res.kind === 'browser') {
      try {
        const msg = await this.browser.request(res.machine_id, { type: 'browser_close' });
        return {
          ...base,
          closed: Boolean(msg.closed),
          verified: Boolean(msg.verified),
          mode: msg.mode ?? null,
          pid: msg.pid ?? null,
        };
      } catch (err) {
        if (err?.code === 'not_running') {
          return { ...base, closed: true, verified: true, already_gone: true };
        }
        return {
          ...base,
          closed: false,
          verified: false,
          error: err?.code || 'cleanup_failed',
          message: err?.message ?? 'browser cleanup failed',
        };
      }
    }
    return { ...base, closed: true, verified: true, skipped: true };
  }

  /** Retry cleanup of archived sessions' resources when a node reconnects. */
  async cleanupForMachine(machineId) {
    const rows = this.db
      .prepare(
        `SELECT r.work_session_id, r.kind, r.machine_id, r.resource_id, r.created_at
         FROM work_session_resources r
         JOIN work_sessions s ON s.id = r.work_session_id
         WHERE r.machine_id = ? AND s.archived_at IS NOT NULL`
      )
      .all(machineId);
    const results = [];
    for (const row of rows) {
      const res = {
        kind: row.kind,
        machine_id: row.machine_id,
        resource_id: row.resource_id,
        terminal_id: row.kind === 'terminal' ? Number(row.resource_id) : null,
        created_at: row.created_at,
      };
      const result = await this.closeResource(res);
      results.push({ work_session_id: row.work_session_id, ...result });
      if (result.closed) {
        this.removeResource(row.work_session_id, row.kind, row.machine_id, row.resource_id);
      }
    }
    return results;
  }

  async sweep() {
    if (this.sweepInFlight) return this.sweepInFlight;
    this.sweepInFlight = this.sweepOnce().finally(() => {
      this.sweepInFlight = null;
    });
    return this.sweepInFlight;
  }

  async sweepOnce() {
    const at = this.now();
    const expired = this.db
      .prepare(
        `SELECT id, expires_at FROM work_sessions
         WHERE archived_at IS NULL AND expires_at <= ?`
      )
      .all(at);
    const expiredIds = [];
    for (const row of expired) {
      await this.archiveSession(row.id, 'expired');
      expiredIds.push(row.id);
    }
    const cutoff = at - ARCHIVED_RETENTION_MS;
    const prune = this.db
      .prepare('SELECT id FROM work_sessions WHERE archived_at IS NOT NULL AND archived_at <= ?')
      .all(cutoff);
    let pruned = 0;
    for (const row of prune) {
      this.db.prepare('DELETE FROM work_session_resources WHERE work_session_id = ?').run(row.id);
      this.db.prepare('DELETE FROM work_session_machines WHERE work_session_id = ?').run(row.id);
      this.db.prepare('DELETE FROM main_attach_requests WHERE work_session_id = ?').run(row.id);
      this.db.prepare('DELETE FROM work_sessions WHERE id = ?').run(row.id);
      pruned += 1;
    }
    return { expired: expiredIds, pruned };
  }

  // ---- main-session attach ----------------------------------------------

  requestMainAttach(session, { reason = null } = {}) {
    const id = newId('ma');
    this.db
      .prepare(
        `INSERT INTO main_attach_requests
           (id, work_session_id, agent_token_id, agent_name, status, reason, requested_at)
         VALUES (?, ?, ?, ?, 'pending', ?, ?)`
      )
      .run(
        id,
        session.session_id,
        session.agent_token_id,
        session.agent_name,
        reason === null ? null : String(reason).slice(0, 500),
        this.now()
      );
    this.audit({
      agentTokenId: session.agent_token_id,
      agentName: session.agent_name,
      workSessionId: session.session_id,
      action: 'main_attach_request',
      outcome: 'pending',
      detail: reason ? String(reason).slice(0, 500) : null,
    });
    return this.getAttachView(id);
  }

  getAttachRow(id) {
    return this.db.prepare('SELECT * FROM main_attach_requests WHERE id = ?').get(id) || null;
  }

  attachView(row) {
    if (!row) return null;
    return {
      attach_id: row.id,
      work_session_id: row.work_session_id,
      agent_token_id: row.agent_token_id,
      agent_name: row.agent_name,
      status: row.status,
      reason: row.reason,
      requested_at: row.requested_at,
      decided_at: row.decided_at,
      attached_at: row.attached_at,
      detached_at: row.detached_at,
      detach_reason: row.detach_reason,
    };
  }

  getAttachView(id) {
    return this.attachView(this.getAttachRow(id));
  }

  listAttachRequests({ status = null } = {}) {
    const rows = status
      ? this.db
          .prepare(
            `SELECT * FROM main_attach_requests WHERE status = ?
             ORDER BY requested_at DESC, id DESC`
          )
          .all(status)
      : this.db
          .prepare('SELECT * FROM main_attach_requests ORDER BY requested_at DESC, id DESC')
          .all();
    return rows.map((r) => this.attachView(r));
  }

  approveAttach(id) {
    const row = this.getAttachRow(id);
    if (!row) throw new WorkSessionError('not_found', `unknown attach request: ${id}`);
    if (row.status !== 'pending') {
      throw new WorkSessionError(
        'invalid_state',
        `attach request ${id} is ${row.status}, not pending`
      );
    }
    const session = this.getView(row.work_session_id);
    if (!session || session.archived) {
      throw new WorkSessionError('invalid_state', 'the work session is no longer active');
    }
    const at = this.now();
    if (row.requested_at >= 0 && session.expires_at <= at) {
      throw new WorkSessionError('invalid_state', 'the work session has expired');
    }
    this.db
      .prepare(
        `UPDATE main_attach_requests
         SET status = 'approved', decided_at = ?, attached_at = ?
         WHERE id = ? AND status = 'pending'`
      )
      .run(at, at, id);
    this.audit({
      agentTokenId: row.agent_token_id,
      agentName: row.agent_name,
      workSessionId: row.work_session_id,
      action: 'main_attach_approved',
      outcome: 'ok',
      detail: id,
    });
    return this.getAttachView(id);
  }

  denyAttach(id) {
    const row = this.getAttachRow(id);
    if (!row) throw new WorkSessionError('not_found', `unknown attach request: ${id}`);
    if (row.status !== 'pending') {
      throw new WorkSessionError('invalid_state', `attach request ${id} is ${row.status}, not pending`);
    }
    const at = this.now();
    this.db
      .prepare(
        `UPDATE main_attach_requests SET status = 'denied', decided_at = ? WHERE id = ? AND status = 'pending'`
      )
      .run(at, id);
    this.audit({
      agentTokenId: row.agent_token_id,
      agentName: row.agent_name,
      workSessionId: row.work_session_id,
      action: 'main_attach_denied',
      outcome: 'denied',
      detail: id,
    });
    return this.getAttachView(id);
  }

  detachAttach(id, reason = 'user_detach') {
    const row = this.getAttachRow(id);
    if (!row) throw new WorkSessionError('not_found', `unknown attach request: ${id}`);
    if (row.status === 'detached') return this.getAttachView(id);
    if (row.status !== 'approved') {
      throw new WorkSessionError('invalid_state', `attach request ${id} is ${row.status}, not attached`);
    }
    const at = this.now();
    this.db
      .prepare(
        `UPDATE main_attach_requests
         SET status = 'detached', detached_at = ?, detach_reason = ?
         WHERE id = ? AND status = 'approved'`
      )
      .run(at, String(reason), id);
    this.audit({
      agentTokenId: row.agent_token_id,
      agentName: row.agent_name,
      workSessionId: row.work_session_id,
      action: 'main_attach_detached',
      outcome: 'ok',
      detail: `${id}:${reason}`,
    });
    return this.getAttachView(id);
  }

  detachSessionAttaches(sessionId, reason = 'session_archived') {
    const at = this.now();
    const rows = this.db
      .prepare(
        `SELECT * FROM main_attach_requests
         WHERE work_session_id = ? AND status IN ('pending', 'approved')`
      )
      .all(sessionId);
    for (const row of rows) {
      if (row.status === 'approved') {
        this.db
          .prepare(
            `UPDATE main_attach_requests
             SET status = 'detached', detached_at = ?, detach_reason = ?
             WHERE id = ? AND status = 'approved'`
          )
          .run(at, reason, row.id);
        this.audit({
          agentTokenId: row.agent_token_id,
          agentName: row.agent_name,
          workSessionId: row.work_session_id,
          action: 'main_attach_detached',
          outcome: 'ok',
          detail: `${row.id}:${reason}`,
        });
      } else {
        this.db
          .prepare(
            `UPDATE main_attach_requests SET status = 'denied', decided_at = ? WHERE id = ? AND status = 'pending'`
          )
          .run(at, row.id);
      }
    }
  }

  detachTokenAttaches(tokenId, reason = 'token_revoked') {
    const rows = this.db
      .prepare(`SELECT id FROM main_attach_requests WHERE agent_token_id = ? AND status = 'approved'`)
      .all(tokenId);
    for (const row of rows) {
      this.detachAttach(row.id, reason);
    }
    const pending = this.db
      .prepare(`SELECT id FROM main_attach_requests WHERE agent_token_id = ? AND status = 'pending'`)
      .all(tokenId);
    const at = this.now();
    for (const row of pending) {
      this.db
        .prepare(
          `UPDATE main_attach_requests SET status = 'denied', decided_at = ? WHERE id = ? AND status = 'pending'`
        )
        .run(at, row.id);
    }
  }

  /** Gate for every tool call that targets the main session. */
  checkMainAccess(workSession, attachId) {
    if (typeof attachId !== 'string' || !attachId) {
      return {
        ok: false,
        code: 'main_attach_denied',
        message:
          'main-session attach is not approved: request an attach with main_session_attach_request and wait for the user to approve it',
      };
    }
    const row = this.getAttachRow(attachId);
    if (
      !row ||
      row.work_session_id !== workSession.session_id ||
      row.agent_token_id !== workSession.agent_token_id
    ) {
      return {
        ok: false,
        code: 'main_attach_denied',
        message: `main_attach_id ${attachId} is not an attach request of this work session`,
      };
    }
    if (row.status === 'pending') {
      return {
        ok: false,
        code: 'main_attach_pending',
        message: `main-session attach ${attachId} is waiting for the user's explicit approval`,
      };
    }
    if (row.status !== 'approved') {
      const why =
        row.status === 'detached'
          ? `was detached${row.detach_reason ? ` (${row.detach_reason})` : ''}`
          : 'was denied by the user';
      return {
        ok: false,
        code: 'main_attach_denied',
        message: `main-session attach ${attachId} ${why}; request a new attach and wait for approval`,
      };
    }
    if (row.attached_at === null) {
      return {
        ok: false,
        code: 'main_attach_denied',
        message: `main-session attach ${attachId} is not active`,
      };
    }
    return { ok: true, attach: this.attachView(row) };
  }

  /** State for the future "agent attached" indicator and Sessions page. */
  mainSessionState() {
    const active = this.db
      .prepare(
        `SELECT a.* FROM main_attach_requests a
         JOIN work_sessions s ON s.id = a.work_session_id
         WHERE a.status = 'approved' AND s.archived_at IS NULL
         ORDER BY a.attached_at ASC, a.id ASC`
      )
      .all()
      .map((r) => this.attachView(r));
    const pending = this.db
      .prepare(
        `SELECT a.* FROM main_attach_requests a
         JOIN work_sessions s ON s.id = a.work_session_id
         WHERE a.status = 'pending' AND s.archived_at IS NULL
         ORDER BY a.requested_at ASC, a.id ASC`
      )
      .all()
      .map((r) => this.attachView(r));
    return {
      attached_agents: active,
      pending_requests: pending,
      agent_attached: active.length > 0,
      detach_guarantee_seconds: 5,
      ui_built: false,
    };
  }

  // ---- audit log ---------------------------------------------------------

  audit({
    agentTokenId = null,
    agentName = null,
    workSessionId = null,
    action,
    tool = null,
    machineId = null,
    outcome = 'ok',
    detail = null,
  }) {
    this.db
      .prepare(
        `INSERT INTO audit_log
           (ts, agent_token_id, agent_name, work_session_id, action, tool, machine_id, outcome, detail)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)`
      )
      .run(
        this.now(),
        agentTokenId,
        agentName,
        workSessionId,
        String(action),
        tool,
        machineId,
        String(outcome),
        detail === null || detail === undefined ? null : String(detail).slice(0, 2000)
      );
    const count = this.db.prepare('SELECT COUNT(*) AS n FROM audit_log').get().n;
    if (count > AUDIT_MAX_ROWS) {
      this.db
        .prepare(
          `DELETE FROM audit_log WHERE id IN (
             SELECT id FROM audit_log ORDER BY id ASC LIMIT ?
           )`
        )
        .run(count - AUDIT_MAX_ROWS);
    }
  }

  listAudit({ limit = 100 } = {}) {
    const n = Math.min(Math.max(Number.isFinite(limit) ? Math.trunc(limit) : 100, 1), 1000);
    return this.db
      .prepare('SELECT * FROM audit_log ORDER BY id DESC LIMIT ?')
      .all(n)
      .map((r) => ({
        id: r.id,
        ts: r.ts,
        agent_token_id: r.agent_token_id,
        agent_name: r.agent_name,
        work_session_id: r.work_session_id,
        action: r.action,
        tool: r.tool,
        machine_id: r.machine_id,
        outcome: r.outcome,
        detail: r.detail,
      }));
  }
}
