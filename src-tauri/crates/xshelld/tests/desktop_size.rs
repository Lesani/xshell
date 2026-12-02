#![cfg(unix)]
//! `term.size` for Desktops (capability `term.size.desktop`, Lesani/xshell#128) and a
//! Desktop's claim of the size with an unchanged `term.resize` (Lesani/xshell#127), against an
//! in-process server.
//!
//! The agent prints `size <rows> <cols>` on every SIGWINCH, so a test sees each PTY resize.

mod common;

use common::*;
use serde_json::json;
use std::fs;
use std::time::Duration;
use uuid::Uuid;
use xshell_protocol::cap::{TERM_REPLY, TERM_SIZE_DESKTOP};
use xshell_protocol::msg::{ClientMsg, ServerMsg};
use xshelld::server::{Config, Role, ServerHandle};

const SID: &str = "11111111-2222-3333-4444-666666666666";

const WINCH: &str = "trap 'echo \"size $(stty size)\"' WINCH\necho ready\n\
                     while :; do sleep 0.05; done\n";

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

struct Env {
    srv: ServerHandle,
    _h: TestHome,
    t: Uuid,
    _reaper: FakeReaper,
}

/// A Terminal opened (by a throwaway Desktop connection) running the SIGWINCH reporter.
fn env_with(tweak: impl FnOnce(&mut Config)) -> Env {
    let h = TestHome::new();
    let cwd = h.project("app");
    fs::write(cwd.join("agent.sh"), WINCH).unwrap();
    make_jsonl(&h, &cwd, SID);
    let fake = Fake::in_dir(&cwd);
    let srv = start(&h, tweak);
    let mut opener = Client::in_process(&srv, Role::Desktop);
    let t = Uuid::new_v4();
    opener.open(t, claude_spec(&cwd, Some(SID)));
    Env {
        srv,
        _h: h,
        t,
        _reaper: FakeReaper(fake.pids_log.clone()),
    }
}

impl Env {
    /// A Desktop connection; `sizes`: its hello lists `term.size.desktop`.
    fn desktop(&self, sizes: bool) -> Client {
        let caps: &[&str] = if sizes { &[TERM_SIZE_DESKTOP] } else { &[] };
        Client::in_process_offering(&self.srv, Role::Desktop, T, caps)
    }

    /// A Desktop sized at `cols`×`rows` and attached, after the agent runs.
    fn watching(&self, sizes: bool, cols: u16, rows: u16) -> Client {
        let mut d = self.desktop(sizes);
        d.resize(self.t, cols, rows);
        d.attach(self.t);
        d.output_until(self.t, "ready");
        d.drain_for(ms(300));
        d.skip_output(self.t);
        d
    }
}

fn sizes(c: &Client, t: Uuid) -> Vec<(u16, u16)> {
    c.log
        .iter()
        .filter_map(|e| match e {
            Ev::Msg(ServerMsg::TermSize {
                terminal,
                cols,
                rows,
            }) if *terminal == t => Some((*cols, *rows)),
            _ => None,
        })
        .collect()
}

fn expect_term_size(c: &mut Client, t: Uuid, cols: u16, rows: u16) {
    c.expect_msg(
        &format!("term.size {cols}x{rows}"),
        |m| matches!(m, ServerMsg::TermSize { terminal, cols: c, rows: r } if *terminal == t && *c == cols && *r == rows),
    );
}

fn no_size_line_after(c: &mut Client, t: Uuid, d: Duration) {
    c.skip_output(t);
    assert!(
        c.try_output_until(t, b"size ", d).is_none(),
        "the PTY was resized: {:?}",
        c.summary().iter().rev().take(5).collect::<Vec<_>>()
    );
}

#[test]
fn daemon_offers_term_size_desktop() {
    let e = env_with(|_| {});
    let mut c = Client::connect(&e.srv.socket);
    let (hello, _) = c.hello(range(1, 1));
    assert!(hello.capabilities.iter().any(|c| c == TERM_SIZE_DESKTOP));
}

/// The attach `res` gives a Desktop the size at attach; an opted-in Desktop is then told of
/// every change another connection makes, and of its own.
#[test]
fn opted_in_desktop_is_told_every_size_change() {
    let e = env_with(|_| {});
    let mut a = e.watching(true, 100, 30);
    let mut b = e.desktop(true);
    assert_eq!(
        b.attach(e.t),
        json!({ "exitCode": null, "cols": 100, "rows": 30 })
    );
    b.resize(e.t, 80, 20);
    a.output_until(e.t, "size 20 80");
    expect_term_size(&mut a, e.t, 80, 20);
    expect_term_size(&mut b, e.t, 80, 20);
    a.input(e.t, "\r");
    a.output_until(e.t, "size 30 100");
    expect_term_size(&mut a, e.t, 100, 30);
    expect_term_size(&mut b, e.t, 100, 30);
}

