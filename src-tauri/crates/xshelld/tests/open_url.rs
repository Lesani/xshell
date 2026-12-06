#![cfg(unix)]
//! A link a program in a Terminal opens (`$BROWSER`, #129), end to end against an
//! in-process server and the real helper (`xshelld open-url` behind the Daemon's
//! `xshell-browser` script): it goes to the Desktop attending that Terminal, only there,
//! only http(s), and the helper exits non-zero when nothing opened.

mod common;

use common::*;
use std::time::Duration;
use uuid::Uuid;
use xshell_protocol::cap::TERM_OPEN_URL;
use xshell_protocol::msg::{ClientMsg, ServerMsg};
use xshelld::server::Role;

const DESKTOP_CAPS: &[&str] = &["call", "term", TERM_OPEN_URL];

fn attend(c: &mut Client, terminals: &[Uuid]) {
    c.request(&ClientMsg::TermAttended {
        terminals: terminals.to_vec(),
        ttl_ms: 60_000,
        attendant: ATTENDANT,
    })
    .expect("term.attended");
}

const ATTENDANT: Uuid = Uuid::from_u128(0x6f1c2c4e_1b7a_4c1e_9a52_0d8f0e3b7a11);

/// `c` attends nothing any more.
fn end_attending(c: &mut Client) {
    c.request(&ClientMsg::TermAttended {
        terminals: vec![],
        ttl_ms: 0,
        attendant: ATTENDANT,
    })
    .expect("term.attended");
}

/// The links `c` was told to open for `t` within `within`.
fn opened(c: &mut Client, t: Uuid, within: Duration) -> Vec<String> {
    let mut got = Vec::new();
    let mut wait = within;
    while let Some(ServerMsg::TermOpenUrl { url, .. }) = c.try_msg(
        wait,
        |m| matches!(m, ServerMsg::TermOpenUrl { terminal, .. } if *terminal == t),
    ) {
        got.push(url);
        // Anything more would come right behind it.
        wait = Duration::from_millis(200);
    }
    got
}

struct Env {
    _h: TestHome,
    srv: xshelld::server::ServerHandle,
    /// The Desktop that owns the Terminal and reads its output.
    owner: Client,
    t: Uuid,
    n: u32,
}

impl Env {
    fn new() -> Env {
        let h = TestHome::new();
        let srv = start(&h, |_| {});
        let mut owner = Client::in_process_caps(&srv, Role::Desktop, DESKTOP_CAPS);
        let t = Uuid::new_v4();
        let cwd = h.project("p");
        owner.open(t, sh_spec(&cwd));
        owner.attach(t);
        Env {
            _h: h,
            srv,
            owner,
            t,
            n: 0,
        }
    }

    /// Run `cmd` in the Terminal's shell and return everything it printed.
    fn sh_out(&mut self, cmd: &str) -> String {
        self.n += 1;
        let t = self.t;
        // Split in the command line, joined only in the output: the echo never matches.
        let mark = format!("end{}.", self.n);
        self.owner
            .input(t, &format!("{cmd}; echo end''{}.\n", self.n));
        let out = self
            .owner
            .try_output_until(t, mark.as_bytes(), T)
            .unwrap_or_else(|| panic!("{cmd:?} did not finish"));
        String::from_utf8_lossy(&out).into_owned()
    }

    /// Run `cmd`; its exit code.
    fn sh(&mut self, cmd: &str) -> i32 {
        let out = self.sh_out(&format!("{cmd}; echo rc''=$?"));
        out.rsplit("rc=")
            .next()
            .and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|r| r.parse().ok())
            .unwrap_or_else(|| panic!("exit code of {cmd:?}: {out:?}"))
    }
}

