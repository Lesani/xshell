//! The Desktop's own update (Lesani/xshell#135, slice 3 of the update work): on Linux the
//! Desktop runs from an AppImage and replaces it with a newer signed one from its Release
//! Channel's `latest.json`, then restarts. Driven by Rust commands of our own; the webview has
//! no access to the updater plugin.
//!
//! - A checker thread asks at start, every 3 hours, when Check now is pressed and when the
//!   Release Channel changes ([`DesktopUpdate::wake`]).
//! - [`DesktopUpdate::install`] runs one update at a time, under `~/.xshell/desktop.lock`:
//!   download (signature and signed version verified by the plugin), revalidate (channel,
//!   offer, the installed version strictly older), replace atomically, restart past the quit
//!   prompt. The new Desktop then replaces the Local Daemon once, which relaunches this
//!   computer's Terminals.
//! - Every change of [`DesktopUpdateState`] is emitted as `desktop-update:state`, download
//!   progress at most every 250 ms.

pub mod extracts;
pub mod install;
pub mod offer;
pub mod plugin;
pub mod store;
pub mod windows;

use crate::hosts::local::SettingStore;
use offer::Reason;
use semver::Version;
use serde::Serialize;
use std::any::Any;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use xshell_release::Channel;

/// The event that carries every state change.
pub const EVENT: &str = "desktop-update:state";
/// How often the release server is asked again.
const EVERY: Duration = Duration::from_secs(3 * 60 * 60);
/// How often a window that found an installer running looks again (amendment 19).
const INSTALLER_RECHECK: Duration = Duration::from_secs(10);
/// The shortest gap between two progress events.
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

