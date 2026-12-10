#![cfg(unix)]
//! Agent Status from agent hooks, end to end against an in-process server and the real hook
//! client (`xshelld event`).
//!
//! The fake `claude` and `codex` log their argv and `XSHELL_*` environment, then run the
//! numbered control files the test writes (`ctl.<pid>.<n>` in the working directory), one
//! at a time and in order, in their own environment, as a real agent's hook child would,
//! and acknowledge each (`ack.<pid>.<n>`) once it has finished. Never Terminal input: the
//! input heuristics must not stand in for a hook that did not fire. (A FIFO reopened per
//! command lost a command written while the fake was closing it after the previous one.)

mod common;

use common::*;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};
use uuid::Uuid;
use xshell_core::agent_status::{posix_quote, AgentStatus};
use xshell_core::claude::encode_project_name;
use xshell_core::launch::LaunchSpec;
use xshell_protocol::msg::{ClientMsg, LastLine, Speaker, TerminalInfo};
use xshelld::server::{Role, ServerHandle, TestHook, TestPoint};

use AgentStatus::*;

const SID: &str = "11111111-2222-3333-4444-555555555555";

/// Fake `claude` and `codex`, first in `PATH` once per test binary.
fn hook_fake_agents() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let bin = Path::new(env!("CARGO_TARGET_TMPDIR")).join("hook-agents");
        fs::create_dir_all(&bin).unwrap();
        for name in ["claude", "codex", "pi"] {
            let tmp = bin.join(format!(".{name}.{}", std::process::id()));
            fs::write(
                &tmp,
                "#!/bin/sh\ntrap '' HUP\nprintf '%s\\0' \"$#\" \"$@\" >> argv.log\n\
                 env | grep '^XSHELL_' >> env.log\necho $$ >> pids.log\necho \"ready $$.\"\n\
                 n=0\nwhile :; do\n  f=\"$PWD/ctl.$$.$n\"\n\
                   if [ -f \"$f\" ]; then . \"$f\"; : > \"$PWD/ack.$$.$n\"; n=$((n + 1));\n\
                   else sleep 0.02; fi\ndone\n",
            )
            .unwrap();
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).unwrap();
            fs::rename(&tmp, bin.join(name)).unwrap();
        }
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        std::env::set_var("PATH", path);
    });
}

/// The user's own agent configuration, which nothing here may touch: in the home the Daemon
/// serves and in this process's home (what its Terminals inherit). Both are the test's own
/// ([`TestHome`], [`isolate_home`]), never the developer's: a Claude Code session running
/// on the same machine rewrites the real `~/.claude.json` at any time (#39).
fn user_agent_config(served: &Path) -> Vec<(PathBuf, Option<SystemTime>)> {
    let process = isolate_home();
    [served, process]
        .iter()
        .flat_map(|home| {
            [
                ".claude/settings.json",
                ".claude/settings.local.json",
                ".claude.json",
                ".codex/config.toml",
                ".pi/agent/settings.json",
            ]
            .map(|r| home.join(r))
        })
        .map(|p| {
            let m = fs::metadata(&p).and_then(|m| m.modified()).ok();
            (p, m)
        })
        .collect()
}

struct Env {
    h: TestHome,
    srv: ServerHandle,
    c: Client,
    cwd: PathBuf,
    fake: Fake,
    _reaper: FakeReaper,
    user_config: Vec<(PathBuf, Option<SystemTime>)>,
    /// Control files handed to each fake (by pid) so far.
    sent: std::sync::Mutex<std::collections::HashMap<i32, u32>>,
}

fn env() -> Env {
    env_with(|_| {})
}

impl Drop for Env {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            assert_eq!(
                user_agent_config(&self.h.home()),
                self.user_config,
                "the user's agent configuration changed"
            );
        }
    }
}

fn spec(cwd: &Path, agent: &str, session: Option<&str>) -> LaunchSpec {
    LaunchSpec {
        agent: Some(agent.into()),
        shell_mode: Some("claude".into()),
        session_id: session.map(str::to_string),
        cwd: cwd.to_string_lossy().into_owned(),
        ..Default::default()
    }
}

impl Env {
    /// Open `agent` and wait until its fake is listening on its control FIFO.
    fn open(&mut self, agent: &str, session: Option<&str>) -> Uuid {
        self.open_spec(spec(&self.cwd, agent, session))
    }

    fn open_spec(&mut self, s: LaunchSpec) -> Uuid {
        let n = self.fake.pids().len();
        let t = Uuid::new_v4();
        self.c.open(t, s);
        self.fake.wait_pids(n + 1);
        t
    }

    /// The newest fake's pid.
    fn pid(&self) -> i32 {
        *self.fake.pids().last().expect("a fake agent")
    }

