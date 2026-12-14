#!/usr/bin/env bash
# The repository's definition of done (plan §10.2), runnable from a clean
# extraction of HEAD: scripts/check-public.sh, cargo fmt --check, clippy
# with -D warnings, and the whole test suite — the same checks gate.sh runs.
#
# `--fast` runs exactly these checks too: the per-change gate is already
# "5 minutes at most, no calls to DataForSEO" (plan §10.4). The full release
# gate additionally runs the sandbox smoke test, which needs credentials and
# the network, so a bare extraction cannot run it; scripts/smoke-sandbox.sh
# is the way a maintainer runs that part.
set -euo pipefail
cd "$(dirname "$0")/.."
exec bash scripts/gate.sh
