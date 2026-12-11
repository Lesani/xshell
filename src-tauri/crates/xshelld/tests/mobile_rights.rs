#![cfg(unix)]
//! Rights per Terminal on the Mobile (ADR-0023, xshell-mobile#4): a Mobile changes rights
//! with `term.rights` (capability `term.rights.mobile`), and everything it is sent about
//! rights is projected: a Terminal it is not shown (a shell, a wrapped agent) never appears
//! as a holder, a target, a grantor or a request's target, and is refused exactly like a
//! missing one. Over real Mobile connections to an in-process server with fake agents;
//! assertions on the bodies the Mobile receives. Never the user's Daemon.

mod common;

use common::*;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;
use uuid::Uuid;
use xshell_core::launch::LaunchSpec;
use xshell_core::terminal::state::{save_atomic, PersistedTerminal};
use xshell_protocol::agent_control::{
    AnsweredRequest, Grantor, InboundLink, Link, RequestState, RequestedRight, RightRequest,
    RightsChange, TerminalRef, TerminalRights,
};
use xshell_protocol::msg::{ClientMsg, ServerMsg, TerminalInfo};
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

fn code(e: &str) -> &str {
    e.split(": ").next().unwrap()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// A Claude agent run inside a shell: an agent, but not one a Mobile is shown.
fn wrapped_spec(cwd: &std::path::Path) -> LaunchSpec {
    LaunchSpec {
        shell_mode: Some("bash".into()),
        ..claude_spec(cwd, None)
    }
}

fn link_add(t: Uuid, answer: bool) -> RightsChange {
    RightsChange::LinkAdd {
        target: local(t),
        answer_prompts: answer,
    }
}

impl Env {
    fn open(&mut self, spec: LaunchSpec) -> Uuid {
        let t = Uuid::new_v4();
        self.desk.open(t, spec);
        t
    }

    fn claude(&mut self) -> Uuid {
        let spec = claude_spec(&self.cwd, None);
        self.open(spec)
    }

    fn wrapped(&mut self) -> Uuid {
        let spec = wrapped_spec(&self.cwd);
        self.open(spec)
    }

    fn shell(&mut self) -> Uuid {
        let spec = sh_spec(&self.cwd);
        self.open(spec)
    }

    fn desk_rights(&mut self, terminal: Uuid, change: RightsChange) -> TerminalRights {
        serde_json::from_value(
            self.desk
                .request(&ClientMsg::TermRights { terminal, change })
                .unwrap(),
        )
        .unwrap()
    }

    /// A Mobile that negotiated `term.rights.mobile`.
    fn mobile(&self) -> Client {
        let mut c = Client::in_process_raw(&self.srv, Role::Mobile);
        c.hello_with(range(1, 1), &["call", "term", "term.rights.mobile"]);
        c
    }

    /// A Mobile's `term.rights`: the raw body it receives.
    fn mob(&self, terminal: Uuid, change: RightsChange) -> Result<Value, String> {
        self.mobile()
            .request(&ClientMsg::TermRights { terminal, change })
    }

    fn list(&self, role: Role) -> Vec<TerminalInfo> {
        let mut c = Client::in_process_raw(&self.srv, role);
        c.hello(range(1, 1)).1
    }

    /// `t`'s rights in a fresh list for `role` (empty when absent or not listed).
    fn rights(&self, role: Role, t: Uuid) -> TerminalRights {
        self.list(role)
            .into_iter()
            .find(|i| i.terminal == t)
            .and_then(|i| i.rights)
            .unwrap_or_default()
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

// ── The capability ──────────────────────────────────────────────────────────

#[test]
fn the_capability_is_advertised_with_agent_control_only() {
    let e = env();
    let mut m = Client::in_process_raw(&e.srv, Role::Mobile);
    let (hello, _) = m.hello(range(1, 1));
    assert!(hello.capabilities.iter().any(|c| c == "term.rights.mobile"));
    let h = TestHome::new();
    let srv = start(&h, |c| c.hide_capabilities = vec!["agent.control".into()]);
    let mut m = Client::in_process_raw(&srv, Role::Mobile);
    let (hello, _) = m.hello(range(1, 1));
    assert!(!hello.capabilities.iter().any(|c| c == "term.rights.mobile"));
}

/// Offered is not enough: a Mobile whose hello does not list `term.rights.mobile`, or one
/// talking to a Daemon that does not offer it, changes nothing.
#[test]
fn a_mobile_that_did_not_negotiate_the_capability_is_refused() {
    let mut e = env();
    let (a, b) = (e.claude(), e.claude());
    let mut m = Client::in_process(&e.srv, Role::Mobile);
    let err = m
        .request(&ClientMsg::TermRights {
            terminal: a,
            change: link_add(b, false),
        })
        .unwrap_err();
    assert!(err.starts_with("term.rights unsupported"), "{err}");
    assert!(e.rights(Role::Desktop, a).is_empty());
    let h = TestHome::new();
    let cwd = h.project("app");
    let fake = Fake::in_dir(&cwd);
    let _reaper = FakeReaper(fake.pids_log.clone());
    let srv = start(&h, |c| c.hide_capabilities = vec!["agent.control".into()]);
    let mut desk = Client::in_process(&srv, Role::Desktop);
    let (x, y) = (Uuid::new_v4(), Uuid::new_v4());
    desk.open(x, claude_spec(&cwd, None));
    desk.open(y, claude_spec(&cwd, None));
    let mut m = Client::in_process_raw(&srv, Role::Mobile);
    m.hello_with(range(1, 1), &["call", "term", "term.rights.mobile"]);
    let err = m
        .request(&ClientMsg::TermRights {
            terminal: x,
            change: link_add(y, false),
        })
        .unwrap_err();
    assert!(err.starts_with("term.rights unsupported"), "{err}");
}

// ── Each change, as real state on both records ──────────────────────────────

#[test]
fn every_link_and_control_change_from_a_mobile_changes_both_records() {
    let mut e = env();
    let (a, b, c) = (e.claude(), e.claude(), e.claude());

    // link-add without Answer prompts: the body, both records, the state file.
    let body = e.mob(a, link_add(b, false)).unwrap();
    assert_eq!(
        body,
        json!({"links":[{"target":{"terminal":b},"answerPrompts":false,"by":{"kind":"mobile"},
                "atMs":body["links"][0]["atMs"]}]})
    );
    let rb = e.rights(Role::Desktop, b);
    assert_eq!(rb.inbound.len(), 1);
    assert_eq!(rb.inbound[0].holder, local(a));
    assert_eq!(rb.inbound[0].by, Grantor::Mobile);
    assert!(!rb.inbound[0].answer_prompts);
    assert_eq!(
        e.state_rights(a)["links"][0]["by"],
        json!({"kind":"mobile"})
    );
    assert_eq!(
        e.state_rights(b)["inbound"][0]["by"],
        json!({"kind":"mobile"})
    );

    // link-add with Answer prompts.
    let body = e.mob(a, link_add(c, true)).unwrap();
    assert_eq!(body["links"][1]["answerPrompts"], json!(true));
    assert!(e.rights(Role::Desktop, c).inbound[0].answer_prompts);
    assert_eq!(
        code(&e.mob(a, link_add(c, false)).unwrap_err()),
        "already_held"
    );

    // link-set-answer on, then off: the target's record (the one that authorizes) follows.
    let on = RightsChange::LinkSetAnswer {
        target: local(b),
        answer_prompts: true,
    };
    e.mob(a, on).unwrap();
    assert!(e.rights(Role::Desktop, b).inbound[0].answer_prompts);
    assert!(e.rights(Role::Desktop, a).links[0].answer_prompts);
    let off = RightsChange::LinkSetAnswer {
        target: local(b),
        answer_prompts: false,
    };
    e.mob(a, off).unwrap();
    assert!(!e.rights(Role::Desktop, b).inbound[0].answer_prompts);
    assert!(!e.rights(Role::Desktop, a).links[0].answer_prompts);

    // link-remove: gone on both ends and from the state file.
    let body = e
        .mob(a, RightsChange::LinkRemove { target: local(b) })
        .unwrap();
    assert_eq!(body["links"].as_array().unwrap().len(), 1);
    assert!(e.rights(Role::Desktop, b).is_empty());
    assert_eq!(e.state_rights(b), Value::Null);
    assert_eq!(
        code(
            &e.mob(a, RightsChange::LinkRemove { target: local(b) })
                .unwrap_err()
        ),
        "not_found"
    );

    // Control on and off.
    assert_eq!(
        e.mob(b, RightsChange::Control { on: true }).unwrap(),
        json!({"control":true})
    );
    assert!(e.rights(Role::Desktop, b).control);
    assert_eq!(e.state_rights(b)["control"], json!(true));
    assert_eq!(
        e.mob(b, RightsChange::Control { on: false }).unwrap(),
        json!({})
    );
    assert!(!e.rights(Role::Desktop, b).control);
}

/// D7: the list is the authority, and it reaches the Mobile before the answer.
#[test]
fn the_list_shows_a_change_before_its_answer() {
    let mut e = env();
    let (a, b) = (e.claude(), e.claude());
    let mut m = e.mobile();
    let id = m.request_id();
    m.send(
        &ClientMsg::TermRights {
            terminal: a,
            change: link_add(b, false),
        },
        Some(id),
    );
    m.wait_res(id).unwrap();
    let before = m.try_msg(Duration::ZERO, |msg| {
        matches!(msg, ServerMsg::Terminals { list } if list.iter().any(|i| i.terminal == a
            && i.rights.as_ref().is_some_and(|r| r.links.len() == 1)))
    });
    assert!(before.is_some(), "{:?}", m.summary());
}

/// An inbound edit ("who may use this Terminal") is sent to the holder.
#[test]
fn an_inbound_edit_goes_to_the_holder() {
    let mut e = env();
    let (a, b) = (e.claude(), e.claude());
    e.desk_rights(b, link_add(a, false));
    let body = e
        .mob(
            b,
            RightsChange::LinkSetAnswer {
                target: local(a),
                answer_prompts: true,
            },
        )
        .unwrap();
    assert_eq!(body["links"][0]["answerPrompts"], json!(true));
    let ra = e.rights(Role::Mobile, a);
    assert_eq!(ra.inbound[0].holder, local(b));
    assert!(ra.inbound[0].answer_prompts);
    // Given by the Desktop: the grantor stays the one who made the Link.
    assert_eq!(ra.inbound[0].by, Grantor::Desktop);
}

/// Rights across Hosts (slice 5) are written by a computer Desktop's two-Host sequence: a
/// Mobile's `inbound-*` are refused `remote_unsupported` and change nothing.
#[test]
fn a_mobile_cannot_write_rights_across_hosts() {
    let mut e = env();
    let a = e.claude();
    let holder = TerminalRef {
        host: Some("gkey".into()),
        terminal: Uuid::new_v4(),
    };
    let write = xshell_protocol::peer::PeerWrite {
        id: Uuid::new_v4(),
        expect: 0,
    };
    for change in [
        RightsChange::InboundAdd {
            holder: holder.clone(),
            answer_prompts: false,
            write,
        },
        RightsChange::InboundRemove {
            holder: holder.clone(),
            write,
        },
    ] {
        let err = e.mob(a, change.clone()).unwrap_err();
        assert_eq!(code(&err), "remote_unsupported", "{change:?}: {err}");
    }
    assert!(e.rights(Role::Mobile, a).inbound.is_empty());
}

/// Requests restored from the state file: named, by hint, Control, and one naming a
/// Terminal the Mobile is not shown.
#[test]
fn a_mobile_grants_and_declines_requests() {
    let h = TestHome::new();
    let cwd = h.project("app");
    Fake::in_dir(&cwd);
    let (a, d, b, c, w) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let (named, hint, ctl, hidden, decline) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let at = now_ms() - 1000;
    let req = |id, right| RightRequest {
        id,
        right,
        reason: Some("to run the tests".into()),
        at_ms: at,
    };
    let link = |target: Option<Uuid>, hint: Option<&str>| RequestedRight::Link {
        target: target.map(local),
        target_hint: hint.map(str::to_string),
        // What the agent asked; the person's choice replaces it (D3).
        answer_prompts: true,
    };
    save_atomic(
        &h.paths().state,
        &[
            persisted(
                a,
                claude_spec(&cwd, None),
                TerminalRights {
                    requests: vec![
                        req(named, link(Some(b), None)),
                        req(hint, link(None, Some("the api one"))),
                        req(ctl, RequestedRight::Control),
                    ],
                    ..Default::default()
                },
            ),
            persisted(
                d,
                claude_spec(&cwd, None),
                TerminalRights {
                    requests: vec![
                        req(hidden, link(Some(w), Some("the wrapped one"))),
                        req(decline, link(None, Some("any"))),
                    ],
                    ..Default::default()
                },
            ),
            persisted(b, claude_spec(&cwd, None), Default::default()),
            persisted(c, claude_spec(&cwd, None), Default::default()),
            persisted(w, wrapped_spec(&cwd), Default::default()),
        ],
    )
    .unwrap();
    let e = env_in(h);
    let grant = |request, target: Option<Uuid>, answer_prompts| RightsChange::Grant {
        request,
        target: target.map(local),
        answer_prompts,
    };

    // Named: granted onto its target, Answer prompts off unless the person chose them.
    let body = e.mob(a, grant(named, None, false)).unwrap();
    assert_eq!(body["links"][0]["target"], json!({"terminal":b}));
    assert_eq!(body["links"][0]["answerPrompts"], json!(false));
    assert_eq!(body["links"][0]["by"], json!({"kind":"mobile"}));
    assert_eq!(body["answered"][0]["id"], json!(named));
    assert_eq!(body["answered"][0]["state"], json!("given"));
    assert!(!e.rights(Role::Desktop, b).inbound[0].answer_prompts);
    assert_eq!(e.rights(Role::Desktop, b).inbound[0].by, Grantor::Mobile);

    // By hint: refused without a pick, nothing changed; granted with the pick.
    let err = e.mob(a, grant(hint, None, false)).unwrap_err();
    assert_eq!(code(&err), "bad_request", "{err}");
    assert!(e
        .rights(Role::Desktop, a)
        .requests
        .iter()
        .any(|r| r.id == hint));
    let body = e.mob(a, grant(hint, Some(c), true)).unwrap();
    assert_eq!(body["links"][1]["target"], json!({"terminal":c}));
    assert!(e.rights(Role::Desktop, c).inbound[0].answer_prompts);

    // Control.
    let body = e.mob(a, grant(ctl, None, false)).unwrap();
    assert_eq!(body["control"], json!(true));
    assert!(body.get("requests").is_none(), "{body}");
    assert_eq!(e.state_rights(a)["control"], json!(true));

    // Naming a Terminal it is not shown: the Mobile sees no target and no hint (which may
    // name it), so it must pick one; the hidden one is refused like a missing one; another
    // is granted.
    let shown = e.rights(Role::Mobile, d);
    let q = shown.requests.iter().find(|r| r.id == hidden).unwrap();
    assert_eq!(
        q.right,
        RequestedRight::Link {
            target: None,
            target_hint: None,
            answer_prompts: true
        }
    );
    let err = e.mob(d, grant(hidden, None, false)).unwrap_err();
    assert_eq!(code(&err), "bad_request", "{err}");
    let err = e.mob(d, grant(hidden, Some(w), false)).unwrap_err();
    assert_eq!(err, format!("unknown_terminal: unknown terminal {w}"));
    assert!(e.rights(Role::Desktop, w).is_empty());
    e.mob(d, grant(hidden, Some(b), false)).unwrap();
    assert!(e
        .rights(Role::Desktop, b)
        .inbound
        .iter()
        .any(|l| l.holder == local(d)));

    // Decline: ended, nothing given.
    let body = e
        .mob(d, RightsChange::Decline { request: decline })
        .unwrap();
    let ended: Vec<(Value, Value)> = body["answered"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| (a["id"].clone(), a["state"].clone()))
        .collect();
    assert!(
        ended.contains(&(json!(decline), json!("declined"))),
        "{body}"
    );
    assert!(body.get("requests").is_none(), "{body}");
    assert_eq!(
        code(
            &e.mob(d, RightsChange::Decline { request: decline })
                .unwrap_err()
        ),
        "not_found"
    );
}

// ── What a Mobile may not see ──────────────────────────────────────────────

/// A shell, a wrapped agent and a missing Terminal are refused alike, as holders and as
/// targets, and nothing changes.
#[test]
fn hidden_and_absent_terminals_are_refused_alike() {
    let mut e = env();
    let (a, b, s, w) = (e.claude(), e.claude(), e.shell(), e.wrapped());
    let gone = Uuid::new_v4();
    let unknown = |id: Uuid| format!("unknown_terminal: unknown terminal {id}");
    for holder in [s, w, gone] {
        for change in [
            link_add(b, false),
            RightsChange::Control { on: true },
            RightsChange::LinkRemove { target: local(b) },
            RightsChange::Decline {
                request: Uuid::new_v4(),
            },
        ] {
            assert_eq!(e.mob(holder, change).unwrap_err(), unknown(holder));
        }
    }
    for target in [s, w, gone] {
        assert_eq!(
            e.mob(a, link_add(target, true)).unwrap_err(),
            unknown(target)
        );
        let set = RightsChange::LinkSetAnswer {
            target: local(target),
            answer_prompts: true,
        };
        assert_eq!(e.mob(a, set).unwrap_err(), unknown(target));
    }
    // A Link a Desktop gave to a wrapped agent: the Mobile cannot see or remove it.
    e.desk_rights(a, link_add(w, false));
    assert_eq!(
        e.mob(a, RightsChange::LinkRemove { target: local(w) })
            .unwrap_err(),
        unknown(w)
    );
    assert_eq!(e.rights(Role::Desktop, a).links.len(), 1);
    assert!(e.rights(Role::Mobile, a).is_empty());
    // Another Host's Terminal: not yet.
    let remote = TerminalRef {
        host: Some("k".into()),
        terminal: Uuid::new_v4(),
    };
    let err = e
        .mob(
            a,
            RightsChange::LinkAdd {
                target: remote,
                answer_prompts: false,
            },
        )
        .unwrap_err();
    assert_eq!(code(&err), "remote_unsupported", "{err}");
    // Nothing a Mobile tried changed a record.
    assert!(e.rights(Role::Desktop, s).is_empty());
    assert!(e.rights(Role::Desktop, w).inbound.len() == 1);
    assert_eq!(e.rights(Role::Desktop, b), TerminalRights::default());
}

/// One projection for the snapshot, the broadcast and the answer: no hidden Terminal as a
/// target, an inbound holder, a grantor or a request's target; the Desktop sees it all.
#[test]
fn a_mobile_is_shown_no_hidden_terminal_in_rights() {
    let h = TestHome::new();
    let cwd = h.project("app");
    Fake::in_dir(&cwd);
    let (a, b, w) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let (asks_w, asks_b, gave_w) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let at = now_ms() - 1000;
    let by_w = Grantor::Terminal { terminal: local(w) };
    let link = |t: Uuid, by: &Grantor| Link {
        target: local(t),
        answer_prompts: false,
        by: by.clone(),
        at_ms: 1,
    };
    let inbound = |t: Uuid, by: &Grantor| InboundLink {
        holder: local(t),
        answer_prompts: false,
        by: by.clone(),
        at_ms: 1,
        rev: 0,
        write: None,
        control: None,
    };
    let named = |t: Uuid| RequestedRight::Link {
        target: Some(local(t)),
        target_hint: Some("hint".into()),
        answer_prompts: false,
    };
    save_atomic(
        &h.paths().state,
        &[
            persisted(
                a,
                claude_spec(&cwd, None),
                TerminalRights {
                    // a → b given by w (a Control Terminal), a → w; w → a.
                    links: vec![link(b, &by_w), link(w, &Grantor::Desktop)],
                    inbound: vec![inbound(w, &Grantor::Desktop)],
                    requests: vec![
                        RightRequest {
                            id: asks_w,
                            right: named(w),
                            reason: None,
                            at_ms: at,
                        },
                        RightRequest {
                            id: asks_b,
                            right: named(b),
                            reason: None,
                            at_ms: at,
                        },
                    ],
                    answered: vec![AnsweredRequest {
                        id: gave_w,
                        right: named(w),
                        state: RequestState::Given,
                        at_ms: at,
                        answered_at_ms: at,
                        outcome: None,
                    }],
                    ..Default::default()
                },
            ),
            persisted(
                b,
                claude_spec(&cwd, None),
                TerminalRights {
                    inbound: vec![inbound(a, &by_w)],
                    ..Default::default()
                },
            ),
            persisted(
                w,
                wrapped_spec(&cwd),
                TerminalRights {
                    control: true,
                    links: vec![link(a, &Grantor::Desktop)],
                    inbound: vec![inbound(a, &Grantor::Desktop)],
                    ..Default::default()
                },
            ),
        ],
    )
    .unwrap();
    let e = env_in(h);
    let ws = w.to_string();

    // The snapshot.
    let mut m = Client::in_process_raw(&e.srv, Role::Mobile);
    let list = m.hello(range(1, 1)).1;
    let text = serde_json::to_string(&list).unwrap();
    assert!(!text.contains(&ws), "{text}");
    let ra = list.iter().find(|i| i.terminal == a).unwrap();
    let ra = serde_json::to_value(ra.rights.as_ref().unwrap()).unwrap();
    assert_eq!(
        ra,
        json!({
            "links":[{"target":{"terminal":b},"answerPrompts":false,"by":{"kind":"other-agent"},"atMs":1}],
            "requests":[
                {"id":asks_w,"right":{"kind":"link","answerPrompts":false},"atMs":at},
                {"id":asks_b,"right":{"kind":"link","target":{"terminal":b},"targetHint":"hint","answerPrompts":false},"atMs":at}
            ],
            "answered":[{"id":gave_w,"right":{"kind":"link","answerPrompts":false},
                         "state":"given","atMs":at,"answeredAtMs":at}]
        })
    );
    let rb = list.iter().find(|i| i.terminal == b).unwrap();
    assert_eq!(
        rb.rights.as_ref().unwrap().inbound[0].by,
        Grantor::OtherAgent
    );

    // The answer to its own change, and the broadcast after it, read the same.
    let body = e.mob(a, RightsChange::Control { on: true }).unwrap();
    assert!(!body.to_string().contains(&ws), "{body}");
    let mut want = ra.clone();
    want["control"] = json!(true);
    assert_eq!(
        serde_json::from_value::<TerminalRights>(body).unwrap(),
        serde_json::from_value::<TerminalRights>(want.clone()).unwrap()
    );
    let list = m.terminals_where(|l| {
        l.iter()
            .any(|i| i.terminal == a && i.rights.as_ref().is_some_and(|r| r.control))
    });
    assert!(!serde_json::to_string(&list).unwrap().contains(&ws));
    let ra = list.iter().find(|i| i.terminal == a).unwrap();
    assert_eq!(
        serde_json::to_value(ra.rights.as_ref().unwrap()).unwrap(),
        want
    );

    // The Desktop sees everything as it is.
    let da = e.rights(Role::Desktop, a);
    assert_eq!(da.links.len(), 2);
    assert_eq!(da.links[0].by, by_w);
    assert_eq!(da.inbound[0].holder, local(w));
    assert_eq!(da.requests[0].right, named(w));
    assert!(e.list(Role::Desktop).iter().any(|i| i.terminal == w));
}

#[test]
fn a_change_by_a_mobile_survives_relaunch_and_restart() {
    let mut e = env();
    let sid = Uuid::new_v4().to_string();
    claude_history(&e.h, &e.cwd, &sid);
    let a = e.claude();
    let b = e.open(claude_spec(&e.cwd.clone(), Some(&sid)));
    e.mob(a, link_add(b, true)).unwrap();
    e.desk
        .request(&ClientMsg::TermRelaunch {
            terminal: b,
            skip_permissions: Some(true),
            startup_parameters: None,
        })
        .unwrap();
    let before = (e.rights(Role::Mobile, a), e.rights(Role::Mobile, b));
    assert_eq!(before.1.inbound[0].by, Grantor::Mobile);
    let Env { desk, srv, h, .. } = e;
    drop(desk);
    {
        let mut c = Client::in_process(&srv, Role::Desktop);
        c.request(&ClientMsg::DaemonUpgrade).unwrap();
    }
    assert_eq!(srv.wait(), ExitReason::Upgrade);
    let e = env_in(h);
    assert_eq!(e.rights(Role::Mobile, a), before.0);
    assert_eq!(e.rights(Role::Mobile, b), before.1);
}

// ── What hidden records must not reveal (review 4) ──────────────────────────

/// A limit reached because of Links to Terminals the Mobile is not shown is enforced, but
/// said without counts; the Desktop still gets the precise refusal.
#[test]
fn a_limit_reached_through_hidden_links_says_no_count() {
    let mut e = env();
    let (a, b) = (e.claude(), e.claude());
    for _ in 0..xshell_protocol::agent_control::LINKS_MAX {
        let w = e.wrapped();
        e.desk_rights(a, link_add(w, false));
    }
    // The Mobile sees no Link of a.
    assert!(e.rights(Role::Mobile, a).is_empty());
    let err = e.mob(a, link_add(b, false)).unwrap_err();
    assert_eq!(
        err,
        "limit_reached: a limit of these Terminals' rights is reached"
    );
    let desk = e
        .desk
        .request(&ClientMsg::TermRights {
            terminal: a,
            change: link_add(b, false),
        })
        .unwrap_err();
    assert!(desk.contains("at most"), "{desk}");
}

/// An edit only between Terminals a Mobile is not shown sends it no new list; a visible
/// edit does.
#[test]
fn a_hidden_only_edit_sends_a_mobile_nothing() {
    let mut e = env();
    let (w1, w2, a, b) = (e.wrapped(), e.wrapped(), e.claude(), e.claude());
    let mut m = e.mobile();
    // Whatever was on its way settles first.
    while m
        .try_msg(Duration::from_millis(400), |x| {
            matches!(x, ServerMsg::Terminals { .. })
        })
        .is_some()
    {}
    e.desk_rights(w1, link_add(w2, false));
    assert!(m
        .try_msg(Duration::from_millis(500), |x| {
            matches!(x, ServerMsg::Terminals { .. })
        })
        .is_none());
    e.desk_rights(a, link_add(b, false));
    assert!(m
        .try_msg(T, |x| matches!(x, ServerMsg::Terminals { list }
            if list.iter().any(|i| i.terminal == a && i.rights.is_some())))
        .is_some());
}

/// A request of a kind this Daemon does not know (a newer peer's record) is shown, never
/// granted (`bad_request`, from a Desktop or a Mobile), and may be declined.
#[test]
fn a_request_of_an_unknown_kind_can_only_be_declined() {
    let h = TestHome::new();
    let cwd = h.project("app");
    Fake::in_dir(&cwd);
    let (a, request) = (Uuid::new_v4(), Uuid::new_v4());
    save_atomic(
        &h.paths().state,
        &[persisted(
            a,
            claude_spec(&cwd, None),
            TerminalRights {
                control: true,
                requests: vec![RightRequest {
                    id: request,
                    right: RequestedRight::Other {
                        kind: "teleport".into(),
                    },
                    reason: Some("to go".into()),
                    at_ms: now_ms() - 1000,
                }],
                ..Default::default()
            },
        )],
    )
    .unwrap();
    let mut e = env_in(h);
    let shown = serde_json::to_value(e.rights(Role::Mobile, a)).unwrap();
    assert_eq!(shown["requests"][0]["right"], json!({"kind": "teleport"}));
    assert_eq!(shown["control"], json!(true));
    let grant = RightsChange::Grant {
        request,
        target: None,
        answer_prompts: false,
    };
    let err = e.mob(a, grant.clone()).unwrap_err();
    assert_eq!(code(&err), "bad_request", "{err}");
    let err = e
        .desk
        .request(&ClientMsg::TermRights {
            terminal: a,
            change: grant,
        })
        .unwrap_err();
    assert_eq!(code(&err), "bad_request", "{err}");
    let r = e.mob(a, RightsChange::Decline { request }).unwrap();
    assert_eq!(r["answered"][0]["state"], json!("declined"), "{r}");
    assert_eq!(
        r["answered"][0]["right"],
        json!({"kind": "teleport"}),
        "{r}"
    );
}

/// Final review, finding 6: `grant-given` records only a Link request granted across Hosts,
/// and only with its display copy here; any other kind is `bad_request` and stays pending
/// (a Ring removal: `agent_ring_admin`; a restart expires a stored one).
/// And the missing regression: a Mobile's `grant` without a target of a request naming a
/// Terminal on another Host is refused (a Mobile writes no Link across Hosts).
#[test]
fn grant_given_is_only_for_a_link_across_hosts_and_a_mobile_cannot_grant_one() {
    let h = TestHome::new();
    let cwd = h.project("app");
    Fake::in_dir(&cwd);
    let a = Uuid::new_v4();
    let (link_req, ctl_req, other_req, ring_req) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let remote = TerminalRef {
        host: Some("aG9zdC1rZXktb2YtYW5vdGhlci1kYWVtb24tMzJieXQ".into()),
        terminal: Uuid::new_v4(),
    };
    let req = |id, right| RightRequest {
        id,
        right,
        reason: None,
        at_ms: now_ms() - 1000,
    };
    save_atomic(
        &h.paths().state,
        &[persisted(
            a,
            claude_spec(&cwd, None),
            TerminalRights {
                requests: vec![
                    req(
                        link_req,
                        RequestedRight::Link {
                            target: Some(remote.clone()),
                            target_hint: None,
                            answer_prompts: false,
                        },
                    ),
                    req(ctl_req, RequestedRight::Control),
                    req(
                        other_req,
                        RequestedRight::Other {
                            kind: "teleport".into(),
                        },
                    ),
                    req(
                        ring_req,
                        RequestedRight::RingRemove {
                            member: xshell_protocol::ring_admin::RemovalMember {
                                key: "k".into(),
                                name: "n".into(),
                                role: "daemon".into(),
                                kind: "daemon".into(),
                            },
                            enrollment: "e".into(),
                            ring: "r".into(),
                            expires_at_ms: u64::MAX,
                            removal: Uuid::new_v4(),
                        },
                    ),
                ],
                ..Default::default()
            },
        )],
    )
    .unwrap();
    let mut e = env_in(h);
    let given = |request, target: Option<TerminalRef>| RightsChange::GrantGiven { request, target };
    let requests = |e: &Env| -> Vec<Uuid> {
        e.rights(Role::Desktop, a)
            .requests
            .iter()
            .map(|r| r.id)
            .collect()
    };
    let before = requests(&e);
    assert!(before.contains(&link_req), "{before:?}");
    // The Mobile: a request naming a Terminal on another Host is never granted from it.
    let err = e
        .mob(
            a,
            RightsChange::Grant {
                request: link_req,
                target: None,
                answer_prompts: false,
            },
        )
        .unwrap_err();
    assert_eq!(code(&err), "remote_unsupported", "{err}");
    // Any other kind, from a Desktop: refused, still pending.
    for (request, target) in [
        (ctl_req, None),
        (other_req, None),
        (ctl_req, Some(remote.clone())),
    ] {
        let err = e
            .desk
            .request(&ClientMsg::TermRights {
                terminal: a,
                change: given(request, target),
            })
            .unwrap_err();
        assert_eq!(code(&err), "bad_request", "{err}");
    }
    // The Link request without its display copy here: refused.
    let err = e
        .desk
        .request(&ClientMsg::TermRights {
            terminal: a,
            change: given(link_req, None),
        })
        .unwrap_err();
    assert_eq!(code(&err), "bad_request", "{err}");
    assert_eq!(requests(&e), before);
    // With the display copy: given.
    e.desk_rights(
        a,
        RightsChange::LinkAdd {
            target: remote.clone(),
            answer_prompts: false,
        },
    );
    let r = e.desk_rights(a, given(link_req, None));
    assert!(!r.requests.iter().any(|q| q.id == link_req), "{r:?}");
    assert!(r
        .answered
        .iter()
        .any(|q| q.id == link_req && q.state == RequestState::Given));
}