#[test]
fn a_terminal_link_opens_on_its_attending_desktop_only() {
    let mut e = Env::new();
    let t = e.t;
    // The Terminal's environment names the helper and the Terminal.
    let env = e.sh_out("printf '%s|%s\\n' \"$BROWSER\" \"$XSHELL_BROWSER_ID\"");
    assert!(
        env.contains(&format!("daemon/xshell-browser|{t}.")),
        "{env:?}"
    );

    // Nobody attends: refused, non-zero, a reason on stderr, nothing sent.
    let out = e.sh_out("\"$BROWSER\" https://example.com/y; echo rc''=$?");
    assert!(out.contains("rc=1"), "{out:?}");
    assert!(out.contains("no xshell Desktop"), "{out:?}");
    assert!(opened(&mut e.owner, t, Duration::from_millis(300)).is_empty());

    // A Desktop that cannot open links (no capability) attends: still refused.
    let mut old = Client::in_process(&e.srv, Role::Desktop);
    attend(&mut old, &[t]);
    assert_eq!(e.sh("\"$BROWSER\" https://example.com/y"), 1);
    // The viewer attends: the link goes there, and only there.
    let mut viewer = Client::in_process_caps(&e.srv, Role::Desktop, DESKTOP_CAPS);
    let mut phone = Client::in_process_caps(&e.srv, Role::Mobile, DESKTOP_CAPS);
    attend(&mut viewer, &[t]);
    assert_eq!(e.sh("\"$BROWSER\" 'https://example.com/y?a=1&b=2'"), 0);
    assert_eq!(
        opened(&mut viewer, t, T),
        vec!["https://example.com/y?a=1&b=2".to_string()]
    );
    assert!(opened(&mut e.owner, t, Duration::from_millis(200)).is_empty());
    assert!(opened(&mut old, t, Duration::from_millis(200)).is_empty());
    assert!(opened(&mut phone, t, Duration::from_millis(200)).is_empty());

    // Not http(s): refused by the helper and never sent.
    let out = e.sh_out("\"$BROWSER\" file:///etc/passwd; echo rc''=$?");
    assert!(out.contains("rc=1"), "{out:?}");
    assert!(out.contains("only http and https"), "{out:?}");
    assert!(opened(&mut viewer, t, Duration::from_millis(300)).is_empty());

    // The owner attends too, later: the newest lease wins.
    attend(&mut e.owner, &[t]);
    assert_eq!(e.sh("\"$BROWSER\" https://example.com/z"), 0);
    assert_eq!(
        opened(&mut e.owner, t, T),
        vec!["https://example.com/z".to_string()]
    );
    assert!(opened(&mut viewer, t, Duration::from_millis(200)).is_empty());
    // It stops attending (another attendant id: its own set is what ends it).
    end_attending(&mut e.owner);
    assert_eq!(e.sh("\"$BROWSER\" https://example.com/w"), 0);
    assert_eq!(
        opened(&mut viewer, t, T),
        vec!["https://example.com/w".to_string()]
    );
    // The viewer goes away: nobody is left.
    viewer.shutdown();
    drop(viewer);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(e.sh("\"$BROWSER\" https://example.com/v"), 1);
}

#[test]
fn only_the_host_itself_asks_and_only_for_a_live_run() {
    let mut e = Env::new();
    let t = e.t;
    let id = e.sh_out("echo \"$XSHELL_BROWSER_ID\"");
    let run: u64 = id
        .lines()
        .find_map(|l| l.split(&format!("{t}.")).nth(1))
        .and_then(|r| r.parse().ok())
        .unwrap_or_else(|| panic!("{id:?}"));
    let mut viewer = Client::in_process_caps(&e.srv, Role::Desktop, DESKTOP_CAPS);
    attend(&mut viewer, &[t]);
    let ask = |c: &mut Client, run: u64, url: &str| {
        c.request(&ClientMsg::TermOpenUrl {
            terminal: t,
            run,
            url: url.into(),
        })
    };
    // A Mobile is refused before anything is looked at.
    let mut phone = Client::in_process_caps(&e.srv, Role::Mobile, DESKTOP_CAPS);
    let err = ask(&mut phone, run, "https://example.com/m").unwrap_err();
    assert!(err.starts_with("forbidden for mobile"), "{err}");
    // An older run, an unknown Terminal and another scheme are refused by the Daemon too.
    assert_eq!(
        ask(&mut e.owner, run - 1, "https://example.com/s"),
        Err("stale run".into())
    );
    assert!(e
        .owner
        .request(&ClientMsg::TermOpenUrl {
            terminal: Uuid::new_v4(),
            run,
            url: "https://example.com/u".into(),
        })
        .unwrap_err()
        .contains("unknown terminal"));
    assert!(ask(&mut e.owner, run, "javascript:alert(1)").is_err());
    assert!(opened(&mut viewer, t, Duration::from_millis(300)).is_empty());
    // The current run, from the local socket: sent.
    assert_eq!(
        ask(&mut e.owner, run, "https://example.com/ok"),
        Ok(serde_json::Value::Null)
    );
    assert_eq!(
        opened(&mut viewer, t, T),
        vec!["https://example.com/ok".to_string()]
    );
}

/// The run in `e`'s Terminal environment (`XSHELL_BROWSER_ID`).
fn run_of(e: &mut Env) -> u64 {
    let t = e.t;
    let id = e.sh_out("echo \"$XSHELL_BROWSER_ID\"");
    id.lines()
        .filter_map(|l| l.split(&format!("{t}.")).nth(1))
        .filter_map(|r| r.parse().ok())
        .next_back()
        .unwrap_or_else(|| panic!("{id:?}"))
}

fn ask(c: &mut Client, t: Uuid, run: u64, url: &str) -> Result<serde_json::Value, String> {
    c.request(&ClientMsg::TermOpenUrl {
        terminal: t,
        run,
        url: url.into(),
    })
}

