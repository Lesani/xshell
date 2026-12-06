//! Receiving a build over a link (`daemon.stage-*`, capability `daemon.stage`; ADR-0019).
//!
//! Signatures (ADR-0022): a stage must carry the build's signature ([`STAGE_UNSIGNED`]
//! otherwise), and commit checks it over the bytes it read back before anything else; a
//! build fetched by `daemon.update-latest` goes through the same commit. The published build
//! keeps its signature beside it (`<dir>/xshelld.sig`), so a later `daemon.upgrade-selected`
//! over the Relay selects only a build whose signature still verifies ([`verify_installed`]).
//! A commit also checks that the build reports this machine's target.
//!
//! One stage per Daemon. Its bytes go to a private part file in the build's install directory
//! (`~/.xshell/server/<version>+<build>/.xshelld.stage-<uuid>.part`, `O_EXCL|O_NOFOLLOW`,
//! 0700) through a worker thread with a bounded queue, so the connection's reader never
//! waits on the disk. Commit checks, in order: every byte arrived and the SHA-256 matches;
//! the build stamp in the bytes names the announced build and directory; the requester is
//! still connected and still a Desktop of this Ring (C8); the file runs and `--version`
//! reports the same version and build. Only then is it renamed to `<dir>/xshelld`. Nothing
//! is ever selected or started here.
//!
//! Bounds (C7): the announced length is at most [`STAGE_MAX_BYTES`]; a chunk at most
//! [`STAGE_MAX_CHUNK`] decoded bytes and never past the announced length (refused before
//! any write); a write or sync error aborts the stage and removes its part file. A stage that
//! gets nothing for the idle time, or whose connection closes, is removed too.
//!
//! Windows (rjw.9 D3): the same steps into the directory the selected restart reads
//! (`%USERPROFILE%\.xshell\server\<dir>\xshelld.exe`, `core::server::windows_install`). The
//! directories and the part file are private (`core::private_fs`, never through a reparse
//! point), the part file ends in `.exe` so it can run for its identity check, and
//! publication is a hard link (exclusive: it never replaces a file) after which the part
//! file goes. Windows has no trial, and directories are not synced (NTFS journals them).

use super::registry::Daemon;
use super::{ConnId, TestPoint};
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};
use uuid::Uuid;
use xshell_protocol::build::{install_dir_name, scan_stamp, BuildId};
use xshell_protocol::msg::{
    StageBegun, StageCommitted, StageReceived, UpdateLatest, STAGE_BUSY, STAGE_DESKTOP_MAX_BYTES,
    STAGE_MAX_BYTES, STAGE_MAX_CHUNK, STAGE_UNSIGNED, UPDATE_LATEST_BAD_BUILD,
};
use xshell_protocol::ring::SignKey;

/// Answers one request.
pub(crate) type Reply = Box<dyn FnOnce(Result<Value, String>) + Send>;

/// Part files older than this are swept when a stage begins.
const PART_MAX_AGE: Duration = Duration::from_secs(3600);
/// Chunks waiting for the worker; a sender with more in flight waits for the replies.
const QUEUE: usize = 4;

/// Who asked: the connection, and (over the Relay) the Ring key it authenticated as.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Requester {
    pub conn: ConnId,
    /// `None`: the local socket (this machine's user) or a test's in-process connection.
    pub peer: Option<SignKey>,
    /// From outside this machine: over the Relay or through the SSH bridge (amendment 14).
    /// Such a request installs or selects only a strictly newer version (amendment 16), and
    /// selects only a build whose kept signature verifies (amendment 9).
    pub outside: bool,
}

/// The version rule for installing or selecting build `build` of version `target` while
/// `current` runs: never older, never the running build; from outside (amendment 16) only a
/// strictly newer version (builds of one version are never compared, D17). Rollback is an
/// internal path and never comes through here.
// Used by the machine update, which macOS does not have yet (xshell#138).
#[cfg(any(target_os = "linux", windows))]
pub(crate) fn check_target_version(
    who: Requester,
    target: &semver::Version,
    current: &semver::Version,
    build: &BuildId,
) -> Result<(), String> {
    let order = target.cmp_precedence(current);
    if order.is_lt()
        || (order.is_eq()
            && crate::build_id::BUILD
                .as_ref()
                .is_some_and(|b| b.same(build)))
    {
        return Err("target is older or already running".into());
    }
    if who.outside && !order.is_gt() {
        return Err(format!(
            "xshell {target} is not newer than the {current} running here"
        ));
    }
    Ok(())
}

/// C8: the requester is still connected, and a Relay requester's key is still a Desktop in
/// this Host's current Roster.
pub(crate) fn authorized(d: &Daemon, who: Requester) -> Result<(), String> {
    let reg = d.reg.lock().unwrap();
    authorized_locked(d, &reg, who)
}

/// [`authorized`] with the registry locked by the caller: a disconnect waits for it.
fn authorized_locked(
    d: &Daemon,
    reg: &super::registry::Registry,
    who: Requester,
) -> Result<(), String> {
    if !reg.conns.contains_key(&who.conn) {
        return Err("the requesting connection is gone".into());
    }
    let Some(key) = who.peer else {
        return Ok(());
    };
    let desktop = d.ring.trusted_chain().is_some_and(|c| {
        c.head()
            .member(&key)
            .is_some_and(|m| m.role == xshell_protocol::ring::Role::Desktop)
    });
    if desktop {
        Ok(())
    } else {
        Err("only a Desktop in this Ring may update this machine".into())
    }
}

enum Job {
    Write(Vec<u8>, Reply),
    Commit(Reply),
    Abort(Reply),
}

struct Active {
    id: Uuid,
    conn: ConnId,
    /// Bytes accepted for writing (queued or written).
    queued: u64,
    length: u64,
    tx: SyncSender<Job>,
    /// Commit runs: the reservation stays until it has fully finished (P2-10).
    committing: bool,
}

/// Test seam (C7): homes whose stage writes fail as on a full disk.
#[doc(hidden)]
pub static FAIL_WRITES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

#[derive(Default)]
pub(crate) struct Staging {
    slot: Arc<Mutex<Option<Active>>>,
}

