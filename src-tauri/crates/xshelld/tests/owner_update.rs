//! Owner updates (Lesani/xshell#137, slice 5), in process on every platform: a GUI-bound
//! Daemon in owner mode (`--owner-updates` on Windows; set directly here) hands a machine
//! update to the connection of the Desktop that started it. The owner is a connection
//! served "from" process `GuiBound::parent_pid` (`connect_in_process_from`); the real
//! named-pipe PID match is covered by `windows_owner_update.rs` on Windows.

#![cfg(unix)]
mod common;

use base64::Engine;
use common::get_stub;
use common::*;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::time::Duration;
use uuid::Uuid;
use xshell_protocol::cap::{
    DAEMON_DESKTOP_OWNED, DAEMON_STAGE, DAEMON_UPDATE_CHANNEL, DAEMON_UPDATE_LATEST,
    DAEMON_UPDATE_MACHINE, DAEMON_UPGRADE_SELECTED,
};
use xshell_protocol::msg::{
    ClientMsg, OwnerOutcome, ServerMsg, StageArtefact, OWNER_UPDATE_UNAVAILABLE,
    OWNER_UPDATE_UNKNOWN, STAGE_BUSY, STAGE_UNSIGNED, UPDATE_DESKTOP_BAD_BUILD,
    UPDATE_LATEST_NO_BUILD, UPDATE_LATEST_UNREACHABLE,
};
use xshell_protocol::DESKTOP_OWNED_UPGRADE_REFUSED;
use xshelld::server::{GuiBound, Role, ServerHandle};

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The owning Desktop's (pretend) process.
const OWNER_PID: u32 = 4_000_001;

fn newer() -> String {
    let v = semver::Version::parse(VERSION).unwrap();
    format!("{}.0.0", v.major + 1)
}

fn start_owner(
    h: &TestHome,
    owner: bool,
    tweak: impl FnOnce(&mut xshelld::server::Config),
) -> ServerHandle {
    start(h, |c| {
        c.gui_bound = Some(GuiBound {
            parent_pid: OWNER_PID,
        });
        c.owner_updates = owner;
        c.owner_wait = Duration::from_secs(5);
        c.update_key = get_stub::test_public_key();
        c.get_base = get_stub::closed_get_url();
        tweak(c);
    })
}

/// A connection from process `pid` whose hello lists `caps`.
fn from_pid(srv: &ServerHandle, pid: u32, caps: &[&str]) -> Client {
    Client::in_process_from(srv, Role::Desktop, pid, caps)
}

fn owner(srv: &ServerHandle) -> Client {
    from_pid(srv, OWNER_PID, &[DAEMON_UPDATE_MACHINE])
}

fn requester(srv: &ServerHandle) -> Client {
    Client::in_process_caps(srv, Role::Desktop, &[DAEMON_UPDATE_MACHINE])
}

/// Send without waiting; the answer is read with [`answer`].
fn ask(c: &mut Client, msg: &ClientMsg) -> u64 {
    let id = c.request_id();
    c.send(msg, Some(id));
    id
}

fn answer(c: &mut Client, id: u64) -> Result<serde_json::Value, String> {
    match c.expect_msg("res", |m| matches!(m, ServerMsg::Res(r) if r.id == id)) {
        ServerMsg::Res(r) => r.outcome.into_result(),
        _ => unreachable!(),
    }
}

/// The owner's next `desktop.update`.
fn pushed(o: &mut Client) -> (Uuid, String, Option<xshell_protocol::msg::StagedInstaller>) {
    match o.expect_msg("desktop.update", |m| {
        matches!(m, ServerMsg::DesktopUpdate { .. })
    }) {
        ServerMsg::DesktopUpdate {
            op,
            channel,
            staged,
        } => (op, channel, staged),
        _ => unreachable!(),
    }
}

fn reply(o: &mut Client, op: Uuid, outcome: OwnerOutcome) {
    o.request(&ClientMsg::DesktopUpdateResult { op, outcome })
        .unwrap();
}

