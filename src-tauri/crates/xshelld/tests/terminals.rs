#![cfg(unix)]
//! Terminal lifecycle against an in-process server: open, attach and replay, shared input,
//! size, close, exit, disconnects, list broadcasts and slow consumers.

mod common;

use common::*;
use serde_json::{json, Map};
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_core::terminal::OVERFLOW_NOTICE;
use xshell_protocol::frame::Frame;
use xshell_protocol::msg::{ClientMsg, ServerMsg};

fn client(srv: &xshelld::server::ServerHandle) -> Client {
    let mut c = Client::connect(&srv.socket);
    c.hello(range(1, 1));
    c
}

fn exit_of(c: &mut Client, t: Uuid) -> i32 {
    match c.expect_msg(
        "term.exit",
        |m| matches!(m, ServerMsg::TermExit { terminal, .. } if *terminal == t),
    ) {
        ServerMsg::TermExit { code, .. } => code,
        _ => unreachable!(),
    }
}

/// The index in the log of `t`'s `term.exit`.
fn exit_index(c: &Client, t: Uuid) -> usize {
    c.log
        .iter()
        .position(|e| matches!(e, Ev::Msg(ServerMsg::TermExit { terminal, .. }) if *terminal == t))
        .expect("term.exit in log")
}

#[test]
fn open_attach_replay() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut a = client(&srv);
    let t = Uuid::new_v4();
    let ok = a.open(t, sh_spec(&h.project("p")));
    assert!(ok_pid(&ok) > 1);
    // The size is the one `term.open` gave (`open_msg`: 80×24).
    assert_eq!(
        a.attach(t),
        json!({"exitCode": null, "cols": 80, "rows": 24})
    );
    a.marker(t, "abc");

    let mut b = client(&srv);
    b.attach(t);
    let replay = b.output_until(t, "abc");
    assert!(
        replay.starts_with(b"\x1bc"),
        "{:?}",
        String::from_utf8_lossy(&replay)
    );
}

#[cfg(feature = "ghostty-vt")]
#[test]
fn reattach_fullscreen_after_long_redraw_preserves_sgr_wheel() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut a = client(&srv);
    let t = Uuid::new_v4();
    let prog = h.script(
        "wheel",
        r#"stty raw -echo
printf '\033[?1049h\033[?1000h\033[?1002h\033[?1003h\033[?1006h'
yes "$(printf '\033[H%070d' 0)" | head -n 32000
printf '\033[HWHEEL_READY'
wheel=$(dd bs=1 count=10 2>/dev/null)
if [ "$wheel" = "$(printf '\033[<64;5;3M')" ]; then printf '\033[HEARLIER_MESSAGE'; fi
exec sleep 1000"#,
    );
    a.open(t, raw_spec(&h.project("p"), &prog));
    a.attach(t);
    // Drain in increments: searching the entire accumulated stream for each
    // frame would make the test quadratic in the size of the transcript.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        a.drain_for(Duration::from_millis(100));
        if a.out
            .get(&t)
            .is_some_and(|buf| buf.ends_with(b"WHEEL_READY"))
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "PTY did not finish drawing"
        );
    }
    a.request(&ClientMsg::TermDetach { terminal: t }).unwrap();
    let mut b = client(&srv);
    b.attach(t);
    let snap = b.output_until(t, "WHEEL_READY");
    assert!(snap.len() < 16384);
    let mut parser = vt100::Parser::new(24, 80, 0);
    parser.process(&snap);
    assert!(parser.screen().alternate_screen());
    assert_eq!(
        parser.screen().mouse_protocol_mode(),
        vt100::MouseProtocolMode::AnyMotion
    );
    assert_eq!(
        parser.screen().mouse_protocol_encoding(),
        vt100::MouseProtocolEncoding::Sgr
    );
    b.input(t, "\x1b[<64;5;3M");
    b.output_until(t, "EARLIER_MESSAGE");
}

#[test]
fn output_before_attach_is_replayed() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut a = client(&srv);
    let t = Uuid::new_v4();
    let prog = h.script("early", "echo early\nexec sleep 1000");
    a.open(t, raw_spec(&h.project("p"), &prog));
    std::thread::sleep(Duration::from_millis(300));
    a.attach(t);
    a.output_until(t, "early");
}

