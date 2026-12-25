import path from 'node:path';
import { fileURLToPath } from 'node:url';

export const PANEL_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
export const PANEL_VERSION = '0.1.0';
export const PANEL_PROTOCOL_VERSION = '1.0';

/** Feature availability reported by the panel health endpoints. UI is held. */
export const PANEL_FEATURES = Object.freeze({
  terminal: true,
  files: true,
  system: true,
  browser: true,
  mcp: true,
  work_sessions: true,
  ui: false,
});

export const LOG_LEVELS = ['error', 'warn', 'info', 'debug'];

export class ConfigError extends Error {
  constructor(errors) {
    super(`invalid Pilcrow configuration:\n - ${errors.join('\n - ')}`);
    this.name = 'ConfigError';
    this.errors = errors;
  }
}

function parseInteger(raw, name, { defaultValue, min, max }) {
  if (raw === undefined || raw === null || String(raw).trim() === '') return defaultValue;
  const text = String(raw).trim();
  if (!/^-?\d+$/.test(text)) {
    throw new ConfigError([`${name} must be an integer (got "${raw}")`]);
  }
  const value = Number(text);
  if (!Number.isSafeInteger(value) || value < min || value > max) {
    throw new ConfigError([`${name} must be between ${min} and ${max} (got ${value})`]);
  }
  return value;
}

/**
 * Single validated configuration surface for the panel. All values come from
 * PILCROW_* environment variables (see README / docs/assembly.md). Invalid
 * values throw ConfigError before the panel binds a port or opens the DB.
 */
export function loadConfig(env = process.env) {
  const errors = [];

  let host = (env.PILCROW_HOST ?? '127.0.0.1').trim();
  if (!host) errors.push('PILCROW_HOST must not be empty');
  else if (/\s/.test(host)) errors.push(`PILCROW_HOST must not contain whitespace (got "${host}")`);

  let port = 8787;
  try {
    port = parseInteger(env.PILCROW_PORT ?? env.PORT, 'PILCROW_PORT', {
      defaultValue: 8787,
      min: 0,
      max: 65535,
    });
  } catch (err) {
    errors.push(...(err.errors || [err.message]));
  }

  const dataDirRaw = env.PILCROW_DATA_DIR;
  const dataDir =
    dataDirRaw !== undefined && String(dataDirRaw).trim() !== ''
      ? path.resolve(String(dataDirRaw).trim())
      : path.join(PANEL_ROOT, 'data');
  const dbRaw = env.PILCROW_DB;
  const dbPath =
    dbRaw !== undefined && String(dbRaw).trim() !== ''
      ? path.resolve(String(dbRaw).trim())
      : path.join(dataDir, 'pilcrow.sqlite');

  const adminUserRaw = env.PILCROW_ADMIN_USER;
  const adminPasswordRaw = env.PILCROW_ADMIN_PASSWORD;
  const adminUser = adminUserRaw !== undefined && String(adminUserRaw).trim() !== '' ? String(adminUserRaw).trim() : null;
  const adminPassword =
    adminPasswordRaw !== undefined && adminPasswordRaw !== '' ? String(adminPasswordRaw) : null;
  if (adminUser && !adminPassword) {
    errors.push('PILCROW_ADMIN_PASSWORD is required when PILCROW_ADMIN_USER is set');
  }
  if (!adminUser && adminPassword) {
    errors.push('PILCROW_ADMIN_USER is required when PILCROW_ADMIN_PASSWORD is set');
  }
  if (adminPassword && adminPassword.length < 8) {
    errors.push('PILCROW_ADMIN_PASSWORD must be at least 8 characters');
  }

  const logLevel = String(env.PILCROW_LOG_LEVEL ?? 'info').trim().toLowerCase();
  if (!LOG_LEVELS.includes(logLevel)) {
    errors.push(`PILCROW_LOG_LEVEL must be one of ${LOG_LEVELS.join(', ')} (got "${env.PILCROW_LOG_LEVEL}")`);
  }

  let heartbeatIntervalMs = 15000;
  let offlineAfterMs = 45000;
  let sweepIntervalMs = 5000;
  try {
    heartbeatIntervalMs = parseInteger(env.PILCROW_HEARTBEAT_INTERVAL_MS, 'PILCROW_HEARTBEAT_INTERVAL_MS', {
      defaultValue: 15000,
      min: 100,
      max: 600000,
    });
  } catch (err) {
    errors.push(...(err.errors || [err.message]));
  }
  try {
    offlineAfterMs = parseInteger(env.PILCROW_OFFLINE_AFTER_MS, 'PILCROW_OFFLINE_AFTER_MS', {
      defaultValue: 45000,
      min: 200,
      max: 3600000,
    });
  } catch (err) {
    errors.push(...(err.errors || [err.message]));
  }
  try {
    sweepIntervalMs = parseInteger(env.PILCROW_SWEEP_INTERVAL_MS, 'PILCROW_SWEEP_INTERVAL_MS', {
      defaultValue: 5000,
      min: 50,
      max: 600000,
    });
  } catch (err) {
    errors.push(...(err.errors || [err.message]));
  }
  if (!errors.length && offlineAfterMs <= heartbeatIntervalMs) {
    errors.push(
      `PILCROW_OFFLINE_AFTER_MS (${offlineAfterMs}) must be greater than PILCROW_HEARTBEAT_INTERVAL_MS (${heartbeatIntervalMs})`
    );
  }

  if (errors.length) throw new ConfigError(errors);

  return {
    host,
    port,
    dataDir,
    dbPath,
    adminUser,
    adminPassword,
    logLevel,
    heartbeatIntervalMs,
    offlineAfterMs,
    sweepIntervalMs,
  };
}

export function defaultDbPath(env = process.env) {
  return loadConfig(env).dbPath;
}

export function defaultPort(env = process.env) {
  return loadConfig(env).port;
}

export function defaultHost(env = process.env) {
  return loadConfig(env).host;
}
