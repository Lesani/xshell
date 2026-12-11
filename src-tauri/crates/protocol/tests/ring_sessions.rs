//! Pairwise Noise sessions over the test Relay: a Mobile opens a session to a Daemon that
//! echoes, and a hostile Relay that flips, replays, reorders, drops or injects envelopes
//! never gets anything past the session (it dies instead).

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use xshell_protocol::ring::noise::{Header, Initiator, Kind, Sid, Version};
use xshell_protocol::ring::relay::contract::{self, TestRing, WAIT};
use xshell_protocol::ring::relay::sessions::{
    Incoming, SessionError, SessionEvents, SessionPair, SessionPairEvents, SessionStream, Sessions,
    SessionsConfig, ALREADY_OPEN, ANSWERS_ONLY, DAEMON_OPENS_DAEMONS,
};
use xshell_protocol::ring::relay::test_relay::{TestRelay, TestRelayOptions, Verdict};
use xshell_protocol::ring::relay::wire::{ErrorCode, RelayFrame};
use xshell_protocol::ring::relay::{Connector, ConnectorConfig, LinkState, RingTimeouts};
use xshell_protocol::ring::{b64, DeviceKeys, Member, Role, SignKey};

fn relay() -> TestRelay {
    TestRelay::start_with(TestRelayOptions {
        auth_timeout: Duration::from_millis(500),
        ..TestRelayOptions::default()
    })
}

struct Side {
    sessions: Sessions,
    connector: Arc<Connector>,
    accepted: Arc<Mutex<Vec<SessionStream>>>,
}

fn cfg(keys: &Arc<DeviceKeys>) -> SessionsConfig {
    let mut c = SessionsConfig::new(keys.clone());
    c.hs_timeout = Duration::from_millis(500);
    c.open_timeout = Duration::from_secs(5);
    c.write_stall = Duration::from_secs(2);
    c
}

/// A device on the Relay; `echo`: accepts sessions and echoes what it reads.
/// What a side does with the sessions it accepts.
#[derive(Clone, Copy, PartialEq)]
enum Accept {
    None,
    /// Echoes what it reads.
    Echo,
    /// Keeps the stream and reads nothing.
    Hold,
    /// Reads and drops everything.
    Drain,
    /// Writes a greeting at once (server first), then echoes.
    Greet,
}

fn side(r: &TestRelay, ring: &TestRing, keys: &Arc<DeviceKeys>, echo: bool) -> Side {
    side_with(
        r,
        ring,
        keys,
        if echo { Accept::Echo } else { Accept::None },
    )
}

fn side_with(r: &TestRelay, ring: &TestRing, keys: &Arc<DeviceKeys>, mode: Accept) -> Side {
    side_opening(r, ring, keys, mode, None)
}

/// [`side_with`] whose opens use `version` (`None`: the default, as Desktops and Mobiles).
fn side_opening(
    r: &TestRelay,
    ring: &TestRing,
    keys: &Arc<DeviceKeys>,
    mode: Accept,
    version: Option<Version>,
) -> Side {
    side_tuned(
        r,
        ring,
        keys,
        mode,
        Tune {
            version,
            ..Tune::default()
        },
    )
}

/// What a test side changes from [`cfg`].
#[derive(Default)]
struct Tune {
    version: Option<Version>,
    /// The handshake timeout: an initiator's wait per attempt.
    hs_timeout: Option<Duration>,
    /// The Connector's send queue cap (bytes of frames).
    queue_bytes: Option<usize>,
    /// A responder's wait for the first DATA on a session it answered.
    candidate_timeout: Option<Duration>,
}

fn side_tuned(
    r: &TestRelay,
    ring: &TestRing,
    keys: &Arc<DeviceKeys>,
    mode: Accept,
    tune: Tune,
) -> Side {
    let version = tune.version;
    let accepted: Arc<Mutex<Vec<SessionStream>>> = Arc::default();
    let acc = accepted.clone();
    let accept: Option<Arc<dyn Fn(Incoming) + Send + Sync>> = if mode != Accept::None {
        Some(Arc::new(move |inc: Incoming| {
            let mut s = inc.stream;
            acc.lock().unwrap().push(s.try_clone());
            if mode == Accept::Hold {
                return;
            }
            std::thread::spawn(move || {
                if mode == Accept::Greet && s.write_all(GREETING).is_err() {
                    return;
                }
                let mut buf = vec![0u8; 100_000];
                loop {
                    match s.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            if matches!(mode, Accept::Echo | Accept::Greet)
                                && s.write_all(&buf[..n]).is_err()
                            {
                                return;
                            }
                        }
                    }
                }
            });
        }))
    } else {
        None
    };
    let mut c = cfg(keys);
    if let Some(v) = version {
        c.open_version = v;
    }
    if let Some(t) = tune.hs_timeout {
        c.hs_timeout = t;
    }
    if let Some(t) = tune.candidate_timeout {
        c.candidate_timeout = t;
    }
    let sessions = Sessions::new(c, accept);
    let mut client = contract::config(&r.target(), &ring.chain, keys.clone());
    if let Some(q) = tune.queue_bytes {
        client.limits.queue_bytes = q;
    }
    client.timeouts = RingTimeouts {
        connect: Duration::from_secs(5),
        request: Duration::from_secs(2),
        ..RingTimeouts::default()
    };
    let mut cc = ConnectorConfig::new(client);
    cc.backoff_unit = Duration::from_millis(10);
    let connector = Arc::new(
        Connector::start(
            cc,
            Arc::new(SessionEvents {
                sessions: sessions.clone(),
                next: None,
            }),
        )
        .unwrap(),
    );
    sessions.attach(&connector);
    let deadline = Instant::now() + WAIT;
    while connector.state() != (LinkState::Connected { limited: false }) {
        assert!(Instant::now() < deadline, "connected");
        std::thread::sleep(Duration::from_millis(10));
    }
    Side {
        sessions,
        connector,
        accepted,
    }
}

const GREETING: &[u8] = b"server first";

fn echo_round(s: &mut SessionStream, data: &[u8]) {
    s.write_all(data).unwrap();
    let mut got = vec![0u8; data.len()];
    s.read_exact(&mut got).unwrap();
    assert_eq!(got, data);
}

