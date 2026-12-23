import path from 'node:path';
import { fileURLToPath } from 'node:url';

export const PANEL_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

export function defaultDbPath() {
  return process.env.PILCROW_DB || path.join(PANEL_ROOT, 'data', 'pilcrow.sqlite');
}

export function defaultPort() {
  return Number(process.env.PORT || process.env.PILCROW_PORT || 8787);
}

export function defaultHost() {
  return process.env.PILCROW_HOST || '0.0.0.0';
}
