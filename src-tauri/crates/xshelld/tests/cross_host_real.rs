#![cfg(target_os = "linux")]
//! The Desktop's sequences for rights across Hosts (slice 5 Part C, `xshell_hostlink::
//! cross_host`) against two REAL Daemons in one Ring on a local workerd Relay (needs
//! `WORKERD` and `XSHELL_ADOPTION_RELAY_DIR`, see `desktop/workerd.rs`; never the production
//! Relay). The port speaks the Daemon wire as a Desktop client of each Daemon: `term.rights`,
//! `ring.control` and the authoritative `term.rights.read` every decision is taken on.

mod common;
#[path = "desktop/workerd.rs"]
#[allow(dead_code)]
mod workerd;

use common::ring::*;
use common::*;
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_core::launch::LaunchSpec;
use xshell_hostlink::cross_host::{
    CrossHost, HostPort, LinkChange, LinkEnds, PortHost, RightsRead, Store,
};
use xshell_hostlink::RightsError;
use xshell_protocol::agent_control::{RightsChange, TerminalRef, TerminalRights};
use xshell_protocol::msg::{ClientMsg, OpenSpec};
use xshell_protocol::peer::{ControlChange, ControlHolders};
use xshell_protocol::ring::{Role as RingRole, SignKey};
use xshelld::server::{Config, Role, ServerHandle};

const AGENT: &str = r#"echo $! >> pids.log
: > started
while :; do sleep 1; done
"#;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

struct Two {
    _relay: workerd::Relay,
    ha: TestHome,
    hb: TestHome,
    a: ServerHandle,
    b: ServerHandle,
    ka: SignKey,
    kb: SignKey,
}

fn two() -> Two {
    shared_fake_agents();
    let relay = workerd::Relay::start();
    let (ha, hb) = (TestHome::new(), TestHome::new());
    let tune = |c: &mut Config| {
        fast(c);
        c.peer_dial_backoff = ms(100);
        c.peer_owed_retry = ms(200);
    };
    let a = start(&ha, tune);
    let b = start(&hb, tune);
    let (ka, na, _) = identity(&a);
    let (kb, nb, _) = identity(&b);
    let mut ring = Ring::new(&relay.url(), (ka, na));
    ring.add_keys(kb, nb, RingRole::Daemon);
    join(&a, &ring.chain);
    join(&b, &ring.chain);
    wait_until("both Daemons see each other online", ms(20_000), || {
        a.peer_online(&kb.to_b64()) && b.peer_online(&ka.to_b64())
    });
    Two {
        _relay: relay,
        ha,
        hb,
        a,
        b,
        ka,
        kb,
    }
}

