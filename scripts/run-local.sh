#!/usr/bin/env bash
# Pilcrow local assembly: start panel + node together for local dev, wait for
# readiness, print URLs, and shut both down cleanly (tree-kill + port check).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

fail() {
  printf 'pilcrow dev: error: %s\n' "$*" >&2
  exit 1
}

command -v node >/dev/null 2>&1 || fail "node is not installed (need Node >= 22.5)"
node -e 'const [maj,min]=process.versions.node.split(".").map(Number); if (maj<22 || (maj===22 && min<5)) process.exit(1)' ||
  fail "Node >= 22.5 is required (found $(node --version))"
[ -d "$ROOT/panel/node_modules" ] || fail "panel dependencies are missing; run: npm --prefix panel ci"

export PATH="$HOME/.cargo/bin:$PATH"
NODE_BIN="${PILCROW_NODE_BIN:-$ROOT/node/target/debug/pilcrow-node}"
if [ ! -x "$NODE_BIN" ]; then
  command -v cargo >/dev/null 2>&1 ||
    fail "pilcrow-node binary not found at $NODE_BIN and cargo is not installed; build it or set PILCROW_NODE_BIN"
  echo "pilcrow dev: building pilcrow-node..."
  cargo build --manifest-path "$ROOT/node/Cargo.toml" >/dev/null || fail "cargo build failed"
fi
[ -x "$NODE_BIN" ] || fail "pilcrow-node binary is not executable: $NODE_BIN"

DEV_DIR="${PILCROW_DEV_DIR:-$ROOT/.pilcrow-dev}"
HOST="${PILCROW_HOST:-127.0.0.1}"
PORT="${PILCROW_PORT:-8787}"
CONNECT_HOST="$HOST"
if [ "$CONNECT_HOST" = "0.0.0.0" ]; then CONNECT_HOST="127.0.0.1"; fi
LOG_LEVEL="${PILCROW_LOG_LEVEL:-info}"
NODE_NAME="${PILCROW_NODE_NAME:-local-dev}"
PANEL_DATA="$DEV_DIR/panel"
DB_PATH="$PANEL_DATA/pilcrow.sqlite"
NODE_STATE="$DEV_DIR/node"
mkdir -p "$PANEL_DATA" "$NODE_STATE"
PANEL_LOG="$DEV_DIR/panel.log"
NODE_LOG="$DEV_DIR/node.log"

export PILCROW_DATA_DIR="$PANEL_DATA"
export PILCROW_DB="$DB_PATH"
export PILCROW_HOST="$HOST"
export PILCROW_PORT="$PORT"
export PILCROW_LOG_LEVEL="$LOG_LEVEL"
if [ -n "${PILCROW_ADMIN_PASSWORD:-}" ] && [ -z "${PILCROW_ADMIN_USER:-}" ]; then
  export PILCROW_ADMIN_USER="admin"
fi

PANEL_PID=""
NODE_PID=""
CLEANED=0

port_free() {
  node -e 'const net=require("node:net"); const s=net.createServer(); s.once("error",()=>process.exit(1)); s.listen(Number(process.argv[1]), process.argv[2], ()=>{s.close(()=>process.exit(0));});' "$1" "$2" >/dev/null 2>&1
}

kill_group() {
  local pid="$1" sig="$2"
  if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
    kill "-$sig" -- "-$pid" 2>/dev/null || kill "-$sig" "$pid" 2>/dev/null || true
  fi
}

wait_gone() {
  local pid="$1" tries="${2:-50}" i=0
  if [ -z "$pid" ]; then return 0; fi
  while [ "$i" -lt "$tries" ]; do
    if ! kill -0 "$pid" 2>/dev/null && ! kill -0 -- "-$pid" 2>/dev/null; then
      return 0
    fi
    sleep 0.1
    i=$((i + 1))
  done
  return 1
}

