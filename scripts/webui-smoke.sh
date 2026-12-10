#!/usr/bin/env bash
# Smoke the official Web UI host path against a live girder serve.
# Usage: scripts/webui-smoke.sh [path-to-upstream-dist-index]
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIST_INDEX="${1:-/data/workspace/github/deepseek-harness/apps/web/dist/index.html}"
# Pick a free loopback port unless the caller set BIND=host:port.
if [[ -z "${BIND:-}" ]]; then
  BIND="127.0.0.1:$(python3 - <<'PY'
import socket
s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()
PY
)"
fi
SESSIONS="$(mktemp -d /tmp/girder-webui-smoke-XXXXXX)"
LOG="$SESSIONS/serve.log"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/tmp/girder-cargo-target}"
BIN="$CARGO_TARGET_DIR/debug/girder"

if [[ ! -f "$DIST_INDEX" ]]; then
  echo "missing dist index: $DIST_INDEX" >&2
  exit 1
fi
if [[ ! -x "$BIN" ]]; then
  echo "building girder (girder-cli package)..."
  cargo build -p girder-cli --manifest-path "$ROOT/Cargo.toml"
fi

cleanup() {
  if [[ -n "${PID:-}" ]] && kill -0 "$PID" 2>/dev/null; then
    kill "$PID" 2>/dev/null || true
    wait "$PID" 2>/dev/null || true
  fi
}
trap cleanup EXIT

GIRDER_SESSIONS="$SESSIONS/sessions" \
  "$BIN" serve --bind "$BIND" --dist-index "$DIST_INDEX" >"$LOG" 2>&1 &
PID=$!

for _ in $(seq 1 60); do
  if rg -q 'listening|http://|Browser|entry' "$LOG" 2>/dev/null; then
    break
  fi
  if ! kill -0 "$PID" 2>/dev/null; then
    echo "serve exited early:" >&2
    cat "$LOG" >&2
    exit 1
  fi
  sleep 0.25
done

# Prefer the printed browser entry URL (includes one-time token).
ENTRY="$(rg -o 'https?://[^ ]+' "$LOG" | head -1 || true)"
if [[ -z "$ENTRY" ]]; then
  ENTRY="http://$BIND/"
fi

echo "entry: $ENTRY"
EXCHANGE="$(curl -sS -D "$SESSIONS/headers.txt" -o /dev/null "$ENTRY" || true)"
COOKIE="$(rg -i '^set-cookie:' "$SESSIONS/headers.txt" | head -1 | sed 's/[Ss]et-[Cc]ookie: //;s/;.*//')"
STATUS_AUTH="$(curl -sS -o "$SESSIONS/index.html" -w '%{http_code}' ${COOKIE:+-H "Cookie: $COOKIE"} "http://$BIND/")"
echo "index status: $STATUS_AUTH"
if [[ "$STATUS_AUTH" != "200" ]]; then
  echo "index fetch failed; headers:" >&2
  cat "$SESSIONS/headers.txt" >&2
  exit 1
fi
if ! rg -q '<html|<!DOCTYPE|script' "$SESSIONS/index.html"; then
  echo "index body does not look like HTML" >&2
  head -c 400 "$SESSIONS/index.html" >&2
  exit 1
fi

# Session list over connection RPC (anonymous peer allowed unless GIRDER_REQUIRE_PEER=1).
LIST_BODY='{"type":"client-request","rpcId":"smoke-1","method":"session/list","payload":{}}'
LIST_CODE="$(curl -sS -o "$SESSIONS/list.json" -w '%{http_code}' \
  -H 'content-type: application/json' \
  ${COOKIE:+-H "Cookie: $COOKIE"} \
  -d "$LIST_BODY" \
  "http://$BIND/api/session/list")"
echo "session/list status: $LIST_CODE"
if [[ "$LIST_CODE" != "200" ]]; then
  cat "$SESSIONS/list.json" >&2
  exit 1
fi

CREATE_BODY='{"type":"client-request","rpcId":"smoke-2","method":"session/create","payload":{"title":"webui-smoke"}}'
CREATE_CODE="$(curl -sS -o "$SESSIONS/create.json" -w '%{http_code}' \
  -H 'content-type: application/json' \
  ${COOKIE:+-H "Cookie: $COOKIE"} \
  -d "$CREATE_BODY" \
  "http://$BIND/api/session/create")"
echo "session/create status: $CREATE_CODE"
if [[ "$CREATE_CODE" != "200" ]]; then
  cat "$SESSIONS/create.json" >&2
  exit 1
fi

echo "webui-smoke ok (dist + auth cookie + session list/create)"
echo "log: $LOG"
