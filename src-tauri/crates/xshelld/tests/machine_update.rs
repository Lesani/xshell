#![cfg(target_os = "linux")]
//! Machine update (Lesani/xshell#136, slice 4): the Daemon also replaces the Desktop AppImage
//! registered on its machine. In-process Daemons, the test signing key and the HTTP stub; the
//! machine's own Desktop is played by a small proxy process whose environment holds
//! `APPIMAGE` (the Daemon reads its peer's `/proc/<pid>/environ`). The Daemon trial with a
//! Desktop (accepted, rolled back) runs real processes in `ring_update.rs`.
mod common;
use common::get_stub::{test_key, GetStub};
use common::*;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use xshell_protocol::build::{install_dir_name, BuildId};
use xshell_protocol::cap::DAEMON_UPDATE_MACHINE;
use xshell_protocol::msg::*;
use xshelld::server::{Role, ServerHandle};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const NEXT: &str = "99.0.0";
const OLD_APP: &str = "1.0.0";
const NEW_APP: &str = "9.0.0";
const APP_PATH: &str = "/release/v9.0.0/xshell-x86_64.AppImage";

fn triple() -> &'static str {
    xshell_protocol::build::host_triple("Linux", std::env::consts::ARCH).unwrap()
}

fn release_build() -> BuildId {
    let own = xshell_protocol::build::parse_stamp(env!("XSHELL_BUILDINFO_STAMP"))
        .unwrap()
        .expect("stamped");
    BuildId {
        commit: "0123456789ab".into(),
        ..own
    }
}

/// A Daemon "build" that reports `NEXT` (as `ring_update.rs` makes them).
fn daemon_script() -> Vec<u8> {
    let build = release_build();
    let v = json!({"name":"xshelld","version":NEXT,"protocol":{"min":1,"max":1},"os":"Linux","arch":"x86_64","build":build});
    format!(
        "#!/bin/sh\n# @@XSHELL-BUILD-V1:{}:{}@@\ncase \"$1\" in --version) echo '{v}'; exit 0;; esac\nexit 3\n",
        build.display(),
        build.time
    )
    .into_bytes()
}

fn appimage(tag: &str) -> Vec<u8> {
    let mut b = b"\x7fELF\x02\x01\x01\x00AI\x02\x00\x00\x00\x00\x00\x02\x00\x3e\x00".to_vec();
    b.extend_from_slice(tag.as_bytes());
    b
}

/// A `.sig` as `tauri signer sign --app-version` writes it.
fn sign_app(bytes: &[u8], version: &str) -> String {
    test_key().sign_with_comment(
        bytes,
        &format!("timestamp:1\tfile:xshell-x86_64.AppImage\tversion:{version}"),
    )
}

fn latest_json(stub: &GetStub, version: &str, sig: &str) -> String {
    json!({"version": version, "notes": "", "pub_date": "2026-12-05T00:00:00Z",
        "platforms": {"linux-x86_64": {"url": format!("{}{APP_PATH}", stub.url()), "signature": sig}}})
    .to_string()
}

/// The stub serves the Desktop `NEW_APP` (signed, unless `sig` overrides) and, with `daemon`,
/// the Daemon release `NEXT`; else the Daemon is current.
fn serve(stub: &GetStub, daemon: bool, sig: Option<String>) -> Vec<u8> {
    let app = appimage("new");
    let sig = sig.unwrap_or_else(|| sign_app(&app, NEW_APP));
    stub.body("/latest.json", latest_json(stub, NEW_APP, &sig));
    stub.body(APP_PATH, app.clone());
    if daemon {
        stub.release(NEXT, triple(), &daemon_script(), None);
    } else {
        stub.body("/latest", format!("{VERSION}\n"));
    }
    app
}

struct Machine {
    h: TestHome,
    srv: ServerHandle,
    app: PathBuf,
}

impl Machine {
    fn new(stub: &GetStub) -> Machine {
        Machine::with(stub, |_| {})
    }

