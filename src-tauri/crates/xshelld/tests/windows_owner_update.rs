#![cfg(windows)]
//! Owner updates on Windows (Lesani/xshell#137, slice 5), over real named pipes: a
//! GUI-bound Daemon started with `--owner-updates` offers `daemon.update-machine` instead of
//! staging, and hands an update only to the connection whose pipe client process is the
//! Desktop that started it (`GuiBound::parent_pid`). The SSH bridge (`xshelld connect`, a
//! child process) never receives it. A staged installer waits in
//! `%USERPROFILE%\.xshell\server\desktop-staged\<version>\` until the owner read it.
//!
//! The protocol rules themselves (refusals, operation binding, timeouts, outcome mapping)
//! are covered in process by `owner_update.rs` on Unix and by the module's unit tests.

#[path = "common/get_stub.rs"]
#[allow(dead_code)]
mod get_stub;
mod win;

use base64::Engine;
use get_stub::closed_get_url;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::process::Stdio;
use std::time::Duration;
use uuid::Uuid;
use win::*;
use xshell_protocol::cap::{
    DAEMON_DESKTOP_OWNED, DAEMON_STAGE, DAEMON_UPDATE_CHANNEL, DAEMON_UPDATE_LATEST,
    DAEMON_UPDATE_MACHINE, DAEMON_UPGRADE_SELECTED,
};
use xshell_protocol::msg::{
    ClientMsg, Hello, OwnerOutcome, ProtocolRange, ServerMsg, StageArtefact,
    OWNER_UPDATE_UNAVAILABLE,
};
use xshelld::server::{Config, GuiBound, Server, ServerHandle};

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn newer() -> String {
    let v = semver::Version::parse(VERSION).unwrap();
    format!("{}.0.0", v.major + 1)
}

/// An owner-mode Daemon of this test process: this process is its "Desktop".
fn start(h: &TestHome) -> ServerHandle {
    let paths = xshelld::paths::resolve(&h.home(), None, Some(&h.pipe));
    let mut cfg = Config::new(h.home(), paths);
    cfg.gui_bound = Some(GuiBound {
        parent_pid: std::process::id(),
    });
    cfg.owner_updates = true;
    cfg.owner_wait = Duration::from_secs(10);
    cfg.get_base = closed_get_url();
    cfg.update_key = get_stub::test_public_key();
    Server::start(cfg).unwrap()
}

fn hello_with(c: &mut Client, caps: &[&str]) -> Hello {
    c.send(
        &ClientMsg::Hello(Hello {
            protocol: ProtocolRange { min: 1, max: 1 },
            version: "test".into(),
            capabilities: caps.iter().map(|s| s.to_string()).collect(),
            build: None,
            desktop: None,
        }),
        None,
    );
    let ServerMsg::Hello(h) = c.expect_msg("hello", |m| matches!(m, ServerMsg::Hello(_))) else {
        unreachable!()
    };
    c.terminals();
    h
}

fn pushed(c: &mut Client) -> Option<ServerMsg> {
    c.try_msg(Duration::from_secs(5), |m| {
        matches!(
            m,
            ServerMsg::DesktopUpdate { .. } | ServerMsg::DesktopUpdateCommit { .. }
        )
    })
}

/// The real CLI: `--owner-updates` turns the update capabilities around.
#[test]
fn serve_with_owner_updates_offers_machine_updates_only() {
    for owner in [true, false] {
        let h = TestHome::new_private_home();
        let mut c = h.cmd();
        c.args(["serve", "--gui-bound", "--parent-pid"])
            .arg(std::process::id().to_string());
        if owner {
            c.arg("--owner-updates");
        }
        // Stopped in order (its stop event) when dropped.
        let _daemon = Daemon {
            child: c.spawn().unwrap(),
        };
        let mut cl = Client::connect(&h.pipe);
        let hello = hello_with(&mut cl, &[DAEMON_UPDATE_MACHINE]);
        let has = |cap: &str| hello.capabilities.iter().any(|c| c == cap);
        assert_eq!(
            has(DAEMON_UPDATE_MACHINE),
            owner,
            "{:?}",
            hello.capabilities
        );
        assert_eq!(has(DAEMON_UPDATE_CHANNEL), owner);
        assert!(has(DAEMON_DESKTOP_OWNED));
        for cap in [DAEMON_STAGE, DAEMON_UPDATE_LATEST, DAEMON_UPGRADE_SELECTED] {
            assert!(!has(cap), "{cap}");
        }
        assert_eq!(hello.desktop.is_some(), owner);
        drop(cl);
    }
}

