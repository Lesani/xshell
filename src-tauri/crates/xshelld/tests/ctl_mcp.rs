#![cfg(target_os = "linux")]
//! `xshelld ctl` and `xshelld mcp` as real processes against a real `xshelld serve` with its
//! own home (ADR-0023): a fake agent runs the commands in its own Terminal, the Daemon binds
//! it by session, and a second fake agent receives what it sends. Never the user's Daemon.
//!
//! The fake `claude` sources the project's `agent.sh` (see `common::shared_fake_agents`): raw
//! tty, every byte read appended to `input.bin`, control files `ctl.<n>` run in order. The
//! test process is no Terminal, so what it runs through `xshelld ctl` is the user.

mod common;

use common::*;
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_core::agent_status::AgentStatus;
use xshell_protocol::agent_control::{RightsChange, TerminalRef};
use xshell_protocol::msg::{ClientMsg, OpenSpec};

const AGENT: &str = r#"exec 3<&0
stty raw -echo
cat <&3 >> input.bin &
echo $! >> pids.log
echo "$XSHELL_TERMINAL_ID $XSHELL_TERMINAL_KEY" > terminal.id
: > started
n=0
while :; do
  if [ -f "ctl.$n" ]; then . "./ctl.$n"; : > "ack.$n"; n=$((n + 1)); else sleep 0.02; fi
done
"#;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/tests/fixtures/prompts")
        .join(format!("{name}.raw"))
}

fn claude_lines(texts: &[(&str, &str)]) -> String {
    let mut s = String::new();
    let mut parent = Value::Null;
    for (i, (role, text)) in texts.iter().enumerate() {
        let uuid = format!("00000000-0000-0000-0000-{i:012}");
        let content = if *role == "user" {
            json!(text)
        } else {
            json!([{"type": "text", "text": text}])
        };
        s.push_str(
            &json!({
                "type": role, "uuid": uuid, "parentUuid": parent,
                "timestamp": "2026-12-10T10:00:00Z",
                "message": {"role": role, "content": content},
            })
            .to_string(),
        );
        s.push('\n');
        parent = json!(uuid);
    }
    s
}

struct Term {
    id: Uuid,
    cwd: PathBuf,
}

impl Term {
    fn id8(&self) -> String {
        self.id.to_string()[..8].to_string()
    }

    fn file(&self, name: &str) -> String {
        fs::read_to_string(self.cwd.join(name)).unwrap_or_default()
    }

    /// Wait for `name` to exist and be non-empty, and return it.
    fn wait_file(&self, name: &str, within: Duration) -> String {
        let deadline = Instant::now() + within;
        loop {
            let s = self.file(name);
            if !s.trim().is_empty() {
                return s;
            }
            assert!(
                Instant::now() < deadline,
                "no {name} in {}",
                self.cwd.display()
            );
            std::thread::sleep(ms(20));
        }
    }

    fn input(&self) -> String {
        String::from_utf8_lossy(&fs::read(self.cwd.join("input.bin")).unwrap_or_default())
            .into_owned()
    }

    fn wait_input(&self, needle: &str) {
        let deadline = Instant::now() + T;
        while !self.input().contains(needle) {
            assert!(
                Instant::now() < deadline,
                "{needle:?} never typed; got {:?}",
                self.input()
            );
            std::thread::sleep(ms(20));
        }
    }

    /// Run `line` in this Terminal's shell, as its own process in its own session.
    fn run(&self, line: &str) {
        let n = (0..)
            .find(|n| !self.cwd.join(format!("ctl.{n}")).exists())
            .unwrap();
        let tmp = self.cwd.join(format!(".ctl.{n}"));
        fs::write(&tmp, format!("{line}\n")).unwrap();
        fs::rename(&tmp, self.cwd.join(format!("ctl.{n}"))).unwrap();
        let ack = self.cwd.join(format!("ack.{n}"));
        let deadline = Instant::now() + T;
        while !ack.exists() {
            assert!(Instant::now() < deadline, "{line:?} not run");
            std::thread::sleep(ms(10));
        }
    }