    fn with(stub: &GetStub, tweak: impl FnOnce(&mut xshelld::server::Config)) -> Machine {
        let h = TestHome::new();
        let base = stub.url();
        let srv = start(&h, move |c| {
            c.get_base = base;
            tweak(c);
        });
        let apps = h.home().join("Applications");
        fs::create_dir_all(&apps).unwrap();
        fs::set_permissions(&apps, fs::Permissions::from_mode(0o755)).unwrap();
        let app = apps.join("xshell.AppImage");
        fs::write(&app, appimage("old")).unwrap();
        fs::set_permissions(&app, fs::Permissions::from_mode(0o755)).unwrap();
        Machine { h, srv, app }
    }

    fn sib(&self, s: &str) -> PathBuf {
        PathBuf::from(format!("{}{s}", self.app.display()))
    }

    fn ino(&self) -> u64 {
        fs::metadata(&self.app).unwrap().ino()
    }

    /// A Desktop connection on the local socket from a process whose `APPIMAGE` is
    /// `appimage`, listing `daemon.update-machine`.
    fn desktop(&self, appimage: &Path) -> Proxy {
        let mut child = Command::new("python3")
            .arg("-c")
            .arg(PROXY)
            .arg(&self.srv.socket)
            .env("APPIMAGE", appimage)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("python3");
        let out = child.stdout.take().unwrap();
        let inp = child.stdin.take().unwrap();
        let mut c = Client::from_io(out, inp);
        let (hello, _) = c.hello_with(range(1, 1), &["call", "term", DAEMON_UPDATE_MACHINE]);
        Proxy { c, child, hello }
    }

    fn register(&self, p: &mut Proxy, version: &str, channel: &str) -> Result<Value, String> {
        p.c.request(&ClientMsg::DaemonDesktopRegister {
            path: self.app.display().to_string(),
            version: version.into(),
            channel: channel.into(),
        })
    }

    fn hello_desktop(&self) -> Option<String> {
        let mut c = Client::connect(&self.srv.socket);
        c.hello_with(range(1, 1), &["call", "term"]).0.desktop
    }

    fn other(&self, role: Role) -> Client {
        Client::in_process_caps(&self.srv, role, &["call", "term", DAEMON_UPDATE_MACHINE])
    }
}

/// Copies stdin to the socket and the socket to stdout.
const PROXY: &str = r#"
import os, socket, sys, threading
s = socket.socket(socket.AF_UNIX)
s.connect(sys.argv[1])
def up():
    while True:
        b = os.read(0, 65536)
        if not b:
            s.shutdown(socket.SHUT_WR)
            return
        s.sendall(b)
threading.Thread(target=up, daemon=True).start()
while True:
    b = s.recv(65536)
    if not b:
        break
    os.write(1, b)
"#;

