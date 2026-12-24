import test from 'node:test';
import assert from 'node:assert/strict';
import { openDb } from '../src/db.js';
import { createEnrolmentToken, exchangeEnrolmentToken } from '../src/tokens.js';
import { Presence } from '../src/presence.js';

function enroll(db, name, now = 0) {
  const tok = createEnrolmentToken(db, { now });
  const res = exchangeEnrolmentToken(db, tok.token, { name }, { now });
  assert.equal(res.ok, true);
  return res.machine;
}

test('presence: online on connect/heartbeat, offline after heartbeat staleness', () => {
  const db = openDb(':memory:');
  let clock = 10_000;
  const presence = new Presence(db, { offlineAfterMs: 30_000, now: () => clock });
  const machine = enroll(db, 'box-a', clock);

  const closed = [];
  const fakeWs = { close: (code, reason) => closed.push({ code, reason }) };

  presence.attach(machine.id, fakeWs);
  let [row] = presence.listMachines();
  assert.equal(row.online, true);
  assert.equal(row.lastSeenAt, 10_000);

  // Heartbeats keep it online and advance last_seen_at.
  clock = 20_000;
  assert.equal(presence.heartbeat(machine.id), true);
  clock = 40_000;
  presence.heartbeat(machine.id);
  assert.deepEqual(presence.sweep(clock), []);
  assert.equal(presence.listMachines()[0].online, true);

  // Exactly at the threshold is not stale yet.
  clock = 70_000;
  assert.deepEqual(presence.sweep(clock), []);
  assert.equal(presence.listMachines()[0].online, true);

  // One ms past the threshold -> offline and socket closed.
  clock = 70_001;
  assert.deepEqual(presence.sweep(clock), [machine.id]);
  [row] = presence.listMachines();
  assert.equal(row.online, false);
  assert.equal(row.lastSeenAt, 40_000);
  assert.deepEqual(closed, [{ code: 4000, reason: 'heartbeat timeout' }]);
});

test('presence: disconnect marks offline immediately but keeps last seen', () => {
  const db = openDb(':memory:');
  let clock = 5_000;
  const presence = new Presence(db, { offlineAfterMs: 30_000, now: () => clock });
  const machine = enroll(db, 'box-b', clock);
  const ws1 = { close() {} };
  const ws2 = { close() {} };

  presence.attach(machine.id, ws1);
  presence.attach(machine.id, ws2);
  clock = 6_000;
  presence.heartbeat(machine.id);

  // One of two sockets drops: still online.
  presence.detach(machine.id, ws1);
  assert.equal(presence.listMachines()[0].online, true);

  // Last socket drops: offline now, last seen preserved.
  presence.detach(machine.id, ws2);
  const row = presence.listMachines()[0];
  assert.equal(row.online, false);
  assert.equal(row.lastSeenAt, 6_000);
});

test('isStale handles never-seen and threshold boundaries', () => {
  const presence = new Presence(openDb(':memory:'), { offlineAfterMs: 1000, now: () => 5000 });
  assert.equal(presence.isStale(null, 5000), true);
  assert.equal(presence.isStale(4000, 5000), false);
  assert.equal(presence.isStale(4000, 5001), true);
});

test('closeAll revokes active sockets and marks offline', () => {
  const db = openDb(':memory:');
  const presence = new Presence(db, { offlineAfterMs: 30_000, now: () => 100 });
  const machine = enroll(db, 'box-c', 100);
  let closedCode = null;
  presence.attach(machine.id, { close: (code) => { closedCode = code; } });
  presence.closeAll(machine.id);
  assert.equal(closedCode, 4001);
  assert.equal(presence.listMachines()[0].online, false);
});
