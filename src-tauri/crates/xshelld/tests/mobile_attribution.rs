#![cfg(unix)]
//! Who typed a message (ADR-0023, slice 7 amendment M5), as a Mobile and a Desktop read it:
//! the user entry the Daemon typed for an agent carries its sender (`from`) in chat pages,
//! appends, agent reads and the last line; `term.submit-state` carries it too. A sender a
//! Mobile is not shown reads "another agent" there and in the sender line of the text. The
//! same text typed by a person is never attributed, nor a message that was not typed.
//! In-process server, fake agents (as `agent_ops.rs`); assertions on the bodies received.
//! Never the user's Daemon.

mod common;

use common::*;
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_core::launch::LaunchSpec;
use xshell_protocol::agent_control::{AgentOp, RightsChange, TerminalArg, TerminalRef};
use xshell_protocol::msg::{ClientMsg, Hello, OpenSpec, ServerMsg, TerminalInfo};
use xshelld::server::{ExitReason, Role, ServerHandle, TestHook, TestPoint};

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

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// The point to hold at, and how many threads reached it since it was set.
type Held = (Option<TestPoint>, usize);

/// Holds the thread that reaches a [`TestPoint`] while it is set.
#[derive(Clone, Default)]
struct Hold(Arc<(Mutex<Held>, Condvar)>);

impl Hold {
    fn hook(&self) -> TestHook {
        let me = self.clone();
        TestHook(Arc::new(move |_, p| {
            let (m, cv) = &*me.0;
            let mut g = m.lock().unwrap();
            if g.0 == Some(p) {
                g.1 += 1;
                cv.notify_all();
                let deadline = Instant::now() + T;
                while g.0 == Some(p) && Instant::now() < deadline {
                    g = cv.wait_timeout(g, ms(50)).unwrap().0;
                }
            }
            false
        }))
    }

    fn at(&self, point: Option<TestPoint>) {
        let (m, cv) = &*self.0;
        *m.lock().unwrap() = (point, 0);
        cv.notify_all();
    }

    fn wait_held(&self) {
        let (m, cv) = &*self.0;
        let deadline = Instant::now() + T;
        let mut g = m.lock().unwrap();
        while g.1 == 0 {
            assert!(Instant::now() < deadline, "nothing was held");
            g = cv.wait_timeout(g, ms(50)).unwrap().0;
        }
    }
}

#[derive(Clone)]
struct Term {
    id: Uuid,
    cwd: PathBuf,
}

impl Term {
    fn input(&self) -> Vec<u8> {
        fs::read(self.cwd.join("input.bin")).unwrap_or_default()
    }

    /// Waits until the input holds a whole bracketed paste (and its Enter, if `enter`);
    /// returns the text pasted.
    fn pasted(&self, enter: bool) -> String {
        let end: &[u8] = if enter { b"\x1b[201~\r" } else { b"\x1b[201~" };
        let deadline = Instant::now() + T;
        loop {
            let i = self.input();
            if i.ends_with(end) {
                std::thread::sleep(ms(200));
                let s = String::from_utf8(self.input()).unwrap();
                let s = s.strip_prefix("\x1b[200~").unwrap();
                return s.split("\x1b[201~").next().unwrap().to_string();
            }
            assert!(Instant::now() < deadline, "not pasted: {:?}", i);
            std::thread::sleep(ms(20));
        }
    }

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

    fn claim(&self) -> xshell_protocol::agent_control::CallerClaim {
        let deadline = Instant::now() + T;
        loop {
            let s = fs::read_to_string(self.cwd.join("terminal.id")).unwrap_or_default();
            if let Some((id, key)) = s.trim().split_once(' ') {
                let (t, run) = id.split_once('.').unwrap();
                if t.parse::<Uuid>().ok() == Some(self.id) {
                    return xshell_protocol::agent_control::CallerClaim {
                        terminal: self.id,
                        run: run.parse().unwrap(),
                        key: key.to_string(),
                    };
                }
            }
            assert!(Instant::now() < deadline, "no terminal.id");
            std::thread::sleep(ms(20));
        }
    }
}

