//! The Windows Desktop's update (Lesani/xshell#137, slice 5), platform-neutral parts: what
//! it needs from the platform ([`WindowsOps`], the plugin and the registry in the app, fakes
//! in tests), the pending record, and what the next start makes of it.
//!
//! On Windows the plugin runs the NSIS installer and exits the process; the installer
//! restarts xshell (`/R`). Before that the Desktop writes a pending record
//! (`%USERPROFILE%\.xshell\server\machine-update`: target version, channel to adopt, who
//! asked). The next start reads it (amendment 6):
//!
//! - running the target version: the update installed; adopt the channel, done;
//! - any other version: the installer did not run or failed; keep the old channel and say
//!   once that the last update did not install (`last-update-not-installed`).
//!
//! The channel is therefore adopted only after a successful install.

use semver::Version;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use xshell_release::Channel;

use super::{Offer, UpdateError};

/// The detail of the failure the next start reports after an update that did not install.
pub const NOT_INSTALLED_DETAIL: &str = "last-update-not-installed";

pub use xshell_core::installation::ProcessId;

/// Starts the installer of an offer with its verified bytes (after this Desktop's orderly
/// exit), and answers the installer process (amendment 19; `None`: started, identity
/// unknown).
pub type Installer =
    Arc<dyn Fn(&Offer, &[u8]) -> Result<Option<ProcessId>, UpdateError> + Send + Sync>;

/// Whether the process recorded for an attempt still runs (same id and creation time).
pub type Alive = Arc<dyn Fn(ProcessId) -> bool + Send + Sync>;

/// What the Windows update needs from the platform.
pub struct WindowsOps {
    /// The version the installer registered (`DisplayVersion`); `None`: unknown.
    pub installed: Arc<dyn Fn() -> Option<Version> + Send + Sync>,
    /// Start the installer for `offer` with the verified `bytes`: the orderly exit first,
    /// then the installer process, whose identity is recorded before this process exits.
    pub install: Installer,
    /// Whether a recorded installer process still runs.
    pub alive: Alive,
    /// End this process once the installer runs (the installer restarts xshell).
    pub exit: Arc<dyn Fn() + Send + Sync>,
    /// Whether this process already ran its orderly exit for the installer (the plugin's
    /// `on_before_exit`): the Host links and the Daemon are gone.
    pub exited: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Start this Desktop again (same version), past the quit prompt.
    pub relaunch: Arc<dyn Fn() + Send + Sync>,
    /// The pending record's path.
    pub pending: PathBuf,
}

/// Who asked for the update in the pending record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Asker {
    /// This Desktop's own Update button.
    #[serde(rename = "self")]
    Own,
    /// Another Desktop, through the Daemon (an owner update).
    Remote,
}

/// How long a pending record counts as an installer that may still run (amendment 13): the
/// passive installer shows its progress and restarts xshell within this.
pub const INSTALL_ACTIVE_MS: u64 = 15 * 60 * 1000;

/// Where the attempt stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Attempt {
    /// The installer was (being) started; it may still run.
    #[default]
    Launching,
    /// It could not be started: the attempt is over.
    Failed,
}

/// The pending record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub target: String,
    pub channel: String,
    pub asker: Asker,
    /// When the installer was started (ms since the epoch).
    #[serde(default)]
    pub at_ms: u64,
    #[serde(default)]
    pub state: Attempt,
    /// The installer process (amendment 19): its id and creation time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<u64>,
}

impl Pending {
    /// An attempt whose installer is still running (amendments 13 and 19): started, not
    /// known to have failed, its recorded process still alive (same id and creation time, so
    /// a reused id does not count), and not older than [`INSTALL_ACTIVE_MS`], an upper bound.
    /// A record without a process never names a running installer once its launching window
    /// has let go of the lock (the identity is written before that window exits).
    pub fn active(&self, now_ms: u64, alive: &dyn Fn(ProcessId) -> bool) -> bool {
        let process = match (self.pid, self.started) {
            (Some(pid), Some(started)) => alive(ProcessId { pid, started }),
            _ => false,
        };
        self.state == Attempt::Launching
            && process
            && now_ms.saturating_sub(self.at_ms) < INSTALL_ACTIVE_MS
            && self.at_ms <= now_ms.saturating_add(60_000)
    }
}

