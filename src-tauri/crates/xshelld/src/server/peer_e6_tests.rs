//! E6 (#177): Peer sessions follow EFFECTIVE membership. Same-head terminal evidence (no new
//! roster) that ends another Daemon's membership ends the Peer sessions with it in both
//! directions, drops the link and refuses new ones.
//!
//! A unit test because the evidence goes in through the Connector's test seam
//! (`test_observe_activity`, protocol feature `test-relay`, a dev-dependency feature), the
//! normal generation-fenced owner path. The evidence must be signed by the policy's activity
//! key, which a real Relay keeps to itself, and a real Relay judges only offline units
//! terminal; so two real Daemons run on the in-process test Relay that carries membership v2
//! as plain history (`membership_v2_history`), with an activity key the test holds. Never
//! the production Relay.
use super::{Config, Server, ServerHandle, TestHook, TestPoint};
use std::sync::Arc;
use std::time::{Duration, Instant};
use xshell_protocol::agent_control::{AgentError, AgentOp, ErrorCode};
use xshell_protocol::peer::PeerCaller;
use xshell_protocol::ring::activity::{policy_hash, ActivityEvidence, UnitActivity};
use xshell_protocol::ring::membership::{
    Enrollment, EnrollmentKind, Membership, RingPolicy, RosterChange,
};
use xshell_protocol::ring::relay::test_relay::{TestRelay, TestRelayOptions};
use xshell_protocol::ring::relay::{contract, ChainPin, RingTimeouts};
use xshell_protocol::ring::{
    b64, DeviceKeys, Member, NoiseKey, Role as RingRole, RosterChain, SignKey, SignedRoster,
};