#[test]
fn reattach_after_enable_eviction_preserves_paste_mode_and_input_bytes() {
    for enabled in [true, false] {
        let h = TestHome::new();
        let srv = start(&h, |cfg| cfg.replay_capacity = 64);
        let mut a = client(&srv);
        let t = Uuid::new_v4();
        let input = "\x1b[13;2u\x1b[200~eins äöü\rzwei ß @€\rdrei\x1b[201~\x1b\r\r";
        let prog = h.script("paste-mode", &format!(
            "stty raw -echo\nprintf '\\033[?2004h'\n{}\ni=0; while [ $i -lt 80 ]; do printf 'discarded line %s\\n' \"$i\"; i=$((i+1)); done\nprintf 'REPLAY_READY'\ndd bs=1 count={} 2>/dev/null | od -An -v -tx1\nprintf '\\nINPUT_DONE'\nexec sleep 1000",
            if enabled { "" } else { "printf '\\033[?2004l'" }, input.len(),
        ));
        let pid = ok_pid(&a.open(t, raw_spec(&h.project("p"), &prog)));
        a.attach(t);
        a.output_until(t, "REPLAY_READY");
        a.request(&ClientMsg::TermDetach { terminal: t }).unwrap();
        let mut b = client(&srv);
        b.attach(t);
        let replay = b.output_until(t, "REPLAY_READY");
        let mut parser = vt100::Parser::new(24, 80, 0);
        parser.process(&replay);
        assert_eq!(parser.screen().bracketed_paste(), enabled);
        assert!(!String::from_utf8_lossy(&replay).contains("discarded line 0\n"));
        // Same process, including raw carriage returns and UTF-8 through the real input queue.
        assert!(pid > 1);
        // A state projection can include cursor and mode restoration after the marker.
        b.skip_output(t);
        b.input(t, input);
        let out = b.output_until(t, "INPUT_DONE");
        let hex = String::from_utf8_lossy(&out);
        let actual: Vec<u8> = hex
            .split_whitespace()
            .take_while(|s| *s != "INPUT_DONE")
            .map(|s| u8::from_str_radix(s, 16).expect("od hex byte"))
            .collect();
        assert_eq!(actual, input.as_bytes());
        b.request(&ClientMsg::TermClose { terminal: t }).unwrap();
    }
}

#[test]
fn two_connections_same_terminal() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut a = client(&srv);
    let mut b = client(&srv);
    let t = Uuid::new_v4();
    a.open(t, sh_spec(&h.project("p")));
    a.attach(t);
    b.attach(t);
    a.marker(t, "m1x");
    b.output_until(t, "m1x");
    b.marker(t, "m2x");
    a.output_until(t, "m2x");
}

#[test]
fn resize_follows_last_input() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut a = client(&srv);
    let mut b = client(&srv);
    let t = Uuid::new_v4();
    a.open(t, sh_spec(&h.project("p")));
    a.attach(t);
    b.attach(t);
    a.resize(t, 100, 30);
    b.resize(t, 80, 20);
    b.expect_size(t, 20, 80);
    // Input makes A the owner again, which applies A's size.
    a.expect_size(t, 30, 100);
    // The size is persisted (debounced) so a restore uses it.
    let deadline = Instant::now() + T;
    loop {
        let s = h.state_json();
        if s["terminals"][0]["cols"] == json!(100) && s["terminals"][0]["rows"] == json!(30) {
            break;
        }
        assert!(Instant::now() < deadline, "size not persisted: {s}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn attach_redraw_behavior() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut a = client(&srv);
    let t = Uuid::new_v4();
    let prog = h.script(
        "winch",
        "trap 'echo WINCH' WINCH\necho ready\nwhile :; do sleep 0.05; done",
    );
    a.open(t, raw_spec(&h.project("p"), &prog));
    a.attach(t);
    a.output_until(t, "ready");
    // Let A's own attach nudge (if the trap was set in time) pass, then forget it.
    a.drain_for(Duration::from_millis(400));
    a.skip_output(t);
    let mut b = client(&srv);
    b.attach(t);
    if cfg!(feature = "ghostty-vt") {
        b.output_until(t, "ready");
        assert!(a
            .try_output_until(t, b"WINCH", Duration::from_millis(500))
            .is_none());
        return;
    }
    assert!(
        a.try_output_until(t, b"WINCH", Duration::from_secs(2))
            .is_some(),
        "no WINCH after the second attach: {:?}",
        a.summary()
    );
}

#[test]
fn close_ends_everywhere_with_exit_event() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut a = client(&srv);
    let mut b = client(&srv);
    let t = Uuid::new_v4();
    let pid = ok_pid(&a.open(t, sh_spec(&h.project("p"))));
    a.attach(t);
    b.attach(t);
    assert_eq!(h.state_ids(), vec![t]);
    b.request(&ClientMsg::TermClose { terminal: t }).unwrap();
    for c in [&mut a, &mut b] {
        exit_of(c, t);
        c.terminals_where(|l| l.iter().all(|i| i.terminal != t));
    }
    assert!(h.state_ids().is_empty());
    assert!(wait_dead(pid, T));
}