/// Record the installer process of the attempt.
pub fn set_process(path: &Path, id: ProcessId) -> std::io::Result<()> {
    let mut p = read_pending(path).ok_or_else(|| std::io::Error::other("no pending record"))?;
    p.pid = Some(id.pid);
    p.started = Some(id.started);
    write_pending(path, &p)
}

/// Now, in ms since the epoch.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The record, if there is a readable one.
pub fn read_pending(path: &Path) -> Option<Pending> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Mark the record's attempt as failed (the installer could not be started).
pub fn mark_failed(path: &Path) {
    if let Some(mut p) = read_pending(path) {
        p.state = Attempt::Failed;
        let _ = write_pending(path, &p);
    }
}

/// Write the record atomically (a private temporary file, then a rename over it).
pub fn write_pending(path: &Path, p: &Pending) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let text = serde_json::to_vec(p).map_err(std::io::Error::other)?;
    let r = (|| {
        use std::io::Write as _;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&text)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// What the start after an update makes of the pending record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reconciled {
    /// The target version runs: adopt `channel`, then remove the record (amendment 15).
    Installed { channel: Channel },
    /// Another version runs and the attempt is over: the update did not install; remove it.
    NotInstalled { target: String },
    /// Another version runs while the installer may still run (an old window started during
    /// the install): leave the record alone (amendment 13).
    Active,
    /// An unreadable record: remove it.
    Corrupt,
}

/// Judge the pending record against the `running` version, without changing it (the caller
/// holds the update lock and removes it as the verdict says). `None`: no record.
pub fn judge(
    path: &Path,
    running: &Version,
    now_ms: u64,
    alive: &dyn Fn(ProcessId) -> bool,
) -> Option<Reconciled> {
    let text = std::fs::read(path).ok()?;
    let Ok(p) = serde_json::from_slice::<Pending>(&text) else {
        return Some(Reconciled::Corrupt);
    };
    let installed = Version::parse(&p.target)
        .ok()
        .is_some_and(|t| t.cmp_precedence(running).is_eq() && t.pre == running.pre);
    Some(if installed {
        Reconciled::Installed {
            channel: Channel::parse(&p.channel).unwrap_or_default(),
        }
    } else if p.active(now_ms, alive) {
        Reconciled::Active
    } else {
        Reconciled::NotInstalled { target: p.target }
    })
}

/// Whether `version` may be installed now: strictly newer than the version the installer
/// registered (amendment 7: another window or a remote request may have installed one
/// meanwhile). An unknown installed version refuses.
pub fn newer_than_installed(version: &Version, installed: Option<&Version>) -> Result<(), String> {
    match installed {
        None => Err("the installed xshell version is unknown".into()),
        Some(i) if version.cmp_precedence(i).is_gt() => Ok(()),
        Some(i) => Err(format!("xshell {i} is already installed")),
    }
}

/// Folders the updater left in the temporary directory are swept only when at least this
/// old: a launch that has just written its installer is never touched.
#[cfg_attr(not(windows), allow(dead_code))]
pub const UPDATER_TEMP_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Whether `name` is a folder the updater plugin creates for a downloaded installer:
/// `<app>-<version>-updater-<random>` (it keeps it, with `<app>-<version>-installer.exe`
/// inside, after starting the installer).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn is_updater_temp(name: &str, app: &str) -> bool {
    let Some(rest) = name.strip_prefix(app).and_then(|r| r.strip_prefix('-')) else {
        return false;
    };
    match rest.rsplit_once("-updater-") {
        Some((version, random)) => {
            !random.is_empty() && !random.contains(['/', '\\']) && Version::parse(version).is_ok()
        }
        None => false,
    }
}

