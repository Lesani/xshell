//! Owner updates (Lesani/xshell#137, slice 5): on Windows the machine's xshell is updated by
//! the Desktop that runs this Daemon (`serve --gui-bound --owner-updates`), through its
//! installer. Another Desktop asks this Daemon; the Daemon hands each step to its owner.
//!
//! One operation at a time, owned by the requesting connection (amendment 8):
//!
//! 1. Prepare: `daemon.update-latest {channel}` (the owner checks the channel's
//!    `latest.json`, downloads and verifies the installer), or the commit of a
//!    `windows-installer` stage (the owner verifies the installer the requester sent). The
//!    Daemon pushes `desktop.update {op, channel, staged?}` to the owner connection and waits
//!    for its `desktop.update-result` (at most `Config::owner_wait`).
//! 2. A `ready` answer keeps the operation, bound to that connection, its channel and the
//!    version, for `Config::owner_ready_hold`; the stage slot stays taken meanwhile. Any
//!    other answer ends it.
//! 3. Commit: `daemon.update-commit {op, version}` from the same connection, for the same
//!    version, still allowed on the bound channel (omitted: stable) and newer than this
//!    Daemon; the requester is checked again, the records saved, the Daemon frozen; the
//!    answer is queued, then `desktop.update-commit {op}` is pushed to the owner, which
//!    installs and exits (its orderly exit drains both).
//!
//! Nothing here touches the installed Desktop: the owner does, under its own lock, and
//! checks its installed version again (amendment 7).

use super::registry::Daemon;
use super::staging::{authorized, Reply, Requester};
use super::ConnId;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;
use uuid::Uuid;
use xshell_protocol::msg::{
    OwnerOutcome, ServerMsg, StagedInstaller, UpdateLatest, OWNER_UPDATE_UNAVAILABLE,
    OWNER_UPDATE_UNKNOWN, STAGE_BUSY, UPDATE_DESKTOP_BAD_BUILD, UPDATE_DESKTOP_BUSY,
    UPDATE_DESKTOP_NOT_NEWER, UPDATE_LATEST_BAD_BUILD, UPDATE_LATEST_NO_BUILD,
    UPDATE_LATEST_UNREACHABLE,
};
use xshell_release::Channel;

/// Where verified installers wait for the owner (under the server root).
pub(crate) const STAGED_DIR: &str = "desktop-staged";
/// The installer's file name there.
pub(crate) const INSTALLER_FILE: &str = "xshell-windows-x86_64-setup.exe";

#[derive(Debug, Clone, PartialEq)]
enum Phase {
    /// Waiting for the owner's answer.
    Preparing,
    /// The owner holds the installer of `version`.
    Ready { version: String, until: Instant },
    /// `desktop.update-commit` was pushed to owner connection `owner`; its acknowledgement
    /// is awaited until `until` (amendment 12).
    Committed { owner: ConnId, until: Instant },
    /// The owner acknowledged and starts the installer: the machine restarts.
    Acked,
}

impl Phase {
    /// Committed (acknowledged or not): no longer the requester's to drop.
    fn committed(&self) -> bool {
        matches!(self, Phase::Committed { .. } | Phase::Acked)
    }
}

struct Op {
    id: Uuid,
    who: Requester,
    channel: Channel,
    phase: Phase,
    /// The owner's answer while `Preparing`.
    outcome: Option<Result<OwnerOutcome, String>>,
    /// The staged installer's directory, removed when the operation ends.
    staged: Option<PathBuf>,
}

/// The Daemon's one owner update.
#[derive(Default)]
pub(crate) struct OwnerUpdates {
    op: Mutex<Option<Op>>,
    cv: Condvar,
}

impl OwnerUpdates {
    /// Whether an operation holds the slot (a ready one past its hold is released here).
    pub(crate) fn busy(&self) -> bool {
        let mut op = self.op.lock().unwrap();
        expire(&mut op);
        op.is_some()
    }
}

