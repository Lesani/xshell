#![cfg(unix)]
//! Rights per Terminal (ADR-0023): Links, Answer prompts, Control and requests, kept in the
//! Terminals' records, changed by a person at a Desktop (`term.rights`) and by the agent
//! surface (`agent.op`). In process, with fake agents; never the user's Daemon.

mod common;

use common::*;
use serde_json::{json, Value};
use std::path::PathBuf;
use uuid::Uuid;
use xshell_core::launch::LaunchSpec;
use xshell_core::terminal::state::{save_atomic, PersistedTerminal};
use xshell_protocol::agent_control::{
    Grantor, InboundLink, Link, RightsChange, TerminalRef, TerminalRights,
};
use xshell_protocol::msg::{ClientMsg, TerminalInfo};
use xshelld::server::{ExitReason, Role, ServerHandle};

struct Env {
    desk: Client,
    srv: ServerHandle,
    cwd: PathBuf,
    _reaper: FakeReaper,
    h: TestHome,
}

fn env_in(h: TestHome) -> Env {
    let cwd = h.project("app");
    let fake = Fake::in_dir(&cwd);
    let srv = start(&h, |_| {});
    Env {
        desk: Client::in_process(&srv, Role::Desktop),
        srv,
        _reaper: FakeReaper(fake.pids_log.clone()),
        cwd,
        h,
    }
}

fn env() -> Env {
    env_in(TestHome::new())
}

fn local(t: Uuid) -> TerminalRef {
    TerminalRef::local(t)
}

impl Env {
    fn claude(&mut self) -> Uuid {
        let t = Uuid::new_v4();
        self.desk.open(t, claude_spec(&self.cwd, None));
        t
    }

    /// A Claude Terminal on a session of its own with history (one a Relaunch resumes).
    fn claude_session(&mut self) -> Uuid {
        let sid = Uuid::new_v4().to_string();
        claude_history(&self.h, &self.cwd, &sid);
        let t = Uuid::new_v4();
        self.desk.open(t, claude_spec(&self.cwd, Some(&sid)));
        t
    }

    fn shell(&mut self) -> Uuid {
        let t = Uuid::new_v4();
        self.desk.open(t, sh_spec(&self.cwd));
        t
    }

    fn rights(&mut self, terminal: Uuid, change: RightsChange) -> Result<TerminalRights, String> {
        self.desk
            .request(&ClientMsg::TermRights { terminal, change })
            .map(|v| serde_json::from_value(v).unwrap())
    }

    fn link(&mut self, holder: Uuid, target: Uuid, answer: bool) -> Result<TerminalRights, String> {
        self.rights(
            holder,
            RightsChange::LinkAdd {
                target: local(target),
                answer_prompts: answer,
            },
        )
    }