fn wait_until(what: &str, f: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn sessions_round_trip_over_test_relay() {
    let r = relay();
    let ring = TestRing::new(&r.url());
    let daemon = side(&r, &ring, &ring.daemon, true);
    let mobile = side(&r, &ring, &ring.mobile, false);
    let mut s = mobile.sessions.open(&ring.daemon.sign_key()).unwrap();
    assert_eq!(s.role(), Role::Daemon);
    echo_round(&mut s, b"hello");
    // Larger than one envelope: split and joined in order.
    let big: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    echo_round(&mut s, &big);
    let acc = daemon.accepted.lock().unwrap()[0].try_clone();
    assert_eq!(acc.role(), Role::Mobile);
    assert_eq!(acc.peer(), ring.mobile.sign_key());
    // A close reaches the other side, inside the encryption.
    s.close("done");
    assert!(acc.wait_closed(WAIT));
    assert_eq!(acc.ended().as_deref(), Some("done"));
    // A Desktop gets a desktop session.
    let desk = side(&r, &ring, &ring.desktop, false);
    let mut d = desk.sessions.open(&ring.daemon.sign_key()).unwrap();
    echo_round(&mut d, b"x");
    assert_eq!(daemon.accepted.lock().unwrap()[1].role(), Role::Desktop);
}

/// ADR-0023: a Daemon never opens a session to a Desktop or a Mobile. Refused on the
/// Daemon itself, before any first message leaves it.
#[test]
fn daemon_to_desktop_refused_by_initiator() {
    let r = relay();
    let ring = TestRing::new(&r.url());
    let hs1s: Arc<Mutex<usize>> = Arc::default();
    for to in [ring.desktop.sign_key(), ring.mobile.sign_key()] {
        let h = hs1s.clone();
        r.tamper(
            &ring.ring_id(),
            &to,
            Some(Box::new(move |_, p| {
                if kind_of(&p).is_some_and(|(_, k)| k == Kind::Hs1) {
                    *h.lock().unwrap() += 1;
                }
                Verdict::Deliver(vec![p])
            })),
        );
    }
    let desk = side(&r, &ring, &ring.desktop, true);
    let mobile = side(&r, &ring, &ring.mobile, true);
    for version in [Version::V1, Version::V2] {
        let daemon = side_opening(&r, &ring, &ring.daemon, Accept::None, Some(version));
        for to in [ring.desktop.sign_key(), ring.mobile.sign_key()] {
            match daemon.sessions.open(&to) {
                Err(SessionError::Refused(e)) => assert_eq!(e, DAEMON_OPENS_DAEMONS),
                Err(e) => panic!("expected the initiator's refusal, got {e}"),
                Ok(_) => panic!("a daemon opened a session to a {to:?}"),
            }
        }
        // The same from the outbound side of a Daemon's pair.
        let pair = pair_side(&r, &ring, &ring.daemon);
        match pair.pair.open(&ring.desktop.sign_key(), &|| false) {
            Err(SessionError::Refused(e)) => assert_eq!(e, DAEMON_OPENS_DAEMONS),
            Err(e) => panic!("expected the initiator's refusal, got {e}"),
            Ok(_) => panic!("a daemon's pair opened a session to a Desktop"),
        }
    }
    // A barrier: a Mobile's session to the Desktop passes the same route afterwards (the
    // Mobile already connected: a second connection under its key would replace it).
    let mut s = mobile.sessions.open(&ring.desktop.sign_key()).unwrap();
    echo_round(&mut s, b"barrier");
    assert_eq!(*hs1s.lock().unwrap(), 1, "only the barrier's first message");
    assert_eq!(desk.accepted.lock().unwrap().len(), 1);
    assert!(mobile.accepted.lock().unwrap().is_empty());
}

/// Opens a session from the Mobile and sets a tamper on what the Daemon receives.
fn tampered(
    f: impl FnMut(&xshell_protocol::ring::SignKey, Vec<u8>) -> Verdict + Send + 'static,
) -> (TestRelay, TestRing, Side, Side, SessionStream) {
    let r = relay();
    let ring = TestRing::new(&r.url());
    let daemon = side(&r, &ring, &ring.daemon, true);
    let mobile = side(&r, &ring, &ring.mobile, false);
    let mut s = mobile.sessions.open(&ring.daemon.sign_key()).unwrap();
    echo_round(&mut s, b"before");
    r.tamper(&ring.ring_id(), &ring.daemon.sign_key(), Some(Box::new(f)));
    (r, ring, daemon, mobile, s)
}

fn is_data(p: &[u8]) -> bool {
    Header::parse(p).is_ok_and(|(h, _)| h.kind == Kind::Data)
}

fn daemon_session_dies(daemon: &Side) {
    let acc = daemon.accepted.lock().unwrap()[0].try_clone();
    assert!(acc.wait_closed(WAIT), "the daemon's session lives on");
    assert!(daemon.sessions.peers().is_empty());
}

#[test]
fn tamper_flip_replay_reorder_inject_rejected() {
    // A flipped bit.
    let (_r, _ring, daemon, _m, mut s) = tampered(|_, mut p| {
        if is_data(&p) {
            let last = p.len() - 1;
            p[last] ^= 1;
        }
        Verdict::Deliver(vec![p])
    });
    s.write_all(b"flipped").unwrap();
    daemon_session_dies(&daemon);

    // A replay (each message twice).
    let (_r, _ring, daemon, _m, mut s) = tampered(|_, p| Verdict::Deliver(vec![p.clone(), p]));
    s.write_all(b"twice").unwrap();
    daemon_session_dies(&daemon);

    // A reorder: hold one message back and deliver it after the next.
    let held: Arc<Mutex<Option<Vec<u8>>>> = Arc::default();
    let h = held.clone();
    let (_r, _ring, daemon, _m, mut s) = tampered(move |_, p| {
        let mut held = h.lock().unwrap();
        match held.take() {
            None => {
                *held = Some(p);
                Verdict::Deliver(vec![])
            }
            Some(first) => Verdict::Deliver(vec![p, first]),
        }
    });
    s.write_all(b"one").unwrap();
    s.write_all(b"two").unwrap();
    daemon_session_dies(&daemon);

    // An injected message: right header, wrong ciphertext.
    let (_r, _ring, daemon, _m, mut s) = tampered(|_, p| {
        let mut forged = p.clone();
        for b in &mut forged[26..] {
            *b = 0x41;
        }
        Verdict::Deliver(vec![forged, p])
    });
    s.write_all(b"genuine").unwrap();
    daemon_session_dies(&daemon);

    // A dropped message: the next one is out of order.
    let n = Arc::new(Mutex::new(0));
    let n2 = n.clone();
    let (_r, _ring, daemon, _m, mut s) = tampered(move |_, p| {
        let mut n = n2.lock().unwrap();
        *n += 1;
        if *n == 1 {
            Verdict::Deliver(vec![])
        } else {
            Verdict::Deliver(vec![p])
        }
    });
    s.write_all(b"lost").unwrap();
    s.write_all(b"next").unwrap();
    daemon_session_dies(&daemon);
}

#[test]
fn refused_final_message_kills_the_session() {
    // The Relay refuses the last message (a quota refusal, say) and nothing follows: the
    // sender's stream must fail at once, not wait for traffic that never comes.
    let (_r, _ring, _daemon, _mobile, mut s) = tampered(|_, _| Verdict::Refuse(ErrorCode::Quota));
    let _ = s.write_all(b"last words");
    assert!(s.wait_closed(WAIT), "the session lives on");
    let mut buf = [0u8; 8];
    assert!(s.read(&mut buf).is_err());
    assert!(s.write_all(b"more").is_err());
}

#[test]
fn relay_never_sees_plaintext_marker() {
    let r = relay();
    let ring = TestRing::new(&r.url());
    let _daemon = side(&r, &ring, &ring.daemon, true);
    let mobile = side(&r, &ring, &ring.mobile, false);
    r.record_payloads(true);
    let mut s = mobile.sessions.open(&ring.daemon.sign_key()).unwrap();
    let marker = b"PLAINTEXT-MARKER-6f1c2a";
    echo_round(&mut s, marker);
    let seen = r.recorded_payloads();
    assert!(seen.len() >= 4, "{} payloads", seen.len());
    for p in &seen {
        assert!(
            !p.windows(marker.len()).any(|w| w == marker),
            "the relay saw plaintext"
        );
        // The sign keys travel in the prologue, never in a message.
        let k = ring.mobile.sign_key().to_b64();
        assert!(!p.windows(k.len()).any(|w| w == k.as_bytes()));
    }
}

#[test]
fn session_replaced_on_reconnect() {
    let r = relay();
    let ring = TestRing::new(&r.url());
    let daemon = side(&r, &ring, &ring.daemon, true);
    let mobile = side(&r, &ring, &ring.mobile, false);
    let mut a = mobile.sessions.open(&ring.daemon.sign_key()).unwrap();
    echo_round(&mut a, b"a");
    let mut b = mobile.sessions.open(&ring.daemon.sign_key()).unwrap();
    echo_round(&mut b, b"b");
    let first = daemon.accepted.lock().unwrap()[0].try_clone();
    assert!(first.wait_closed(WAIT));
    assert!(!a.is_open(), "the initiator replaced its own session too");
    assert_eq!(daemon.sessions.peers(), vec![ring.mobile.sign_key()]);
    // A Relay reconnect ends every session (envelopes may have been lost).
    r.kick(&ring.ring_id(), &ring.daemon.sign_key(), 1011);
    assert!(
        b.wait_closed(WAIT) || {
            let mut buf = [0u8; 1];
            let _ = b.write_all(b"x");
            b.read(&mut buf).is_err()
        }
    );
    wait_until("the daemon's sessions ended", || {
        daemon.sessions.peers().is_empty()
    });
    let _ = &daemon.connector;
}

#[test]
fn replayed_hs1_cannot_replace_live() {
    let r = relay();
    let ring = TestRing::new(&r.url());
    let daemon = side(&r, &ring, &ring.daemon, true);
    let mobile = side(&r, &ring, &ring.mobile, false);
    let hs1: Arc<Mutex<Option<Vec<u8>>>> = Arc::default();
    let h = hs1.clone();
    r.tamper(
        &ring.ring_id(),
        &ring.daemon.sign_key(),
        Some(Box::new(move |_, p| {
            if Header::parse(&p).is_ok_and(|(h, _)| h.kind == Kind::Hs1) {
                *h.lock().unwrap() = Some(p.clone());
            }
            Verdict::Deliver(vec![p])
        })),
    );
    let mut s = mobile.sessions.open(&ring.daemon.sign_key()).unwrap();
    echo_round(&mut s, b"live");
    let replay = hs1.lock().unwrap().clone().expect("captured HS1");
    let frame = RelayFrame::Env {
        from: ring.mobile.sign_key(),
        payload: b64::encode(&replay),
    }
    .encode();
    assert!(r.inject(&ring.ring_id(), &ring.daemon.sign_key(), &frame));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(daemon.accepted.lock().unwrap().len(), 1, "no new session");
    echo_round(&mut s, b"still live");
}

#[test]
fn removal_and_presence_end_sessions() {
    let r = relay();
    let mut ring = TestRing::new(&r.url());
    let daemon = side(&r, &ring, &ring.daemon, true);
    let mobile = side(&r, &ring, &ring.mobile, false);
    let mut s = mobile.sessions.open(&ring.daemon.sign_key()).unwrap();
    echo_round(&mut s, b"x");
    // The Mobile drops off the Relay: its presence ends the Daemon's session.
    mobile.connector.abandon();
    let acc = daemon.accepted.lock().unwrap()[0].try_clone();
    assert!(acc.wait_closed(WAIT));
    // A Desktop removes the Mobile; the Daemon's next sweep ends a new session at once.
    let mobile = side(&r, &ring, &ring.mobile, false);
    let mut s = mobile.sessions.open(&ring.daemon.sign_key()).unwrap();
    echo_round(&mut s, b"y");
    let mkey = ring.mobile.sign_key();
    let next = ring.next(|d| {
        d.remove(&mkey);
    });
    let (desk, _) = contract::connect(&r.target(), &ring.up_to(2), ring.desktop.clone());
    desk.publish_roster(&next).unwrap();
    let acc = daemon.accepted.lock().unwrap()[1].try_clone();
    // Removed (the sweep) or offline (the Relay disconnects it): either way, it ends.
    assert!(acc.wait_closed(WAIT));
}

#[test]
fn a_killed_session_delivers_nothing_queued() {
    // Messages wait unread in the Daemon's queue; the session dies before they are read:
    // none of them may come out.
    let r = relay();
    let ring = TestRing::new(&r.url());
    let daemon = side_with(&r, &ring, &ring.daemon, Accept::Hold);
    let mobile = side(&r, &ring, &ring.mobile, false);
    let mut s = mobile.sessions.open(&ring.daemon.sign_key()).unwrap();
    for _ in 0..5 {
        s.write_all(b"queued command\n").unwrap();
    }
    std::thread::sleep(Duration::from_millis(300));
    mobile.connector.abandon();
    let mut acc = daemon.accepted.lock().unwrap()[0].try_clone();
    assert!(acc.wait_closed(WAIT));
    let mut buf = [0u8; 64];
    assert!(
        acc.read(&mut buf).is_err(),
        "queued bytes came out of a killed session"
    );
}

#[test]
fn close_is_the_last_message_in_nonce_order() {
    // Writes race a close: the peer sees every message in order and then the close, never
    // a message out of order (which would kill the session instead).
    for _ in 0..5 {
        let r = relay();
        let ring = TestRing::new(&r.url());
        let daemon = side_with(&r, &ring, &ring.daemon, Accept::Drain);
        let mobile = side(&r, &ring, &ring.mobile, false);
        let s = mobile.sessions.open(&ring.daemon.sign_key()).unwrap();
        let mut w = s.try_clone();
        let writer = std::thread::spawn(move || {
            // Paced: the receiver's queue is bounded (64 messages), and overflowing it kills
            // the session, which is not what this test is about.
            while w.write_all(b"spam spam spam").is_ok() {
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        std::thread::sleep(Duration::from_millis(20));
        s.close("done");
        writer.join().unwrap();
        let acc = daemon.accepted.lock().unwrap()[0].try_clone();
        assert!(acc.wait_closed(WAIT));
        assert_eq!(acc.ended().as_deref(), Some("done"));
    }
}

#[test]
fn answer_delayed_across_a_key_replacement_never_becomes_a_session() {
    // The Daemon's answer is held back while a new Roster version gives the Daemon another
    // Noise key: the phone, having adopted it, must not install the session the old key
    // answered for.
    let r = relay();
    let mut ring = TestRing::new(&r.url());
    let _daemon = side(&r, &ring, &ring.daemon, true);
    let mobile = side(&r, &ring, &ring.mobile, false);
    let held: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    let h = held.clone();
    r.tamper(
        &ring.ring_id(),
        &ring.mobile.sign_key(),
        Some(Box::new(move |_, p| {
            if Header::parse(&p).is_ok_and(|(h, _)| h.kind == Kind::Hs2) {
                h.lock().unwrap().push(p);
                return Verdict::Deliver(vec![]);
            }
            Verdict::Deliver(vec![p])
        })),
    );
    let sessions = mobile.sessions.clone();
    let dkey = ring.daemon.sign_key();
    let opener = std::thread::spawn(move || sessions.open(&dkey));
    wait_until("an answer is held", || !held.lock().unwrap().is_empty());
    let other = DeviceKeys::generate().unwrap();
    let next = ring.next(|d| {
        let m = d.members.iter_mut().find(|m| m.sign_key == dkey).unwrap();
        m.noise_key = other.noise_key();
    });
    let (desk, _) = contract::connect(&r.target(), &ring.up_to(2), ring.desktop.clone());
    desk.publish_roster(&next).unwrap();
    wait_until("the phone adopted the new head", || {
        mobile.connector.chain().head().version() == 3
    });
    for p in held.lock().unwrap().drain(..) {
        let frame = RelayFrame::Env {
            from: dkey,
            payload: b64::encode(&p),
        }
        .encode();
        r.inject(&ring.ring_id(), &ring.mobile.sign_key(), &frame);
    }
    assert!(
        opener.join().unwrap().is_err(),
        "a session with the replaced key"
    );
    assert!(mobile.sessions.peers().is_empty());
}

/// The adapter passes the Connector's entitlement reports on to `next`: the slot from
/// `welcome` after `Connected`, then every broadcast.
#[test]
fn session_events_forward_entitlement_to_next() {
    use xshell_protocol::ring::entitlement::{sign_entitlement, GatewayKeys, Tier};
    use xshell_protocol::ring::relay::{ConnectorEvents, LinkState};

    #[derive(Default)]
    struct Seen(Mutex<Vec<Option<String>>>);
    impl ConnectorEvents for Seen {
        fn entitlement(&self, token: Option<&str>) {
            self.0.lock().unwrap().push(token.map(str::to_string));
        }
    }

    let gw = contract::keys();
    let r = TestRelay::start_with(TestRelayOptions {
        auth_timeout: Duration::from_millis(500),
        hosted: Some(GatewayKeys::new(&[gw.sign_key()])),
        ..TestRelayOptions::default()
    });
    let ring = TestRing::new(&r.url());
    let tok = |exp: u64| {
        sign_entitlement(
            &*gw,
            &ring.ring_id(),
            Tier::Hosted,
            "p",
            contract::now(),
            exp,
        )
        .unwrap()
    };
    let (desktop, _) = contract::connect(&r.target(), &ring.chain, ring.desktop.clone());
    let first = tok(contract::now() + 3600);
    desktop.put_entitlement(&first).expect("put");

    let seen = Arc::new(Seen::default());
    let mut client = contract::config(&r.target(), &ring.chain, ring.mobile.clone());
    client.timeouts.request = Duration::from_secs(2);
    let sessions = Sessions::new(cfg(&ring.mobile), None);
    let connector = Arc::new(
        Connector::start(
            ConnectorConfig::new(client),
            Arc::new(SessionEvents {
                sessions: sessions.clone(),
                next: Some(seen.clone()),
            }),
        )
        .unwrap(),
    );
    sessions.attach(&connector);
    let has = |t: &str| {
        seen.0
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.as_deref() == Some(t))
    };
    wait_until("the welcome slot", || has(&first));
    assert_eq!(connector.state(), LinkState::Connected { limited: false });

    let second = tok(contract::now() + 7200);
    desktop.put_entitlement(&second).expect("put");
    wait_until("the broadcast", || has(&second));
    assert_eq!(connector.entitlement().as_deref(), Some(second.as_str()));
    connector.abandon();
}

#[test]
fn cancelled_open_discards_late_answer_without_closing_another_peer() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use xshell_protocol::ring::relay::sessions::SessionError;
    let r = relay();
    let mut ring = TestRing::new(&r.url());
    let second = contract::keys();
    ring.next(|draft| draft.add(contract::member(&second, "second", Role::Daemon)));
    let _daemon = side(&r, &ring, &ring.daemon, true);
    let _second = side(&r, &ring, &second, true);
    let mobile = side(&r, &ring, &ring.mobile, false);
    let mut surviving = mobile.sessions.open(&second.sign_key()).unwrap();
    let held: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    let h = held.clone();
    let peer = ring.daemon.sign_key();
    r.tamper(
        &ring.ring_id(),
        &ring.mobile.sign_key(),
        Some(Box::new(move |from, p| {
            if *from == peer && Header::parse(&p).is_ok_and(|(header, _)| header.kind == Kind::Hs2)
            {
                h.lock().unwrap().push(p);
                return Verdict::Deliver(vec![]);
            }
            Verdict::Deliver(vec![p])
        })),
    );
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    let sessions = mobile.sessions.clone();
    let open = std::thread::spawn(move || {
        sessions.open_cancellable(&peer, &|| flag.load(Ordering::Acquire))
    });
    wait_until("real Noise answer held", || {
        !held.lock().unwrap().is_empty()
    });
    let at = Instant::now();
    cancelled.store(true, Ordering::Release);
    assert!(matches!(open.join().unwrap(), Err(SessionError::Cancelled)));
    assert!(at.elapsed() < Duration::from_millis(500));
    for p in held.lock().unwrap().drain(..) {
        r.inject(
            &ring.ring_id(),
            &ring.mobile.sign_key(),
            &RelayFrame::Env {
                from: peer,
                payload: b64::encode(&p),
            }
            .encode(),
        );
    }
    echo_round(
        &mut surviving,
        b"still alive after cancellation and late answer",
    );
    assert_eq!(mobile.sessions.peers(), vec![second.sign_key()]);
    r.tamper(&ring.ring_id(), &ring.mobile.sign_key(), None);
    let mut retry = mobile.sessions.open(&peer).unwrap();
    echo_round(&mut retry, b"explicit later Open is independent");
}

#[test]
fn cancelled_open_while_relay_is_down_returns_without_an_abandoned_worker() {
    use xshell_protocol::ring::relay::sessions::SessionError;
    let r = relay();
    let ring = TestRing::new(&r.url());
    let mobile = side(&r, &ring, &ring.mobile, false);
    mobile.connector.abandon();
    let at = Instant::now();
    let result = mobile
        .sessions
        .open_cancellable(&ring.daemon.sign_key(), &|| {
            at.elapsed() >= Duration::from_millis(30)
        });
    assert!(matches!(result, Err(SessionError::Cancelled)));
    assert!(at.elapsed() < Duration::from_millis(500));
    assert!(mobile.sessions.peers().is_empty());
}

#[test]
fn cancelled_open_polls_handshake_send_backpressure() {
    use xshell_protocol::ring::relay::sessions::SessionError;
    use xshell_protocol::ring::RingError;
    let r = relay();
    let ring = TestRing::new(&r.url());
    let daemon = side(&r, &ring, &ring.daemon, true);
    let sessions = Sessions::new(cfg(&ring.mobile), None);
    let mut config = contract::config(&r.target(), &ring.chain, ring.mobile.clone());
    // Enough for control requests, smaller than an envelope carrying HS1. This forces
    // actual Connector::send admission backpressure deterministically, not a sleep race.
    config.limits.queue_bytes = 128;
    let connector = Arc::new(
        Connector::start(
            ConnectorConfig::new(config),
            Arc::new(SessionEvents {
                sessions: sessions.clone(),
                next: None,
            }),
        )
        .unwrap(),
    );
    sessions.attach(&connector);
    wait_until("small-queue Connector routing", || connector.routing());
    assert!(matches!(
        connector.send(&ring.daemon.sign_key(), &[0; 128]),
        Err(RingError::Backpressure)
    ));
    let at = Instant::now();
    let result = sessions.open_cancellable(&ring.daemon.sign_key(), &|| {
        at.elapsed() >= Duration::from_millis(30)
    });
    assert!(matches!(result, Err(SessionError::Cancelled)));
    assert!(at.elapsed() < Duration::from_millis(500));
    assert!(sessions.peers().is_empty());
    assert!(
        daemon.accepted.lock().unwrap().is_empty(),
        "HS1 must not have escaped the admission cap"
    );
    connector.abandon();
}

#[test]
fn abort_interrupts_a_stream_writer_waiting_for_send_admission() {
    let r = relay();
    let ring = TestRing::new(&r.url());
    let _daemon = side(&r, &ring, &ring.daemon, true);
    let mut session_config = cfg(&ring.mobile);
    session_config.write_stall = Duration::from_secs(30);
    let sessions = Sessions::new(session_config, None);
    let mut config = contract::config(&r.target(), &ring.chain, ring.mobile.clone());
    config.limits.queue_bytes = 1024;
    let connector = Arc::new(
        Connector::start(
            ConnectorConfig::new(config),
            Arc::new(SessionEvents {
                sessions: sessions.clone(),
                next: None,
            }),
        )
        .unwrap(),
    );
    sessions.attach(&connector);
    wait_until("Connector routing", || connector.routing());
    let stream = sessions.open(&ring.daemon.sign_key()).unwrap();
    let mut writer = stream.try_clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let join = std::thread::spawn(move || {
        tx.send(writer.write_all(&vec![7; 10_000])).unwrap();
    });
    assert!(
        rx.recv_timeout(Duration::from_millis(50)).is_err(),
        "large encrypted write must wait on the small queue cap"
    );
    let at = Instant::now();
    stream.abort("transport cancelled");
    assert!(rx
        .recv_timeout(Duration::from_millis(500))
        .unwrap()
        .is_err());
    join.join().unwrap();
    assert!(at.elapsed() < Duration::from_millis(500));
    assert!(sessions.peers().is_empty());
    connector.abandon();
}

#[test]
fn session_events_forward_counted_acceptance_to_next() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use xshell_protocol::ring::relay::ConnectorEvents;
    #[derive(Default)]
    struct Accepted(AtomicUsize);
    impl ConnectorEvents for Accepted {
        fn accepted(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let accepted = Arc::new(Accepted::default());
    let events = SessionEvents {
        sessions: Sessions::new(cfg(&contract::keys()), None),
        next: Some(accepted.clone()),
    };
    events.accepted();
    assert_eq!(accepted.0.load(Ordering::SeqCst), 1);
}

// ---- Profile v2 (ADR-0021 release A) ----------------------------------------------------

fn daemon_member(ring: &TestRing) -> Member {
    ring.chain
        .head()
        .member(&ring.daemon.sign_key())
        .unwrap()
        .clone()
}

fn inject_from(r: &TestRelay, ring: &TestRing, from: SignKey, to: SignKey, payload: &[u8]) {
    let frame = RelayFrame::Env {
        from,
        payload: b64::encode(payload),
    }
    .encode();
    assert!(r.inject(&ring.ring_id(), &to, &frame));
}

fn kind_of(p: &[u8]) -> Option<(Version, Kind)> {
    Header::parse(p).ok().map(|(h, _)| (h.ver, h.kind))
}

#[test]
fn a_release_a_responder_answers_v2_and_v1() {
    let r = relay();
    let ring = TestRing::new(&r.url());
    let daemon = side(&r, &ring, &ring.daemon, true);
    let seen: Arc<Mutex<Vec<(Version, Kind)>>> = Arc::default();
    let w = seen.clone();
    r.tamper(
        &ring.ring_id(),
        &ring.daemon.sign_key(),
        Some(Box::new(move |_, p| {
            w.lock().unwrap().extend(kind_of(&p));
            Verdict::Deliver(vec![p])
        })),
    );
    let mobile = side_opening(&r, &ring, &ring.mobile, Accept::None, Some(Version::V2));
    let mut s = mobile.sessions.open(&ring.daemon.sign_key()).unwrap();
    assert_eq!(s.version(), Version::V2);
    echo_round(&mut s, b"post-quantum");
    let big: Vec<u8> = (0..150_000u32).map(|i| (i % 253) as u8).collect();
    echo_round(&mut s, &big);
    let acc = daemon.accepted.lock().unwrap()[0].try_clone();
    assert_eq!((acc.version(), acc.role()), (Version::V2, Role::Mobile));
    // A release-A Desktop (the default configuration) still opens v1, to the same responder.
    assert_eq!(
        SessionsConfig::new(ring.desktop.clone()).open_version,
        Version::V1
    );
    let desk = side(&r, &ring, &ring.desktop, false);
    let mut d = desk.sessions.open(&ring.daemon.sign_key()).unwrap();
    assert_eq!(d.version(), Version::V1);
    echo_round(&mut d, b"classic");
    assert_eq!(daemon.accepted.lock().unwrap()[1].version(), Version::V1);
    let seen = seen.lock().unwrap().clone();
    assert!(seen.contains(&(Version::V2, Kind::Hs1)));
    assert!(seen.contains(&(Version::V2, Kind::Data)));
    assert!(seen.contains(&(Version::V1, Kind::Hs1)));
    assert!(seen.contains(&(Version::V1, Kind::Data)));
}

#[test]
fn one_freshness_fence_across_versions() {
    let r = relay();
    let ring = TestRing::new(&r.url());
    let _daemon = side(&r, &ring, &ring.daemon, true);
    let mobile = side_opening(&r, &ring, &ring.mobile, Accept::None, Some(Version::V2));
    // A first message the fence lets through is answered under its session id. (A session
    // is handed to the Daemon only once its first DATA confirms it, which these bare HS1s
    // never send.)
    let answers = answers_to(&r, &ring, ring.mobile.sign_key());
    let mut s = mobile.sessions.open(&ring.daemon.sign_key()).unwrap();
    echo_round(&mut s, b"live");
    let dm = daemon_member(&ring);
    let rid = ring.ring_id();
    // Injects an HS1; the echo after it is the barrier: the Daemon handles its envelopes
    // in order and answers before it echoes, so the answer (if any) is seen by then.
    let mut send = |v: Version, ts: u64| -> Option<Version> {
        let (init, hs1) = Initiator::start_version(&ring.mobile, &rid, &dm, ts, v).unwrap();
        inject_from(
            &r,
            &ring,
            ring.mobile.sign_key(),
            ring.daemon.sign_key(),
            &hs1,
        );
        echo_round(&mut s, b"barrier");
        answered(&answers, &init.sid())
    };
    // Older than the v2 session's ts: stale in either version.
    assert_eq!(send(Version::V1, 1), None);
    assert_eq!(send(Version::V2, 1), None);
    // A newer v1 HS1 is fresh (and answered, in v1) ...
    let later = contract::now_ms() + 60_000;
    assert_eq!(send(Version::V1, later), Some(Version::V1));
    // ... and then a v2 HS1 below it, or at it, is stale.
    assert_eq!(send(Version::V2, later - 1), None);
    assert_eq!(send(Version::V2, later), None);
}

/// Records the version and session id of every answer (HS2) routed to `to`.
fn answers_to(r: &TestRelay, ring: &TestRing, to: SignKey) -> Arc<Mutex<Vec<(Version, Sid)>>> {
    let answers: Arc<Mutex<Vec<(Version, Sid)>>> = Arc::default();
    let w = answers.clone();
    r.tamper(
        &ring.ring_id(),
        &to,
        Some(Box::new(move |_, p| {
            if let Ok((h, _)) = Header::parse(&p) {
                if h.kind == Kind::Hs2 {
                    w.lock().unwrap().push((h.ver, h.sid));
                }
            }
            Verdict::Deliver(vec![p])
        })),
    );
    answers
}

fn answered(answers: &Mutex<Vec<(Version, Sid)>>, sid: &Sid) -> Option<Version> {
    answers
        .lock()
        .unwrap()
        .iter()
        .find(|(_, s)| s == sid)
        .map(|(v, _)| *v)
}

#[test]
fn a_v2_open_never_falls_back_to_v1() {
    let r = relay();
    let ring = TestRing::new(&r.url());
    let daemon = side(&r, &ring, &ring.daemon, true);
    let dropped: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    let d = dropped.clone();
    // A Relay that drops every v2 first message and passes everything else.
    r.tamper(
        &ring.ring_id(),
        &ring.daemon.sign_key(),
        Some(Box::new(move |_, p| {
            if kind_of(&p).is_some_and(|(_, k)| k == Kind::Hs1) {
                d.lock().unwrap().push(p);
                return Verdict::Deliver(vec![]);
            }
            Verdict::Deliver(vec![p])
        })),
    );
    let mobile = side_opening(&r, &ring, &ring.mobile, Accept::None, Some(Version::V2));
    let t0 = Instant::now();
    let e = mobile.sessions.open(&ring.daemon.sign_key()).err();
    assert_eq!(e, Some(SessionError::Timeout));
    assert!(t0.elapsed() >= Duration::from_secs(4));
    let hs1s = dropped.lock().unwrap().clone();
    assert!(hs1s.len() >= 3, "retries: {}", hs1s.len());
    // Every attempt v2, each with its own session id and encapsulation key.
    assert!(hs1s.iter().all(|p| p[0] == 2));
    let mut sids: Vec<&[u8]> = hs1s.iter().map(|p| &p[2..18]).collect();
    let mut eks: Vec<&[u8]> = hs1s.iter().map(|p| &p[26..26 + 1184]).collect();
    sids.sort();
    sids.dedup();
    eks.sort();
    eks.dedup();
    assert_eq!((sids.len(), eks.len()), (hs1s.len(), hs1s.len()));
    assert!(daemon.accepted.lock().unwrap().is_empty());
}

#[test]
fn a_v2_refusal_is_answered_once_and_fences_its_replays() {
    let r = relay();
    let ring = TestRing::new(&r.url());
    let _desk = side(&r, &ring, &ring.desktop, true);
    let answers = Arc::new(Mutex::new(0usize));
    let a = answers.clone();
    r.tamper(
        &ring.ring_id(),
        &ring.daemon.sign_key(),
        Some(Box::new(move |_, p| {
            if kind_of(&p) == Some((Version::V2, Kind::Hs2)) {
                *a.lock().unwrap() += 1;
            }
            Verdict::Deliver(vec![p])
        })),
    );
    // The Daemon's own initiator would not send it (ADR-0023): a hand-made v2 first
    // message, as a Daemon taken over would send, to a Desktop that answers sessions.
    let _daemon = side(&r, &ring, &ring.daemon, false);
    let desktop = ring
        .chain
        .head()
        .member(&ring.desktop.sign_key())
        .unwrap()
        .clone();
    let (_init, replay) = Initiator::start_version(
        &ring.daemon,
        &ring.ring_id(),
        &desktop,
        contract::now_ms(),
        Version::V2,
    )
    .unwrap();
    inject_from(
        &r,
        &ring,
        ring.daemon.sign_key(),
        ring.desktop.sign_key(),
        &replay,
    );
    wait_until("the refusal", || *answers.lock().unwrap() == 1);
    inject_from(
        &r,
        &ring,
        ring.daemon.sign_key(),
        ring.desktop.sign_key(),
        &replay,
    );
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(
        *answers.lock().unwrap(),
        1,
        "a replay gets no second answer"
    );
}

#[test]
fn an_unusable_encapsulation_key_gets_silence_and_moves_no_fence() {
    let r = relay();
    let ring = TestRing::new(&r.url());
    let daemon = side(&r, &ring, &ring.daemon, true);
    let mobile = side(&r, &ring, &ring.mobile, false);
    let answers = answers_to(&r, &ring, ring.mobile.sign_key());
    // A live session, for the barrier echo.
    let mut s = mobile.sessions.open(&ring.daemon.sign_key()).unwrap();
    echo_round(&mut s, b"live");
    let dm = daemon_member(&ring);
    let rid = ring.ring_id();
    let ts = contract::now_ms() + 60_000;
    // Coefficients of 0xfff (>= q = 3329) everywhere: fails the FIPS 203 modulus check.
    let bad = Box::new([0xffu8; 1184]);
    let (init, hs1) =
        Initiator::start_announcing_for_testing_only(&ring.mobile, &rid, &dm, ts, bad).unwrap();
    inject_from(
        &r,
        &ring,
        ring.mobile.sign_key(),
        ring.daemon.sign_key(),
        &hs1,
    );
    echo_round(&mut s, b"barrier");
    assert_eq!(answered(&answers, &init.sid()), None);
    // The same ts with a usable key is still fresh.
    let (init, hs1) = Initiator::start_version(&ring.mobile, &rid, &dm, ts, Version::V2).unwrap();
    inject_from(
        &r,
        &ring,
        ring.mobile.sign_key(),
        ring.daemon.sign_key(),
        &hs1,
    );
    echo_round(&mut s, b"barrier");
    assert_eq!(answered(&answers, &init.sid()), Some(Version::V2));
    // Answered, not confirmed (no DATA follows): nothing more is handed to the Daemon.
    assert_eq!(daemon.accepted.lock().unwrap().len(), 1);
    assert_eq!(
        daemon.sessions.candidate_sid(&ring.mobile.sign_key()),
        Some(init.sid())
    );
}

#[test]
fn a_late_answer_from_an_abandoned_v2_attempt_changes_nothing() {
    let r = relay();
    let ring = TestRing::new(&r.url());
    let daemon = side(&r, &ring, &ring.daemon, true);
    let held: Arc<Mutex<Option<Vec<u8>>>> = Arc::default();
    let h = held.clone();
    // The first answer is held back past the attempt's deadline; later ones pass.
    r.tamper(
        &ring.ring_id(),
        &ring.mobile.sign_key(),
        Some(Box::new(move |_, p| {
            if kind_of(&p).is_some_and(|(_, k)| k == Kind::Hs2) {
                let mut h = h.lock().unwrap();
                if h.is_none() {
                    *h = Some(p);
                    return Verdict::Deliver(vec![]);
                }
            }
            Verdict::Deliver(vec![p])
        })),
    );
    let mobile = side_opening(&r, &ring, &ring.mobile, Accept::None, Some(Version::V2));
    let mut s = mobile.sessions.open(&ring.daemon.sign_key()).unwrap();
    assert_eq!(s.version(), Version::V2);
    echo_round(&mut s, b"second attempt");
    let late = held.lock().unwrap().clone().expect("held first answer");
    inject_from(
        &r,
        &ring,
        ring.daemon.sign_key(),
        ring.mobile.sign_key(),
        &late,
    );
    std::thread::sleep(Duration::from_millis(300));
    assert!(s.is_open());
    echo_round(&mut s, b"undisturbed");
    assert_eq!(mobile.sessions.peers(), vec![ring.daemon.sign_key()]);
    let _ = &daemon.connector;
}

// ---- A responder keeps its session until the new one is confirmed (xshell #132) ---------

/// An echo round on a clone of `s` that gives up after `within` (a session the other side
/// dropped never answers): whether it came back.
fn echo_within(s: &SessionStream, data: &'static [u8], within: Duration) -> bool {
    let mut s = s.try_clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let ok = s.write_all(data).is_ok() && {
            let mut got = vec![0u8; data.len()];
            s.read_exact(&mut got).is_ok() && got == data
        };
        let _ = tx.send(ok);
    });
    rx.recv_timeout(within).unwrap_or(false)
}

fn is_kind(p: &[u8], kind: Kind) -> bool {
    Header::parse(p).is_ok_and(|(h, _)| h.kind == kind)
}

/// The accepted streams that are still open.
fn open_accepted(side: &Side) -> Vec<SessionStream> {
    side.accepted
        .lock()
        .unwrap()
        .iter()
        .filter(|s| s.is_open())
        .map(|s| s.try_clone())
        .collect()
}

fn long(ms: u64) -> Tune {
    Tune {
        hs_timeout: Some(Duration::from_millis(ms)),
        ..Tune::default()
    }
}

#[test]
fn lost_hs2_keeps_the_old_session_and_retry_succeeds() {
    let r = relay();
    let ring = TestRing::new(&r.url());
    let daemon = side(&r, &ring, &ring.daemon, true);
    // A long first attempt: the overlap the echo below runs in.
    let mobile = side_tuned(&r, &ring, &ring.mobile, Accept::None, long(2_000));
    let dkey = ring.daemon.sign_key();
    let mut a = mobile.sessions.open(&dkey).unwrap();
    echo_round(&mut a, b"a");
    // The Relay loses the first answer of the next open, and only that one.
    let dropped = Arc::new(Mutex::new(0usize));
    let d = dropped.clone();
    r.tamper(
        &ring.ring_id(),
        &ring.mobile.sign_key(),
        Some(Box::new(move |_, p| {
            let mut d = d.lock().unwrap();
            if is_kind(&p, Kind::Hs2) && *d == 0 {
                *d += 1;
                return Verdict::Deliver(vec![]);
            }
            Verdict::Deliver(vec![p])
        })),
    );
    let sessions = mobile.sessions.clone();
    let opener = std::thread::spawn(move || sessions.open(&dkey));
    wait_until("the first answer is lost", || *dropped.lock().unwrap() == 1);
    // The responder answered a new session, the initiator never heard: the old session
    // still carries traffic both ways.
    assert!(
        echo_within(&a, b"during the overlap", Duration::from_secs(1)),
        "the responder dropped the old session at the new first message"
    );
    let mut b = opener.join().unwrap().expect("the retry opens");
    assert_ne!(b.sid(), a.sid());
    echo_round(&mut b, b"b");
    let first = daemon.accepted.lock().unwrap()[0].try_clone();
    assert!(first.wait_closed(WAIT), "the old session retires");
    // The lost attempt's session was never handed to the Daemon.
    assert_eq!(daemon.accepted.lock().unwrap().len(), 2);
    assert_eq!(open_accepted(&daemon)[0].sid(), b.sid());
}

#[test]
fn failed_hs2_send_keeps_the_old_session() {
    let r = relay();
    let ring = TestRing::new(&r.url());
    // The Daemon's send queue takes a v1 answer and small DATA, never a v2 answer (its
    // 1088-byte ciphertext): that answer fails with Backpressure at once.
    let daemon = side_tuned(
        &r,
        &ring,
        &ring.daemon,
        Accept::Echo,
        Tune {
            queue_bytes: Some(1_200),
            ..Tune::default()
        },
    );
    let mobile = side(&r, &ring, &ring.mobile, false);
    let answers = Arc::new(Mutex::new(0usize));
    let n = answers.clone();
    r.tamper(
        &ring.ring_id(),
        &ring.mobile.sign_key(),
        Some(Box::new(move |_, p| {
            if is_kind(&p, Kind::Hs2) {
                *n.lock().unwrap() += 1;
            }
            Verdict::Deliver(vec![p])
        })),
    );
    let mut a = mobile.sessions.open(&ring.daemon.sign_key()).unwrap();
    echo_round(&mut a, b"a");
    assert_eq!(*answers.lock().unwrap(), 1);
    let (_, hs1) = Initiator::start_version(
        &ring.mobile,
        &ring.ring_id(),
        &daemon_member(&ring),
        contract::now_ms() + 60_000,
        Version::V2,
    )
    .unwrap();
    inject_from(
        &r,
        &ring,
        ring.mobile.sign_key(),
        ring.daemon.sign_key(),
        &hs1,
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        *answers.lock().unwrap(),
        1,
        "the v2 answer could not be queued"
    );
    assert!(
        echo_within(&a, b"still there", Duration::from_secs(2)),
        "a failed answer took the old session with it"
    );
    assert_eq!(daemon.accepted.lock().unwrap().len(), 1);
}

#[test]
fn duplicate_hs1_makes_one_candidate() {
    let r = relay();
    let ring = TestRing::new(&r.url());
    let daemon = side(&r, &ring, &ring.daemon, true);
    let mobile = side_tuned(&r, &ring, &ring.mobile, Accept::None, long(3_000));
    let dkey = ring.daemon.sign_key();
    let mut a = mobile.sessions.open(&dkey).unwrap();
    echo_round(&mut a, b"a");
    // Every first message arrives twice; every answer is held back.
    r.tamper(
        &ring.ring_id(),
        &dkey,
        Some(Box::new(|_, p| {
            if is_kind(&p, Kind::Hs1) {
                return Verdict::Deliver(vec![p.clone(), p]);
            }
            Verdict::Deliver(vec![p])
        })),
    );
    let held: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    let h = held.clone();
    r.tamper(
        &ring.ring_id(),
        &ring.mobile.sign_key(),
        Some(Box::new(move |_, p| {
            if is_kind(&p, Kind::Hs2) {
                h.lock().unwrap().push(p);
                return Verdict::Deliver(vec![]);
            }
            Verdict::Deliver(vec![p])
        })),
    );
    let sessions = mobile.sessions.clone();
    let opener = std::thread::spawn(move || sessions.open(&dkey));
    wait_until("an answer", || !held.lock().unwrap().is_empty());
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(held.lock().unwrap().len(), 1, "one answer for two copies");
    assert!(
        echo_within(&a, b"overlap", Duration::from_secs(1)),
        "the old session died before the new one carried anything"
    );
    for p in held.lock().unwrap().drain(..) {
        inject_from(&r, &ring, dkey, ring.mobile.sign_key(), &p);
    }
    let mut b = opener.join().unwrap().expect("opens with the held answer");
    echo_round(&mut b, b"b");
    let first = daemon.accepted.lock().unwrap()[0].try_clone();
    assert!(first.wait_closed(WAIT));
    assert_eq!(daemon.accepted.lock().unwrap().len(), 2);
    let live = open_accepted(&daemon);
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].sid(), b.sid());
}

