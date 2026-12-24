import test from 'node:test';
import assert from 'node:assert/strict';
import { openDb } from '../src/db.js';
import {
  createUser,
  authenticate,
  createSession,
  getSessionUser,
  deleteSession,
  hashPassword,
  verifyPassword,
} from '../src/auth.js';

test('password hashing and verification', () => {
  const hash = hashPassword('correct horse battery staple');
  assert.notEqual(hash, 'correct horse battery staple');
  assert.equal(verifyPassword('correct horse battery staple', hash), true);
  assert.equal(verifyPassword('wrong', hash), false);
  assert.equal(verifyPassword('x', 'not-a-hash'), false);
});

test('panel login and session lifecycle', () => {
  const db = openDb(':memory:');
  const now = 1_700_000_000_000;
  const user = createUser(db, 'kabir', 's3cret', now);

  assert.equal(authenticate(db, 'kabir', 's3cret')?.id, user.id);
  assert.equal(authenticate(db, 'kabir', 'wrong'), null);
  assert.equal(authenticate(db, 'nobody', 's3cret'), null);

  const session = createSession(db, user.id, { now, ttlMs: 1000 });
  assert.equal(getSessionUser(db, session.token, now + 500)?.username, 'kabir');
  assert.equal(getSessionUser(db, session.token, now + 1000), null);
  assert.equal(getSessionUser(db, 'garbage', now), null);

  deleteSession(db, session.token);
  assert.equal(getSessionUser(db, session.token, now), null);
});
