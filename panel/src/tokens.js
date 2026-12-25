import crypto from 'node:crypto';
import { hashSecret, newSecret } from './auth.js';

/** Spec pilcrow-01: enrolment token expires 15 minutes after issue. */
const DEFAULT_TOKEN_TTL_MS = 15 * 60 * 1000;

function newId(prefix) {
  return `${prefix}_${crypto.randomBytes(12).toString('hex')}`;
}

export function createEnrolmentToken(
  db,
  { label = null, ttlMs = DEFAULT_TOKEN_TTL_MS, now = Date.now() } = {}
) {
  const id = newId('tok');
  const token = newSecret('pc_enr');
  const expiresAt = now + ttlMs;
  db.prepare(
    `INSERT INTO enrol_tokens (id, token_hash, label, created_at, expires_at)
     VALUES (?, ?, ?, ?, ?)`
  ).run(id, hashSecret(token), label, now, expiresAt);
  return { id, token, label, createdAt: now, expiresAt };
}

export function listEnrolmentTokens(db) {
  return db
    .prepare(
      `SELECT id, label, created_at, expires_at, used_at, machine_id
       FROM enrol_tokens ORDER BY created_at DESC`
    )
    .all()
    .map((r) => ({
      id: r.id,
      label: r.label,
      createdAt: r.created_at,
      expiresAt: r.expires_at,
      usedAt: r.used_at,
      machineId: r.machine_id,
    }));
}

export function exchangeEnrolmentToken(
  db,
  token,
  { name, hostname = null, os = null, nodeVersion = null } = {},
  { now = Date.now(), wsUrl = null } = {}
) {
  if (typeof token !== 'string' || !token || typeof name !== 'string' || !name.trim()) {
    return { ok: false, error: 'invalid_request' };
  }
  const row = db
    .prepare('SELECT * FROM enrol_tokens WHERE token_hash = ?')
    .get(hashSecret(token));
  if (!row) return { ok: false, error: 'invalid_token' };
  if (row.used_at !== null) return { ok: false, error: 'token_used' };
  if (row.expires_at <= now) return { ok: false, error: 'token_expired' };

  const machineId = newId('m');
  const machineKey = newSecret('pc_mk');
  const machineName = name.trim();

  db.exec('BEGIN IMMEDIATE');
  try {
    const updated = db
      .prepare(
        `UPDATE enrol_tokens SET used_at = ?, machine_id = ?
         WHERE id = ? AND used_at IS NULL`
      )
      .run(now, machineId, row.id);
    if (updated.changes !== 1) {
      db.exec('ROLLBACK');
      return { ok: false, error: 'token_used' };
    }
    db.prepare(
      `INSERT INTO machines
         (id, name, key_hash, hostname, os, node_version, created_at, last_seen_at, online)
       VALUES (?, ?, ?, ?, ?, ?, ?, NULL, 0)`
    ).run(machineId, machineName, hashSecret(machineKey), hostname, os, nodeVersion, now);
    db.exec('COMMIT');
  } catch (err) {
    db.exec('ROLLBACK');
    throw err;
  }

  return {
    ok: true,
    machine: { id: machineId, name: machineName, key: machineKey },
    wsUrl,
  };
}

function safeEqualHex(a, b) {
  const left = Buffer.from(a, 'utf8');
  const right = Buffer.from(b, 'utf8');
  return left.length === right.length && crypto.timingSafeEqual(left, right);
}

export function validateMachineKey(db, machineId, key) {
  if (!machineId || !key) return null;
  const row = db.prepare('SELECT id, name, key_hash FROM machines WHERE id = ?').get(machineId);
  if (!row) return null;
  if (!safeEqualHex(row.key_hash, hashSecret(key))) return null;
  return { id: row.id, name: row.name };
}

export function updateMachineInfo(db, machineId, { hostname, os, nodeVersion } = {}) {
  db.prepare(
    `UPDATE machines SET
       hostname = COALESCE(?, hostname),
       os = COALESCE(?, os),
       node_version = COALESCE(?, node_version)
     WHERE id = ?`
  ).run(hostname ?? null, os ?? null, nodeVersion ?? null, machineId);
}

export function revokeMachine(db, machineId) {
  const res = db.prepare('DELETE FROM machines WHERE id = ?').run(machineId);
  return res.changes === 1;
}

export function getMachine(db, machineId) {
  const row = db.prepare('SELECT * FROM machines WHERE id = ?').get(machineId);
  if (!row) return null;
  return {
    id: row.id,
    name: row.name,
    hostname: row.hostname,
    os: row.os,
    nodeVersion: row.node_version,
    createdAt: row.created_at,
    lastSeenAt: row.last_seen_at,
    online: Boolean(row.online),
  };
}