#[test]
fn close_kills_foreground_job_group() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut a = client(&srv);
    let t = Uuid::new_v4();
    a.open(
        t,
        raw_spec(&h.project("p"), std::path::Path::new("/bin/sh")),
    );
    a.attach(t);
    a.marker(t, "ready");
    a.input(t, "sh -c 'echo PI\"\"D=$$; exec sleep 1000'\n");
    a.output_until(t, "PID=");
    let line = a.output_until(t, "\n");
    let job: i32 = String::from_utf8_lossy(&line).trim().parse().expect("pid");
    let _reaper = PidReaper(vec![job]);
    a.request(&ClientMsg::TermClose { terminal: t }).unwrap();
    assert!(
        wait_dead(job, Duration::from_secs(3)),
        "foreground job survived"
    );
    exit_of(&mut a, t);
}

/// The shell dies on SIGHUP but its foreground job ignores it: that group is SIGKILLed
/// after the grace period even though its leader is gone.
#[test]
fn close_escalates_per_group() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut a = client(&srv);
    let t = Uuid::new_v4();
    a.open(
        t,
        raw_spec(&h.project("p"), std::path::Path::new("/bin/sh")),
    );
    a.attach(t);
    a.marker(t, "ready");
    a.input(
        t,
        "sh -c 'trap \"\" HUP; echo PI\"\"D=$$; exec sleep 1000'\n",
    );
    a.output_until(t, "PID=");
    let line = a.output_until(t, "\n");
    let job: i32 = String::from_utf8_lossy(&line).trim().parse().expect("pid");
    let _reaper = PidReaper(vec![job]);
    a.request(&ClientMsg::TermClose { terminal: t }).unwrap();
    assert!(
        wait_dead(job, Duration::from_secs(3)),
        "HUP-ignoring job survived"
    );
    exit_of(&mut a, t);
}

#[test]
fn close_escalates_to_sigkill() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut a = client(&srv);
    let t = Uuid::new_v4();
    let prog = h.script(
        "stubborn",
        "trap '' HUP TERM\necho ready\nwhile :; do sleep 1; done",
    );
    let pid = ok_pid(&a.open(t, raw_spec(&h.project("p"), &prog)));
    let _reaper = PidReaper(vec![pid]);
    a.attach(t);
    a.output_until(t, "ready");
    let t0 = Instant::now();
    a.request(&ClientMsg::TermClose { terminal: t }).unwrap();
    exit_of(&mut a, t);
    assert!(t0.elapsed() < Duration::from_millis(300) + Duration::from_secs(2));
    assert!(wait_dead(pid, T));
}

