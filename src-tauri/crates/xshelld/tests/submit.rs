#![cfg(unix)]
//! Chat View replies (`term.submit`, capability `term.submit`), end to end against an
//! in-process server.
//!
//! The shared fake `claude` and `codex` source the working directory's `agent.sh`: it puts
//! the tty in raw mode, appends every byte it reads to `input.bin`, appends `stty size` to
//! `sizes.log` on every SIGWINCH, and then runs control files (`ctl.<n>`, in order,
//! acknowledged with `ack.<n>`). The screens it shows are the composer and prompt fixtures of
//! `xshell-core` (`crates/core/tests/fixtures/prompts`), and it turns bracketed paste on and
//! off as the real agents do.

mod common;

use common::*;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

use xshell_core::agent_status::AgentStatus;
use xshell_core::launch::LaunchSpec;
use xshell_protocol::msg::{
    ClientMsg, OpenSpec, ReplyState, ReplyStatusEntry, ReturnReason, ServerMsg, SubmitAccepted,
    SUBMIT_MAX_BYTES, SUBMIT_MAX_FILES, SUBMIT_NEEDS_YOU, SUBMIT_NOT_CHAT, SUBMIT_NOT_DROPPED,
    SUBMIT_NO_NONBLOCK, SUBMIT_NO_VT_INPUT, SUBMIT_QUEUE_FULL, SUBMIT_QUEUE_MAX, SUBMIT_STATUS_MAX,
    SUBMIT_STATUS_TOO_MANY, SUBMIT_STUCK, SUBMIT_TOO_MANY_FILES, SUBMIT_UNCONFIRMED,
    SUBMIT_UNSUPPORTED,
};
use xshelld::server::{Config, Role, ServerHandle, TestHook, TestPoint, REPLY_NOT_YET};

const AGENT: &str = r#"exec 3<&0
stty raw -echo
trap 'stty size >> sizes.log' WINCH
cat <&3 >> input.bin &
echo $! >> pids.log
echo "$XSHELL_TERMINAL_ID" > terminal.id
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
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/tests/fixtures/prompts")
        .join(format!("{name}.raw"));
    assert!(p.exists(), "{}", p.display());
    p
}

/// The bytes a reply of `text` is typed as.
fn typed(text: &str) -> Vec<u8> {
    let mut v = b"\x1b[200~".to_vec();
    v.extend_from_slice(text.as_bytes());
    v.extend_from_slice(b"\x1b[201~\r");
    v
}

/// Holds the thread that reaches a [`TestPoint`] while it is set.
#[derive(Clone, Default)]
struct Hold(Arc<(Mutex<Held>, Condvar)>);

/// The point to hold at, and how many threads reached it since it was set.
type Held = (Option<TestPoint>, usize);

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
        let mut g = m.lock().unwrap();
        g.0 = point;
        g.1 = 0;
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

struct Env {
    h: TestHome,
    srv: ServerHandle,
    desk: Client,
    hold: Hold,
    reapers: Vec<FakeReaper>,
}

/// One fake agent Terminal.
#[derive(Clone)]
struct Term {
    id: Uuid,
    cwd: PathBuf,
    agent: &'static str,
}

impl Term {
    fn file(&self, name: &str) -> Vec<u8> {
        fs::read(self.cwd.join(name)).unwrap_or_default()
    }

    fn input(&self) -> Vec<u8> {
        self.file("input.bin")
    }

    fn sizes(&self) -> String {
        String::from_utf8(self.file("sizes.log")).unwrap()
    }

    /// Wait until `input.bin` is `want`, then check it stays so for a while.
    fn expect_input(&self, want: &[u8]) {
        let deadline = Instant::now() + T;
        while self.input().len() < want.len() && Instant::now() < deadline {
            std::thread::sleep(ms(20));
        }
        std::thread::sleep(ms(300));
        assert_eq!(
            String::from_utf8_lossy(&self.input()),
            String::from_utf8_lossy(want)
        );
    }

    /// Run `line` in the fake and wait until it has.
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

    /// Show fixture `name`, with bracketed paste on (`paste`) or off.
    fn show(&self, name: &str, paste: bool) {
        let mode = if paste { 'h' } else { 'l' };
        self.run(&format!(
            "cat '{}'; printf '\\033[?2004{mode}'",
            fixture(name).display()
        ));
    }

    fn composer(&self) -> &'static str {
        match self.agent {
            "codex" => "codex-composer-idle",
            _ => "claude-composer-idle",
        }
    }

    /// Draw the agent's composer with `input` typed in it, bracketed paste on (`paste`) or
    /// off.
    fn draw_input(&self, input: &str, paste: bool) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let file = self
            .cwd
            .join(format!("drawn.{}.raw", N.fetch_add(1, Ordering::SeqCst)));
        fs::write(&file, screen(self.agent, input, false)).unwrap();
        let mode = if paste { 'h' } else { 'l' };
        self.run(&format!(
            "cat '{}'; printf '\\033[?2004{mode}'",
            file.display()
        ));
    }

    /// The agent takes a reply that shows as `shown` in its composer: drawn there, looked at
    /// by the Daemon (a reply must wait for it to look), then the composer empty again. The
    /// Daemon's evidence that the reply was taken (#106).
    fn took(&self, shown: &str) {
        self.took_with(shown, true);
    }

    fn took_with(&self, shown: &str, paste: bool) {
        self.draw_input(shown, paste);
        std::thread::sleep(ms(400));
        self.draw_input("", paste);
    }
}

fn env() -> Env {
    env_with(|_| {})
}

fn env_with(tweak: impl FnOnce(&mut Config)) -> Env {
    shared_fake_agents();
    let h = TestHome::new();
    let hold = Hold::default();
    let hook = hold.hook();
    let srv = start(&h, |c| {
        c.test_hook = Some(hook);
        tweak(c);
    });
    let desk = Client::in_process(&srv, Role::Desktop);
    Env {
        h,
        srv,
        desk,
        hold,
        reapers: vec![],
    }
}

impl Env {
    fn open(&mut self, agent: &'static str) -> Term {
        // A session of its own per Terminal: a Host runs one session in one Terminal only.
        let sid = Uuid::new_v4().to_string();
        let spec = |cwd: &Path| LaunchSpec {
            agent: Some(agent.into()),
            shell_mode: Some("claude".into()),
            session_id: (agent == "claude").then_some(sid),
            cwd: cwd.to_string_lossy().into_owned(),
            ..Default::default()
        };
        self.open_spec(agent, spec)
    }

    fn open_spec(&mut self, agent: &'static str, spec: impl FnOnce(&Path) -> LaunchSpec) -> Term {
        self.open_spec_sized(agent, spec, 100, 30)
    }

    /// `agent` at a phone's size, `cols`×`rows`.
    fn open_sized(&mut self, agent: &'static str, cols: u16, rows: u16) -> Term {
        let sid = Uuid::new_v4().to_string();
        let spec = |cwd: &Path| LaunchSpec {
            agent: Some(agent.into()),
            shell_mode: Some("claude".into()),
            session_id: (agent == "claude").then_some(sid),
            cwd: cwd.to_string_lossy().into_owned(),
            ..Default::default()
        };
        self.open_spec_sized(agent, spec, cols, rows)
    }

    fn open_spec_sized(
        &mut self,
        agent: &'static str,
        spec: impl FnOnce(&Path) -> LaunchSpec,
        cols: u16,
        rows: u16,
    ) -> Term {
        let cwd = self.h.project(&format!("p{}", self.reapers.len()));
        fs::write(cwd.join("agent.sh"), AGENT).unwrap();
        let launch = spec(&cwd);
        let sid = launch.session_id.clone();
        make_jsonl(
            &self.h,
            &cwd,
            &sid.unwrap_or_else(|| Uuid::new_v4().to_string()),
        );
        self.reapers.push(FakeReaper(cwd.join("pids.log")));
        let id = Uuid::new_v4();
        // The size the fixtures are drawn at.
        self.desk
            .request(&ClientMsg::TermOpen {
                spec: OpenSpec {
                    terminal: id,
                    launch,
                    cols,
                    rows,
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
        Term { id, cwd, agent }
    }

    /// `t` shows its agent's composer with bracketed paste on, and the Daemon sees it.
    fn ready(&mut self, agent: &'static str) -> Term {
        let t = self.open(agent);
        t.show(t.composer(), true);
        self.wait_ready(&t, Ok(()));
        t
    }

    /// Wait until the Daemon would answer a reply to `t` with `want` (its screen fed).
    fn wait_ready(&self, t: &Term, want: Result<(), &str>) {
        let want = want.map_err(str::to_string);
        let deadline = Instant::now() + T;
        loop {
            let got = self.srv.reply_ready(t.id).expect("listed");
            if got == want {
                return;
            }
            assert!(Instant::now() < deadline, "{got:?}, not {want:?}");
            std::thread::sleep(ms(20));
        }
    }

    fn mobile(&self) -> Client {
        Client::in_process(&self.srv, Role::Mobile)
    }

    /// What the agent's hook reports (Claude), or its own OSC 9 (Codex, needs you).
    fn status(&mut self, t: &Term, s: AgentStatus) {
        if t.agent == "codex" && s == AgentStatus::NeedsYou {
            t.run(r"printf '\033]9;Approval requested\007'");
            let deadline = Instant::now() + T;
            while self.info(t).agent_status != Some(s) {
                assert!(Instant::now() < deadline, "no needs-you");
                std::thread::sleep(ms(20));
            }
            return;
        }
        let run = self.run_of(t);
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

    /// The Terminal's run, as its hooks are told (`XSHELL_TERMINAL_ID`, `<id>.<run>`).
    fn run_of(&self, t: &Term) -> u64 {
        let id = String::from_utf8(t.file("terminal.id")).unwrap();
        id.trim().rsplit_once('.').unwrap().1.parse().unwrap()
    }

    /// `t` as a new Desktop connection is told.
    fn info(&self, t: &Term) -> xshell_protocol::msg::TerminalInfo {
        let mut c = Client::connect(&self.srv.socket);
        let list = c.hello(range(1, 1)).1;
        list.into_iter()
            .find(|i| i.terminal == t.id)
            .expect("listed")
    }
}

/// A reply sent, its admission answer not read yet.
struct Pending {
    req: u64,
    terminal: Uuid,
    reply: Uuid,
}

fn submit_msg(t: &Term, reply: Uuid, text: &str, files: &[&str]) -> ClientMsg {
    ClientMsg::TermSubmit {
        reply,
        handled_completion_id: None,
        terminal: t.id,
        text: text.into(),
        files: files.iter().map(|f| f.to_string()).collect(),
    }
}

/// Send a `term.submit` without waiting for its answer.
fn send_submit(c: &mut Client, t: &Term, text: &str) -> Pending {
    send_files(c, t, text, &[])
}

fn send_files(c: &mut Client, t: &Term, text: &str, files: &[&str]) -> Pending {
    let req = c.request_id();
    let reply = Uuid::new_v4();
    c.send(&submit_msg(t, reply, text, files), Some(req));
    Pending {
        req,
        terminal: t.id,
        reply,
    }
}

/// The state `c` is told of `reply` to `terminal` (`term.submit-status`).
fn status_of(c: &mut Client, terminal: Uuid, reply: Uuid) -> ReplyState {
    let v = c
        .request(&ClientMsg::TermSubmitStatus {
            terminal,
            replies: vec![reply],
        })
        .unwrap();
    let mut list: Vec<ReplyStatusEntry> = serde_json::from_value(v).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].reply, reply);
    list.remove(0).state
}

/// Poll until `reply` has its final state (a Desktop gets no `term.submit-state`).
fn final_state(c: &mut Client, terminal: Uuid, reply: Uuid) -> ReplyState {
    let deadline = Instant::now() + T;
    loop {
        let s = status_of(c, terminal, reply);
        if s.is_final() {
            return s;
        }
        assert!(Instant::now() < deadline, "{reply}: still {s:?}");
        std::thread::sleep(ms(20));
    }
}

/// A reply's admission answer as its state; the refusal otherwise.
fn admission(c: &mut Client, p: &Pending) -> Result<ReplyState, String> {
    c.wait_res(p.req)
        .map(|v| serde_json::from_value::<SubmitAccepted>(v).unwrap().state)
}

/// A reply's outcome as `term.submit` answered before replies were queued (#106): the
/// admission's refusal, or, once queued, its final state: `sent` is `null`, `unconfirmed`
/// [`SUBMIT_UNCONFIRMED`], a return its reason's old refusal.
fn outcome(c: &mut Client, p: &Pending) -> Result<Value, String> {
    let s = admission(c, p)?;
    assert_eq!(s, ReplyState::Queued, "admitted");
    legacy(final_state(c, p.terminal, p.reply))
}

/// A final state as `term.submit` answered before replies were queued.
fn legacy(s: ReplyState) -> Result<Value, String> {
    match s {
        ReplyState::Sent => Ok(Value::Null),
        ReplyState::Unconfirmed => Err(SUBMIT_UNCONFIRMED.into()),
        ReplyState::Returned { reason } => Err(match reason {
            ReturnReason::NeedsYou => SUBMIT_NEEDS_YOU.into(),
            ReturnReason::Ended => "terminal has exited".into(),
            ReturnReason::Stuck => SUBMIT_STUCK.into(),
            ReturnReason::NoVtInput => SUBMIT_NO_VT_INPUT.into(),
            r => format!("returned {r:?}"),
        }),
        s => panic!("not final: {s:?}"),
    }
}

/// Send `msg` (a `term.submit`) and wait for its [`outcome`].
fn submit_raw(c: &mut Client, msg: ClientMsg) -> Result<Value, String> {
    let ClientMsg::TermSubmit {
        terminal, reply, ..
    } = &msg
    else {
        panic!("not a reply")
    };
    let (terminal, reply) = (*terminal, *reply);
    let req = c.request_id();
    c.send(&msg, Some(req));
    outcome(
        c,
        &Pending {
            req,
            terminal,
            reply,
        },
    )
}

fn submit(c: &mut Client, t: &Term, text: &str) -> Result<Value, String> {
    let p = send_submit(c, t, text);
    outcome(c, &p)
}

/// A reply sent while the agent takes the one before it (`prev`, as its composer shows it:
/// [`Term::took`]); its [`outcome`].
fn submit_after(c: &mut Client, t: &Term, prev: &str, text: &str) -> Result<Value, String> {
    let p = send_submit(c, t, text);
    let s = admission(c, &p)?;
    assert_eq!(s, ReplyState::Queued, "admitted");
    t.took(prev);
    legacy(final_state(c, p.terminal, p.reply))
}

/// Mobile `m` is told `reply`'s states in this order, the last one final.
fn expect_states(m: &mut Client, reply: Uuid, want: &[ReplyState]) {
    let mut got = Vec::new();
    while got.last().is_none_or(|s: &ReplyState| !s.is_final()) {
        let msg = m.expect_msg(
            "term.submit-state",
            |msg| matches!(msg, ServerMsg::TermSubmitState { reply: r, .. } if *r == reply),
        );
        let ServerMsg::TermSubmitState { state, .. } = msg else {
            unreachable!()
        };
        got.push(state);
    }
    assert_eq!(got, want);
}

#[test]
fn pi_status_support_does_not_grant_prompt_or_submit_capability() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.open("pi");
    for fixture in [
        "claude-composer-idle",
        "codex-composer-idle",
        "claude-bash-100x30",
    ] {
        t.show(fixture, true);
        e.status(&t, AgentStatus::Working);
        assert_eq!(
            submit(&mut m, &t, "must not type"),
            Err(SUBMIT_NOT_CHAT.into())
        );
        assert_eq!(
            submit(&mut e.desk, &t, "must not type"),
            Err(SUBMIT_NOT_CHAT.into())
        );
        assert!(t.input().is_empty());
    }
}

#[test]
fn submit_types_paste_then_enter() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    assert_eq!(submit(&mut m, &t, "fix it\r\nplease 🦀"), Ok(Value::Null));
    t.expect_input(&typed("fix it\nplease 🦀"));
    // A Desktop may reply too, once the agent took the first (shown in its composer, then
    // gone).
    assert_eq!(
        submit_after(&mut e.desk, &t, "fix it please 🦀", "/compact"),
        Ok(Value::Null)
    );
    let mut want = typed("fix it\nplease 🦀");
    want.extend(typed("/compact"));
    t.expect_input(&want);
}

#[test]
fn submit_to_codex_composer_marks_working() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("codex");
    e.status(&t, AgentStatus::Finished);
    assert_eq!(e.info(&t).agent_status, Some(AgentStatus::Finished));
    assert_eq!(submit(&mut m, &t, "next step"), Ok(Value::Null));
    t.expect_input(&typed("next step"));
    let deadline = Instant::now() + T;
    while e.info(&t).agent_status != Some(AgentStatus::Working) {
        assert!(Instant::now() < deadline, "the turn did not start");
        std::thread::sleep(ms(20));
    }
}

/// Bracketed paste off (`[200~` would show in the composer), turned off again, or reset:
/// the reply waits, nothing is typed; once it is on the reply is typed, once.
#[test]
fn queued_until_bracketed_paste() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.open("claude");
    t.show("claude-composer-idle", false);
    e.wait_ready(&t, Err(REPLY_NOT_YET));
    let p = send_submit(&mut m, &t, "hi");
    assert_eq!(admission(&mut m, &p), Ok(ReplyState::Queued));
    std::thread::sleep(ms(400));
    assert_eq!(status_of(&mut m, t.id, p.reply), ReplyState::Queued);
    t.expect_input(b"");
    t.run(r"printf '\033[?2004h'");
    expect_states(&mut m, p.reply, &[ReplyState::Typing, ReplyState::Sent]);
    t.expect_input(&typed("hi"));
    // Off again, then a reset.
    t.run(r"printf '\033[?2004l'");
    e.wait_ready(&t, Err(REPLY_NOT_YET));
    let q = send_submit(&mut m, &t, "two");
    assert_eq!(admission(&mut m, &q), Ok(ReplyState::Queued));
    t.took_with("hi", false);
    t.run(&format!(
        r"printf '\033c'; cat '{}'",
        fixture("claude-composer-idle").display()
    ));
    std::thread::sleep(ms(400));
    assert_eq!(status_of(&mut m, t.id, q.reply), ReplyState::Queued);
    t.expect_input(&typed("hi"));
    t.run(r"printf '\033[?2004h'");
    expect_states(&mut m, q.reply, &[ReplyState::Typing, ReplyState::Sent]);
    let mut want = typed("hi");
    want.extend(typed("two"));
    t.expect_input(&want);
}

/// The agent busy without its composer (starting up, a picker, Bash mode, a dialog): a
/// reply is queued, nothing is typed, and once the composer shows it is typed exactly once,
/// the events in order. Before #106 each was refused.
#[test]
fn busy_reply_queued_then_typed_once_after_turn() {
    let mut e = env();
    let mut m = e.mobile();
    for (agent, screens) in [
        (
            "claude",
            &[
                "claude-busy-unrecognised",
                "claude-model-picker",
                "claude-bash-mode",
                "unknown-elicitation",
            ][..],
        ),
        (
            "codex",
            &["codex-busy-unrecognised", "codex-model-picker"][..],
        ),
    ] {
        let t = e.open(agent);
        e.status(&t, AgentStatus::Working);
        let mut want = Vec::new();
        let mut prev: Option<String> = None;
        // Before the agent drew anything, then each screen.
        t.run(r"printf '\033[?2004h'");
        for s in std::iter::once("").chain(screens.iter().copied()) {
            if !s.is_empty() {
                t.show(s, true);
            }
            e.wait_ready(&t, Err(REPLY_NOT_YET));
            let text = format!("after {s}");
            let p = send_submit(&mut m, &t, &text);
            assert_eq!(admission(&mut m, &p), Ok(ReplyState::Queued), "{s}");
            assert_eq!(e.srv.queued_replies(t.id), 1, "{s}");
            std::thread::sleep(ms(400));
            t.expect_input(&want);
            // The agent took the one before (it showed in its composer), and is back at it.
            match &prev {
                Some(prev) => t.took(prev),
                None => t.show(t.composer(), true),
            }
            expect_states(&mut m, p.reply, &[ReplyState::Typing, ReplyState::Sent]);
            want.extend(typed(&text));
            t.expect_input(&want);
            assert_eq!(e.srv.queued_replies(t.id), 0, "{s}");
            prev = Some(text);
        }
    }
}

/// The composer recognised while the agent still works (Claude shows it during a turn; Codex
/// too): typed at once, as typing would be. Also as Claude Code 2.1.337 and Codex 0.174
/// really draw it (recorded), with the user's status line too.
#[test]
fn busy_recognised_composer_types_at_once() {
    let mut e = env();
    let mut m = e.mobile();
    for (agent, screen) in [
        ("claude", "claude-composer-working"),
        ("codex", "codex-composer-working"),
        ("claude", "claude-2.1.337-composer-working"),
        ("claude", "claude-2.1.337-statusline-working"),
        ("codex", "codex-0.174.0-composer-working"),
    ] {
        let t = e.open(agent);
        e.status(&t, AgentStatus::Working);
        t.show(screen, true);
        e.wait_ready(&t, Ok(()));
        let p = send_submit(&mut m, &t, "steer");
        assert_eq!(admission(&mut m, &p), Ok(ReplyState::Queued));
        expect_states(&mut m, p.reply, &[ReplyState::Typing, ReplyState::Sent]);
        t.expect_input(&typed("steer"));
        assert_eq!(e.info(&t).agent_status, Some(AgentStatus::Working));
    }
}

// ── Mid-turn replies on real screens (Lesani/xshell#169) ─────────────────────────────

/// The recorded mid-turn screens of Claude Code 2.1.341 and Codex 0.175.0 (`*-midturn-*`).
fn midturn(agent: &str, what: &str, size: &str) -> PathBuf {
    let v = if agent == "codex" {
        "codex-0.175.0"
    } else {
        "claude-2.1.341"
    };
    fixture(&format!("{v}-midturn-{what}-{size}"))
}

/// Every recorded mid-turn screen of `agent` at `size` whose composer is empty: what a reply
/// may be typed into while the agent works.
fn midturn_empty(agent: &str, size: &str) -> Vec<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/tests/fixtures/prompts");
    let mut out: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            let n = p.file_name().unwrap().to_string_lossy().into_owned();
            n.starts_with(&format!("{agent}-"))
                && n.contains("-midturn-")
                && n.ends_with(&format!("-{size}.json"))
        })
        .filter(|p| {
            let m: Value = serde_json::from_slice(&fs::read(p).unwrap()).unwrap();
            m["composer"] == true && m["input"] == ""
        })
        .map(|p| p.with_extension("raw"))
        .collect();
    out.sort();
    assert!(out.len() >= 5, "{agent} {size}: {out:?}");
    out
}

/// The bytes of a reply's paste, without its Enter.
fn paste_of(text: &str) -> Vec<u8> {
    let mut v = typed(text);
    v.pop();
    v
}

/// Production settling on (A5: Enter waits until the composer shows the paste), and the
/// length of every read of the agents' output recorded.
fn env_reads(tweak: impl FnOnce(&mut Config)) -> (Env, Arc<Mutex<Vec<usize>>>) {
    let reads = Arc::new(Mutex::new(Vec::new()));
    let r = reads.clone();
    let e = env_with(move |c| {
        c.submit_settle = true;
        c.test_hook = Some(TestHook(Arc::new(move |_, p| {
            if let TestPoint::OutputRead { len } = p {
                r.lock().unwrap().push(len);
            }
            false
        })));
        tweak(c);
    });
    (e, reads)
}

impl Term {
    /// Show the recording `raw` as the agent's output reaches the Daemon: on a reset screen,
    /// written in 16 KiB pieces (the Daemon's read buffer) 30 ms apart, bracketed paste on.
    /// (The line runs in the fake's own shell: its variables must not be the fake's `n`.)
    fn show_reads(&self, raw: &Path) {
        self.run(&format!(
            "printf '\\033c'; show_f='{}'; show_len=$(wc -c < \"$show_f\"); show_k=0; \
             while [ $((show_k * 16384)) -lt \"$show_len\" ]; do \
             dd if=\"$show_f\" bs=16384 skip=$show_k count=1 2>/dev/null; \
             show_k=$((show_k + 1)); sleep 0.03; done; printf '\\033[?2004h'",
            raw.display()
        ));
    }

