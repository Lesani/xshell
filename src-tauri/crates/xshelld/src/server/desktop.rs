//! The Desktop installed beside this Daemon (Lesani/xshell#136, slice 4): its registration,
//! the version a hello and `daemon.desktop` report, and the end of a machine update (the
//! `desktop.restart` to the connection that registered the AppImage). The files are
//! `xshell_hostlink::desktop_install`'s; this is the Daemon's side.
//!
//! Registration is accepted only from this machine's own Desktop: a Desktop connection on the
//! local socket that is not the SSH bridge, whose peer process (`SO_PEERCRED`) is of this
//! Daemon's user and holds `APPIMAGE=<path>` in its environment. A process of the same user
//! is not a security boundary (it could replace the file directly); the check keeps a remote
//! Desktop and a stray `APPIMAGE` from choosing what this machine replaces.
//!
//! The version reported is the one at the registered path now: the new one as soon as a
//! machine update swapped it in (also while the Daemon is on trial), the old one again after
//! a rollback. Removing `.prev`, adopting the channel and the restart wait for acceptance.

use super::registry::Daemon;
use super::ConnId;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;
use xshell_protocol::msg::{DesktopRegistered, ServerMsg};

/// How often a waiting machine update is reconciled (its Daemon trial is judged by the
/// watchdog; this only notices the outcome).
#[cfg(unix)]
const WATCH_EVERY: Duration = Duration::from_millis(250);

/// The Daemon's view of the installed Desktop.
#[derive(Default)]
pub(crate) struct DesktopState {
    /// The version last announced (`None` inside: none registered).
    last: Mutex<Option<Option<String>>>,
    /// The connection that registered the AppImage last, and its path.
    registered: Mutex<Option<(ConnId, PathBuf)>>,
    #[cfg_attr(not(unix), allow(dead_code))]
    watching: std::sync::atomic::AtomicBool,
    /// Amendment 13: a registration (its files, its connection, its answer) and the restart
    /// decision of a finished machine update never interleave.
    order: Mutex<()>,
}

/// Whether this Daemon takes machine updates (`daemon.update-machine`).
pub(crate) fn offered(d: &Daemon) -> bool {
    super::conn::offered(&d.cfg, xshell_protocol::cap::DAEMON_UPDATE_MACHINE)
}

/// The version of the Desktop at the registered path now, when it is valid.
pub(crate) fn installed(d: &Daemon) -> Option<String> {
    #[cfg(unix)]
    {
        xshell_hostlink::desktop_install::installed(&d.cfg.home).map(|v| v.to_string())
    }
    #[cfg(not(unix))]
    {
        let _ = d;
        None
    }
}

/// `Hello.desktop`.
pub(crate) fn hello_version(d: &Daemon) -> Option<String> {
    offered(d).then(|| installed(d)).flatten()
}

/// Announce the installed version to the Desktop connections that understand it, when it
/// changed since the last announcement.
pub(crate) fn announce(d: &Daemon) {
    if !offered(d) {
        return;
    }
    let now = installed(d);
    {
        let mut last = d.desktop.last.lock().unwrap();
        if last.as_ref() == Some(&now) {
            return;
        }
        *last = Some(now.clone());
    }
    let Some(f) = super::registry::frame(&ServerMsg::DaemonDesktop { version: now }) else {
        return;
    };
    let reg = d.reg.lock().unwrap();
    for p in reg.conns.values() {
        if p.role == super::Role::Desktop && p.machine {
            p.ob.push_control(f.clone());
        }
    }
}

/// The peer process of a local connection: its pid and uid.
pub(crate) type Cred = (i32, u32);

/// `daemon.desktop-register`, answered through `answer` while no restart decision can run
/// (amendment 13): a restart decided meanwhile is in this answer or pushed after it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn register(
    d: &Arc<Daemon>,
    conn: ConnId,
    local: bool,
    cred: Option<Cred>,
    path: &str,
    version: &str,
    channel: &str,
    answer: impl FnOnce(Result<DesktopRegistered, String>),
) {
    let order = d.desktop.order.lock().unwrap();
    let r = register_locked(d, conn, local, cred, path, version, channel);
    let ok = r.is_ok();
    answer(r);
    drop(order);
    if ok {
        announce(d);
    }
}

