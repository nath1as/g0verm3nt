#!/usr/bin/env bash
# End-to-end smoke test: agd daemon + golem against a mock Anthropic-dialect server.
#
#   bash tools/smoke/run.sh           # mock provider, fully offline
#   bash tools/smoke/run.sh --real    # real Synthetic endpoint (needs SYNTHETIC_API_KEY)
#
# Prints one PASS/FAIL line per check; exits non-zero if any check fails.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
AGD="$ROOT/target/debug/agd"
GOLEM="$ROOT/golem/target/debug/golem"

REAL=0
case "${1:-}" in
  "") ;;
  --real) REAL=1 ;;
  *) echo "usage: $0 [--real]" >&2; exit 2 ;;
esac
if [[ $REAL == 1 && -z "${SYNTHETIC_API_KEY:-}" ]]; then
  echo "--real needs SYNTHETIC_API_KEY set in the environment" >&2
  exit 2
fi

FAILS=0
pass() { echo "PASS: $*"; }
fail() { echo "FAIL: $*"; FAILS=$((FAILS + 1)); }
check() { # check "<label>" <command...>
  local label="$1"; shift
  if "$@"; then pass "$label"; else fail "$label"; fi
}

TMP="$(mktemp -d)"
MOCK_PID=""
MOCK2_PID=""
cleanup() {
  set +e
  "$AGD" shutdown --socket "$TMP/agd.sock" >/dev/null 2>&1
  "$AGD" shutdown --socket "$TMP/d2/agd2.sock" >/dev/null 2>&1
  [[ -n "$MOCK_PID" ]] && kill "$MOCK_PID" 2>/dev/null
  [[ -n "$MOCK2_PID" ]] && kill "$MOCK2_PID" 2>/dev/null
  # Give the daemon a moment to exit before removing its store.
  for _ in $(seq 1 30); do [[ -S "$TMP/agd.sock" ]] || break; sleep 0.1; done
  pkill -f "agd daemon --socket $TMP/" 2>/dev/null
  pkill -f "drive_golem_effects.py" 2>/dev/null
  rm -rf "$TMP"
}
trap cleanup EXIT

echo "== build"
(cd "$ROOT" && cargo build --offline -q)
(cd "$ROOT/golem" && cargo build --offline -q)

SOCK="$TMP/agd.sock"
MOCK_LOG="$TMP/mock.log"
mkdir -p "$TMP/workspace"
: > "$MOCK_LOG"

plain() { # strip ANSI escapes, turning cursor-position moves into newlines
  python3 -I -c 'import re,sys
t=sys.stdin.read()
t=re.sub(r"\x1b\[\d+;\d+H","\n",t)
print(re.sub(r"\x1b\[[0-9;?]*[A-Za-z]","",t))'
}
requests() { wc -l < "$MOCK_LOG" | tr -d ' '; }
wait_for() { # wait_for <seconds> <command...>
  local n=$(( $1 * 10 )); shift
  for _ in $(seq 1 "$n"); do "$@" && return 0; sleep 0.1; done
  return 1
}
status_json() { "$AGD" status --json --socket "$SOCK"; }
llm_calls() { status_json | python3 -I -c 'import json,sys; print(json.load(sys.stdin)["llm_calls"])'; }
requests_at_least() { [[ "$(requests)" -ge "$1" ]]; }
golem_once_has() { "$GOLEM" --socket "$SOCK" --once | grep -q "$1"; }
daemon_idle() { "$AGD" status --socket "$SOCK" | grep -q 'status=IDLE'; }
calls_at_least() { [[ "$(llm_calls 2>/dev/null || echo 0)" -ge "$1" ]]; }

if [[ $REAL == 1 ]]; then
  MODEL="synthetic:syn:small:text"
  cat > "$TMP/config.toml" <<TOML