/// A ready operation whose hold ran out ends.
fn expire(op: &mut Option<Op>) {
    if let Some(Op {
        phase: Phase::Ready { until, .. },
        staged,
        ..
    }) = op.as_ref()
    {
        if *until <= Instant::now() {
            remove_staged(staged.as_deref());
            *op = None;
        }
    }
}

fn remove_staged(dir: Option<&Path>) {
    if let Some(d) = dir {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// The owning Desktop's connection, if it is connected.
fn owner_conn(d: &Daemon) -> Option<(ConnId, Arc<super::outbox::Outbox>)> {
    let reg = d.reg.lock().unwrap();
    reg.conns
        .iter()
        .find(|(_, p)| p.owner)
        .map(|(id, p)| (*id, p.ob.clone()))
}

/// Whether the owning Desktop is connected.
pub(crate) fn owner_connected(d: &Daemon) -> bool {
    owner_conn(d).is_some()
}

/// Parse a requested channel (absent: stable).
pub(crate) fn parse_channel(channel: Option<&str>) -> Result<Channel, String> {
    match channel {
        None => Ok(Channel::Stable),
        Some(c) => Channel::parse(c).ok_or_else(|| format!("unknown release channel {c:?}")),
    }
}

/// Whether `version` may be installed over `current` on `channel`: strictly newer, and
/// never a dev build on stable.
pub(crate) fn allowed(current: &str, channel: Channel, version: &str) -> Result<(), String> {
    let v = semver::Version::parse(version).map_err(|e| e.to_string())?;
    let cur = semver::Version::parse(current).map_err(|e| e.to_string())?;
    if channel == Channel::Stable && xshell_release::is_dev_version(&v) {
        return Err(format!(
            "{version} is a dev build and the channel is stable"
        ));
    }
    if !v.cmp_precedence(&cur).is_gt() {
        return Err(format!(
            "{UPDATE_DESKTOP_NOT_NEWER}: {version} is not newer than {current}"
        ));
    }
    Ok(())
}

/// The answer to an owner `daemon.update-latest` for the owner's `outcome` (pure).
pub(crate) fn map_latest(
    current: &str,
    channel: Channel,
    op: Uuid,
    outcome: Result<OwnerOutcome, String>,
) -> Result<UpdateLatest, String> {
    let answer = |current_: bool, version: String, op: Option<Uuid>| UpdateLatest {
        current: current_,
        version,
        build: None,
        dir: None,
        desktop: None,
        owner: true,
        op,
    };
    match outcome? {
        OwnerOutcome::Current { version } => Ok(answer(true, version, None)),
        OwnerOutcome::Ready { version } => match allowed(current, channel, &version) {
            Ok(()) => Ok(answer(false, version, Some(op))),
            Err(e) => Err(format!("{UPDATE_LATEST_BAD_BUILD}: {e}")),
        },
        OwnerOutcome::Unreachable => Err(UPDATE_LATEST_UNREACHABLE.into()),
        OwnerOutcome::NoBuild => Err(UPDATE_LATEST_NO_BUILD.into()),
        // The xshell app refused the installer it downloaded: the requester says so in the
        // app's words (update.desktopBad), as for a staged installer.
        OwnerOutcome::Bad { detail } => Err(format!(
            "{UPDATE_DESKTOP_BAD_BUILD}: {}",
            detail.as_deref().unwrap_or("refused by the xshell app")
        )),
        OwnerOutcome::Busy => Err(UPDATE_DESKTOP_BUSY.into()),
        OwnerOutcome::Failed { detail } => Err(format!(
            "the xshell app could not prepare the update: {}",
            detail.as_deref().unwrap_or("unknown error")
        )),
    }
}

/// The commit answer of a `windows-installer` stage of `version` for the owner's `outcome`
/// (pure): `Ok` only when the owner holds exactly that version.
pub(crate) fn map_staged(
    current: &str,
    channel: Channel,
    version: &str,
    outcome: Result<OwnerOutcome, String>,
) -> Result<(), String> {
    match outcome? {
        OwnerOutcome::Ready { version: v } if v == version => {
            allowed(current, channel, &v).map_err(|e| format!("{UPDATE_DESKTOP_BAD_BUILD}: {e}"))
        }
        OwnerOutcome::Ready { version: v } => Err(format!(
            "{UPDATE_DESKTOP_BAD_BUILD}: the xshell app read version {v}, not {version}"
        )),
        OwnerOutcome::Current { .. } => Err(UPDATE_DESKTOP_NOT_NEWER.into()),
        OwnerOutcome::Bad { detail } | OwnerOutcome::Failed { detail } => Err(format!(
            "{UPDATE_DESKTOP_BAD_BUILD}: {}",
            detail.as_deref().unwrap_or("refused by the xshell app")
        )),
        OwnerOutcome::Busy => Err(UPDATE_DESKTOP_BUSY.into()),
        OwnerOutcome::Unreachable | OwnerOutcome::NoBuild => Err(format!(
            "{UPDATE_DESKTOP_BAD_BUILD}: unexpected answer from the xshell app"
        )),
    }
}

/// Open an operation for `who` and ask the owner to prepare it; wait for the answer.
/// `from_stage`: called from a stage's commit, which holds the stage slot itself. The
/// operation stays open only when the owner answered `ready`.
pub(crate) fn prepare(
    d: &Arc<Daemon>,
    who: Requester,
    channel: Channel,
    staged: Option<(StagedInstaller, PathBuf)>,
    from_stage: bool,
) -> (Uuid, Result<OwnerOutcome, String>) {
    let id = Uuid::new_v4();
    let o = &d.owner_updates;
    let staged_dir = staged.as_ref().map(|(_, dir)| dir.clone());
    let fail = |e: String| {
        remove_staged(staged_dir.as_deref());
        (id, Err(e))
    };
    {
        let mut op = o.op.lock().unwrap();
        expire(&mut op);
        if op.is_some() || (!from_stage && d.staging.active()) {
            return fail(STAGE_BUSY.into());
        }
        let Some((owner_id, ob)) = owner_conn(d) else {
            return fail(OWNER_UPDATE_UNAVAILABLE.into());
        };
        let Some(f) = super::registry::frame(&ServerMsg::DesktopUpdate {
            op: id,
            channel: channel.as_str().into(),
            staged: staged.as_ref().map(|(s, _)| s.clone()),
        }) else {
            return fail("cannot encode the request".into());
        };
        *op = Some(Op {
            id,
            who,
            channel,
            phase: Phase::Preparing,
            outcome: None,
            staged: staged_dir.clone(),
        });
        let pushed = ob.push_control(f);
        crate::log!(
            "INFO",
            "owner update {id}: asked the xshell app (conn {owner_id}) to prepare ({}){}",
            channel.as_str(),
            if pushed {
                ""
            } else {
                "; the push was not taken"
            }
        );
    }
    let deadline = Instant::now() + d.cfg.owner_wait;
    let mut op = o.op.lock().unwrap();
    loop {
        let Some(cur) = op.as_mut().filter(|c| c.id == id) else {
            // Ended meanwhile (the requester or the owner disconnected).
            remove_staged(staged_dir.as_deref());
            return (id, Err(OWNER_UPDATE_UNAVAILABLE.into()));
        };
        if let Some(r) = cur.outcome.take() {
            let ready = matches!(r, Ok(OwnerOutcome::Ready { .. }));
            if let (true, Ok(OwnerOutcome::Ready { version })) = (ready, &r) {
                cur.phase = Phase::Ready {
                    version: version.clone(),
                    until: Instant::now() + d.cfg.owner_ready_hold,
                };
                // The owner holds the bytes now; the file is no longer needed.
                remove_staged(staged_dir.as_deref());
                cur.staged = None;
            } else {
                remove_staged(staged_dir.as_deref());
                *op = None;
            }
            return (id, r);
        }
        let now = Instant::now();
        if now >= deadline {
            remove_staged(staged_dir.as_deref());
            *op = None;
            return (
                id,
                Err("the xshell app on this machine did not answer in time".into()),
            );
        }
        op = o.cv.wait_timeout(op, deadline - now).unwrap().0;
    }
}

/// `daemon.update-latest` on an owner-update Daemon: answered from a worker thread.
pub(crate) fn update_latest(d: &Arc<Daemon>, who: Requester, channel: Option<&str>, reply: Reply) {
    let channel = match parse_channel(channel) {
        Ok(c) => c,
        Err(e) => return reply(Err(e)),
    };
    if let Err(e) = authorized(d, who) {
        return reply(Err(e));
    }
    let d2 = d.clone();
    let reply = Arc::new(Mutex::new(Some(reply)));
    let r2 = reply.clone();
    let spawned = std::thread::Builder::new()
        .name("owner-update".into())
        .spawn(move || {
            let (op, outcome) = prepare(&d2, who, channel, None, false);
            let r = map_latest(env!("CARGO_PKG_VERSION"), channel, op, outcome);
            if let Err(e) = &r {
                // A ready answer this Daemon does not allow ends the operation too.
                abandon(&d2, op);
                crate::log!("WARN", "owner update {op}: {e}");
            }
            if let Some(reply) = r2.lock().unwrap().take() {
                reply(r.map(|u| json!(u)));
            }
        });
    if let Err(e) = spawned {
        if let Some(reply) = reply.lock().unwrap().take() {
            reply(Err(e.to_string()));
        }
    }
}

/// End operation `id` unless it was committed (a refused ready answer).
pub(crate) fn abandon(d: &Daemon, id: Uuid) {
    let mut op = d.owner_updates.op.lock().unwrap();
    if op
        .as_ref()
        .is_some_and(|c| c.id == id && !c.phase.committed())
    {
        if let Some(c) = op.take() {
            remove_staged(c.staged.as_deref());
        }
    }
}

/// `desktop.update-result` from connection `conn`.
pub(crate) fn result(
    d: &Daemon,
    conn: ConnId,
    id: Uuid,
    outcome: OwnerOutcome,
) -> Result<(), String> {
    let owner = d
        .reg
        .lock()
        .unwrap()
        .conns
        .get(&conn)
        .is_some_and(|p| p.owner);
    if !owner {
        return Err("only the xshell app that runs this xshelld answers updates".into());
    }
    let mut op = d.owner_updates.op.lock().unwrap();
    match op.as_mut() {
        Some(cur) if cur.id == id && cur.phase == Phase::Preparing && cur.outcome.is_none() => {
            cur.outcome = Some(Ok(outcome));
            d.owner_updates.cv.notify_all();
            Ok(())
        }
        _ => Err(OWNER_UPDATE_UNKNOWN.into()),
    }
}

/// `daemon.update-commit`: see the module header, step 3. On `Ok` the caller queues the
/// requester's answer, then calls [`CommitPush::send`]: the owner is told only after the
/// answer is queued, and its orderly exit drains both connections.
pub(crate) fn commit(
    d: &Arc<Daemon>,
    who: Requester,
    id: Uuid,
    version: &str,
) -> Result<CommitPush, String> {
    let o = &d.owner_updates;
    let mut op = o.op.lock().unwrap();
    expire(&mut op);
    let channel = match op.as_ref() {
        Some(Op {
            id: oid,
            who: owner_of,
            phase: Phase::Ready { version: v, .. },
            channel,
            ..
        }) if *oid == id && owner_of.conn == who.conn && v == version => *channel,
        _ => return Err(OWNER_UPDATE_UNKNOWN.into()),
    };
    // The channel's rule again, at the moment it counts (omitted channel: stable).
    allowed(env!("CARGO_PKG_VERSION"), channel, version)?;
    authorized(d, who)?;
    let (owner, ob) = owner_conn(d).ok_or(OWNER_UPDATE_UNAVAILABLE)?;
    let f = super::registry::frame(&ServerMsg::DesktopUpdateCommit { op: id })
        .ok_or("cannot encode the request")?;
    // Reported sessions are linked before the last word on disk.
    let _settled = super::session_link::settle_all(d);
    {
        let mut reg = d.reg.lock().unwrap();
        if reg.frozen || d.exiting.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("daemon update busy".into());
        }
        // The last word on disk before the owner exits and the Terminals end.
        d.try_persist(&reg)?;
        d.freeze(&mut reg);
    }
    if let Some(cur) = op.as_mut() {
        cur.phase = Phase::Committed {
            owner,
            until: Instant::now() + d.cfg.owner_ack_wait,
        };
    }
    crate::log!("INFO", "owner update {id}: installing xshell {version}");
    Ok(CommitPush {
        d: d.clone(),
        id,
        ob,
        f,
    })
}

/// The `desktop.update-commit` for the owner, sent after the requester's answer.
pub(crate) struct CommitPush {
    d: Arc<Daemon>,
    id: Uuid,
    ob: Arc<super::outbox::Outbox>,
    f: Arc<[u8]>,
}

impl CommitPush {
    /// Push the commit and watch for its acknowledgement (amendment 12): a push the owner's
    /// connection no longer takes, a closed owner connection or no acknowledgement in time
    /// ends the operation and thaws the registry.
    pub(crate) fn send(self) {
        let CommitPush { d, id, ob, f } = self;
        if !ob.push_control(f) {
            crate::log!(
                "WARN",
                "owner update {id}: the commit could not be delivered"
            );
            return give_up(&d, id);
        }
        let watcher = d.clone();
        let spawned = std::thread::Builder::new()
            .name("owner-update-ack".into())
            .spawn(move || watch_ack(&watcher, id));
        if spawned.is_err() {
            give_up(&d, id);
        }
    }
}

/// Wait until operation `id` is acknowledged, or give up at its deadline or once it is gone.
fn watch_ack(d: &Arc<Daemon>, id: Uuid) {
    let o = &d.owner_updates;
    let mut op = o.op.lock().unwrap();
    loop {
        match op.as_ref() {
            Some(Op {
                id: oid,
                phase: Phase::Committed { until, .. },
                ..
            }) if *oid == id => {
                let now = Instant::now();
                if now >= *until {
                    drop(op);
                    crate::log!("WARN", "owner update {id}: not acknowledged in time");
                    return give_up(d, id);
                }
                let wait = *until - now;
                op = o.cv.wait_timeout(op, wait).unwrap().0;
            }
            // Acknowledged: the owner installs and exits, the Daemon with it.
            Some(Op {
                id: oid,
                phase: Phase::Acked,
                ..
            }) if *oid == id => return,
            // Ended (the owner's connection closed): `drop_conn` thawed already.
            _ => return,
        }
    }
}

/// End committed operation `id` unacknowledged and thaw the registry: the machine keeps
/// running its current build.
fn give_up(d: &Daemon, id: Uuid) {
    {
        let mut op = d.owner_updates.op.lock().unwrap();
        match op.as_ref() {
            Some(c) if c.id == id && matches!(c.phase, Phase::Committed { .. }) => *op = None,
            _ => return,
        }
        d.owner_updates.cv.notify_all();
    }
    thaw(d);
}

fn thaw(d: &Daemon) {
    if !d.exiting.load(std::sync::atomic::Ordering::SeqCst) {
        let mut reg = d.reg.lock().unwrap();
        reg.frozen = false;
        d.fence_replies(false);
        super::session_link::readmit(d, &reg);
        drop(reg);
        // The replies paused by the freeze go on.
        d.replies.kick_all();
        crate::log!(
            "INFO",
            "owner update ended without installing; serving again"
        );
    }
}

/// `desktop.update-ack` from connection `conn`: only the owner connection the commit went to,
/// for that operation.
pub(crate) fn ack(d: &Daemon, conn: ConnId, id: Uuid) -> Result<(), String> {
    let mut op = d.owner_updates.op.lock().unwrap();
    match op.as_mut() {
        Some(c) if c.id == id && c.phase_owner() == Some(conn) => {
            c.phase = Phase::Acked;
            d.owner_updates.cv.notify_all();
            crate::log!(
                "INFO",
                "owner update {id}: acknowledged by the owner (desktop.update-ack)"
            );
            Ok(())
        }
        _ => Err(OWNER_UPDATE_UNKNOWN.into()),
    }
}

impl Op {
    fn phase_owner(&self) -> Option<ConnId> {
        match self.phase {
            Phase::Committed { owner, .. } => Some(owner),
            _ => None,
        }
    }
}

/// Connection `conn` closed: an operation it asked for ends (unless committed), and the
/// owner leaving ends a preparation.
pub(crate) fn drop_conn(d: &Daemon, conn: ConnId) {
    let mut op = d.owner_updates.op.lock().unwrap();
    let Some(cur) = op.as_mut() else {
        return;
    };
    match cur.phase {
        Phase::Acked => return,
        // The owner's connection closed before it acknowledged: thaw (amendment 12).
        Phase::Committed { owner, .. } => {
            if owner == conn {
                *op = None;
                d.owner_updates.cv.notify_all();
                drop(op);
                crate::log!(
                    "WARN",
                    "owner update: the owner left before it acknowledged"
                );
                thaw(d);
            }
            return;
        }
        _ => {}
    }
    if cur.who.conn == conn || !owner_connected(d) {
        remove_staged(cur.staged.as_deref());
        *op = None;
        d.owner_updates.cv.notify_all();
    }
}

/// The directory a verified installer of `version` waits in for the owner (created
/// private; an older one of that version is removed first).
pub(crate) fn staged_dir(home: &Path, version: &str) -> std::io::Result<PathBuf> {
    if !xshell_core::server::valid_dir_name(version) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid version {version:?}"),
        ));
    }
    let root = staged_root(home)?;
    let dir = root.join(version);
    let _ = std::fs::remove_dir_all(&dir);
    make_private_dir(&dir)?;
    Ok(dir)
}