impl Staging {
    /// `daemon.stage-begin`. Reached only where the link offers `daemon.stage`
    /// (`conn::refuse_frozen`): an always-on Linux Daemon, a GUI-bound Windows one with
    /// selected restart. A stage without a signature is refused before anything else.
    #[allow(clippy::too_many_arguments)]
    pub fn begin(
        &self,
        d: &Arc<Daemon>,
        who: Requester,
        version: &str,
        build: &BuildId,
        sha256: &str,
        length: u64,
        signature: Option<&str>,
    ) -> Result<Value, String> {
        let signature = signature
            .filter(|s| !s.trim().is_empty())
            .ok_or(STAGE_UNSIGNED)?;
        if signature.len() as u64 > xshell_release::SIG_MAX {
            return Err("the signature is too long".into());
        }
        let verifier = crate::stage::Verifier::new(sha256, length).map_err(|e| e.to_string())?;
        let target = semver::Version::parse(version).map_err(|e| e.to_string())?;
        let current =
            semver::Version::parse(env!("CARGO_PKG_VERSION")).map_err(|e| e.to_string())?;
        if target.cmp_precedence(&current).is_lt() {
            return Err(format!(
                "xshell {version} is older than the {current} running here"
            ));
        }
        // Amendment 16: from outside only a strictly newer version.
        if who.outside && !target.cmp_precedence(&current).is_gt() {
            return Err(format!(
                "xshell {version} is not newer than the {current} running here"
            ));
        }
        let dir = install_dir_name(version, Some(build));
        if !xshell_core::server::valid_dir_name(&dir) {
            return Err("invalid install directory".into());
        }
        let home = &d.cfg.home;
        let root = xshell_core::server::server_root(home);
        // The running build and the selected build are never replaced (P1-6).
        let selected = fs::read_to_string(root.join(xshell_core::server::SELECTED))
            .ok()
            .and_then(|t| t.lines().next().map(|l| l.trim().to_string()));
        let protected =
            dir == crate::upgrade::own_dir() || selected.as_deref() == Some(dir.as_str());
        match installed_daemon(home, &dir) {
            // Amendment 15: "installed" only for exactly these bytes, with this signature
            // over them and the announced identity; the signature is kept beside them for a
            // later selection.
            Some(file) if same_bytes(&file, sha256, length) => {
                verify_file(&d.cfg.update_key, &file, signature)?;
                let (v, b) = native_identity(&file).map_err(|e| e.to_string())?;
                if v != version || !b.is_some_and(|b| b.same(build)) {
                    return Err("the installed build reports another version or build".into());
                }
                store_signature(&file, signature).map_err(|e| e.to_string())?;
                return Ok(json!(StageBegun {
                    stage: None,
                    installed: true
                }));
            }
            // Other bytes, or nothing, in the running or selected build's directory: never
            // touched.
            _ if protected => {
                return Err(format!(
                    "{dir} is the running or selected build and does not hold these bytes; it is not replaced"
                ));
            }
            _ => {}
        }
        let mut slot = self.slot.lock().unwrap();
        match slot.as_ref() {
            Some(a) if a.conn != who.conn || a.committing => return Err(STAGE_BUSY.into()),
            // The same connection starts over: its earlier stage goes.
            _ => drop(slot.take()),
        }
        let id = Uuid::new_v4();
        let (mut worker, created) = self
            .open_worker(d, id, who, version, build, dir, verifier, signature, true)
            .map_err(|(e, _)| e)?;
        // A directory this stage created goes again when nothing is published into it.
        worker.remove_dir = created;
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let idle = d.cfg.stage_idle;
        std::thread::Builder::new()
            .name("daemon-stage".into())
            .spawn(move || worker.run(rx, idle))
            .map_err(|e| e.to_string())?;
        *slot = Some(Active {
            id,
            conn: who.conn,
            queued: 0,
            length,
            tx,
            committing: false,
        });
        Ok(json!(StageBegun {
            stage: Some(id),
            installed: false
        }))
    }

    /// `daemon.stage-begin` of artefact `desktop` (slice 4): the Desktop AppImage of
    /// `version` for the Desktop registered here. Refused unless it is strictly newer than
    /// that Desktop, signed, and at most [`STAGE_DESKTOP_MAX_BYTES`]. Its part file is
    /// private in `~/.xshell/server`; its commit verifies it and prepares it beside the
    /// AppImage. It shares the one stage slot.
    pub fn begin_desktop(
        &self,
        d: &Arc<Daemon>,
        who: Requester,
        version: &str,
        sha256: &str,
        length: u64,
        signature: Option<&str>,
    ) -> Result<Value, String> {
        use xshell_protocol::msg::UPDATE_DESKTOP_NO_ROOM;
        if !super::desktop::offered(d) {
            return Err("this xshelld does not update the xshell app".into());
        }
        let signature = signature
            .filter(|s| !s.trim().is_empty())
            .ok_or(STAGE_UNSIGNED)?;
        if signature.len() as u64 > xshell_release::SIG_MAX {
            return Err("the signature is too long".into());
        }
        if length > STAGE_DESKTOP_MAX_BYTES {
            return Err(format!(
                "{UPDATE_DESKTOP_NO_ROOM}: the build is larger than 256 MiB"
            ));
        }
        let verifier = crate::stage::Verifier::with_max(sha256, length, STAGE_DESKTOP_MAX_BYTES)
            .map_err(|e| e.to_string())?;
        let target = semver::Version::parse(version).map_err(|e| e.to_string())?;
        authorized(d, who)?;
        let home = &d.cfg.home;
        #[cfg(unix)]
        {
            use xshell_hostlink::desktop_install;
            use xshell_protocol::msg::{UPDATE_DESKTOP_NONE, UPDATE_DESKTOP_NOT_NEWER};
            if xshell_hostlink::trial::open(home) || desktop_install::machine_update_open(home) {
                return Err(xshell_protocol::msg::UPDATE_ON_TRIAL.into());
            }
            let installed = desktop_install::installed(home).ok_or(UPDATE_DESKTOP_NONE)?;
            if !target.cmp_precedence(&installed).is_gt() {
                return Err(UPDATE_DESKTOP_NOT_NEWER.into());
            }
        }
        #[cfg(not(unix))]
        let _ = target;
        let mut slot = self.slot.lock().unwrap();
        match slot.as_ref() {
            Some(a) if a.conn != who.conn || a.committing => return Err(STAGE_BUSY.into()),
            _ => drop(slot.take()),
        }
        let root = xshell_core::server::server_root(home);
        sweep_desktop_parts(&root);
        let id = Uuid::new_v4();
        let part = root.join(format!("{DESKTOP_PART_PREFIX}{}{PART_SUFFIX}", id.simple()));
        let file = create_part(&part).map_err(|e| e.to_string())?;
        let worker = Worker {
            d: Arc::downgrade(d),
            slot: Arc::downgrade(&self.slot),
            id,
            who,
            dir: version.to_string(),
            dir_path: root,
            home: home.clone(),
            version: version.to_string(),
            build: BuildId {
                commit: String::new(),
                dirty: None,
                time: 0,
            },
            part,
            file: Some(file),
            verifier: Some(verifier),
            signature: signature.to_string(),
            key: d.cfg.update_key.clone(),
            remove_dir: false,
            published: false,
            finished: false,
            desktop: true,
            installer: None,
            owner_op: None,
        };
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let idle = d.cfg.stage_idle;
        std::thread::Builder::new()
            .name("desktop-stage".into())
            .spawn(move || worker.run(rx, idle))
            .map_err(|e| e.to_string())?;
        *slot = Some(Active {
            id,
            conn: who.conn,
            queued: 0,
            length,
            tx,
            committing: false,
        });
        Ok(json!(StageBegun {
            stage: Some(id),
            installed: false
        }))
    }

