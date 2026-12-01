#!/usr/bin/env bash
# Fail if the golem crate depends (directly or transitively) on server-side crates.
set -euo pipefail
cd "$(dirname "$0")/.."

tree=$(cargo tree -p golem --offline --prefix none)
bad=$(printf '%s\n' "$tree" | awk '{print $1}' | grep -xE 'agd-core|agd-runtime|agd-aex|agd-providers|cnt' | sort -u || true)
if [ -n "$bad" ]; then
    echo "error: golem must not depend on server-side crates, but found:" >&2
    printf '  %s\n' $bad >&2
    exit 1
fi
echo "ok: golem depends only on agd-proto/agd-client (no core, runtime, aex, providers, cnt)"
