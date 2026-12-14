#!/usr/bin/env bash
# Stop private data from entering this public repository.
set -euo pipefail
cd "$(dirname "$0")/.."
fail=0
report() { echo "check-public: $1" >&2; fail=1; }

files() { git ls-files --cached --others --exclude-standard -- "$@"; }

# Credentials. Print file names only, never the matching text.
pattern='(Authorization: *Basic +[A-Za-z0-9+/]{12,}|api_password["'"'"']? *[:=] *["'"'"'][^"'"'"'<$]{6,}|BEGIN [A-Z ]*PRIVATE KEY)'
while IFS= read -r file; do
  [ -f "$file" ] || continue
  if grep -IqE -- "$pattern" "$file"; then report "possible credential in $file"; fi
done < <(files ':!scripts/check-public.sh')

# Database files and compressed captures never belong here.
while IFS= read -r file; do report "data file is tracked: $file"; done \
  < <(files '*.db' '*.db-wal' '*.gz' '*.sqlite')

# Every JSON fixture must state that it came from the sandbox or was written by hand.
while IFS= read -r file; do
  [ -f "$file" ] || continue
  [ -f "$file.source" ] && grep -qxE 'sandbox|synthetic' "$file.source" \
    || report "fixture needs $file.source containing 'sandbox' or 'synthetic'"
done < <(files 'tests/fixtures/**/*.json' 'tests/fixtures/*.json')

[ "$fail" -eq 0 ] && echo "check-public: ok"
exit "$fail"
