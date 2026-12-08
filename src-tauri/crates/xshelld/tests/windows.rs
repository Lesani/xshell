#![cfg(windows)]
//! The GUI-bound Daemon on Windows (#24) as real processes: the named pipe, ConPTY
//! Terminals in their Job Objects, the ways it ends (the stop event, the parent's exit, the
//! Desktop's job), restore, Agent Status hooks over the pipe, and the hostlink dialers.
//!
//! Fake agents are `.cmd` files on the Daemon's PATH; `ping -n 600 127.0.0.1` is the sleeper.
//! A test that needs a parent other than the test process re-runs this binary as
//! [`helper_gui_parent`].

mod win;

use std::fs;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;
use win::*;
use xshell_core::launch::LaunchSpec;
use xshell_hostlink::{
    CancelToken, Dialer, LocalDaemon, LocalDaemonConfig, LocalDialer, NamedPipeDialer,
};
use xshell_protocol::msg::{
    AgentStatus, ClientMsg, ReplyState, ReplyStatusEntry, ReturnReason, ServerMsg, SubmitAccepted,
    SUBMIT_NOT_CHAT, SUBMIT_NO_VT_INPUT, SUBMIT_UNSUPPORTED,
};

/// A unique word a fake agent prints, so a test matches its output and not argv text.
fn nonce() -> String {
    format!("NONCE{}", &Uuid::new_v4().simple().to_string()[..12])
}

/// PowerShell starting `ping` detached (a console of its own, so only the Job reaches it)
/// and writing its pid to `pidfile`.
fn detached_ping(pidfile: &Path) -> String {
    format!(
        "powershell -NoProfile -NonInteractive -Command \"(Start-Process -FilePath ping \
         -ArgumentList '-n','600','127.0.0.1' -WindowStyle Hidden -PassThru).Id | \
         Out-File -Encoding ascii '{}'\"",
        pidfile.display()
    )
}

const SLEEP: &str = "ping -n 600 127.0.0.1 >NUL";

/// A fake `claude` that prints `word`, starts a detached `ping` (pid in `pidfile`), then
/// sleeps.
fn claude_with_descendant(h: &TestHome, word: &str, pidfile: &Path) {
    h.script(
        "claude",
        &format!("echo {word}\n{}\n{SLEEP}", detached_ping(pidfile)),
    );
}

fn exit_code(c: &mut Client, t: Uuid) -> i32 {
    match c.expect_msg(
        "term.exit",
        |m| matches!(m, ServerMsg::TermExit { terminal, .. } if *terminal == t),
    ) {
        ServerMsg::TermExit { code, .. } => code,
        _ => unreachable!(),
    }
}

// ── The parent stand-in ───────────────────────────────────────────────────