cleanup() {
  local status=$?
  if [ "$CLEANED" = "1" ]; then return "$status"; fi
  CLEANED=1
  trap - EXIT INT TERM
  set +e
  echo ""
  echo "pilcrow dev: stopping panel and node..."
  kill_group "$NODE_PID" TERM
  kill_group "$PANEL_PID" TERM
  if ! wait_gone "$NODE_PID" 50; then kill_group "$NODE_PID" KILL; wait_gone "$NODE_PID" 20; fi
  if ! wait_gone "$PANEL_PID" 50; then kill_group "$PANEL_PID" KILL; wait_gone "$PANEL_PID" 20; fi
  wait "$NODE_PID" 2>/dev/null || true
  wait "$PANEL_PID" 2>/dev/null || true
  if [ -x "$NODE_BIN" ] && [ -d "$NODE_STATE" ]; then
    "$NODE_BIN" --state-dir "$NODE_STATE" cleanup-strays >/dev/null 2>&1 || true
  fi
  local clean=1
  if ! port_free "$PORT" "$HOST"; then
    echo "pilcrow dev: error: port $PORT on $HOST is still in use after shutdown" >&2
    clean=0
  fi
  for pid in "$PANEL_PID" "$NODE_PID"; do
    if [ -n "$pid" ] && kill -0 -- "-$pid" 2>/dev/null; then
      echo "pilcrow dev: error: process group $pid is still alive after shutdown" >&2
      clean=0
    fi
  done
  if [ "$clean" = "1" ]; then
    echo "pilcrow dev: stopped cleanly; port $PORT freed, no orphan processes."
    if [ "$status" = "130" ] || [ "$status" = "143" ]; then status=0; fi
  elif [ "$status" = "0" ]; then
    status=1
  fi
  if [ "$status" != "0" ]; then
    echo "pilcrow dev: last panel log lines:" >&2
    tail -n 20 "$PANEL_LOG" >&2 2>/dev/null || true
    echo "pilcrow dev: last node log lines:" >&2
    tail -n 20 "$NODE_LOG" >&2 2>/dev/null || true
  fi
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Bootstrap a login only for an empty panel database. Never commit credentials.
NEW_USER=0
ADMIN_USER=""
ADMIN_PASSWORD=""
USERS="$(node panel/src/cli.js list-users)"
if [ "$USERS" = "No panel users." ]; then
  NEW_USER=1
  ADMIN_USER="${PILCROW_ADMIN_USER:-admin}"
  if [ -n "${PILCROW_ADMIN_PASSWORD:-}" ]; then
    ADMIN_PASSWORD="$PILCROW_ADMIN_PASSWORD"
  else
    ADMIN_PASSWORD="$(node -e 'console.log(require("node:crypto").randomBytes(12).toString("base64url"))')"
  fi
fi

: >"$PANEL_LOG"
: >"$NODE_LOG"
if [ "$NEW_USER" = "1" ]; then
  setsid env PILCROW_ADMIN_USER="$ADMIN_USER" PILCROW_ADMIN_PASSWORD="$ADMIN_PASSWORD" \
    node panel/src/server.js >"$PANEL_LOG" 2>&1 &
else
  setsid node panel/src/server.js >"$PANEL_LOG" 2>&1 &
fi
PANEL_PID=$!

PANEL_URL="http://$CONNECT_HOST:$PORT"
READY=0
for _ in $(seq 1 150); do
  if ! kill -0 "$PANEL_PID" 2>/dev/null; then break; fi
  if node -e 'fetch(process.argv[1]+"/healthz").then(r=>{if(!r.ok)process.exit(1);return r.json()}).then(j=>{if(!j.ok)process.exit(1)}).catch(()=>process.exit(1))' "$PANEL_URL" >/dev/null 2>&1; then
    READY=1
    break
  fi
  sleep 0.1
done
if [ "$READY" != "1" ]; then
  echo "pilcrow dev: panel did not become ready" >&2
  cat "$PANEL_LOG" >&2 2>/dev/null || true
  exit 1
fi

TOKEN="$(node panel/src/cli.js create-token --label local-dev | awk '/^token: /{print $2}')"
[ -n "$TOKEN" ] || fail "could not create an enrolment token"
"$NODE_BIN" --state-dir "$NODE_STATE" enroll --panel "$PANEL_URL" --token "$TOKEN" --name "$NODE_NAME" >/dev/null ||
  fail "node enrolment failed"

setsid env PILCROW_STATE_DIR="$NODE_STATE" PILCROW_LOG_LEVEL="$LOG_LEVEL" \
  "$NODE_BIN" run >"$NODE_LOG" 2>&1 &
NODE_PID=$!

NODE_READY=0
for _ in $(seq 1 100); do
  if ! kill -0 "$NODE_PID" 2>/dev/null; then break; fi
  if "$NODE_BIN" --state-dir "$NODE_STATE" health >/dev/null 2>&1; then
    NODE_READY=1
    break
  fi
  sleep 0.15
done
if [ "$NODE_READY" != "1" ]; then
  echo "pilcrow dev: node did not connect to the panel" >&2
  echo "--- panel log ---" >&2
  tail -n 20 "$PANEL_LOG" >&2 2>/dev/null || true
  echo "--- node log ---" >&2
  tail -n 20 "$NODE_LOG" >&2 2>/dev/null || true
  exit 1
fi

echo "Pilcrow local dev is ready."
echo "  Panel URL:    $PANEL_URL"
echo "  Health:       $PANEL_URL/healthz"
echo "  MCP endpoint: $PANEL_URL/mcp"
echo "  Node:         $NODE_NAME (state: $NODE_STATE)"
if [ "$NEW_USER" = "1" ]; then
  echo "  Login:        $ADMIN_USER / $ADMIN_PASSWORD  (generated for this empty local database; shown once)"
else
  echo "  Login:        existing panel user (PILCROW_ADMIN_USER/PASSWORD only bootstrap an empty database)"
fi
echo "  Logs:         $PANEL_LOG, $NODE_LOG"
echo "  Press Ctrl-C to stop both cleanly."
echo "PILCROW_DEV_READY panel=$CONNECT_HOST:$PORT node_pid=$NODE_PID panel_pid=$PANEL_PID"

while true; do
  if ! kill -0 "$PANEL_PID" 2>/dev/null; then
    echo "pilcrow dev: error: panel exited unexpectedly" >&2
    exit 1
  fi
  if ! kill -0 "$NODE_PID" 2>/dev/null; then
    echo "pilcrow dev: error: node exited unexpectedly" >&2
    exit 1
  fi
  sleep 0.2
done