#[test]
fn crossing_retry_and_concurrent_opens_converge() {
    let r = relay();
    let ring = TestRing::new(&r.url());
    // The initiator retries after 1.5 s; the responder's candidates live 30 s.
    let daemon = side(&r, &ring, &ring.daemon, true);
    let mobile = side_tuned(&r, &ring, &ring.mobile, Accept::None, long(1_500));
    let dkey = ring.daemon.sign_key();
    let mut a = mobile.sessions.open(&dkey).unwrap();
    echo_round(&mut a, b"a");
    // Attempt 1's answer is held until attempt 2's answer exists (so attempt 2's first
    // message has reached the responder), then both arrive, the stale one first.
    let held: Arc<Mutex<Option<Vec<u8>>>> = Arc::default();
    let h = held.clone();
    r.tamper(
        &ring.ring_id(),
        &ring.mobile.sign_key(),
        Some(Box::new(move |_, p| {
            if is_kind(&p, Kind::Hs2) {
                let mut h = h.lock().unwrap();
                return match h.take() {
                    None => {
                        *h = Some(p);
                        Verdict::Deliver(vec![])
                    }
                    Some(first) => Verdict::Deliver(vec![first, p]),
                };
            }
            Verdict::Deliver(vec![p])
        })),
    );
    let sessions = mobile.sessions.clone();
    let opener = std::thread::spawn(move || sessions.open(&dkey));
    wait_until("attempt 1's answer is held", || {
        held.lock().unwrap().is_some()
    });
    assert!(
        echo_within(&a, b"while held", Duration::from_secs(1)),
        "the old session died while the answer was held"
    );
    let mut b = opener.join().unwrap().expect("attempt 2 opens");
    echo_round(&mut b, b"b");
    assert!(daemon.accepted.lock().unwrap()[0].wait_closed(WAIT));
    let live = open_accepted(&daemon);
    assert_eq!(live.len(), 1, "one session per peer on the responder");
    assert_eq!(live[0].sid(), b.sid(), "the one the initiator holds");
    assert_eq!(daemon.sessions.peers(), vec![ring.mobile.sign_key()]);
    r.tamper(&ring.ring_id(), &ring.mobile.sign_key(), None);

    // Two opens of the same peer at once: whichever the initiator keeps, the responder
    // ends up with that one.
    let opens: Vec<_> = (0..2)
        .map(|_| {
            let sessions = mobile.sessions.clone();
            std::thread::spawn(move || sessions.open(&dkey))
        })
        .collect();
    let streams: Vec<SessionStream> = opens
        .into_iter()
        .filter_map(|t| t.join().unwrap().ok())
        .collect();
    let mut kept: Vec<SessionStream> = streams.into_iter().filter(|s| s.is_open()).collect();
    assert_eq!(kept.len(), 1, "the initiator keeps one session");
    let mut kept = kept.remove(0);
    echo_round(&mut kept, b"converged");
    wait_until("the responder retired the rest", || {
        open_accepted(&daemon).len() == 1
    });
    assert_eq!(open_accepted(&daemon)[0].sid(), kept.sid());
    assert_eq!(daemon.sessions.candidate_sid(&ring.mobile.sign_key()), None);

    // A Daemon's open to a Desktop (the true simultaneous open the roles forbid) is refused
    // by the Daemon itself and leaves no session or candidate on the responder.
    let desk = side(&r, &ring, &ring.desktop, true);
    match daemon.sessions.open(&ring.desktop.sign_key()) {
        Err(SessionError::Refused(e)) => assert_eq!(e, DAEMON_OPENS_DAEMONS),
        Err(e) => panic!("expected the refusal, got {e}"),
        Ok(_) => panic!("a daemon opened a session"),
    }
    assert_eq!(desk.sessions.candidate_sid(&dkey), None);
    assert!(desk.accepted.lock().unwrap().is_empty());
    assert!(desk.sessions.peers().is_empty());
}

