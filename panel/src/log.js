const LEVELS = { error: 0, warn: 1, info: 2, debug: 3 };
let currentLevel = 'info';

export function setLogLevel(level) {
  if (!(level in LEVELS)) throw new Error(`unknown log level: ${level}`);
  currentLevel = level;
}

export function getLogLevel() {
  return currentLevel;
}

function enabled(level) {
  return LEVELS[level] <= LEVELS[currentLevel];
}

export function logError(...args) {
  if (enabled('error')) console.error(...args);
}

export function logWarn(...args) {
  if (enabled('warn')) console.warn(...args);
}

export function logInfo(...args) {
  if (enabled('info')) console.log(...args);
}

export function logDebug(...args) {
  if (enabled('debug')) console.log(...args);
}
