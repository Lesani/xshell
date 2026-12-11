#![cfg(target_os = "linux")]
//! ADR-0023 "Daemons meet as Peers", Part B2: rights across Hosts, decided by the target's
//! Host from its own records, and the operations the caller's Host forwards there.
//!
//! The first group runs two real Daemons in one Ring on a local workerd Relay (needs
//! `WORKERD` and `XSHELL_ADOPTION_RELAY_DIR`, see `desktop/workerd.rs`; never the production
//! Relay), with fake agents, and drives the caller's side through `xshelld ctl` run inside a
//! Terminal. The second runs one real Daemon behind the Rust test Relay and a fake Daemon
//! member that builds its `peer.op` frames by hand, as a modified or taken-over Host would.

mod common;
#[path = "desktop/relay_fixture.rs"]
mod fixture;
#[path = "desktop/workerd.rs"]
#[allow(dead_code)]
mod workerd;

use common::ring::*;
use common::*;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_core::launch::LaunchSpec;
use xshell_protocol::agent_control::{AgentOp, RightsChange, TerminalArg, TerminalRef};
use xshell_protocol::msg::{ClientMsg, OpenSpec, TerminalInfo};
use xshell_protocol::peer::{ControlChange, PeerCaller, PeerWrite};
use xshell_protocol::ring::relay::contract;
use xshell_protocol::ring::{DeviceKeys, Role as RingRole, SignKey};
use xshelld::server::{Config, Role, ServerHandle, TestHook, TestPoint};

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

const PEER: &[&str] = &["agent.peer"];

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn code(e: &str) -> &str {
    e.split(": ").next().unwrap()
}

struct Term {
    id: Uuid,
    cwd: PathBuf,
    _reaper: FakeReaper,
}

impl Term {
    fn file(&self, name: &str) -> String {
        String::from_utf8_lossy(&fs::read(self.cwd.join(name)).unwrap_or_default()).into_owned()
    }

    /// Runs `line` in the fake agent's shell and waits until it ran.
    fn run(&self, line: &str) {
        let n = (0..)
            .find(|n| !self.cwd.join(format!("ctl.{n}")).exists())
            .unwrap();
        let tmp = self.cwd.join(format!(".ctl.{n}"));
        fs::write(&tmp, format!("{line}\n")).unwrap();
        fs::rename(&tmp, self.cwd.join(format!("ctl.{n}"))).unwrap();
        let ack = self.cwd.join(format!("ack.{n}"));
        let deadline = Instant::now() + Duration::from_secs(60);
        while !ack.exists() {
            assert!(Instant::now() < deadline, "{line:?} not run");
            std::thread::sleep(ms(10));
        }
    }

    /// `xshelld ctl <args> --json` run inside this Terminal: its exit code and output.
    fn ctl(&self, args: &str) -> (i32, Value) {
        let out = format!("out-{}.json", Uuid::new_v4().simple());
        self.run(&format!(
            "'{}' ctl {args} --json > {out}; echo $? > {out}.code",
            bin()
        ));
        let v = serde_json::from_str(&self.file(&out))
            .unwrap_or_else(|e| panic!("ctl {args}: {e}: {:?}", self.file(&out)));
        (self.file(&format!("{out}.code")).trim().parse().unwrap(), v)
    }

    /// Runs `line` in the fake agent's shell; its standard output.
    fn run_out(&self, line: &str) -> String {
        let out = format!("out-{}.txt", Uuid::new_v4().simple());
        self.run(&format!("{line} > {out} 2>&1"));
        self.file(&out)
    }

    fn input_has(&self, want: &str) -> bool {
        let deadline = Instant::now() + T;
        while Instant::now() < deadline {
            if self.file("input.bin").contains(want) {
                return true;
            }
            std::thread::sleep(ms(20));
        }
        false
    }
}

/// A fake Claude Terminal on `srv` (through its Desktop `desk`), showing its composer.
fn agent(h: &TestHome, srv: &ServerHandle, desk: &mut Client, name: &str) -> Term {
    let t = busy_agent(h, desk, name);
    t.show_composer(srv);
    t
}

/// A fake Claude Terminal that has not shown its composer yet: messages to it queue.
fn busy_agent(h: &TestHome, desk: &mut Client, name: &str) -> Term {
    let cwd = h.project(name);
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
    let t = Term {
        id,
        _reaper: FakeReaper(cwd.join("pids.log")),
        cwd,
    };
    wait_until("the fake agent started", T, || {
        t.cwd.join("started").exists()
    });
    t
}

impl Term {
    fn show_composer(&self, srv: &ServerHandle) {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/prompts/claude-composer-idle.raw");
        self.run(&format!(
            "cat '{}'; printf '\\033[?2004h'",
            fixture.display()
        ));
        wait_until("ready for a message", T, || {
            srv.reply_ready(self.id) == Some(Ok(()))
        });
    }
}

fn info(srv: &ServerHandle, id: Uuid) -> TerminalInfo {
    let mut c = Client::in_process_raw(srv, Role::Desktop);
    let list = c.hello(range(1, 1)).1;
    c.shutdown();
    list.into_iter().find(|i| i.terminal == id).expect("listed")
}

fn write(expect: u64) -> PeerWrite {
    PeerWrite {
        id: Uuid::new_v4(),
        expect,
    }
}

// ---------------------------------------------------------------------------------------
// Two real Daemons on workerd.

struct Two {
    _relay: workerd::Relay,
    ha: TestHome,
    hb: TestHome,
    a: ServerHandle,
    b: Option<ServerHandle>,
    ka: SignKey,
    kb: SignKey,
}

fn tune(c: &mut Config) {
    fast(c);
    c.peer_dial_backoff = ms(100);
    c.peer_owed_retry = ms(200);
}

fn two() -> Two {
    two_hooked(None)
}

fn two_hooked(hook_a: Option<TestHook>) -> Two {
    shared_fake_agents();
    let relay = workerd::Relay::start();
    let (ha, hb) = (TestHome::new(), TestHome::new());
    let a = start(&ha, |c| {
        tune(c);
        c.test_hook = hook_a;
    });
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
        b: Some(b),
        ka,
        kb,
    }
}