    /// `(<id>.<run>, <key>)` as its environment holds them.
    fn claim(&self) -> (String, String) {
        let s = self.wait_file("terminal.id", T);
        let (id, key) = s.trim().split_once(' ').unwrap();
        (id.to_string(), key.to_string())
    }
}

/// `xshelld` as a command that reaches only the test's own Daemon: a developer's shell may
/// itself be an xshell Terminal, whose environment names another Daemon and Terminal.
fn cmd(h: &TestHome) -> Command {
    let mut c = bin_cmd(h);
    for k in [
        "XSHELL_EVENT_SOCKET",
        "XSHELL_TERMINAL_ID",
        "XSHELL_TERMINAL_KEY",
        "XSHELL_EVENT_EXE",
    ] {
        c.env_remove(k);
    }
    c
}

struct World {
    h: TestHome,
    serve: Option<ServeProc>,
    desk: Client,
    reapers: Vec<FakeReaper>,
    n: usize,
}

impl World {
    fn new() -> World {
        shared_fake_agents();
        let h = TestHome::new();
        std::env::remove_var("XSHELL_EVENT_SOCKET");
        std::env::remove_var("XSHELL_TERMINAL_ID");
        std::env::remove_var("XSHELL_TERMINAL_KEY");
        let serve = World::serve(&h);
        let mut desk = Client::connect(&h.paths().socket);
        desk.hello(range(1, 1));
        World {
            h,
            serve: Some(serve),
            desk,
            reapers: vec![],
            n: 0,
        }
    }

    fn serve(h: &TestHome) -> ServeProc {
        ServeProc::start(
            h,
            &[
                ("XSHELL_EVENT_EXE", bin()),
                // The fake agents echo nothing of a paste.
                ("XSHELLD_TEST_SUBMIT_SETTLE", "off"),
            ],
        )
    }

    /// SIGKILL the Daemon (no cleanup at all) and start it again on the same home.
    fn crash_and_restart(&mut self) {
        let mut s = self.serve.take().unwrap();
        unsafe { libc::kill(s.pid(), libc::SIGKILL) };
        assert!(s.wait_exit(T).is_some());
        self.serve = Some(World::serve(&self.h));
        self.desk = Client::connect(&self.h.paths().socket);
        self.desk.hello(range(1, 1));
    }

    /// A Claude Terminal with its composer showing, and a conversation file `lines`.
    fn agent(&mut self, lines: &[(&str, &str)]) -> Term {
        self.n += 1;
        let cwd = self.h.project(&format!("p{}", self.n));
        fs::write(cwd.join("agent.sh"), AGENT).unwrap();
        let sid = Uuid::new_v4().to_string();
        make_jsonl(&self.h, &cwd, &sid);
        if !lines.is_empty() {
            let file = self
                .h
                .home()
                .join(".claude/projects")
                .join(xshell_core::claude::encode_project_name(
                    &cwd.to_string_lossy(),
                ))
                .join(format!("{sid}.jsonl"));
            fs::write(file, claude_lines(lines)).unwrap();
        }
        self.reapers.push(FakeReaper(cwd.join("pids.log")));
        let id = Uuid::new_v4();
        self.desk
            .request(&ClientMsg::TermOpen {
                spec: OpenSpec {
                    terminal: id,
                    launch: claude_spec(&cwd, Some(&sid)),
                    // The prompt fixtures are drawn for this size.
                    cols: 100,
                    rows: 30,
                    meta: Default::default(),
                    first_message: None,
                    adopt_existing: false,
                },
            })
            .unwrap();
        let t = Term { id, cwd };
        let deadline = Instant::now() + T;
        while !t.cwd.join("started").exists() {
            assert!(Instant::now() < deadline, "the fake agent did not start");
            std::thread::sleep(ms(20));
        }
        t.run(&format!(
            "cat '{}'; printf '\\033[?2004h'",
            fixture("claude-composer-idle").display()
        ));
        t
    }