/// What the frontend shows (`desktop_update_state` and the event).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopUpdateState {
    pub current: String,
    pub channel: &'static str,
    pub available: Option<Available>,
    /// `available.version` is in the dismissed set.
    pub dismissed: bool,
    pub can_self_update: bool,
    pub reason: Option<Reason>,
    pub phase: Phase,
    /// Download progress, 0..1 (`None`: unknown size, or not downloading).
    pub progress: Option<f64>,
    pub error: Option<UpdateError>,
    pub checking: bool,
    pub last_check_failed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Available {
    pub version: String,
    pub notes: Option<String>,
    pub date: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Idle,
    Downloading,
    Installing,
    Restarting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorKind {
    /// The release server could not be reached.
    Offline,
    /// The download is not signed with the built-in key for the announced version.
    BadSignature,
    /// The offer is not newer than what is installed, or not allowed on the channel.
    Refused,
    /// The install folder is not writable.
    Unwritable,
    /// Another window or a machine update holds `~/.xshell/desktop.lock`.
    Busy,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UpdateError {
    pub kind: ErrorKind,
    pub detail: String,
}

impl UpdateError {
    pub fn new(kind: ErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
        }
    }
}

/// A newer build the release server offers on `channel`.
#[derive(Clone)]
pub struct Offer {
    pub version: Version,
    pub notes: Option<String>,
    pub date: Option<String>,
    /// The channel it was offered on.
    pub channel: Channel,
    /// What [`ReleaseCheck::download`] needs (the plugin's `Update`).
    pub handle: Arc<dyn Any + Send + Sync>,
}

/// The release server, as the checker and the installer see it (the plugin in the app, a
/// fake in tests).
pub trait ReleaseCheck: Send + Sync {
    /// The newest build on `channel` that may be offered, or `None`. `Err`: the check failed.
    fn check(&self, channel: Channel) -> Result<Option<Offer>, String>;
    /// Download and verify `offer`; `progress(done, total)` per chunk.
    fn download(
        &self,
        offer: &Offer,
        progress: &mut dyn FnMut(u64, Option<u64>),
    ) -> Result<Vec<u8>, UpdateError>;
    /// Slice 5 (Windows owner update): the installer `bytes` another Desktop sent for
    /// `version` with `signature`, verified like a download (the key and the signed
    /// version); the offer it can be installed as on `channel`.
    fn staged(
        &self,
        _channel: Channel,
        _version: &Version,
        _signature: &str,
        _bytes: &[u8],
    ) -> Result<Offer, UpdateError> {
        Err(UpdateError::new(
            ErrorKind::Failed,
            "staged installers are not supported here",
        ))
    }
}

type Emit = Arc<dyn Fn(&DesktopUpdateState) + Send + Sync>;

/// What [`DesktopUpdate`] works with.
pub struct Deps {
    pub current: Version,
    pub check: Arc<dyn ReleaseCheck>,
    pub store: Option<Arc<dyn SettingStore>>,
    /// This Desktop's Release Channel now.
    pub channel: Arc<dyn Fn() -> Channel + Send + Sync>,
    /// The Release Channel saved in `settings.json`, read from disk (`None`: unreadable).
    /// Authoritative across windows (amendment 13): an install re-reads it under the lock.
    pub saved_channel: Arc<dyn Fn() -> Option<Channel> + Send + Sync>,
    /// The AppImage this process started from (device and inode, amendment 12).
    pub started_from: Option<install::FileId>,
    /// [`offer::can_self_update`] for this process.
    pub probe: Arc<dyn Fn() -> Result<PathBuf, Reason> + Send + Sync>,
    /// `~/.xshell/desktop.lock` (`None`: no home directory).
    pub lock_path: Option<PathBuf>,
    /// Whether a machine update of this computer is open (slice 4, amendment 7: from the
    /// Daemon's swap until its trial is accepted or rolled back). Asked under the lock.
    pub machine_update_open: Arc<dyn Fn() -> bool + Send + Sync>,
    pub emit: Emit,
    /// Restart into the replaced AppImage, past the quit prompt.
    pub restart: Arc<dyn Fn() + Send + Sync>,
    /// Windows (slice 5): the installer path instead of the AppImage replacement.
    pub windows: Option<windows::WindowsOps>,
}

struct Core {
    available: Option<Offer>,
    phase: Phase,
    progress: Option<f64>,
    error: Option<UpdateError>,
    checking: bool,
    last_check_failed: bool,
    /// A check was asked for.
    asked: bool,
    /// Held from a successful replacement until the process ends.
    held: Option<install::UpdateLock>,
    /// The owner update prepared for this machine's Daemon (slice 5).
    owner: Option<windows::OwnerHeld>,
    /// The owner preparation running now and its deadline (amendment 14): a worker whose
    /// operation is no longer this one, or that finishes late, keeps nothing.
    preparing: Option<(uuid::Uuid, Instant)>,
    /// How long an owner preparation may take.
    prepare_for: Duration,
    /// `error` is the start's "last update did not install" (amendment 16): it stays
    /// through automatic checks until Dismiss or Retry.
    sticky: bool,
    /// The periodic recheck of a running installer is on (amendment 19).
    watching: bool,
}

struct Inner {
    deps: Deps,
    core: Mutex<Core>,
    cv: Condvar,
}

/// The managed state behind the `desktop_update_*` commands.
#[derive(Clone)]
pub struct DesktopUpdate(Arc<Inner>);

impl DesktopUpdate {
    pub fn new(deps: Deps) -> Self {
        Self(Arc::new(Inner {
            deps,
            core: Mutex::new(Core {
                available: None,
                phase: Phase::Idle,
                progress: None,
                error: None,
                checking: false,
                last_check_failed: false,
                asked: false,
                held: None,
                owner: None,
                preparing: None,
                prepare_for: Duration::from_secs(xshell_protocol::msg::OWNER_PREPARE_SECS),
                sticky: false,
                watching: false,
            }),
            cv: Condvar::new(),
        }))
    }

    /// The failure the start reports once (slice 5: an update that did not install).
    pub fn report_at_start(&self, e: UpdateError) {
        let mut c = self.lock();
        c.error = Some(e);
        c.sticky = true;
        self.emit(&c);
    }

    /// The start after a Windows update (slice 5): judge the pending record under the update
    /// lock (amendment 15). Installed: adopt its channel with `adopt`, and remove the record
    /// only once that is saved (a failed save is tried again at the next start). Over without
    /// installing: report it once (amendment 16). An installer that may still run: leave it.
    pub fn reconcile_at_start(&self, adopt: &dyn Fn(Channel) -> Result<(), String>) {
        if self.reconcile(adopt) {
            self.watch_installer();
        }
    }

    /// [`Self::reconcile_at_start`]'s judgement; `true` while an installer still runs.
    fn reconcile(&self, adopt: &dyn Fn(Channel) -> Result<(), String>) -> bool {
        let Some(w) = &self.0.deps.windows else {
            return false;
        };
        // Another window updating holds the lock: its record is not ours to judge now.
        let Ok(_lock) = self.take_lock() else {
            return false;
        };
        match windows::judge(
            &w.pending,
            &self.0.deps.current,
            windows::now_ms(),
            &*w.alive,
        ) {
            None => {}
            Some(windows::Reconciled::Active) => return true,
            Some(windows::Reconciled::Installed { channel }) => match adopt(channel) {
                Ok(()) => {
                    let _ = std::fs::remove_file(&w.pending);
                }
                Err(e) => crate::log!(
                    "WARN",
                    "xshell: cannot adopt the {channel} release channel: {e}"
                ),
            },
            Some(windows::Reconciled::NotInstalled { target }) => {
                crate::log!("WARN", "xshell: the update to {target} did not install");
                let _ = std::fs::remove_file(&w.pending);
                self.report_at_start(UpdateError::new(
                    ErrorKind::Failed,
                    windows::NOT_INSTALLED_DETAIL,
                ));
            }
            Some(windows::Reconciled::Corrupt) => {
                let _ = std::fs::remove_file(&w.pending);
            }
        }
        false
    }

    /// Amendment 19: a window that found an installer running looks again (every
    /// [`INSTALLER_RECHECK`], and on Retry) until it has ended; an installer that ended
    /// without installing is then reported like at a start, and Retry is free again. Returns
    /// whether it still runs.
    pub fn recheck_installer(&self) -> bool {
        // Only a start running the target version adopts; here the record stays for it.
        let running = self.reconcile(&|_| Err("adopted at the next start".into()));
        if !running {
            self.lock().watching = false;
        }
        running
    }

    /// Start the periodic [`Self::recheck_installer`] (once per process).
    fn watch_installer(&self) {
        {
            let mut c = self.lock();
            if c.watching {
                return;
            }
            c.watching = true;
        }
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("installer-watch".into())
            .spawn(move || loop {
                std::thread::sleep(INSTALLER_RECHECK);
                if !me.recheck_installer() {
                    return;
                }
            });
        if spawned.is_err() {
            self.lock().watching = false;
        }
    }

    /// Whether the pending record names an installer that may still run (amendment 13).
    pub fn installer_may_run(&self) -> bool {
        self.0.deps.windows.as_ref().is_some_and(|w| {
            windows::read_pending(&w.pending)
                .is_some_and(|p| p.active(windows::now_ms(), &*w.alive))
        })
    }

    /// Test seam: a shorter owner preparation deadline.
    #[cfg(test)]
    fn set_prepare_for(&self, d: Duration) {
        self.lock().prepare_for = d;
    }

    fn lock(&self) -> MutexGuard<'_, Core> {
        self.0.core.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn snapshot(&self, c: &Core) -> DesktopUpdateState {
        let d = &self.0.deps;
        let probe = (d.probe)();
        let available = c.available.as_ref().map(|o| Available {
            version: o.version.to_string(),
            notes: o.notes.clone(),
            date: o.date.clone(),
        });
        let dismissed = available
            .as_ref()
            .is_some_and(|a| store::is_dismissed(d.store.as_deref(), &a.version));
        DesktopUpdateState {
            current: d.current.to_string(),
            channel: (d.channel)().as_str(),
            available,
            dismissed,
            can_self_update: probe.is_ok(),
            reason: probe.err(),
            phase: c.phase,
            progress: c.progress,
            error: c.error.clone(),
            checking: c.checking,
            last_check_failed: c.last_check_failed,
        }
    }

    /// Emit the state, with the core still locked so events keep their order.
    fn emit(&self, c: &Core) {
        (self.0.deps.emit)(&self.snapshot(c));
    }

    pub fn state(&self) -> DesktopUpdateState {
        let c = self.lock();
        self.snapshot(&c)
    }

    /// Ask the checker thread to check now.
    pub fn wake(&self) {
        self.lock().asked = true;
        self.0.cv.notify_all();
    }

    /// Start the checker thread: a check now, then every `period` or when woken.
    pub fn spawn_checker(&self) {
        self.spawn_checker_every(EVERY);
    }

    fn spawn_checker_every(&self, period: Duration) {
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("desktop-update".into())
            .spawn(move || loop {
                me.check_once();
                let c = me.lock();
                let (mut c, _) =
                    me.0.cv
                        .wait_timeout_while(c, period, |c| !c.asked)
                        .unwrap_or_else(|e| e.into_inner());
                c.asked = false;
            });
        if let Err(e) = spawned {
            crate::log!("WARN", "xshell: cannot check for Desktop updates: {e}");
        }
    }

    /// Ask the release server once (skipped while an update runs).
    pub fn check_once(&self) {
        let channel = {
            let mut c = self.lock();
            if c.phase != Phase::Idle {
                return;
            }
            c.checking = true;
            self.emit(&c);
            (self.0.deps.channel)()
        };
        let r = self.0.deps.check.check(channel);
        let mut c = self.lock();
        c.checking = false;
        // A result for a channel no longer followed, or one that arrives while an update
        // runs, changes nothing (the channel change asked for a new check).
        if c.phase == Phase::Idle && (self.0.deps.channel)() == channel {
            match r {
                Ok(offer) => {
                    let offer = offer.filter(|o| {
                        o.channel == channel
                            && offer::accept(&self.0.deps.current, channel, &o.version).is_ok()
                    });
                    let same = |a: &Option<Offer>, b: &Option<Offer>| {
                        a.as_ref().map(|o| &o.version) == b.as_ref().map(|o| &o.version)
                    };
                    if !same(&c.available, &offer) && !c.sticky {
                        c.error = None;
                    }
                    c.available = offer;
                    c.last_check_failed = false;
                }
                Err(e) => {
                    crate::log!("WARN", "xshell: Desktop update check failed: {e}");
                    c.last_check_failed = true;
                }
            }
        }
        self.emit(&c);
    }

    /// Change the Release Channel with `set`, refused while an update runs (amendment 9).
    /// A change discards the offer held and asks again.
    pub fn change_channel(&self, set: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        let mut c = self.lock();
        if c.phase != Phase::Idle {
            return Err("the release channel cannot change while xshell updates itself".into());
        }
        // Another window updating holds the lock: the channel it revalidates against must not
        // change under it (amendment 13).
        let _lock = match &self.0.deps.lock_path {
            Some(p) => Some(install::UpdateLock::try_acquire(p).map_err(|e| match e {
                install::LockError::Busy => {
                    "the release channel cannot change while xshell updates itself".to_string()
                }
                install::LockError::Io(e) => e.to_string(),
            })?),
            None => None,
        };
        let before = (self.0.deps.channel)();
        set()?;
        if (self.0.deps.channel)() != before {
            c.available = None;
            if !c.sticky {
                c.error = None;
            }
            self.emit(&c);
        }
        c.asked = true;
        drop(c);
        self.0.cv.notify_all();
        Ok(())
    }

    /// Hide `version`'s notice (D6), and clear an idle failure (amendment 17). Refused while
    /// an update runs (D12).
    pub fn dismiss(&self, version: &str) -> Result<(), String> {
        let mut c = self.lock();
        if c.phase != Phase::Idle {
            return Err("an update is running".into());
        }
        store::dismiss(self.0.deps.store.as_deref(), version, &self.0.deps.current)?;
        c.error = None;
        c.sticky = false;
        self.emit(&c);
        Ok(())
    }

    /// Start installing the offered build on a thread of its own. `Err` when nothing can
    /// start (an update already runs, nothing is offered, this copy cannot update itself);
    /// what happens afterwards is in the state.
    pub fn install(&self) -> Result<(), String> {
        let offline = self
            .lock()
            .error
            .as_ref()
            .is_some_and(|e| e.kind == ErrorKind::Offline);
        if offline {
            return self.retry_after_offline();
        }
        let offer = self.begin()?;
        let me = self.clone();
        std::thread::Builder::new()
            .name("desktop-update-install".into())
            .spawn(move || me.run(offer))
            .map(|_| ())
            .map_err(|e| {
                self.fail(UpdateError::new(ErrorKind::Failed, e.to_string()));
                e.to_string()
            })
    }

    /// Retry after an offline failure, as one operation (amendment 16): check, wait for the
    /// answer, then install the refreshed offer.
    fn retry_after_offline(&self) -> Result<(), String> {
        {
            let mut c = self.lock();
            if c.phase != Phase::Idle {
                return Err("an update is already running".into());
            }
            if let Err(r) = (self.0.deps.probe)() {
                return Err(format!("this copy of xshell cannot update itself ({r:?})"));
            }
            c.phase = Phase::Downloading;
            c.progress = None;
            c.error = None;
            c.sticky = false;
            c.checking = true;
            self.emit(&c);
        }
        let me = self.clone();
        std::thread::Builder::new()
            .name("desktop-update-install".into())
            .spawn(move || me.run_refreshed())
            .map(|_| ())
            .map_err(|e| {
                self.fail(UpdateError::new(ErrorKind::Failed, e.to_string()));
                e.to_string()
            })
    }

    /// The check of [`Self::retry_after_offline`], then the install of what it offers.
    fn run_refreshed(&self) {
        let d = &self.0.deps;
        let channel = (d.channel)();
        let r = d.check.check(channel);
        let offer = {
            let mut c = self.lock();
            c.checking = false;
            match r {
                Ok(offer) => {
                    c.last_check_failed = false;
                    c.available = offer.filter(|o| {
                        o.channel == channel
                            && offer::accept(&d.current, channel, &o.version).is_ok()
                    });
                    c.available.clone()
                }
                Err(e) => {
                    c.last_check_failed = true;
                    drop(c);
                    return self.fail(UpdateError::new(ErrorKind::Offline, e));
                }
            }
        };
        match offer {
            Some(o) => self.run(o),
            None => {
                let mut c = self.lock();
                c.phase = Phase::Idle;
                c.progress = None;
                self.emit(&c);
            }
        }
    }

    /// Check the preconditions and move to Downloading.
    fn begin(&self) -> Result<Offer, String> {
        let mut c = self.lock();
        if c.phase != Phase::Idle {
            return Err("an update is already running".into());
        }
        let offer = c.available.clone().ok_or("no update is offered")?;
        if let Err(r) = (self.0.deps.probe)() {
            return Err(format!("this copy of xshell cannot update itself ({r:?})"));
        }
        c.phase = Phase::Downloading;
        c.progress = None;
        c.error = None;
        c.sticky = false;
        self.emit(&c);
        Ok(offer)
    }

    fn fail(&self, e: UpdateError) {
        let mut c = self.lock();
        c.phase = Phase::Idle;
        c.progress = None;
        c.error = Some(e);
        self.emit(&c);
    }

    fn set_phase(&self, p: Phase) {
        let mut c = self.lock();
        c.phase = p;
        if p != Phase::Downloading {
            c.progress = None;
        }
        self.emit(&c);
    }

    /// Channel, offer and installed version, checked under the lock: refused unless the
    /// channel is the one the offer came from, the offer is still allowed on it and it is
    /// strictly newer than the AppImage installed now (another window may have updated).
    fn revalidate(&self, offer: &Offer, target: &std::path::Path) -> Result<(), UpdateError> {
        let d = &self.0.deps;
        let refused = |m: String| UpdateError::new(ErrorKind::Refused, m);
        let channel = (d.saved_channel)()
            .ok_or_else(|| refused("the saved release channel cannot be read".into()))?;
        if channel != offer.channel {
            return Err(refused(format!("the release channel changed to {channel}")));
        }
        offer::accept(&d.current, channel, &offer.version).map_err(|r| {
            refused(format!(
                "{} is not offered on {channel}: {r:?}",
                offer.version
            ))
        })?;
        let installed =
            install::installed_version(target, &d.current, d.started_from).ok_or_else(|| {
                refused("the installed xshell was replaced and its version is unknown".into())
            })?;
        if !offer.version.cmp_precedence(&installed).is_gt() {
            return Err(refused(format!("xshell {installed} is already installed")));
        }
        Ok(())
    }

    /// The update itself, after [`Self::begin`].
    fn run(&self, offer: Offer) {
        if let Err(e) = self.run_inner(&offer) {
            self.fail(e);
        }
    }

    /// `~/.xshell/desktop.lock`, taken without waiting.
    fn take_lock(&self) -> Result<install::UpdateLock, UpdateError> {
        let lock_path = self
            .0
            .deps
            .lock_path
            .as_deref()
            .ok_or_else(|| UpdateError::new(ErrorKind::Failed, "no home directory"))?;
        install::UpdateLock::try_acquire(lock_path).map_err(|e| match e {
            install::LockError::Busy => UpdateError::new(
                ErrorKind::Busy,
                "another xshell window or a machine update is updating xshell",
            ),
            install::LockError::Io(e) => UpdateError::new(ErrorKind::Failed, e.to_string()),
        })
    }

    fn run_inner(&self, offer: &Offer) -> Result<(), UpdateError> {
        let d = &self.0.deps;
        let lock = self.take_lock()?;
        if let Some(w) = &d.windows {
            return self.run_windows(w, offer, lock);
        }
        // Slice 4, amendment 7: a machine update owns the AppImage and its `.prev` until it
        // is accepted or rolled back; never touch either meanwhile.
        let machine_busy = || {
            (d.machine_update_open)().then(|| {
                UpdateError::new(
                    ErrorKind::Busy,
                    "a machine update of this computer is replacing xshell",
                )
            })
        };
        if let Some(e) = machine_busy() {
            return Err(e);
        }
        let target = (d.probe)().map_err(|r| match r {
            Reason::Unwritable => {
                UpdateError::new(ErrorKind::Unwritable, "the folder is not writable")
            }
            r => UpdateError::new(ErrorKind::Failed, format!("cannot update itself: {r:?}")),
        })?;
        // Before downloading too: nothing to fetch when another window already installed it.
        self.revalidate(offer, &target)?;
        let mut last: Option<Instant> = None;
        let bytes = d.check.download(offer, &mut |done, total| {
            let p = total
                .filter(|t| *t > 0)
                .map(|t| (done as f64 / t as f64).min(1.0));
            if last.is_none_or(|l| l.elapsed() >= PROGRESS_EVERY) || p == Some(1.0) {
                last = Some(Instant::now());
                let mut c = self.lock();
                c.progress = p;
                self.emit(&c);
            }
        })?;
        self.set_phase(Phase::Installing);
        self.revalidate(offer, &target)?;
        if let Some(e) = machine_busy() {
            return Err(e);
        }
        if (d.probe)().as_deref() != Ok(target.as_path()) {
            return Err(UpdateError::new(
                ErrorKind::Failed,
                "the AppImage moved during the update",
            ));
        }
        install::replace(&target, &bytes, &offer.version).map_err(|e| match e {
            install::InstallError::Unwritable(e) => {
                UpdateError::new(ErrorKind::Unwritable, e.to_string())
            }
            e => UpdateError::new(ErrorKind::Failed, e.to_string()),
        })?;
        {
            let mut c = self.lock();
            c.held = Some(lock);
            c.phase = Phase::Restarting;
            c.progress = None;
            self.emit(&c);
        }
        (d.restart)();
        Ok(())
    }
}

impl DesktopUpdate {
    /// The download progress callback of an update in progress.
    fn progress_reporter(&self) -> impl FnMut(u64, Option<u64>) + '_ {
        let mut last: Option<Instant> = None;
        move |done, total| {
            let p = total
                .filter(|t| *t > 0)
                .map(|t| (done as f64 / t as f64).min(1.0));
            if last.is_none_or(|l| l.elapsed() >= PROGRESS_EVERY) || p == Some(1.0) {
                last = Some(Instant::now());
                let mut c = self.lock();
                c.progress = p;
                self.emit(&c);
            }
        }
    }

    /// Windows (slice 5): channel and offer as on Linux when `own` (this Desktop's own
    /// update follows its saved channel; an owner update brings its channel), and the target
    /// strictly newer than the version the installer registered (amendment 7).
    fn revalidate_windows(
        &self,
        w: &windows::WindowsOps,
        offer: &Offer,
        own: bool,
    ) -> Result<(), UpdateError> {
        let d = &self.0.deps;
        let refused = |m: String| UpdateError::new(ErrorKind::Refused, m);
        if own {
            let channel = (d.saved_channel)()
                .ok_or_else(|| refused("the saved release channel cannot be read".into()))?;
            if channel != offer.channel {
                return Err(refused(format!("the release channel changed to {channel}")));
            }
        }
        offer::accept(&d.current, offer.channel, &offer.version).map_err(|r| {
            refused(format!(
                "{} is not offered on {}: {r:?}",
                offer.version, offer.channel
            ))
        })?;
        windows::newer_than_installed(&offer.version, (w.installed)().as_ref()).map_err(refused)
    }

    /// This Desktop's own update on Windows, after [`Self::begin`] and under the lock.
    fn run_windows(
        &self,
        w: &windows::WindowsOps,
        offer: &Offer,
        lock: install::UpdateLock,
    ) -> Result<(), UpdateError> {
        if let Err(r) = (self.0.deps.probe)() {
            return Err(UpdateError::new(
                ErrorKind::Failed,
                format!("cannot update itself: {r:?}"),
            ));
        }
        self.revalidate_windows(w, offer, true)?;
        let bytes = {
            let mut report = self.progress_reporter();
            self.0.deps.check.download(offer, &mut report)?
        };
        self.install_windows(w, offer, &bytes, lock, windows::Asker::Own, true, None)
    }

    /// Run the installer (slice 5): revalidate under the lock, write the pending record,
    /// start the installer. The process normally ends inside `install`. When the installer
    /// cannot start after the orderly exit already ran, this Desktop relaunches itself and the
    /// next start reports the failure from the record (amendment 6a); before that, the record
    /// goes and the failure is reported here.
    #[allow(clippy::too_many_arguments)]
    fn install_windows(
        &self,
        w: &windows::WindowsOps,
        offer: &Offer,
        bytes: &[u8],
        lock: install::UpdateLock,
        asker: windows::Asker,
        own: bool,
        ack: Option<&dyn Fn()>,
    ) -> Result<(), UpdateError> {
        self.set_phase(Phase::Installing);
        if let Err(e) = installer_running(w) {
            // Look again until that installer has ended (amendment 19).
            self.watch_installer();
            return Err(e);
        }
        self.revalidate_windows(w, offer, own)?;
        windows::write_pending(
            &w.pending,
            &windows::Pending {
                target: offer.version.to_string(),
                channel: offer.channel.as_str().into(),
                asker,
                at_ms: windows::now_ms(),
                state: windows::Attempt::Launching,
                pid: None,
                started: None,
            },
        )
        .map_err(|e| {
            UpdateError::new(ErrorKind::Failed, format!("cannot record the update: {e}"))
        })?;
        // An owner update tells its Daemon that the installer starts now (amendment 12).
        if let Some(ack) = ack {
            ack();
        }
        let r = (w.install)(offer, bytes);
        if r.is_ok() || (w.exited)() {
            // The installer process, recorded while this process still holds the lock: other
            // windows see the attempt as running exactly while that process lives.
            if let Ok(Some(id)) = &r {
                if let Err(e) = windows::set_process(&w.pending, *id) {
                    crate::log!("WARN", "xshell: cannot record the installer process: {e}");
                }
            }
            {
                let mut c = self.lock();
                c.held = Some(lock);
                c.phase = Phase::Restarting;
                c.progress = None;
                self.emit(&c);
            }
            match r {
                // The installer restarts xshell.
                Ok(_) => (w.exit)(),
                Err(e) => {
                    crate::log!(
                        "WARN",
                        "xshell: the installer could not be started: {}",
                        e.detail
                    );
                    // The attempt is over: the next start reports it at once.
                    windows::mark_failed(&w.pending);
                    (w.relaunch)();
                }
            }
            return Ok(());
        }
        let _ = std::fs::remove_file(&w.pending);
        r.map(|_| ())
    }

    /// Prepare owner update `op` (slice 5, Windows): this Desktop's Daemon asks, for another
    /// Desktop, whether `channel` has a newer installer (download and verify it), or to verify
    /// the installer that Desktop sent (`staged`). Blocks; call it off the link's thread.
    pub fn owner_prepare(
        &self,
        op: uuid::Uuid,
        channel: Channel,
        staged: Option<xshell_protocol::msg::StagedInstaller>,
    ) -> xshell_protocol::msg::OwnerOutcome {
        use xshell_protocol::msg::OwnerOutcome as O;
        let d = &self.0.deps;
        let failed = |m: String| O::Failed { detail: Some(m) };
        let Some(w) = &d.windows else {
            return failed("this xshell does not run an installer".into());
        };
        if let Err(r) = (d.probe)() {
            return failed(format!("{r:?}"));
        }
        if self.lock().phase != Phase::Idle {
            return O::Busy;
        }
        // Nothing changes here; another window updating holds the lock, or an installer
        // started earlier may still run.
        match self.take_lock() {
            Ok(l) => {
                let running = installer_running(w);
                drop(l);
                if running.is_err() {
                    self.watch_installer();
                    return O::Busy;
                }
            }
            Err(e) if e.kind == ErrorKind::Busy => return O::Busy,
            Err(e) => return failed(e.detail),
        }
        // This operation supersedes any earlier preparation (amendment 14).
        {
            let mut c = self.lock();
            let deadline = Instant::now() + c.prepare_for;
            c.preparing = Some((op, deadline));
            c.owner = None;
        }
        let (offer, bytes) = match staged {
            Some(s) => {
                let Ok(version) = Version::parse(&s.version) else {
                    return O::Bad {
                        detail: Some("not a version".into()),
                    };
                };
                let bytes = match read_staged(std::path::Path::new(&s.path)) {
                    Ok(b) => b,
                    Err(e) => return failed(e),
                };
                match d.check.staged(channel, &version, &s.signature, &bytes) {
                    Ok(o) => (o, bytes),
                    Err(e) if e.kind == ErrorKind::BadSignature => {
                        return O::Bad {
                            detail: Some(e.detail),
                        }
                    }
                    Err(e) => return failed(e.detail),
                }
            }
            None => {
                let offer = match d.check.check(channel) {
                    Err(_) => return O::Unreachable,
                    Ok(None) => {
                        return O::Current {
                            version: d.current.to_string(),
                        }
                    }
                    Ok(Some(o)) => o,
                };
                match d.check.download(&offer, &mut |_, _| {}) {
                    Ok(b) => (offer, b),
                    Err(e) => {
                        return match e.kind {
                            ErrorKind::Offline => O::Unreachable,
                            ErrorKind::BadSignature => O::Bad {
                                detail: Some(e.detail),
                            },
                            _ => failed(e.detail),
                        }
                    }
                }
            }
        };
        if let Err(e) = self.revalidate_windows(w, &offer, false) {
            return O::Bad {
                detail: Some(e.detail),
            };
        }
        let version = offer.version.to_string();
        let mut c = self.lock();
        match c.preparing {
            Some((p, deadline)) if p == op && Instant::now() < deadline => {
                c.preparing = None;
                c.owner = Some(windows::OwnerHeld { op, offer, bytes });
                O::Ready { version }
            }
            // A newer operation took over, or the Daemon gave up on this one: keep nothing.
            _ => failed("the preparation was superseded or ran out of time".into()),
        }
    }

    /// Install what owner update `op` prepared (slice 5). The process normally ends inside.
    /// The Daemon froze before it pushed the commit, so on any failure here this Desktop
    /// relaunches itself (a fresh Daemon; the asking Desktop then sees the machine back on
    /// its old version).
    ///
    /// `ack` tells the Daemon right before the installer starts (amendment 12). A failure
    /// before that leaves this Desktop running: without the acknowledgement the Daemon thaws
    /// by itself. A failure after it relaunches this Desktop (its Daemon ends with it).
    pub fn owner_commit(&self, op: uuid::Uuid, ack: &dyn Fn()) -> Result<(), UpdateError> {
        let d = &self.0.deps;
        let w = d
            .windows
            .as_ref()
            .ok_or_else(|| UpdateError::new(ErrorKind::Failed, "no installer here"))?;
        let acked = std::sync::atomic::AtomicBool::new(false);
        let ack = || {
            acked.store(true, std::sync::atomic::Ordering::SeqCst);
            ack();
        };
        let r = self.owner_commit_inner(w, op, &ack);
        if let Err(e) = &r {
            crate::log!(
                "WARN",
                "xshell: the update another Desktop asked for failed: {}",
                e.detail
            );
            if acked.load(std::sync::atomic::Ordering::SeqCst) {
                self.fail(e.clone());
                (w.relaunch)();
            } else {
                // Not this Desktop's own update: nothing to report in its notice.
                let mut c = self.lock();
                c.phase = Phase::Idle;
                c.progress = None;
                self.emit(&c);
            }
        }
        r
    }

    fn owner_commit_inner(
        &self,
        w: &windows::WindowsOps,
        op: uuid::Uuid,
        ack: &dyn Fn(),
    ) -> Result<(), UpdateError> {
        let held = {
            let mut c = self.lock();
            if c.phase != Phase::Idle {
                return Err(UpdateError::new(ErrorKind::Busy, "an update is running"));
            }
            match c.owner.take() {
                Some(h) if h.op == op => {
                    c.phase = Phase::Installing;
                    c.error = None;
                    self.emit(&c);
                    h
                }
                other => {
                    c.owner = other;
                    return Err(UpdateError::new(
                        ErrorKind::Failed,
                        "no update was prepared for this request",
                    ));
                }
            }
        };
        self.take_lock().and_then(|lock| {
            self.install_windows(
                w,
                &held.offer,
                &held.bytes,
                lock,
                windows::Asker::Remote,
                false,
                Some(ack),
            )
        })
    }
}

