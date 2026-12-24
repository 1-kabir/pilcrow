import test from 'node:test';
import assert from 'node:assert/strict';
import { openDb } from '../src/db.js';
import {
  createEnrolmentToken,
  exchangeEnrolmentToken,
  validateMachineKey,
  revokeMachine,
  getMachine,
  listEnrolmentTokens,
} from '../src/tokens.js';

test('one-time enrolment token: create, exchange once, reject reuse', () => {
  const db = openDb(':memory:');
  const now = 1_700_000_000_000;
  const created = createEnrolmentToken(db, { label: 'laptop', now });

  assert.match(created.token, /^pc_enr_/);
  assert.equal(created.expiresAt, now + 24 * 60 * 60 * 1000);
  // Plaintext token must not be stored in SQLite.
  const stored = db.prepare('SELECT token_hash FROM enrol_tokens WHERE id = ?').get(created.id);
  assert.notEqual(stored.token_hash, created.token);
  assert.equal(stored.token_hash.length, 64);

  const first = exchangeEnrolmentToken(
    db,
    created.token,
    { name: 'Laptop', hostname: 'lap', os: 'linux', agentVersion: '0.1.0' },
    { now: now + 1000, wsUrl: 'ws://panel/agent/ws' }
  );
  assert.equal(first.ok, true);
  assert.match(first.machine.id, /^m_/);
  assert.match(first.machine.key, /^pc_mk_/);
  assert.equal(first.machine.name, 'Laptop');

  const machine = getMachine(db, first.machine.id);
  assert.equal(machine.name, 'Laptop');
  assert.equal(machine.online, false);
  assert.equal(machine.lastSeenAt, null);

  const tokenRow = listEnrolmentTokens(db).find((t) => t.id === created.id);
  assert.equal(tokenRow.usedAt, now + 1000);
  assert.equal(tokenRow.machineId, first.machine.id);

  const reuse = exchangeEnrolmentToken(db, created.token, { name: 'Other' }, { now: now + 2000 });
  assert.equal(reuse.ok, false);
  assert.equal(reuse.error, 'token_used');
});

test('expired token is rejected and stays unused', () => {
  const db = openDb(':memory:');
  const now = 1_700_000_000_000;
  const created = createEnrolmentToken(db, { ttlMs: 60_000, now });

  const expired = exchangeEnrolmentToken(db, created.token, { name: 'Box' }, { now: now + 60_000 });
  assert.equal(expired.ok, false);
  assert.equal(expired.error, 'token_expired');

  const row = listEnrolmentTokens(db).find((t) => t.id === created.id);
  assert.equal(row.usedAt, null);

  const inTime = exchangeEnrolmentToken(db, created.token, { name: 'Box' }, { now: now + 59_999 });
  assert.equal(inTime.ok, true);
});

test('unknown token and malformed enrolment requests are rejected', () => {
  const db = openDb(':memory:');
  const unknown = exchangeEnrolmentToken(db, 'pc_enr_does_not_exist', { name: 'Box' });
  assert.deepEqual(unknown, { ok: false, error: 'invalid_token' });

  const noName = exchangeEnrolmentToken(db, 'anything', { name: '   ' });
  assert.deepEqual(noName, { ok: false, error: 'invalid_request' });
});

test('per-machine key validation and revocation', () => {
  const db = openDb(':memory:');
  const created = createEnrolmentToken(db);
  const enrolled = exchangeEnrolmentToken(db, created.token, { name: 'Box' });
  assert.equal(enrolled.ok, true);
  const { id, key } = enrolled.machine;

  assert.equal(validateMachineKey(db, id, key).id, id);
  assert.equal(validateMachineKey(db, id, 'pc_mk_wrong'), null);
  assert.equal(validateMachineKey(db, 'm_missing', key), null);
  assert.equal(validateMachineKey(db, null, key), null);

  assert.equal(revokeMachine(db, id), true);
  assert.equal(revokeMachine(db, id), false);
  assert.equal(validateMachineKey(db, id, key), null);
  assert.equal(getMachine(db, id), null);
});