    /// The recorded `-pasted` screen `raw` showing `steer two` instead of `steer one`, as a
    /// file of this Terminal. Claude Code moves the cursor between the words.
    fn echo_two(&self, raw: &Path) -> PathBuf {
        match self.agent {
            "claude" => self.variant(raw, "steer\x1b[9Gone", "steer\x1b[9Gtwo"),
            _ => self.variant(raw, "steer one", "steer two"),
        }
    }

    /// The recording `raw` with `from` replaced by `to` (as long), as a file of this Terminal.
    fn variant(&self, raw: &Path, from: &str, to: &str) -> PathBuf {
        assert_eq!(from.len(), to.len());
        let mut b = fs::read(raw).unwrap();
        let mut hits = 0;
        let mut i = 0;
        while i + from.len() <= b.len() {
            if &b[i..i + from.len()] == from.as_bytes() {
                b[i..i + from.len()].copy_from_slice(to.as_bytes());
                hits += 1;
                i += from.len();
            } else {
                i += 1;
            }
        }
        assert!(hits > 0, "{from:?} not in {}", raw.display());
        let out = self.cwd.join(format!("variant.{hits}.{}.raw", to.len()));
        fs::write(&out, b).unwrap();
        out
    }

    /// Wait until the agent read exactly `want`.
    fn wait_input(&self, want: &[u8]) {
        let deadline = Instant::now() + T;
        while self.input() != want {
            assert!(
                Instant::now() < deadline,
                "read {:?}, not {:?}",
                String::from_utf8_lossy(&self.input()),
                String::from_utf8_lossy(want)
            );
            std::thread::sleep(ms(5));
        }
    }
}

/// The reads since the last call ([`Term::show_reads`]: `ESC c`, then `raw`) reached the
/// Daemon at most 16 KiB each and all of `raw`. Whether one of them ended at a 16 KiB piece's
/// end inside one of the agent's synchronized-output frames (`ESC [?2026h` not yet closed):
/// the Daemon fed half a frame and read the screen in between.
fn check_reads(reads: &Mutex<Vec<usize>>, raw: &Path) -> bool {
    let got = std::mem::take(&mut *reads.lock().unwrap());
    let bytes = fs::read(raw).unwrap();
    let len = bytes.len();
    assert!(got.iter().all(|n| *n <= 16 * 1024), "{got:?}");
    assert!(
        got.iter().sum::<usize>() >= len + 2,
        "{}: {got:?}",
        raw.display()
    );
    // Where each read ended, in `raw`'s bytes.
    let ends: Vec<usize> = got
        .iter()
        .scan(0, |at, n| {
            *at += n;
            Some(at.saturating_sub(2))
        })
        .collect();
    let open = |at: usize| {
        let pre = &bytes[..at];
        let last = |pat: &[u8]| pre.windows(pat.len()).rposition(|w| w == pat);
        last(b"\x1b[?2026h") > last(b"\x1b[?2026l")
    };
    (1..len.div_ceil(16 * 1024))
        .map(|k| k * 16 * 1024)
        .any(|at| ends.contains(&at) && open(at))
}

/// One reply typed mid-turn into the recorded screens: pasted into the composer, Enter once
/// the composer shows it (`-pasted`), sent once the composer reads empty again (`-queued`:
/// Claude Code's queue placeholder, Codex steering it in). Nothing waits for the turn.
fn reply_mid_turn(e: &Env, m: &mut Client, t: &Term, size: &str, text: &str, want: &mut Vec<u8>) {
    let p = send_submit(m, t, text);
    assert_eq!(admission(m, &p), Ok(ReplyState::Queued));
    let mut paste = want.clone();
    paste.extend(paste_of(text));
    t.wait_input(&paste);
    // The composer shows the paste: then, and only then, Enter.
    assert_eq!(text, "steer one", "the recorded echo");
    t.show_reads(&midturn(t.agent, "pasted", size));
    want.extend(typed(text));
    t.wait_input(want);
    t.show_reads(&midturn(t.agent, "queued", size));
    expect_states(m, p.reply, &[ReplyState::Typing, ReplyState::Sent]);
    assert_eq!(e.info(t).agent_status, Some(AgentStatus::Working));
}

/// Every recorded mid-turn screen with an empty composer takes a reply at once while the
/// agent works, at a phone's sizes too: typed (paste, then Enter once the composer shows
/// it), and sent while still Working, with production settling on and the screens reaching
/// the Daemon in 16 KiB reads.
/// A reply is sent on each of them, its first write checked against that screen; and on
/// each agent and size at least one screen reached the Daemon split inside a frame.
#[test]
fn mid_turn_real_screens_type_at_once() {
    let (mut e, reads) = env_reads(|_| {});
    let mut m = e.mobile();
    for agent in ["claude", "codex"] {
        for (size, cols, rows) in [("100x30", 100, 30), ("60x40", 60, 40), ("50x40", 50, 40)] {
            let t = e.open_sized(agent, cols, rows);
            e.status(&t, AgentStatus::Working);
            let mut want = Vec::new();
            let mut split = 0;
            for raw in midturn_empty(agent, size) {
                reads.lock().unwrap().clear();
                t.show_reads(&raw);
                e.wait_ready(&t, Ok(()));
                split += usize::from(check_reads(&reads, &raw));
                reply_mid_turn(&e, &mut m, &t, size, "steer one", &mut want);
            }
            assert!(split > 0, "{agent} {size}: no read ended inside a frame");
            t.expect_input(&want);
        }
    }
}

/// Two replies mid-turn: the second is typed once the agent took the first (its composer
/// reads empty again), before any status change, in order, each once.
#[test]
fn second_reply_mid_turn_follows_once_the_agent_queued_the_first() {
    let (mut e, _reads) = env_reads(|_| {});
    let mut m = e.mobile();
    for agent in ["claude", "codex"] {
        let t = e.open_sized(agent, 60, 40);
        e.status(&t, AgentStatus::Working);
        t.show_reads(&midturn(agent, "todos", "60x40"));
        e.wait_ready(&t, Ok(()));
        let p1 = send_submit(&mut m, &t, "steer one");
        let p2 = send_submit(&mut m, &t, "steer two");
        assert_eq!(admission(&mut m, &p1), Ok(ReplyState::Queued));
        assert_eq!(admission(&mut m, &p2), Ok(ReplyState::Queued));
        t.wait_input(&paste_of("steer one"));
        t.show_reads(&midturn(agent, "pasted", "60x40"));
        let mut want = typed("steer one");
        t.wait_input(&want);
        t.show_reads(&midturn(agent, "queued", "60x40"));
        // Taken: the second follows at once.
        let mut paste = want.clone();
        paste.extend(paste_of("steer two"));
        t.wait_input(&paste);
        t.show_reads(&t.echo_two(&midturn(agent, "pasted", "60x40")));
        want.extend(typed("steer two"));
        t.wait_input(&want);
        t.show_reads(&midturn(agent, "queued-two", "60x40"));
        expect_states(&mut m, p1.reply, &[ReplyState::Typing, ReplyState::Sent]);
        expect_states(&mut m, p2.reply, &[ReplyState::Typing, ReplyState::Sent]);
        t.expect_input(&want);
        assert_eq!(e.info(&t).agent_status, Some(AgentStatus::Working));
    }
}

/// While the first reply still shows in the composer after its Enter, the second waits:
/// nothing typed, still queued, not returned by the idle rule while the agent works (the
/// wait crosses a short idle bound twice). Once the composer reads empty, it goes.
#[test]
fn second_reply_waits_while_the_first_is_still_in_the_composer() {
    let idle = ms(700);
    let (mut e, _reads) = env_reads(|c| c.reply_idle = idle);
    let mut m = e.mobile();
    for agent in ["claude", "codex"] {
        let t = e.open_sized(agent, 60, 40);
        e.status(&t, AgentStatus::Working);
        t.show_reads(&midturn(agent, "todos", "60x40"));
        e.wait_ready(&t, Ok(()));
        let p1 = send_submit(&mut m, &t, "steer one");
        let p2 = send_submit(&mut m, &t, "steer two");
        assert_eq!(admission(&mut m, &p1), Ok(ReplyState::Queued));
        assert_eq!(admission(&mut m, &p2), Ok(ReplyState::Queued));
        t.wait_input(&paste_of("steer one"));
        let pasted = midturn(agent, "pasted", "60x40");
        t.show_reads(&pasted);
        let mut want = typed("steer one");
        t.wait_input(&want);
        // The agent keeps showing it: drawn again, and again, past twice the idle bound.
        let waited = Instant::now();
        while waited.elapsed() < idle * 2 + ms(300) {
            std::thread::sleep(ms(400));
            t.show_reads(&pasted);
        }
        assert_eq!(status_of(&mut m, t.id, p2.reply), ReplyState::Queued);
        assert_eq!(t.input(), want, "nothing of the second typed");
        t.show_reads(&midturn(agent, "queued", "60x40"));
        let mut paste = want.clone();
        paste.extend(paste_of("steer two"));
        t.wait_input(&paste);
        t.show_reads(&t.echo_two(&pasted));
        want.extend(typed("steer two"));
        t.wait_input(&want);
        t.show_reads(&midturn(agent, "queued-two", "60x40"));
        assert_eq!(final_state(&mut m, t.id, p2.reply), ReplyState::Sent);
        t.expect_input(&want);
    }
}

/// A menu or picker opened mid-turn, with the rows #169 reads visible around it (Claude
/// Code's background shell footer and subagent panel, Codex's queued message and `default`
/// effort), holds the reply: nothing typed. Once it closes, the reply goes.
#[test]
fn a_menu_opened_mid_turn_holds_the_reply() {
    let (mut e, _reads) = env_reads(|_| {});
    let mut m = e.mobile();
    for (agent, menus) in [
        (
            "claude",
            &[
                "slash-menu",
                "bg-slash-menu",
                "bg-at-picker",
                "subagent-model-picker",
            ][..],
        ),
        (
            "codex",
            &[
                "slash-menu",
                "queued-tab-slash-menu",
                "queued-tab-at-picker",
                "queued-tab-model-picker",
            ][..],
        ),
    ] {
        for size in ["60x40", "50x40"] {
            let (cols, rows) = if size == "60x40" { (60, 40) } else { (50, 40) };
            let t = e.open_sized(agent, cols, rows);
            e.status(&t, AgentStatus::Working);
            let mut want = Vec::new();
            for menu in menus {
                t.show_reads(&midturn(agent, menu, size));
                e.wait_ready(&t, Err(REPLY_NOT_YET));
                let p = send_submit(&mut m, &t, "steer one");
                assert_eq!(admission(&mut m, &p), Ok(ReplyState::Queued), "{menu}");
                std::thread::sleep(ms(800));
                assert_eq!(
                    t.input(),
                    want,
                    "{agent} {menu} {size}: typed into the menu"
                );
                assert_eq!(
                    status_of(&mut m, t.id, p.reply),
                    ReplyState::Queued,
                    "{menu}"
                );
                // Closed: the composer is back.
                t.show_reads(&midturn(agent, "todos", size));
                let mut paste = want.clone();
                paste.extend(paste_of("steer one"));
                t.wait_input(&paste);
                t.show_reads(&midturn(agent, "pasted", size));
                want.extend(typed("steer one"));
                t.wait_input(&want);
                t.show_reads(&midturn(agent, "queued", size));
                assert_eq!(
                    final_state(&mut m, t.id, p.reply),
                    ReplyState::Sent,
                    "{menu}"
                );
            }
        }
    }
}

/// A Permission Prompt shown mid-turn returns the reply (`needs-you`) and nothing reaches
/// the prompt.
#[test]
fn a_permission_prompt_mid_turn_returns_the_reply() {
    let (mut e, _reads) = env_reads(|c| {
        c.prompt_settle = ms(50);
        c.prompt_grace = Duration::from_secs(1);
    });
    let mut m = e.mobile();
    for agent in ["claude", "codex"] {
        for (size, cols, rows) in [("100x30", 100, 30), ("60x40", 60, 40)] {
            let t = e.open_sized(agent, cols, rows);
            e.status(&t, AgentStatus::Working);
            t.show_reads(&midturn(agent, "todos", size));
            e.wait_ready(&t, Ok(()));
            t.show_reads(&midturn(agent, "bash", size));
            e.wait_ready(&t, Err(SUBMIT_NEEDS_YOU));
            assert_eq!(
                submit(&mut m, &t, "steer one"),
                Err(SUBMIT_NEEDS_YOU.into()),
                "{agent} {size}"
            );
            t.expect_input(b"");
        }
    }
}

/// A Permission Prompt that shows after a reply was queued mid-turn but before its first
/// write: returned (`needs-you`), not a byte written, not tried again.
#[test]
fn a_permission_prompt_before_the_first_write_returns_the_reply() {
    let mut e = env_with(|c| {
        c.submit_settle = true;
        c.prompt_settle = ms(50);
        c.prompt_grace = Duration::from_secs(1);
    });
    let mut m = e.mobile();
    for agent in ["claude", "codex"] {
        let t = e.open_sized(agent, 60, 40);
        e.status(&t, AgentStatus::Working);
        t.show_reads(&midturn(agent, "todos", "60x40"));
        e.wait_ready(&t, Ok(()));
        e.hold.at(Some(TestPoint::SubmitPaste));
        let p = send_submit(&mut m, &t, "steer one");
        assert_eq!(admission(&mut m, &p), Ok(ReplyState::Queued));
        e.hold.wait_held();
        t.show_reads(&midturn(agent, "bash", "60x40"));
        e.wait_ready(&t, Err(SUBMIT_NEEDS_YOU));
        e.hold.at(None);
        assert_eq!(
            final_state(&mut m, t.id, p.reply),
            ReplyState::Returned {
                reason: ReturnReason::NeedsYou
            },
            "{agent}"
        );
        std::thread::sleep(ms(600));
        t.expect_input(b"");
        assert_eq!(
            status_of(&mut m, t.id, p.reply),
            ReplyState::Returned {
                reason: ReturnReason::NeedsYou
            }
        );
    }
}

/// A Permission Prompt that shows after a mid-turn reply's paste, before its Enter: Enter
/// is never typed into the prompt, the reply ends `unconfirmed` (its text may sit in the
/// composer), and it is not tried again.
#[test]
fn a_permission_prompt_after_the_paste_leaves_the_reply_unconfirmed() {
    let mut e = env_with(|c| {
        c.submit_settle = true;
        c.prompt_settle = ms(50);
        c.prompt_grace = Duration::from_secs(1);
    });
    let mut m = e.mobile();
    for agent in ["claude", "codex"] {
        let t = e.open_sized(agent, 60, 40);
        e.status(&t, AgentStatus::Working);
        t.show_reads(&midturn(agent, "todos", "60x40"));
        e.wait_ready(&t, Ok(()));
        e.hold.at(Some(TestPoint::SubmitEnter));
        let p = send_submit(&mut m, &t, "steer one");
        assert_eq!(admission(&mut m, &p), Ok(ReplyState::Queued));
        e.hold.wait_held();
        let paste = paste_of("steer one");
        t.wait_input(&paste);
        t.show_reads(&midturn(agent, "bash", "60x40"));
        e.wait_ready(&t, Err(SUBMIT_NEEDS_YOU));
        e.hold.at(None);
        assert_eq!(
            final_state(&mut m, t.id, p.reply),
            ReplyState::Unconfirmed,
            "{agent}"
        );
        std::thread::sleep(ms(600));
        t.expect_input(&paste);
        assert_eq!(status_of(&mut m, t.id, p.reply), ReplyState::Unconfirmed);
    }
}

#[test]
fn submit_refused_while_needs_you() {
    let mut e = env();
    let mut m = e.mobile();
    for agent in ["claude", "codex"] {
        let t = e.ready(agent);
        e.status(&t, AgentStatus::NeedsYou);
        assert_eq!(submit(&mut m, &t, "2"), Err(SUBMIT_NEEDS_YOU.into()));
        e.status(&t, AgentStatus::Working);
        e.wait_ready(&t, Ok(()));
        assert_eq!(submit(&mut m, &t, "go on"), Ok(Value::Null));
        t.expect_input(&typed("go on"));
    }
}

/// A Permission Prompt on the screen refuses a reply before any status says so, and one
/// that is current keeps refusing it after the status moved on, until it is gone.
#[test]
fn submit_refused_while_a_prompt_shows() {
    let mut e = env_with(|c| {
        c.prompt_settle = ms(50);
        c.prompt_grace = Duration::from_secs(1);
    });
    let mut m = e.mobile();
    let t = e.ready("claude");
    t.show("claude-bash-100x30", true);
    e.wait_ready(&t, Err(SUBMIT_NEEDS_YOU));
    assert_eq!(submit(&mut m, &t, "1"), Err(SUBMIT_NEEDS_YOU.into()));
    // Listed as the current prompt.
    e.status(&t, AgentStatus::NeedsYou);
    let deadline = Instant::now() + T;
    while e.info(&t).permission_prompt.is_none() {
        assert!(Instant::now() < deadline, "no prompt listed");
        std::thread::sleep(ms(20));
    }
    assert_eq!(submit(&mut m, &t, "1"), Err(SUBMIT_NEEDS_YOU.into()));
    // Answered: the composer is back.
    e.status(&t, AgentStatus::Working);
    t.show("claude-composer-working", true);
    e.wait_ready(&t, Ok(()));
    assert_eq!(submit(&mut m, &t, "and then"), Ok(Value::Null));
    t.expect_input(&typed("and then"));
}

/// The window between the claim and the paste: the agent starts needing you or shows a
/// prompt; nothing is typed and the reply is returned (`needs-you`).
#[test]
fn readiness_is_checked_again_before_the_paste() {
    let mut e = env();
    let mut m = e.mobile();
    type Change = fn(&mut Env, &Term);
    let changes: [(&str, Change); 2] = [
        ("needs you", |e, t| e.status(t, AgentStatus::NeedsYou)),
        ("prompt", |e, t| {
            t.show("claude-bash-100x30", true);
            e.wait_ready(t, Err(SUBMIT_NEEDS_YOU));
        }),
    ];
    for (what, change) in changes {
        let t = e.ready("claude");
        e.hold.at(Some(TestPoint::SubmitPaste));
        let p = send_submit(&mut m, &t, "yes");
        e.hold.wait_held();
        change(&mut e, &t);
        e.hold.at(None);
        assert_eq!(outcome(&mut m, &p), Err(SUBMIT_NEEDS_YOU.into()), "{what}");
        t.expect_input(b"");
        assert_ne!(
            e.info(&t).agent_status,
            Some(AgentStatus::Working),
            "{what}"
        );
    }
}

/// The composer gone between the claim and the paste (a picker): nothing was written, so
/// the reply goes back to the head of the queue, and is typed once the composer is back.
/// Before #106 it was refused and lost.
#[test]
fn readiness_lost_before_paste_requeues_then_delivers() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    e.hold.at(Some(TestPoint::SubmitPaste));
    let p = send_submit(&mut m, &t, "yes");
    assert_eq!(admission(&mut m, &p), Ok(ReplyState::Queued));
    e.hold.wait_held();
    t.show("claude-model-picker", true);
    e.wait_ready(&t, Err(REPLY_NOT_YET));
    e.hold.at(None);
    m.expect_msg("queued again", |msg| {
        matches!(msg, ServerMsg::TermSubmitState { reply, state: ReplyState::Queued, .. } if *reply == p.reply)
    });
    std::thread::sleep(ms(400));
    t.expect_input(b"");
    assert_eq!(status_of(&mut m, t.id, p.reply), ReplyState::Queued);
    t.show(t.composer(), true);
    assert_eq!(final_state(&mut m, t.id, p.reply), ReplyState::Sent);
    t.expect_input(&typed("yes"));
}

/// The window between the paste and Enter: Enter is not typed, and the answer says the
/// outcome is unknown (the text may sit in the composer). The status does not follow an
/// Enter that was never typed.
#[test]
fn readiness_is_checked_again_before_enter() {
    let mut e = env();
    let mut m = e.mobile();
    for agent in ["claude", "codex"] {
        let t = e.ready(agent);
        e.hold.at(Some(TestPoint::SubmitEnter));
        let id = send_submit(&mut m, &t, "3");
        e.hold.wait_held();
        let paste = b"\x1b[200~3\x1b[201~";
        t.expect_input(paste);
        e.status(&t, AgentStatus::NeedsYou);
        e.hold.at(None);
        assert_eq!(
            outcome(&mut m, &id),
            Err(SUBMIT_UNCONFIRMED.into()),
            "{agent}"
        );
        t.expect_input(paste);
        assert_eq!(e.info(&t).agent_status, Some(AgentStatus::NeedsYou));
    }
    // The composer went away instead (Claude: a picker).
    let t = e.ready("claude");
    e.hold.at(Some(TestPoint::SubmitEnter));
    let id = send_submit(&mut m, &t, "x");
    e.hold.wait_held();
    t.show("claude-model-picker", true);
    e.wait_ready(&t, Err(REPLY_NOT_YET));
    e.hold.at(None);
    assert_eq!(outcome(&mut m, &id), Err(SUBMIT_UNCONFIRMED.into()));
    t.expect_input(b"\x1b[200~x\x1b[201~");
}

/// The admission answer comes at once, before the reply is typed; its events follow it, in
/// order, the last once it is typed, Enter included; the pause keeps Enter apart from the
/// paste.
#[test]
fn answer_precedes_delivery_events_follow() {
    let mut e = env_with(|c| c.submit_enter_delay = ms(300));
    let mut m = e.mobile();
    let t = e.ready("claude");
    e.hold.at(Some(TestPoint::Submitted));
    let started = Instant::now();
    let p = send_submit(&mut m, &t, "done?");
    assert_eq!(admission(&mut m, &p), Ok(ReplyState::Queued));
    e.hold.wait_held();
    assert!(started.elapsed() >= ms(300), "{:?}", started.elapsed());
    t.expect_input(&typed("done?"));
    assert_eq!(status_of(&mut m, t.id, p.reply), ReplyState::Typing);
    assert!(m
        .try_msg(ms(300), |msg| matches!(
            msg,
            ServerMsg::TermSubmitState {
                state: ReplyState::Sent,
                ..
            }
        ))
        .is_none());
    e.hold.at(None);
    expect_states(&mut m, p.reply, &[ReplyState::Typing, ReplyState::Sent]);
}

/// A Mobile with a size recorded from its Terminal View replies: the size stays the
/// Desktop's (the CONTEXT rule, even with a recorded Mobile size).
#[test]
fn mobile_submit_never_resizes() {
    let mut e = env();
    let t = e.ready("claude");
    e.desk.resize(t.id, 100, 30);
    e.desk.attach(t.id);
    std::thread::sleep(ms(500));
    let mut m = e.mobile();
    m.attach(t.id);
    m.resize(t.id, 40, 20);
    std::thread::sleep(ms(300));
    let before = t.sizes();
    assert_eq!(submit(&mut m, &t, "one"), Ok(Value::Null));
    assert_eq!(submit_after(&mut m, &t, "one", "two"), Ok(Value::Null));
    std::thread::sleep(ms(800));
    assert_eq!(t.sizes(), before);
    assert!(
        m.try_msg(ms(100), |msg| matches!(msg, ServerMsg::TermSize { .. }))
            .is_none(),
        "{:?}",
        m.summary()
    );
    t.run("stty size > now.size");
    assert_eq!(t.file("now.size"), b"30 100\n");
}

/// The real path: Chat View → Terminal View (typing takes the size) → back to the Chat
/// View (the size returns), then a reply: no further size change.
#[test]
fn submit_after_terminal_view_left_never_resizes() {
    let mut e = env();
    let t = e.ready("claude");
    e.desk.resize(t.id, 100, 30);
    e.desk.attach(t.id);
    std::thread::sleep(ms(500));
    let mut m = e.mobile();
    m.attach(t.id);
    m.resize(t.id, 40, 20);
    m.input(t.id, "x");
    let deadline = Instant::now() + T;
    while !t.sizes().ends_with("20 40\n") {
        assert!(Instant::now() < deadline, "{:?}", t.sizes());
        std::thread::sleep(ms(20));
    }
    m.request(&ClientMsg::TermDetach { terminal: t.id })
        .unwrap();
    while !t.sizes().ends_with("30 100\n") {
        assert!(Instant::now() < deadline, "{:?}", t.sizes());
        std::thread::sleep(ms(20));
    }
    // The agent redraws its composer at the size it has again.
    t.show("claude-composer-idle", true);
    e.wait_ready(&t, Ok(()));
    std::thread::sleep(ms(300));
    let before = t.sizes();
    assert_eq!(submit(&mut m, &t, "after"), Ok(Value::Null));
    std::thread::sleep(ms(800));
    assert_eq!(t.sizes(), before);
    let mut want = b"x".to_vec();
    want.extend(typed("after"));
    t.expect_input(&want);
}