    /// `daemon.stage-begin` of artefact `windows-installer` (slice 5): the Windows installer
    /// of `version` for the owning Desktop of this Daemon (`--owner-updates`). Refused unless
    /// the owner is connected, no owner update is open, `version` is newer than this Daemon
    /// (whose version is the installed app's) and allowed on `channel`, signed, and at most
    /// [`STAGE_DESKTOP_MAX_BYTES`]. Its commit verifies it and hands it to the owner.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_installer(
        &self,
        d: &Arc<Daemon>,
        who: Requester,
        version: &str,
        sha256: &str,
        length: u64,
        signature: Option<&str>,
        channel: Option<&str>,
    ) -> Result<Value, String> {
        use xshell_protocol::msg::UPDATE_DESKTOP_NO_ROOM;
        let channel = super::owner_update::parse_channel(channel)?;
        let signature = signature
            .filter(|s| !s.trim().is_empty())
            .ok_or(STAGE_UNSIGNED)?;
        if signature.len() as u64 > xshell_release::SIG_MAX {
            return Err("the signature is too long".into());
        }
        if length > STAGE_DESKTOP_MAX_BYTES {
            return Err(format!(
                "{UPDATE_DESKTOP_NO_ROOM}: the build is larger than 256 MiB"
            ));
        }
        let verifier = crate::stage::Verifier::with_max(sha256, length, STAGE_DESKTOP_MAX_BYTES)
            .map_err(|e| e.to_string())?;
        super::owner_update::allowed(env!("CARGO_PKG_VERSION"), channel, version)?;
        if !xshell_core::server::valid_dir_name(version) {
            return Err("invalid version".into());
        }
        authorized(d, who)?;
        if !super::owner_update::owner_connected(d) {
            return Err(xshell_protocol::msg::OWNER_UPDATE_UNAVAILABLE.into());
        }
        if d.owner_updates.busy() {
            return Err(STAGE_BUSY.into());
        }
        let home = &d.cfg.home;
        let mut slot = self.slot.lock().unwrap();
        match slot.as_ref() {
            Some(a) if a.conn != who.conn || a.committing => return Err(STAGE_BUSY.into()),
            _ => drop(slot.take()),
        }
        // Not a version name: never one a staged installer uses.
        let root = super::owner_update::staged_dir(home, "parts").map_err(|e| e.to_string())?;
        let id = Uuid::new_v4();
        let part = root.join(format!(
            "{INSTALLER_PART_PREFIX}{}{PART_SUFFIX}",
            id.simple()
        ));
        let file = create_part(&part).map_err(|e| e.to_string())?;
        let worker = Worker {
            d: Arc::downgrade(d),
            slot: Arc::downgrade(&self.slot),
            id,
            who,
            dir: version.to_string(),
            dir_path: root,
            home: home.clone(),
            version: version.to_string(),
            build: BuildId {
                commit: String::new(),
                dirty: None,
                time: 0,
            },
            part,
            file: Some(file),
            verifier: Some(verifier),
            signature: signature.to_string(),
            key: d.cfg.update_key.clone(),
            remove_dir: true,
            published: false,
            finished: false,
            desktop: false,
            installer: Some(channel),
            owner_op: None,
        };
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let idle = d.cfg.stage_idle;
        std::thread::Builder::new()
            .name("installer-stage".into())
            .spawn(move || worker.run(rx, idle))
            .map_err(|e| e.to_string())?;
        *slot = Some(Active {
            id,
            conn: who.conn,
            queued: 0,
            length,
            tx,
            committing: false,
        });
        Ok(json!(StageBegun {
            stage: Some(id),
            installed: false
        }))
    }

    /// The part file and the worker that receives build `version`+`build` into install
    /// directory `dir` as stage `id`.
    /// `holds_slot`: the worker releases the reservation when it finishes (a stage); a
    /// fetch keeps it until its own cleanup is done. Also says whether this call created
    /// the install directory; `Err` carries that too, so a fetch can clean up.
    #[allow(clippy::too_many_arguments)]
    fn open_worker(
        &self,
        d: &Arc<Daemon>,
        id: Uuid,
        who: Requester,
        version: &str,
        build: &BuildId,
        dir: String,
        verifier: crate::stage::Verifier,
        signature: &str,
        holds_slot: bool,
    ) -> Result<(Worker, bool), (String, bool)> {
        let home = &d.cfg.home;
        sweep_parts(&xshell_core::server::server_root(home));
        let (dir_path, created) =
            server_dir_created(home, &dir).map_err(|e| (e.to_string(), false))?;
        let part = dir_path.join(format!(".xshelld.stage-{}{PART_SUFFIX}", id.simple()));
        let file = create_part(&part).map_err(|e| (e.to_string(), created))?;
        let worker = Worker {
            d: Arc::downgrade(d),
            slot: if holds_slot {
                Arc::downgrade(&self.slot)
            } else {
                Weak::new()
            },
            id,
            who,
            dir,
            dir_path,
            home: home.clone(),
            version: version.to_string(),
            build: build.clone(),
            part,
            file: Some(file),
            verifier: Some(verifier),
            signature: signature.to_string(),
            key: d.cfg.update_key.clone(),
            remove_dir: false,
            published: false,
            finished: false,
            desktop: false,
            installer: None,
            owner_op: None,
        };
        Ok((worker, created))
    }

    /// `daemon.update-latest` (capability `daemon.update-latest`): ask the release server for
    /// the latest release and, when it is newer than this Daemon, download its build for this
    /// machine and install it as a `daemon.stage-commit` would. Answered with
    /// [`UpdateLatest`] from a worker thread, so the connection's reader never waits on the
    /// network. Shares the one slot with staging: a stage or another fetch in progress is
    /// [`STAGE_BUSY`], and while this runs a stage begin is too. Selects nothing.
    ///
    /// Failures of the checksum, length, build stamp and reported identity answer with the
    /// [`UPDATE_LATEST_BAD_BUILD`] prefix; saving and authorization failures pass through.
    ///
    /// `channel` names the Release Channel (absent: stable); an unknown name is refused
    /// before anything is asked.
    ///
    /// `machine` (slice 4): the channel's Desktop AppImage for the registered Desktop is
    /// downloaded, verified and prepared first; a failure there fetches no Daemon build.
    pub fn update_latest(
        &self,
        d: &Arc<Daemon>,
        who: Requester,
        channel: Option<&str>,
        machine: bool,
        reply: Reply,
    ) {
        let channel = match channel.map(xshell_release::Channel::parse) {
            None => xshell_release::Channel::Stable,
            Some(Some(c)) => c,
            Some(None) => {
                return reply(Err(format!(
                    "unknown release channel {:?}",
                    channel.unwrap_or_default()
                )))
            }
        };
        if let Err(e) = authorized(d, who) {
            return reply(Err(e));
        }
        // Nothing is downloaded while the previous update is on trial: it could not be
        // selected anyway. (Windows has no trial.)
        #[cfg(unix)]
        if xshell_hostlink::trial::open(&d.cfg.home) {
            return reply(Err(xshell_protocol::msg::UPDATE_ON_TRIAL.into()));
        }
        let id = Uuid::new_v4();
        {
            let mut slot = self.slot.lock().unwrap();
            if slot.is_some() {
                drop(slot);
                return reply(Err(STAGE_BUSY.into()));
            }
            // A sender nobody receives from: `committing` keeps chunks, commits and a
            // disconnect away from the reservation (P2-10); only the fetch frees it.
            let (tx, _) = mpsc::sync_channel(1);
            *slot = Some(Active {
                id,
                conn: who.conn,
                queued: 0,
                length: 0,
                tx,
                committing: true,
            });
        }
        let guard = Reservation {
            slot: Arc::downgrade(&self.slot),
            id,
        };
        let reply = Arc::new(Mutex::new(Some(reply)));
        let r2 = reply.clone();
        let (staging, d2) = (
            Staging {
                slot: self.slot.clone(),
            },
            Arc::downgrade(d),
        );
        let base = d.cfg.get_base.clone();
        let spawned = std::thread::Builder::new()
            .name("daemon-update-latest".into())
            .spawn(move || {
                let r = staging.fetch_machine(&d2, id, who, &base, channel, machine);
                if let Err(e) = &r {
                    crate::log!("WARN", "update from the release server: {e}");
                }
                // The slot is free before the requester hears back.
                drop(guard);
                if let Some(reply) = r2.lock().unwrap().take() {
                    reply(r.map(|u| json!(u)));
                }
            });
        if let Err(e) = spawned {
            // The closure (and with it the reservation) is gone already.
            if let Some(reply) = reply.lock().unwrap().take() {
                reply(Err(e.to_string()));
            }
        }
    }

    /// The Desktop build first (with `machine`), then the Daemon build; a failure of the
    /// Daemon part removes the prepared Desktop build again.
    fn fetch_machine(
        &self,
        d: &Weak<Daemon>,
        id: Uuid,
        who: Requester,
        base: &str,
        channel: xshell_release::Channel,
        machine: bool,
    ) -> Result<UpdateLatest, String> {
        let desktop = if machine {
            fetch_desktop(d, id, who, base, channel)?
        } else {
            None
        };
        let r = self
            .fetch_and_install(d, id, who, base, channel)
            .map(|mut u| {
                u.desktop = desktop.clone();
                u
            });
        #[cfg(unix)]
        if r.is_err() && desktop.is_some() {
            if let Some(d) = d.upgrade() {
                xshell_hostlink::desktop_install::discard(&d.cfg.home);
            }
        }
        r
    }

    fn fetch_and_install(
        &self,
        d: &Weak<Daemon>,
        id: Uuid,
        who: Requester,
        base: &str,
        channel: xshell_release::Channel,
    ) -> Result<UpdateLatest, String> {
        let own_text = env!("CARGO_PKG_VERSION");
        let own = semver::Version::parse(own_text).map_err(|e| e.to_string())?;
        let triple =
            xshell_protocol::build::host_triple(crate::cli::uname_os(), std::env::consts::ARCH)?;
        let (version, sha256, signature, bytes) =
            match crate::latest::fetch(base, channel, &own, triple)? {
                crate::latest::Latest::Current => {
                    return Ok(UpdateLatest {
                        current: true,
                        version: own_text.into(),
                        build: None,
                        dir: None,
                        desktop: None,
                        owner: false,
                        op: None,
                    })
                }
                crate::latest::Latest::Download {
                    version,
                    sha256,
                    signature,
                    bytes,
                } => {
                    // Amendment 10, whatever the server answered: never older or equal, never
                    // a dev build on stable (the build must also report exactly this version and
                    // this machine's target, checked at commit).
                    if !version.cmp_precedence(&own).is_gt()
                        || (channel == xshell_release::Channel::Stable
                            && xshell_release::is_dev_version(&version))
                    {
                        return Err(format!(
                            "{UPDATE_LATEST_BAD_BUILD}: {version} is not an update on {channel}"
                        ));
                    }
                    (version.to_string(), sha256, signature, bytes)
                }
            };
        let bad = |e: &str| format!("{UPDATE_LATEST_BAD_BUILD}: {e}");
        let d_key = d
            .upgrade()
            .map(|d| d.cfg.update_key.clone())
            .ok_or("xshelld is exiting")?;
        // The signature first: nothing unsigned is even written.
        xshell_release::verify(&d_key, &bytes, &signature).map_err(|e| bad(&e.to_string()))?;
        let stamp = scan_stamp(&bytes)
            .map_err(|e| bad(&format!("not an xshell build: {e}")))?
            .ok_or_else(|| bad("the build has no build stamp"))?;
        let dir = install_dir_name(&version, Some(&stamp));
        if !xshell_core::server::valid_dir_name(&dir) {
            return Err(bad("invalid install directory"));
        }
        let length = bytes.len() as u64;
        let verifier =
            crate::stage::Verifier::new(&sha256, length).map_err(|e| bad(&e.to_string()))?;
        let installed = UpdateLatest {
            current: false,
            version: version.clone(),
            build: Some(stamp.clone()),
            dir: Some(dir.clone()),
            desktop: None,
            owner: false,
            op: None,
        };
        let d = d.upgrade().ok_or("xshelld is exiting")?;
        let root = xshell_core::server::server_root(&d.cfg.home);
        // An install directory of this release that exists already is reused only when it
        // holds exactly these bytes and they report the release's identity; anything else
        // there is never overwritten (amendment 6).
        if let Some(file) = installed_daemon(&d.cfg.home, &dir) {
            if !same_bytes(&file, &sha256, length) {
                return Err(bad(&format!("{dir} holds another build")));
            }
            verify_file(&d.cfg.update_key, &file, &signature).map_err(|e| bad(&e))?;
            let (v, b) = native_identity(&file).map_err(|e| bad(&e.to_string()))?;
            if v != version || !b.is_some_and(|b| b.same(&stamp)) {
                return Err(bad("the build reports another version or build"));
            }
            authorized(&d, who)?;
            store_signature(&file, &signature).map_err(|e| e.to_string())?;
            return Ok(installed);
        }
        if fs::symlink_metadata(root.join(&dir).join(DAEMON_FILE)).is_ok() {
            return Err(bad(&format!("{dir} holds another file")));
        }
        // A directory this fetch created (as its creation call says) goes again when nothing
        // was published into it; one that existed before is never removed. The worker does
        // not hold the update slot: the caller's reservation keeps it until this cleanup is
        // done, so no stage can begin into the directory meanwhile.
        let dir_path = root.join(&dir);
        let mut created = false;
        let r = (|| {
            let (mut worker, made) = self
                .open_worker(
                    &d, id, who, &version, &stamp, dir, verifier, &signature, false,
                )
                .map_err(|(e, made)| {
                    created = made;
                    e
                })?;
            created = made;
            worker.write(&bytes).map_err(|e| e.to_string())?;
            drop(bytes);
            let r = worker.commit();
            // Removes the part file (unless published); the slot stays reserved.
            worker.finish();
            match r {
                Ok(_) => Ok(installed),
                Err(CommitError::Bad(e)) => Err(bad(&e)),
                Err(CommitError::Other(e)) => Err(e),
            }
        })();
        if r.is_err() && created {
            d.test_point(id, TestPoint::FetchBeforeDirCleanup);
            // `remove_dir` removes only an empty directory.
            if fs::remove_dir(&dir_path).is_ok() {
                let _ = sync(&root);
            }
        }
        r
    }

    /// `daemon.stage-chunk`. `Some(result)`: answered now; `None`: the worker answers.
    pub fn chunk(
        &self,
        who: Requester,
        stage: Uuid,
        offset: u64,
        data: &str,
        reply: Reply,
    ) -> Option<Reply> {
        let mut slot = self.slot.lock().unwrap();
        let Some(a) = slot
            .as_mut()
            .filter(|a| a.id == stage && a.conn == who.conn && !a.committing)
        else {
            reply(Err("unknown update stage".into()));
            return None;
        };
        if offset != a.queued {
            // The stage stays: the sender resumes from what it has.
            reply(Err(format!(
                "wrong offset {offset}: {} bytes received",
                a.queued
            )));
            return None;
        }
        // A chunk's base64 is at most this long; anything longer is refused undecoded.
        let max_encoded = STAGE_MAX_CHUNK.div_ceil(3) * 4;
        let bytes = if data.len() as u64 > max_encoded {
            Err("update chunk too large".to_string())
        } else {
            base64::engine::general_purpose::STANDARD
                .decode(data)
                .map_err(|e| format!("invalid update chunk: {e}"))
        }
        .and_then(|b| {
            if b.is_empty() || b.len() as u64 > STAGE_MAX_CHUNK {
                Err("invalid update chunk size".into())
            } else if a.queued + b.len() as u64 > a.length {
                Err("more bytes than announced".into())
            } else {
                Ok(b)
            }
        });
        let bytes = match bytes {
            Ok(b) => b,
            Err(e) => {
                // Dropping the sender ends the worker, which removes the part file.
                *slot = None;
                reply(Err(format!("{e}; the update was stopped")));
                return None;
            }
        };
        a.queued += bytes.len() as u64;
        let tx = a.tx.clone();
        drop(slot);
        match tx.try_send(Job::Write(bytes, reply)) {
            Ok(()) => None,
            Err(TrySendError::Full(job)) => {
                // The disk is slow: wait for a place (bounded by the queue).
                if let Err(mpsc::SendError(Job::Write(_, r) | Job::Commit(r) | Job::Abort(r))) =
                    tx.send(job)
                {
                    self.forget(stage);
                    r(Err("the update was stopped".into()));
                }
                None
            }
            Err(TrySendError::Disconnected(Job::Write(_, r) | Job::Commit(r) | Job::Abort(r))) => {
                self.forget(stage);
                r(Err("the update was stopped".into()));
                None
            }
        }
    }

    /// `daemon.stage-commit`: the worker answers once the queued chunks are written.
    pub fn commit(&self, who: Requester, stage: Uuid, reply: Reply) {
        let tx = {
            let mut slot = self.slot.lock().unwrap();
            match slot.as_mut() {
                Some(a) if a.id == stage && a.conn == who.conn && !a.committing => {
                    a.committing = true;
                    Some(a.tx.clone())
                }
                _ => None,
            }
        };
        let Some(tx) = tx else {
            return reply(Err("unknown update stage".into()));
        };
        if let Err(mpsc::SendError(Job::Write(_, r) | Job::Commit(r) | Job::Abort(r))) =
            tx.send(Job::Commit(reply))
        {
            self.forget(stage);
            r(Err("the update was stopped".into()));
        }
    }

    /// `daemon.stage-abort`: answered `null` also for an unknown stage.
    /// The answer comes once the stage's reservation is released and its part file is gone
    /// (after a commit in progress, when there is one), so a client that got it can always
    /// begin again.
    pub fn abort(&self, who: Requester, stage: Uuid, reply: Reply) {
        let tx = {
            let slot = self.slot.lock().unwrap();
            slot.as_ref()
                .filter(|a| a.id == stage && a.conn == who.conn)
                .map(|a| a.tx.clone())
        };
        let Some(tx) = tx else {
            return reply(Ok(Value::Null));
        };
        // A worker that is gone already finished its cleanup.
        if let Err(mpsc::SendError(Job::Write(_, r) | Job::Commit(r) | Job::Abort(r))) =
            tx.send(Job::Abort(reply))
        {
            r(Ok(Value::Null));
        }
    }

    /// The connection closed: its stage goes.
    pub fn drop_conn(&self, conn: ConnId) {
        let mut slot = self.slot.lock().unwrap();
        // A commit in progress finishes; its worker releases the reservation (P2-10).
        if slot
            .as_ref()
            .is_some_and(|a| a.conn == conn && !a.committing)
        {
            *slot = None;
        }
    }

    fn forget(&self, stage: Uuid) {
        let mut slot = self.slot.lock().unwrap();
        if slot.as_ref().is_some_and(|a| a.id == stage) {
            *slot = None;
        }
    }

    /// Test hook: whether a stage is open.
    pub fn active(&self) -> bool {
        self.slot.lock().unwrap().is_some()
    }
}