/// Not a test unless `XSHELLD_WIN_HELPER` is set: then it is a Desktop stand-in. `job`
/// starts the Daemon through hostlink's `LocalDaemon` (inside its Job Object); `bare`
/// starts `serve --gui-bound` itself, with no job. It writes the Daemon's pid to
/// `$XSHELLD_WIN_HELPER_DIR\daemon.pid` and sleeps until killed.
#[test]
fn helper_gui_parent() {
    let Ok(mode) = std::env::var("XSHELLD_WIN_HELPER") else {
        return;
    };
    let dir = std::path::PathBuf::from(std::env::var_os("XSHELLD_WIN_HELPER_DIR").unwrap());
    let env = |k: &str| std::env::var_os(k).unwrap();
    let pid = match mode.as_str() {
        "job" => {
            let d = LocalDaemon::new(LocalDaemonConfig {
                bin: bin().into(),
                env: vec![],
                home: env("XSHELLD_HOME").into(),
                socket: env("XSHELLD_SOCKET").into(),
                version: "1.5.0".into(),
                build: None,
            })
            .unwrap();
            let pid = d.ensure_spawned().unwrap();
            // Kept alive (and with it the job) until this process is killed.
            std::mem::forget(d);
            pid
        }
        _ => {
            let c = Command::new(bin())
                .args(["serve", "--gui-bound", "--parent-pid"])
                .arg(std::process::id().to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(DAEMON_FLAGS)
                .spawn()
                .unwrap();
            let pid = c.id();
            std::mem::forget(c);
            pid
        }
    };
    fs::write(dir.join("daemon.pid"), pid.to_string()).unwrap();
    std::thread::sleep(Duration::from_secs(600));
}

/// A running [`helper_gui_parent`] and the pid of the Daemon it started.
struct Helper {
    child: std::process::Child,
    daemon: u32,
}

impl Helper {
    fn start(h: &TestHome, mode: &str, extra: &[(&str, &str)]) -> Helper {
        let dir = h.dir.path().join(format!("helper-{mode}"));
        fs::create_dir_all(&dir).unwrap();
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args([
            "--exact",
            "helper_gui_parent",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("XSHELLD_WIN_HELPER", mode)
        .env("XSHELLD_WIN_HELPER_DIR", &dir)
        .env("XSHELLD_HOME", h.home())
        .env("XSHELLD_SOCKET", &h.pipe)
        .env("PATH", h.path_env())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DAEMON_FLAGS);
        for (k, v) in extra {
            c.env(k, v);
        }
        let child = c.spawn().unwrap();
        let daemon = read_pid_file(&dir.join("daemon.pid"));
        Helper { child, daemon }
    }

    /// Kill the stand-in as a crash would (no cleanup of its own).
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        self.kill();
        if !wait_dead(self.daemon, Duration::from_secs(15)) {
            kill_pid(self.daemon);
        }
    }
}

// ── The pipe and ConPTY ───────────────────────────────────────────────────

#[test]
fn pipe_serves_hello_and_terminals() {
    let h = TestHome::new();
    let _d = Daemon::start(&h);
    let mut c = Client::connect(&h.pipe);
    let (hello, list) = c.hello();
    assert_eq!(hello.version, env!("CARGO_PKG_VERSION"));
    assert!(list.is_empty());
    // A second Desktop at the same time.
    let mut c2 = Client::connect(&h.pipe);
    assert!(c2.hello().1.is_empty());
}

// ── First messages (#37) ──────────────────────────────────────────────────

const SID: &str = "11111111-2222-3333-4444-555555555555";

/// The cmd-shim npm writes for a package's bin, running `<rel>` (relative to the shim's
/// directory) with node. Verbatim npm `cmd-shim` output apart from the script path.
fn npm_shim(rel: &str) -> String {
    format!(
        "@ECHO off\r\n\
         GOTO start\r\n\
         :find_dp0\r\n\
         SET dp0=%~dp0\r\n\
         EXIT /b\r\n\
         :start\r\n\
         SETLOCAL\r\n\
         CALL :find_dp0\r\n\
         \r\n\
         IF EXIST \"%dp0%\\node.exe\" (\r\n\
         \x20 SET \"_prog=%dp0%\\node.exe\"\r\n\
         ) ELSE (\r\n\
         \x20 SET \"_prog=node\"\r\n\
         \x20 SET PATHEXT=%PATHEXT:;.JS;=;%\r\n\
         )\r\n\
         \r\n\
         endLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\"  \"%dp0%\\{rel}\" %*\r\n"
    )
}

/// A fake npm-installed agent `bin\<name>.cmd`: its script writes its argv (after node and
/// the script) as JSON to `%FAKE_ARGV%`, prints `%FAKE_NONCE%`, then idles. node.exe comes
/// from PATH (CI installs Node).
fn npm_agent(h: &TestHome, name: &str) {
    let rel = format!("node_modules\\fake-{name}\\cli.js");
    let js = h.bin_dir().join(&rel);
    fs::create_dir_all(js.parent().unwrap()).unwrap();
    fs::write(
        &js,
        "const fs = require('fs');\n\
         fs.writeFileSync(process.env.FAKE_ARGV, JSON.stringify(process.argv.slice(2)));\n\
         console.log(process.env.FAKE_NONCE);\n\
         setInterval(() => {}, 1 << 30);\n",
    )
    .unwrap();
    fs::write(h.bin_dir().join(format!("{name}.cmd")), npm_shim(&rel)).unwrap();
}

/// The Daemon environment the fake npm agents report through.
fn fake_env(argv: &Path, word: &str) -> Vec<(String, String)> {
    vec![
        ("FAKE_ARGV".into(), argv.to_string_lossy().into_owned()),
        ("FAKE_NONCE".into(), word.into()),
    ]
}

fn start_fake(h: &TestHome, argv: &Path, word: &str, extra: &[(&str, &str)]) -> Daemon {
    let env = fake_env(argv, word);
    let mut all: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    all.extend_from_slice(extra);
    Daemon::start_with(h, &all)
}

fn open_first(
    c: &mut Client,
    t: Uuid,
    launch: LaunchSpec,
    msg: &str,
) -> Result<serde_json::Value, String> {
    let ClientMsg::TermOpen { mut spec } = open_msg(t, launch) else {
        unreachable!()
    };
    spec.first_message = Some(msg.into());
    c.request(&ClientMsg::TermOpen { spec })
}

/// The argv a fake npm agent wrote, once it is complete JSON.
fn read_argv(p: &Path) -> Vec<String> {
    let mut got = None;
    assert!(
        wait_until(T, || {
            got = fs::read(p)
                .ok()
                .and_then(|b| serde_json::from_slice::<Vec<String>>(&b).ok());
            got.is_some()
        }),
        "{} was never written",
        p.display()
    );
    got.unwrap()
}

/// Every character `cmd.exe` or a batch file would act on, a CRLF and an LF, non-ASCII text,
/// and a command that would create `canary` if anything parsed the message.
fn hostile_message(canary: &Path) -> String {
    format!(
        "a & b | c < d > e ^ f %PATH% !x! \"q\" 'y' \\\\tail\\\\ \r\nline2\nline3 é 🚀 & echo pwned > {}",
        canary.display()
    )
}

fn claude_new_chat(cwd: &Path) -> LaunchSpec {
    LaunchSpec {
        session_id: Some(SID.into()),
        ..claude_spec(cwd)
    }
}

#[test]
fn first_message_advertised_on_windows() {
    let h = TestHome::new();
    let _d = Daemon::start(&h);
    let mut c = Client::connect(&h.pipe);
    let (hello, _) = c.hello();
    assert!(
        hello.capabilities.iter().any(|c| c == "term.first-message"),
        "{:?}",
        hello.capabilities
    );
}

/// W1 (Lesani/xshell#40, fine-windows-replies step 4, B3, A6): a Windows Daemon from build
/// 22631 offers `term.submit` (not `term.submit-files`) and takes replies for Claude Code
/// only, by launch identity. Through the Desktop's own connection (the pipe): a reply to a
/// Codex Terminal is refused at admission with `no-vt-input`; one to a Claude Code
/// Terminal is queued and waits while its screen shows no composer (here a script printing
/// a word), and is cancelled with nothing typed; one to a prefixed launch is not a chat.
#[test]
fn submit_offered_for_claude_only_on_windows() {
    let h = TestHome::new();
    let word = nonce();
    for agent in ["claude", "codex"] {
        h.script(agent, &format!("echo {word}\n{SLEEP}"));
    }
    let _d = Daemon::start(&h);
    let mut c = Client::connect(&h.pipe);
    let (hello, _) = c.hello();
    let offered = hello.capabilities.iter().any(|c| c == "term.submit");
    // The VM is build 22631: offered there; a lower build would not be.
    assert_eq!(
        offered,
        xshelld::server::submit_supported(),
        "{:?}",
        hello.capabilities
    );
    assert_eq!(xshelld::server::SUBMIT_MIN_BUILD, 22631);
    assert!(
        !hello.capabilities.iter().any(|c| c == "term.submit-files"),
        "{:?}",
        hello.capabilities
    );
    let reply = |c: &mut Client, t: Uuid, reply: Uuid| {
        c.request(&ClientMsg::TermSubmit {
            reply,
            handled_completion_id: None,
            terminal: t,
            text: "hi".into(),
            files: vec![],
        })
    };
    let want = if offered {
        SUBMIT_NO_VT_INPUT
    } else {
        SUBMIT_UNSUPPORTED
    };
    for agent in ["codex", "claude"] {
        let t = Uuid::new_v4();
        c.open(
            t,
            LaunchSpec {
                agent: (agent != "claude").then(|| agent.to_string()),
                ..claude_spec(&h.project(&format!("p-{agent}")))
            },
        );
        c.attach(t);
        c.output_until(t, &word);
        let id = Uuid::new_v4();
        let got = reply(&mut c, t, id);
        if agent != "claude" || !offered {
            assert_eq!(got, Err(want.to_string()), "{agent}");
            continue;
        }
        // Claude Code by its launch: queued, and it waits (no composer on the screen).
        let state =
            |v: serde_json::Value| serde_json::from_value::<SubmitAccepted>(v).unwrap().state;
        assert_eq!(state(got.expect("queued")), ReplyState::Queued);
        std::thread::sleep(Duration::from_millis(1500));
        let v = c
            .request(&ClientMsg::TermSubmitStatus {
                terminal: t,
                replies: vec![id],
            })
            .unwrap();
        let list: Vec<ReplyStatusEntry> = serde_json::from_value(v).unwrap();
        assert_eq!(list[0].state, ReplyState::Queued, "still waiting");
        let v = c
            .request(&ClientMsg::TermSubmitCancel {
                terminal: t,
                reply: id,
            })
            .unwrap();
        assert_eq!(
            state(v),
            ReplyState::Returned {
                reason: ReturnReason::Cancelled
            }
        );
    }
    if offered {
        let t = Uuid::new_v4();
        c.open(
            t,
            LaunchSpec {
                launch_prefix: Some(vec!["cmd.exe".into(), "/C".into()]),
                ..claude_spec(&h.project("p-prefixed"))
            },
        );
        c.attach(t);
        c.output_until(t, &word);
        assert_eq!(
            reply(&mut c, t, Uuid::new_v4()),
            Err(SUBMIT_NOT_CHAT.to_string())
        );
    }
}

/// Acceptance: the message reaches an npm-installed Claude Code as one argv word, byte for
/// byte, and nothing parses it.
#[test]
fn first_message_reaches_npm_claude_unchanged() {
    let h = TestHome::new();
    npm_agent(&h, "claude");
    let (argv, canary, word) = (
        h.dir.path().join("argv.json"),
        h.dir.path().join("canary.txt"),
        nonce(),
    );
    let _d = start_fake(&h, &argv, &word, &[]);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let msg = hostile_message(&canary);
    let t = Uuid::new_v4();
    open_first(&mut c, t, claude_new_chat(&h.project("p")), &msg).unwrap();
    c.attach(t);
    c.output_until(t, &word);
    let got = read_argv(&argv);
    assert_eq!(got.len(), 6, "{got:?}");
    assert_eq!(got[..3], ["--session-id", SID, "--settings"], "{got:?}");
    assert!(got[3].ends_with("claude-hooks.json"), "{got:?}");
    assert_eq!(got[4..], ["--".to_string(), msg], "{got:?}");
    assert!(!canary.exists());
}

/// The same for Codex, whose `-c` hook overrides carry quotes of their own.
#[test]
fn first_message_reaches_npm_codex_unchanged() {
    let h = TestHome::new();
    npm_agent(&h, "codex");
    let (argv, canary, word) = (
        h.dir.path().join("argv.json"),
        h.dir.path().join("canary.txt"),
        nonce(),
    );
    let _d = start_fake(&h, &argv, &word, &[]);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let msg = hostile_message(&canary);
    let t = Uuid::new_v4();
    let codex = LaunchSpec {
        agent: Some("codex".into()),
        ..claude_spec(&h.project("p"))
    };
    open_first(&mut c, t, codex, &msg).unwrap();
    c.attach(t);
    c.output_until(t, &word);
    let got = read_argv(&argv);
    assert_eq!(got.len(), 10, "{got:?}");
    // The notify command names the Daemon's own executable: read it back as Codex would.
    let notify: toml::Table = toml::from_str(&got[1]).unwrap();
    let exe = notify["notify"][0].as_str().unwrap().to_string();
    let want = xshell_core::agent_status::AgentHooks {
        exe: exe.into(),
        endpoint: String::new(),
        claude_settings: Default::default(),
        pi_extension: None,
    }
    .codex_overrides();
    assert_eq!(got[..8], want[..], "{got:?}");
    assert_eq!(got[8..], ["--".to_string(), msg], "{got:?}");
    assert!(!canary.exists());
}

/// A hand-written batch file can only run through `cmd.exe`: refused, nothing starts.
#[test]
fn first_message_refused_for_unresolvable_agent() {
    let h = TestHome::new();
    let canary = h.dir.path().join("ran.txt");
    h.script(
        "claude",
        &format!("echo ran> \"{}\"\n{SLEEP}", canary.display()),
    );
    let _d = Daemon::start(&h);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let e = open_first(
        &mut c,
        Uuid::new_v4(),
        claude_new_chat(&h.project("p")),
        "hello & echo pwned",
    )
    .unwrap_err();
    assert_eq!(e, xshell_core::direct_exec::not_direct("claude"));
    assert!(Client::connect(&h.pipe).hello().1.is_empty());
    assert!(h.state_ids().is_empty());
    std::thread::sleep(Duration::from_millis(500));
    assert!(!canary.exists());
}

/// Neither the Project directory (`cmd.exe` searches it first) nor PATH entries that would
/// resolve against it are searched: the shim on PATH runs.
#[test]
fn first_message_ignores_cwd_shadow() {
    let h = TestHome::new();
    npm_agent(&h, "claude");
    let p = h.project("p");
    let canary = h.dir.path().join("shadow.txt");
    fs::write(
        p.join("claude.cmd"),
        format!("@echo off\r\necho shadow> \"{}\"\r\n", canary.display()),
    )
    .unwrap();
    fs::create_dir_all(p.join("tools")).unwrap();
    fs::copy(bin(), p.join("tools").join("claude.exe")).unwrap();
    let path = format!("tools;.\\tools;;\\tools;C:tools;{}", h.path_env());
    let (argv, word) = (h.dir.path().join("argv.json"), nonce());
    let _d = start_fake(&h, &argv, &word, &[("PATH", &path)]);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let t = Uuid::new_v4();
    open_first(&mut c, t, claude_new_chat(&p), "hi there").unwrap();
    c.attach(t);
    c.output_until(t, &word);
    assert_eq!(read_argv(&argv)[4..], ["--", "hi there"]);
    assert!(!canary.exists());
}

/// The message is in no list or state file, and a restore runs the plain `cmd.exe /C`
/// launch without it.
#[test]
fn first_message_not_persisted_or_relaunched() {
    let h = TestHome::new();
    npm_agent(&h, "claude");
    let (argv, word) = (h.dir.path().join("argv.json"), nonce());
    let mut d = start_fake(&h, &argv, &word, &[]);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let secret = nonce();
    let msg = format!("remember {secret}");
    let t = Uuid::new_v4();
    open_first(&mut c, t, claude_new_chat(&h.project("p")), &msg).unwrap();
    c.attach(t);
    c.output_until(t, &word);
    assert_eq!(read_argv(&argv)[4..], ["--".to_string(), msg]);
    let state = h
        .home()
        .join(".xshell")
        .join("daemon")
        .join("terminals.json");
    assert!(!fs::read_to_string(&state).unwrap().contains(&secret));
    let (_, list) = Client::connect(&h.pipe).hello();
    assert!(!format!("{list:?}").contains(&secret));
    d.stop();
    assert_eq!(d.wait_exit(T), Some(0));
    drop(d);

    let (argv2, word2) = (h.dir.path().join("argv2.json"), nonce());
    let _d = start_fake(&h, &argv2, &word2, &[]);
    let mut c = Client::connect(&h.pipe);
    let (_, list) = c.hello();
    assert!(list.iter().any(|i| i.terminal == t), "{list:?}");
    let got = read_argv(&argv2);
    assert_eq!(got.len(), 4, "{got:?}");
    assert_eq!(got[..3], ["--session-id", SID, "--settings"], "{got:?}");
    assert!(!format!("{got:?}").contains(&secret));
}

/// A dangling `claude.exe` is no match, and its batch sibling is refused: neither runs.
#[test]
fn first_message_dangling_exe_never_runs_batch_sibling() {
    let h = TestHome::new();
    let canary = h.dir.path().join("batch.txt");
    h.script("claude", &format!("echo batch> \"{}\"", canary.display()));
    let link = h.bin_dir().join("claude.exe");
    if let Err(e) = std::os::windows::fs::symlink_file(h.dir.path().join("gone.exe"), &link) {
        eprintln!("skipped: no symlink privilege here: {e}");
        return;
    }
    let _d = Daemon::start(&h);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let e = open_first(
        &mut c,
        Uuid::new_v4(),
        claude_new_chat(&h.project("p")),
        "hello & echo pwned",
    )
    .unwrap_err();
    assert_eq!(e, xshell_core::direct_exec::not_direct("claude"));
    assert!(Client::connect(&h.pipe).hello().1.is_empty());
    std::thread::sleep(Duration::from_millis(500));
    assert!(!canary.exists());
}

/// A `claude.com` first match is refused: the launcher would run `claude.com.exe` instead.
#[test]
fn first_message_refuses_com() {
    let h = TestHome::new();
    fs::copy(bin(), h.bin_dir().join("claude.com")).unwrap();
    fs::copy(bin(), h.bin_dir().join("claude.com.exe")).unwrap();
    let _d = Daemon::start(&h);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let e = open_first(
        &mut c,
        Uuid::new_v4(),
        claude_new_chat(&h.project("p")),
        "hi there",
    )
    .unwrap_err();
    assert_eq!(e, xshell_core::direct_exec::not_direct("claude"));
    assert!(Client::connect(&h.pipe).hello().1.is_empty());
    assert!(h.state_ids().is_empty());
}

/// A3: a message whose command line would not fit CreateProcess's limit is refused before
/// anything starts; a maximum-size plain message fits and arrives whole.
#[test]
fn first_message_command_line_budget() {
    let h = TestHome::new();
    npm_agent(&h, "claude");
    let (argv, word) = (h.dir.path().join("argv.json"), nonce());
    let _d = start_fake(&h, &argv, &word, &[]);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let max = xshell_core::FIRST_MESSAGE_MAX_BYTES;
    let quotes = format!("{} ", "\"".repeat(max - 1));
    let e = open_first(
        &mut c,
        Uuid::new_v4(),
        claude_new_chat(&h.project("p")),
        &quotes,
    )
    .unwrap_err();
    assert_eq!(e, xshell_core::direct_exec::TOO_LONG);
    assert!(Client::connect(&h.pipe).hello().1.is_empty());
    assert!(!argv.exists());

    let plain = "x ".repeat(max / 2);
    let t = Uuid::new_v4();
    open_first(&mut c, t, claude_new_chat(&h.project("p")), &plain).unwrap();
    c.attach(t);
    c.output_until(t, &word);
    assert_eq!(read_argv(&argv)[4..], ["--".to_string(), plain]);
}

fn with_params(launch: LaunchSpec, params: &[&str]) -> LaunchSpec {
    LaunchSpec {
        startup_parameters: Some(params.iter().map(|p| p.to_string()).collect()),
        ..launch
    }
}

/// Startup Parameters (#141) reach an npm-installed Claude Code as argv words, byte for
/// byte: the launch never crosses `cmd.exe`, so nothing parses them.
#[test]
fn startup_parameters_reach_npm_claude_unchanged() {
    let h = TestHome::new();
    npm_agent(&h, "claude");
    let (argv, word) = (h.dir.path().join("argv.json"), nonce());
    let _d = start_fake(&h, &argv, &word, &[]);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let t = Uuid::new_v4();
    let value = r#"a&b|c%PATH%^"d"!"#;
    c.request(&open_msg(
        t,
        with_params(
            claude_new_chat(&h.project("p")),
            &[&format!("--append-system-prompt '{value}'"), "--model opus"],
        ),
    ))
    .unwrap();
    c.attach(t);
    c.output_until(t, &word);
    assert_eq!(
        read_argv(&argv)[4..],
        ["--append-system-prompt", value, "--model", "opus"]
    );
    // A Relaunch replaces them, still without cmd.exe.
    fs::remove_file(&argv).unwrap();
    c.request(&ClientMsg::TermRelaunch {
        terminal: t,
        skip_permissions: None,
        startup_parameters: Some(vec!["--effort high".into()]),
    })
    .unwrap();
    assert!(read_argv(&argv).ends_with(&["--effort".to_string(), "high".to_string()]));
}

/// A wrapping shell or a launch prefix would cross `cmd.exe` or shell source: refused,
/// nothing starts.
#[test]
fn startup_parameters_refused_for_wrapped_agent_on_windows() {
    let h = TestHome::new();
    npm_agent(&h, "claude");
    let _d = Daemon::start(&h);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let base = with_params(claude_new_chat(&h.project("p")), &["--model opus"]);
    for launch in [
        LaunchSpec {
            shell_id: Some("cmd".into()),
            shell_command: Some("cmd.exe".into()),
            ..base.clone()
        },
        LaunchSpec {
            shell_id: Some("powershell".into()),
            shell_command: Some("powershell.exe".into()),
            ..base.clone()
        },
        LaunchSpec {
            launch_prefix: Some(vec!["cmd.exe".into(), "/C".into()]),
            ..base.clone()
        },
    ] {
        let e = c.request(&open_msg(Uuid::new_v4(), launch)).unwrap_err();
        let r = xshell_protocol::startup_params::Refusal::parse(&e)
            .unwrap_or_else(|| panic!("not a refusal: {e}"));
        assert_eq!(
            r.code,
            xshell_protocol::startup_params::RefusalCode::Wrapped
        );
    }
    assert!(Client::connect(&h.pipe).hello().1.is_empty());
}

/// A hand-written batch file can only run through `cmd.exe`: refused, nothing starts.
#[test]
fn startup_parameters_refused_for_unresolvable_agent() {
    let h = TestHome::new();
    let canary = h.dir.path().join("ran.txt");
    h.script(
        "claude",
        &format!("echo ran> \"{}\"\n{SLEEP}", canary.display()),
    );
    let _d = Daemon::start(&h);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let e = c
        .request(&open_msg(
            Uuid::new_v4(),
            with_params(claude_new_chat(&h.project("p")), &["--model opus"]),
        ))
        .unwrap_err();
    assert_eq!(e, xshell_core::direct_exec::not_direct("claude"));
    std::thread::sleep(Duration::from_millis(500));
    assert!(!canary.exists());
}

#[test]
fn open_attach_input_output_over_conpty() {
    let h = TestHome::new();
    let _d = Daemon::start(&h);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let t = Uuid::new_v4();
    let pid = c.open(t, cmd_spec(&h.project("p")));
    assert!(alive(pid));
    c.attach(t);
    c.marker(t, 4242);
    // A shell that exits by itself: its exit code arrives (the console closes after the exit).
    c.input(t, "exit 3\r");
    assert_eq!(exit_code(&mut c, t), 3);
    assert!(wait_dead(pid, T));
}

/// M2: a process the agent starts at once, detached from its console, is still in the
/// Terminal's job, so closing the Terminal ends it.
#[test]
fn close_ends_terminal_and_detached_grandchild() {
    let h = TestHome::new();
    let word = nonce();
    let pidfile = h.dir.path().join("grandchild.pid");
    claude_with_descendant(&h, &word, &pidfile);
    let _d = Daemon::start(&h);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let t = Uuid::new_v4();
    let pid = c.open(t, claude_spec(&h.project("p")));
    c.attach(t);
    c.output_until(t, &word);
    let gp = read_pid_file(&pidfile);
    let _reap = PidReaper(vec![gp]);
    assert!(alive(gp));
    c.close(t);
    c.terminals_where(|l| l.iter().all(|i| i.terminal != t));
    assert!(wait_dead(pid, T), "the agent survived term.close");
    assert!(
        wait_dead(gp, T),
        "the detached grandchild survived term.close"
    );
}

/// M3: the Terminal gets the PATH the Daemon was given, not the registry's.
#[test]
fn terminals_inherit_the_daemons_path() {
    let h = TestHome::new();
    let word = nonce();
    h.script("xshell-probe", &format!("echo {word}"));
    let _d = Daemon::start(&h);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let t = Uuid::new_v4();
    c.open(t, cmd_spec(&h.project("p")));
    c.attach(t);
    c.input(t, "xshell-probe\r");
    c.output_until(t, &word);
}

/// A start that fails after the console exists (here: the launcher is missing) neither
/// blocks nor leaves anything behind: the Daemon keeps answering.
#[test]
fn failed_start_keeps_the_daemon_responsive() {
    let h = TestHome::new();
    let missing = h.dir.path().join("missing").join("xshelld.exe");
    let mut d = Daemon::start_with(
        &h,
        &[("XSHELLD_TEST_JOB_LAUNCHER", &missing.to_string_lossy())],
    );
    let mut c = Client::connect(&h.pipe);
    c.hello();
    for _ in 0..3 {
        let start = Instant::now();
        let e = c
            .request(&open_msg(Uuid::new_v4(), cmd_spec(&h.project("p"))))
            .unwrap_err();
        assert!(e.contains("failed to start"), "{e}");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
    }
    let mut c2 = Client::connect(&h.pipe);
    let (_, list) = c2.hello();
    assert!(list.is_empty(), "{list:?}");
    d.stop();
    assert_eq!(d.wait_exit(Duration::from_secs(15)), Some(0));
}

/// When the agent exits by itself, what it left in its job (a detached descendant) ends
/// after the grace; the exit code is kept.
#[test]
fn agent_exit_ends_its_detached_descendant() {
    let h = TestHome::new();
    let word = nonce();
    let pidfile = h.dir.path().join("grandchild.pid");
    h.script(
        "claude",
        &format!("echo {word}\n{}\nexit /b 4", detached_ping(&pidfile)),
    );
    let _d = Daemon::start(&h);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let t = Uuid::new_v4();
    c.open(t, claude_spec(&h.project("p")));
    c.attach(t);
    assert_eq!(exit_code(&mut c, t), 4);
    let gp = read_pid_file(&pidfile);
    let _reap = PidReaper(vec![gp]);
    assert!(wait_dead(gp, T), "the descendant outlived the agent's exit");
    let list = c.terminals_where(|l| l.iter().any(|i| i.terminal == t && i.exit_code == Some(4)));
    assert!(!list.is_empty());
}

/// Killing only the launcher (`xshelld job-exec`) still ends the agent's descendants.
#[test]
fn killing_job_exec_ends_descendant() {
    let h = TestHome::new();
    let word = nonce();
    let pidfile = h.dir.path().join("grandchild.pid");
    claude_with_descendant(&h, &word, &pidfile);
    let _d = Daemon::start(&h);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let t = Uuid::new_v4();
    let pid = c.open(t, claude_spec(&h.project("p")));
    c.attach(t);
    c.output_until(t, &word);
    let gp = read_pid_file(&pidfile);
    let _reap = PidReaper(vec![gp]);
    kill_pid(pid);
    exit_code(&mut c, t);
    assert!(wait_dead(gp, T), "the descendant outlived its launcher");
}

// ── How it ends ───────────────────────────────────────────────────────────

/// The Desktop's quit: the stop event ends the Daemon in order, within the bound; its
/// Terminals end, their state stays, the pipe and the lock are released.
#[test]
fn stop_event_shutdown_is_bounded() {
    let h = TestHome::new();
    let word = nonce();
    let pidfile = h.dir.path().join("grandchild.pid");
    claude_with_descendant(&h, &word, &pidfile);
    let mut d = Daemon::start(&h);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let t = Uuid::new_v4();
    let pid = c.open(t, claude_spec(&h.project("p")));
    c.attach(t);
    c.output_until(t, &word);
    let gp = read_pid_file(&pidfile);
    let _reap = PidReaper(vec![gp]);
    let start = Instant::now();
    d.stop();
    assert_eq!(d.wait_exit(Duration::from_secs(15)), Some(0));
    assert!(
        start.elapsed() < Duration::from_secs(12),
        "{:?}",
        start.elapsed()
    );
    assert!(wait_dead(pid, Duration::from_secs(5)));
    assert!(wait_dead(gp, Duration::from_secs(5)));
    c.expect_eof();
    assert_eq!(h.state_ids(), vec![t], "the state file keeps the Terminal");
    let e = xshell_core::pipe::connect(&h.pipe, Instant::now() + T, &|| false).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");
    // The lock is free: the next start serves (and restores the Terminal).
    let _d2 = Daemon::start(&h);
    let mut c2 = Client::connect(&h.pipe);
    let (_, list) = c2.hello();
    assert!(list.iter().any(|i| i.terminal == t), "{list:?}");
}

#[test]
fn restores_terminals_on_next_gui_bound_start() {
    let h = TestHome::new();
    let mut d = Daemon::start(&h);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let t = Uuid::new_v4();
    let old = c.open(t, cmd_spec(&h.project("p")));
    d.stop();
    assert_eq!(d.wait_exit(T), Some(0));
    assert!(wait_dead(old, Duration::from_secs(5)));
    drop(d);
    let _d = Daemon::start(&h);
    let mut c = Client::connect(&h.pipe);
    let (_, list) = c.hello();
    let info = list.iter().find(|i| i.terminal == t).expect("restored");
    let pid = info.pid.expect("relaunched");
    assert_ne!(pid, old);
    assert!(alive(pid));
    c.attach(t);
    c.marker(t, 777);
}

#[test]
fn ends_when_parent_killed() {
    let h = TestHome::new();
    let mut p = Helper::start(&h, "bare", &[]);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let t = Uuid::new_v4();
    let pid = c.open(t, cmd_spec(&h.project("p")));
    c.attach(t);
    c.marker(t, 31);
    p.kill();
    assert!(wait_dead(p.daemon, T), "the Daemon outlived its parent");
    assert!(wait_dead(pid, Duration::from_secs(5)));
    assert!(
        h.log_text().contains("ended: shutting down"),
        "{}",
        h.log_text()
    );
    assert_eq!(h.state_ids(), vec![t], "an orderly exit keeps the state");
}

/// AC2: the Desktop dies (killed, no cleanup) and its parent watch is off: its Job Object
/// alone ends the Daemon, the agent and the agent's detached descendant.
#[test]
fn desktop_killed_job_ends_daemon_and_agents() {
    let h = TestHome::new();
    let word = nonce();
    let pidfile = h.dir.path().join("grandchild.pid");
    claude_with_descendant(&h, &word, &pidfile);
    let mut p = Helper::start(&h, "job", &[("XSHELLD_TEST_NO_PARENT_WATCH", "1")]);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let t = Uuid::new_v4();
    let pid = c.open(t, claude_spec(&h.project("p")));
    c.attach(t);
    c.output_until(t, &word);
    let gp = read_pid_file(&pidfile);
    let _reap = PidReaper(vec![gp, pid]);
    assert!(h.log_text().contains("parent watch disabled"));
    p.kill();
    assert!(
        wait_dead(p.daemon, T),
        "the Daemon outlived the Desktop's job"
    );
    assert!(wait_dead(pid, T), "the agent outlived the Desktop's job");
    assert!(
        wait_dead(gp, T),
        "the descendant outlived the Desktop's job"
    );
}

// ── Starting ──────────────────────────────────────────────────────────────

#[test]
fn second_serve_loses_lock_exit_3() {
    let h = TestHome::new();
    let _d = Daemon::start(&h);
    Client::connect(&h.pipe).hello();
    let mut c = h.cmd();
    c.env("XSHELLD_SOCKET", unique_pipe())
        .args(["serve", "--gui-bound", "--parent-pid"])
        .arg(std::process::id().to_string());
    assert_eq!(c.status().unwrap().code(), Some(3));
}

#[test]
fn squatted_pipe_name_fails_start() {
    let h = TestHome::new();
    let _squatter = xshell_core::pipe::PipeListener::bind(&h.pipe).unwrap();
    let mut d = Daemon::start(&h);
    assert_eq!(d.wait_exit(T), Some(1));
    assert!(h.log_text().contains("exists already"), "{}", h.log_text());
}

#[test]
fn persistent_serve_refused_on_windows() {
    let h = TestHome::new();
    assert_eq!(h.cmd().arg("serve").status().unwrap().code(), Some(2));
    assert!(xshell_core::pipe::connect(&h.pipe, Instant::now() + T, &|| false).is_err());
}

#[test]
fn gui_bound_writes_mode_marker_and_refuses_upgrade() {
    let h = TestHome::new();
    let _d = Daemon::start(&h);
    let mut c = Client::connect(&h.pipe);
    assert!(!c
        .hello()
        .0
        .capabilities
        .iter()
        .any(|s| s == xshell_protocol::cap::DAEMON_UPGRADE_SELECTED));
    assert_eq!(h.mode().as_deref(), Some("gui-bound"));
    let e = c.request(&ClientMsg::DaemonUpgrade).unwrap_err();
    assert!(e.contains("update xshell there"), "{e}");
}

#[test]
fn refuses_foreign_parent_pid() {
    let h = TestHome::new();
    let mut other = Command::new("ping")
        .args(["-n", "600", "127.0.0.1"])
        .stdout(Stdio::null())
        .creation_flags(DAEMON_FLAGS)
        .spawn()
        .unwrap();
    let mut c = h.cmd();
    c.args(["serve", "--gui-bound", "--parent-pid"])
        .arg(other.id().to_string());
    assert_eq!(c.status().unwrap().code(), Some(1));
    let _ = other.kill();
    let _ = other.wait();
}

// ── Agent Status over the pipe (#5) ───────────────────────────────────────

/// A fake Claude Code reports needs-you through the real hook client over the Daemon's
/// pipe, then exits by itself: ended, with its exit code.
#[test]
fn agent_hooks_report_status_over_pipe() {
    let h = TestHome::new();
    let word = nonce();
    let dir = h.dir.path();
    let go = dir.join("go");
    h.script(
        "claude",
        &format!(
            "echo %XSHELL_EVENT_SOCKET%> \"{sock}\"\n\
             echo %*> \"{args}\"\n\
             \"{bin}\" event - needs-you\n\
             echo {word}\n\
             :wait\n\
             if exist \"{go}\" goto done\n\
             ping -n 2 127.0.0.1 >NUL\n\
             goto wait\n\
             :done\n\
             exit /b 5",
            sock = dir.join("sock.txt").display(),
            args = dir.join("args.txt").display(),
            bin = bin(),
            go = go.display(),
        ),
    );
    let _d = Daemon::start(&h);
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let t = Uuid::new_v4();
    c.open(t, claude_spec(&h.project("p")));
    c.attach(t);
    c.output_until(t, &word);
    c.terminals_where(|l| {
        l.iter()
            .any(|i| i.terminal == t && i.agent_status == Some(AgentStatus::NeedsYou))
    });
    let sock = fs::read_to_string(dir.join("sock.txt")).unwrap();
    assert_eq!(sock.trim(), h.pipe.display().to_string());
    let args = fs::read_to_string(dir.join("args.txt")).unwrap();
    assert!(
        args.contains("--settings") && args.contains("claude-hooks.json"),
        "{args}"
    );
    fs::write(&go, "").unwrap();
    assert_eq!(exit_code(&mut c, t), 5);
    c.terminals_where(|l| {
        l.iter()
            .any(|i| i.terminal == t && i.agent_status == Some(AgentStatus::Ended))
    });
}

#[test]
fn event_client_unknown_terminal_exit_zero() {
    let h = TestHome::new();
    let _d = Daemon::start(&h);
    Client::connect(&h.pipe).hello();
    let start = Instant::now();
    let out = Command::new(bin())
        .args([
            "event",
            &Uuid::new_v4().to_string(),
            "working",
            "-v",
            "--socket",
        ])
        .arg(&h.pipe)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("unknown terminal"), "{err}");
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    // Nobody on the pipe: still 0, at once.
    let start = Instant::now();
    let st = Command::new(bin())
        .args(["event", &Uuid::new_v4().to_string(), "working", "--socket"])
        .arg(unique_pipe())
        .status()
        .unwrap();
    assert_eq!(st.code(), Some(0));
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );
}

