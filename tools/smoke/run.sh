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
MOCK3_PID=""
cleanup() {
  set +e
  "$AGD" shutdown --socket "$TMP/agd.sock" >/dev/null 2>&1
  "$AGD" shutdown --socket "$TMP/d2/agd2.sock" >/dev/null 2>&1
  "$AGD" shutdown --socket "$TMP/d3/agd3.sock" >/dev/null 2>&1
  [[ -n "$MOCK_PID" ]] && kill "$MOCK_PID" 2>/dev/null
  [[ -n "$MOCK2_PID" ]] && kill "$MOCK2_PID" 2>/dev/null
  [[ -n "$MOCK3_PID" ]] && kill "$MOCK3_PID" 2>/dev/null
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
# /agatho and /context after the first scenario: at least one call, a cache section, a savings
# figure tagged `estimated`, and the five fixed context labels.
agatho_reports_a_call() {
  "$AGD" agatho --json --socket "$SOCK" | python3 -I -c '
import json,sys
r=json.load(sys.stdin)
ok = (r["calls"] >= 1 and "cache" in r and "hit_rate_pct" in r["cache"]
      and any(f["kind"] == "estimated" for f in r["savings"]["figures"]))
sys.exit(0 if ok else 1)'
}
context_has_five_labels() {
  "$AGD" context --json --socket "$SOCK" | python3 -I -c '
import json,sys
c=json.load(sys.stdin)
want=["instructions","tools","memory","conversation","files and tool results"]
sys.exit(0 if [p["label"] for p in c["parts"]] == want else 1)'
}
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
# The model listing (GET {openai_base_url}/models) goes to the mock too.
openai_base_url = "http://127.0.0.1:$PORT/openai/v1"
TOML
  # One scripted tool turn for the local-mode permissions scenario (answered only for a prompt
  # holding the marker; every other request gets the fixed reply).
  SMOKE_TOKEN_VALUE="smoke-tok-$(python3 -I -c 'import secrets; print(secrets.token_hex(12))')"
  # A project next to the daemon's workspace: the user names it in the prompt, the model lists the
  # parent folder (and is told the sandbox hides it), then, as the cheap real model did, runs
  # `ls -la <sibling>` with needs=unconfined without calling folder_open: nothing is asked, it runs
  # confined and the sibling is opened for the rest of the turn.
  SIBLING="$TMP/sibling_project"
  mkdir -p "$SIBLING"
  printf 'sibling readme smoke\n' > "$SIBLING/README.md"
  python3 -I - "$TMP/local_script.json" "$SIBLING" "$TMP/workspace" <<'PY'
import json, sys
sibling, workspace = sys.argv[2], sys.argv[3]
secret_cmd = 'echo "token=$SMOKE_TOKEN"; printf %s "$SMOKE_TOKEN" | base64 -w0; echo'
# The same command twice with one line different (and a timing line that always differs): the
# second answer is a delta against the first.
repeat_cmd = ('n=$(ls rep_* 2>/dev/null | wc -l); touch rep_$n; '
              'for i in $(seq 1 60); do if [ "$i" = 30 ] && [ "$n" = 1 ]; then echo "test case_$i ... FAILED"; '
              'else echo "test case_$i ... ok"; fi; done; echo "finished in 0.${n}1s"')
json.dump({"marker": "SMOKE-TOOLS", "script": [
    {"tool": "bash", "id": "toolu_local_grep", "input": {"command": "grep -c hello smoke_input.txt"}},
    {"tool": "bash", "id": "toolu_local_rm", "input": {"command": "rm -rf build"}},
    {"tool": "bash", "id": "toolu_local_secret", "input": {"command": secret_cmd, "secrets": ["SMOKE_TOKEN"]}},
    {"tool": "bash", "id": "toolu_local_ls", "input": {"command": "ls " + workspace.rsplit("/", 1)[0] + "/"}},
    {"tool": "bash", "id": "toolu_local_open", "input": {"command": "ls -la " + sibling, "needs": "unconfined"}},
    {"tool": "bash", "id": "toolu_local_sibcat", "input": {"command": "cat README.md", "cwd": sibling}},
    {"tool": "fs_read", "id": "toolu_local_sibread", "input": {"path": sibling + "/README.md"}},
    {"tool": "fs_write", "id": "toolu_local_sibwrite", "input": {"path": sibling + "/made_by_mind.txt", "content": "from the mind\n"}},
    {"tool": "bash", "id": "toolu_local_rep1", "input": {"command": repeat_cmd}},
    {"tool": "bash", "id": "toolu_local_rep2", "input": {"command": repeat_cmd}},
    {"text": "local scenario done"},
]}, open(sys.argv[1], "w"))
PY
  MOCK_MARKER_SCRIPT="$TMP/local_script.json" python3 -I "$HERE/mock_anthropic.py" "$PORT" "$MOCK_LOG" &
  MOCK_PID=$!
  wait_for 5 bash -c "exec 3<>/dev/tcp/127.0.0.1/$PORT" 2>/dev/null || { fail "mock server did not start"; exit 1; }
fi

echo "== daemon ($MODEL)"
# golem's files for the local-mode scenario (permissions.toml, secrets.toml, audit log, journal):
# the daemon and golem share them, and they stay under the temp directory.
XDG1="$TMP/xdg1"
GOLEM_XDG1=(XDG_CONFIG_HOME="$XDG1/config" XDG_STATE_HOME="$XDG1/state" XDG_DATA_HOME="$XDG1/data")
mkdir -p "$XDG1/config" "$XDG1/state" "$XDG1/data"
env "${GOLEM_XDG1[@]}" "$AGD" daemon --socket "$SOCK" --store "$TMP/store" --config "$TMP/config.toml" \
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
  # --once prints one frame as plain text: the model's answer is a line starting with the bullet.
  SCREEN="$("$GOLEM" --socket "$SOCK" --once)"
  REPLY="$(printf '%s\n' "$SCREEN" | grep -E '^ ● .+' || true)"
  check "model reply is non-empty" test -n "$REPLY"
  status_json | python3 -I -c '
import json,sys
j=json.load(sys.stdin); u=j["total_usage"]
print("usage: model=%s in=%s out=%s cached=%s billed=$%.6f" % (j["active_model"],u["input_tokens"],u["output_tokens"],u["cached_input_tokens"],j["total_billed_usd"]))'
  check "agd agatho --json: a call, a cache section, an estimated savings figure" \
    wait_for 5 agatho_reports_a_call
  check "agd context --json: the five fixed labels" context_has_five_labels
else
  "$AGD" send --socket "$SOCK" --source smoke "Say hello." >/dev/null
  check "mock saw one request" wait_for 15 requests_at_least 1
  sleep 0.5
  check "exactly one request after agd send" test "$(requests)" -eq 1
  check "request: /v1/messages, Bearer auth, stream=true" python3 -I -c '
import json,sys
r=json.loads(open(sys.argv[1]).readline())
sys.exit(0 if (r["path"]=="/v1/messages" and r["auth"]=="Bearer " and r["stream"] is True and r["model"]=="test-model") else 1)' "$MOCK_LOG"

  snapshot_has_user_and_assistant() {
    "$AGD" snapshot --json --socket "$SOCK" > "$TMP/snapshot.json" || return 1
    python3 -I -c '
import json,sys
t=json.load(sys.stdin).get("transcript",[])
u=[i for i in t if i["type"]=="user"]
a=[i for i in t if i["type"]=="assistant"]
sys.exit(0 if (u and "Say hello." in u[0]["text"]
               and any("Hello from mock synthetic." in i["text"] for i in a)) else 1)' < "$TMP/snapshot.json"
  }
  check "snapshot transcript has the user item and the mock reply as an assistant item" \
    wait_for 5 snapshot_has_user_and_assistant
  check "agd agatho --json: a call, a cache section, an estimated savings figure" \
    wait_for 5 agatho_reports_a_call
  check "agd context --json: the five fixed labels" context_has_five_labels

  echo "== golem --once"
  check "golem --once shows the mock reply" wait_for 5 golem_once_has "Hello from mock synthetic."

  echo "== golem pty"
  BEFORE="$(requests)"
  python3 -I "$HERE/drive_golem.py" "$GOLEM" "$SOCK" "$TMP/pty.txt" > "$TMP/pty.out" 2>&1 \
    && pass "pty driver expectations" || { fail "pty driver expectations"; }
  sed 's/^/    /' "$TMP/pty.out"
  sleep 0.5
  check "pty session caused exactly two more requests (two prompts; /nope, /status, /model, /agatho, /context stayed local)" \
    test "$(( $(requests) - BEFORE ))" -eq 2
  check "the turn after the picker went to the mock with the chosen model name" python3 -I -c '
import json,sys
lines=[json.loads(l) for l in open(sys.argv[1])]
sys.exit(0 if lines and lines[-1]["model"]=="mock-live-beta" and lines[-1]["path"]=="/v1/messages" else 1)' "$MOCK_LOG"
  check "the daemon fetched the live catalogue with the Bearer key (one GET, cached for the session)" python3 -I -c '
import json,sys
gets=[json.loads(l) for l in open(sys.argv[1])]
sys.exit(0 if len(gets)==1 and gets[0]["path"].startswith("/openai/v1/models") and gets[0]["bearer"]=="Bearer " else 1)' "$MOCK_LOG.get"
  check "agd status shows the chosen model" bash -c "'$AGD' status --socket '$SOCK' | grep -q 'model=synthetic:mock-live-beta'"

  echo "== agd tui --once"
  check "agd tui --once finds golem and renders" bash -c \
    "'$AGD' tui --socket '$SOCK' --once | grep -q 'synthetic:mock-live-beta'"

  # ---- local mode: the daemon decides through golem's engine and files ------------------------
  echo "== local mode permissions (plain command: no question; destructive and secret: asked)"
  printf '%s\n' "$SMOKE_TOKEN_VALUE" \
    | env "${GOLEM_XDG1[@]}" "$GOLEM" secret set SMOKE_TOKEN --description "smoke test token" >/dev/null 2>&1 \
    && pass "golem secret set stored SMOKE_TOKEN in the shared secrets file" \
    || fail "golem secret set stored SMOKE_TOKEN in the shared secrets file"
  printf 'hello\nhello\nbye\n' > "$TMP/workspace/smoke_input.txt"
  mkdir -p "$TMP/workspace/build"; : > "$TMP/workspace/build/artifact"
  env "${GOLEM_XDG1[@]}" python3 -I "$HERE/drive_golem_local.py" "$GOLEM" "$SOCK" "$TMP/workspace" "$TMP/pty_local.txt" "$SIBLING" \
      > "$TMP/pty_local.out" 2>&1 \
    && pass "local-mode pty driver expectations" || fail "local-mode pty driver expectations"
  sed 's/^/    /' "$TMP/pty_local.out"
  local_result() { # local_result <tool_use_id> <python expression over t>
    python3 -I -c '
import json,sys
res={t["tool_use_id"]: t for l in map(json.loads, open(sys.argv[1])) for t in l.get("tool_results", [])}
t=res.get(sys.argv[2])
sys.exit(0 if t is not None and eval(sys.argv[3]) else 1)' "$MOCK_LOG" "$1" "$2"
  }
  check "plain command: the tool result is the real output (grep counted 2) and not an error" \
    local_result toolu_local_grep 'not t["is_error"] and "exit_code: 0" in t["content"] and "stdout:\n2" in t["content"]'
  check "destructive command: asked, answered y in the approval window, then it ran (build is gone)" \
    bash -c "[[ ! -e '$TMP/workspace/build' ]]"
  check "secret command: the model got [REDACTED] and no value" \
    local_result toolu_local_secret '"[REDACTED]" in t["content"] and not t["is_error"] and "smoke-tok-" not in t["content"]'
  check "other folders: a confined ls of the parent did not list the sibling and carried the hidden-paths note" \
    local_result toolu_local_ls '"sibling_project" not in t["content"] and "paths outside the opened folders are hidden from this command; open a folder with folder_open, or ask for needs: unconfined" in t["content"]'
  check "other folders: bash ls with needs=unconfined on the sibling the user typed (no folder_open) listed it, confined, without a question" \
    local_result toolu_local_open 'not t["is_error"] and "README.md" in t["content"] and "ran confined: " in t["content"] and "is open, so needs: unconfined was not required" in t["content"]'
  check "other folders: a command in the sibling read its file, with no note" \
    local_result toolu_local_sibcat 'not t["is_error"] and "sibling readme smoke" in t["content"] and "are hidden from this command" not in t["content"]'
  check "other folders: fs_read in the sibling worked" \
    local_result toolu_local_sibread 'not t["is_error"] and "sibling readme smoke" in t["content"]'
  check "repeated command: the first run is the full output" \
    local_result toolu_local_rep1 'not t["is_error"] and "case_1 ... ok" in t["content"] and "lines changed" not in t["content"]'
  check "repeated command: the second run (one line different, timing differs) is a delta, not the full output" \
    local_result toolu_local_rep2 '"2 lines changed of 61 since the previous run" in t["content"] and "+test case_30 ... FAILED" in t["content"] and "-test case_30 ... ok" in t["content"] and "case_1 ... ok" not in t["content"] and "run with" in t["content"]'
  check "other folders: fs_write in the sibling landed (auto mode, no question)" \
    bash -c "[[ \$(cat '$SIBLING/made_by_mind.txt') == 'from the mind' ]]"
  LOCAL_AUDIT="$XDG1/config/golem/audit.log"
  check "audit log (one log for golem and the daemon): the plain command was allowed by the mode, with no question" bash -c "
    grep -qP 'exec\tallow\tmode: auto.*grep -c hello' '$LOCAL_AUDIT' &&
    ! grep -qP 'exec\task.*grep -c hello' '$LOCAL_AUDIT'"
  check "audit log: the destructive command and the secret were asked and answered" bash -c "
    grep -qP 'exec\task\t.*rm -rf build' '$LOCAL_AUDIT' &&
    grep -qP 'exec\tanswered' '$LOCAL_AUDIT'"
  check "no approval left pending on the local daemon" bash -c "'$AGD' status --json --socket '$SOCK' | python3 -I -c 'import json,sys; sys.exit(0 if not json.load(sys.stdin)[\"pending_approvals\"] else 1)'"
  B64_TOKEN="$(printf %s "$SMOKE_TOKEN_VALUE" | base64 -w0)"
  "$AGD" status --json --socket "$SOCK" > "$TMP/status_local.json" 2>&1 || true
  "$AGD" snapshot --json --socket "$SOCK" > "$TMP/snapshot_local.json" 2>&1 || true
  LEAKS=""
  for K in "$SMOKE_TOKEN_VALUE" "$B64_TOKEN"; do
    LEAKS="$LEAKS$(grep -rlF -- "$K" "$MOCK_LOG" "$TMP/daemon.log" "$TMP/store" "$TMP/pty_local.txt" "$TMP/pty_local.out" "$TMP/status_local.json" "$TMP/snapshot_local.json" "$XDG1/config/golem/audit.log" 2>/dev/null || true)"
  done
  if [[ -z "$LEAKS" ]]; then pass "the secret (and its base64) appears nowhere in the store, logs, events, status, screen or what was sent to the model"
  else fail "the secret leaked into: $LEAKS"; fi
  check "golem's secrets file is where the value lives (mode 600)" bash -c "[[ \$(stat -c %a '$XDG1/config/golem/secrets.toml') == 600 ]] && grep -qF -- '$SMOKE_TOKEN_VALUE' '$XDG1/config/golem/secrets.toml'"

  # ---- client effector: the daemon's tools run on golem's machine --------------------------
  echo "== client effector (daemon effector = \"client\", golem attached with --workspace)"
  PORT2="$(python3 -I -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
  # Its own directory: the lock file lives next to the socket.
  SOCK2="$TMP/d2/agd2.sock"
  MOCK2_LOG="$TMP/mock2.log"
  CLIENT_WS="$TMP/client_ws"
  DAEMON_WS2="$TMP/daemon_ws2"
  XDG="$TMP/xdg"
  # golem's files all go under the temp directory (config, state with the undo journal, data).
  GOLEM_XDG=(XDG_CONFIG_HOME="$XDG/config" XDG_STATE_HOME="$XDG/state" XDG_DATA_HOME="$XDG/data")
  mkdir -p "$TMP/d2" "$CLIENT_WS" "$DAEMON_WS2" "$XDG/config" "$XDG/state" "$XDG/data"
  : > "$MOCK2_LOG"
  # A file that exists before the model overwrites it (so /undo has something to bring back),
  # and a .git directory (a write under it is asked about).
  printf 'original\n' > "$CLIENT_WS/made_by_model.txt"
  mkdir -p "$CLIENT_WS/.git"
  # The model runs a harmless command (the daemon's bash tool asks for host_full; golem runs it
  # confined, in auto mode, without asking), writes under .git (asked), overwrites a file through
  # fs_write, then says it is done.
  cat > "$TMP/script.json" <<JSON
[
  {"tool": "bash", "id": "toolu_smoke_b", "input": {"command": "echo smoke-bash-ok > bash_made.txt && grep -c original made_by_model.txt"}},
  {"tool": "fs_write", "id": "toolu_smoke_g", "input": {"path": ".git/smoke_marker", "content": "marker\\n"}},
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
  # No golem configuration at all: the default is auto mode (works within the folder).
  python3 -I "$HERE/mock_anthropic.py" "$PORT2" "$MOCK2_LOG" "$TMP/script.json" &
  MOCK2_PID=$!
  wait_for 5 bash -c "exec 3<>/dev/tcp/127.0.0.1/$PORT2" 2>/dev/null || { fail "second mock server did not start"; exit 1; }

  env "${GOLEM_XDG[@]}" "$AGD" daemon --socket "$SOCK2" --store "$TMP/store2" \
    --config "$TMP/config2.toml" --workspace "$DAEMON_WS2" >"$TMP/daemon2.log" 2>&1 &
  check "client-mode daemon socket appears" wait_for 15 test -S "$SOCK2"
  check "client-mode daemon startup prints no warnings" bash -c "! grep -q 'warning' '$TMP/daemon2.log'"

  env "${GOLEM_XDG[@]}" python3 -I "$HERE/drive_golem_effects.py" "$GOLEM" "$SOCK2" \
      "$CLIENT_WS" "$CLIENT_WS/made_by_model.txt" "$TMP/pty2.txt" > "$TMP/pty2.out" 2>&1 \
    && pass "effects pty driver expectations" || fail "effects pty driver expectations"
  sed 's/^/    /' "$TMP/pty2.out"
  check "/undo restored the file the model overwrote (the driver saw the written content first)" \
    grep -qx "original" "$CLIENT_WS/made_by_model.txt"
  check "the harmless command the model ran wrote its file in golem's workspace (confined, no question)" \
    grep -qx "smoke-bash-ok" "$CLIENT_WS/bash_made.txt"
  check "the write under .git was approved in the box and landed" \
    grep -qx "marker" "$CLIENT_WS/.git/smoke_marker"
  audit_has() { grep -qP "$1" "$XDG/config/golem/audit.log"; }
  check "audit log: the harmless command was allowed by the mode (auto)" \
    audit_has 'exec\tallow\tmode: auto'
  check "audit log: the .git write was asked, answered and then allowed" bash -c "
    grep -qP 'write\task\t' '$XDG/config/golem/audit.log' &&
    grep -qP 'write\tanswered\t' '$XDG/config/golem/audit.log' &&
    grep -qP 'write\tallow\tanswer' '$XDG/config/golem/audit.log'"
  check "no guard.toml and no permissions.toml were needed: defaults only" bash -c "[[ ! -e '$XDG/config/golem/guard.toml' && ! -e '$XDG/config/golem/permissions.toml' ]]"
  check "the undo journal lives under the state directory, private" bash -c "[[ \$(stat -c %a '$XDG/state/golem/undo') == 700 ]]"
  check "the daemon's own workspace is untouched" bash -c "[[ -z \"\$(ls -A '$DAEMON_WS2')\" ]]"
  check "the model got every tool result back (4 requests, all non-error, the command's output among them)" \
    python3 -I -c '
import json,sys
lines=[json.loads(l) for l in open(sys.argv[1])]
res={t["tool_use_id"]: t for l in lines for t in l["tool_results"]}
ok=(len(lines)==4 and set(res)=={"toolu_smoke_b","toolu_smoke_g","toolu_smoke_w"}
    and all(not t["is_error"] for t in res.values()) and "1" in res["toolu_smoke_b"]["content"])
sys.exit(0 if ok else 1)' "$MOCK2_LOG"
  check "client-mode request lists the routed tools but not preview_edit, computer_use or the subagent tools" \
    python3 -I -c '
import json,sys
lines=[json.loads(l) for l in open(sys.argv[1])]
names=set(n for l in lines for n in l["tool_names"])
bad={"preview_edit","computer_use","subagent_spawn","swarm_run"}
sys.exit(0 if lines and "fs_write" in names and not (names & bad) else 1)' "$MOCK2_LOG"

  # ---- provider keys at runtime: a daemon with no key, the key typed into golem -------------
  echo "== provider key entry (daemon with no key and an encrypted vault; golem masked entry)"
  PORT3="$(python3 -I -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
  SOCK3="$TMP/d3/agd3.sock"
  MOCK3_LOG="$TMP/mock3.log"
  mkdir -p "$TMP/d3" "$TMP/daemon_ws3"
  : > "$MOCK3_LOG"
  # Random, throw-away values: the key the mock accepts, a wrong one, and the vault key.
  SMOKE_KEY="smoke-$(python3 -I -c 'import secrets; print(secrets.token_hex(16))')"
  SMOKE_WRONG_KEY="wrong-$(python3 -I -c 'import secrets; print(secrets.token_hex(12))')"
  VAULT_KEY="$(python3 -I -c 'import base64,os; print(base64.b64encode(os.urandom(32)).decode())')"
  cat > "$TMP/config3.toml" <<TOML
default_model = "$MODEL"

[providers.synthetic]
api_key_env = "SMOKE_UNSET_SYNTHETIC_KEY"
anthropic_base_url = "http://127.0.0.1:$PORT3"
TOML
  MOCK_ACCEPT_KEY="$SMOKE_KEY" python3 -I "$HERE/mock_anthropic.py" "$PORT3" "$MOCK3_LOG" &
  MOCK3_PID=$!
  wait_for 5 bash -c "exec 3<>/dev/tcp/127.0.0.1/$PORT3" 2>/dev/null || { fail "third mock server did not start"; exit 1; }
  # golem's files stay under the temp directory too: a provider-marked secret in the real
  # ~/.config/golem/secrets.toml would otherwise give this "no key" daemon a key.
  mkdir -p "$TMP/xdg3/config" "$TMP/xdg3/state" "$TMP/xdg3/data"
  env -u SYNTHETIC_API_KEY XDG_CONFIG_HOME="$TMP/xdg3/config" XDG_STATE_HOME="$TMP/xdg3/state" \
    XDG_DATA_HOME="$TMP/xdg3/data" AGD_VAULT_KEY="$VAULT_KEY" "$AGD" daemon --socket "$SOCK3" --store "$TMP/store3" \
    --config "$TMP/config3.toml" --workspace "$TMP/daemon_ws3" >"$TMP/daemon3.log" 2>&1 &
  check "no-key daemon socket appears" wait_for 15 test -S "$SOCK3"
  check "no-key daemon starts on a fallback model (not $MODEL)" bash -c \
    "! '$AGD' status --socket '$SOCK3' | grep -q 'model=$MODEL'"
  check "no-key daemon warned that the default model has no key" grep -q "no API key is configured" "$TMP/daemon3.log"

  SMOKE_KEY="$SMOKE_KEY" SMOKE_WRONG_KEY="$SMOKE_WRONG_KEY" \
    python3 -I "$HERE/drive_golem_provider.py" "$GOLEM" "$SOCK3" "$TMP/pty3.txt" > "$TMP/pty3.out" 2>&1 \
    && pass "provider pty driver expectations" || fail "provider pty driver expectations"
  sed 's/^/    /' "$TMP/pty3.out"

  check "mock saw the wrong key (401), the validation request and the turn" python3 -I -c '
import json,sys
lines=[json.loads(l) for l in open(sys.argv[1])]
bad=[l for l in lines if l["key_ok"] is False]
good=[l for l in lines if l["key_ok"] is True]
validation=[l for l in good if l["max_tokens"]==1 and l["model"]=="syn:small:text"]
turn=[l for l in good if l["model"]=="test-model" and l["stream"] is True]
sys.exit(0 if len(bad)>=1 and len(validation)==1 and len(turn)==1 else 1)' "$MOCK3_LOG"
  check "agd status shows the configured default model after the key" bash -c \
    "'$AGD' status --socket '$SOCK3' | grep -q 'model=$MODEL'"
  check "vault.json exists beside the store with mode 600" bash -c \
    "[[ \"\$(stat -c %a '$TMP/store3/vault.json')\" == 600 ]] && [[ -d '$TMP/store3/aex' ]]"

  # The scripted CLI: list, set from a pipe, remove.
  "$GOLEM" provider list --socket "$SOCK3" > "$TMP/cli_list.txt" 2>&1 || true
  check "golem provider list reports the vault source" grep -q "synthetic: key from vault" "$TMP/cli_list.txt"
  printf '%s\n' "$SMOKE_KEY" | "$GOLEM" provider set synthetic --socket "$SOCK3" > "$TMP/cli_set.txt" 2>&1 \
    && pass "golem provider set (key on stdin) succeeds" || fail "golem provider set (key on stdin) succeeds"
  check "golem provider set prints one result line" grep -qx "synthetic: key accepted, using $MODEL" "$TMP/cli_set.txt"
  "$GOLEM" provider remove synthetic --socket "$SOCK3" > "$TMP/cli_remove.txt" 2>&1 || true
  check "golem provider remove clears the vault entry" grep -q "vault entry removed; no key remains" "$TMP/cli_remove.txt"
  "$GOLEM" provider list --socket "$SOCK3" > "$TMP/cli_list2.txt" 2>&1 || true
  check "after remove the provider has no key" grep -q "synthetic: no key" "$TMP/cli_list2.txt"

  # Everything the session produced, then the grep for the keys over the whole temp directory.
  "$AGD" status --json --socket "$SOCK3" > "$TMP/status3.json" 2>&1 || true
  "$GOLEM" --socket "$SOCK3" --once > "$TMP/once3.txt" 2>&1 || true
  "$AGD" shutdown --socket "$SOCK3" >/dev/null 2>&1 || true
  sleep 0.5
  for K in "$SMOKE_KEY" "$SMOKE_WRONG_KEY"; do
    HITS="$(grep -rlF -- "$K" "$TMP" 2>/dev/null || true)"
    if [[ -z "$HITS" ]]; then pass "the key appears nowhere under the temp directory (store, vault, logs, captured output)"
    else fail "a key was found in: $HITS"; fi
  done
  check "captured output for the entry session is non-empty (the grep had something to scan)" test -s "$TMP/pty3.txt"
fi

echo
if [[ $FAILS -eq 0 ]]; then echo "SMOKE: all checks passed"; else echo "SMOKE: $FAILS check(s) FAILED"; echo "daemon log: (tail)"; tail -n 20 "$TMP/daemon.log" >&2; exit 1; fi
