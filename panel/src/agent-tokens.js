import crypto from 'node:crypto';
import { hashSecret, newSecret } from './auth.js';

/**
 * Per-agent tokens for the panel MCP endpoint. Tokens are shown once at issue
 * time and stored only as a SHA-256 hash. Revocation is immediate and also
 * detaches any approved main-session attach for that token.
 */
export function createAgentToken(db, { agentName, now = Date.now() } = {}) {
  const name = typeof agentName === 'string' ? agentName.trim() : '';
  if (!name) {
    const err = new Error('agent_name required');
    err.code = 'invalid_request';
    throw err;
  }
  if (name.length > 80) {
    const err = new Error('agent_name must be 80 characters or fewer');
    err.code = 'invalid_request';
    throw err;
  }
  const id = `agt_${crypto.randomBytes(12).toString('hex')}`;
  const token = newSecret('pc_ag');
  db.prepare(
    `INSERT INTO agent_tokens (id, agent_name, token_hash, created_at)
     VALUES (?, ?, ?, ?)`
  ).run(id, name, hashSecret(token), now);
  return { id, agent_name: name, token, created_at: now };
}

export function listAgentTokens(db) {
  return db
    .prepare(
      `SELECT id, agent_name, created_at, revoked_at
       FROM agent_tokens ORDER BY created_at ASC, id ASC`
    )
    .all()
    .map((r) => ({
      id: r.id,
      agent_name: r.agent_name,
      created_at: r.created_at,
      revoked_at: r.revoked_at,
      revoked: r.revoked_at !== null,
    }));
}

export function revokeAgentToken(db, id, { now = Date.now() } = {}) {
  const res = db
    .prepare('UPDATE agent_tokens SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL')
    .run(now, id);
  return res.changes === 1;
}

/** Returns the active agent token row for a bearer token, or null. */
export function validateAgentToken(db, token) {
  if (typeof token !== 'string' || !token) return null;
  const row = db
    .prepare(
      `SELECT id, agent_name, created_at
       FROM agent_tokens WHERE token_hash = ? AND revoked_at IS NULL`
    )
    .get(hashSecret(token));
  if (!row) return null;
  return { id: row.id, agent_name: row.agent_name, created_at: row.created_at };
}
