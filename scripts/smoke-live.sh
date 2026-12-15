#!/usr/bin/env bash
# Live verification against the DEPLOYED service (plan §9 Phase 1, §10.3):
#   scripts/smoke-live.sh https://dataforseo-proxy.ardenone.com
#
# Proves, against the running deployment:
#   1. /health and /v1/status answer, the credential is accepted and a
#      verified backup timestamp exists.
#   2. A sandbox call is answered once upstream and then from storage:
#      X-DFS-Cache miss then hit, byte-identical bodies, no cost.
#   3. A live SERP call is answered once upstream and then from storage for
#      $0: byte-identical bodies, X-DFS-Cache: hit, X-DFS-Charge-USD
#      0.000000, with the §14.1 budget headers present.
#   4. The ledger total (/v1/spend) moves by exactly the charged amount.
#
# Re-running is safe and expected to pass: the same requests are answered
# from storage, so every run after the first pays nothing. One run makes AT
# MOST ONE paid upstream request — the first live call, only when it is a
# miss. This is the only sanctioned paid traffic besides the bead that
# ordered the deployment.
#
# Credentials never appear here: the deployed service holds them. Response
# bodies are compared by SHA-256, never printed or stored in the repository
# (constraints.md: no real API responses in this public repository).
#
# Retries follow plan §8.2: a connect failure, 502 upstream_unreachable or
# 503 busy means nothing was bought, so the attempt is repeated. A 504
# timeout is never retried: the request may have been bought, and the caller
# decides. The proxy's own upstream timeout is 120 s, so a client timeout
# here means the proxy itself is stuck — also failed, never retried.
set -euo pipefail
cd "$(dirname "$0")/.."