#[test]
fn a_late_first_message_ends_the_initiators_stream() {
    // The answer arrives, the initiator's first DATA does not reach the responder before
    // the candidate expires: the initiator's stream ends (it does not hang), and a new
    // open works.
    let r = relay();
    let ring = TestRing::new(&r.url());
    let daemon = side_tuned(
        &r,
        &ring,
        &ring.daemon,
        Accept::Echo,
        Tune {
            candidate_timeout: Some(Duration::from_millis(300)),
            ..Tune::default()
        },
    );
    let mobile = side(&r, &ring, &ring.mobile, false);
    let dkey = ring.daemon.sign_key();
    let held: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    let h = held.clone();
    r.tamper(
        &ring.ring_id(),
        &dkey,
        Some(Box::new(move |_, p| {
            if is_data(&p) {
                h.lock().unwrap().push(p);
                return Verdict::Deliver(vec![]);
            }
            Verdict::Deliver(vec![p])
        })),
    );
    let mut s = mobile.sessions.open(&dkey).unwrap();
    s.write_all(b"hello").unwrap();
    assert!(s.wait_closed(WAIT), "the initiator waits on a dead session");
    let mut buf = [0u8; 8];
    assert_eq!(s.read(&mut buf).unwrap(), 0, "a clean end of stream");
    assert!(s.ended().unwrap().contains("not confirmed in time"));
    assert!(mobile.sessions.peers().is_empty());
    // The held message arrives late: it confirms nothing.
    r.tamper(&ring.ring_id(), &dkey, None);
    for p in held.lock().unwrap().drain(..) {
        inject_from(&r, &ring, ring.mobile.sign_key(), dkey, &p);
    }
    let mut again = mobile.sessions.open(&dkey).unwrap();
    echo_round(&mut again, b"again");
    let accepted = daemon.accepted.lock().unwrap();
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].sid(), again.sid());
}

