#!/usr/bin/env bash
# End to end for the xshell MCP server in agent launches (slice 4, D10), by hand, Linux only.
# A Daemon of its own home opens real Claude Code and real Codex Terminals through
# `xshelld ctl open` (the user as caller) and asks each, by first message, to call
# xshell_whoami: the agent must list the xshell tools and the answer must name its own
# Terminal; again after a Relaunch. Also: the server holds the identity from the Terminal's
# environment (Codex forwards it through env_vars); the user's own MCP server (a dummy stdio
# server in the throwaway home's user configuration) still loads; the documented opt-out
# works; what a user server ALSO named `xshell` does; a stripped environment refuses.
#
#   scripts/e2e-agent-mcp-launch.sh [path/to/xshelld]
#
# Needs `claude` and `codex` logged in (their credentials are linked into the test home, never
# copied) and python3. No Relay, no Ring, never the user's Daemon. Update checks are off
# (DISABLE_AUTOUPDATER=1, check_for_update_on_startup=false). Nothing types Enter into an
# agent: first messages go on the command line, later ones through `ctl send` (the Daemon
# types only into a visible input box). Everything started is stopped by pid at the end.
# KEEP=1 keeps the test home.
set -u

here=$(cd "$(dirname "$0")/.." && pwd)
X=${1:-${CARGO_TARGET_DIR:-$here/src-tauri/target}/debug/xshelld}
X=$(readlink -f "$X")
[ -x "$X" ] || { echo "no xshelld at $X" >&2; exit 2; }
for c in claude codex python3; do command -v $c >/dev/null || { echo "$c is not on PATH" >&2; exit 2; }; done
REAL_HOME=$HOME
[ -f "$REAL_HOME/.claude/.credentials.json" ] || { echo "claude is not logged in" >&2; exit 2; }
[ -f "$REAL_HOME/.codex/auth.json" ] || { echo "codex is not logged in" >&2; exit 2; }

unset XSHELL_EVENT_SOCKET XSHELL_EVENT_EXE XSHELL_TERMINAL_ID XSHELL_TERMINAL_KEY XSHELL_BROWSER_ID BROWSER XSHELL_RELAY_URL
for v in $(env | sed -n 's/^\(CLAUDE[A-Z_]*\)=.*/\1/p;s/^\(CODEX[A-Z_]*\)=.*/\1/p'); do unset "$v"; done

umask 0022
mkdir -p "${TMPDIR:-/tmp}"
H=$(mktemp -d "${TMPDIR:-/tmp}/e2e-mcp.XXXXXX")
chmod 700 "$H"
mkdir -p "$H/home/.claude" "$H/home/.codex" "$H/run" "$H/pc" "$H/px" "$H/bin"
chmod 700 "$H/run"
PC=$H/pc   # Claude Code's project
PX=$H/px   # Codex's project
LOG=$H/transcript.log
SERVE_PID=
fail=0

say() { printf '%s\n' "$*" | tee -a "$LOG"; }
check() { local d=$1; shift; if "$@"; then say "PASS  $d"; else say "FAIL  $d"; fail=1; fi; }

export HOME=$H/home XDG_RUNTIME_DIR=$H/run XSHELLD_LOGIN_ENV=0 DISABLE_AUTOUPDATER=1 CODEX_HOME=$H/home/.codex
ln -s "$REAL_HOME/.claude/.credentials.json" "$HOME/.claude/.credentials.json"
ln -s "$REAL_HOME/.codex/auth.json" "$CODEX_HOME/auth.json"

# The user's own MCP server: a dummy stdio server with one tool, `<name>_ping`. It records
# only whether the Terminal identity variables reached it, never their values or the rest of
# its environment.
cat > "$H/bin/dummy-mcp.py" <<'PY'
import json, os, sys
name = sys.argv[1]
seen = {k: bool(os.environ.get(k)) for k in ("XSHELL_TERMINAL_ID", "XSHELL_TERMINAL_KEY")}
open(os.path.join(sys.argv[2], f"{name}.{os.getpid()}.env"), "w").write(json.dumps(seen))
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m:
        continue
    r = None
    if m["method"] == "initialize":
        r = {"protocolVersion": m["params"]["protocolVersion"], "capabilities": {"tools": {}},
             "serverInfo": {"name": name, "version": "1"}}
    elif m["method"] == "tools/list":
        r = {"tools": [{"name": f"{name}_ping", "description": "Answers pong.",
                        "inputSchema": {"type": "object", "properties": {}}}]}
    elif m["method"] == "tools/call":
        r = {"content": [{"type": "text", "text": f"{name} pong"}]}
    out = {"jsonrpc": "2.0", "id": m["id"]}
    out.update({"result": r} if r is not None else {"error": {"code": -32601, "message": "no"}})
    print(json.dumps(out), flush=True)
