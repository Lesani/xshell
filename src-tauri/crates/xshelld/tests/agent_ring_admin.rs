#![cfg(unix)]
//! Ring administration by agents (ADR-0023, slice 6, #178), end to end in process: a real
//! Daemon, its real local Desktop link (hostlink `Manager`, Local Host over the Unix socket)
//! with the Desktop's `RingAdmin`, and a local workerd Relay. Never the production Relay.
//! Agents are fake `claude` Terminals calling `agent.op` with their claim.
//!
//! The suite needs `XSHELL_ADOPTION_RELAY_DIR` and `WORKERD` (see `desktop/workerd.rs`).

mod common;
#[path = "desktop/relay_fixture.rs"]
mod fixture;
#[path = "desktop/workerd.rs"]
#[allow(dead_code)]
mod workerd;

use common::*;
use fixture::*;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;
use workerd::Relay;
use xshell_hostlink::ring::agent_admin::RingAdmin;
use xshell_hostlink::ring::{AdoptionTestHook, AdoptionTestPoint, DesktopRingConfig};
use xshell_hostlink::{HostConfig, Transport, TransportFactory};
use xshell_protocol::agent_control::{AgentOp, CallerClaim, RequestedRight, RightsChange};
use xshell_protocol::msg::{ClientMsg, Hello, OpenSpec, ServerMsg};
use xshell_protocol::ring::device_code::DeviceCode;
use xshell_protocol::ring::SignKey;
use xshell_protocol::ring_admin::{DeviceCodeWords, PairExpect};
use xshelld::server::{Config, Role, ServerHandle};

// ── What the test process prints ────────────────────────────────────────

static DIAG: Mutex<String> = Mutex::new(String::new());

fn diag_sink(msg: std::fmt::Arguments<'_>) {
    let mut d = DIAG.lock().unwrap();
    d.push_str(&msg.to_string());
    d.push('\n');
}

/// Every Daemon and hostlink line this process writes: stderr goes to a file, hostlink's
/// diagnostics to a buffer (R6: no Device Code word may appear in either).
fn capture() -> PathBuf {
    static PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let p = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("agent_ring_admin-{}.log", std::process::id()));
        // stderr only: libtest reports on stdout.
        let stdout = unsafe { libc::dup(1) };
        xshelld::log::redirect_to_log(&p).unwrap();
        unsafe { libc::dup2(stdout, 1) };
        xshell_protocol::diag::set_sink(diag_sink);
        p
    })
    .clone()
}

fn printed() -> String {
    let log = std::fs::read_to_string(capture()).unwrap_or_default();
    format!("{log}\n{}", DIAG.lock().unwrap())
}

/// No two adjacent words of `words` were printed, with a space or a dash between them (a
/// single common word, such as the fixture's device name "same name", proves nothing).
fn assert_no_words(words: &str) {
    let all = printed().to_ascii_lowercase();
    let w: Vec<&str> = words.split([' ', '-']).filter(|w| !w.is_empty()).collect();
    for pair in w.windows(2) {
        for sep in [" ", "-"] {
            let p = format!("{}{sep}{}", pair[0], pair[1]);
            assert!(!all.contains(&p), "Device Code words {p:?} were printed");
        }
    }
}

// ── A computer: Daemon, Desktop Ring, Manager with its Local Host ───────

struct LocalOnly(PathBuf);
impl TransportFactory for LocalOnly {
    fn for_host(&self, _: &HostConfig) -> Box<dyn Transport> {
        panic!("Local must not construct SSH")
    }
    fn direct(&self, cfg: &HostConfig) -> Option<Box<dyn xshell_hostlink::Dialer>> {
        assert_eq!(cfg.id, "local");
        Some(Box::new(xshell_hostlink::UnixSocketDialer {
            path: self.0.clone(),
        }))
    }
}

fn fast(c: &mut Config) {
    c.ring_admin_wait.nonce = Duration::from_secs(3);
    c.ring_admin_wait.status = Duration::from_secs(8);
}

/// A computer whose Desktop answers its Daemon's Ring requests.
fn desktop_with(
    relay: &Relay,
    tweak: impl FnOnce(&mut Config),
    ring: impl FnOnce(&mut DesktopRingConfig),
) -> Computer {
    capture();
    shared_fake_agents();
    let c = Computer::at_url(
        &relay.url(),
        |cfg| {
            fast(cfg);
            tweak(cfg)
        },
        |home| Arc::new(LocalOnly(home.paths().socket)),
        ring,
    );
    *c.events.ring_admin.lock().unwrap() = Some(Arc::new(RingAdmin::new(
        c.ring.clone(),
        Arc::downgrade(&c.manager),
        "1.5.0".into(),
        Box::new(|| {}),
    )));
    c.manager.set_local(HostConfig {
        id: "local".into(),
        name: "This computer".into(),
        ssh_target: "local".into(),
        color: None,
        daemon_command: None,
        launch_prefixes: Default::default(),
    });
    wait("Local usable", || {
        c.manager.host("local").unwrap().status().usable()
    });
    c
}

fn desktop(relay: &Relay) -> Computer {
    desktop_with(relay, |_| {}, |_| {})
}

fn srv(c: &Computer) -> &ServerHandle {
    c.daemon.as_ref().unwrap()
}

/// The keys in `c`'s Ring as its Desktop sees them.
fn members(c: &Computer) -> Vec<SignKey> {
    c.ring
        .view()
        .members
        .iter()
        .flat_map(|m| std::iter::once(m.sign_key).chain(m.daemon_key))
        .collect()
}

/// A standalone Daemon (`xshelld pair`) joins: `approve` gets its code.
fn standalone(guest: &Computer, relay: &Relay, approve: impl FnOnce(DeviceCode)) -> SignKey {
    let (tx, rx) = mpsc::channel();
    let url = relay.url();
    std::thread::scope(|scope| {
        let joined = scope.spawn(|| {
            guest.daemon.as_ref().unwrap().adopt_standalone(
                &url,
                Duration::from_secs(30),
                &Arc::new(AtomicBool::new(false)),
                |code| tx.send(code.clone()).unwrap(),
                |p, lease| Ok(Some(lease.confirm(&p.proposal_hash)?)),
            )
        });
        approve(rx.recv_timeout(WAIT).unwrap());
        joined.join().unwrap().unwrap();
    });
    common::ring::identity(guest.daemon.as_ref().unwrap()).0
}