#[test]
fn a_server_first_write_waits_for_confirmation() {
    let r = relay();
    let ring = TestRing::new(&r.url());
    let daemon = side_with(&r, &ring, &ring.daemon, Accept::Greet);
    let mobile = side(&r, &ring, &ring.mobile, false);
    let from_daemon = Arc::new(Mutex::new(0usize));
    let n = from_daemon.clone();
    r.tamper(
        &ring.ring_id(),
        &ring.mobile.sign_key(),
        Some(Box::new(move |_, p| {
            if is_data(&p) {
                *n.lock().unwrap() += 1;
            }
            Verdict::Deliver(vec![p])
        })),
    );
    let mut s = mobile.sessions.open(&ring.daemon.sign_key()).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    // Answered, not confirmed: the Daemon has no stream to write on, so nothing is sent.
    assert!(daemon.accepted.lock().unwrap().is_empty());
    assert_eq!(*from_daemon.lock().unwrap(), 0);
    // The client speaks first; the greeting follows the confirmation, then the echo.
    s.write_all(b"hello").unwrap();
    let mut got = vec![0u8; GREETING.len() + 5];
    s.read_exact(&mut got).unwrap();
    assert_eq!(&got[..GREETING.len()], GREETING);
    assert_eq!(&got[GREETING.len()..], b"hello");
    assert_eq!(daemon.accepted.lock().unwrap().len(), 1);
}