// ── The Desktop's side: hostlink ──────────────────────────────────────────

/// AC3: the Local Host's dialer starts the GUI-bound Daemon (in its job); a second Desktop
/// on the same pipe sees its Terminal and its output. AC2: ending it ends the Terminals and
/// the pipe.
#[test]
fn local_dialer_spawns_gui_bound_and_second_desktop_sees_terminal() {
    let h = TestHome::new();
    let daemon = Arc::new(
        LocalDaemon::new(LocalDaemonConfig {
            bin: bin().into(),
            env: h.daemon_env(),
            home: h.home(),
            socket: h.pipe.clone(),
            version: "1.5.0".into(),
            build: None,
        })
        .unwrap(),
    );
    let cancel = CancelToken::new();
    let a = LocalDialer {
        daemon: daemon.clone(),
    }
    .dial(&cancel)
    .unwrap_or_else(|e| panic!("{e:?}"));
    let _a_conn = a.conn;
    let mut ca = Client::from_io(a.io.read, a.io.write);
    ca.hello();
    assert!(daemon.gui_pid().is_some());
    let t = Uuid::new_v4();
    let pid = ca.open(t, cmd_spec(&h.project("p")));
    ca.attach(t);
    ca.marker(t, 55);

    let b = NamedPipeDialer {
        name: h.pipe.clone(),
    }
    .dial(&cancel)
    .unwrap_or_else(|e| panic!("{e:?}"));
    let _b_conn = b.conn;
    let mut cb = Client::from_io(b.io.read, b.io.write);
    let (_, list) = cb.hello();
    assert!(list.iter().any(|i| i.terminal == t), "{list:?}");
    cb.attach(t);
    ca.input(t, "set /a 66*1000+66\r");
    cb.output_until(t, "66066");

    // gui_bound_terminate_ends_terminals: the Desktop's quit.
    let gui = daemon.gui_pid().unwrap();
    daemon.terminate(Duration::from_secs(15));
    assert!(wait_dead(gui, Duration::from_secs(5)));
    assert!(wait_dead(pid, Duration::from_secs(5)));
    let e = xshell_core::pipe::connect(&h.pipe, Instant::now() + T, &|| false).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");
}