/// `file` has exactly `length` bytes with SHA-256 `sha256`.
fn same_bytes(file: &Path, sha256: &str, length: u64) -> bool {
    let Ok(f) = fs::File::open(file) else {
        return false;
    };
    if f.metadata().map(|m| m.len()).ok() != Some(length) {
        return false;
    }
    let mut h = Sha256::new();
    let mut buf = vec![0; 256 * 1024];
    let mut r = f.take(length + 1);
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => h.update(&buf[..n]),
            Err(_) => return false,
        }
    }
    format!("{:x}", h.finalize()).eq_ignore_ascii_case(sha256)
}

fn create_part(path: &Path) -> io::Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o700)
            .open(path)
    }
    #[cfg(windows)]
    {
        xshell_core::private_fs::create_new(path)
    }
}

/// Where an installed build's signature is kept: `<file>.sig`.
pub(crate) fn signature_path(file: &Path) -> PathBuf {
    let mut s = file.as_os_str().to_owned();
    s.push(".sig");
    PathBuf::from(s)
}

/// `signature` verifies over the bytes of `file` with `key`.
fn verify_file(key: &str, file: &Path, signature: &str) -> Result<(), String> {
    // The whole file: an installed build may be larger than a stage takes (a debug build
    // installed over SSH).
    let bytes = fs::read(file).map_err(|e| e.to_string())?;
    xshell_release::verify(key, &bytes, signature).map_err(|e| e.to_string())
}

