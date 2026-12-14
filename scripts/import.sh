#!/usr/bin/env bash
# Post saved responses to the proxy's import route (plan §13.2, §14.2).
#
#   scripts/import.sh URL DIR
#
# URL is the proxy's base address, e.g. http://dataforseo-proxy.internal:8080.
# DIR holds the saved `*.json.gz` files — each one a `{called_at_utc, endpoint,
# request, response}` record (plan §13.2). Files are posted one at a time.
#
# The route exists only while the proxy runs with `[import] enabled = true`
# (plan §11); with the default configuration it answers 404 and this script
# stops. Re-running is safe: a response already stored (same provider task
# id, or the same bytes) is skipped, never stored twice.
set -euo pipefail

usage() {
    echo "usage: $0 URL DIR" >&2
    exit 2
}

[ "$#" -eq 2 ] || usage
URL=${1%/}
DIR=$2
[ -d "$DIR" ] || { echo "import: $DIR is not a directory" >&2; exit 2; }

shopt -s nullglob
files=("$DIR"/*.json.gz)
shopt -u nullglob
if [ "${#files[@]}" -eq 0 ]; then
    echo "import: no *.json.gz files in $DIR" >&2
    exit 2
fi

imported=0
skipped=0
failed=0
for file in "${files[@]}"; do
    body=$(curl --silent --show-error --max-time 300 \
        --write-out '\n%{http_code}' \
        --header 'Content-Type: application/json' \
        --data-binary @"$file" \
        "$URL/v1/import") || { echo "import: $file: request failed" >&2; failed=$((failed + 1)); continue; }
    code=${body##*$'\n'}
    payload=${body%$'\n'*}
    case "$code" in
        200)
            case "$payload" in
                *'"already_imported"'*)
                    skipped=$((skipped + 1))
                    echo "skipped  $file (already stored)"
                    ;;
                *)
                    imported=$((imported + 1))
                    echo "imported $file"
                    ;;
            esac
            ;;
        404)
            echo "import: $URL has no import route; run the proxy with [import] enabled = true" >&2
            exit 3
            ;;
        *)
            failed=$((failed + 1))
            echo "failed   $file (HTTP $code): $payload" >&2
            ;;
    esac
done

echo "import: $imported stored, $skipped already stored, $failed failed of ${#files[@]} file(s)"
[ "$failed" -eq 0 ]
