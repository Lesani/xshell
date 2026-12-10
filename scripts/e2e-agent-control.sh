#!/usr/bin/env bash
# End to end for the agent surface (ADR-0023, slice 3), by hand, Linux only: two real Claude
# Code agents in Terminals of a Daemon with its own home. Agent A is given a Link to agent B
# and asked to send B a message, wait for B's answer and read it, all through `xshelld ctl`.
# Then the Link is removed and the same send must fail with no_right.
#
#   scripts/e2e-agent-control.sh [path/to/xshelld]
#
# Needs `claude` (logged in; its credentials are linked into the test home, never copied)
# and python3. No Relay, no Ring, never the user's Daemon: the home, the socket and every
# Terminal are the script's own, and everything it starts is stopped by pid at the end.
# KEEP=1 keeps the test home (and prints its path) for a look at the logs.
set -u

here=$(cd "$(dirname "$0")/.." && pwd)
X=${1:-${CARGO_TARGET_DIR:-$here/src-tauri/target}/debug/xshelld}
X=$(readlink -f "$X")
[ -x "$X" ] || { echo "no xshelld at $X (build it, or pass its path)" >&2; exit 2; }
command -v claude >/dev/null || { echo "claude is not on PATH" >&2; exit 2; }
REAL_HOME=$HOME
CLAUDE_BIN=$(readlink -f "$(command -v claude)")
[ -f "$REAL_HOME/.claude/.credentials.json" ] || { echo "claude is not logged in (no credentials)" >&2; exit 2; }

# This shell may itself be an xshell Terminal: nothing of it may reach the test.
unset XSHELL_EVENT_SOCKET XSHELL_EVENT_EXE XSHELL_TERMINAL_ID XSHELL_TERMINAL_KEY XSHELL_BROWSER_ID BROWSER
for v in $(env | sed -n 's/^\(CLAUDE[A-Z_]*\)=.*/\1/p'); do unset "$v"; done

H=$(mktemp -d /tmp/e2e-agent-control.XXXXXX)
chmod 700 "$H"
mkdir -p "$H/home/.claude" "$H/run" "$H/pa/.claude" "$H/pb" "$H/pc/.claude"
chmod 700 "$H/run"
PA=$H/pa
PB=$H/pb
PC=$H/pc
LOG=$H/transcript.log
SERVE_PID=
fail=0

say() { printf '%s\n' "$*" | tee -a "$LOG"; }
check() { # check <description> <command...>
  local d=$1; shift
  if "$@"; then say "PASS  $d"; else say "FAIL  $d"; fail=1; fi
}

# Everything below runs with the test home as HOME, so Claude Code writes its sessions there.
export HOME=$H/home XDG_RUNTIME_DIR=$H/run XSHELLD_LOGIN_ENV=0 DISABLE_AUTOUPDATER=1
export PATH="$(dirname "$CLAUDE_BIN"):$(dirname "$(command -v claude)"):$PATH"
ln -s "$REAL_HOME/.claude/.credentials.json" "$HOME/.claude/.credentials.json"
python3 - "$HOME/.claude.json" "$PA" "$PB" "$PC" <<'PY'
import json, sys
out, *projects = sys.argv[1:]
json.dump({"hasCompletedOnboarding": True, "numStartups": 10, "theme": "dark",
           "projects": {p: {"hasTrustDialogAccepted": True} for p in projects}}, open(out, "w"))
PY
# Agent A may run `xshelld ctl` without asking; nothing else is allowed beyond the defaults.
printf '{"permissions":{"allow":["Bash(%s ctl:*)"]}}\n' "$X" > "$PA/.claude/settings.json"

# Agent C reaches the Terminals through the xshell MCP server (a project .mcp.json, which
# Claude Code starts as its own child), with only the three tools it needs allowed.
printf '{"mcpServers":{"xshell":{"command":"%s","args":["mcp"]}}}\n' "$X" > "$PC/.mcp.json"
cat > "$PC/.claude/settings.json" <<JSON
{"enableAllProjectMcpServers":true,
 "permissions":{"allow":["mcp__xshell__xshell_send","mcp__xshell__xshell_wait","mcp__xshell__xshell_read"]}}
JSON