fn register_locked(
    d: &Arc<Daemon>,
    conn: ConnId,
    local: bool,
    cred: Option<Cred>,
    path: &str,
    version: &str,
    channel: &str,
) -> Result<DesktopRegistered, String> {
    use xshell_protocol::msg::DESKTOP_REGISTER_REFUSED;
    if !offered(d) {
        return Err("this xshelld does not update the xshell app".into());
    }
    if !local {
        return Err(format!(
            "{DESKTOP_REGISTER_REFUSED}: not a local connection"
        ));
    }
    let claimed = semver::Version::parse(version).map_err(|e| e.to_string())?;
    xshell_release::Channel::parse(channel)
        .ok_or_else(|| format!("unknown release channel {channel:?}"))?;
    let path = PathBuf::from(path);
    if !path.is_absolute() {
        return Err(format!("{DESKTOP_REGISTER_REFUSED}: not an absolute path"));
    }
    let (pid, uid) = cred.ok_or_else(|| format!("{DESKTOP_REGISTER_REFUSED}: unknown peer"))?;
    if uid != own_uid() {
        return Err(format!("{DESKTOP_REGISTER_REFUSED}: another user"));
    }
    if peer_appimage(pid).as_deref() != Some(path.as_path()) {
        return Err(format!(
            "{DESKTOP_REGISTER_REFUSED}: the process does not run that AppImage"
        ));
    }
    let out = register_files(d, &path, &claimed, channel)?;
    d.test_point(
        uuid::Uuid::nil(),
        super::TestPoint::DesktopRegisterBeforeBind,
    );
    {
        let mut reg = d.reg.lock().unwrap();
        for (id, p) in reg.conns.iter_mut() {
            if *id == conn {
                p.desktop_path = Some(path.clone());
            } else if p.desktop_path.as_deref() == Some(path.as_path()) {
                p.desktop_path = None;
            }
        }
        *d.desktop.registered.lock().unwrap() = Some((conn, path.clone()));
    }
    crate::log!(
        "INFO",
        "xshell app registered: {} ({}){}",
        path.display(),
        out.version,
        if out.restart {
            "; asked to restart"
        } else {
            ""
        }
    );
    Ok(DesktopRegistered {
        adopt_channel: out.adopt_channel,
        restart: out.restart,
    })
}

#[cfg(unix)]
fn register_files(
    d: &Daemon,
    path: &Path,
    claimed: &semver::Version,
    channel: &str,
) -> Result<xshell_hostlink::desktop_install::RegisterOutcome, String> {
    xshell_hostlink::desktop_install::register(&d.cfg.home, path, claimed, channel)
        .map_err(|e| format!("{}: {e}", xshell_protocol::msg::DESKTOP_REGISTER_REFUSED))
}

#[cfg(not(unix))]
fn register_files(
    _d: &Daemon,
    _path: &Path,
    _claimed: &semver::Version,
    _channel: &str,
) -> Result<xshell_hostlink::desktop_install::RegisterOutcome, String> {
    Err("Linux only".into())
}

#[cfg(unix)]
fn own_uid() -> u32 {
    unsafe { libc::getuid() }
}

#[cfg(not(unix))]
fn own_uid() -> u32 {
    u32::MAX
}

/// The `APPIMAGE` in process `pid`'s environment (as it was started).
#[cfg(target_os = "linux")]
fn peer_appimage(pid: i32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let env = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    env.split(|b| *b == 0)
        .find_map(|kv| kv.strip_prefix(b"APPIMAGE="))
        .filter(|v| !v.is_empty())
        .map(|v| PathBuf::from(std::ffi::OsStr::from_bytes(v)))
}

#[cfg(not(target_os = "linux"))]
fn peer_appimage(_pid: i32) -> Option<PathBuf> {
    None
}

/// A connection closed.
pub(crate) fn drop_conn(d: &Daemon, conn: ConnId) {
    let mut r = d.desktop.registered.lock().unwrap();
    if r.as_ref().is_some_and(|(c, _)| *c == conn) {
        *r = None;
    }
}

/// A machine update finished: ask the connection that registered the AppImage to restart
/// into it, once per installed file. When it is not connected, its next registration is
/// answered `restart` instead.
#[cfg(unix)]
pub(crate) fn finished(d: &Daemon, f: &xshell_hostlink::desktop_install::Finished) {
    announce(d);
    let Some(frame) = super::registry::frame(&ServerMsg::DesktopRestart {
        channel: f.channel.clone(),
    }) else {
        return;
    };
    let _order = d.desktop.order.lock().unwrap();
    // A registration that answered `restart` for this file already had it (amendment 13).
    let Some(path) = xshell_hostlink::desktop_install::registration(&d.cfg.home)
        .filter(|r| r.id == f.installed && r.restart_sent != Some(f.installed))
        .map(|r| r.path)
    else {
        return;
    };
    let target = d.desktop.registered.lock().unwrap().clone();
    let sent = {
        let reg = d.reg.lock().unwrap();
        target
            .filter(|(_, p)| *p == path)
            .and_then(|(c, _)| reg.conns.get(&c))
            .filter(|p| p.desktop_path.as_deref() == Some(path.as_path()))
            .is_some_and(|p| p.ob.push_control(frame))
    };
    if sent {
        if let Err(e) =
            xshell_hostlink::desktop_install::mark_restart_sent(&d.cfg.home, f.installed)
        {
            crate::log!("WARN", "cannot record the xshell app restart: {e}");
        }
        crate::log!(
            "INFO",
            "xshell app {} installed; asked it to restart",
            f.version
        );
    } else {
        crate::log!(
            "INFO",
            "xshell app {} installed; it restarts at its next registration",
            f.version
        );
    }
}