/// Busy while the pending record names an installer that may still run (amendment 13);
/// the caller holds the update lock.
fn installer_running(w: &windows::WindowsOps) -> Result<(), UpdateError> {
    match windows::read_pending(&w.pending) {
        Some(p) if p.active(windows::now_ms(), &*w.alive) => Err(UpdateError::new(
            ErrorKind::Busy,
            format!("the installer of xshell {} may still be running", p.target),
        )),
        _ => Ok(()),
    }
}

/// The largest staged installer read (as the Daemon's stage limit).
const STAGED_MAX: u64 = xshell_protocol::msg::STAGE_DESKTOP_MAX_BYTES;

fn read_staged(path: &std::path::Path) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    f.take(STAGED_MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > STAGED_MAX {
        return Err("the installer is too large".into());
    }
    Ok(bytes)
}

// ── Commands ──────────────────────────────────────────────────────────────

#[tauri::command]
pub fn desktop_update_state(state: tauri::State<'_, DesktopUpdate>) -> DesktopUpdateState {
    state.state()
}

/// Check now (the result arrives as an event).
#[tauri::command]
pub fn desktop_update_check(state: tauri::State<'_, DesktopUpdate>) {
    state.wake();
}

#[tauri::command]
pub fn desktop_update_install(state: tauri::State<'_, DesktopUpdate>) -> Result<(), String> {
    state.install()
}

#[tauri::command]
pub fn desktop_update_dismiss(
    state: tauri::State<'_, DesktopUpdate>,
    version: String,
) -> Result<(), String> {
    state.dismiss(&version)
}

// ── Wiring ────────────────────────────────────────────────────────────────

/// [`offer::can_self_update`] for this process.
fn probe_self(appimage: Option<std::ffi::OsString>) -> Result<PathBuf, Reason> {
    let bundle = tauri::utils::platform::bundle_type();
    let (exe, installation) = windows_installation();
    offer::can_self_update(&offer::Probe {
        linux: cfg!(target_os = "linux"),
        windows: cfg!(windows).then(|| offer::WindowsProbe {
            nsis_bundle: bundle == Some(tauri::utils::config::BundleType::Nsis),
            exe: exe.as_deref(),
            installation: installation.as_ref(),
        }),
        appimage_bundle: bundle == Some(tauri::utils::config::BundleType::AppImage),
        appimage: appimage.as_deref(),
    })
}

/// Slice 5, amendment 9: this process is the Windows Desktop's registered installation (the
/// NSIS binary in `InstallLocation`): it updates itself and its Daemon hands it machine
/// updates (`--owner-updates`). Never elsewhere.
pub fn registered_installation() -> bool {
    cfg!(windows) && probe_self(None).is_ok()
}

/// The bundle's product name (`productName` in `tauri.conf.json`): the NSIS uninstall key.
#[cfg_attr(not(windows), allow(dead_code))]
pub const PRODUCT: &str = "xshell";

/// Windows (slice 5): the running executable and what the installer registered.
#[cfg(windows)]
fn windows_installation() -> (
    Option<PathBuf>,
    Option<xshell_core::installation::Installation>,
) {
    (
        std::env::current_exe().ok(),
        xshell_core::installation::registered(PRODUCT).ok(),
    )
}

#[cfg(not(windows))]
fn windows_installation() -> (
    Option<PathBuf>,
    Option<xshell_core::installation::Installation>,
) {
    (None, None)
}