/// Remove the updater's leftover installer folders from `temp` (the user's temporary
/// directory): only real directories (no links) whose name the plugin gives, last changed at
/// least `min_age` ago, and nothing at all while an installer may still run (`active`, the
/// pending record says so). A folder whose installer still runs cannot be removed on Windows
/// and is tried again at the next start. Returns what was removed.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn sweep_updater_temp(
    temp: &Path,
    app: &str,
    active: bool,
    min_age: std::time::Duration,
) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    if active {
        return removed;
    }
    let Ok(entries) = std::fs::read_dir(temp) else {
        return removed;
    };
    let now = std::time::SystemTime::now();
    for e in entries.flatten() {
        let name = e.file_name();
        if !name.to_str().is_some_and(|n| is_updater_temp(n, app)) {
            continue;
        }
        let path = e.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_dir() || meta.file_type().is_symlink() {
            continue;
        }
        let old = meta
            .modified()
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age >= min_age);
        if old && std::fs::remove_dir_all(&path).is_ok() {
            removed.push(path);
        }
    }
    removed
}

/// The owner update this Desktop prepared for its Daemon (slice 5): held until the commit.
pub struct OwnerHeld {
    pub op: uuid::Uuid,
    pub offer: Offer,
    pub bytes: Vec<u8>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    /// The recorded installer process of these tests.
    const PROC: ProcessId = ProcessId {
        pid: 4242,
        started: 7,
    };
    fn running(id: ProcessId) -> bool {
        id == PROC
    }
    fn gone(_: ProcessId) -> bool {
        false
    }

    fn rec(target: &str, at_ms: u64, state: Attempt) -> Pending {
        Pending {
            target: target.into(),
            channel: "dev".into(),
            asker: Asker::Remote,
            at_ms,
            state,
            pid: Some(PROC.pid),
            started: Some(PROC.started),
        }
    }