fn latest(channel: &str) -> ClientMsg {
    ClientMsg::DaemonUpdateLatest {
        channel: Some(channel.into()),
        machine: true,
    }
}

/// Nothing but terminal lists arrives on `c` for a while.
fn no_update_push(c: &mut Client) {
    let got = c.try_msg(Duration::from_millis(300), |m| {
        matches!(
            m,
            ServerMsg::DesktopUpdate { .. } | ServerMsg::DesktopUpdateCommit { .. }
        )
    });
    assert!(got.is_none(), "unexpected push {got:?}");
}

#[test]
fn capabilities_with_and_without_owner_updates() {
    let h = TestHome::new();
    let srv = start_owner(&h, true, |_| {});
    let mut c = Client::in_process(&srv, Role::Desktop);
    let caps = {
        let mut c2 = Client::in_process_raw(&srv, Role::Desktop);
        let (hello, _) = c2.hello(range(1, 1));
        assert_eq!(hello.desktop.as_deref(), Some(VERSION), "the app's version");
        hello.capabilities
    };
    for cap in [
        DAEMON_UPDATE_MACHINE,
        DAEMON_DESKTOP_OWNED,
        DAEMON_UPDATE_CHANNEL,
    ] {
        assert!(caps.iter().any(|c| c == cap), "{cap}: {caps:?}");
    }
    for cap in [DAEMON_STAGE, DAEMON_UPDATE_LATEST, DAEMON_UPGRADE_SELECTED] {
        assert!(!caps.iter().any(|c| c == cap), "{cap}: {caps:?}");
    }
    let info = c.request(&ClientMsg::DaemonUpdateInfo).unwrap();
    assert!(info["desktopMaxBytes"].as_u64().is_some());
    srv.shutdown();

    let h = TestHome::new();
    let srv = start_owner(&h, false, |_| {});
    let mut c = Client::in_process_raw(&srv, Role::Desktop);
    let (hello, _) = c.hello(range(1, 1));
    assert!(!hello
        .capabilities
        .iter()
        .any(|c| c == DAEMON_UPDATE_MACHINE));
    assert!(hello.desktop.is_none());
    srv.shutdown();
}

#[test]
fn a_requester_without_the_capability_is_refused() {
    let h = TestHome::new();
    let srv = start_owner(&h, true, |_| {});
    let mut o = owner(&srv);
    let mut old = Client::in_process(&srv, Role::Desktop);
    let e = old.request(&latest("stable")).unwrap_err();
    assert_eq!(e, DESKTOP_OWNED_UPGRADE_REFUSED);
    let e = old
        .request(&ClientMsg::DaemonUpdateCommit {
            op: Uuid::new_v4(),
            version: newer(),
        })
        .unwrap_err();
    assert_eq!(e, DESKTOP_OWNED_UPGRADE_REFUSED);
    no_update_push(&mut o);
    srv.shutdown();
}

#[test]
fn no_owner_connected_is_unavailable() {
    let h = TestHome::new();
    let srv = start_owner(&h, true, |_| {});
    let mut r = requester(&srv);
    // Another process's Desktop and the owner's process without the capability are not it.
    let mut other = from_pid(&srv, OWNER_PID + 1, &[DAEMON_UPDATE_MACHINE]);
    let mut hook = from_pid(&srv, OWNER_PID, &[]);
    let e = r.request(&latest("stable")).unwrap_err();
    assert!(e.starts_with(OWNER_UPDATE_UNAVAILABLE), "{e}");
    no_update_push(&mut other);
    no_update_push(&mut hook);
    srv.shutdown();
}