/// Keep `signature` beside the installed build `file` (replacing an older one): written to
/// a private temporary file, synced, then renamed.
fn store_signature(file: &Path, signature: &str) -> io::Result<()> {
    let dest = signature_path(file);
    let tmp = signature_path(&file.with_extension(format!("sig-{}", Uuid::new_v4().simple())));
    let r = (|| {
        let mut f = create_part(&tmp)?;
        f.write_all(signature.as_bytes())?;
        f.sync_all()?;
        drop(f);
        #[cfg(windows)]
        let _ = fs::remove_file(&dest);
        fs::rename(&tmp, &dest)
    })();
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r
}

/// The signature kept beside installed build `file`, if there is a plausible one.
// Used by the machine update, which macOS does not have yet (xshell#138).
#[cfg(any(target_os = "linux", windows))]
fn read_signature(file: &Path) -> Option<String> {
    let path = signature_path(file);
    let m = fs::symlink_metadata(&path).ok()?;
    if !m.file_type().is_file() || m.len() > xshell_release::SIG_MAX {
        return None;
    }
    #[cfg(windows)]
    xshell_core::server::no_reparse(&path).ok()?;
    fs::read_to_string(&path).ok()
}

/// Amendment 9: a selection over the Relay names only a build whose kept signature verifies
/// over the installed file with this Daemon's key.
// Used by the machine update, which macOS does not have yet (xshell#138).
#[cfg(any(target_os = "linux", windows))]
pub(crate) fn verify_installed(d: &Daemon, file: &Path) -> Result<(), String> {
    let sig = read_signature(file).ok_or(
        "the installed build has no signature; it cannot be selected from outside this machine",
    )?;
    verify_file(&d.cfg.update_key, file, &sig)
        .map_err(|e| format!("the installed build's signature does not verify: {e}"))
}

/// Amendment 10: the build reports this machine's operating system and architecture
/// (Windows: `native_identity` checks that itself).
#[cfg(unix)]
fn native_target_ok(bin: &Path) -> Result<(), String> {
    let (os, arch) = crate::stage::native_platform(bin).map_err(|e| e.to_string())?;
    if os != crate::cli::uname_os() || arch != std::env::consts::ARCH {
        return Err(format!("the build is for {os} {arch}, not this machine"));
    }
    Ok(())
}

