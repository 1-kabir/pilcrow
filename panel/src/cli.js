import process from 'node:process';
import { openDb } from './db.js';
import { createUser, hasAnyUser } from './auth.js';
import {
  createEnrolmentToken,
  listEnrolmentTokens,
  revokeMachine,
} from './tokens.js';
import { loadConfig, ConfigError } from './config.js';

function usage() {
  console.log(`Usage: node src/cli.js <command> [args]

Commands:
  add-user <username> <password>        Add a panel login account (password >= 8 chars)
  list-users                            List panel login usernames
  create-token [--label X] [--ttl-hours N]  Create a one-time enrolment token
  list-tokens                           List enrolment tokens (no secrets)
  list-machines                         List enrolled machines
  revoke-machine <machine-id>           Revoke a machine key
`);
}

function parseOptions(args) {
  const opts = {};
  for (let i = 0; i < args.length; i++) {
    if (args[i].startsWith('--')) {
      const key = args[i].slice(2);
      const next = args[i + 1];
      if (next !== undefined && !next.startsWith('--')) {
        opts[key] = next;
        i++;
      } else {
        opts[key] = true;
      }
    }
  }
  return opts;
}

function main() {
  const [command, ...rest] = process.argv.slice(2);
  let config;
  try {
    config = loadConfig();
  } catch (err) {
    if (err instanceof ConfigError) {
      console.error(err.message);
      process.exitCode = 1;
      return;
    }
    throw err;
  }
  const db = openDb(config.dbPath);
  try {
    if (command === 'add-user') {
      const [username, password] = rest;
      if (!username || !password) return usage();
      if (username.length > 80 || /\s/.test(username)) {
        console.error('username must be 1..80 characters without whitespace');
        process.exitCode = 1;
        return;
      }
      if (password.length < 8) {
        console.error('password must be at least 8 characters');
        process.exitCode = 1;
        return;
      }
      createUser(db, username, password);
      console.log(`Added user ${username}`);
    } else if (command === 'list-users') {
      const rows = db.prepare('SELECT username, created_at FROM users ORDER BY created_at, username').all();
      if (!rows.length) console.log('No panel users.');
      for (const row of rows) {
        console.log(`${row.username}  created=${new Date(row.created_at).toISOString()}`);
      }
    } else if (command === 'create-token') {
      const opts = parseOptions(rest);
      const hours = Math.min(Math.max(Number(opts['ttl-hours']) || 0.25, 0.01), 720);
      const created = createEnrolmentToken(db, {
        label: typeof opts.label === 'string' ? opts.label.slice(0, 80) : null,
        ttlMs: hours * 60 * 60 * 1000,
      });
      console.log(`token: ${created.token}`);
      console.log(`id: ${created.id}`);
      console.log(`expires: ${new Date(created.expiresAt).toISOString()}`);
    } else if (command === 'list-tokens') {
      for (const t of listEnrolmentTokens(db)) {
        console.log(
          `${t.id}  label=${t.label ?? '-'}  expires=${new Date(t.expiresAt).toISOString()}  used=${t.usedAt ? new Date(t.usedAt).toISOString() : 'no'}  machine=${t.machineId ?? '-'}`
        );
      }
    } else if (command === 'list-machines') {
      const rows = db.prepare('SELECT id, name, hostname, os, online, last_seen_at FROM machines ORDER BY created_at').all();
      if (!rows.length) console.log('No machines enrolled.');
      for (const m of rows) {
        console.log(
          `${m.id}  name=${m.name}  online=${m.online ? 'yes' : 'no'}  last_seen=${m.last_seen_at ? new Date(m.last_seen_at).toISOString() : 'never'}  host=${m.hostname ?? '-'}  os=${m.os ?? '-'}`
        );
      }
    } else if (command === 'revoke-machine') {
      const [id] = rest;
      if (!id) return usage();
      console.log(revokeMachine(db, id) ? `Revoked ${id}` : `Machine not found: ${id}`);
    } else {
      if (command === undefined || command === '--help' || command === 'help') {
        console.log(`users: ${hasAnyUser(db) ? 'present' : 'none'}`);
      }
      usage();
    }
  } finally {
    db.close();
  }
}

main();