struct Proxy {
    c: Client,
    child: Child,
    hello: Hello,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn update_latest(c: &mut Client, machine: bool) -> Result<Value, String> {
    c.request(&ClientMsg::DaemonUpdateLatest {
        channel: None,
        machine,
    })
}

fn prefix(e: &str, p: &str) {
    assert!(e.starts_with(p), "{e:?} does not start with {p:?}");
}

fn daemon_installed(m: &Machine) -> bool {
    xshell_core::server::server_root(&m.h.home())
        .join(install_dir_name(NEXT, Some(&release_build())))
        .join("xshelld")
        .exists()
}

fn restart_msg(m: &ServerMsg) -> bool {
    matches!(m, ServerMsg::DesktopRestart { .. })
}

fn desktop_msg(m: &ServerMsg) -> bool {
    matches!(m, ServerMsg::DaemonDesktop { .. })
}

/// 9: registration only from the machine's own Desktop process running that AppImage.
#[test]
fn registration_is_proven_by_the_peer_process() {
    let stub = GetStub::start();
    let m = Machine::new(&stub);
    // A process running another AppImage.
    let mut wrong = m.desktop(&m.app.with_file_name("other.AppImage"));
    prefix(
        &m.register(&mut wrong, OLD_APP, "stable").unwrap_err(),
        DESKTOP_REGISTER_REFUSED,
    );
    // A Mobile, and an in-process connection (no peer process).
    let mut mobile = m.other(Role::Mobile);
    let msg = ClientMsg::DaemonDesktopRegister {
        path: m.app.display().to_string(),
        version: OLD_APP.into(),
        channel: "stable".into(),
    };
    assert!(mobile
        .request(&msg)
        .unwrap_err()
        .contains("daemon.desktop-register"));
    let mut inproc = m.other(Role::Desktop);
    prefix(&inproc.request(&msg).unwrap_err(), DESKTOP_REGISTER_REFUSED);
    assert_eq!(m.hello_desktop(), None);
    // The real one.
    let mut d = m.desktop(&m.app);
    assert!(d
        .hello
        .capabilities
        .iter()
        .any(|c| c == DAEMON_UPDATE_MACHINE));
    assert_eq!(d.hello.desktop, None);
    assert_eq!(
        m.register(&mut d, OLD_APP, "stable"),
        Ok(json!({"restart": false}))
    );
    assert_eq!(m.hello_desktop().as_deref(), Some(OLD_APP));
    // A symlink to it is not an AppImage this Daemon replaces.
    let link = m.app.with_file_name("link.AppImage");
    std::os::unix::fs::symlink(&m.app, &link).unwrap();
    let mut l = m.desktop(&link);
    let r = l.c.request(&ClientMsg::DaemonDesktopRegister {
        path: link.display().to_string(),
        version: OLD_APP.into(),
        channel: "stable".into(),
    });
    prefix(&r.unwrap_err(), DESKTOP_REGISTER_REFUSED);
    // Info reports the Desktop limit.
    let info = inproc.request(&ClientMsg::DaemonUpdateInfo).unwrap();
    assert_eq!(info["desktopMaxBytes"], json!(STAGE_DESKTOP_MAX_BYTES));
}

/// 1: the Desktop build first (latest.json, AppImage), then the Daemon's; nothing replaced
/// until a selection.
#[test]
fn machine_update_fetches_the_desktop_first_and_replaces_nothing() {
    let stub = GetStub::start();
    let m = Machine::new(&stub);
    let mut d = m.desktop(&m.app);
    m.register(&mut d, OLD_APP, "stable").unwrap();
    let app = serve(&stub, true, None);
    let ino = m.ino();
    let r = update_latest(&mut d.c, true).unwrap();
    assert_eq!(r["desktop"], json!(NEW_APP));
    assert_eq!(r["current"], json!(false));
    let asset = GetStub::asset(NEXT, triple());
    assert_eq!(
        stub.hits(),
        vec![
            "/latest.json".to_string(),
            APP_PATH.to_string(),
            "/latest".to_string(),
            format!("{asset}.sha256"),
            format!("{asset}.sig"),
            asset
        ]
    );
    assert_eq!(m.ino(), ino, "the AppImage is untouched");
    assert_eq!(fs::read(m.sib(".next")).unwrap(), app);
    assert!(daemon_installed(&m));
    assert_eq!(m.hello_desktop().as_deref(), Some(OLD_APP));
    assert!(!m.srv.stage_active());
}

/// 2: a tampered AppImage: the Daemon build is never fetched and nothing is prepared.
#[test]
fn tampered_desktop_build_fetches_no_daemon_build() {
    let stub = GetStub::start();
    let m = Machine::new(&stub);
    let mut d = m.desktop(&m.app);
    m.register(&mut d, OLD_APP, "stable").unwrap();
    for sig in [
        sign_app(&appimage("other"), NEW_APP),
        // Signed, but as another version.
        sign_app(&appimage("new"), "9.0.1"),
    ] {
        serve(&stub, true, Some(sig));
        let before = stub.hits().len();
        let e = update_latest(&mut d.c, true).unwrap_err();
        prefix(&e, UPDATE_DESKTOP_BAD_BUILD);
        assert_eq!(
            stub.hits()[before..].to_vec(),
            vec!["/latest.json".to_string(), APP_PATH.to_string()]
        );
        assert!(!m.sib(".next").exists());
        assert!(!daemon_installed(&m));
    }
    // Amendment 18: an AppImage for another machine type, correctly signed.
    let mut arm = appimage("arm");
    arm[18..20].copy_from_slice(&183u16.to_le_bytes());
    stub.body(APP_PATH, arm.clone());
    stub.body(
        "/latest.json",
        latest_json(&stub, NEW_APP, &sign_app(&arm, NEW_APP)),
    );
    let e = update_latest(&mut d.c, true).unwrap_err();
    prefix(&e, UPDATE_DESKTOP_BAD_BUILD);
    assert!(e.contains("not for x86_64"), "{e}");
    assert!(!m.sib(".next").exists());
    // Not an AppImage at all, correctly signed.
    let plain = b"#!/bin/sh\nexit 0\n".to_vec();
    stub.body(APP_PATH, plain.clone());
    stub.body(
        "/latest.json",
        latest_json(&stub, NEW_APP, &sign_app(&plain, NEW_APP)),
    );
    prefix(
        &update_latest(&mut d.c, true).unwrap_err(),
        UPDATE_DESKTOP_BAD_BUILD,
    );
    assert!(!m.sib(".next").exists());
}

/// 3: the Desktop is current: a Daemon-only update. 10: no Desktop registered: the same.
#[test]
fn current_or_unregistered_desktop_is_a_daemon_only_update() {
    let stub = GetStub::start();
    let m = Machine::new(&stub);
    serve(&stub, true, None);
    // 10: nobody registered: latest.json is never asked for.
    let mut c = m.other(Role::Desktop);
    let r = update_latest(&mut c, true).unwrap();
    assert!(r.get("desktop").is_none(), "{r}");
    assert!(daemon_installed(&m));
    assert!(!stub.hits().contains(&"/latest.json".to_string()));

    let stub = GetStub::start();
    let m = Machine::new(&stub);
    let mut d = m.desktop(&m.app);
    m.register(&mut d, NEW_APP, "stable").unwrap();
    serve(&stub, true, None);
    let r = update_latest(&mut d.c, true).unwrap();
    assert!(r.get("desktop").is_none(), "{r}");
    assert!(daemon_installed(&m));
    assert!(!stub.hits().contains(&APP_PATH.to_string()));
    assert!(!m.sib(".next").exists());
}

/// 4 and the app-only broadcast: the Daemon is current; `daemon.desktop-apply` swaps the
/// AppImage, reports the new version to every Desktop at once and asks only the registered
/// connection to restart. 13: the channel is answered until a registration reports it.
#[test]
fn desktop_only_apply_restarts_only_the_registered_desktop() {
    let stub = GetStub::start();
    let m = Machine::new(&stub);
    let mut d = m.desktop(&m.app);
    m.register(&mut d, OLD_APP, "stable").unwrap();
    let app = serve(&stub, false, None);
    let r = update_latest(&mut d.c, true).unwrap();
    assert_eq!(
        r,
        json!({"current": true, "version": VERSION, "desktop": NEW_APP})
    );
    let mut other = m.other(Role::Desktop);
    let mut mobile = m.other(Role::Mobile);
    let ino = m.ino();
    // An unprepared version is refused.
    assert_eq!(
        other.request(&ClientMsg::DaemonDesktopApply {
            version: "9.9.9".into(),
            channel: None
        }),
        Err(UPDATE_DESKTOP_NOT_NEWER.to_string())
    );
    assert_eq!(
        other.request(&ClientMsg::DaemonDesktopApply {
            version: NEW_APP.into(),
            channel: Some("dev".into())
        }),
        Ok(Value::Null)
    );
    assert_eq!(fs::read(&m.app).unwrap(), app);
    assert_ne!(m.ino(), ino);
    assert!(!m.sib(".prev").exists());
    // Amendment 11: slice 3's two-line marker, bound to the new bytes.
    assert_eq!(
        fs::read_to_string(m.sib(".version")).unwrap(),
        xshell_hostlink::desktop_install::marker_text(
            &semver::Version::parse(NEW_APP).unwrap(),
            &xshell_hostlink::desktop_install::sha256_reader(&app[..]).unwrap()
        )
    );
    // The registration announced the old version; the swap the new one.
    d.c.expect_msg(
        "daemon.desktop new",
        |m| matches!(m, ServerMsg::DaemonDesktop { version: Some(v) } if v == NEW_APP),
    );
    assert_eq!(
        d.c.expect_msg("desktop.restart", restart_msg),
        ServerMsg::DesktopRestart {
            channel: Some("dev".into())
        }
    );
    assert!(matches!(
        other.expect_msg("daemon.desktop", desktop_msg),
        ServerMsg::DaemonDesktop { version: Some(v) } if v == NEW_APP
    ));
    assert!(other
        .try_msg(Duration::from_millis(500), restart_msg)
        .is_none());
    assert!(mobile
        .try_msg(Duration::from_millis(300), |m| restart_msg(m)
            || desktop_msg(m))
        .is_none());
    assert_eq!(m.hello_desktop().as_deref(), Some(NEW_APP));
    // 13: the old Desktop's next registration: no second restart, adopt dev until it says dev.
    let mut d2 = m.desktop(&m.app);
    assert_eq!(
        m.register(&mut d2, OLD_APP, "stable"),
        Ok(json!({"adoptChannel": "dev", "restart": false}))
    );
    assert_eq!(
        m.register(&mut d2, NEW_APP, "stable"),
        Ok(json!({"adoptChannel": "dev", "restart": false}))
    );
    assert_eq!(
        m.register(&mut d2, NEW_APP, "dev"),
        Ok(json!({"restart": false}))
    );
    assert_eq!(
        m.register(&mut d2, NEW_APP, "stable"),
        Ok(json!({"restart": false}))
    );
}

/// 9: a registered Desktop that was not connected when the update finished is asked to
/// restart at its next registration, once for that file.
#[test]
fn restart_is_answered_once_per_installed_file() {
    let stub = GetStub::start();
    let m = Machine::new(&stub);
    {
        let mut d = m.desktop(&m.app);
        m.register(&mut d, OLD_APP, "stable").unwrap();
        serve(&stub, false, None);
        update_latest(&mut d.c, true).unwrap();
    }
    // The Desktop's connection is gone when the update is applied.
    let mut c = m.other(Role::Desktop);
    c.request(&ClientMsg::DaemonDesktopApply {
        version: NEW_APP.into(),
        channel: None,
    })
    .unwrap();
    let mut d = m.desktop(&m.app);
    assert_eq!(
        m.register(&mut d, OLD_APP, "stable"),
        Ok(json!({"restart": true}))
    );
    assert_eq!(
        m.register(&mut d, OLD_APP, "stable"),
        Ok(json!({"restart": false}))
    );
}

fn sha(b: &[u8]) -> String {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(b))
}