#[test]
fn process_exit_broadcasts_and_stays_listed() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut watcher = client(&srv);
    let mut a = client(&srv);
    let t = Uuid::new_v4();
    let prog = h.script("seven", "exit 7");
    a.open(t, raw_spec(&h.project("p"), &prog));
    assert_eq!(exit_of(&mut watcher, t), 7);
    let list =
        watcher.terminals_where(|l| l.iter().any(|i| i.terminal == t && i.exit_code.is_some()));
    assert_eq!(
        list.iter().find(|i| i.terminal == t).unwrap().exit_code,
        Some(7)
    );
    assert_eq!(h.state_ids(), vec![t]);
    // The state file stops naming the ended process at once: its pid may be reused.
    let deadline = Instant::now() + T;
    while h.state_json()["terminals"][0]["leader"] != json!(null) {
        assert!(
            Instant::now() < deadline,
            "leader still persisted: {}",
            h.state_json()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // Input to an exited Terminal is refused.
    let err = a
        .request(&ClientMsg::TermInput {
            handled_completion_id: None,
            terminal: t,
            data: "x".into(),
        })
        .unwrap_err();
    assert_eq!(err, "terminal has exited");
    // Closing it removes it without signalling anything.
    a.request(&ClientMsg::TermClose { terminal: t }).unwrap();
    watcher.terminals_where(|l| l.is_empty());
    assert!(h.state_ids().is_empty());
}

/// Attach to an exited Terminal: reply, replay, then `term.exit`, in that order.
#[test]
fn attach_exited_sends_exit_after_replay() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut a = client(&srv);
    let t = Uuid::new_v4();
    let prog = h.script("seven", "echo bye\nexit 7");
    a.open(t, raw_spec(&h.project("p"), &prog));
    exit_of(&mut a, t);

    let mut b = client(&srv);
    let id = b.request_id();
    b.send(&ClientMsg::TermAttach { terminal: t }, Some(id));
    assert_eq!(
        b.wait_res(id).unwrap(),
        json!({"exitCode": 7, "cols": 80, "rows": 24})
    );
    b.output_until(t, "bye");
    assert_eq!(exit_of(&mut b, t), 7);
    let res = b
        .log
        .iter()
        .position(|e| matches!(e, Ev::Msg(ServerMsg::Res(r)) if r.id == id))
        .unwrap();
    let first_out = b
        .log
        .iter()
        .position(|e| matches!(e, Ev::Out(x, _) if *x == t))
        .unwrap();
    let exit = exit_index(&b, t);
    assert!(res < first_out && first_out < exit, "{:?}", b.summary());
}

/// `term.exit` follows everything the process wrote before exiting; no output after it.
#[test]
fn exit_follows_final_burst() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut a = client(&srv);
    let t = Uuid::new_v4();
    let prog = h.script(
        "burst",
        "read go\ni=0\nwhile [ $i -lt 2000 ]; do echo 0123456789012345678901234567890123456789; i=$((i+1)); done\necho EN\"\"D\nexit 4",
    );
    a.open(t, raw_spec(&h.project("p"), &prog));
    // Attached before it prints: everything must arrive live, ahead of `term.exit`.
    a.attach(t);
    a.input(t, "go\n");
    assert_eq!(exit_of(&mut a, t), 4);
    let exit = exit_index(&a, t);
    let before: Vec<u8> = a.log[..exit]
        .iter()
        .filter_map(|e| match e {
            Ev::Out(x, d) if *x == t => Some(d.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    assert!(
        find(&before, b"END").is_some(),
        "final output missing before term.exit"
    );
    a.drain_for(Duration::from_millis(300));
    assert!(
        !a.log[exit..]
            .iter()
            .any(|e| matches!(e, Ev::Out(x, _) if *x == t)),
        "output after term.exit"
    );
}

/// `term.exit` waits for the output of a descendant that outlives the leader. Linux only:
/// BSD kernels revoke the terminal from the session when its leader exits, so there a
/// descendant cannot write after the leader is gone.
#[cfg(target_os = "linux")]
#[test]
fn exit_follows_all_output() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut a = client(&srv);
    let t = Uuid::new_v4();
    // Ignored before the fork, so the subshell survives the hangup the leader's exit sends
    // to its process group.
    let prog = h.script("late", "trap '' HUP\n(sleep 0.3; echo LATE) &\nexit 3");
    a.open(t, raw_spec(&h.project("p"), &prog));
    a.attach(t);
    assert_eq!(exit_of(&mut a, t), 3);
    let exit = exit_index(&a, t);
    assert!(
        a.out.get(&t).is_some_and(|o| find(o, b"LATE").is_some()),
        "{:?}",
        a.summary()
    );
    a.drain_for(Duration::from_millis(300));
    assert!(
        !a.log[exit..]
            .iter()
            .any(|e| matches!(e, Ev::Out(x, _) if *x == t)),
        "output after term.exit: {:?}",
        a.summary()
    );
}

#[test]
fn connection_drop_ends_nothing() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut a = client(&srv);
    let t = Uuid::new_v4();
    let pid = ok_pid(&a.open(t, sh_spec(&h.project("p"))));
    a.attach(t);
    a.marker(t, "one");
    a.shutdown();
    drop(a);
    let mut c = Client::connect(&srv.socket);
    let (_, list) = c.hello(range(1, 1));
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].terminal, t);
    assert_eq!(list[0].pid, Some(pid as u32));
    c.attach(t);
    c.marker(t, "two");
}