#[cfg(windows)]
fn native_target_ok(_bin: &Path) -> Result<(), String> {
    Ok(())
}

/// Remove part files older than [`PART_MAX_AGE`] from every build directory.
fn sweep_parts(root: &Path) {
    let Ok(dirs) = fs::read_dir(root) else {
        return;
    };
    let now = SystemTime::now();
    for dir in dirs.flatten() {
        let Ok(files) = fs::read_dir(dir.path()) else {
            continue;
        };
        for f in files.flatten() {
            let name = f.file_name();
            let name = name.to_string_lossy();
            if !(name.starts_with(".xshelld.stage-") && name.ends_with(PART_SUFFIX)) {
                continue;
            }
            let old = f
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| now.duration_since(t).ok())
                .is_some_and(|age| age >= PART_MAX_AGE);
            if old {
                let _ = fs::remove_file(f.path());
            }
        }
    }
}

struct Worker {
    d: Weak<Daemon>,
    slot: Weak<Mutex<Option<Active>>>,
    id: Uuid,
    who: Requester,
    dir: String,
    dir_path: PathBuf,
    home: PathBuf,
    version: String,
    build: BuildId,
    part: PathBuf,
    file: Option<fs::File>,
    verifier: Option<crate::stage::Verifier>,
    /// The build's `.sig`, checked at commit and kept beside the published build.
    signature: String,
    /// The public key it must verify with.
    key: String,
    /// The install directory was created for this stage: removed (when empty) unless the
    /// build was published. A fetch cleans up its directory itself.
    remove_dir: bool,
    published: bool,
    finished: bool,
    /// The Desktop AppImage (slice 4): verified and prepared beside it, never executed.
    desktop: bool,
    /// The Windows installer for the owning Desktop (slice 5), with the channel it adopts.
    installer: Option<xshell_release::Channel>,
    /// The owner operation its commit opened (slice 5).
    owner_op: Option<Uuid>,
}

impl Worker {
    /// Every final answer is sent after [`Worker::finish`]: the reservation is released and
    /// the part file gone before the client hears back.
    fn run(mut self, rx: mpsc::Receiver<Job>, idle: Duration) {
        loop {
            match rx.recv_timeout(idle) {
                Ok(Job::Write(bytes, reply)) => match self.write(&bytes) {
                    Ok(received) => reply(Ok(json!(StageReceived { received }))),
                    Err(e) => {
                        crate::log!("WARN", "update stage {}: {e}", self.id);
                        self.finish();
                        reply(Err(format!("{e}; the update was stopped")));
                        return drain(&rx);
                    }
                },
                Ok(Job::Commit(reply)) => {
                    let r = self.commit().map_err(CommitError::into_message);
                    if let Err(e) = &r {
                        crate::log!("WARN", "update stage {}: {e}", self.id);
                    }
                    self.finish();
                    let op = self.owner_op;
                    reply(r.map(|dir| {
                        json!(StageCommitted {
                            dir,
                            owner: op.is_some(),
                            op
                        })
                    }));
                    return drain(&rx);
                }
                Ok(Job::Abort(reply)) => {
                    self.finish();
                    reply(Ok(Value::Null));
                    return drain(&rx);
                }
                Err(RecvTimeoutError::Timeout) => {
                    crate::log!("INFO", "update stage {}: idle; removed", self.id);
                    return self.finish();
                }
                // Replaced, or its connection closed.
                Err(RecvTimeoutError::Disconnected) => return self.finish(),
            }
        }
    }

    /// Release the reservation and remove the part file (unless published). Once.
    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        if !self.published {
            let _ = fs::remove_file(&self.part);
            // `remove_dir` removes only an empty directory; the slot is still held.
            if self.remove_dir && fs::remove_dir(&self.dir_path).is_ok() {
                if let Some(root) = self.dir_path.parent() {
                    let _ = sync(root);
                }
            }
        }
        if let Some(slot) = self.slot.upgrade() {
            let mut slot = slot.lock().unwrap();
            if slot.as_ref().is_some_and(|a| a.id == self.id) {
                *slot = None;
            }
        }
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<u64> {
        let v = self.verifier.as_mut().expect("open stage");
        v.check(bytes.len() as u64)?;
        if FAIL_WRITES.lock().unwrap().contains(&self.home) {
            return Err(io::Error::from_raw_os_error(28));
        }
        self.file.as_mut().expect("open stage").write_all(bytes)?;
        v.update(bytes)?;
        Ok(v.received())
    }