fn staged_root(home: &Path) -> std::io::Result<PathBuf> {
    #[cfg(windows)]
    let root = xshell_core::server::windows_server_root(home)?.join(STAGED_DIR);
    #[cfg(not(windows))]
    let root = xshell_core::server::server_root(home).join(STAGED_DIR);
    make_private_dir(&root)?;
    Ok(root)
}

#[cfg(windows)]
fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    xshell_core::private_fs::ensure_dir(dir)?;
    xshell_core::server::no_reparse(dir)
}

#[cfg(not(windows))]
fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if let Some(parent) = dir.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let m = std::fs::symlink_metadata(dir)?;
            if !m.is_dir() {
                return Err(std::io::Error::other("not a directory"));
            }
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        }
        Err(e) => Err(e),
    }
}

/// At start in owner mode: installers left over from an earlier run are removed (the owner
/// read them into memory; the installer runs from its own temporary copy).
pub(crate) fn sweep(d: &Daemon) {
    if !super::conn::owner_mode(&d.cfg) {
        return;
    }
    #[cfg(windows)]
    let root = xshell_core::server::windows_server_root(&d.cfg.home).map(|r| r.join(STAGED_DIR));
    #[cfg(not(windows))]
    let root: std::io::Result<PathBuf> =
        Ok(xshell_core::server::server_root(&d.cfg.home).join(STAGED_DIR));
    if let Ok(root) = root {
        if std::fs::symlink_metadata(&root).is_ok_and(|m| m.is_dir()) {
            let _ = std::fs::remove_dir_all(&root);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CUR: &str = "1.6.0";

    #[test]
    fn allowed_is_newer_and_no_dev_on_stable() {
        assert!(allowed(CUR, Channel::Stable, "1.7.0").is_ok());
        assert!(allowed(CUR, Channel::Dev, "1.7.0-a.dev.2612051200").is_ok());
        assert!(allowed(CUR, Channel::Stable, "1.7.0-a.dev.2612051200").is_err());
        for older in ["1.6.0", "1.5.9", "1.6.0-rc.1"] {
            assert!(allowed(CUR, Channel::Dev, older).is_err(), "{older}");
        }
        assert!(allowed(CUR, Channel::Dev, "garbage").is_err());
    }

    #[test]
    fn latest_outcomes_map_to_the_update_latest_answers() {
        let op = Uuid::new_v4();
        let ok = map_latest(
            CUR,
            Channel::Stable,
            op,
            Ok(OwnerOutcome::Ready {
                version: "1.7.0".into(),
            }),
        )
        .unwrap();
        assert!(ok.owner && !ok.current && ok.op == Some(op) && ok.build.is_none());
        let cur = map_latest(
            CUR,
            Channel::Stable,
            op,
            Ok(OwnerOutcome::Current {
                version: CUR.into(),
            }),
        )
        .unwrap();
        assert!(cur.owner && cur.current && cur.op.is_none());
        let err = |o: OwnerOutcome| map_latest(CUR, Channel::Stable, op, Ok(o)).unwrap_err();
        assert!(err(OwnerOutcome::Unreachable).starts_with(UPDATE_LATEST_UNREACHABLE));
        assert!(err(OwnerOutcome::NoBuild).starts_with(UPDATE_LATEST_NO_BUILD));
        assert!(err(OwnerOutcome::Bad { detail: None }).starts_with(UPDATE_DESKTOP_BAD_BUILD));
        assert!(err(OwnerOutcome::Busy).starts_with(UPDATE_DESKTOP_BUSY));
        assert!(!err(OwnerOutcome::Failed { detail: None }).is_empty());
        // A ready answer the Daemon would not allow is a bad build.
        assert!(err(OwnerOutcome::Ready {
            version: "1.5.0".into()
        })
        .starts_with(UPDATE_LATEST_BAD_BUILD));
        assert!(err(OwnerOutcome::Ready {
            version: "1.7.0-a.dev.1".into()
        })
        .starts_with(UPDATE_LATEST_BAD_BUILD));
        // No owner: passed through.
        assert_eq!(
            map_latest(
                CUR,
                Channel::Stable,
                op,
                Err(OWNER_UPDATE_UNAVAILABLE.into())
            )
            .unwrap_err(),
            OWNER_UPDATE_UNAVAILABLE
        );
    }

    #[test]
    fn staged_outcomes_need_exactly_the_staged_version() {
        let ready = |v: &str| Ok(OwnerOutcome::Ready { version: v.into() });
        assert!(map_staged(CUR, Channel::Stable, "1.7.0", ready("1.7.0")).is_ok());
        assert!(map_staged(CUR, Channel::Stable, "1.7.0", ready("1.8.0"))
            .unwrap_err()
            .starts_with(UPDATE_DESKTOP_BAD_BUILD));
        assert!(map_staged(
            CUR,
            Channel::Stable,
            "1.7.0",
            Ok(OwnerOutcome::Bad { detail: None })
        )
        .unwrap_err()
        .starts_with(UPDATE_DESKTOP_BAD_BUILD));
        assert!(map_staged(
            CUR,
            Channel::Stable,
            "1.7.0",
            Ok(OwnerOutcome::Current {
                version: "1.7.0".into()
            })
        )
        .unwrap_err()
        .starts_with(UPDATE_DESKTOP_NOT_NEWER));
        assert_eq!(
            map_staged(CUR, Channel::Stable, "1.7.0", Ok(OwnerOutcome::Busy)).unwrap_err(),
            UPDATE_DESKTOP_BUSY
        );
    }
}
