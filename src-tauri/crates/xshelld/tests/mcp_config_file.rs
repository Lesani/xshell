#![cfg(unix)]
//! The per-Terminal MCP configuration of a Claude Code launch through `cmd.exe` or
//! PowerShell (the usual Windows launch): written user-only before the agent starts, named on
//! its command line by path, removed when the Terminal closes and swept when a Daemon starts.
//! Here the wrapping "shell" is a script that records its argv (the planner's forms are the
//! same on every platform; Windows runs them natively).

mod common;

use common::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_core::launch::LaunchSpec;
use xshell_protocol::msg::ClientMsg;
use xshelld::server::Role;

fn mcp_dir(h: &TestHome) -> PathBuf {
    h.home().join(".xshell").join("daemon").join("mcp")
}

fn wait_for(what: &str, within: Duration, ok: impl Fn() -> bool) {
    let end = Instant::now() + within;
    while !ok() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A Claude Code launch "through" `shell_id` whose shell is `program`.
fn wrapped(cwd: &Path, shell_id: &str, program: &Path) -> LaunchSpec {
    LaunchSpec {
        agent: Some("claude".into()),
        cwd: cwd.to_string_lossy().into_owned(),
        shell_id: Some(shell_id.into()),
        shell_command: Some(program.to_string_lossy().into_owned()),
        ..Default::default()
    }
}

#[test]
fn the_file_is_written_before_the_launch_and_removed_at_close() {
    let h = TestHome::new();
    let cwd = h.project("app");
    let argv = h.root().join("argv.txt");
    // The "cmd.exe": records its arguments and whether the file was there when it started.
    let shell = h.script(
        "fake-cmd",
        &format!(
            "printf '%s\\n' \"$@\" > {argv}.tmp\n\
             for a in \"$@\"; do case \"$a\" in --mcp-config=*) f=${{a#--mcp-config=}}; \
             [ -f \"$f\" ] && echo present >> {argv}.tmp;; esac; done\n\
             mv {argv}.tmp {argv}\nexec sleep 60",
            argv = argv.display()
        ),
    );
    let srv = start(&h, |_| {});
    let mut desk = Client::in_process(&srv, Role::Desktop);
    let t = Uuid::new_v4();
    desk.request(&open_msg(t, wrapped(&cwd, "cmd", &shell)))
        .unwrap();
    let file = mcp_dir(&h).join(format!("{t}.json"));
    wait_for("the launch", Duration::from_secs(10), || argv.exists());
    let args: Vec<String> = fs::read_to_string(&argv)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let word = format!("--mcp-config={}", file.display());
    assert!(args.contains(&word), "{args:?}");
    assert_eq!(args.last().map(String::as_str), Some("present"), "{args:?}");
    // User-only, and the server definition the inline form would carry.
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&file), 0o600);
    assert_eq!(mode(&mcp_dir(&h)), 0o700);
    let v: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    let server = &v["mcpServers"]["xshell"];
    assert_eq!(server["command"], bin());
    assert_eq!(
        server["args"],
        serde_json::json!([
            "mcp",
            "--terminal-only",
            "--socket",
            h.paths().socket.to_string_lossy()
        ])
    );
    // Closed while it runs: the file goes.
    desk.request(&ClientMsg::TermClose { terminal: t }).unwrap();
    wait_for("the file's removal", Duration::from_secs(10), || {
        !file.exists()
    });

    // A launch through PowerShell that ends at once, closed after it exited: removed too.
    let t = Uuid::new_v4();
    let quick = h.script("fake-pwsh", "exit 3");
    desk.request(&open_msg(t, wrapped(&cwd, "powershell", &quick)))
        .unwrap();
    let file = mcp_dir(&h).join(format!("{t}.json"));
    assert!(file.exists());
    desk.terminals_where(|l| l.iter().any(|i| i.terminal == t && i.exit_code.is_some()));
    assert!(file.exists(), "kept while the Terminal is listed");
    desk.request(&ClientMsg::TermClose { terminal: t }).unwrap();
    assert!(!file.exists());
    drop(desk);
    srv.shutdown();
}

/// A direct launch (Linux, or Windows with a resolved executable) writes no file.
#[test]
fn a_direct_launch_writes_no_file() {
    let h = TestHome::new();
    let cwd = h.project("app");
    let fake = Fake::in_dir(&cwd);
    let _reaper = FakeReaper(fake.pids_log.clone());
    let srv = start(&h, |_| {});
    let mut desk = Client::in_process(&srv, Role::Desktop);
    desk.request(&open_msg(Uuid::new_v4(), claude_spec(&cwd, None)))
        .unwrap();
    fake.wait_launches(1);
    assert!(fs::read_dir(mcp_dir(&h)).map_or(true, |mut d| d.next().is_none()));
    drop(desk);
    srv.shutdown();
}

/// What a Daemon that ended without closing its Terminals left is removed at the next start.
#[test]
fn leftovers_are_swept_at_start() {
    let h = TestHome::new();
    let dir = mcp_dir(&h);
    fs::create_dir_all(&dir).unwrap();
    let stale = dir.join(format!("{}.json", Uuid::new_v4()));
    fs::write(&stale, "{}").unwrap();
    let srv = start(&h, |_| {});
    assert!(!stale.exists());
    srv.shutdown();
}