    #[test]
    fn judge_tells_installed_active_and_over_apart() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("server/machine-update");
        let now = 10 * INSTALL_ACTIVE_MS;
        assert_eq!(judge(&path, &v("1.7.0"), now, &running), None, "no record");
        write_pending(&path, &rec("1.7.0", now - 1000, Attempt::Launching)).unwrap();
        assert_eq!(
            judge(&path, &v("1.7.0"), now, &running),
            Some(Reconciled::Installed {
                channel: Channel::Dev
            })
        );
        assert!(path.exists(), "judging changes nothing");
        // An old window while the installer runs: active, left alone.
        assert_eq!(
            judge(&path, &v("1.6.0"), now, &running),
            Some(Reconciled::Active)
        );
        // The installer ended (here: at once, a fast failure): over, at once.
        assert_eq!(
            judge(&path, &v("1.6.0"), now, &gone),
            Some(Reconciled::NotInstalled {
                target: "1.7.0".into()
            })
        );
        // Past the bound even while it runs, or known failed: over.
        assert!(matches!(
            judge(&path, &v("1.6.0"), now + INSTALL_ACTIVE_MS, &running),
            Some(Reconciled::NotInstalled { .. })
        ));
        mark_failed(&path);
        assert_eq!(read_pending(&path).unwrap().state, Attempt::Failed);
        assert!(matches!(
            judge(&path, &v("1.6.0"), now, &running),
            Some(Reconciled::NotInstalled { .. })
        ));
        // A dev build of the same release is another version.
        write_pending(&path, &rec("1.7.0-a.dev.1", 0, Attempt::Failed)).unwrap();
        assert!(matches!(
            judge(&path, &v("1.7.0"), now, &running),
            Some(Reconciled::NotInstalled { .. })
        ));
        std::fs::write(&path, b"not json").unwrap();
        assert_eq!(
            judge(&path, &v("1.7.0"), now, &running),
            Some(Reconciled::Corrupt)
        );
    }

    /// Amendment 19: active only while the recorded process runs: a fast failure is over at
    /// once, a reused process id is not the installer, a record without a process names no
    /// running installer, and 15 minutes stay an upper bound.
    #[test]
    fn active_follows_the_installer_process() {
        let now = 10 * INSTALL_ACTIVE_MS;
        let p = rec("1.7.0", now - 1000, Attempt::Launching);
        assert!(p.active(now, &running));
        assert!(!p.active(now, &gone), "ended quickly");
        let reused = |id: ProcessId| id.pid == PROC.pid && id.started == PROC.started + 1;
        assert!(!p.active(now, &reused), "the id now names another process");
        let mut without = p.clone();
        without.pid = None;
        without.started = None;
        assert!(!without.active(now, &|_| true));
        assert!(
            !rec("1.7.0", now - INSTALL_ACTIVE_MS, Attempt::Launching).active(now, &running),
            "still running after 15 minutes"
        );
    }

    #[test]
    fn updater_temp_names() {
        for yes in [
            "xshell-1.7.0-updater-AbC123",
            "xshell-1.7.0-rjw.15.dev.2612051600-updater-x",
        ] {
            assert!(is_updater_temp(yes, "xshell"), "{yes}");
        }
        for no in [
            "xshell-1.7.0-updater-",
            "xshell-notaversion-updater-abc",
            "other-1.7.0-updater-abc",
            "xshell1.7.0-updater-abc",
            "xshell-1.7.0-installer.exe",
            "tauri_current_app123",
            "xshell-1.7.0",
        ] {
            assert!(!is_updater_temp(no, "xshell"), "{no}");
        }
    }

    #[test]
    fn sweep_removes_only_old_updater_folders_and_nothing_while_active() {
        let t = tempfile::tempdir().unwrap();
        let mk = |name: &str| {
            let d = t.path().join(name);
            std::fs::create_dir(&d).unwrap();
            std::fs::write(d.join("xshell-1.7.0-installer.exe"), b"MZ").unwrap();
            d
        };
        let old = mk("xshell-1.7.0-updater-aaaa");
        let other_app = mk("other-1.7.0-updater-aaaa");
        let unrelated = mk("something-else");
        std::fs::write(t.path().join("xshell-1.7.0-updater-file"), b"x").unwrap();
        // While an installer may still run: nothing.
        assert!(sweep_updater_temp(t.path(), "xshell", true, Duration::ZERO).is_empty());
        assert!(old.exists());
        // A fresh one is kept.
        assert!(
            sweep_updater_temp(t.path(), "xshell", false, Duration::from_secs(3600)).is_empty()
        );
        assert!(old.exists());
        assert_eq!(
            sweep_updater_temp(t.path(), "xshell", false, Duration::ZERO),
            vec![old.clone()]
        );
        assert!(!old.exists());
        assert!(other_app.exists() && unrelated.exists());
        assert!(
            t.path().join("xshell-1.7.0-updater-file").exists(),
            "files are not ours"
        );
        #[cfg(unix)]
        {
            let target = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(target.path(), t.path().join("xshell-1.7.0-updater-link"))
                .unwrap();
            assert!(sweep_updater_temp(t.path(), "xshell", false, Duration::ZERO).is_empty());
            assert!(target.path().exists(), "a link is never followed");
        }
    }

    #[test]
    fn active_is_bounded_and_ignores_far_future_stamps() {
        let p = rec("1.7.0", 1_000_000, Attempt::Launching);
        assert!(p.active(1_000_000 + INSTALL_ACTIVE_MS - 1, &running));
        assert!(!p.active(1_000_000 + INSTALL_ACTIVE_MS, &running));
        assert!(
            !p.active(1_000_000 - 120_000, &running),
            "a clock far behind the stamp"
        );
        assert!(!rec("1.7.0", 1_000_000, Attempt::Failed).active(1_000_001, &running));
    }

    #[test]
    fn the_record_serializes_compactly() {
        let p = Pending {
            target: "1.7.0".into(),
            channel: "stable".into(),
            asker: Asker::Own,
            at_ms: 5,
            state: Attempt::Launching,
            pid: Some(9),
            started: Some(11),
        };
        assert_eq!(
            serde_json::to_value(&p).unwrap(),
            serde_json::json!({"target":"1.7.0","channel":"stable","asker":"self",
                               "at_ms":5,"state":"launching","pid":9,"started":11})
        );
        // A record without the newer fields reads as a launching one.
        let old: Pending =
            serde_json::from_str(r#"{"target":"1.7.0","channel":"dev","asker":"remote"}"#).unwrap();
        assert_eq!((old.at_ms, old.state), (0, Attempt::Launching));
    }

    #[test]
    fn only_strictly_newer_than_installed() {
        assert!(newer_than_installed(&v("1.7.0"), Some(&v("1.6.0"))).is_ok());
        assert!(newer_than_installed(&v("1.7.0"), Some(&v("1.7.0"))).is_err());
        assert!(newer_than_installed(&v("1.6.0"), Some(&v("1.7.0"))).is_err());
        assert!(newer_than_installed(&v("1.7.0"), None).is_err());
    }
}