struct Env {
    h: TestHome,
    srv: ServerHandle,
    desk: Client,
    hold: Hold,
    reapers: Vec<FakeReaper>,
}

fn env_in(h: TestHome) -> Env {
    shared_fake_agents();
    let hold = Hold::default();
    let hook = hold.hook();
    let srv = start(&h, |c| c.test_hook = Some(hook));
    let desk = Client::in_process(&srv, Role::Desktop);
    Env {
        h,
        srv,
        desk,
        hold,
        reapers: vec![],
    }
}

fn env() -> Env {
    env_in(TestHome::new())
}

fn surface(srv: &ServerHandle) -> Client {
    let mut c = Client::in_process_raw(srv, Role::Desktop);
    c.send(
        &ClientMsg::Hello(Hello {
            protocol: range(1, 1),
            version: "test".into(),
            capabilities: vec!["agent.surface".into()],
            build: None,
            desktop: None,
        }),
        None,
    );
    c.expect_msg("hello", |m| matches!(m, ServerMsg::Hello(_)));
    c
}

impl Env {
    fn open_with(&mut self, tweak: impl FnOnce(&mut LaunchSpec)) -> Term {
        let cwd = self.h.project(&format!("p{}", self.reapers.len()));
        fs::write(cwd.join("agent.sh"), AGENT).unwrap();
        let sid = Uuid::new_v4().to_string();
        make_jsonl(&self.h, &cwd, &sid);
        let mut launch = LaunchSpec {
            agent: Some("claude".into()),
            shell_mode: Some("claude".into()),
            session_id: Some(sid),
            cwd: cwd.to_string_lossy().into_owned(),
            ..Default::default()
        };
        tweak(&mut launch);
        self.reapers.push(FakeReaper(cwd.join("pids.log")));
        let id = Uuid::new_v4();
        self.desk
            .request(&ClientMsg::TermOpen {
                spec: OpenSpec {
                    terminal: id,
                    launch,
                    cols: 100,
                    rows: 30,
                    meta: Default::default(),
                    first_message: None,
                    adopt_existing: false,
                },
            })
            .unwrap();
        let deadline = Instant::now() + T;
        while !cwd.join("started").exists() {
            assert!(Instant::now() < deadline, "the fake agent did not start");
            std::thread::sleep(ms(20));
        }
        Term { id, cwd }
    }

    fn open(&mut self) -> Term {
        self.open_with(|_| {})
    }

    /// An agent a Mobile is not shown: Claude run through a launch prefix.
    fn hidden(&mut self) -> Term {
        self.open_with(|s| s.launch_prefix = Some(vec!["env".into()]))
    }

    /// A Claude Terminal showing its composer, ready for a message.
    fn ready(&mut self) -> Term {
        let t = self.open();
        Self::show_composer(&t);
        let deadline = Instant::now() + T;
        while self.srv.reply_ready(t.id) != Some(Ok(())) {
            assert!(Instant::now() < deadline, "not ready");
            std::thread::sleep(ms(20));
        }
        t
    }

    fn show_composer(t: &Term) {
        let raw = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/prompts/claude-composer-idle.raw");
        t.run(&format!("cat '{}'; printf '\\033[?2004h'", raw.display()));
    }

    fn link(&mut self, holder: &Term, target: &Term) {
        self.desk
            .request(&ClientMsg::TermRights {
                terminal: holder.id,
                change: RightsChange::LinkAdd {
                    target: TerminalRef::local(target.id),
                    answer_prompts: false,
                },
            })
            .unwrap();
    }

    fn op(&self, who: Option<&Term>, op: AgentOp) -> Result<Value, String> {
        surface(&self.srv).request(&ClientMsg::AgentOp {
            caller: who.map(Term::claim),
            op,
        })
    }

    fn send(&self, from: &Term, to: &Term, text: &str) -> Uuid {
        let r = self
            .op(
                Some(from),
                AgentOp::Send {
                    target: TerminalArg::new(to.id.to_string()),
                    text: text.into(),
                },
            )
            .unwrap();
        r["reply"].as_str().unwrap().parse().unwrap()
    }