// ---- Daemons meet as Peers (ADR-0023, slice 5) -----------------------------------------

/// A Daemon with both managers ([`SessionPair`]) on one Connector; its inbound sessions echo
/// and are kept with the role they were mapped to.
struct PairSide {
    pair: SessionPair,
    connector: Arc<Connector>,
    accepted: Arc<Mutex<Vec<(Role, SessionStream)>>>,
}

fn pair_side(r: &TestRelay, ring: &TestRing, keys: &Arc<DeviceKeys>) -> PairSide {
    pair_side_opening(r, ring, keys, Version::V1)
}

fn pair_side_opening(
    r: &TestRelay,
    ring: &TestRing,
    keys: &Arc<DeviceKeys>,
    version: Version,
) -> PairSide {
    let accepted: Arc<Mutex<Vec<(Role, SessionStream)>>> = Arc::default();
    let acc = accepted.clone();
    let accept: Arc<dyn Fn(Incoming) + Send + Sync> = Arc::new(move |inc: Incoming| {
        let mut s = inc.stream;
        acc.lock().unwrap().push((inc.role, s.try_clone()));
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 100_000];
            while let Ok(n) = s.read(&mut buf) {
                if n == 0 || s.write_all(&buf[..n]).is_err() {
                    return;
                }
            }
        });
    });
    let mut out = cfg(keys);
    out.open_version = version;
    let pair = SessionPair::new(cfg(keys), accept, out);
    let mut client = contract::config(&r.target(), &ring.chain, keys.clone());
    client.timeouts = RingTimeouts {
        connect: Duration::from_secs(5),
        request: Duration::from_secs(2),
        ..RingTimeouts::default()
    };
    let mut cc = ConnectorConfig::new(client);
    cc.backoff_unit = Duration::from_millis(10);
    let connector = Arc::new(
        Connector::start(
            cc,
            Arc::new(SessionPairEvents {
                pair: pair.clone(),
                next: None,
            }),
        )
        .unwrap(),
    );
    pair.attach(&connector);
    let deadline = Instant::now() + WAIT;
    while connector.state() != (LinkState::Connected { limited: false }) {
        assert!(Instant::now() < deadline, "connected");
        std::thread::sleep(Duration::from_millis(10));
    }
    PairSide {
        pair,
        connector,
        accepted,
    }
}