/// A fake Claude Terminal on the Daemon of `desk`.
fn agent(h: &TestHome, desk: &mut Client, name: &str) -> (Uuid, FakeReaper) {
    let cwd: PathBuf = h.project(name);
    fs::write(cwd.join("agent.sh"), AGENT).unwrap();
    let sid = Uuid::new_v4().to_string();
    claude_history(h, &cwd, &sid);
    let id = Uuid::new_v4();
    desk.request(&ClientMsg::TermOpen {
        spec: OpenSpec {
            terminal: id,
            launch: LaunchSpec {
                agent: Some("claude".into()),
                shell_mode: Some("claude".into()),
                session_id: Some(sid),
                cwd: cwd.to_string_lossy().into_owned(),
                ..Default::default()
            },
            cols: 100,
            rows: 30,
            meta: Default::default(),
            first_message: None,
            adopt_existing: false,
        },
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !cwd.join("started").exists() {
        assert!(Instant::now() < deadline, "the fake agent did not start");
        std::thread::sleep(ms(20));
    }
    (id, FakeReaper(cwd.join("pids.log")))
}

/// The Desktop's view of the two Daemons: one Desktop client per Host.
struct Port {
    hosts: Vec<(PortHost, Mutex<Client>)>,
    /// The agent Terminals each Host lists, as the tick reads them: (Host id, Terminal).
    listed: Mutex<Vec<(String, Uuid)>>,
}

fn rights_error(e: String) -> RightsError {
    match e.split_once(": ") {
        Some((code, message)) if code.chars().all(|c| c.is_ascii_lowercase() || c == '_') => {
            RightsError {
                code: code.into(),
                message: message.into(),
            }
        }
        _ => RightsError {
            code: "failed".into(),
            message: e,
        },
    }
}

impl Port {
    fn call(&self, id: &str, msg: &ClientMsg) -> Result<Value, RightsError> {
        let (_, c) = self
            .hosts
            .iter()
            .find(|(h, _)| h.id == id)
            .expect("a known Host");
        c.lock().unwrap().request(msg).map_err(rights_error)
    }
}

impl HostPort for Port {
    fn hosts(&self) -> Vec<PortHost> {
        self.hosts.iter().map(|(h, _)| h.clone()).collect()
    }
    fn ready(&self, _id: &str) -> Result<(), RightsError> {
        Ok(())
    }
    fn read_rights(&self, id: &str, terminal: Uuid) -> Result<Option<RightsRead>, RightsError> {
        match self.call(id, &ClientMsg::TermRightsRead { terminal }) {
            Ok(v) => RightsRead::from_daemon(serde_json::from_value(v).unwrap()).map(Some),
            Err(e) if e.code == "unknown_terminal" => Ok(None),
            Err(e) => Err(e),
        }
    }
    fn term_rights(
        &self,
        id: &str,
        terminal: Uuid,
        change: RightsChange,
    ) -> Result<TerminalRights, RightsError> {
        self.call(id, &ClientMsg::TermRights { terminal, change })
            .map(|v| serde_json::from_value(v).unwrap())
    }
    fn ring_control(&self, id: &str, change: ControlChange) -> Result<Value, RightsError> {
        self.call(id, &ClientMsg::RingControl { change })
    }
    fn control_removed(
        &self,
        id: &str,
        terminal: Uuid,
        host: &str,
        generation: u64,
    ) -> Result<bool, RightsError> {
        self.call(
            id,
            &ClientMsg::TermControlRemoved {
                terminal,
                host: host.into(),
                generation,
            },
        )
        .map(|v| v["cleared"].as_bool().unwrap_or(false))
    }
    fn control_sent(
        &self,
        id: &str,
        terminal: Uuid,
        host: &str,
        generation: u64,
    ) -> Result<(), RightsError> {
        self.call(
            id,
            &ClientMsg::TermControlSent {
                terminal,
                host: host.into(),
                generation,
            },
        )
        .map(|_| ())
    }
    fn terminals(&self, id: &str) -> Vec<Uuid> {
        self.listed
            .lock()
            .unwrap()
            .iter()
            .filter(|(h, _)| h == id)
            .map(|(_, t)| *t)
            .collect()
    }
}

fn port(t: &Two) -> Port {
    let host = |id: &str, key: &SignKey, srv: &ServerHandle| {
        let c = Client::in_process(srv, Role::Desktop);
        (
            PortHost {
                id: id.into(),
                key: key.to_b64(),
                name: id.into(),
            },
            Mutex::new(c),
        )
    };
    Port {
        hosts: vec![host("a", &t.ka, &t.a), host("b", &t.kb, &t.b)],
        listed: Mutex::new(Vec::new()),
    }
}

fn read(p: &Port, id: &str, t: Uuid) -> RightsRead {
    p.read_rights(id, t).unwrap().expect("listed")
}

/// A Link A:T1 → B:T2 given and removed by the Desktop's sequence: B's record (the
/// authority) has it with the revision our write made, A has the display copy; the removal
/// leaves B's tombstone at the next revision and drops A's copy.
#[test]
fn a_link_across_hosts_is_added_and_removed_on_real_daemons() {
    let t = two();
    let (mut da, mut db) = (
        Client::in_process(&t.a, Role::Desktop),
        Client::in_process(&t.b, Role::Desktop),
    );
    let (t1, _ra) = agent(&t.ha, &mut da, "holder");
    let (t2, _rb) = agent(&t.hb, &mut db, "target");
    let p = port(&t);
    let x = CrossHost::new(p, Store::memory());
    let ends = LinkEnds {
        holder_host: "a".into(),
        holder: t1,
        target_host: "b".into(),
        target: t2,
    };
    let holder = TerminalRef {
        host: Some(t.ka.to_b64()),
        terminal: t1,
    };
    let done = x
        .link(
            &ends,
            LinkChange::Add {
                answer_prompts: false,
                request: None,
                rev: Some(0),
            },
        )
        .unwrap();
    assert_eq!(done.holder_error, None);
    let g = read(&x.port, "b", t2);
    let l = g
        .rights
        .inbound
        .iter()
        .find(|l| l.holder == holder)
        .expect("on B");
    assert_eq!(l.rev, 1);
    assert!(l.write.is_some());
    let h = read(&x.port, "a", t1);
    assert!(
        h.rights.links.iter().any(|l| l.target.terminal == t2),
        "{h:?}"
    );

    // Removing names the revision the person saw; a stale one is refused untouched.
    let e = x
        .link(&ends, LinkChange::Remove { rev: Some(0) })
        .unwrap_err();
    assert_eq!(e.code, "conflict", "{e:?}");
    let done = x.link(&ends, LinkChange::Remove { rev: Some(1) }).unwrap();
    assert!(!done.pending, "{done:?}");
    let g = read(&x.port, "b", t2);
    assert!(g.rights.inbound.iter().all(|l| l.holder != holder));
    assert_eq!(
        g.rights
            .removed
            .iter()
            .find(|r| r.holder == holder)
            .map(|r| r.rev),
        Some(2)
    );
    let h = read(&x.port, "a", t1);
    assert!(
        h.rights.links.iter().all(|l| l.target.terminal != t2),
        "{h:?}"
    );
    assert!(x.view().removals.is_empty());

    // Removing it again finds no Link: B still takes a tombstone at the next revision (a
    // fence no delayed Add at revision 2 passes).
    let done = x.link(&ends, LinkChange::Remove { rev: Some(2) }).unwrap();
    assert!(!done.pending, "{done:?}");
    let g = read(&x.port, "b", t2);
    assert_eq!(
        g.rights
            .removed
            .iter()
            .find(|r| r.holder == holder)
            .map(|r| r.rev),
        Some(3)
    );
}

/// Control of A:T1 across Hosts on and off through the Desktop's sequence: on A, which
/// issues the generation, and in B's record under that generation; then off on A, which owes
/// the removal to B until the Desktop delivered it there and acknowledged it on A. Turning it
/// on again uses A's next generation.
#[test]
fn control_across_hosts_on_and_off_on_real_daemons() {
    let t = two();
    let mut da = Client::in_process(&t.a, Role::Desktop);
    let (t1, _ra) = agent(&t.ha, &mut da, "holder");
    let x = CrossHost::new(port(&t), Store::memory());
    let holder = TerminalRef {
        host: Some(t.ka.to_b64()),
        terminal: t1,
    };
    let list = |x: &CrossHost<Port>| -> ControlHolders {
        serde_json::from_value(x.port.ring_control("b", ControlChange::List).unwrap()).unwrap()
    };
    let on = x.control("a", t1, true, None).unwrap();
    assert!(
        on.hosts
            .iter()
            .all(|h| h.state == xshell_hostlink::cross_host::HostState::Done),
        "{on:?}"
    );
    let held = read(&x.port, "a", t1).held.expect("heldControl");
    assert!(held.on);
    assert_eq!(held.generation, on.generation, "A's generation");
    let l = list(&x);
    let held = l.holders.iter().find(|c| c.holder == holder).expect("on B");
    assert_eq!(held.generation, on.generation);

    let off = x.control("a", t1, false, None).unwrap();
    assert_eq!(off.generation, on.generation);
    let held = read(&x.port, "a", t1).held.expect("heldControl");
    assert!(!held.on);
    assert!(held.owed.is_empty(), "delivered and acknowledged: {held:?}");
    let l = list(&x);
    assert!(l.holders.iter().all(|c| c.holder != holder));
    let gone = l
        .removed
        .iter()
        .find(|c| c.holder == holder)
        .expect("B's tombstone");
    assert_eq!(gone.generation, on.generation);
    assert!(!x.store.state().has_pending());

    let again = x.control("a", t1, true, None).unwrap();
    assert!(again.generation > on.generation);
    assert!(list(&x)
        .holders
        .iter()
        .any(|c| c.holder == holder && c.generation == again.generation));
    x.control("a", t1, false, None).unwrap();
}

/// Last review, B, on real Daemons: a Mobile turns Control of A:T1 on (on A only). A Desktop
/// that never touched it spreads A's generation to B at its next tick (registered on A
/// first); a Mobile's Off is owed to B by A and delivered by the next tick.
#[test]
fn a_mobiles_control_on_reaches_the_other_host_at_the_next_tick_on_real_daemons() {
    let t = two();
    let mut da = Client::in_process(&t.a, Role::Desktop);
    let (t1, _ra) = agent(&t.ha, &mut da, "holder");
    let x = CrossHost::new(port(&t), Store::memory());
    x.port.listed.lock().unwrap().push(("a".into(), t1));
    let holder = TerminalRef {
        host: Some(t.ka.to_b64()),
        terminal: t1,
    };
    let mut mobile = Client::in_process_raw(&t.a, Role::Mobile);
    mobile.hello_with(range(1, 1), &["call", "term", "term.rights.mobile"]);
    let mobile_control = |m: &mut Client, on| {
        m.request(&ClientMsg::TermRights {
            terminal: t1,
            change: RightsChange::Control { on },
        })
        .unwrap();
    };
    mobile_control(&mut mobile, true);
    let generation = read(&x.port, "a", t1).held.unwrap().generation;
    let on_b = |x: &CrossHost<Port>| -> Option<u64> {
        let l: ControlHolders =
            serde_json::from_value(x.port.ring_control("b", ControlChange::List).unwrap()).unwrap();
        l.holders
            .into_iter()
            .find(|c| c.holder == holder)
            .map(|c| c.generation)
    };
    assert_eq!(on_b(&x), None);
    // A's membership of B may still be binding: a tick or a few.
    let deadline = Instant::now() + Duration::from_secs(30);
    while on_b(&x) != Some(generation) {
        assert!(Instant::now() < deadline, "B never got it");
        x.deliver_held();
        std::thread::sleep(ms(100));
    }
    mobile_control(&mut mobile, false);
    assert_eq!(x.deliver_held(), 1);
    assert_eq!(on_b(&x), None);
    assert!(read(&x.port, "a", t1).held.unwrap().owed.is_empty());
}