fn b64(b: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn desktop_begin(c: &mut Client, bytes: &[u8], length: u64, sig: &str) -> Result<Value, String> {
    c.request(&ClientMsg::DaemonStageBegin {
        version: NEW_APP.into(),
        build: release_build(),
        sha256: sha(bytes),
        length,
        signature: Some(sig.into()),
        artefact: Some(StageArtefact::Desktop),
        channel: None,
    })
}

/// 11: staging the Desktop build over the link: its size limit, the one slot, the checks at
/// commit, and the prepared build.
#[test]
fn staging_the_desktop_artefact() {
    let stub = GetStub::start();
    let m = Machine::new(&stub);
    let mut a = m.other(Role::Desktop);
    let app = appimage("staged");
    let sig = sign_app(&app, NEW_APP);
    // Nothing registered.
    prefix(
        &desktop_begin(&mut a, &app, app.len() as u64, &sig).unwrap_err(),
        UPDATE_DESKTOP_NONE,
    );
    let mut d = m.desktop(&m.app);
    m.register(&mut d, OLD_APP, "stable").unwrap();
    prefix(
        &desktop_begin(&mut a, &app, STAGE_DESKTOP_MAX_BYTES + 1, &sig).unwrap_err(),
        UPDATE_DESKTOP_NO_ROOM,
    );
    // Not newer than the registered Desktop.
    let e = a
        .request(&ClientMsg::DaemonStageBegin {
            version: OLD_APP.into(),
            build: release_build(),
            sha256: sha(&app),
            length: app.len() as u64,
            signature: Some(sign_app(&app, OLD_APP)),
            artefact: Some(StageArtefact::Desktop),
            channel: None,
        })
        .unwrap_err();
    assert_eq!(e, UPDATE_DESKTOP_NOT_NEWER);
    let begun = desktop_begin(&mut a, &app, app.len() as u64, &sig).unwrap();
    let stage: uuid::Uuid = serde_json::from_value(begun["stage"].clone()).unwrap();
    // One slot: another connection is busy.
    let mut b = m.other(Role::Desktop);
    assert_eq!(
        desktop_begin(&mut b, &app, app.len() as u64, &sig),
        Err(STAGE_BUSY.to_string())
    );
    a.request(&ClientMsg::DaemonStageChunk {
        stage,
        offset: 0,
        data: b64(&app),
    })
    .unwrap();
    assert_eq!(
        a.request(&ClientMsg::DaemonStageCommit { stage }),
        Ok(json!({"dir": NEW_APP}))
    );
    assert_eq!(fs::read(m.sib(".next")).unwrap(), app);
    assert_eq!(fs::read(&m.app).unwrap(), appimage("old"));
    assert!(!m.srv.stage_active());
    // A stage signed as another version fails its commit and prepares nothing new.
    fs::remove_file(m.sib(".next")).unwrap();
    let bad = sign_app(&app, "9.0.1");
    let begun = desktop_begin(&mut a, &app, app.len() as u64, &bad).unwrap();
    let stage: uuid::Uuid = serde_json::from_value(begun["stage"].clone()).unwrap();
    a.request(&ClientMsg::DaemonStageChunk {
        stage,
        offset: 0,
        data: b64(&app),
    })
    .unwrap();
    prefix(
        &a.request(&ClientMsg::DaemonStageCommit { stage })
            .unwrap_err(),
        UPDATE_DESKTOP_BAD_BUILD,
    );
    assert!(!m.sib(".next").exists());
    let root = xshell_core::server::server_root(&m.h.home());
    assert!(!fs::read_dir(&root).unwrap().flatten().any(|e| e
        .file_name()
        .to_string_lossy()
        .starts_with(".desktop.stage-")));
}

/// 12: the Desktop updates itself (it holds `~/.xshell/desktop.lock`): the machine update
/// is refused as busy and nothing changes.
#[test]
fn busy_desktop_lock_changes_nothing() {
    let stub = GetStub::start();
    let m = Machine::new(&stub);
    let mut d = m.desktop(&m.app);
    m.register(&mut d, OLD_APP, "stable").unwrap();
    serve(&stub, true, None);
    let lock = xshell_hostlink::desktop_install::try_lock(&m.h.home()).unwrap();
    let ino = m.ino();
    prefix(
        &update_latest(&mut d.c, true).unwrap_err(),
        UPDATE_DESKTOP_BUSY,
    );
    assert!(!m.sib(".next").exists());
    assert!(!daemon_installed(&m));
    assert_eq!(m.ino(), ino);
    drop(lock);
    // Prepared, then busy at the swap.
    serve(&stub, false, None);
    update_latest(&mut d.c, true).unwrap();
    let lock = xshell_hostlink::desktop_install::try_lock(&m.h.home()).unwrap();
    assert_eq!(
        d.c.request(&ClientMsg::DaemonDesktopApply {
            version: NEW_APP.into(),
            channel: None
        }),
        Err(UPDATE_DESKTOP_BUSY.to_string())
    );
    assert_eq!(m.ino(), ino);
    assert!(!xshell_hostlink::desktop_install::machine_update_open(
        &m.h.home()
    ));
    drop(lock);
}

const DEV_APP: &str = "9.0.0-rjw.1.dev.2612051045";

/// Amendment 16: an app update fits the channel it is applied for; an omitted channel is
/// stable, which never installs a dev build.
#[test]
fn dev_app_build_needs_the_dev_channel() {
    let stub = GetStub::start();
    let m = Machine::new(&stub);
    let mut d = m.desktop(&m.app);
    m.register(&mut d, OLD_APP, "dev").unwrap();
    let app = appimage("dev");
    let path = "/release/vdev/xshell-x86_64.AppImage";
    stub.body(
        "/dev/latest.json",
        json!({"version": DEV_APP, "platforms": {"linux-x86_64": {
            "url": format!("{}{path}", stub.url()), "signature": sign_app(&app, DEV_APP)}}})
        .to_string(),
    );
    stub.body(path, app.clone());
    stub.body("/dev/latest", format!("{VERSION}\n"));
    let r =
        d.c.request(&ClientMsg::DaemonUpdateLatest {
            channel: Some("dev".into()),
            machine: true,
        })
        .unwrap();
    assert_eq!(r["desktop"], json!(DEV_APP));
    let ino = m.ino();
    for channel in [None, Some("stable")] {
        let e =
            d.c.request(&ClientMsg::DaemonDesktopApply {
                version: DEV_APP.into(),
                channel: channel.map(String::from),
            })
            .unwrap_err();
        assert!(e.contains("dev build"), "{e}");
        assert_eq!(m.ino(), ino);
    }
    // The selected trial checks both parts too.
    let e =
        d.c.request(&ClientMsg::DaemonUpgradeSelected {
            version: VERSION.into(),
            build: release_build(),
            desktop: Some(DEV_APP.into()),
            channel: None,
        })
        .unwrap_err();
    assert!(e.contains("dev build"), "{e}");
    assert_eq!(
        d.c.request(&ClientMsg::DaemonDesktopApply {
            version: DEV_APP.into(),
            channel: Some("dev".into()),
        }),
        Ok(Value::Null)
    );
    assert_eq!(fs::read(&m.app).unwrap(), app);
}

/// Amendment 15: an app-only update whose completion fails is not answered as success; a
/// watcher completes it and the next update is not blocked.
#[test]
fn failed_app_only_completion_is_retried() {
    let stub = GetStub::start();
    let m = Machine::new(&stub);
    let mut d = m.desktop(&m.app);
    m.register(&mut d, OLD_APP, "stable").unwrap();
    serve(&stub, false, None);
    update_latest(&mut d.c, true).unwrap();
    xshell_hostlink::desktop_install::FAIL_FINISH
        .lock()
        .unwrap()
        .push((m.h.home(), 1));
    let e =
        d.c.request(&ClientMsg::DaemonDesktopApply {
            version: NEW_APP.into(),
            channel: None,
        })
        .unwrap_err();
    assert!(e.contains("could not be completed"), "{e}");
    // The watcher completes it: restart and the `.prev` gone.
    d.c.expect_msg("desktop.restart", restart_msg);
    assert!(!xshell_hostlink::desktop_install::machine_update_open(
        &m.h.home()
    ));
    assert!(!m.sib(".prev").exists());
    // The next update goes through.
    let newer = appimage("newer");
    stub.body(
        "/latest.json",
        latest_json(&stub, "9.1.0", &sign_app(&newer, "9.1.0")),
    );
    stub.body(APP_PATH, newer.clone());
    assert_eq!(
        update_latest(&mut d.c, true).unwrap()["desktop"],
        json!("9.1.0")
    );
    d.c.request(&ClientMsg::DaemonDesktopApply {
        version: "9.1.0".into(),
        channel: None,
    })
    .unwrap();
    assert_eq!(fs::read(&m.app).unwrap(), newer);
}

/// Amendment 13: a machine update finishing while a registration is in flight asks that
/// registration's connection to restart: in its answer or pushed after it, never lost.
#[test]
fn completion_racing_a_registration_still_restarts() {
    use std::sync::{Arc, Mutex};
    let stub = GetStub::start();
    let gate = Arc::new(Mutex::new(false));
    let g = gate.clone();
    let m = Machine::with(&stub, move |c| {
        c.test_hook = Some(xshelld::server::TestHook(Arc::new(move |_, point| {
            if matches!(point, xshelld::server::TestPoint::DesktopRegisterBeforeBind)
                && *g.lock().unwrap()
            {
                std::thread::sleep(Duration::from_millis(1500));
            }
            false
        })));
    });
    {
        let mut d = m.desktop(&m.app);
        m.register(&mut d, OLD_APP, "stable").unwrap();
        serve(&stub, false, None);
        update_latest(&mut d.c, true).unwrap();
    }
    // A Desktop registers (paused after its files) while the update completes.
    *gate.lock().unwrap() = true;
    let mut b = m.desktop(&m.app);
    let id = b.c.request_id();
    b.c.send(
        &ClientMsg::DaemonDesktopRegister {
            path: m.app.display().to_string(),
            version: OLD_APP.into(),
            channel: "stable".into(),
        },
        Some(id),
    );
    std::thread::sleep(Duration::from_millis(300));
    let mut c = m.other(Role::Desktop);
    c.request(&ClientMsg::DaemonDesktopApply {
        version: NEW_APP.into(),
        channel: None,
    })
    .unwrap();
    let answer = b.c.wait_res(id).unwrap();
    if answer["restart"] != json!(true) {
        b.c.expect_msg("desktop.restart", restart_msg);
    }
    // Once only.
    assert!(b
        .c
        .try_msg(Duration::from_millis(500), restart_msg)
        .is_none());
}