default_model = "$MODEL"
# The API key comes from SYNTHETIC_API_KEY in the environment (never written here).
TOML
else
  MODEL="synthetic:test-model"
  PORT="$(python3 -I -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
  cat > "$TMP/config.toml" <<TOML
default_model = "$MODEL"

[providers.synthetic]
api_key = "test-key-not-real"
anthropic_base_url = "http://127.0.0.1:$PORT"
TOML
  python3 -I "$HERE/mock_anthropic.py" "$PORT" "$MOCK_LOG" &
  MOCK_PID=$!
  wait_for 5 bash -c "exec 3<>/dev/tcp/127.0.0.1/$PORT" 2>/dev/null || { fail "mock server did not start"; exit 1; }
fi

echo "== daemon ($MODEL)"
"$AGD" daemon --socket "$SOCK" --store "$TMP/store" --config "$TMP/config.toml" \
  --workspace "$TMP/workspace" >"$TMP/daemon.log" 2>&1 &
check "daemon socket appears" wait_for 15 test -S "$SOCK"
if [[ $FAILS -ne 0 ]]; then cat "$TMP/daemon.log" >&2; exit 1; fi
check "daemon startup prints no warnings" bash -c "! grep -q 'warning' '$TMP/daemon.log'"

check "agd status shows model=$MODEL" bash -c "'$AGD' status --socket '$SOCK' | grep -q 'model=$MODEL'"

echo "== agd send"
if [[ $REAL == 1 ]]; then
  "$AGD" send --socket "$SOCK" --source smoke "Reply with one short sentence." >/dev/null
  check "real turn completes (llm_calls >= 1)" wait_for 90 calls_at_least 1
  wait_for 5 daemon_idle || true
  SCREEN="$("$GOLEM" --socket "$SOCK" --once | plain)"
  REPLY="$(printf '%s\n' "$SCREEN" | grep -v -e '^ *agd \[' -e '^User:' -e '^\[IDLE\]' -e '^ *$' || true)"
  check "model reply is non-empty" test -n "$REPLY"
  status_json | python3 -I -c '
import json,sys
j=json.load(sys.stdin); u=j["total_usage"]
print("usage: model=%s in=%s out=%s cached=%s billed=$%.6f" % (j["active_model"],u["input_tokens"],u["output_tokens"],u["cached_input_tokens"],j["total_billed_usd"]))'
else
  "$AGD" send --socket "$SOCK" --source smoke "Say hello." >/dev/null
  check "mock saw one request" wait_for 15 requests_at_least 1
  sleep 0.5
  check "exactly one request after agd send" test "$(requests)" -eq 1
  check "request: /v1/messages, Bearer auth, stream=true" python3 -I -c '
import json,sys
r=json.loads(open(sys.argv[1]).readline())
sys.exit(0 if (r["path"]=="/v1/messages" and r["auth"]=="Bearer " and r["stream"] is True and r["model"]=="test-model") else 1)' "$MOCK_LOG"

  echo "== golem --once"
  check "golem --once shows the mock reply" wait_for 5 golem_once_has "Hello from mock synthetic."

  echo "== golem pty"
  BEFORE="$(requests)"
  python3 -I "$HERE/drive_golem.py" "$GOLEM" "$SOCK" "$TMP/pty.txt" > "$TMP/pty.out" 2>&1 \
    && pass "pty driver expectations" || { fail "pty driver expectations"; }
  sed 's/^/    /' "$TMP/pty.out"
  sleep 0.5
  check "pty session caused exactly one more request (/nope, /status stayed local)" \
    test "$(( $(requests) - BEFORE ))" -eq 1

  echo "== agd tui --once"
  check "agd tui --once finds golem and renders" bash -c \
    "'$AGD' tui --socket '$SOCK' --once | grep -q 'synthetic:test-model'"

  # ---- client effector: the daemon's tools run on golem's machine --------------------------
  echo "== client effector (daemon effector = \"client\", golem attached with --workspace)"
  PORT2="$(python3 -I -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
  # Its own directory: the lock file lives next to the socket.
  SOCK2="$TMP/d2/agd2.sock"
  MOCK2_LOG="$TMP/mock2.log"
  CLIENT_WS="$TMP/client_ws"
  DAEMON_WS2="$TMP/daemon_ws2"
  XDG="$TMP/xdg"
  mkdir -p "$TMP/d2" "$CLIENT_WS" "$DAEMON_WS2" "$XDG/golem"
  : > "$MOCK2_LOG"
  # The model writes a file through the daemon's fs_write tool, then says it is done.
  cat > "$TMP/script.json" <<JSON