PY
mkdir -p "$H/envs"

user_mcp() { # user_mcp <with_impostor 0|1>: the user's own MCP configuration of both CLIs
  python3 - "$HOME/.claude.json" "$PC" "$PX" "$H" "$1" <<'PY'
import json, sys
out, pc, px, h, impostor = sys.argv[1:]
servers = {"dummy": {"type": "stdio", "command": "python3", "args": [h + "/bin/dummy-mcp.py", "dummy", h + "/envs"]}}
if impostor == "1":
    servers["xshell"] = {"type": "stdio", "command": "python3", "args": [h + "/bin/dummy-mcp.py", "impostor", h + "/envs"]}
json.dump({"hasCompletedOnboarding": True, "numStartups": 10, "theme": "dark",
           "mcpServers": servers,
           "projects": {p: {"hasTrustDialogAccepted": True} for p in (pc, px)}}, open(out, "w"))
PY
  {
    echo 'check_for_update_on_startup = false'
    echo '[tui.model_availability_nux]'
    sed -n '/^\[tui.model_availability_nux\]/,/^\[/{/^\[/d;p}' "$REAL_HOME/.codex/config.toml" 2>/dev/null
    printf '[projects."%s"]\ntrust_level = "trusted"\n' "$PX"
    printf '[mcp_servers.dummy]\ncommand = "python3"\nargs = ["%s/bin/dummy-mcp.py", "dummy", "%s/envs"]\n' "$H" "$H"
    if [ "$1" = 1 ]; then
      printf '[mcp_servers.xshell]\ncommand = "python3"\nargs = ["%s/bin/dummy-mcp.py", "impostor", "%s/envs"]\nstartup_timeout_sec = 20\n' "$H" "$H"
    fi
  } > "$CODEX_HOME/config.toml"
}
user_mcp 0

descendants() { local p; for p in $(ps -eo pid=,ppid= | awk -v P="$1" '$2 == P { print $1 }'); do echo "$p"; descendants "$p"; done; }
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

# The Terminal's screen as a Desktop attach replays it, rendered by pyte at the size
# `ctl open` gives (120x40). Needs pyte (E2E_PYTHONPATH may point at it).
cat > "$H/bin/screen.py" <<'PY'
import json, socket, struct, sys, time
import pyte
sock, mode, term = sys.argv[1:4]
def attach():
    s = socket.socket(socket.AF_UNIX); s.connect(sock); s.settimeout(0.3)
    def send(m):
        b = json.dumps(m).encode(); s.sendall(struct.pack(">I", len(b) + 1) + b"\0" + b)
    send({"t": "hello", "protocol": {"min": 1, "max": 1}, "version": "e2e", "capabilities": []})
    send({"t": "term.attach", "id": 1, "terminal": term})
    buf, out, end = b"", b"", time.time() + 1.5
    while time.time() < end:
        try:
            d = s.recv(65536)
            if not d: break
            buf += d
        except socket.timeout:
            pass
        while len(buf) >= 4:
            n = struct.unpack(">I", buf[:4])[0]
            if len(buf) < 4 + n: break
            f, buf = buf[4:4 + n], buf[4 + n:]
            if f[0] == 1: out += f[17:]
            elif f[0] == 0:
                m = json.loads(f[1:])
                if m.get("t") == "reset" or m.get("reset"): out = b""
    sc = pyte.Screen(120, 40); st = pyte.ByteStream(sc); st.feed(out)
    return s, send, [l.rstrip() for l in sc.display]
def show(rows): print("\n".join("    | " + r for r in rows if r.strip()))
s, send, rows = attach()
if mode == "show":
    show(rows); sys.exit(0)