    fn commit(&mut self) -> Result<String, CommitError> {
        use CommitError::{Bad, Other};
        if let Some(channel) = self.installer {
            return self.commit_installer(channel);
        }
        if self.desktop {
            return self.commit_desktop();
        }
        self.verifier
            .take()
            .expect("open stage")
            .finish()
            .map_err(|e| Bad(e.to_string()))?;
        let file = self.file.take().expect("open stage");
        file.sync_all()
            .map_err(|e| Other(format!("cannot save the build: {e}")))?;
        drop(file);
        let mut bytes = Vec::new();
        fs::File::open(&self.part)
            .and_then(|f| f.take(STAGE_MAX_BYTES + 1).read_to_end(&mut bytes))
            .map_err(|e| Other(e.to_string()))?;
        // The signature over exactly the bytes that will be published.
        xshell_release::verify(&self.key, &bytes, &self.signature)
            .map_err(|e| Bad(e.to_string()))?;
        let stamp = scan_stamp(&bytes)
            .map_err(|e| Bad(format!("not an xshell build: {e}")))?
            .ok_or_else(|| Bad("the build has no build stamp".into()))?;
        drop(bytes);
        if !stamp.same(&self.build) || install_dir_name(&self.version, Some(&stamp)) != self.dir {
            return Err(Bad(
                "the build does not match its announced version and build".into(),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.part, fs::Permissions::from_mode(0o700))
                .map_err(|e| Other(e.to_string()))?;
        }
        let d = self
            .d
            .upgrade()
            .ok_or_else(|| Other("xshelld is exiting".into()))?;
        d.test_point(self.id, TestPoint::StageBeforeVerify);
        authorized(&d, self.who).map_err(Other)?;
        drop(d);
        let (version, build) = native_identity(&self.part).map_err(|e| Bad(e.to_string()))?;
        if version != self.version || !build.is_some_and(|b| b.same(&self.build)) {
            return Err(Bad("the build reports another version or build".into()));
        }
        native_target_ok(&self.part).map_err(Bad)?;
        let d = self
            .d
            .upgrade()
            .ok_or_else(|| Other("xshelld is exiting".into()))?;
        d.test_point(self.id, TestPoint::StageBeforePublish);
        let dest = self.dir_path.join(DAEMON_FILE);
        {
            // Publication with the registry locked: a disconnect waits for it, or wins
            // before it (P1-6).
            let reg = d.reg.lock().unwrap();
            authorized_locked(&d, &reg, self.who).map_err(Other)?;
            // The signature goes in first: a published build always has it beside it.
            store_signature(&dest, &self.signature)
                .map_err(|e| Other(format!("cannot save the build: {e}")))?;
            publish(&self.part, &dest).map_err(|e| Other(e.to_string()))?;
            self.published = true;
            let synced =
                sync(&self.dir_path).and_then(|()| self.dir_path.parent().map_or(Ok(()), sync));
            if let Err(e) = synced {
                // Not durable: nothing may be selectable (P2-8).
                self.unpublish(&dest);
                return Err(Other(format!("cannot save the build: {e}")));
            }
        }
        // A Roster revocation is not ordered by that lock: one that won meanwhile undoes it.
        if let Err(e) = authorized(&d, self.who) {
            self.unpublish(&dest);
            return Err(Other(e));
        }
        crate::log!("INFO", "update stage {}: installed {}", self.id, self.dir);
        Ok(self.dir.clone())
    }
}

impl Worker {
    /// A Desktop stage's commit: length and SHA-256, the signature over the file and the
    /// version in its trusted comment, the AppImage magic; then, still authorized, the build
    /// is prepared beside the registered AppImage. It never runs.
    fn commit_desktop(&mut self) -> Result<String, CommitError> {
        use xshell_protocol::msg::UPDATE_DESKTOP_BAD_BUILD;
        let bad = |e: String| CommitError::Bad(format!("{UPDATE_DESKTOP_BAD_BUILD}: {e}"));
        self.verifier
            .take()
            .expect("open stage")
            .finish()
            .map_err(|e| bad(e.to_string()))?;
        let file = self.file.take().expect("open stage");
        file.sync_all()
            .map_err(|e| CommitError::Other(format!("cannot save the build: {e}")))?;
        drop(file);
        verify_desktop_file(&self.key, &self.part, &self.version, &self.signature).map_err(bad)?;
        let d = self
            .d
            .upgrade()
            .ok_or_else(|| CommitError::Other("xshelld is exiting".into()))?;
        d.test_point(self.id, TestPoint::StageBeforeVerify);
        authorized(&d, self.who).map_err(CommitError::Other)?;
        #[cfg(unix)]
        {
            let v = semver::Version::parse(&self.version).map_err(|e| bad(e.to_string()))?;
            xshell_hostlink::desktop_install::prepare(&self.home, &v, &self.part)
                .map_err(|e| CommitError::Other(e.to_string()))?;
            crate::log!(
                "INFO",
                "update stage {}: xshell app {} prepared",
                self.id,
                self.version
            );
            Ok(self.version.clone())
        }
        #[cfg(not(unix))]
        {
            drop(d);
            Err(CommitError::Other("Linux only".into()))
        }
    }
}

impl Worker {
    /// A Windows installer stage's commit (slice 5): length and SHA-256, the PE header, the
    /// signature over the file and the version its trusted comment names; then, still
    /// authorized, the file moves to the staged directory and the owning Desktop is asked
    /// to verify and hold it. The answer waits for the owner (the stage slot stays taken).
    fn commit_installer(
        &mut self,
        channel: xshell_release::Channel,
    ) -> Result<String, CommitError> {
        use xshell_protocol::msg::UPDATE_DESKTOP_BAD_BUILD;
        let bad = |e: String| CommitError::Bad(format!("{UPDATE_DESKTOP_BAD_BUILD}: {e}"));
        self.verifier
            .take()
            .expect("open stage")
            .finish()
            .map_err(|e| bad(e.to_string()))?;
        let file = self.file.take().expect("open stage");
        file.sync_all()
            .map_err(|e| CommitError::Other(format!("cannot save the build: {e}")))?;
        drop(file);
        verify_installer_file(&self.key, &self.part, &self.version, &self.signature)
            .map_err(bad)?;
        let d = self
            .d
            .upgrade()
            .ok_or_else(|| CommitError::Other("xshelld is exiting".into()))?;
        d.test_point(self.id, TestPoint::StageBeforeVerify);
        authorized(&d, self.who).map_err(CommitError::Other)?;
        let dir = super::owner_update::staged_dir(&self.home, &self.version)
            .map_err(|e| CommitError::Other(e.to_string()))?;
        let dest = dir.join(super::owner_update::INSTALLER_FILE);
        if let Err(e) = fs::rename(&self.part, &dest) {
            let _ = fs::remove_dir_all(&dir);
            return Err(CommitError::Other(e.to_string()));
        }
        let staged = xshell_protocol::msg::StagedInstaller {
            path: dest.to_string_lossy().into_owned(),
            version: self.version.clone(),
            signature: self.signature.clone(),
        };
        let (op, outcome) =
            super::owner_update::prepare(&d, self.who, channel, Some((staged, dir)), true);
        super::owner_update::map_staged(env!("CARGO_PKG_VERSION"), channel, &self.version, outcome)
            .map_err(|e| {
                super::owner_update::abandon(&d, op);
                if e.starts_with(UPDATE_DESKTOP_BAD_BUILD) {
                    CommitError::Bad(e)
                } else {
                    CommitError::Other(e)
                }
            })?;
        self.owner_op = Some(op);
        crate::log!(
            "INFO",
            "update stage {}: xshell installer {} handed to the xshell app ({op})",
            self.id,
            self.version
        );
        Ok(self.version.clone())
    }
}

/// A Windows installer's checks (slice 5): a PE file (`MZ`), then the signature over the
/// file (streamed) and the version its trusted comment names. Nothing runs it here.
fn verify_installer_file(
    key: &str,
    file: &Path,
    version: &str,
    signature: &str,
) -> Result<(), String> {
    let mut f = fs::File::open(file).map_err(|e| e.to_string())?;
    let mut head = [0u8; 2];
    f.read_exact(&mut head)
        .map_err(|_| "the build is not a Windows program".to_string())?;
    if &head != b"MZ" {
        return Err("the build is not a Windows program".into());
    }
    let f = fs::File::open(file).map_err(|e| e.to_string())?;
    let comment =
        xshell_release::verify_reader_comment(key, f, signature).map_err(|e| e.to_string())?;
    match xshell_release::desktop_version_of(&comment) {
        Some(v) if v == version => Ok(()),
        Some(v) => Err(format!("it is signed as version {v}, not {version}")),
        None => Err("its signature names no version".into()),
    }
}

/// The name start of an installer stage's part file.
const INSTALLER_PART_PREFIX: &str = ".installer.stage-";

/// A Desktop build's checks (slice 4): the AppImage magic, then the signature over the file
/// (streamed) and the version its trusted comment names. Nothing runs it.
fn verify_desktop_file(
    key: &str,
    file: &Path,
    version: &str,
    signature: &str,
) -> Result<(), String> {
    let mut f = fs::File::open(file).map_err(|e| e.to_string())?;
    let mut head = [0u8; 20];
    f.read_exact(&mut head)
        .map_err(|_| "the build is not an AppImage".to_string())?;
    if !xshell_hostlink::desktop_install::is_appimage_header(&head) {
        return Err("the build is not an AppImage".into());
    }
    // Amendment 18: built for this machine, read from the ELF header (never run).
    if !xshell_hostlink::desktop_install::elf_machine_matches(&head, std::env::consts::ARCH) {
        return Err(format!(
            "the build is not for {} machines",
            std::env::consts::ARCH
        ));
    }
    let f = fs::File::open(file).map_err(|e| e.to_string())?;
    let comment =
        xshell_release::verify_reader_comment(key, f, signature).map_err(|e| e.to_string())?;
    match xshell_release::desktop_version_of(&comment) {
        Some(v) if v == version => Ok(()),
        Some(v) => Err(format!("it is signed as version {v}, not {version}")),
        None => Err("its signature names no version".into()),
    }
}

/// `daemon.update-latest` with `machine`: the channel's AppImage for the registered Desktop,
/// downloaded, verified and prepared. `None` without a registered Desktop (today's
/// behaviour), or when the channel has nothing newer for it.
fn fetch_desktop(
    d: &Weak<Daemon>,
    id: Uuid,
    who: Requester,
    base: &str,
    channel: xshell_release::Channel,
) -> Result<Option<String>, String> {
    #[cfg(unix)]
    {
        use xshell_hostlink::desktop_install;
        use xshell_protocol::msg::UPDATE_DESKTOP_BAD_BUILD;
        let (home, key) = {
            let d = d.upgrade().ok_or("xshelld is exiting")?;
            (d.cfg.home.clone(), d.cfg.update_key.clone())
        };
        if desktop_install::machine_update_open(&home) {
            return Err(xshell_protocol::msg::UPDATE_ON_TRIAL.into());
        }
        let Some(installed) = desktop_install::installed(&home) else {
            return Ok(None);
        };
        let root = xshell_core::server::server_root(&home);
        sweep_desktop_parts(&root);
        let part = root.join(format!("{DESKTOP_PART_PREFIX}{}{PART_SUFFIX}", id.simple()));
        let Some(dl) = crate::latest::fetch_desktop(base, channel, &installed, &part)? else {
            return Ok(None);
        };
        let version = dl.version.to_string();
        let r = (|| {
            verify_desktop_file(&key, &part, &version, &dl.signature)
                .map_err(|e| format!("{UPDATE_DESKTOP_BAD_BUILD}: {e}"))?;
            let d = d.upgrade().ok_or("xshelld is exiting")?;
            authorized(&d, who)?;
            desktop_install::prepare(&home, &dl.version, &part).map_err(|e| e.to_string())
        })();
        let _ = fs::remove_file(&part);
        r.map(|()| Some(version))
    }
    #[cfg(not(unix))]
    {
        let _ = (d, id, who, base, channel);
        Ok(None)
    }
}

/// The name start of a Desktop stage's part file in `~/.xshell/server`.
const DESKTOP_PART_PREFIX: &str = ".desktop.stage-";

/// Remove Desktop part files older than [`PART_MAX_AGE`].
fn sweep_desktop_parts(root: &Path) {
    let Ok(files) = fs::read_dir(root) else {
        return;
    };
    let now = SystemTime::now();
    for f in files.flatten() {
        if !f
            .file_name()
            .to_string_lossy()
            .starts_with(DESKTOP_PART_PREFIX)
        {
            continue;
        }
        let old = f
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age >= PART_MAX_AGE);
        if old {
            let _ = fs::remove_file(f.path());
        }
    }
}

