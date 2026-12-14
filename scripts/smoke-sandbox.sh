#!/usr/bin/env bash
# Phase 0 acceptance (plan §9 Phase 0): the walking skeleton answers a
# repeated sandbox request from storage.
#
# Starts the binary, sends the same request twice with the JSON keys in a
# different order the second time, and expects X-DFS-Cache: miss then hit
# with equal SHA-256 body hashes. Exits non-zero on anything else.
#
# Sandbox only: no cost, no ledger row. Needs DFS_LOGIN_FILE and
# DFS_PASSWORD_FILE (see AGENTS.md: `dfs-dev-run bash scripts/smoke-sandbox.sh`).
#
# Retries only connection failures: curl exit 7 (could not connect) and the
# proxy's own upstream_unreachable / upstream_timeout replies, which mean the
# sandbox connection failed behind the proxy (the sandbox drops about one
# connection in four; docs/research/dataforseo-api.md). Nothing else is
# retried: a retry can be a second charge against a paid account.
set -euo pipefail
cd "$(dirname "$0")/.."

: "${DFS_LOGIN_FILE:?need DFS_LOGIN_FILE}"
: "${DFS_PASSWORD_FILE:?need DFS_PASSWORD_FILE}"

echo "smoke: building the binary"
cargo build --bin dataforseo-proxy >/dev/null
# The environment's cargo wrapper may force a shared target directory, so
# ask cargo where it actually put the binary instead of guessing.
TARGET_DIR=$(cargo metadata --format-version 1 --no-deps \
  | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')
BIN="$TARGET_DIR/debug/dataforseo-proxy"
[ -x "$BIN" ] || { echo "smoke: binary missing after build at $BIN" >&2; exit 1; }

tmp=$(mktemp -d)
server_pid=
cleanup() {
  if [ -n "$server_pid" ]; then
    kill "$server_pid" 2>/dev/null || true
    wait "$server_pid" 2>/dev/null || true
  fi
  rm -rf "$tmp"
}
trap cleanup EXIT

fail() {
  echo "smoke: FAILED: $*" >&2
  if [ -f "$tmp/server.log" ]; then sed 's/^/  server: /' "$tmp/server.log" >&2; fi
  exit 1
}

# Same values, different key order: one request key (plan §7.3).
# DataForSEO POST bodies are a top-level JSON array holding one task.
cat > "$tmp/req1.json" <<'EOF'
[{"keyword":"example keyword","location_code":2840,"language_code":"en","depth":10}]
EOF
cat > "$tmp/req2.json" <<'EOF'
[{"depth":10,"language_code":"en","location_code":2840,"keyword":"example keyword"}]
EOF

"$BIN" serve --db "$tmp/smoke.db" --bind 127.0.0.1:0 >"$tmp/server.log" 2>&1 &
server_pid=$!

addr=
for _ in $(seq 1 100); do
  addr=$(sed -n 's/^listening on //p' "$tmp/server.log" | head -1)
  [ -n "$addr" ] && break
  kill -0 "$server_pid" 2>/dev/null || fail "server exited before listening"
  sleep 0.1
done
[ -n "$addr" ] || fail "server never printed its listening address"

curl -fsS "http://$addr/health" >/dev/null 2>&1 || fail "health check failed at http://$addr/health"

# post REQUEST-FILE: one call through the proxy. Sets $cache and $sha.
post() {
  # rc/attempt/status stay local; cache and sha are read by the caller.
  local rc=7 attempt status
  for attempt in 1 2 3 4 5; do
    rm -f "$tmp/body" "$tmp/headers"
    status=$(curl -sS -o "$tmp/body" -D "$tmp/headers" -w '%{http_code}' \
      --user 'example-project:' \
      -H 'Content-Type: application/json' \
      --data-binary @"$1" \
      "http://$addr/sandbox/v3/serp/google/organic/live/advanced") && rc=0 || rc=$?
    if [ "$rc" -eq 0 ]; then
      code=$(sed -n 's/^X-DFS-Proxy-Error: *\([^ ]*\).*/\1/Ip' "$tmp/headers" | tr -d '\r')
      if [ "$status" = "200" ]; then break; fi
      if [ "$status" = "502" ] || [ "$status" = "504" ]; then
        echo "smoke: attempt $attempt: sandbox connection failed (HTTP $status $code); retrying"
        sleep 2
        continue
      fi
      fail "expected HTTP 200, got $status ($(cat "$tmp/body" 2>/dev/null || echo '<no body>'))"
    fi
    if [ "$rc" -ne 7 ]; then
      fail "curl failed with exit $rc (only connection failures are retried)"
    fi
    echo "smoke: attempt $attempt: could not connect to $addr; retrying"
    sleep 1
  done
  [ "$rc" -eq 0 ] || fail "could not reach $addr after 5 attempts"
  cache=$(awk 'tolower($0) ~ /^x-dfs-cache:/ {gsub("\r",""); print $2}' "$tmp/headers" | head -1)
  sha=$(sha256sum "$tmp/body" | cut -d' ' -f1)
  [ -n "$cache" ] || fail "response carries no X-DFS-Cache header"
}

post "$tmp/req1.json"
sha1=$sha
[ "$cache" = "miss" ] || fail "first call: expected X-DFS-Cache: miss, got '$cache'"
echo "miss"

post "$tmp/req2.json"
sha2=$sha
[ "$cache" = "hit" ] || fail "second call: expected X-DFS-Cache: hit, got '$cache'"
echo "hit"

[ "$sha1" = "$sha2" ] || fail "body hashes differ: $sha1 vs $sha2"
echo "hashes equal: $sha1"
echo "smoke: ok"