    fn info(&self, role: Role, t: &Term) -> TerminalInfo {
        let mut c = Client::in_process_raw(&self.srv, role);
        c.hello(range(1, 1))
            .1
            .into_iter()
            .find(|i| i.terminal == t.id)
            .expect("listed")
    }

    fn session_file(&self, t: &Term) -> PathBuf {
        let spec = self.info(Role::Desktop, t).spec;
        self.h
            .home()
            .join(".claude/projects")
            .join(xshell_core::claude::encode_project_name(&spec.cwd))
            .join(format!("{}.jsonl", spec.session_id.unwrap()))
    }

    /// The agent recorded a user message: one line appended to `t`'s session.
    fn entry(&self, t: &Term, text: &str, at_ms: u64) {
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(self.session_file(t))
            .unwrap();
        let line = json!({"type": "user", "timestamp": xshell_core::time::unix_ms_to_iso(at_ms),
                          "cwd": t.cwd, "message": {"role": "user", "content": text}});
        writeln!(f, "{line}").unwrap();
    }

    /// A finished turn: the Daemon reads the last line again.
    fn finished(&mut self, t: &Term) {
        let run = t.claim().run;
        self.desk
            .request(&ClientMsg::TermEvent {
                terminal: t.id,
                run,
                status: xshell_core::agent_status::AgentStatus::Finished,
                session_id: None,
                session_reason: None,
                session_incarnation: None,
                session_seq: None,
                link_only: false,
                session_cwd: None,
            })
            .unwrap();
    }

    /// The last line `role` is sent for `t`, once its text is `want`.
    fn last_line(&self, role: Role, t: &Term, want: impl Fn(&str) -> bool) -> Value {
        let deadline = Instant::now() + T;
        loop {
            let i = self.info(role, t);
            if let Some(l) = &i.last_line {
                if want(&l.text) {
                    return serde_json::to_value(l).unwrap();
                }
            }
            assert!(Instant::now() < deadline, "last line {:?}", i.last_line);
            std::thread::sleep(ms(50));
        }
    }