/// A Ring with a second Daemon, `second`.
fn two_daemons(r: &TestRelay) -> (TestRing, Arc<DeviceKeys>) {
    let mut ring = TestRing::new(&r.url());
    let second = contract::keys();
    ring.next(|draft| draft.add(contract::member(&second, "second", Role::Daemon)));
    (ring, second)
}

/// The Daemon G (`ring.daemon`) takes a session another Daemon H opens, in both handshake
/// versions, and maps it to `Daemon`: lone managers and a pair's alike.
#[test]
fn daemon_to_daemon_accepted_v1_and_v2() {
    for version in [Version::V1, Version::V2] {
        // Lone managers: H opens, G answers.
        let r = relay();
        let (ring, h) = two_daemons(&r);
        let g = side(&r, &ring, &ring.daemon, true);
        let opener = side_opening(&r, &ring, &h, Accept::None, Some(version));
        let mut s = opener.sessions.open(&ring.daemon.sign_key()).unwrap();
        assert_eq!(s.version(), version);
        assert_eq!(s.role(), Role::Daemon);
        echo_round(&mut s, b"peer");
        let acc = g.accepted.lock().unwrap()[0].try_clone();
        assert_eq!(acc.role(), Role::Daemon);
        assert_eq!(acc.peer(), h.sign_key());
        s.close("done");
        assert!(acc.wait_closed(WAIT));

        // A pair's outbound side to a pair's inbound side.
        let r = relay();
        let (ring, h) = two_daemons(&r);
        let gp = pair_side(&r, &ring, &ring.daemon);
        let hp = pair_side_opening(&r, &ring, &h, version);
        let mut s = hp.pair.open(&ring.daemon.sign_key(), &|| false).unwrap();
        assert_eq!(s.version(), version);
        assert_eq!(s.role(), Role::Daemon);
        echo_round(&mut s, b"pair");
        let got = gp.accepted.lock().unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, Role::Daemon);
        assert_eq!(got[0].1.peer(), h.sign_key());
    }
}

/// E8: a Desktop's and a Mobile's responder refuse a Daemon's first message, in both
/// versions. As hostlink and the Mobile's ffi build them (`Sessions::new(cfg, None)`) they
/// answer nothing at all; even one with an Acceptor answers only the authenticated
/// refusal, and maps nothing to `Daemon`.
#[test]
fn desktop_and_mobile_responders_refuse_a_daemon_hs1() {
    for shipped in [true, false] {
        let r = relay();
        let ring = TestRing::new(&r.url());
        // What the Relay routes to the Daemon: the responders' answers.
        let answers: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
        let a = answers.clone();
        r.tamper(
            &ring.ring_id(),
            &ring.daemon.sign_key(),
            Some(Box::new(move |_, p| {
                if kind_of(&p).is_some_and(|(_, k)| k == Kind::Hs2) {
                    a.lock().unwrap().push(p.clone());
                }
                Verdict::Deliver(vec![p])
            })),
        );
        let _daemon = side(&r, &ring, &ring.daemon, false);
        // As shipped: no Acceptor. Otherwise one that would take anything it may.
        let desk = side(&r, &ring, &ring.desktop, !shipped);
        let mobile = side(&r, &ring, &ring.mobile, !shipped);
        let mut ts = contract::now_ms();
        let mut n = 0;
        for (to, responder) in [(&ring.desktop, &desk), (&ring.mobile, &mobile)] {
            let member = ring.chain.head().member(&to.sign_key()).unwrap().clone();
            for v in [Version::V1, Version::V2] {
                ts += 1;
                let (mut init, m) =
                    Initiator::start_version(&ring.daemon, &ring.ring_id(), &member, ts, v)
                        .unwrap();
                inject_from(&r, &ring, ring.daemon.sign_key(), to.sign_key(), &m);
                if shipped {
                    std::thread::sleep(Duration::from_millis(300));
                    assert!(
                        answers.lock().unwrap().is_empty(),
                        "a shipped responder answered"
                    );
                } else {
                    // The authenticated refusal, never a session.
                    n += 1;
                    wait_until("the refusal", || answers.lock().unwrap().len() == n);
                    let answer = answers.lock().unwrap()[n - 1].clone();
                    assert_eq!(
                        init.finish(&answer).err(),
                        Some(xshell_protocol::ring::noise::NoiseError::Refused(
                            "forbidden".into()
                        ))
                    );
                }
                assert!(responder.sessions.peers().is_empty());
                assert_eq!(
                    responder.sessions.candidate_sid(&ring.daemon.sign_key()),
                    None
                );
                assert!(responder.accepted.lock().unwrap().is_empty());
            }
        }
    }
}

/// A Daemon that is no member of the head gets no answer from a Daemon (nothing to tell a
/// stranger), nor does a removed one.
#[test]
fn non_member_daemon_gets_no_answer() {
    let r = relay();
    let (mut ring, h) = two_daemons(&r);
    let g = side(&r, &ring, &ring.daemon, true);
    let stranger = contract::keys();
    let member = ring
        .chain
        .head()
        .member(&ring.daemon.sign_key())
        .unwrap()
        .clone();
    for v in [Version::V1, Version::V2] {
        let (_, m) =
            Initiator::start_version(&stranger, &ring.ring_id(), &member, contract::now_ms(), v)
                .unwrap();
        inject_from(&r, &ring, stranger.sign_key(), ring.daemon.sign_key(), &m);
    }
    // H, removed from the Ring, sends a first message made under its old head.
    let hkey = h.sign_key();
    let next = ring.next(|d| {
        d.remove(&hkey);
    });
    let (desk, _) = contract::connect(&r.target(), &ring.up_to(3), ring.desktop.clone());
    desk.publish_roster(&next).unwrap();
    wait_until("G adopted the removal", || {
        g.connector.chain().head().member(&hkey).is_none()
    });
    for v in [Version::V1, Version::V2] {
        let (_, m) =
            Initiator::start_version(&h, &ring.ring_id(), &member, contract::now_ms(), v).unwrap();
        inject_from(&r, &ring, hkey, ring.daemon.sign_key(), &m);
    }
    // A barrier: a Mobile's session to G passes the same route afterwards.
    let mobile = side(&r, &ring, &ring.mobile, false);
    let mut s = mobile.sessions.open(&ring.daemon.sign_key()).unwrap();
    echo_round(&mut s, b"barrier");
    let accepted = g.accepted.lock().unwrap();
    assert_eq!(accepted.len(), 1);
    assert_eq!(accepted[0].role(), Role::Mobile);
    assert_eq!(g.sessions.candidate_sid(&stranger.sign_key()), None);
    assert_eq!(g.sessions.candidate_sid(&hkey), None);
}