    /// The listed rights of `t` once a fresh connection's list shows `pred` true for them
    /// (an answer comes after its broadcast, so the first list is usually it).
    fn listed(&mut self, t: Uuid, pred: impl Fn(&TerminalRights) -> bool) -> TerminalRights {
        let deadline = std::time::Instant::now() + T;
        loop {
            let mut c = Client::in_process_raw(&self.srv, Role::Desktop);
            let (_, list) = c.hello(range(1, 1));
            let r = list
                .iter()
                .find(|i| i.terminal == t)
                .map(|i: &TerminalInfo| i.rights.clone().unwrap_or_default());
            match r {
                Some(r) if pred(&r) => return r,
                r => assert!(
                    std::time::Instant::now() < deadline,
                    "rights of {t} never matched: {r:?}"
                ),
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn state_rights(&self, t: Uuid) -> Value {
        self.h.state_json()["terminals"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["terminal"] == json!(t))
            .map(|e| e.get("rights").cloned().unwrap_or(Value::Null))
            .unwrap_or(Value::Null)
    }
}

fn code(e: &str) -> &str {
    e.split(": ").next().unwrap()
}

#[test]
fn a_desktop_link_is_kept_on_both_ends_and_saved() {
    let mut e = env();
    let (a, b) = (e.claude(), e.claude());
    let r = e.link(a, b, true).unwrap();
    assert_eq!(r.links.len(), 1);
    assert_eq!(r.links[0].target, local(b));
    assert!(r.links[0].answer_prompts);
    assert_eq!(r.links[0].by, Grantor::Desktop);
    let rb = e.listed(b, |r| !r.inbound.is_empty());
    assert_eq!(rb.inbound[0].holder, local(a));
    assert!(rb.inbound[0].answer_prompts);
    // The list shows it, and the state file has it before the answer.
    let ra = e.listed(a, |r| !r.links.is_empty());
    assert_eq!(ra, r);
    assert_eq!(
        e.state_rights(a)["links"][0]["target"]["terminal"],
        json!(b)
    );
    assert_eq!(
        e.state_rights(b)["inbound"][0]["holder"]["terminal"],
        json!(a)
    );

    // Answer prompts is changed on both ends; a second Link is refused.
    assert_eq!(code(&e.link(a, b, false).unwrap_err()), "already_held");
    let r = e
        .rights(
            a,
            RightsChange::LinkSetAnswer {
                target: local(b),
                answer_prompts: false,
            },
        )
        .unwrap();
    assert!(!r.links[0].answer_prompts);
    assert!(!e.listed(b, |r| !r.inbound[0].answer_prompts).inbound[0].answer_prompts);

    // Removed on both ends.
    e.rights(a, RightsChange::LinkRemove { target: local(b) })
        .unwrap();
    assert!(e.listed(b, |r| r.is_empty()).is_empty());
    assert!(e.listed(a, |r| r.is_empty()).is_empty());
    assert_eq!(e.state_rights(a), Value::Null);
    assert_eq!(
        code(
            &e.rights(a, RightsChange::LinkRemove { target: local(b) })
                .unwrap_err()
        ),
        "not_found"
    );
}

#[test]
fn only_agent_terminals_hold_rights() {
    let mut e = env();
    let (a, s) = (e.claude(), e.shell());
    assert_eq!(code(&e.link(a, s, false).unwrap_err()), "not_agent");
    assert_eq!(code(&e.link(s, a, false).unwrap_err()), "not_agent");
    assert_eq!(code(&e.link(a, a, false).unwrap_err()), "self_target");
    assert_eq!(
        code(&e.rights(s, RightsChange::Control { on: true }).unwrap_err()),
        "not_agent"
    );
    assert_eq!(
        code(&e.link(a, Uuid::new_v4(), false).unwrap_err()),
        "unknown_terminal"
    );
    let remote = TerminalRef {
        host: Some("k".into()),
        terminal: Uuid::new_v4(),
    };
    // Slice 5: on the holder's Host a Link to another Host's Terminal is a display copy
    // only (the target's Host keeps the record that authorizes); no inbound record here.
    let r = e
        .rights(
            a,
            RightsChange::LinkAdd {
                target: remote.clone(),
                answer_prompts: false,
            },
        )
        .unwrap();
    assert_eq!(r.links[0].target, remote);
    let r = e
        .rights(a, RightsChange::LinkRemove { target: remote })
        .unwrap();
    assert!(r.links.is_empty());
    let r = e.rights(a, RightsChange::Control { on: true }).unwrap();
    assert!(r.control);
    assert!(e.listed(a, |r| r.control).control);
    assert!(
        !e.rights(a, RightsChange::Control { on: false })
            .unwrap()
            .control
    );
    assert_eq!(
        code(
            &e.rights(
                a,
                RightsChange::Grant {
                    request: Uuid::new_v4(),
                    target: None,
                    answer_prompts: false,
                }
            )
            .unwrap_err()
        ),
        "not_found"
    );
}

#[test]
fn closing_either_end_ends_the_link() {
    let mut e = env();
    let (a, b, c) = (e.claude(), e.claude(), e.claude());
    e.link(a, b, true).unwrap();
    e.link(c, a, false).unwrap();
    e.rights(a, RightsChange::Control { on: true }).unwrap();
    // The target closes: the holder's Link goes in the same save.
    e.desk
        .request(&ClientMsg::TermClose { terminal: b })
        .unwrap();
    let ra = e.listed(a, |r| r.links.is_empty());
    assert!(ra.control && ra.inbound.len() == 1, "{ra:?}");
    assert_eq!(e.state_rights(a)["links"], Value::Null);
    // The holder closes: the target's inbound record goes.
    e.desk
        .request(&ClientMsg::TermClose { terminal: c })
        .unwrap();
    let ra = e.listed(a, |r| r.inbound.is_empty());
    assert!(ra.links.is_empty() && ra.control);
    // A Terminal being closed cannot be linked.
    e.desk
        .request(&ClientMsg::TermClose { terminal: a })
        .unwrap();
    let d = e.claude();
    let err = e.link(d, a, false);
    assert!(err.is_err(), "{err:?}");
}

#[test]
fn a_save_that_fails_changes_no_rights() {
    let mut e = env();
    let (a, b) = (e.claude(), e.claude());
    let tmp = e.h.paths().state.with_file_name("terminals.json.tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let err = e.link(a, b, true).unwrap_err();
    assert_eq!(code(&err), "save_failed", "{err}");
    std::fs::remove_dir(&tmp).unwrap();
    assert!(e.listed(a, |_| true).is_empty());
    assert!(e.listed(b, |_| true).is_empty());
    // The close's own save fails: the Link stays on both ends.
    e.link(a, b, true).unwrap();
    std::fs::create_dir_all(&tmp).unwrap();
    assert!(e
        .desk
        .request(&ClientMsg::TermClose { terminal: b })
        .is_err());
    std::fs::remove_dir(&tmp).unwrap();
    assert_eq!(e.listed(a, |_| true).links.len(), 1);
    assert_eq!(e.listed(b, |_| true).inbound.len(), 1);
}

#[test]
fn rights_survive_relaunch_and_restart() {
    let mut e = env();
    let (a, b) = (e.claude(), e.claude_session());
    e.link(a, b, true).unwrap();
    e.rights(b, RightsChange::Control { on: true }).unwrap();
    e.desk
        .request(&ClientMsg::TermRelaunch {
            terminal: b,
            skip_permissions: Some(true),
            startup_parameters: None,
        })
        .map(|v| assert_eq!(v["relaunched"], json!(true)))
        .unwrap();
    let rb = e.listed(b, |r| r.control);
    assert_eq!(rb.inbound.len(), 1);
    let before = (e.listed(a, |_| true), rb);

    let Env { desk, srv, h, .. } = e;
    drop(desk);
    {
        let mut c = Client::in_process(&srv, Role::Desktop);
        c.request(&ClientMsg::DaemonUpgrade).unwrap();
    }
    assert_eq!(srv.wait(), ExitReason::Upgrade);
    let mut e = env_in(h);
    assert_eq!(e.listed(a, |r| !r.links.is_empty()), before.0);
    assert_eq!(e.listed(b, |r| r.control), before.1);
}

fn persisted(t: Uuid, spec: LaunchSpec, rights: TerminalRights) -> PersistedTerminal {
    PersistedTerminal {
        terminal: t,
        spec,
        meta: Default::default(),
        cols: 80,
        rows: 24,
        created_at_ms: 1,
        leader: None,
        prompt_id_floor: None,
        closing: false,
        rights,
    }
}

/// A restore keeps a Link only when both of its records came back, and a shell keeps none.
#[test]
fn a_restore_drops_links_missing_an_end() {
    let h = TestHome::new();
    let cwd = h.project("app");
    Fake::in_dir(&cwd);
    let (a, b, gone, s) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let link = |t: Uuid| Link {
        target: local(t),
        answer_prompts: false,
        by: Grantor::Desktop,
        at_ms: 1,
    };
    let inbound = |t: Uuid, answer: bool| InboundLink {
        holder: local(t),
        answer_prompts: answer,
        by: Grantor::Desktop,
        at_ms: 1,
        rev: 0,
        write: None,
        control: None,
    };
    save_atomic(
        &h.paths().state,
        &[
            // a → b on both ends (b's record says Answer prompts: it decides);
            // a → gone, whose Terminal is not there.
            persisted(
                a,
                claude_spec(&cwd, None),
                TerminalRights {
                    links: vec![link(b), link(gone)],
                    ..Default::default()
                },
            ),
            // b also names an inbound Link from s, which holds none (a shell).
            persisted(
                b,
                claude_spec(&cwd, None),
                TerminalRights {
                    inbound: vec![inbound(a, true), inbound(s, false)],
                    ..Default::default()
                },
            ),
            persisted(
                s,
                sh_spec(&cwd),
                TerminalRights {
                    control: true,
                    links: vec![link(b)],
                    ..Default::default()
                },
            ),
        ],
    )
    .unwrap();
    let mut e = env_in(h);
    let ra = e.listed(a, |r| r.links.len() == 1);
    assert_eq!(ra.links[0].target, local(b));
    assert!(ra.links[0].answer_prompts, "the target's record decides");
    let rb = e.listed(b, |r| r.inbound.len() == 1);
    assert_eq!(rb.inbound[0].holder, local(a));
    assert!(e.listed(s, |_| true).is_empty());
    assert_eq!(e.state_rights(s), Value::Null);
    assert_eq!(e.state_rights(a)["links"].as_array().unwrap().len(), 1);
}

/// A restore keeps the record's request history within its bound, and a request that waited
/// past its time while the Daemon was down comes back ended (`expired`).
#[test]
fn a_restore_ends_overdue_requests_and_bounds_the_history() {
    use xshell_protocol::agent_control::{
        AnsweredRequest, RequestState, RequestedRight, RightRequest, ANSWERED_TTL_MS,
        REQUEST_TTL_MS,
    };
    let h = TestHome::new();
    let cwd = h.project("app");
    Fake::in_dir(&cwd);
    let a = Uuid::new_v4();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let (overdue, waiting, old, fresh) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let pending = |id, at_ms| RightRequest {
        id,
        right: RequestedRight::Control,
        reason: None,
        at_ms,
    };
    let answered = |id, answered_at_ms| AnsweredRequest {
        id,
        right: RequestedRight::Control,
        state: RequestState::Declined,
        at_ms: 1,
        answered_at_ms,
        outcome: None,
    };
    save_atomic(
        &h.paths().state,
        &[persisted(
            a,
            claude_spec(&cwd, None),
            TerminalRights {
                requests: vec![
                    pending(overdue, now - REQUEST_TTL_MS - 1000),
                    pending(waiting, now - 1000),
                ],
                answered: vec![
                    answered(old, now - ANSWERED_TTL_MS - 1000),
                    answered(fresh, now - 2000),
                ],
                ..Default::default()
            },
        )],
    )
    .unwrap();
    let mut e = env_in(h);
    let r = e.listed(a, |r| r.requests.len() == 1);
    assert_eq!(r.requests[0].id, waiting);
    let ended: Vec<_> = r.answered.iter().map(|x| (x.id, x.state)).collect();
    assert_eq!(
        ended,
        vec![
            (fresh, RequestState::Declined),
            (overdue, RequestState::Expired)
        ]
    );
    // Saved so.
    let saved = e.state_rights(a);
    assert_eq!(saved["requests"].as_array().unwrap().len(), 1);
    assert_eq!(saved["answered"].as_array().unwrap().len(), 2);
    assert_eq!(saved["answered"][1]["state"], json!("expired"));
}

// ── The agent surface: its connection and its caller (B1, B2) ─────────────

use xshell_protocol::agent_control::{AgentOp, CallerClaim};
use xshell_protocol::msg::{Hello, ServerMsg};

/// A client of the agent surface over `c`: its hello lists `agent.surface`.
fn surface_hello(c: &mut Client) {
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
}

fn surface(srv: &ServerHandle) -> Client {
    let mut c = Client::in_process_raw(srv, Role::Desktop);
    surface_hello(&mut c);
    c
}

/// A surface connection as if from process `pid`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn surface_from(srv: &ServerHandle, pid: u32) -> Client {
    let mut c = Client::over(srv.connect_in_process_from(Role::Desktop, pid).unwrap());
    surface_hello(&mut c);
    c
}

fn op(c: &mut Client, caller: Option<CallerClaim>, op: AgentOp) -> Result<Value, String> {
    c.request(&ClientMsg::AgentOp { caller, op })
}

/// The `XSHELL_TERMINAL_ID` and `XSHELL_TERMINAL_KEY` every fake agent started in `cwd`
/// saw, as claims, oldest first.
fn claims(cwd: &std::path::Path, n: usize) -> Vec<CallerClaim> {
    let f = cwd.join("ids.log");
    let deadline = std::time::Instant::now() + T;
    loop {
        let s = std::fs::read_to_string(&f).unwrap_or_default();
        let v: Vec<CallerClaim> = s
            .lines()
            .filter_map(|l| {
                let (id, key) = l.split_once(' ')?;
                let (t, run) = id.split_once('.')?;
                Some(CallerClaim {
                    terminal: t.parse().ok()?,
                    run: run.parse().ok()?,
                    key: key.to_string(),
                })
            })
            .collect();
        if v.len() >= n {
            return v;
        }
        assert!(std::time::Instant::now() < deadline, "ids.log: {s:?}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

const SAY_IDS: &str =
    "printf '%s %s\\n' \"$XSHELL_TERMINAL_ID\" \"$XSHELL_TERMINAL_KEY\" >> ids.log\n";

/// The byte stream of the surface over the real socket: the Daemon's hello, the client's
/// hello with `agent.surface`, one `agent.op` and its `res`, and nothing else: no
/// `terminals` list, no broadcast, and no other message is served.
#[test]
fn the_surface_handshake_carries_agent_op_only() {
    let mut e = env();
    let a = e.claude();
    let mut c = Client::connect(&e.srv.socket);
    surface_hello(&mut c);
    let who = op(&mut c, None, AgentOp::Whoami).unwrap();
    assert_eq!(who["kind"], json!("user"));
    assert_eq!(who["agentTerminal"], json!(false));
    assert!(who["hostName"].as_str().is_some_and(|n| !n.is_empty()));
    // A change on the Host is not broadcast to it.
    let b = e.claude_session();
    e.link(a, b, false).unwrap();
    let open = c.request(&open_msg(Uuid::new_v4(), sh_spec(&e.cwd)));
    assert!(open.unwrap_err().starts_with("unsupported: "));
    assert!(c
        .try_msg(std::time::Duration::from_millis(300), |m| !matches!(
            m,
            ServerMsg::Res(_)
        ))
        .is_none());
    // Byte for byte: the hello, then the two answers, nothing between.
    let kinds: Vec<String> = c
        .summary()
        .iter()
        .map(|s| s.split(['(', ' ']).next().unwrap().to_string())
        .collect();
    assert_eq!(kinds, ["Hello", "Res", "Res"], "{:?}", c.summary());
    // `agent.op` on a Desktop's own connection is refused.
    let err = e
        .desk
        .request(&ClientMsg::AgentOp {
            caller: None,
            op: AgentOp::Whoami,
        })
        .unwrap_err();
    assert!(err.starts_with("unsupported: "), "{err}");
}

/// A Mobile and the SSH bridge (any `xshelld` peer that is not `ctl` or `mcp`) are not
/// this Host's own.
#[test]
fn the_surface_is_local_only() {
    let e = env();
    let mut m = Client::in_process_raw(&e.srv, Role::Mobile);
    surface_hello(&mut m);
    let err = op(&mut m, None, AgentOp::Whoami).unwrap_err();
    assert!(err.starts_with("not_local: "), "{err}");
    let mut b = Client::over(e.srv.connect_bridged_for_test().unwrap());
    surface_hello(&mut b);
    let err = op(&mut b, None, AgentOp::Whoami).unwrap_err();
    assert!(err.starts_with("not_local: "), "{err}");
}

#[test]
fn a_claim_names_the_caller_only_with_its_key_and_run() {
    let mut e = env();
    std::fs::write(e.cwd.join("agent.sh"), SAY_IDS).unwrap();
    let a = e.claude_session();
    let s = {
        let t = Uuid::new_v4();
        e.desk.open(
            t,
            common::raw_spec(
                &e.cwd,
                &e.h.script(
                    "sh-ids",
                    &format!("cd '{}'\n{SAY_IDS}exec sleep 1000", e.cwd.display()),
                ),
            ),
        );
        t
    };
    let ids = claims(&e.cwd, 2);
    let ca = ids.iter().find(|c| c.terminal == a).unwrap().clone();
    let cs = ids.iter().find(|c| c.terminal == s).unwrap().clone();
    assert_eq!(ca.key.len(), 64);
    assert_ne!(ca.key, cs.key);
    let mut c = surface(&e.srv);
    let who = op(&mut c, Some(ca.clone()), AgentOp::Whoami).unwrap();
    assert_eq!(who["kind"], json!("terminal"));
    assert_eq!(who["terminal"], json!(a));
    assert_eq!(who["run"], json!(ca.run));
    assert_eq!(who["agent"], json!("claude"));
    assert_eq!(who["agentTerminal"], json!(true));
    // A shell has an identity too, and runs no agent.
    let who = op(&mut c, Some(cs.clone()), AgentOp::Whoami).unwrap();
    assert_eq!(who["terminal"], json!(s));
    assert_eq!(who["agentTerminal"], json!(false));

    let refused = |c: &mut Client, claim: CallerClaim| {
        let e = op(c, Some(claim), AgentOp::Whoami).unwrap_err();
        e.split(':').next().unwrap().to_string()
    };
    let mut bad = ca.clone();
    bad.key = cs.key.clone();
    assert_eq!(refused(&mut c, bad), "caller_unverified");
    let mut bad = ca.clone();
    bad.run += 1000;
    assert_eq!(refused(&mut c, bad), "caller_stale_run");
    let mut bad = ca.clone();
    bad.terminal = Uuid::new_v4();
    assert_eq!(refused(&mut c, bad), "caller_unknown");

    // After a Relaunch the old run's claim is stale; the new run has a new key.
    e.desk
        .request(&ClientMsg::TermRelaunch {
            terminal: a,
            skip_permissions: Some(true),
            startup_parameters: None,
        })
        .map(|v| assert_eq!(v["relaunched"], json!(true)))
        .unwrap();
    assert_eq!(refused(&mut c, ca.clone()), "caller_stale_run");
    let next = claims(&e.cwd, 3)
        .into_iter()
        .rfind(|x| x.terminal == a)
        .unwrap();
    assert_ne!(next.key, ca.key);
    assert_eq!(
        op(&mut c, Some(next), AgentOp::Whoami).unwrap()["terminal"],
        json!(a)
    );
}

/// The process decides: a caller found in a Terminal is that Terminal, whatever it claims
/// (Linux reads the process's session; macOS has only the key).
#[cfg(target_os = "linux")]
#[test]
fn an_observed_caller_is_its_terminal_whatever_it_claims() {
    let mut e = env();
    std::fs::write(e.cwd.join("agent.sh"), SAY_IDS).unwrap();
    let (a, b) = (e.claude(), e.claude());
    let ids = claims(&e.cwd, 2);
    let cb = ids.iter().find(|c| c.terminal == b).unwrap().clone();
    let pid = e
        .desk
        .terminals_where(|l| l.iter().any(|i| i.terminal == a && i.pid.is_some()))
        .into_iter()
        .find(|i| i.terminal == a)
        .unwrap()
        .pid
        .unwrap();
    let mut c = surface_from(&e.srv, pid);
    // No claim: still A, not the user.
    assert_eq!(
        op(&mut c, None, AgentOp::Whoami).unwrap()["terminal"],
        json!(a)
    );
    // B's valid claim from A's process: A.
    assert_eq!(
        op(&mut c, Some(cb.clone()), AgentOp::Whoami).unwrap()["terminal"],
        json!(a)
    );
    // A process outside every Terminal with no claim: the user.
    let mut u = surface_from(&e.srv, std::process::id());
    assert_eq!(
        op(&mut u, None, AgentOp::Whoami).unwrap()["kind"],
        json!("user")
    );
}

/// A child that left the Terminal's session (`setsid`) with a stripped environment is still
/// that Terminal: its ancestors lead to the Terminal's leader (B1).
#[cfg(target_os = "linux")]
#[test]
fn a_detached_child_without_environment_is_still_its_terminal() {
    let mut e = env();
    let cwd = e.h.project("detached");
    let _reaper = FakeReaper(Fake::in_dir(&cwd).pids_log);
    std::fs::write(
        cwd.join("agent.sh"),
        "setsid sh -c 'echo $$ > detached.pid; exec env -i sleep 1000' &\n",
    )
    .unwrap();
    let a = Uuid::new_v4();
    e.desk.open(a, claude_spec(&cwd, None));
    let f = cwd.join("detached.pid");
    let deadline = std::time::Instant::now() + T;
    let pid: u32 = loop {
        if let Some(p) = std::fs::read_to_string(&f)
            .ok()
            .and_then(|s| s.trim().parse().ok())
        {
            break p;
        }
        assert!(std::time::Instant::now() < deadline, "no detached child");
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let _child = PidReaper(vec![pid as i32]);
    while std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default() != "sleep\n" {
        assert!(
            std::time::Instant::now() < deadline,
            "the child never became sleep"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
    assert!(!String::from_utf8_lossy(&environ).contains("XSHELL_TERMINAL"));
    let mut c = surface_from(&e.srv, pid);
    let who = op(&mut c, None, AgentOp::Whoami).unwrap();
    assert_eq!(who["kind"], json!("terminal"));
    assert_eq!(who["terminal"], json!(a));
}

// ── Review fixes of Part A ───────────────────────────────────────────────

/// The pid in `file` once a fake agent wrote it, and the process runs `comm`.
#[cfg(target_os = "linux")]
fn pid_in(file: &std::path::Path, comm: &[u8]) -> u32 {
    let deadline = std::time::Instant::now() + T;
    let pid: u32 = loop {
        if let Some(p) = std::fs::read_to_string(file)
            .ok()
            .and_then(|s| s.trim().parse().ok())
        {
            break p;
        }
        assert!(std::time::Instant::now() < deadline, "no pid in {file:?}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    while std::fs::read(format!("/proc/{pid}/comm")).unwrap_or_default() != comm {
        assert!(
            std::time::Instant::now() < deadline,
            "{pid} never became {:?}",
            String::from_utf8_lossy(comm)
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    pid
}

/// Review F5: a detached process of a Terminal whose name is not UTF-8 is still that
/// Terminal (its `/proc` lines are read as bytes), never the user.
#[cfg(target_os = "linux")]
#[test]
fn a_caller_whose_process_name_is_not_utf8_is_still_its_terminal() {
    let mut e = env();
    let cwd = e.h.project("bytes");
    let _reaper = FakeReaper(Fake::in_dir(&cwd).pids_log);
    std::fs::write(
        cwd.join("agent.sh"),
        // The process renames itself (no file name here need be valid UTF-8).
        "setsid env -i sh -c 'printf \"z\\377\" > /proc/$$/comm; echo $$ > detached.pid; \
         while :; do \"$0\" 1; done' \"$(command -v sleep)\" </dev/null >/dev/null 2>&1 &\n",
    )
    .unwrap();
    let a = Uuid::new_v4();
    e.desk.open(a, claude_spec(&cwd, None));
    let pid = pid_in(&cwd.join("detached.pid"), b"z\xff\n");
    let _child = PidReaper(vec![pid as i32]);
    let mut c = surface_from(&e.srv, pid);
    let who = op(&mut c, None, AgentOp::Whoami).unwrap();
    assert_eq!(who["kind"], json!("terminal"), "{who}");
    assert_eq!(who["terminal"], json!(a));
}

/// Review F5: a process left in a Terminal's session after its leader ended is still that
/// Terminal: membership lasts as long as the session.
#[cfg(target_os = "linux")]
#[test]
fn a_caller_left_in_the_session_after_its_leader_ended_is_still_its_terminal() {
    let mut e = env();
    let cwd = e.h.project("orphan");
    let _reaper = FakeReaper(Fake::in_dir(&cwd).pids_log);
    std::fs::write(
        cwd.join("agent.sh"),
        "sh -c 'trap \"\" HUP; echo $$ > kid.pid; exec sleep 1000' </dev/null >/dev/null 2>&1 &\n\
         while [ ! -s kid.pid ]; do sleep 0.02; done\nexit 0\n",
    )
    .unwrap();
    let a = Uuid::new_v4();
    e.desk.open(a, claude_spec(&cwd, None));
    let pid = pid_in(&cwd.join("kid.pid"), b"sleep\n");
    let _child = PidReaper(vec![pid as i32]);
    // The leader has ended.
    e.desk
        .terminals_where(|l| l.iter().any(|i| i.terminal == a && i.exit_code.is_some()));
    let mut c = surface_from(&e.srv, pid);
    let who = op(&mut c, None, AgentOp::Whoami).unwrap();
    assert_eq!(who["kind"], json!("terminal"), "{who}");
    assert_eq!(who["terminal"], json!(a));
}

/// Review F5: a caller whose process cannot be inspected and that names no valid claim is
/// refused, not taken for the user.
#[cfg(target_os = "linux")]
#[test]
fn a_caller_that_cannot_be_inspected_is_refused_not_the_user() {
    let e = env();
    // No such process: nothing about it can be read.
    let mut c = surface_from(&e.srv, 999_999_999);
    let err = op(&mut c, None, AgentOp::Whoami).unwrap_err();
    assert_eq!(code(&err), "caller_unverified", "{err}");
}

/// Review F6: whatever the bridge executable is called, a connection that came through it
/// (its hello says `link.bridged`) is not this Host's own, over the real socket and the
/// production classifier.
#[test]
fn a_bridged_hello_is_not_local_whatever_the_bridge_is_called() {
    let e = env();
    let mut c = Client::connect(&e.srv.socket);
    c.send(
        &ClientMsg::Hello(xshell_protocol::msg::Hello {
            protocol: range(1, 1),
            version: "test".into(),
            capabilities: vec!["agent.surface".into(), "link.bridged".into()],
            build: None,
            desktop: None,
        }),
        None,
    );
    c.expect_msg("hello", |m| {
        matches!(m, xshell_protocol::msg::ServerMsg::Hello(_))
    });
    let err = op(&mut c, None, AgentOp::Whoami).unwrap_err();
    assert_eq!(code(&err), "not_local", "{err}");
}

/// Review F11: an edit of a Terminal's record counts its own rights against the budget.
#[test]
fn a_record_edit_counts_the_terminals_own_rights() {
    let h = TestHome::new();
    let cwd = h.project("app");
    let fake = Fake::in_dir(&cwd);
    let srv = start(&h, |c| {
        c.max_terminal_bytes = 3000 + xshelld::server::OPTIONAL_FIELDS_BYTES;
    });
    let mut e = Env {
        desk: Client::in_process(&srv, Role::Desktop),
        srv,
        _reaper: FakeReaper(fake.pids_log.clone()),
        cwd,
        h,
    };
    let a = e.claude();
    let title = |e: &mut Env, n: usize| {
        let mut meta = serde_json::Map::new();
        meta.insert("title".into(), json!("x".repeat(n)));
        e.desk.request(&ClientMsg::TermUpdate {
            terminal: a,
            session_id: None,
            meta: Some(meta),
        })
    };
    // The longest title that fits while it holds no rights.
    let (mut lo, mut hi) = (0usize, 4000usize);
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        if title(&mut e, mid).is_ok() {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    assert!(lo > 500, "{lo}");
    title(&mut e, 0).unwrap();
    // Links make its rights a few hundred bytes.
    for _ in 0..3 {
        let b = e.claude();
        e.link(a, b, true).unwrap();
    }
    let err = title(&mut e, lo - 20).unwrap_err();
    assert!(err.contains("too large"), "{err}");
}

/// Review F6: the SSH bridge itself refuses a hello that asks for the agent surface, under
/// whatever name it is installed (a copy of the real binary, run as `connect`).
#[test]
fn the_bridge_refuses_the_agent_surface_under_any_name() {
    let h = TestHome::new();
    let _guard = DaemonGuard::new(&h);
    let renamed = h.root().join("remote-helper");
    std::fs::copy(bin(), &renamed).unwrap();
    let command = || {
        let mut cmd = std::process::Command::new(&renamed);
        for (k, v) in bin_cmd(&h).get_envs() {
            match v {
                Some(v) => cmd.env(k, v),
                None => cmd.env_remove(k),
            };
        }
        cmd.arg("connect");
        cmd
    };
    // A child another test forks meanwhile may still hold the copy open for writing
    // (ETXTBSY) until it execs: try again.
    let deadline = std::time::Instant::now() + T;
    while let Err(e) = command()
        .stdin(std::process::Stdio::null())
        .arg("--help")
        .output()
    {
        assert!(
            e.raw_os_error() == Some(26) && std::time::Instant::now() < deadline,
            "{e}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let mut p = ConnectProc::spawn(command());
    p.client.send(
        &ClientMsg::Hello(Hello {
            protocol: range(1, 1),
            version: "test".into(),
            capabilities: vec!["agent.surface".into()],
            build: None,
            desktop: None,
        }),
        None,
    );
    let m = p
        .client
        .expect_msg("error", |m| matches!(m, ServerMsg::Error { .. }));
    let ServerMsg::Error { code, .. } = m else {
        unreachable!()
    };
    assert_eq!(code, "not_local");
    let deadline = std::time::Instant::now() + T;
    let status = loop {
        if let Some(s) = p.child.try_wait().unwrap() {
            break s;
        }
        assert!(std::time::Instant::now() < deadline, "the bridge went on");
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(!status.success());
}

// ── Slice 6, R2: person-only changes need a connection a person can be at ──

/// A Desktop-role connection on the local route whose process runs inside a Terminal is an
/// agent speaking the Desktop protocol: Control on, Answer prompts on and every grant are
/// refused `person_only` and change nothing; other changes and the same changes from a
/// process outside every Terminal go through. `desktop.origin` tells the broker where a
/// process runs, and is itself refused to a connection from inside a Terminal.
#[cfg(target_os = "linux")]
#[test]
fn a_desktop_connection_from_inside_a_terminal_cannot_make_person_only_changes() {
    let mut e = env();
    let (a, b) = (e.claude(), e.claude());
    let pid = e
        .desk
        .terminals_where(|l| l.iter().any(|i| i.terminal == a && i.pid.is_some()))
        .into_iter()
        .find(|i| i.terminal == a)
        .unwrap()
        .pid
        .unwrap();
    // A Link without Answer prompts, given by a person, so the Answer change has one to act on.
    e.link(a, b, false).unwrap();
    let mut inside = Client::over(e.srv.connect_in_process_from(Role::Desktop, pid).unwrap());
    inside.hello(range(1, 1));
    let person_only = [
        RightsChange::Control { on: true },
        RightsChange::LinkAdd {
            target: local(b),
            answer_prompts: true,
        },
        RightsChange::LinkSetAnswer {
            target: local(b),
            answer_prompts: true,
        },
        RightsChange::Grant {
            request: Uuid::new_v4(),
            target: None,
            answer_prompts: false,
        },
    ];
    for change in &person_only {
        let err = inside
            .request(&ClientMsg::TermRights {
                terminal: a,
                change: change.clone(),
            })
            .unwrap_err();
        assert_eq!(code(&err), "person_only", "{change:?}: {err}");
    }
    let r = e.listed(a, |_| true);
    assert!(!r.control);
    assert!(r.links.iter().all(|l| !l.answer_prompts), "{r:?}");
    // Not person-only: allowed from there too.
    for change in [
        RightsChange::Control { on: false },
        RightsChange::LinkRemove { target: local(b) },
    ] {
        inside
            .request(&ClientMsg::TermRights {
                terminal: a,
                change,
            })
            .unwrap();
    }
    // Across Hosts (slice 5): a Link given on the target's Host and Control on are a
    // person's too; refused before anything is looked up.
    let remote = xshell_protocol::agent_control::TerminalRef {
        host: Some("gkey".into()),
        terminal: Uuid::new_v4(),
    };
    let err = inside
        .request(&ClientMsg::TermRights {
            terminal: a,
            change: RightsChange::InboundAdd {
                holder: remote.clone(),
                answer_prompts: false,
                write: xshell_protocol::peer::PeerWrite {
                    id: Uuid::new_v4(),
                    expect: 0,
                },
            },
        })
        .unwrap_err();
    assert_eq!(code(&err), "person_only", "{err}");
    let err = inside
        .request(&ClientMsg::RingControl {
            change: xshell_protocol::peer::ControlChange::Set {
                holder: remote,
                generation: 1,
            },
        })
        .unwrap_err();
    assert_eq!(code(&err), "person_only", "{err}");
    // `desktop.origin` from inside a Terminal: refused.
    let err = inside
        .request(&ClientMsg::DesktopOrigin { pid })
        .unwrap_err();
    assert_eq!(code(&err), "person_only", "{err}");

    // A process outside every Terminal: every one of them goes through.
    let me = std::process::id();
    let mut outside = Client::over(e.srv.connect_in_process_from(Role::Desktop, me).unwrap());
    outside.hello(range(1, 1));
    e.link(a, b, false).unwrap();
    // (Not the Link add: the Link exists already, and adding it again is `already_held`.)
    for change in [&person_only[0], &person_only[2]] {
        outside
            .request(&ClientMsg::TermRights {
                terminal: a,
                change: change.clone(),
            })
            .unwrap();
    }
    let r = e.listed(a, |r| r.control);
    assert!(r.links.iter().any(|l| l.answer_prompts), "{r:?}");
    // And it can ask where a process runs.
    assert_eq!(
        outside.request(&ClientMsg::DesktopOrigin { pid }).unwrap(),
        json!({"inTerminal": true})
    );
    assert_eq!(
        outside
            .request(&ClientMsg::DesktopOrigin { pid: me })
            .unwrap(),
        json!({"inTerminal": false})
    );
    assert_eq!(
        code(
            &outside
                .request(&ClientMsg::DesktopOrigin { pid: 999_999_999 })
                .unwrap_err()
        ),
        "caller_unverified"
    );

    // A process that cannot be read: refused.
    let mut unknown = Client::over(
        e.srv
            .connect_in_process_from(Role::Desktop, 999_999_999)
            .unwrap(),
    );
    unknown.hello(range(1, 1));
    let err = unknown
        .request(&ClientMsg::TermRights {
            terminal: b,
            change: RightsChange::Control { on: true },
        })
        .unwrap_err();
    assert_eq!(code(&err), "person_only", "{err}");
    assert!(!e.listed(b, |_| true).control);
}