#[test]
fn terminals_list_broadcast_on_change() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut a = client(&srv);
    let mut b = client(&srv);
    let t = Uuid::new_v4();
    b.open(t, sh_spec(&h.project("p")));
    a.terminals_where(|l| l.iter().any(|i| i.terminal == t));
    let mut meta = Map::new();
    meta.insert("title".into(), json!("x"));
    b.request(&ClientMsg::TermUpdate {
        terminal: t,
        session_id: Some("s1".into()),
        meta: Some(meta),
    })
    .unwrap();
    let l = a.terminals_where(|l| l.iter().any(|i| i.meta.get("title") == Some(&json!("x"))));
    assert_eq!(l[0].spec.session_id.as_deref(), Some("s1"));
    assert_eq!(
        h.state_json()["terminals"][0]["spec"]["sessionId"],
        json!("s1")
    );
    // A null deletes the key.
    let mut meta = Map::new();
    meta.insert("title".into(), json!(null));
    b.request(&ClientMsg::TermUpdate {
        terminal: t,
        session_id: None,
        meta: Some(meta),
    })
    .unwrap();
    a.terminals_where(|l| l.iter().any(|i| i.terminal == t && i.meta.is_empty()));
    b.request(&ClientMsg::TermClose { terminal: t }).unwrap();
    a.terminals_where(|l| l.is_empty());
}

#[test]
fn open_duplicate_uuid_rejected() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut a = client(&srv);
    let t = Uuid::new_v4();
    a.open(t, sh_spec(&h.project("p")));
    let err = a
        .request(&open_msg(t, sh_spec(&h.project("p"))))
        .unwrap_err();
    assert!(err.contains("already exists"), "{err}");
}

#[test]
fn open_missing_cwd_rejected() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut a = client(&srv);
    let err = a
        .request(&open_msg(
            Uuid::new_v4(),
            sh_spec(std::path::Path::new("/nonexistent")),
        ))
        .unwrap_err();
    assert!(err.contains("does not exist"), "{err}");
    let mut b = Client::connect(&srv.socket);
    assert!(b.hello(range(1, 1)).1.is_empty());
    assert!(!h.paths().state.exists() || h.state_ids().is_empty());
}