#[test]
fn ready_then_commit_bound_to_the_requester_operation_and_version() {
    let h = TestHome::new();
    let srv = start_owner(&h, true, |_| {});
    let mut o = owner(&srv);
    let mut other = from_pid(&srv, OWNER_PID + 7, &[DAEMON_UPDATE_MACHINE]);
    let mut r = requester(&srv);
    let mut stranger = requester(&srv);
    let v = newer();

    let id = ask(&mut r, &latest("dev"));
    let (op, channel, staged) = pushed(&mut o);
    assert_eq!(channel, "dev");
    assert!(staged.is_none());
    no_update_push(&mut other);
    // Only the owner answers.
    let e = other
        .request(&ClientMsg::DesktopUpdateResult {
            op,
            outcome: OwnerOutcome::Ready { version: v.clone() },
        })
        .unwrap_err();
    assert!(e.contains("only the xshell app"), "{e}");
    // A second request while one is open: busy.
    assert_eq!(stranger.request(&latest("stable")).unwrap_err(), STAGE_BUSY);
    reply(&mut o, op, OwnerOutcome::Ready { version: v.clone() });
    let ans = answer(&mut r, id).unwrap();
    assert_eq!(ans["owner"], json!(true));
    assert_eq!(ans["current"], json!(false));
    assert_eq!(ans["version"], json!(v));
    assert_eq!(ans["op"], json!(op));
    assert!(ans.get("build").is_none() && ans.get("dir").is_none());
    // A late second answer is refused.
    let e = o
        .request(&ClientMsg::DesktopUpdateResult {
            op,
            outcome: OwnerOutcome::Unreachable,
        })
        .unwrap_err();
    assert_eq!(e, OWNER_UPDATE_UNKNOWN);
    // The slot is not released between ready and commit.
    assert_eq!(stranger.request(&latest("stable")).unwrap_err(), STAGE_BUSY);

    // Commit: another connection, a stale id, another version are refused.
    let commit = |op: Uuid, version: &str| ClientMsg::DaemonUpdateCommit {
        op,
        version: version.into(),
    };
    assert_eq!(
        stranger.request(&commit(op, &v)).unwrap_err(),
        OWNER_UPDATE_UNKNOWN
    );
    assert_eq!(
        r.request(&commit(Uuid::new_v4(), &v)).unwrap_err(),
        OWNER_UPDATE_UNKNOWN
    );
    assert_eq!(
        r.request(&commit(op, "99.0.0")).unwrap_err(),
        OWNER_UPDATE_UNKNOWN
    );
    no_update_push(&mut o);
    // The right one: answered, then the owner is told.
    assert_eq!(r.request(&commit(op, &v)).unwrap(), json!(null));
    match o.expect_msg("commit", |m| {
        matches!(m, ServerMsg::DesktopUpdateCommit { .. })
    }) {
        ServerMsg::DesktopUpdateCommit { op: got } => assert_eq!(got, op),
        _ => unreachable!(),
    }
    no_update_push(&mut other);
    // Frozen: nothing else starts.
    assert!(r.request(&latest("stable")).is_err());
    assert!(r.request(&commit(op, &v)).is_err());
    srv.shutdown();
}

#[test]
fn a_dev_build_on_stable_is_never_committed() {
    let h = TestHome::new();
    let srv = start_owner(&h, true, |_| {});
    let mut o = owner(&srv);
    let mut r = requester(&srv);
    let dev = format!("{}-a.dev.2612051200", newer());
    let id = ask(&mut r, &latest("stable"));
    let (op, channel, _) = pushed(&mut o);
    assert_eq!(channel, "stable");
    reply(&mut o, op, OwnerOutcome::Ready { version: dev });
    let e = answer(&mut r, id).unwrap_err();
    assert!(e.contains("dev build"), "{e}");
    // The operation ended: the slot is free again.
    let id = ask(&mut r, &latest("stable"));
    let (op, _, _) = pushed(&mut o);
    reply(
        &mut o,
        op,
        OwnerOutcome::Current {
            version: VERSION.into(),
        },
    );
    let ans = answer(&mut r, id).unwrap();
    assert_eq!(ans["current"], json!(true));
    assert_eq!(ans["owner"], json!(true));
    assert!(ans.get("op").is_none());
    srv.shutdown();
}