/// Windows (slice 5): the installer path, through the plugin and the registry.
#[cfg(windows)]
fn windows_ops(
    app: &tauri::App,
    before_exit: Arc<dyn Fn() + Send + Sync>,
) -> Option<windows::WindowsOps> {
    let pending = dirs::home_dir()?
        .join(".xshell")
        .join("server")
        .join("machine-update");
    let relauncher = app.handle().clone();
    let app_name = app.package_info().name.clone();
    Some(windows::WindowsOps {
        installed: Arc::new(|| {
            xshell_core::installation::registered(PRODUCT)
                .ok()
                .and_then(|i| xshell_core::installation::installed_version(&i))
        }),
        install: Arc::new(move |offer: &Offer, bytes: &[u8]| {
            plugin::launch_installer(offer, bytes, &app_name, &*before_exit)
        }),
        alive: Arc::new(xshell_core::installation::process_alive),
        exit: Arc::new(|| {
            std::process::exit(0);
        }),
        exited: Arc::new(|| plugin::EXITED_FOR_INSTALLER.load(std::sync::atomic::Ordering::SeqCst)),
        relaunch: Arc::new(move || restart_past_prompt(&relauncher)),
        pending,
    })
}

#[cfg(not(windows))]
fn windows_ops(
    _app: &tauri::App,
    _before_exit: Arc<dyn Fn() + Send + Sync>,
) -> Option<windows::WindowsOps> {
    None
}

/// Restart this process past the quit prompt.
fn restart_past_prompt(app: &tauri::AppHandle) {
    use tauri::Manager as _;
    if let Some(q) = app.try_state::<crate::hosts::quit::QuitState>() {
        q.set_bypass();
    }
    app.request_restart();
}

/// The Release Channel saved in `settings.json` on disk: stable when the file or the key is
/// missing (as at startup), `None` when the file cannot be read or parsed.
fn saved_channel(path: Option<&std::path::Path>) -> Option<Channel> {
    let text = match std::fs::read_to_string(path?) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Channel::Stable),
        Err(_) => return None,
    };
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some(
        v.get(crate::hosts::latest::RELEASE_CHANNEL_KEY)
            .and_then(|c| c.as_str())
            .and_then(Channel::parse)
            .unwrap_or_default(),
    )
}

/// Set up the Desktop update in `setup` (after `Hosts`): migrate the settings, manage the
/// state, start the checker and the extract cleanup.
pub fn setup(app: &tauri::App) {
    use tauri::{Emitter as _, Manager as _};
    let hosts = app.state::<crate::hosts::Hosts>();
    let store = hosts.store.clone();
    if let Err(e) = store::migrate(store.as_deref()) {
        crate::log!(
            "WARN",
            "xshell: cannot migrate the dismissed update version: {e}"
        );
    }
    let current = app.package_info().version.clone();
    let get = crate::hosts::latest::get_base(&|k| std::env::var_os(k));
    // Windows (slice 5): the plugin exits the process right after starting the installer;
    // first the orderly exit `RunEvent::Exit` would have done.
    let exiting = app.handle().clone();
    let before_exit: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        plugin::EXITED_FOR_INSTALLER.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(q) = exiting.try_state::<crate::hosts::quit::QuitState>() {
            q.set_bypass();
        }
        crate::orderly_exit(&exiting);
        crate::log!("INFO", "{}", crate::log::exit_line("update"));
        exiting.cleanup_before_exit();
    });
    let check = plugin::PluginCheck::new(app.handle().clone(), get, current.clone())
        .with_before_exit(before_exit.clone());
    let win = windows_ops(app, before_exit);
    let manager = hosts.manager.clone();
    #[cfg(target_os = "linux")]
    let appimage = app.env().appimage;
    #[cfg(not(target_os = "linux"))]
    let appimage: Option<std::ffi::OsString> = None;
    let started_from = appimage
        .as_deref()
        .and_then(|p| install::file_id(std::path::Path::new(p)));
    let settings = app
        .path()
        .app_data_dir()
        .ok()
        .map(|d| d.join("settings.json"));
    let emitter = app.handle().clone();
    let restarter = app.handle().clone();
    let du = DesktopUpdate::new(Deps {
        current,
        check: Arc::new(check),
        store,
        channel: Arc::new(move || manager.release_channel()),
        saved_channel: Arc::new(move || saved_channel(settings.as_deref())),
        started_from,
        probe: Arc::new(move || probe_self(appimage.clone())),
        lock_path: dirs::home_dir().map(|h| h.join(install::LOCK_REL)),
        windows: win,
        machine_update_open: Arc::new(|| {
            dirs::home_dir()
                .is_some_and(|h| xshell_hostlink::desktop_install::machine_update_open(&h))
        }),
        emit: Arc::new(move |s| {
            let _ = emitter.emit(EVENT, s);
        }),
        // The relaunch never asks about running Terminals (`prevent_exit` is ignored for a
        // restart anyway; the bypass keeps the prompt from showing).
        restart: Arc::new(move || restart_past_prompt(&restarter)),
    });
    // Slice 5: the start after a Windows update judges its pending record.
    du.reconcile_at_start(&|channel| hosts.adopt_channel(channel));
    #[cfg_attr(not(windows), allow(unused_variables))]
    let installer_may_run = du.installer_may_run();
    du.spawn_checker();
    app.manage(du);
    extracts::sweep_in_background();
    // Windows: the updater's leftover installer folders in %TEMP%.
    #[cfg(windows)]
    sweep_updater_temp_in_background(app.package_info().name.clone(), installer_may_run);
}

/// Windows (slice 5): remove the installer folders the updater plugin left in `%TEMP%`
/// (`<app>-<version>-updater-*`), off the start, unless an installer may still run.
#[cfg(windows)]
fn sweep_updater_temp_in_background(app_name: String, installer_may_run: bool) {
    let _ = std::thread::Builder::new()
        .name("updater-temp-sweep".into())
        .spawn(move || {
            let temp = std::env::temp_dir();
            for p in windows::sweep_updater_temp(
                &temp,
                &app_name,
                installer_may_run,
                windows::UPDATER_TEMP_MIN_AGE,
            ) {
                crate::log!(
                    "INFO",
                    "xshell: removed the old installer folder {}",
                    p.display()
                );
            }
        });
}

#[cfg(test)]
mod tests {
    use super::store::tests::Mem;
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    fn appimage(tag: &str) -> Vec<u8> {
        let mut b = b"\x7fELF\x02\x01\x01\0AI\x02\0\0\0\0\0".to_vec();
        b.extend_from_slice(tag.as_bytes());
        b
    }

    /// Answers per channel; downloads return `bytes` or `fail`, after `gate` lets them go.
    #[derive(Default)]
    struct Fake {
        offers: Mutex<std::collections::HashMap<&'static str, Result<Option<String>, String>>>,
        bytes: Mutex<Vec<u8>>,
        fail: Mutex<Option<UpdateError>>,
        checks: AtomicUsize,
        gate: Mutex<Option<mpsc::Receiver<()>>>,
        started: Mutex<Option<mpsc::Sender<()>>>,
        check_delay: Mutex<Option<Duration>>,
    }

    impl ReleaseCheck for Fake {
        fn check(&self, channel: Channel) -> Result<Option<Offer>, String> {
            self.checks.fetch_add(1, Ordering::SeqCst);
            if let Some(d) = *self.check_delay.lock().unwrap() {
                std::thread::sleep(d);
            }
            let r = self
                .offers
                .lock()
                .unwrap()
                .get(channel.as_str())
                .cloned()
                .unwrap_or(Ok(None))?;
            Ok(r.map(|s| Offer {
                version: v(&s),
                notes: Some(format!("notes {s}")),
                date: None,
                channel,
                handle: Arc::new(()),
            }))
        }
        fn download(
            &self,
            _: &Offer,
            progress: &mut dyn FnMut(u64, Option<u64>),
        ) -> Result<Vec<u8>, UpdateError> {
            // The gate is taken before `started` is signalled: otherwise a second download
            // the test starts on that signal could take it first and wait on it for ever.
            // Taken into a local: the guard must not be held while waiting.
            let gate = self.gate.lock().unwrap().take();
            if let Some(s) = self.started.lock().unwrap().take() {
                let _ = s.send(());
            }
            if let Some(g) = gate {
                let _ = g.recv();
            }
            if let Some(e) = self.fail.lock().unwrap().clone() {
                return Err(e);
            }
            let b = self.bytes.lock().unwrap().clone();
            progress(b.len() as u64 / 2, Some(b.len() as u64));
            progress(b.len() as u64, Some(b.len() as u64));
            Ok(b)
        }
        fn staged(
            &self,
            channel: Channel,
            version: &Version,
            signature: &str,
            _bytes: &[u8],
        ) -> Result<Offer, UpdateError> {
            if signature != "good" {
                return Err(UpdateError::new(ErrorKind::BadSignature, "bad signature"));
            }
            Ok(Offer {
                version: version.clone(),
                notes: None,
                date: None,
                channel,
                handle: Arc::new(()),
            })
        }
    }