/// At every start (amendment 6): recover an open machine update by its phase, and watch one
/// still waiting for its Daemon trial.
pub(crate) fn on_start(d: &Arc<Daemon>) {
    #[cfg(unix)]
    {
        use xshell_hostlink::desktop_install::{reconcile, Reconciled};
        let r = reconcile(&d.cfg.home, &crate::upgrade::own_dir());
        match r {
            Reconciled::Nothing => {}
            Reconciled::Restored => {
                crate::log!(
                    "WARN",
                    "machine update: the previous xshell app was put back"
                )
            }
            Reconciled::Finished(f) => finished(d, &f),
            Reconciled::Waiting => watch(d),
        }
        *d.desktop.last.lock().unwrap() = Some(installed(d));
    }
    #[cfg(not(unix))]
    let _ = d;
}

/// Reconcile until the machine update waiting for this Daemon's trial is finished or put
/// back.
#[cfg(unix)]
pub(crate) fn watch(d: &Arc<Daemon>) {
    use std::sync::atomic::Ordering;
    if d.desktop.watching.swap(true, Ordering::SeqCst) {
        return;
    }
    let w = Arc::downgrade(d);
    let spawned = std::thread::Builder::new()
        .name("machine-update".into())
        .spawn(move || {
            use xshell_hostlink::desktop_install::{reconcile, Reconciled};
            loop {
                std::thread::sleep(WATCH_EVERY);
                let Some(d) = w.upgrade() else { return };
                if d.exiting.load(Ordering::SeqCst) {
                    d.desktop.watching.store(false, Ordering::SeqCst);
                    return;
                }
                match reconcile(&d.cfg.home, &crate::upgrade::own_dir()) {
                    Reconciled::Waiting => continue,
                    Reconciled::Finished(f) => {
                        crate::log!("INFO", "machine update: accepted");
                        finished(&d, &f)
                    }
                    Reconciled::Restored => {
                        crate::log!(
                            "WARN",
                            "machine update: the previous xshell app was put back"
                        );
                        announce(&d)
                    }
                    Reconciled::Nothing => announce(&d),
                }
                d.desktop.watching.store(false, Ordering::SeqCst);
                return;
            }
        });
    if spawned.is_err() {
        d.desktop.watching.store(false, Ordering::SeqCst);
    }
}

/// Amendment 16: every part of a machine update fits the Release Channel it is applied for;
/// an omitted channel is stable, which never installs a dev build.
pub(crate) fn check_channel(
    channel: Option<&str>,
    versions: &[&semver::Version],
) -> Result<xshell_release::Channel, String> {
    let ch = match channel {
        None => xshell_release::Channel::Stable,
        Some(c) => xshell_release::Channel::parse(c)
            .ok_or_else(|| format!("unknown release channel {c:?}"))?,
    };
    if ch == xshell_release::Channel::Stable {
        if let Some(v) = versions.iter().find(|v| xshell_release::is_dev_version(v)) {
            return Err(format!(
                "xshell {v} is a dev build; the stable channel does not install it"
            ));
        }
    }
    Ok(ch)
}

/// `daemon.desktop-apply`: replace the registered Desktop with the build prepared for
/// `version`, without a Daemon update, and finish at once (there is no trial to wait for).
pub(crate) fn apply(
    d: &Arc<Daemon>,
    who: super::staging::Requester,
    version: &str,
    channel: Option<&str>,
) -> Result<(), String> {
    if !offered(d) {
        return Err("this xshelld does not update the xshell app".into());
    }
    let to = semver::Version::parse(version).map_err(|e| e.to_string())?;
    check_channel(channel, &[&to])?;
    super::staging::authorized(d, who)?;
    #[cfg(unix)]
    {
        use xshell_hostlink::desktop_install;
        if xshell_hostlink::trial::open(&d.cfg.home) {
            return Err(xshell_protocol::msg::UPDATE_ON_TRIAL.into());
        }
        desktop_install::apply(&d.cfg.home, &to, channel, None).map_err(|e| e.to_string())?;
        // The new version is reported right after the swap.
        announce(d);
        match desktop_install::finish(&d.cfg.home) {
            Ok(Some(f)) => finished(d, &f),
            Ok(None) => {}
            // Amendment 15: the record stays and a watcher finishes it; this is no success.
            Err(e) => {
                crate::log!("ERROR", "machine update: cannot finish: {e}; retrying");
                watch(d);
                return Err(format!(
                    "the xshell app was replaced but the update could not be completed yet ({e}); it completes shortly"
                ));
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (to, who);
        Err("Linux only".into())
    }
}