/// A Desktop whose hello does not list the capability (an older Desktop) gets no notices.
#[test]
fn desktop_without_capability_gets_no_term_size() {
    let e = env_with(|_| {});
    let mut a = e.watching(false, 100, 30);
    let mut b = e.watching(true, 100, 30);
    b.resize(e.t, 80, 20);
    a.output_until(e.t, "size 20 80");
    expect_term_size(&mut b, e.t, 80, 20);
    a.drain_for(ms(300));
    assert!(sizes(&a, e.t).is_empty(), "{:?}", sizes(&a, e.t));
}

/// A Daemon that does not offer it (hidden here, as an older Daemon) sends none even to a
/// Desktop that asks.
#[test]
fn daemon_without_capability_sends_no_term_size() {
    let e = env_with(|c| c.hide_capabilities.push(TERM_SIZE_DESKTOP.into()));
    let mut a = e.watching(true, 100, 30);
    let _b = e.watching(true, 80, 20);
    a.output_until(e.t, "size 20 80");
    a.drain_for(ms(300));
    assert!(sizes(&a, e.t).is_empty(), "{:?}", sizes(&a, e.t));
}

/// #127: a Desktop's `term.resize` with the size it already sent claims the size back from the
/// Desktop that took it since, without typing; repeating it changes nothing.
#[test]
fn unchanged_resize_claims_the_size() {
    let e = env_with(|_| {});
    let mut a = e.watching(true, 100, 30);
    let mut b = e.watching(true, 80, 20);
    a.output_until(e.t, "size 20 80");
    // A claims with its unchanged size.
    a.resize(e.t, 100, 30);
    a.output_until(e.t, "size 30 100");
    expect_term_size(&mut b, e.t, 100, 30);
    // Again: it already holds it, so nothing happens.
    a.drain_for(ms(200));
    a.resize(e.t, 100, 30);
    no_size_line_after(&mut a, e.t, ms(600));
    // B claims back with its unchanged size.
    b.resize(e.t, 80, 20);
    a.output_until(e.t, "size 20 80");
    expect_term_size(&mut b, e.t, 80, 20);
}

/// Review of #127: an emulator's own answer (`term.reply`) reaches the program but never takes
/// the size from the Desktop that holds it; the same bytes as `term.input` would.
#[test]
fn reply_reaches_the_program_without_taking_the_size() {
    let e = env_with(|_| {});
    let mut a = e.watching(true, 100, 30);
    let mut b = e.watching(true, 100, 30);
    b.resize(e.t, 80, 20);
    a.output_until(e.t, "size 20 80");
    a.resize(e.t, 100, 30);
    a.output_until(e.t, "size 30 100");
    a.drain_for(ms(300));
    for _ in 0..5 {
        b.send(
            &ClientMsg::TermReply {
                terminal: e.t,
                data: "\u{1b}[1;1R".into(),
            },
            None,
        );
    }
    no_size_line_after(&mut a, e.t, ms(800));
    // Typing does take it.
    b.input(e.t, "\r");
    a.output_until(e.t, "size 20 80");
}

/// A Daemon that does not offer `term.reply` refuses it (per message), writing nothing.
#[test]
fn reply_is_refused_where_not_offered() {
    let e = env_with(|c| c.hide_capabilities.push(TERM_REPLY.into()));
    let mut a = e.watching(true, 100, 30);
    let id = a.request_id();
    a.send(
        &ClientMsg::TermReply {
            terminal: e.t,
            data: "x".into(),
        },
        Some(id),
    );
    assert!(a.wait_res(id).is_err());
}

/// A `term.reply` never takes the size, whatever its bytes (text with it included).
#[test]
fn reply_never_takes_the_size_even_mixed_with_text() {
    let e = env_with(|_| {});
    let mut a = e.watching(true, 100, 30);
    let mut b = e.watching(true, 100, 30);
    b.resize(e.t, 80, 20);
    a.output_until(e.t, "size 20 80");
    a.resize(e.t, 100, 30);
    a.output_until(e.t, "size 30 100");
    b.send(
        &ClientMsg::TermReply {
            terminal: e.t,
            data: "\u{1b}[1;1Rx\r".into(),
        },
        None,
    );
    no_size_line_after(&mut a, e.t, ms(800));
}