/// A directory where the state file's temp file goes: every save fails, also as root.
fn block_state_saves(h: &TestHome) -> std::path::PathBuf {
    let tmp = h.paths().state.with_file_name("terminals.json.tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    tmp
}

/// A raw Terminal that ignores SIGHUP, then writes its pid to the returned file.
fn stubborn(h: &TestHome) -> (xshell_core::LaunchSpec, std::path::PathBuf) {
    let pidf = h.root().join("stubborn.pid");
    let prog = h.script(
        "stubborn",
        &format!("trap '' HUP; echo $$ > {}; exec sleep 100", pidf.display()),
    );
    (raw_spec(&h.project("p"), &prog), pidf)
}

/// Holds the end of a refused open until the stubborn process has set its trap.
fn pid_written(f: &std::path::Path) -> xshelld::server::TestHook {
    let f = f.to_path_buf();
    xshelld::server::TestHook(std::sync::Arc::new(move |_, p| {
        if p == xshelld::server::TestPoint::RefusedOpen {
            read_pid(&f);
        }
        false
    }))
}

fn read_pid(f: &std::path::Path) -> i32 {
    let t0 = Instant::now();
    loop {
        if let Some(p) = std::fs::read_to_string(f)
            .ok()
            .and_then(|s| s.trim().parse().ok())
        {
            return p;
        }
        assert!(t0.elapsed() < T, "no pid file");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn refused_open_waits_until_the_process_is_gone() {
    let h = TestHome::new();
    let (spec, pidf) = stubborn(&h);
    let srv = start(&h, |c| {
        c.kill_grace = Duration::from_millis(500);
        c.test_hook = Some(pid_written(&pidf));
    });
    let mut a = client(&srv);
    block_state_saves(&h);
    let t0 = Instant::now();
    let err = a.request(&open_msg(Uuid::new_v4(), spec)).unwrap_err();
    let pid = read_pid(&pidf);
    let _reap = PidReaper(vec![pid]);
    assert!(err.starts_with("cannot save"), "{err}");
    // SIGHUP is ignored: the refusal comes only after the SIGKILL ended it.
    assert!(t0.elapsed() >= Duration::from_millis(500));
    assert!(!alive(pid));
}

#[test]
fn refused_open_is_indeterminate_when_the_end_is_not_confirmed() {
    let h = TestHome::new();
    let (spec, pidf) = stubborn(&h);
    let srv = start(&h, |c| {
        c.kill_grace = Duration::from_secs(5);
        c.refused_open_wait = Some(Duration::from_millis(300));
        c.test_hook = Some(pid_written(&pidf));
    });
    let mut a = client(&srv);
    block_state_saves(&h);
    let t = Uuid::new_v4();
    let err = a.request(&open_msg(t, spec)).unwrap_err();
    let pid = read_pid(&pidf);
    let _reap = PidReaper(vec![pid]);
    assert!(
        err.starts_with(xshell_protocol::OPEN_INDETERMINATE),
        "{err}"
    );
    assert!(alive(pid));
    // Still never listed, and the SIGKILL still follows.
    let mut b = Client::connect(&srv.socket);
    assert!(b.hello(range(1, 1)).1.is_empty());
    assert!(wait_dead(pid, Duration::from_secs(10)));
}

/// The process started but its input thread did not: the refusal waits for its end.
#[test]
fn open_with_failed_threads_waits_until_the_process_is_gone() {
    let h = TestHome::new();
    let (spec, pidf) = stubborn(&h);
    let f = pidf.clone();
    let srv = start(&h, move |c| {
        c.kill_grace = Duration::from_millis(500);
        c.test_hook = Some(xshelld::server::TestHook(std::sync::Arc::new(
            move |_, p| {
                // Fail the input thread once the process has set its trap.
                p == xshelld::server::TestPoint::StartInput && {
                    read_pid(&f);
                    true
                }
            },
        )));
    });
    let mut a = client(&srv);
    let t0 = Instant::now();
    let err = a.request(&open_msg(Uuid::new_v4(), spec)).unwrap_err();
    let pid = read_pid(&pidf);
    let _reap = PidReaper(vec![pid]);
    assert!(err.starts_with("failed to start terminal threads"), "{err}");
    assert!(t0.elapsed() >= Duration::from_millis(500));
    assert!(!alive(pid));
    let mut b = Client::connect(&srv.socket);
    assert!(b.hello(range(1, 1)).1.is_empty());
}

#[test]
fn open_refused_when_state_cannot_be_saved() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut a = client(&srv);
    let tmp = block_state_saves(&h);
    let t = Uuid::new_v4();
    let err = a
        .request(&open_msg(t, sh_spec(&h.project("p"))))
        .unwrap_err();
    assert!(err.contains("cannot save"), "{err}");
    let mut b = Client::connect(&srv.socket);
    assert!(b.hello(range(1, 1)).1.is_empty());
    assert!(!h.state_ids().contains(&t));
    // Once the state can be written again, the same UUID opens.
    std::fs::remove_dir(&tmp).unwrap();
    a.open(t, sh_spec(&h.project("p")));
    assert_eq!(h.state_ids(), vec![t]);
    a.request(&ClientMsg::TermClose { terminal: t }).unwrap();
}

fn yes_terminal(h: &TestHome, b: &mut Client) -> Uuid {
    let t = Uuid::new_v4();
    let prog = h.script("yes", "exec yes xshell");
    b.open(t, raw_spec(&h.project("p"), &prog));
    t
}

#[test]
fn stalled_connection_does_not_block_others() {
    let h = TestHome::new();
    let srv = start(&h, |c| {
        c.conn_output_cap = 64 * 1024;
        c.replay_capacity = 32 * 1024;
        c.write_stall_timeout = Duration::from_secs(30);
    });
    let mut b = client(&srv);
    b.quiet = true;
    let t = yes_terminal(&h, &mut b);
    let mut a = RawClient::connect(&srv.socket);
    a.hello();
    a.attach(t);
    b.attach(t);
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(2) {
        b.output_until(t, "xshell\r\n");
        b.drain_for(Duration::from_millis(50));
    }
    let c0 = Instant::now();
    get_home(&mut b);
    assert!(c0.elapsed() < Duration::from_secs(1));
    // After the initial attach, A must receive a fresh state cut (legacy:
    // overflow notice) or a confirmed EOF if it was dropped.
    let mut attached = false;
    let deadline = Instant::now() + T;
    let (mut seen, mut disconnected) = (false, false);
    let mut tail: Vec<u8> = Vec::new();
    // Hard stop at the deadline: continuous output must not keep this loop alive.
    while !seen && !disconnected && Instant::now() < deadline {
        let left = deadline.saturating_duration_since(Instant::now());
        match a.read(left) {
            Got::Frame(Frame::Output { data, .. }) => {
                tail.extend_from_slice(&data);
                if cfg!(feature = "ghostty-vt") {
                    if data.starts_with(b"\x1bc") {
                        seen = attached && find(&data, b"xshell").is_some();
                        attached = true;
                    }
                } else {
                    seen = find(&tail, OVERFLOW_NOTICE).is_some();
                }
                let keep = tail.len().saturating_sub(OVERFLOW_NOTICE.len());
                tail.drain(..keep);
            }
            Got::Frame(_) => {}
            Got::Eof => disconnected = true,
            Got::Timeout => break,
        }
    }
    assert!(
        seen || disconnected,
        "the stalled reader got neither the overflow notice nor a disconnect"
    );
    b.request(&ClientMsg::TermClose { terminal: t }).unwrap();
    exit_of(&mut b, t);
}

#[test]
fn stalled_connection_is_dropped() {
    let h = TestHome::new();
    let srv = start(&h, |c| {
        c.write_stall_timeout = Duration::from_millis(500);
        c.conn_output_cap = 64 * 1024;
        c.replay_capacity = 32 * 1024;
    });
    let mut b = client(&srv);
    b.quiet = true;
    let t = yes_terminal(&h, &mut b);
    let mut a = RawClient::connect(&srv.socket);
    a.hello();
    a.attach(t);
    b.attach(t);
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(3) {
        b.output_until(t, "xshell\r\n");
        b.drain_for(Duration::from_millis(50));
    }
    let (eof, _) = a.drain_until_eof(T, b"");
    assert!(eof, "stalled connection was not dropped");
    get_home(&mut b);
    b.request(&ClientMsg::TermClose { terminal: t }).unwrap();
    exit_of(&mut b, t);
}

/// A peer that never reads and keeps sending requests is disconnected once its replies
/// exceed the total cap; others are unaffected.
#[test]
fn control_flood_disconnects_peer() {
    let h = TestHome::new();
    let srv = start(&h, |c| {
        c.conn_total_cap = 256 * 1024;
        c.write_stall_timeout = Duration::from_secs(30);
    });
    let mut a = RawClient::connect(&srv.socket);
    a.hello();
    let req = xshell_protocol::msg::encode_msg(
        &ClientMsg::Call {
            method: "get_home_dir".into(),
            params: json!({}),
        },
        Some(1),
    )
    .unwrap();
    // Write until the Daemon hangs up. A watchdog cuts the socket so a bug fails the test
    // instead of hanging it.
    use std::io::Write;
    let watchdog = a.sock.try_clone().unwrap();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done2 = done.clone();
    std::thread::spawn(move || {
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(20) {
            if done2.load(std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = watchdog.shutdown(std::net::Shutdown::Both);
    });
    let t0 = Instant::now();
    let mut cut = false;
    while t0.elapsed() < Duration::from_secs(20) {
        if a.sock.write_all(&req).is_err() {
            cut = t0.elapsed() < Duration::from_secs(19);
            break;
        }
    }
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(cut, "flooding peer was never disconnected");
    let (eof, _) = a.drain_until_eof(T, b"");
    assert!(eof);
    let mut b = client(&srv);
    get_home(&mut b);
}

/// One Terminal's metadata, or the whole list, over budget is refused before anything
/// changes, so a `terminals` list can never grow past the frame limit.
#[test]
fn terminal_list_budget_enforced() {
    let h = TestHome::new();
    let srv = start(&h, |c| {
        // Every entry also reserves room for the fields the Daemon fills in later.
        let r = xshelld::server::OPTIONAL_FIELDS_BYTES;
        c.max_terminal_bytes = 2000 + r;
        c.max_list_bytes = 3000 + 2 * r;
    });
    let mut a = client(&srv);
    let open_with = |a: &mut Client, title_len: usize| {
        let t = Uuid::new_v4();
        let mut meta = Map::new();
        meta.insert("title".into(), json!("x".repeat(title_len)));
        let r = a.request(&ClientMsg::TermOpen {
            spec: xshell_protocol::msg::OpenSpec {
                terminal: t,
                launch: sh_spec(&h.project("p")),
                cols: 80,
                rows: 24,
                meta,
                first_message: None,
                adopt_existing: false,
            },
        });
        (t, r)
    };
    let (_, r) = open_with(&mut a, 2500);
    let e = r.unwrap_err();
    assert!(e.contains("terminal metadata too large"), "{e}");
    let (t1, r) = open_with(&mut a, 1200);
    r.unwrap();
    let (_, r) = open_with(&mut a, 1200);
    let e = r.unwrap_err();
    assert!(e.contains("terminal list too large"), "{e}");
    let (t2, r) = open_with(&mut a, 0);
    r.unwrap();
    let mut meta = Map::new();
    meta.insert("title".into(), json!("y".repeat(1200)));
    let e = a
        .request(&ClientMsg::TermUpdate {
            terminal: t2,
            session_id: Some("s".into()),
            meta: Some(meta),
        })
        .unwrap_err();
    assert!(e.contains("terminal list too large"), "{e}");
    // Nothing changed: two Terminals, t2 without the rejected update.
    let mut b = Client::connect(&srv.socket);
    let (_, list) = b.hello(range(1, 1));
    let mut ids: Vec<Uuid> = list.iter().map(|i| i.terminal).collect();
    ids.sort();
    let mut want = vec![t1, t2];
    want.sort();
    assert_eq!(ids, want);
    let e2 = list.iter().find(|i| i.terminal == t2).unwrap();
    assert_eq!(e2.meta.get("title"), Some(&json!("")));
    assert_eq!(e2.spec.session_id, None);
}

/// A connection that resized a Terminal without attaching is forgotten by its size arbiter
/// when it disconnects.
#[test]
fn disconnect_forgets_size_without_attach() {
    let h = TestHome::new();
    let srv = start(&h, |_| {});
    let mut a = client(&srv);
    let t = Uuid::new_v4();
    a.open(t, sh_spec(&h.project("p")));
    for _ in 0..3 {
        let mut r = client(&srv);
        r.resize(t, 100, 30);
        r.input(t, "");
        r.shutdown();
    }
    let deadline = Instant::now() + T;
    while srv.size_tracked() != 0 {
        assert!(
            Instant::now() < deadline,
            "{} size entries left",
            srv.size_tracked()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}