// ── Exact selected updates (#77), on the existing native process lane ──────

#[test]
fn bundled_spawn_without_selection_does_not_require_private_update_home() {
    // Deliberately keep the normal Windows-created HOME, whose default owner can be
    // Administrators under an elevated token. Ordinary bundled startup has no update
    // state to authorize and must neither reject nor tighten this directory.
    let h = TestHome::new();
    let before = xshell_core::private_fs::security_sddl(&h.home()).unwrap();
    assert!(!h.home().join(".xshell").exists());
    assert_eq!(
        xshell_core::server::windows_spawn_target(&h.home(), Path::new(bin())).unwrap(),
        Path::new(bin())
    );
    assert!(!h.home().join(".xshell").exists());
    assert_eq!(
        xshell_core::private_fs::security_sddl(&h.home()).unwrap(),
        before
    );
    // An older owning Desktop may already have unrelated log/state directories. With
    // no selection, leave their ownership/DACL alone too.
    let root = xshell_core::server::server_root(&h.home());
    fs::create_dir_all(&root).unwrap();
    let before = xshell_core::private_fs::security_sddl(&root).unwrap();
    assert_eq!(
        xshell_core::server::windows_spawn_target(&h.home(), Path::new(bin())).unwrap(),
        Path::new(bin())
    );
    assert_eq!(
        xshell_core::private_fs::security_sddl(&root).unwrap(),
        before
    );
}