#[test]
fn submit_validation_writes_nothing() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    let over = "x".repeat(SUBMIT_MAX_BYTES + 1);
    for (text, err) in [
        ("", "reply is blank"),
        (" \r\n\t", "reply is blank"),
        ("a\x1b[201~\rb", "reply contains control characters"),
        ("a\u{0}", "reply contains control characters"),
        ("a\u{9b}", "reply contains control characters"),
        (over.as_str(), "reply is too long"),
    ] {
        assert_eq!(submit(&mut m, &t, text), Err(err.into()), "{text:?}");
    }
    t.expect_input(b"");
    // Exactly the limit is typed.
    let max = "y".repeat(SUBMIT_MAX_BYTES);
    assert_eq!(submit(&mut m, &t, &max), Ok(Value::Null));
    t.expect_input(&typed(&max));
}

#[test]
fn submit_refused_for_shell_and_non_chat() {
    let mut e = env();
    let mut m = e.mobile();
    // A shell: a Mobile does not see it; a Desktop is told it is no chat.
    let cwd = e.h.project("shell");
    let shell = Uuid::new_v4();
    e.desk.open(shell, sh_spec(&cwd));
    let r = submit_raw(
        &mut m,
        ClientMsg::TermSubmit {
            reply: Uuid::new_v4(),
            handled_completion_id: None,
            terminal: shell,
            text: "ls".into(),
            files: vec![],
        },
    );
    assert!(r.as_ref().unwrap_err().contains("forbidden"), "{r:?}");
    let r = submit_raw(
        &mut e.desk,
        ClientMsg::TermSubmit {
            reply: Uuid::new_v4(),
            handled_completion_id: None,
            terminal: shell,
            text: "ls".into(),
            files: vec![],
        },
    );
    assert_eq!(r, Err(SUBMIT_NOT_CHAT.into()));
    // An agent without a Chat View.
    let cursor = e.open_spec("cursor", |cwd| LaunchSpec {
        agent: Some("cursor".into()),
        shell_mode: Some("claude".into()),
        cwd: cwd.to_string_lossy().into_owned(),
        ..Default::default()
    });
    cursor.show("claude-composer-idle", true);
    assert_eq!(
        submit(&mut e.desk, &cursor, "hi"),
        Err(SUBMIT_NOT_CHAT.into())
    );
    cursor.expect_input(b"");
    // Unknown Terminals.
    let r = submit_raw(
        &mut m,
        ClientMsg::TermSubmit {
            reply: Uuid::new_v4(),
            handled_completion_id: None,
            terminal: Uuid::new_v4(),
            text: "hi".into(),
            files: vec![],
        },
    );
    assert!(r.unwrap_err().starts_with("unknown terminal"));
}

#[test]
fn submit_exited_refused() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    let cat: i32 = String::from_utf8(t.file("pids.log"))
        .unwrap()
        .lines()
        .nth(1)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // The fake ends (its reader too, so the output ends); it acknowledges nothing.
    let n = (0..)
        .find(|n| !t.cwd.join(format!("ctl.{n}")).exists())
        .unwrap();
    fs::write(
        t.cwd.join(format!("ctl.{n}")),
        format!("kill {cat}; exit 0\n"),
    )
    .unwrap();
    e.desk.expect_msg(
        "term.exit",
        |msg| matches!(msg, ServerMsg::TermExit { terminal, .. } if *terminal == t.id),
    );
    assert_eq!(
        submit(&mut m, &t, "anyone?"),
        Err("terminal has exited".into())
    );
}

/// Send `t`'s agent report `s` from `c` without waiting; the request id. (A connection made
/// while a check holds the Terminal would wait for it for its first `terminals` list.)
fn report_async(e: &Env, c: &mut Client, t: &Term, s: AgentStatus) -> u64 {
    let id = c.request_id();
    c.send(
        &ClientMsg::TermEvent {
            terminal: t.id,
            run: e.run_of(t),
            status: s,
            session_id: None,
            session_reason: None,
            session_incarnation: None,
            session_seq: None,
            link_only: false,
            session_cwd: None,
        },
        Some(id),
    );
    id
}

/// A report that arrives after the check approved a piece of the paste waits for that write:
/// it can never come before it. Enter, checked after the report, is not typed.
#[test]
fn a_report_after_the_paste_check_comes_after_the_paste() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    let mut c = Client::in_process(&e.srv, Role::Desktop);
    e.hold.at(Some(TestPoint::SubmitChecked));
    let id = send_submit(&mut m, &t, "go");
    e.hold.wait_held();
    let rid = report_async(&e, &mut c, &t, AgentStatus::NeedsYou);
    // The report waits for the held check and its write.
    assert!(c
        .try_msg(
            ms(300),
            |msg| matches!(msg, ServerMsg::Res(r) if r.id == rid)
        )
        .is_none());
    assert!(t.input().is_empty());
    e.hold.at(None);
    assert_eq!(c.wait_res(rid), Ok(Value::Null));
    assert_eq!(outcome(&mut m, &id), Err(SUBMIT_UNCONFIRMED.into()));
    t.expect_input(b"\x1b[200~go\x1b[201~");
    assert_eq!(e.info(&t).agent_status, Some(AgentStatus::NeedsYou));
}

/// The same for Enter: approved, it is typed before the report, which then wins: the
/// status the Enter started (Codex: working) never overwrites it.
#[test]
fn a_report_after_the_enter_check_comes_after_enter() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("codex");
    let mut c = Client::in_process(&e.srv, Role::Desktop);
    e.hold.at(Some(TestPoint::SubmitEnter));
    let id = send_submit(&mut m, &t, "go");
    e.hold.wait_held();
    // Hold the Enter's check instead, with the locks taken.
    e.hold.at(Some(TestPoint::SubmitChecked));
    e.hold.wait_held();
    let rid = report_async(&e, &mut c, &t, AgentStatus::NeedsYou);
    assert!(c
        .try_msg(
            ms(300),
            |msg| matches!(msg, ServerMsg::Res(r) if r.id == rid)
        )
        .is_none());
    e.hold.at(None);
    assert_eq!(outcome(&mut m, &id), Ok(Value::Null));
    assert_eq!(c.wait_res(rid), Ok(Value::Null));
    t.expect_input(&typed("go"));
    assert_eq!(e.info(&t).agent_status, Some(AgentStatus::NeedsYou));
}

/// A prompt raised after Enter was written, before the reply is answered, stays: the
/// Enter's own status change was made with Enter, not after it.
#[test]
fn a_prompt_after_enter_is_not_erased() {
    let mut e = env_with(|c| {
        c.prompt_settle = ms(50);
        c.prompt_grace = Duration::from_secs(1);
    });
    let mut m = e.mobile();
    let t = e.ready("codex");
    e.status(&t, AgentStatus::Finished);
    e.hold.at(Some(TestPoint::Submitted));
    let id = send_submit(&mut m, &t, "run it");
    e.hold.wait_held();
    t.expect_input(&typed("run it"));
    assert_eq!(e.info(&t).agent_status, Some(AgentStatus::Working));
    // Codex asks for approval meanwhile.
    t.show("codex-exec-100x30", true);
    e.status(&t, AgentStatus::NeedsYou);
    let deadline = Instant::now() + T;
    while e.info(&t).permission_prompt.is_none() {
        assert!(Instant::now() < deadline, "no prompt listed");
        std::thread::sleep(ms(20));
    }
    e.hold.at(None);
    assert_eq!(outcome(&mut m, &id), Ok(Value::Null));
    std::thread::sleep(ms(300));
    let info = e.info(&t);
    assert_eq!(info.agent_status, Some(AgentStatus::NeedsYou));
    assert!(info.permission_prompt.is_some());
}

/// What a paste-aware agent makes of `input`: the pastes (between `ESC[200~` and
/// `ESC[201~`), the keys typed outside them, and whether it is still inside a paste.
fn as_agent_reads(input: &[u8]) -> (Vec<Vec<u8>>, Vec<u8>, bool) {
    let (start, end) = (b"\x1b[200~", b"\x1b[201~");
    let (mut pastes, mut keys, mut inside) = (Vec::new(), Vec::new(), false);
    let mut i = 0;
    while i < input.len() {
        if !inside && input[i..].starts_with(start) {
            inside = true;
            pastes.push(Vec::new());
            i += start.len();
        } else if inside && input[i..].starts_with(end) {
            inside = false;
            i += end.len();
        } else {
            if inside {
                pastes.last_mut().unwrap().push(input[i]);
            } else {
                keys.push(input[i]);
            }
            i += 1;
        }
    }
    (pastes, keys, inside)
}

/// A reply stopped after its first piece is completed with the paste's end marker, so the
/// next key (an answer to the prompt that stopped it, a Desktop's key) is a key again.
#[test]
fn a_stopped_paste_is_closed_before_the_next_key() {
    let mut e = env_with(|c| {
        c.prompt_settle = ms(50);
        c.prompt_grace = Duration::from_secs(1);
    });
    let mut m = e.mobile();
    let t = e.ready("claude");
    let text = "z".repeat(3000);
    e.hold.at(Some(TestPoint::SubmitPaste));
    let id = send_submit(&mut m, &t, &text);
    e.hold.wait_held();
    // Let the first piece through its check and write, and hold the second.
    e.hold.at(Some(TestPoint::SubmitChecked));
    e.hold.wait_held();
    e.hold.at(Some(TestPoint::SubmitPaste));
    e.hold.wait_held();
    // A prompt and needs-you before the second piece.
    t.show("claude-bash-100x30", true);
    e.wait_ready(&t, Err(SUBMIT_NEEDS_YOU));
    e.hold.at(None);
    assert_eq!(outcome(&mut m, &id), Err(SUBMIT_UNCONFIRMED.into()));
    e.status(&t, AgentStatus::NeedsYou);
    let deadline = Instant::now() + T;
    let p = loop {
        if let Some(p) = e.info(&t).permission_prompt {
            break p;
        }
        assert!(Instant::now() < deadline, "no prompt listed");
        std::thread::sleep(ms(20));
    };
    assert_eq!(
        m.request(&ClientMsg::TermAnswer {
            terminal: t.id,
            prompt: p.id,
            option: 0,
        }),
        Ok(Value::Null)
    );
    e.desk.input(t.id, "x");
    let deadline = Instant::now() + T;
    while !t.input().ends_with(b"1x") {
        assert!(
            Instant::now() < deadline,
            "{:?}",
            String::from_utf8_lossy(&t.input())
        );
        std::thread::sleep(ms(20));
    }
    let (pastes, keys, inside) = as_agent_reads(&t.input());
    assert!(!inside, "still inside the paste");
    assert_eq!(keys, b"1x", "the answer and the key are keys");
    assert_eq!(pastes.len(), 1);
    assert!(pastes[0].len() < text.len() && pastes[0].iter().all(|b| *b == b'z'));
}

/// Without a descriptor for writes that cannot block, the Terminal takes no replies (and
/// nothing is typed); its Terminal View input still works.
#[test]
fn no_nonblocking_descriptor_refuses_replies() {
    let mut e = env_with(|c| {
        c.test_hook = Some(TestHook(Arc::new(|_, p| p == TestPoint::ReplyDescriptor)));
    });
    let mut m = e.mobile();
    let t = e.ready("claude");
    assert_eq!(submit(&mut m, &t, "hi"), Err(SUBMIT_NO_NONBLOCK.into()));
    t.expect_input(b"");
    e.desk.input(t.id, "x");
    t.expect_input(b"x");
}

/// The capabilities a new Desktop connection is offered.
fn offered(e: &Env) -> Vec<String> {
    let mut c = Client::connect(&e.srv.socket);
    c.hello(range(1, 1)).0.capabilities
}

/// A Host that takes no replies (a Windows Host below the build gate): neither capability is
/// offered, a reply to a ready agent is refused as unsupported, and nothing is typed.
#[test]
fn submit_unsupported_host_refuses_and_hides_capability() {
    let mut e = env_with(|c| c.submit = false);
    let caps = offered(&e);
    assert!(
        !caps.iter().any(|c| c.starts_with("term.submit")),
        "{caps:?}"
    );
    let mut m = e.mobile();
    let t = e.ready("claude");
    assert_eq!(submit(&mut m, &t, "hi"), Err(SUBMIT_UNSUPPORTED.into()));
    t.expect_input(b"");
}

/// A Host that takes replies but not their files (Windows): `term.submit-files` is not
/// offered, a reply with a file is refused before the file is held (the sweep still takes
/// it), and nothing is typed; a reply without files still goes.
#[test]
fn files_refused_where_not_offered() {
    let mut e = env_with(|c| {
        c.submit_files = false;
        c.drop_sweep = ms(50);
        c.drop_max_age = Duration::from_secs(60);
    });
    let caps = offered(&e);
    assert!(caps.iter().any(|c| c == "term.submit"), "{caps:?}");
    assert!(!caps.iter().any(|c| c == "term.submit-files"), "{caps:?}");
    let mut m = e.mobile();
    let t = e.ready("claude");
    let path = drop_photo(&mut m, "photo.jpg");
    assert_eq!(
        submit_files(&mut m, &t, "look", &[&path]),
        Err(SUBMIT_UNSUPPORTED.into())
    );
    t.expect_input(b"");
    age(Path::new(&path), Duration::from_secs(120));
    let deadline = Instant::now() + T;
    while Path::new(&path).exists() {
        assert!(Instant::now() < deadline, "the refused reply held its file");
        std::thread::sleep(ms(20));
    }
    assert_eq!(submit(&mut m, &t, "text only"), Ok(Value::Null));
    t.expect_input(&typed("text only"));
}

/// A PTY that stops taking input in the middle of a reply, and then its end marker too:
/// the reply's outcome is unknown, later replies are refused as stuck, and the Desktop can
/// still type.
#[test]
fn an_unclosable_paste_makes_replies_stuck() {
    let mut e = env_with(|c| c.submit_stall = ms(300));
    let mut m = e.mobile();
    let t = e.ready("claude");
    let reader: i32 = String::from_utf8(t.file("pids.log"))
        .unwrap()
        .lines()
        .nth(1)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // The agent stops reading: replies fill its tty until one cannot be finished.
    unsafe { libc::kill(reader, libc::SIGSTOP) };
    let big = "w".repeat(SUBMIT_MAX_BYTES);
    let mut outcome = Ok(Value::Null);
    for n in 0..16 {
        outcome = if n == 0 {
            submit(&mut m, &t, &big)
        } else {
            // Taken (as far as the screen tells: Claude Code shows a long paste collapsed):
            // the next reply may follow.
            submit_after(&mut m, &t, "[Pasted text #1]", &big)
        };
        if outcome.is_err() {
            break;
        }
    }
    assert_eq!(outcome, Err(SUBMIT_UNCONFIRMED.into()));
    assert_eq!(submit(&mut m, &t, "next"), Err(SUBMIT_STUCK.into()));
    assert_eq!(
        e.desk.request(&ClientMsg::TermInput {
            handled_completion_id: None,
            terminal: t.id,
            data: "k".into(),
        }),
        Ok(Value::Null)
    );
    unsafe { libc::kill(reader, libc::SIGCONT) };
    let deadline = Instant::now() + T;
    while !t.input().ends_with(b"k") {
        assert!(Instant::now() < deadline, "the Desktop's key never arrived");
        std::thread::sleep(ms(20));
    }
    assert_eq!(submit(&mut m, &t, "still"), Err(SUBMIT_STUCK.into()));
}

// ── Photos: `term.submit` with `files` (capability `term.submit-files`) ──────────────────

/// A JPEG's first bytes, as a Mobile's photo upload starts.
const JPEG_B64: &str = "/9j/4AAQSkZJRgABAQ==";

/// Save a photo as a Mobile does; the path the Daemon answers.
fn drop_photo(c: &mut Client, name: &str) -> String {
    let p = c
        .call(
            "save_dropped_file",
            serde_json::json!({ "bytesBase64": JPEG_B64, "name": name }),
        )
        .unwrap();
    p.as_str().unwrap().to_string()
}

fn submit_files(c: &mut Client, t: &Term, text: &str, files: &[&str]) -> Result<Value, String> {
    let p = send_files(c, t, text, files);
    outcome(c, &p)
}

/// The bytes a path is typed as: its own bracketed paste, then a space.
fn typed_file(path: &str) -> Vec<u8> {
    let mut v = pasted(path);
    v.push(b' ');
    v
}

fn pasted(text: &str) -> Vec<u8> {
    let mut v = b"\x1b[200~".to_vec();
    v.extend_from_slice(text.as_bytes());
    v.extend_from_slice(b"\x1b[201~");
    v
}

fn canonical(p: &str) -> String {
    fs::canonicalize(p).unwrap().to_string_lossy().into_owned()
}

/// What the fake agent reads from its tty.
#[derive(Debug, Clone, PartialEq)]
enum Ev {
    Paste(String),
    Key(char),
    Enter,
}

/// The events in `buf`, and how much of it they take (a paste not yet ended waits).
fn events(buf: &[u8]) -> (Vec<Ev>, usize) {
    let (start, end) = (b"\x1b[200~", b"\x1b[201~");
    let mut out = vec![];
    let mut i = 0;
    while i < buf.len() {
        if buf[i..].starts_with(start) {
            let Some(e) = buf[i + start.len()..]
                .windows(end.len())
                .position(|w| w == end)
            else {
                break;
            };
            let text = &buf[i + start.len()..i + start.len() + e];
            out.push(Ev::Paste(String::from_utf8_lossy(text).into_owned()));
            i += start.len() + e + end.len();
        } else if start.starts_with(&buf[i..]) {
            break;
        } else if buf[i] == b'\r' {
            out.push(Ev::Enter);
            i += 1;
        } else {
            out.push(Ev::Key(buf[i] as char));
            i += 1;
        }
    }
    (out, i)
}

/// The agent's handling of input, as Claude Code 2.1.296 does it (`WXe` in its binary): a
/// paste that is an image path (outer quotes and backslash escapes removed, an image
/// extension) is read asynchronously; while it is read the footer says `Pasting…` and an
/// Enter is held, and dropped when the image is applied. The image then shows as the chip
/// `[Image #n]` in the input. Codex attaches at once (`attach`: zero).
#[derive(Debug, Default)]
struct Model {
    attach: Duration,
    input: String,
    images: usize,
    /// When the image being read is applied.
    pending: Option<Instant>,
    /// Whether an Enter came while it was read.
    held_enter: bool,
    submitted: Vec<String>,
    dropped_enters: usize,
}

impl Model {
    fn image_path(text: &str) -> bool {
        let t = text.trim();
        let t = t
            .strip_prefix('"')
            .and_then(|t| t.strip_suffix('"'))
            .unwrap_or(t);
        let mut path = String::new();
        let mut it = t.chars();
        while let Some(c) = it.next() {
            path.push(if c == '\\' { it.next().unwrap_or(c) } else { c });
        }
        let lower = path.to_ascii_lowercase();
        [".png", ".jpg", ".jpeg", ".gif", ".webp"]
            .iter()
            .any(|e| lower.ends_with(e))
            && Path::new(&path).is_file()
    }

    /// Apply `ev` at `now`; whether the screen changes.
    fn feed(&mut self, ev: Ev, now: Instant) -> bool {
        match ev {
            Ev::Paste(text) if Model::image_path(&text) => {
                self.pending = Some(now + self.attach);
            }
            Ev::Paste(text) => self.input.push_str(&text),
            // Ctrl+U: the input is cleared, attached images too.
            Ev::Key('\u{15}') => {
                self.input.clear();
                self.images = 0;
            }
            Ev::Key(c) => self.input.push(c),
            Ev::Enter if self.pending.is_some() => self.held_enter = true,
            Ev::Enter => {
                self.submitted.push(self.input.trim_end().to_string());
                self.input.clear();
                self.images = 0;
            }
        }
        true
    }

    /// Apply a read image whose time came; whether the screen changes.
    fn tick(&mut self, now: Instant) -> bool {
        match self.pending {
            Some(at) if now >= at => {
                self.pending = None;
                self.images += 1;
                self.input.push_str(&format!("[Image #{}] ", self.images));
                // The image handler resets the held Enter instead of replaying it.
                if std::mem::take(&mut self.held_enter) {
                    self.dropped_enters += 1;
                }
                true
            }
            _ => false,
        }
    }
}

/// `agent`'s composer fixture with `input` in it, `Pasting…` in the footer while an image is
/// read (Claude Code).
fn screen(agent: &str, input: &str, pasting: bool) -> Vec<u8> {
    let s = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap();
    if agent == "codex" {
        let raw = s(&fs::read(fixture("codex-composer-idle")).unwrap());
        let placeholder = "\x1b[2mAsk Codex to do anything\x1b[0m";
        return if input.is_empty() {
            raw
        } else {
            raw.replace(placeholder, input)
        }
        .into_bytes();
    }
    let mut raw = s(&fs::read(fixture("claude-composer-idle")).unwrap());
    raw = raw.replace("\u{276f} \r\n", &format!("\u{276f} {input}\r\n"));
    if pasting {
        raw = raw.replace("? for shortcuts", "Pasting\u{2026}");
    }
    raw.into_bytes()
}