#[test]
fn owner_failures_map_to_the_update_latest_refusals_and_end_the_operation() {
    let h = TestHome::new();
    let srv = start_owner(&h, true, |c| c.owner_wait = Duration::from_millis(600));
    let mut o = owner(&srv);
    let mut r = requester(&srv);
    for (outcome, prefix) in [
        (OwnerOutcome::Unreachable, UPDATE_LATEST_UNREACHABLE),
        (OwnerOutcome::NoBuild, UPDATE_LATEST_NO_BUILD),
    ] {
        let id = ask(&mut r, &latest("stable"));
        let (op, _, _) = pushed(&mut o);
        reply(&mut o, op, outcome);
        let e = answer(&mut r, id).unwrap_err();
        assert!(e.starts_with(prefix), "{e}");
    }
    // No answer within the wait: a failure, and the slot is free again.
    let id = ask(&mut r, &latest("stable"));
    let (op, _, _) = pushed(&mut o);
    let e = answer(&mut r, id).unwrap_err();
    assert!(e.contains("did not answer"), "{e}");
    let e = o
        .request(&ClientMsg::DesktopUpdateResult {
            op,
            outcome: OwnerOutcome::Ready { version: newer() },
        })
        .unwrap_err();
    assert_eq!(e, OWNER_UPDATE_UNKNOWN);
    let id = ask(&mut r, &latest("stable"));
    let (op, _, _) = pushed(&mut o);
    // The owner leaving ends the preparation.
    o.shutdown();
    let e = answer(&mut r, id).unwrap_err();
    assert!(e.starts_with(OWNER_UPDATE_UNAVAILABLE), "{e} ({op})");
    srv.shutdown();
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn installer(tag: &str) -> Vec<u8> {
    let mut b = b"MZ\x90\0installer ".to_vec();
    b.extend_from_slice(tag.as_bytes());
    b
}

fn sign_installer(
    bytes: &[u8],
    version: &str,
    key: &xshell_release::test_sign::SecretKey,
) -> String {
    key.sign_with_comment(
        bytes,
        &format!("timestamp:1\tfile:xshell-windows-x86_64-setup.exe\tversion:{version}"),
    )
}

/// Stage `bytes` as installer `version` with `signature`; `sent` replaces what is sent.
fn stage_installer(
    r: &mut Client,
    version: &str,
    bytes: &[u8],
    signature: Option<String>,
    sent: Option<&[u8]>,
) -> Result<u64, String> {
    let begun = r.request(&ClientMsg::DaemonStageBegin {
        version: version.into(),
        build: xshell_protocol::build::BuildId {
            commit: "000000000000".into(),
            dirty: None,
            time: 0,
        },
        sha256: sha(bytes),
        length: bytes.len() as u64,
        signature,
        artefact: Some(StageArtefact::WindowsInstaller),
        channel: Some("dev".into()),
    })?;
    let stage: Uuid = serde_json::from_value(begun["stage"].clone()).unwrap();
    let data = sent.unwrap_or(bytes);
    r.request(&ClientMsg::DaemonStageChunk {
        stage,
        offset: 0,
        data: base64::engine::general_purpose::STANDARD.encode(data),
    })?;
    Ok(ask(r, &ClientMsg::DaemonStageCommit { stage }))
}

fn staged_files(h: &TestHome) -> Vec<String> {
    let root = xshell_core::server::server_root(&h.home()).join("desktop-staged");
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            if e.path().is_dir() {
                stack.push(e.path());
            } else {
                out.push(e.path().display().to_string());
            }
        }
    }
    out
}