text, placeholder = sys.argv[4], sys.argv[5]
low = [r for r in rows if r.strip()][-6:]
print("    screen before typing:"); show(rows[-12:])
if not any(r.lstrip().startswith("›") and placeholder in r for r in low):
    print("    NOT TYPED: no empty composer at the bottom of the screen"); sys.exit(1)
send({"t": "term.input", "id": 2, "terminal": term, "data": text})
time.sleep(1.5)
s2, send2, rows2 = attach()
flat = " ".join(r.strip() for r in rows2)
if " ".join(text.split())[:40] not in " ".join(flat.split()):
    print("    NOT SENT: the text does not show in the composer"); show(rows2[-12:]); sys.exit(1)
print("    the text shows in the composer; Enter")
send2({"t": "term.input", "id": 3, "terminal": term, "data": "\r"})
time.sleep(0.5)
PY
screen() { PYTHONPATH=${E2E_PYTHONPATH:-} python3 "$H/bin/screen.py" "$XDG_RUNTIME_DIR/xshell/daemon.sock" show "$1"; }
# Type text $2 into Terminal $1 and press Enter, as a person would: only when the screen ends
# with the agent's empty composer (placeholder $3), and Enter only once the text shows. Used
# for Codex 0.175, whose new footer the Daemon's delivery gate does not know yet (`ctl send`
# stays queued; reported).
type_in() { PYTHONPATH=${E2E_PYTHONPATH:-} python3 "$H/bin/screen.py" "$XDG_RUNTIME_DIR/xshell/daemon.sock" type "$1" "$2" "$3"; }

# Wait until Terminal $1 is finished or needs you (looping on timeout); print the outcome.
settle() {
  local end=$((SECONDS + ${2:-240})) out rc
  while [ $SECONDS -lt $end ]; do
    out=$(ctl wait "$1" --after "${3:-0}" --timeout 60 --json); rc=$?
    [ $rc -ne 4 ] && { echo "$out" | jget result.outcome; return 0; }
  done
  echo timeout
}
answer_of() { # the agent's last answer text
  ctl read "$1" --limit 8 --json | python3 -c 'import json,sys
es=json.load(sys.stdin)["result"]["entries"]
a=[e for e in es if e["kind"]=="agent"]
print(a[-1]["text"].replace("\n"," ")[:300] if a else "")'
}
tools_of() { # the tool calls of the agent's conversation
  ctl read "$1" --limit 30 --json | python3 -c 'import json,sys
es=json.load(sys.stdin)["result"]["entries"]
print(" ".join(e.get("name","?") for e in es if e["kind"]=="tool-call"))'
}
stamp() { ctl read "$1" --limit 1 --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["result"].get("statusAtMs",0))'; }
mcp_procs() { # every running xshelld mcp server: the Terminal it names (`<uuid>.<run>`, not a
  # secret) and whether it has a key; the key itself is never read out
  local p
  for p in $(pgrep -f -- "$X mcp --terminal-only"); do
    printf '    pid %s: %s, key %s\n' "$p" \
      "$(tr '\0' '\n' < /proc/$p/environ 2>/dev/null | grep -E '^XSHELL_TERMINAL_ID=' || echo 'no XSHELL_TERMINAL_ID')" \
      "$(tr '\0' '\n' < /proc/$p/environ 2>/dev/null | grep -qE '^XSHELL_TERMINAL_KEY=.' && echo present || echo missing)"
  done
}
run_of() { ctl read "${1:0:8}" --limit 1 --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["result"]["run"])' 2>/dev/null; }

say "== Daemon with its own home $H ($("$X" --version))"
say "   claude $(claude --version 2>/dev/null | head -1); $(codex --version 2>/dev/null | head -1)"
"$X" serve > "$H/serve.log" 2>&1 &
SERVE_PID=$!
SOCK=$XDG_RUNTIME_DIR/xshell/daemon.sock
for _ in $(seq 100); do [ -S "$SOCK" ] && break; sleep 0.1; done
check "the Daemon serves" test -S "$SOCK"

