#!/usr/bin/env bash
# Per-change check (plan §10.4): at most 5 minutes, no calls to DataForSEO.
set -euo pipefail
cd "$(dirname "$0")/.."
bash scripts/check-public.sh
if [ -f Cargo.toml ]; then
  cargo fmt --all --check
  cargo clippy --all-targets --locked -- -D warnings
  cargo test --locked
else
  echo "gate: no Cargo.toml yet; Rust checks skipped"
fi
echo "gate: ok"