// ── Agents ──────────────────────────────────────────────────────────────

const AGENT: &str =
    "echo \"$XSHELL_TERMINAL_ID $XSHELL_TERMINAL_KEY\" > terminal.id\n: > started\n";

struct Agent {
    id: Uuid,
    cwd: PathBuf,
    _reaper: FakeReaper,
}

impl Agent {
    fn claim(&self) -> CallerClaim {
        let until = Instant::now() + WAIT;
        loop {
            let s = std::fs::read_to_string(self.cwd.join("terminal.id")).unwrap_or_default();
            if let Some((id, key)) = s.trim().split_once(' ') {
                let (t, run) = id.split_once('.').unwrap();
                return CallerClaim {
                    terminal: t.parse().unwrap(),
                    run: run.parse().unwrap(),
                    key: key.into(),
                };
            }
            assert!(Instant::now() < until, "no terminal.id");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// A person's Desktop connection to `srv` (in process: no Terminal around it).
fn person(srv: &ServerHandle) -> Client {
    Client::in_process(srv, Role::Desktop)
}

/// A Claude Terminal on `srv`, with Control when `control`.
fn agent(c: &Computer, control: bool) -> Agent {
    let srv = srv(c);
    let cwd = c.home.project(&format!("a{}", Uuid::new_v4().simple()));
    std::fs::write(cwd.join("agent.sh"), AGENT).unwrap();
    let sid = Uuid::new_v4().to_string();
    make_jsonl(&c.home, &cwd, &sid);
    let id = Uuid::new_v4();
    let mut desk = person(srv);
    desk.request(&ClientMsg::TermOpen {
        spec: OpenSpec {
            terminal: id,
            launch: xshell_core::launch::LaunchSpec {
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
    let a = Agent {
        id,
        _reaper: FakeReaper(cwd.join("pids.log")),
        cwd,
    };
    a.claim();
    if control {
        rights(srv, id, RightsChange::Control { on: true }).unwrap();
    }
    a
}

fn rights(srv: &ServerHandle, t: Uuid, change: RightsChange) -> Result<Value, String> {
    person(srv).request(&ClientMsg::TermRights {
        terminal: t,
        change,
    })
}

/// `op` as `who` (None: the user) over a surface connection.
fn op(srv: &ServerHandle, who: Option<&Agent>, op: AgentOp) -> Result<Value, String> {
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
    c.request(&ClientMsg::AgentOp {
        caller: who.map(Agent::claim),
        op,
    })
}

fn code(e: &str) -> &str {
    e.split(": ").next().unwrap()
}

fn approve(code: &str, expect: Option<PairExpect>) -> AgentOp {
    AgentOp::RingApprove {
        code: DeviceCodeWords::new(code.into()),
        expect,
    }
}

fn words(c: &DeviceCode) -> String {
    c.format().replace('-', " ")
}

/// A random Device Code nobody offers.
fn nobodys_code() -> String {
    words(&DeviceCode::generate().unwrap())
}

/// The agent's pending removal request on `srv`.
fn removal_request(srv: &ServerHandle, a: &Agent) -> Uuid {
    let mut c = Client::in_process_raw(srv, Role::Desktop);
    let list = c.hello(range(1, 1)).1;
    let rights = list
        .into_iter()
        .find(|i| i.terminal == a.id)
        .and_then(|i| i.rights)
        .expect("rights listed");
    rights
        .requests
        .iter()
        .find(|r| matches!(r.right, RequestedRight::RingRemove { .. }))
        .expect("a removal request")
        .id
}

// ── Without a Relay ─────────────────────────────────────────────────────

/// Order of checks: right before args before Desktop; the user never removes; no Desktop
/// is `no_desktop`; a malformed code is `bad_code`, never quoted, never counted.
#[test]
fn checks_before_any_desktop_is_asked() {
    capture();
    shared_fake_agents();
    let relay = Relay::start();
    let c = Computer::new(&relay); // no Local Host: no Desktop on the socket
    let (ctl, plain) = (agent(&c, true), agent(&c, false));
    let s = srv(&c);
    for o in [
        AgentOp::RingStatus,
        approve("abacus", None),
        AgentOp::RingRemove {
            member: "k".into(),
            reason: None,
        },
        AgentOp::RingUpdate {
            members: vec![],
            all: true,
        },
    ] {
        assert_eq!(code(&op(s, Some(&plain), o).unwrap_err()), "no_right");
    }
    assert_eq!(
        code(&op(s, Some(&ctl), AgentOp::RingStatus).unwrap_err()),
        "no_desktop"
    );
    let malformed = [
        "",
        "abacus",
        "abacus abdomen abide ability able abrasion abreast zzzqq",
        "abacus abdomen abide ability able abrasion abreast abroad abroad",
    ];
    for m in malformed {
        let e = op(s, Some(&ctl), approve(m, None)).unwrap_err();
        assert_eq!(code(&e), "bad_code", "{m:?}");
        assert!(!e.contains("abacus") && !e.contains("zzzqq"), "{e}");
    }
    // Not counted: a valid code is still let through to the (missing) Desktop.
    assert_eq!(
        code(&op(s, Some(&ctl), approve(&nobodys_code(), None)).unwrap_err()),
        "no_desktop"
    );
    // R5: the user never removes.
    let e = op(
        s,
        None,
        AgentOp::RingRemove {
            member: "k".into(),
            reason: None,
        },
    )
    .unwrap_err();
    assert_eq!(code(&e), "person_only");
    // R3: a removal is never asked as a generic request.
    let e = op(
        s,
        Some(&ctl),
        AgentOp::Request {
            right: RequestedRight::RingRemove {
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
            reason: None,
        },
    )
    .unwrap_err();
    assert_eq!(code(&e), "bad_request");
    for m in malformed {
        assert_no_words(m);
    }
}

// ── Approvals ───────────────────────────────────────────────────────────

/// A Control Terminal approves a headless Daemon by its code; `ring-status` then shows it.
/// A code of the wrong kind is refused before anything is signed (R4).
#[test]
fn control_terminal_pairs_headless_daemon_by_code() {
    let relay = Relay::start();
    let a = desktop(&relay);
    a.create();
    let ctl = agent(&a, true);
    let s = srv(&a);
    let st = op(s, Some(&ctl), AgentOp::RingStatus).unwrap();
    assert_eq!(st["inRing"], true);
    assert_eq!(st["members"].as_array().unwrap().len(), 1);
    assert_eq!(st["members"][0]["thisComputer"], true);
    let own = common::ring::identity(s).0.to_string();
    assert_eq!(st["thisHost"]["key"], own);

    // The wrong kind: a standalone Daemon's code with `expect computer`.
    let guest = Computer::new(&relay);
    let (tx, rx) = mpsc::channel::<String>();
    let url = relay.url();
    let first = std::thread::scope(|scope| {
        let joining = scope.spawn(|| {
            guest.daemon.as_ref().unwrap().adopt_standalone(
                &url,
                Duration::from_secs(10),
                &Arc::new(AtomicBool::new(false)),
                |code| tx.send(words(code)).unwrap(),
                |p, lease| Ok(Some(lease.confirm(&p.proposal_hash)?)),
            )
        });
        let w = rx.recv_timeout(WAIT).unwrap();
        let e = op(s, Some(&ctl), approve(&w, Some(PairExpect::Computer))).unwrap_err();
        assert_eq!(code(&e), "wrong_kind", "{e}");
        let _ = joining.join();
        w
    });
    assert!(!members(&a).contains(&common::ring::identity(srv(&guest)).0));

    // The right kind.
    let mut used = String::new();
    let key = standalone(&guest, &relay, |code| {
        used = words(&code);
        let v = op(s, Some(&ctl), approve(&used, Some(PairExpect::Daemon))).unwrap();
        assert_eq!(v["names"].as_array().unwrap().len(), 1, "{v}");
        assert!(v["version"].as_u64().unwrap() >= 2);
    });
    assert!(members(&a).contains(&key));
    let st = op(s, Some(&ctl), AgentOp::RingStatus).unwrap();
    let row = st["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["key"] == key.to_string())
        .expect("the new Daemon is listed")
        .clone();
    assert_eq!(
        (row["kind"].as_str(), row["role"].as_str()),
        (Some("daemon"), Some("daemon"))
    );
    assert_eq!(row["thisComputer"], false);
    assert_no_words(&first);
    assert_no_words(&used);
}

/// Sol F3: an approval held right before its publication past the Daemon's wait: the
/// agent is told `uncertain`, and the Desktop, past the signed expiry, publishes nothing.
#[test]
fn an_approval_past_the_daemons_wait_publishes_nothing() {
    let relay = Relay::start();
    let gate = Gate::default();
    let hook = gate.hook_at(AdoptionTestPoint::ApprovalBeforePublish);
    let a = desktop_with(
        &relay,
        |c| c.ring_admin_wait.approve = Duration::from_secs(3),
        move |c| c.adoption_test_hook = Some(hook),
    );
    a.create();
    let ctl = agent(&a, true);
    let s = srv(&a);
    let version = a.ring.view().version;
    let guest = Computer::new(&relay);
    let (tx, rx) = mpsc::channel::<String>();
    let url = relay.url();
    let used = std::thread::scope(|scope| {
        let joining = scope.spawn(|| {
            guest.daemon.as_ref().unwrap().adopt_standalone(
                &url,
                Duration::from_secs(15),
                &Arc::new(AtomicBool::new(false)),
                |code| tx.send(words(code)).unwrap(),
                |p, lease| Ok(Some(lease.confirm(&p.proposal_hash)?)),
            )
        });
        let w = rx.recv_timeout(WAIT).unwrap();
        let words = w.clone();
        let ctl = &ctl;
        let asking =
            scope.spawn(move || op(s, Some(ctl), approve(&words, Some(PairExpect::Daemon))));
        gate.reached();
        let e = asking.join().unwrap().unwrap_err();
        assert_eq!(code(&e), "uncertain", "{e}");
        gate.release();
        let _ = joining.join();
        w
    });
    std::thread::sleep(Duration::from_secs(1));
    assert!(!members(&a).contains(&common::ring::identity(srv(&guest)).0));
    assert_eq!(a.ring.view().version, version);
    assert_no_words(&used);
}

/// R4: a Computer that would replace its own standalone Daemon in the Ring is never
/// approved by an agent, whatever `expect` says; the person does that in Settings.
#[test]
fn a_replacing_intent_is_refused() {
    let relay = Relay::start();
    let a = desktop(&relay);
    a.create();
    let ctl = agent(&a, true);
    let guest = Computer::new(&relay);
    let key = standalone(&guest, &relay, |code| {
        a.ring.approve_device_code(&code).unwrap();
    });
    assert!(members(&a).contains(&key));
    // Now the guest's Desktop joins as a Computer: it would replace that Daemon unit.
    let companion = guest.companion();
    guest.ring.register_companion(&companion).unwrap();
    for expect in [None, Some(PairExpect::Computer)] {
        let offer = guest.ring.begin_join(&companion).unwrap();
        let w = words(&offer.code);
        let e = op(srv(&a), Some(&ctl), approve(&w, expect)).unwrap_err();
        assert_eq!(code(&e), "would_replace", "{e}");
        offer.cancel_join();
        let _ = offer.wait();
        assert_no_words(&w);
    }
    // Nothing changed: the Daemon unit is still there, no Desktop of the guest joined.
    let view = a.ring.view();
    assert_eq!(view.members.len(), 2);
}

/// R7: the Relay's own throttle (a real 429 from the local Relay) is `relay_busy`, not a
/// refused code; refused codes are counted and stop an agent before the Relay's cooldown.
#[test]
fn relay_throttling_is_relay_busy_and_refused_codes_are_limited() {
    let relay = Relay::start_with_env(&[("PAIR_OPENS_PER_MINUTE", "1")]);
    let a = desktop(&relay);
    a.create();
    let ctl = agent(&a, true);
    let s = srv(&a);
    let first = nobodys_code();
    let e = op(s, Some(&ctl), approve(&first, None)).unwrap_err();
    assert_eq!(code(&e), "code_refused", "{e}");
    let second = nobodys_code();
    let e = op(s, Some(&ctl), approve(&second, None)).unwrap_err();
    assert_eq!(code(&e), "relay_busy", "{e}");
    assert_no_words(&first);
    assert_no_words(&second);

    // A second Terminal with the default Relay limit: two refused codes, then the Daemon
    // stops it (`rate_limited`) without asking the Relay again.
    let relay = Relay::start();
    let b = desktop(&relay);
    b.create();
    let ctl = agent(&b, true);
    let s = srv(&b);
    for _ in 0..2 {
        let e = op(s, Some(&ctl), approve(&nobodys_code(), None)).unwrap_err();
        assert_eq!(code(&e), "code_refused", "{e}");
    }
    let e = op(s, Some(&ctl), approve(&nobodys_code(), None)).unwrap_err();
    assert_eq!(code(&e), "rate_limited", "{e}");
}

// ── Removals ────────────────────────────────────────────────────────────

/// Pauses a removal (or, with [`Gate::hook_at`], another step) right before its
/// publication until released.
#[derive(Clone, Default)]
struct Gate(Arc<(Mutex<(bool, bool)>, Condvar)>);
impl Gate {
    fn hook(&self) -> AdoptionTestHook {
        self.hook_at(AdoptionTestPoint::RemoveBeforePublish)
    }
    fn hook_at(&self, at: AdoptionTestPoint) -> AdoptionTestHook {
        let g = self.clone();
        AdoptionTestHook(Arc::new(move |p| {
            if p == at {
                let (m, cv) = &*g.0;
                let mut st = m.lock().unwrap();
                st.0 = true;
                cv.notify_all();
                let until = Instant::now() + Duration::from_secs(30);
                while !st.1 && Instant::now() < until {
                    st = cv.wait_timeout(st, Duration::from_millis(50)).unwrap().0;
                }
            }
        }))
    }
    fn reached(&self) {
        let (m, cv) = &*self.0;
        let mut st = m.lock().unwrap();
        let until = Instant::now() + WAIT;
        while !st.0 {
            assert!(
                Instant::now() < until,
                "the removal never reached its publication"
            );
            st = cv.wait_timeout(st, Duration::from_millis(50)).unwrap().0;
        }
    }
    fn release(&self) {
        let (m, cv) = &*self.0;
        m.lock().unwrap().1 = true;
        cv.notify_all();
    }
}

/// A Ring of `a` with a standalone Daemon; an agent with Control asked to remove it.
struct Asked {
    guest: Computer,
    key: SignKey,
    ctl: Agent,
    removal: Uuid,
    request: Uuid,
}

fn ask_removal(a: &Computer, relay: &Relay) -> Asked {
    a.create();
    let guest = Computer::new(relay);
    let key = standalone(&guest, relay, |code| {
        a.ring.approve_device_code(&code).unwrap();
    });
    let ctl = agent(a, true);
    let v = op(
        srv(a),
        Some(&ctl),
        AgentOp::RingRemove {
            member: key.to_string(),
            reason: Some("sold it".into()),
        },
    )
    .unwrap();
    assert_eq!(v["state"], "pending", "{v}");
    let removal: Uuid = v["removal"].as_str().unwrap().parse().unwrap();
    let request = removal_request(srv(a), &ctl);
    Asked {
        guest,
        key,
        ctl,
        removal,
        request,
    }
}

fn removal(srv: &ServerHandle, who: &Agent, id: Uuid, timeout_s: u64) -> Value {
    op(
        srv,
        Some(who),
        AgentOp::RingRemoval {
            removal: id,
            timeout_s: Some(timeout_s),
        },
    )
    .unwrap()
}

/// The outcome recorded on the agent's answered request `request` (Sol F7).
fn answered_outcome(srv: &ServerHandle, who: &Agent, request: Uuid) -> Value {
    let r = op(srv, Some(who), AgentOp::Rights { of: None }).unwrap();
    r["answered"]
        .as_array()
        .and_then(|a| a.iter().find(|x| x["id"] == request.to_string()))
        .map(|x| x["outcome"].clone())
        .unwrap_or(Value::Null)
}

fn grant(srv: &ServerHandle, t: Uuid, request: Uuid) -> Result<Value, String> {
    rights(
        srv,
        t,
        RightsChange::Grant {
            request,
            target: None,
            answer_prompts: false,
        },
    )
}

/// A Mobile that negotiated `term.rights.mobile` (slice 7), in process.
fn mobile(srv: &ServerHandle) -> (Client, Vec<xshell_protocol::msg::TerminalInfo>) {
    let mut c = Client::in_process_raw(srv, Role::Mobile);
    let list = c
        .hello_with(range(1, 1), &["call", "term", "term.rights.mobile"])
        .1;
    (c, list)
}

/// Terminal `t`'s rights as a Mobile is shown them, as JSON.
fn mobile_rights(srv: &ServerHandle, t: Uuid) -> Value {
    let (_, list) = mobile(srv);
    let i = list.into_iter().find(|i| i.terminal == t).expect("shown");
    serde_json::to_value(i.rights.expect("rights")).unwrap()
}

/// A removal waits for a person; two grants at once remove the device once; the agent
/// reads the outcome; this computer itself is never removed by an agent.
#[test]
fn removal_needs_one_grant_from_a_person_then_happens_once() {
    let relay = Relay::start();
    let a = desktop(&relay);
    let x = ask_removal(&a, &relay);
    let s = srv(&a);
    assert_eq!(removal(s, &x.ctl, x.removal, 1)["state"], "timeout");
    // A second removal while one waits: refused.
    let e = op(
        s,
        Some(&x.ctl),
        AgentOp::RingRemove {
            member: x.key.to_string(),
            reason: None,
        },
    )
    .unwrap_err();
    assert_eq!(code(&e), "limit_reached");
    // `grant-given` never marks a removal approved without running it (final review,
    // finding 6): refused, still pending.
    let e = rights(
        s,
        x.ctl.id,
        RightsChange::GrantGiven {
            request: x.request,
            target: None,
        },
    )
    .unwrap_err();
    assert_eq!(code(&e), "bad_request", "{e}");
    assert_eq!(removal_request(s, &x.ctl), x.request);
    // Two persons grant at once: one removal.
    let (r1, r2) = std::thread::scope(|scope| {
        let g1 = scope.spawn(|| grant(s, x.ctl.id, x.request));
        let g2 = scope.spawn(|| grant(s, x.ctl.id, x.request));
        (g1.join().unwrap(), g2.join().unwrap())
    });
    assert_eq!(
        [r1.is_ok(), r2.is_ok()].iter().filter(|o| **o).count(),
        1,
        "{r1:?} {r2:?}"
    );
    let err = r1.err().or(r2.err()).unwrap();
    assert_eq!(code(&err), "not_found", "{err}");
    let done = removal(s, &x.ctl, x.removal, 5);
    assert_eq!(done["state"], "removed", "{done}");
    assert!(done["version"].as_u64().is_some());
    assert!(!members(&a).contains(&x.key));
    // The person's answered row says it was removed (Sol F7).
    assert_eq!(
        answered_outcome(s, &x.ctl, x.request),
        serde_json::json!({"state": "removed"})
    );
    // A Mobile reads the same outcome (slice 7 projection).
    let m = mobile_rights(s, x.ctl.id);
    let row = m["answered"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == x.request.to_string())
        .expect("answered row")
        .clone();
    assert_eq!(row["right"]["kind"], "ring-remove", "{row}");
    assert_eq!(row["state"], "given", "{row}");
    assert_eq!(
        row["outcome"],
        serde_json::json!({"state": "removed"}),
        "{row}"
    );
    // This computer: refused at once, whichever of its keys.
    let own = common::ring::identity(s).0.to_string();
    let e = op(
        s,
        Some(&x.ctl),
        AgentOp::RingRemove {
            member: own,
            reason: None,
        },
    )
    .unwrap_err();
    assert_eq!(code(&e), "own_host");
    drop(x.guest);
}

/// A person declines: nothing changes; the agent reads `declined`.
#[test]
fn a_declined_removal_changes_nothing() {
    let relay = Relay::start();
    let a = desktop(&relay);
    let x = ask_removal(&a, &relay);
    let s = srv(&a);
    rights(s, x.ctl.id, RightsChange::Decline { request: x.request }).unwrap();
    assert_eq!(removal(s, &x.ctl, x.removal, 5)["state"], "declined");
    assert!(members(&a).contains(&x.key));
    // A grant after the decline: the request is gone.
    assert_eq!(
        code(&grant(s, x.ctl.id, x.request).unwrap_err()),
        "not_found"
    );
    assert!(members(&a).contains(&x.key));
}

/// A Mobile is shown a removal request as its own kind with the device, may decline it,
/// and never grants it (`person_only`): the Desktop carries it out.
#[test]
fn a_mobile_sees_a_removal_and_may_only_decline_it() {
    let relay = Relay::start();
    let a = desktop(&relay);
    let x = ask_removal(&a, &relay);
    let s = srv(&a);
    let m = mobile_rights(s, x.ctl.id);
    let q = m["requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == x.request.to_string())
        .expect("the request")
        .clone();
    assert_eq!(q["right"]["kind"], "ring-remove", "{q}");
    assert_eq!(q["right"]["member"]["key"], x.key.to_string(), "{q}");
    assert!(q["right"]["member"]["name"].is_string(), "{q}");
    assert!(q["right"]["expiresAtMs"].as_u64().is_some(), "{q}");
    assert_eq!(q["reason"], "sold it", "{q}");
    let (mut c, _) = mobile(s);
    let e = c
        .request(&ClientMsg::TermRights {
            terminal: x.ctl.id,
            change: RightsChange::Grant {
                request: x.request,
                target: None,
                answer_prompts: false,
            },
        })
        .unwrap_err();
    assert_eq!(code(&e), "person_only", "{e}");
    assert_eq!(removal(s, &x.ctl, x.removal, 1)["state"], "timeout");
    assert!(members(&a).contains(&x.key));
    // Still pending for a Desktop; the Mobile declines it.
    let r = c
        .request(&ClientMsg::TermRights {
            terminal: x.ctl.id,
            change: RightsChange::Decline { request: x.request },
        })
        .unwrap();
    assert_eq!(r["answered"][0]["state"], "declined", "{r}");
    assert_eq!(removal(s, &x.ctl, x.removal, 5)["state"], "declined");
    assert!(members(&a).contains(&x.key));
}

/// R3: the grant is held right before publication; meanwhile the person takes Control
/// away. The Desktop asks the Daemon before publishing and publishes nothing.
#[test]
fn control_revoked_before_publication_publishes_nothing() {
    let relay = Relay::start();
    let gate = Gate::default();
    let hook = gate.hook();
    let a = desktop_with(&relay, |_| {}, move |c| c.adoption_test_hook = Some(hook));
    let x = ask_removal(&a, &relay);
    let s = srv(&a);
    let version = a.ring.view().version;
    std::thread::scope(|scope| {
        let g = scope.spawn(|| grant(s, x.ctl.id, x.request));
        gate.reached();
        rights(s, x.ctl.id, RightsChange::Control { on: false }).unwrap();
        gate.release();
        let e = g.join().unwrap().unwrap_err();
        assert_eq!(code(&e), "no_right", "{e}");
    });
    assert!(members(&a).contains(&x.key));
    assert_eq!(a.ring.view().version, version);
    let st = removal(s, &x.ctl, x.removal, 5);
    assert_eq!(st["state"], "failed", "{st}");
    assert_eq!(
        answered_outcome(s, &x.ctl, x.request),
        serde_json::json!({"state": "failed", "code": "no_right"})
    );
}

/// R3: held past the deadline the grant set: the Daemon's answer is `uncertain` (it cannot
/// tell), and the Desktop, asking before it publishes, is told it expired: nothing is
/// published.
#[test]
fn a_removal_held_past_its_deadline_publishes_nothing() {
    let relay = Relay::start();
    let gate = Gate::default();
    let hook = gate.hook();
    let a = desktop_with(
        &relay,
        |c| c.ring_admin_wait.remove = Duration::from_secs(1),
        move |c| c.adoption_test_hook = Some(hook),
    );
    let x = ask_removal(&a, &relay);
    let s = srv(&a);
    let version = a.ring.view().version;
    std::thread::scope(|scope| {
        let g = scope.spawn(|| grant(s, x.ctl.id, x.request));
        gate.reached();
        let e = g.join().unwrap().unwrap_err();
        assert_eq!(code(&e), "uncertain", "{e}");
        gate.release();
    });
    // The Desktop finishes its attempt: refused by the Daemon's check.
    std::thread::sleep(Duration::from_secs(2));
    assert!(members(&a).contains(&x.key));
    assert_eq!(a.ring.view().version, version);
}

/// Sol F2: a grant shortly before the request's own deadline does not extend it. The
/// Desktop, held before it publishes until that deadline passed, publishes nothing.
#[test]
fn a_late_grant_does_not_extend_the_deadline() {
    let relay = Relay::start();
    let gate = Gate::default();
    let hook = gate.hook();
    let a = desktop_with(
        &relay,
        |c| c.ring_admin_wait.removal = Duration::from_secs(4),
        move |c| c.adoption_test_hook = Some(hook),
    );
    let x = ask_removal(&a, &relay);
    let asked = Instant::now();
    let s = srv(&a);
    let version = a.ring.view().version;
    std::thread::scope(|scope| {
        let g = scope.spawn(|| grant(s, x.ctl.id, x.request));
        gate.reached();
        // Well within the Daemon's 40 s for a removal, past the request's 4 s.
        std::thread::sleep(Duration::from_secs(4).saturating_sub(asked.elapsed()));
        std::thread::sleep(Duration::from_millis(500));
        gate.release();
        let e = g.join().unwrap().unwrap_err();
        assert!(matches!(code(&e), "uncertain" | "expired"), "{e}");
    });
    std::thread::sleep(Duration::from_secs(1));
    assert!(members(&a).contains(&x.key));
    assert_eq!(a.ring.view().version, version);
}

/// R3: the device changed after the agent asked: the person removed it in Settings and it
/// was paired again (a real re-enrollment of the same machine, under a new key and
/// enrollment). The grant removes nothing (`member_changed`); the new enrollment stays.
#[test]
fn a_changed_member_is_not_removed() {
    let relay = Relay::start();
    let a = desktop(&relay);
    let x = ask_removal(&a, &relay);
    let s = srv(&a);
    a.ring.remove_member(&x.key).unwrap();
    // The removed Daemon sets its membership aside and rotates its keys on its own.
    wait("the guest set its removed membership aside", || {
        !x.guest.home.paths().ring_dir.join("roster.json").exists()
    });
    let again = standalone(&x.guest, &relay, |code| {
        a.ring.approve_device_code(&code).unwrap();
    });
    assert!(members(&a).contains(&again), "paired again");
    assert_ne!(again, x.key, "a new enrollment under the rotated key");
    let version = a.ring.view().version;
    let e = grant(s, x.ctl.id, x.request).unwrap_err();
    assert_eq!(code(&e), "member_changed", "{e}");
    assert_eq!(a.ring.view().version, version);
    assert!(members(&a).contains(&again));
}

// ── R1: who may ask the Desktop ─────────────────────────────────────────

/// An impostor on the actual local socket route: another Ring member's Daemon, listening
/// where this computer's Daemon listens. It can sign, but not as this computer's Daemon:
/// the Desktop refuses every request and changes nothing.
#[test]
fn an_impostor_on_the_local_socket_route_is_refused() {
    let relay = Relay::start();
    let mut a = desktop(&relay);
    a.create();
    let mut guest = Computer::new(&relay);
    let key = standalone(&guest, &relay, |code| {
        a.ring.approve_device_code(&code).unwrap();
    });
    let route = a.home.paths().socket;
    a.stop_daemon();
    guest.stop_daemon();
    guest.restart_daemon(|c| {
        fast(c);
        c.paths.socket = route.clone();
    });
    // This computer's Desktop reconnects to the route: the impostor answers there.
    wait("the Desktop reached the impostor", || {
        a.manager.host("local").unwrap().status().usable()
            && common::ring::identity(srv(&guest)).0 == key
    });
    let ctl = agent(&guest, true);
    let version = a.ring.view().version;
    let until = Instant::now() + WAIT;
    let e = loop {
        let e = op(srv(&guest), Some(&ctl), AgentOp::RingStatus).unwrap_err();
        // Until the Desktop's link reaches the impostor there is no Desktop at all.
        if code(&e) != "no_desktop" || Instant::now() > until {
            break e;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(code(&e), "failed", "{e}");
    assert!(e.contains("could not verify"), "{e}");
    let e = op(
        srv(&guest),
        Some(&ctl),
        AgentOp::RingUpdate {
            members: vec![],
            all: true,
        },
    )
    .unwrap_err();
    assert_eq!(code(&e), "failed", "{e}");
    assert_eq!(a.ring.view().version, version);
    assert!(printed().contains("did not sign"));
}

// ── The Daemon's side of the exchange, with a scripted Desktop ──────────

/// A Desktop connection of this process (outside every Terminal) that lists `ring.admin`.
fn scripted(srv: &ServerHandle) -> Client {
    Client::in_process_from(
        srv,
        Role::Desktop,
        std::process::id(),
        &["call", "term", xshell_protocol::cap::RING_ADMIN],
    )
}

fn nonce_asked(d: &mut Client) -> Uuid {
    match d.expect_msg("a nonce request", |m| {
        matches!(m, ServerMsg::DesktopRingAdminNonce { .. })
    }) {
        ServerMsg::DesktopRingAdminNonce { op } => op,
        _ => unreachable!(),
    }
}

fn request_asked(d: &mut Client) -> (Uuid, xshell_protocol::ring_admin::RingAdminRequest) {
    match d.expect_msg("a Ring request", |m| {
        matches!(m, ServerMsg::DesktopRingAdmin { .. })
    }) {
        ServerMsg::DesktopRingAdmin { op, request, .. } => (op, request),
        _ => unreachable!(),
    }
}

fn answer(
    d: &mut Client,
    op: Uuid,
    outcome: xshell_protocol::ring_admin::RingAdminOutcome,
) -> Result<Value, String> {
    d.request(&ClientMsg::DesktopRingAdminResult { op, outcome })
}

/// The nonce step, then the signed request: its op.
fn asked(d: &mut Client) -> (Uuid, xshell_protocol::ring_admin::RingAdminRequest) {
    let op = nonce_asked(d);
    answer(
        d,
        op,
        xshell_protocol::ring_admin::RingAdminOutcome::Nonce { nonce: "n".into() },
    )
    .unwrap();
    let (op2, req) = request_asked(d);
    assert_eq!(op, op2);
    (op, req)
}

fn a_status() -> xshell_protocol::ring_admin::RingAdminOutcome {
    xshell_protocol::ring_admin::RingAdminOutcome::Status {
        status: Box::new(
            serde_json::from_value(serde_json::json!({
                "inRing": true,
                "desktop": {"name": "d", "version": "1", "channel": "dev"},
                "thisHost": {"key": "k", "name": "d"},
                "members": [],
            }))
            .unwrap(),
        ),
    }
}

/// A Daemon in a Ring with no Desktop of its own, and an agent with Control.
fn ringed(relay: &Relay) -> (Computer, Agent) {
    capture();
    shared_fake_agents();
    let c = Computer::with_config(relay, fast);
    c.create();
    let a = agent(&c, true);
    (c, a)
}

/// R2: a result counts only from the connection asked, for that op, of the kind that
/// carries it out, once.
#[test]
fn results_are_bound_to_the_asked_connection_kind_and_once() {
    let relay = Relay::start();
    let (c, a) = ringed(&relay);
    let s = srv(&c);
    let mut other = scripted(s);
    let mut d = scripted(s); // newest: asked first
    std::thread::scope(|scope| {
        let call = scope.spawn(|| op(s, Some(&a), AgentOp::RingStatus));
        let (op_id, req) = asked(&mut d);
        assert_eq!(req, xshell_protocol::ring_admin::RingAdminRequest::Status);
        // Another connection: refused, and the operation still waits.
        let e = answer(&mut other, op_id, a_status()).unwrap_err();
        assert!(e.starts_with("not_found"), "{e}");
        // The wrong kind.
        let wrong = xshell_protocol::ring_admin::RingAdminOutcome::Approved(
            xshell_protocol::ring_admin::Approved {
                names: vec![],
                version: 1,
            },
        );
        let e = answer(&mut d, op_id, wrong).unwrap_err();
        assert!(e.starts_with("bad_request"), "{e}");
        answer(&mut d, op_id, a_status()).unwrap();
        // Once: a second answer is rejected, whether or not the waiter took the first yet
        // (`bad_request` before, `not_found` after).
        let e = answer(&mut d, op_id, a_status()).unwrap_err();
        assert!(
            e.starts_with("not_found") || e.starts_with("bad_request"),
            "{e}"
        );
        let v = call.join().unwrap().unwrap();
        assert_eq!(v["inRing"], true);
    });
}

/// `not_owner` passes to the next Desktop; a Desktop gone after the signed request is
/// `uncertain` for an approval (it may have happened) and `no_desktop` for a status; one
/// approval at a time per Daemon.
#[test]
fn lost_answers_and_the_next_desktop() {
    let relay = Relay::start();
    let (c, a) = ringed(&relay);
    let s = srv(&c);
    let mut older = scripted(s);
    let mut newer = scripted(s);
    let code = nobodys_code();
    std::thread::scope(|scope| {
        let call = scope.spawn(|| op(s, Some(&a), approve(&code, None)));
        let (op1, req) = asked(&mut newer);
        assert!(matches!(
            req,
            xshell_protocol::ring_admin::RingAdminRequest::Approve { .. }
        ));
        // Meanwhile a second approval: refused at once.
        let e = op(s, Some(&a), approve(&nobodys_code(), None)).unwrap_err();
        assert_eq!(code_of(&e), "desktop_busy", "{e}");
        answer(
            &mut newer,
            op1,
            xshell_protocol::ring_admin::RingAdminOutcome::Refused {
                code: "not_owner".into(),
                detail: None,
            },
        )
        .unwrap();
        // The older one is asked now; it goes away holding the request.
        let (op2, _) = asked(&mut older);
        assert_ne!(op1, op2);
        older.shutdown();
        let e = call.join().unwrap().unwrap_err();
        assert_eq!(code_of(&e), "uncertain", "{e}");
    });
    std::thread::scope(|scope| {
        let call = scope.spawn(|| op(s, Some(&a), AgentOp::RingStatus));
        asked(&mut newer);
        newer.shutdown();
        let e = call.join().unwrap().unwrap_err();
        assert_eq!(code_of(&e), "no_desktop", "{e}");
    });
    assert_no_words(&code);
}

/// Sol F5: an approval is counted when the signed request goes to a Desktop that gave a
/// nonce; a Desktop that went away before that costs nothing (5 per 10 minutes otherwise).
#[test]
fn approvals_are_counted_at_dispatch() {
    let relay = Relay::start();
    let (c, a) = ringed(&relay);
    let s = srv(&c);
    let code = nobodys_code();
    for _ in 0..6 {
        let mut d = scripted(s);
        std::thread::scope(|scope| {
            let call = scope.spawn(|| op(s, Some(&a), approve(&code, None)));
            nonce_asked(&mut d);
            d.shutdown();
            let e = call.join().unwrap().unwrap_err();
            assert_eq!(code_of(&e), "no_desktop", "{e}");
        });
    }
    let mut d = scripted(s);
    std::thread::scope(|scope| {
        let call = scope.spawn(|| op(s, Some(&a), approve(&code, None)));
        let (op_id, _) = asked(&mut d);
        answer(
            &mut d,
            op_id,
            xshell_protocol::ring_admin::RingAdminOutcome::Refused {
                code: "busy".into(),
                detail: None,
            },
        )
        .unwrap();
        let e = call.join().unwrap().unwrap_err();
        assert_eq!(code_of(&e), "desktop_busy", "{e}");
    });
    assert_no_words(&code);
}

/// Sol F5: two removal requests of one Terminal at once record one removal; the other
/// is refused under the registry lock.
#[test]
fn concurrent_removal_requests_record_one() {
    let relay = Relay::start();
    let a = desktop(&relay);
    a.create();
    let guest = Computer::new(&relay);
    let key = standalone(&guest, &relay, |code| {
        a.ring.approve_device_code(&code).unwrap();
    });
    let ctl = agent(&a, true);
    let s = srv(&a);
    let ask = || {
        op(
            s,
            Some(&ctl),
            AgentOp::RingRemove {
                member: key.to_string(),
                reason: None,
            },
        )
    };
    let (r1, r2) = std::thread::scope(|scope| {
        let one = scope.spawn(ask);
        let two = scope.spawn(ask);
        (one.join().unwrap(), two.join().unwrap())
    });
    let ok = [&r1, &r2].iter().filter(|r| r.is_ok()).count();
    assert_eq!(ok, 1, "{r1:?} {r2:?}");
    let e = r1.err().or(r2.err()).unwrap();
    assert_eq!(code(&e), "limit_reached", "{e}");
    drop(guest);
}

fn code_of(e: &str) -> &str {
    code(e)
}

/// A Desktop connection whose process runs inside a Terminal is never asked (R2), nor one
/// without the capability.
#[test]
fn only_this_machines_desktop_outside_terminals_is_asked() {
    let relay = Relay::start();
    let (c, a) = ringed(&relay);
    let s = srv(&c);
    // Without `ring.admin`.
    let _plain = Client::in_process_from(s, Role::Desktop, std::process::id(), &["call", "term"]);
    // From a process inside the agent's Terminal (the fake agent's shell).
    let inside: u32 = std::fs::read_to_string(a.cwd.join("pids.log"))
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _inside = Client::in_process_from(
        s,
        Role::Desktop,
        inside,
        &["call", "term", xshell_protocol::cap::RING_ADMIN],
    );
    let e = op(s, Some(&a), AgentOp::RingStatus).unwrap_err();
    assert_eq!(code(&e), "no_desktop", "{e}");
}

/// `ring-update --all` names every other machine of the Ring with what was started or why
/// not; this computer is never among them, and named by any of its keys it is skipped.
/// What `ring-update` names: `--all` targets every other member once (here a standalone
/// Daemon whose Host is already current, so it is skipped `current`, not started), and
/// this computer is skipped under its own key. Starting an update is covered by the
/// Desktop's unit tests (`update_plan`, `reserved_target`), not here.
#[test]
fn update_targets_every_other_member_and_never_this_computer() {
    let relay = Relay::start();
    let a = desktop(&relay);
    a.create();
    let guest = Computer::new(&relay);
    let key = standalone(&guest, &relay, |code| {
        a.ring.approve_device_code(&code).unwrap();
    });
    let ctl = agent(&a, true);
    let s = srv(&a);
    // Until this Desktop's link to the new member is up, it is skipped `offline`. At most
    // four tries: six updates an hour per Terminal, and one more call follows.
    let mut tries = 0;
    let v = loop {
        tries += 1;
        let v = op(
            s,
            Some(&ctl),
            AgentOp::RingUpdate {
                members: vec![],
                all: true,
            },
        )
        .unwrap();
        if v["skipped"][0]["reason"] != "offline" || tries == 4 {
            break v;
        }
        std::thread::sleep(Duration::from_secs(2));
    };
    let named: Vec<String> = v["started"]
        .as_array()
        .unwrap()
        .iter()
        .chain(v["skipped"].as_array().unwrap())
        .map(|m| m["member"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(named, [key.to_string()], "{v}");
    assert_eq!(v["skipped"][0]["reason"], "current", "{v}");
    assert!(v["started"].as_array().unwrap().is_empty(), "{v}");
    let own = common::ring::identity(s).0.to_string();
    let v = op(
        s,
        Some(&ctl),
        AgentOp::RingUpdate {
            members: vec![own],
            all: false,
        },
    )
    .unwrap();
    assert_eq!(v["skipped"][0]["reason"], "this-computer", "{v}");
    assert!(v["started"].as_array().unwrap().is_empty());
}

/// `xshell_ring_removal` stays listed for a Terminal that still has a removal of its own,
/// after its Control is gone, and works for it: `held` says `removal`, the Daemon serves it.
#[test]
fn ring_removal_stays_listed_for_its_requester_without_control() {
    let relay = Relay::start();
    let a = desktop(&relay);
    let x = ask_removal(&a, &relay);
    let s = srv(&a);
    rights(s, x.ctl.id, RightsChange::Control { on: false }).unwrap();
    let h: xshell_protocol::agent_control::Held = serde_json::from_value(
        op(
            s,
            Some(&x.ctl),
            AgentOp::Held {
                after: None,
                timeout_s: None,
            },
        )
        .unwrap(),
    )
    .unwrap();
    assert!(h.removal && !h.control, "{h:?}");
    let listed = xshelld::mcp::listed_tool_names(&h);
    assert!(listed.contains(&"xshell_ring_removal"), "{listed:?}");
    assert!(!listed.contains(&"xshell_ring_remove"), "{listed:?}");
    let v = removal(s, &x.ctl, x.removal, 1);
    assert_eq!(v["state"], "timeout", "{v}");
    // Another Terminal without one: not listed, and the Daemon finds nothing of its own.
    let other = agent(&a, false);
    let h: xshell_protocol::agent_control::Held = serde_json::from_value(
        op(
            s,
            Some(&other),
            AgentOp::Held {
                after: None,
                timeout_s: None,
            },
        )
        .unwrap(),
    )
    .unwrap();
    assert!(!xshelld::mcp::listed_tool_names(&h).contains(&"xshell_ring_removal"));
    let e = op(
        s,
        Some(&other),
        AgentOp::RingRemoval {
            removal: x.removal,
            timeout_s: Some(0),
        },
    )
    .unwrap_err();
    assert_eq!(code(&e), "not_found", "{e}");
}