#[test]
fn installer_stage_is_verified_then_handed_to_the_owner() {
    let h = TestHome::new();
    let srv = start_owner(&h, true, |_| {});
    let mut o = owner(&srv);
    let mut r = requester(&srv);
    let v = newer();
    let bytes = installer("good");
    let key = get_stub::test_key();

    // Unsigned: refused before anything is written.
    let e = stage_installer(&mut r, &v, &bytes, None, None).unwrap_err();
    assert_eq!(e, STAGE_UNSIGNED);
    // A foreign key: refused at commit, nothing left.
    let foreign = xshell_release::test_sign::keygen();
    let id = stage_installer(
        &mut r,
        &v,
        &bytes,
        Some(sign_installer(&bytes, &v, &foreign)),
        None,
    )
    .unwrap();
    assert!(answer(&mut r, id)
        .unwrap_err()
        .starts_with(UPDATE_DESKTOP_BAD_BUILD));
    // Signed for another version.
    let id = stage_installer(
        &mut r,
        &v,
        &bytes,
        Some(sign_installer(&bytes, "77.0.0", key)),
        None,
    )
    .unwrap();
    assert!(answer(&mut r, id)
        .unwrap_err()
        .starts_with(UPDATE_DESKTOP_BAD_BUILD));
    // Tampered bytes (the checksum no longer matches).
    let mut bad = bytes.clone();
    *bad.last_mut().unwrap() ^= 1;
    let id = stage_installer(
        &mut r,
        &v,
        &bytes,
        Some(sign_installer(&bytes, &v, key)),
        Some(&bad),
    )
    .unwrap();
    assert!(answer(&mut r, id).is_err());
    no_update_push(&mut o);
    assert!(staged_files(&h).is_empty(), "{:?}", staged_files(&h));

    // A good one reaches the owner with its path, version and signature.
    let sig = sign_installer(&bytes, &v, key);
    let id = stage_installer(&mut r, &v, &bytes, Some(sig.clone()), None).unwrap();
    let (op, channel, staged) = pushed(&mut o);
    assert_eq!(channel, "dev");
    let staged = staged.expect("staged installer");
    assert_eq!(staged.version, v);
    assert_eq!(staged.signature, sig);
    assert_eq!(std::fs::read(&staged.path).unwrap(), bytes);
    reply(&mut o, op, OwnerOutcome::Ready { version: v.clone() });
    let done = answer(&mut r, id).unwrap();
    assert_eq!(done["owner"], json!(true));
    assert_eq!(done["op"], json!(op));
    assert_eq!(done["dir"], json!(v));
    // The owner holds the bytes: the file is gone.
    assert!(staged_files(&h).is_empty(), "{:?}", staged_files(&h));
    assert_eq!(
        r.request(&ClientMsg::DaemonUpdateCommit {
            op,
            version: v.clone()
        })
        .unwrap(),
        json!(null)
    );
    o.expect_msg("commit", |m| {
        matches!(m, ServerMsg::DesktopUpdateCommit { .. })
    });
    srv.shutdown();
}

#[test]
fn installer_stage_refused_by_the_owner_leaves_nothing() {
    let h = TestHome::new();
    let srv = start_owner(&h, true, |_| {});
    let mut o = owner(&srv);
    let mut r = requester(&srv);
    let v = newer();
    let bytes = installer("x");
    let id = stage_installer(
        &mut r,
        &v,
        &bytes,
        Some(sign_installer(&bytes, &v, get_stub::test_key())),
        None,
    )
    .unwrap();
    let (op, _, _) = pushed(&mut o);
    reply(
        &mut o,
        op,
        OwnerOutcome::Bad {
            detail: Some("signature".into()),
        },
    );
    assert!(answer(&mut r, id)
        .unwrap_err()
        .starts_with(UPDATE_DESKTOP_BAD_BUILD));
    assert!(staged_files(&h).is_empty(), "{:?}", staged_files(&h));
    assert_eq!(
        r.request(&ClientMsg::DaemonUpdateCommit { op, version: v })
            .unwrap_err(),
        OWNER_UPDATE_UNKNOWN
    );
    srv.shutdown();
}

/// Prepare an update for `r` with owner `o` and commit it; the owner has the commit push.
fn committed(o: &mut Client, r: &mut Client) -> Uuid {
    let v = newer();
    let id = ask(r, &latest("stable"));
    let (op, _, _) = pushed(o);
    reply(o, op, OwnerOutcome::Ready { version: v.clone() });
    answer(r, id).unwrap();
    assert_eq!(
        r.request(&ClientMsg::DaemonUpdateCommit { op, version: v })
            .unwrap(),
        json!(null)
    );
    op
}