/// A fake agent that reads its input as [`Model`] does and draws its composer accordingly,
/// run by the test over the fake's control files.
struct PhotoAgent {
    model: Arc<Mutex<Model>>,
    /// The inputs drawn so far, in order (each drawn once the fake ran it).
    drawn: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl PhotoAgent {
    fn start(t: &Term, attach: Duration) -> PhotoAgent {
        let model = Arc::new(Mutex::new(Model {
            attach,
            ..Default::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let drawn = Arc::new(Mutex::new(Vec::new()));
        let (m, st, t, dr) = (model.clone(), stop.clone(), t.clone(), drawn.clone());
        let thread = std::thread::spawn(move || {
            let mut done = 0;
            let mut n = 0;
            while !st.load(Ordering::SeqCst) {
                let input = t.input();
                let (evs, used) = events(&input[done..]);
                done += used;
                let now = Instant::now();
                let mut redraw = false;
                {
                    let mut g = m.lock().unwrap();
                    for ev in evs {
                        redraw |= g.feed(ev, now);
                    }
                    redraw |= g.tick(now);
                }
                if redraw {
                    let (input, pasting) = {
                        let g = m.lock().unwrap();
                        (g.input.clone(), g.pending.is_some())
                    };
                    let file = t.cwd.join(format!("screen.{n}.raw"));
                    n += 1;
                    fs::write(&file, screen(t.agent, &input, pasting)).unwrap();
                    t.run(&format!("cat '{}'; printf '\\033[?2004h'", file.display()));
                    dr.lock().unwrap().push(input);
                }
                std::thread::sleep(ms(10));
            }
        });
        PhotoAgent {
            model,
            drawn,
            stop,
            thread: Some(thread),
        }
    }

    /// Wait until the fake drew `input` as its latest screen, and the Daemon read it.
    fn wait_drawn(&self, input: &str) {
        let deadline = Instant::now() + T;
        while self.drawn.lock().unwrap().last().map(String::as_str) != Some(input) {
            assert!(
                Instant::now() < deadline,
                "{:?}",
                self.drawn.lock().unwrap()
            );
            std::thread::sleep(ms(10));
        }
        std::thread::sleep(ms(200));
    }

    /// Wait until the agent submitted `want` (in order).
    fn expect_submitted(&self, want: &[&str]) {
        let deadline = Instant::now() + T;
        loop {
            let got = self.model.lock().unwrap().submitted.clone();
            if got == want || Instant::now() >= deadline {
                assert_eq!(got, want);
                break;
            }
            std::thread::sleep(ms(20));
        }
        std::thread::sleep(ms(300));
        let g = self.model.lock().unwrap();
        assert_eq!(g.submitted, want);
        assert_eq!(g.dropped_enters, 0, "an Enter came while an image was read");
    }
}

impl Drop for PhotoAgent {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The model itself: typed all at once, as before the Daemon waited for the attachment, the
/// Enter comes while the image is read and is dropped; nothing is submitted. Typed after the
/// chip shows, it is submitted with the image.
#[test]
fn the_fake_drops_an_enter_while_an_image_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("p.jpg");
    fs::write(&img, "x").unwrap();
    let path = img.to_string_lossy().into_owned();
    let t0 = Instant::now();
    let mut m = Model {
        attach: ms(100),
        ..Default::default()
    };
    let mut all = typed_file(&path);
    all.extend(typed("what is this"));
    for ev in events(&all).0 {
        m.feed(ev, t0);
    }
    m.tick(t0 + ms(200));
    assert!(m.submitted.is_empty());
    assert_eq!(m.dropped_enters, 1);
    // Paste, wait for the chip, then the rest.
    let mut m = Model {
        attach: ms(100),
        ..Default::default()
    };
    for ev in events(&pasted(&format!("\"{path}\""))).0 {
        m.feed(ev, t0);
    }
    assert!(!m.tick(t0 + ms(50)));
    assert!(m.tick(t0 + ms(100)));
    let mut rest = b" ".to_vec();
    rest.extend(typed("what is this"));
    for ev in events(&rest).0 {
        m.feed(ev, t0 + ms(150));
    }
    assert_eq!(m.submitted, ["[Image #1]  what is this"]);
    assert_eq!(m.dropped_enters, 0);
}

/// Acceptance criterion 1, Daemon side: the photo lands in the Daemon's drop directory, and
/// the agent gets its path as a paste of its own; the caption and Enter follow only once the
/// image shows attached, so the agent submits the message with the image (Claude Code reads
/// the image for a while; an Enter meanwhile would be lost).
#[test]
fn submit_with_dropped_file() {
    let mut e = env();
    let mut m = e.mobile();
    for (agent, attach) in [("claude", ms(400)), ("codex", ms(0))] {
        let t = e.ready(agent);
        let fake = PhotoAgent::start(&t, attach);
        let path = drop_photo(&mut m, "photo.jpg");
        let drop_dir = e.h.paths().tmp.join("xshell-clipboard");
        assert_eq!(Path::new(&path).parent().unwrap(), drop_dir);
        assert_eq!(
            fs::read(&path).unwrap(),
            [0xff, 0xd8, 0xff, 0xe0, 0, 0x10, b'J', b'F', b'I', b'F', 0, 1, 1]
        );
        let started = Instant::now();
        assert_eq!(
            submit_files(&mut m, &t, "what is this", &[&path]),
            Ok(Value::Null)
        );
        assert!(started.elapsed() >= attach, "{agent}");
        let mut want = typed_file(&canonical(&path));
        want.extend(typed("what is this"));
        t.expect_input(&want);
        fake.expect_submitted(&["[Image #1]  what is this"]);
    }
}

/// No caption: the path alone, then Enter. Up to four files, each its own paste, each waited
/// for.
#[test]
fn submit_file_only_no_caption() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    let fake = PhotoAgent::start(&t, ms(150));
    let path = drop_photo(&mut m, "photo.jpg");
    assert_eq!(submit_files(&mut m, &t, " \r\n", &[&path]), Ok(Value::Null));
    let mut want = typed_file(&canonical(&path));
    want.push(b'\r');
    t.expect_input(&want);
    fake.expect_submitted(&["[Image #1]"]);
    let four: Vec<String> = (0..SUBMIT_MAX_FILES)
        .map(|i| drop_photo(&mut m, &format!("p{i}.png")))
        .collect();
    let refs: Vec<&str> = four.iter().map(String::as_str).collect();
    assert_eq!(submit_files(&mut m, &t, "", &refs), Ok(Value::Null));
    for f in &four {
        want.extend(typed_file(&canonical(f)));
    }
    want.push(b'\r');
    t.expect_input(&want);
    fake.expect_submitted(&[
        "[Image #1]",
        "[Image #1]  [Image #2]  [Image #3]  [Image #4]",
    ]);
}

/// The image never shows attached: nothing after the path's paste is typed, no Enter, and
/// the outcome is unknown (the path may sit in the composer).
#[test]
fn an_image_never_attached_gets_no_enter() {
    let mut e = env_with(|c| c.submit_attach_timeout = ms(500));
    let mut m = e.mobile();
    for agent in ["claude", "codex"] {
        let t = e.ready(agent);
        let path = drop_photo(&mut m, "photo.jpg");
        let started = Instant::now();
        assert_eq!(
            submit_files(&mut m, &t, "caption", &[&path]),
            Err(SUBMIT_UNCONFIRMED.into())
        );
        assert!(started.elapsed() >= ms(500));
        t.expect_input(&pasted(&canonical(&path)));
        // Still `Pasting…` (Claude Code): not the composer, waited for the same way.
        if agent == "claude" {
            fs::write(t.cwd.join("pasting.raw"), screen("claude", "", true)).unwrap();
            t.run(&format!("cat '{}'", t.cwd.join("pasting.raw").display()));
            e.wait_ready(&t, Err(REPLY_NOT_YET));
        }
    }
}

/// Needs-you while the reply waits for the image: nothing more is typed.
#[test]
fn needs_you_while_waiting_for_the_image_stops_the_reply() {
    let nth = Nth::new(TestPoint::SubmitAttach, 1);
    let hook = nth.hook();
    let mut e = env_with(|c| c.test_hook = Some(hook));
    let mut m = e.mobile();
    let t = e.ready("claude");
    let path = drop_photo(&mut m, "photo.jpg");
    let id = send_files(&mut m, &t, "caption", &[&path]);
    nth.wait_held();
    let first = pasted(&canonical(&path));
    t.expect_input(&first);
    e.status(&t, AgentStatus::NeedsYou);
    nth.release();
    assert_eq!(outcome(&mut m, &id), Err(SUBMIT_UNCONFIRMED.into()));
    t.expect_input(&first);
}

/// A reply can only point at drops: anything else is refused before anything is typed.
#[test]
fn submit_refuses_foreign_paths() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    let good = drop_photo(&mut m, "photo.jpg");
    let drop_dir = e.h.paths().tmp.join("xshell-clipboard");
    let in_project = t.cwd.join("shot.png");
    fs::write(&in_project, "x").unwrap();
    let link = drop_dir.join("link.png");
    std::os::unix::fs::symlink(&in_project, &link).unwrap();
    // A file the Daemon did not save, whose name would type ESC (and end the paste).
    let esc = drop_dir.join("a\x1b[201~\rb.png");
    fs::write(&esc, "x").unwrap();
    let nl = drop_dir.join("a\nb.png");
    fs::write(&nl, "x").unwrap();
    let sub = drop_dir.join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("c.png"), "x").unwrap();
    let out_alias = drop_dir.join("out");
    std::os::unix::fs::symlink(&t.cwd, &out_alias).unwrap();
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let name = Path::new(&good).file_name().unwrap().to_string_lossy();
    for bad in [
        "/etc/hosts".to_string(),
        s(&in_project),
        s(&link),
        s(&esc),
        s(&nl),
        s(&sub),
        s(&sub.join("c.png")),
        s(&out_alias.join("shot.png")),
        s(&drop_dir.join("missing.png")),
        name.to_string(),
        s(&drop_dir.join("../xshell-clipboard/../../../etc/hosts")),
    ] {
        assert_eq!(
            submit_files(&mut m, &t, "look", &[&good, &bad]),
            Err(SUBMIT_NOT_DROPPED.into()),
            "{bad:?}"
        );
    }
    let five = vec![good.as_str(); SUBMIT_MAX_FILES + 1];
    assert_eq!(
        submit_files(&mut m, &t, "look", &five),
        Err(SUBMIT_TOO_MANY_FILES.into())
    );
    // The text is checked as before; a blank one needs a file.
    assert_eq!(
        submit_files(&mut m, &t, "a\x1b", &[&good]),
        Err("reply contains control characters".into())
    );
    assert_eq!(
        submit_files(&mut m, &t, "", &[]),
        Err("reply is blank".into())
    );
    t.expect_input(b"");
    // A Desktop is held to the same rule.
    assert_eq!(
        submit_files(&mut e.desk, &t, "look", &["/etc/hosts"]),
        Err(SUBMIT_NOT_DROPPED.into())
    );
    t.expect_input(b"");
}

/// A path with whitespace or quotes is typed quoted, as both agents read a pasted path back
/// (the fake reads it the way Claude Code does, and attaches each); a path through a
/// symlinked alias of the drop directory is typed as its canonical path.
#[test]
fn submit_quotes_whitespace_path() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    let fake = PhotoAgent::start(&t, ms(100));
    let spaced = drop_photo(&mut m, "my photo.jpg");
    assert!(spaced.ends_with("-my photo.jpg"), "{spaced}");
    let drop_dir = e.h.paths().tmp.join("xshell-clipboard");
    let quoted = drop_dir.join(r#"it's "x" \ y.png"#);
    fs::write(&quoted, "x").unwrap();
    let alias = e.h.root().join("alias of drops");
    std::os::unix::fs::symlink(&drop_dir, &alias).unwrap();
    let via_alias = alias.join(Path::new(&spaced).file_name().unwrap());
    let q = |p: &str| {
        let mut v = b"\x1b[200~\"".to_vec();
        v.extend_from_slice(p.replace('\\', r"\\").replace('"', r#"\""#).as_bytes());
        v.extend_from_slice(b"\"\x1b[201~ ");
        v
    };
    assert_eq!(
        submit_files(
            &mut m,
            &t,
            "both",
            &[
                &spaced,
                &quoted.to_string_lossy(),
                &via_alias.to_string_lossy()
            ]
        ),
        Ok(Value::Null)
    );
    let mut want = q(&canonical(&spaced));
    want.extend(q(&canonical(&quoted.to_string_lossy())));
    want.extend(q(&canonical(&spaced)));
    want.extend(typed("both"));
    t.expect_input(&want);
    assert!(String::from_utf8_lossy(&want).contains(r#"it's \"x\" \\ y.png"#));
    fake.expect_submitted(&["[Image #1]  [Image #2]  [Image #3]  both"]);
}

/// Every refusal of a reply applies with files, and nothing of the reply is typed.
#[test]
fn submit_with_files_keeps_the_reply_rules() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    let path = drop_photo(&mut m, "photo.jpg");
    e.status(&t, AgentStatus::NeedsYou);
    assert_eq!(
        submit_files(&mut m, &t, "", &[&path]),
        Err(SUBMIT_NEEDS_YOU.into())
    );
    e.status(&t, AgentStatus::Working);
    t.show("claude-model-picker", true);
    e.wait_ready(&t, Err(REPLY_NOT_YET));
    // Not ready: queued like any reply, nothing typed, until it is taken back.
    let p = send_files(&mut m, &t, "x", &[&path]);
    assert_eq!(admission(&mut m, &p), Ok(ReplyState::Queued));
    std::thread::sleep(ms(400));
    t.expect_input(b"");
    assert_eq!(
        m.request(&ClientMsg::TermSubmitCancel {
            terminal: t.id,
            reply: p.reply
        }),
        Ok(serde_json::json!({"state": "returned", "reason": "cancelled"}))
    );
    t.expect_input(b"");
}

/// Holds the `n`-th thread (from 1) that reaches `point`, until released.
#[derive(Clone)]
struct Nth(Arc<(Mutex<NthState>, Condvar)>);

/// The point, which arrival to hold, the arrivals so far, and whether it was released.
type NthState = (TestPoint, usize, usize, bool);

impl Nth {
    fn new(point: TestPoint, n: usize) -> Self {
        Nth(Arc::new((Mutex::new((point, n, 0, false)), Condvar::new())))
    }

    fn hook(&self) -> TestHook {
        let me = self.clone();
        TestHook(Arc::new(move |_, p| {
            let (m, cv) = &*me.0;
            let mut g = m.lock().unwrap();
            if g.0 == p {
                g.2 += 1;
                if g.2 == g.1 {
                    cv.notify_all();
                    let deadline = Instant::now() + T;
                    while !g.3 && Instant::now() < deadline {
                        g = cv.wait_timeout(g, ms(50)).unwrap().0;
                    }
                }
            }
            false
        }))
    }

    fn wait_held(&self) {
        let (m, cv) = &*self.0;
        let deadline = Instant::now() + T;
        let mut g = m.lock().unwrap();
        while g.2 < g.1 {
            assert!(Instant::now() < deadline, "nothing was held");
            g = cv.wait_timeout(g, ms(50)).unwrap().0;
        }
    }

    fn release(&self) {
        let (m, cv) = &*self.0;
        m.lock().unwrap().3 = true;
        cv.notify_all();
    }
}

/// The agent starts needing you after the photo was attached, before the caption: the
/// caption and Enter are never typed, and the outcome is unknown (the path may sit in the
/// composer). One delivery, one readiness rule, for every paste.
#[test]
fn readiness_is_checked_again_between_the_pastes() {
    // The path's paste, its space, then the caption's paste: hold before the third.
    let nth = Nth::new(TestPoint::SubmitPaste, 3);
    let hook = nth.hook();
    let mut e = env_with(|c| c.test_hook = Some(hook));
    let mut m = e.mobile();
    let t = e.ready("claude");
    let fake = PhotoAgent::start(&t, ms(50));
    let path = drop_photo(&mut m, "photo.jpg");
    let id = send_files(&mut m, &t, "caption", &[&path]);
    nth.wait_held();
    let first = typed_file(&canonical(&path));
    t.expect_input(&first);
    e.status(&t, AgentStatus::NeedsYou);
    nth.release();
    assert_eq!(outcome(&mut m, &id), Err(SUBMIT_UNCONFIRMED.into()));
    t.expect_input(&first);
    assert_eq!(e.info(&t).agent_status, Some(AgentStatus::NeedsYou));
    fake.expect_submitted(&[]);
}

/// A photo reply never takes the size either, also with a size the Mobile recorded.
#[test]
fn submit_files_never_resizes() {
    let mut e = env();
    let t = e.ready("claude");
    e.desk.resize(t.id, 100, 30);
    e.desk.attach(t.id);
    std::thread::sleep(ms(500));
    let mut m = e.mobile();
    m.attach(t.id);
    m.resize(t.id, 40, 20);
    std::thread::sleep(ms(300));
    let fake = PhotoAgent::start(&t, ms(50));
    let before = t.sizes();
    let path = drop_photo(&mut m, "photo.jpg");
    assert_eq!(submit_files(&mut m, &t, "this", &[&path]), Ok(Value::Null));
    fake.expect_submitted(&["[Image #1]  this"]);
    assert_eq!(t.sizes(), before);
    assert!(
        m.try_msg(ms(100), |msg| matches!(msg, ServerMsg::TermSize { .. }))
            .is_none(),
        "{:?}",
        m.summary()
    );
    drop(fake);
    t.run("stty size > now.size");
    assert_eq!(t.file("now.size"), b"30 100\n");
}

/// Sets `p`'s modification time `age` ago.
fn age(p: &Path, age: Duration) {
    fs::File::options()
        .write(true)
        .open(p)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - age)
        .unwrap();
}

/// The drop directory is swept while the Daemon runs, with no upload to trigger it: a file
/// past the age goes, a newer one stays.
#[test]
fn drop_dir_is_swept_without_uploads() {
    let e = env_with(|c| {
        c.drop_sweep = ms(100);
        c.drop_max_age = Duration::from_secs(60);
    });
    let drop_dir = e.h.paths().tmp.join("xshell-clipboard");
    fs::create_dir_all(&drop_dir).unwrap();
    let old = drop_dir.join("1-old.jpg");
    let new = drop_dir.join("2-new.jpg");
    fs::write(&old, "x").unwrap();
    fs::write(&new, "x").unwrap();
    age(&old, Duration::from_secs(120));
    let deadline = Instant::now() + T;
    while old.exists() {
        assert!(Instant::now() < deadline, "not swept");
        std::thread::sleep(ms(20));
    }
    std::thread::sleep(ms(300));
    assert!(new.exists());
}

/// A file a reply accepted is not swept while the reply is delivered, nor for the grace
/// after it; then it is.
#[test]
fn a_reply_keeps_its_file_from_the_sweep() {
    let mut e = env_with(|c| {
        c.drop_sweep = ms(50);
        c.drop_max_age = Duration::from_secs(60);
        c.drop_grace = Duration::from_secs(2);
    });
    let mut m = e.mobile();
    let t = e.ready("claude");
    let fake = PhotoAgent::start(&t, ms(50));
    let path = drop_photo(&mut m, "photo.jpg");
    e.hold.at(Some(TestPoint::SubmitEnter));
    let id = send_files(&mut m, &t, "keep it", &[&path]);
    e.hold.wait_held();
    // Old enough to go, and several sweeps run.
    age(Path::new(&path), Duration::from_secs(120));
    std::thread::sleep(ms(400));
    assert!(Path::new(&path).exists(), "swept during delivery");
    e.hold.at(None);
    assert_eq!(outcome(&mut m, &id), Ok(Value::Null));
    fake.expect_submitted(&["[Image #1]  keep it"]);
    // In the grace period still.
    assert!(Path::new(&path).exists(), "swept in the grace period");
    let deadline = Instant::now() + T;
    while Path::new(&path).exists() {
        assert!(Instant::now() < deadline, "never swept");
        std::thread::sleep(ms(20));
    }
}

/// Two photo replies queued back to back: B is accepted while A's chip shows (A held before
/// its Enter); A then submits and the composer clears before B's paste. B counts the images
/// at its own paste, not at its admission, and submits with its image.
#[test]
fn a_queued_photo_reply_counts_images_at_its_paste() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    let fake = PhotoAgent::start(&t, ms(100));
    let a = drop_photo(&mut m, "a.jpg");
    let b = drop_photo(&mut m, "b.jpg");
    e.hold.at(Some(TestPoint::SubmitEnter));
    let ida = send_files(&mut m, &t, "first", &[&a]);
    e.hold.wait_held();
    fake.wait_drawn("[Image #1]  first");
    let idb = send_files(&mut m, &t, "second", &[&b]);
    // A's Enter goes; B is held before its first paste until the composer is clear.
    e.hold.at(Some(TestPoint::SubmitPaste));
    assert_eq!(outcome(&mut m, &ida), Ok(Value::Null));
    e.hold.wait_held();
    fake.wait_drawn("");
    e.hold.at(None);
    assert_eq!(outcome(&mut m, &idb), Ok(Value::Null));
    fake.expect_submitted(&["[Image #1]  first", "[Image #1]  second"]);
}

/// An image already in the composer, removed by input queued ahead of the reply (a
/// Desktop's Ctrl+U): the reply's file is counted from what is there at its paste.
#[test]
fn a_removed_chip_does_not_stall_a_later_photo() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    let fake = PhotoAgent::start(&t, ms(100));
    let a = drop_photo(&mut m, "a.jpg");
    let b = drop_photo(&mut m, "b.jpg");
    // A draft with an image (as a Desktop would paste one), not submitted.
    e.desk
        .request(&ClientMsg::TermInput {
            handled_completion_id: None,
            terminal: t.id,
            data: String::from_utf8(pasted(&canonical(&a))).unwrap(),
        })
        .unwrap();
    fake.wait_drawn("[Image #1] ");
    // Ctrl+U queued ahead of the reply; the reply is admitted while the image still shows
    // (the fake redraws only after it read the key).
    e.hold.at(Some(TestPoint::SubmitPaste));
    e.desk
        .request(&ClientMsg::TermInput {
            handled_completion_id: None,
            terminal: t.id,
            data: "\u{15}".into(),
        })
        .unwrap();
    let id = send_files(&mut m, &t, "this one", &[&b]);
    e.hold.wait_held();
    fake.wait_drawn("");
    e.hold.at(None);
    assert_eq!(outcome(&mut m, &id), Ok(Value::Null));
    fake.expect_submitted(&["[Image #1]  this one"]);
}

/// An image goes away while the reply waits for its own (the composer was cleared): its
/// chip cannot be told apart, so nothing more is typed and the outcome is unknown.
#[test]
fn a_chip_removed_while_waiting_stops_the_reply() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    let draw = |input: &str, name: &str| {
        let f = t.cwd.join(name);
        fs::write(&f, screen("claude", input, false)).unwrap();
        t.run(&format!("cat '{}'; printf '\\033[?2004h'", f.display()));
    };
    // Two files: the first shows attached, then its chip goes while the second waits.
    let one = drop_photo(&mut m, "one.jpg");
    let two = drop_photo(&mut m, "two.jpg");
    e.hold.at(Some(TestPoint::SubmitAttach));
    let id = send_files(&mut m, &t, "caption", &[&one, &two]);
    e.hold.wait_held();
    draw("[Image #1] ", "one.raw");
    e.hold.at(Some(TestPoint::SubmitPaste));
    e.hold.wait_held();
    e.hold.at(Some(TestPoint::SubmitAttach));
    e.hold.wait_held();
    draw("", "none.raw");
    e.wait_ready(&t, Ok(()));
    std::thread::sleep(ms(200));
    e.hold.at(None);
    assert_eq!(outcome(&mut m, &id), Err(SUBMIT_UNCONFIRMED.into()));
    let mut want = pasted(&canonical(&one));
    want.push(b' ');
    want.extend(pasted(&canonical(&two)));
    t.expect_input(&want);
}

/// F1 of the device run: a chat a phone sized 60×40 (or narrower) takes replies. Codex wraps
/// its status row there (`… · /tmp/…/proj · Run` / `busy.sh and wait`), Claude Code cuts its
/// footer at the edge (`… · ← for ag…`); both were not recognised, every reply was held and
/// returned not-ready.
#[test]
fn a_phone_sized_composer_takes_replies() {
    let mut e = env();
    let mut m = e.mobile();
    for (agent, fixture, cols) in [
        ("codex", "codex-0.174.0-composer-working-60x40", 60),
        ("codex", "codex-0.174.0-composer-working-50x40", 50),
        ("claude", "claude-2.1.339-composer-idle-60x40", 60),
        ("claude", "claude-2.1.339-composer-statusline-50x40", 50),
    ] {
        let t = e.open_sized(agent, cols, 40);
        show_fresh(&t, fixture);
        e.wait_ready(&t, Ok(()));
        let a = queue(&mut m, &t, "say only the word one");
        expect_states(&mut m, a.reply, &[ReplyState::Typing, ReplyState::Sent]);
        t.expect_input(&typed("say only the word one"));
    }
}

/// F2 of the device run: a reply is typed only into an empty composer. A draft there (the
/// user's at the computer, an image already attached, also drawn faint) holds it; once the
/// composer is empty it goes. Without the rule it was pasted into the draft and both were
/// sent as one message. A fresh Terminal per draft, so no earlier reply's guard is in play.
#[test]
fn a_reply_waits_for_an_empty_composer() {
    let mut e = env_with(|c| c.reply_idle = ms(30_000));
    let mut m = e.mobile();
    for draft in [
        "say only the word one",
        "[Image #1] ",
        "\x1b[2m[Image #1]\x1b[22m",
    ] {
        let t = e.ready("claude");
        t.draw_input(draft, true);
        e.wait_ready(&t, Ok(()));
        let a = queue(&mut m, &t, "two");
        std::thread::sleep(ms(800));
        assert_eq!(
            status_of(&mut m, t.id, a.reply),
            ReplyState::Queued,
            "{draft:?}"
        );
        assert!(t.input().is_empty(), "{draft:?}");
        t.draw_input("", true);
        expect_states(&mut m, a.reply, &[ReplyState::Typing, ReplyState::Sent]);
        t.expect_input(&typed("two"));
    }
}

/// Output that ended inside a character (its start held back by the screen model) leaves
/// the screen behind: a reply waits for the rest, then goes.
#[test]
fn a_character_held_back_defers_the_reply() {
    let mut e = env_with(|c| c.reply_idle = ms(30_000));
    let mut m = e.mobile();
    let t = e.ready("claude");
    // Above the composer, the first byte of `←` only.
    t.run("printf '\\033[1;1H\\342'");
    std::thread::sleep(ms(300));
    let a = queue(&mut m, &t, "two");
    std::thread::sleep(ms(800));
    assert_eq!(status_of(&mut m, t.id, a.reply), ReplyState::Queued);
    assert!(t.input().is_empty());
    t.run("printf '\\206\\220'");
    expect_states(&mut m, a.reply, &[ReplyState::Typing, ReplyState::Sent]);
    t.expect_input(&typed("two"));
}

