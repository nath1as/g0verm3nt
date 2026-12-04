#!/usr/bin/env bash
# Fail if golem depends on server-side crates, or if any path dependency leaves golem/.
set -euo pipefail
cd "$(dirname "$0")/.."
root=$(pwd -P)

tree=$(cargo tree --workspace --offline --prefix none)
bad=$(printf '%s\n' "$tree" | awk '{print $1}' | grep -xE 'agd-core|agd-runtime|agd-aex|agd-providers|cnt' | sort -u || true)
if [ -n "$bad" ]; then
    echo "error: golem must not depend on server-side crates, but found:" >&2
    printf '  %s\n' $bad >&2
    exit 1
fi

# Self-containment: every path dependency / workspace member must live under golem/.
# --no-deps: full cross-platform resolution needs Windows-only crates (e.g.
# crossterm_winapi) that are never downloaded on Linux, so `cargo metadata
# --offline` fails. Members are enough: any path dependency inside golem/ is a
# member itself, so its own path dependencies are checked too.
outside=$(cargo metadata --offline --no-deps --format-version 1 | python3 -c '
import json, os, sys
root = sys.argv[1]
m = json.load(sys.stdin)
bad = []
for p in m["packages"]:
    if p["source"] is None and not os.path.realpath(p["manifest_path"]).startswith(root + os.sep):
        bad.append(p["name"] + " " + p["manifest_path"])
    for d in p["dependencies"]:
        path = d.get("path")
        if path and not os.path.realpath(path).startswith(root + os.sep):
            bad.append(p["name"] + " -> " + d["name"] + " " + path)
print("\n".join(bad))
' "$root")
if [ -n "$outside" ]; then
    echo "error: path dependencies outside golem/:" >&2
    printf '  %s\n' "$outside" >&2
    exit 1
fi
echo "ok: golem depends only on its own workspace crates (agd-proto, agd-client, agd-effector, agd-permissions) and is self-contained"