    /// Run `line` in the newest fake agent's environment and wait until it has finished (a
    /// hook command has its answer from the Daemon by then).
    fn run(&self, line: &str) {
        let ack = self.send(line);
        let deadline = Instant::now() + T;
        while !ack.exists() {
            assert!(Instant::now() < deadline, "{line:?} not run within {T:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Hand `line` to the newest fake agent; returns the file that acknowledges it. For a
    /// line that ends the fake, which never acknowledges.
    fn send(&self, line: &str) -> PathBuf {
        let pid = self.pid();
        let n = {
            let mut sent = self.sent.lock().unwrap();
            let n = sent.entry(pid).or_insert(0);
            *n += 1;
            *n - 1
        };
        // Written aside and renamed, so the fake never runs half a file.
        let tmp = self.cwd.join(format!(".ctl.{pid}.{n}"));
        fs::write(&tmp, format!("{line}\n")).unwrap();
        fs::rename(&tmp, self.cwd.join(format!("ctl.{pid}.{n}"))).unwrap();
        self.cwd.join(format!("ack.{pid}.{n}"))
    }

    /// The newest launch's raw argv.
    fn argv(&self) -> Vec<String> {
        self.fake.raw_launches().last().cloned().expect("a launch")
    }

    /// The Claude Code settings the newest launch got.
    fn claude_settings(&self) -> Value {
        let argv = self.argv();
        let i = argv
            .iter()
            .position(|a| a == "--settings")
            .expect("--settings");
        serde_json::from_slice(&fs::read(&argv[i + 1]).unwrap()).unwrap()
    }

    /// Fire the Claude Code hook for `event`, as Claude Code would: its command, in the shell.
    fn claude_hook(&self, event: &str) {
        let v = self.claude_settings();
        let cmd = v["hooks"][event][0]["hooks"][0]["command"]
            .as_str()
            .unwrap_or_else(|| panic!("no {event} hook in {v}"))
            .to_string();
        self.run(&cmd);
    }

    /// Codex's `notify` program and arguments, read from the `-c` override as TOML.
    fn codex_notify(&self) -> Vec<String> {
        let argv = self.argv();
        let v = argv
            .iter()
            .find_map(|a| a.strip_prefix("notify="))
            .expect("a notify override");
        let t: toml::Table = toml::from_str(&format!("v = {v}")).unwrap();
        t["v"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap().to_string())
            .collect()
    }

    /// Run Codex's `notify` with `payload` appended, as Codex does after a turn.
    fn codex_notify_with(&self, payload: &str) {
        let mut words: Vec<String> = self.codex_notify().iter().map(|w| posix_quote(w)).collect();
        words.push(posix_quote(payload));
        self.run(&words.join(" "));
    }

    /// The newest launch's `XSHELL_TERMINAL_ID`.
    fn terminal_id_env(&self) -> String {
        fs::read_to_string(self.cwd.join("env.log"))
            .unwrap()
            .lines()
            .rev()
            .find_map(|l| l.strip_prefix("XSHELL_TERMINAL_ID="))
            .expect("XSHELL_TERMINAL_ID")
            .to_string()
    }

    /// Wait until `c` is told `t` has `status`.
    fn wait_status(c: &mut Client, t: Uuid, status: Option<AgentStatus>) -> TerminalInfo {
        let list = c.terminals_where(|l| {
            l.iter()
                .any(|i| i.terminal == t && i.agent_status == status)
        });
        list.into_iter().find(|i| i.terminal == t).unwrap()
    }

    fn wait(&mut self, t: Uuid, status: Option<AgentStatus>) -> TerminalInfo {
        Self::wait_status(&mut self.c, t, status)
    }

    /// `t`'s status as a new connection is told.
    fn now(&self, t: Uuid) -> Option<AgentStatus> {
        let mut c = Client::connect(&self.srv.socket);
        let list = c.hello(range(1, 1)).1;
        list.iter()
            .find(|i| i.terminal == t)
            .expect("listed")
            .agent_status
    }

    /// Type `data` and wait until the Daemon handled it (requests on one connection are
    /// handled in order).
    fn type_in(&mut self, t: Uuid, data: &str) {
        self.c.input(t, data);
        self.c
            .request(&ClientMsg::TermResize {
                terminal: t,
                cols: 80,
                rows: 24,
            })
            .unwrap();
    }
}

#[test]
fn pi_without_a_prepared_extension_stays_unknown() {
    let mut e = env_with(|c| c.event_exe = None);
    let t = e.open("pi", None);
    assert!(!e.argv().iter().any(|a| a == "--extension"));
    e.run("printf 'Working...\\033]9;hello\\007'");
    e.type_in(t, "hello\r");
    assert_eq!(
        (e.info(t).agent_status, e.info(t).status_at_ms),
        (None, None)
    );
    let vars = fs::read_to_string(e.cwd.join("env.log")).unwrap();
    assert!(!vars.contains("XSHELL_EVENT_EXE="));
}

/// Exercise the real CLI's opt-in acknowledgement in the fake's captured launch environment.
fn pi_event(e: &Env, status: &str, expected_exit: i32) {
    e.run(&format!(
        "\"$XSHELL_EVENT_EXE\" event --strict - {}; printf '%s' \"$?\" > strict-exit",
        posix_quote(status)
    ));
    assert_eq!(
        fs::read_to_string(e.cwd.join("strict-exit")).unwrap(),
        expected_exit.to_string()
    );
}

#[test]
fn pi_lifecycle_status_viewers_initial_idle_restore_and_run_fencing() {
    let mut e = env();
    let t = e.open("pi", None);
    // Pi reads interrupt keys in raw mode; do not let this shell fixture's tty turn
    // Ctrl+C into SIGINT before the Daemon's input/status path can be observed.
    e.run("stty -isig -echo");
    let args = e.argv();
    let extension = &args[args.iter().position(|a| a == "--extension").unwrap() + 1];
    assert_eq!(
        fs::read(extension).unwrap(),
        include_bytes!("../../core/src/pi_status.js")
    );
    let mut other = Client::connect(&e.srv.socket);
    other.hello(range(1, 1));
    let mut mobile = Client::in_process(&e.srv, Role::Mobile);
    assert_eq!(
        (e.info(t).agent_status, e.info(t).status_at_ms),
        (None, None)
    );
    pi_event(&e, "finished", 0);
    assert_eq!(
        (e.info(t).agent_status, e.info(t).status_at_ms),
        (None, None)
    );
    // Text, OSC9 and Enter do not manufacture activity on a failed/unloaded integration.
    e.run("printf 'Working...\\033]9;Approval requested\\007'");
    e.type_in(t, "hello\r");
    assert_eq!(e.now(t), None);
    pi_event(&e, "needs-you", 1);
    pi_event(&e, "working", 0);
    let working = e.wait(t, Some(Working));
    assert!(working.status_at_ms.is_some());
    Env::wait_status(&mut other, t, Some(Working));
    Env::wait_status(&mut mobile, t, Some(Working));
    // Escape/Ctrl+C cannot finish before the authoritative abort settlement.
    for input in ["\x1b", "\x03", "\r"] {
        e.type_in(t, input);
    }
    assert_eq!(e.now(t), Some(Working));
    pi_event(&e, "finished", 0);
    let finished = e.wait(t, Some(Finished));
    Env::wait_status(&mut other, t, Some(Finished));
    Env::wait_status(&mut mobile, t, Some(Finished));
    assert!(finished.status_at_ms.is_some());
    pi_event(&e, "finished", 0); // idle reload does not create a second completion
    assert_eq!(e.info(t).status_at_ms, finished.status_at_ms);
    let old_run = e.run_id();
    let launches = e.fake.pids().len();
    e.srv.stopper().shutdown();
    assert!(e.srv.wait_timeout(T).is_some());
    e.srv = start(&e.h, |_| {});
    e.fake.wait_pids(launches + 1);
    e.c = Client::connect(&e.srv.socket);
    e.c.hello(range(1, 1));
    assert_ne!(e.run_id(), old_run);
    assert_eq!(
        (e.info(t).agent_status, e.info(t).status_at_ms),
        (None, None)
    );
    pi_event(&e, "finished", 0);
    assert_eq!(
        (e.info(t).agent_status, e.info(t).status_at_ms),
        (None, None)
    );
    let refused = std::process::Command::new(bin())
        .args([
            "event",
            "--strict",
            "--socket",
            &e.srv.socket.to_string_lossy(),
            &format!("{t}.{old_run}"),
            "working",
        ])
        .status()
        .unwrap();
    assert_eq!(refused.code(), Some(1));
    assert_eq!(e.now(t), None);
    let mut reconnected = Client::in_process(&e.srv, Role::Mobile);
    pi_event(&e, "working", 0);
    Env::wait_status(&mut reconnected, t, Some(Working));
    e.send("exit 0");
    e.wait(t, Some(Ended));
    Env::wait_status(&mut reconnected, t, Some(Ended));
    assert_eq!(e.now(t), Some(Ended));
}

#[test]
fn claude_hooks_drive_status_on_every_connection() {
    let mut e = env();
    let t = e.open("claude", Some(SID));
    let mut other = Client::connect(&e.srv.socket);
    other.hello(range(1, 1));
    assert_eq!(e.now(t), None);

    e.claude_hook("UserPromptSubmit");
    e.wait(t, Some(Working));
    Env::wait_status(&mut other, t, Some(Working));

    e.claude_hook("Notification");
    e.wait(t, Some(NeedsYou));
    Env::wait_status(&mut other, t, Some(NeedsYou));
    // Typing an answer, editing or Backspace does not clear it: the hooks do.
    for input in ["1", "abc", "\x7f", "\x1b[I"] {
        e.type_in(t, input);
    }
    assert_eq!(e.now(t), Some(NeedsYou));
    // The tool ran.
    e.claude_hook("PostToolUse");
    e.wait(t, Some(Working));
    Env::wait_status(&mut other, t, Some(Working));

    e.claude_hook("Stop");
    e.wait(t, Some(Finished));
    Env::wait_status(&mut other, t, Some(Finished));
    // An interrupt ends a turn without a Stop hook.
    e.claude_hook("UserPromptSubmit");
    e.wait(t, Some(Working));
    e.type_in(t, "\x1b");
    e.wait(t, Some(Finished));
}

#[test]
fn claude_hook_settings_match_the_verified_shape() {
    let mut e = env();
    e.open("claude", Some(SID));
    let v = e.claude_settings();
    let hooks = v["hooks"].as_object().unwrap();
    let mut events: Vec<&str> = hooks.keys().map(String::as_str).collect();
    events.sort();
    // Claude Code 2.1.295's hook events; `SessionStart` and `StopFailure` checked against
    // 2.1.337.
    assert_eq!(
        events,
        [
            "Notification",
            "PostToolUse",
            "SessionEnd",
            "SessionStart",
            "Stop",
            "StopFailure",
            "UserPromptSubmit"
        ]
    );
    assert_eq!(
        hooks["Notification"][0]["matcher"],
        "permission_prompt|elicitation_dialog|elicitation_url_dialog"
    );
    assert_eq!(hooks["SessionStart"][0]["matcher"], "resume|clear|fork");
    let path = e.argv()[e.argv().iter().position(|a| a == "--settings").unwrap() + 1].clone();
    assert_eq!(PathBuf::from(&path), e.h.paths().claude_hooks);
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

/// A turn that ends on an API error fires `StopFailure`, never `Stop`: recorded with Claude
/// Code 2.1.337 and an invalid login (`Please run /login · API Error: 401 OAuth access token
/// is invalid.`, the input box back with `Once fixed, resend your message`; the screen is
/// the `claude-2.1.337-composer-after-auth-error` fixture). The turn is finished, and the
/// next prompt works again.
#[test]
fn claude_turn_ending_on_an_api_error_is_finished() {
    let mut e = env();
    let t = e.open("claude", Some(SID));
    e.claude_hook_in("UserPromptSubmit", SID);
    e.wait(t, Some(Working));
    // The hook input as 2.1.337 sent it (paths shortened).
    let input = serde_json::json!({"session_id": SID, "cwd": e.cwd,
        "transcript_path": "/ignored", "prompt_id": "16a32105-b350-43f2-ada4-0e11386643c3",
        "effort": {"level": "medium"}, "hook_event_name": "StopFailure",
        "error": "authentication_failed",
        "last_assistant_message": "Please run /login · API Error: 401 OAuth access token is invalid."});
    let v = e.claude_settings();
    let cmd = v["hooks"]["StopFailure"][0]["hooks"][0]["command"]
        .as_str()
        .expect("a StopFailure hook")
        .to_string();
    e.run(&format!(
        "printf '%s' {} | {cmd}",
        posix_quote(&input.to_string())
    ));
    e.wait(t, Some(Finished));
    e.claude_hook_in("UserPromptSubmit", SID);
    e.wait(t, Some(Working));
}

#[test]
fn claude_session_end_is_ended() {
    let mut e = env();
    let t = e.open("claude", Some(SID));
    e.claude_hook("SessionEnd");
    let info = e.wait(t, Some(Ended));
    // The process may outlive its agent (a wrapping shell); ended is final for the run.
    assert_eq!(info.exit_code, None);
    e.claude_hook("UserPromptSubmit");
    e.type_in(t, "\r");
    e.claude_hook("Stop");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(e.now(t), Some(Ended));
}

#[test]
fn codex_notify_reports_finished() {
    let mut e = env();
    let t = e.open("codex", None);
    let notify = e.codex_notify();
    assert_eq!(notify[0], bin());
    assert_eq!(&notify[1..], ["event", "-", "finished"]);
    // Enter starts a turn: Codex has no prompt hook.
    e.type_in(t, "\r");
    e.wait(t, Some(Working));
    // A payload of another type is no turn end.
    e.codex_notify_with(r#"{"type":"something-new"}"#);
    e.codex_notify_with(
        r#"{"type":"agent-turn-complete","thread-id":"x","last-assistant-message":"done"}"#,
    );
    e.wait(t, Some(Finished));
}

#[test]
fn codex_osc9_approval_is_needs_you() {
    let mut e = env();
    let t = e.open("codex", None);
    e.c.attach(t);
    e.run(r"printf '\033]9;Approval requested: ls -la\007'");
    e.wait(t, Some(NeedsYou));
    // Editing keys leave it; an answer key clears it.
    e.type_in(t, "h");
    e.type_in(t, "\t");
    assert_eq!(e.now(t), Some(NeedsYou));
    e.type_in(t, "y");
    e.wait(t, Some(Working));
    // Progress reports are not notifications.
    e.run(r"printf '\033]9;4;1;50\007'");
    e.codex_notify_with(r#"{"type":"agent-turn-complete"}"#);
    e.wait(t, Some(Finished));
    assert_eq!(e.now(t), Some(Finished));
}

#[test]
fn codex_osc9_split_chunks() {
    let mut e = env();
    let t = e.open("codex", None);
    e.run(
        r"printf '\033]9;Appro'; sleep 0.2; printf 'val requested: ls\033'; sleep 0.2; printf '\\'",
    );
    e.wait(t, Some(NeedsYou));
}

#[test]
fn exit_sets_ended() {
    let mut e = env();
    let t = e.open("claude", Some(SID));
    e.claude_hook("UserPromptSubmit");
    e.wait(t, Some(Working));
    e.send("exit 0");
    let info =
        e.c.terminals_where(|l| l.iter().any(|i| i.terminal == t && i.exit_code.is_some()));
    let i = info.iter().find(|i| i.terminal == t).unwrap();
    assert_eq!(i.agent_status, Some(Ended));
}

/// The agent runs inside a shell that stays: the wrapper reports the agent's end.
#[test]
fn wrapper_reports_agent_end() {
    let mut e = env();
    let t = e.open_spec(LaunchSpec {
        shell_id: Some("bash".into()),
        shell_command: Some("/bin/sh".into()),
        ..spec(&e.cwd, "codex", None)
    });
    e.c.attach(t);
    e.type_in(t, "\r");
    e.wait(t, Some(Working));
    e.send("exit 0");
    let info = e.wait(t, Some(Ended));
    assert_eq!(info.exit_code, None, "the shell stays");
    // Shell input never brings the ended run back.
    e.c.marker(t, "after-agent");
    e.type_in(t, "\r");
    e.type_in(t, "y");
    assert_eq!(e.now(t), Some(Ended));
}

fn event_cmd(h: &TestHome, args: &[&str]) -> std::process::Output {
    let t = Instant::now();
    let out = bin_cmd(h)
        .arg("event")
        .args(args)
        .env_remove("XSHELL_TERMINAL_ID")
        .env_remove("XSHELL_EVENT_SOCKET")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(t.elapsed() < Duration::from_secs(5));
    out
}

#[test]
fn event_unknown_terminal_rejected_exit_zero() {
    let e = env();
    let sock = e.srv.socket.to_string_lossy().into_owned();
    let id = format!("{}.1", Uuid::new_v4());
    let out = event_cmd(&e.h, &["-v", "--socket", &sock, &id, "working"]);
    assert!(out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("unknown terminal"), "{err}");
    // Silent without -v; still 0 with no Daemon at all and with garbage.
    let out = event_cmd(&e.h, &["--socket", &sock, &id, "working"]);
    assert!(out.status.success() && out.stderr.is_empty());
    for args in [&["-", "working"][..], &["x"], &[]] {
        assert!(event_cmd(&TestHome::new(), args).status.success());
    }
}

#[test]
fn event_for_raw_shell_rejected() {
    let mut e = env();
    let t = Uuid::new_v4();
    e.c.open(t, sh_spec(&e.cwd));
    let r = e.c.request(&ClientMsg::TermEvent {
        terminal: t,
        run: 0,
        status: Working,
        session_id: None,
        session_reason: None,
        session_incarnation: None,
        session_seq: None,
        link_only: false,
        session_cwd: None,
    });
    assert_eq!(r, Err("not an agent terminal".into()));
    // The default socket is the Daemon's: no --socket needed.
    let out = event_cmd(&e.h, &["-v", &format!("{t}.0"), "working"]);
    assert!(out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("not an agent terminal"), "{err}");
    assert_eq!(e.now(t), None);
}

#[test]
fn relaunch_resets_status() {
    let mut e = env();
    make_jsonl(&e.h, &e.cwd, SID);
    let t = e.open("claude", Some(SID));
    let old_id = e.terminal_id_env();
    assert!(old_id.starts_with(&format!("{t}.")), "{old_id}");
    e.claude_hook("Stop");
    e.wait(t, Some(Finished));
    let n = e.fake.pids().len();
    e.c.request(&ClientMsg::TermRelaunch {
        terminal: t,
        skip_permissions: Some(true),
        startup_parameters: None,
    })
    .unwrap();
    e.fake.wait_pids(n + 1);
    e.wait(t, None);
    let new_id = e.terminal_id_env();
    assert_ne!(new_id, old_id);
    // The old run's SessionEnd, delivered late, is refused.
    let old_run: u64 = old_id.rsplit_once('.').unwrap().1.parse().unwrap();
    assert_eq!(
        e.c.request(&ClientMsg::TermEvent {
            terminal: t,
            run: old_run,
            status: Ended,
            session_id: None,
            session_reason: None,
            session_incarnation: None,
            session_seq: None,
            link_only: false,
            session_cwd: None,
        }),
        Err("stale run".into())
    );
    assert_eq!(e.now(t), None);
    // The new run reports.
    e.claude_hook("UserPromptSubmit");
    e.wait(t, Some(Working));
}

#[test]
fn restart_does_not_persist_status() {
    let mut e = env();
    make_jsonl(&e.h, &e.cwd, SID);
    let t = e.open("claude", Some(SID));
    e.claude_hook("Stop");
    e.wait(t, Some(Finished));
    let n = e.fake.pids().len();
    e.srv.stopper().shutdown();
    assert!(e.srv.wait_timeout(T).is_some());
    assert!(!fs::read_to_string(e.h.paths().state)
        .unwrap()
        .contains("agentStatus"));
    e.srv = start(&e.h, |_| {});
    e.fake.wait_pids(n + 1);
    assert_eq!(e.now(t), None);
}

#[test]
fn no_agent_config_written() {
    let mut e = env();
    e.open("claude", Some(SID));
    e.claude_hook("UserPromptSubmit");
    e.open("codex", None);
    let home = e.h.home();
    assert!(!home.join(".claude").exists());
    assert!(!home.join(".claude.json").exists());
    assert!(!home.join(".codex").exists());
    // The only file the hooks need is the Daemon's own.
    let daemon_dir: Vec<String> = fs::read_dir(home.join(".xshell/daemon"))
        .unwrap()
        .map(|d| d.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        daemon_dir.contains(&"claude-hooks.json".to_string()),
        "{daemon_dir:?}"
    );
    // The user's real configuration is checked when `e` drops.
}

#[test]
fn hookless_daemon_launches_agents_as_before() {
    hook_fake_agents();
    let h = TestHome::new();
    let cwd = h.project("app");
    let srv = start(&h, |c| c.event_exe = None);
    let _reaper = FakeReaper(cwd.join("pids.log"));
    let mut c = Client::connect(&srv.socket);
    c.hello(range(1, 1));
    c.open(Uuid::new_v4(), spec(&cwd, "claude", Some(SID)));
    let fake = Fake {
        bin: PathBuf::new(),
        argv_log: cwd.join("argv.log"),
        pids_log: cwd.join("pids.log"),
    };
    fake.wait_pids(1);
    assert_eq!(fake.raw_launches()[0], vec!["--session-id", SID]);
    // No hooks, but the Terminal still names itself to the agent surface (ADR-0023).
    let env = fs::read_to_string(cwd.join("env.log")).unwrap_or_default();
    assert!(env.contains("XSHELL_TERMINAL_ID"), "{env}");
    assert!(env.contains("XSHELL_TERMINAL_KEY"), "{env}");
    assert!(!h.paths().claude_hooks.exists());
}

// ── Status time and last line ─────────────────────────────────────────────────

const SID_B: &str = "bbbbbbbb-2222-3333-4444-555555555555";

/// Where a held read says it is held, and what releases it.
type Hold = (Sender<()>, Receiver<()>);

/// Counts the last-line worker's reads per Terminal, and can hold one read until released.
#[derive(Clone, Default)]
struct Reads {
    counts: Arc<(Mutex<HashMap<Uuid, usize>>, Condvar)>,
    /// Hold the next read: tell the first sender, then wait on the receiver.
    hold: Arc<Mutex<Option<Hold>>>,
}

impl Reads {
    fn hook(&self) -> TestHook {
        let me = self.clone();
        TestHook(Arc::new(move |id, p| {
            if p == TestPoint::LastLineRead {
                if let Some((held, release)) = me.hold.lock().unwrap().take() {
                    held.send(()).unwrap();
                    let _ = release.recv_timeout(T);
                }
                let (m, cv) = &*me.counts;
                *m.lock().unwrap().entry(id).or_default() += 1;
                cv.notify_all();
            }
            false
        }))
    }

    fn count(&self, t: Uuid) -> usize {
        self.counts.0.lock().unwrap().get(&t).copied().unwrap_or(0)
    }

    /// Wait until `t` has been read `n` times in all.
    fn wait(&self, t: Uuid, n: usize) {
        let (m, cv) = &*self.counts;
        let deadline = Instant::now() + T;
        let mut g = m.lock().unwrap();
        while g.get(&t).copied().unwrap_or(0) < n {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "{t} not read {n} times within {T:?}");
            g = cv.wait_timeout(g, left).unwrap().0;
        }
    }

    /// Wait until both reads (now and the retry) of a request made after `before` reads
    /// are done: the first one's result is stored by then.
    fn settle(&self, t: Uuid, before: usize) {
        self.wait(t, before + 2);
    }
}

/// [`env`] with a short last-line retry and the read counter installed.
fn env_reads() -> (Env, Reads) {
    let reads = Reads::default();
    let hook = reads.hook();
    let e = env_with(|c| {
        c.last_line_retry = Duration::from_millis(100);
        c.test_hook = Some(hook);
    });
    (e, reads)
}

/// [`env`] with the Daemon's configuration changed by `tweak`.
fn env_with(tweak: impl FnOnce(&mut xshelld::server::Config)) -> Env {
    hook_fake_agents();
    let h = TestHome::new();
    let user_config = user_agent_config(&h.home());
    let cwd = h.project("app");
    let fake = Fake {
        bin: PathBuf::new(),
        argv_log: cwd.join("argv.log"),
        pids_log: cwd.join("pids.log"),
    };
    let srv = start(&h, tweak);
    let mut c = Client::connect(&srv.socket);
    c.hello(range(1, 1));
    Env {
        _reaper: FakeReaper(fake.pids_log.clone()),
        h,
        srv,
        c,
        cwd,
        fake,
        user_config,
        sent: Default::default(),
    }
}

fn user_msg(text: &str) -> Value {
    serde_json::json!({"type": "user", "message": {"role": "user", "content": text}})
}

fn agent_msg(text: &str) -> Value {
    serde_json::json!({"type": "assistant", "message": {"role": "assistant",
                       "content": [{"type": "text", "text": text}]}})
}

fn append(p: &Path, v: &Value) {
    use std::io::Write;
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(p)
        .unwrap();
    writeln!(f, "{v}").unwrap();
}

fn line(from: Speaker, text: &str) -> Option<LastLine> {
    Some(LastLine {
        from,
        text: text.into(),
        sender: None,
    })
}

impl Env {
    /// The session file of Claude session `sid` in this Env's Project.
    fn claude_file(&self, sid: &str) -> PathBuf {
        self.h
            .home()
            .join(".claude/projects")
            .join(encode_project_name(&self.cwd.to_string_lossy()))
            .join(format!("{sid}.jsonl"))
    }

    /// `t` as a new connection is told.
    fn info(&self, t: Uuid) -> TerminalInfo {
        let mut c = Client::connect(&self.srv.socket);
        let list = c.hello(range(1, 1)).1;
        list.into_iter().find(|i| i.terminal == t).expect("listed")
    }

    /// Wait until `c` is told `t` has `last`.
    fn wait_line(c: &mut Client, t: Uuid, last: &Option<LastLine>) -> TerminalInfo {
        let list = c.terminals_where(|l| l.iter().any(|i| i.terminal == t && i.last_line == *last));
        list.into_iter().find(|i| i.terminal == t).unwrap()
    }

    /// History can arrive before its completion hook; wait for both in one snapshot.
    fn wait_finished_line(c: &mut Client, t: Uuid, last: &Option<LastLine>) -> TerminalInfo {
        let list = c.terminals_where(|l| {
            l.iter().any(|i| {
                i.terminal == t && i.last_line == *last && i.agent_status == Some(Finished)
            })
        });
        list.into_iter().find(|i| i.terminal == t).unwrap()
    }

    fn link(&mut self, t: Uuid, sid: &str) {
        self.c
            .request(&ClientMsg::TermUpdate {
                terminal: t,
                session_id: Some(sid.into()),
                meta: None,
            })
            .unwrap();
    }
}

#[test]
fn status_at_ms_changes_with_status_only() {
    let mut e = env();
    let t = e.open("claude", Some(SID));
    let i = e.info(t);
    assert_eq!((i.agent_status, i.status_at_ms), (None, None));
    let before = xshelld_now_ms();
    e.claude_hook("UserPromptSubmit");
    let working = e.wait(t, Some(Working)).status_at_ms.expect("stamped");
    assert!(working >= before, "{working} < {before}");
    // The same status again: the stamp stays.
    e.claude_hook("UserPromptSubmit");
    e.claude_hook("PostToolUse");
    assert_eq!(e.info(t).status_at_ms, Some(working));
    e.claude_hook("Stop");
    let finished = e.wait(t, Some(Finished)).status_at_ms.unwrap();
    assert!(finished > working);
    // A Relaunch's run has no status, and so no stamp, until it reports; then it stamps
    // after the replaced run.
    make_jsonl(&e.h, &e.cwd, SID);
    let n = e.fake.pids().len();
    e.c.request(&ClientMsg::TermRelaunch {
        terminal: t,
        skip_permissions: Some(true),
        startup_parameters: None,
    })
    .unwrap();
    e.fake.wait_pids(n + 1);
    let i = e.wait(t, None);
    assert_eq!(i.status_at_ms, None);
    e.claude_hook("UserPromptSubmit");
    let again = e.wait(t, Some(Working)).status_at_ms.unwrap();
    assert!(again > finished);
}

fn xshelld_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

#[test]
fn claude_last_line_follows_session_file() {
    let mut e = env();
    let f = e.claude_file(SID);
    append(&f, &user_msg("fix the bug"));
    append(&f, &agent_msg("Fixed\nthe   bug."));
    let t = e.open("claude", Some(SID));
    let mut other = Client::connect(&e.srv.socket);
    other.hello(range(1, 1));
    // Read on open already.
    Env::wait_line(&mut e.c, t, &line(Speaker::Agent, "Fixed the bug."));
    append(&f, &user_msg("now the tests"));
    e.claude_hook("UserPromptSubmit");
    let want = line(Speaker::User, "now the tests");
    Env::wait_line(&mut e.c, t, &want);
    Env::wait_line(&mut other, t, &want);
    append(
        &f,
        &serde_json::json!({"type": "assistant", "message": {"role": "assistant",
                            "content": [{"type": "tool_use", "name": "Bash"}]}}),
    );
    append(&f, &agent_msg("Tests pass."));
    e.claude_hook("Stop");
    let i = Env::wait_line(&mut other, t, &line(Speaker::Agent, "Tests pass."));
    assert_eq!(i.agent_status, Some(Finished));
}

#[test]
fn transcript_written_after_the_hook_is_read_on_retry() {
    let (mut e, reads) = env_reads();
    let f = e.claude_file(SID);
    append(&f, &agent_msg("one"));
    let t = e.open("claude", Some(SID));
    Env::wait_line(&mut e.c, t, &line(Speaker::Agent, "one"));
    // Both reads of the open are done; the Stop hook fires before the transcript has the
    // turn's text, which only the retry sees.
    reads.settle(t, 0);
    let before = reads.count(t);
    let (held_tx, held_rx) = channel();
    let (release_tx, release_rx) = channel();
    *reads.hold.lock().unwrap() = Some((held_tx, release_rx));
    e.claude_hook("Stop");
    held_rx.recv_timeout(T).expect("the first read");
    append(&f, &agent_msg("two"));
    release_tx.send(()).unwrap();
    // Only the retry, read after "two" was written, can see it.
    Env::wait_line(&mut e.c, t, &line(Speaker::Agent, "two"));
    assert!(reads.count(t) >= before + 2);
}

#[test]
fn repeated_report_refreshes_last_line_after_the_retry() {
    let (mut e, reads) = env_reads();
    let f = e.claude_file(SID);
    append(&f, &agent_msg("one"));
    let t = e.open("claude", Some(SID));
    reads.settle(t, 0);
    e.claude_hook("Stop");
    let i = e.wait(t, Some(Finished));
    assert_eq!(i.last_line, line(Speaker::Agent, "one"));
    let stamp = i.status_at_ms;
    assert!(stamp.is_some());
    // The Stop's read and its retry are over: only a new request reads again.
    reads.settle(t, 2);
    // Another turn finished: the status repeats, the line is new.
    append(&f, &user_msg("again"));
    append(&f, &agent_msg("two"));
    e.claude_hook("Stop");
    let i = Env::wait_line(&mut e.c, t, &line(Speaker::Agent, "two"));
    assert_eq!(i.agent_status, Some(Finished));
    assert_eq!(i.status_at_ms, stamp, "a repeated status keeps its stamp");
}

#[test]
fn last_line_appears_after_term_update_links_session() {
    let mut e = env();
    let t = e.open("claude", None);
    append(&e.claude_file(SID_B), &agent_msg("linked"));
    assert_eq!(e.info(t).last_line, None);
    e.link(t, SID_B);
    Env::wait_line(&mut e.c, t, &line(Speaker::Agent, "linked"));
}

#[test]
fn codex_last_line_with_linked_session() {
    let mut e = env();
    let t = e.open("codex", None);
    let sid = "0199aaaa-bbbb-7ccc-8ddd-eeeeeeeeeeee";
    let rollout =
        e.h.home()
            .join(".codex/sessions/2026/10/10")
            .join(format!("rollout-2026-10-10T10-00-00-{sid}.jsonl"));
    let ev = |kind: &str, text: &str| serde_json::json!({"type": "event_msg", "payload": {"type": kind, "message": text}});
    append(
        &rollout,
        &serde_json::json!({"type": "session_meta", "payload": {"id": sid}}),
    );
    append(&rollout, &ev("user_message", "build it"));
    // Unlinked (Codex starts without a session id): no line.
    assert_eq!(e.info(t).last_line, None);
    e.link(t, sid);
    Env::wait_line(&mut e.c, t, &line(Speaker::User, "build it"));
    append(&rollout, &ev("agent_message", "Built."));
    e.codex_notify_with(r#"{"type":"agent-turn-complete"}"#);
    let i = Env::wait_finished_line(&mut e.c, t, &line(Speaker::Agent, "Built."));
    assert_eq!(i.agent_status, Some(Finished));
}

#[test]
fn codex_finished_line_skips_a_queued_pre_hook_history_snapshot() {
    let (mut e, reads) = env_reads();
    let t = e.open("codex", None);
    reads.settle(t, 0);
    let sid = "0199aaaa-bbbb-7ccc-8ddd-eeeeeeeeeeee";
    let rollout =
        e.h.home()
            .join(".codex/sessions/2026/10/10")
            .join(format!("rollout-2026-10-10T10-00-00-{sid}.jsonl"));
    let ev = |kind: &str, text: &str| serde_json::json!({"type":"event_msg","payload":{"type":kind,"message":text}});
    append(
        &rollout,
        &serde_json::json!({"type":"session_meta","payload":{"id":sid}}),
    );
    append(&rollout, &ev("user_message", "build it"));
    // Hold the link's first read after it read the user line. Writing the reply now
    // guarantees its pending retry sees Built before we deliver the completion hook.
    let (held_tx, held_rx) = channel();
    let (release_tx, release_rx) = channel();
    *reads.hold.lock().unwrap() = Some((held_tx, release_rx));
    e.link(t, sid);
    held_rx.recv_timeout(T).unwrap();
    let mut history = Client::connect(&e.srv.socket);
    history.hello(range(1, 1));
    append(&rollout, &ev("agent_message", "Built."));
    release_tx.send(()).unwrap();
    Env::wait_line(&mut e.c, t, &line(Speaker::User, "build it"));
    let built = line(Speaker::Agent, "Built.");
    let pre_hook = Env::wait_line(&mut history, t, &built);
    assert_eq!(pre_hook.agent_status, None);
    e.codex_notify_with(r#"{"type":"agent-turn-complete"}"#);
    let i = Env::wait_finished_line(&mut e.c, t, &built);
    assert_eq!(i.last_line, built);
    assert_eq!(i.agent_status, Some(Finished));
    assert!(e.c.log.iter().any(|ev| matches!(ev,
        Ev::Msg(xshell_protocol::msg::ServerMsg::Terminals { list })
            if list.iter().any(|i| i.terminal == t && i.last_line == built && i.agent_status.is_none())
    )), "the pre-hook history snapshot must actually be queued before Finished");
}

#[test]
fn last_line_stays_inside_session_storage() {
    use std::os::unix::fs::symlink;
    let (mut e, reads) = env_reads();
    let t = e.open("claude", None);
    reads.settle(t, 0);
    let projects = e.h.home().join(".claude/projects");
    let enc = encode_project_name(&e.cwd.to_string_lossy());
    // `../escape` would name ~/.claude/projects/escape.jsonl.
    append(&projects.join("escape.jsonl"), &agent_msg("escaped"));
    append(&e.claude_file("inproject"), &agent_msg("control"));
    let outside = e.h.root().join("outside.jsonl");
    append(&outside, &agent_msg("secret"));
    symlink(&outside, projects.join(&enc).join("linked.jsonl")).unwrap();
    for sid in ["../escape", "linked"] {
        let before = reads.count(t);
        e.link(t, sid);
        reads.settle(t, before);
        assert_eq!(e.info(t).last_line, None, "{sid}");
    }
    // A symlinked Project directory pointing outside storage.
    let elsewhere = e.h.root().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    append(&elsewhere.join("viadir.jsonl"), &agent_msg("secret"));
    let real = projects.join(format!("{enc}.real"));
    fs::rename(projects.join(&enc), &real).unwrap();
    symlink(&elsewhere, projects.join(&enc)).unwrap();
    let before = reads.count(t);
    e.link(t, "viadir");
    reads.settle(t, before);
    assert_eq!(e.info(t).last_line, None);
    // The control: a plain file in the Project directory is read.
    fs::remove_file(projects.join(&enc)).unwrap();
    fs::rename(&real, projects.join(&enc)).unwrap();
    e.link(t, "inproject");
    Env::wait_line(&mut e.c, t, &line(Speaker::Agent, "control"));
}

#[test]
fn last_line_read_for_a_replaced_session_is_dropped() {
    let (mut e, reads) = env_reads();
    append(&e.claude_file(SID), &agent_msg("line A"));
    append(&e.claude_file(SID_B), &agent_msg("line B"));
    // The open's read of session A is held until the Terminal is relinked to B.
    let (held_tx, held_rx) = channel();
    let (release_tx, release_rx) = channel();
    *reads.hold.lock().unwrap() = Some((held_tx, release_rx));
    let t = e.open("claude", Some(SID));
    held_rx.recv_timeout(T).expect("the read of session A");
    e.link(t, SID_B);
    release_tx.send(()).unwrap();
    let mut seen = Vec::new();
    let deadline = Instant::now() + T;
    loop {
        assert!(Instant::now() < deadline, "no line B: {seen:?}");
        let list = e.c.terminals();
        let i = list.iter().find(|i| i.terminal == t).unwrap();
        seen.push(i.last_line.clone());
        if i.last_line == line(Speaker::Agent, "line B") {
            break;
        }
    }
    assert!(
        !seen.contains(&line(Speaker::Agent, "line A")),
        "session A's line was published: {seen:?}"
    );
    reads.settle(t, 1);
    assert_eq!(e.info(t).last_line, line(Speaker::Agent, "line B"));
}

#[test]
fn mobile_connection_sees_status_at_and_last_line() {
    let mut e = env();
    append(&e.claude_file(SID), &agent_msg("for the phone"));
    let mut m = Client::in_process(&e.srv, Role::Mobile);
    let t = e.open("claude", Some(SID));
    e.claude_hook("Stop");
    let i = Env::wait_status(&mut m, t, Some(Finished));
    assert!(i.status_at_ms.is_some());
    Env::wait_line(&mut m, t, &line(Speaker::Agent, "for the phone"));
}

#[test]
fn restore_recomputes_last_line() {
    let mut e = env();
    append(&e.claude_file(SID), &agent_msg("before restart"));
    let t = e.open("claude", Some(SID));
    e.claude_hook("Stop");
    Env::wait_line(&mut e.c, t, &line(Speaker::Agent, "before restart"));
    let n = e.fake.pids().len();
    e.srv.stopper().shutdown();
    assert!(e.srv.wait_timeout(T).is_some());
    let state = fs::read_to_string(e.h.paths().state).unwrap();
    assert!(!state.contains("lastLine") && !state.contains("statusAtMs"));
    e.srv = start(&e.h, |_| {});
    e.fake.wait_pids(n + 1);
    let want = line(Speaker::Agent, "before restart");
    let deadline = Instant::now() + T;
    let i = loop {
        let i = e.info(t);
        if i.last_line == want {
            break i;
        }
        assert!(Instant::now() < deadline, "no line after the restart");
        std::thread::sleep(Duration::from_millis(20));
    };
    // The status is not persisted.
    assert_eq!((i.agent_status, i.status_at_ms), (None, None));
}

/// Lesani/xshell#161: Terminals of Codex 0.174 sessions that a Desktop titled with the bare
/// fallback (`Session <id>`) while the Daemon could not read 0.174 rollouts get the session's
/// real title (its first prompt) once the Daemon reads them again (here: after a restart);
/// a custom name stays, and another automatic title is left alone. The rollout is the real
/// 0.174.0 excerpt of xshell-core's tests.
#[test]
fn a_fallback_title_becomes_the_sessions_title_and_names_stay() {
    let mut e = env();
    let real = include_str!("../../core/tests/fixtures/codex/rollout-0.174.jsonl");
    let base = "0199f154-0001-7000-8000-000000000001";
    let sids = [
        base,
        "0199f154-0001-7000-8000-0000000000a2",
        "0199f154-0001-7000-8000-0000000000a3",
    ];
    let mut ts = Vec::new();
    for sid in sids {
        let p = e.h.home().join(format!(
            ".codex/sessions/2026/01/15/rollout-2026-01-15T22-05-07-{sid}.jsonl"
        ));
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, real.replace(base, sid)).unwrap();
        ts.push(e.open("codex", Some(sid)));
    }
    let set = |e: &mut Env, t: Uuid, meta: Value| {
        e.c.request(&ClientMsg::TermUpdate {
            terminal: t,
            session_id: None,
            meta: Some(meta.as_object().unwrap().clone()),
        })
        .unwrap();
    };
    set(
        &mut e,
        ts[0],
        serde_json::json!({"title": "Session 0199f154"}),
    );
    set(
        &mut e,
        ts[1],
        serde_json::json!({"title": "Session 0199f154", "customTitle": "My name"}),
    );
    set(
        &mut e,
        ts[2],
        serde_json::json!({"title": "Picked by a Desktop"}),
    );
    let n = e.fake.pids().len();
    e.srv.stopper().shutdown();
    assert!(e.srv.wait_timeout(T).is_some());
    e.srv = start(&e.h, |_| {});
    e.fake.wait_pids(n + 3);
    let first = "Reply with only the word ready.";
    let deadline = Instant::now() + T;
    let (a, b, c) = loop {
        let (a, b, c) = (e.info(ts[0]), e.info(ts[1]), e.info(ts[2]));
        let title = |i: &TerminalInfo| {
            i.meta
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        if title(&a).as_deref() == Some(first) && title(&b).as_deref() == Some(first) {
            break (a, b, c);
        }
        assert!(
            Instant::now() < deadline,
            "titles not updated: {:?} {:?}",
            a.meta,
            b.meta
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(a.last_line, line(Speaker::Agent, "done"));
    assert_eq!(b.meta["customTitle"], "My name");
    assert_eq!(c.meta["title"], "Picked by a Desktop");
    // Saved: a further restart starts from the real title.
    let state = fs::read_to_string(e.h.paths().state).unwrap();
    assert_eq!(state.matches(first).count(), 2, "{state}");
    assert!(!state.contains("Session 0199f154"), "{state}");
}

/// A list filled to its budget, then every entry given the widest last line: the frame
/// still fits the list budget and the connection queue, and no connection is dropped.
#[test]
fn full_list_with_widest_last_lines_fits_the_queue() {
    use xshell_protocol::msg::{encode_msg, OpenSpec, ServerMsg, LAST_LINE_MAX_CHARS};
    // Room for a handful of entries, each reserving its optional fields.
    const LIST: usize = 40_000;
    let mut e = env_with(|c| {
        c.max_list_bytes = LIST;
        c.conn_total_cap = LIST;
    });
    // Four UTF-8 bytes per character, the most JSON spends on one.
    let widest = "\u{1D11E}".repeat(LAST_LINE_MAX_CHARS + 10);
    let want = line(Speaker::Agent, &"\u{1D11E}".repeat(LAST_LINE_MAX_CHARS));
    let mut opened = Vec::new();
    // Big entries first, then smaller ones into what is left.
    for title in [1000usize, 100, 0] {
        loop {
            let sid = format!("{:08x}-0000-4000-8000-000000000000", opened.len());
            append(&e.claude_file(&sid), &agent_msg(&widest));
            let t = Uuid::new_v4();
            let mut meta = serde_json::Map::new();
            meta.insert("title".into(), Value::String("x".repeat(title)));
            let r = e.c.request(&ClientMsg::TermOpen {
                spec: OpenSpec {
                    terminal: t,
                    launch: spec(&e.cwd, "claude", Some(&sid)),
                    cols: 80,
                    rows: 24,
                    meta,
                    first_message: None,
                    adopt_existing: false,
                },
            });
            match r {
                Ok(_) => {
                    opened.push(t);
                    e.fake.wait_pids(opened.len());
                }
                Err(err) => {
                    assert!(err.contains("terminal list too large"), "{err}");
                    break;
                }
            }
        }
    }
    assert!(opened.len() >= 4, "{}", opened.len());
    let full = |l: &[TerminalInfo]| {
        opened
            .iter()
            .all(|t| l.iter().any(|i| i.terminal == *t && i.last_line == want))
    };
    let list = e.c.terminals_where(full);
    let frame = encode_msg(&ServerMsg::Terminals { list }, None).unwrap();
    assert!(frame.len() <= LIST, "{} > {LIST}", frame.len());
    // Neither the connection that saw every list nor a new one was dropped.
    e.c.request(&ClientMsg::TermResize {
        terminal: opened[0],
        cols: 81,
        rows: 24,
    })
    .unwrap();
    let mut c = Client::connect(&e.srv.socket);
    let (_, list) = c.hello(range(1, 1));
    assert!(full(&list));
}

// ── The Daemon's own Codex link (xshell#36) ───────────────────────────────────

const CODEX_A: &str = "0199aaaa-0000-7000-8000-00000000000a";
const CODEX_B: &str = "0199bbbb-0000-7000-8000-00000000000b";
const CODEX_C: &str = "0199cccc-0000-7000-8000-00000000000c";

type Counts = Arc<(Mutex<HashMap<Uuid, usize>>, Condvar)>;

/// Counts the link checks per Terminal and the decisions that follow them, and can hold one
/// check (before its decision) until released.
#[derive(Clone, Default)]
struct Links {
    counts: Counts,
    done: Counts,
    hold: Arc<Mutex<Option<Hold>>>,
    /// While set, every `term.open` waits before the registry lock until this many have
    /// arrived (bounded), so they race for it.
    meet: Arc<(Mutex<Option<usize>>, Condvar)>,
}

fn bump(c: &Counts, id: Uuid) {
    let (m, cv) = &**c;
    *m.lock().unwrap().entry(id).or_default() += 1;
    cv.notify_all();
}

/// Wait until `c` has counted `n` for `t`.
fn wait_count(c: &Counts, t: Uuid, n: usize, what: &str) {
    let (m, cv) = &**c;
    let deadline = Instant::now() + T;
    let mut g = m.lock().unwrap();
    while g.get(&t).copied().unwrap_or(0) < n {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "{t} not {what} {n} times within {T:?}");
        g = cv.wait_timeout(g, left).unwrap().0;
    }
}

impl Links {
    fn hook(&self) -> TestHook {
        let me = self.clone();
        TestHook(Arc::new(move |id, p| {
            if p == TestPoint::LinkChecked {
                let hold = me.hold.lock().unwrap().take();
                if let Some((held, release)) = hold {
                    held.send(()).unwrap();
                    let _ = release.recv_timeout(T);
                }
                bump(&me.counts, id);
            } else if p == TestPoint::LinkDone {
                bump(&me.done, id);
            } else if p == TestPoint::OpenDecide {
                let (m, cv) = &*me.meet;
                let mut left = m.lock().unwrap();
                if let Some(n) = left.as_mut() {
                    *n = n.saturating_sub(1);
                    cv.notify_all();
                    let _ = cv
                        .wait_timeout_while(left, Duration::from_secs(10), |l| {
                            l.is_some_and(|n| n > 0)
                        })
                        .unwrap();
                }
            }
            false
        }))
    }

    fn count(&self, t: Uuid) -> usize {
        self.counts.0.lock().unwrap().get(&t).copied().unwrap_or(0)
    }

    /// Wait until `t`'s reports have been checked `n` times in all.
    fn wait(&self, t: Uuid, n: usize) {
        wait_count(&self.counts, t, n, "checked");
    }

    /// Wait until `n` checks of `t`'s reports have been decided in all: linked, kept,
    /// dropped or found replaced.
    fn wait_done(&self, t: Uuid, n: usize) {
        wait_count(&self.done, t, n, "decided");
    }

    /// The next `n` opens meet before any of them locks the registry.
    fn meet(&self, n: usize) {
        *self.meet.0.lock().unwrap() = Some(n);
    }

    /// Hold the next check; returns where it says it is held and what releases it.
    fn arm(&self) -> (Receiver<()>, Sender<()>) {
        let (held_tx, held_rx) = channel();
        let (release_tx, release_rx) = channel();
        *self.hold.lock().unwrap() = Some((held_tx, release_rx));
        (held_rx, release_tx)
    }
}

/// [`env`] with a short last-line retry (the link's retry too) and the check counter.
fn env_links_with(tweak: impl FnOnce(&mut xshelld::server::Config)) -> (Env, Links) {
    let links = Links::default();
    let hook = links.hook();
    let e = env_with(|c| {
        c.last_line_retry = Duration::from_millis(300);
        c.test_hook = Some(hook);
        tweak(c);
    });
    (e, links)
}

fn env_links() -> (Env, Links) {
    env_links_with(|_| {})
}

fn codex_event(kind: &str, text: &str) -> Value {
    serde_json::json!({"type": "event_msg", "payload": {"type": kind, "message": text}})
}

impl Env {
    /// Where Codex keeps the rollout of session `sid`.
    fn rollout_path(&self, sid: &str) -> PathBuf {
        self.h
            .home()
            .join(".codex/sessions/2026/10/10")
            .join(format!("rollout-2026-10-10T10-00-00-{sid}.jsonl"))
    }

    /// Write Codex's rollout for session `id` at `path`: its `session_meta` (in `cwd`, from
    /// `source`), then a user message and `said` by the agent.
    fn write_rollout(&self, path: &Path, id: &str, cwd: &Path, source: Value, said: &str) {
        append(
            path,
            &serde_json::json!({"type": "session_meta", "payload": {
                "id": id, "cwd": cwd, "source": source, "cli_version": "0.154.0"}}),
        );
        append(path, &codex_event("user_message", "build it"));
        append(path, &codex_event("agent_message", said));
    }

    /// A rollout for `sid` in this Env's Project, written by the Codex CLI.
    fn rollout(&self, sid: &str, said: &str) -> PathBuf {
        let p = self.rollout_path(sid);
        self.write_rollout(&p, sid, &self.cwd, "cli".into(), said);
        p
    }

    /// Codex's `notify` after a turn of session `sid`, through the real hook client.
    fn turn_end(&self, sid: &str) {
        let payload = serde_json::json!({"type": "agent-turn-complete", "thread-id": sid,
            "turn-id": "1", "cwd": self.cwd, "input-messages": ["build it"],
            "last-assistant-message": "done"});
        self.codex_notify_with(&payload.to_string());
    }

    /// The newest launch's run.
    fn run_id(&self) -> u64 {
        self.terminal_id_env()
            .rsplit_once('.')
            .unwrap()
            .1
            .parse()
            .unwrap()
    }

    /// A `term.event` reporting `sid` for run `run` of `t`, sent as the hook client would.
    fn report(&mut self, t: Uuid, run: u64, sid: &str) -> Result<Value, String> {
        self.c.request(&ClientMsg::TermEvent {
            terminal: t,
            run,
            status: Finished,
            session_id: Some(sid.into()),
            session_reason: None,
            session_incarnation: None,
            session_seq: None,
            link_only: false,
            session_cwd: None,
        })
    }

    fn update(&mut self, t: Uuid, sid: Option<&str>, title: Option<&str>) -> Result<Value, String> {
        let meta = title.map(|title| {
            let mut m = serde_json::Map::new();
            m.insert("title".into(), title.into());
            m
        });
        self.c.request(&ClientMsg::TermUpdate {
            terminal: t,
            session_id: sid.map(str::to_owned),
            meta,
        })
    }

    /// Wait until `c` is told `t` runs session `sid`.
    fn wait_session(c: &mut Client, t: Uuid, sid: &str) -> TerminalInfo {
        let list = c.terminals_where(|l| {
            l.iter()
                .any(|i| i.terminal == t && i.spec.session_id.as_deref() == Some(sid))
        });
        list.into_iter().find(|i| i.terminal == t).unwrap()
    }

    fn session(&self, t: Uuid) -> Option<String> {
        self.info(t).spec.session_id
    }

    /// A Desktop connection subscribed to `t`'s conversation.
    fn subscriber(&self, t: Uuid) -> (Client, Value) {
        let mut s = Client::connect(&self.srv.socket);
        s.hello(range(1, 1));
        let page = s
            .request(&ClientMsg::SessionSubscribe {
                terminal: t,
                limit: None,
            })
            .expect("session.subscribe");
        (s, page)
    }
}

/// The next reset of `t`'s conversation `s` is sent.
fn next_reset(s: &mut Client, t: Uuid) -> (Option<String>, usize) {
    use xshell_protocol::msg::ServerMsg;
    let deadline = Instant::now() + T;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let m = s.try_msg(left, |m| {
            matches!(m, ServerMsg::SessionAppend { terminal, reset: true, .. } if *terminal == t)
        });
        match m {
            Some(ServerMsg::SessionAppend { session, items, .. }) => return (session, items.len()),
            Some(_) => {}
            None => panic!("no reset of {t}: {:?}", s.summary()),
        }
    }
}

#[test]
fn codex_notify_links_session_without_desktop() {
    let mut e = env();
    let t = e.open("codex", None);
    // A Chat View opened before the link: nothing linked yet.
    let (mut sub, page) = e.subscriber(t);
    assert_eq!(page["session"], Value::Null, "{page}");
    e.rollout(CODEX_A, "Built.");
    // No Desktop sends a term.update: Codex's notify alone links the session.
    e.turn_end(CODEX_A);
    let i = Env::wait_line(&mut e.c, t, &line(Speaker::Agent, "Built."));
    assert_eq!(i.spec.session_id.as_deref(), Some(CODEX_A));
    assert_eq!(i.agent_status, Some(Finished));
    // Persisted.
    let state = e.h.state_json();
    assert_eq!(
        state["terminals"][0]["spec"]["sessionId"].as_str(),
        Some(CODEX_A),
        "{state}"
    );
    // The Chat View follows it.
    let (session, items) = next_reset(&mut sub, t);
    assert_eq!(session.as_deref(), Some(CODEX_A));
    assert_eq!(items, 2);
    // And a Relaunch resumes it.
    let n = e.fake.pids().len();
    e.c.request(&ClientMsg::TermRelaunch {
        terminal: t,
        skip_permissions: Some(true),
        startup_parameters: None,
    })
    .unwrap();
    e.fake.wait_pids(n + 1);
    let argv = e.argv();
    let at = argv
        .iter()
        .position(|a| a == "resume")
        .expect("codex resume");
    assert!(argv[at..].iter().any(|a| a == CODEX_A), "{argv:?}");
}

#[test]
fn codex_link_validation() {
    use std::os::unix::fs::symlink;
    let (mut e, links) = env_links();
    let t = e.open("codex", None);
    let run = e.run_id();
    let other = e.h.project("other");
    // A rollout outside storage, linked into it.
    let outside = e.h.root().join("outside.jsonl");
    e.write_rollout(
        &outside,
        "0199dddd-0000-7000-8000-symlinked000",
        &e.cwd,
        "cli".into(),
        "x",
    );
    let linked = e.rollout_path("0199dddd-0000-7000-8000-symlinked000");
    fs::create_dir_all(linked.parent().unwrap()).unwrap();
    symlink(&outside, &linked).unwrap();
    // Another Project's session.
    let elsewhere = "0199eeee-0000-7000-8000-elsewhere0000";
    e.write_rollout(
        &e.rollout_path(elsewhere),
        elsewhere,
        &other,
        "cli".into(),
        "x",
    );
    // A subagent's thread.
    let sub = "0199ffff-0000-7000-8000-subagent00000";
    let spawn = serde_json::json!({"subagent": {"thread_spawn": {"parent_thread_id": CODEX_A}}});
    e.write_rollout(&e.rollout_path(sub), sub, &e.cwd, spawn, "x");
    // A rollout named for one session whose meta names another.
    let renamed = "0199abab-0000-7000-8000-renamed00000";
    e.write_rollout(&e.rollout_path(renamed), CODEX_B, &e.cwd, "cli".into(), "x");
    let long = "x".repeat(201);
    for (sid, checks) in [
        ("../x", 1),
        ("-x", 1),
        (long.as_str(), 1),
        // Missing: looked for again at the retry, then dropped.
        ("0199aaaa-0000-7000-8000-missing00000", 2),
        ("0199dddd-0000-7000-8000-symlinked000", 1),
        (elsewhere, 1),
        (sub, 1),
        (renamed, 1),
    ] {
        let before = links.count(t);
        e.report(t, run, sid).unwrap();
        // Every check of this report is decided before the list is looked at.
        links.wait_done(t, before + checks);
        assert_eq!(links.count(t), before + checks, "{sid}");
        assert_eq!(e.session(t), None, "{sid}");
    }
    // A dropped report stays dropped: its rollout appearing later links nothing.
    e.rollout("0199aaaa-0000-7000-8000-missing00000", "late");
    e.codex_notify_with(r#"{"type":"agent-turn-complete"}"#);
    e.wait(t, Some(Finished));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(e.session(t), None);
    // The control: a valid report links.
    e.rollout(CODEX_A, "valid");
    e.report(t, run, CODEX_A).unwrap();
    Env::wait_session(&mut e.c, t, CODEX_A);
}

#[test]
fn codex_link_daemon_then_desktop() {
    let mut e = env();
    let t = e.open("codex", None);
    e.rollout(CODEX_A, "from A");
    e.rollout(CODEX_B, "from B");
    e.turn_end(CODEX_A);
    Env::wait_session(&mut e.c, t, CODEX_A);
    // The Desktop's guess of another session is refused, its title too.
    assert_eq!(
        e.update(t, Some(CODEX_B), Some("B's title")),
        Err(format!(
            "cannot link this chat to another session: its agent reported session {CODEX_A}"
        ))
    );
    let i = e.info(t);
    assert_eq!(i.spec.session_id.as_deref(), Some(CODEX_A));
    assert!(!i.meta.contains_key("title"));
    // The same session, and metadata alone, pass.
    e.update(t, Some(CODEX_A), Some("A's title")).unwrap();
    e.update(t, None, Some("renamed")).unwrap();
    let i = e.info(t);
    assert_eq!(i.spec.session_id.as_deref(), Some(CODEX_A));
    assert_eq!(i.meta["title"], "renamed");
    assert_eq!(i.last_line, line(Speaker::Agent, "from A"));
}

#[test]
fn codex_link_desktop_then_daemon() {
    let mut e = env();
    let t = e.open("codex", None);
    e.rollout(CODEX_A, "from A");
    e.rollout(CODEX_B, "from B");
    // The Desktop guesses B first.
    e.link(t, CODEX_B);
    Env::wait_line(&mut e.c, t, &line(Speaker::Agent, "from B"));
    let (mut sub, page) = e.subscriber(t);
    assert_eq!(page["session"], CODEX_B, "{page}");
    // Codex reports A: the agent's report wins.
    e.turn_end(CODEX_A);
    let i = Env::wait_line(&mut e.c, t, &line(Speaker::Agent, "from A"));
    assert_eq!(i.spec.session_id.as_deref(), Some(CODEX_A));
    let (session, _) = next_reset(&mut sub, t);
    assert_eq!(session.as_deref(), Some(CODEX_A));
    // The Desktop's guess, sent again, is refused now.
    assert!(e.update(t, Some(CODEX_B), None).is_err());
    assert_eq!(e.session(t).as_deref(), Some(CODEX_A));
}

#[test]
fn codex_link_follows_new_thread() {
    let mut e = env();
    let t = e.open("codex", None);
    e.rollout(CODEX_A, "from A");
    e.turn_end(CODEX_A);
    Env::wait_line(&mut e.c, t, &line(Speaker::Agent, "from A"));
    // `/new` in Codex: the next turn is another thread, in the same directory.
    e.rollout(CODEX_C, "from C");
    e.turn_end(CODEX_C);
    let i = Env::wait_line(&mut e.c, t, &line(Speaker::Agent, "from C"));
    assert_eq!(i.spec.session_id.as_deref(), Some(CODEX_C));
    // The Desktop may no longer name A.
    assert!(e.update(t, Some(CODEX_A), None).is_err());
}

#[test]
fn codex_link_rollout_written_late() {
    let (mut e, links) = env_links();
    let t = e.open("codex", None);
    // The notify comes before the rollout is on disk: the first check misses it.
    e.turn_end(CODEX_A);
    links.wait_done(t, 1);
    assert_eq!(e.session(t), None);
    e.rollout(CODEX_A, "late");
    // The retry finds it.
    let i = Env::wait_line(&mut e.c, t, &line(Speaker::Agent, "late"));
    assert_eq!(i.spec.session_id.as_deref(), Some(CODEX_A));
}

/// A newer report replaces one being checked: the older one is never linked.
#[test]
fn codex_link_newer_report_wins() {
    let (mut e, links) = env_links();
    let t = e.open("codex", None);
    let run = e.run_id();
    e.rollout(CODEX_A, "from A");
    e.rollout(CODEX_C, "from C");
    let (held_a, release_a) = links.arm();
    e.report(t, run, CODEX_A).unwrap();
    held_a.recv_timeout(T).expect("the check of A");
    // C arrives while A is being checked; C's check is held before its decision too.
    let (held_c, release_c) = links.arm();
    e.report(t, run, CODEX_C).unwrap();
    release_a.send(()).unwrap();
    held_c.recv_timeout(T).expect("the check of C");
    // A's decision is over (the one worker is at C's), and it applied nothing.
    links.wait_done(t, 1);
    assert_eq!(e.session(t), None, "the replaced report of A was linked");
    release_c.send(()).unwrap();
    Env::wait_session(&mut e.c, t, CODEX_C);
    links.wait_done(t, 2);
    links.wait(t, 2);
    assert_eq!(e.session(t).as_deref(), Some(CODEX_C));
    assert!(e.update(t, Some(CODEX_A), None).is_err());
}

/// A Relaunch resumes the agent's session and keeps it the agent's; a report of the run it
/// replaced changes nothing.
#[test]
fn codex_link_survives_relaunch_and_ignores_older_run() {
    let mut e = env();
    let t = e.open("codex", None);
    e.rollout(CODEX_A, "from A");
    e.rollout(CODEX_C, "from C");
    e.turn_end(CODEX_A);
    Env::wait_session(&mut e.c, t, CODEX_A);
    let old_run = e.run_id();
    let n = e.fake.pids().len();
    e.c.request(&ClientMsg::TermRelaunch {
        terminal: t,
        skip_permissions: Some(true),
        startup_parameters: None,
    })
    .unwrap();
    e.fake.wait_pids(n + 1);
    assert_ne!(e.run_id(), old_run);
    // Before the new run reports anything, the Desktop's other guess is still refused.
    assert!(e.update(t, Some(CODEX_C), None).is_err());
    // The old run's late report of another session is refused.
    assert_eq!(e.report(t, old_run, CODEX_C), Err("stale run".into()));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(e.session(t).as_deref(), Some(CODEX_A));
}

/// A link the list budget refuses is not the agent's: the Desktop may still link.
#[test]
fn codex_link_refused_by_budget_is_not_the_agents() {
    const BUDGET: usize = 12_000;
    let (mut e, links) = env_links_with(|c| c.max_terminal_bytes = BUDGET);
    let t = e.open("codex", None);
    let run = e.run_id();
    // The longest title that fits, then 60 bytes less: room for a short session id only.
    let (mut lo, mut hi) = (0usize, BUDGET);
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        match e.update(t, None, Some(&"t".repeat(mid))) {
            Ok(_) => lo = mid,
            Err(_) => hi = mid,
        }
    }
    e.update(t, None, Some(&"t".repeat(lo - 60))).unwrap();
    let long = format!("a{}", "b".repeat(199));
    e.rollout(&long, "long");
    e.report(t, run, &long).unwrap();
    links.wait_done(t, 1);
    assert_eq!(e.session(t), None);
    // Not linked, so not the agent's: the Desktop's link of a short id passes.
    e.update(t, Some(CODEX_B), None).unwrap();
    assert_eq!(e.session(t).as_deref(), Some(CODEX_B));
}

// ── One agent per session (xshell#41) ─────────────────────────────────────────

/// A `term.open` of `launch` under a new UUID that is answered with the Terminal already
/// running its session.
fn adopt_msg(launch: LaunchSpec) -> (Uuid, ClientMsg) {
    let t = Uuid::new_v4();
    let msg = ClientMsg::TermOpen {
        spec: xshell_protocol::msg::OpenSpec {
            terminal: t,
            launch,
            cols: 80,
            rows: 24,
            adopt_existing: true,
            ..Default::default()
        },
    };
    (t, msg)
}

/// A Codex chat the Daemon linked to `CODEX_A` is that session: a Desktop and a Mobile
/// resuming it at the same moment both get it, and no agent starts.
#[test]
fn codex_mobile_and_desktop_resume_linked_session_one_agent() {
    use xshell_protocol::msg::OpenReply;
    let (mut e, links) = env_links();
    let t = e.open("codex", None);
    e.rollout(CODEX_A, "Built.");
    e.turn_end(CODEX_A);
    Env::wait_session(&mut e.c, t, CODEX_A);
    let launches = e.fake.launches().len();
    let mut m = Client::in_process(&e.srv, Role::Mobile);
    let resume = spec(&e.cwd, "codex", Some(CODEX_A));
    links.meet(2);
    let (_, desk_msg) = adopt_msg(resume.clone());
    let (_, mob_msg) = adopt_msg(resume);
    let (id_d, id_m) = (e.c.request_id(), m.request_id());
    e.c.send(&desk_msg, Some(id_d));
    m.send(&mob_msg, Some(id_m));
    for r in [e.c.wait_res(id_d), m.wait_res(id_m)] {
        let r: OpenReply = serde_json::from_value(r.unwrap()).unwrap();
        assert!(r.existed, "{r:?}");
        assert_eq!(r.terminal, Some(t));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(e.fake.launches().len(), launches);
}

/// D6: a Codex report that is not checked yet holds no session; a session another Terminal
/// took meanwhile is not linked.
#[test]
fn codex_pending_report_does_not_match() {
    use xshell_protocol::msg::OpenReply;
    let (mut e, links) = env_links();
    let t = e.open("codex", None);
    let run = e.run_id();
    e.rollout(CODEX_A, "from A");
    let (held, release) = links.arm();
    e.report(t, run, CODEX_A).unwrap();
    held.recv_timeout(T).expect("the check of A");
    let (t2, msg) = adopt_msg(spec(&e.cwd, "codex", Some(CODEX_A)));
    let r: OpenReply = serde_json::from_value(e.c.request(&msg).unwrap()).unwrap();
    assert!(!r.existed, "{r:?}");
    assert_eq!(r.terminal, Some(t2));
    release.send(()).unwrap();
    links.wait_done(t, 1);
    // The link is refused now (review finding 6, replacing D7): t2 runs the session, so t is
    // not moved onto it, and t2 stays the session.
    assert_eq!(e.session(t), None);
    let (_, msg) = adopt_msg(spec(&e.cwd, "codex", Some(CODEX_A)));
    let r: OpenReply = serde_json::from_value(e.c.request(&msg).unwrap()).unwrap();
    assert!(r.existed, "{r:?}");
    assert_eq!(r.terminal, Some(t2));
}

// Public protocol regressions: tokens are generated by actual hook/input transitions;
// local viewing is deliberately absent from this protocol.
impl Env {
    fn attention_info(&self, t: Uuid) -> TerminalInfo {
        let mut c = Client::connect(&self.srv.socket);
        c.hello(range(1, 1))
            .1
            .into_iter()
            .find(|i| i.terminal == t)
            .unwrap()
    }
    fn status_event(&mut self, t: Uuid, status: AgentStatus) {
        self.c
            .request(&ClientMsg::TermEvent {
                terminal: t,
                run: self.run_id(),
                status,
                session_id: None,
                session_reason: None,
                session_incarnation: None,
                session_seq: None,
                link_only: false,
                session_cwd: None,
            })
            .unwrap();
    }
}

#[test]
fn completion_attention_exact_shared_handling_and_next_finish() {
    let mut e = env();
    let t = e.open("claude", None);
    e.status_event(t, Working);
    e.status_event(t, Finished);
    let f = e.attention_info(t).completion_attention.unwrap();
    assert!(!f.input_handled);
    e.status_event(t, Finished);
    assert_eq!(e.attention_info(t).completion_attention, Some(f.clone()));
    let mut phone = Client::in_process(&e.srv, Role::Mobile);
    let ack = ClientMsg::TermInputHandled {
        terminal: t,
        completion_id: f.completion_id,
    };
    assert_eq!(phone.request(&ack), Ok(Value::Null));
    assert!(
        e.attention_info(t)
            .completion_attention
            .unwrap()
            .input_handled
    );
    let broadcasts = phone
        .log
        .iter()
        .filter(|ev| {
            matches!(
                ev,
                Ev::Msg(xshell_protocol::msg::ServerMsg::Terminals { .. })
            )
        })
        .count();
    assert_eq!(phone.request(&ack), Ok(Value::Null));
    assert_eq!(
        phone
            .log
            .iter()
            .filter(|ev| matches!(
                ev,
                Ev::Msg(xshell_protocol::msg::ServerMsg::Terminals { .. })
            ))
            .count(),
        broadcasts
    );
    e.status_event(t, Working);
    assert!(
        e.attention_info(t)
            .completion_attention
            .unwrap()
            .input_handled
    );
    e.status_event(t, Finished);
    let g = e.attention_info(t).completion_attention.unwrap();
    assert_ne!(f.completion_id, g.completion_id);
    assert_eq!(phone.request(&ack), Ok(Value::Null));
    assert_eq!(e.attention_info(t).completion_attention, Some(g));
}

#[test]
fn completion_attention_raw_controls_text_and_interrupt() {
    let mut e = env();
    let t = e.open("claude", None);
    // This agent stays alive and reads interrupt bytes, like the real TUI. The generic
    // shell fixture otherwise has ISIG on and Ctrl-C legitimately kills it with SIGINT.
    e.run("stty raw -echo; exec 3<&0; cat <&3 > input.bin & attention_reader=$!");
    let pid = e.pid();
    let mut expected_input = Vec::new();
    e.status_event(t, Working);
    e.status_event(t, Finished);
    let f = e.attention_info(t).completion_attention.unwrap();
    for data in [
        "\r",
        "\t",
        "\u{7f}",
        "\u{1b}[A",
        "\u{1b}[12;30R",
        "\u{1b}[I",
        "\u{1b}[<0;1;2M",
        "\u{1b}[200~text",
        "\u{1b}[200~\r\u{1b}[201~",
    ] {
        e.c.request(&ClientMsg::TermInput {
            terminal: t,
            data: data.into(),
            handled_completion_id: Some(f.completion_id),
        })
        .unwrap();
        expected_input.extend_from_slice(data.as_bytes());
        assert!(
            !e.attention_info(t)
                .completion_attention
                .unwrap()
                .input_handled,
            "{data:?}"
        );
    }
    for data in ["ö🦀", " ", "\u{1b}[200~hello\nö\u{1b}[201~"] {
        e.status_event(t, Working);
        e.status_event(t, Finished);
        let f = e.attention_info(t).completion_attention.unwrap();
        e.c.request(&ClientMsg::TermInput {
            terminal: t,
            data: data.into(),
            handled_completion_id: Some(f.completion_id),
        })
        .unwrap();
        expected_input.extend_from_slice(data.as_bytes());
        assert!(
            e.attention_info(t)
                .completion_attention
                .unwrap()
                .input_handled
        );
    }
    let old = e.attention_info(t).completion_attention.unwrap();
    e.status_event(t, Working);
    e.c.request(&ClientMsg::TermInput {
        terminal: t,
        data: "\u{3}".into(),
        handled_completion_id: Some(old.completion_id),
    })
    .unwrap();
    expected_input.push(3);
    let input = e.cwd.join("input.bin");
    let deadline = Instant::now() + T;
    while fs::read(&input).unwrap_or_default().len() < expected_input.len() {
        assert!(
            Instant::now() < deadline,
            "agent did not read the interrupt byte"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(fs::read(input).unwrap(), expected_input);
    e.run(":"); // The same process can still service its control channel after reading Ctrl-C.
    let interrupted = e.attention_info(t);
    assert_eq!(interrupted.pid, Some(pid as u32));
    assert_eq!(interrupted.exit_code, None);
    assert!(alive(pid));
    assert_eq!(interrupted.agent_status, Some(Finished));
    let f = interrupted.completion_attention.unwrap();
    assert_ne!(old.completion_id, f.completion_id);
    assert!(!f.input_handled);
    // Explicit process exit is distinct from an interrupted turn, and closes the reader.
    e.send("kill \"$attention_reader\"; wait \"$attention_reader\"; exit 0");
    let ended = e.wait(t, Some(Ended));
    assert_eq!(ended.exit_code, Some(0));
    assert_eq!(ended.completion_attention, Some(f));
    assert!(!alive(pid));
}

#[test]
fn completion_attention_pi_initial_idle_and_relaunch_reset() {
    let mut e = env();
    let t = e.open("pi", None);
    e.status_event(t, Finished);
    assert!(e.attention_info(t).completion_attention.is_none());
    e.status_event(t, Working);
    e.status_event(t, Finished);
    let f = e.attention_info(t).completion_attention.unwrap();
    let pi_finish = f;
    make_jsonl(&e.h, &e.cwd, SID);
    let t = e.open("claude", Some(SID));
    e.status_event(t, Working);
    e.status_event(t, Finished);
    let f = e.attention_info(t).completion_attention.unwrap();
    assert_ne!(f.completion_id, pi_finish.completion_id);
    let old_run = e.run_id();
    e.c.request(&ClientMsg::TermRelaunch {
        terminal: t,
        skip_permissions: Some(true),
        startup_parameters: None,
    })
    .unwrap();
    e.fake.wait_pids(3);
    assert!(e.attention_info(t).completion_attention.is_none());
    assert_ne!(e.run_id(), old_run);
    e.status_event(t, Working);
    e.status_event(t, Finished);
    let g = e.attention_info(t).completion_attention.unwrap();
    e.c.request(&ClientMsg::TermInputHandled {
        terminal: t,
        completion_id: f.completion_id,
    })
    .unwrap();
    assert_eq!(e.attention_info(t).completion_attention, Some(g));
}

#[test]
fn completion_attention_capability_gates_method_metadata_and_snapshot() {
    let mut e = env_with(|c| {
        c.hide_capabilities
            .push(xshell_protocol::cap::TERM_COMPLETION_ATTENTION.into())
    });
    let t = e.open("claude", None);
    e.status_event(t, Working);
    e.status_event(t, Finished);
    let mut c = Client::connect(&e.srv.socket);
    let (hello, list) = c.hello(range(1, 1));
    assert!(!hello
        .capabilities
        .iter()
        .any(|c| c == xshell_protocol::cap::TERM_COMPLETION_ATTENTION));
    assert!(list
        .iter()
        .find(|i| i.terminal == t)
        .unwrap()
        .completion_attention
        .is_none());
    assert!(c
        .request(&ClientMsg::TermInputHandled {
            terminal: t,
            completion_id: Uuid::new_v4()
        })
        .unwrap_err()
        .contains("unsupported"));
    assert_eq!(
        c.request(&ClientMsg::TermInput {
            terminal: t,
            data: "x".into(),
            handled_completion_id: Some(Uuid::new_v4())
        }),
        Ok(Value::Null)
    );
}

#[test]
fn completion_attention_cold_restore_never_restores_predecessor_record() {
    let mut e = env();
    make_jsonl(&e.h, &e.cwd, SID);
    let t = e.open("claude", Some(SID));
    e.status_event(t, Working);
    e.status_event(t, Finished);
    let f = e.attention_info(t).completion_attention.unwrap();
    e.srv.stopper().shutdown();
    assert!(e.srv.wait_timeout(T).is_some());
    let state = fs::read_to_string(e.h.paths().state).unwrap();
    assert!(
        !state.contains("completionAttention")
            && !state.contains("inputHandled")
            && !state.contains("statusAtMsFloor")
    );
    e.srv = start(&e.h, |_| {});
    e.fake.wait_pids(2);
    assert!(e.attention_info(t).completion_attention.is_none());
    e.c = Client::connect(&e.srv.socket);
    e.c.hello(range(1, 1));
    e.status_event(t, Working);
    e.status_event(t, Finished);
    let g = e.attention_info(t).completion_attention.unwrap();
    assert_ne!(g.completion_id, f.completion_id);
    e.c.request(&ClientMsg::TermInputHandled {
        terminal: t,
        completion_id: f.completion_id,
    })
    .unwrap();
    assert_eq!(e.attention_info(t).completion_attention, Some(g));
}

// ── A Claude Terminal follows the session its agent is in (xshell#122) ────────

const CLAUDE_NEW: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

impl Env {
    /// Fire the Claude Code hook for `event` with the hook input Claude Code writes to its
    /// stdin while the agent is in session `sid`.
    fn claude_hook_in(&self, event: &str, sid: &str) {
        self.claude_hook_with(event, sid, None)
    }

    fn claude_hook_with(&self, event: &str, sid: &str, reason: Option<&str>) {
        let v = self.claude_settings();
        let cmd = v["hooks"][event][0]["hooks"][0]["command"]
            .as_str()
            .unwrap_or_else(|| panic!("no {event} hook in {v}"));
        let mut input = serde_json::json!({"session_id": sid, "hook_event_name": event,
            "cwd": self.cwd, "transcript_path": "/ignored"});
        if let Some(reason) = reason {
            input["reason"] = reason.into();
        }
        self.run(&format!(
            "printf '%s' {} | {cmd}",
            posix_quote(&input.to_string())
        ));
    }
}

/// `/new` inside a Claude Terminal: the next hook names the new session, and the Terminal's
/// record, a Relaunch and a restore follow it.
#[test]
fn claude_hook_session_moves_the_terminal() {
    let mut e = env();
    make_jsonl(&e.h, &e.cwd, SID);
    let t = e.open("claude", Some(SID));
    // The session it was started with: nothing changes.
    e.claude_hook_in("UserPromptSubmit", SID);
    e.wait(t, Some(Working));
    assert_eq!(e.session(t).as_deref(), Some(SID));
    // `/new`: the old session ends, the agent does not. Its status stays alive.
    e.claude_hook_in("Stop", SID);
    e.wait(t, Some(Finished));
    e.claude_hook_with("SessionEnd", SID, Some("clear"));
    e.claude_hook_in("UserPromptSubmit", CLAUDE_NEW);
    e.wait(t, Some(Working));
    // The new session's file exists once its first message is written.
    make_jsonl(&e.h, &e.cwd, CLAUDE_NEW);
    e.claude_hook_in("Stop", CLAUDE_NEW);
    Env::wait_session(&mut e.c, t, CLAUDE_NEW);
    assert_eq!(e.info(t).agent_status, Some(Finished));
    // An end of the agent itself is still an end.
    assert!(fs::read_to_string(e.h.paths().state)
        .unwrap()
        .contains(CLAUDE_NEW));
    // A Desktop that still believes in the old session cannot move it back.
    assert!(e.update(t, Some(SID), None).is_err());
    // A Relaunch resumes the new session.
    let n = e.fake.pids().len();
    e.c.request(&ClientMsg::TermRelaunch {
        terminal: t,
        skip_permissions: Some(true),
        startup_parameters: None,
    })
    .unwrap();
    e.fake.wait_pids(n + 1);
    let argv = e.argv();
    let i = argv.iter().position(|a| a == "--resume").expect("--resume");
    assert_eq!(argv[i + 1], CLAUDE_NEW, "{argv:?}");
    // And so does a restore.
    let n = e.fake.pids().len();
    e.srv.stopper().shutdown();
    assert!(e.srv.wait_timeout(T).is_some());
    e.srv = start(&e.h, |_| {});
    e.fake.wait_pids(n + 1);
    let argv = e.argv();
    let i = argv.iter().position(|a| a == "--resume").expect("--resume");
    assert_eq!(argv[i + 1], CLAUDE_NEW, "{argv:?}");
}

/// A report of a session Claude Code keeps no file for in this Project changes nothing:
/// it is checked, checked once more at the retry, then dropped for good. A later report of
/// the same session, once its file exists, links.
#[test]
fn claude_hook_session_without_a_file_is_not_linked() {
    let (mut e, links) = env_links();
    make_jsonl(&e.h, &e.cwd, SID);
    let t = e.open("claude", Some(SID));
    e.claude_hook_in("Stop", CLAUDE_NEW);
    e.wait(t, Some(Finished));
    links.wait_done(t, 2);
    assert_eq!(e.session(t).as_deref(), Some(SID));
    // The dropped report does not link by itself when the file appears.
    make_jsonl(&e.h, &e.cwd, CLAUDE_NEW);
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(links.count(t), 2);
    assert_eq!(e.session(t).as_deref(), Some(SID));
    // A hook input that names no usable session still reports the status, and no session.
    e.run(&format!(
        "printf '%s' '{{\"session_id\":\"../x\"}}' | {}",
        e.claude_settings()["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
    ));
    e.wait(t, Some(Working));
    assert_eq!(links.count(t), 2);
    assert_eq!(e.session(t).as_deref(), Some(SID));
    // The next report of the session links it.
    e.claude_hook_in("Stop", CLAUDE_NEW);
    Env::wait_session(&mut e.c, t, CLAUDE_NEW);
}

/// The first prompt of a new session: its hook can come before Claude Code has written the
/// session file. The retry finds it; no second hook is needed.
#[test]
fn claude_hook_session_written_after_the_hook_links_on_retry() {
    let (mut e, links) = env_links();
    make_jsonl(&e.h, &e.cwd, SID);
    let t = e.open("claude", Some(SID));
    let (held, release) = links.arm();
    e.claude_hook_in("UserPromptSubmit", CLAUDE_NEW);
    // The first check found no file and is held before it decides.
    held.recv_timeout(T).expect("the check is held");
    make_jsonl(&e.h, &e.cwd, CLAUDE_NEW);
    release.send(()).unwrap();
    let i = Env::wait_session(&mut e.c, t, CLAUDE_NEW);
    assert_eq!(i.agent_status, Some(Working));
    assert_eq!(links.count(t), 2, "the first check, then the retry");
}

// ── A Terminal comes back where the user left it (xshell#140) ─────────────────

const PI_OLD: &str = "01a24af8-0000-7000-8000-00000000000a";
const PI_NEW: &str = "01a24af8-0000-7000-8000-00000000000b";
const PI_OTHER: &str = "01a24af8-0000-7000-8000-00000000000c";

/// Pi's session file of `sid` for a Terminal in `cwd`, whose header names `header_cwd`.
fn make_pi_session(h: &TestHome, cwd: &Path, sid: &str, header_cwd: &Path) -> PathBuf {
    let dir = h
        .home()
        .join(".pi/agent/sessions")
        .join(xshell_core::pi::session_dir_name(&cwd.to_string_lossy()));
    fs::create_dir_all(&dir).unwrap();
    let p = dir.join(format!("2026-01-01T00-00-00-000Z_{sid}.jsonl"));
    let header = serde_json::json!({"type": "session", "version": 3, "id": sid,
        "timestamp": "2026-01-01T00:00:00.000Z", "cwd": header_cwd});
    fs::write(&p, format!("{header}\n")).unwrap();
    p
}

/// Pi's storage exists (Pi creates its Project directory at every start).
fn pi_storage(h: &TestHome) {
    fs::create_dir_all(h.home().join(".pi/agent/sessions")).unwrap();
}

impl Env {
    /// The Pi extension's report of session `sid` (entered for `reason`, sequence `seq`)
    /// with `status`, through the real hook client. Returns the client's exit code.
    fn pi_report(&self, status: &str, sid: &str, reason: &str, seq: u64) -> i32 {
        self.pi_report_from("inc-a", status, sid, reason, seq)
    }

    /// [`Env::pi_report`] from Pi process `incarnation` (empty: none and no sequence).
    fn pi_report_from(
        &self,
        incarnation: &str,
        status: &str,
        sid: &str,
        reason: &str,
        seq: u64,
    ) -> i32 {
        let order = if incarnation.is_empty() {
            String::new()
        } else {
            format!("--incarnation {incarnation} --seq {seq}")
        };
        self.run(&format!(
            "\"$XSHELL_EVENT_EXE\" event --strict --session {} --reason {reason} {order} - {status}; \
             printf '%s' \"$?\" > pi-exit",
            posix_quote(sid)
        ));
        fs::read_to_string(self.cwd.join("pi-exit"))
            .unwrap()
            .parse()
            .unwrap()
    }

    /// The `--session-id` the newest launch got.
    fn pi_session_arg(&self) -> String {
        let argv = self.argv();
        let i = argv
            .iter()
            .position(|a| a == "--session-id")
            .unwrap_or_else(|| panic!("--session-id in {argv:?}"));
        argv[i + 1].clone()
    }

    /// Stop the Daemon gracefully and start it again; wait for the restored launch.
    fn restart(&mut self, tweak: impl FnOnce(&mut xshelld::server::Config)) {
        let n = self.fake.pids().len();
        self.srv.stopper().shutdown();
        assert!(self.srv.wait_timeout(T).is_some());
        self.srv = start(&self.h, tweak);
        self.fake.wait_pids(n + 1);
        self.c = Client::connect(&self.srv.socket);
        self.c.hello(range(1, 1));
    }

    /// Claude Code's `SessionStart` hook as it fires for `source` in session `sid`, in
    /// `cwd` with the transcript where Claude Code keeps it.
    fn claude_session_start(&self, sid: &str, source: &str, cwd: &Path, transcript: &Path) {
        let v = self.claude_settings();
        let cmd = v["hooks"]["SessionStart"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .to_string();
        let input = serde_json::json!({"session_id": sid, "hook_event_name": "SessionStart",
            "source": source, "cwd": cwd, "transcript_path": transcript});
        self.run(&format!(
            "printf '%s' {} | {cmd}",
            posix_quote(&input.to_string())
        ));
    }
}

/// Pi's `/resume` (or `/fork`) in a Pi Terminal: the extension's report links the Terminal
/// to the session, a Desktop cannot move it back, and a restore resumes it.
#[test]
fn pi_session_report_moves_the_terminal() {
    let mut e = env();
    let t = e.open("pi", Some(PI_OLD));
    make_pi_session(&e.h, &e.cwd, PI_NEW, &e.cwd);
    e.pi_report("finished", PI_NEW, "resume", 2);
    Env::wait_session(&mut e.c, t, PI_NEW);
    assert!(fs::read_to_string(e.h.paths().state)
        .unwrap()
        .contains(PI_NEW));
    assert!(e.update(t, Some(PI_OLD), None).is_err());
    e.restart(|_| {});
    assert_eq!(e.pi_session_arg(), PI_NEW);
}

/// A Pi report of a session without a file (reason other than `new`) is checked, checked
/// again at the retry and dropped. Once the file exists, the next report links.
#[test]
fn pi_session_report_without_a_file_is_not_linked() {
    let (mut e, links) = env_links();
    pi_storage(&e.h);
    let t = e.open("pi", Some(PI_OLD));
    e.pi_report("finished", PI_NEW, "resume", 2);
    links.wait_done(t, 2);
    assert_eq!(e.session(t).as_deref(), Some(PI_OLD));
    make_pi_session(&e.h, &e.cwd, PI_NEW, &e.cwd);
    e.pi_report("working", PI_NEW, "resume", 2);
    Env::wait_session(&mut e.c, t, PI_NEW);
}

/// The file written after the report (Pi writes it with the first message) is found at the
/// retry.
#[test]
fn pi_session_report_written_after_the_report_links_on_retry() {
    let (mut e, links) = env_links();
    pi_storage(&e.h);
    let t = e.open("pi", Some(PI_OLD));
    let (held, release) = links.arm();
    e.pi_report("working", PI_NEW, "fork", 2);
    held.recv_timeout(T).unwrap();
    make_pi_session(&e.h, &e.cwd, PI_NEW, &e.cwd);
    release.send(()).unwrap();
    Env::wait_session(&mut e.c, t, PI_NEW);
}

/// Pi's `/new` before its first message: no file anywhere. The report with reason `new`
/// links once the retry is over, and a restart starts that empty chat, not the old session.
#[test]
fn pi_new_session_without_a_file_links_after_the_retry() {
    let (mut e, links) = env_links();
    pi_storage(&e.h);
    make_pi_session(&e.h, &e.cwd, PI_OLD, &e.cwd);
    let t = e.open("pi", Some(PI_OLD));
    e.pi_report("finished", PI_NEW, "new", 2);
    links.wait_done(t, 1);
    // Still within the retry: not yet.
    assert_eq!(e.session(t).as_deref(), Some(PI_OLD));
    Env::wait_session(&mut e.c, t, PI_NEW);
    assert_eq!(
        e.info(t).agent_status,
        None,
        "a report of a new chat is no turn"
    );
    e.restart(|_| {});
    assert_eq!(e.pi_session_arg(), PI_NEW);
}

/// A `new` report fails closed when Pi's storage keeps the id in another Project, when
/// another Terminal runs it, or when the storage cannot be read.
#[test]
fn pi_new_session_refused_elsewhere_held_or_unknown() {
    // No storage at all: cannot be told.
    let (mut e, links) = env_links();
    let t = e.open("pi", Some(PI_OLD));
    e.pi_report("finished", PI_NEW, "new", 2);
    links.wait_done(t, 2);
    assert_eq!(e.session(t).as_deref(), Some(PI_OLD));
    // Another Project keeps it.
    let other = e.h.project("other");
    make_pi_session(&e.h, &other, PI_NEW, &other);
    e.pi_report("finished", PI_NEW, "new", 3);
    // Refused at once: no retry.
    links.wait_done(t, 3);
    assert_eq!(e.session(t).as_deref(), Some(PI_OLD));
    // Another Terminal runs it.
    let u = e.open("pi", Some(PI_OTHER));
    e.pi_report("finished", PI_OLD, "new", 2);
    links.wait_done(u, 2);
    assert_eq!(e.session(u).as_deref(), Some(PI_OTHER));
}

/// A report older (lower sequence) than one accepted from the same Pi process is refused
/// before it changes anything, also the status; a report of an earlier Pi process of the
/// same run is refused; a new Pi process in the run starts its own order.
#[test]
fn pi_older_report_is_refused() {
    let (mut e, links) = env_links();
    let t = e.open("pi", Some(PI_OLD));
    make_pi_session(&e.h, &e.cwd, PI_NEW, &e.cwd);
    make_pi_session(&e.h, &e.cwd, PI_OTHER, &e.cwd);
    assert_eq!(e.pi_report("working", PI_NEW, "resume", 5), 0);
    Env::wait_session(&mut e.c, t, PI_NEW);
    assert_eq!(e.pi_report("finished", PI_NEW, "resume", 5), 0);
    e.wait(t, Some(Finished));
    let checked = links.count(t);
    // Older: refused, no status change, not even checked.
    assert_eq!(e.pi_report("working", PI_OTHER, "resume", 4), 1);
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(e.now(t), Some(Finished));
    assert_eq!(links.count(t), checked);
    assert_eq!(e.session(t).as_deref(), Some(PI_NEW));
    // A new Pi process in the same run (a wrapper started Pi again) starts fresh.
    assert_eq!(
        e.pi_report_from("inc-b", "finished", PI_OTHER, "resume", 1),
        0
    );
    Env::wait_session(&mut e.c, t, PI_OTHER);
    // The earlier process is refused from now on, whatever its number.
    assert_eq!(
        e.pi_report_from("inc-a", "working", PI_NEW, "resume", 99),
        1
    );
    assert_eq!(e.now(t), Some(Finished));
    assert_eq!(e.session(t).as_deref(), Some(PI_OTHER));
}

/// A Pi report without incarnation and sequence never moves the Terminal (its status still
/// counts), and never links a file-less `new`.
#[test]
fn pi_session_change_needs_incarnation_and_sequence() {
    let (mut e, links) = env_links();
    pi_storage(&e.h);
    let t = e.open("pi", Some(PI_OLD));
    make_pi_session(&e.h, &e.cwd, PI_NEW, &e.cwd);
    assert_eq!(e.pi_report_from("", "working", PI_NEW, "resume", 0), 0);
    e.wait(t, Some(Working));
    links.wait_done(t, 1);
    assert_eq!(e.pi_report_from("", "finished", PI_OTHER, "new", 0), 0);
    links.wait_done(t, 2);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(e.session(t).as_deref(), Some(PI_OLD));
}

/// A session another Terminal runs is not linked, file or no file; neither is one that two
/// files of the Project name.
#[test]
fn pi_link_refused_when_held_or_ambiguous() {
    let (mut e, links) = env_links();
    let u = e.open("pi", Some(PI_NEW));
    let t = e.open("pi", Some(PI_OLD));
    make_pi_session(&e.h, &e.cwd, PI_NEW, &e.cwd);
    assert_eq!(e.pi_report("finished", PI_NEW, "resume", 2), 0);
    links.wait_done(t, 1);
    assert_eq!(e.session(t).as_deref(), Some(PI_OLD));
    assert_eq!(e.session(u).as_deref(), Some(PI_NEW));
    let p = make_pi_session(&e.h, &e.cwd, PI_OTHER, &e.cwd);
    fs::copy(&p, p.with_file_name("copy.jsonl")).unwrap();
    assert_eq!(e.pi_report("finished", PI_OTHER, "resume", 3), 0);
    links.wait_done(t, 2);
    assert_eq!(e.session(t).as_deref(), Some(PI_OLD));
}

/// Files Pi would not open for this Terminal never link it.
#[test]
fn pi_session_report_validation() {
    let (mut e, links) = env_links();
    let t = e.open("pi", Some(PI_OLD));
    let other = e.h.project("other");
    // Its header names another directory.
    make_pi_session(&e.h, &e.cwd, PI_NEW, &other);
    e.pi_report("finished", PI_NEW, "resume", 2);
    links.wait_done(t, 1);
    // A symlinked file.
    let real = make_pi_session(&e.h, &other, PI_OTHER, &e.cwd);
    let dir =
        e.h.home()
            .join(".pi/agent/sessions")
            .join(xshell_core::pi::session_dir_name(&e.cwd.to_string_lossy()));
    std::os::unix::fs::symlink(&real, dir.join(format!("x_{PI_OTHER}.jsonl"))).unwrap();
    e.pi_report("finished", PI_OTHER, "resume", 3);
    // A symlink cannot be told: looked for again at the retry, then dropped.
    links.wait_done(t, 3);
    // An id that is no session id: dropped by the client, the status still counts.
    e.pi_report("working", "../x", "resume", 4);
    e.wait(t, Some(Working));
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(e.session(t).as_deref(), Some(PI_OLD));
    // A Desktop's update still works: no report was the agent's.
    e.update(t, Some(PI_NEW), None).unwrap();
}

/// The session the Terminal runs needs no file: the start's own report makes it the
/// agent's, and a Desktop then cannot move the Terminal elsewhere.
#[test]
fn pi_current_session_needs_no_file() {
    let (mut e, links) = env_links();
    let t = e.open("pi", Some(PI_OLD));
    e.pi_report("finished", PI_OLD, "startup", 1);
    links.wait_done(t, 1);
    assert!(e.update(t, Some(PI_NEW), None).is_err());
}

/// A Terminal whose directory is a symlink to the Project: Pi works in the real path and
/// keeps the session under its name.
#[test]
fn pi_link_follows_a_symlinked_project() {
    let mut e = env();
    let link = e.h.home().join("proj-link");
    std::os::unix::fs::symlink(&e.cwd, &link).unwrap();
    let mut s = spec(&link, "pi", Some(PI_OLD));
    s.cwd = link.to_string_lossy().into_owned();
    let t = e.open_spec(s);
    make_pi_session(&e.h, &e.cwd, PI_NEW, &e.cwd);
    e.pi_report("finished", PI_NEW, "resume", 2);
    Env::wait_session(&mut e.c, t, PI_NEW);
}

/// C6: a report still waiting when the Daemon stops gracefully is resolved before the last
/// save: Pi's `/new` right before a restart comes back as the new chat.
#[test]
fn pi_new_report_waiting_at_a_graceful_stop_is_resolved() {
    let (mut e, links) = env_links_with(|c| c.last_line_retry = Duration::from_secs(60));
    pi_storage(&e.h);
    let t = e.open("pi", Some(PI_OLD));
    e.pi_report("finished", PI_NEW, "new", 2);
    links.wait_done(t, 1);
    assert_eq!(e.session(t).as_deref(), Some(PI_OLD));
    e.restart(|_| {});
    assert_eq!(e.pi_session_arg(), PI_NEW);
}

/// C6: a Relaunch resolves the Terminal's waiting report before it starts the replacement,
/// also while the worker's own check of it is held.
#[test]
fn relaunch_resolves_a_waiting_report_first() {
    let (mut e, links) = env_links_with(|c| c.last_line_retry = Duration::from_secs(60));
    make_jsonl(&e.h, &e.cwd, SID);
    let t = e.open("claude", Some(SID));
    make_jsonl(&e.h, &e.cwd, CLAUDE_NEW);
    let (held, release) = links.arm();
    let transcript = e.claude_file(CLAUDE_NEW);
    e.claude_session_start(CLAUDE_NEW, "resume", &e.cwd.clone(), &transcript);
    held.recv_timeout(T).unwrap();
    assert_eq!(e.session(t).as_deref(), Some(SID));
    let n = e.fake.pids().len();
    e.c.request(&ClientMsg::TermRelaunch {
        terminal: t,
        skip_permissions: Some(true),
        startup_parameters: None,
    })
    .unwrap();
    e.fake.wait_pids(n + 1);
    release.send(()).unwrap();
    let argv = e.argv();
    let i = argv.iter().position(|a| a == "--resume").expect("--resume");
    assert_eq!(argv[i + 1], CLAUDE_NEW, "{argv:?}");
}

/// A link whose save fails is undone and is not the agent's.
#[test]
fn a_link_that_cannot_be_saved_is_not_linked() {
    let (mut e, links) = env_links();
    let t = e.open("pi", Some(PI_OLD));
    make_pi_session(&e.h, &e.cwd, PI_NEW, &e.cwd);
    let dir = e.h.paths().state.parent().unwrap().to_path_buf();
    let mode = fs::metadata(&dir).unwrap().permissions().mode();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
    e.pi_report("finished", PI_NEW, "resume", 2);
    links.wait_done(t, 1);
    fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
    assert_eq!(e.session(t).as_deref(), Some(PI_OLD));
    // Not the agent's: a Desktop's update still works.
    e.update(t, Some(PI_OTHER), None).unwrap();
}

/// Claude Code's `SessionStart` after an in-app `/resume`, `/clear` or `/branch` links the
/// Terminal at once, before any prompt, and never changes its status, attention or push
/// state, whatever the status is.
#[test]
fn claude_session_start_moves_the_terminal_without_a_prompt() {
    for status in [None, Some(Working), Some(NeedsYou), Some(Finished)] {
        let mut e = env();
        make_jsonl(&e.h, &e.cwd, SID);
        let t = e.open("claude", Some(SID));
        match status {
            None => {}
            Some(Working) => e.claude_hook_in("UserPromptSubmit", SID),
            Some(NeedsYou) => e.claude_hook_in("Notification", SID),
            Some(_) => {
                e.claude_hook_in("UserPromptSubmit", SID);
                e.wait(t, Some(Working));
                e.claude_hook_in("Stop", SID);
            }
        }
        let before = e.wait(t, status);
        let attention = e.attention_info(t).completion_attention;
        for (i, source) in ["resume", "clear", "fork"].iter().enumerate() {
            let sid = format!("aaaaaaaa-bbbb-4ccc-8ddd-00000000000{i}");
            make_jsonl(&e.h, &e.cwd, &sid);
            let transcript = e.claude_file(&sid);
            e.claude_session_start(&sid, source, &e.cwd.clone(), &transcript);
            Env::wait_session(&mut e.c, t, &sid);
        }
        let after = e.info(t);
        assert_eq!(
            (after.agent_status, after.status_at_ms),
            (before.agent_status, before.status_at_ms),
            "{status:?}"
        );
        assert_eq!(e.attention_info(t).completion_attention, attention);
    }
}

/// A `SessionStart` whose input is not this Terminal's top-level session links nothing: a
/// foreign working directory, a subagent's transcript, the `startup` source.
#[test]
fn claude_session_start_validation() {
    let (mut e, links) = env_links();
    make_jsonl(&e.h, &e.cwd, SID);
    let t = e.open("claude", Some(SID));
    // Another Project's session (its file lives there, not here).
    let other = e.h.project("other");
    make_jsonl(&e.h, &other, CLAUDE_NEW);
    let foreign =
        e.h.home()
            .join(".claude/projects")
            .join(encode_project_name(&other.to_string_lossy()))
            .join(format!("{CLAUDE_NEW}.jsonl"));
    e.claude_session_start(CLAUDE_NEW, "resume", &other, &foreign);
    // Its working directory is not the Terminal's: refused at once.
    links.wait_done(t, 1);
    assert_eq!(e.session(t).as_deref(), Some(SID));
    // A subagent-shaped transcript and the startup source: the client sends nothing.
    make_jsonl(&e.h, &e.cwd, CLAUDE_NEW);
    let sub = e
        .claude_file(SID)
        .with_extension("")
        .join("subagents")
        .join(format!("{CLAUDE_NEW}.jsonl"));
    e.claude_session_start(CLAUDE_NEW, "resume", &e.cwd.clone(), &sub);
    let transcript = e.claude_file(CLAUDE_NEW);
    e.claude_session_start(CLAUDE_NEW, "startup", &e.cwd.clone(), &transcript);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(links.count(t), 1);
    assert_eq!(e.session(t).as_deref(), Some(SID));
    assert_eq!(e.info(t).agent_status, None);
}

/// The `SessionStart` command fails closed: no input, input that is not JSON, or another
/// hook's input sends nothing at all (never a finished), so no status, attention or link.
#[test]
fn claude_session_start_command_fails_closed() {
    let (mut e, links) = env_links();
    make_jsonl(&e.h, &e.cwd, SID);
    let t = e.open("claude", Some(SID));
    e.claude_hook_in("UserPromptSubmit", SID);
    let before = e.wait(t, Some(Working));
    links.wait_done(t, 1); // the prompt's own report of its session
    let attention = e.attention_info(t).completion_attention;
    let cmd = e.claude_settings()["hooks"]["SessionStart"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .to_string();
    let stop = serde_json::json!({"session_id": SID, "hook_event_name": "Stop", "cwd": e.cwd});
    for input in ["", "not json", "{}", &stop.to_string()] {
        e.run(&format!("printf '%s' {} | {cmd}", posix_quote(input)));
    }
    // And with no stdin at all.
    e.run(&format!("{cmd} < /dev/null"));
    std::thread::sleep(Duration::from_millis(500));
    let after = e.info(t);
    assert_eq!(
        (after.agent_status, after.status_at_ms),
        (before.agent_status, before.status_at_ms)
    );
    assert_eq!(e.attention_info(t).completion_attention, attention);
    assert_eq!(links.count(t), 1);
}

/// C6: a report that arrives while a stop resolves the waiting reports is refused (the hook
/// client sees the refusal), never acknowledged and then lost.
#[test]
fn a_report_after_a_stop_closed_reports_is_refused() {
    let late: Arc<Mutex<Option<Vec<String>>>> = Arc::default();
    let code: Arc<Mutex<Option<Option<i32>>>> = Arc::default();
    let (l, c) = (late.clone(), code.clone());
    let hook = TestHook(Arc::new(move |_, p| {
        if p == TestPoint::LinksClosed {
            if let Some(args) = l.lock().unwrap().take() {
                let st = std::process::Command::new(bin())
                    .args(args)
                    .status()
                    .unwrap();
                *c.lock().unwrap() = Some(st.code());
            }
        }
        false
    }));
    let mut e = env_with(|c| c.test_hook = Some(hook));
    let t = e.open("pi", Some(PI_OLD));
    make_pi_session(&e.h, &e.cwd, PI_NEW, &e.cwd);
    let id = format!("{t}.{}", e.run_id());
    *late.lock().unwrap() = Some(
        [
            "event",
            "--strict",
            "--socket",
            &e.srv.socket.to_string_lossy(),
            &id,
            "finished",
            "--session",
            PI_NEW,
            "--incarnation",
            "inc-a",
            "--seq",
            "2",
        ]
        .map(String::from)
        .to_vec(),
    );
    e.restart(|_| {});
    assert_eq!(
        *code.lock().unwrap(),
        Some(Some(1)),
        "the late report is refused"
    );
    assert_eq!(e.pi_session_arg(), PI_OLD);
}

/// A link whose save puts the new state file in place but cannot make it durable (the
/// directory sync after the rename fails) counts (A20): the record was installed with the
/// save, so memory and the state file agree, and a restart resumes the new session.
#[test]
fn a_link_whose_save_is_not_durable_still_counts() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let links = Links::default();
    let lh = links.hook();
    let fail = Arc::new(AtomicUsize::new(0));
    let f = fail.clone();
    let hook = TestHook(Arc::new(move |id, p| {
        if p == TestPoint::StateDirectorySync {
            return f
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok();
        }
        (lh.0)(id, p)
    }));
    let mut e = env_with(|c| {
        c.last_line_retry = Duration::from_millis(300);
        c.test_hook = Some(hook);
    });
    let t = e.open("pi", Some(PI_OLD));
    make_pi_session(&e.h, &e.cwd, PI_NEW, &e.cwd);
    // The link's one staged save fails after the rename.
    fail.store(1, Ordering::SeqCst);
    e.pi_report("finished", PI_NEW, "resume", 2);
    links.wait_done(t, 1);
    assert_eq!(fail.load(Ordering::SeqCst), 0);
    assert_eq!(e.session(t).as_deref(), Some(PI_NEW));
    assert!(fs::read_to_string(e.h.paths().state)
        .unwrap()
        .contains(PI_NEW));
    e.restart(|_| {});
    assert_eq!(e.pi_session_arg(), PI_NEW);
}

/// A link whose save fails before anything is put in place changes nothing (A20): the
/// record keeps the old session in memory and on disk, and nobody was told of the new one.
#[cfg(unix)]
#[test]
fn a_link_whose_save_fails_changes_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let links = Links::default();
    let mut e = env_with(|c| {
        c.last_line_retry = Duration::from_millis(300);
        c.test_hook = Some(links.hook());
    });
    let t = e.open("pi", Some(PI_OLD));
    make_pi_session(&e.h, &e.cwd, PI_NEW, &e.cwd);
    let state = e.h.paths().state;
    let before = fs::read(&state).unwrap();
    let dir = state.parent().unwrap().to_path_buf();
    // No temporary file can be created next to the state file.
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
    e.pi_report("finished", PI_NEW, "resume", 2);
    links.wait_done(t, 1);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(e.session(t).as_deref(), Some(PI_OLD));
    assert_eq!(fs::read(&state).unwrap(), before);
}

/// A report refused while a Relaunch had reports closed is taken when the Relaunch fails,
/// so the Terminal does not stay on the old session.
#[test]
fn a_report_refused_during_a_failed_relaunch_is_taken_afterwards() {
    type Late = Arc<Mutex<Option<(Uuid, Vec<String>)>>>;
    let late: Late = Arc::default();
    let code: Arc<Mutex<Option<Option<i32>>>> = Arc::default();
    let links = Links::default();
    let lh = links.hook();
    let (l, c) = (late.clone(), code.clone());
    let hook = TestHook(Arc::new(move |id, p| {
        if p == TestPoint::LinksClosed {
            let mut g = l.lock().unwrap();
            if g.as_ref().is_some_and(|(t, _)| *t == id) {
                let (_, args) = g.take().unwrap();
                let st = std::process::Command::new(bin())
                    .args(args)
                    .status()
                    .unwrap();
                *c.lock().unwrap() = Some(st.code());
            }
        }
        (lh.0)(id, p)
    }));
    let mut e = env_with(|c| {
        c.last_line_retry = Duration::from_millis(300);
        c.test_hook = Some(hook);
    });
    make_jsonl(&e.h, &e.cwd, SID);
    let t = e.open("claude", Some(SID));
    make_jsonl(&e.h, &e.cwd, CLAUDE_NEW);
    let id = format!("{t}.{}", e.run_id());
    *late.lock().unwrap() = Some((
        t,
        [
            "event",
            "--strict",
            "--socket",
            &e.srv.socket.to_string_lossy(),
            &id,
            "working",
            "--session",
            CLAUDE_NEW,
        ]
        .map(String::from)
        .to_vec(),
    ));
    // The replacement cannot start: its working directory is gone.
    fs::remove_dir_all(&e.cwd).unwrap();
    let r = e.c.request(&ClientMsg::TermRelaunch {
        terminal: t,
        skip_permissions: Some(true),
        startup_parameters: None,
    });
    assert!(r.is_err(), "{r:?}");
    assert_eq!(*code.lock().unwrap(), Some(Some(1)), "refused while closed");
    Env::wait_session(&mut e.c, t, CLAUDE_NEW);
}

/// A Claude Terminal started through a symlink: Claude Code works in the real directory and
/// keeps its sessions under that Project key. The resume decision and the link look there.
#[test]
fn claude_through_a_symlinked_cwd_resumes_and_links_under_the_real_key() {
    let mut e = env();
    let link = e.h.home().join("app-link");
    std::os::unix::fs::symlink(&e.cwd, &link).unwrap();
    make_jsonl(&e.h, &e.cwd, SID);
    let t = e.open_spec(spec(&link, "claude", Some(SID)));
    let argv = e.argv();
    let i = argv.iter().position(|a| a == "--resume").expect("--resume");
    assert_eq!(argv[i + 1], SID, "{argv:?}");
    // `/resume` inside Claude Code: its SessionStart names the real directory.
    make_jsonl(&e.h, &e.cwd, CLAUDE_NEW);
    let transcript = e.claude_file(CLAUDE_NEW);
    e.claude_session_start(CLAUDE_NEW, "resume", &e.cwd.clone(), &transcript);
    Env::wait_session(&mut e.c, t, CLAUDE_NEW);
    e.restart(|_| {});
    let argv = e.argv();
    let i = argv.iter().position(|a| a == "--resume").expect("--resume");
    assert_eq!(argv[i + 1], CLAUDE_NEW, "{argv:?}");
}

// ── Startup Parameters follow a session link (xshell#141, P-7) ─────────────────

fn with_params(mut s: LaunchSpec, skip: bool, params: &[&str]) -> LaunchSpec {
    s.skip_permissions = skip.then_some(true);
    s.startup_parameters = Some(params.iter().map(|p| p.to_string()).collect());
    s
}

/// The session settings entry of `sid` in the state file.
fn stored(h: &TestHome, sid: &str) -> Option<Value> {
    h.state_json()["sessionSettings"]
        .as_array()?
        .iter()
        .find(|e| e["sessionId"] == sid)
        .cloned()
}

/// `/new` in a Claude Terminal with Startup Parameters: the Terminal keeps them, the new
/// session gets an entry in the same save, the old session keeps its own, and a Relaunch
/// resumes the new session with them.
#[test]
fn claude_hook_session_move_keeps_parameters_and_stores_them() {
    let mut e = env();
    make_jsonl(&e.h, &e.cwd, SID);
    let t = e.open_spec(with_params(
        spec(&e.cwd, "claude", Some(SID)),
        true,
        &["--model opus"],
    ));
    assert!(
        e.argv().ends_with(&["--model".into(), "opus".into()]),
        "{:?}",
        e.argv()
    );
    make_jsonl(&e.h, &e.cwd, CLAUDE_NEW);
    e.claude_hook_in("Stop", CLAUDE_NEW);
    let i = Env::wait_session(&mut e.c, t, CLAUDE_NEW);
    assert_eq!(i.spec.startup_parameters, Some(vec!["--model opus".into()]));
    assert_eq!(i.spec.skip_permissions, Some(true));
    let new = stored(&e.h, CLAUDE_NEW).expect("an entry for the new session");
    assert_eq!(
        new["startupParameters"],
        serde_json::json!(["--model opus"])
    );
    assert_eq!(new["skipPermissions"], Value::Bool(true));
    assert!(
        stored(&e.h, SID).is_some(),
        "the old session keeps its entry"
    );
    let n = e.fake.pids().len();
    e.c.request(&ClientMsg::TermRelaunch {
        terminal: t,
        skip_permissions: None,
        startup_parameters: Some(vec!["--model opus".into(), "--effort high".into()]),
    })
    .unwrap();
    e.fake.wait_pids(n + 1);
    let argv = e.argv();
    let i = argv.iter().position(|a| a == "--resume").expect("--resume");
    assert_eq!(argv[i + 1], CLAUDE_NEW, "{argv:?}");
    assert!(argv.ends_with(&[
        "--model".into(),
        "opus".into(),
        "--effort".into(),
        "high".into()
    ]));
    assert!(argv.contains(&"--dangerously-skip-permissions".to_string()));
}

/// Codex's notify links a Terminal with Startup Parameters to its thread: the thread gets
/// the Terminal's settings.
#[test]
fn codex_link_keeps_parameters() {
    let mut e = env();
    let t = e.open_spec(with_params(spec(&e.cwd, "codex", None), false, &["-m o3"]));
    // A new chat has no session: nothing stored yet.
    assert!(e.h.state_json()["sessionSettings"]
        .as_array()
        .is_none_or(|a| a.is_empty()));
    e.rollout(CODEX_A, "Built.");
    e.turn_end(CODEX_A);
    let i = Env::wait_session(&mut e.c, t, CODEX_A);
    assert_eq!(i.spec.startup_parameters, Some(vec!["-m o3".into()]));
    let entry = stored(&e.h, CODEX_A).expect("the thread's entry");
    assert_eq!(entry["agent"], "codex");
    assert_eq!(entry["startupParameters"], serde_json::json!(["-m o3"]));
}

/// Pi's report links a Terminal with Startup Parameters: the new session gets them, and a
/// restore resumes it with them.
#[test]
fn pi_session_link_keeps_parameters() {
    let mut e = env();
    let t = e.open_spec(with_params(
        spec(&e.cwd, "pi", Some(PI_OLD)),
        false,
        &["--thinking high"],
    ));
    make_pi_session(&e.h, &e.cwd, PI_NEW, &e.cwd);
    e.pi_report("finished", PI_NEW, "resume", 2);
    Env::wait_session(&mut e.c, t, PI_NEW);
    let entry = stored(&e.h, PI_NEW).expect("the new session's entry");
    assert_eq!(
        entry["startupParameters"],
        serde_json::json!(["--thinking high"])
    );
    assert!(stored(&e.h, PI_OLD).is_some());
    e.restart(|_| {});
    assert_eq!(e.pi_session_arg(), PI_NEW);
    assert!(e.argv().ends_with(&["--thinking".into(), "high".into()]));
}

/// Review finding 6: a Claude hook (or a Codex notify) naming a session another live
/// Terminal runs is refused and logged, like Pi's: never two agents on one session.
#[test]
fn claude_hook_onto_a_held_session_is_refused() {
    let (mut e, links) = env_links();
    make_jsonl(&e.h, &e.cwd, SID);
    make_jsonl(&e.h, &e.cwd, SID_B);
    let _a = e.open("claude", Some(SID));
    let b = e.open("claude", Some(SID_B));
    e.claude_hook_in("Stop", SID);
    links.wait_done(b, 1);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(e.session(b).as_deref(), Some(SID_B));
}

#[test]
fn codex_link_onto_a_held_session_is_refused() {
    let (mut e, links) = env_links();
    let a = e.open("codex", None);
    e.rollout(CODEX_A, "Built.");
    e.turn_end(CODEX_A);
    Env::wait_session(&mut e.c, a, CODEX_A);
    let b = e.open("codex", None);
    e.turn_end(CODEX_A);
    links.wait_done(b, 1);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(e.session(b), None);
    assert_eq!(e.session(a).as_deref(), Some(CODEX_A));
}