/// Why a commit failed: the bytes failed a check (length and SHA-256, build stamp, reported
/// identity), or anything else (saving, authorization, exiting).
enum CommitError {
    Bad(String),
    Other(String),
}

impl CommitError {
    fn into_message(self) -> String {
        match self {
            CommitError::Bad(e) | CommitError::Other(e) => e,
        }
    }
}

/// Holds the staging slot for a `daemon.update-latest` fetch; frees it when dropped.
struct Reservation {
    slot: Weak<Mutex<Option<Active>>>,
    id: Uuid,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.upgrade() {
            let mut slot = slot.lock().unwrap();
            if slot.as_ref().is_some_and(|a| a.id == self.id) {
                *slot = None;
            }
        }
    }
}

#[cfg(unix)]
fn sync(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

/// A directory cannot be opened as a file on Windows; NTFS journals its entries.
#[cfg(windows)]
fn sync(dir: &Path) -> io::Result<()> {
    let _ = dir;
    Ok(())
}

/// The Daemon's file name in an install directory.
#[cfg(unix)]
const DAEMON_FILE: &str = "xshelld";
#[cfg(windows)]
const DAEMON_FILE: &str = "xshelld.exe";

/// The end of a part file's name: on Windows it must run for its identity check.
#[cfg(unix)]
const PART_SUFFIX: &str = ".part";
#[cfg(windows)]
const PART_SUFFIX: &str = ".part.exe";

/// The installed Daemon of directory `dir`, if there is one.
#[cfg(unix)]
fn installed_daemon(home: &Path, dir: &str) -> Option<PathBuf> {
    xshell_core::server::valid_install(&xshell_core::server::server_root(home), dir)
}

/// The installed Daemon of directory `dir`, if there is one: a private file of this user in
/// private directories, reached through no reparse point (its identity is checked by the
/// caller).
#[cfg(windows)]
fn installed_daemon(home: &Path, dir: &str) -> Option<PathBuf> {
    if !xshell_core::server::valid_dir_name(dir) {
        return None;
    }
    let file = xshell_core::server::windows_server_root(home)
        .ok()?
        .join(dir)
        .join(DAEMON_FILE);
    xshell_core::server::no_reparse(&file).ok()?;
    xshell_core::private_fs::open_read(&file).ok()??;
    Some(file)
}

/// The install directory `dir` (created private when missing), and whether this call
/// created it.
#[cfg(unix)]
fn server_dir_created(home: &Path, dir: &str) -> io::Result<(PathBuf, bool)> {
    xshell_hostlink::install::ensure_server_dir_created(home, dir)
}

#[cfg(windows)]
fn server_dir_created(home: &Path, dir: &str) -> io::Result<(PathBuf, bool)> {
    if !xshell_core::server::valid_dir_name(dir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid install directory {dir:?}"),
        ));
    }
    let path = xshell_core::server::windows_server_root(home)?.join(dir);
    let created = match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => true,
        Err(e) => return Err(e),
        Ok(_) => false,
    };
    xshell_core::private_fs::ensure_dir(&path)?;
    xshell_core::server::no_reparse(&path)?;
    Ok((path, created))
}

/// The version and build the Daemon file `bin` reports when it runs.
#[cfg(unix)]
fn native_identity(bin: &Path) -> io::Result<(String, Option<BuildId>)> {
    crate::stage::native_identity(bin)
}

/// The version and build the Daemon file `bin` reports when it runs (a Windows x86_64
/// `xshelld` whose build stamp agrees, `core::server::native_identity`).
#[cfg(windows)]
fn native_identity(bin: &Path) -> io::Result<(String, Option<BuildId>)> {
    xshell_core::server::native_identity(bin).map(|i| (i.version, Some(i.build)))
}

/// Publish the verified part file as the install directory's Daemon.
#[cfg(unix)]
fn publish(part: &Path, dest: &Path) -> io::Result<()> {
    fs::rename(part, dest)
}

/// A hard link never replaces an existing file (a running image or a competing install);
/// the part file's name goes afterwards (a leftover is swept as old).
#[cfg(windows)]
fn publish(part: &Path, dest: &Path) -> io::Result<()> {
    fs::hard_link(part, dest)?;
    let _ = fs::remove_file(part);
    Ok(())
}

impl Worker {
    fn unpublish(&mut self, dest: &Path) {
        let _ = fs::remove_file(dest);
        let _ = fs::remove_file(signature_path(dest));
        let _ = sync(&self.dir_path);
        self.published = false;
    }
}

/// Answer what was queued behind a final job: the stage is over.
fn drain(rx: &mpsc::Receiver<Job>) {
    while let Ok(job) = rx.try_recv() {
        match job {
            Job::Abort(r) => r(Ok(Value::Null)),
            Job::Write(_, r) | Job::Commit(r) => r(Err("the update was stopped".into())),
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.finish();
    }
}
