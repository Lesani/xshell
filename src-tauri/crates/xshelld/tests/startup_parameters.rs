//! Startup Parameters (Lesani/xshell#141): the entries reach the agent's argv after the
//! arguments xshell sets, are stored per agent session, survive restarts, follow a
//! Relaunch, and a refusal names the entry. The fake agents log their argv; a file in the
//! working directory makes them exit on a word ([`exit_on`]).
//!
//! The suite runs on Unix and on Windows against an in-process Daemon. [`port`] gives both
//! the same harness: on Unix the `common` one with its `sh` fakes, on Windows the `win` one
//! (a named pipe, a GUI-bound Daemon that starts Terminals through `xshelld job-exec`) with
//! npm-installed fakes, because Windows starts an agent with parameters only as an `.exe`
//! or an npm package (`xshell_core::direct_exec`). A test that is Unix only says why.

#[cfg(unix)]
mod common;
#[cfg(windows)]
mod win;

use port::*;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::time::Duration;
use uuid::Uuid;
use xshell_core::launch::LaunchSpec;
use xshell_core::terminal::replay::RESET;
use xshell_core::terminal::state::{save_atomic, save_atomic_with, PersistedTerminal};
use xshell_protocol::msg::{ClientMsg, ServerMsg, TerminalInfo};
use xshell_protocol::startup_params::{Refusal, RefusalCode};
use xshelld::server::{Config, ServerHandle};

const SID: &str = "11111111-2222-3333-4444-555555555555";
const SID_B: &str = "bbbbbbbb-2222-3333-4444-555555555555";
const SKIP: &str = "--dangerously-skip-permissions";

/// The Unix harness (`common`) under the names both platforms use.
#[cfg(unix)]
mod port {
    use super::common;
    pub use common::{
        claude_spec, find, make_jsonl, open_msg, start, Client, Fake, FakeReaper, TestHome, T,
    };
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use xshell_core::launch::LaunchSpec;
    use xshell_protocol::msg::{ClientMsg, TerminalInfo};
    use xshelld::server::{Role, ServerHandle};

    /// A Desktop connection after its hello, and the Terminals listed to it.
    pub fn connect(h: &TestHome) -> (Client, Vec<TerminalInfo>) {
        let mut c = Client::connect(&h.paths().socket);
        let (_, list) = c.hello(common::range(1, 1));
        (c, list)
    }

    /// A Mobile connection served in this process, after its hello.
    pub fn mobile(srv: &ServerHandle) -> Client {
        Client::in_process(srv, Role::Mobile)
    }

    /// Send `msg` as a request without waiting for its answer; its request id.
    pub fn send_req(c: &mut Client, msg: &ClientMsg) -> u64 {
        let id = c.request_id();
        c.send(msg, Some(id));
        id
    }

    pub fn alive(pid: u32) -> bool {
        common::alive(pid as i32)
    }

    /// End `pid` at once, as a crash would.
    pub fn kill(pid: u32) {
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }

    /// The pid of the first fake agent `fake` logged: the process that ignores the hangup
    /// (here also the Terminal's own process).
    pub fn first_agent_pid(fake: &Fake) -> u32 {
        fake.pids()[0] as u32
    }

    /// The fakes started in `cwd` exit at once when their argv holds `word`.
    pub fn exit_on(cwd: &Path, word: &str) {
        fs::write(
            cwd.join("agent.sh"),
            format!("case \" $* \" in *\" {word} \"*) exit 2;; esac\n"),
        )
        .unwrap();
    }

    /// Undo [`exit_on`].
    pub fn exit_on_nothing(cwd: &Path) {
        fs::remove_file(cwd.join("agent.sh")).unwrap();
    }

    /// A raw Terminal whose program exits at once with code 3.
    pub fn quits_spec(h: &TestHome, cwd: &Path) -> LaunchSpec {
        common::raw_spec(cwd, &h.script("quits", "exit 3"))
    }

    /// While it lives the Daemon cannot save its state file: the state directory is
    /// read-only, so the temporary file next to it cannot be created.
    pub struct SavesBlocked(PathBuf);

    pub fn block_saves(h: &TestHome) -> SavesBlocked {
        let dir = h.paths().state.parent().unwrap().to_path_buf();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        SavesBlocked(dir)
    }

    impl Drop for SavesBlocked {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        }
    }
}