/// The first write checks the composer again under the fences: a draft drawn after the
/// reply was found ready (held right before the write) is not typed into.
#[test]
fn a_draft_before_the_first_write_holds_the_reply() {
    let mut e = env_with(|c| c.reply_idle = ms(30_000));
    let mut m = e.mobile();
    let t = e.ready("claude");
    e.hold.at(Some(TestPoint::SubmitLifeChecked));
    let a = queue(&mut m, &t, "two");
    e.hold.wait_held();
    t.draw_input("a draft", true);
    e.wait_ready(&t, Ok(()));
    std::thread::sleep(ms(200));
    e.hold.at(None);
    std::thread::sleep(ms(800));
    assert!(t.input().is_empty(), "typed into the draft");
    assert_eq!(status_of(&mut m, t.id, a.reply), ReplyState::Queued);
    t.draw_input("", true);
    // The attempt held at the write went back to the queue, nothing written.
    expect_states(
        &mut m,
        a.reply,
        &[
            ReplyState::Typing,
            ReplyState::Queued,
            ReplyState::Typing,
            ReplyState::Sent,
        ],
    );
    t.expect_input(&typed("two"));
}

// ── The input-mode gate (Windows Hosts; Lesani/xshell#40), with a fake reading ──────────

/// The reply gate of a Windows Host, driven in-process with a fake reading of the agent
/// console's input mode (a debug-build test hook).
#[cfg(debug_assertions)]
mod mode_gate {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use xshell_protocol::msg::SUBMIT_NO_VT_INPUT;
    use xshelld::server::{InputModeGate, ModeReader};

    /// A console mode with VT input, and one without (a reader of key events).
    const VT: u32 = 0x0200 | 0x0007;
    const RECORDS: u32 = 0x0018;

    type OnRead = Box<dyn FnMut() + Send>;

    /// What the fake reading answers, and how often it was asked.
    #[derive(Clone, Default)]
    struct Fake {
        mode: Arc<AtomicU32>,
        fail: Arc<AtomicBool>,
        calls: Arc<Mutex<Vec<Option<u32>>>>,
        /// Called at each reading, before it answers.
        on_read: Arc<Mutex<Option<OnRead>>>,
    }

    impl Fake {
        fn new(mode: u32) -> Self {
            let f = Fake::default();
            f.mode.store(mode, Ordering::SeqCst);
            f
        }

        fn gate(&self) -> InputModeGate {
            let f = self.clone();
            InputModeGate::Fake(ModeReader(Arc::new(move |pid| {
                f.calls.lock().unwrap().push(pid);
                if let Some(cb) = f.on_read.lock().unwrap().as_mut() {
                    cb();
                }
                if f.fail.load(Ordering::SeqCst) {
                    return Err("no console".into());
                }
                Ok(f.mode.load(Ordering::SeqCst))
            })))
        }

        fn calls(&self) -> usize {
            self.calls.lock().unwrap().len()
        }

        fn set(&self, mode: u32) {
            self.mode.store(mode, Ordering::SeqCst);
        }
    }

    fn gated_env(fake: &Fake, tweak: impl FnOnce(&mut Config)) -> Env {
        let gate = fake.gate();
        env_with(move |c| {
            c.input_mode = gate;
            tweak(c);
        })
    }

    /// One real screen wait before the first positive Paste, without changing readiness.
    #[derive(Clone, Default)]
    struct OneScreenWait(Arc<(Mutex<ScreenWaitState>, Condvar)>);

    #[derive(Default)]
    struct ScreenWaitState {
        armed: bool,
        at_read: bool,
        release_read: bool,
        arm_screen: bool,
        at_screen: bool,
        release_screen: bool,
        acknowledged: usize,
    }

    struct ReleaseScreenWait(OneScreenWait);

    impl Drop for ReleaseScreenWait {
        fn drop(&mut self) {
            let (m, cv) = &*self.0 .0;
            let mut s = m.lock().unwrap_or_else(|e| e.into_inner());
            s.release_read = true;
            s.release_screen = true;
            cv.notify_all();
        }
    }

    impl OneScreenWait {
        fn hook(&self) -> TestHook {
            let me = self.clone();
            TestHook(Arc::new(move |_, point| {
                let (m, cv) = &*me.0;
                let mut s = m.lock().unwrap();
                let read = point == TestPoint::SubmitModeRead && s.armed;
                let screen = point == TestPoint::ScreenFed && s.arm_screen;
                if read {
                    s.armed = false;
                    s.at_read = true;
                } else if screen {
                    s.arm_screen = false;
                    s.at_screen = true;
                } else if point == TestPoint::SubmitScreenWait && s.at_screen && !s.release_screen {
                    s.acknowledged += 1;
                }
                if point == TestPoint::SubmitPasteWritten && s.at_read {
                    assert_eq!(s.acknowledged, 1);
                    assert!(s.release_screen, "positive Paste before screen release");
                }
                cv.notify_all();
                if read || screen {
                    let (s, _) = cv
                        .wait_timeout_while(s, T, |s| {
                            if read {
                                !s.release_read
                            } else {
                                !s.release_screen
                            }
                        })
                        .unwrap();
                    assert!(
                        if read {
                            s.release_read
                        } else {
                            s.release_screen
                        },
                        "screen wait hold timed out"
                    );
                }
                false
            }))
        }

        fn arm(&self) -> ReleaseScreenWait {
            self.0 .0.lock().unwrap().armed = true;
            ReleaseScreenWait(self.clone())
        }

        fn contend(&self, t: &Term) {
            let (m, cv) = &*self.0;
            let (mut s, _) = cv
                .wait_timeout_while(m.lock().unwrap(), T, |s| !s.at_read)
                .unwrap();
            assert!(s.at_read, "mode read not held");
            s.arm_screen = true;
            drop(s);
            // ScreenFed holds only the real screen. Its callback never calls the Daemon.
            t.run(r"printf '\033]0;submit-screen-wait\007'");
            let (mut s, _) = cv
                .wait_timeout_while(m.lock().unwrap(), T, |s| !s.at_screen)
                .unwrap();
            assert!(s.at_screen, "screen not held");
            s.release_read = true;
            cv.notify_all();
            let (mut s, _) = cv
                .wait_timeout_while(s, T, |s| s.acknowledged == 0)
                .unwrap();
            assert_eq!(s.acknowledged, 1, "no single real screen WouldBlock");
            s.release_screen = true;
            cv.notify_all();
        }
    }

    /// Delivery-only accounting: each new VT sample is consumed by one write attempt.
    #[derive(Clone, Default)]
    struct DeliveryReads(Arc<Mutex<Option<DeliveryReadState>>>);

    struct DeliveryReadState {
        baseline: usize,
        calls: usize,
        sequence: usize,
        reading: Option<PendingDeliveryRead>,
        attempt: Option<DeliveryAttempt>,
        attempts: usize,
        last_positive: Option<usize>,
        enter_attempts: usize,
        completed: bool,
        deferred: usize,
    }

    struct PendingDeliveryRead {
        started: usize,
        call: Option<usize>,
        ready: bool,
    }

    struct DeliveryAttempt {
        point: TestPoint,
        call: usize,
        positive: bool,
    }

    #[derive(Default)]
    struct PasteFlipBoundary {
        calls: Option<usize>,
        positives: usize,
        closes: usize,
        enters: usize,
    }

    impl DeliveryReads {
        fn start(&self, calls: usize) {
            *self.0.lock().unwrap() = Some(DeliveryReadState {
                baseline: calls,
                calls,
                sequence: 0,
                reading: None,
                attempt: None,
                attempts: 0,
                last_positive: None,
                enter_attempts: 0,
                completed: false,
                deferred: 0,
            });
        }

        fn fake_call(&self, calls: usize, mode: u32) {
            let mut state = self.0.lock().unwrap();
            let s = state.as_mut().expect("delivery accounting not started");
            let read = s.reading.as_mut().expect("Fake call without SubmitMode");
            assert!(read.call.is_none() && !read.ready, "unpaired Fake call");
            assert_eq!(calls, s.calls + 1);
            assert_eq!(mode, VT);
            read.call = Some(calls);
            s.calls = calls;
        }

        fn observe(&self, point: TestPoint, calls: usize) {
            let mut state = self.0.lock().unwrap();
            let Some(s) = state.as_mut() else { return };
            s.sequence += 1;
            match point {
                TestPoint::SubmitMode => {
                    assert!(s.reading.is_none(), "unconsumed delivery read");
                    assert_eq!(calls, s.calls);
                    s.reading = Some(PendingDeliveryRead {
                        started: s.sequence,
                        call: None,
                        ready: false,
                    });
                }
                TestPoint::SubmitModeRead => {
                    let read = s.reading.as_mut().expect("read without SubmitMode");
                    assert_eq!(read.call, Some(calls));
                    assert!(!read.ready, "reused successful sample");
                    read.ready = true;
                }
                TestPoint::SubmitPaste | TestPoint::SubmitEnter => {
                    let read = s.reading.take().expect("attempt without new read");
                    assert!(read.ready);
                    assert_eq!(read.call, Some(calls));
                    assert_eq!(calls, s.calls);
                    if point == TestPoint::SubmitEnter {
                        assert!(
                            read.started > s.last_positive.expect("Enter before positive Paste"),
                            "Enter read preceded the last positive Paste"
                        );
                        s.enter_attempts += 1;
                    } else {
                        assert_eq!(s.enter_attempts, 0, "Paste after Enter");
                    }
                    s.attempts += 1;
                    s.attempt = Some(DeliveryAttempt {
                        point,
                        call: calls,
                        positive: false,
                    });
                }
                TestPoint::SubmitPasteWritten => {
                    let attempt = s.attempt.as_mut().expect("unpaired positive Paste");
                    assert_eq!(attempt.point, TestPoint::SubmitPaste);
                    assert_eq!(attempt.call, calls);
                    assert_eq!(s.calls, calls);
                    assert!(!attempt.positive, "sample reused for positive Paste");
                    assert!(s.reading.is_none());
                    assert_eq!(s.enter_attempts, 0);
                    attempt.positive = true;
                    s.last_positive = Some(s.sequence);
                }
                TestPoint::Submitted => {
                    assert!(s.reading.is_none(), "unmatched read on completion");
                    assert_eq!(calls, s.calls);
                    assert_eq!(s.calls - s.baseline, s.attempts);
                    if s.last_positive.is_none() && s.enter_attempts == 0 {
                        // Nothing written: the screen changed before the first paste (a
                        // redraw), so the reply goes back to its queue and is tried again
                        // (#106).
                        s.deferred += 1;
                    } else {
                        assert!(s.last_positive.is_some() && s.enter_attempts != 0);
                        s.completed = true;
                    }
                }
                _ => {}
            }
        }

        fn assert_completed(&self) {
            assert!(self.0.lock().unwrap().as_ref().unwrap().completed);
        }

        /// Attempts that wrote nothing and went back to the queue.
        fn deferred(&self) -> usize {
            self.0.lock().unwrap().as_ref().unwrap().deferred
        }
    }

    /// S1: a VT reader gets the reply; the mode is read before the paste (nothing typed
    /// yet) and again before Enter (the paste typed, Enter not).
    #[test]
    fn mode_gate_allows_a_vt_reader() {
        let fake = Fake::new(VT);
        let mut e = gated_env(&fake, |_| {});
        let t = e.ready("claude");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (s, tt) = (seen.clone(), t.clone());
        *fake.on_read.lock().unwrap() = Some(Box::new(move || {
            s.lock().unwrap().push(tt.input());
        }));
        let mut m = e.mobile();
        assert_eq!(submit(&mut m, &t, "two\nlines"), Ok(Value::Null));
        t.expect_input(&typed("two\nlines"));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen[0].is_empty());
        assert_eq!(seen[1], b"\x1b[200~two\nlines\x1b[201~");
        // The Terminal's process is the one read.
        let pid = fake.calls.lock().unwrap()[0];
        assert!(pid.is_some());
    }

    /// S2: an agent reading key events is refused before anything is typed.
    #[test]
    fn mode_gate_refuses_a_records_reader_before_anything_is_typed() {
        let fake = Fake::new(RECORDS);
        let mut e = gated_env(&fake, |_| {});
        let t = e.ready("claude");
        let mut m = e.mobile();
        assert_eq!(submit(&mut m, &t, "hi"), Err(SUBMIT_NO_VT_INPUT.into()));
        assert_eq!(fake.calls(), 1);
        t.expect_input(b"");
    }

    /// W1 A6: with the Windows gate, a Codex Terminal is refused at admission with the
    /// `no-vt-input` error, before any reading, even when its console takes VT input and its
    /// composer shows; nothing is typed.
    #[test]
    fn windows_gate_refuses_codex_at_admission() {
        let fake = Fake::new(VT);
        let mut e = gated_env(&fake, |_| {});
        let t = e.ready("codex");
        let mut m = e.mobile();
        assert_eq!(submit(&mut m, &t, "hi"), Err(SUBMIT_NO_VT_INPUT.into()));
        assert_eq!(fake.calls(), 0);
        t.expect_input(b"");
        // Claude Code on the same Host takes it.
        let t = e.ready("claude");
        assert_eq!(submit(&mut m, &t, "hi"), Ok(Value::Null));
        t.expect_input(&typed("hi"));
    }

    /// S3: the agent stops reading VT input before Enter: no Enter, the outcome unknown.
    #[test]
    fn mode_switch_before_enter_withholds_enter() {
        let fake = Fake::new(VT);
        let mut e = gated_env(&fake, |_| {});
        let t = e.ready("claude");
        let f = fake.clone();
        *fake.on_read.lock().unwrap() = Some(Box::new(move || {
            if f.calls() == 2 {
                f.set(RECORDS);
            }
        }));
        let mut m = e.mobile();
        assert_eq!(submit(&mut m, &t, "x"), Err(SUBMIT_UNCONFIRMED.into()));
        t.expect_input(b"\x1b[200~x\x1b[201~");
    }

    /// S4: no reading is a refusal, and nothing is typed.
    #[test]
    fn mode_reading_failure_fails_closed() {
        let fake = Fake::new(VT);
        fake.fail.store(true, Ordering::SeqCst);
        let mut e = gated_env(&fake, |_| {});
        let t = e.ready("claude");
        let mut m = e.mobile();
        assert_eq!(submit(&mut m, &t, "hi"), Err(SUBMIT_NO_VT_INPUT.into()));
        t.expect_input(b"");
    }

    /// S5: the reading holds no lock: while it is held, a prompt answer is answered, the
    /// agent's output reaches the Desktop, and readiness can be checked.
    #[test]
    fn mode_reading_holds_no_lock() {
        let fake = Fake::new(VT);
        let mut e = gated_env(&fake, |_| {});
        let t = e.ready("claude");
        e.desk.attach(t.id);
        let mut m = e.mobile();
        e.hold.at(Some(TestPoint::SubmitMode));
        let id = send_submit(&mut m, &t, "later");
        e.hold.wait_held();
        let answer = e.desk.request(&ClientMsg::TermAnswer {
            terminal: t.id,
            prompt: 999,
            option: 0,
        });
        assert!(answer.is_err(), "{answer:?}");
        // A window title: output that changes no cell of the composer.
        t.run(r"printf '\033]0;still-drawn\007'");
        e.desk.output_until(t.id, "still-drawn");
        assert_eq!(e.srv.reply_ready(t.id), Some(Ok(())));
        e.hold.at(None);
        assert_eq!(outcome(&mut m, &id), Ok(Value::Null));
        t.expect_input(&typed("later"));
    }

    /// S6: a reading that refused refuses the next replies at once, without reading, until
    /// it is `mode_refusal_ttl` old.
    #[test]
    fn negative_reading_refuses_at_admission_until_it_expires() {
        negative_reading_refuses(false);
    }

    #[test]
    fn negative_reading_refuses_at_admission_until_it_expires_after_screen_wait() {
        negative_reading_refuses(true);
    }

    fn negative_reading_refuses(screen_wait: bool) {
        let wait = OneScreenWait::default();
        let reads = DeliveryReads::default();
        let fake = Fake::new(RECORDS);
        let (r, f, wait_hook) = (reads.clone(), fake.clone(), wait.hook());
        let mut e = gated_env(&fake, |c| {
            c.mode_refusal_ttl = ms(400);
            c.test_hook = Some(TestHook(Arc::new(move |id, point| {
                r.observe(point, f.calls());
                if screen_wait {
                    (wait_hook.0)(id, point);
                }
                false
            })));
        });
        let t = e.ready("claude");
        let mut m = e.mobile();
        assert_eq!(submit(&mut m, &t, "1"), Err(SUBMIT_NO_VT_INPUT.into()));
        assert_eq!(fake.calls(), 1);
        let t0 = Instant::now();
        assert_eq!(submit(&mut m, &t, "2"), Err(SUBMIT_NO_VT_INPUT.into()));
        assert_eq!(fake.calls(), 1, "read again within the TTL");
        assert!(t0.elapsed() < ms(400));
        std::thread::sleep(ms(500));
        fake.set(VT);
        reads.start(fake.calls());
        let (r, f) = (reads.clone(), fake.clone());
        *fake.on_read.lock().unwrap() = Some(Box::new(move || {
            r.fake_call(f.calls(), f.mode.load(Ordering::SeqCst));
        }));
        let _release = screen_wait.then(|| wait.arm());
        let id = send_submit(&mut m, &t, "3");
        if screen_wait {
            wait.contend(&t);
        }
        assert_eq!(outcome(&mut m, &id), Ok(Value::Null));
        reads.assert_completed();
        // The contended screen was a redraw of the same composer: nothing the reply depends
        // on changed, so the attempt went on.
        assert_eq!(reads.deferred(), 0);
        t.expect_input(&typed("3"));
    }

    /// A1: a reading goes stale. Held past `mode_fresh` after a reading (before the first
    /// write, and before Enter), the mode is read again before the write; a flip in between
    /// stops the reply at that write.
    #[test]
    fn a_stale_reading_is_read_again_before_the_write() {
        let fake = Fake::new(VT);
        let mut e = gated_env(&fake, |c| c.submit_enter_delay = ms(300));
        let t = e.ready("claude");
        let mut m = e.mobile();
        // Before the paste.
        e.hold.at(Some(TestPoint::SubmitModeRead));
        let id = send_submit(&mut m, &t, "a");
        e.hold.wait_held();
        fake.set(RECORDS);
        std::thread::sleep(ms(250));
        e.hold.at(None);
        assert_eq!(outcome(&mut m, &id), Err(SUBMIT_NO_VT_INPUT.into()));
        assert_eq!(fake.calls(), 2);
        t.expect_input(b"");
        // Before Enter: the paste is typed, Enter is not.
        std::thread::sleep(ms(2100)); // past the refusal's TTL
        fake.set(VT);
        let before = fake.calls();
        e.hold.at(Some(TestPoint::SubmitEnter));
        let id = send_submit(&mut m, &t, "b");
        e.hold.wait_held();
        let at_enter = fake.calls();
        assert!(at_enter >= before + 2);
        fake.set(RECORDS);
        std::thread::sleep(ms(250));
        e.hold.at(None);
        assert_eq!(outcome(&mut m, &id), Err(SUBMIT_UNCONFIRMED.into()));
        assert_eq!(fake.calls(), at_enter + 1);
        t.expect_input(b"\x1b[200~b\x1b[201~");
    }

    /// A1: an extra stale Paste reading does not move the held Enter boundary.
    #[test]
    fn a_stale_paste_reading_still_rechecks_the_mode_before_enter() {
        let fake = Fake::new(VT);
        let mut e = gated_env(&fake, |c| c.submit_enter_delay = ms(300));
        let t = e.ready("claude");
        let mut m = e.mobile();
        e.hold.at(Some(TestPoint::SubmitModeRead));
        let id = send_submit(&mut m, &t, "b");
        e.hold.wait_held();
        assert_eq!(fake.calls(), 1);
        std::thread::sleep(ms(250));
        // Release the stale VT Paste reading while atomically arming the Enter hold.
        e.hold.at(Some(TestPoint::SubmitEnter));
        e.hold.wait_held();
        let at_enter = fake.calls();
        assert!(at_enter >= 3);
        fake.set(RECORDS);
        std::thread::sleep(ms(250));
        e.hold.at(None);
        assert_eq!(outcome(&mut m, &id), Err(SUBMIT_UNCONFIRMED.into()));
        assert_eq!(fake.calls(), at_enter + 1);
        t.expect_input(b"\x1b[200~b\x1b[201~");
    }

    /// A1: a flip while the reply waits for a PTY that takes nothing stops it at its next
    /// write: the mode is read again before each retry. Never more of the text, and Enter
    /// withheld. B1 (Windows): a reader without VT input is not the one that took the
    /// paste's start, so the paste is left open: nothing more at all is written.
    #[test]
    fn a_flip_during_retries_stops_at_the_next_write() {
        let fake = Fake::new(VT);
        let trace = Arc::new(Mutex::new(PathBuf::new()));
        let tr = trace.clone();
        let mut e = gated_env(&fake, move |c| {
            let p = c.home.join("trace.log");
            *tr.lock().unwrap() = p.clone();
            c.submit_probe.seams.trace = Some(p);
            c.submit_stall = Duration::from_secs(20);
        });
        let trace = trace.lock().unwrap().clone();
        let t = e.ready("claude");
        let mut m = e.mobile();
        // Once the PTY took nothing, every reading says the agent reads key events.
        let (f, tp) = (fake.clone(), trace.clone());
        *fake.on_read.lock().unwrap() = Some(Box::new(move || {
            if fs::read_to_string(&tp)
                .unwrap_or_default()
                .contains("wouldblock")
            {
                f.set(RECORDS);
            }
        }));
        let reader: i32 = String::from_utf8(t.file("pids.log"))
            .unwrap()
            .lines()
            .nth(1)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        unsafe { libc::kill(reader, libc::SIGSTOP) };
        let big = "w".repeat(SUBMIT_MAX_BYTES);
        let mut delivered = 0;
        let outcome = loop {
            let p = send_submit(&mut m, &t, &big);
            assert_eq!(admission(&mut m, &p), Ok(ReplyState::Queued));
            if delivered > 0 {
                // The agent took the one before (shown collapsed): this one may follow.
                t.took("[Pasted text #1]");
            }
            let deadline = Instant::now() + T;
            let r = loop {
                let s = status_of(&mut m, t.id, p.reply);
                if s.is_final() {
                    break legacy(s);
                }
                // The mode was read after a write the PTY did not take: the agent reads
                // again, so the stopped paste can be completed.
                if fake.mode.load(Ordering::SeqCst) == RECORDS {
                    unsafe { libc::kill(reader, libc::SIGCONT) };
                }
                assert!(Instant::now() < deadline, "no outcome");
                std::thread::sleep(ms(20));
            };
            if r.is_err() {
                break r;
            }
            delivered += 1;
            assert!(delivered < 32, "the PTY never filled");
        };
        unsafe { libc::kill(reader, libc::SIGCONT) };
        assert!(
            fs::read_to_string(&trace).unwrap().contains("wouldblock"),
            "stopped before the PTY was full"
        );
        // Stopped part way (the usual case): the paste left open (B1), no Enter. Stopped
        // before its first byte (the PTY was full right at its start): nothing typed.
        let typed_some = outcome == Err(SUBMIT_UNCONFIRMED.into());
        if !typed_some {
            assert_eq!(outcome, Err(SUBMIT_NO_VT_INPUT.into()));
        }
        let pastes_want = delivered + usize::from(typed_some);
        let deadline = Instant::now() + T;
        loop {
            let (pastes, keys, inside) = as_agent_reads(&t.input());
            if inside == typed_some && pastes.len() == pastes_want {
                assert_eq!(
                    keys,
                    vec![b'\r'; delivered],
                    "no Enter after the stopped paste"
                );
                if typed_some {
                    let last = pastes.last().unwrap();
                    assert!(last.len() < big.len(), "the whole text was typed");
                    assert!(last.iter().all(|b| *b == b'w'));
                }
                break;
            }
            assert!(Instant::now() < deadline, "the input never settled");
            std::thread::sleep(ms(50));
        }
        // Left open, it stays open: nothing is written for it later.
        std::thread::sleep(ms(500));
        assert_eq!(as_agent_reads(&t.input()).2, typed_some);
    }

    /// A1: a reading allows one write. The mode flips after the first piece of a long
    /// paste was written (within the reading's freshness): the next piece is not written.
    /// B1: nor the paste's end: the reader without VT input is not verified.
    #[test]
    fn a_flip_between_written_pieces_stops_at_the_next_piece() {
        flip_between_written_pieces(false);
    }

    #[test]
    fn a_flip_between_written_pieces_stops_at_the_next_piece_after_screen_wait() {
        flip_between_written_pieces(true);
    }

    fn flip_between_written_pieces(screen_wait: bool) {
        let wait = OneScreenWait::default();
        let fake = Fake::new(VT);
        let boundary = Arc::new(Mutex::new(PasteFlipBoundary::default()));
        let (b, f, wait_hook) = (boundary.clone(), fake.clone(), wait.hook());
        let mut e = gated_env(&fake, |c| {
            c.mode_fresh = Duration::from_secs(10);
            c.test_hook = Some(TestHook(Arc::new(move |id, point| {
                match point {
                    TestPoint::SubmitPasteWritten => {
                        let mut b = b.lock().unwrap();
                        b.positives += 1;
                        if b.calls.is_none() {
                            b.calls = Some(f.calls());
                            f.set(RECORDS);
                        }
                    }
                    TestPoint::SubmitClose => b.lock().unwrap().closes += 1,
                    TestPoint::SubmitEnter => b.lock().unwrap().enters += 1,
                    _ => {}
                }
                if screen_wait {
                    (wait_hook.0)(id, point);
                }
                false
            })));
        });
        let t = e.ready("claude");
        let mut m = e.mobile();
        let text = "p".repeat(3000);
        let _release = screen_wait.then(|| wait.arm());
        let id = send_submit(&mut m, &t, &text);
        if screen_wait {
            wait.contend(&t);
        }
        assert_eq!(outcome(&mut m, &id), Err(SUBMIT_UNCONFIRMED.into()));
        // The first write (the PTY may take less than a piece: macOS), and nothing more:
        // the frame is left open (B1).
        std::thread::sleep(ms(300));
        let (pastes, keys, inside) = as_agent_reads(&t.input());
        assert!(
            inside && keys.is_empty(),
            "{:?}",
            String::from_utf8_lossy(&t.input())
        );
        assert_eq!(pastes.len(), 1);
        assert!(!pastes[0].is_empty() && pastes[0].len() <= 1024 - 6);
        assert!(pastes[0].iter().all(|b| *b == b'p'));
        let b = boundary.lock().unwrap();
        assert_eq!(b.positives, 1, "exactly one positive Paste boundary");
        assert_eq!(b.closes, 0, "the gate was never asked to close it");
        assert_eq!(b.enters, 0, "no Enter attempt after the flip");
        // The next piece's reading, then the completion's own (B1), both refused.
        assert_eq!(fake.calls(), b.calls.expect("no positive Paste") + 2);
    }

    /// A1: a wait for the agent's locks spends a reading, however short: the reader holds
    /// the screen (feeding output) when the reply's write comes; once it has the locks, the
    /// mode is read again, and the flip in between stops the reply before anything is typed.
    #[test]
    fn a_lock_wait_spends_the_reading() {
        #[derive(Default)]
        struct Steps {
            arm_read: AtomicBool,
            at_read: AtomicBool,
            go_read: AtomicBool,
            arm_screen: AtomicBool,
            at_screen: AtomicBool,
            go_screen: AtomicBool,
        }
        fn wait(flag: &AtomicBool) {
            let deadline = Instant::now() + T;
            while !flag.load(Ordering::SeqCst) {
                assert!(Instant::now() < deadline, "never released");
                std::thread::sleep(ms(5));
            }
        }
        let steps = Arc::new(Steps::default());
        let st = steps.clone();
        let hook = TestHook(Arc::new(move |_, p| {
            if p == TestPoint::SubmitModeRead && st.arm_read.swap(false, Ordering::SeqCst) {
                st.at_read.store(true, Ordering::SeqCst);
                wait(&st.go_read);
            }
            if p == TestPoint::ScreenFed && st.arm_screen.swap(false, Ordering::SeqCst) {
                st.at_screen.store(true, Ordering::SeqCst);
                wait(&st.go_screen);
            }
            false
        }));
        let fake = Fake::new(VT);
        // Fresh for long: only the lock wait can spend the reading.
        let mut e = gated_env(&fake, |c| {
            c.mode_fresh = Duration::from_secs(10);
            c.test_hook = Some(hook);
        });
        let t = e.ready("claude");
        let mut m = e.mobile();
        steps.arm_read.store(true, Ordering::SeqCst);
        let id = send_submit(&mut m, &t, "not now");
        wait(&steps.at_read);
        // The reader takes the screen with the next output, and holds it.
        steps.arm_screen.store(true, Ordering::SeqCst);
        t.run(r"printf '\033]0;held\007'");
        wait(&steps.at_screen);
        fake.set(RECORDS);
        steps.go_read.store(true, Ordering::SeqCst);
        // The reply's write waits for the screen.
        std::thread::sleep(ms(50));
        steps.go_screen.store(true, Ordering::SeqCst);
        assert_eq!(outcome(&mut m, &id), Err(SUBMIT_NO_VT_INPUT.into()));
        assert_eq!(fake.calls(), 2);
        t.expect_input(b"");
    }

    /// A reading is as old as the moment it started: one that takes longer than
    /// `mode_fresh` to answer (the helper sampled the mode, then was slow) allows no write.
    #[test]
    fn a_slow_reading_allows_no_write() {
        let fake = Fake::new(VT);
        let mut e = gated_env(&fake, |c| c.mode_fresh = ms(100));
        let t = e.ready("claude");
        *fake.on_read.lock().unwrap() = Some(Box::new(|| std::thread::sleep(ms(150))));
        let mut m = e.mobile();
        assert_eq!(submit(&mut m, &t, "slow"), Err(SUBMIT_NO_VT_INPUT.into()));
        t.expect_input(b"");
    }

    /// S7: a Unix Host reads no input mode.
    #[test]
    fn gate_off_never_reads() {
        let home = Path::new("/nonexistent");
        let cfg = Config::new(home.into(), xshelld::paths::resolve(home, None, None));
        assert!(
            matches!(cfg.input_mode, InputModeGate::Off),
            "{:?}",
            cfg.input_mode
        );
    }
}

