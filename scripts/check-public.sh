#!/usr/bin/env bash
# Stop private data from entering this public repository.
set -euo pipefail
cd "$(dirname "$0")/.."
fail=0
report() { echo "check-public: $1" >&2; fail=1; }

# Some gates run from an extracted copy with no .git directory.
if [ "$(git rev-parse --show-toplevel 2>/dev/null)" = "$PWD" ]; then
  list=$(git ls-files --cached --others --exclude-standard)
else
  list=$(find . -path ./target -prune -o -path ./.git -prune -o -type f -print | sed 's|^\./||')
fi
[ -n "$list" ] || { echo "check-public: no files found to check" >&2; exit 1; }
files() { printf '%s
' "$list" | grep -E -- "$1" || true; }

# Credentials. Print file names only, never the matching text.
pattern='(Authorization: *Basic +[A-Za-z0-9+/]{12,}|api_password["'"'"']? *[:=] *["'"'"'][^"'"'"'<$]{6,}|BEGIN [A-Z ]*PRIVATE KEY)'
while IFS= read -r file; do
  [ -f "$file" ] || continue
  if grep -IqE -- "$pattern" "$file"; then report "possible credential in $file"; fi
done < <(files '.' | grep -vxE 'scripts/check-public\.sh|\.beads/beads\.db.*')

# Database files and compressed captures never belong here.
while IFS= read -r file; do report "data file is tracked: $file"; done \
  < <(files '\.(db|db-wal|gz|sqlite)$' | grep -v '^\.beads/')

# Every JSON fixture must state that it came from the sandbox or was written by hand.
while IFS= read -r file; do
  [ -f "$file" ] || continue
  [ -f "$file.source" ] && grep -qxE 'sandbox|synthetic' "$file.source" \
    || report "fixture needs $file.source containing 'sandbox' or 'synthetic'"
done < <(files '^tests/fixtures/.*\.json$')

[ "$fail" -eq 0 ] && echo "check-public: ok"
exit "$fail"