/// A Link given on G (the target's Host, B) lets H:T1 (A) send, read, wait and list across
/// Hosts through `xshelld ctl` with a Host-qualified Terminal; G writes the sender line with
/// A's Roster name; revisions make retries idempotent and delayed writes conflicts; removing
/// the Link on G refuses the next send at once, and A drops its display copy only after G's
/// authoritative `peer.links` says so.
#[test]
fn a_link_given_on_the_target_host_lets_the_holder_act_and_its_removal_refuses_at_once() {
    let t = two();
    let b = t.b.as_ref().unwrap();
    let mut desk_a = Client::in_process(&t.a, Role::Desktop);
    let mut desk_b = Client::in_process(b, Role::Desktop);
    let t2 = agent(&t.hb, b, &mut desk_b, "g");
    let t1 = agent(&t.ha, &t.a, &mut desk_a, "h");
    let (ka, kb) = (t.ka.to_b64(), t.kb.to_b64());
    // B is "dev" in the Roster: a Host by name.
    let target = format!("dev:{}", t2.id);

    // No Link yet: G refuses; A's surface does not decide.
    let (c, v) = t1.ctl(&format!("send {target} hello"));
    assert_eq!(
        (c, v["error"]["code"].as_str()),
        (1, Some("unknown_terminal")),
        "{v}"
    );

    // The Desktop writes G first, then A's display copy.
    let holder = TerminalRef {
        host: Some(ka.clone()),
        terminal: t1.id,
    };
    let add = write(0);
    let rights = |desk: &mut Client, change| {
        desk.request(&ClientMsg::TermRights {
            terminal: t2.id,
            change,
        })
    };
    let r = rights(
        &mut desk_b,
        RightsChange::InboundAdd {
            holder: holder.clone(),
            answer_prompts: false,
            write: add,
        },
    )
    .unwrap();
    assert_eq!(r["inbound"][0]["rev"], json!(1), "{r}");
    // A lost answer, retried with the same write: nothing changes.
    let again = rights(
        &mut desk_b,
        RightsChange::InboundAdd {
            holder: holder.clone(),
            answer_prompts: false,
            write: add,
        },
    )
    .unwrap();
    assert_eq!(again, r);
    desk_a
        .request(&ClientMsg::TermRights {
            terminal: t1.id,
            change: RightsChange::LinkAdd {
                target: TerminalRef {
                    host: Some(kb.clone()),
                    terminal: t2.id,
                },
                answer_prompts: false,
            },
        })
        .unwrap();

    // send, with G's sender line naming A as G's Roster has it.
    let (c, v) = t1.ctl(&format!("send {target} 'Run the tests'"));
    assert_eq!(c, 0, "{v}");
    let id8 = &t1.id.simple().to_string()[..8];
    assert!(
        t2.input_has(&format!("(claude, host [{}], {id8}):", &ka[..8])),
        "{:?}",
        t2.file("input.bin")
    );
    assert!(t2.input_has("Run the tests"));
    let reply = v["result"]["reply"].as_str().unwrap().to_string();

    // read and wait across Hosts; the resume names the Host.
    let (c, v) = t1.ctl(&format!("read {target}"));
    assert_eq!(c, 0, "{v}");
    assert!(v["result"]["entries"].is_array(), "{v}");
    let (c, v) = t1.ctl(&format!("wait {target} --reply {reply} --timeout 1"));
    assert!(c == 0 || c == 4, "{v}");
    assert_eq!(v["result"]["resume"]["target"]["host"], json!(kb), "{v}");

    // terminals: G's Link target with its Host, and how G answered.
    let (c, v) = t1.ctl("terminals");
    assert_eq!(c, 0, "{v}");
    let list = &v["result"];
    assert!(
        list["terminals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["terminal"] == json!(t2.id) && e["host"] == json!(kb)),
        "{list}"
    );
    assert_eq!(list["hosts"][0]["status"], json!("ok"), "{list}");
    // Review of B2, finding 8: printed as the Host key's short form, taken back as such.
    let human = t1.run_out(&format!("'{}' ctl terminals", bin()));
    let short = format!("{}:{}", &kb[..8], &t2.id.simple().to_string()[..8]);
    assert!(human.contains(&short), "{human}");
    let (c, v) = t1.ctl(&format!("read {short}"));
    assert_eq!(c, 0, "{v}");

    // Removed on G: the next send is refused at once, and A drops its copy because G's
    // own list no longer has the Link.
    rights(
        &mut desk_b,
        RightsChange::InboundRemove {
            holder: holder.clone(),
            write: write(1),
        },
    )
    .unwrap();
    let (c, v) = t1.ctl(&format!("send {target} again"));
    assert_eq!(
        (c, v["error"]["code"].as_str()),
        (1, Some("unknown_terminal")),
        "{v}"
    );
    wait_until("A dropped its display copy", T, || {
        info(&t.a, t1.id).rights.is_none_or(|r| r.links.is_empty())
    });
    // The delayed add of before: a conflict, not a new Link.
    let e = rights(
        &mut desk_b,
        RightsChange::InboundAdd {
            holder,
            answer_prompts: false,
            write: add,
        },
    )
    .unwrap_err();
    assert_eq!(code(&e), "conflict", "{e}");
}

/// Rings of format 2 (a Daemon restarted on a format-1 Ring sets it aside): two Computers on
/// workerd, B joined to A, each with its Daemon.
fn computers() -> (workerd::Relay, fixture::Computer, fixture::Computer) {
    shared_fake_agents();
    let relay = workerd::Relay::start();
    let a = fixture::Computer::with_config(&relay, tune);
    a.create();
    let b = fixture::Computer::with_config(&relay, tune);
    b.join(&a);
    (relay, a, b)
}

fn daemon(c: &fixture::Computer) -> &ServerHandle {
    c.daemon.as_ref().unwrap()
}

fn rights_of(srv: &ServerHandle, t: Uuid) -> xshell_protocol::agent_control::TerminalRights {
    info(srv, t).rights.unwrap_or_default()
}

/// A holder closed while its target's Host is offline: the cleanup owed there is saved,
/// survives a restart of the holder's Host, and is delivered once the target's Host is back
/// (E5). The target's Host restores its records with their tombstones and Control
/// generations (review P2) across its own restart.
#[test]
fn cleanup_owed_to_an_offline_host_survives_a_restart_and_is_delivered() {
    let (_relay, mut a, mut b) = computers();
    let ka = identity(daemon(&a)).0.to_b64();
    let kb = identity(daemon(&b)).0.to_b64();
    wait_until("both Daemons see each other online", ms(30_000), || {
        daemon(&a).peer_online(&kb) && daemon(&b).peer_online(&ka)
    });
    let mut desk_a = Client::in_process(daemon(&a), Role::Desktop);
    let mut desk_b = Client::in_process(daemon(&b), Role::Desktop);
    let t2 = agent(&b.home, daemon(&b), &mut desk_b, "g");
    let t1 = agent(&a.home, daemon(&a), &mut desk_a, "h");
    // T3 holds a Link on B that A has no display copy of (the Desktop's second write never
    // came): its cleanup is owed all the same (review of B2, finding 3).
    let t3 = busy_agent(&a.home, &mut desk_a, "h3");
    // Review of B2, finding 8: both Daemons have this machine's name, so the name names
    // two Hosts (this one and B): an error listing both, never this Host by default.
    let (_, who) = t1.ctl("whoami");
    let local = who["result"]["hostName"].as_str().unwrap().to_string();
    let (c, v) = t1.ctl("terminals");
    assert_eq!(c, 0, "{v}");
    let b_name = v["result"]["hosts"][0]["name"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        b_name, local,
        "the fixture names both Daemons after this machine"
    );
    {
        let (c, v) = t1.ctl(&format!("read '{local}:{}'", t2.id));
        assert_eq!(c, 1, "{v}");
        let e = v["error"]["message"].as_str().unwrap();
        assert!(e.contains("more than one Host") && e.contains(&kb), "{e}");
    }
    let on_a = |t: Uuid| TerminalRef {
        host: Some(ka.clone()),
        terminal: t,
    };
    let x = Uuid::new_v4();
    let mut on_b = |change| {
        desk_b.request(&ClientMsg::TermRights {
            terminal: t2.id,
            change,
        })
    };
    // T1 holds a Link on B; X held one, removed (a tombstone at revision 2), and holds
    // Control at generation 7.
    on_b(RightsChange::InboundAdd {
        holder: on_a(t1.id),
        answer_prompts: false,
        write: write(0),
    })
    .unwrap();
    on_b(RightsChange::InboundAdd {
        holder: on_a(t3.id),
        answer_prompts: false,
        write: write(0),
    })
    .unwrap();
    on_b(RightsChange::InboundAdd {
        holder: on_a(x),
        answer_prompts: false,
        write: write(0),
    })
    .unwrap();
    on_b(RightsChange::InboundRemove {
        holder: on_a(x),
        write: write(1),
    })
    .unwrap();
    desk_b
        .request(&ClientMsg::RingControl {
            change: ControlChange::Set {
                holder: on_a(x),
                generation: 7,
            },
        })
        .unwrap();
    desk_a
        .request(&ClientMsg::TermRights {
            terminal: t1.id,
            change: RightsChange::LinkAdd {
                target: TerminalRef {
                    host: Some(kb.clone()),
                    terminal: t2.id,
                },
                answer_prompts: false,
            },
        })
        .unwrap();

    // B goes away; T1 is closed on A.
    desk_b.shutdown();
    b.stop_daemon();
    wait_until("A sees B offline", ms(30_000), || {
        !daemon(&a).peer_online(&kb)
    });
    // The Ring-wide list says B is offline rather than leaving it out.
    let (c, v) = t1.ctl("terminals");
    assert_eq!(c, 0, "{v}");
    let hosts = v["result"]["hosts"].as_array().unwrap();
    assert!(
        hosts
            .iter()
            .any(|h| h["host"] == json!(kb) && h["status"] == json!("offline")),
        "{v}"
    );
    desk_a
        .request(&ClientMsg::TermClose { terminal: t1.id })
        .unwrap();
    desk_a
        .request(&ClientMsg::TermClose { terminal: t3.id })
        .unwrap();
    let file = a.home.paths().ring_dir.join("peer-rights.json");
    let owed = || fs::read_to_string(&file).is_ok_and(|s| s.contains(&t1.id.to_string()));
    wait_until("the owed cleanup is saved", T, owed);
    // A restarts: still owed.
    desk_a.shutdown();
    a.stop_daemon();
    a.restart_daemon(tune);
    assert!(owed(), "{:?}", fs::read_to_string(&file));

    // B is back: its records restored, T1's Link gone once A delivered, X's tombstone and
    // Control kept.
    b.restart_daemon(tune);
    wait_until("B dropped the closed holder's Link", ms(30_000), || {
        rights_of(daemon(&b), t2.id).inbound.is_empty()
    });
    wait_until("nothing more is owed", T, || !owed());
    let r = rights_of(daemon(&b), t2.id);
    assert!(
        r.removed.iter().any(|t| t.holder == on_a(x) && t.rev == 2),
        "{r:?}"
    );
    let mut desk_b = Client::in_process(daemon(&b), Role::Desktop);
    let held = desk_b
        .request(&ClientMsg::RingControl {
            change: ControlChange::List,
        })
        .unwrap();
    assert_eq!(held["holders"][0]["generation"], json!(7), "{held}");
    // The delayed add of before: a conflict against the restored tombstone.
    let e = desk_b
        .request(&ClientMsg::TermRights {
            terminal: t2.id,
            change: RightsChange::InboundAdd {
                holder: on_a(x),
                answer_prompts: false,
                write: write(0),
            },
        })
        .unwrap_err();
    assert_eq!(code(&e), "conflict", "{e}");
}

/// Last review, D, the holder's side over two real Daemons: two Terminals closed while the
/// target's Host is away go out in one `peer.forget`; that Host can bar only one of them.
/// The barred one is acknowledged on its own; only the other stays owed.
#[test]
fn a_partial_forget_acknowledges_each_barred_terminal() {
    shared_fake_agents();
    let relay = workerd::Relay::start();
    let a = fixture::Computer::with_config(&relay, tune);
    a.create();
    let mut b = fixture::Computer::with_config(&relay, |c| {
        tune(c);
        c.peer_closed_max = 1;
    });
    b.join(&a);
    let ka = identity(daemon(&a)).0.to_b64();
    let kb = identity(daemon(&b)).0.to_b64();
    wait_until("both Daemons see each other online", ms(30_000), || {
        daemon(&a).peer_online(&kb) && daemon(&b).peer_online(&ka)
    });
    let mut desk_a = Client::in_process(daemon(&a), Role::Desktop);
    let t1 = agent(&a.home, daemon(&a), &mut desk_a, "h1");
    let t2 = agent(&a.home, daemon(&a), &mut desk_a, "h2");
    b.stop_daemon();
    wait_until("A sees B offline", ms(30_000), || {
        !daemon(&a).peer_online(&kb)
    });
    for t in [&t1, &t2] {
        desk_a
            .request(&ClientMsg::TermClose { terminal: t.id })
            .unwrap();
    }
    let file = a.home.paths().ring_dir.join("peer-rights.json");
    let owes = |t: Uuid| fs::read_to_string(&file).is_ok_and(|s| s.contains(&t.to_string()));
    wait_until("both owed", T, || owes(t1.id) && owes(t2.id));
    b.restart_daemon(|c| {
        tune(c);
        c.peer_closed_max = 1;
    });
    wait_until("one of them acknowledged", ms(30_000), || {
        owes(t1.id) != owes(t2.id)
    });
    // It stays that way: the unbarred one is still owed after more rounds.
    std::thread::sleep(ms(1500));
    assert!(
        owes(t1.id) != owes(t2.id),
        "{:?}",
        fs::read_to_string(&file)
    );
}

// ---------------------------------------------------------------------------------------
// One Daemon and a fake Daemon member that writes its frames by hand.

struct Fake {
    s: Setup,
    peer: Peer,
    other: Arc<DeviceKeys>,
    desk: Client,
}

fn fake(tweak: impl FnOnce(&mut Config)) -> Fake {
    shared_fake_agents();
    let mut s = setup_with(|c| {
        fast(c);
        tweak(c);
    });
    let other = contract::keys();
    let next = s.ring.add(&other, RingRole::Daemon);
    let (c, _) = contract::connect(&s.r.target(), &s.ring.chain, s.ring.desk.clone());
    c.publish_roster(&next).unwrap();
    let peer = Peer::new(&s.r, &s.ring.chain, &other);
    let desk = Client::in_process(&s.srv, Role::Desktop);
    Fake {
        s,
        peer,
        other,
        desk,
    }
}

impl Fake {
    fn host(&self) -> String {
        self.other.sign_key().to_b64()
    }

    fn holder(&self, t: Uuid) -> TerminalRef {
        TerminalRef {
            host: Some(self.host()),
            terminal: t,
        }
    }

    fn client(&self) -> Client {
        peer_client(&self.peer.sessions, &self.s.daemon, PEER).0
    }

    fn control(&mut self, change: ControlChange) -> Value {
        self.desk
            .request(&ClientMsg::RingControl { change })
            .unwrap()
    }
}

fn op(
    c: &mut Client,
    caller: Option<Uuid>,
    write: Option<PeerWrite>,
    op: AgentOp,
) -> Result<Value, String> {
    op_at(c, caller, None, write, op)
}

/// `op` issued under Control generation `generation` on the target's Host.
fn op_at(
    c: &mut Client,
    caller: Option<Uuid>,
    generation: Option<u64>,
    write: Option<PeerWrite>,
    op: AgentOp,
) -> Result<Value, String> {
    c.request(&ClientMsg::PeerOp {
        caller: caller.map(|t| PeerCaller {
            terminal: t,
            run: 7,
            name: Some("forged \"name\"\u{7}".into()),
            agent: Some("not-an-agent".into()),
            generation,
        }),
        write,
        op,
    })
}

fn arg(t: Uuid) -> TerminalArg {
    TerminalArg::new(t.to_string())
}

/// The receiving Host enforces every rule by itself, whatever the sending Host claims (E3,
/// E7): no right without its own record, never a shell, never forbidden parameters, never
/// Answer prompts from a Peer, never another member's records; `caller: null` lists nothing.
#[test]
fn the_receiving_host_enforces_every_rule_by_itself() {
    let mut f = fake(|_| {});
    let mut desk = Client::in_process(&f.s.srv, Role::Desktop);
    let g = agent(&f.s.h, &f.s.srv, &mut desk, "g");
    let shell = Uuid::new_v4();
    desk.open(shell, sh_spec(&f.s.h.project("sh")));
    let mut p = f.client();
    let me = Uuid::new_v4();

    // The user on the other Host: empty listings, nothing else.
    assert_eq!(
        op(&mut p, None, None, AgentOp::Terminals).unwrap(),
        json!({"terminals": [], "hosts": []})
    );
    let e = op(
        &mut p,
        None,
        None,
        AgentOp::Send {
            target: arg(g.id),
            text: "x".into(),
        },
    )
    .unwrap_err();
    assert_eq!(code(&e), "person_only", "{e}");

    // A Terminal there, claiming whatever it likes: no record here, no right.
    let e = op(
        &mut p,
        Some(me),
        None,
        AgentOp::Send {
            target: arg(g.id),
            text: "x".into(),
        },
    )
    .unwrap_err();
    assert_eq!(code(&e), "unknown_terminal", "{e}");
    let own = f.s.daemon.to_b64();
    let open = |skip: Option<bool>, params: Vec<String>| AgentOp::OpenOn {
        host: own.clone(),
        agent: "claude".into(),
        project: g.cwd.to_string_lossy().into_owned(),
        params,
        first_message: None,
        skip_permissions: skip,
    };
    let e = op(&mut p, Some(me), None, open(None, vec![])).unwrap_err();
    assert_eq!(code(&e), "no_right", "{e}");
    for (who, change) in [
        (
            None,
            AgentOp::Grant {
                terminal: arg(g.id),
                request: Uuid::new_v4(),
                target: None,
                answer_prompts: false,
            },
        ),
        (
            Some(me),
            AgentOp::Control {
                terminal: arg(g.id),
                on: true,
            },
        ),
    ] {
        let e = op(&mut p, who, None, change).unwrap_err();
        assert_eq!(code(&e), "person_only", "{e}");
    }

    // With Control across Hosts given here by a person.
    let r = f.control(ControlChange::Set {
        holder: f.holder(me),
        generation: 10,
    });
    assert_eq!(r["outcome"], json!("applied"), "{r}");
    // Never a shell, by any path.
    let list = op(&mut p, Some(me), None, AgentOp::Terminals).unwrap();
    let ids: Vec<_> = list["terminals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["terminal"].clone())
        .collect();
    assert!(
        ids.contains(&json!(g.id)) && !ids.contains(&json!(shell)),
        "{list}"
    );
    assert!(list["terminals"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["requests"].is_null() || e["requests"] == json!([])));
    for o in [
        AgentOp::Send {
            target: arg(shell),
            text: "x".into(),
        },
        AgentOp::Close {
            terminal: arg(shell),
        },
        AgentOp::Read {
            target: arg(shell),
            limit: None,
            before: None,
        },
    ] {
        let e = op(&mut p, Some(me), None, o).unwrap_err();
        assert_eq!(code(&e), "unknown_terminal", "{e}");
    }
    let projects = op(&mut p, Some(me), None, AgentOp::Projects).unwrap();
    assert!(!projects.to_string().contains("/sh\""), "{projects}");
    // Forbidden parameters, built by hand: refused here.
    let e = op(&mut p, Some(me), None, open(Some(true), vec![])).unwrap_err();
    assert_eq!(code(&e), "forbidden_param", "{e}");
    let e = op(
        &mut p,
        Some(me),
        None,
        open(None, vec!["--dangerously-skip-permissions".into()]),
    )
    .unwrap_err();
    assert_eq!(code(&e), "forbidden_param", "{e}");
    let e = op(
        &mut p,
        Some(me),
        None,
        AgentOp::Open {
            agent: "claude".into(),
            project: "/".into(),
            params: vec![],
            first_message: None,
            shell: true,
            skip_permissions: None,
        },
    )
    .unwrap_err();
    assert_eq!(code(&e), "bad_request", "{e}");
    // Link writes: Answer prompts never; a write condition always; a third Host's holder no.
    let add = |answer: bool, holder: Option<TerminalArg>| AgentOp::LinkAdd {
        holder,
        target: arg(g.id),
        answer_prompts: answer,
    };
    let e = op_at(&mut p, Some(me), Some(10), Some(write(0)), add(true, None)).unwrap_err();
    assert_eq!(code(&e), "person_only", "{e}");
    let e = op(&mut p, Some(me), None, add(false, None)).unwrap_err();
    assert_eq!(code(&e), "bad_request", "{e}");
    let third = TerminalArg {
        host: Some(contract::keys().sign_key().to_b64()),
        terminal: Uuid::new_v4().to_string(),
    };
    let e = op_at(
        &mut p,
        Some(me),
        Some(10),
        Some(write(0)),
        add(false, Some(third)),
    )
    .unwrap_err();
    assert_eq!(code(&e), "remote_unsupported", "{e}");
    // A Link it gives (its own holder) under Control; Answer it may not.
    let w = write(0);
    let v = op_at(&mut p, Some(me), Some(10), Some(w), add(false, None)).unwrap();
    assert_eq!(
        (v["outcome"].clone(), v["rev"].clone()),
        (json!("applied"), json!(1)),
        "{v}"
    );
    assert_eq!(
        op_at(&mut p, Some(me), Some(10), Some(w), add(false, None)).unwrap()["outcome"],
        json!("unchanged")
    );
    let e = op(
        &mut p,
        Some(me),
        None,
        AgentOp::Answer {
            target: arg(g.id),
            prompt: 1,
            option: 1,
        },
    )
    .unwrap_err();
    assert_eq!(code(&e), "no_right", "{e}");
    // The sender line: this Host's Roster name for the Peer ("dev"), the name cleaned, the
    // agent only when known.
    op(
        &mut p,
        Some(me),
        None,
        AgentOp::Send {
            target: arg(g.id),
            text: "hi there".into(),
        },
    )
    .unwrap();
    let id8 = &me.simple().to_string()[..8];
    assert!(
        g.input_has(&format!(
            "From xshell Terminal \"forged name\" (agent, dev [{}], {id8}):",
            &f.host()[..8]
        )),
        "{:?}",
        g.file("input.bin")
    );

    // peer.forget and peer.links reach only this member's records: a Link of another
    // Daemon member's Terminal, given here by a person, stays.
    let other2 = contract::keys();
    let next = f.s.ring.add(&other2, RingRole::Daemon);
    let (c, _) = contract::connect(&f.s.r.target(), &f.s.ring.chain, f.s.ring.desk.clone());
    c.publish_roster(&next).unwrap();
    let stranger = TerminalRef {
        host: Some(other2.sign_key().to_b64()),
        terminal: Uuid::new_v4(),
    };
    let deadline = Instant::now() + T;
    loop {
        let r = desk.request(&ClientMsg::TermRights {
            terminal: g.id,
            change: RightsChange::InboundAdd {
                holder: stranger.clone(),
                answer_prompts: false,
                write: write(0),
            },
        });
        match r {
            Ok(_) => break,
            Err(e) if code(&e) == "unknown_host" && Instant::now() < deadline => {
                std::thread::sleep(ms(50))
            }
            Err(e) => panic!("{e}"),
        }
    }
    let links = p
        .request(&ClientMsg::PeerLinks { holders: vec![] })
        .unwrap();
    assert_eq!(links["links"].as_array().unwrap().len(), 1, "{links}");
    assert_eq!(links["links"][0]["holder"], json!(me), "{links}");
    let gone = p
        .request(&ClientMsg::PeerForget {
            terminals: vec![stranger.terminal],
            control: true,
            links: true,
        })
        .unwrap();
    assert_eq!(gone["forgot"], json!(0), "{gone}");
    let gone = p
        .request(&ClientMsg::PeerForget {
            terminals: vec![me],
            control: true,
            links: true,
        })
        .unwrap();
    assert!(gone["forgot"].as_u64().unwrap() >= 2, "{gone}");
    let r = info(&f.s.srv, g.id).rights.unwrap_or_default();
    assert!(r.inbound.iter().all(|l| l.holder != f.holder(me)), "{r:?}");
    assert!(r.inbound.iter().any(|l| l.holder == stranger), "{r:?}");
    let held = f.control(ControlChange::List);
    assert_eq!(held["holders"], json!([]), "{held}");
    // Review of B2, finding 2: the forgotten holder's barriers stay. A delayed first grant
    // (expecting revision 0) is refused by the closed-holder barrier (final review, finding
    // 3; its tombstone is there too); a delayed Control set is stale.
    assert!(r.removed.iter().any(|t| t.holder == f.holder(me)), "{r:?}");
    let e = desk
        .request(&ClientMsg::TermRights {
            terminal: g.id,
            change: RightsChange::InboundAdd {
                holder: f.holder(me),
                answer_prompts: true,
                write: write(0),
            },
        })
        .unwrap_err();
    assert_eq!(code(&e), "no_right", "{e}");
    let v = f.control(ControlChange::Set {
        holder: f.holder(me),
        generation: 11,
    });
    assert_eq!(v["outcome"], json!("stale"), "{v}");
}

/// Control across Hosts by generation (review P2), with the Desktops' clocks set apart:
/// a remove of an older generation is `stale` and keeps the newer one's Links, a remove of
/// the active one drops every Link given under it (leaving tombstones), a set at or below a
/// removal is `stale`.
#[test]
fn control_generations_clean_up_links_by_generation() {
    let mut f = fake(|_| {});
    let mut desk = Client::in_process(&f.s.srv, Role::Desktop);
    let g = agent(&f.s.h, &f.s.srv, &mut desk, "g");
    let mut p = f.client();
    let me = Uuid::new_v4();
    let h = f.holder(me);
    let far_past = 1_000;
    let far_future = 4_000_000_000_000;
    assert_eq!(
        f.control(ControlChange::Set {
            holder: h.clone(),
            generation: 5
        })["outcome"],
        json!("applied")
    );
    // A Link given under generation 5.
    let add = AgentOp::LinkAdd {
        holder: None,
        target: arg(g.id),
        answer_prompts: false,
    };
    op_at(&mut p, Some(me), Some(5), Some(write(0)), add.clone()).unwrap();
    let r = info(&f.s.srv, g.id).rights.unwrap();
    assert_eq!(r.inbound[0].control, Some(5));
    // An older removal (from a Desktop whose clock runs far ahead): stale, the Link stays.
    let v = f.control(ControlChange::Remove {
        holder: h.clone(),
        generation: 3,
        at_ms: far_future,
    });
    assert_eq!(v["outcome"], json!("stale"), "{v}");
    assert_eq!(info(&f.s.srv, g.id).rights.unwrap().inbound.len(), 1);
    // The removal of generation 5 (a clock far behind): applied, its Link dropped at once.
    let v = f.control(ControlChange::Remove {
        holder: h.clone(),
        generation: 5,
        at_ms: far_past,
    });
    assert_eq!(v["outcome"], json!("applied"), "{v}");
    assert!(info(&f.s.srv, g.id)
        .rights
        .is_none_or(|r| r.inbound.is_empty()));
    let e = op_at(&mut p, Some(me), Some(5), Some(write(1)), add.clone()).unwrap_err();
    assert_eq!(code(&e), "no_right", "{e}");
    // A delayed set of generation 4: stale.
    assert_eq!(
        f.control(ControlChange::Set {
            holder: h.clone(),
            generation: 4
        })["outcome"],
        json!("stale")
    );
    // Generation 6: a delayed add of the Link dropped under 5 conflicts with its
    // tombstone; one naming that tombstone is a new Link under 6.
    f.control(ControlChange::Set {
        holder: h.clone(),
        generation: 6,
    });
    let e = op_at(&mut p, Some(me), Some(6), Some(write(1)), add.clone()).unwrap_err();
    assert_eq!(code(&e), "conflict", "{e}");
    // Review of B2, finding 2: a write issued under generation 5, delayed, against a slot
    // nobody touched (another target): refused under 6, never a Link.
    let mut desk2 = Client::in_process(&f.s.srv, Role::Desktop);
    let g2 = agent(&f.s.h, &f.s.srv, &mut desk2, "g2");
    let add2 = AgentOp::LinkAdd {
        holder: None,
        target: arg(g2.id),
        answer_prompts: false,
    };
    let e = op_at(&mut p, Some(me), Some(5), Some(write(0)), add2.clone()).unwrap_err();
    assert_eq!(code(&e), "conflict", "{e}");
    let e = op(&mut p, Some(me), Some(write(0)), add2).unwrap_err();
    assert_eq!(code(&e), "bad_request", "{e}");
    assert!(rights_of(&f.s.srv, g2.id).inbound.is_empty());
    let v = op_at(&mut p, Some(me), Some(6), Some(write(2)), add.clone()).unwrap();
    assert_eq!(v["rev"], json!(3), "{v}");
    assert_eq!(
        info(&f.s.srv, g.id).rights.unwrap().inbound[0].control,
        Some(6)
    );
    drop(desk);
}

/// A Host removed from the Ring loses everything it held here at once (E6), and so does
/// every Host when this one leaves the Ring (its records name the old Ring's members).
#[test]
fn a_host_removed_from_the_ring_loses_its_rights_here() {
    let mut f = fake(|_| {});
    let mut desk = Client::in_process(&f.s.srv, Role::Desktop);
    let g = agent(&f.s.h, &f.s.srv, &mut desk, "g");
    let mut p = f.client();
    let me = Uuid::new_v4();
    let h = f.holder(me);
    f.control(ControlChange::Set {
        holder: h.clone(),
        generation: 1,
    });
    let add = AgentOp::LinkAdd {
        holder: None,
        target: arg(g.id),
        answer_prompts: false,
    };
    op_at(&mut p, Some(me), Some(1), Some(write(0)), add).unwrap();
    assert_eq!(rights_of(&f.s.srv, g.id).inbound.len(), 1);
    // The Desktop removes the other Daemon from the Roster.
    let gone = f.other.sign_key();
    let next = f.s.ring.next(|d| {
        d.remove(&gone);
    });
    let (c, _) = contract::connect(&f.s.r.target(), &f.s.ring.chain, f.s.ring.desk.clone());
    c.publish_roster(&next).unwrap();
    wait_until("its Links here are dropped", T, || {
        let r = rights_of(&f.s.srv, g.id);
        r.inbound.is_empty() && r.removed.is_empty()
    });
    let held = f.control(ControlChange::List);
    assert_eq!(held["holders"], json!([]), "{held}");
    // And it cannot be given anything any more.
    let e = desk
        .request(&ClientMsg::TermRights {
            terminal: g.id,
            change: RightsChange::InboundAdd {
                holder: h,
                answer_prompts: false,
                write: write(0),
            },
        })
        .unwrap_err();
    assert_eq!(code(&e), "unknown_host", "{e}");
}

/// Review of B2, finding 1: a Peer's message queued behind a busy composer is never typed
/// once the session it came on is cut, and a Relaunch of a cut session never signals.
#[test]
fn a_cut_sessions_queued_message_is_never_typed() {
    let mut f = fake(|_| {});
    let mut desk = Client::in_process(&f.s.srv, Role::Desktop);
    let g = busy_agent(&f.s.h, &mut desk, "g");
    let mut p = f.client();
    let me = Uuid::new_v4();
    f.control(ControlChange::Set {
        holder: f.holder(me),
        generation: 1,
    });
    let v = op(
        &mut p,
        Some(me),
        None,
        AgentOp::Send {
            target: arg(g.id),
            text: "queued text".into(),
        },
    )
    .unwrap();
    assert_eq!(v["state"], json!("queued"), "{v}");
    // The session ends (a revocation, the Peer going away); then the composer is ready.
    f.s.srv.peer_abort_inbound();
    wait_until("the Peer connection ended", T, || {
        f.s.srv.peer_connections() == 0
    });
    g.show_composer(&f.s.srv);
    std::thread::sleep(ms(800));
    assert!(
        !g.file("input.bin").contains("queued text"),
        "{:?}",
        g.file("input.bin")
    );
}

/// Something to do once, from a test hook.
type Once = Arc<std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>>;

/// Review of B2, finding 7: the calling Host reconciles its display copies against the
/// target Host's `peer.links`, and a copy written anew between that answer and the drop (a
/// re-grant on both Hosts) is kept: only the exact copy seen before the query goes.
#[test]
fn reconciliation_drops_only_the_copy_it_saw() {
    let once: Once = Arc::default();
    let fire = once.clone();
    let hook = TestHook(Arc::new(move |_, p| {
        if p == TestPoint::PeerReconcileAnswered {
            if let Some(f) = fire.lock().unwrap().take() {
                f();
            }
        }
        false
    }));
    let t = two_hooked(Some(hook));
    let b = t.b.as_ref().unwrap();
    let mut desk_a = Client::in_process(&t.a, Role::Desktop);
    let mut desk_b = Client::in_process(b, Role::Desktop);
    let t2 = agent(&t.hb, b, &mut desk_b, "g");
    let t1 = agent(&t.ha, &t.a, &mut desk_a, "h");
    let (ka, kb) = (t.ka.to_b64(), t.kb.to_b64());
    let holder = TerminalRef {
        host: Some(ka.clone()),
        terminal: t1.id,
    };
    let target = TerminalRef {
        host: Some(kb.clone()),
        terminal: t2.id,
    };
    let copy = |desk: &mut Client| {
        desk.request(&ClientMsg::TermRights {
            terminal: t1.id,
            change: RightsChange::LinkAdd {
                target: target.clone(),
                answer_prompts: false,
            },
        })
        .unwrap();
    };
    let on_b = |desk: &mut Client, change| {
        desk.request(&ClientMsg::TermRights {
            terminal: t2.id,
            change,
        })
        .unwrap();
    };
    on_b(
        &mut desk_b,
        RightsChange::InboundAdd {
            holder: holder.clone(),
            answer_prompts: false,
            write: write(0),
        },
    );
    copy(&mut desk_a);
    on_b(
        &mut desk_b,
        RightsChange::InboundRemove {
            holder: holder.clone(),
            write: write(1),
        },
    );
    // Between B's answer and A's drop, the Desktop gives the Link again: B first, then a new
    // copy on A (a later time stamp).
    let (mut da, mut db) = (
        Client::in_process(&t.a, Role::Desktop),
        Client::in_process(b, Role::Desktop),
    );
    let (h2, tgt2, id1, id2) = (holder.clone(), target.clone(), t1.id, t2.id);
    *once.lock().unwrap() = Some(Box::new(move || {
        db.request(&ClientMsg::TermRights {
            terminal: id2,
            change: RightsChange::InboundAdd {
                holder: h2,
                answer_prompts: false,
                write: write(2),
            },
        })
        .unwrap();
        std::thread::sleep(ms(5));
        da.request(&ClientMsg::TermRights {
            terminal: id1,
            change: RightsChange::LinkRemove {
                target: tgt2.clone(),
            },
        })
        .unwrap();
        da.request(&ClientMsg::TermRights {
            terminal: id1,
            change: RightsChange::LinkAdd {
                target: tgt2,
                answer_prompts: false,
            },
        })
        .unwrap();
    }));
    let (c, v) = t1.ctl(&format!("send {kb}:{} hi", t2.id));
    assert_eq!(c, 1, "{v}");
    wait_until("the reconciliation ran", T, || {
        once.lock().unwrap().is_none()
    });
    std::thread::sleep(ms(300));
    let r = rights_of(&t.a, t1.id);
    assert_eq!(r.links.len(), 1, "the new copy was dropped: {r:?}");
    // And it is real: the send goes through now.
    let (c, v) = t1.ctl(&format!("send {kb}:{} again", t2.id));
    assert_eq!(c, 0, "{v}");
}

/// Part C addition A: `term.rights.read` answers one Terminal's rights straight from the
/// registry: live and tombstoned slots with their revisions and the write that produced
/// each, every Control record, whether rights across Hosts are bound; a Mobile only for a
/// Terminal it sees, without requests.
#[test]
fn term_rights_read_is_the_authoritative_read() {
    let mut f = fake(|_| {});
    let mut desk = Client::in_process(&f.s.srv, Role::Desktop);
    let g = agent(&f.s.h, &f.s.srv, &mut desk, "g");
    let shell = Uuid::new_v4();
    desk.open(shell, sh_spec(&f.s.h.project("sh")));
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let (wa, wr) = (write(0), write(1));
    for change in [
        RightsChange::InboundAdd {
            holder: f.holder(a),
            answer_prompts: true,
            write: wa,
        },
        RightsChange::InboundAdd {
            holder: f.holder(b),
            answer_prompts: false,
            write: write(0),
        },
        RightsChange::InboundRemove {
            holder: f.holder(b),
            write: wr,
        },
    ] {
        desk.request(&ClientMsg::TermRights {
            terminal: g.id,
            change,
        })
        .unwrap();
    }
    f.control(ControlChange::Set {
        holder: f.holder(a),
        generation: 9,
    });
    let v = desk
        .request(&ClientMsg::TermRightsRead { terminal: g.id })
        .unwrap();
    assert_eq!(v["terminal"], json!(g.id), "{v}");
    assert_eq!(v["bound"], json!(true), "{v}");
    let slot = |h: Uuid| {
        v["slots"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["holder"]["terminal"] == json!(h))
            .cloned()
            .unwrap_or_else(|| panic!("no slot of {h}: {v}"))
    };
    let sa = slot(a);
    assert_eq!(
        (
            sa["rev"].clone(),
            sa["removed"].clone(),
            sa["write"].clone()
        ),
        (json!(1), json!(false), json!(wa.id)),
        "{v}"
    );
    assert_eq!(sa["answerPrompts"], json!(true), "{v}");
    let sb = slot(b);
    assert_eq!(
        (
            sb["rev"].clone(),
            sb["removed"].clone(),
            sb["write"].clone()
        ),
        (json!(2), json!(true), json!(wr.id)),
        "{v}"
    );
    let c = &v["control"][0];
    assert_eq!(
        (c["holder"]["terminal"].clone(), c["active"].clone()),
        (json!(a), json!(9)),
        "{v}"
    );
    assert_eq!(
        (c["on"].clone(), c["generation"].clone()),
        (json!(true), json!(9)),
        "{v}"
    );
    assert_eq!(v["rights"]["inbound"][0]["rev"], json!(1), "{v}");
    // A removal leaves the removed generation, in the read and in `ring.control list`, so a
    // Desktop turning Control on again picks a generation above it.
    let r = f.control(ControlChange::Remove {
        holder: f.holder(a),
        generation: 9,
        at_ms: 1,
    });
    assert_eq!(r["outcome"], json!("applied"), "{r}");
    let v = desk
        .request(&ClientMsg::TermRightsRead { terminal: g.id })
        .unwrap();
    let c = &v["control"][0];
    assert_eq!(
        (
            c["holder"]["terminal"].clone(),
            c["on"].clone(),
            c["generation"].clone()
        ),
        (json!(a), json!(false), json!(9)),
        "{v}"
    );
    let l = f.control(ControlChange::List);
    assert_eq!(l["holders"], json!([]), "{l}");
    assert_eq!(
        (
            l["removed"][0]["holder"]["terminal"].clone(),
            l["removed"][0]["on"].clone(),
            l["removed"][0]["generation"].clone()
        ),
        (json!(a), json!(false), json!(9)),
        "{l}"
    );
    let r = f.control(ControlChange::Set {
        holder: f.holder(a),
        generation: 9,
    });
    assert_eq!(r["outcome"], json!("stale"), "{r}");
    let r = f.control(ControlChange::Set {
        holder: f.holder(a),
        generation: 10,
    });
    assert_eq!(r["outcome"], json!("applied"), "{r}");
    // Gone, and a Mobile's view.
    let e = desk
        .request(&ClientMsg::TermRightsRead {
            terminal: Uuid::new_v4(),
        })
        .unwrap_err();
    assert_eq!(code(&e), "unknown_terminal", "{e}");
    // A Mobile (final review, finding 1): the lists' projection on every field, nothing
    // across Hosts, and a Terminal it is not shown reads exactly like one that is gone.
    assert!(v["heldControl"].is_object(), "{v}");
    let mut mobile = Client::in_process(&f.s.srv, Role::Mobile);
    let m = mobile
        .request(&ClientMsg::TermRightsRead { terminal: g.id })
        .unwrap();
    assert_eq!(m["slots"], json!([]), "{m}");
    assert_eq!(m["control"], json!([]), "{m}");
    assert!(m.get("heldControl").is_none(), "{m}");
    for field in ["inbound", "removed", "links"] {
        assert!(
            m["rights"][field].as_array().is_none_or(|l| l.is_empty()),
            "{field}: {m}"
        );
    }
    let gone = Uuid::new_v4();
    let hidden = mobile
        .request(&ClientMsg::TermRightsRead { terminal: shell })
        .unwrap_err();
    let absent = mobile
        .request(&ClientMsg::TermRightsRead { terminal: gone })
        .unwrap_err();
    assert_eq!(
        hidden.replace(&shell.to_string(), "<id>"),
        absent.replace(&gone.to_string(), "<id>")
    );
    // The capability is in the hello.
    let (hello, _) = Client::in_process_raw(&f.s.srv, Role::Desktop).hello(range(1, 1));
    assert!(hello
        .capabilities
        .iter()
        .any(|c| c == xshell_protocol::cap::TERM_RIGHTS_READ));
}

/// Part C addition B: every commit that changes rights publishes the Terminal list to
/// person clients, the cleanup commits across Hosts included (a Control removal's cleanup,
/// `peer.forget`).
#[test]
fn rights_cleanup_across_hosts_is_published() {
    let mut f = fake(|_| {});
    let mut desk = Client::in_process(&f.s.srv, Role::Desktop);
    let g = agent(&f.s.h, &f.s.srv, &mut desk, "g");
    let mut p = f.client();
    let me = Uuid::new_v4();
    let add = AgentOp::LinkAdd {
        holder: None,
        target: arg(g.id),
        answer_prompts: false,
    };
    let mut watch = Client::in_process(&f.s.srv, Role::Desktop);
    let inbound_of = |m: &xshell_protocol::msg::ServerMsg, n: usize| match m {
        xshell_protocol::msg::ServerMsg::Terminals { list } => list
            .iter()
            .any(|i| i.terminal == g.id && i.rights.as_ref().map_or(0, |r| r.inbound.len()) == n),
        _ => false,
    };
    // Given under Control, then dropped by the removal's cleanup: both published.
    f.control(ControlChange::Set {
        holder: f.holder(me),
        generation: 1,
    });
    op_at(&mut p, Some(me), Some(1), Some(write(0)), add.clone()).unwrap();
    watch.expect_msg("the Link published", |m| inbound_of(m, 1));
    f.control(ControlChange::Remove {
        holder: f.holder(me),
        generation: 1,
        at_ms: 1,
    });
    watch.expect_msg("the cleanup published", |m| inbound_of(m, 0));
    // A Link given by a person, then forgotten by the holder's Host: published.
    let other = Uuid::new_v4();
    desk.request(&ClientMsg::TermRights {
        terminal: g.id,
        change: RightsChange::InboundAdd {
            holder: f.holder(other),
            answer_prompts: false,
            write: write(0),
        },
    })
    .unwrap();
    watch.expect_msg("the person's Link published", |m| inbound_of(m, 1));
    p.request(&ClientMsg::PeerForget {
        terminals: vec![other],
        control: true,
        links: true,
    })
    .unwrap();
    watch.expect_msg("the forget published", |m| inbound_of(m, 0));
}

impl Term {
    /// Its current run, as its fake agent wrote it (`XSHELL_TERMINAL_ID` = `<id>.<run>`).
    fn run_no(&self) -> u64 {
        let deadline = Instant::now() + T;
        loop {
            let s = self.file("terminal.id");
            if let Some(run) = s
                .split_whitespace()
                .next()
                .and_then(|id| id.split_once('.'))
                .and_then(|(_, r)| r.parse().ok())
            {
                return run;
            }
            assert!(Instant::now() < deadline, "no terminal.id");
            std::thread::sleep(ms(20));
        }
    }
}

/// Review of B2, test gaps: a Peer's Link with Answer prompts, given on this Host by a
/// person, lets that Peer answer a Permission Prompt here; Control alone does not.
#[test]
fn answer_prompts_across_hosts() {
    let mut f = fake(|_| {});
    let mut desk = Client::in_process(&f.s.srv, Role::Desktop);
    let g = agent(&f.s.h, &f.s.srv, &mut desk, "g");
    let mut p = f.client();
    let me = Uuid::new_v4();
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/tests/fixtures/prompts/claude-bash-100x30.raw");
    g.run(&format!("cat '{}'", fixture.display()));
    desk.request(&ClientMsg::TermEvent {
        terminal: g.id,
        run: g.run_no(),
        status: xshell_core::agent_status::AgentStatus::NeedsYou,
        session_id: None,
        session_reason: None,
        session_incarnation: None,
        session_seq: None,
        link_only: false,
        session_cwd: None,
    })
    .unwrap();
    let prompt = {
        let deadline = Instant::now() + T;
        loop {
            if let Some(p) = info(&f.s.srv, g.id).permission_prompt {
                break p;
            }
            assert!(Instant::now() < deadline, "no prompt");
            std::thread::sleep(ms(20));
        }
    };
    let answer = AgentOp::Answer {
        target: arg(g.id),
        prompt: prompt.id,
        option: 0,
    };
    // Control alone: no.
    f.control(ControlChange::Set {
        holder: f.holder(me),
        generation: 1,
    });
    let e = op(&mut p, Some(me), None, answer.clone()).unwrap_err();
    assert_eq!(code(&e), "no_right", "{e}");
    // A Link with Answer prompts from a person here: yes, and the key is typed.
    desk.request(&ClientMsg::TermRights {
        terminal: g.id,
        change: RightsChange::InboundAdd {
            holder: f.holder(me),
            answer_prompts: true,
            write: write(0),
        },
    })
    .unwrap();
    op(&mut p, Some(me), None, answer).unwrap();
    wait_until("the answer was typed", T, || {
        !g.file("input.bin").is_empty()
    });
}

/// Review of B2, test gaps: an `open-on` in a Project this Host knows, by a Peer holding
/// Control here, starts the agent Terminal; the Peer may close it again.
#[test]
fn open_on_a_known_project_succeeds() {
    let mut f = fake(|_| {});
    let mut desk = Client::in_process(&f.s.srv, Role::Desktop);
    let g = agent(&f.s.h, &f.s.srv, &mut desk, "g");
    let mut p = f.client();
    let me = Uuid::new_v4();
    f.control(ControlChange::Set {
        holder: f.holder(me),
        generation: 1,
    });
    let v = op(
        &mut p,
        Some(me),
        None,
        AgentOp::OpenOn {
            host: f.s.daemon.to_b64(),
            agent: "claude".into(),
            project: g.cwd.to_string_lossy().into_owned(),
            params: vec![],
            first_message: None,
            skip_permissions: None,
        },
    )
    .unwrap();
    let id: Uuid = v["terminal"].as_str().unwrap().parse().unwrap();
    let i = info(&f.s.srv, id);
    assert_eq!(i.spec.agent.as_deref(), Some("claude"), "{v}");
    assert_eq!(i.spec.cwd, g.cwd.to_string_lossy(), "{v}");
    op(&mut p, Some(me), None, AgentOp::Close { terminal: arg(id) }).unwrap();
}

/// Review of B2, test gaps: a removal of an older Control generation is `stale` while a
/// newer one stays active, and still drops the Links given under the older one only.
#[test]
fn a_stale_removal_drops_older_links_and_keeps_the_newer_control() {
    let mut f = fake(|_| {});
    let mut desk = Client::in_process(&f.s.srv, Role::Desktop);
    let g1 = agent(&f.s.h, &f.s.srv, &mut desk, "g1");
    let g2 = agent(&f.s.h, &f.s.srv, &mut desk, "g2");
    let mut p = f.client();
    let me = Uuid::new_v4();
    let h = f.holder(me);
    let add = |t: Uuid| AgentOp::LinkAdd {
        holder: None,
        target: arg(t),
        answer_prompts: false,
    };
    f.control(ControlChange::Set {
        holder: h.clone(),
        generation: 5,
    });
    op_at(&mut p, Some(me), Some(5), Some(write(0)), add(g1.id)).unwrap();
    let v = f.control(ControlChange::Set {
        holder: h.clone(),
        generation: 6,
    });
    assert_eq!(v["outcome"], json!("applied"), "{v}");
    op_at(&mut p, Some(me), Some(6), Some(write(0)), add(g2.id)).unwrap();
    let v = f.control(ControlChange::Remove {
        holder: h.clone(),
        generation: 5,
        at_ms: 1,
    });
    assert_eq!(v["outcome"], json!("stale"), "{v}");
    assert!(rights_of(&f.s.srv, g1.id).inbound.is_empty());
    assert_eq!(rights_of(&f.s.srv, g2.id).inbound[0].control, Some(6));
    let held = f.control(ControlChange::List);
    assert_eq!(held["holders"][0]["generation"], json!(6), "{held}");
}

/// Review of B2, test gaps: a Peer's message admitted to the queue while it held a Link is
/// never typed once the Link is removed (revocation after admission).
#[test]
fn a_queued_message_is_not_typed_after_its_link_is_removed() {
    let f = fake(|_| {});
    let mut desk = Client::in_process(&f.s.srv, Role::Desktop);
    let g = busy_agent(&f.s.h, &mut desk, "g");
    let mut p = f.client();
    let me = Uuid::new_v4();
    let rights = |desk: &mut Client, change| {
        desk.request(&ClientMsg::TermRights {
            terminal: g.id,
            change,
        })
        .unwrap();
    };
    rights(
        &mut desk,
        RightsChange::InboundAdd {
            holder: f.holder(me),
            answer_prompts: false,
            write: write(0),
        },
    );
    let v = op(
        &mut p,
        Some(me),
        None,
        AgentOp::Send {
            target: arg(g.id),
            text: "queued text".into(),
        },
    )
    .unwrap();
    assert_eq!(v["state"], json!("queued"), "{v}");
    rights(
        &mut desk,
        RightsChange::InboundRemove {
            holder: f.holder(me),
            write: write(1),
        },
    );
    g.show_composer(&f.s.srv);
    std::thread::sleep(ms(800));
    assert!(!g.file("input.bin").contains("queued text"));
}

/// Review of B2, test gaps and finding 3: a Terminal holding Control on another Host (and no
/// Link, no flag here) is closed: that Host's Control record of it ends.
#[test]
fn a_control_holder_that_closes_loses_control_on_the_other_host() {
    let t = two();
    let b = t.b.as_ref().unwrap();
    let mut desk_a = Client::in_process(&t.a, Role::Desktop);
    let mut desk_b = Client::in_process(b, Role::Desktop);
    let t4 = busy_agent(&t.ha, &mut desk_a, "h4");
    let holder = TerminalRef {
        host: Some(t.ka.to_b64()),
        terminal: t4.id,
    };
    desk_b
        .request(&ClientMsg::RingControl {
            change: ControlChange::Set {
                holder: holder.clone(),
                generation: 3,
            },
        })
        .unwrap();
    desk_a
        .request(&ClientMsg::TermClose { terminal: t4.id })
        .unwrap();
    let deadline = Instant::now() + ms(20_000);
    loop {
        let v = desk_b
            .request(&ClientMsg::RingControl {
                change: ControlChange::List,
            })
            .unwrap();
        if v["holders"] == json!([]) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "B kept the closed holder's Control: {v}"
        );
        std::thread::sleep(ms(50));
    }
}

fn read(c: &mut Client, t: Uuid) -> Value {
    c.request(&ClientMsg::TermRightsRead { terminal: t })
        .unwrap()
}

fn wait_bound(c: &mut Client, t: Uuid) {
    let deadline = Instant::now() + T;
    while read(c, t)["bound"] != json!(true) {
        assert!(Instant::now() < deadline, "not bound");
        std::thread::sleep(ms(10));
    }
}

/// Final review, finding 3: a closed holder gets no right again, also when this Host never
/// saw it before its `peer.forget` (a barrier by `ring.control set` and by an inbound Link,
/// surviving a restart).
#[test]
fn a_closed_holder_this_host_never_saw_gets_no_right() {
    let mut f = fake(|_| {});
    let mut desk = Client::in_process(&f.s.srv, Role::Desktop);
    let g = agent(&f.s.h, &f.s.srv, &mut desk, "g");
    let mut p = f.client();
    let x = Uuid::new_v4();
    let v = p
        .request(&ClientMsg::PeerForget {
            terminals: vec![x],
            control: true,
            links: true,
        })
        .unwrap();
    assert_eq!(v, json!({"forgot": 0}));
    let check = |f: &mut Fake, desk: &mut Client| {
        let r = f.control(ControlChange::Set {
            holder: f.holder(x),
            generation: 5,
        });
        assert_eq!(r["outcome"], json!("stale"), "{r}");
        let e = desk
            .request(&ClientMsg::TermRights {
                terminal: g.id,
                change: RightsChange::InboundAdd {
                    holder: f.holder(x),
                    answer_prompts: false,
                    write: write(0),
                },
            })
            .unwrap_err();
        assert_eq!(code(&e), "no_right", "{e}");
        assert!(rights_of(&f.s.srv, g.id).inbound.is_empty());
    };
    check(&mut f, &mut desk);
    let file = f.s.h.paths().ring_dir.join("peer-rights.json");
    let saved = fs::read_to_string(&file).unwrap();
    assert!(
        saved.contains("\"closed\"") && saved.contains(&x.to_string()),
        "{saved}"
    );
}

/// Last review, C: a Terminal of the Peer's Host holding Control here cannot give a Link to
/// a holder its Host said was closed (`peer.link-add` naming the holder), also one this Host
/// never saw; the barrier is checked under the registry lock like the person's paths.
#[test]
fn a_peer_link_add_naming_a_closed_holder_is_refused() {
    let mut f = fake(|_| {});
    let mut desk = Client::in_process(&f.s.srv, Role::Desktop);
    let g = agent(&f.s.h, &f.s.srv, &mut desk, "g");
    wait_bound(&mut desk, g.id);
    let mut p = f.client();
    let (me, x) = (Uuid::new_v4(), Uuid::new_v4());
    let r = f.control(ControlChange::Set {
        holder: f.holder(me),
        generation: 5,
    });
    assert_eq!(r["outcome"], json!("applied"), "{r}");
    p.request(&ClientMsg::PeerForget {
        terminals: vec![x],
        control: true,
        links: true,
    })
    .unwrap();
    let add = AgentOp::LinkAdd {
        holder: Some(TerminalArg {
            host: Some(f.host()),
            terminal: x.to_string(),
        }),
        target: arg(g.id),
        answer_prompts: false,
    };
    let e = op_at(&mut p, Some(me), Some(5), Some(write(0)), add).unwrap_err();
    assert_eq!(code(&e), "no_right", "{e}");
    assert!(rights_of(&f.s.srv, g.id).inbound.is_empty());
    // A holder never closed still gets it.
    let y = Uuid::new_v4();
    let add = AgentOp::LinkAdd {
        holder: Some(TerminalArg {
            host: Some(f.host()),
            terminal: y.to_string(),
        }),
        target: arg(g.id),
        answer_prompts: false,
    };
    op_at(&mut p, Some(me), Some(5), Some(write(0)), add).unwrap();
    assert_eq!(rights_of(&f.s.srv, g.id).inbound.len(), 1);
}

/// Last review, E: a Peer (here a Terminal of its Host holding Control, which sees every
/// Terminal) removing a Link that is not there gets `unchanged` and allocates no slot: only
/// the person's path fences an empty slot, so a Peer cannot use up the 256 slots.
#[test]
fn a_peer_removal_of_a_missing_link_allocates_no_slot() {
    let mut f = fake(|_| {});
    let mut desk = Client::in_process(&f.s.srv, Role::Desktop);
    let g = agent(&f.s.h, &f.s.srv, &mut desk, "g");
    wait_bound(&mut desk, g.id);
    let mut p = f.client();
    let (me, y) = (Uuid::new_v4(), Uuid::new_v4());
    f.control(ControlChange::Set {
        holder: f.holder(me),
        generation: 5,
    });
    let rm = AgentOp::LinkRemove {
        holder: Some(TerminalArg {
            host: Some(f.host()),
            terminal: y.to_string(),
        }),
        target: arg(g.id),
    };
    let v = op_at(&mut p, Some(me), Some(5), Some(write(0)), rm.clone()).unwrap();
    assert_eq!(v["outcome"], json!("unchanged"), "{v}");
    let r = rights_of(&f.s.srv, g.id);
    assert!(r.removed.is_empty() && r.inbound.is_empty(), "{r:?}");
    let e = op_at(&mut p, Some(me), Some(5), Some(write(4)), rm).unwrap_err();
    assert_eq!(code(&e), "conflict", "{e}");
    assert!(rights_of(&f.s.srv, g.id).removed.is_empty());
}

/// Final review, finding 3, the closing side: a Terminal whose cleanup cannot be recorded
/// is not closed (capacity here; a save failure is refused the same way).
#[test]
fn a_close_whose_cleanup_cannot_be_recorded_is_refused() {
    let f = fake(|c| c.peer_owed_max = 1);
    let mut desk = Client::in_process(&f.s.srv, Role::Desktop);
    let t1 = agent(&f.s.h, &f.s.srv, &mut desk, "t1");
    let t2 = agent(&f.s.h, &f.s.srv, &mut desk, "t2");
    // Rights across Hosts bound: the other Daemon is owed T1's cleanup (the fake never
    // answers, so it stays owed).
    wait_bound(&mut desk, t1.id);
    desk.request(&ClientMsg::TermClose { terminal: t1.id })
        .unwrap();
    let e = desk
        .request(&ClientMsg::TermClose { terminal: t2.id })
        .unwrap_err();
    assert_eq!(code(&e), "limit_reached", "{e}");
    assert!(desk
        .request(&ClientMsg::TermRightsRead { terminal: t2.id })
        .is_ok());
}

/// Last review, D: the refusal names the Host the cleanup is owed to, and removing that Host
/// from the Ring (which drops what is owed to it) lets closes go on.
#[test]
fn removing_the_owed_host_from_the_ring_unblocks_closes() {
    let mut f = fake(|c| c.peer_owed_max = 1);
    let mut desk = Client::in_process(&f.s.srv, Role::Desktop);
    let t1 = agent(&f.s.h, &f.s.srv, &mut desk, "t1");
    let t2 = agent(&f.s.h, &f.s.srv, &mut desk, "t2");
    wait_bound(&mut desk, t1.id);
    desk.request(&ClientMsg::TermClose { terminal: t1.id })
        .unwrap();
    let e = desk
        .request(&ClientMsg::TermClose { terminal: t2.id })
        .unwrap_err();
    let key8 = &f.host()[..8];
    assert!(e.contains("owes dev (") && e.contains(key8), "{e}");
    assert!(e.contains("removed from the Ring"), "{e}");
    let gone = f.other.sign_key();
    let next = f.s.ring.next(|d| {
        d.remove(&gone);
    });
    let (c, _) = contract::connect(&f.s.r.target(), &f.s.ring.chain, f.s.ring.desk.clone());
    c.publish_roster(&next).unwrap();
    let deadline = Instant::now() + T;
    while let Err(e) = desk.request(&ClientMsg::TermClose { terminal: t2.id }) {
        assert!(Instant::now() < deadline, "still refused: {e}");
        std::thread::sleep(ms(50));
    }
}

/// Last review, D: a `peer.forget` whose barriers do not all fit is acknowledged per
/// Terminal: the answer names only those it could not bar; the others are barred.
#[test]
fn a_forget_past_the_barrier_bound_names_only_the_unbarred() {
    let mut f = fake(|c| c.peer_closed_max = 2);
    let mut desk = Client::in_process(&f.s.srv, Role::Desktop);
    let g = agent(&f.s.h, &f.s.srv, &mut desk, "g");
    wait_bound(&mut desk, g.id);
    let mut p = f.client();
    let ids: Vec<Uuid> = (0..3).map(|_| Uuid::new_v4()).collect();
    let v = p
        .request(&ClientMsg::PeerForget {
            terminals: ids.clone(),
            control: true,
            links: true,
        })
        .unwrap();
    assert_eq!(v, json!({"forgot": 0, "unbarred": [ids[2]]}), "{v}");
    // The two barred ones are barriers now.
    for (x, outcome) in [(ids[0], "stale"), (ids[1], "stale")] {
        let r = f.control(ControlChange::Set {
            holder: f.holder(x),
            generation: 5,
        });
        assert_eq!(r["outcome"], json!(outcome), "{r}");
    }
}

/// Final review, finding 2 (the holder's Host): Control on issues a generation H keeps; any
/// person client turning it off (a Mobile here) leaves a removal owed to every other Daemon,
/// naming the generation in force, kept across a re-enable, cleared only by a Desktop's
/// acknowledgment that covers it.
#[test]
fn control_removals_are_owed_by_the_holders_host_until_acknowledged() {
    let f = fake(|_| {});
    let mut desk = Client::in_process(&f.s.srv, Role::Desktop);
    let g = agent(&f.s.h, &f.s.srv, &mut desk, "g");
    wait_bound(&mut desk, g.id);
    let control = |desk: &mut Client, on| {
        desk.request(&ClientMsg::TermRights {
            terminal: g.id,
            change: RightsChange::Control { on },
        })
        .unwrap();
    };
    let held = |desk: &mut Client| read(desk, g.id)["heldControl"].clone();
    assert_eq!(
        held(&mut desk),
        json!({"on": false, "generation": 0, "removedGeneration": 0, "owed": []})
    );
    control(&mut desk, true);
    let h = held(&mut desk);
    let g1 = h["generation"].as_u64().unwrap();
    assert!(h["on"] == json!(true) && g1 > 0, "{h}");
    // A Mobile turns it off: the debt is H's, the Mobile writes nothing across Hosts.
    let mut mobile = Client::in_process_raw(&f.s.srv, Role::Mobile);
    mobile.hello_with(range(1, 1), &["call", "term", "term.rights.mobile"]);
    mobile
        .request(&ClientMsg::TermRights {
            terminal: g.id,
            change: RightsChange::Control { on: false },
        })
        .unwrap();
    let host = f.host();
    let owed = json!([{"host": host, "generation": g1}]);
    let h = held(&mut desk);
    assert_eq!(
        (
            h["on"].clone(),
            h["removedGeneration"].clone(),
            h["removedBy"].clone(),
            h["owed"].clone()
        ),
        (
            json!(false),
            json!(g1),
            json!({"kind": "mobile"}),
            owed.clone()
        ),
        "{h}"
    );
    // On again: a new generation above it; the old removal is still owed.
    control(&mut desk, true);
    let h = held(&mut desk);
    let g2 = h["generation"].as_u64().unwrap();
    assert!(g2 > g1, "{h}");
    assert_eq!(h["owed"], owed, "{h}");
    // Only a Desktop acknowledges, and only a delivery that covers the debt clears it.
    let ack = |c: &mut Client, generation| {
        c.request(&ClientMsg::TermControlRemoved {
            terminal: g.id,
            host: host.clone(),
            generation,
        })
    };
    assert!(ack(&mut mobile, g1).is_err());
    assert_eq!(ack(&mut desk, g1 - 1).unwrap(), json!({"cleared": false}));
    assert_eq!(held(&mut desk)["owed"], owed);
    assert_eq!(ack(&mut desk, g1).unwrap(), json!({"cleared": true}));
    assert_eq!(held(&mut desk)["owed"], json!([]));
    // Off from a Desktop: the generation in force is owed.
    control(&mut desk, false);
    assert_eq!(
        held(&mut desk)["owed"],
        json!([{"host": host, "generation": g2}])
    );
    // The capability is in the hello.
    let (hello, _) = Client::in_process_raw(&f.s.srv, Role::Desktop).hello(range(1, 1));
    assert!(hello
        .capabilities
        .iter()
        .any(|c| c == xshell_protocol::cap::TERM_CONTROL_DEBT));
}

/// Last review, B: before a Desktop sends `ring.control set` to another Host it registers the
/// destination on the holder's Host. Answered only while Control is on at exactly that
/// generation and the destination is a Daemon member here; a Mobile and an unknown Host are
/// refused; the registered Host is owed the removal at the next Off.
#[test]
fn control_sent_is_answered_only_for_the_generation_in_force() {
    let f = fake(|_| {});
    let mut desk = Client::in_process(&f.s.srv, Role::Desktop);
    let g = agent(&f.s.h, &f.s.srv, &mut desk, "g");
    wait_bound(&mut desk, g.id);
    let host = f.host();
    let sent = |c: &mut Client, host: &str, generation| {
        c.request(&ClientMsg::TermControlSent {
            terminal: g.id,
            host: host.into(),
            generation,
        })
    };
    // Control off: refused.
    let e = sent(&mut desk, &host, 1).unwrap_err();
    assert_eq!(code(&e), "conflict", "{e}");
    desk.request(&ClientMsg::TermRights {
        terminal: g.id,
        change: RightsChange::Control { on: true },
    })
    .unwrap();
    let g1 = read(&mut desk, g.id)["heldControl"]["generation"]
        .as_u64()
        .unwrap();
    let e = sent(&mut desk, &host, g1 - 1).unwrap_err();
    assert_eq!(code(&e), "conflict", "{e}");
    // A Host that is no Daemon member here.
    let stranger = contract::keys().sign_key().to_b64();
    let e = sent(&mut desk, &stranger, g1).unwrap_err();
    assert_eq!(code(&e), "unknown_host", "{e}");
    let mut mobile = Client::in_process_raw(&f.s.srv, Role::Mobile);
    mobile.hello_with(range(1, 1), &["call", "term", "term.rights.mobile"]);
    assert!(sent(&mut mobile, &host, g1).is_err());
    assert_eq!(
        sent(&mut desk, &host, g1).unwrap(),
        json!({"registered": true})
    );
    desk.request(&ClientMsg::TermRights {
        terminal: g.id,
        change: RightsChange::Control { on: false },
    })
    .unwrap();
    assert_eq!(
        read(&mut desk, g.id)["heldControl"]["owed"],
        json!([{"host": host, "generation": g1}])
    );
    let e = sent(&mut desk, &host, g1).unwrap_err();
    assert_eq!(code(&e), "conflict", "{e}");
}

/// Final review, checks: `ring.control list` is not served before the Daemon is bound to a
/// Ring (as the read says `bound: false`).
#[test]
fn ring_control_list_is_busy_until_bound() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut desk = Client::in_process(&srv, Role::Desktop);
    let e = desk
        .request(&ClientMsg::RingControl {
            change: ControlChange::List,
        })
        .unwrap_err();
    assert_eq!(code(&e), "busy", "{e}");
}