/// An ended Terminal stays listed and attended: its run (a helper it left behind) opens
/// nothing any more.
#[test]
fn an_ended_run_opens_nothing() {
    let mut e = Env::new();
    let t = e.t;
    let run = run_of(&mut e);
    let mut viewer = Client::in_process_caps(&e.srv, Role::Desktop, DESKTOP_CAPS);
    attend(&mut viewer, &[t]);
    assert_eq!(
        ask(&mut e.owner, t, run, "https://example.com/live"),
        Ok(serde_json::Value::Null)
    );
    assert_eq!(
        opened(&mut viewer, t, T),
        vec!["https://example.com/live".to_string()]
    );
    e.owner.input(t, "exit 0\n");
    e.owner.expect_msg(
        "term.exit",
        |m| matches!(m, ServerMsg::TermExit { terminal, .. } if *terminal == t),
    );
    attend(&mut viewer, &[t]);
    let err = ask(&mut e.owner, t, run, "https://example.com/ended").unwrap_err();
    assert_eq!(err, "terminal has exited");
    assert!(opened(&mut viewer, t, Duration::from_millis(300)).is_empty());
}

/// A Relaunch starts a new run: the old one opens nothing, the new one does.
#[test]
fn a_relaunched_terminal_opens_only_for_its_new_run() {
    let h = TestHome::new();
    let cwd = h.project("agent");
    let _fake = Fake::in_dir(&cwd);
    let _reaper = FakeReaper(cwd.join("pids.log"));
    // The fake agent logs the Terminal and run its helper would name.
    std::fs::write(
        cwd.join("agent.sh"),
        "echo \"$XSHELL_BROWSER_ID\" >> ids.log\n",
    )
    .unwrap();
    let srv = start(&h, |_| {});
    let mut c = Client::in_process_caps(&srv, Role::Desktop, DESKTOP_CAPS);
    let t = Uuid::new_v4();
    // A session to resume: what a Relaunch needs.
    let sid = "11111111-2222-3333-4444-555555555555";
    make_jsonl(&h, &cwd, sid);
    c.open(t, claude_spec(&cwd, Some(sid)));
    let runs = |n: usize| -> Vec<u64> {
        let deadline = std::time::Instant::now() + T;
        loop {
            let ids: Vec<u64> = std::fs::read_to_string(cwd.join("ids.log"))
                .unwrap_or_default()
                .lines()
                .filter_map(|l| l.strip_prefix(&format!("{t}."))?.parse().ok())
                .collect();
            if ids.len() >= n {
                return ids;
            }
            assert!(std::time::Instant::now() < deadline, "{ids:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let old = runs(1)[0];
    let mut viewer = Client::in_process_caps(&srv, Role::Desktop, DESKTOP_CAPS);
    attend(&mut viewer, &[t]);
    // A changed setting: a Relaunch really happens (the same one is a no-op).
    let r = c
        .request(&ClientMsg::TermRelaunch {
            terminal: t,
            skip_permissions: Some(true),
            startup_parameters: None,
        })
        .expect("term.relaunch");
    assert_eq!(r["relaunched"], true, "{r}");
    let new = runs(2)[1];
    assert_ne!(old, new);
    assert_eq!(
        ask(&mut c, t, old, "https://example.com/old"),
        Err("stale run".into())
    );
    assert!(opened(&mut viewer, t, Duration::from_millis(300)).is_empty());
    assert_eq!(
        ask(&mut c, t, new, "https://example.com/new"),
        Ok(serde_json::Value::Null)
    );
    assert_eq!(
        opened(&mut viewer, t, T),
        vec!["https://example.com/new".to_string()]
    );
}

/// Two Desktops attend with different lease times: the one that reported last gets the
/// link, even though the other's lease runs out later.
#[test]
fn the_desktop_that_reported_last_wins_whatever_its_ttl() {
    let mut e = Env::new();
    let t = e.t;
    let mut a = Client::in_process_caps(&e.srv, Role::Desktop, DESKTOP_CAPS);
    let mut b = Client::in_process_caps(&e.srv, Role::Desktop, DESKTOP_CAPS);
    let lease = |c: &mut Client, ttl_ms: u64| {
        c.request(&ClientMsg::TermAttended {
            terminals: vec![t],
            ttl_ms,
            attendant: ATTENDANT,
        })
        .expect("term.attended")
    };
    lease(&mut a, 90_000);
    std::thread::sleep(Duration::from_millis(100));
    lease(&mut b, 60_000);
    assert_eq!(e.sh("\"$BROWSER\" https://example.com/b"), 0);
    assert_eq!(
        opened(&mut b, t, T),
        vec!["https://example.com/b".to_string()]
    );
    assert!(opened(&mut a, t, Duration::from_millis(300)).is_empty());
}