#[test]
fn completion_attention_submit_keeps_send_time_token_through_queued_readiness() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    e.status(&t, AgentStatus::Finished);
    let f = e.info(&t).completion_attention.unwrap();
    e.hold.at(Some(TestPoint::SubmitPaste));
    let id = Pending {
        req: m.request_id(),
        terminal: t.id,
        reply: Uuid::new_v4(),
    };
    m.send(
        &ClientMsg::TermSubmit {
            reply: id.reply,
            terminal: t.id,
            text: "ö queued".into(),
            files: vec![],
            handled_completion_id: Some(f.completion_id),
        },
        Some(id.req),
    );
    e.hold.wait_held();
    assert!(
        !e.info(&t).completion_attention.unwrap().input_handled,
        "admission is not text acceptance"
    );
    e.status(&t, AgentStatus::Working);
    e.status(&t, AgentStatus::Finished);
    let g = e.info(&t).completion_attention.unwrap();
    e.hold.at(None);
    assert_eq!(outcome(&mut m, &id), Ok(Value::Null));
    t.expect_input(&typed("ö queued"));
    assert_eq!(e.info(&t).completion_attention, Some(g.clone()));
    // The agent took it (shown in its composer, then gone): the next reply may follow.
    let next = Pending {
        req: m.request_id(),
        terminal: t.id,
        reply: Uuid::new_v4(),
    };
    m.send(
        &ClientMsg::TermSubmit {
            reply: next.reply,
            terminal: t.id,
            text: "current".into(),
            files: vec![],
            handled_completion_id: Some(g.completion_id),
        },
        Some(next.req),
    );
    assert_eq!(admission(&mut m, &next), Ok(ReplyState::Queued));
    t.took("ö queued");
    assert_eq!(
        legacy(final_state(&mut m, t.id, next.reply)),
        Ok(Value::Null)
    );
    assert!(e.info(&t).completion_attention.unwrap().input_handled);
}

#[test]
fn completion_attention_submit_wrapper_refusal_vs_partial_text() {
    for (accepted, handled) in [(0, false), (6, false), (7, true)] {
        let mut e = env_with(|c| {
            c.submit_probe.stop_after = Some(accepted);
            c.submit_probe.max_piece = Some(1);
        });
        let mut m = e.mobile();
        let t = e.ready("claude");
        e.status(&t, AgentStatus::Finished);
        let f = e.info(&t).completion_attention.unwrap();
        let msg = ClientMsg::TermSubmit {
            reply: Uuid::new_v4(),
            terminal: t.id,
            text: "abc".into(),
            files: vec![],
            handled_completion_id: Some(f.completion_id),
        };
        if accepted == 0 {
            // Refused before its first byte, every time: it stays queued (tried again after
            // each settle) and is never typed, until it is cancelled.
            let ClientMsg::TermSubmit { reply, .. } = msg else {
                unreachable!()
            };
            assert_eq!(
                m.request(&msg).map(|v| v["state"].clone()),
                Ok(Value::from("queued"))
            );
            std::thread::sleep(ms(600));
            let deadline = Instant::now() + T;
            loop {
                let r = m
                    .request(&ClientMsg::TermSubmitCancel {
                        terminal: t.id,
                        reply,
                    })
                    .unwrap();
                let s: SubmitAccepted = serde_json::from_value(r).unwrap();
                if s.state.is_final() {
                    assert_eq!(
                        s.state,
                        ReplyState::Returned {
                            reason: ReturnReason::Cancelled
                        }
                    );
                    break;
                }
                assert_eq!(s.state, ReplyState::Typing);
                assert!(Instant::now() < deadline, "never queued again");
                std::thread::sleep(ms(5));
            }
        } else {
            assert_eq!(submit_raw(&mut m, msg), Err(SUBMIT_UNCONFIRMED.into()));
        }
        let c = e.info(&t).completion_attention.unwrap();
        assert_eq!(c.completion_id, f.completion_id);
        assert_eq!(c.input_handled, handled, "accepted {accepted}");
        let expected = if accepted == 0 {
            vec![]
        } else if accepted == 6 {
            pasted("")
        } else {
            pasted("a")
        };
        t.expect_input(&expected);
    }
}

#[test]
fn completion_attention_malformed_optional_metadata_still_delivers_raw_and_submit() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    e.status(&t, AgentStatus::Finished);
    let f = e.info(&t).completion_attention.unwrap();
    for method in ["term.input", "term.submit"] {
        let p = Pending {
            req: m.request_id(),
            terminal: t.id,
            reply: Uuid::new_v4(),
        };
        let raw = serde_json::json!({"t":method,"id":p.req,"terminal":t.id,"reply":p.reply,"data":"ö","text":"reply","handledCompletionId":{"bad":true}});
        m.send_frame(&xshell_protocol::frame::Frame::Json(
            raw.to_string().into_bytes(),
        ));
        if method == "term.input" {
            assert_eq!(m.wait_res(p.req), Ok(Value::Null));
        } else {
            assert_eq!(outcome(&mut m, &p), Ok(Value::Null));
        }
        assert_eq!(e.info(&t).completion_attention, Some(f.clone()));
    }
    let mut expected = "ö".as_bytes().to_vec();
    expected.extend(typed("reply"));
    t.expect_input(&expected);
}

// ── The reply queue (Lesani/xshell#106) ──────────────────────────────────────────────────

fn cancel(c: &mut Client, t: &Term, reply: Uuid) -> ReplyState {
    let v = c
        .request(&ClientMsg::TermSubmitCancel {
            terminal: t.id,
            reply,
        })
        .unwrap();
    serde_json::from_value::<SubmitAccepted>(v).unwrap().state
}

fn returned(reason: ReturnReason) -> ReplyState {
    ReplyState::Returned { reason }
}

/// `t` busy without its composer: replies to it wait.
fn busy(e: &mut Env, t: &Term) {
    e.status(t, AgentStatus::Working);
    t.show(&format!("{}-busy-unrecognised", t.agent), true);
    e.wait_ready(t, Err(REPLY_NOT_YET));
}

/// Send a reply to `t` and see it queued.
fn queue(m: &mut Client, t: &Term, text: &str) -> Pending {
    let p = send_submit(m, t, text);
    assert_eq!(admission(m, &p), Ok(ReplyState::Queued), "{text}");
    p
}

/// A needs-you report while replies wait returns them all; nothing is typed, also not once
/// the agent is back at its composer (the Enter would have answered the question).
#[test]
fn queued_returned_on_needs_you_report() {
    let mut e = env();
    let mut m = e.mobile();
    for agent in ["claude", "codex"] {
        let t = e.open(agent);
        busy(&mut e, &t);
        let a = queue(&mut m, &t, "a");
        let b = queue(&mut m, &t, "b");
        e.status(&t, AgentStatus::NeedsYou);
        expect_states(&mut m, a.reply, &[returned(ReturnReason::NeedsYou)]);
        expect_states(&mut m, b.reply, &[returned(ReturnReason::NeedsYou)]);
        e.status(&t, AgentStatus::Working);
        t.show(t.composer(), true);
        std::thread::sleep(ms(400));
        t.expect_input(b"");
        assert_eq!(e.srv.queued_replies(t.id), 0);
    }
}

/// A Permission Prompt drawn while a reply waits returns it, before any status says so; and
/// a needs-you that comes and goes between two looks still returns it (latched).
#[test]
fn queued_returned_on_prompt_screen() {
    let mut e = env_with(|c| c.prompt_settle = ms(50));
    let mut m = e.mobile();
    let t = e.open("claude");
    busy(&mut e, &t);
    let a = queue(&mut m, &t, "1");
    t.show("claude-bash-100x30", true);
    expect_states(&mut m, a.reply, &[returned(ReturnReason::NeedsYou)]);
    // Brief: needs-you, then working again at once.
    busy(&mut e, &t);
    let b = queue(&mut m, &t, "2");
    e.status(&t, AgentStatus::NeedsYou);
    e.status(&t, AgentStatus::Working);
    expect_states(&mut m, b.reply, &[returned(ReturnReason::NeedsYou)]);
    t.show(t.composer(), true);
    std::thread::sleep(ms(400));
    t.expect_input(b"");
}

/// The agent exits while replies wait: they are returned (`ended`); a Close does the same.
#[test]
fn queued_returned_on_exit() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.open("claude");
    busy(&mut e, &t);
    let a = queue(&mut m, &t, "a");
    let cat: i32 = String::from_utf8(t.file("pids.log"))
        .unwrap()
        .lines()
        .nth(1)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let n = (0..)
        .find(|n| !t.cwd.join(format!("ctl.{n}")).exists())
        .unwrap();
    fs::write(
        t.cwd.join(format!("ctl.{n}")),
        format!("kill {cat}; exit 0\n"),
    )
    .unwrap();
    expect_states(&mut m, a.reply, &[returned(ReturnReason::Ended)]);
    // Closed: the queue and its ledger go with the Terminal.
    let t = e.open("claude");
    busy(&mut e, &t);
    let b = queue(&mut m, &t, "b");
    e.desk
        .request(&ClientMsg::TermClose { terminal: t.id })
        .unwrap();
    expect_states(&mut m, b.reply, &[returned(ReturnReason::Ended)]);
    let deadline = Instant::now() + T;
    while status_of(&mut m, t.id, b.reply) != ReplyState::Unknown {
        assert!(Instant::now() < deadline, "still known after the close");
        std::thread::sleep(ms(20));
    }
}

/// A reply waiting through a Relaunch is typed into the replacement's run, once.
#[test]
fn queued_survives_relaunch_into_new_run() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.open("claude");
    busy(&mut e, &t);
    let before = e.run_of(&t);
    let a = queue(&mut m, &t, "after the relaunch");
    let _ = fs::remove_file(t.cwd.join("started"));
    e.desk
        .request(&ClientMsg::TermRelaunch {
            terminal: t.id,
            skip_permissions: Some(true),
            startup_parameters: None,
        })
        .unwrap();
    let deadline = Instant::now() + T;
    while !t.cwd.join("started").exists() || e.run_of(&t) == before {
        assert!(Instant::now() < deadline, "not relaunched");
        std::thread::sleep(ms(20));
    }
    // The replacement replays the fake's screens: busy again, so the reply still waits.
    assert_eq!(status_of(&mut m, t.id, a.reply), ReplyState::Queued);
    t.show(t.composer(), true);
    expect_states(&mut m, a.reply, &[ReplyState::Typing, ReplyState::Sent]);
    t.expect_input(&typed("after the relaunch"));
}

/// A Relaunch that fails after the old process exited: the Terminal ended, its replies
/// are returned (`ended`), nothing typed.
#[test]
fn queued_returned_on_failed_relaunch() {
    let fail = Arc::new(AtomicBool::new(false));
    let f = fail.clone();
    let mut e = env_with(move |c| {
        c.test_hook = Some(TestHook(Arc::new(move |_, p| {
            matches!(p, TestPoint::Waited { .. }) && f.load(Ordering::SeqCst)
        })))
    });
    let mut m = e.mobile();
    let t = e.open("claude");
    busy(&mut e, &t);
    let a = queue(&mut m, &t, "never");
    fail.store(true, Ordering::SeqCst);
    let r = e.desk.request(&ClientMsg::TermRelaunch {
        terminal: t.id,
        skip_permissions: Some(true),
        startup_parameters: None,
    });
    assert!(r.is_err(), "{r:?}");
    expect_states(&mut m, a.reply, &[returned(ReturnReason::Ended)]);
    t.expect_input(b"");
}

/// The wait bound, behind a head that cannot be typed, with the sender gone: returned
/// `expired`, the events to the Mobile that is connected then.
#[test]
fn queued_expires() {
    let mut e = env_with(|c| c.reply_wait = ms(800));
    let t = e.open("claude");
    busy(&mut e, &t);
    let mut gone = e.mobile();
    let a = queue(&mut gone, &t, "a");
    let b = queue(&mut gone, &t, "b");
    gone.shutdown();
    drop(gone);
    let mut m = e.mobile();
    let mut want = vec![a.reply, b.reply];
    while !want.is_empty() {
        let msg = m.expect_msg("expired", |msg| {
            matches!(
                msg,
                ServerMsg::TermSubmitState {
                    state: ReplyState::Returned {
                        reason: ReturnReason::Expired
                    },
                    ..
                }
            )
        });
        let ServerMsg::TermSubmitState { reply, .. } = msg else {
            unreachable!()
        };
        want.retain(|r| *r != reply);
    }
    t.expect_input(b"");
}

/// The idle rule: the agent known not to work, without a composer a reply can be typed
/// into, for `reply_idle` continuously: returned `not-ready`. Working does not count.
#[test]
fn idle_unrecognised_returns_not_ready() {
    let mut e = env_with(|c| c.reply_idle = ms(700));
    let mut m = e.mobile();
    let t = e.open("claude");
    busy(&mut e, &t);
    let a = queue(&mut m, &t, "a");
    std::thread::sleep(ms(1200));
    assert_eq!(status_of(&mut m, t.id, a.reply), ReplyState::Queued);
    e.status(&t, AgentStatus::Finished);
    expect_states(&mut m, a.reply, &[returned(ReturnReason::NotReady)]);
    t.expect_input(b"");
}

#[test]
fn queue_full_refused() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.open("claude");
    busy(&mut e, &t);
    for n in 0..SUBMIT_QUEUE_MAX {
        queue(&mut m, &t, &format!("r{n}"));
    }
    let p = send_submit(&mut m, &t, "ninth");
    assert_eq!(admission(&mut m, &p), Err(SUBMIT_QUEUE_FULL.into()));
    assert_eq!(status_of(&mut m, t.id, p.reply), ReplyState::Unknown);
    assert_eq!(e.srv.queued_replies(t.id), SUBMIT_QUEUE_MAX);
}

/// The same reply id again (a retry): answered with its state, never typed twice: while it
/// waits, while it is typed, after it was sent, and after its file was swept.
#[test]
fn repeated_submit_same_id_types_once() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.open("claude");
    busy(&mut e, &t);
    let reply = Uuid::new_v4();
    let again = |m: &mut Client, text: &str, files: &[&str]| -> Result<ReplyState, String> {
        let req = m.request_id();
        m.send(&submit_msg(&t, reply, text, files), Some(req));
        admission(
            m,
            &Pending {
                req,
                terminal: t.id,
                reply,
            },
        )
    };
    assert_eq!(again(&mut m, "once", &[]), Ok(ReplyState::Queued));
    assert_eq!(again(&mut m, "once", &[]), Ok(ReplyState::Queued));
    e.hold.at(Some(TestPoint::SubmitEnter));
    t.show(t.composer(), true);
    e.hold.wait_held();
    // While it is typed; also with another text and a file that is no drop: the id wins.
    assert_eq!(
        again(&mut m, "other", &["/etc/passwd"]),
        Ok(ReplyState::Typing)
    );
    e.hold.at(None);
    assert_eq!(final_state(&mut m, t.id, reply), ReplyState::Sent);
    assert_eq!(again(&mut m, "once", &[]), Ok(ReplyState::Sent));
    t.show(t.composer(), true);
    std::thread::sleep(ms(400));
    t.expect_input(&typed("once"));
}

/// Accepted replies are the Daemon's: a new connection asks for their states.
#[test]
fn status_after_mobile_reconnect() {
    let mut e = env();
    let t = e.open("claude");
    busy(&mut e, &t);
    let mut first = e.mobile();
    let a = queue(&mut first, &t, "a");
    first.shutdown();
    drop(first);
    t.show(t.composer(), true);
    let mut m = e.mobile();
    assert_eq!(final_state(&mut m, t.id, a.reply), ReplyState::Sent);
    let v = m
        .request(&ClientMsg::TermSubmitStatus {
            terminal: t.id,
            replies: vec![a.reply, Uuid::new_v4()],
        })
        .unwrap();
    let list: Vec<ReplyStatusEntry> = serde_json::from_value(v).unwrap();
    assert_eq!(list[0].state, ReplyState::Sent);
    assert_eq!(list[1].state, ReplyState::Unknown);
    let r = m.request(&ClientMsg::TermSubmitStatus {
        terminal: t.id,
        replies: vec![Uuid::new_v4(); SUBMIT_STATUS_MAX + 1],
    });
    assert_eq!(r, Err(SUBMIT_STATUS_TOO_MANY.into()));
    t.expect_input(&typed("a"));
}

#[test]
fn cancel_queued() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.open("claude");
    busy(&mut e, &t);
    let a = queue(&mut m, &t, "a");
    let b = queue(&mut m, &t, "b");
    assert_eq!(
        cancel(&mut m, &t, a.reply),
        returned(ReturnReason::Cancelled)
    );
    expect_states(&mut m, a.reply, &[returned(ReturnReason::Cancelled)]);
    assert_eq!(cancel(&mut m, &t, Uuid::new_v4()), ReplyState::Unknown);
    t.show(t.composer(), true);
    expect_states(&mut m, b.reply, &[ReplyState::Typing, ReplyState::Sent]);
    t.expect_input(&typed("b"));
}

/// A cancel that comes once the worker claimed the reply has no effect: it is typed.
#[test]
fn cancel_while_typing_has_no_effect() {
    for point in [TestPoint::ReplyClaimed, TestPoint::SubmitPaste] {
        let mut e = env();
        let mut m = e.mobile();
        let t = e.ready("claude");
        e.hold.at(Some(point));
        let a = queue(&mut m, &t, "keep");
        e.hold.wait_held();
        assert_eq!(cancel(&mut m, &t, a.reply), ReplyState::Typing, "{point:?}");
        e.hold.at(None);
        expect_states(&mut m, a.reply, &[ReplyState::Typing, ReplyState::Sent]);
        t.expect_input(&typed("keep"));
    }
}

/// The admission answer comes before any event of the reply, also when the worker types it
/// while the answer is held.
#[test]
fn answer_before_events_with_an_awake_worker() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    e.hold.at(Some(TestPoint::ReplyQueued));
    let p = send_submit(&mut m, &t, "race");
    e.hold.wait_held();
    // The worker is awake and types it meanwhile.
    t.expect_input(&typed("race"));
    e.hold.at(None);
    let first = m.expect_msg("answer or event", |msg| {
        matches!(msg, ServerMsg::Res(r) if r.id == p.req)
            || matches!(msg, ServerMsg::TermSubmitState { reply, .. } if *reply == p.reply)
    });
    assert!(matches!(first, ServerMsg::Res(_)), "{first:?}");
    expect_states(&mut m, p.reply, &[ReplyState::Typing, ReplyState::Sent]);
}