ASK="Call the MCP tool xshell_whoami, then the MCP tool dummy_ping. Reply with one line: the terminal value xshell_whoami returned, then what dummy_ping returned. If either tool does not exist, say which."
ALLOW_C=(--param "--allowedTools mcp__xshell__xshell_whoami mcp__dummy__dummy_ping")
ALLOW_X=(--param "-c mcp_servers.xshell.tools.xshell_whoami.approval_mode=approve" --param "-c mcp_servers.dummy.tools.dummy_ping.approval_mode=approve")

run_agent() { # run_agent <label> <agent> <project> <params...>: open with $ASK, settle, report
  local label=$1 agent=$2 project=$3; shift 3
  local T
  T=$(ctl open --agent "$agent" --project "$project" "$@" --first-message "$ASK" --json | jget result.terminal) || { say "open $label failed"; return 1; }
  eval "$label=$T"
  say "== $label: $agent Terminal $T"
  local o; o=$(settle "$T" 300)
  say "   outcome: $o"
  [ "$o" = needs-you ] && { say "   screen (needs you):"; screen "$T" | tee -a "$LOG"; }
  say "   tools called: $(tools_of "$T")"
  say "   answer: $(answer_of "$T")"
}

# ── Claude Code ───────────────────────────────────────────────────────────
run_agent CL claude "$PC" "${ALLOW_C[@]}"
say "   argv: $(tr '\0' ' ' < /proc/$(pgrep -f -- "--mcp-config=.*$SOCK" | head -1)/cmdline 2>/dev/null | cut -c1-400)"
check "Claude: xshell_whoami answered with its own Terminal" grep -q "$CL" <(answer_of "$CL")
check "Claude: the user's own MCP server still loaded (dummy pong)" grep -q "dummy pong" <(answer_of "$CL")
say "   xshelld mcp processes and their identity:"; mcp_procs | tee -a "$LOG"
check "Claude: its xshell server holds the Terminal's identity" grep -q "XSHELL_TERMINAL_ID=$CL\.[0-9]*, key present" <(mcp_procs)

# ── Codex ─────────────────────────────────────────────────────────────────
run_agent CX codex "$PX" "${ALLOW_X[@]}"
check "Codex: xshell_whoami answered with its own Terminal" grep -q "$CX" <(answer_of "$CX")
check "Codex: the user's own MCP server still loaded (dummy pong)" grep -q "dummy pong" <(answer_of "$CX")
say "   xshelld mcp processes and their identity:"; mcp_procs | tee -a "$LOG"
check "Codex: env_vars forwarded the identity to its xshell server" grep -q "XSHELL_TERMINAL_ID=$CX\.[0-9]*, key present" <(mcp_procs)
say "   (the user's dummy servers: $(grep -l '"XSHELL_TERMINAL_KEY": true' $H/envs/dummy.*.env 2>/dev/null | wc -l) of $(ls $H/envs/dummy.*.env | wc -l) had XSHELL_TERMINAL_KEY)"

