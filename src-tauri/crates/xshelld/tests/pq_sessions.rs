#![cfg(unix)]
//! ADR-0021 release A end to end: an actual Daemon, the release-A responder, behind the
//! production Relay on a local workerd, reached by Ring peers that open the hybrid
//! post-quantum profile v2 (what release B's initiators will do) and by ones that still open
//! v1. Each session carries the xshell protocol with the peer's Roster role.
//! Needs `WORKERD` and `XSHELL_ADOPTION_RELAY_DIR` (see `desktop/workerd.rs`).

mod common;
#[path = "desktop/workerd.rs"]
#[allow(dead_code)]
mod workerd;

use common::ring::*;
use common::*;
use serde_json::json;
use xshell_protocol::ring::noise::Version;
use xshell_protocol::ring::relay::contract;
use xshell_protocol::ring::Role as RingRole;

const FORBIDDEN: &str = "forbidden for mobile";

#[test]
fn v2_and_v1_initiators_reach_a_release_a_daemon_over_workerd() {
    let relay = workerd::Relay::start();
    let h = TestHome::new();
    let srv = start(&h, fast);
    let (daemon, noise, _) = identity(&srv);
    let mut ring = Ring::new(&relay.url(), (daemon, noise));
    let (mobile, desk2, other_daemon) = (contract::keys(), contract::keys(), contract::keys());
    ring.add(&mobile, RingRole::Mobile);
    ring.add(&desk2, RingRole::Desktop);
    ring.add(&other_daemon, RingRole::Daemon);
    join(&srv, &ring.chain);
    let cwd = h.project("p").to_string_lossy().into_owned();

    // A Mobile opening v2: a Mobile connection, with the Mobile's limits.
    let phone = Peer::on(&relay.target(), &ring.chain, &mobile, Some(Version::V2));
    let s = phone.sessions.open(&daemon).expect("v2 session opens");
    assert_eq!(s.version(), Version::V2);
    let mut c = Client::from_io(s.try_clone(), s);
    c.hello(range(1, 1));
    assert!(c.call("list_claude_projects", json!({})).is_ok());
    let e = c.call("list_dir", json!({ "path": cwd })).unwrap_err();
    assert!(e.starts_with(FORBIDDEN), "{e}");

    // A Desktop opening v2: a Desktop connection.
    let desk = Peer::on(&relay.target(), &ring.chain, &desk2, Some(Version::V2));
    let s = desk.sessions.open(&daemon).expect("v2 session opens");
    assert_eq!(s.version(), Version::V2);
    let mut d = Client::from_io(s.try_clone(), s);
    d.hello(range(1, 1));
    assert!(d.call("list_dir", json!({ "path": cwd })).is_ok());

    // The Ring's own Desktop with the release-A default (v1), to the same Daemon at the
    // same time.
    let classic = Peer::on(&relay.target(), &ring.chain, &ring.desk, None);
    let s = classic.sessions.open(&daemon).expect("v1 session opens");
    assert_eq!(s.version(), Version::V1);
    let mut v1 = Client::from_io(s.try_clone(), s);
    v1.hello(range(1, 1));
    assert!(v1.call("list_dir", json!({ "path": cwd })).is_ok());
    // The v2 sessions are unaffected by it.
    assert!(d.call("list_claude_projects", json!({})).is_ok());
    assert!(c.call("list_claude_projects", json!({})).is_ok());

    // A Daemon-role member opening v2 (ADR-0023, slice 5): the handshake succeeds, maps it
    // to `Daemon`, and the Daemon serves it as a Peer.
    let peer = Peer::on(
        &relay.target(),
        &ring.chain,
        &other_daemon,
        Some(Version::V2),
    );
    let (mut p, session) = peer_client(&peer.sessions, &daemon, &["agent.peer"]);
    assert_eq!(session.version(), Version::V2);
    assert_eq!(session.role(), RingRole::Daemon);
    let e = p
        .request(&xshell_protocol::msg::ClientMsg::PeerOp {
            caller: None,
            write: None,
            op: xshell_protocol::agent_control::AgentOp::Whoami,
        })
        .unwrap_err();
    // The user on another Host (`caller: null`) acts here only through listings.
    assert!(e.starts_with("person_only: "), "{e}");
    // A Peer may not `call`.
    let e = p.call("list_dir", json!({ "path": cwd })).unwrap_err();
    assert!(
        e.starts_with("unsupported: forbidden for peer: call"),
        "{e}"
    );
}