/// Q2: Enter refused after the paste was written: `unconfirmed`, never typed again, and the
/// reply behind it is returned `not-ready`.
#[test]
fn readiness_lost_before_enter_is_unconfirmed_never_retyped() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    e.hold.at(Some(TestPoint::SubmitEnter));
    let a = queue(&mut m, &t, "x");
    let b = queue(&mut m, &t, "y");
    e.hold.wait_held();
    t.show("claude-model-picker", true);
    e.wait_ready(&t, Err(REPLY_NOT_YET));
    e.hold.at(None);
    expect_states(
        &mut m,
        a.reply,
        &[ReplyState::Typing, ReplyState::Unconfirmed],
    );
    expect_states(&mut m, b.reply, &[returned(ReturnReason::NotReady)]);
    t.show(t.composer(), true);
    std::thread::sleep(ms(400));
    t.expect_input(b"\x1b[200~x\x1b[201~");
}

/// Shows recorded fixture `name` on a cleared screen (a recording starts where the agent's
/// own screen started).
fn show_fresh(t: &Term, name: &str) {
    t.run(&format!(
        "printf '\\033[H\\033[2J'; cat '{}'",
        fixture(name).display()
    ));
}

/// Finding 4 of the #106 end-to-end run on real agents: after an `unconfirmed` reply whose
/// paste the Daemon never saw in a composer it recognised (Claude Code 2.1.337's no-break
/// space after `❯` was not recognised then), replies sent later while the agent worked are
/// not typed into the empty composer the turn ends with: no evidence the agent took (or
/// the user cleared) the paste, so they wait for the idle rule and are returned
/// `not-ready`, the guard with them. The documented rule (module `replies`: "a clipped or
/// unrecognised composer is no evidence"), not a defect: a reply after that is typed at
/// once into the empty composer.
#[test]
fn replies_after_an_unseen_unconfirmed_paste_wait_for_the_idle_rule() {
    let mut e = env_with(|c| c.reply_idle = ms(900));
    let mut m = e.mobile();
    let t = e.open("claude");
    show_fresh(&t, "claude-2.1.337-composer-idle");
    e.wait_ready(&t, Ok(()));
    // Enter refused after the paste (the screen changed under it): `unconfirmed`. The fake
    // never draws the paste, as the unrecognised composer never showed it.
    e.hold.at(Some(TestPoint::SubmitEnter));
    let a = queue(&mut m, &t, "hello there");
    e.hold.wait_held();
    show_fresh(&t, "claude-2.1.337-model-picker");
    e.wait_ready(&t, Err(REPLY_NOT_YET));
    e.hold.at(None);
    expect_states(
        &mut m,
        a.reply,
        &[ReplyState::Typing, ReplyState::Unconfirmed],
    );
    // A turn: two replies while it works.
    e.status(&t, AgentStatus::Working);
    show_fresh(&t, "claude-2.1.337-composer-working");
    let b = queue(&mut m, &t, "b");
    let c = queue(&mut m, &t, "c");
    std::thread::sleep(ms(1200));
    assert_eq!(status_of(&mut m, t.id, b.reply), ReplyState::Queued);
    // The turn ends with the composer empty: still no evidence, so not typed.
    e.status(&t, AgentStatus::Finished);
    show_fresh(&t, "claude-2.1.337-composer-idle");
    expect_states(&mut m, b.reply, &[returned(ReturnReason::NotReady)]);
    expect_states(&mut m, c.reply, &[returned(ReturnReason::NotReady)]);
    // The guard went with them: the next reply is typed at once.
    let d = queue(&mut m, &t, "d");
    expect_states(&mut m, d.reply, &[ReplyState::Typing, ReplyState::Sent]);
    let mut want = b"\x1b[200~hello there\x1b[201~".to_vec();
    want.extend(typed("d"));
    t.expect_input(&want);
}

/// The same sequence where the composer is recognised (Claude Code 2.1.337, recorded): the
/// unconfirmed paste shows in it, then the composer is empty (the user cleared it, or the
/// agent took it), and the replies sent meanwhile are typed one after the other, without
/// the idle wait.
#[test]
fn replies_after_a_seen_unconfirmed_paste_follow_once_it_is_gone() {
    let mut e = env_with(|c| c.reply_idle = ms(30_000));
    let mut m = e.mobile();
    let t = e.open("claude");
    show_fresh(&t, "claude-2.1.337-composer-idle");
    e.wait_ready(&t, Ok(()));
    e.hold.at(Some(TestPoint::SubmitEnter));
    let a = queue(&mut m, &t, "hello there");
    e.hold.wait_held();
    show_fresh(&t, "claude-2.1.337-model-picker");
    e.wait_ready(&t, Err(REPLY_NOT_YET));
    e.hold.at(None);
    expect_states(
        &mut m,
        a.reply,
        &[ReplyState::Typing, ReplyState::Unconfirmed],
    );
    e.status(&t, AgentStatus::Working);
    // The paste left in the composer while the agent works, with its busy footer.
    show_fresh(&t, "claude-2.1.337-composer-draft");
    let b = queue(&mut m, &t, "b");
    std::thread::sleep(ms(600));
    assert_eq!(status_of(&mut m, t.id, b.reply), ReplyState::Queued);
    show_fresh(&t, "claude-2.1.337-composer-working");
    expect_states(&mut m, b.reply, &[ReplyState::Typing, ReplyState::Sent]);
    let mut want = b"\x1b[200~hello there\x1b[201~".to_vec();
    want.extend(typed("b"));
    t.expect_input(&want);
}

/// A completion menu the agent opens after the paste (Codex 0.174's skill picker and file
/// menu, recorded): the screen is no composer, so Enter is withheld: the paste's bytes only,
/// `unconfirmed`, never typed again (Sol's R2 review).
#[test]
fn a_menu_drawn_after_the_paste_gets_no_enter() {
    let mut e = env();
    let mut m = e.mobile();
    for (text, menu) in [
        ("use $ast", "codex-0.174.0-skill-picker"),
        ("ask @rea please", "codex-0.174.0-at-inner"),
    ] {
        let t = e.open("codex");
        show_fresh(&t, "codex-0.174.0-composer-idle");
        e.wait_ready(&t, Ok(()));
        e.hold.at(Some(TestPoint::SubmitEnter));
        let a = queue(&mut m, &t, text);
        e.hold.wait_held();
        // What the agent draws for the paste: its text, and the menu above the box.
        show_fresh(&t, menu);
        e.wait_ready(&t, Err(REPLY_NOT_YET));
        e.hold.at(None);
        expect_states(
            &mut m,
            a.reply,
            &[ReplyState::Typing, ReplyState::Unconfirmed],
        );
        t.expect_input(format!("\x1b[200~{text}\x1b[201~").as_bytes());
    }
}

/// Draws, from the fake's background, after `first` s the screen file `a` and `then` s later
/// the screen file `b` (each on a cleared screen): an agent answering a paste.
fn draw_later(t: &Term, first: f64, a: &Path, then: f64, b: &Path) {
    t.run(&format!(
        "(sleep {first}; printf '\\033[H\\033[2J'; cat '{}'; sleep {then}; printf '\\033[H\\033[2J'; cat '{}') &",
        a.display(),
        b.display()
    ));
}

/// Sol's R2b review: Enter waits for the screen to settle after the paste. The agent echoes
/// the pasted `/rev` 20 ms after it and draws its command menu 150 ms after that. With the
/// settle (here a quiet window of 200 ms) Enter waits, sees the menu and is withheld; with
/// the fixed pause alone (the settle off) Enter goes 50 ms after the paste, into the menu.
#[test]
fn enter_waits_for_the_screen_to_settle_after_the_paste() {
    for settle in [true, false] {
        let mut e = env_with(|c| {
            c.submit_settle = settle;
            c.submit_settle_quiet = ms(200);
        });
        let mut m = e.mobile();
        let t = e.open("codex");
        show_fresh(&t, "codex-0.174.0-composer-idle");
        e.wait_ready(&t, Ok(()));
        let echo = t.cwd.join("echo.raw");
        fs::write(&echo, screen("codex", "/rev", false)).unwrap();
        e.hold.at(Some(TestPoint::SubmitPaste));
        let a = queue(&mut m, &t, "/rev");
        e.hold.wait_held();
        draw_later(&t, 0.02, &echo, 0.15, &fixture("codex-0.174.0-slash-paste"));
        e.hold.at(None);
        if settle {
            expect_states(
                &mut m,
                a.reply,
                &[ReplyState::Typing, ReplyState::Unconfirmed],
            );
            t.expect_input(b"\x1b[200~/rev\x1b[201~");
        } else {
            expect_states(&mut m, a.reply, &[ReplyState::Typing, ReplyState::Sent]);
            t.expect_input(&typed("/rev"));
        }
    }
}

/// With the settle on: the echo, then a quiet composer, gets Enter; a busy agent's spinner
/// redrawn elsewhere on the screen every 20 ms does not hold it off; no echo at all withholds
/// Enter at the bound.
#[test]
fn the_settle_sends_once_quiet_and_withholds_without_an_echo() {
    let mut e = env_with(|c| {
        c.submit_settle = true;
        c.submit_settle_max = ms(600);
    });
    let mut m = e.mobile();
    let t = e.open("codex");
    show_fresh(&t, "codex-0.174.0-composer-working");
    e.wait_ready(&t, Ok(()));
    // The spinner: a counter on the top row, the cursor put back.
    t.run("(i=0; while [ $i -lt 150 ]; do printf '\\0337\\033[1;1Hspin %d\\0338' $i; i=$((i+1)); sleep 0.02; done) &");
    let echo = t.cwd.join("echo.raw");
    fs::write(&echo, screen("codex", "say hi", false)).unwrap();
    e.hold.at(Some(TestPoint::SubmitPaste));
    let a = queue(&mut m, &t, "say hi");
    e.hold.wait_held();
    draw_later(&t, 0.02, &echo, 0.0, &echo);
    let sent_at = Instant::now();
    e.hold.at(None);
    expect_states(&mut m, a.reply, &[ReplyState::Typing, ReplyState::Sent]);
    assert!(sent_at.elapsed() < ms(600), "{:?}", sent_at.elapsed());
    t.expect_input(&typed("say hi"));
    // No echo: Enter withheld once the bound passed.
    let t = e.open("codex");
    show_fresh(&t, "codex-0.174.0-composer-idle");
    e.wait_ready(&t, Ok(()));
    let b = queue(&mut m, &t, "say hi");
    expect_states(
        &mut m,
        b.reply,
        &[ReplyState::Typing, ReplyState::Unconfirmed],
    );
    t.expect_input(b"\x1b[200~say hi\x1b[201~");
}

/// W1 A3 (all platforms): Enter goes only once the composer shows the whole reply (its
/// text, whitespace aside, or its collapsed paste chip). A changed screen alone is no
/// evidence: an echo of the first letter only (the partial redraw of fine-windows-replies
/// F16) withholds Enter at the bound, and the reply ends `unconfirmed`. A wrapped echo,
/// emoji and CJK, and Claude Code's paste chip are evidence.
/// 1200 characters: Codex collapses it.
static LONG_CODEX: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| "abcdefghij".repeat(120));
/// 1198 characters ending in an `@` word: pasted with a space after it (1199), which Codex
/// counts in its collapsed paste (Sol's second review).
static LONG_CODEX_AT: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| format!("{} @readme", "abcdefghij".repeat(119)));

/// What the paste carries for `text`: a space after a final `@` word.
fn wire(text: &str) -> String {
    let last = text.rsplit(char::is_whitespace).next().unwrap_or("");
    if last.len() > 1 && last.starts_with('@') {
        format!("{text} ")
    } else {
        text.to_string()
    }
}
/// A reply longer than two rows of a 100-column composer, and how Claude Code wraps it
/// (two spaces of indent on each further row).
static LONG_WRAPPED: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    (0..40)
        .map(|i| format!("word{i}"))
        .collect::<Vec<_>>()
        .join(" ")
});
static LONG_WRAPPED_DRAWN: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let words: Vec<String> = (0..40).map(|i| format!("word{i}")).collect();
    let rows: Vec<String> = words.chunks(14).map(|c| c.join(" ")).collect();
    rows.join("\r\n  ")
});

#[test]
fn enter_needs_the_whole_reply_in_the_composer() {
    let cases: &[(&str, &str, &str, bool)] = &[
        // (agent, reply, what the agent draws in its composer after the paste, Enter?)
        ("codex", "say hi now", "s", false),
        ("codex", "say hi now", "say hi", false),
        (
            "codex",
            "h\u{e9}llo \u{1f680} \u{6f22}\u{5b57}",
            "h\u{e9}llo \u{1f680} \u{6f22}\u{5b57}",
            true,
        ),
        (
            "claude",
            "fix the build please",
            "fix the\r\n  build please",
            true,
        ),
        (
            "claude",
            "one\ntwo\nthree\nfour",
            "[Pasted text #1 +3 lines]",
            true,
        ),
        // B4: a chip counts only in the agent's syntax with this reply's count.
        (
            "claude",
            "one\ntwo\nthree\nfour",
            "[Pasted text #1 +2 lines]",
            false,
        ),
        (
            "claude",
            "one\ntwo\nthree\nfour",
            "[Pasted Content 18 chars]",
            false,
        ),
        ("codex", LONG_CODEX.as_str(), "[Pasted Content 1200 chars]", true),
        ("codex", LONG_CODEX.as_str(), "[Pasted Content 1199 chars]", false),
        ("codex", LONG_CODEX_AT.as_str(), "[Pasted Content 1199 chars]", true),
        ("codex", LONG_CODEX_AT.as_str(), "[Pasted Content 1198 chars]", false),
        // Claude Code shows one long line collapsed without a count (recorded, S13).
        ("claude", LONG_CODEX.as_str(), "[Pasted text #1]", true),
        ("claude", LONG_CODEX_AT.as_str(), "[Pasted text #2]", true),
        ("claude", LONG_CODEX.as_str(), "[Pasted text #1 +1 lines]", false),
        // A chip-shaped prefix of a longer reply is no chip.
        (
            "claude",
            "[Pasted text #1 +0 lines] and the rest of it",
            "[Pasted text #1 +0 lines]",
            false,
        ),
        (
            "claude",
            "[ Pasted text #1 +0 lines] and the rest of it",
            "[ Pasted text #1 +0 lines]",
            false,
        ),
        // What a cell may lose: combining marks stacked on one cell, a joined emoji, a
        // variation selector, a skin tone, a keycap.
        (
            "claude",
            "ok e\u{301}\u{302}\u{303}\u{304}\u{305}\u{306}\u{307}\u{308} \u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467} \u{2764}\u{fe0f} \u{1f44d}\u{1f3fd} 1\u{fe0f}\u{20e3}",
            "ok e\u{301}\u{302}\u{303}\u{304}\u{305}\u{306}\u{307}\u{308} \u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467} \u{2764}\u{fe0f} \u{1f44d}\u{1f3fd} 1\u{fe0f}\u{20e3}",
            true,
        ),
        (
            "codex",
            "na\u{ef}ve caf\u{e9} \u{1f3f3}\u{fe0f}\u{200d}\u{1f308}",
            "na\u{ef}ve caf\u{e9} \u{1f3f3}\u{fe0f}\u{200d}\u{1f308}",
            true,
        ),
        // A reply wrapped over three rows of the composer.
        (
            "claude",
            LONG_WRAPPED.as_str(),
            LONG_WRAPPED_DRAWN.as_str(),
            true,
        ),
    ];
    for &(agent, text, drawn, enter) in cases {
        let mut e = env_with(|c| {
            c.submit_settle = true;
            c.submit_settle_max = ms(600);
        });
        let mut m = e.mobile();
        let t = e.open(agent);
        t.show(&format!("{agent}-composer-idle"), true);
        e.wait_ready(&t, Ok(()));
        let echo = t.cwd.join("echo.raw");
        fs::write(&echo, screen(agent, drawn, false)).unwrap();
        e.hold.at(Some(TestPoint::SubmitPaste));
        let a = queue(&mut m, &t, text);
        e.hold.wait_held();
        draw_later(&t, 0.02, &echo, 0.0, &echo);
        e.hold.at(None);
        if enter {
            expect_states(&mut m, a.reply, &[ReplyState::Typing, ReplyState::Sent]);
            t.expect_input(&typed(&wire(text)));
        } else {
            expect_states(
                &mut m,
                a.reply,
                &[ReplyState::Typing, ReplyState::Unconfirmed],
            );
            t.expect_input(&pasted(&wire(text)));
        }
    }
}

/// A reply whose last word starts with `@` is typed with a space after it, inside the paste:
/// with the caret past that space neither agent opens a menu (`*-composer-at-space`, the
/// screen recorded 1.5 s after the paste), Claude Code's `@` refusal no longer holds, and
/// Enter goes. The same screen with the caret right after the word (the reply typed as it
/// is) gets no Enter.
#[test]
fn a_reply_ending_in_a_mention_is_typed_with_a_space_after_it() {
    let mut e = env();
    let mut m = e.mobile();
    for agent in ["claude", "codex"] {
        let v = if agent == "claude" {
            "claude-2.1.337"
        } else {
            "codex-0.174.0"
        };
        let t = e.open(agent);
        show_fresh(&t, &format!("{v}-composer-idle"));
        e.wait_ready(&t, Ok(()));
        e.hold.at(Some(TestPoint::SubmitEnter));
        let a = queue(&mut m, &t, "look at @read");
        e.hold.wait_held();
        show_fresh(&t, &format!("{v}-composer-at-space"));
        e.wait_ready(&t, Ok(()));
        e.hold.at(None);
        expect_states(&mut m, a.reply, &[ReplyState::Typing, ReplyState::Sent]);
        t.expect_input(&typed("look at @read "));
    }
    // The caret right after the `@` word: Claude Code's menu may still come.
    let t = e.open("claude");
    show_fresh(&t, "claude-2.1.337-composer-at-space");
    e.wait_ready(&t, Ok(()));
    t.run("printf '\\033[28;16H'");
    e.wait_ready(&t, Err(REPLY_NOT_YET));
}

/// After a `sent` reply, the next one waits for the composer to show that reply's text and
/// then be empty: another text shown and cleared releases nothing (Sol's R2 review).
#[test]
fn a_sent_reply_must_be_seen_before_the_next_is_typed() {
    let mut e = env_with(|c| c.reply_idle = ms(30_000));
    let mut m = e.mobile();
    let t = e.ready("claude");
    let a = queue(&mut m, &t, "first");
    expect_states(&mut m, a.reply, &[ReplyState::Typing, ReplyState::Sent]);
    let b = queue(&mut m, &t, "second");
    // Something else in the composer, then empty: not the reply.
    t.took("a draft of the user's");
    std::thread::sleep(ms(800));
    assert_eq!(status_of(&mut m, t.id, b.reply), ReplyState::Queued);
    t.expect_input(&typed("first"));
    // The reply itself, then empty: the next one goes.
    t.took("first");
    expect_states(&mut m, b.reply, &[ReplyState::Typing, ReplyState::Sent]);
    let mut want = typed("first");
    want.extend(typed("second"));
    t.expect_input(&want);
}

/// A composer that keeps changing (a draft redrawn every 100 ms while working) defers
/// delivery until it has been unchanged for the settle period.
#[test]
fn slow_redraw_defers_delivery() {
    let mut e = env_with(|c| c.reply_settle = ms(400));
    let mut m = e.mobile();
    let t = e.open("claude");
    e.status(&t, AgentStatus::Working);
    t.show("claude-composer-working", true);
    e.wait_ready(&t, Ok(()));
    // The composer's input changes every 100 ms for 1.2 s, in the background; it ends empty.
    t.run(&format!(
        "( i=0; while [ $i -lt 6 ]; do cat '{}'; sleep 0.1; cat '{}'; sleep 0.1; i=$((i+1)); done; : > redrawn ) &",
        fixture("claude-composer-draft").display(),
        fixture("claude-composer-working").display()
    ));
    let p = queue(&mut m, &t, "later");
    std::thread::sleep(ms(800));
    assert!(
        !t.cwd.join("redrawn").exists(),
        "the machine is too slow for this check"
    );
    assert_eq!(status_of(&mut m, t.id, p.reply), ReplyState::Queued);
    t.expect_input(b"");
    assert_eq!(final_state(&mut m, t.id, p.reply), ReplyState::Sent);
    assert!(
        t.cwd.join("redrawn").exists(),
        "typed before the redraws ended"
    );
}

/// A spinner redrawn every 100 ms while the agent works, its composer recognised and
/// unchanged: the reply is typed while it still works and redraws (#106, R1 review).
#[test]
fn a_spinner_with_a_stable_composer_does_not_defer_delivery() {
    let mut e = env_with(|c| c.reply_settle = ms(300));
    let mut m = e.mobile();
    let t = e.open("claude");
    e.status(&t, AgentStatus::Working);
    t.show("claude-composer-working", true);
    e.wait_ready(&t, Ok(()));
    // The spinner: the first row, 100 ms apart, for 3 s.
    t.run(
        "( i=0; while [ $i -lt 30 ]; do printf '\\0337\\033[1;1H* Thinking %s\\0338' $i; \
         sleep 0.1; i=$((i+1)); done; : > redrawn ) &",
    );
    std::thread::sleep(ms(150));
    let p = queue(&mut m, &t, "now");
    assert_eq!(final_state(&mut m, t.id, p.reply), ReplyState::Sent);
    assert!(
        !t.cwd.join("redrawn").exists(),
        "typed only after the spinner stopped"
    );
    t.expect_input(&typed("now"));
}

/// The Daemon stops while replies wait: they are returned (`stopping`); after a restart the
/// queue is empty and their states unknown.
#[test]
fn stop_returns_queued_with_stopping() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.open("claude");
    busy(&mut e, &t);
    let a = queue(&mut m, &t, "a");
    let Env {
        h, srv, reapers, ..
    } = e;
    srv.shutdown();
    expect_states(&mut m, a.reply, &[returned(ReturnReason::Stopping)]);
    let srv = start(&h, |_| {});
    let mut m = Client::in_process(&srv, Role::Mobile);
    assert_eq!(status_of(&mut m, t.id, a.reply), ReplyState::Unknown);
    drop(srv);
    drop(reapers);
}

/// A queued reply's files stay out of the sweep while it waits, and go after its final
/// state (here a cancel) and the grace period.
#[test]
fn queued_reply_keeps_its_file_from_sweep() {
    let mut e = env_with(|c| {
        c.drop_sweep = ms(50);
        c.drop_max_age = Duration::from_secs(60);
        c.drop_grace = ms(500);
    });
    let mut m = e.mobile();
    let t = e.open("claude");
    busy(&mut e, &t);
    let path = drop_photo(&mut m, "wait.jpg");
    let p = send_files(&mut m, &t, "later", &[&path]);
    assert_eq!(admission(&mut m, &p), Ok(ReplyState::Queued));
    age(Path::new(&path), Duration::from_secs(120));
    std::thread::sleep(ms(400));
    assert!(Path::new(&path).exists(), "swept while queued");
    assert_eq!(
        cancel(&mut m, &t, p.reply),
        returned(ReturnReason::Cancelled)
    );
    let deadline = Instant::now() + T;
    while Path::new(&path).exists() {
        assert!(Instant::now() < deadline, "never swept after the cancel");
        std::thread::sleep(ms(20));
    }
    // Asked again after the sweep: its state, not a refusal for the missing file.
    let req = m.request_id();
    m.send(&submit_msg(&t, p.reply, "later", &[&path]), Some(req));
    assert_eq!(
        admission(
            &mut m,
            &Pending {
                req,
                terminal: t.id,
                reply: p.reply
            }
        ),
        Ok(returned(ReturnReason::Cancelled))
    );
}