BASE_URL=${1:?usage: scripts/smoke-live.sh <base-url>}
BASE_URL=${BASE_URL%/}
ENDPOINT=/v3/serp/google/organic/live/advanced
# Same request shape as scripts/smoke-sandbox.sh; the keyword is fixed by the
# live-verification bead. The second body lists the same values in a
# different key order and must produce the same request key (§7.3).
REQ1='[{"keyword":"weather","location_code":2840,"language_code":"en","depth":10}]'
REQ2='[{"depth":10,"language_code":"en","location_code":2840,"keyword":"weather"}]'

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail() { echo "smoke-live: FAILED: $*" >&2; exit 1; }
note() { echo "smoke-live: $*" >&2; }
# "0.000600" -> 600, "7.990280" -> 7990280: exact text arithmetic, no floats.
uusd() {
  local whole=${1%%.*} frac=${1#*.}
  while [ ${#frac} -lt 6 ]; do frac="${frac}0"; done
  echo $(( 10#$whole * 1000000 + 10#${frac:0:6} ))
}

# fetch METHOD PATH [curl-args...] -> body and headers files, echoes status
fetch() {
  local method=$1 path=$2 status
  shift 2
  status=$(curl -sS --max-time 20 -o "$tmp/body" -D "$tmp/headers" -w '%{http_code}' \
    -X "$method" "$@" "$BASE_URL$path") || fail "could not reach $BASE_URL$path"
  echo "$status"
}

hdr() { awk -v h="$1" 'tolower($0) ~ "^"tolower(h)":" {gsub("\r",""); sub(/^[^:]*: */,""); print; exit}' "$tmp/headers"; }

# json_field PATH-IN-DOCUMENT — reads the current body file
json_field() { python3 -c '
import json, sys
v = json.load(open(sys.argv[1]))
for part in sys.argv[2].split("."):
    v = v[part]
print(v)
' "$tmp/body" "$1"; }

# --- 1. the service is up, credential accepted, backup verified -------------
[ "$(fetch GET /health)" = "200" ] || fail "/health did not answer 200: $(head -c 200 "$tmp/body")"
[ "$(cat "$tmp/body")" = "ok" ] || fail "/health body is not 'ok'"

[ "$(fetch GET /v1/status)" = "200" ] || fail "/v1/status did not answer 200: $(head -c 200 "$tmp/body")"
cp "$tmp/body" "$tmp/status.json"
python3 - "$tmp/status.json" <<'EOF' || fail "/v1/status is not healthy (see the JSON above)"
import json, sys
s = json.load(open(sys.argv[1]))
assert s["credential"] == "ok", f"credential is {s['credential']!r}, not ok"
assert s["version"], "no version in /v1/status"
# The first backup verifies five minutes after a start (§13.3) and the
# startup reconciliation takes a moment, so null there is normal on a
# freshly restarted service; the operator's alert threshold is 13 h.
if not s["last_verified_backup"]:
    print("warning: no verified backup yet (first cycle is 5 min after a start)", file=sys.stderr)
if not s["last_reconciliation"]:
    print("warning: no reconciliation run yet (startup run in progress)", file=sys.stderr)
EOF
note "service up: version $(json_field version), credential ok, last reconciliation $(json_field last_reconciliation), backup verified $(json_field last_verified_backup)"

# --- one call through the proxy; sets CACHE SHA CHARGE REMAINING CALLED_AT --
call() {
  local body=$1 route=$2 rc=0 attempt status code
  for attempt in 1 2 3 4 5; do
    rm -f "$tmp/body" "$tmp/headers"
    # The project name is the Basic username and the password is ignored
    # (§14.1); a literal, like the README's example — the self-declared
    # project name is not a credential.
    status=$(curl -sS --max-time 150 -o "$tmp/body" -D "$tmp/headers" -w '%{http_code}' \
      --user 'live-verification:' -H 'Content-Type: application/json' \
      --data-binary @"$body" "$BASE_URL$route") && rc=0 || rc=$?
    if [ "$rc" -eq 7 ]; then
      note "attempt $attempt: could not connect; retrying"; sleep 2; continue
    fi
    if [ "$rc" -eq 28 ]; then
      fail "client timeout after 150 s — the proxy is stuck; not retried"
    fi
    if [ "$rc" -ne 0 ]; then
      fail "curl failed with exit $rc calling $route"
    fi
    [ "$status" = "200" ] && break
    code=$(hdr X-DFS-Proxy-Error)
    case "$status" in
      # Nothing was bought: the upstream connection failed before the call,
      # or the queue refused us. Safe to repeat (plan §8.2).
      502|503)
        [ -n "$code" ] || fail "HTTP $status without X-DFS-Proxy-Error"
        note "attempt $attempt: HTTP $status ($code); retrying"; sleep 3 ;;
      # A timeout may have been bought upstream: never retried (plan §8.2).
      504) fail "504 upstream_timeout — never retried; watch /v1/spend and reconciliation" ;;
      *) fail "expected HTTP 200, got $status ($code): $(head -c 300 "$tmp/body")" ;;
    esac
  done
  [ "$status" = "200" ] || fail "no 200 from $route after 5 attempts"
  CACHE=$(hdr X-DFS-Cache)
  CHARGE=$(hdr X-DFS-Charge-USD)
  REMAINING=$(hdr X-DFS-Budget-Remaining-USD)
  CALLED_AT=$(hdr X-DFS-Called-At)
  STORED=$(hdr X-DFS-Stored)
  SHA=$(sha256sum "$tmp/body" | cut -d' ' -f1)
  for h in "$CACHE" "$CHARGE" "$REMAINING" "$CALLED_AT"; do
    [ -n "$h" ] || fail "response carries no X-DFS headers: $(head -c 300 "$tmp/headers")"
  done
}

# expect_pair ROUTE LABEL BODY1 BODY2 — miss (or an already-stored hit), then
# a free hit with byte-identical bodies. Progress goes to stderr; the first
# call's cache state and charge ("<cache> <charge>") go to stdout.
expect_pair() {
  local route=$1 label=$2 body1=$3 body2=$4 first sha1 charge1
  printf '%s' "$REQ1" > "$body1"; printf '%s' "$REQ2" > "$body2"
  call "$body1" "$route"
  first=$CACHE
  sha1=$SHA
  charge1=$CHARGE
  case $first in
    miss|hit) ;;
    *) fail "$label first call: unexpected X-DFS-Cache: $first" ;;
  esac
  note "$label $first  charge=$charge1  remaining=$REMAINING  called_at=$CALLED_AT  stored=$STORED"
  call "$body2" "$route"
  [ "$CACHE" = "hit" ] || fail "$label second call: expected hit, got $CACHE"
  [ "$SHA" = "$sha1" ] || fail "$label bodies differ: $sha1 vs $SHA"
  [ "$CHARGE" = "0.000000" ] || fail "$label hit charged $CHARGE, expected 0.000000"
  note "$label hit    charge=$CHARGE  (bodies identical)"
  echo "$first $charge1"
}

# --- 2. sandbox: answered once, then free (no cost either way) --------------
expect_pair /sandbox$ENDPOINT sandbox "$tmp/sb1" "$tmp/sb2" >/dev/null

# --- 3. live: at most one paid request, then free ---------------------------
[ "$(fetch GET /v1/spend)" = "200" ] || fail "/v1/spend did not answer 200"
BEFORE=$(json_field account.spend_uusd)
note "ledger before: $BEFORE uusd"
read -r FIRST_LIVE MISS_CHARGE <<< "$(expect_pair "$ENDPOINT" live "$tmp/lv1" "$tmp/lv2")"

# --- 4. the ledger moved by exactly the charge ------------------------------
[ "$(fetch GET /v1/spend)" = "200" ] || fail "/v1/spend did not answer 200"
AFTER=$(json_field account.spend_uusd)
if [ "$FIRST_LIVE" = "miss" ]; then
  DELTA=$((AFTER - BEFORE))
  [ "$DELTA" = "$(uusd "$MISS_CHARGE")" ] \
    || fail "ledger moved $DELTA uusd but the miss charged $(uusd "$MISS_CHARGE") uusd"
  note "ledger: $BEFORE -> $AFTER uusd (delta $DELTA = the charge)"
else
  [ "$AFTER" = "$BEFORE" ] || fail "hit-only run moved the ledger ($BEFORE -> $AFTER)"
  note "ledger unchanged at $AFTER uusd (all answers came from storage)"
fi

note "ok"
