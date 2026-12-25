import { DatabaseSync } from 'node:sqlite';
import fs from 'node:fs';
import path from 'node:path';

export function openDb(file) {
  if (file !== ':memory:') {
    fs.mkdirSync(path.dirname(file), { recursive: true });
  }
  const db = new DatabaseSync(file);
  db.exec('PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;');
  db.exec(`
    CREATE TABLE IF NOT EXISTS users (
      id TEXT PRIMARY KEY,
      username TEXT NOT NULL UNIQUE,
      password_hash TEXT NOT NULL,
      created_at INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS sessions (
      token_hash TEXT PRIMARY KEY,
      user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
      created_at INTEGER NOT NULL,
      expires_at INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS enrol_tokens (
      id TEXT PRIMARY KEY,
      token_hash TEXT NOT NULL UNIQUE,
      label TEXT,
      created_at INTEGER NOT NULL,
      expires_at INTEGER NOT NULL,
      used_at INTEGER,
      machine_id TEXT
    );

    CREATE TABLE IF NOT EXISTS terminals (
      machine_id TEXT NOT NULL,
      session_id INTEGER NOT NULL,
      name TEXT NOT NULL,
      shell TEXT NOT NULL,
      state TEXT NOT NULL,
      exit_code INTEGER,
      cols INTEGER NOT NULL,
      rows INTEGER NOT NULL,
      created_at_ms INTEGER NOT NULL,
      updated_at_ms INTEGER NOT NULL,
      PRIMARY KEY (machine_id, session_id)
    );

    CREATE TABLE IF NOT EXISTS machines (
      id TEXT PRIMARY KEY,
      name TEXT NOT NULL,
      key_hash TEXT NOT NULL,
      hostname TEXT,
      os TEXT,
      node_version TEXT,
      created_at INTEGER NOT NULL,
      last_seen_at INTEGER,
      online INTEGER NOT NULL DEFAULT 0
    );

    CREATE TABLE IF NOT EXISTS agent_tokens (
      id TEXT PRIMARY KEY,
      agent_name TEXT NOT NULL,
      token_hash TEXT NOT NULL UNIQUE,
      created_at INTEGER NOT NULL,
      revoked_at INTEGER
    );

    CREATE TABLE IF NOT EXISTS work_sessions (
      id TEXT PRIMARY KEY,
      agent_token_id TEXT NOT NULL,
      agent_name TEXT NOT NULL,
      created_at INTEGER NOT NULL,
      expires_at INTEGER NOT NULL,
      archived_at INTEGER,
      archive_reason TEXT,
      archive_cleanup TEXT
    );

    CREATE TABLE IF NOT EXISTS work_session_machines (
      work_session_id TEXT NOT NULL,
      machine_id TEXT NOT NULL,
      first_touched_at INTEGER NOT NULL,
      PRIMARY KEY (work_session_id, machine_id)
    );

    CREATE TABLE IF NOT EXISTS work_session_resources (
      work_session_id TEXT NOT NULL,
      kind TEXT NOT NULL,
      machine_id TEXT NOT NULL,
      resource_id TEXT NOT NULL,
      created_at INTEGER NOT NULL,
      PRIMARY KEY (work_session_id, kind, machine_id, resource_id)
    );

    CREATE TABLE IF NOT EXISTS main_attach_requests (
      id TEXT PRIMARY KEY,
      work_session_id TEXT NOT NULL,
      agent_token_id TEXT NOT NULL,
      agent_name TEXT NOT NULL,
      status TEXT NOT NULL,
      reason TEXT,
      requested_at INTEGER NOT NULL,
      decided_at INTEGER,
      attached_at INTEGER,
      detached_at INTEGER,
      detach_reason TEXT
    );

    CREATE TABLE IF NOT EXISTS audit_log (
      id INTEGER PRIMARY KEY AUTOINCREMENT,
      ts INTEGER NOT NULL,
      agent_token_id TEXT,
      agent_name TEXT,
      work_session_id TEXT,
      action TEXT NOT NULL,
      tool TEXT,
      machine_id TEXT,
      outcome TEXT NOT NULL,
      detail TEXT
    );
  `);
  return db;
}