fn wait_until(what: &str, within: Duration, f: impl Fn() -> bool) {
    let deadline = Instant::now() + within;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn start(home: &tempfile::TempDir) -> ServerHandle {
    start_with(home, None)
}

fn start_with(home: &tempfile::TempDir, hook: Option<TestHook>) -> ServerHandle {
    // Windows names the pipe per user, not per home: each test Daemon gets its own.
    #[cfg(windows)]
    let pipe = Some(std::path::PathBuf::from(format!(
        r"\\.\pipe\xshelld-test-{}",
        uuid::Uuid::new_v4().simple()
    )));
    #[cfg(not(windows))]
    let pipe: Option<std::path::PathBuf> = None;
    let paths = crate::paths::resolve(home.path(), None, pipe.as_deref());
    let mut c = Config::new(home.path().into(), paths);
    c.ring_backoff_unit = Duration::from_millis(10);
    c.ring_timeouts = RingTimeouts {
        connect: Duration::from_secs(5),
        ping_interval: Duration::from_millis(300),
        dead_after: Duration::from_secs(3),
        request: Duration::from_secs(2),
        bye: Duration::from_millis(800),
    };
    c.peer_dial_backoff = Duration::from_millis(100);
    c.test_hook = hook;
    // Never the real release server.
    c.get_base = "http://127.0.0.1:9".into();
    Server::start(c).unwrap()
}

fn keys_of(srv: &ServerHandle) -> (SignKey, NoiseKey) {
    let id = srv.d.ring.identity().unwrap();
    (
        SignKey::parse(id["signKey"].as_str().unwrap()).unwrap(),
        NoiseKey::parse(id["noiseKey"].as_str().unwrap()).unwrap(),
    )
}

fn unit(n: u8, kind: EnrollmentKind, keys: &[SignKey], at: u64) -> Enrollment {
    Enrollment {
        id: b64::encode(&[n; 32]),
        kind,
        members: keys.to_vec(),
        enrolled_at: at,
    }
}

/// A v1 Ring (Desktop `desk`, Daemons A and B) upgraded to v2: one unit each, with
/// `source` as the activity key, signed an hour ago.
fn ring(
    url: &str,
    desk: &DeviceKeys,
    source: &DeviceKeys,
    a: (SignKey, NoiseKey),
    b: (SignKey, NoiseKey),
) -> RosterChain {
    // An hour ago, so that the evidence's `last_active` is past the 30 s policy.
    let now = contract::now() - 3600;
    let g = SignedRoster::genesis(desk, desk.noise_key(), "desk", url, now).unwrap();
    let v2 = g
        .next(desk, now, |d| {
            d.add(Member::new("a", RingRole::Daemon, a.0, a.1, now));
            d.add(Member::new("b", RingRole::Daemon, b.0, b.1, now));
        })
        .unwrap();
    let mut r = v2.roster().clone();
    r.v = 2;
    r.version += 1;
    r.prev = Some(v2.hash());
    r.issued_at = now;
    r.set_membership(&Membership {
        enrollments: vec![
            unit(1, EnrollmentKind::LegacyDesktop, &[desk.sign_key()], now),
            unit(2, EnrollmentKind::Daemon, &[a.0], now),
            unit(3, EnrollmentKind::Daemon, &[b.0], now),
        ],
        retired: vec![],
        policy: RingPolicy {
            inactivity_seconds: Some(30),
            activity_key: source.sign_key(),
        },
        change: RosterChange::Upgrade { proofs: vec![] },
    });
    let u = r.sign(desk).unwrap();
    RosterChain::from_chain(vec![g, v2, u]).unwrap()
}

/// Activity evidence on `chain`'s head, signed by `source`, that B's unit has expired.
fn b_expired(chain: &RosterChain, source: &DeviceKeys, b: SignKey) -> String {
    let head = chain.head();
    let m = head.roster().membership().unwrap();
    let u = m.enrollments.iter().find(|u| u.members == [b]).unwrap();
    ActivityEvidence {
        ring_id: head.ring_id().clone(),
        relay_url: head.roster().relay_url.clone(),
        policy_head_hash: head.hash(),
        policy_hash: policy_hash(&m.policy),
        observed_at: contract::now() + 1,
        units: vec![UnitActivity {
            enrollment_id: u.id.clone(),
            member_keys: u.members.clone(),
            online: false,
            last_active: u.enrolled_at,
            terminal_expired: true,
        }],
    }
    .sign(source)
    .unwrap()
}

fn call(from: &ServerHandle, to: &SignKey) -> Result<serde_json::Value, AgentError> {
    from.peer_call(
        &to.to_b64(),
        Some(PeerCaller {
            terminal: uuid::Uuid::new_v4(),
            run: 1,
            name: None,
            agent: None,
            generation: None,
        }),
        AgentOp::Whoami,
        Duration::from_secs(10),
    )
}

fn served(r: Result<serde_json::Value, AgentError>) {
    // Until Part B2 serves anything, the stub's answer proves the round trip.
    let e = r.unwrap_err();
    assert_eq!(e.code, ErrorCode::Unsupported, "{e:?}");
}

#[test]
fn same_head_revocation_ends_both_directions() {
    let relay = TestRelay::start_with(TestRelayOptions {
        auth_timeout: Duration::from_millis(500),
        membership_v2_history: true,
        ..Default::default()
    });
    let (ha, hb) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    // A request from B's Terminal `held` is held in its worker at A until it is cut.
    let held = uuid::Uuid::new_v4();
    let hook = TestHook(Arc::new(move |t, point| {
        point == TestPoint::PeerWorker && t == held
    }));
    let (a, b) = (start_with(&ha, Some(hook)), start(&hb));
    let (ka, kb) = (keys_of(&a), keys_of(&b));
    let (desk, source) = (contract::keys(), contract::keys());
    let chain = ring(&relay.url(), &desk, &source, ka, kb);
    let tokens: Vec<String> = chain.versions().iter().map(|r| r.token().into()).collect();
    a.d.ring.join(&tokens, None).unwrap();
    b.d.ring.join(&tokens, None).unwrap();
    let (ka, kb) = (ka.0, kb.0);
    wait_until(
        "both Daemons see each other online",
        Duration::from_secs(20),
        || a.peer_online(&kb.to_b64()) && b.peer_online(&ka.to_b64()),
    );

    // Both directions live at A: its own link to B, and B's link served at A.
    served(call(&a, &kb));
    served(call(&b, &ka));
    assert_eq!((a.peer_links(), a.peer_connections()), (1, 1));
    assert_eq!((b.peer_links(), b.peer_connections()), (1, 1));
    let dials = a.peer_dials();
    // A request of B's is being served at A when the evidence arrives (review of B1,
    // finding 8).
    std::thread::scope(|scope| {
        let in_flight = {
            let b = &b;
            scope.spawn(move || {
                b.peer_call(
                    &ka.to_b64(),
                    Some(PeerCaller {
                        terminal: held,
                        run: 1,
                        name: None,
                        agent: None,
                        generation: None,
                    }),
                    AgentOp::Whoami,
                    Duration::from_secs(3),
                )
            })
        };
        wait_until("A serves B's request", Duration::from_secs(5), || {
            a.peer_workers() == 1
        });

        // A learns, on the same signed head, that B's unit has expired.
        let token = b_expired(&chain, &source, kb);
        let (connector, _, _) = a.d.ring.peer_link().unwrap();
        let pin = ChainPin {
            version: chain.head().version(),
            hash: chain.head().hash(),
        };
        connector
            .test_with_stable_attempt(|| connector.test_observe_activity(&pin, ka, &token, || {}))
            .unwrap();
        let effective = connector.chain();
        assert_eq!(effective.head(), chain.head(), "no new roster");
        assert!(effective.authorized_member(&kb).is_none());

        // Both directions end at A at once; the request in flight is cut promptly and its
        // answer never sent: B, on its retained link, hears nothing (`host_offline` at its
        // deadline, not the worker's `cancelled`).
        wait_until(
            "A cut B's request in flight",
            Duration::from_secs(1),
            || a.peer_workers() == 0,
        );
        let e = in_flight.join().unwrap().unwrap_err();
        assert_eq!(e.code, ErrorCode::HostOffline, "{e:?}");
    });
    wait_until("A dropped its link to B", Duration::from_secs(5), || {
        a.peer_links() == 0
    });
    wait_until("A stopped serving B", Duration::from_secs(5), || {
        a.peer_connections() == 0
    });
    let (pair_in, pair_out) = {
        let (_, pair, _) = a.d.ring.peer_link().unwrap();
        (pair.inbound().peers(), pair.outbound().peers())
    };
    assert!(
        pair_in.is_empty() && pair_out.is_empty(),
        "A's session managers forgot B"
    );

    // A no longer dials B, and B is not served at A again.
    assert!(!a.peer_online(&kb.to_b64()));
    assert_eq!(call(&a, &kb).unwrap_err().code, ErrorCode::UnknownHost);
    assert_eq!(a.peer_dials(), dials, "no dial to a revoked Host");
    // A says nothing to a revoked member (a killed session sends no close), so B, which
    // has not seen the evidence, learns only from silence: its request on the old link
    // gets no answer within its timeout (`host_offline`), and nothing runs at A.
    let started = Instant::now();
    let e = b
        .peer_call(&ka.to_b64(), None, AgentOp::Whoami, Duration::from_secs(2))
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::HostOffline, "{e:?}");
    assert!(started.elapsed() < Duration::from_secs(5), "{e:?}");
    assert_eq!(a.peer_connections(), 0);
    assert_eq!(a.peer_workers(), 0);
}