/// Whether the Daemon serves update requests again (not frozen): a new request is refused
/// for anything but "upgrading".
fn thawed(r: &mut Client) -> bool {
    match r.request(&latest("stable")) {
        Ok(_) => true,
        Err(e) => !e.contains("upgrading"),
    }
}

/// Amendment 12: an acknowledged commit stays committed (the owner installs and exits).
#[test]
fn an_acknowledged_commit_stays_frozen() {
    let h = TestHome::new();
    let srv = start_owner(&h, true, |c| c.owner_ack_wait = Duration::from_millis(300));
    let mut o = owner(&srv);
    let mut r = requester(&srv);
    let op = committed(&mut o, &mut r);
    o.expect_msg("commit", |m| {
        matches!(m, ServerMsg::DesktopUpdateCommit { .. })
    });
    // Only the owner acknowledges, and only this operation.
    assert_eq!(
        r.request(&ClientMsg::DesktopUpdateAck { op }).unwrap_err(),
        OWNER_UPDATE_UNKNOWN
    );
    assert_eq!(
        o.request(&ClientMsg::DesktopUpdateAck { op: Uuid::new_v4() })
            .unwrap_err(),
        OWNER_UPDATE_UNKNOWN
    );
    o.request(&ClientMsg::DesktopUpdateAck { op }).unwrap();
    std::thread::sleep(Duration::from_millis(600));
    assert!(!thawed(&mut r), "still installing");
    srv.shutdown();
}

/// Amendment 12: no acknowledgement in time ends the operation and thaws.
#[test]
fn an_unacknowledged_commit_thaws() {
    let h = TestHome::new();
    let srv = start_owner(&h, true, |c| c.owner_ack_wait = Duration::from_millis(300));
    let mut o = owner(&srv);
    let mut r = requester(&srv);
    let op = committed(&mut o, &mut r);
    o.expect_msg("commit", |m| {
        matches!(m, ServerMsg::DesktopUpdateCommit { .. })
    });
    assert!(!thawed(&mut r), "frozen until the deadline");
    std::thread::sleep(Duration::from_millis(600));
    // A late acknowledgement finds nothing; the Daemon serves again and the slot is free.
    assert_eq!(
        o.request(&ClientMsg::DesktopUpdateAck { op }).unwrap_err(),
        OWNER_UPDATE_UNKNOWN
    );
    let id = ask(&mut r, &latest("stable"));
    let (op2, _, _) = pushed(&mut o);
    assert_ne!(op2, op);
    reply(
        &mut o,
        op2,
        OwnerOutcome::Current {
            version: VERSION.into(),
        },
    );
    assert!(answer(&mut r, id).is_ok());
    srv.shutdown();
}

/// Amendment 12: the owner's connection closing before it acknowledged (the pipe dropped
/// before or after delivery) thaws at once.
#[test]
fn the_owner_leaving_before_acknowledging_thaws() {
    for before_delivery in [false, true] {
        let h = TestHome::new();
        // A long wait: only the closed connection may thaw it.
        let srv = start_owner(&h, true, |c| c.owner_ack_wait = Duration::from_secs(60));
        let mut o = owner(&srv);
        let mut r = requester(&srv);
        let v = newer();
        let id = ask(&mut r, &latest("stable"));
        let (op, _, _) = pushed(&mut o);
        reply(&mut o, op, OwnerOutcome::Ready { version: v.clone() });
        answer(&mut r, id).unwrap();
        if before_delivery {
            o.shutdown();
            // The commit races the close: refused (no owner) or committed and given up.
            let _ = r.request(&ClientMsg::DaemonUpdateCommit { op, version: v });
        } else {
            r.request(&ClientMsg::DaemonUpdateCommit { op, version: v })
                .unwrap();
            o.expect_msg("commit", |m| {
                matches!(m, ServerMsg::DesktopUpdateCommit { .. })
            });
            o.shutdown();
        }
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while !thawed(&mut r) {
            assert!(
                std::time::Instant::now() < until,
                "still frozen ({before_delivery})"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        srv.shutdown();
    }
}