    /// What a fake installer ran: (version, bytes).
    type Installs = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    /// Slice 5: a Windows Desktop whose installer is a fake. `installed` is the registered
    /// version (a started installer "installs" it); `launch` decides whether the installer
    /// starts; `exited` whether the orderly exit already ran.
    /// The fake installer processes alive now (shared by every world; ids are unique).
    static PROCS: Mutex<Vec<windows::ProcessId>> = Mutex::new(Vec::new());
    static NEXT_PID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1000);

    fn fake_alive(id: windows::ProcessId) -> bool {
        PROCS.lock().unwrap().contains(&id)
    }

    /// The installer process `id` ends.
    fn end_process(id: windows::ProcessId) {
        PROCS.lock().unwrap().retain(|p| *p != id);
    }

    struct WinWorld {
        exits: Arc<AtomicUsize>,
        du: DesktopUpdate,
        fake: Arc<Fake>,
        channel: Arc<Mutex<Channel>>,
        installed: Arc<Mutex<Option<Version>>>,
        installs: Installs,
        launch: Arc<std::sync::atomic::AtomicBool>,
        exited: Arc<std::sync::atomic::AtomicBool>,
        relaunches: Arc<AtomicUsize>,
        pending: PathBuf,
        _dir: Option<tempfile::TempDir>,
    }

    fn win_world_in(
        dir: &std::path::Path,
        current: &str,
        installed: Arc<Mutex<Option<Version>>>,
    ) -> WinWorld {
        let fake = Arc::new(Fake::default());
        let channel = Arc::new(Mutex::new(Channel::Stable));
        let installs: Installs = Arc::default();
        let launch = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let relaunches = Arc::new(AtomicUsize::new(0));
        let exits = Arc::new(AtomicUsize::new(0));
        let pending = dir.join(".xshell/server/machine-update");
        let exe = dir.join("xshell/xshell.exe");
        let xs = exits.clone();
        let (ch, ch2) = (channel.clone(), channel.clone());
        let (inst, inst2, ins, la, ex, rl) = (
            installed.clone(),
            installed.clone(),
            installs.clone(),
            launch.clone(),
            exited.clone(),
            relaunches.clone(),
        );
        let du = DesktopUpdate::new(Deps {
            current: v(current),
            check: fake.clone(),
            store: Some(Arc::new(Mem::default())),
            channel: Arc::new(move || *ch.lock().unwrap()),
            saved_channel: Arc::new(move || Some(*ch2.lock().unwrap())),
            started_from: None,
            probe: Arc::new(move || Ok(exe.clone())),
            lock_path: Some(dir.join(install::LOCK_REL)),
            windows: Some(windows::WindowsOps {
                installed: Arc::new(move || inst.lock().unwrap().clone()),
                install: Arc::new(move |o: &Offer, b: &[u8]| {
                    if !la.load(Ordering::SeqCst) {
                        return Err(UpdateError::new(ErrorKind::Failed, "ShellExecuteW failed"));
                    }
                    ins.lock()
                        .unwrap()
                        .push((o.version.to_string(), b.to_vec()));
                    *inst2.lock().unwrap() = Some(o.version.clone());
                    // A running installer process.
                    let id = windows::ProcessId {
                        pid: NEXT_PID.fetch_add(1, Ordering::SeqCst),
                        started: 42,
                    };
                    PROCS.lock().unwrap().push(id);
                    Ok(Some(id))
                }),
                alive: Arc::new(fake_alive),
                exit: Arc::new(move || {
                    xs.fetch_add(1, Ordering::SeqCst);
                }),
                exited: Arc::new(move || ex.load(Ordering::SeqCst)),
                relaunch: Arc::new(move || {
                    rl.fetch_add(1, Ordering::SeqCst);
                }),
                pending: pending.clone(),
            }),
            machine_update_open: Arc::new(|| false),
            emit: Arc::new(|_| {}),
            restart: Arc::new(|| panic!("Windows never replaces an AppImage")),
        });
        WinWorld {
            exits,
            du,
            fake,
            channel,
            installed,
            installs,
            launch,
            exited,
            relaunches,
            pending,
            _dir: None,
        }
    }

    fn win_world(current: &str, installed: &str) -> WinWorld {
        let dir = tempfile::tempdir().unwrap();
        let mut w = win_world_in(
            dir.path(),
            current,
            Arc::new(Mutex::new(Some(v(installed)))),
        );
        w._dir = Some(dir);
        w
    }

    impl WinWorld {
        fn offer(&self, ch: &'static str, version: Option<&str>) {
            self.fake
                .offers
                .lock()
                .unwrap()
                .insert(ch, Ok(version.map(str::to_string)));
        }
        fn pending(&self) -> Option<windows::Pending> {
            serde_json::from_slice(&std::fs::read(&self.pending).ok()?).ok()
        }
    }

    struct World {
        du: DesktopUpdate,
        fake: Arc<Fake>,
        channel: Arc<Mutex<Channel>>,
        events: Arc<Mutex<Vec<DesktopUpdateState>>>,
        restarts: Arc<AtomicUsize>,
        target: PathBuf,
        dir: tempfile::TempDir,
        store: Arc<Mem>,
        /// A machine update of this computer is open (slice 4).
        machine: Arc<std::sync::atomic::AtomicBool>,
    }

    fn world(current: &str) -> World {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join(".xshell/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let target = bin.join("xshell.AppImage");
        std::fs::write(&target, appimage("old")).unwrap();
        let fake = Arc::new(Fake::default());
        let channel = Arc::new(Mutex::new(Channel::Stable));
        let events: Arc<Mutex<Vec<DesktopUpdateState>>> = Arc::default();
        let restarts = Arc::new(AtomicUsize::new(0));
        let store = Arc::new(Mem::default());
        let ch2 = channel.clone();
        let machine = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (ch, ev, rs, t) = (
            channel.clone(),
            events.clone(),
            restarts.clone(),
            target.clone(),
        );
        let du = DesktopUpdate::new(Deps {
            current: v(current),
            check: fake.clone(),
            store: Some(store.clone()),
            channel: Arc::new(move || *ch.lock().unwrap()),
            saved_channel: Arc::new(move || Some(*ch2.lock().unwrap())),
            started_from: install::file_id(&target),
            probe: Arc::new(move || Ok(t.clone())),
            lock_path: Some(dir.path().join(install::LOCK_REL)),
            windows: None,
            machine_update_open: {
                let m = machine.clone();
                Arc::new(move || m.load(Ordering::SeqCst))
            },
            emit: Arc::new(move |s| ev.lock().unwrap().push(s.clone())),
            restart: Arc::new(move || {
                rs.fetch_add(1, Ordering::SeqCst);
            }),
        });
        World {
            du,
            fake,
            channel,
            events,
            restarts,
            target,
            dir,
            store,
            machine,
        }
    }

    impl World {
        fn offer(&self, ch: &'static str, version: Option<&str>) {
            self.fake
                .offers
                .lock()
                .unwrap()
                .insert(ch, Ok(version.map(str::to_string)));
        }
        fn install_now(&self) -> Result<(), String> {
            let o = self.du.begin()?;
            self.du.run(o);
            Ok(())
        }
    }

    #[test]
    fn state_serializes_as_the_contract_says() {
        let w = world("1.6.0-rjw.90");
        w.offer("stable", Some("1.6.0-rjw.91"));
        w.du.check_once();
        let s = serde_json::to_value(w.du.state()).unwrap();
        assert_eq!(
            s,
            serde_json::json!({
                "current": "1.6.0-rjw.90", "channel": "stable",
                "available": {"version": "1.6.0-rjw.91", "notes": "notes 1.6.0-rjw.91", "date": null},
                "dismissed": false, "canSelfUpdate": true, "reason": null, "phase": "idle",
                "progress": null, "error": null, "checking": false, "lastCheckFailed": false
            })
        );
        let e = serde_json::to_value(UpdateError::new(ErrorKind::BadSignature, "x")).unwrap();
        assert_eq!(
            e,
            serde_json::json!({"kind": "badSignature", "detail": "x"})
        );
        let kinds = [
            ErrorKind::Offline,
            ErrorKind::Refused,
            ErrorKind::Unwritable,
            ErrorKind::Busy,
            ErrorKind::Failed,
        ];
        assert_eq!(
            serde_json::to_value(kinds).unwrap(),
            serde_json::json!(["offline", "refused", "unwritable", "busy", "failed"])
        );
        assert_eq!(
            serde_json::to_value([Phase::Downloading, Phase::Installing, Phase::Restarting])
                .unwrap(),
            serde_json::json!(["downloading", "installing", "restarting"])
        );
    }

    #[test]
    fn check_offers_and_failures() {
        let w = world("1.6.0-rjw.90");
        w.du.check_once();
        assert_eq!(w.du.state().available, None);
        let ev = w.events.lock().unwrap().clone();
        assert!(ev[0].checking && !ev[1].checking);
        w.offer("stable", Some("1.6.0-rjw.91"));
        w.du.check_once();
        assert_eq!(w.du.state().available.unwrap().version, "1.6.0-rjw.91");
        // A failed check keeps what was known.
        w.fake
            .offers
            .lock()
            .unwrap()
            .insert("stable", Err("connection refused".into()));
        w.du.check_once();
        let s = w.du.state();
        assert!(s.last_check_failed);
        assert_eq!(s.available.unwrap().version, "1.6.0-rjw.91");
        assert_eq!(s.error, None);
        // A fake that broke the rules (an older or dev build) is filtered again.
        w.offer("stable", Some("1.6.0-rjw.91.dev.2612051200"));
        w.du.check_once();
        assert_eq!(w.du.state().available, None);
        assert!(!w.du.state().last_check_failed);
    }

    // The Linux AppImage replacement (Unix-only file ids and permissions).
    #[cfg(unix)]
    #[test]
    fn install_replaces_marks_and_restarts() {
        let w = world("1.6.0-rjw.90");
        w.offer("stable", Some("1.6.0-rjw.91"));
        *w.fake.bytes.lock().unwrap() = appimage("new");
        w.du.check_once();
        w.install_now().unwrap();
        assert_eq!(std::fs::read(&w.target).unwrap(), appimage("new"));
        assert_eq!(
            std::fs::read(install::prev_path(&w.target)).unwrap(),
            appimage("old")
        );
        assert_eq!(
            install::installed_version(&w.target, &v("0.0.0"), None),
            Some(v("1.6.0-rjw.91"))
        );
        assert_eq!(w.restarts.load(Ordering::SeqCst), 1);
        let phases: Vec<Phase> = w.events.lock().unwrap().iter().map(|s| s.phase).collect();
        let mut dedup = phases.clone();
        dedup.dedup();
        assert_eq!(
            dedup,
            [
                Phase::Idle,
                Phase::Downloading,
                Phase::Installing,
                Phase::Restarting
            ]
        );
        assert!(w
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.progress == Some(1.0)));
        // The lock stays held until the process ends.
        assert!(matches!(
            install::UpdateLock::try_acquire(&w.dir.path().join(install::LOCK_REL)),
            Err(install::LockError::Busy)
        ));
    }

    // The Linux AppImage replacement (Unix-only file ids and permissions).
    #[cfg(unix)]
    #[test]
    fn offline_download_is_error_offline_and_nothing_changes() {
        let w = world("1.6.0-rjw.90");
        w.offer("stable", Some("1.6.0-rjw.91"));
        *w.fake.fail.lock().unwrap() =
            Some(UpdateError::new(ErrorKind::Offline, "connection refused"));
        w.du.check_once();
        w.install_now().unwrap();
        let s = w.du.state();
        assert_eq!(s.phase, Phase::Idle);
        assert_eq!(s.error.unwrap().kind, ErrorKind::Offline);
        assert_eq!(std::fs::read(&w.target).unwrap(), appimage("old"));
        assert_eq!(w.restarts.load(Ordering::SeqCst), 0);
        // Retry works once the server is back.
        *w.fake.fail.lock().unwrap() = None;
        *w.fake.bytes.lock().unwrap() = appimage("new");
        w.install_now().unwrap();
        assert_eq!(w.du.state().error, None);
        assert_eq!(w.restarts.load(Ordering::SeqCst), 1);
    }

    // The Linux AppImage replacement (Unix-only file ids and permissions).
    #[cfg(unix)]
    #[test]
    fn a_non_appimage_download_is_refused() {
        let w = world("1.6.0-rjw.90");
        w.offer("stable", Some("1.6.0-rjw.91"));
        *w.fake.bytes.lock().unwrap() = b"#!/bin/sh\n".to_vec();
        w.du.check_once();
        w.install_now().unwrap();
        assert_eq!(w.du.state().error.unwrap().kind, ErrorKind::Failed);
        assert_eq!(std::fs::read(&w.target).unwrap(), appimage("old"));
    }

    #[test]
    fn nothing_offered_or_cannot_self_update_does_not_start() {
        let w = world("1.6.0-rjw.90");
        assert!(w.du.install().is_err());
        assert_eq!(w.du.state().phase, Phase::Idle);
        let w = world("1.6.0-rjw.90");
        w.offer("stable", Some("1.6.0-rjw.91"));
        let du = DesktopUpdate::new(Deps {
            probe: Arc::new(|| Err(Reason::NotAppImage)),
            ..take_deps(&w)
        });
        du.check_once();
        let s = du.state();
        assert_eq!(
            (s.can_self_update, s.reason),
            (false, Some(Reason::NotAppImage))
        );
        assert!(s.available.is_some(), "still offered, for the manual text");
        assert!(du.install().is_err());
    }

    /// Rebuild deps sharing `w`'s fakes.
    fn take_deps(w: &World) -> Deps {
        let ch = w.channel.clone();
        let t = w.target.clone();
        Deps {
            current: w.du.0.deps.current.clone(),
            check: w.fake.clone(),
            store: Some(w.store.clone()),
            channel: Arc::new(move || *ch.lock().unwrap()),
            saved_channel: Arc::new(|| Some(Channel::Stable)),
            started_from: w.du.0.deps.started_from,
            probe: Arc::new(move || Ok(t.clone())),
            lock_path: w.du.0.deps.lock_path.clone(),
            windows: None,
            machine_update_open: Arc::new(|| false),
            emit: Arc::new(|_| {}),
            restart: Arc::new(|| {}),
        }
    }

    /// While a download runs (paused): dismiss and a channel switch are refused, a second
    /// install does not start, and a check changes nothing.
    // The Linux AppImage replacement (Unix-only file ids and permissions).
    #[cfg(unix)]
    #[test]
    fn running_update_refuses_dismiss_channel_and_second_install() {
        let w = world("1.6.0-rjw.90");
        w.offer("stable", Some("1.6.0-rjw.91"));
        *w.fake.bytes.lock().unwrap() = appimage("new");
        let (go, gate) = mpsc::channel();
        let (started_tx, started) = mpsc::channel();
        *w.fake.gate.lock().unwrap() = Some(gate);
        *w.fake.started.lock().unwrap() = Some(started_tx);
        w.du.check_once();
        w.du.install().unwrap();
        started.recv().unwrap();
        assert_eq!(w.du.state().phase, Phase::Downloading);
        assert!(w.du.dismiss("1.6.0-rjw.91").is_err());
        let mut set = false;
        let r = w.du.change_channel(|| {
            set = true;
            Ok(())
        });
        assert!(r.unwrap_err().contains("release channel"));
        assert!(!set, "the channel was changed");
        assert!(w.du.install().is_err());
        let checks = w.fake.checks.load(Ordering::SeqCst);
        w.du.check_once();
        assert_eq!(
            w.fake.checks.load(Ordering::SeqCst),
            checks,
            "checked while running"
        );
        go.send(()).unwrap();
        for _ in 0..500 {
            if w.restarts.load(Ordering::SeqCst) == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(w.restarts.load(Ordering::SeqCst), 1);
        assert_eq!(std::fs::read(&w.target).unwrap(), appimage("new"));
    }

    #[test]
    fn dismiss_marks_the_offer_and_persists() {
        let w = world("1.6.0-rjw.90");
        w.offer("stable", Some("1.6.0-rjw.91"));
        w.du.check_once();
        assert!(!w.du.state().dismissed);
        w.du.dismiss("1.6.0-rjw.91").unwrap();
        assert!(w.du.state().dismissed);
        assert!(w.events.lock().unwrap().last().unwrap().dismissed);
        // A newer version is not dismissed.
        w.offer("stable", Some("1.6.0-rjw.92"));
        w.du.check_once();
        assert!(!w.du.state().dismissed);
        assert!(store::is_dismissed(Some(&*w.store), "1.6.0-rjw.91"));
    }

    /// A channel change discards the held offer and wakes the checker, which offers the
    /// dev build; back to stable, nothing.
    #[test]
    fn channel_wake_triggers_a_check() {
        let w = world("1.6.0-rjw.90");
        w.offer("dev", Some("1.6.0-rjw.91.dev.2612051200"));
        w.offer("stable", Some("1.6.0-rjw.91"));
        w.du.spawn_checker_every(Duration::from_secs(3600));
        let wait = |want: Option<&str>| {
            for _ in 0..500 {
                let s = w.du.state();
                if s.available.as_ref().map(|a| a.version.as_str()) == want && !s.checking {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("never offered {want:?}: {:?}", w.du.state());
        };
        wait(Some("1.6.0-rjw.91"));
        w.offer("stable", None);
        let ch = w.channel.clone();
        w.du.change_channel(|| {
            *ch.lock().unwrap() = Channel::Dev;
            Ok(())
        })
        .unwrap();
        wait(Some("1.6.0-rjw.91.dev.2612051200"));
        let ch = w.channel.clone();
        w.du.change_channel(|| {
            *ch.lock().unwrap() = Channel::Stable;
            Ok(())
        })
        .unwrap();
        // Discarded at once, before the check answers.
        assert_eq!(w.du.state().channel, "stable");
        wait(None);
    }

    /// Amendment 9: a channel changed behind the offer's back (another window, settings)
    /// is caught before the replacement.
    #[test]
    fn channel_and_offer_are_revalidated_before_the_replacement() {
        let w = world("1.6.0-rjw.90");
        w.offer("dev", Some("1.6.0-rjw.91.dev.2612051200"));
        *w.channel.lock().unwrap() = Channel::Dev;
        *w.fake.bytes.lock().unwrap() = appimage("new");
        w.du.check_once();
        let o = w.du.begin().unwrap();
        *w.channel.lock().unwrap() = Channel::Stable;
        w.du.run(o);
        assert_eq!(w.du.state().error.unwrap().kind, ErrorKind::Refused);
        assert_eq!(std::fs::read(&w.target).unwrap(), appimage("old"));
    }

    /// A second window on the same home: its own process state, the shared AppImage, lock,
    /// marker and saved channel.
    fn second_window(
        a: &World,
        current: &str,
        offer: &str,
        bytes: Vec<u8>,
        saved: Arc<dyn Fn() -> Option<Channel> + Send + Sync>,
    ) -> (DesktopUpdate, Arc<AtomicUsize>) {
        let fake = Arc::new(Fake::default());
        fake.offers
            .lock()
            .unwrap()
            .insert("stable", Ok(Some(offer.into())));
        fake.offers
            .lock()
            .unwrap()
            .insert("dev", Ok(Some(offer.into())));
        *fake.bytes.lock().unwrap() = bytes;
        let t = a.target.clone();
        let restarts = Arc::new(AtomicUsize::new(0));
        let r2 = restarts.clone();
        let own_channel = Arc::new(Mutex::new(saved().unwrap_or_default()));
        let b = DesktopUpdate::new(Deps {
            current: v(current),
            check: fake,
            store: None,
            channel: Arc::new(move || *own_channel.lock().unwrap()),
            saved_channel: saved,
            started_from: install::file_id(&a.target),
            probe: Arc::new(move || Ok(t.clone())),
            lock_path: a.du.0.deps.lock_path.clone(),
            windows: None,
            machine_update_open: Arc::new(|| false),
            emit: Arc::new(|_| {}),
            restart: Arc::new(move || {
                r2.fetch_add(1, Ordering::SeqCst);
            }),
        });
        b.check_once();
        (b, restarts)
    }

    /// Amendments 5 and 12: two processes (two `DesktopUpdate`s on one home) with different
    /// cached offers: the one that updates second, with an older offer, is refused and
    /// nothing is downgraded, whether the marker matches, is missing or is stale; while one
    /// holds the lock the other is busy.
    // The Linux AppImage replacement (Unix-only file ids and permissions).
    #[cfg(unix)]
    #[test]
    fn two_processes_never_downgrade() {
        let a = world("1.6.0-rjw.90");
        a.offer("stable", Some("1.6.0-rjw.92"));
        *a.fake.bytes.lock().unwrap() = appimage("92");
        a.du.check_once();
        // B: an older window that cached 91, started from the same AppImage as A.
        let stable: Arc<dyn Fn() -> Option<Channel> + Send + Sync> =
            Arc::new(|| Some(Channel::Stable));
        let (b, restarts) =
            second_window(&a, "1.6.0-rjw.89", "1.6.0-rjw.91", appimage("91"), stable);
        a.install_now().unwrap();
        assert_eq!(std::fs::read(&a.target).unwrap(), appimage("92"));
        // A still holds the lock (it is restarting): B is busy.
        let o = b.begin().unwrap();
        b.run(o);
        assert_eq!(b.state().error.unwrap().kind, ErrorKind::Busy);
        a.du.lock().held = None;
        let refused = |why: &str| {
            let o = b.begin().unwrap();
            b.run(o);
            let e = b.state().error.unwrap();
            assert_eq!(e.kind, ErrorKind::Refused, "{why}: {}", e.detail);
            assert_eq!(std::fs::read(&a.target).unwrap(), appimage("92"), "{why}");
        };
        // A matching marker says 92.
        refused("matching marker");
        // No marker: B did not start from this file, so the installed version is unknown.
        let marker = install::marker_path(&a.target);
        std::fs::remove_file(&marker).unwrap();
        refused("missing marker");
        // A stale marker (it describes other bytes) does not count either.
        std::fs::write(
            &marker,
            install::marker_text(&v("1.6.0-rjw.80"), &install::sha256_hex(b"other")),
        )
        .unwrap();
        refused("stale marker");
        assert_eq!(restarts.load(Ordering::SeqCst), 0);
    }

    /// Amendment 12: a marker that cannot be written fails the install before the AppImage is
    /// replaced.
    // The Linux AppImage replacement (Unix-only file ids and permissions).
    #[cfg(unix)]
    #[test]
    fn a_failed_marker_write_fails_the_install_untouched() {
        let w = world("1.6.0-rjw.90");
        w.offer("stable", Some("1.6.0-rjw.91"));
        *w.fake.bytes.lock().unwrap() = appimage("new");
        w.du.check_once();
        // A directory where the marker's temporary file goes.
        let tmp = w
            .target
            .with_file_name(format!(".xshell.AppImage.version-{}", std::process::id()));
        std::fs::create_dir(&tmp).unwrap();
        w.install_now().unwrap();
        assert_eq!(w.du.state().error.unwrap().kind, ErrorKind::Failed);
        assert_eq!(std::fs::read(&w.target).unwrap(), appimage("old"));
        assert!(!install::marker_path(&w.target).exists());
        assert!(!install::prev_path(&w.target).exists());
        assert_eq!(w.restarts.load(Ordering::SeqCst), 0);
    }

    /// Amendment 13: the saved channel is authoritative across processes. A window cannot
    /// change it while another updates (the lock), and an install whose offer came from
    /// another channel than the saved one is refused under the lock.
    // The Linux AppImage replacement (Unix-only file ids and permissions).
    #[cfg(unix)]
    #[test]
    fn channel_changes_and_installs_agree_across_processes() {
        let a = world("1.6.0-rjw.90");
        a.offer("stable", Some("1.6.0-rjw.91"));
        *a.fake.bytes.lock().unwrap() = appimage("91");
        let (go, gate) = mpsc::channel();
        let (started_tx, started) = mpsc::channel();
        *a.fake.gate.lock().unwrap() = Some(gate);
        *a.fake.started.lock().unwrap() = Some(started_tx);
        a.du.check_once();
        // The saved setting, shared by both windows.
        let saved = Arc::new(Mutex::new(Channel::Stable));
        let s2 = saved.clone();
        let (b, _) = second_window(
            &a,
            "1.6.0-rjw.90",
            "1.6.0-rjw.91.dev.2612051200",
            appimage("dev"),
            Arc::new(move || Some(*s2.lock().unwrap())),
        );
        a.du.install().unwrap();
        started.recv().unwrap();
        // A downloads (holding the lock): B's channel change is refused, nothing saved.
        let r = b.change_channel(|| {
            *saved.lock().unwrap() = Channel::Dev;
            Ok(())
        });
        assert!(r.unwrap_err().contains("release channel"));
        assert_eq!(*saved.lock().unwrap(), Channel::Stable);
        go.send(()).unwrap();
        for _ in 0..500 {
            if a.restarts.load(Ordering::SeqCst) == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(a.restarts.load(Ordering::SeqCst), 1);

        // Another pair: B holds a dev offer, then the saved channel becomes stable (another
        // window changed it): B's install is refused.
        let a = world("1.6.0-rjw.90");
        let saved = Arc::new(Mutex::new(Channel::Dev));
        let s2 = saved.clone();
        let (b, restarts) = second_window(
            &a,
            "1.6.0-rjw.90",
            "1.6.0-rjw.91.dev.2612051200",
            appimage("dev"),
            Arc::new(move || Some(*s2.lock().unwrap())),
        );
        assert!(b.state().available.is_some());
        *saved.lock().unwrap() = Channel::Stable;
        let o = b.begin().unwrap();
        b.run(o);
        let e = b.state().error.unwrap();
        assert_eq!(e.kind, ErrorKind::Refused, "{}", e.detail);
        assert_eq!(std::fs::read(&a.target).unwrap(), appimage("old"));
        assert_eq!(restarts.load(Ordering::SeqCst), 0);
    }

    /// Amendment 16: Retry after an offline failure checks, waits for the (delayed) answer
    /// and installs the refreshed, newer offer.
    // The Linux AppImage replacement (Unix-only file ids and permissions).
    #[cfg(unix)]
    #[test]
    fn retry_after_offline_installs_the_refreshed_offer() {
        let w = world("1.6.0-rjw.90");
        w.offer("stable", Some("1.6.0-rjw.91"));
        *w.fake.fail.lock().unwrap() = Some(UpdateError::new(ErrorKind::Offline, "refused"));
        w.du.check_once();
        w.install_now().unwrap();
        assert_eq!(w.du.state().error.unwrap().kind, ErrorKind::Offline);
        *w.fake.fail.lock().unwrap() = None;
        w.offer("stable", Some("1.6.0-rjw.92"));
        *w.fake.bytes.lock().unwrap() = appimage("92");
        *w.fake.check_delay.lock().unwrap() = Some(Duration::from_millis(200));
        w.du.install().unwrap();
        // While the check runs, the update counts as running: no second one starts.
        assert!(w.du.install().is_err());
        for _ in 0..500 {
            if w.restarts.load(Ordering::SeqCst) == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(w.restarts.load(Ordering::SeqCst), 1);
        assert_eq!(std::fs::read(&w.target).unwrap(), appimage("92"));
        assert_eq!(
            install::installed_version(&w.target, &v("0.0.0"), None),
            Some(v("1.6.0-rjw.92"))
        );
    }

    /// Amendment 17: Dismiss on an idle failure clears it and dismisses the version; the
    /// offer stays (Settings → About).
    #[test]
    fn dismiss_clears_an_idle_failure() {
        let w = world("1.6.0-rjw.90");
        w.offer("stable", Some("1.6.0-rjw.91"));
        *w.fake.fail.lock().unwrap() = Some(UpdateError::new(ErrorKind::BadSignature, "x"));
        w.du.check_once();
        w.install_now().unwrap();
        assert!(w.du.state().error.is_some());
        w.du.dismiss("1.6.0-rjw.91").unwrap();
        let s = w.du.state();
        assert_eq!(s.error, None);
        assert!(s.dismissed);
        assert_eq!(s.available.unwrap().version, "1.6.0-rjw.91");
    }

    /// Slice 4, amendment 7: while a machine update is open the Desktop's own updater
    /// refuses as busy and touches neither the AppImage nor `.prev`; afterwards it updates.
    // The Linux AppImage replacement (Unix-only file ids and permissions).
    #[cfg(unix)]
    #[test]
    fn busy_while_a_machine_update_is_open() {
        let w = world("1.6.0-rjw.90");
        w.offer("stable", Some("1.6.0-rjw.91"));
        *w.fake.bytes.lock().unwrap() = appimage("new");
        w.du.check_once();
        let prev = install::prev_path(&w.target);
        std::fs::write(&prev, appimage("machine-update-backup")).unwrap();
        w.machine.store(true, Ordering::SeqCst);
        let o = w.du.begin().unwrap();
        w.du.run(o);
        let e = w.du.state().error.unwrap();
        assert_eq!(e.kind, ErrorKind::Busy, "{}", e.detail);
        assert_eq!(std::fs::read(&w.target).unwrap(), appimage("old"));
        assert_eq!(
            std::fs::read(&prev).unwrap(),
            appimage("machine-update-backup")
        );
        assert_eq!(w.restarts.load(Ordering::SeqCst), 0);
        // The machine update ended (accepted or rolled back): it updates again.
        w.machine.store(false, Ordering::SeqCst);
        w.install_now().unwrap();
        assert_eq!(std::fs::read(&w.target).unwrap(), appimage("new"));
        assert_eq!(w.restarts.load(Ordering::SeqCst), 1);
    }

    // The Linux AppImage replacement (Unix-only file ids and permissions).
    #[cfg(unix)]
    #[test]
    fn progress_events_are_throttled() {
        let w = world("1.6.0-rjw.90");
        w.offer("stable", Some("1.6.0-rjw.91"));
        *w.fake.bytes.lock().unwrap() = appimage("new");
        w.du.check_once();
        w.install_now().unwrap();
        // The fake reports 50% then 100% at once: the first goes out, 50% is throttled
        // away only if it came within 250 ms of another, and 100% always goes out.
        let p: Vec<f64> = w
            .events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|s| s.progress)
            .collect();
        assert_eq!(p.last(), Some(&1.0));
        assert!(p.len() <= 2, "{p:?}");
    }

    /// Slice 5: the own Update button on Windows records the update, then starts the
    /// installer with the verified bytes; the channel is not touched.
    #[test]
    fn windows_self_update_records_then_runs_the_installer() {
        let w = win_world("1.6.0", "1.6.0");
        w.offer("stable", Some("1.7.0"));
        *w.fake.bytes.lock().unwrap() = b"MZ setup".to_vec();
        w.du.check_once();
        let o = w.du.begin().unwrap();
        w.du.run(o);
        assert_eq!(
            *w.installs.lock().unwrap(),
            vec![("1.7.0".into(), b"MZ setup".to_vec())]
        );
        let p = w.pending().unwrap();
        assert_eq!(
            (p.target.as_str(), p.channel.as_str(), p.asker, p.state),
            (
                "1.7.0",
                "stable",
                windows::Asker::Own,
                windows::Attempt::Launching
            )
        );
        assert!(p.active(windows::now_ms(), &fake_alive));
        assert!(p.pid.is_some(), "the installer process is recorded");
        assert_eq!(w.exits.load(Ordering::SeqCst), 1, "then this process exits");
        assert_eq!(w.du.state().phase, Phase::Restarting);
        assert_eq!(w.relaunches.load(Ordering::SeqCst), 0);
    }

    /// Amendment 7: another window (or a remote request) installed it meanwhile: refused
    /// against the registered version, nothing recorded, nothing run.
    #[test]
    fn windows_refuses_what_is_not_newer_than_installed() {
        let w = win_world("1.6.0", "1.6.0");
        w.offer("stable", Some("1.7.0"));
        w.du.check_once();
        *w.installed.lock().unwrap() = Some(v("1.7.0"));
        let o = w.du.begin().unwrap();
        w.du.run(o);
        let s = w.du.state();
        assert_eq!(s.error.map(|e| e.kind), Some(ErrorKind::Refused));
        assert!(w.installs.lock().unwrap().is_empty());
        assert_eq!(w.pending(), None);
        *w.installed.lock().unwrap() = None;
        let o = w.du.begin().unwrap();
        w.du.run(o);
        assert_eq!(
            w.du.state().error.map(|e| e.kind),
            Some(ErrorKind::Refused),
            "unknown"
        );
    }

    /// Amendment 6a: the installer cannot start. Before the orderly exit: a failure here,
    /// no record. After it: relaunch, and the record stays for the next start to report.
    #[test]
    fn windows_installer_that_cannot_start() {
        let w = win_world("1.6.0", "1.6.0");
        w.offer("stable", Some("1.7.0"));
        w.du.check_once();
        w.launch.store(false, Ordering::SeqCst);
        let o = w.du.begin().unwrap();
        w.du.run(o);
        assert_eq!(w.du.state().error.map(|e| e.kind), Some(ErrorKind::Failed));
        assert_eq!(w.pending(), None);
        assert_eq!(w.relaunches.load(Ordering::SeqCst), 0);
        w.exited.store(true, Ordering::SeqCst);
        let o = w.du.begin().unwrap();
        w.du.run(o);
        assert_eq!(w.relaunches.load(Ordering::SeqCst), 1);
        let p = w.pending().unwrap();
        assert_eq!(
            (p.target.as_str(), p.state),
            ("1.7.0", windows::Attempt::Failed)
        );
        // The relaunched start (still 1.6.0) reports it at once: the attempt is over.
        assert!(matches!(
            windows::judge(&w.pending, &v("1.6.0"), windows::now_ms(), &fake_alive),
            Some(windows::Reconciled::NotInstalled { .. })
        ));
    }

    /// An owner update: prepared for the asking Desktop's channel (dev here, while this
    /// Desktop follows stable), held, committed only for the same operation; the record
    /// names the channel to adopt and the saved channel stays until the next start.
    #[test]
    fn owner_update_prepares_holds_and_commits_one_operation() {
        use xshell_protocol::msg::OwnerOutcome as O;
        let w = win_world("1.6.0", "1.6.0");
        w.offer("dev", Some("1.7.0-a.dev.1"));
        *w.fake.bytes.lock().unwrap() = b"MZ dev".to_vec();
        let op = uuid::Uuid::new_v4();
        assert_eq!(
            w.du.owner_prepare(op, Channel::Dev, None),
            O::Ready {
                version: "1.7.0-a.dev.1".into()
            }
        );
        // Another operation id: refused before any acknowledgement, so the Desktop keeps
        // running (its Daemon thaws by itself, amendment 12) and reports nothing.
        let acks = AtomicUsize::new(0);
        let ack = || {
            acks.fetch_add(1, Ordering::SeqCst);
        };
        assert!(w.du.owner_commit(uuid::Uuid::new_v4(), &ack).is_err());
        assert_eq!(w.relaunches.load(Ordering::SeqCst), 0);
        assert_eq!(acks.load(Ordering::SeqCst), 0);
        assert_eq!(w.du.state().error, None);
        assert!(w.installs.lock().unwrap().is_empty());
        // The held one survived the wrong commit; acknowledged before the installer runs.
        w.du.owner_commit(op, &ack).unwrap();
        assert_eq!(acks.load(Ordering::SeqCst), 1);
        assert_eq!(w.installs.lock().unwrap()[0].0, "1.7.0-a.dev.1");
        let p = w.pending().unwrap();
        assert_eq!(
            (p.target.as_str(), p.channel.as_str(), p.asker),
            ("1.7.0-a.dev.1", "dev", windows::Asker::Remote)
        );
        assert_eq!(
            *w.channel.lock().unwrap(),
            Channel::Stable,
            "adopted only later"
        );
        // A second commit of the same operation finds nothing.
        assert!(w.du.owner_commit(op, &ack).is_err());
    }

    /// Amendment 12: an installer that cannot start after the acknowledgement relaunches
    /// this Desktop (its Daemon is frozen and ends with it).
    #[test]
    fn owner_commit_failing_after_the_acknowledgement_relaunches() {
        let w = win_world("1.6.0", "1.6.0");
        w.offer("stable", Some("1.7.0"));
        let op = uuid::Uuid::new_v4();
        assert!(matches!(
            w.du.owner_prepare(op, Channel::Stable, None),
            xshell_protocol::msg::OwnerOutcome::Ready { .. }
        ));
        w.launch.store(false, Ordering::SeqCst);
        assert!(w.du.owner_commit(op, &|| {}).is_err());
        assert_eq!(w.relaunches.load(Ordering::SeqCst), 1);
        assert_eq!(w.pending(), None, "not started: no record");
    }

    /// Amendment 13: while the record names an installer that may still run, a second window
    /// (or one started during the install) starts no installer, prepares nothing and leaves
    /// the record alone; once the attempt is over, it may.
    #[test]
    fn an_active_install_excludes_other_windows() {
        use xshell_protocol::msg::OwnerOutcome as O;
        let dir = tempfile::tempdir().unwrap();
        let installed = Arc::new(Mutex::new(Some(v("1.6.0"))));
        let a = win_world_in(dir.path(), "1.6.0", installed.clone());
        a.offer("stable", Some("1.7.0"));
        a.du.check_once();
        // A's installer "started" but did not install (registered version unchanged).
        let o = a.du.begin().unwrap();
        a.du.run(o);
        *installed.lock().unwrap() = Some(v("1.6.0"));
        drop(a);
        // B, an old window started during the install.
        let b = win_world_in(dir.path(), "1.6.0", installed.clone());
        b.offer("stable", Some("1.7.0"));
        b.du.check_once();
        b.du.reconcile_at_start(&|_| panic!("nothing to adopt"));
        assert!(b.pending().is_some(), "the record stays");
        assert_eq!(
            b.du.state().error,
            None,
            "not reported while it may still run"
        );
        let o = b.du.begin().unwrap();
        b.du.run(o);
        assert_eq!(b.du.state().error.map(|e| e.kind), Some(ErrorKind::Busy));
        assert!(b.installs.lock().unwrap().is_empty());
        assert_eq!(
            b.du.owner_prepare(uuid::Uuid::new_v4(), Channel::Stable, None),
            O::Busy
        );
        // The attempt is over (its time passed): B reports it and may install.
        let mut p = b.pending().unwrap();
        p.at_ms -= windows::INSTALL_ACTIVE_MS;
        windows::write_pending(&b.pending, &p).unwrap();
        b.du.reconcile_at_start(&|_| panic!("nothing to adopt"));
        assert!(b.pending().is_none());
        assert_eq!(
            b.du.state().error.map(|e| e.detail),
            Some(windows::NOT_INSTALLED_DETAIL.into())
        );
        let o = b.du.begin().unwrap();
        b.du.run(o);
        assert_eq!(b.installs.lock().unwrap().len(), 1);
    }

    /// A first window starts the installer (its process recorded) and exits; the installer
    /// did not install (the registered version stays). Returns its process.
    fn launched_and_left(
        dir: &std::path::Path,
        installed: &Arc<Mutex<Option<Version>>>,
    ) -> windows::ProcessId {
        let a = win_world_in(dir, "1.6.0", installed.clone());
        a.offer("stable", Some("1.7.0"));
        a.du.check_once();
        let o = a.du.begin().unwrap();
        a.du.run(o);
        let p = a.pending().unwrap();
        *installed.lock().unwrap() = Some(v("1.6.0"));
        drop(a);
        windows::ProcessId {
            pid: p.pid.unwrap(),
            started: p.started.unwrap(),
        }
    }

    /// Amendment 19: an installer that fails quickly and exits keeps nothing busy: a reopened
    /// old window reports at once that the last update did not install, and Retry works.
    #[test]
    fn a_fast_failing_installer_is_reported_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let installed = Arc::new(Mutex::new(Some(v("1.6.0"))));
        let id = launched_and_left(dir.path(), &installed);
        end_process(id);
        let b = win_world_in(dir.path(), "1.6.0", installed.clone());
        b.offer("stable", Some("1.7.0"));
        b.du.reconcile_at_start(&|_| panic!("nothing to adopt"));
        assert_eq!(
            b.du.state().error.map(|e| e.detail),
            Some(windows::NOT_INSTALLED_DETAIL.into())
        );
        assert!(b.pending().is_none());
        b.du.check_once();
        let o = b.du.begin().unwrap();
        b.du.run(o);
        assert_eq!(b.installs.lock().unwrap().len(), 1, "Retry installs");
    }

    /// Amendment 19: a window left open while the installer runs looks again; once the
    /// installer has ended without installing, it reports that and Retry is free.
    #[test]
    fn a_window_left_open_reports_when_the_installer_ends() {
        let dir = tempfile::tempdir().unwrap();
        let installed = Arc::new(Mutex::new(Some(v("1.6.0"))));
        let id = launched_and_left(dir.path(), &installed);
        let b = win_world_in(dir.path(), "1.6.0", installed.clone());
        b.offer("stable", Some("1.7.0"));
        b.du.check_once();
        b.du.reconcile_at_start(&|_| panic!("nothing to adopt"));
        assert_eq!(b.du.state().error, None, "still running: nothing to report");
        assert!(b.du.recheck_installer(), "still running");
        let o = b.du.begin().unwrap();
        b.du.run(o);
        assert_eq!(b.du.state().error.map(|e| e.kind), Some(ErrorKind::Busy));
        // The installer ends without installing.
        end_process(id);
        assert!(!b.du.recheck_installer());
        assert_eq!(
            b.du.state().error.map(|e| e.detail),
            Some(windows::NOT_INSTALLED_DETAIL.into())
        );
        assert!(b.pending().is_none());
        let o = b.du.begin().unwrap();
        b.du.run(o);
        assert_eq!(b.installs.lock().unwrap().len(), 1, "Retry installs");
    }

    /// Amendment 19: 15 minutes stay an upper bound, even while the process still runs.
    #[test]
    fn an_installer_still_running_after_the_bound_no_longer_excludes() {
        let dir = tempfile::tempdir().unwrap();
        let installed = Arc::new(Mutex::new(Some(v("1.6.0"))));
        let id = launched_and_left(dir.path(), &installed);
        let b = win_world_in(dir.path(), "1.6.0", installed.clone());
        let mut p = b.pending().unwrap();
        p.at_ms -= windows::INSTALL_ACTIVE_MS;
        windows::write_pending(&b.pending, &p).unwrap();
        assert!(fake_alive(id), "the process still runs");
        assert!(!b.du.installer_may_run());
        b.offer("stable", Some("1.7.0"));
        b.du.check_once();
        let o = b.du.begin().unwrap();
        b.du.run(o);
        assert_eq!(b.installs.lock().unwrap().len(), 1);
        end_process(id);
    }

    /// Amendment 15: the record stays until the adopted channel is saved; the next start
    /// adopts it.
    #[test]
    fn the_record_stays_until_the_channel_is_saved() {
        let w = win_world("1.7.0", "1.7.0");
        windows::write_pending(
            &w.pending,
            &windows::Pending {
                target: "1.7.0".into(),
                channel: "dev".into(),
                asker: windows::Asker::Remote,
                at_ms: windows::now_ms(),
                state: windows::Attempt::Launching,
                pid: None,
                started: None,
            },
        )
        .unwrap();
        w.du.reconcile_at_start(&|_| Err("disk full".into()));
        assert!(w.pending().is_some(), "kept for the next start");
        let adopted = Mutex::new(None);
        w.du.reconcile_at_start(&|c| {
            *adopted.lock().unwrap() = Some(c);
            Ok(())
        });
        assert_eq!(*adopted.lock().unwrap(), Some(Channel::Dev));
        assert!(w.pending().is_none());
        // Not while another window holds the lock.
        windows::write_pending(&w.pending, &w_rec("1.7.0")).unwrap();
        let held = install::UpdateLock::try_acquire(
            &w._dir.as_ref().unwrap().path().join(install::LOCK_REL),
        )
        .unwrap();
        w.du.reconcile_at_start(&|_| panic!("judged under another window's lock"));
        drop(held);
        assert!(w.pending().is_some());
    }

    fn w_rec(target: &str) -> windows::Pending {
        windows::Pending {
            target: target.into(),
            channel: "stable".into(),
            asker: windows::Asker::Own,
            at_ms: windows::now_ms(),
            state: windows::Attempt::Launching,
            pid: None,
            started: None,
        }
    }

    /// Amendment 16: "the last update did not install" survives the first automatic check
    /// (also one that finds a new offer) until Dismiss or Retry.
    #[test]
    fn the_start_failure_stays_until_dismiss_or_retry() {
        let w = win_world("1.6.0", "1.6.0");
        let mut p = w_rec("1.7.0");
        p.state = windows::Attempt::Failed;
        windows::write_pending(&w.pending, &p).unwrap();
        w.du.reconcile_at_start(&|_| Ok(()));
        let detail = || w.du.state().error.map(|e| e.detail);
        assert_eq!(detail(), Some(windows::NOT_INSTALLED_DETAIL.into()));
        w.offer("stable", Some("1.7.0"));
        w.du.check_once();
        assert_eq!(detail(), Some(windows::NOT_INSTALLED_DETAIL.into()), "kept");
        w.offer("stable", Some("1.8.0"));
        w.du.check_once();
        assert_eq!(detail(), Some(windows::NOT_INSTALLED_DETAIL.into()), "kept");
        w.du.dismiss("1.8.0").unwrap();
        assert_eq!(detail(), None);
        // Retry (an install) clears it too.
        w.du.report_at_start(UpdateError::new(
            ErrorKind::Failed,
            windows::NOT_INSTALLED_DETAIL,
        ));
        w.du.check_once();
        let _ = w.du.begin().unwrap();
        assert_ne!(detail(), Some(windows::NOT_INSTALLED_DETAIL.into()));
    }

    /// Amendment 14: a retry (B) that finishes before a late worker (A) keeps B's bytes; A's
    /// result is discarded. A worker past its deadline keeps nothing either.
    #[test]
    fn a_late_preparation_never_overwrites_a_newer_one() {
        use xshell_protocol::msg::OwnerOutcome as O;
        let w = Arc::new(win_world("1.6.0", "1.6.0"));
        w.offer("stable", Some("1.7.0"));
        *w.fake.bytes.lock().unwrap() = b"MZ A".to_vec();
        let (go, gate) = mpsc::channel();
        let (started_tx, started) = mpsc::channel();
        *w.fake.gate.lock().unwrap() = Some(gate);
        *w.fake.started.lock().unwrap() = Some(started_tx);
        let (a_op, b_op) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let w2 = w.clone();
        let a = std::thread::spawn(move || w2.du.owner_prepare(a_op, Channel::Stable, None));
        started.recv().unwrap();
        // B runs with other bytes and a newer version while A waits in its download.
        w.offer("stable", Some("1.8.0"));
        *w.fake.bytes.lock().unwrap() = b"MZ B".to_vec();
        assert_eq!(
            w.du.owner_prepare(b_op, Channel::Stable, None),
            O::Ready {
                version: "1.8.0".into()
            }
        );
        *w.fake.bytes.lock().unwrap() = b"MZ late".to_vec();
        go.send(()).unwrap();
        assert!(
            matches!(a.join().unwrap(), O::Failed { .. }),
            "A is discarded"
        );
        assert!(w.du.owner_commit(a_op, &|| {}).is_err());
        w.du.owner_commit(b_op, &|| {}).unwrap();
        assert_eq!(
            *w.installs.lock().unwrap(),
            vec![("1.8.0".into(), b"MZ B".to_vec())]
        );
        // Past the deadline: nothing kept.
        let late = win_world("1.6.0", "1.6.0");
        late.offer("stable", Some("1.7.0"));
        late.du.set_prepare_for(Duration::ZERO);
        assert!(matches!(
            late.du
                .owner_prepare(uuid::Uuid::new_v4(), Channel::Stable, None),
            O::Failed { .. }
        ));
    }

    #[test]
    fn owner_prepare_outcomes() {
        use xshell_protocol::msg::OwnerOutcome as O;
        let w = win_world("1.6.0", "1.6.0");
        let op = uuid::Uuid::new_v4();
        assert_eq!(
            w.du.owner_prepare(op, Channel::Stable, None),
            O::Current {
                version: "1.6.0".into()
            }
        );
        w.fake
            .offers
            .lock()
            .unwrap()
            .insert("stable", Err("connection refused".into()));
        assert_eq!(
            w.du.owner_prepare(op, Channel::Stable, None),
            O::Unreachable
        );
        w.offer("stable", Some("1.7.0"));
        *w.fake.fail.lock().unwrap() = Some(UpdateError::new(ErrorKind::BadSignature, "x"));
        assert!(matches!(
            w.du.owner_prepare(op, Channel::Stable, None),
            O::Bad { .. }
        ));
        *w.fake.fail.lock().unwrap() = Some(UpdateError::new(ErrorKind::Offline, "x"));
        assert_eq!(
            w.du.owner_prepare(op, Channel::Stable, None),
            O::Unreachable
        );
        *w.fake.fail.lock().unwrap() = None;
        // Already installed by another window: not newer.
        *w.installed.lock().unwrap() = Some(v("1.7.0"));
        assert!(matches!(
            w.du.owner_prepare(op, Channel::Stable, None),
            O::Bad { .. }
        ));
        *w.installed.lock().unwrap() = Some(v("1.6.0"));
        // A staged installer: read from its path and verified.
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("setup.exe");
        std::fs::write(&path, b"MZ staged").unwrap();
        let staged = |sig: &str| xshell_protocol::msg::StagedInstaller {
            path: path.to_string_lossy().into_owned(),
            version: "1.7.0".into(),
            signature: sig.into(),
        };
        assert_eq!(
            w.du.owner_prepare(op, Channel::Stable, Some(staged("good"))),
            O::Ready {
                version: "1.7.0".into()
            }
        );
        assert!(matches!(
            w.du.owner_prepare(op, Channel::Stable, Some(staged("forged"))),
            O::Bad { .. }
        ));
        // A dev installer for a stable request is refused.
        let dev = xshell_protocol::msg::StagedInstaller {
            version: "1.7.0-a.dev.1".into(),
            ..staged("good")
        };
        assert!(matches!(
            w.du.owner_prepare(op, Channel::Stable, Some(dev)),
            O::Bad { .. }
        ));
    }

    /// Amendment 7: two windows of one machine with conflicting cached offers, and a
    /// self-update racing a remote request: one lock, one registered version; the second
    /// never installs something not newer.
    #[test]
    fn windows_two_windows_and_a_remote_request_never_downgrade() {
        use xshell_protocol::msg::OwnerOutcome as O;
        let dir = tempfile::tempdir().unwrap();
        let installed = Arc::new(Mutex::new(Some(v("1.6.0"))));
        let a = win_world_in(dir.path(), "1.6.0", installed.clone());
        let b = win_world_in(dir.path(), "1.6.0", installed.clone());
        a.offer("stable", Some("1.8.0"));
        b.offer("stable", Some("1.7.0"));
        a.du.check_once();
        b.du.check_once();
        let o = a.du.begin().unwrap();
        a.du.run(o);
        assert_eq!(*installed.lock().unwrap(), Some(v("1.8.0")));
        // While A's process is still exiting it holds the lock: B is busy.
        let o = b.du.begin().unwrap();
        b.du.run(o);
        assert_eq!(b.du.state().error.map(|e| e.kind), Some(ErrorKind::Busy));
        // A's process ended (its lock with it). B's older cached offer is refused against
        // what A installed.
        drop(a);
        let o = b.du.begin().unwrap();
        b.du.run(o);
        assert_eq!(b.du.state().error.map(|e| e.kind), Some(ErrorKind::Refused));
        assert!(b.installs.lock().unwrap().is_empty());
        // A remote request prepared before, committed after: refused too. (A's installer
        // finished: the start of the version it installed consumed A's record.)
        let c = win_world_in(dir.path(), "1.6.0", installed.clone());
        std::fs::remove_file(&c.pending).unwrap();
        *installed.lock().unwrap() = Some(v("1.6.0"));
        c.offer("stable", Some("1.7.0"));
        let op = uuid::Uuid::new_v4();
        assert!(matches!(
            c.du.owner_prepare(op, Channel::Stable, None),
            O::Ready { .. }
        ));
        *installed.lock().unwrap() = Some(v("1.8.0"));
        assert!(c.du.owner_commit(op, &|| {}).is_err());
        assert!(c.installs.lock().unwrap().is_empty());
        // While another window holds the lock, a preparation answers busy.
        let held = install::UpdateLock::try_acquire(&dir.path().join(install::LOCK_REL)).unwrap();
        assert_eq!(c.du.owner_prepare(op, Channel::Stable, None), O::Busy);
        drop(held);
    }

    /// Amendment 13: the installer refuses a downgrade in every mode, the updater's passive
    /// `/P /UPDATE` included (the template does only for `/S`): a pre-install hook compares
    /// its version with the registered `DisplayVersion` and aborts before anything is copied.
    #[test]
    fn the_installer_hook_refuses_downgrades() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../../tauri.conf.json")).unwrap();
        let w = &conf["bundle"]["windows"];
        assert_eq!(w["allowDowngrades"], serde_json::json!(false));
        assert_eq!(w["nsis"]["installMode"], serde_json::json!("currentUser"));
        assert_eq!(
            w["nsis"]["installerHooks"],
            serde_json::json!("windows/hooks.nsh")
        );
        let hook = include_str!("../../windows/hooks.nsh");
        for needle in [
            "!macro NSIS_HOOK_PREINSTALL",
            "ReadRegStr $R9 SHCTX \"${UNINSTKEY}\" \"DisplayVersion\"",
            "nsis_tauri_utils::SemverCompare \"${VERSION}\" $R9",
            "${If} $R9 = -1",
            "Abort",
        ] {
            assert!(hook.contains(needle), "{needle}");
        }
    }

    /// `PRODUCT` is the bundle's product name (the NSIS uninstall key).
    #[test]
    fn product_matches_the_bundle() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../../tauri.conf.json")).unwrap();
        assert_eq!(conf["productName"], serde_json::json!(PRODUCT));
    }
}