/// `term.submit-state` goes to the Mobiles that see the Terminal, never to a Desktop.
#[test]
fn state_events_only_to_mobiles_that_see_it() {
    let mut e = env();
    let mut m = e.mobile();
    let mut other = e.mobile();
    let t = e.ready("claude");
    let p = send_submit(&mut e.desk, &t, "from the desk");
    assert_eq!(admission(&mut e.desk, &p), Ok(ReplyState::Queued));
    assert_eq!(final_state(&mut e.desk, t.id, p.reply), ReplyState::Sent);
    expect_states(&mut m, p.reply, &[ReplyState::Typing, ReplyState::Sent]);
    expect_states(&mut other, p.reply, &[ReplyState::Typing, ReplyState::Sent]);
    assert!(e
        .desk
        .try_msg(ms(200), |msg| matches!(
            msg,
            ServerMsg::TermSubmitState { .. }
        ))
        .is_none());
    // A shell Terminal is not a Mobile's: its status and cancel are refused to one.
    let cwd = e.h.project("shell");
    let shell = Uuid::new_v4();
    e.desk.open(shell, sh_spec(&cwd));
    let r = m.request(&ClientMsg::TermSubmitStatus {
        terminal: shell,
        replies: vec![p.reply],
    });
    assert!(r.unwrap_err().contains("forbidden"));
    let r = m.request(&ClientMsg::TermSubmitCancel {
        terminal: shell,
        reply: p.reply,
    });
    assert!(r.unwrap_err().contains("forbidden"));
}

/// Three replies: each its own paste and Enter, in order, each only once the agent took the
/// one before: seen in its composer after the paste, then gone. Here the agent draws each
/// reply only after its Enter, and redraws its empty composer first: a screen that changed
/// is no evidence, so the next reply waits for the reply to show and go.
#[test]
fn three_replies_in_order_each_after_the_agent_took_the_one_before() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    e.hold.at(Some(TestPoint::SubmitPaste));
    let ps: Vec<Pending> = ["one", "two", "three"]
        .iter()
        .map(|s| queue(&mut m, &t, s))
        .collect();
    e.hold.wait_held();
    e.hold.at(None);
    let mut want = Vec::new();
    for (p, text) in ps.iter().zip(["one", "two", "three"]) {
        expect_states(&mut m, p.reply, &[ReplyState::Typing, ReplyState::Sent]);
        want.extend(typed(text));
        t.expect_input(&want);
        // An unrelated redraw (the empty composer again, a footer): nothing follows.
        t.show(t.composer(), true);
        std::thread::sleep(ms(400));
        t.expect_input(&want);
        // The agent shows the reply in its composer: still nothing (not taken yet).
        t.draw_input(text, true);
        std::thread::sleep(ms(400));
        t.expect_input(&want);
        // Taken: the composer is empty again.
        t.draw_input("", true);
    }
    assert_eq!(e.srv.queued_replies(t.id), 0);
}

/// A one-character reply that is the prompt mark itself (Codex's `›`): an empty composer,
/// which shows the mark, is not the reply. It is taken once it showed and went.
#[test]
fn a_reply_that_is_the_prompt_mark() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("codex");
    let a = queue(&mut m, &t, "\u{203a}");
    expect_states(&mut m, a.reply, &[ReplyState::Typing, ReplyState::Sent]);
    let b = queue(&mut m, &t, "b");
    t.took("\u{203a}");
    expect_states(&mut m, b.reply, &[ReplyState::Typing, ReplyState::Sent]);
    let mut want = typed("\u{203a}");
    want.extend(typed("b"));
    t.expect_input(&want);
}

/// A second reply that shares a long prefix with the first: a composer that only ever
/// showed a draft of the first's text with more after it, then went empty, never showed
/// the first reply; the second stays queued until the first is seen taken.
#[test]
fn a_second_reply_sharing_a_long_prefix() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    let first = "please run the whole test suite now";
    let second = "please run the whole test suite now and report";
    let a = queue(&mut m, &t, first);
    expect_states(&mut m, a.reply, &[ReplyState::Typing, ReplyState::Sent]);
    let b = queue(&mut m, &t, second);
    // Only the longer draft that starts with it, then an empty composer: no evidence.
    t.draw_input(second, true);
    std::thread::sleep(ms(400));
    t.draw_input("", true);
    std::thread::sleep(ms(600));
    assert_eq!(status_of(&mut m, t.id, b.reply), ReplyState::Queued);
    t.expect_input(&typed(first));
    // The first shows and goes.
    t.draw_input(first, true);
    t.draw_input("", true);
    expect_states(&mut m, b.reply, &[ReplyState::Typing, ReplyState::Sent]);
    let mut want = typed(first);
    want.extend(typed(second));
    t.expect_input(&want);
}

/// Enter went before the agent drew the reply, and only an unrelated redraw follows: no
/// evidence the reply was taken, so the next one is never typed; the idle rule returns it.
#[test]
fn an_unrelated_redraw_after_enter_releases_nothing() {
    let mut e = env_with(|c| c.reply_idle = ms(900));
    let mut m = e.mobile();
    let t = e.ready("claude");
    let a = queue(&mut m, &t, "a");
    expect_states(&mut m, a.reply, &[ReplyState::Typing, ReplyState::Sent]);
    let b = queue(&mut m, &t, "b");
    for _ in 0..3 {
        t.show(t.composer(), true);
        std::thread::sleep(ms(200));
    }
    e.status(&t, AgentStatus::Finished);
    expect_states(&mut m, b.reply, &[returned(ReturnReason::NotReady)]);
    t.expect_input(&typed("a"));
}

/// The agent's fake stops minding SIGHUP (a Close or a Relaunch then ends it only with
/// its SIGKILL), so what was written before the hangup is read.
fn ignore_hup(t: &Term) {
    let reader: i32 = String::from_utf8(t.file("pids.log"))
        .unwrap()
        .lines()
        .nth(1)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    t.run(&format!(
        "trap '' HUP; kill {reader}; cat <&3 >> input.bin & echo $! >> pids.log"
    ));
}

/// As [`ignore_hup`], and the agent's fake notes each SIGHUP in `hupped`: the moment a
/// Close or a Relaunch signals it.
fn note_hup(t: &Term) {
    ignore_hup(t);
    t.run("trap ': > hupped' HUP");
}

/// A reply write held between its check and its syscall (inside the fence): a freeze, a
/// Close and a Relaunch each wait for it; the checked piece is written, then nothing more
/// (Enter is refused by the change): `unconfirmed`, the paste alone in the agent's input.
#[test]
fn a_checked_write_holds_off_freeze_close_and_relaunch() {
    for (what, waits) in [
        ("freeze", ms(400)),
        ("close", ms(400)),
        ("relaunch", ms(1500)),
    ] {
        let mut e = env();
        let mut m = e.mobile();
        let t = e.ready("claude");
        if what != "freeze" {
            note_hup(&t);
        }
        let hupped = t.cwd.join("hupped");
        let mut desk = Client::in_process(&e.srv, Role::Desktop);
        e.hold.at(Some(TestPoint::SubmitChecked));
        let a = queue(&mut m, &t, "a");
        e.hold.wait_held();
        let done = AtomicBool::new(false);
        std::thread::scope(|s| {
            let (srv, done, id) = (&e.srv, &done, t.id);
            s.spawn(move || {
                match what {
                    "freeze" => srv.set_reply_fence(true),
                    "close" => {
                        desk.request(&ClientMsg::TermClose { terminal: id })
                            .unwrap();
                    }
                    _ => {
                        let _ = desk.request(&ClientMsg::TermRelaunch {
                            terminal: id,
                            skip_permissions: Some(true),
                            startup_parameters: None,
                        });
                    }
                }
                done.store(true, Ordering::SeqCst);
            });
            std::thread::sleep(waits);
            // The transition itself waits: the fence is not set (freeze), the process not
            // signalled (Close, Relaunch).
            assert!(
                !done.load(Ordering::SeqCst),
                "{what} did not wait for the write"
            );
            assert!(!hupped.exists(), "{what} signalled before the write");
            assert_eq!(t.input(), b"", "{what}");
            e.hold.at(None);
            if what != "freeze" {
                let by = Instant::now() + T;
                while !hupped.exists() {
                    assert!(Instant::now() < by, "{what} never signalled");
                    std::thread::sleep(ms(10));
                }
            }
        });
        assert!(done.load(Ordering::SeqCst));
        expect_states(
            &mut m,
            a.reply,
            &[ReplyState::Typing, ReplyState::Unconfirmed],
        );
        t.expect_input(b"\x1b[200~a\x1b[201~");
        if what == "freeze" {
            e.srv.set_reply_fence(false);
        }
    }
}

/// A freeze or a Close that comes after a write's early lifecycle check, before its locks
/// and fences: the check under the fences sees it, and nothing is written.
#[test]
fn a_lifecycle_change_before_the_fence_refuses_the_write() {
    for what in ["freeze", "close"] {
        let mut e = env();
        let mut m = e.mobile();
        let t = e.ready("claude");
        e.hold.at(Some(TestPoint::SubmitLifeChecked));
        let a = queue(&mut m, &t, "a");
        e.hold.wait_held();
        match what {
            "freeze" => e.srv.set_reply_fence(true),
            _ => {
                e.desk
                    .request(&ClientMsg::TermClose { terminal: t.id })
                    .unwrap();
            }
        }
        e.hold.at(None);
        let want = match what {
            // Not written: back in the queue until the thaw.
            "freeze" => vec![ReplyState::Typing, ReplyState::Queued],
            _ => vec![ReplyState::Typing, returned(ReturnReason::Ended)],
        };
        for s in want {
            m.expect_msg("state", |msg| {
                matches!(msg, ServerMsg::TermSubmitState { reply, state, .. } if *reply == a.reply && *state == s)
            });
        }
        t.expect_input(b"");
        if what == "freeze" {
            e.srv.set_reply_fence(false);
            assert_eq!(final_state(&mut m, t.id, a.reply), ReplyState::Sent);
            t.expect_input(&typed("a"));
        }
    }
}

/// A frozen Daemon (an update) writes no reply byte: a reply held before its first check
/// goes back to the queue; a thaw resumes delivery.
#[test]
fn freeze_requeues_an_unwritten_reply_and_thaw_resumes() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    e.hold.at(Some(TestPoint::SubmitPaste));
    let a = queue(&mut m, &t, "a");
    e.hold.wait_held();
    e.srv.set_reply_fence(true);
    e.hold.at(None);
    std::thread::sleep(ms(400));
    assert_eq!(status_of(&mut m, t.id, a.reply), ReplyState::Queued);
    t.expect_input(b"");
    e.srv.set_reply_fence(false);
    assert_eq!(final_state(&mut m, t.id, a.reply), ReplyState::Sent);
    t.expect_input(&typed("a"));
}

/// The delivery is bound to the look it was started on until its first byte: a Relaunch
/// between the claim and the write puts the reply back (nothing is written into the new
/// run by the old run's attempt); it is typed into the new run once, and the next reply
/// waits for evidence from the new run.
#[test]
fn a_relaunch_between_claim_and_write_defers_the_reply() {
    let mut e = env_with(|c| c.reply_idle = ms(900));
    let mut m = e.mobile();
    let t = e.ready("claude");
    let before = e.run_of(&t);
    e.hold.at(Some(TestPoint::ReplyClaimed));
    let a = queue(&mut m, &t, "a");
    let b = queue(&mut m, &t, "b");
    e.hold.wait_held();
    let _ = fs::remove_file(t.cwd.join("started"));
    e.desk
        .request(&ClientMsg::TermRelaunch {
            terminal: t.id,
            skip_permissions: Some(true),
            startup_parameters: None,
        })
        .unwrap();
    let deadline = Instant::now() + T;
    while !t.cwd.join("started").exists() || e.run_of(&t) == before {
        assert!(Instant::now() < deadline, "not relaunched");
        std::thread::sleep(ms(20));
    }
    t.show(t.composer(), true);
    e.wait_ready(&t, Ok(()));
    e.hold.at(None);
    // Started on the old run, refused by the new one before the handoff: silent, then
    // typed into the new run.
    expect_states(&mut m, a.reply, &[ReplyState::Typing, ReplyState::Sent]);
    t.expect_input(&typed("a"));
    // The new run never showed `a` taken: `b` waits, and is returned by the idle rule.
    e.status(&t, AgentStatus::Finished);
    expect_states(&mut m, b.reply, &[returned(ReturnReason::NotReady)]);
    t.expect_input(&typed("a"));
}

/// A redraw, or input from a Desktop, between the claim and the first paste: nothing is
/// written, the reply goes back to the head, and is typed once on a screen it was started
/// on.
#[test]
fn a_redraw_or_input_before_the_first_paste_defers_the_reply() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    e.hold.at(Some(TestPoint::ReplyClaimed));
    let a = queue(&mut m, &t, "a");
    e.hold.wait_held();
    // The composer changes and changes back (a redraw elsewhere would not count).
    t.draw_input("draft", true);
    t.show(t.composer(), true);
    std::thread::sleep(ms(200));
    e.hold.at(None);
    let deferred = [
        ReplyState::Typing,
        ReplyState::Queued,
        ReplyState::Typing,
        ReplyState::Sent,
    ];
    expect_states(&mut m, a.reply, &deferred);
    t.expect_input(&typed("a"));

    let t = e.ready("codex");
    e.hold.at(Some(TestPoint::ReplyClaimed));
    let b = queue(&mut m, &t, "b");
    e.hold.wait_held();
    e.desk
        .request(&ClientMsg::TermInput {
            handled_completion_id: None,
            terminal: t.id,
            data: "x".into(),
        })
        .unwrap();
    let deadline = Instant::now() + T;
    while t.input() != b"x" {
        assert!(Instant::now() < deadline, "the Desktop's key never arrived");
        std::thread::sleep(ms(20));
    }
    e.hold.at(None);
    expect_states(&mut m, b.reply, &deferred);
    let mut want = b"x".to_vec();
    want.extend(typed("b"));
    t.expect_input(&want);
}

/// A Permission Prompt on the screen only (no hook, no status), drawn and gone again
/// before the reply worker looks: the reply waiting is returned (the prompt epoch).
#[test]
fn a_brief_screen_only_prompt_returns_the_reply() {
    let mut e = env();
    let mut m = e.mobile();
    for agent in ["claude", "codex"] {
        let t = e.open(agent);
        busy(&mut e, &t);
        let a = queue(&mut m, &t, "a");
        std::thread::sleep(ms(300));
        let prompt = match agent {
            "codex" => "codex-exec-100x30",
            _ => "claude-bash-100x30",
        };
        // Gone again 50 ms later: the screen cleared and the busy screen drawn.
        t.run(&format!(
            "cat '{}'; sleep 0.05; printf '\\033[2J\\033[H'; cat '{}'",
            fixture(prompt).display(),
            fixture(&format!("{agent}-busy-unrecognised")).display()
        ));
        expect_states(&mut m, a.reply, &[returned(ReturnReason::NeedsYou)]);
        t.show(t.composer(), true);
        std::thread::sleep(ms(400));
        t.expect_input(b"");
    }
}

/// A needs-you that lands between the admission's checks and the reply's queueing, and is
/// over before the reply worker looks: the reply is returned all the same.
#[test]
fn needs_you_between_admission_check_and_queue_returns_it() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.open("claude");
    busy(&mut e, &t);
    e.hold.at(Some(TestPoint::ReplyChecked));
    let p = send_submit(&mut m, &t, "a");
    e.hold.wait_held();
    e.status(&t, AgentStatus::NeedsYou);
    e.status(&t, AgentStatus::Working);
    e.hold.at(None);
    assert_eq!(admission(&mut m, &p), Ok(ReplyState::Queued));
    expect_states(&mut m, p.reply, &[returned(ReturnReason::NeedsYou)]);
    t.show(t.composer(), true);
    std::thread::sleep(ms(400));
    t.expect_input(b"");
}

/// A needs-you that comes and goes between the reply's claim and its first write: the
/// write sees the prompt epoch moved since the admission, and the reply is returned.
#[test]
fn needs_you_between_claim_and_first_write_returns_it() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    e.hold.at(Some(TestPoint::ReplyClaimed));
    let a = queue(&mut m, &t, "a");
    e.hold.wait_held();
    e.status(&t, AgentStatus::NeedsYou);
    e.status(&t, AgentStatus::Working);
    e.wait_ready(&t, Ok(()));
    e.hold.at(None);
    expect_states(
        &mut m,
        a.reply,
        &[ReplyState::Typing, returned(ReturnReason::NeedsYou)],
    );
    t.expect_input(b"");
}

/// A `term.submit` without a request id is never queued: nothing could answer it.
#[test]
fn submit_without_a_request_id_is_not_queued() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    let reply = Uuid::new_v4();
    m.send(&submit_msg(&t, reply, "lost", &[]), None);
    std::thread::sleep(ms(400));
    assert_eq!(status_of(&mut m, t.id, reply), ReplyState::Unknown);
    assert_eq!(e.srv.queued_replies(t.id), 0);
    t.expect_input(b"");
}

/// Q3 at the write: a Relaunch that fails while the old run lives (its worker could not
/// start) leaves the reply to the old run, typed into it once.
#[test]
fn a_relaunch_aborted_with_the_old_run_alive_types_into_it() {
    let fail = Arc::new(AtomicBool::new(false));
    let f = fail.clone();
    let mut e = env_with(move |c| {
        let prev = c.test_hook.take().unwrap();
        c.test_hook = Some(TestHook(Arc::new(move |t, p| {
            (p == TestPoint::StartWorker && f.load(Ordering::SeqCst)) || (prev.0)(t, p)
        })));
    });
    let mut m = e.mobile();
    let t = e.open("claude");
    busy(&mut e, &t);
    let before = e.run_of(&t);
    let a = queue(&mut m, &t, "old run");
    fail.store(true, Ordering::SeqCst);
    let r = e.desk.request(&ClientMsg::TermRelaunch {
        terminal: t.id,
        skip_permissions: Some(true),
        startup_parameters: None,
    });
    fail.store(false, Ordering::SeqCst);
    assert!(r.is_err(), "{r:?}");
    assert_eq!(status_of(&mut m, t.id, a.reply), ReplyState::Queued);
    t.show(t.composer(), true);
    expect_states(&mut m, a.reply, &[ReplyState::Typing, ReplyState::Sent]);
    t.expect_input(&typed("old run"));
    assert_eq!(e.run_of(&t), before, "the old run typed into");
}

/// Q3 at the write: a Relaunch whose replacement runs but whose save failed: the
/// replacement is listed and gets the reply, typed into it once.
#[test]
fn a_relaunch_whose_save_failed_types_into_the_replacement() {
    let fail = Arc::new(AtomicBool::new(false));
    let f = fail.clone();
    let mut e = env_with(move |c| {
        let prev = c.test_hook.take().unwrap();
        c.test_hook = Some(TestHook(Arc::new(move |t, p| {
            if matches!(p, TestPoint::Waited { .. }) && f.load(Ordering::SeqCst) {
                // The old run is gone: the saves from here on fail, the replacement's too.
                FAIL_SYNC.store(true, Ordering::SeqCst);
            }
            if p == TestPoint::StateDirectorySync && FAIL_SYNC.load(Ordering::SeqCst) {
                return true;
            }
            (prev.0)(t, p)
        })));
    });
    static FAIL_SYNC: AtomicBool = AtomicBool::new(false);
    let mut m = e.mobile();
    let t = e.open("claude");
    busy(&mut e, &t);
    let before = e.run_of(&t);
    let a = queue(&mut m, &t, "new run");
    let _ = fs::remove_file(t.cwd.join("started"));
    fail.store(true, Ordering::SeqCst);
    let r = e.desk.request(&ClientMsg::TermRelaunch {
        terminal: t.id,
        skip_permissions: Some(true),
        startup_parameters: None,
    });
    fail.store(false, Ordering::SeqCst);
    FAIL_SYNC.store(false, Ordering::SeqCst);
    assert!(
        r.as_ref().is_err_and(|e| e.starts_with("relaunched")),
        "{r:?}"
    );
    let deadline = Instant::now() + T;
    while !t.cwd.join("started").exists() || e.run_of(&t) == before {
        assert!(Instant::now() < deadline, "not relaunched");
        std::thread::sleep(ms(20));
    }
    assert_eq!(status_of(&mut m, t.id, a.reply), ReplyState::Queued);
    t.show(t.composer(), true);
    expect_states(&mut m, a.reply, &[ReplyState::Typing, ReplyState::Sent]);
    t.expect_input(&typed("new run"));
}

/// A screen-only Permission Prompt that comes and goes while the first admission to a
/// Terminal is between its checks and its queueing: the screen is watched from before the
/// checks, so the reply is returned (`needs-you`).
#[test]
fn a_screen_only_prompt_during_the_first_admission_returns_the_reply() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.open("claude");
    busy(&mut e, &t);
    e.hold.at(Some(TestPoint::ReplyChecked));
    let p = send_submit(&mut m, &t, "a");
    e.hold.wait_held();
    t.run(&format!(
        "cat '{}'; sleep 0.05; printf '\\033[2J\\033[H'; cat '{}'",
        fixture("claude-bash-100x30").display(),
        fixture("claude-busy-unrecognised").display()
    ));
    e.hold.at(None);
    assert_eq!(admission(&mut m, &p), Ok(ReplyState::Queued));
    expect_states(&mut m, p.reply, &[returned(ReturnReason::NeedsYou)]);
    t.show(t.composer(), true);
    std::thread::sleep(ms(400));
    t.expect_input(b"");
}

/// The composer shows the reply and is empty again 20 ms later, between two looks of the
/// reply worker: the screen saw it, and the next reply goes.
#[test]
fn a_paste_shown_only_between_looks_releases_the_next() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    let a = queue(&mut m, &t, "first");
    expect_states(&mut m, a.reply, &[ReplyState::Typing, ReplyState::Sent]);
    let b = queue(&mut m, &t, "second");
    let (shown, empty) = (t.cwd.join("shown.raw"), t.cwd.join("empty.raw"));
    fs::write(&shown, screen("claude", "first", false)).unwrap();
    fs::write(&empty, screen("claude", "", false)).unwrap();
    t.run(&format!(
        "cat '{}'; sleep 0.02; cat '{}'",
        shown.display(),
        empty.display()
    ));
    expect_states(&mut m, b.reply, &[ReplyState::Typing, ReplyState::Sent]);
    let mut want = typed("first");
    want.extend(typed("second"));
    t.expect_input(&want);
}

/// A reply the composer only ever shows clipped: the reply behind it is returned by the
/// idle rule, and the guard with it; a fresh reply into an empty composer is typed, a
/// fresh reply onto a leftover paste is not.
#[test]
fn a_reply_shown_only_clipped_delays_only_the_replies_behind_it() {
    let mut e = env_with(|c| c.reply_idle = ms(900));
    let mut m = e.mobile();
    let t = e.ready("claude");
    e.status(&t, AgentStatus::Finished);
    let long = "a reply far too long for the composer to show whole";
    let a = queue(&mut m, &t, long);
    expect_states(&mut m, a.reply, &[ReplyState::Typing, ReplyState::Sent]);
    let b = queue(&mut m, &t, "b");
    t.draw_input("a reply far too long for the…", true);
    t.draw_input("", true);
    expect_states(&mut m, b.reply, &[returned(ReturnReason::NotReady)]);
    // Fresh: typed into the empty composer without another idle wait.
    let t0 = Instant::now();
    let c = queue(&mut m, &t, "c");
    expect_states(&mut m, c.reply, &[ReplyState::Typing, ReplyState::Sent]);
    assert!(t0.elapsed() < ms(800), "waited {:?}", t0.elapsed());
    // That one never shows either; a paste is left in the composer.
    let d = queue(&mut m, &t, "d");
    t.draw_input("[Pasted text #1 +3 lines]", true);
    expect_states(&mut m, d.reply, &[returned(ReturnReason::NotReady)]);
    let f = queue(&mut m, &t, "f");
    expect_states(&mut m, f.reply, &[returned(ReturnReason::NotReady)]);
    let mut want = typed(long);
    want.extend(typed("c"));
    t.expect_input(&want);
    t.draw_input("", true);
    let g = queue(&mut m, &t, "g");
    expect_states(&mut m, g.reply, &[ReplyState::Typing, ReplyState::Sent]);
}

/// A spinner redrawn between the claim and the first paste changes nothing the reply
/// depends on: the reply is typed at once, not put back.
#[test]
fn a_spinner_between_claim_and_first_paste_does_not_defer() {
    let mut e = env();
    let mut m = e.mobile();
    let t = e.ready("claude");
    e.hold.at(Some(TestPoint::ReplyClaimed));
    let a = queue(&mut m, &t, "a");
    e.hold.wait_held();
    t.run("printf '\\0337\\033[1;1H* Thinking 1\\0338'");
    std::thread::sleep(ms(100));
    e.hold.at(None);
    expect_states(&mut m, a.reply, &[ReplyState::Typing, ReplyState::Sent]);
    t.expect_input(&typed("a"));
}
