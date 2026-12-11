#![cfg(unix)]
//! ADR-0023 "Daemons meet as Peers", Part B1: the connection role Peer and the links one
//! Daemon opens to another.
//!
//! The first group runs a real Daemon behind the Rust test Relay, reached by a fake Daemon
//! member (test keys) as a Peer. The second runs two real Daemons in one Ring on a local
//! workerd Relay (needs `WORKERD` and `XSHELL_ADOPTION_RELAY_DIR`, see `desktop/workerd.rs`;
//! never the production Relay). Until the rights engine (Part B2) serves anything, every
//! Peer request is answered `unsupported` by its stub, which is what proves the whole path:
//! handshake, role mapping, serving, link and correlation.

mod common;
#[path = "desktop/workerd.rs"]
#[allow(dead_code)]
mod workerd;

use common::ring::*;
use common::*;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_protocol::agent_control::{AgentError, AgentOp, ErrorCode, RightsChange};
use xshell_protocol::msg::{ClientMsg, ServerMsg};
use xshell_protocol::peer::{PeerCaller, PEER_FRAME_MAX, PEER_HELLO_MAX};
use xshell_protocol::ring::relay::contract;
use xshell_protocol::ring::{DeviceKeys, Role as RingRole, SignKey};
use xshelld::server::{Config, Role, ServerHandle, TestHook, TestPoint};

const PEER: &[&str] = &["agent.peer"];

fn caller(t: Uuid) -> PeerCaller {
    PeerCaller {
        terminal: t,
        run: 1,
        name: None,
        agent: None,
        generation: None,
    }
}

fn peer_op(t: Uuid) -> ClientMsg {
    ClientMsg::PeerOp {
        caller: Some(caller(t)),
        write: None,
        op: AgentOp::Whoami,
    }
}

fn code(e: &str) -> &str {
    e.split_once(": ").map_or(e, |(c, _)| c)
}

/// A Daemon behind the test Relay, and a fake Daemon member `other` of its Ring with a
/// Connector of its own.
fn peer_setup(tweak: impl FnOnce(&mut Config)) -> (Setup, Arc<DeviceKeys>, Peer) {
    let mut s = setup_with(tweak);
    let other = contract::keys();
    let next = s.ring.add(&other, RingRole::Daemon);
    let (c, _) = contract::connect(&s.r.target(), &s.ring.chain, s.ring.desk.clone());
    c.publish_roster(&next).unwrap();
    let peer = Peer::new(&s.r, &s.ring.chain, &other);
    (s, other, peer)
}