/// Each Daemon opens its own session to the other at the same time: the two directions
/// live side by side, each in its own manager, and every message reaches its own session.
#[test]
fn bidirectional_sessions_on_two_sessions_objects_coexist() {
    let r = relay();
    let (ring, h) = two_daemons(&r);
    let g = pair_side(&r, &ring, &ring.daemon);
    let hp = pair_side_opening(&r, &ring, &h, Version::V2);
    let (gkey, hkey) = (ring.daemon.sign_key(), h.sign_key());
    let (gpair, hpair) = (g.pair.clone(), hp.pair.clone());
    let a = std::thread::spawn(move || gpair.open(&hkey, &|| false));
    let b = std::thread::spawn(move || hpair.open(&gkey, &|| false));
    let (mut g_to_h, mut h_to_g) = (a.join().unwrap().unwrap(), b.join().unwrap().unwrap());
    // A Mobile's session to G alongside.
    let mobile = side(&r, &ring, &ring.mobile, false);
    let mut m = mobile.sessions.open(&gkey).unwrap();
    for round in 0..5u8 {
        echo_round(&mut g_to_h, &[b'g', round]);
        echo_round(&mut h_to_g, &[b'h', round]);
        echo_round(&mut m, &[b'm', round]);
    }
    assert!(g_to_h.is_open() && h_to_g.is_open() && m.is_open());
    assert_ne!(g_to_h.sid(), h_to_g.sid());
    let roles = |p: &PairSide| -> Vec<Role> {
        let mut v: Vec<Role> = p.accepted.lock().unwrap().iter().map(|(r, _)| *r).collect();
        v.sort_by_key(|r| format!("{r:?}"));
        v
    };
    assert_eq!(roles(&g), vec![Role::Daemon, Role::Mobile]);
    assert_eq!(roles(&hp), vec![Role::Daemon]);
    assert_eq!(g.pair.inbound().peers().len(), 2);
    assert_eq!(g.pair.outbound().peers(), vec![hkey]);
    // Single flight: a second open while one is live is refused, never replacing it.
    match g.pair.open(&hkey, &|| false) {
        Err(SessionError::Refused(e)) => assert_eq!(e, ALREADY_OPEN),
        Err(e) => panic!("expected the refusal, got {e}"),
        Ok(_) => panic!("a second session replaced the live one"),
    }
    match g.pair.inbound().open(&hkey) {
        Err(SessionError::Refused(e)) => assert_eq!(e, ANSWERS_ONLY),
        Err(e) => panic!("expected the refusal, got {e}"),
        Ok(_) => panic!("the inbound side opened a session"),
    }
    echo_round(&mut g_to_h, b"still the one");
    // Closed, it may be opened again.
    g_to_h.close("done");
    let mut again = g.pair.open(&hkey, &|| false).unwrap();
    echo_round(&mut again, b"again");
    echo_round(&mut h_to_g, b"other direction untouched");
}

/// Dialing is single-flight per peer: concurrent opens to one Daemon make one session.
#[test]
fn concurrent_opens_to_one_daemon_make_one_session() {
    let r = relay();
    let (ring, h) = two_daemons(&r);
    let _g = pair_side(&r, &ring, &h);
    let me = pair_side(&r, &ring, &ring.daemon);
    let hkey = h.sign_key();
    let opens: Vec<_> = (0..6)
        .map(|_| {
            let p = me.pair.clone();
            std::thread::spawn(move || p.open(&hkey, &|| false))
        })
        .collect();
    let results: Vec<_> = opens.into_iter().map(|t| t.join().unwrap()).collect();
    let mut ok: Vec<SessionStream> = results
        .iter()
        .filter_map(|r| r.as_ref().ok().map(|s| s.try_clone()))
        .collect();
    assert_eq!(ok.len(), 1, "one dial wins");
    for r in results.iter().filter_map(|r| r.as_ref().err()) {
        assert_eq!(r, &SessionError::Refused(ALREADY_OPEN.into()));
    }
    echo_round(&mut ok[0], b"the one");
}

/// A removal ends the sessions with that Daemon in both directions, and a Relay error
/// naming it ends both.
#[test]
fn sweep_kills_both_directions() {
    let r = relay();
    let (mut ring, h) = two_daemons(&r);
    let g = pair_side(&r, &ring, &ring.daemon);
    let hp = pair_side(&r, &ring, &h);
    let (gkey, hkey) = (ring.daemon.sign_key(), h.sign_key());
    let mut out = g.pair.open(&hkey, &|| false).unwrap();
    let mut inc = hp.pair.open(&gkey, &|| false).unwrap();
    echo_round(&mut out, b"out");
    echo_round(&mut inc, b"in");
    let g_in = g.accepted.lock().unwrap()[0].1.try_clone();
    // A Relay error naming H: both of G's directions die.
    g.pair.error(&ErrorCode::Quota, Some(hkey));
    assert!(out.wait_closed(WAIT) && g_in.wait_closed(WAIT));
    assert!(g.pair.inbound().peers().is_empty() && g.pair.outbound().peers().is_empty());
    // Again, and H is removed from the Ring.
    let mut out = g.pair.open(&hkey, &|| false).unwrap();
    inc.close("again");
    let mut inc = hp.pair.open(&gkey, &|| false).unwrap();
    echo_round(&mut out, b"out");
    echo_round(&mut inc, b"in");
    let g_in = g.accepted.lock().unwrap()[1].1.try_clone();
    let next = ring.next(|d| {
        d.remove(&hkey);
    });
    let (desk, _) = contract::connect(&r.target(), &ring.up_to(3), ring.desktop.clone());
    desk.publish_roster(&next).unwrap();
    assert!(out.wait_closed(WAIT), "G's own session to H lives on");
    assert!(g_in.wait_closed(WAIT), "H's session to G lives on");
    wait_until("G's managers forgot H", || {
        g.pair.inbound().peers().is_empty() && g.pair.outbound().peers().is_empty()
    });
    assert!(g.pair.open(&hkey, &|| false).is_err());
    let _ = &hp.connector;
}

/// Review of B1, finding 2: a delayed older head (one before H was admitted) does not end
/// a session a newer head allows.
#[test]
fn a_delayed_older_head_does_not_end_newer_sessions() {
    let r = relay();
    let (ring, h) = two_daemons(&r);
    let g = pair_side(&r, &ring, &ring.daemon);
    let hp = pair_side(&r, &ring, &h);
    let hkey = h.sign_key();
    let mut out = g.pair.open(&hkey, &|| false).unwrap();
    echo_round(&mut out, b"out");
    let newest = ring.chain.head().clone();
    g.pair.sweep(&newest);
    // The head before H was added arrives late.
    let older = ring.up_to(newest.version() - 1);
    assert!(older.head().member(&hkey).is_none());
    g.pair.sweep(older.head());
    g.pair.sweep_chain(&older);
    assert!(
        !out.wait_closed(Duration::from_millis(300)),
        "an older head ended it"
    );
    echo_round(&mut out, b"still");
    let _ = &hp.connector;
}

/// P5: this Daemon's own revocation (a head that no longer makes it an effective member)
/// ends its sessions in both directions at once, while the Relay still routes it and the
/// other Daemon stays a member; and nothing is installed for it afterwards.
#[test]
fn local_revocation_ends_both_directions_with_presence_unchanged() {
    let r = relay();
    let (mut ring, h) = two_daemons(&r);
    let g = pair_side(&r, &ring, &ring.daemon);
    let hp = pair_side(&r, &ring, &h);
    let (gkey, hkey) = (ring.daemon.sign_key(), h.sign_key());
    let mut out = g.pair.open(&hkey, &|| false).unwrap();
    let mut inc = hp.pair.open(&gkey, &|| false).unwrap();
    echo_round(&mut out, b"out");
    echo_round(&mut inc, b"in");
    let g_in = g.accepted.lock().unwrap()[0].1.try_clone();
    // G learns it was removed; H is still listed, and the head is not published, so the
    // Relay keeps both connected.
    let next = ring.next(|d| {
        d.remove(&gkey);
    });
    assert!(next.member(&hkey).is_some());
    g.pair.sweep(&next);
    assert!(out.wait_closed(WAIT), "G's own session to H lives on");
    assert!(g_in.wait_closed(WAIT), "H's session to G lives on at G");
    assert!(g.pair.inbound().peers().is_empty() && g.pair.outbound().peers().is_empty());
    assert_eq!(
        g.connector.state(),
        LinkState::Connected { limited: false },
        "presence unchanged"
    );
    // A new session from H is not installed at G.
    let started = Instant::now();
    let cancel = move || started.elapsed() > Duration::from_secs(2);
    assert!(hp.pair.open(&gkey, &cancel).is_err());
    assert!(g.pair.inbound().peers().is_empty());
}