/// The same harness on Windows, over `win`.
#[cfg(windows)]
mod port {
    use super::win;
    use serde_json::Value;
    use std::fs;
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};
    use uuid::Uuid;
    pub use win::{alive, find, open_msg, Client, T};
    use xshell_core::claude::encode_project_name;
    use xshell_core::launch::LaunchSpec;
    use xshell_protocol::msg::{ClientMsg, TerminalInfo};
    use xshelld::paths::Paths;
    use xshelld::server::{Config, GuiBound, Role, Server, ServerHandle};

    pub struct TestHome(win::TestHome);

    impl Default for TestHome {
        fn default() -> Self {
            Self::new()
        }
    }

    impl TestHome {
        pub fn new() -> Self {
            no_release_server();
            TestHome(win::TestHome::new())
        }

        pub fn home(&self) -> PathBuf {
            self.0.home()
        }

        pub fn paths(&self) -> Paths {
            xshelld::paths::resolve(&self.home(), None, Some(&self.0.pipe))
        }

        pub fn project(&self, name: &str) -> PathBuf {
            self.0.project(name)
        }

        pub fn state_json(&self) -> Value {
            match fs::read(self.paths().state) {
                Ok(b) => serde_json::from_slice(&b).unwrap(),
                Err(_) => Value::Null,
            }
        }

        pub fn state_ids(&self) -> Vec<Uuid> {
            self.0.state_ids()
        }
    }

    /// A local URL nothing listens on.
    fn closed_get_url() -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        format!("http://127.0.0.1:{port}")
    }

    /// No Daemon of this test process reaches the real release server (as `common` does).
    fn no_release_server() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| std::env::set_var("XSHELL_GET_URL", closed_get_url()));
    }

    /// An in-process Daemon as the Desktop runs it on Windows: GUI-bound, its Terminals
    /// started through the real `xshelld job-exec`.
    pub fn start(h: &TestHome, tweak: impl FnOnce(&mut Config)) -> ServerHandle {
        let mut c = Config::new(h.home(), h.paths());
        c.gui_bound = Some(GuiBound {
            parent_pid: std::process::id(),
        });
        c.job_launcher = Some(win::bin().into());
        c.event_exe = Some(win::bin().into());
        c.kill_grace = Duration::from_millis(300);
        c.write_stall_timeout = Duration::from_secs(1);
        c.resize_persist_delay = Duration::from_millis(200);
        c.get_base = closed_get_url();
        tweak(&mut c);
        Server::start(c).expect("server starts")
    }

    /// A Desktop connection after its hello, and the Terminals listed to it.
    pub fn connect(h: &TestHome) -> (Client, Vec<TerminalInfo>) {
        let mut c = Client::connect(&h.0.pipe);
        let (_, list) = c.hello();
        (c, list)
    }

    /// A Mobile connection served in this process, after its hello.
    pub fn mobile(srv: &ServerHandle) -> Client {
        let s = srv.connect_in_process(Role::Mobile).unwrap();
        let mut c = Client::from_io(s.clone(), s);
        c.hello();
        c
    }

    /// Send `msg` as a request without waiting for its answer; its request id.
    pub fn send_req(c: &mut Client, msg: &ClientMsg) -> u64 {
        c.send_req(msg)
    }

    /// End `pid` at once, as a crash would.
    pub fn kill(pid: u32) {
        win::kill_pid(pid);
    }

    /// The pid of the first fake agent `fake` logged: the process that ignores the hangup
    /// (node; the Terminal's own process is its `job-exec` launcher, which a console close
    /// ends at once).
    pub fn first_agent_pid(fake: &Fake) -> u32 {
        fake.pids()[0]
    }

    pub fn claude_spec(cwd: &Path, session: Option<&str>) -> LaunchSpec {
        LaunchSpec {
            agent: Some("claude".into()),
            shell_mode: Some("claude".into()),
            session_id: session.map(str::to_string),
            cwd: cwd.to_string_lossy().into_owned(),
            ..Default::default()
        }
    }

    pub fn make_jsonl(h: &TestHome, cwd: &Path, sid: &str) {
        let dir = h
            .home()
            .join(".claude/projects")
            .join(encode_project_name(&cwd.to_string_lossy()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{sid}.jsonl")), "{}\n").unwrap();
    }

    /// What every fake agent runs: it logs into its working directory as the `sh` fakes of
    /// `common` do (argv as NUL-terminated fields behind their count, then a pid), prints
    /// `pid <pid> size <rows> <cols> args <argv>.`, exits with 2 if its argv holds the word in
    /// `./agent-exit-on`, and else idles, ignoring the console's close as a stubborn agent
    /// would. The pid it prints is its parent's: with parameters xshell starts node directly
    /// under `xshelld job-exec`, and that launcher's pid is the Terminal's.
    const FAKE_JS: &str = r#"const fs = require('fs');
const argv = process.argv.slice(2);
fs.appendFileSync('argv.log', [String(argv.length), ...argv].map((a) => a + '\0').join(''));
fs.appendFileSync('pids.log', process.pid + '\n');
console.log(`pid ${process.ppid} size ${process.stdout.rows} ${process.stdout.columns} args ${argv.join(' ')}.`);
let word = '';
try { word = fs.readFileSync('agent-exit-on', 'utf8').trim(); } catch (e) {}
if (word && argv.includes(word)) process.exit(2);
process.on('SIGHUP', () => {});
setInterval(() => {}, 1 << 30);
"#;

    /// The cmd-shim npm writes for a package's bin, running `rel` (relative to the shim's
    /// directory) with node: npm `cmd-shim` output apart from the script path.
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

    /// Fake `claude`, `codex` and `pi` as npm installs them (a cmd-shim and its script under
    /// `node_modules`), in one directory put in front of this process's `PATH` once: the
    /// Terminals of an in-process Daemon inherit it. node.exe comes from `PATH`.
    fn shared_fake_agents() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let bin = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fake-npm-agents");
            for (name, rel) in [
                ("claude", r"node_modules\@anthropic-ai\claude-code\cli.js"),
                ("codex", r"node_modules\@openai\codex\bin\codex.js"),
                (
                    "pi",
                    r"node_modules\@mariozechner\pi-coding-agent\dist\cli.js",
                ),
            ] {
                let js = bin.join(rel);
                fs::create_dir_all(js.parent().unwrap()).unwrap();
                fs::write(&js, FAKE_JS).unwrap();
                fs::write(bin.join(format!("{name}.cmd")), npm_shim(rel)).unwrap();
            }
            let path = format!(
                "{};{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            std::env::set_var("PATH", path);
        });
    }

    /// The logs of the fake agents launched in a working directory.
    pub struct Fake {
        pub argv_log: PathBuf,
        pub pids_log: PathBuf,
    }

    impl Fake {
        pub fn in_dir(cwd: &Path) -> Fake {
            shared_fake_agents();
            Fake {
                argv_log: cwd.join("argv.log"),
                pids_log: cwd.join("pids.log"),
            }
        }

        /// argv blocks, one per launch, without the Agent Status hook arguments xshell adds
        /// (`--settings <file>` and the xshell `--mcp-config=` word for Claude, `-c <override>` for Codex). Everything from a
        /// `--` on (a first message) is kept as given.
        pub fn launches(&self) -> Vec<Vec<String>> {
            self.raw_launches()
                .into_iter()
                .map(|argv| {
                    let mut out = vec![];
                    let mut it = argv.into_iter();
                    while let Some(a) = it.next() {
                        if a == "--" {
                            out.push(a);
                            out.extend(it.by_ref());
                        } else if a == "--settings" || a == "-c" {
                            it.next();
                        } else if a.starts_with("--mcp-config=") {
                            // The xshell MCP server (slice 4), one word.
                        } else {
                            out.push(a);
                        }
                    }
                    out
                })
                .collect()
        }

        /// argv blocks, one per launch, as the agent got them. A record still being written
        /// is left out.
        pub fn raw_launches(&self) -> Vec<Vec<String>> {
            let bytes = fs::read(&self.argv_log).unwrap_or_default();
            let done = bytes.iter().rposition(|b| *b == 0).map_or(0, |i| i + 1);
            let s = String::from_utf8_lossy(&bytes[..done]);
            let mut fields: Vec<&str> = s.split('\0').collect();
            fields.pop(); // after the last NUL
            let mut out = vec![];
            let mut it = fields.into_iter();
            while let Some(n) = it.next().and_then(|n| n.parse::<usize>().ok()) {
                let argv: Vec<String> = it.by_ref().take(n).map(str::to_string).collect();
                if argv.len() < n {
                    break;
                }
                out.push(argv);
            }
            out
        }

        pub fn wait_launches(&self, n: usize) -> Vec<Vec<String>> {
            let deadline = Instant::now() + T;
            loop {
                let l = self.launches();
                if l.len() >= n || Instant::now() >= deadline {
                    return l;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        pub fn wait_pids(&self, n: usize) -> Vec<u32> {
            let deadline = Instant::now() + T;
            loop {
                let p = self.pids();
                if p.len() >= n || Instant::now() >= deadline {
                    assert!(p.len() >= n, "only {} fake agent(s) started", p.len());
                    return p;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        /// The fakes' own pids (node's), one per launch.
        pub fn pids(&self) -> Vec<u32> {
            fs::read_to_string(&self.pids_log)
                .unwrap_or_default()
                .lines()
                .filter_map(|l| l.trim().parse().ok())
                .collect()
        }
    }

    /// Kills every fake agent ever launched, whatever happens in the test.
    pub struct FakeReaper(pub PathBuf);

    impl Drop for FakeReaper {
        fn drop(&mut self) {
            for l in fs::read_to_string(&self.0).unwrap_or_default().lines() {
                if let Ok(p) = l.trim().parse::<u32>() {
                    win::kill_pid(p);
                }
            }
        }
    }

    /// The fakes started in `cwd` exit at once when their argv holds `word`.
    pub fn exit_on(cwd: &Path, word: &str) {
        fs::write(cwd.join("agent-exit-on"), word).unwrap();
    }

    /// Undo [`exit_on`].
    pub fn exit_on_nothing(cwd: &Path) {
        fs::remove_file(cwd.join("agent-exit-on")).unwrap();
    }

    /// A raw Terminal whose program exits at once with code 3.
    pub fn quits_spec(h: &TestHome, cwd: &Path) -> LaunchSpec {
        LaunchSpec {
            cwd: cwd.to_string_lossy().into_owned(),
            shell_mode: Some("raw".into()),
            shell_command: Some(h.0.script("quits", "exit 3").to_string_lossy().into_owned()),
            ..Default::default()
        }
    }

    /// While it lives the Daemon cannot save its state file: the file is held open without
    /// sharing, so nothing can be renamed over it (a directory's read-only attribute does
    /// not stop that on Windows).
    pub struct SavesBlocked(#[allow(dead_code)] fs::File);

    pub fn block_saves(h: &TestHome) -> SavesBlocked {
        SavesBlocked(
            fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(h.paths().state)
                .expect("the state file"),
        )
    }
}

struct Env {
    c: Client,
    srv: ServerHandle,
    cwd: PathBuf,
    fake: Fake,
    _reaper: FakeReaper,
    h: TestHome,
}

fn env(tweak: impl FnOnce(&mut Config)) -> Env {
    env_in(TestHome::new(), tweak)
}

fn env_in(h: TestHome, tweak: impl FnOnce(&mut Config)) -> Env {
    let cwd = h.project("app");
    let fake = Fake::in_dir(&cwd);
    let srv = start(&h, tweak);
    let (c, _) = connect(&h);
    Env {
        c,
        srv,
        _reaper: FakeReaper(fake.pids_log.clone()),
        fake,
        cwd,
        h,
    }
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn with(spec: LaunchSpec, skip: bool, params: &[&str]) -> LaunchSpec {
    LaunchSpec {
        skip_permissions: skip.then_some(true),
        startup_parameters: (!params.is_empty()).then(|| strings(params)),
        ..spec
    }
}

fn relaunch_msg(t: Uuid, skip: Option<bool>, params: Option<&[&str]>) -> ClientMsg {
    ClientMsg::TermRelaunch {
        terminal: t,
        skip_permissions: skip,
        startup_parameters: params.map(strings),
    }
}

impl Env {
    fn claude(&self, sid: Option<&str>) -> LaunchSpec {
        claude_spec(&self.cwd, sid)
    }

    fn agent(&self, agent: &str, sid: Option<&str>) -> LaunchSpec {
        LaunchSpec {
            agent: Some(agent.into()),
            ..claude_spec(&self.cwd, sid)
        }
    }

    /// Open `spec` and wait for its launch; returns the Terminal and its argv.
    fn open(&mut self, spec: LaunchSpec) -> (Uuid, Vec<String>) {
        let n = self.fake.pids().len();
        let t = Uuid::new_v4();
        let r = self.c.request(&open_msg(t, spec)).expect("open");
        assert!(r["pid"].is_number(), "{r}");
        self.fake.wait_pids(n + 1);
        (t, self.fake.wait_launches(n + 1)[n].clone())
    }

    fn relaunch(&mut self, t: Uuid, skip: Option<bool>, params: Option<&[&str]>) -> Value {
        let n = self.fake.pids().len();
        let r = self
            .c
            .request(&relaunch_msg(t, skip, params))
            .expect("relaunch");
        if r["relaunched"] == json!(true) {
            self.fake.wait_pids(n + 1);
        }
        r
    }

    fn last_argv(&self) -> Vec<String> {
        self.fake.launches().last().cloned().expect("a launch")
    }

    /// The pid the Daemon reports for `t` (on Windows its `job-exec` launcher's; the fake
    /// agent's own pid is `first_agent_pid`).
    fn pid(&self, t: Uuid) -> u32 {
        self.info(t).pid.expect("a running Terminal")
    }

    fn info(&self, t: Uuid) -> TerminalInfo {
        let list = connect(&self.h).1;
        list.into_iter().find(|i| i.terminal == t).expect("listed")
    }

    fn settings(&self) -> Vec<Value> {
        self.h.state_json()["sessionSettings"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn stored(&self, sid: &str) -> Option<Value> {
        self.settings().into_iter().find(|e| e["sessionId"] == sid)
    }

    fn close(&mut self, t: Uuid) {
        self.c
            .request(&ClientMsg::TermClose { terminal: t })
            .unwrap();
        self.c
            .terminals_where(|l| !l.iter().any(|i| i.terminal == t));
    }

    /// Stop gracefully, start again with `tweak`, wait for `restored` launches.
    fn restart(&mut self, restored: usize, tweak: impl FnOnce(&mut Config)) {
        let n = self.fake.pids().len();
        self.srv.stopper().shutdown();
        assert!(self.srv.wait_timeout(T).is_some());
        self.srv = start(&self.h, tweak);
        self.fake.wait_pids(n + restored);
        self.c = connect(&self.h).0;
    }

    /// The fakes in this Project exit at once when their argv holds `word`.
    fn exit_on(&self, word: &str) {
        exit_on(&self.cwd, word);
    }
}

fn res_pid(v: &Value) -> u32 {
    v["pid"].as_u64().expect("pid") as u32
}

fn refusal(e: &str) -> Refusal {
    Refusal::parse(e).unwrap_or_else(|| panic!("not a refusal: {e}"))
}

#[test]
fn open_puts_words_after_xshell_args() {
    let mut e = env(|_| {});
    make_jsonl(&e.h, &e.cwd, SID);
    let (t, argv) = e.open(with(
        e.claude(Some(SID)),
        true,
        &["--model opus", "--append-system-prompt 'be brief'"],
    ));
    assert_eq!(
        argv,
        [
            SKIP,
            "--resume",
            SID,
            "--model",
            "opus",
            "--append-system-prompt",
            "be brief"
        ]
    );
    // The hook arguments come before the words (raw argv).
    let raw = e.fake.raw_launches()[0].clone();
    let settings = raw.iter().position(|a| a == "--settings").expect("hooks");
    let model = raw.iter().position(|a| a == "--model").unwrap();
    assert!(settings < model, "{raw:?}");
    let info = e.info(t);
    assert_eq!(
        info.spec.startup_parameters,
        Some(strings(&[
            "--model opus",
            "--append-system-prompt 'be brief'"
        ]))
    );
    let state = e.h.state_json();
    assert_eq!(
        state["terminals"][0]["spec"]["startupParameters"],
        json!(["--model opus", "--append-system-prompt 'be brief'"])
    );
    let entry = e.stored(SID).expect("an entry");
    assert_eq!(entry["agent"], "claude");
    assert_eq!(entry["skipPermissions"], json!(true));
}

#[test]
fn open_refuses_managed_parameter_naming_entry() {
    let mut e = env(|_| {});
    for (entry, code) in [
        ("--resume x", RefusalCode::Managed),
        (
            "--dangerously-skip-permissions",
            RefusalCode::SkipPermissions,
        ),
        ("--worktree", RefusalCode::MovesSession),
        ("hello", RefusalCode::NotOption),
        ("--model 'opus", RefusalCode::CannotSplit),
        ("--model x -- y", RefusalCode::BareSeparator),
    ] {
        let err =
            e.c.request(&open_msg(
                Uuid::new_v4(),
                with(e.claude(Some(SID)), false, &["--model opus", entry]),
            ))
            .unwrap_err();
        let r = refusal(&err);
        assert_eq!((r.code, r.entry.as_str()), (code, entry), "{err}");
    }
    std::thread::sleep(Duration::from_millis(200));
    assert!(e.fake.launches().is_empty());
    assert!(e.info_list().is_empty());
    assert!(e.h.state_ids().is_empty());
}

impl Env {
    fn info_list(&self) -> Vec<TerminalInfo> {
        connect(&self.h).1
    }
}

/// A16: a credential is refused and never echoed, stored or listed.
#[test]
fn secret_is_refused_without_echo() {
    let mut e = env(|_| {});
    let err =
        e.c.request(&open_msg(
            Uuid::new_v4(),
            with(e.agent("pi", Some(SID)), false, &["--api-key sk-live-123"]),
        ))
        .unwrap_err();
    let r = refusal(&err);
    assert_eq!(r.code, RefusalCode::Secret);
    assert_eq!(r.entry, "--api-key …");
    assert!(!err.contains("sk-live"), "{err}");
    let state = fs::read_to_string(e.h.paths().state).unwrap_or_default();
    assert!(!state.contains("sk-live"));
}

/// A9: a launch through a wrapping shell is refused; a launch prefix is not (on Unix).
///
/// Unix only: the rule itself differs. On Windows a launch prefix is refused as well (it
/// would cross `cmd.exe`), and the wrapping shells are `cmd.exe` and PowerShell; that rule
/// has its own test, `startup_parameters_refused_for_wrapped_agent_on_windows` in
/// `tests/windows.rs`.
#[cfg(unix)]
#[test]
fn wrapped_refused_prefix_allowed_on_unix() {
    use common::sh_spec;
    let mut e = env(|_| {});
    let wrapped = LaunchSpec {
        shell_command: Some("/bin/sh".into()),
        shell_id: Some("bash".into()),
        ..with(e.claude(Some(SID)), false, &["--model opus"])
    };
    let err = e.c.request(&open_msg(Uuid::new_v4(), wrapped)).unwrap_err();
    assert_eq!(refusal(&err).code, RefusalCode::Wrapped);
    let raw = LaunchSpec {
        shell_mode: Some("raw".into()),
        ..with(sh_spec(&e.cwd), false, &["--model opus"])
    };
    let err = e.c.request(&open_msg(Uuid::new_v4(), raw)).unwrap_err();
    assert_eq!(refusal(&err).code, RefusalCode::Shell);
    // windows_rule_not_applied_on_unix: a launch prefix with parameters starts.
    let prefixed = LaunchSpec {
        launch_prefix: Some(strings(&["env", "XSHELL_TEST=1"])),
        ..with(e.claude(Some(SID)), false, &["--model opus"])
    };
    let (_, argv) = e.open(prefixed);
    assert_eq!(argv, ["--session-id", SID, "--model", "opus"]);
}

#[test]
fn relaunch_replaces_parameters() {
    let mut e = env(|_| {});
    make_jsonl(&e.h, &e.cwd, SID);
    let (t, _) = e.open(with(e.claude(Some(SID)), false, &["--model opus"]));
    let r = e.relaunch(t, Some(true), Some(&["--effort high"]));
    assert_eq!(r["relaunched"], json!(true));
    assert_eq!(e.last_argv(), [SKIP, "--resume", SID, "--effort", "high"]);
    let info = e.info(t);
    assert_eq!(
        info.spec.startup_parameters,
        Some(strings(&["--effort high"]))
    );
    assert_eq!(info.spec.skip_permissions, Some(true));
    let entry = e.stored(SID).unwrap();
    assert_eq!(entry["startupParameters"], json!(["--effort high"]));
    assert_eq!(entry["skipPermissions"], json!(true));
}

/// M-2: a skip-permissions change alone keeps the parameters.
#[test]
fn relaunch_without_field_keeps_parameters() {
    let mut e = env(|_| {});
    make_jsonl(&e.h, &e.cwd, SID);
    let (t, _) = e.open(with(e.claude(Some(SID)), false, &["--model opus"]));
    e.relaunch(t, Some(true), None);
    assert_eq!(e.last_argv(), [SKIP, "--resume", SID, "--model", "opus"]);
    e.relaunch(t, Some(false), None);
    assert_eq!(e.last_argv(), ["--resume", SID, "--model", "opus"]);
}

#[test]
fn relaunch_empty_list_clears_and_removes_entry() {
    let mut e = env(|_| {});
    make_jsonl(&e.h, &e.cwd, SID);
    let (t, _) = e.open(with(e.claude(Some(SID)), false, &["--model opus"]));
    assert!(e.stored(SID).is_some());
    e.relaunch(t, None, Some(&[]));
    assert_eq!(e.last_argv(), ["--resume", SID]);
    assert_eq!(e.info(t).spec.startup_parameters, None);
    assert!(e.stored(SID).is_none(), "{:?}", e.settings());
    assert!(e.h.state_json()["terminals"][0]["spec"]
        .get("startupParameters")
        .is_none());
}

/// P-9: an agent without a skip-permissions flag is relaunched when only parameters change.
#[test]
fn relaunch_parameters_only_for_pi() {
    let mut e = env(|_| {});
    let (t, argv) = e.open(e.agent("pi", Some(SID)));
    assert_eq!(argv[..2], ["--session-id", SID]);
    e.relaunch(t, None, Some(&["--thinking high"]));
    let argv = e.last_argv();
    assert!(
        argv.ends_with(&strings(&["--thinking", "high"])),
        "{argv:?}"
    );
    assert_eq!(argv[..2], ["--session-id", SID]);
    let err =
        e.c.request(&relaunch_msg(t, Some(true), Some(&["--thinking low"])))
            .unwrap_err();
    assert_eq!(err, "pi has no flag to skip permission prompts");
    let err = e.c.request(&relaunch_msg(t, Some(true), None)).unwrap_err();
    assert_eq!(err, "pi has no flag to skip permission prompts");
}

#[test]
fn relaunch_same_settings_is_noop() {
    let mut e = env(|_| {});
    make_jsonl(&e.h, &e.cwd, SID);
    let (t, _) = e.open(with(e.claude(Some(SID)), true, &["--model opus"]));
    let pid = e.info(t).pid;
    let r = e.relaunch(t, Some(true), Some(&[" --model opus "]));
    assert_eq!(r["relaunched"], json!(false));
    assert_eq!(r["pid"], json!(pid));
    let r = e.relaunch(t, None, Some(&["--model opus"]));
    assert_eq!(r["relaunched"], json!(false));
    assert_eq!(e.fake.launches().len(), 1);
}

/// A18: a request with neither setting is refused.
#[test]
fn relaunch_with_neither_field_refused() {
    let mut e = env(|_| {});
    let (t, _) = e.open(e.claude(Some(SID)));
    let err = e.c.request(&relaunch_msg(t, None, None)).unwrap_err();
    assert_eq!(
        err,
        "term.relaunch needs skipPermissions or startupParameters"
    );
    assert_eq!(e.fake.launches().len(), 1);
}

#[test]
fn relaunch_refused_parameter_leaves_process() {
    let mut e = env(|_| {});
    let (t, _) = e.open(with(e.claude(Some(SID)), false, &["--model opus"]));
    let (pid, agent) = (e.pid(t), first_agent_pid(&e.fake));
    let err =
        e.c.request(&relaunch_msg(
            t,
            None,
            Some(&["--model opus", "--session-id x"]),
        ))
        .unwrap_err();
    let r = refusal(&err);
    assert_eq!(
        (r.code, r.entry.as_str()),
        (RefusalCode::Managed, "--session-id x")
    );
    // Two witnesses: the process the Daemon reports and the one the fake logged itself.
    assert!(alive(pid) && alive(agent));
    assert_eq!(e.fake.launches().len(), 1);
    assert_eq!(
        e.info(t).spec.startup_parameters,
        Some(strings(&["--model opus"]))
    );
}

/// A restart in the middle of a Relaunch restores what the user asked for.
#[test]
fn relaunch_interrupted_restores_with_parameters() {
    use std::sync::mpsc::channel;
    use std::sync::{Arc, Mutex};
    use xshelld::server::{TestHook, TestPoint};
    let (reached_tx, reached) = channel::<()>();
    let (release, release_rx) = channel::<()>();
    let (reached_tx, release_rx) = (Mutex::new(reached_tx), Mutex::new(release_rx));
    let hook = TestHook(Arc::new(move |_, p| {
        if p == TestPoint::Signalled {
            let _ = reached_tx.lock().unwrap().send(());
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30));
        }
        false
    }));
    let mut e = env(|c| c.test_hook = Some(hook));
    make_jsonl(&e.h, &e.cwd, SID);
    let (t, _) = e.open(e.claude(Some(SID)));
    send_req(&mut e.c, &relaunch_msg(t, None, Some(&["--model opus"])));
    reached.recv_timeout(T).unwrap();
    assert_eq!(
        e.h.state_json()["terminals"][0]["spec"]["startupParameters"],
        json!(["--model opus"])
    );
    let n = e.fake.pids().len();
    e.srv.stopper().shutdown();
    let _ = release.send(());
    assert!(e.srv.wait_timeout(T).is_some());
    // The session's settings were saved in the same snapshot as the pending spec.
    let entry = e
        .stored(SID)
        .expect("the pending settings are stored with the record");
    assert_eq!(entry["startupParameters"], json!(["--model opus"]));
    e.srv = start(&e.h, |_| {});
    e.fake.wait_pids(n + 1);
    assert_eq!(e.last_argv(), ["--resume", SID, "--model", "opus"]);
    // Review finding 7: closed and opened again, the session has the settings the restored
    // Terminal ran with.
    e.c = connect(&e.h).0;
    e.close(t);
    let (_, argv) = e.open(e.claude(Some(SID)));
    assert_eq!(argv, ["--resume", SID, "--model", "opus"]);
}

/// P-8: a session with stored settings starts with them, whatever the request carries.
#[test]
fn reopen_closed_session_uses_stored_settings() {
    let mut e = env(|_| {});
    make_jsonl(&e.h, &e.cwd, SID);
    let (t, _) = e.open(with(e.claude(Some(SID)), true, &["--model opus"]));
    e.close(t);
    let (t2, argv) = e.open(with(e.claude(Some(SID)), false, &["--effort low"]));
    assert_eq!(argv, [SKIP, "--resume", SID, "--model", "opus"]);
    let info = e.info(t2);
    assert_eq!(
        info.spec.startup_parameters,
        Some(strings(&["--model opus"]))
    );
    assert_eq!(info.spec.skip_permissions, Some(true));
}

/// A14: the effective spec is checked: a request whose own parameters would be refused
/// opens a session with stored settings, which replace them.
#[test]
fn open_checks_the_effective_spec() {
    let mut e = env(|_| {});
    make_jsonl(&e.h, &e.cwd, SID);
    let (t, _) = e.open(with(e.claude(Some(SID)), false, &["--model opus"]));
    e.close(t);
    let (_, argv) = e.open(with(e.claude(Some(SID)), false, &["--resume other"]));
    assert_eq!(argv, ["--resume", SID, "--model", "opus"]);
}

/// P-8: a new chat starts with what the request carries.
#[test]
fn new_chat_uses_request_settings() {
    let mut e = env(|_| {});
    let (_, argv) = e.open(with(e.claude(Some(SID_B)), false, &["--effort low"]));
    assert_eq!(argv, ["--session-id", SID_B, "--effort", "low"]);
    let (_, argv) = e.open(with(e.agent("codex", None), false, &["-m o3"]));
    assert_eq!(argv, ["-m", "o3"]);
}

#[test]
fn stored_settings_survive_restart() {
    let mut e = env(|_| {});
    make_jsonl(&e.h, &e.cwd, SID);
    let (t, _) = e.open(with(e.claude(Some(SID)), false, &["--model opus"]));
    e.restart(1, |_| {});
    assert_eq!(e.last_argv(), ["--resume", SID, "--model", "opus"]);
    e.close(t);
    let (_, argv) = e.open(e.claude(Some(SID)));
    assert_eq!(argv, ["--resume", SID, "--model", "opus"]);
}

/// The state file of the rjw.15 build (no `sessionSettings`): restored with its flag, the
/// next state file has the seeded entry, and the session reopens with skip on.
#[test]
fn rjw15_state_upgrades() {
    let h = TestHome::new();
    let cwd = h.project("app");
    make_jsonl(&h, &cwd, SID);
    let t = Uuid::new_v4();
    let record = PersistedTerminal {
        rights: Default::default(),
        terminal: t,
        spec: LaunchSpec {
            skip_permissions: Some(true),
            ..claude_spec(&cwd, Some(SID))
        },
        meta: serde_json::Map::new(),
        cols: 80,
        rows: 24,
        created_at_ms: 1,
        leader: None,
        prompt_id_floor: None,
        closing: false,
    };
    save_atomic(&h.paths().state, &[record]).unwrap();
    assert!(!fs::read_to_string(h.paths().state)
        .unwrap()
        .contains("sessionSettings"));
    let mut e = env_in(h, |_| {});
    e.fake.wait_pids(1);
    assert_eq!(e.last_argv(), [SKIP, "--resume", SID]);
    let entry = e.stored(SID).expect("seeded from the record");
    assert_eq!(entry["skipPermissions"], json!(true));
    e.close(t);
    let (_, argv) = e.open(e.claude(Some(SID)));
    assert_eq!(argv, [SKIP, "--resume", SID]);
}

/// A12: the store is seeded only from a file without the key, never afterwards.
#[test]
fn settings_seeded_only_once() {
    let h = TestHome::new();
    let cwd = h.project("app");
    make_jsonl(&h, &cwd, SID);
    let record = PersistedTerminal {
        rights: Default::default(),
        terminal: Uuid::new_v4(),
        spec: LaunchSpec {
            skip_permissions: Some(true),
            ..claude_spec(&cwd, Some(SID))
        },
        meta: serde_json::Map::new(),
        cols: 80,
        rows: 24,
        created_at_ms: 1,
        leader: None,
        prompt_id_floor: None,
        closing: false,
    };
    save_atomic_with(&h.paths().state, &[record], Some(&[])).unwrap();
    let e = env_in(h, |_| {});
    e.fake.wait_pids(1);
    assert!(e.stored(SID).is_none(), "{:?}", e.settings());
    assert_eq!(e.h.state_json()["sessionSettings"], json!([]));
}

#[test]
fn settings_bound_evicts_oldest() {
    let mut e = env(|c| c.session_settings_max = 2);
    let mut ts = vec![];
    for (i, sid) in [SID, SID_B, "cccccccc-2222-3333-4444-555555555555"]
        .iter()
        .enumerate()
    {
        let (t, _) = e.open(with(e.claude(Some(sid)), false, &[&format!("--p{i}")]));
        ts.push(t);
    }
    let sids: Vec<String> = e
        .settings()
        .iter()
        .map(|s| s["sessionId"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(sids, [SID_B, "cccccccc-2222-3333-4444-555555555555"]);
}

/// P-7 through a Desktop's `term.update`: the new session gets the Terminal's settings, an
/// older entry of another session stays.
#[test]
fn term_update_link_stores_settings_for_new_session() {
    let mut e = env(|_| {});
    let (other, _) = e.open(with(e.claude(Some(SID_B)), true, &[]));
    let (t, _) = e.open(with(e.agent("codex", None), false, &["-m o3"]));
    e.c.request(&ClientMsg::TermUpdate {
        terminal: t,
        session_id: Some(SID.into()),
        meta: None,
    })
    .unwrap();
    let entry = e.stored(SID).expect("the linked session's entry");
    assert_eq!(entry["agent"], "codex");
    assert_eq!(entry["startupParameters"], json!(["-m o3"]));
    assert!(e.stored(SID_B).is_some());
    let _ = other;
}

/// A1/A15: a parameter that makes the agent exit at once ends the Terminal; a Relaunch of
/// the ended Terminal starts it again with other parameters, and every connection that
/// still shows it, attached before or after the exit, gets the new process's output.
#[test]
fn ended_terminal_relaunch_restarts_and_reattaches() {
    let mut e = env(|_| {});
    make_jsonl(&e.h, &e.cwd, SID);
    e.exit_on("--bogus");
    let t = Uuid::new_v4();
    e.c.request(&open_msg(t, with(e.claude(Some(SID)), false, &["--bogus"])))
        .unwrap();
    e.c.attach(t);
    e.c.expect_msg(
        "term.exit",
        |m| matches!(m, ServerMsg::TermExit { terminal, .. } if *terminal == t),
    );
    // A second Desktop attaches after the exit.
    let mut late = connect(&e.h).0;
    late.attach(t);
    late.expect_msg(
        "term.exit",
        |m| matches!(m, ServerMsg::TermExit { terminal, .. } if *terminal == t),
    );
    // And a Mobile.
    let mut mob = mobile(&e.srv);
    mob.attach(t);
    mob.expect_msg(
        "term.exit",
        |m| matches!(m, ServerMsg::TermExit { terminal, .. } if *terminal == t),
    );
    assert!(e.info(t).exit_code.is_some());
    let n = e.fake.pids().len();
    let r =
        e.c.request(&relaunch_msg(t, None, Some(&["--model opus"])))
            .unwrap();
    assert_eq!(r["relaunched"], json!(true));
    let pid = res_pid(&r);
    e.fake.wait_pids(n + 1);
    assert_eq!(e.last_argv(), ["--resume", SID, "--model", "opus"]);
    for c in [&mut e.c, &mut late, &mut mob] {
        let got = c.output_until(t, &format!("pid {pid} "));
        assert!(find(&got, RESET).is_some(), "a reset before the new output");
    }
    let info = e.info(t);
    assert_eq!(info.exit_code, None);
    assert_eq!(info.pid, Some(pid));
    // The same settings start an ended Terminal again (no no-op for an ended one).
    e.exit_on("--effort");
    let r =
        e.c.request(&relaunch_msg(t, None, Some(&["--effort high"])))
            .unwrap();
    assert_eq!(r["relaunched"], json!(true));
    // Wait on the list, not on a `term.exit`: the first exit may have reached this client
    // twice (broadcast, and again on its attach), so a stale one could match.
    let second = res_pid(&r);
    e.c.terminals_where(|l| {
        l.iter()
            .any(|i| i.terminal == t && i.pid == Some(second) && i.exit_code.is_some())
    });
    exit_on_nothing(&e.cwd);
    let r =
        e.c.request(&relaunch_msg(t, None, Some(&["--effort high"])))
            .unwrap();
    assert_eq!(r["relaunched"], json!(true));
    assert_eq!(e.info(t).exit_code, None);
}

/// A11: an ended Terminal is not relaunched while another Terminal runs its session.
#[test]
fn ended_terminal_relaunch_refused_while_session_runs() {
    let mut e = env(|_| {});
    make_jsonl(&e.h, &e.cwd, SID);
    let (t, _) = e.open(e.claude(Some(SID)));
    // Point it at another session, end it, then open the session elsewhere.
    e.c.request(&ClientMsg::TermUpdate {
        terminal: t,
        session_id: Some(SID_B.into()),
        meta: None,
    })
    .unwrap();
    kill(e.pid(t));
    e.c.terminals_where(|l| l.iter().any(|i| i.terminal == t && i.exit_code.is_some()));
    let (_, _) = e.open(e.claude(Some(SID_B)));
    let n = e.fake.launches().len();
    let err = e.c.request(&relaunch_msg(t, Some(true), None)).unwrap_err();
    assert_eq!(err, xshell_protocol::msg::SESSION_OPEN);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(e.fake.launches().len(), n);
}

/// A13: a Relaunch whose last save failed says so; the replacement runs. (The intent was
/// saved; the state directory fails only from the signal on.)
#[test]
fn relaunch_save_failure_is_reported() {
    let (reached, release, hook) = gate_hook(xshelld::server::TestPoint::Signalled);
    let mut e = env(|c| c.test_hook = Some(hook));
    make_jsonl(&e.h, &e.cwd, SID);
    let (t, _) = e.open(e.claude(Some(SID)));
    let n = e.fake.pids().len();
    let id = send_req(&mut e.c, &relaunch_msg(t, None, Some(&["--model opus"])));
    reached.recv_timeout(T).unwrap();
    let blocked = block_saves(&e.h);
    release.send(()).unwrap();
    let m = e.c.expect_msg(
        "the relaunch reply",
        |m| matches!(m, ServerMsg::Res(r) if r.id == id),
    );
    drop(blocked);
    let err = format!("{m:?}");
    assert!(err.contains("relaunched (pid "), "{err}");
    e.fake.wait_pids(n + 1);
    assert_eq!(e.last_argv(), ["--resume", SID, "--model", "opus"]);
}

/// A15: closing an ended Terminal whose record cannot be removed from the state file is
/// refused, and the Terminal stays listed.
#[test]
fn close_of_ended_terminal_refused_when_not_saved() {
    let mut e = env(|_| {});
    let t = Uuid::new_v4();
    e.c.request(&open_msg(t, quits_spec(&e.h, &e.cwd)))
        .expect("open");
    e.c.terminals_where(|l| l.iter().any(|i| i.terminal == t && i.exit_code.is_some()));
    let blocked = block_saves(&e.h);
    let r = e.c.request(&ClientMsg::TermClose { terminal: t });
    drop(blocked);
    assert!(r.is_err(), "{r:?}");
    assert!(e.info_list().iter().any(|i| i.terminal == t));
    e.close(t);
    assert!(e.info_list().is_empty());
}

/// A first message follows the parameters, behind `--`.
#[test]
fn first_message_follows_parameters() {
    let mut e = env(|_| {});
    let t = Uuid::new_v4();
    let mut msg = open_msg(t, with(e.claude(Some(SID_B)), false, &["--model opus"]));
    if let ClientMsg::TermOpen { spec } = &mut msg {
        spec.first_message = Some("hi there".into());
    }
    e.c.request(&msg).unwrap();
    assert_eq!(
        e.fake.wait_launches(1)[0],
        ["--session-id", SID_B, "--model", "opus", "--", "hi there"]
    );
}

/// Review finding 5: once the registry is frozen (a stop is under way) a Close of a live
/// Terminal is refused, never acknowledged and then undone by the restore.
#[test]
fn close_refused_while_frozen() {
    let mut e = env(|c| c.kill_grace = Duration::from_secs(3));
    let (t, _) = e.open(e.claude(Some(SID)));
    let stopper = e.srv.stopper();
    let stop = std::thread::spawn(move || stopper.shutdown());
    // Frozen once a record update is refused as such.
    let deadline = std::time::Instant::now() + T;
    loop {
        let r = e.c.request(&ClientMsg::TermUpdate {
            terminal: t,
            session_id: None,
            meta: Some(serde_json::from_value(json!({"title": "x"})).unwrap()),
        });
        if matches!(&r, Err(err) if err.contains("shutting down")) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "never frozen: {r:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
    let r = e.c.request(&ClientMsg::TermClose { terminal: t });
    assert_eq!(r, Err("xshelld is upgrading or shutting down".to_string()));
    stop.join().unwrap();
    assert!(e.srv.wait_timeout(T).is_some());
    // The record is kept as it was: a restart starts it again (the Close was refused).
    let st = e.h.state_json();
    assert_eq!(st["terminals"][0]["terminal"], json!(t));
    assert!(st["terminals"][0].get("closing").is_none(), "{st}");
}

/// Review finding 5: a Close accepted is in the state file before it is acknowledged; a
/// restart before the process has ended ends it and does not start the Terminal again.
#[test]
fn accepted_close_survives_a_restart() {
    let mut e = env(|c| c.kill_grace = Duration::from_secs(3));
    let (t, _) = e.open(e.claude(Some(SID)));
    let pid = first_agent_pid(&e.fake);
    e.c.request(&ClientMsg::TermClose { terminal: t }).unwrap();
    // The fake ignores the hangup: it still runs, and the state file names the intent.
    assert!(alive(pid));
    let st = e.h.state_json();
    assert_eq!(st["terminals"][0]["closing"], json!(true), "{st}");
    // A crash now: the next start finds the record with its intent.
    // Limit: the shutdown below ends the process itself, so this does not show that the
    // restart cleans up a process a real crash leaves running.
    let saved = fs::read(e.h.paths().state).unwrap();
    e.srv.stopper().shutdown();
    assert!(e.srv.wait_timeout(T).is_some());
    fs::write(e.h.paths().state, saved).unwrap();
    let n = e.fake.launches().len();
    e.srv = start(&e.h, |_| {});
    let (c, list) = connect(&e.h);
    e.c = c;
    assert!(list.is_empty(), "{list:?}");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        e.fake.launches().len(),
        n,
        "a closed Terminal was started again"
    );
    assert!(e.h.state_json()["terminals"].as_array().unwrap().is_empty());
}

/// Review finding 8: an open whose save was put in place but not confirmed durable keeps the
/// Terminal listed and says so; it is never reported as failed.
///
/// Unix only: "put in place but not confirmed durable" is a failed sync of the state
/// directory after the rename. Windows has no directory sync, so a save there is never
/// uncertain and `TestPoint::StateDirectorySync` is never reached.
#[cfg(unix)]
#[test]
fn open_with_uncertain_save_stays_listed() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use xshelld::server::{TestHook, TestPoint};
    let fail = Arc::new(AtomicBool::new(false));
    let f = fail.clone();
    let mut e = env(|c| {
        c.test_hook = Some(TestHook(Arc::new(move |_, p| {
            p == TestPoint::StateDirectorySync && f.swap(false, Ordering::SeqCst)
        })))
    });
    fail.store(true, Ordering::SeqCst);
    let t = Uuid::new_v4();
    let r =
        e.c.request(&open_msg(
            t,
            with(e.claude(Some(SID)), false, &["--model opus"]),
        ))
        .expect("an uncertain save is not a failure");
    assert_eq!(r["saveUncertain"], json!(true), "{r}");
    assert!(r["pid"].is_number());
    e.fake.wait_pids(1);
    assert!(e.info_list().iter().any(|i| i.terminal == t));
    assert_eq!(e.h.state_json()["terminals"][0]["terminal"], json!(t));
    // A durable open does not carry the field.
    let (_, _) = e.open(e.claude(Some(SID_B)));
}

/// Review finding 9: a stored entry the agent's rules refuse is dropped at load, so it
/// cannot lock its session out of being opened.
#[test]
fn bad_stored_settings_entry_is_dropped_at_load() {
    let h = TestHome::new();
    let cwd = h.project("app");
    let entry = xshell_core::terminal::state::PersistedSessionSettings {
        agent: "claude".into(),
        session_id: SID.into(),
        cwd: cwd.to_string_lossy().into_owned(),
        skip_permissions: false,
        startup_parameters: vec!["--resume other".into()],
    };
    save_atomic_with(&h.paths().state, &[], Some(&[entry])).unwrap();
    let mut e = env_in(h, |_| {});
    assert!(e.stored(SID).is_none(), "{:?}", e.settings());
    let (_, argv) = e.open(e.claude(Some(SID)));
    assert_eq!(argv, ["--session-id", SID]);
}

/// Review finding 6: a `term.update` cannot move a Terminal onto a session another live
/// Terminal runs.
#[test]
fn term_update_refused_onto_a_held_session() {
    let mut e = env(|_| {});
    let (_a, _) = e.open(e.claude(Some(SID)));
    let (b, _) = e.open(e.claude(Some(SID_B)));
    let err =
        e.c.request(&ClientMsg::TermUpdate {
            terminal: b,
            session_id: Some(SID.into()),
            meta: None,
        })
        .unwrap_err();
    assert_eq!(err, xshell_protocol::msg::SESSION_OPEN);
    assert_eq!(e.info(b).spec.session_id.as_deref(), Some(SID_B));
}

/// Review finding 4: a later word that names a subcommand is refused on a new Codex chat.
#[test]
fn subcommand_word_refused_on_codex() {
    let mut e = env(|_| {});
    let err =
        e.c.request(&open_msg(
            Uuid::new_v4(),
            with(e.agent("codex", None), false, &["--search resume"]),
        ))
        .unwrap_err();
    let r = refusal(&err);
    assert_eq!(
        (r.code, r.entry.as_str()),
        (RefusalCode::NotOption, "--search resume")
    );
    assert!(e.fake.launches().is_empty());
}

/// A hook that holds the thread reaching `point` until released; and fails `fail` points
/// while the flag is set.
fn gate_hook(
    point: xshelld::server::TestPoint,
) -> (
    std::sync::mpsc::Receiver<()>,
    std::sync::mpsc::Sender<()>,
    xshelld::server::TestHook,
) {
    use std::sync::mpsc::channel;
    use std::sync::{Arc, Mutex};
    let (reached_tx, reached) = channel::<()>();
    let (release, release_rx) = channel::<()>();
    let (reached_tx, release_rx) = (Mutex::new(reached_tx), Mutex::new(release_rx));
    let hook = xshelld::server::TestHook(Arc::new(move |_, p| {
        if p == point {
            let _ = reached_tx.lock().unwrap().send(());
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(30));
        }
        false
    }));
    (reached, release, hook)
}

/// Re-review finding 1: a link to session B during a Relaunch: the state file's record and
/// B's stored settings both come from the pending spec, and a restart then a close and a
/// reopen of B start it with the pending settings.
#[test]
fn link_during_relaunch_stores_the_pending_settings_for_the_new_session() {
    let (reached, release, hook) = gate_hook(xshelld::server::TestPoint::Signalled);
    let mut e = env(|c| c.test_hook = Some(hook));
    make_jsonl(&e.h, &e.cwd, SID);
    make_jsonl(&e.h, &e.cwd, SID_B);
    let (t, _) = e.open(with(e.claude(Some(SID)), false, &["--model opus"]));
    send_req(&mut e.c, &relaunch_msg(t, None, Some(&["--effort high"])));
    reached.recv_timeout(T).unwrap();
    // A Desktop links the Terminal to B while the old process is being ended.
    let mut d2 = connect(&e.h).0;
    d2.request(&ClientMsg::TermUpdate {
        terminal: t,
        session_id: Some(SID_B.into()),
        meta: None,
    })
    .unwrap();
    let st = e.h.state_json();
    assert_eq!(st["terminals"][0]["spec"]["sessionId"], json!(SID_B));
    assert_eq!(
        st["terminals"][0]["spec"]["startupParameters"],
        json!(["--effort high"])
    );
    let b = e.stored(SID_B).expect("B's entry");
    assert_eq!(b["startupParameters"], json!(["--effort high"]), "{st}");
    // A crash now (the saved file kept): the restart and a reopen of B agree.
    let saved = fs::read(e.h.paths().state).unwrap();
    let n = e.fake.pids().len();
    e.srv.stopper().shutdown();
    let _ = release.send(());
    assert!(e.srv.wait_timeout(T).is_some());
    fs::write(e.h.paths().state, saved).unwrap();
    e.srv = start(&e.h, |_| {});
    e.fake.wait_pids(n + 1);
    assert_eq!(e.last_argv(), ["--resume", SID_B, "--effort", "high"]);
    e.c = connect(&e.h).0;
    e.close(t);
    let (_, argv) = e.open(e.claude(Some(SID_B)));
    assert_eq!(argv, ["--resume", SID_B, "--effort", "high"]);
}

/// Re-review finding 1: the first save of a Relaunch failing fails the Relaunch; nothing is
/// signalled and nothing starts.
#[test]
fn relaunch_whose_intent_cannot_be_saved_fails_before_signalling() {
    let mut e = env(|_| {});
    make_jsonl(&e.h, &e.cwd, SID);
    let (t, _) = e.open(e.claude(Some(SID)));
    let (pid, agent) = (e.pid(t), first_agent_pid(&e.fake));
    let blocked = block_saves(&e.h);
    let err =
        e.c.request(&relaunch_msg(t, None, Some(&["--model opus"])))
            .unwrap_err();
    drop(blocked);
    assert!(err.starts_with("cannot save the relaunch: "), "{err}");
    std::thread::sleep(Duration::from_millis(500));
    // Two witnesses: the process the Daemon reports and the one the fake logged itself.
    assert!(alive(pid) && alive(agent));
    assert_eq!(e.fake.launches().len(), 1);
    assert_eq!(e.info(t).pid, Some(pid));
    assert_eq!(e.info(t).spec.startup_parameters, None);
}

/// Re-review finding 3: a failed Relaunch leaves the session settings exactly as they were,
/// also an entry the pending settings would have evicted.
#[test]
fn failed_relaunch_restores_the_store() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use xshelld::server::{TestHook, TestPoint};
    let refuse = Arc::new(AtomicBool::new(false));
    let r2 = refuse.clone();
    let mut e = env(|c| {
        c.session_settings_max = 2;
        c.test_hook = Some(TestHook(Arc::new(move |_, p| {
            p == TestPoint::StartWorker && r2.load(Ordering::SeqCst)
        })));
    });
    let a = "aaaaaaaa-2222-3333-4444-555555555555";
    e.open(with(e.claude(Some(a)), false, &["--p-a"]));
    e.open(with(e.claude(Some(SID_B)), false, &["--p-b"]));
    let (t, _) = e.open(e.claude(Some(SID)));
    let before = e.settings();
    assert_eq!(before.len(), 2);
    refuse.store(true, Ordering::SeqCst);
    let err =
        e.c.request(&relaunch_msg(t, None, Some(&["--p-s"])))
            .unwrap_err();
    assert!(err.starts_with("cannot start the relaunch"), "{err}");
    assert_eq!(e.settings(), before, "the store is as before the Relaunch");
    assert!(e.stored(SID).is_none());
    assert_eq!(e.info(t).spec.startup_parameters, None);
}

/// Re-review finding 4: a closed Terminal whose process a restart cannot confirm gone stays
/// a cleanup record: listed, its leader kept, its session held; another Close keeps it.
#[test]
fn unresolved_closed_record_stays_until_confirmed_gone() {
    use xshell_core::terminal::state::Leader;
    fn unkillable(_: &Leader, _: Duration) -> xshelld::server::Cleanup {
        xshelld::server::Cleanup::Unresolved
    }
    let h = TestHome::new();
    let cwd = h.project("app");
    let t = Uuid::new_v4();
    let record = PersistedTerminal {
        rights: Default::default(),
        terminal: t,
        spec: claude_spec(&cwd, Some(SID)),
        meta: serde_json::Map::new(),
        cols: 80,
        rows: 24,
        created_at_ms: 1,
        leader: Some(Leader {
            pid: 999_999,
            start_time: Some(42),
            groups: vec![],
        }),
        prompt_id_floor: None,
        closing: true,
    };
    save_atomic_with(&h.paths().state, &[record], Some(&[])).unwrap();
    let mut e = env_in(h, |c| c.cleanup_override = Some(unkillable));
    assert!(e.info_list().iter().any(|i| i.terminal == t));
    e.c.request(&ClientMsg::TermClose { terminal: t }).unwrap();
    assert!(e.info_list().iter().any(|i| i.terminal == t));
    let st = e.h.state_json();
    assert_eq!(st["terminals"][0]["closing"], json!(true));
    assert_eq!(st["terminals"][0]["leader"]["pid"], json!(999_999));
    // Its session is held: a new Terminal on it is refused.
    let err =
        e.c.request(&open_msg(Uuid::new_v4(), e.claude(Some(SID))))
            .unwrap_err();
    assert!(err.starts_with(xshell_protocol::msg::SESSION_OPEN), "{err}");
}

/// Re-review finding 4: a Close whose save was put in place but not confirmed durable is a
/// success: the process is signalled and the Close is in the state file.
///
/// Unix only, as `open_with_uncertain_save_stays_listed`: no directory sync on Windows.
#[cfg(unix)]
#[test]
fn close_with_uncertain_save_succeeds() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use xshelld::server::{TestHook, TestPoint};
    let fail = Arc::new(AtomicBool::new(false));
    let f = fail.clone();
    let mut e = env(|c| {
        c.test_hook = Some(TestHook(Arc::new(move |_, p| {
            p == TestPoint::StateDirectorySync && f.swap(false, Ordering::SeqCst)
        })))
    });
    let (t, _) = e.open(e.claude(Some(SID)));
    fail.store(true, Ordering::SeqCst);
    e.c.request(&ClientMsg::TermClose { terminal: t })
        .expect("an uncertain save is not a refusal");
    e.c.terminals_where(|l| !l.iter().any(|i| i.terminal == t));
}

/// Re-review finding 2: inline configuration refused as managed is never shown.
#[test]
fn managed_inline_settings_never_shown() {
    let mut e = env(|_| {});
    let err =
        e.c.request(&open_msg(
            Uuid::new_v4(),
            with(
                e.claude(Some(SID)),
                false,
                &[r#"--settings '{"env":{"TOKEN":"abc"}}'"#],
            ),
        ))
        .unwrap_err();
    let r = refusal(&err);
    assert_eq!(
        (r.code, r.entry.as_str()),
        (RefusalCode::Managed, "--settings …")
    );
    assert!(!err.contains("abc"), "{err}");
}