/// Blocks Peer workers whose caller is `held` while `hold` is set.
fn holding(held: Uuid, hold: Arc<AtomicBool>) -> TestHook {
    TestHook(Arc::new(move |t, point| {
        if point == TestPoint::PeerWorker && t == held {
            while hold.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        false
    }))
}

#[test]
fn peer_gets_no_terminals_or_broadcasts() {
    let (s, _, peer) = peer_setup(fast);
    let (mut p, _session) = peer_client(&peer.sessions, &s.daemon, PEER);
    // While it is connected, a Desktop opens a shell and an agent Terminal, types, renames
    // and closes them.
    let project = s.h.project("p");
    let fake = Fake::in_dir(&project);
    let _reaper = FakeReaper(fake.pids_log.clone());
    let mut d = Client::in_process(&s.srv, Role::Desktop);
    let (sh, agent) = (Uuid::new_v4(), Uuid::new_v4());
    d.open(sh, sh_spec(&project));
    d.open(agent, claude_spec(&project, None));
    d.attach(sh);
    d.marker(sh, "peerless");
    let mut meta = serde_json::Map::new();
    meta.insert("title".into(), json!("renamed"));
    d.request(&ClientMsg::TermUpdate {
        terminal: sh,
        session_id: None,
        meta: Some(meta),
    })
    .unwrap();
    for t in [sh, agent] {
        d.request(&ClientMsg::TermClose { terminal: t }).unwrap();
    }
    d.terminals_where(|l| l.is_empty());
    // Then its one request.
    let e = p.request(&peer_op(Uuid::new_v4())).unwrap_err();
    assert_eq!(code(&e), "unsupported", "{e}");
    p.drain_for(Duration::from_millis(500));
    // The complete stream it received: the hello and that answer, nothing else.
    let got = p.summary();
    assert_eq!(got.len(), 2, "{got:#?}");
    assert!(got[0].starts_with("Hello("), "{got:#?}");
    assert!(got[1].starts_with("Res("), "{got:#?}");
    assert!(p.out.is_empty());
}

#[test]
fn peer_without_capability_closed() {
    let (s, _, peer) = peer_setup(fast);
    // An ordinary client hello (as a Desktop's) from a Daemon member: not a Peer client.
    let (mut c, session) = peer_client(&peer.sessions, &s.daemon, &["call", "term"]);
    let m = c.expect_msg("error", |m| matches!(m, ServerMsg::Error { .. }));
    assert!(
        matches!(&m, ServerMsg::Error { code, message } if code == "needs_update" && message.starts_with("needs_update: ")),
        "{m:?}"
    );
    c.expect_eof();
    assert!(session.wait_closed(T));
    assert!(!session.is_killed());
    // No `terminals` came before the error.
    assert!(!c.summary().iter().any(|m| m.starts_with("Terminals")));
    // And a Daemon that does not serve Peers (hidden capability) refuses a Peer hello alike.
    let (s2, _, peer2) = peer_setup(|c| {
        fast(c);
        c.hide_capabilities = vec!["agent.peer".into()];
    });
    let (mut c, session) = peer_client(&peer2.sessions, &s2.daemon, PEER);
    let m = c.expect_msg("error", |m| matches!(m, ServerMsg::Error { .. }));
    assert!(
        matches!(&m, ServerMsg::Error { code, .. } if code == "needs_update"),
        "{m:?}"
    );
    assert!(session.wait_closed(T));
    drop(s);
}

#[test]
fn peer_allowlist_over_wire() {
    let (s, _, peer) = peer_setup(fast);
    let (mut p, _session) = peer_client(&peer.sessions, &s.daemon, PEER);
    let project = s.h.project("p");
    let t = Uuid::new_v4();
    let refused = [
        ("term.open", open_msg(t, sh_spec(&project))),
        (
            "call",
            ClientMsg::Call {
                method: "list_dir".into(),
                params: json!({ "path": project }),
            },
        ),
        (
            "term.input",
            ClientMsg::TermInput {
                terminal: t,
                data: "id\n".into(),
                handled_completion_id: None,
            },
        ),
        (
            "agent.op",
            ClientMsg::AgentOp {
                caller: None,
                op: AgentOp::Whoami,
            },
        ),
        (
            "term.rights",
            ClientMsg::TermRights {
                terminal: t,
                change: RightsChange::Control { on: true },
            },
        ),
        (
            "ring.control",
            ClientMsg::RingControl {
                change: xshell_protocol::peer::ControlChange::List,
            },
        ),
        ("daemon.upgrade", ClientMsg::DaemonUpgrade),
        (
            "session.subscribe",
            ClientMsg::SessionSubscribe {
                terminal: t,
                limit: None,
            },
        ),
        (
            "hello",
            ClientMsg::Hello(xshell_protocol::msg::Hello {
                protocol: range(1, 1),
                version: "test".into(),
                capabilities: vec!["agent.peer".into()],
                build: None,
                desktop: None,
            }),
        ),
        ("ring.identity", ClientMsg::RingIdentity),
    ];
    for (name, m) in refused {
        let e = p.request(&m).unwrap_err();
        assert!(
            e.starts_with(&format!("unsupported: forbidden for peer: {name};")),
            "{name}: {e}"
        );
    }
    // Nothing happened: no Terminal was opened.
    let mut d = Client::in_process(&s.srv, Role::Desktop);
    d.drain_for(Duration::from_millis(200));
    assert!(d.request(&ClientMsg::TermAttach { terminal: t }).is_err());
    // The three it may send reach the rights engine, each with its exact answer.
    let e = p.request(&peer_op(Uuid::new_v4())).unwrap_err();
    assert!(
        e.starts_with("unsupported: ") && e.contains("whoami is not served"),
        "{e}"
    );
    // The remote open (review P6) reaches it like any other operation: no Control here.
    let e = p
        .request(&ClientMsg::PeerOp {
            caller: Some(caller(Uuid::new_v4())),
            write: None,
            op: AgentOp::OpenOn {
                host: s.daemon.to_b64(),
                agent: "claude".into(),
                project: project.to_string_lossy().into_owned(),
                params: vec![],
                first_message: None,
                skip_permissions: None,
            },
        })
        .unwrap_err();
    assert_eq!(code(&e), "no_right", "{e}");
    let v = p
        .request(&ClientMsg::PeerForget {
            terminals: vec![Uuid::new_v4()],
            control: true,
            links: true,
        })
        .unwrap();
    assert_eq!(v, json!({"forgot": 0}));
    let v = p
        .request(&ClientMsg::PeerLinks { holders: vec![] })
        .unwrap();
    assert_eq!(v, json!({"links": []}));
    // Too many Terminals in one request.
    let e = p
        .request(&ClientMsg::PeerLinks {
            holders: vec![Uuid::nil(); 257],
        })
        .unwrap_err();
    assert_eq!(code(&e), "bad_request", "{e}");
}

/// Review of B1, finding 7: a Peer's first frame (its hello) is read with the hello limit.
#[test]
fn peer_hello_over_the_hello_limit_is_refused() {
    let (s, _, peer) = peer_setup(fast);
    let session = peer.sessions.open(&s.daemon).unwrap();
    let mut c = Client::from_io(session.try_clone(), session.try_clone());
    let mut caps = vec!["agent.peer".to_string()];
    caps.extend((0..2000).map(|i| format!("padding-{i:08}")));
    assert!(serde_json::to_vec(&caps).unwrap().len() > PEER_HELLO_MAX);
    c.send(
        &ClientMsg::Hello(xshell_protocol::msg::Hello {
            protocol: range(1, 1),
            version: "test".into(),
            capabilities: caps,
            build: None,
            desktop: None,
        }),
        None,
    );
    let m = c.expect_msg("error", |m| matches!(m, ServerMsg::Error { .. }));
    assert!(
        matches!(&m, ServerMsg::Error { code, .. } if code == "expected_hello"),
        "{m:?}"
    );
    assert!(session.wait_closed(T));
    assert_eq!(s.srv.peer_connections(), 0);
}

/// A Desktop or a Mobile that lists `agent.peer` stays what its Roster entry says (E8).
#[test]
fn ordinary_roles_never_become_peers() {
    let s = setup();
    for (keys, refusal) in [
        (
            &s.desk2,
            "unsupported: peer requests are carried only by a Peer connection",
        ),
        (&s.mobile, "forbidden for mobile: peer.op"),
    ] {
        let peer = Peer::new(&s.r, &s.ring.chain, keys);
        let session = peer.sessions.open(&s.daemon).unwrap();
        let mut c = Client::from_io(session.try_clone(), session);
        // A Desktop or Mobile hello, `terminals` included.
        c.hello_with(range(1, 1), &["call", "term", "agent.peer"]);
        let e = c.request(&peer_op(Uuid::new_v4())).unwrap_err();
        assert!(e.starts_with(refusal), "{e}");
    }
}

#[test]
fn peer_inflight_and_frame_limits() {
    let held = Uuid::new_v4();
    let hold = Arc::new(AtomicBool::new(true));
    let hook = holding(held, hold.clone());
    let (s, _, peer) = peer_setup(|c| {
        fast(c);
        c.peer_inflight = 3;
        c.test_hook = Some(hook);
    });
    let (mut p, _session) = peer_client(&peer.sessions, &s.daemon, PEER);
    let ids: Vec<u64> = (0..3)
        .map(|_| {
            let id = p.request_id();
            p.send(&peer_op(held), Some(id));
            id
        })
        .collect();
    wait_until("three workers", T, || s.srv.peer_workers() == 3);
    let e = p.request(&peer_op(Uuid::new_v4())).unwrap_err();
    assert_eq!(code(&e), "limit_reached", "{e}");
    hold.store(false, Ordering::SeqCst);
    for id in ids {
        assert_eq!(code(&p.wait_res(id).unwrap_err()), "unsupported");
    }
    wait_until("no workers", T, || s.srv.peer_workers() == 0);
    // A frame just under the cap is read.
    let big = ClientMsg::PeerOp {
        caller: Some(PeerCaller {
            name: Some("x".repeat(PEER_FRAME_MAX - 4096)),
            ..caller(Uuid::new_v4())
        }),
        write: None,
        op: AgentOp::Whoami,
    };
    assert_eq!(code(&p.request(&big).unwrap_err()), "unsupported");
    // One over it is refused from its header, and the connection ends.
    let len = (PEER_FRAME_MAX as u32 + 1).to_be_bytes();
    p.send_raw(&[len[0], len[1], len[2], len[3], 0, b'{']);
    let m = p.expect_msg("error", |m| matches!(m, ServerMsg::Error { .. }));
    assert!(
        matches!(&m, ServerMsg::Error { code, .. } if code == "too_large"),
        "{m:?}"
    );
    p.expect_eof();
    wait_until("the Peer connection ended", T, || {
        s.srv.peer_connections() == 0
    });
}

#[test]
fn peer_workers_capped_per_host_across_sessions_and_rate_limited() {
    let held = Uuid::new_v4();
    let hold = Arc::new(AtomicBool::new(true));
    let hook = holding(held, hold.clone());
    let (mut s, _, peer) = peer_setup(|c| {
        fast(c);
        c.peer_inflight = 8;
        c.peer_host_workers = 2;
        c.peer_ops_per_minute = 4;
        c.test_hook = Some(hook);
    });
    // A second fake Daemon member.
    let third = contract::keys();
    let next = s.ring.add(&third, RingRole::Daemon);
    let (c, _) = contract::connect(&s.r.target(), &s.ring.chain, s.ring.desk.clone());
    c.publish_roster(&next).unwrap();
    let other_host = Peer::new(&s.r, &s.ring.chain, &third);

    let (mut a, session_a) = peer_client(&peer.sessions, &s.daemon, PEER);
    for _ in 0..2 {
        let id = a.request_id();
        a.send(&peer_op(held), Some(id));
    }
    wait_until("two workers", T, || s.srv.peer_workers() == 2);
    let e = a.request(&peer_op(Uuid::new_v4())).unwrap_err();
    assert_eq!(code(&e), "limit_reached", "{e}");
    // The session ends; its workers (stuck) still count for that Host in the next one.
    session_a.close("bye");
    wait_until("session A served no more", T, || {
        s.srv.peer_connections() == 0
    });
    assert_eq!(s.srv.peer_workers(), 2);
    let (mut b, _session_b) = peer_client(&peer.sessions, &s.daemon, PEER);
    let e = b.request(&peer_op(Uuid::new_v4())).unwrap_err();
    assert_eq!(code(&e), "limit_reached", "{e}");
    // Another Host is not held back by it.
    let (mut o, _session_o) = peer_client(&other_host.sessions, &s.daemon, PEER);
    assert_eq!(
        code(&o.request(&peer_op(Uuid::new_v4())).unwrap_err()),
        "unsupported"
    );
    hold.store(false, Ordering::SeqCst);
    wait_until("no workers", T, || s.srv.peer_workers() == 0);
    // Refusals are not counted: 2 admitted for this Host so far; 2 more fit in the minute.
    for _ in 0..2 {
        assert_eq!(
            code(&b.request(&peer_op(Uuid::new_v4())).unwrap_err()),
            "unsupported"
        );
    }
    let e = b.request(&peer_op(Uuid::new_v4())).unwrap_err();
    assert_eq!(code(&e), "rate_limited", "{e}");
    assert!(AgentError::parse(&e).retry_after_ms().is_some(), "{e}");
}

/// E9: a long operation keeps the connection past the idle threshold; the session's end
/// cancels it at once. With nothing in flight, the connection idles out.
#[test]
fn session_cut_cancels_the_serving_workers() {
    let waiting = Uuid::new_v4();
    let (s, _, peer) = peer_setup(|c| {
        fast(c);
        c.peer_idle_responder = Duration::from_millis(300);
        c.test_hook = Some(TestHook(Arc::new(move |t, point| {
            point == TestPoint::PeerWorker && t == waiting
        })));
    });
    let (mut p, session) = peer_client(&peer.sessions, &s.daemon, PEER);
    let id = p.request_id();
    p.send(&peer_op(waiting), Some(id));
    wait_until("one worker", T, || s.srv.peer_workers() == 1);
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(s.srv.peer_connections(), 1, "idled out with work in flight");
    assert_eq!(s.srv.peer_workers(), 1);
    let cut = Instant::now();
    session.abort("cut");
    wait_until("the worker was cancelled", T, || s.srv.peer_workers() == 0);
    // Well under the 30 s the test worker would otherwise wait (3 s was too tight for a
    // loaded crate-wide run: 4.0 s once).
    assert!(
        cut.elapsed() < Duration::from_secs(10),
        "{:?}",
        cut.elapsed()
    );
    wait_until("the connection ended", T, || s.srv.peer_connections() == 0);
    // Nothing in flight: closed by the Daemon after the idle threshold.
    let (_p, session) = peer_client(&peer.sessions, &s.daemon, PEER);
    assert!(session.wait_closed(Duration::from_secs(3)));
    assert!(!session.is_killed());
}

/// Review of B1, finding 4: refusals echo nothing a Peer wrote, and every frame counts
/// against the connection's traffic budget before it is decoded, refused or not.
#[test]
fn refused_traffic_is_budgeted_and_echoes_nothing() {
    let (s, _, peer) = peer_setup(|c| {
        fast(c);
        c.peer_frames_per_minute = 20;
    });
    let (mut p, session) = peer_client(&peer.sessions, &s.daemon, PEER);
    let secret = "PEER-WROTE-THIS".repeat(50);
    // An unknown type and a known type with bad fields.
    let id = p.request_id();
    p.send_json(&json!({"t": secret, "id": id}));
    let e = p.wait_res(id).unwrap_err();
    assert!(!e.contains("PEER-WROTE"), "{e}");
    assert!(e.len() < 200, "{e}");
    let id = p.request_id();
    p.send_json(&json!({"t": "peer.op", "id": id, "op": secret}));
    let e = p.wait_res(id).unwrap_err();
    assert!(e.starts_with("bad_request: invalid peer.op"), "{e}");
    assert!(!e.contains("PEER-WROTE"), "{e}");
    // Refused messages count too: exactly the budget is answered, each one checked before
    // the next is sent; the frame past it ends the connection.
    for _ in 2..20 {
        let id = p.request_id();
        p.send(&ClientMsg::RingIdentity, Some(id));
        let e = p.wait_res(id).unwrap_err();
        assert!(
            e.starts_with("unsupported: forbidden for peer: ring.identity"),
            "{e}"
        );
    }
    let answered = p.summary().iter().filter(|m| m.starts_with("Res(")).count();
    assert_eq!(answered, 20, "{:?}", p.summary());
    let id = p.request_id();
    p.send(&ClientMsg::RingIdentity, Some(id));
    assert!(session.wait_closed(T));
    p.drain_for(Duration::from_millis(300));
    assert!(
        !p.summary()
            .iter()
            .any(|m| m.contains(&format!("id: {id},")) && m.starts_with("Res(")),
        "the frame past the budget was answered: {:?}",
        p.summary()
    );
    wait_until("the Peer connection ended", T, || {
        s.srv.peer_connections() == 0
    });
}

/// Review of B1, findings 1 and 8: a receiver-side hard cut (this Host ends the session, as
/// a revocation does) cancels a worker in flight at once, while the reader is still busy,
/// and a request read before the cut but not yet admitted is never dispatched or answered.
#[test]
fn receiver_hard_cut_fences_buffered_requests_and_cancels_at_once() {
    let (waiting, buffered) = (Uuid::new_v4(), Uuid::new_v4());
    let release = Arc::new(AtomicBool::new(false));
    let in_admit = Arc::new(AtomicBool::new(false));
    let dispatched = Arc::new(AtomicBool::new(false));
    let (r2, a2, d2) = (release.clone(), in_admit.clone(), dispatched.clone());
    let (s, _, peer) = peer_setup(move |c| {
        fast(c);
        c.test_hook = Some(TestHook(Arc::new(move |t, point| {
            if point == TestPoint::PeerAdmit && t == buffered {
                a2.store(true, Ordering::SeqCst);
                while !r2.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            if point == TestPoint::PeerWorker && t == buffered {
                d2.store(true, Ordering::SeqCst);
            }
            point == TestPoint::PeerWorker && t == waiting
        })));
    });
    let (mut p, session) = peer_client(&peer.sessions, &s.daemon, PEER);
    let first = p.request_id();
    p.send(&peer_op(waiting), Some(first));
    wait_until("one worker", T, || s.srv.peer_workers() == 1);
    let second = p.request_id();
    p.send(&peer_op(buffered), Some(second));
    wait_until("the reader holds the second request", T, || {
        in_admit.load(Ordering::SeqCst)
    });
    let cut = Instant::now();
    s.srv.peer_abort_inbound();
    // Cancelled by the session's end itself, though the reader has not looked yet.
    wait_until("the worker was cancelled", Duration::from_secs(3), || {
        s.srv.peer_workers() == 0
    });
    assert!(
        cut.elapsed() < Duration::from_secs(3),
        "{:?}",
        cut.elapsed()
    );
    release.store(true, Ordering::SeqCst);
    wait_until("the connection ended", T, || s.srv.peer_connections() == 0);
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !dispatched.load(Ordering::SeqCst),
        "a request buffered before the cut was dispatched"
    );
    assert_eq!(s.srv.peer_workers(), 0);
    // Nothing was answered: the session ended without a `res`.
    assert!(session.wait_closed(T));
    p.drain_for(Duration::from_millis(200));
    assert!(
        !p.summary().iter().any(|m| m.starts_with("Res(")),
        "{:?}",
        p.summary()
    );
}

// ---------------------------------------------------------------------------------------
// Two real Daemons in one Ring on a local workerd Relay.

fn peer_fast(c: &mut Config) {
    fast(c);
    c.peer_dial_backoff = Duration::from_millis(100);
}

struct Two {
    relay: workerd::Relay,
    _ha: TestHome,
    _hb: TestHome,
    a: ServerHandle,
    b: Option<ServerHandle>,
    ka: SignKey,
    kb: SignKey,
    ring: Ring,
}

impl Two {
    fn b(&self) -> &ServerHandle {
        self.b.as_ref().unwrap()
    }

    /// Publishes the Ring's head to the Relay, as its Desktop.
    fn publish(&self) {
        let (c, _) = contract::connect(
            &self.relay.target(),
            &self.ring.chain,
            self.ring.desk.clone(),
        );
        c.publish_roster(self.ring.chain.head()).unwrap();
    }
}

fn two(tweak_b: impl FnOnce(&mut Config)) -> Two {
    two_with(|_| {}, tweak_b)
}

fn two_with(tweak_a: impl FnOnce(&mut Config), tweak_b: impl FnOnce(&mut Config)) -> Two {
    let relay = workerd::Relay::start();
    let (ha, hb) = (TestHome::new(), TestHome::new());
    let a = start(&ha, |c| {
        peer_fast(c);
        tweak_a(c);
    });
    let b = start(&hb, |c| {
        peer_fast(c);
        tweak_b(c);
    });
    let (ka, na, _) = identity(&a);
    let (kb, nb, _) = identity(&b);
    let mut ring = Ring::new(&relay.url(), (ka, na));
    ring.add_keys(kb, nb, RingRole::Daemon);
    join(&a, &ring.chain);
    join(&b, &ring.chain);
    let t = Two {
        relay,
        _ha: ha,
        _hb: hb,
        a,
        b: Some(b),
        ka,
        kb,
        ring,
    };
    wait_until(
        "both Daemons see each other online",
        Duration::from_secs(20),
        || t.a.peer_online(&t.kb.to_b64()) && t.b().peer_online(&t.ka.to_b64()),
    );
    t
}

fn call(from: &ServerHandle, to: &SignKey) -> Result<Value, AgentError> {
    from.peer_call(
        &to.to_b64(),
        Some(caller(Uuid::new_v4())),
        AgentOp::Whoami,
        Duration::from_secs(10),
    )
}

fn unsupported(r: Result<Value, AgentError>) {
    let e = r.unwrap_err();
    assert_eq!(e.code, ErrorCode::Unsupported, "{e:?}");
    assert!(e.message.contains("whoami is not served"), "{e:?}");
}

#[test]
fn daemon_dials_daemon_through_the_relay() {
    let t = two(|_| {});
    unsupported(call(&t.a, &t.kb));
    assert_eq!(t.a.peer_links(), 1);
    assert_eq!(t.a.peer_dials(), 1);
    assert_eq!(t.b().peer_connections(), 1);
    // The link is reused.
    unsupported(call(&t.a, &t.kb));
    assert_eq!(t.a.peer_dials(), 1);
    // Not a Daemon of the Ring: its Desktop, a stranger, itself.
    for (k, want) in [
        (t.ring.desk.sign_key(), ErrorCode::UnknownHost),
        (contract::keys().sign_key(), ErrorCode::UnknownHost),
        (t.ka, ErrorCode::BadRequest),
    ] {
        assert_eq!(call(&t.a, &k).unwrap_err().code, want);
    }
    assert_eq!(t.a.peer_dials(), 1);
}

#[test]
fn an_idle_link_is_closed_and_dialed_again() {
    let t = two_with(
        |c| c.peer_idle_initiator = Duration::from_millis(300),
        |_| {},
    );
    unsupported(call(&t.a, &t.kb));
    assert_eq!(t.a.peer_links(), 1);
    // Closed in order: B's side of it ends too.
    wait_until("the idle link closed", T, || {
        t.a.peer_links() == 0 && t.b().peer_connections() == 0
    });
    // The next call dials again (the old session closed first: no `ALREADY_OPEN`).
    unsupported(call(&t.a, &t.kb));
    assert_eq!(t.a.peer_dials(), 2);
}

#[test]
fn both_directions_at_once_with_single_flight_dialing() {
    let t = two(|_| {});
    let t = Arc::new(t);
    let threads: Vec<_> = (0..16)
        .map(|i| {
            let t = t.clone();
            std::thread::spawn(move || {
                let (from, to) = if i % 2 == 0 {
                    (&t.a, t.kb)
                } else {
                    (t.b(), t.ka)
                };
                call(from, &to)
            })
        })
        .collect();
    for th in threads {
        unsupported(th.join().unwrap());
    }
    // One dial each way, shared by eight concurrent callers; both directions live.
    assert_eq!(t.a.peer_dials(), 1);
    assert_eq!(t.b().peer_dials(), 1);
    assert_eq!(t.a.peer_links(), 1);
    assert_eq!(t.b().peer_links(), 1);
    assert_eq!(t.a.peer_connections(), 1);
    assert_eq!(t.b().peer_connections(), 1);
    // And requests on each still go through.
    unsupported(call(&t.a, &t.kb));
    unsupported(call(t.b(), &t.ka));
}

#[test]
fn host_offline_without_dialing_and_after_the_peer_stops() {
    let mut t = two(|_| {});
    // A Daemon member that never connected.
    let c = contract::keys();
    t.ring.add(&c, RingRole::Daemon);
    t.publish();
    wait_until("A learned the third Daemon", T, || {
        call(&t.a, &c.sign_key()).map_err(|e| e.code) != Err(ErrorCode::UnknownHost)
    });
    let e = call(&t.a, &c.sign_key()).unwrap_err();
    assert_eq!(e.code, ErrorCode::HostOffline, "{e:?}");
    assert_eq!(t.a.peer_dials(), 0);
    // B serves, then stops.
    unsupported(call(&t.a, &t.kb));
    assert_eq!(t.a.peer_dials(), 1);
    t.b.take().unwrap().shutdown();
    wait_until("A sees B offline", Duration::from_secs(20), || {
        call(&t.a, &t.kb).is_err_and(|e| e.code == ErrorCode::HostOffline)
    });
    wait_until("the link was dropped", T, || t.a.peer_links() == 0);
    let dials = t.a.peer_dials();
    std::thread::sleep(Duration::from_millis(300));
    for _ in 0..3 {
        let e = call(&t.a, &t.kb).unwrap_err();
        assert_eq!(e.code, ErrorCode::HostOffline, "{e:?}");
    }
    assert_eq!(
        t.a.peer_dials(),
        dials,
        "dialed a Host the Relay says is offline"
    );
}

#[test]
fn host_needs_update() {
    let t = two(|c| c.hide_capabilities = vec!["agent.peer".into()]);
    let e = call(&t.a, &t.kb).unwrap_err();
    assert_eq!(e.code, ErrorCode::HostNeedsUpdate, "{e:?}");
    assert_eq!(e.message, "dev needs an update");
    // Remembered for the backoff, without dialing again.
    let e = call(&t.a, &t.kb).unwrap_err();
    assert_eq!(e.code, ErrorCode::HostNeedsUpdate, "{e:?}");
    assert_eq!(t.a.peer_dials(), 1);
    assert_eq!(t.a.peer_links(), 0);
}

#[test]
fn roster_removal_drops_the_sessions_both_ways() {
    let mut t = two(|_| {});
    unsupported(call(&t.a, &t.kb));
    unsupported(call(t.b(), &t.ka));
    assert_eq!((t.a.peer_links(), t.a.peer_connections()), (1, 1));
    assert_eq!((t.b().peer_links(), t.b().peer_connections()), (1, 1));
    let kb = t.kb;
    t.ring.next(|d| {
        d.remove(&kb);
    });
    t.publish();
    wait_until("A dropped both directions", Duration::from_secs(10), || {
        t.a.peer_links() == 0 && t.a.peer_connections() == 0
    });
    let e = call(&t.a, &t.kb).unwrap_err();
    assert_eq!(e.code, ErrorCode::UnknownHost, "{e:?}");
    wait_until("B lost both directions", Duration::from_secs(10), || {
        t.b().peer_links() == 0 && t.b().peer_connections() == 0
    });
    assert!(call(t.b(), &t.ka).is_err());
    assert_eq!(t.a.peer_asides(), 0);
}

/// Review of B1, findings 3 and 5: a call given up before it is sent sends nothing; a
/// change sent and not answered is `indeterminate` (a read: `host_offline`); a link that
/// leaves requests unanswered three times in a row is retired and its Host backed off.
#[test]
fn unanswered_and_cancelled_calls() {
    let (marked, held) = (Uuid::new_v4(), Uuid::new_v4());
    let admitted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hold = Arc::new(AtomicBool::new(true));
    let (a2, h2) = (admitted.clone(), hold.clone());
    let t = two_with(
        |c| c.peer_dial_backoff = Duration::from_secs(2),
        move |c| {
            c.test_hook = Some(TestHook(Arc::new(move |t, point| {
                if point == TestPoint::PeerAdmit && t == marked {
                    a2.fetch_add(1, Ordering::SeqCst);
                }
                if point == TestPoint::PeerWorker && t == held {
                    while h2.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                false
            })))
        },
    );
    unsupported(call(&t.a, &t.kb));
    let kb = t.kb.to_b64();
    let op = |who: Uuid, op: AgentOp| ClientMsg::PeerOp {
        caller: Some(caller(who)),
        write: None,
        op,
    };
    // Given up before it is sent: nothing reaches B.
    let cancel = AtomicBool::new(true);
    let e =
        t.a.peer_send(&kb, op(marked, AgentOp::Whoami), T, &cancel)
            .unwrap_err();
    assert_eq!(e.code, ErrorCode::Failed, "{e:?}");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        admitted.load(Ordering::SeqCst),
        0,
        "a cancelled call was sent"
    );
    // Sent, not answered: a change is uncertain, a read is offline.
    let remove = AgentOp::LinkRemove {
        holder: None,
        target: xshell_protocol::agent_control::TerminalArg::new(Uuid::new_v4().to_string()),
    };
    let no = AtomicBool::new(false);
    let ms = Duration::from_millis(400);
    let e = t.a.peer_send(&kb, op(held, remove), ms, &no).unwrap_err();
    assert_eq!(e.code, ErrorCode::Indeterminate, "{e:?}");
    let e =
        t.a.peer_send(&kb, op(held, AgentOp::Whoami), ms, &no)
            .unwrap_err();
    assert_eq!(e.code, ErrorCode::HostOffline, "{e:?}");
    assert_eq!(t.a.peer_links(), 1);
    // The third in a row: the link is retired and B backed off, without a dial.
    let e =
        t.a.peer_send(&kb, op(held, AgentOp::Whoami), ms, &no)
            .unwrap_err();
    assert_eq!(e.code, ErrorCode::HostOffline, "{e:?}");
    wait_until("the silent link was retired", T, || t.a.peer_links() == 0);
    let dials = t.a.peer_dials();
    let e = call(&t.a, &t.kb).unwrap_err();
    assert!(e.message.contains("does not answer"), "{e:?}");
    assert_eq!(t.a.peer_dials(), dials);
    // After the backoff, B is dialed again.
    hold.store(false, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(2100));
    unsupported(call(&t.a, &t.kb));
    assert_eq!(t.a.peer_dials(), dials + 1);
}