/// The push goes to the pipe client that is the starting process, never to the bridge (a
/// child process); the bridge may ask, and the owner answers.
#[test]
fn only_the_starting_process_receives_the_update() {
    let h = TestHome::new_private_home();
    let srv = start(&h);
    // Not yet connected: unavailable.
    let mut bridge = ConnectProc::spawn(h.cmd().arg("connect").stdin(Stdio::piped()), None);
    let mut asker = Client::from_io(bridge.take_stdout(), bridge.take_stdin());
    hello_with(&mut asker, &[DAEMON_UPDATE_MACHINE]);
    let e = asker
        .request(&ClientMsg::DaemonUpdateLatest {
            channel: Some("stable".into()),
            machine: true,
        })
        .unwrap_err();
    assert!(e.starts_with(OWNER_UPDATE_UNAVAILABLE), "{e}");

    let mut owner = Client::connect(&h.pipe);
    hello_with(&mut owner, &[DAEMON_UPDATE_MACHINE]);
    let id = asker.send_req(&ClientMsg::DaemonUpdateLatest {
        channel: Some("dev".into()),
        machine: true,
    });
    let Some(ServerMsg::DesktopUpdate { op, channel, .. }) = pushed(&mut owner) else {
        panic!("the owner got no desktop.update")
    };
    assert_eq!(channel, "dev");
    owner
        .request(&ClientMsg::DesktopUpdateResult {
            op,
            outcome: OwnerOutcome::Ready { version: newer() },
        })
        .unwrap();
    let ans = asker.try_res(id, Duration::from_secs(10)).unwrap().unwrap();
    assert_eq!(ans["op"], json!(op));
    assert!(
        pushed(&mut asker).is_none(),
        "the bridge is never the owner"
    );
    // Commit: the asker's answer, then the owner is told.
    asker
        .request(&ClientMsg::DaemonUpdateCommit {
            op,
            version: newer(),
        })
        .unwrap();
    assert!(matches!(
        pushed(&mut owner),
        Some(ServerMsg::DesktopUpdateCommit { op: o }) if o == op
    ));
    drop(asker);
    let _ = bridge.wait_exit(Duration::from_secs(10));
    srv.shutdown();
}

/// A staged installer is written privately under the Windows server root, handed over and
/// removed once the owner holds it; a tampered one leaves nothing.
#[test]
fn staged_installer_reaches_the_owner_and_is_removed() {
    let h = TestHome::new_private_home();
    let srv = start(&h);
    let mut owner = Client::connect(&h.pipe);
    hello_with(&mut owner, &[DAEMON_UPDATE_MACHINE]);
    // The asker is this process too, so it becomes the owner connection for a moment:
    // only the newest owner connection is told, so the owner connects again after it.
    let mut asker = Client::connect(&h.pipe);
    hello_with(&mut asker, &[DAEMON_UPDATE_MACHINE]);
    let mut owner2 = Client::connect(&h.pipe);
    hello_with(&mut owner2, &[DAEMON_UPDATE_MACHINE]);
    drop(owner);
    let v = newer();
    let mut bytes = b"MZ\x90\0installer".to_vec();
    bytes.extend_from_slice(v.as_bytes());
    let sig = get_stub::test_key().sign_with_comment(
        &bytes,
        &format!("timestamp:1\tfile:xshell-windows-x86_64-setup.exe\tversion:{v}"),
    );
    let stage = |c: &mut Client, data: &[u8]| -> Result<u64, String> {
        let begun = c.request(&ClientMsg::DaemonStageBegin {
            version: v.clone(),
            build: xshell_protocol::build::BuildId {
                commit: "000000000000".into(),
                dirty: None,
                time: 0,
            },
            sha256: format!("{:x}", Sha256::digest(&bytes)),
            length: bytes.len() as u64,
            signature: Some(sig.clone()),
            artefact: Some(StageArtefact::WindowsInstaller),
            channel: None,
        })?;
        let stage: Uuid = serde_json::from_value(begun["stage"].clone()).unwrap();
        c.request(&ClientMsg::DaemonStageChunk {
            stage,
            offset: 0,
            data: base64::engine::general_purpose::STANDARD.encode(data),
        })?;
        Ok(c.send_req(&ClientMsg::DaemonStageCommit { stage }))
    };
    let staged_root = xshell_core::server::windows_server_root(&h.home())
        .unwrap()
        .join("desktop-staged");
    let files = || walk(&staged_root);
    // Tampered: refused, nothing left.
    let mut bad = bytes.clone();
    *bad.last_mut().unwrap() ^= 1;
    let id = stage(&mut asker, &bad).unwrap();
    assert!(asker.try_res(id, Duration::from_secs(10)).unwrap().is_err());
    assert_eq!(files(), 0);
    // Good.
    let id = stage(&mut asker, &bytes).unwrap();
    let Some(ServerMsg::DesktopUpdate { op, staged, .. }) = pushed(&mut owner2) else {
        panic!("no desktop.update")
    };
    let staged = staged.unwrap();
    assert!(std::path::Path::new(&staged.path).starts_with(&staged_root));
    assert_eq!(std::fs::read(&staged.path).unwrap(), bytes);
    owner2
        .request(&ClientMsg::DesktopUpdateResult {
            op,
            outcome: OwnerOutcome::Ready { version: v.clone() },
        })
        .unwrap();
    let done = asker.try_res(id, Duration::from_secs(10)).unwrap().unwrap();
    assert_eq!(done["owner"], json!(true));
    assert_eq!(files(), 0);
    srv.shutdown();
}

fn walk(dir: &std::path::Path) -> usize {
    let mut n = 0;
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.path().is_dir() {
            n += walk(&e.path());
        } else {
            n += 1;
        }
    }
    n
}