/// This test binary as another build of the same version: another commit id and `time`
/// moved by `delta` seconds (equal-length stamp edits only).
fn restamped_fixture_bytes(delta: i64) -> (Vec<u8>, xshell_protocol::build::BuildId) {
    let mut bytes = fs::read(bin()).unwrap();
    let original = xshell_protocol::build::scan_stamp(&bytes).unwrap().unwrap();
    let stamp = format!(
        "@@XSHELL-BUILD-V1:{}:{}@@",
        original.display(),
        original.time
    );
    let time = (original.time as i64 + delta).to_string();
    assert_eq!(time.len(), original.time.to_string().len());
    let mut commit = original.display().into_bytes();
    commit[0] = if commit[0] == b'0' { b'1' } else { b'0' };
    let replacement = format!(
        "@@XSHELL-BUILD-V1:{}:{time}@@",
        String::from_utf8(commit).unwrap()
    );
    let mut count = 0;
    for i in 0..=bytes.len() - stamp.len() {
        if bytes[i..].starts_with(stamp.as_bytes()) {
            bytes[i..i + stamp.len()].copy_from_slice(replacement.as_bytes());
            count += 1;
        }
    }
    assert!(count > 0);
    let build = xshell_protocol::build::scan_stamp(&bytes).unwrap().unwrap();
    assert!(!build.same(&original));
    assert_eq!(build.time as i64, original.time as i64 + delta);
    (bytes, build)
}