    fn host(&self) -> String {
        self.op(None, AgentOp::Whoami).unwrap()["hostName"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn marks_file(&self) -> Value {
        let p = self.h.paths().state.with_file_name("attribution.json");
        // Absent: nothing was ever remembered.
        match fs::read(p) {
            Ok(b) => serde_json::from_slice(&b).unwrap(),
            Err(_) => json!({"marks": {}}),
        }
    }
}

/// The user entries of a page or an append: (text, from).
fn users(items: &Value) -> Vec<(String, Value)> {
    items
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "user")
        .map(|e| {
            (
                e["text"].as_str().unwrap().to_string(),
                e.get("from").cloned().unwrap_or(Value::Null),
            )
        })
        .collect()
}

fn subscribe(c: &mut Client, t: &Term) -> Value {
    c.request(&ClientMsg::SessionSubscribe {
        terminal: t.id,
        limit: None,
    })
    .unwrap()
}

fn sender_json(t: &Term, host: &str) -> Value {
    json!({"kind": "terminal", "terminal": TerminalRef::local(t.id), "name": "unnamed",
           "agent": "claude", "hostName": host})
}

/// The `term.submit-state` of `reply` in state `state` a client got.
fn submit_state(c: &mut Client, reply: Uuid, state: &str) -> Value {
    let m = c
        .try_msg(T, |m| {
            matches!(m, ServerMsg::TermSubmitState { reply: r, state: s, .. }
                if *r == reply && serde_json::to_value(s).unwrap()["state"] == state)
        })
        .unwrap_or_else(|| panic!("no submit-state {state}; log {:?}", c.summary()));
    serde_json::to_value(m).unwrap()
}

// ── The paths ───────────────────────────────────────────────────────────────

/// The message the Daemon typed carries its sender in the page, the append, an agent's
/// read, the last line and the submit state; the same text typed by a person before or
/// after it does not.
#[test]
fn a_typed_message_carries_its_sender_and_a_persons_identical_text_does_not() {
    let mut e = env();
    let a = e.open();
    let b = e.ready();
    e.link(&a, &b);
    let host = e.host();
    let mut m = Client::in_process(&e.srv, Role::Mobile);
    // A person typed the very same text (sender line included) before the Enter.
    let full = format!(
        "From xshell Terminal \"unnamed\" (claude, {host}, {}):\nrun the tests",
        &a.id.simple().to_string()[..8]
    );
    e.entry(&b, &full, now_ms());
    let reply = e.send(&a, &b, "run the tests");
    assert_eq!(b.pasted(true), full);
    let state = submit_state(&mut m, reply, "sent");
    assert_eq!(state["from"], sender_json(&a, &host), "{state}");
    assert_eq!(state.get("leftInInput"), None, "{state}");
    // Then the agent recorded the message, and finished (its last line is read again).
    e.entry(&b, &full, now_ms());
    e.finished(&b);
    let want = vec![
        (full.clone(), Value::Null),
        (full.clone(), sender_json(&a, &host)),
    ];
    let mut d = Client::in_process(&e.srv, Role::Desktop);
    for c in [&mut m, &mut d] {
        let page = subscribe(c, &b);
        assert_eq!(users(&page["items"]), want, "{page}");
    }
    // The last line, with the sender line's length to skip (the person's earlier one was
    // the last line before).
    let deadline = Instant::now() + T;
    let line = loop {
        let line = e.last_line(Role::Mobile, &b, |t| t.ends_with("run the tests"));
        if line.get("sender").is_some() || Instant::now() > deadline {
            break line;
        }
        std::thread::sleep(ms(50));
    };
    assert_eq!(line["sender"]["kind"], "terminal", "{line}");
    assert_eq!(line["sender"]["terminal"], json!(TerminalRef::local(a.id)));
    let header = full.lines().next().unwrap();
    assert_eq!(line["sender"]["skip"], json!(header.chars().count() + 1));
    // The same text again, typed by a person afterwards: an append without a sender.
    e.entry(&b, &full, now_ms());
    e.finished(&b);
    for c in [&mut m, &mut d] {
        let ap = c
            .try_msg(
                T,
                |x| matches!(x, ServerMsg::SessionAppend { terminal, .. } if *terminal == b.id),
            )
            .expect("an append");
        let ap = serde_json::to_value(ap).unwrap();
        assert_eq!(
            users(&ap["items"]),
            vec![(full.clone(), Value::Null)],
            "{ap}"
        );
    }
    // A fresh page still has exactly the one.
    let page = subscribe(&mut m, &b);
    let senders: Vec<bool> = users(&page["items"])
        .iter()
        .map(|u| !u.1.is_null())
        .collect();
    assert_eq!(senders, vec![false, true, false], "{page}");
    let line = e.last_line(Role::Mobile, &b, |_| true);
    assert_eq!(line.get("sender"), None, "a person's last line: {line}");
    // An agent's read: the user sees the sender; an agent that cannot see the sender reads
    // another agent.
    let c = e.open();
    e.link(&c, &b);
    let read = |who: Option<&Term>| {
        e.op(
            who,
            AgentOp::Read {
                target: TerminalArg::new(b.id.to_string()),
                limit: Some(10),
                before: None,
            },
        )
        .unwrap()
    };
    let r = read(None);
    let from: Vec<Value> = users(&r["entries"]).into_iter().map(|u| u.1).collect();
    assert_eq!(
        from,
        vec![Value::Null, sender_json(&a, &host), Value::Null],
        "{r}"
    );
    let r = read(Some(&c));
    let from: Vec<Value> = users(&r["entries"]).into_iter().map(|u| u.1).collect();
    assert_eq!(
        from,
        vec![Value::Null, json!({"kind": "other-agent"}), Value::Null],
        "{r}"
    );
    // A page of older entries carries it too.
    let page = m
        .request(&ClientMsg::SessionSubscribe {
            terminal: b.id,
            limit: Some(1),
        })
        .unwrap();
    let older = m
        .request(&ClientMsg::SessionPage {
            terminal: b.id,
            gen: page["gen"].as_u64().unwrap(),
            before: page["before"].as_u64().unwrap(),
            limit: Some(1),
        })
        .unwrap();
    assert_eq!(
        users(&older["items"]),
        vec![(full, sender_json(&a, &host))],
        "{older}"
    );
}

/// A sender a Mobile is not shown (an agent run through a launch prefix) is "another
/// agent" on every Mobile path, its sender line replaced; the Desktop reads it as it is.
#[test]
fn a_hidden_sender_is_another_agent_for_a_mobile() {
    let mut e = env();
    let w = e.hidden();
    let b = e.ready();
    e.link(&w, &b);
    let host = e.host();
    let mut m = Client::in_process(&e.srv, Role::Mobile);
    let reply = e.send(&w, &b, "deploy it");
    let full = b.pasted(true);
    let id8 = w.id.simple().to_string()[..8].to_string();
    assert!(full.contains(&id8), "{full}");
    let state = submit_state(&mut m, reply, "sent");
    assert_eq!(state["from"], json!({"kind": "other-agent"}), "{state}");
    assert!(!state.to_string().contains(&w.id.to_string()));
    e.entry(&b, &full, now_ms());
    e.finished(&b);
    let other = "From another xshell agent:\ndeploy it".to_string();
    let page = subscribe(&mut m, &b);
    assert_eq!(
        users(&page["items"]),
        vec![(other, json!({"kind": "other-agent"}))],
        "{page}"
    );
    assert!(!page.to_string().contains(&id8), "{page}");
    let mut d = Client::in_process(&e.srv, Role::Desktop);
    let page = subscribe(&mut d, &b);
    assert_eq!(
        users(&page["items"]),
        vec![(full, sender_json(&w, &host))],
        "{page}"
    );
    let line = e.last_line(Role::Mobile, &b, |t| t.ends_with("deploy it"));
    assert_eq!(
        line,
        json!({"from": "user", "text": "From another xshell agent: deploy it",
               "sender": {"kind": "other-agent", "skip": 27}}),
    );
    // Unattributed text naming it (a person pasted a sender line) is hidden as well.
    e.entry(
        &b,
        &format!("From xshell Terminal \"x\" (claude, h, {id8}):\nhi"),
        now_ms(),
    );
    e.finished(&b);
    let line = e.last_line(Role::Mobile, &b, |t| t.ends_with("hi"));
    assert_eq!(line["text"], "From another xshell agent: hi", "{line}");
    assert_eq!(line.get("sender"), None, "{line}");
}

/// A message admitted but returned before its paste leaves no attribution; one pasted with
/// its Enter withheld (`unconfirmed`) neither, and says its text was left in the input.
#[test]
fn a_message_not_typed_is_never_attributed() {
    let mut e = env();
    let a = e.open();
    let b = e.ready();
    e.link(&a, &b);
    let mut m = Client::in_process(&e.srv, Role::Mobile);
    // Returned: the Link taken back while the message waits for its paste.
    e.hold.at(Some(TestPoint::SubmitPaste));
    let reply = {
        let mut c = surface(&e.srv);
        let claim = a.claim();
        let b2 = b.id;
        let bg = std::thread::spawn(move || {
            c.request(&ClientMsg::AgentOp {
                caller: Some(claim),
                op: AgentOp::Send {
                    target: TerminalArg::new(b2.to_string()),
                    text: "returned".into(),
                },
            })
        });
        e.hold.wait_held();
        e.desk
            .request(&ClientMsg::TermRights {
                terminal: a.id,
                change: RightsChange::LinkRemove {
                    target: TerminalRef::local(b.id),
                },
            })
            .unwrap();
        e.hold.at(None);
        let r = bg.join().unwrap().unwrap();
        r["reply"].as_str().unwrap().parse::<Uuid>().unwrap()
    };
    let st = submit_state(&mut m, reply, "returned");
    assert_eq!(st.get("leftInInput"), None, "{st}");
    // Unconfirmed: the Link taken back after the checked paste, so the Enter is withheld.
    e.link(&a, &b);
    e.hold.at(Some(TestPoint::SubmitRightsChecked));
    let mut c = surface(&e.srv);
    let claim = a.claim();
    let b2 = b.id;
    let bg = std::thread::spawn(move || {
        c.request(&ClientMsg::AgentOp {
            caller: Some(claim),
            op: AgentOp::Send {
                target: TerminalArg::new(b2.to_string()),
                text: "fenced".into(),
            },
        })
    });
    e.hold.wait_held();
    let revoke = {
        let mut c = Client::in_process(&e.srv, Role::Desktop);
        let a = a.id;
        let target = b.id;
        std::thread::spawn(move || {
            c.request(&ClientMsg::TermRights {
                terminal: a,
                change: RightsChange::LinkRemove {
                    target: TerminalRef::local(target),
                },
            })
        })
    };
    std::thread::sleep(ms(300));
    e.hold.at(None);
    revoke.join().unwrap().unwrap();
    let reply2: Uuid = bg.join().unwrap().unwrap()["reply"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let pasted = b.pasted(false);
    let st = submit_state(&mut m, reply2, "unconfirmed");
    assert_eq!(st["leftInInput"], json!(true), "{st}");
    assert_eq!(st["from"]["kind"], "terminal", "{st}");
    // The agent records both texts anyway (a person sent them): neither is attributed.
    let returned = pasted.replace("fenced", "returned");
    e.entry(&b, &returned, now_ms());
    e.entry(&b, &pasted, now_ms());
    let page = subscribe(&mut m, &b);
    assert!(
        users(&page["items"]).iter().all(|u| u.1.is_null()),
        "{page}"
    );
    // Nothing was remembered for b.
    let marks = e.marks_file();
    assert!(marks["marks"].get(b.id.to_string()).is_none(), "{marks}");
}

/// Review 3: the newest entry read first (the last line) is a person's identical message
/// written after the Daemon's: it gets no sender, and the earlier one, read later in a page,
/// does.
#[test]
fn a_last_line_read_first_does_not_take_a_later_identical_message() {
    let mut e = env();
    let a = e.open();
    let b = e.ready();
    e.link(&a, &b);
    let host = e.host();
    e.send(&a, &b, "run the tests");
    let full = b.pasted(true);
    e.entry(&b, &full, now_ms()); // the message
    e.entry(&b, &full, now_ms()); // a person, the same text
    e.finished(&b);
    let line = e.last_line(Role::Desktop, &b, |t| t.ends_with("run the tests"));
    assert_eq!(line.get("sender"), None, "{line}");
    let mut m = Client::in_process(&e.srv, Role::Mobile);
    let page = subscribe(&mut m, &b);
    assert_eq!(
        users(&page["items"]),
        vec![(full.clone(), sender_json(&a, &host)), (full, Value::Null)],
        "{page}"
    );
}

/// An entry the agent records long after the Enter (a message typed while it works, other
/// conversation in between) is attributed: by its place after the Enter, not its time.
#[test]
fn a_delayed_entry_is_attributed() {
    let mut e = env();
    let a = e.open();
    let b = e.ready();
    e.link(&a, &b);
    let host = e.host();
    e.send(&a, &b, "later");
    let full = b.pasted(true);
    let mut m = Client::in_process(&e.srv, Role::Mobile);
    let page = subscribe(&mut m, &b);
    assert!(users(&page["items"]).is_empty(), "{page}");
    // Later, while subscribed: other messages first, then this one.
    std::thread::sleep(ms(2500));
    e.entry(&b, "something else", now_ms());
    e.entry(&b, &full, now_ms());
    e.finished(&b);
    let ap = m
        .try_msg(
            T,
            |x| matches!(x, ServerMsg::SessionAppend { terminal, .. } if *terminal == b.id),
        )
        .expect("an append");
    let ap = serde_json::to_value(ap).unwrap();
    let got = users(&ap["items"]);
    assert_eq!(got.last(), Some(&(full, sender_json(&a, &host))), "{ap}");
    assert!(got[..got.len() - 1].iter().all(|u| u.1.is_null()), "{ap}");
}

/// The attribution is the Terminal's: kept across Relaunch and a restart (restore), gone
/// when the Terminal is closed; the file is private and holds no text.
#[test]
fn attribution_survives_relaunch_and_restart_and_goes_with_close() {
    let mut e = env();
    let a = e.open();
    let b = e.ready();
    e.link(&a, &b);
    let host = e.host();
    e.send(&a, &b, "keep me");
    let full = b.pasted(true);
    e.entry(&b, &full, now_ms());
    let want = vec![(full.clone(), sender_json(&a, &host))];
    let mut m = Client::in_process(&e.srv, Role::Mobile);
    assert_eq!(users(&subscribe(&mut m, &b)["items"]), want);
    let path = e.h.paths().state.with_file_name("attribution.json");
    let raw = fs::read_to_string(&path).unwrap();
    assert!(!raw.contains("keep me"), "{raw}");
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let r = e
        .desk
        .request(&ClientMsg::TermRelaunch {
            terminal: b.id,
            skip_permissions: Some(true),
            startup_parameters: None,
        })
        .unwrap();
    assert_eq!(r["relaunched"], json!(true), "{r}");
    let mut m = Client::in_process(&e.srv, Role::Mobile);
    assert_eq!(
        users(&subscribe(&mut m, &b)["items"]),
        want,
        "after Relaunch"
    );
    // A restart: the Terminals are restored, and so is who typed what.
    let Env {
        desk,
        srv,
        h,
        reapers,
        ..
    } = e;
    drop((desk, m));
    Client::in_process(&srv, Role::Desktop)
        .request(&ClientMsg::DaemonUpgrade)
        .unwrap();
    assert_eq!(srv.wait(), ExitReason::Upgrade);
    let mut e = env_in(h);
    e.reapers = reapers;
    let mut m = Client::in_process(&e.srv, Role::Mobile);
    assert_eq!(
        users(&subscribe(&mut m, &b)["items"]),
        want,
        "after restart"
    );
    assert!(e.marks_file()["marks"].get(b.id.to_string()).is_some());
    e.desk
        .request(&ClientMsg::TermClose { terminal: b.id })
        .unwrap();
    let deadline = Instant::now() + T;
    while e.marks_file()["marks"].get(b.id.to_string()).is_some() {
        assert!(Instant::now() < deadline, "the marks stayed after close");
        std::thread::sleep(ms(50));
    }
}

/// Review 1: a Mobile's `call` results that carry message or title text (message previews,
/// first-prompt titles) show a hidden sender's line replaced; the Desktop's do not.
#[test]
fn history_calls_hide_a_sender_a_mobile_is_not_shown() {
    let mut e = env();
    let w = e.hidden();
    let b = e.ready();
    e.link(&w, &b);
    e.send(&w, &b, "deploy it");
    let full = b.pasted(true);
    e.entry(&b, &full, now_ms());
    let id8 = w.id.simple().to_string()[..8].to_string();
    let spec = e.info(Role::Desktop, &b).spec;
    let enc = xshell_core::claude::encode_project_name(&spec.cwd);
    let sid = spec.session_id.clone().unwrap();
    let calls = [
        (
            "get_session_messages",
            json!({"encodedName": enc, "sessionId": sid, "limit": 10}),
        ),
        (
            "get_project_sessions",
            json!({"cwd": spec.cwd, "limit": 10}),
        ),
        ("get_sessions", json!({"encodedName": enc})),
        ("get_all_recent_sessions", json!({"limit": 10})),
    ];
    let mut m = Client::in_process(&e.srv, Role::Mobile);
    let mut d = Client::in_process(&e.srv, Role::Desktop);
    for (method, params) in calls {
        // The Desktop's read first: a cache it fills is not what the Mobile gets, and the
        // Mobile's projected read fills no cache the Desktop then gets (checked below).
        d.call(method, params.clone()).unwrap();
        let mobile = m.call(method, params.clone()).unwrap().to_string();
        assert!(!mobile.contains(&id8), "{method}: {mobile}");
        assert!(
            mobile.contains("From another xshell agent:"),
            "{method}: {mobile}"
        );
        let desk = d.call(method, params).unwrap().to_string();
        assert!(
            desk.contains("From xshell Terminal \\\"unnamed\\\""),
            "{method}: {desk}"
        );
    }
}