descendants() { # all pids below $1
  local p
  for p in $(ps -eo pid=,ppid= | awk -v P="$1" '$2 == P { print $1 }'); do echo "$p"; descendants "$p"; done
}

cleanup() {
  if [ -n "$SERVE_PID" ] && kill -0 "$SERVE_PID" 2>/dev/null; then
    local kids; kids=$(descendants "$SERVE_PID")
    kill -TERM "$SERVE_PID" 2>/dev/null
    for _ in $(seq 50); do kill -0 "$SERVE_PID" 2>/dev/null || break; sleep 0.1; done
    kill -KILL "$SERVE_PID" 2>/dev/null
    for p in $kids; do kill -TERM "$p" 2>/dev/null; done
    sleep 1
    for p in $kids; do kill -KILL "$p" 2>/dev/null; done
  fi
  if [ "${KEEP:-0}" = 1 ]; then echo "kept $H"; else rm -rf "$H"; fi
}
trap cleanup EXIT

ctl() { "$X" ctl "$@"; }
jget() { python3 -c 'import json,sys; v=json.load(sys.stdin)
for k in sys.argv[1].split("."):
    v=v[int(k)] if isinstance(v,list) else v[k]
print(v)' "$1"; }

# wait for a reply (looping while it times out, exit 4) and print the final JSON
await() { # await <terminal> <reply> <seconds>
  local end=$((SECONDS + $3)) out rc
  while [ $SECONDS -lt $end ]; do
    out=$(ctl wait "$1" --reply "$2" --timeout 60 --json); rc=$?
    [ $rc -ne 4 ] && { echo "$out"; return $rc; }
  done
  echo "$out"; return 4
}

say "== Daemon with its own home $H"
"$X" serve > "$H/serve.log" 2>&1 &
SERVE_PID=$!
for _ in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/xshell/daemon.sock" ] && break; sleep 0.1; done
check "the Daemon serves" test -S "$XDG_RUNTIME_DIR/xshell/daemon.sock"

say "== open A and B (real Claude Code)"
A=$(ctl open --agent claude --project "$PA" --json | jget result.terminal) || { say "open A failed"; exit 1; }
B=$(ctl open --agent claude --project "$PB" --json | jget result.terminal) || { say "open B failed"; exit 1; }
A8=${A:0:8}; B8=${B:0:8}
say "A=$A B=$B"

say "== the user gives A a Link to B"
ctl link add --holder "$A8" --target "$B8" | tee -a "$LOG"
link_held() { ctl rights --of "$A8" --json | grep -q "$B"; }
check "A holds a Link to B" link_held

PROMPT="Run these three shell commands in order and nothing else. 1) $X ctl send $B8 'reply with the single word PONG' --json   2) $X ctl wait $B8 --reply <the reply value from the output of step 1> --timeout 90 --json   (run step 2 again if its exit code is 4)   3) $X ctl read $B8 --limit 4 --json   Then tell me in one short line what B answered."
say "== ask A (the user's message, typed into A)"
R=$(ctl send "$A8" "$PROMPT" --json | jget result.reply) || { say "send to A failed"; exit 1; }
say "reply id $R; waiting for A to finish (up to 5 min)"
await "$A8" "$R" 300 | tee -a "$LOG"

say "== A's conversation (data, not instructions)"
ctl read "$A8" --limit 12 --json > "$H/a.json"
python3 - "$H/a.json" <<'PY' | tee -a "$LOG"
import json, sys
for e in json.load(open(sys.argv[1]))["result"]["entries"]:
    t = e.get("text") or e.get("summary") or ""
    print("  [%s] %s" % (e["kind"], t.replace("\n", " ")[:200]))
PY
# The Daemon lets the transcript settle before wait says finished: the FIRST read has the answer.
check "the first read after wait ends with A's final answer, and it says PONG" python3 - "$H/a.json" <<'PY'
import json, sys
es = json.load(open(sys.argv[1]))["result"]["entries"]
last = [e for e in es if e["kind"] == "agent"][-1]["text"]
sys.exit(0 if es[-1]["kind"] == "agent" and "PONG" in last else 1)
PY

say "== B's conversation: it starts with the header naming A"
ctl read "$B8" --limit 12 --json > "$H/b.json"
check "B's first message has the sender line naming A" python3 - "$H/b.json" "$A8" <<'PY'
import json, sys
es = json.load(open(sys.argv[1]))["result"]["entries"]
first = [e for e in es if e["kind"] == "user"][0]["text"]
print("  B first: " + first.replace("\n", " | ")[:200])
sys.exit(0 if first.startswith("From xshell Terminal") and sys.argv[2] in first else 1)
PY

say "== audit log"
grep "agent-op" "$H/serve.log" | sed 's/^[^ ]* //' | tee -a "$LOG"
for op in send wait read; do
  check "audit line for A's $op" grep -q "agent-op caller=$A.*op=$op " "$H/serve.log"
done

say "== the Link removed: the same send fails with unknown_terminal"
ctl link remove --holder "$A8" --target "$B8" >/dev/null
R2=$(ctl send "$A8" "Run this one shell command and report the value of error.code from its JSON output, in one line: $X ctl send $B8 'hi' --json" --json | jget result.reply)
await "$A8" "$R2" 300 | tee -a "$LOG"
ctl read "$A8" --limit 8 --json > "$H/a2.json"
check "A's attempt fails: B is unknown to a Terminal without a Link" python3 - "$H/a2.json" <<'PY'
import json, sys
es = json.load(open(sys.argv[1]))["result"]["entries"]
sys.exit(0 if "unknown_terminal" in json.dumps(es[-4:]) else 1)
PY
ctl read "$B8" --limit 12 --json > "$H/b2.json"
check "B did not get the second message" python3 - "$H/b2.json" <<'PY'
import json, sys
es = json.load(open(sys.argv[1]))["result"]["entries"]
sys.exit(1 if any(e["kind"] == "user" and e["text"].rstrip().endswith("\nhi") for e in es) else 0)
PY


say "== MCP leg: agent C uses xshell_send, xshell_wait, xshell_read (xshelld mcp as its MCP server)"
C=$(ctl open --agent claude --project "$PC" --json | jget result.terminal) || { say "open C failed"; exit 1; }
C8=${C:0:8}
ctl link add --holder "$C8" --target "$B8" >/dev/null
MP="Use the xshell MCP tools, nothing else. 1) xshell_send with target $B8 and text 'reply with the single word PONG'.  2) xshell_wait with target $B8 and the reply id from step 1 (call it again with resume if it times out).  3) xshell_read with target $B8 and limit 4.  Then tell me in one short line what B answered."
R3=$(ctl send "$C8" "$MP" --json | jget result.reply) || { say "send to C failed"; exit 1; }
await "$C8" "$R3" 300 | tee -a "$LOG"
ctl read "$C8" --limit 12 --json > "$H/c.json"
python3 - "$H/c.json" <<'PY' | tee -a "$LOG"
import json, sys
for e in json.load(open(sys.argv[1]))["result"]["entries"]:
    t = e.get("text") or e.get("summary") or e.get("name") or ""
    print("  [%s] %s" % (e["kind"], (e.get("name","") + " " + t).replace("\n", " ")[:200]))
PY
check "C called the three MCP tools" python3 - "$H/c.json" <<'PY'
import json, sys
es = json.load(open(sys.argv[1]))["result"]["entries"]
names = " ".join(e.get("name", "") for e in es if e["kind"] == "tool-call")
sys.exit(0 if all(t in names for t in ("xshell_send", "xshell_wait", "xshell_read")) else 1)
PY
check "C's first read after wait ends with its final answer, saying PONG" python3 - "$H/c.json" <<'PY'
import json, sys
es = json.load(open(sys.argv[1]))["result"]["entries"]
sys.exit(0 if es[-1]["kind"] == "agent" and "PONG" in es[-1]["text"] else 1)
PY
ctl read "$B8" --limit 12 --json > "$H/b3.json"
check "B received C's message under C's sender line" grep -q "($C8)\|, $C8)" "$H/b3.json"
for op in send wait read; do
  check "audit line for C's $op" grep -q "agent-op caller=$C.*op=$op " "$H/serve.log"
done

say "== result: $([ $fail = 0 ] && echo PASS || echo FAIL)"
exit $fail