    fn status(&mut self, t: &Term, s: AgentStatus) {
        let run: u64 = t.claim().0.rsplit_once('.').unwrap().1.parse().unwrap();
        self.desk
            .request(&ClientMsg::TermEvent {
                terminal: t.id,
                run,
                status: s,
                session_id: None,
                session_reason: None,
                session_incarnation: None,
                session_seq: None,
                link_only: false,
                session_cwd: None,
            })
            .unwrap();
    }

    /// `xshelld ctl <args>` as the user (a child of the test, not of any Terminal).
    fn ctl(&self, args: &[&str]) -> (i32, Value) {
        let mut c = cmd(&self.h);
        c.arg("ctl").args(args).arg("--json");
        let o = c.output().unwrap();
        let v = serde_json::from_slice(&o.stdout)
            .unwrap_or_else(|e| panic!("{args:?}: {e}: {:?}", String::from_utf8_lossy(&o.stdout)));
        (o.status.code().unwrap(), v)
    }
}

/// The result of `out`, the file a Terminal wrote `xshelld ctl … --json` to.
fn json_file(t: &Term, name: &str) -> Value {
    serde_json::from_str(&t.wait_file(name, T)).unwrap()
}

#[test]
fn ctl_inside_terminal_binds_by_session() {
    let mut w = World::new();
    let a = w.agent(&[]);
    let x = bin();
    // With its environment, and with the claim stripped: still that Terminal.
    a.run(&format!("'{x}' ctl whoami --json > who1.json"));
    a.run(&format!(
        "env -u XSHELL_TERMINAL_ID -u XSHELL_TERMINAL_KEY '{x}' ctl whoami --json > who2.json"
    ));
    for f in ["who1.json", "who2.json"] {
        let v = json_file(&a, f);
        assert_eq!(v["ok"], true, "{f}: {v}");
        assert_eq!(v["result"]["kind"], "terminal", "{f}: {v}");
        assert_eq!(v["result"]["terminal"], a.id.to_string(), "{f}: {v}");
    }
    // The test process is no Terminal: the user.
    let (code, v) = w.ctl(&["whoami"]);
    assert_eq!(
        (code, v["result"]["kind"].as_str()),
        (0, Some("user")),
        "{v}"
    );
    // Human output without --json, exit code 2 for a wrong command line.
    let o = cmd(&w.h).args(["ctl", "whoami"]).output().unwrap();
    assert!(String::from_utf8_lossy(&o.stdout).starts_with("you are the user on "));
    let o = cmd(&w.h).args(["ctl", "frobnicate"]).output().unwrap();
    assert_eq!(o.status.code(), Some(2));
    // No Daemon: exit 3.
    let o = cmd(&w.h)
        .args(["ctl", "--socket", "/nonexistent/x.sock", "whoami"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(3), "{o:?}");
}

#[test]
fn ctl_send_wait_read_between_two_fake_agents() {
    let mut w = World::new();
    let a = w.agent(&[]);
    let b = w.agent(&[("user", "Use ctl"), ("assistant", "PONG")]);
    let x = bin();
    let b8 = b.id8();

    // Without a Link: refused, exit 1, nothing typed.
    a.run(&format!(
        "'{x}' ctl send {b8} nope --json > s0.out; echo $? > s0.code"
    ));
    assert_eq!(a.wait_file("s0.code", T).trim(), "1");
    assert_eq!(json_file(&a, "s0.out")["error"]["code"], "unknown_terminal");

    // The user gives A a Link to B.
    let (code, v) = w.ctl(&["link", "add", "--holder", &a.id8(), "--target", &b8]);
    assert_eq!(code, 0, "{v}");

    a.run(&format!(
        "'{x}' ctl send {b8} 'reply with the word PONG' --json > send.out; echo $? > send.code"
    ));
    assert_eq!(
        a.wait_file("send.code", T).trim(),
        "0",
        "{}",
        a.file("send.out")
    );
    let sent = json_file(&a, "send.out");
    let reply = sent["result"]["reply"].as_str().unwrap().to_string();
    // B's screen shows the header the Daemon wrote, naming A, then the text.
    b.wait_input("reply with the word PONG");
    let typed = b.input();
    assert!(typed.contains("From xshell Terminal"), "{typed:?}");
    assert!(typed.contains(&a.id8()), "{typed:?}");
    assert!(
        typed.find("From xshell Terminal") < typed.find("reply with the word PONG"),
        "{typed:?}"
    );

    // A waits for B's answer to that message (in the background of A's shell).
    a.run(&format!(
        "('{x}' ctl wait {b8} --reply {reply} --timeout 30 --json > wait.out; echo $? > wait.code) &"
    ));
    std::thread::sleep(ms(300));
    w.status(&b, AgentStatus::Working);
    std::thread::sleep(ms(100));
    w.status(&b, AgentStatus::Finished);
    assert_eq!(
        a.wait_file("wait.code", Duration::from_secs(15)).trim(),
        "0",
        "{}",
        a.file("wait.out")
    );
    let waited = json_file(&a, "wait.out");
    assert_eq!(waited["result"]["outcome"], "finished", "{waited}");

    a.run(&format!(
        "'{x}' ctl read {b8} --limit 3 --json > read.out; echo $? > read.code"
    ));
    assert_eq!(a.wait_file("read.code", T).trim(), "0");
    let read = json_file(&a, "read.out");
    assert!(
        read["result"]["entries"].to_string().contains("PONG"),
        "{read}"
    );

    // A wait with nothing to wait for times out resumably: exit 4.
    a.run(&format!(
        "'{x}' ctl wait {b8} --after 99999999999999 --timeout 1 --json > wt.out; echo $? > wt.code"
    ));
    assert_eq!(
        a.wait_file("wt.code", T).trim(),
        "4",
        "{}",
        a.file("wt.out")
    );
    assert_eq!(json_file(&a, "wt.out")["result"]["outcome"], "timeout");

    // The Link removed: the same send fails again.
    let (code, v) = w.ctl(&["link", "remove", "--holder", &a.id8(), "--target", &b8]);
    assert_eq!(code, 0, "{v}");
    a.run(&format!(
        "'{x}' ctl send {b8} again --json > s2.out; echo $? > s2.code"
    ));
    assert_eq!(a.wait_file("s2.code", T).trim(), "1");
    assert_eq!(json_file(&a, "s2.out")["error"]["code"], "unknown_terminal");
}

/// A message accepted before the Daemon was killed: after its restart a wait for the reply
/// says it was lost (it may not have been typed), through ctl and MCP alike, while an id the
/// Daemon never gave stays unknown.
#[test]
fn a_reply_from_before_a_daemon_crash_is_lost_not_unknown() {
    let mut w = World::new();
    let b = w.agent(&[]);
    let b8 = b.id8();
    let (code, v) = w.ctl(&["send", &b8, "are you there"]);
    assert_eq!(code, 0, "{v}");
    let reply = v["result"]["reply"].as_str().unwrap().to_string();
    // Known before the crash.
    let (code, v) = w.ctl(&["wait", &b8, "--reply", &reply, "--timeout", "1"]);
    assert_eq!(code, 4, "{v}");

    w.crash_and_restart();
    let deadline = Instant::now() + T;
    let v = loop {
        let (code, v) = w.ctl(&["wait", &b8, "--reply", &reply, "--timeout", "1"]);
        if v["error"]["code"] != "unknown_terminal" || Instant::now() > deadline {
            assert_eq!(code, 1, "{v}");
            break v;
        }
        std::thread::sleep(ms(100));
    };
    assert_eq!(v["error"]["code"], "reply_lost", "{v}");
    assert_eq!(
        v["error"]["message"],
        "The Daemon restarted before this message was confirmed. It may not have been typed: check with read.",
        "{v}"
    );
    let never = Uuid::new_v4().to_string();
    let (_, v) = w.ctl(&["wait", &b8, "--reply", &never, "--timeout", "1"]);
    assert_eq!(v["error"]["code"], "unknown_reply", "{v}");

    // The same answer as an MCP tool result.
    let mut m = Mcp::start(&w, &[]);
    let i = m.req("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}));
    m.answer(i);
    m.write(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let r = m.call(
        "xshell_wait",
        json!({"target": b8, "reply": reply, "timeoutS": 1}),
    );
    assert_eq!(r["isError"], true, "{r}");
    assert_eq!(r["structuredContent"]["code"], "reply_lost", "{r}");

    // A message sent in this run is known again.
    let (code, v) = w.ctl(&["send", &b8, "again"]);
    assert_eq!(code, 0, "{v}");
    let reply = v["result"]["reply"].as_str().unwrap().to_string();
    let (code, v) = w.ctl(&["wait", &b8, "--reply", &reply, "--timeout", "1"]);
    assert_eq!(code, 4, "{v}");
}

struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    /// Every line the server writes, read on a thread of its own.
    out: std::sync::mpsc::Receiver<Value>,
    /// Notifications read while looking for an answer.
    notes: Vec<Value>,
    next: u64,
}

impl Mcp {
    fn start(w: &World, env: &[(&str, &str)]) -> Mcp {
        let mut c = cmd(&w.h);
        c.arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (k, v) in env {
            c.env(k, v);
        }
        let mut child = c.spawn().unwrap();
        let stdin = child.stdin.take();
        let mut lines = BufReader::new(child.stdout.take().unwrap());
        let (tx, out) = std::sync::mpsc::channel();
        std::thread::spawn(move || loop {
            let mut s = String::new();
            if lines.read_line(&mut s).unwrap_or(0) == 0 {
                return;
            }
            if tx.send(serde_json::from_str(&s).unwrap()).is_err() {
                return;
            }
        });
        Mcp {
            child,
            stdin,
            out,
            notes: vec![],
            next: 1,
        }
    }

    fn write(&mut self, v: &Value) {
        let w = self.stdin.as_mut().unwrap();
        writeln!(w, "{v}").unwrap();
        w.flush().unwrap();
    }

    /// Send a request, return its id.
    fn req(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next;
        self.next += 1;
        self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    fn line(&mut self) -> Value {
        self.out
            .recv_timeout(T)
            .expect("xshelld mcp wrote nothing, or closed its output")
    }

    /// The answer to `id`; notifications on the way are kept in `notes`.
    fn answer(&mut self, id: u64) -> Value {
        loop {
            let v = self.line();
            if v.get("id").is_none() {
                self.notes.push(v);
                continue;
            }
            assert_eq!(v["id"], id, "{v}");
            return v;
        }
    }

    fn call(&mut self, name: &str, args: Value) -> Value {
        let id = self.req("tools/call", json!({"name": name, "arguments": args}));
        self.answer(id)["result"].clone()
    }

    /// The names `tools/list` gives now.
    fn tools(&mut self) -> Vec<String> {
        let id = self.req("tools/list", json!({}));
        self.answer(id)["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    /// Wait for `notifications/tools/list_changed` (one already read counts).
    fn list_changed(&mut self) {
        let v = if self.notes.is_empty() {
            self.line()
        } else {
            self.notes.remove(0)
        };
        assert_eq!(v["method"], "notifications/tools/list_changed", "{v}");
    }

    /// Nothing more within `d`.
    fn quiet(&mut self, d: Duration) {
        assert!(self.notes.is_empty(), "{:?}", self.notes);
        if let Ok(v) = self.out.recv_timeout(d) {
            panic!("unexpected: {v}");
        }
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn mcp_child_process_full_session() {
    let mut w = World::new();
    let a = w.agent(&[]);
    let b = w.agent(&[("user", "Use mcp"), ("assistant", "PONG")]);
    let c = w.agent(&[]);
    let (id, key) = a.claim();
    let mut m = Mcp::start(
        &w,
        &[("XSHELL_TERMINAL_ID", &id), ("XSHELL_TERMINAL_KEY", &key)],
    );

    let i = m.req("initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}));
    assert_eq!(m.answer(i)["result"]["serverInfo"]["name"], "xshell");
    m.write(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    // No rights yet: only what works for everyone.
    assert_eq!(m.tools(), ["xshell_whoami", "xshell_request"]);

    // Bound by the claim: the process is no child of A's shell.
    let who = m.call("xshell_whoami", json!({}));
    assert_eq!(who["structuredContent"]["kind"], "terminal", "{who}");
    assert_eq!(who["structuredContent"]["terminal"], a.id.to_string());

    // No Link: a Terminal the caller may not see is unknown to it (and says so as a tool
    // result with the code).
    let r = m.call("xshell_send", json!({"target": b.id8(), "text": "hi"}));
    assert_eq!(r["isError"], true, "{r}");
    assert_eq!(r["structuredContent"]["code"], "unknown_terminal");
    let r = m.call("xshell_read", json!({"target": c.id8()}));
    assert_eq!(r["structuredContent"]["code"], "unknown_terminal");

    let (code, v) = w.ctl(&["link", "add", "--holder", &a.id8(), "--target", &b.id8()]);
    assert_eq!(code, 0, "{v}");
    m.list_changed();
    let r = m.call(
        "xshell_send",
        json!({"target": b.id8(), "text": "say PONG"}),
    );
    assert_eq!(r["isError"], false, "{r}");
    let reply = r["structuredContent"]["reply"]
        .as_str()
        .unwrap()
        .to_string();
    b.wait_input("say PONG");
    assert!(b.input().contains("From xshell Terminal"));

    // A wait is pending; ping and tools/list are answered meanwhile, then the wait ends.
    let wid = m.req(
        "tools/call",
        json!({"name": "xshell_wait", "arguments": {"target": b.id8(), "reply": reply, "timeoutS": 20}}),
    );
    std::thread::sleep(ms(300));
    let p = m.req("ping", json!({}));
    assert_eq!(m.answer(p)["result"], json!({}));
    let l = m.req("tools/list", json!({}));
    assert_eq!(m.answer(l)["result"]["tools"].as_array().unwrap().len(), 7);
    w.status(&b, AgentStatus::Working);
    std::thread::sleep(ms(100));
    w.status(&b, AgentStatus::Finished);
    let done = m.answer(wid);
    assert_eq!(
        done["result"]["structuredContent"]["outcome"], "finished",
        "{done}"
    );

    let r = m.call("xshell_read", json!({"target": b.id8(), "limit": 3}));
    assert!(
        r["content"][0]["text"].as_str().unwrap().contains("PONG"),
        "{r}"
    );

    // A timed-out wait is resumed with its `resume` object.
    let r = m.call(
        "xshell_wait",
        json!({"target": b.id8(), "after": 99999999999999u64, "timeoutS": 1}),
    );
    assert_eq!(r["structuredContent"]["outcome"], "timeout", "{r}");
    assert_eq!(r["structuredContent"]["done"], false);
    let resume = r["structuredContent"]["resume"].clone();
    let r = m.call("xshell_wait", json!({"resume": resume, "timeoutS": 1}));
    assert_eq!(r["structuredContent"]["outcome"], "timeout", "{r}");

    // Closing stdin ends the server cleanly.
    drop(m.stdin.take());
    let deadline = Instant::now() + T;
    loop {
        if let Some(s) = m.child.try_wait().unwrap() {
            assert!(s.success());
            break;
        }
        assert!(Instant::now() < deadline, "xshelld mcp did not exit");
        std::thread::sleep(ms(20));
    }
}

/// The tools `xshelld mcp --terminal-only` lists follow the Terminal's rights while it runs:
/// each change is told with `notifications/tools/list_changed`; a tool not listed is still
/// refused by the Daemon as before.
#[test]
fn mcp_tools_follow_the_terminals_rights() {
    let mut w = World::new();
    let a = w.agent(&[]);
    let b = w.agent(&[]);
    let (id, key) = a.claim();
    let mut m = Mcp::start(
        &w,
        &[("XSHELL_TERMINAL_ID", &id), ("XSHELL_TERMINAL_KEY", &key)],
    );
    let i = m.req(
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}),
    );
    let init = m.answer(i);
    assert_eq!(init["result"]["capabilities"]["tools"]["listChanged"], true);
    m.write(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let two = ["xshell_whoami", "xshell_request"];
    assert_eq!(m.tools(), two);
    m.quiet(ms(500));

    // Not listed: refused by the Daemon exactly as before.
    let r = m.call(
        "xshell_open",
        json!({"agent": "claude", "project": a.cwd.to_string_lossy()}),
    );
    assert_eq!(r["structuredContent"]["code"], "no_right", "{r}");
    let r = m.call("xshell_send", json!({"target": b.id8(), "text": "hi"}));
    assert_eq!(r["structuredContent"]["code"], "unknown_terminal", "{r}");

    // A Link given.
    let (code, v) = w.ctl(&["link", "add", "--holder", &a.id8(), "--target", &b.id8()]);
    assert_eq!(code, 0, "{v}");
    m.list_changed();
    let with_link = [
        "xshell_whoami",
        "xshell_request",
        "xshell_terminals",
        "xshell_send",
        "xshell_read",
        "xshell_wait",
        "xshell_link_remove",
    ];
    assert_eq!(m.tools(), with_link);
    let who = m.call("xshell_whoami", json!({}));
    assert_eq!(
        who["structuredContent"]["rights"]["links"][0]["target"]["terminal"],
        b.id.to_string(),
        "{who}"
    );

    // Answer prompts on for that Link (the Desktop's change).
    let set = |w: &mut World, change: RightsChange| {
        w.desk
            .request(&ClientMsg::TermRights {
                terminal: a.id,
                change,
            })
            .unwrap();
    };
    set(
        &mut w,
        RightsChange::LinkSetAnswer {
            target: TerminalRef::local(b.id),
            answer_prompts: true,
        },
    );
    m.list_changed();
    assert!(m.tools().contains(&"xshell_answer".to_string()));

    // Control on: everything.
    set(&mut w, RightsChange::Control { on: true });
    m.list_changed();
    assert_eq!(m.tools().len(), 20);

    // All taken back: the tools go.
    set(&mut w, RightsChange::Control { on: false });
    m.list_changed();
    let (code, v) = w.ctl(&["link", "remove", "--holder", &a.id8(), "--target", &b.id8()]);
    assert_eq!(code, 0, "{v}");
    // One or two notifications, as the changes are seen; the list ends with two tools.
    let deadline = Instant::now() + T;
    loop {
        if m.tools() == two {
            break;
        }
        assert!(Instant::now() < deadline, "the tools never went");
        std::thread::sleep(ms(100));
    }
    let r = m.call("xshell_read", json!({"target": b.id8()}));
    assert_eq!(r["structuredContent"]["code"], "unknown_terminal", "{r}");
}

/// The Daemon killed while `xshelld mcp` runs: its list falls to what needs no rights (told
/// with `list_changed`), and comes back once the restarted Daemon confirms the caller. Without
/// a claim the fallback is never the user's set.
#[test]
fn mcp_list_falls_back_while_the_daemon_is_gone_and_recovers() {
    let mut w = World::new();
    let mut m = Mcp::start(&w, &[]);
    let i = m.req("initialize", json!({"protocolVersion": "2025-06-18"}));
    m.answer(i);
    m.write(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    let user = m.tools();
    assert_eq!(user.len(), 18, "{user:?}");
    assert!(!user.contains(&"xshell_request".to_string()));

    let mut s = w.serve.take().unwrap();
    unsafe { libc::kill(s.pid(), libc::SIGKILL) };
    assert!(s.wait_exit(T).is_some());
    m.list_changed();
    assert_eq!(m.tools(), ["xshell_whoami"]);

    w.serve = Some(World::serve(&w.h));
    m.list_changed();
    assert_eq!(m.tools(), user);
}
