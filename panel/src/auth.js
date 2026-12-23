import crypto from 'node:crypto';

const SCRYPT_KEYLEN = 32;

export function hashSecret(secret) {
  return crypto.createHash('sha256').update(String(secret)).digest('hex');
}

export function newSecret(prefix, bytes = 24) {
  return `${prefix}_${crypto.randomBytes(bytes).toString('base64url')}`;
}

export function hashPassword(password) {
  const salt = crypto.randomBytes(16);
  const derived = crypto.scryptSync(password, salt, SCRYPT_KEYLEN);
  return `scrypt$${salt.toString('hex')}$${derived.toString('hex')}`;
}

export function verifyPassword(password, stored) {
  const parts = String(stored).split('$');
  if (parts.length !== 3 || parts[0] !== 'scrypt') return false;
  const salt = Buffer.from(parts[1], 'hex');
  const expected = Buffer.from(parts[2], 'hex');
  const actual = crypto.scryptSync(password, salt, expected.length);
  return actual.length === expected.length && crypto.timingSafeEqual(actual, expected);
}

export function createUser(db, username, password, now = Date.now()) {
  const id = `u_${crypto.randomUUID()}`;
  db.prepare(
    'INSERT INTO users (id, username, password_hash, created_at) VALUES (?, ?, ?, ?)'
  ).run(id, username, hashPassword(password), now);
  return { id, username };
}

export function authenticate(db, username, password) {
  const user = db
    .prepare('SELECT id, username, password_hash FROM users WHERE username = ?')
    .get(username);
  if (!user || !verifyPassword(password, user.password_hash)) return null;
  return { id: user.id, username: user.username };
}

export function createSession(db, userId, { now = Date.now(), ttlMs = 7 * 24 * 60 * 60 * 1000 } = {}) {
  const token = crypto.randomBytes(32).toString('base64url');
  db.prepare(
    'INSERT INTO sessions (token_hash, user_id, created_at, expires_at) VALUES (?, ?, ?, ?)'
  ).run(hashSecret(token), userId, now, now + ttlMs);
  return { token, expiresAt: now + ttlMs };
}

export function getSessionUser(db, token, now = Date.now()) {
  if (!token) return null;
  const row = db
    .prepare(
      `SELECT u.id, u.username
       FROM sessions s JOIN users u ON u.id = s.user_id
       WHERE s.token_hash = ? AND s.expires_at > ?`
    )
    .get(hashSecret(token), now);
  return row ? { id: row.id, username: row.username } : null;
}

export function deleteSession(db, token) {
  if (!token) return;
  db.prepare('DELETE FROM sessions WHERE token_hash = ?').run(hashSecret(token));
}

export function hasAnyUser(db) {
  return Boolean(db.prepare('SELECT 1 AS x FROM users LIMIT 1').get());
}