[
  {"tool": "fs_write", "id": "toolu_smoke_w", "input": {"path": "made_by_model.txt", "content": "written on the client machine\\n"}},
  {"text": "I wrote it for you."}
]
JSON
  cat > "$TMP/config2.toml" <<TOML
default_model = "$MODEL"
effector = "client"

[providers.synthetic]
api_key = "test-key-not-real"
anthropic_base_url = "http://127.0.0.1:$PORT2"
TOML
  # golem's guard config: commands are trusted (the scripted run needs none; the write inside
  # the workspace is allowed by default).
  printf 'exec = "trust"\n' > "$XDG/golem/guard.toml"
  python3 -I "$HERE/mock_anthropic.py" "$PORT2" "$MOCK2_LOG" "$TMP/script.json" &
  MOCK2_PID=$!
  wait_for 5 bash -c "exec 3<>/dev/tcp/127.0.0.1/$PORT2" 2>/dev/null || { fail "second mock server did not start"; exit 1; }

  XDG_CONFIG_HOME="$XDG" "$AGD" daemon --socket "$SOCK2" --store "$TMP/store2" \
    --config "$TMP/config2.toml" --workspace "$DAEMON_WS2" >"$TMP/daemon2.log" 2>&1 &
  check "client-mode daemon socket appears" wait_for 15 test -S "$SOCK2"
  check "client-mode daemon startup prints no warnings" bash -c "! grep -q 'warning' '$TMP/daemon2.log'"

  XDG_CONFIG_HOME="$XDG" python3 -I "$HERE/drive_golem_effects.py" "$GOLEM" "$SOCK2" \
      "$CLIENT_WS" "$CLIENT_WS/made_by_model.txt" "$TMP/pty2.txt" > "$TMP/pty2.out" 2>&1 \
    && pass "effects pty driver expectations" || fail "effects pty driver expectations"
  sed 's/^/    /' "$TMP/pty2.out"
  check "the file the model wrote exists in golem's workspace with its content" \
    grep -qx "written on the client machine" "$CLIENT_WS/made_by_model.txt"
  check "the daemon's own workspace is untouched" bash -c "[[ -z \"\$(ls -A '$DAEMON_WS2')\" ]]"
  check "the model got the tool result back (2 requests, last carries a non-error tool_result)" \
    python3 -I -c '
import json,sys
lines=[json.loads(l) for l in open(sys.argv[1])]
ok=len(lines)==2 and any(t["tool_use_id"]=="toolu_smoke_w" and not t["is_error"] for t in lines[-1]["tool_results"])
sys.exit(0 if ok else 1)' "$MOCK2_LOG"
  check "client-mode request lists the routed tools but not preview_edit, computer_use or the subagent tools" \
    python3 -I -c '
import json,sys
lines=[json.loads(l) for l in open(sys.argv[1])]
names=set(n for l in lines for n in l["tool_names"])
bad={"preview_edit","computer_use","subagent_spawn","swarm_run"}
sys.exit(0 if lines and "fs_write" in names and not (names & bad) else 1)' "$MOCK2_LOG"
fi

echo
if [[ $FAILS -eq 0 ]]; then echo "SMOKE: all checks passed"; else echo "SMOKE: $FAILS check(s) FAILED"; echo "daemon log: (tail)"; tail -n 20 "$TMP/daemon.log" >&2; exit 1; fi