/// An update to another build of this version: a strictly newer commit time, which A5
/// honours as `selected` (#77).
fn update_fixture_bytes() -> (Vec<u8>, xshell_protocol::build::BuildId) {
    restamped_fixture_bytes(1)
}

/// Another build of this version with an older commit time (a replaced Desktop's).
fn older_build_fixture_bytes() -> (Vec<u8>, xshell_protocol::build::BuildId) {
    restamped_fixture_bytes(-1)
}

fn stage_fixture(h: &TestHome, bytes: &[u8], build: &xshell_protocol::build::BuildId) -> String {
    use base64::Engine;
    use sha2::{Digest, Sha256};
    use std::io::Write;
    let dir = xshell_protocol::build::install_dir_name(env!("CARGO_PKG_VERSION"), Some(build));
    let hash = format!("{:x}", Sha256::digest(bytes));
    let mut child = h
        .cmd()
        .args(["stage-build", &dir, &hash, &bytes.len().to_string()])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            base64::engine::general_purpose::STANDARD
                .encode(bytes)
                .as_bytes(),
        )
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    dir
}

#[test]
fn native_staging_is_immutable_private_and_never_selects_or_starts() {
    use sha2::{Digest, Sha256};
    let h = TestHome::new_private_home();
    let (bytes, build) = update_fixture_bytes();
    let dir = stage_fixture(&h, &bytes, &build);
    stage_fixture(&h, &bytes, &build); // An identical immutable install is idempotent.
    let root = xshell_core::server::server_root(&h.home());
    let file = root.join(&dir).join("xshelld.exe");
    assert_eq!(fs::read(&file).unwrap(), bytes);
    assert!(!root.join("selected").exists());
    assert!(h.mode().is_none());
    let sddl = xshell_core::private_fs::security_sddl(&file).unwrap();
    assert!(!sddl.contains(";;;WD)"), "{sddl}");
    let mut different = bytes.clone();
    different.push(0);
    let hash = format!("{:x}", Sha256::digest(&different));
    assert!(xshelld::stage::stage(
        &h.home(),
        &dir,
        &hash,
        different.len() as u64,
        None,
        &mut base64_text(&different).as_bytes()
    )
    .is_err());
    assert_eq!(fs::read(file).unwrap(), bytes);
    assert!(xshelld::stage::stage(
        &h.home(),
        "../escape",
        &hash,
        different.len() as u64,
        None,
        &mut base64_text(&different).as_bytes()
    )
    .is_err());
    // Traversed junctions are rejected before writing outside the current-user tree.
    let unsafe_home = TestHome::new_private_home();
    let elsewhere = unsafe_home.dir.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let junction = unsafe_home.home().join(".xshell");
    fs::remove_dir(&junction).unwrap(); // Replace the fixture's empty private parent.
    assert!(Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&junction)
        .arg(&elsewhere)
        .status()
        .unwrap()
        .success());
    assert!(xshelld::stage::stage(
        &unsafe_home.home(),
        &dir,
        &format!("{:x}", Sha256::digest(&bytes)),
        bytes.len() as u64,
        None,
        &mut base64_text(&bytes).as_bytes()
    )
    .is_err());
    assert!(fs::read_dir(elsewhere).unwrap().next().is_none());
}