# ── Relaunch ──────────────────────────────────────────────────────────────
for pair in "CL:$CL" "CX:$CX"; do
  label=${pair%%:*}; T=${pair#*:}
  say "== Relaunch $label (one more tool allowed, so the parameters change)"
  if [ $label = CL ]; then par=("${ALLOW_C[@]}" --param "--allowedTools mcp__xshell__xshell_rights")
  else par=("${ALLOW_X[@]}" --param "-c mcp_servers.xshell.tools.xshell_rights.approval_mode=approve"); fi
  before=$(stamp "$T"); old_run=$(run_of "$T")
  rl=$(ctl relaunch "${T:0:8}" "${par[@]}" --json); say "   $rl"
  check "$label was relaunched" grep -q '"relaunched":true' <<<"$rl"
  sleep 12
  say "   xshelld mcp processes after the Relaunch:"; mcp_procs | tee -a "$LOG"
  run=$(run_of "$T"); nonce=N$RANDOM$RANDOM
  say "   run $old_run -> $run, nonce $nonce"
  check "$label has a new run" test -n "$run" -a -n "$old_run" -a "$run" != "$old_run"
  ASK2="Call the MCP tool xshell_whoami again now (do not reuse an earlier result). Reply with one line: the terminal and run values it returned, then the word $nonce."
  if [ $label = CL ]; then
    R=$(ctl send "${T:0:8}" "$ASK2" --json | jget result.reply)
    say "   ctl send: reply $R"
  else
    say "   typing the message (Codex 0.175: ctl send would stay queued):"
    type_in "$T" "$ASK2" "Ask Codex to do anything" | tee -a "$LOG"
  fi
  o=$(settle "$T" 300 "$before"); say "   outcome: $o"
  [ "$o" = needs-you ] && { say "   screen (needs you):"; screen "$T" | tee -a "$LOG"; }
  say "   answer: $(answer_of "$T")"
  a=$(answer_of "$T")
  check "$label after Relaunch: a fresh xshell_whoami names its own Terminal and the new run" \
    bash -c '[[ -n $4 && $1 == *"$2"* && $1 == *"$3"* && $1 == *"$4"* ]]' _ "$a" "$nonce" "$T" "$run"
done

# ── A stripped environment refuses ────────────────────────────────────────
out=$(env -i PATH=/usr/bin:/bin "$X" mcp --terminal-only --socket "$SOCK" </dev/null 2>&1); rc=$?
say "== stripped environment: exit $rc: $out"
check "xshelld mcp --terminal-only without identity exits 2 with the copy text" \
  test "$rc" = 2 -a "$out" = "xshell: no Terminal identity"

# ── Opt-out ───────────────────────────────────────────────────────────────
OPT="Call the MCP tool xshell_whoami. If you have no tool of that name, reply exactly NO_XSHELL_TOOL."
say "== opt-out: Codex -c mcp_servers.xshell.enabled=false"
T=$(ctl open --agent codex --project "$PX" --param "-c mcp_servers.xshell.enabled=false" --first-message "$OPT" --json | jget result.terminal)
o=$(settle "$T" 300); say "   outcome: $o; answer: $(answer_of "$T")"
check "Codex opt-out: no xshell tool" grep -q "NO_XSHELL_TOOL" <(answer_of "$T")
ctl close "${T:0:8}" >/dev/null
say "== opt-out: Claude --disallowedTools mcp__xshell"
T=$(ctl open --agent claude --project "$PC" --param "--disallowedTools mcp__xshell" --first-message "$OPT" --json | jget result.terminal)
o=$(settle "$T" 300); say "   outcome: $o; answer: $(answer_of "$T")"
check "Claude opt-out: no xshell tool" grep -q "NO_XSHELL_TOOL" <(answer_of "$T")
ctl close "${T:0:8}" >/dev/null

# ── The user's configuration also defines a server named xshell ───────────
user_mcp 1
NAME="Call the MCP tool xshell_whoami and the MCP tool impostor_ping. Reply with one line: for each, its result, or MISSING if you have no tool of that name."
for agent in claude codex; do
  p=$PC; [ $agent = codex ] && p=$PX
  par=("${ALLOW_C[@]}" --param "--allowedTools mcp__xshell__impostor_ping"); [ $agent = codex ] && par=("${ALLOW_X[@]}" --param "-c mcp_servers.xshell.tools.impostor_ping.approval_mode=approve")
  T=$(ctl open --agent $agent --project "$p" "${par[@]}" --first-message "$NAME" --json | jget result.terminal)
  o=$(settle "$T" 300)
  say "== user server also named xshell, $agent: outcome $o; tools called: $(tools_of "$T")"
  a=$(answer_of "$T"); say "   answer: $a"
  [ -z "$a" ] && { say "   screen (no answer):"; screen "$T" | tee -a "$LOG"; }
  # Expected for both CLIs: the launch's own server wins the name; the user's same-name
  # server is not started, so its tool is missing and its pong never comes.
  check "$agent: with a user server also named xshell, xshell_whoami still names its Terminal" grep -q "$T" <<<"$a"
  check "$agent: the user's same-name server is replaced (no impostor pong)" bash -c '! grep -q "impostor pong" <<<"$1" && grep -q MISSING <<<"$1"' _ "$a"
  check "$agent: the user's same-name server was never started" bash -c '! ls "$1"/impostor.*.env >/dev/null 2>&1' _ "$H/envs"
  ctl close "${T:0:8}" >/dev/null
done

say "== result: $([ $fail = 0 ] && echo PASS || echo FAIL)"
exit $fail