fn base64_text(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// The Daemon a Desktop starts no longer offers the rjw.9 selected restart (slice 5,
/// amendment 1: `--supports-selected-restart` is not asked for, see
/// `gui_bound_update_flags`), with or without owner updates. A selected-restart request is
/// refused before it selects or stops anything: no `selected` record, the Daemon and its
/// Terminal keep running. (The selected restart itself, still in `xshelld` behind that flag,
/// is covered in-process by `windows_update_link.rs`.)
#[test]
fn desktop_started_daemon_refuses_selected_restart() {
    for owner_updates in [false, true] {
        let h = TestHome::new_private_home();
        let owner = LocalDaemon::new(LocalDaemonConfig {
            bin: bin().into(),
            env: h.daemon_env(),
            home: h.home(),
            socket: h.pipe.clone(),
            version: env!("CARGO_PKG_VERSION").into(),
            build: None,
        })
        .unwrap();
        owner.set_owner_updates(owner_updates);
        let daemon = owner.ensure_spawned().unwrap();
        let mut c = Client::connect(&h.pipe);
        let hello = c.hello().0;
        let has = |cap: &str| hello.capabilities.iter().any(|s| s == cap);
        assert!(
            has(xshell_protocol::cap::DAEMON_DESKTOP_OWNED),
            "{owner_updates}"
        );
        for cap in [
            xshell_protocol::cap::DAEMON_UPGRADE_SELECTED,
            xshell_protocol::cap::DAEMON_STAGE,
            xshell_protocol::cap::DAEMON_UPDATE_LATEST,
        ] {
            assert!(!has(cap), "{cap} owner_updates={owner_updates}");
        }
        assert_eq!(
            has(xshell_protocol::cap::DAEMON_UPDATE_MACHINE),
            owner_updates
        );
        let terminal = Uuid::new_v4();
        let pid = c.open(terminal, cmd_spec(&h.home()));
        c.attach(terminal);
        c.marker(terminal, 901);
        let (bytes, build) = update_fixture_bytes();
        stage_fixture(&h, &bytes, &build);
        let e = c
            .request(&ClientMsg::DaemonUpgradeSelected {
                version: env!("CARGO_PKG_VERSION").into(),
                build,
                channel: None,
                desktop: None,
            })
            .unwrap_err();
        assert_eq!(e, xshell_protocol::DESKTOP_OWNED_UPGRADE_REFUSED);
        let record = xshell_core::server::server_root(&h.home()).join("selected");
        assert!(!record.exists());
        std::thread::sleep(Duration::from_millis(500));
        assert!(alive(pid) && alive(daemon));
        assert_eq!(owner.ensure_spawned().unwrap(), daemon);
        c.marker(terminal, 902);
        owner.terminate(T);
        assert!(wait_dead(daemon, T));
        assert!(wait_dead(pid, T));
    }
}

#[test]
fn native_selected_record_validation_and_valid_older_bundle_fallback() {
    let h = TestHome::new_private_home();
    let (mut bytes, build) = update_fixture_bytes();
    // This fixture changes only equal-length version literals: `1.x…` becomes `0.x…`.
    let current = env!("CARGO_PKG_VERSION").as_bytes();
    assert!(current.starts_with(b"1."), "fixture assumes a 1.x version");
    let mut older = current.to_vec();
    older[0] = b'0';
    for i in 0..=bytes.len() - current.len() {
        if bytes[i..].starts_with(current) {
            bytes[i..i + current.len()].copy_from_slice(&older);
        }
    }
    let older = String::from_utf8(older).unwrap();
    let dir = xshell_protocol::build::install_dir_name(&older, Some(&build));
    use sha2::{Digest, Sha256};
    xshelld::stage::stage(
        &h.home(),
        &dir,
        &format!("{:x}", Sha256::digest(&bytes)),
        bytes.len() as u64,
        None,
        &mut base64_text(&bytes).as_bytes(),
    )
    .unwrap();
    xshell_core::server::write_windows_selected(&h.home(), &dir).unwrap();
    assert_eq!(
        xshell_core::server::windows_spawn_target(&h.home(), Path::new(bin())).unwrap(),
        Path::new(bin())
    );
    let record = xshell_core::server::server_root(&h.home()).join("selected");
    fs::write(&record, "../unsafe\n").unwrap();
    assert!(xshell_core::server::windows_spawn_target(&h.home(), Path::new(bin())).is_err());
}

/// A5: a `selected` record of this version but an older build (left by a replaced
/// Desktop) never keeps that build running. With the Desktop's embedded Daemon installed
/// where the Desktop installs it, that build starts and the record is rewritten to it; a
/// sidecar elsewhere wins the start but leaves the record; a record of exactly this build
/// is used. (A same-version build that is not older is an update and stays selected:
/// `windows_update_link.rs`.)
#[test]
fn same_version_older_build_selected_record_yields_to_the_embedded_build() {
    a5_selected_record_yields(older_build_fixture_bytes());
}

/// A5 (Round 3): the same commit time with another commit cannot be ordered, so it is not
/// honoured either (the dirty-digest case is covered by `selected_build_honoured`).
#[test]
fn same_version_equal_time_other_commit_selected_record_yields_to_the_embedded_build() {
    a5_selected_record_yields(restamped_fixture_bytes(0));
}

fn a5_selected_record_yields((bytes, build): (Vec<u8>, xshell_protocol::build::BuildId)) {
    use sha2::{Digest, Sha256};
    let h = TestHome::new_private_home();
    let other = xshell_protocol::build::install_dir_name(env!("CARGO_PKG_VERSION"), Some(&build));
    xshelld::stage::stage(
        &h.home(),
        &other,
        &format!("{:x}", Sha256::digest(&bytes)),
        bytes.len() as u64,
        None,
        &mut base64_text(&bytes).as_bytes(),
    )
    .unwrap();
    xshell_core::server::write_windows_selected(&h.home(), &other).unwrap();
    let record = xshell_core::server::server_root(&h.home()).join("selected");
    let selected = || fs::read_to_string(&record).unwrap().trim_end().to_string();
    // The Desktop's own build, installed as the Desktop installs its embedded Daemon.
    let own_bytes = fs::read(bin()).unwrap();
    let own_build = xshell_protocol::build::scan_stamp(&own_bytes)
        .unwrap()
        .unwrap();
    assert!(!own_build.same(&build));
    let own = xshell_protocol::build::install_dir_name(env!("CARGO_PKG_VERSION"), Some(&own_build));
    let embedded =
        xshell_hostlink::install::install_local_bytes(&own_bytes, &h.home(), &own).unwrap();
    assert_eq!(
        embedded,
        xshell_hostlink::install::local_server_bin(&h.home(), &own)
    );
    assert_eq!(
        xshell_core::server::windows_spawn_target(&h.home(), &embedded).unwrap(),
        embedded
    );
    assert_eq!(selected(), own, "the record now names this build");
    // A sidecar elsewhere wins the start but does not rewrite the record.
    xshell_core::server::write_windows_selected(&h.home(), &other).unwrap();
    assert_eq!(
        xshell_core::server::windows_spawn_target(&h.home(), Path::new(bin())).unwrap(),
        Path::new(bin())
    );
    assert_eq!(selected(), other);
    // A record of exactly this build is honoured.
    xshell_core::server::write_windows_selected(&h.home(), &own).unwrap();
    assert_eq!(
        xshell_core::server::windows_spawn_target(&h.home(), Path::new(bin())).unwrap(),
        embedded
    );
}

#[test]
fn selected_update_worker_refusal_and_concurrent_busy_are_before_stop() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Mutex};
    use xshelld::server::{Config, GuiBound, Server, TestHook, TestPoint};
    let h = TestHome::new_private_home();
    let (bytes, build) = update_fixture_bytes();
    let dir = stage_fixture(&h, &bytes, &build);
    let paths = xshelld::paths::resolve(&h.home(), None, Some(&h.pipe));
    let mut cfg = Config::new(h.home(), paths);
    cfg.gui_bound = Some(GuiBound {
        parent_pid: std::process::id(),
    });
    cfg.supports_selected_restart = true;
    let refuse = Arc::new(AtomicBool::new(true));
    let refusal = refuse.clone();
    let (committed, on_commit) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    cfg.test_hook = Some(TestHook(Arc::new(move |_, point| {
        if point == TestPoint::UpgradeWorker {
            return refusal.load(Ordering::SeqCst);
        }
        if point == TestPoint::UpgradeCommitted {
            committed.send(()).unwrap();
            let _ = wait.lock().unwrap().recv_timeout(T);
        }
        false
    })));
    let server = Server::start(cfg).unwrap();
    let mut c = Client::connect(&h.pipe);
    c.hello();
    let request = ClientMsg::DaemonUpgradeSelected {
        version: env!("CARGO_PKG_VERSION").into(),
        build,
        channel: None,
        desktop: None,
    };
    assert!(c.request(&request).unwrap_err().contains("worker"));
    let selected = xshell_core::server::server_root(&h.home()).join("selected");
    assert!(!selected.exists());
    refuse.store(false, Ordering::SeqCst);
    c.request(&request).unwrap();
    on_commit.recv_timeout(T).unwrap();
    assert!(c.request(&request).unwrap_err().contains("busy"));
    assert_eq!(fs::read_to_string(selected).unwrap(), format!("{dir}\n"));
    release.send(()).unwrap();
    assert_eq!(
        server.wait_timeout(T),
        Some(xshelld::server::ExitReason::Upgrade)
    );
}
