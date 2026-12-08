//! The Local Host's Daemon (ADR-0005). By default the Desktop starts
//! `xshelld serve --gui-bound` as its own child when none answers on this user's socket, and
//! reaches it like any Daemon on this machine. With the Persistent Daemon setting on (#25) it
//! starts `serve --interactive-env` instead: detached, from the copy installed under
//! `~/.xshell/server/<version>+<build>` (or the build the machine's `selected` record names,
//! #49), so the Terminals outlive the Desktop. Before starting either, the app's `xshelld`
//! must report this Desktop's build.
//!
//! A Daemon that already runs for this user is used instead (ADR-0003) and never signalled by
//! the Desktop, except by a switch or an upgrade the user confirmed.
//!
//! On Windows the Daemon listens on this user's named pipe, and only the GUI-bound mode
//! exists (the setting is unsupported there). The Desktop creates a kill-on-close Job Object
//! for its life and starts the Daemon with `--job`, so the Daemon and every Terminal end
//! with the Desktop however it ends; at quit it sets the Daemon's stop event.

use crate::cancel::CancelToken;
use crate::dial::{connect_local, DialError, Dialed, Dialer, LocalStream, CONNECT_TIMEOUT};
pub use crate::errors::SwitchError;
use crate::handle::HostHandle;
use std::ffi::OsString;
use std::io;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use xshell_protocol::build::{install_dir_name, BuildId};

/// A started Daemon may need this long to listen: its login shell alone may take 5 s.
pub const SPAWN_WAIT: Duration = Duration::from_secs(15);

/// `serve` exits with this when another `serve` holds the lock: that one will listen.
const LOST_LOCK_EXIT: i32 = 3;

/// Windows: how long a selected build that listens may take to answer a Hello with its
/// Terminals list before it counts as one that cannot start (rjw.9 D4). Restoring many
/// Terminals takes a while; a build that hangs must not keep the machine without a Daemon.
#[cfg(windows)]
const SELECTED_READY_WAIT: Duration = Duration::from_secs(60);

/// A Daemon's orderly shutdown ends its Terminals within about 8 s.
const STOP_WAIT: Duration = Duration::from_secs(10);

/// The longest wait for `daemon.upgrade` to settle (its reply or its own request timeout).
const UPGRADE_SETTLE_WAIT: Duration = Duration::from_secs(120);

/// What `serve` records in the mode marker, as `xshelld`'s `paths::Mode` spells it.
pub const MODE_GUI_BOUND: &str = "gui-bound";
pub const MODE_PERSISTENT: &str = "persistent";

/// The Daemon socket of this user, as `xshelld`'s `paths::resolve` places it.
pub fn local_socket_path(home: &Path, xdg_runtime_dir: Option<&Path>) -> PathBuf {
    match xdg_runtime_dir.filter(|p| p.is_absolute()) {
        Some(x) => x.join("xshell").join("daemon.sock"),
        None => home.join(".xshell").join("run").join("daemon.sock"),
    }
}

/// This user's Daemon pipe on Windows, as `xshelld`'s `paths::resolve` names it.
#[cfg(windows)]
pub fn local_pipe_name() -> io::Result<PathBuf> {
    xshell_core::pipe::default_pipe_name()
}

/// The Daemon's log, as `xshelld`'s `paths::resolve` places it.
pub fn local_log_path(home: &Path) -> PathBuf {
    home.join(".xshell").join("log").join("xshelld.log")
}

/// The Daemon's Ring store, as `xshelld`'s `paths::resolve` places it.
pub fn local_daemon_ring_dir(home: &Path) -> PathBuf {
    home.join(".xshell").join("daemon").join("ring")
}

/// The mode marker (`gui-bound` / `persistent`): how the Daemon that last held the lock runs.
pub fn local_mode_path(home: &Path) -> PathBuf {
    home.join(".xshell").join("daemon").join("mode")
}

/// The pidfile next to `socket`, written by the `serve` that holds the lock.
pub fn local_pid_path(socket: &Path) -> PathBuf {
    socket.parent().unwrap_or(Path::new("/")).join("daemon.pid")
}

/// `home/.xshell/run/daemon.endpoint`: the pid and socket of the `serve` that holds the lock
/// (written by `xshelld`, A2). Under the home whatever `XDG_RUNTIME_DIR` says.
pub fn local_endpoint_path(home: &Path) -> PathBuf {
    home.join(".xshell").join("run").join("daemon.endpoint")
}

/// The pid and socket an endpoint record names (`<pid>\n<socket>\n`); `None` when missing
/// or malformed.
#[cfg(unix)]
pub fn read_local_endpoint(path: &Path) -> Option<(u32, PathBuf)> {
    use std::os::unix::ffi::OsStrExt;
    let raw = std::fs::read(path).ok()?;
    if raw.len() > 4096 {
        return None;
    }
    let mut lines = raw.split(|b| *b == b'\n');
    let pid: u32 = std::str::from_utf8(lines.next()?)
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let sock = lines.next().filter(|l| !l.is_empty())?;
    let sock = PathBuf::from(std::ffi::OsStr::from_bytes(sock));
    (pid > 1 && sock.is_absolute()).then_some((pid, sock))
}

/// `home/.xshell/run/daemon.owner`: held exclusively (`flock`) by the `serve` that owns this
/// home's endpoint, for its whole life, taken before it writes the endpoint record. Probed
/// with a shared lock released at once; the owner takes it with a blocking lock, so a probe
/// never makes a starting `serve` fail.
pub fn local_owner_path(home: &Path) -> PathBuf {
    home.join(".xshell").join("run").join("daemon.owner")
}

/// `home/.xshell/run/daemon.start`: held exclusively by every Unix `serve` from before its
/// login-environment preparation to its exit, so a second starter knows one is coming.
pub fn local_start_path(home: &Path) -> PathBuf {
    home.join(".xshell").join("run").join("daemon.start")
}

/// Whether some process holds `path`'s lock: a shared try-lock that is released at once.
/// A missing file is free.
#[cfg(unix)]
pub fn lock_held(path: &Path) -> bool {
    let Ok(f) = std::fs::OpenOptions::new().read(true).open(path) else {
        return false;
    };
    match f.try_lock_shared() {
        Ok(()) => {
            let _ = f.unlock();
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(_)) => false,
    }
}

/// The socket of the Daemon serving this home (A2): the one its endpoint record names while
/// that Daemon holds the home's owner lock, else `fallback` (the socket this process's
/// environment derives). A record whose owner lock is free is stale and removed (under a
/// shared hold of the owner lock, so a starting owner's fresh record is never removed).
#[cfg(unix)]
pub fn local_live_socket(home: &Path, fallback: &Path) -> PathBuf {
    let endpoint = local_endpoint_path(home);
    let owner = local_owner_path(home);
    if let Ok(f) = std::fs::OpenOptions::new().read(true).open(&owner) {
        match f.try_lock_shared() {
            Err(std::fs::TryLockError::WouldBlock) => {
                if let Some((_, sock)) = read_local_endpoint(&endpoint) {
                    return sock;
                }
                return fallback.to_path_buf();
            }
            Ok(()) => {
                // Free: no owner. Any record is stale.
                let _ = std::fs::remove_file(&endpoint);
                let _ = f.unlock();
                return fallback.to_path_buf();
            }
            Err(_) => {}
        }
    } else if endpoint.exists() {
        // A record without an owner file: stale too.
        let _ = std::fs::remove_file(&endpoint);
    }
    fallback.to_path_buf()
}

/// Whether a Daemon of this home is alive or starting: it holds the owner or the start lock,
/// or (a Daemon of an older build, which takes neither) the environment's socket answers.
#[cfg(unix)]
pub fn local_daemon_alive(home: &Path, env_socket: &Path) -> bool {
    lock_held(&local_owner_path(home))
        || lock_held(&local_start_path(home))
        || std::os::unix::net::UnixStream::connect(env_socket).is_ok()
}

/// THE decision which installed build starts this machine's Daemon (ADR-0017; the launcher
/// script `xshelld service install` writes mirrors it in `sh`): the build the `selected`
/// record names; only when there is no record, the newest installed build (by mtime).
/// `Ok(None)`: nothing installed. `Err`: a record exists but names no valid install.
///
/// An update trial is settled first (S4 C4, C5): while one runs this waits; one nobody
/// owns any more is rolled back, so `selected` names the previous build again.
#[cfg(unix)]
pub fn start_binary(home: &Path) -> Result<Option<PathBuf>, String> {
    crate::trial::settle(home).map_err(|e| e.to_string())?;
    let root = xshell_core::server::server_root(home);
    let record = root.join(xshell_core::server::SELECTED);
    match std::fs::read(&record) {
        Ok(raw) => {
            let text = String::from_utf8_lossy(&raw);
            let name = text.lines().next().unwrap_or("").trim_end();
            return xshell_core::server::valid_install(&root, name)
                .map(Some)
                .ok_or_else(|| {
                    format!(
                        "{} names {name:?}, which is not a valid install",
                        record.display()
                    )
                });
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot read {}: {e}", record.display())),
    }
    let Ok(dir) = std::fs::read_dir(&root) else {
        return Ok(None);
    };
    let newest = dir
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let bin = xshell_core::server::valid_install(&root, &name)?;
            let at = std::fs::metadata(&bin).and_then(|m| m.modified()).ok()?;
            Some((at, bin))
        })
        .max_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(newest.map(|(_, b)| b))
}

/// The one "may I start a Daemon now" hook every launch path passes (the Desktop's start,
/// `service run`, `service ensure`; the launcher script has the matching marked spot).
/// It waits while an update trial holds `~/.xshell/server/trial.lock` and rolls back a trial
/// nobody owns ([`crate::trial::settle`]).
#[cfg(unix)]
pub fn wait_until_may_start(home: &Path) {
    if let Err(e) = crate::trial::settle(home) {
        xshell_protocol::diag!("xshell: {e}");
    }
    // Slice 4 amendment 12: a machine update stopped between its swap and its trial.
    if crate::desktop_install::reconcile_pre_trial(home)
        == crate::desktop_install::Reconciled::Restored
    {
        xshell_protocol::diag!("xshell: an interrupted machine update was undone");
    }
}

/// The recorded mode; `None` when there is no marker or it is unreadable.
pub fn read_local_mode(path: &Path) -> Option<&'static str> {
    match std::fs::read_to_string(path).ok()?.trim() {
        MODE_GUI_BOUND => Some(MODE_GUI_BOUND),
        MODE_PERSISTENT => Some(MODE_PERSISTENT),
        _ => None,
    }
}

fn mode_name(persistent: bool) -> &'static str {
    if persistent {
        MODE_PERSISTENT
    } else {
        MODE_GUI_BOUND
    }
}

/// How a Daemon this Desktop started runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Our child for good: it ends with this Desktop, and quitting ends it.
    GuiBound,
    /// Detached: it outlives this Desktop and is never signalled at quit.
    Persistent,
}

struct Spawned {
    kind: Kind,
    child: Child,
}

/// Wait for a child on its own thread, so it never lingers as a zombie, and never signal it.
fn reap_in_background(mut child: Child) {
    let _ = std::thread::Builder::new()
        .name("reap-daemon".into())
        .spawn(move || {
            let _ = child.wait();
        });
}

type SpawnReply = mpsc::Sender<io::Result<Child>>;

/// See [`LocalDaemon::set_prepare`].
pub type PrepareHook = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

/// See [`LocalDaemon::set_blocker`].
pub type BlockerHook = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// The start error (and its prefix, the UI's `older-desktop` kind) while an older xshell
/// window runs this computer's terminals.
pub const OLDER_DESKTOP: &str = "older-desktop: another xshell window of an older version runs this computer's terminals. Close the other xshell window first, then retry.";

/// What [`LocalDaemon`] needs to know about this machine.
/// The update flags of a Windows GUI-bound `serve` (slice 5): `--owner-updates` when this
/// Desktop is the registered installation, nothing otherwise. The rjw.9 selected restart
/// (`--supports-selected-restart`) is no longer asked for (amendment 1): a Daemon without
/// owner updates shows the Desktop-owned row elsewhere.
pub fn gui_bound_update_flags(owner_updates: bool) -> &'static [&'static str] {
    if owner_updates {
        &["--owner-updates"]
    } else {
        &[]
    }
}

/// Closed (`true`) while no local Daemon may start, e.g. while the session may end
/// (Lesani/xshell#160). Shared by every [`LocalDaemon`] built with it; plain atomic, so a
/// window procedure may set it.
pub type StartGate = Arc<AtomicBool>;

/// The error of a start the app refuses because it is quitting.
const QUITTING: &str = "xshell is quitting";

pub struct LocalDaemonConfig {
    /// The app's `xshelld` (the sidecar).
    pub bin: PathBuf,
    /// Added to the inherited environment of every Daemon started.
    pub env: Vec<(OsString, OsString)>,
    pub home: PathBuf,
    pub socket: PathBuf,
    /// The Desktop's version: a Persistent Daemon runs from `~/.xshell/server/<dir>`.
    pub version: String,
    /// The Desktop's build (#49): `bin` must report it before any Daemon starts from it, and
    /// it keys the Persistent Daemon's install directory. `None`: unknown, nothing checked.
    pub build: Option<BuildId>,
}

/// The Daemon this Desktop starts for the Local Host, at most one at a time, in the mode the
/// Persistent Daemon setting asks for ([`LocalDaemon::persistent`]).
///
/// GUI-bound children are started from one keeper thread that lives as long as this value:
/// on Linux the Daemon ends when the thread that started it does (`PR_SET_PDEATHSIG`), so it
/// must not be a supervisor thread that may end earlier.
pub struct LocalDaemon {
    bin: PathBuf,
    env: Vec<(OsString, OsString)>,
    pub log: PathBuf,
    home: PathBuf,
    socket: PathBuf,
    /// Where a Persistent Daemon is installed (Unix only).
    #[cfg_attr(windows, allow(dead_code))]
    version: String,
    build: Option<BuildId>,
    /// The last `bin --version` check: the file it ran (path, length, mtime) and the result.
    checked: Mutex<Option<(BinStamp, Result<(), String>)>>,
    /// The mode new Daemons start in: the setting.
    persistent: AtomicBool,
    keeper: Mutex<mpsc::Sender<(Command, SpawnReply)>>,
    child: Mutex<Option<Spawned>>,
    /// Shared, so a registration request in flight is cancelled by quitting too.
    quitting: Arc<AtomicBool>,
    /// The start gate (Lesani/xshell#160): while set, no Daemon is prepared or started. The
    /// keeper checks it again right before it starts a process.
    gate: StartGate,
    /// Windows (slice 5): this Desktop is the registered installation and updates the
    /// machine itself; its GUI-bound Daemons start with `--owner-updates`.
    owner_updates: AtomicBool,
    #[cfg(unix)]
    registration_child: Mutex<Option<std::sync::Weak<Mutex<Child>>>>,
    /// Runs once when nothing listens, before anything is spawned (the Desktop installs its
    /// embedded `xshelld` here and waits briefly for the service). An error is the start error.
    prepare: Mutex<Option<PrepareHook>>,
    /// Asked before starting a Daemon when nothing listens: `Some(reason)` refuses the start
    /// (an older xshell window still runs and would start its own GUI-bound Daemon).
    blocker: Mutex<Option<BlockerHook>>,
    /// Registration starts the normal `serve` rather than the registration helper child.
    serve_first: AtomicBool,
    /// Why the last start failed; cleared by a connection.
    start_error: Mutex<Option<String>>,
    /// Windows: the kill-on-close job every GUI-bound Daemon joins (`--job`), held for this
    /// value's life: when the Desktop ends, the OS ends the Daemon and its Terminals.
    #[cfg(windows)]
    job: (xshell_core::job::Job, String),
    /// Windows: the selected build (another than the app's own) the last GUI-bound start
    /// used; `None` when it started the app's own.
    #[cfg(windows)]
    spawned_selected: Mutex<Option<PathBuf>>,
    /// Windows: a selected build that could not start (it exited before it listened, or
    /// did not listen in time). Never started again by this Desktop; the app's own build
    /// starts instead (rjw.9 D4). A newly selected build is tried.
    #[cfg(windows)]
    failed_selected: Mutex<Option<PathBuf>>,
    /// Windows: [`SELECTED_READY_WAIT`], shorter in tests.
    #[cfg(windows)]
    selected_ready_wait: Mutex<Duration>,
    /// Windows test seam: starting this executable fails as a refused process start would.
    #[cfg(windows)]
    refuse_spawn: Mutex<Option<PathBuf>>,
    /// Test hook: runs in `stop_verified` between the verification and the signal.
    #[cfg(all(test, unix))]
    before_signal: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl LocalDaemon {
    pub fn new(cfg: LocalDaemonConfig) -> io::Result<Self> {
        Self::new_with_gate(cfg, StartGate::default())
    }

    /// [`LocalDaemon::new`] behind `gate`, which the caller may share with the Daemon objects
    /// that replace this one (a Retry) and set from anywhere without a lock.
    pub fn new_with_gate(cfg: LocalDaemonConfig, gate: StartGate) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel::<(Command, SpawnReply)>();
        let keeper_gate = gate.clone();
        std::thread::Builder::new()
            .name("daemon-keeper".into())
            .spawn(move || {
                for (mut cmd, reply) in rx {
                    // Last check: a start that began (and probed a build) before the gate
                    // closed must not start a process after it.
                    let r = if keeper_gate.load(Ordering::SeqCst) {
                        Err(io::Error::other(QUITTING))
                    } else {
                        cmd.spawn()
                    };
                    let _ = reply.send(r);
                }
            })?;
        #[cfg(windows)]
        let job = {
            let name = format!(
                r"Local\xshell-desktop-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            );
            (xshell_core::job::Job::new_named(&name)?, name)
        };
        Ok(Self {
            log: local_log_path(&cfg.home),
            bin: cfg.bin,
            env: cfg.env,
            home: cfg.home,
            socket: cfg.socket,
            version: cfg.version,
            build: cfg.build,
            checked: Mutex::new(None),
            persistent: AtomicBool::new(false),
            keeper: Mutex::new(tx),
            child: Mutex::new(None),
            quitting: Arc::new(AtomicBool::new(false)),
            gate,
            owner_updates: AtomicBool::new(false),
            #[cfg(unix)]
            registration_child: Mutex::new(None),
            prepare: Mutex::new(None),
            blocker: Mutex::new(None),
            serve_first: AtomicBool::new(false),
            start_error: Mutex::new(None),
            #[cfg(windows)]
            job,
            #[cfg(windows)]
            spawned_selected: Mutex::new(None),
            #[cfg(windows)]
            failed_selected: Mutex::new(None),
            #[cfg(windows)]
            selected_ready_wait: Mutex::new(SELECTED_READY_WAIT),
            #[cfg(windows)]
            refuse_spawn: Mutex::new(None),
            #[cfg(all(test, unix))]
            before_signal: Mutex::new(None),
        })
    }

    pub fn bin(&self) -> &Path {
        &self.bin
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// The socket to dial now: the live Daemon's own (A2), else the configured one.
    pub fn live_socket(&self) -> PathBuf {
        #[cfg(unix)]
        {
            local_live_socket(&self.home, &self.socket)
        }
        #[cfg(not(unix))]
        self.socket.clone()
    }

    /// Run `hook` when nothing listens, before spawning (see [`PrepareHook`]).
    pub fn set_prepare(&self, hook: PrepareHook) {
        *self.prepare.lock().unwrap() = Some(hook);
    }

    /// Ask `hook` before starting a Daemon when nothing listens (see [`BlockerHook`]).
    pub fn set_blocker(&self, hook: BlockerHook) {
        *self.blocker.lock().unwrap() = Some(hook);
    }

    /// Registration starts the normal `serve` first (ADR-0017), never the helper child.
    pub fn set_serve_first(&self, on: bool) {
        self.serve_first.store(on, Ordering::SeqCst);
    }

    /// Why the last start failed (spawn error, early exit, timeout, prepare error); `None`
    /// once a connection succeeded.
    pub fn start_error(&self) -> Option<String> {
        self.start_error.lock().unwrap().clone()
    }

    pub fn clear_start_error(&self) {
        *self.start_error.lock().unwrap() = None;
    }

    fn fail_start(&self, msg: String) -> DialError {
        *self.start_error.lock().unwrap() = Some(msg.clone());
        DialError::failed(msg, None)
    }

    fn see_log(&self, what: String) -> String {
        format!("{what}; see {}", self.log.display())
    }

    /// A Daemon of the old build's GUI-bound mode answers and is not ours: its Desktop still
    /// runs (it would end that Daemon's Terminals when it quits). Refused while always-on
    /// (A10), so it is never presented as this machine's always-on Daemon.
    fn foreign_gui_bound(&self) -> bool {
        self.persistent() && self.running_mode() == Some(MODE_GUI_BOUND) && self.gui_pid().is_none()
    }

    /// A `gui-bound` marker with nothing listening is stale: its Desktop is gone. Rewritten
    /// to `persistent` (privately, atomically) before an always-on Daemon starts.
    #[cfg(unix)]
    fn rewrite_stale_gui_bound_marker(&self) {
        let path = local_mode_path(&self.home);
        if read_local_mode(&path) != Some(MODE_GUI_BOUND) {
            return;
        }
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(format!(".{}.tmp", std::process::id()));
        let tmp = PathBuf::from(tmp);
        let r = (|| {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            writeln!(f, "{MODE_PERSISTENT}")?;
            f.sync_all()?;
            std::fs::rename(&tmp, &path)
        })();
        if r.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    /// Connect to this user's Daemon, starting one when nothing listens: run the prepare
    /// hook, try again, then spawn and wait for it to listen. Every failure to start is
    /// recorded as [`LocalDaemon::start_error`]; a connection clears it.
    pub fn connect_or_start(&self, cancel: &CancelToken) -> Result<LocalStream, DialError> {
        if let Some(s) = self.try_connect(cancel)? {
            return Ok(s);
        }
        // Nothing is prepared or started while the session ends; the error is the one a
        // start refused by quitting gives (the supervisor tries again if it goes on).
        if self.gate.load(Ordering::SeqCst) {
            return Err(self.fail_start(
                self.see_log(format!("cannot start {}: {QUITTING}", self.bin.display())),
            ));
        }
        // An older xshell window still runs (its GUI-bound Daemon not started yet, or between
        // two of them): starting ours now would take the machine from under it (A10).
        let blocker = self.blocker.lock().unwrap().clone();
        if let Some(reason) = blocker.and_then(|b| b()) {
            return Err(self.fail_start(reason));
        }
        let prepare = self.prepare.lock().unwrap().clone();
        if let Some(p) = prepare {
            p().map_err(|e| self.fail_start(e))?;
            // The service may serve by now.
            if let Some(s) = self.try_connect(cancel)? {
                return Ok(s);
            }
        }
        #[cfg(unix)]
        if self.persistent() {
            self.rewrite_stale_gui_bound_marker();
        }
        // Set again by this start when it runs a selected build.
        #[cfg(windows)]
        {
            *self.spawned_selected.lock().unwrap() = None;
        }
        let spawned = self.ensure_spawned();
        // A selected build that cannot even be started: this app's own build instead, once;
        // the original error stays when that fails too (D4).
        #[cfg(windows)]
        let spawned = spawned.or_else(|e| {
            if self.selected_failed(&format!("it could not be started: {e}")) {
                Ok(0)
            } else {
                Err(e)
            }
        });
        spawned.map_err(|e| {
            self.fail_start(self.see_log(format!("cannot start {}: {e}", self.bin.display())))
        })?;
        // Windows starts again from the app's own build when a selected one fails (D4).
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut deadline = Instant::now() + SPAWN_WAIT;
        let mut delay = Duration::from_millis(10);
        let mut lost_lock = false;
        loop {
            if cancel.sleep(delay) {
                return Err(DialError::Cancelled);
            }
            delay = (delay * 2).min(Duration::from_millis(200));
            let left = deadline.saturating_duration_since(Instant::now());
            match connect_local(
                &self.live_socket(),
                cancel,
                left.max(Duration::from_millis(1)),
            ) {
                Ok(s) => {
                    // A selected build is ready only once it answers (D4): it binds its pipe
                    // before it restores Terminals, and may fail or hang after that.
                    #[cfg(windows)]
                    if let Err(why) = self.selected_ready(cancel) {
                        drop(s);
                        if cancel.is_cancelled() {
                            return Err(DialError::Cancelled);
                        }
                        if self.selected_failed(&why) {
                            deadline = Instant::now() + SPAWN_WAIT;
                            lost_lock = false;
                            continue;
                        }
                        return Err(self.fail_start(self.see_log(format!("xshelld {why}"))));
                    }
                    self.listening_now();
                    return self.accept(s);
                }
                Err(e) if e.no_listener() => {}
                Err(e) => {
                    #[cfg(windows)]
                    if self.selected_failed(&format!("it did not accept a connection: {e:?}")) {
                        deadline = Instant::now() + SPAWN_WAIT;
                        lost_lock = false;
                        continue;
                    }
                    return Err(e);
                }
            }
            if !lost_lock {
                match self.take_exit() {
                    // Another `serve` won the lock; it will listen shortly.
                    Some(Some(LOST_LOCK_EXIT)) => lost_lock = true,
                    Some(code) => {
                        let how = code.map_or("by a signal".to_string(), |c| format!("with {c}"));
                        #[cfg(windows)]
                        if self.selected_failed(&format!("it exited {how}")) {
                            deadline = Instant::now() + SPAWN_WAIT;
                            continue;
                        }
                        return Err(
                            self.fail_start(self.see_log(format!("xshelld serve exited {how}")))
                        );
                    }
                    None => {}
                }
            }
            if Instant::now() >= deadline {
                #[cfg(windows)]
                if self.selected_failed(&format!("it did not listen within {SPAWN_WAIT:?}")) {
                    deadline = Instant::now() + SPAWN_WAIT;
                    lost_lock = false;
                    continue;
                }
                return Err(self.fail_start(self.see_log(format!(
                    "xshelld serve did not start listening within {SPAWN_WAIT:?}"
                ))));
            }
        }
    }

    /// One connection attempt: `Some` when a Daemon answered (and may be used), `None` when
    /// nothing listens.
    fn try_connect(&self, cancel: &CancelToken) -> Result<Option<LocalStream>, DialError> {
        match connect_local(&self.live_socket(), cancel, CONNECT_TIMEOUT) {
            // A previous build's GUI-bound Daemon whose Desktop is gone (still ending, or
            // stuck): taken over without asking anyone; then nothing listens.
            #[cfg(target_os = "linux")]
            Ok(s) if self.foreign_gui_bound() && self.take_over_orphan(&s) => Ok(None),
            Ok(s) => self.accept(s).map(Some),
            Err(e) if e.no_listener() => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The GUI-bound Daemon serving `s` has lost its Desktop (its `--parent-pid` is gone, or
    /// no longer its parent): end it (SIGCONT, SIGTERM through a handle pinned to it) and wait
    /// until it is gone. `false`: its Desktop still runs (A10), or it is not ours to end.
    #[cfg(target_os = "linux")]
    fn take_over_orphan(&self, s: &LocalStream) -> bool {
        let Ok(pinned) = Pinned::peer(s) else {
            return false;
        };
        if !gui_bound_orphan(pinned.pid) {
            return false;
        }
        let socket = self.live_socket();
        let _ = pinned.signal(&socket, libc::SIGCONT);
        if pinned.signal(&socket, libc::SIGTERM).is_err() {
            return pinned.exited();
        }
        wait_for(Instant::now() + STOP_WAIT, || {
            pinned.exited()
                || matches!(
                    connect_local(&socket, &CancelToken::new(), Duration::from_millis(200)),
                    Err(e) if e.no_listener()
                )
        })
    }

    /// A Daemon answered: usable unless it is another Desktop's GUI-bound one (A10).
    fn accept(&self, s: LocalStream) -> Result<LocalStream, DialError> {
        if self.foreign_gui_bound() {
            drop(s);
            return Err(self.fail_start(OLDER_DESKTOP.into()));
        }
        self.clear_start_error();
        Ok(s)
    }

    /// A Daemon serves this user's socket, started if need be (registration, ADR-0017).
    #[cfg(unix)]
    pub fn ensure_serving(&self, cancel: &CancelToken) -> Result<(), String> {
        self.connect_or_start(cancel)
            .map(drop)
            .map_err(|e| match e {
                DialError::Cancelled => "cancelled".to_string(),
                e => self.start_error().unwrap_or_else(|| format!("{e:?}")),
            })
    }

    /// Whether new Daemons start Persistent (the setting).
    pub fn persistent(&self) -> bool {
        self.persistent.load(Ordering::SeqCst)
    }

    /// Set the mode new Daemons start in. Changes nothing that runs: see
    /// [`LocalDaemon::switch`].
    pub fn set_persistent(&self, on: bool) {
        self.persistent.store(on, Ordering::SeqCst);
    }

    /// The mode marker: how the Daemon that holds (or last held) the lock runs.
    pub fn running_mode(&self) -> Option<&'static str> {
        read_local_mode(&local_mode_path(&self.home))
    }

    /// The install directory of this Desktop's build under `~/.xshell/server`.
    pub fn install_dir(&self) -> String {
        install_dir_name(&self.version, self.build.as_ref())
    }

    /// The app's `xshelld` must be this Desktop's build (#49, R5): a stale development
    /// sidecar or `XSHELL_DAEMON_BIN` is refused before anything starts from it. Runs
    /// `bin --version`, cached while the file is unchanged. A Daemon that already runs is
    /// never checked (ADR-0003).
    pub fn check_bin(&self) -> io::Result<()> {
        let Some(expected) = &self.build else {
            return Ok(());
        };
        let id = BinStamp::of(&self.bin)?;
        let mut cache = self.checked.lock().unwrap();
        if let Some((seen, r)) = cache.as_ref() {
            if *seen == id {
                return r.clone().map_err(io::Error::other);
            }
        }
        let r = match bin_build(&self.bin) {
            Ok(found) if found.as_ref().is_some_and(|b| b.same(expected)) => Ok(()),
            Ok(found) => Err(format!(
                "the bundled xshelld at {} reports {}; this Desktop expects {}; rebuild it: cargo build -p xshelld",
                self.bin.display(),
                crate::install::build_text(found.as_ref()),
                expected.display()
            )),
            // Not cached: it may work next time.
            Err(e) => return Err(e),
        };
        *cache = Some((id, r.clone()));
        r.map_err(io::Error::other)
    }

    /// Runs only the bounded registration child when normal serve is absent. The Daemon
    /// process owns its Store/keys; Desktop receives public receipts over protected IPC.
    #[cfg(unix)]
    pub fn with_registration_endpoint<T>(
        &self,
        desktop_store: &Path,
        action: impl FnOnce(&crate::ring::companion_ipc::CompanionClient) -> Result<T, String>,
    ) -> Result<T, String> {
        use std::io::Write;
        use xshell_protocol::ring::companion::{CompanionRequest, CompanionResponse};
        let home = self.home.canonicalize().map_err(|e| e.to_string())?;
        let directory = xshell_core::companion_reservation::reserve(&home, desktop_store)
            .map_err(|e| e.to_string())?;
        let endpoint = directory.join("companion.sock");
        let daemon_store = directory.canonicalize().map_err(|e| e.to_string())?;
        let client =
            crate::ring::companion_ipc::CompanionClient::for_endpoint_in(daemon_store, endpoint);
        let reserve = || {
            client.request(CompanionRequest::ReserveRegistration {
                desktop_store: desktop_store
                    .to_str()
                    .ok_or("Desktop store path is not UTF-8")?
                    .into(),
            })
        };
        if matches!(reserve(), Ok(CompanionResponse::Descriptor { .. })) {
            return action(&client);
        }
        if self.quitting.load(Ordering::Acquire) {
            return Err("Desktop is quitting".into());
        }
        // ADR-0017: `serve` always runs first; the registration helper child is not used.
        if self.serve_first.load(Ordering::SeqCst) {
            self.ensure_serving(&CancelToken::new())?;
            let until = Instant::now() + Duration::from_secs(10);
            loop {
                if self.quitting.load(Ordering::Acquire) {
                    return Err("Desktop is quitting".into());
                }
                if matches!(reserve(), Ok(CompanionResponse::Descriptor { .. })) {
                    return action(&client);
                }
                if Instant::now() >= until {
                    return Err("counterpart registration pending: serve deadline".into());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        self.check_bin().map_err(|e| e.to_string())?;
        struct RegistrationChild(Arc<Mutex<Child>>);
        impl Drop for RegistrationChild {
            fn drop(&mut self) {
                self.0.lock().unwrap().stdin.take();
                // Give EOF shutdown a bounded drain, then reap our child even on error.
                let until = Instant::now() + Duration::from_secs(2);
                while Instant::now() < until {
                    if self.0.lock().unwrap().try_wait().ok().flatten().is_some() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                let mut child = self.0.lock().unwrap();
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        let mut command = Command::new(&self.bin);
        command
            .args(["companion-registration", "--home"])
            .arg(&self.home)
            .arg("--socket")
            .arg(&self.socket)
            .envs(self.env.iter().cloned())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = {
            let mut owned = self.registration_child.lock().unwrap();
            if self.quitting.load(Ordering::Acquire) {
                return Err("Desktop is quitting".into());
            }
            if owned.as_ref().and_then(std::sync::Weak::upgrade).is_some() {
                return Err("another registration child is active".into());
            }
            let child = Arc::new(Mutex::new(command.spawn().map_err(|e| e.to_string())?));
            *owned = Some(Arc::downgrade(&child));
            RegistrationChild(child)
        };
        let input = serde_json::to_vec(
            &desktop_store
                .to_str()
                .ok_or("Desktop store path is not UTF-8")?,
        )
        .map_err(|e| e.to_string())?;
        if input.len() > 4096 {
            return Err("Desktop store path too long".into());
        }
        {
            let mut process = child.0.lock().unwrap();
            let stdin = process
                .stdin
                .as_mut()
                .ok_or("registration child stdin unavailable")?;
            stdin
                .write_all(&input)
                .and_then(|()| stdin.write_all(b"\n"))
                .map_err(|e| e.to_string())?;
        }
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            if self.quitting.load(Ordering::Acquire) {
                return Err("Desktop is quitting".into());
            }
            if matches!(reserve(), Ok(CompanionResponse::Descriptor { .. })) {
                return action(&client);
            }
            if child
                .0
                .lock()
                .unwrap()
                .try_wait()
                .map_err(|e| e.to_string())?
                .is_some()
            {
                // A live serve may have won the owner lock. Never steal its endpoint.
                return match reserve()? {
                    CompanionResponse::Descriptor { .. } => action(&client),
                    _ => Err("counterpart reservation unavailable".into()),
                };
            }
            if Instant::now() >= until {
                return Err("counterpart registration pending: helper deadline".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Windows: waits for the live GUI-bound Daemon's counterpart pipe, then runs `action`
    /// on it. Never starts anything (no reservation, no registration child): the Local
    /// Host's dialer owns the start, its failure view and Retry; the caller retries.
    #[cfg(windows)]
    pub fn with_registration_endpoint<T>(
        &self,
        _desktop_store: &Path,
        action: impl FnOnce(&crate::ring::companion_ipc::CompanionClient) -> Result<T, String>,
    ) -> Result<T, String> {
        use xshell_protocol::ring::companion::CompanionRequest;
        let daemon_store = local_daemon_ring_dir(&self.home);
        // One readiness deadline for every attempt; quitting cancels a request in flight.
        let until = Instant::now() + Duration::from_secs(10);
        let late = |last: &str| format!("protected counterpart readiness unavailable: {last}");
        loop {
            if self.quitting.load(Ordering::Acquire) {
                return Err("Desktop is quitting".into());
            }
            let last = match crate::ring::companion_ipc::CompanionClient::for_store(&daemon_store) {
                Ok(client) => {
                    match client.request_until(
                        CompanionRequest::Descriptor,
                        until,
                        self.quitting.clone(),
                    ) {
                        Ok(_) => {
                            if self.quitting.load(Ordering::Acquire) {
                                return Err("Desktop is quitting".into());
                            }
                            if Instant::now() >= until {
                                return Err(late("the Daemon answered after the deadline"));
                            }
                            return action(&client);
                        }
                        Err(e) => e,
                    }
                }
                Err(e) => e,
            };
            if Instant::now() >= until {
                return Err(late(&last));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Before an upgrade or a replacement stops the running Persistent Daemon (#49, C1):
    /// check the app's `xshelld`, install it into its build's directory, and record that
    /// directory as this machine's `selected` build.
    #[cfg(unix)]
    pub fn select_own(&self) -> io::Result<()> {
        self.check_bin()?;
        let dir = self.install_dir();
        crate::install::install_local(&self.bin, &self.home, &dir)?;
        xshell_core::server::write_selected(&self.home, &dir)
    }

    /// The pid of our running child, starting one in the current mode if there is none.
    /// Refused after [`LocalDaemon::hang_up`], and when the app's `xshelld` is another build
    /// ([`LocalDaemon::check_bin`]).
    pub fn ensure_spawned(&self) -> io::Result<u32> {
        let mut slot = self.child.lock().unwrap();
        if self.quitting.load(Ordering::SeqCst) || self.gate.load(Ordering::SeqCst) {
            return Err(io::Error::other(QUITTING));
        }
        if let Some(s) = slot.as_mut() {
            if s.child.try_wait()?.is_none() {
                return Ok(s.child.id());
            }
        }
        let checked = self.check_bin();
        let (kind, child) = if self.persistent() {
            (Kind::Persistent, self.spawn_persistent(checked)?)
        } else {
            checked?;
            (Kind::GuiBound, self.spawn_gui_bound()?)
        };
        let pid = child.id();
        *slot = Some(Spawned { kind, child });
        Ok(pid)
    }

    /// Windows (rjw.9 D4): the GUI-bound start that just began ran a selected build and it
    /// could not start (`why`). That build is remembered as failed, its process (if it still
    /// runs) is stopped, and the app's own build is started in its place, so the machine is
    /// back on a working Daemon with nobody at it: `true`. `false`: the start used the app's
    /// own build, or the fallback could not be started either; nothing changed.
    #[cfg(windows)]
    fn selected_failed(&self, why: &str) -> bool {
        let Some(failed) = self.spawned_selected.lock().unwrap().take() else {
            return false;
        };
        xshell_protocol::diag!(
            "xshell: the selected xshelld {} could not start ({why}); starting this app's own",
            failed.display()
        );
        *self.failed_selected.lock().unwrap() = Some(failed);
        // A child that never listened: its Terminals were never restored to anyone.
        self.stop_gui_child(STOP_WAIT);
        match self.ensure_spawned() {
            Ok(_) => true,
            Err(e) => {
                xshell_protocol::diag!("xshell: cannot start {}: {e}", self.bin.display());
                false
            }
        }
    }

    /// Windows (D4): when the start in progress runs a selected build, whether it answers a
    /// Hello with its Terminals list within [`SELECTED_READY_WAIT`], on a connection of its
    /// own. `Ok` also when the start runs this app's own build (nothing to check).
    #[cfg(windows)]
    fn selected_ready(&self, cancel: &CancelToken) -> Result<(), String> {
        use std::io::Write;
        use xshell_protocol::frame::{read_frame, Frame, MAX_FRAME_LEN};
        use xshell_protocol::msg::{decode_server, encode_msg, ClientMsg, Hello, ServerMsg};
        if self.spawned_selected.lock().unwrap().is_none() {
            return Ok(());
        }
        let wait = *self.selected_ready_wait.lock().unwrap();
        let until = Instant::now() + wait;
        let what = format!("did not answer within {wait:?}");
        let mut probe = connect_local(&self.live_socket(), cancel, wait)
            .map_err(|e| format!("did not accept a connection: {e:?}"))?;
        let hello = encode_msg(
            &ClientMsg::Hello(Hello {
                protocol: xshell_protocol::PROTOCOL,
                version: self.version.clone(),
                capabilities: Vec::new(),
                build: self.build.clone(),
                desktop: None,
            }),
            None,
        )
        .map_err(|e| format!("{e:?}"))?;
        probe
            .set_write_timeout(Some(wait))
            .and_then(|()| probe.write_all(&hello))
            .map_err(|e| format!("{what} ({e})"))?;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() || cancel.is_cancelled() {
                return Err(what);
            }
            probe
                .set_read_timeout(Some(left))
                .map_err(|e| format!("{what} ({e})"))?;
            match read_frame(&mut probe, MAX_FRAME_LEN) {
                Ok(Some(Frame::Json(j))) => match decode_server(&j) {
                    Ok(ServerMsg::Terminals { .. }) => return Ok(()),
                    Ok(ServerMsg::Error { code, .. }) => {
                        return Err(format!("refused the connection ({code})"))
                    }
                    _ => {}
                },
                Ok(Some(_)) => {}
                Ok(None) => return Err("closed the connection before it answered".into()),
                Err(e) => return Err(format!("{what} ({e:?})")),
            }
        }
    }

    /// Test seam (Windows): starting `exe` fails as a refused process start would, at the
    /// point the Desktop starts a GUI-bound Daemon.
    #[cfg(windows)]
    #[doc(hidden)]
    pub fn refuse_spawn_for_tests(&self, exe: Option<PathBuf>) {
        *self.refuse_spawn.lock().unwrap() = exe;
    }

    /// Test seam (Windows): a shorter [`SELECTED_READY_WAIT`].
    #[cfg(windows)]
    #[doc(hidden)]
    pub fn set_selected_ready_wait_for_tests(&self, wait: Duration) {
        *self.selected_ready_wait.lock().unwrap() = wait;
    }

    /// Slice 5 (Windows): whether this Desktop is the registered installation, so the
    /// Daemons it starts from now on hand machine updates to it (`--owner-updates`).
    pub fn set_owner_updates(&self, on: bool) {
        self.owner_updates.store(on, Ordering::SeqCst);
    }

    /// Windows: the build a GUI-bound start runs. The `selected` record's build when it is
    /// honoured (`core::server::windows_spawn_target`), unless that build failed to start
    /// before; the app's own build otherwise, also when the record cannot be used (rjw.9 D4:
    /// a broken or removed selected build never leaves the machine without a Daemon).
    #[cfg(windows)]
    fn gui_bound_target(&self) -> PathBuf {
        let target = match xshell_core::server::windows_spawn_target(&self.home, &self.bin) {
            Ok(t) => t,
            Err(e) => {
                xshell_protocol::diag!(
                    "xshell: the selected xshelld cannot be used ({e}); starting this app's own"
                );
                self.bin.clone()
            }
        };
        let selected = (target != self.bin).then_some(target);
        let failed = selected.is_some() && *self.failed_selected.lock().unwrap() == selected;
        let selected = selected.filter(|_| !failed);
        *self.spawned_selected.lock().unwrap() = selected.clone();
        selected.unwrap_or_else(|| self.bin.clone())
    }

    fn spawn_gui_bound(&self) -> io::Result<Child> {
        #[cfg(windows)]
        let exe = self.gui_bound_target();
        #[cfg(not(windows))]
        let exe = &self.bin;
        #[cfg(windows)]
        if self.refuse_spawn.lock().unwrap().as_deref() == Some(exe.as_path()) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the process start was refused (test seam)",
            ));
        }
        let mut cmd = Command::new(exe);
        cmd.arg("serve")
            .arg("--gui-bound")
            .arg("--parent-pid")
            .arg(std::process::id().to_string())
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .env_remove("APPIMAGE")
            .env_remove("APPDIR")
            .env_remove("OWD")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Its own process group: Ctrl+C in the terminal `tauri dev` runs in reaches the
        // Desktop only, which then ends the Daemon in order.
        #[cfg(unix)]
        cmd.current_dir("/").process_group(0);
        #[cfg(windows)]
        {
            /// `CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW`.
            const FLAGS: u32 = 0x0000_0200 | 0x0800_0000;
            cmd.args(gui_bound_update_flags(
                self.owner_updates.load(Ordering::SeqCst),
            ))
            .arg("--job")
            .arg(&self.job.1)
            .current_dir(&self.home)
            .creation_flags(FLAGS);
        }
        let (tx, rx) = mpsc::channel();
        self.keeper
            .lock()
            .unwrap()
            .send((cmd, tx))
            .map_err(|_| io::Error::other("the keeper thread is gone"))?;
        rx.recv()
            .map_err(|_| io::Error::other("the keeper thread is gone"))?
    }

    /// Install this Desktop's `xshelld` under `~/.xshell/server/<dir>` and start, in a new
    /// session with its output to the Daemon log, the build the machine's `selected` record
    /// names (when valid and not older), else that copy: as `xshelld connect` would.
    #[cfg(windows)]
    fn spawn_persistent(&self, _checked: io::Result<()>) -> io::Result<Child> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a Persistent Daemon is not available on Windows",
        ))
    }

    ///
    /// `checked`: whether the app's `xshelld` is this build ([`LocalDaemon::check_bin`]). When
    /// it is not, this build's installed copy still serves (a rollback to Persistent), and a
    /// stale sidecar is never copied.
    #[cfg(unix)]
    fn spawn_persistent(&self, checked: io::Result<()>) -> io::Result<Child> {
        let own = match checked {
            Ok(()) => crate::install::install_local(&self.bin, &self.home, &self.install_dir())?,
            Err(e) => xshell_core::server::valid_install(
                &xshell_core::server::server_root(&self.home),
                &self.install_dir(),
            )
            .filter(|_| self.build.is_some())
            .ok_or(e)?,
        };
        let exe = start_binary(&self.home)
            .map_err(io::Error::other)?
            .unwrap_or(own);
        wait_until_may_start(&self.home);
        let log = open_log(&self.log)?;
        let mut cmd = Command::new(exe);
        cmd.arg("serve")
            .arg("--interactive-env")
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            // Not the xshell app: neither the Daemon nor its Terminals carry the AppImage
            // runtime's variables (slice 4 registration).
            .env_remove("APPIMAGE")
            .env_remove("APPDIR")
            .env_remove("OWD")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .current_dir("/");
        // A new session: no terminal hangup or process-group signal of the app reaches it.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        // The copy was just written: a fork elsewhere in this process may still hold its
        // write descriptor until that child execs (ETXTBSY). Retry briefly.
        let mut tries = 0;
        loop {
            match cmd.spawn() {
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && tries < 100 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(10));
                }
                r => return r,
            }
        }
    }

    /// If our child has exited: reap it and return its exit code (`None`: by a signal).
    pub fn take_exit(&self) -> Option<Option<i32>> {
        let mut slot = self.child.lock().unwrap();
        let st = slot.as_mut()?.child.try_wait().ok()??;
        *slot = None;
        Some(st.code())
    }

    /// A Daemon answers on the socket: a Persistent child of ours is no longer watched here,
    /// only waited for.
    fn listening_now(&self) {
        let mut slot = self.child.lock().unwrap();
        if slot.as_ref().is_some_and(|s| s.kind == Kind::Persistent) {
            reap_in_background(slot.take().unwrap().child);
        }
    }

    fn running_child(&self, kind: Option<Kind>) -> Option<u32> {
        let mut slot = self.child.lock().unwrap();
        let s = slot.as_mut()?;
        if kind.is_some_and(|k| k != s.kind) {
            return None;
        }
        matches!(s.child.try_wait(), Ok(None)).then(|| s.child.id())
    }

    /// Our child's pid while it runs (a Persistent one only until it listens).
    pub fn pid(&self) -> Option<u32> {
        self.running_child(None)
    }

    /// Our GUI-bound child's pid while it runs.
    pub fn gui_pid(&self) -> Option<u32> {
        self.running_child(Some(Kind::GuiBound))
    }

    /// [`LocalDaemon::gui_pid`] without waiting: `None` while a start holds the child slot
    /// (validating or spawning, which may take seconds), `Some(gui_pid)` otherwise.
    pub fn try_gui_pid(&self) -> Option<Option<u32>> {
        let mut slot = match self.child.try_lock() {
            Ok(slot) => slot,
            Err(std::sync::TryLockError::WouldBlock) => return None,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        };
        Some(slot.as_mut().and_then(|s| {
            (s.kind == Kind::GuiBound && matches!(s.child.try_wait(), Ok(None)))
                .then(|| s.child.id())
        }))
    }

    /// The start gate this Daemon object obeys.
    pub fn start_gate(&self) -> StartGate {
        self.gate.clone()
    }

    /// Quitting: stop a GUI-bound child in order (SIGTERM; Windows: its stop event), which
    /// ends its Terminals, and
    /// start no other. A Persistent child, even one still starting, is left running and only
    /// waited for; a Daemon we did not start is left alone.
    pub fn hang_up(&self) {
        let mut slot = self.child.lock().unwrap();
        self.quitting.store(true, Ordering::SeqCst);
        #[cfg(unix)]
        if let Some(child) = self
            .registration_child
            .lock()
            .unwrap()
            .take()
            .and_then(|c| c.upgrade())
        {
            let mut child = child.lock().unwrap();
            child.stdin.take();
            let _ = child.kill();
            let _ = child.wait();
        }
        match slot.take() {
            Some(mut s) if s.kind == Kind::GuiBound => {
                if matches!(s.child.try_wait(), Ok(None)) {
                    request_stop(&mut s.child);
                }
                *slot = Some(s);
            }
            Some(s) => reap_in_background(s.child),
            None => {}
        }
    }

    /// After [`LocalDaemon::hang_up`]: wait for a GUI-bound child until `deadline`, then
    /// SIGKILL and reap it. A Persistent child is never waited for or killed here.
    pub fn reap(&self, deadline: Instant) {
        let s = {
            let mut slot = self.child.lock().unwrap();
            if !slot.as_ref().is_some_and(|s| s.kind == Kind::GuiBound) {
                return;
            }
            slot.take().unwrap()
        };
        wait_or_kill(s.child, deadline);
    }

    /// [`LocalDaemon::hang_up`], then [`LocalDaemon::reap`] within `within`.
    pub fn terminate(&self, within: Duration) {
        self.hang_up();
        self.reap(Instant::now() + within);
    }

    /// End our GUI-bound child in order (its Terminals end, their state is kept) without
    /// quitting: the next dial starts a Daemon again. Returns whether there was one.
    pub fn stop_gui_child(&self, within: Duration) -> bool {
        let s = {
            let mut slot = self.child.lock().unwrap();
            if !slot.as_ref().is_some_and(|s| s.kind == Kind::GuiBound) {
                return false;
            }
            slot.take().unwrap()
        };
        let mut child = s.child;
        if matches!(child.try_wait(), Ok(None)) {
            request_stop(&mut child);
        }
        wait_or_kill(child, Instant::now() + within);
        true
    }

    /// Whether a Daemon answers on the socket.
    fn listening(&self) -> bool {
        connect_local(
            &self.live_socket(),
            &CancelToken::new(),
            Duration::from_secs(2),
        )
        .is_ok()
    }

    /// SIGTERM the Persistent Daemon serving the socket, once its pidfile and the socket agree
    /// on its pid, and wait until it is gone. Like a Remote Host's upgrade kill script, its
    /// Terminals end and their state is kept. A GUI-bound Daemon (another xshell's, or ours)
    /// is never stopped here: `OtherApp`.
    ///
    /// The signal goes through a handle pinned to the verified process, so a Daemon that exits
    /// and is replaced in between is never signalled: a pidfd on Linux; on macOS a re-check of
    /// the socket's peer and the process start time just before `kill` (best effort).
    #[cfg(windows)]
    pub fn stop_verified(&self, _within: Duration) -> Result<(), SwitchError> {
        Err(SwitchError::Failed(
            "a Persistent Daemon is not available on Windows".into(),
        ))
    }

    #[cfg(unix)]
    pub fn stop_verified(&self, within: Duration) -> Result<(), SwitchError> {
        let failed = |m: String| SwitchError::Failed(m);
        let socket = self.live_socket();
        let s = match connect_local(&socket, &CancelToken::new(), Duration::from_secs(2)) {
            Ok(s) => s,
            Err(e) if e.no_listener() => return Ok(()),
            Err(e) => return Err(failed(format!("{e:?}"))),
        };
        if self.running_mode() != Some(MODE_PERSISTENT) {
            return Err(SwitchError::OtherApp);
        }
        let pidfile = local_pid_path(&socket);
        let named: i32 = std::fs::read_to_string(&pidfile)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .filter(|p| *p > 1)
            .ok_or_else(|| failed(format!("{} names no process", pidfile.display())))?;
        // Pinned while the connection still holds the server.
        let pinned =
            Pinned::peer(&s).map_err(|e| failed(format!("cannot identify the Daemon: {e}")))?;
        drop(s);
        if pinned.pid != named {
            return Err(failed(format!(
                "{} names pid {named}, but pid {} serves {}",
                pidfile.display(),
                pinned.pid,
                socket.display()
            )));
        }
        if self.gui_pid() == Some(named as u32) {
            return Err(SwitchError::OtherApp);
        }
        #[cfg(test)]
        if let Some(h) = self.before_signal.lock().unwrap().take() {
            h();
        }
        match pinned.signal(&socket, libc::SIGTERM) {
            Ok(()) => {}
            // Gone already, or replaced: nothing of ours to stop.
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return Ok(()),
            Err(e) => return Err(failed(format!("cannot stop xshelld (pid {named}): {e}"))),
        }
        let deadline = Instant::now() + within;
        loop {
            let gone = pinned.exited()
                || matches!(
                    connect_local(&socket, &CancelToken::new(), Duration::from_millis(500)),
                    Err(e) if e.no_listener()
                );
            if gone {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(failed(format!(
                    "xshelld (pid {named}) did not exit within {within:?}"
                )));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Run the Local Host's Terminals in a Daemon of the other mode: Persistent (`persistent`)
    /// or GUI-bound. The setting ([`LocalDaemon::persistent`]) is always updated; the Terminals
    /// restart (agents resume, shells start fresh) unless a usable connection already shows
    /// the target mode, for GUI-bound in a child of ours.
    ///
    /// - On: our GUI-bound child ends in order, and the dial starts a Persistent Daemon that
    ///   restores its Terminals. Another xshell's GUI-bound Daemon is refused.
    /// - Off: `daemon.upgrade` asks the Persistent Daemon to persist its Terminals and exit;
    ///   the dial starts a GUI-bound child that restores them.
    ///
    /// `confirmed`: how many Terminals the user agreed to restart. Right before the hand-over
    /// the live list (of a usable connection) is checked again; more Terminals than that
    /// refuse with `ConfirmAgain`.
    ///
    /// On failure the switch is undone where that is safe, and the setting is left matching
    /// what runs: read [`LocalDaemon::persistent`] afterwards.
    pub fn switch(
        &self,
        host: &HostHandle,
        persistent: bool,
        confirmed: usize,
        timeout: Duration,
    ) -> Result<(), SwitchError> {
        if cfg!(windows) && persistent {
            return Err(SwitchError::Failed(
                "a Persistent Daemon is not available on Windows".into(),
            ));
        }
        let prev = self.persistent.swap(persistent, Ordering::SeqCst);
        let want = mode_name(persistent);
        if usable(host)
            && self.running_mode() == Some(want)
            && (persistent || self.gui_pid().is_some())
        {
            return Ok(());
        }
        let deadline = Instant::now() + timeout;
        let listening = self.listening();
        let running = self.running_mode();
        // A GUI-bound Daemon that is not ours belongs to another xshell.
        if listening && running == Some(MODE_GUI_BOUND) && self.gui_pid().is_none() {
            self.set_persistent(prev);
            return Err(SwitchError::OtherApp);
        }
        // The Daemon that will run must be startable before anything stops (#49): this
        // build's `xshelld`, installed for Persistent.
        if let Err(e) = self.preflight(persistent) {
            self.set_persistent(prev);
            return Err(SwitchError::Failed(e.to_string()));
        }
        let gen = if usable(host) {
            host.link_generation()
        } else {
            0
        };
        let gen = if persistent {
            if listening && running == Some(MODE_GUI_BOUND) {
                if let Err(e) = confirmed_list(host, confirmed) {
                    self.set_persistent(prev);
                    return Err(e);
                }
                self.stop_gui_child(STOP_WAIT);
            }
            gen
        } else if listening && running == Some(MODE_PERSISTENT) {
            if !wait_for(deadline, || {
                host.kick();
                usable(host)
            }) {
                self.set_persistent(prev);
                return Err(failure(host));
            }
            if let Err(e) = confirmed_list(host, confirmed) {
                self.set_persistent(prev);
                return Err(e);
            }
            let gen = host.link_generation();
            let (tx, rx) = mpsc::channel();
            host.restart_for_mode(Box::new(move |r| {
                let _ = tx.send(r);
            }));
            // Settled once the reply (or the request's own timeout) arrives: until then the
            // Daemon may still act on it. Bounded in case the waiter is never called.
            let r = rx.recv_timeout(UPGRADE_SETTLE_WAIT);
            match r {
                Ok(Ok(_)) => {}
                // Uncertain: the Daemon may have exited and a successor may be starting.
                // Reconcile with what actually runs.
                other => {
                    let err = match other {
                        Ok(Err(e)) => SwitchError::Failed(e.message),
                        _ => SwitchError::Timeout,
                    };
                    self.undo_off(host, gen);
                    return Err(err);
                }
            }
            gen
        } else {
            gen
        };
        host.kick();
        if self.wait_mode(host, gen, persistent, deadline) {
            return Ok(());
        }
        let err = failure(host);
        if persistent {
            self.undo_on(host, gen);
        } else {
            self.undo_off(host, gen);
        }
        Err(err)
    }

    /// Whether a Daemon of the target mode can start from this app: its `xshelld` is this
    /// build, and for Persistent it is installed in its build's directory.
    fn preflight(&self, persistent: bool) -> io::Result<()> {
        self.check_bin()?;
        #[cfg(unix)]
        if persistent {
            crate::install::install_local(&self.bin, &self.home, &self.install_dir())?;
        }
        #[cfg(windows)]
        let _ = persistent;
        Ok(())
    }

    /// Wait until a link newer than `gen` is usable, the marker says the target mode and (for
    /// GUI-bound) the Daemon is our child.
    fn wait_mode(&self, host: &HostHandle, gen: u64, persistent: bool, deadline: Instant) -> bool {
        wait_for(deadline, || {
            let up = usable(host);
            if !up {
                // A kick that arrived while the old link still looked up was dropped.
                host.kick();
            }
            host.link_generation() > gen
                && up
                && self.running_mode() == Some(mode_name(persistent))
                && (persistent || self.gui_pid().is_some())
        })
    }

    /// A Persistent Daemon did not come up after switching on. One that runs keeps running
    /// unless it has no Terminals (it may have restored them, and other devices may use it);
    /// one still starting is left to start. Otherwise back to GUI-bound. `gen`: the link
    /// generation before the switch.
    fn undo_on(&self, host: &HostHandle, gen: u64) {
        let deadline = Instant::now() + SPAWN_WAIT;
        if self.listening() && self.running_mode() == Some(MODE_PERSISTENT) {
            let empty = usable(host) && host.snapshot().terminals.is_some_and(|t| t.is_empty());
            if !empty || self.stop_verified(STOP_WAIT).is_err() {
                return;
            }
        } else if self.running_child(Some(Kind::Persistent)).is_some() {
            return;
        }
        self.set_persistent(false);
        host.kick();
        if !self.wait_mode(host, gen, false, deadline)
            && self.running_mode() == Some(MODE_PERSISTENT)
        {
            // Something else started a Persistent Daemon meanwhile.
            self.set_persistent(self.listening());
        }
    }

    /// A GUI-bound Daemon did not come up after switching off: end an owned one that is
    /// stuck, and go back to Persistent operation. `gen`: the link generation before the
    /// switch.
    fn undo_off(&self, host: &HostHandle, gen: u64) {
        let deadline = Instant::now() + SPAWN_WAIT;
        if self.gui_pid().is_none()
            && usable(host)
            && host.link_generation() == gen
            && self.running_mode() == Some(MODE_PERSISTENT)
        {
            // The hand-over never started: the Persistent Daemon still serves the same link.
            self.set_persistent(true);
            return;
        }
        if self.gui_pid().is_some() {
            if usable(host) && self.running_mode() == Some(MODE_GUI_BOUND) {
                // It came up after all.
                return;
            }
            self.stop_gui_child(STOP_WAIT);
        }
        self.set_persistent(true);
        host.kick();
        if !self.wait_mode(host, gen, true, deadline)
            && self.running_mode() == Some(MODE_GUI_BOUND)
            && self.gui_pid().is_some()
        {
            self.set_persistent(false);
        }
    }
}

fn usable(host: &HostHandle) -> bool {
    host.status().usable()
}

/// The live Terminal list allows the restart the user confirmed: a usable connection's
/// list, no longer than `confirmed`.
fn confirmed_list(host: &HostHandle, confirmed: usize) -> Result<(), SwitchError> {
    if !usable(host) {
        return Err(failure(host));
    }
    match host.snapshot().terminals {
        Some(t) if t.len() <= confirmed => Ok(()),
        Some(t) => Err(SwitchError::ConfirmAgain(t.len())),
        None => Err(SwitchError::Failed(
            "the terminal list is not known yet".into(),
        )),
    }
}

fn failure(host: &HostHandle) -> SwitchError {
    let st = host.status();
    match st.last_error {
        Some(e) if !usable(host) => SwitchError::Failed(e),
        _ => SwitchError::Timeout,
    }
}

fn wait_for(deadline: Instant, mut done: impl FnMut() -> bool) -> bool {
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_or_kill(mut c: Child, deadline: Instant) {
    while Instant::now() < deadline {
        if !matches!(c.try_wait(), Ok(None)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = c.kill();
    let _ = c.wait();
}

/// Whether `pid`, a `serve --gui-bound --parent-pid P`, has lost its Desktop: P is gone or
/// is no longer its parent (it was reparented). Anything unreadable: not an orphan.
#[cfg(target_os = "linux")]
fn gui_bound_orphan(pid: i32) -> bool {
    let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let argv: Vec<&[u8]> = raw.split(|b| *b == 0).collect();
    let Some(parent) = argv
        .iter()
        .position(|a| *a == b"--parent-pid")
        .and_then(|i| argv.get(i + 1))
        .and_then(|p| std::str::from_utf8(p).ok()?.parse::<i32>().ok())
    else {
        return false;
    };
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let ppid = stat
        .rfind(')')
        .and_then(|i| stat[i + 1..].split_whitespace().nth(1))
        .and_then(|p| p.parse::<i32>().ok());
    ppid != Some(parent)
}

/// Ask a GUI-bound child to shut down in order: SIGTERM, on Windows its stop event. A child
/// that has no stop event yet has started nothing, so it is killed.
#[cfg(unix)]
fn request_stop(child: &mut Child) {
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
}

#[cfg(windows)]
fn request_stop(child: &mut Child) {
    if xshell_core::pipe::set_stop_event(child.id()).is_err() {
        let _ = child.kill();
    }
}

/// Open the Daemon log for appending (0600, its directory 0700), as `xshelld` does.
#[cfg(unix)]
fn open_log(path: &Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
}

/// The pid of the process serving the other end of a Unix socket.
#[cfg(unix)]
fn peer_pid(s: &std::os::unix::net::UnixStream) -> io::Result<i32> {
    use std::os::fd::AsRawFd;
    #[cfg(target_os = "linux")]
    {
        let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let r = unsafe {
            libc::getsockopt(
                s.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(cred.pid)
    }
    #[cfg(target_os = "macos")]
    {
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        // SOL_LOCAL is 0.
        let r = unsafe {
            libc::getsockopt(
                s.as_raw_fd(),
                0,
                libc::LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut len,
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = s.as_raw_fd();
        Err(io::Error::other("unsupported on this platform"))
    }
}

/// A process, pinned so a signal never reaches another one that later got its pid.
#[cfg(unix)]
struct Pinned {
    pid: i32,
    #[cfg(target_os = "linux")]
    fd: std::os::fd::OwnedFd,
    #[cfg(target_os = "macos")]
    start: Option<(u64, u64)>,
}

#[cfg(unix)]
impl Pinned {
    /// The server at the other end of `s`, while `s` is still connected.
    fn peer(s: &std::os::unix::net::UnixStream) -> io::Result<Pinned> {
        let pid = peer_pid(s)?;
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::{AsRawFd, FromRawFd};
            // The kernel's own pidfd of the peer (Linux 6.5), else one opened by pid.
            let mut fd: libc::c_int = -1;
            let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            let r = unsafe {
                libc::getsockopt(
                    s.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_PEERPIDFD,
                    (&mut fd as *mut libc::c_int).cast(),
                    &mut len,
                )
            };
            if r == 0 && fd >= 0 {
                return Ok(Pinned {
                    pid,
                    fd: unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) },
                });
            }
            Self::open(pid)
        }
        #[cfg(not(target_os = "linux"))]
        Self::open(pid)
    }

    #[cfg(target_os = "linux")]
    fn open(pid: i32) -> io::Result<Pinned> {
        use std::os::fd::FromRawFd;
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Pinned {
            pid,
            fd: unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as i32) },
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn open(pid: i32) -> io::Result<Pinned> {
        Ok(Pinned {
            pid,
            #[cfg(target_os = "macos")]
            start: start_time(pid),
        })
    }

    /// Signal the pinned process. `ESRCH`: it is gone (or, on macOS, was replaced).
    fn signal(&self, socket: &Path, sig: libc::c_int) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let _ = socket;
            let r = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    self.fd.as_raw_fd(),
                    sig,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                )
            };
            if r != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            // Best effort: the socket's server and the process start time must be unchanged
            // right before the kill.
            let still = connect_local(socket, &CancelToken::new(), Duration::from_secs(2))
                .ok()
                .and_then(|s| peer_pid(&s).ok())
                == Some(self.pid);
            #[cfg(target_os = "macos")]
            let still = still && self.start.is_some() && start_time(self.pid) == self.start;
            if !still {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            if unsafe { libc::kill(self.pid, sig) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }

    /// Whether the pinned process has exited.
    fn exited(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let mut p = libc::pollfd {
                fd: self.fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            unsafe { libc::poll(&mut p, 1, 0) > 0 }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let gone = unsafe { libc::kill(self.pid, 0) } != 0;
            #[cfg(target_os = "macos")]
            let gone = gone || start_time(self.pid) != self.start;
            gone
        }
    }
}

/// A process's start time (seconds, microseconds), to tell it from a later one with its pid.
#[cfg(target_os = "macos")]
fn start_time(pid: i32) -> Option<(u64, u64)> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let n = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    (n == size).then_some((info.pbi_start_tvsec, info.pbi_start_tvusec))
}

/// A file's identity for the `--version` cache: path, length and modification time.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BinStamp(PathBuf, u64, Option<std::time::SystemTime>);

impl BinStamp {
    fn of(p: &Path) -> io::Result<BinStamp> {
        let m = std::fs::metadata(p)?;
        Ok(BinStamp(p.to_path_buf(), m.len(), m.modified().ok()))
    }
}

/// Spawn `cmd`; a file just written may still be open for writing in a fork elsewhere
/// (ETXTBSY), so that is retried briefly.
#[cfg(unix)]
fn spawn_retrying(cmd: &mut Command) -> io::Result<Child> {
    let mut tries = 0;
    loop {
        match cmd.spawn() {
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && tries < 100 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            r => return r,
        }
    }
}

#[cfg(windows)]
fn spawn_retrying(cmd: &mut Command) -> io::Result<Child> {
    cmd.spawn()
}

/// How long `xshelld --version` may take.
const VERSION_WAIT: Duration = Duration::from_secs(10);

/// The build `bin --version` reports (`None`: unknown, or not an xshelld's answer).
pub fn bin_build(bin: &Path) -> io::Result<Option<BuildId>> {
    let mut cmd = Command::new(bin);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // `CREATE_NO_WINDOW`.
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let mut child = spawn_retrying(&mut cmd)?;
    let mut out = child.stdout.take().expect("piped");
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = io::Read::read_to_string(&mut out, &mut s);
        s
    });
    let deadline = Instant::now() + VERSION_WAIT;
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{} --version did not answer", bin.display()),
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let text = reader.join().unwrap_or_default();
    Ok(text
        .lines()
        .find_map(crate::install::parse_version_json)
        .and_then(|d| d.build))
}

/// The Local Host's [`Dialer`]: the user's Daemon socket, starting [`LocalDaemon`] only when
/// nothing listens there (the socket is missing or refuses).
pub struct LocalDialer {
    pub daemon: Arc<LocalDaemon>,
}

impl LocalDialer {
    fn connected(&self, s: LocalStream, cancel: &CancelToken) -> Result<Dialed, DialError> {
        Dialed::from_local_stream(s, cancel).map_err(|e| {
            DialError::failed(
                format!(
                    "cannot connect to {}: {e}",
                    self.daemon.live_socket().display()
                ),
                None,
            )
        })
    }
}

impl Dialer for LocalDialer {
    fn dial(&self, cancel: &CancelToken) -> Result<Dialed, DialError> {
        let s = self.daemon.connect_or_start(cancel)?;
        self.connected(s, cancel)
    }

    fn describe(&self) -> String {
        self.daemon.live_socket().display().to_string()
    }

    /// While the setting is on, the Local Host's Daemon is this Desktop's to upgrade.
    fn upgradable(&self) -> bool {
        self.daemon.persistent()
    }

    /// The Persistent Daemon's binary is this Desktop's to select (#49).
    #[cfg(unix)]
    fn select_build(&self, dir: &str) -> Option<Result<(), String>> {
        if !self.daemon.persistent() {
            return None;
        }
        if dir != self.daemon.install_dir() {
            return Some(Err(format!("unexpected install directory {dir:?}")));
        }
        Some(self.daemon.select_own().map_err(|e| e.to_string()))
    }

    fn stop_incompatible(&self, _cancel: &CancelToken) -> Option<Result<(), crate::HostError>> {
        self.daemon.persistent().then(|| {
            self.daemon.stop_verified(STOP_WAIT).map_err(|e| match e {
                SwitchError::OtherApp => crate::HostError::new(
                    crate::HostErrorCode::Incompatible,
                    "another xshell runs this computer's terminals; quit it and try again",
                ),
                SwitchError::Failed(m) => crate::HostError::offline(m),
                e => crate::HostError::offline(format!("{e:?}")),
            })
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    /// A fake `xshelld` script: logs each start, then runs `body`.
    fn fake_bin(dir: &Path, body: &str) -> PathBuf {
        let p = dir.join("xshelld");
        std::fs::write(
            &p,
            format!(
                "#!/bin/sh\n[ \"$1\" = probe ] && exit 0\necho \"$@\" >> '{}'\n{body}\n",
                dir.join("starts").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Another test's fork may briefly hold the new file open for writing (ETXTBSY).
        for _ in 0..100 {
            if Command::new(&p).arg("probe").status().is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        p
    }

    fn starts(dir: &Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("starts"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The starts logged once at least `n` are in: the fake logs from its own process, which
    /// may run after the dial that spawned it returned (a loaded machine).
    fn wait_starts(dir: &Path, n: usize) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let s = starts(dir);
            if s.len() >= n || Instant::now() >= deadline {
                return s;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn daemon_with(dir: &Path, bin: PathBuf) -> Arc<LocalDaemon> {
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        Arc::new(
            LocalDaemon::new(LocalDaemonConfig {
                bin,
                env: vec![],
                home,
                socket: dir.join("s.sock"),
                version: "1.5.0".into(),
                build: None,
            })
            .unwrap(),
        )
    }

    fn dialer(dir: &Path, body: &str) -> LocalDialer {
        LocalDialer {
            daemon: daemon_with(dir, fake_bin(dir, body)),
        }
    }

    fn alive(pid: u32) -> bool {
        // A zombie still answers kill(0); ask the child table instead where we can.
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }

    fn cancel_after(ms: u64) -> CancelToken {
        let c = CancelToken::new();
        let c2 = c.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(ms));
            c2.cancel();
        });
        c
    }

    #[test]
    fn local_paths_mirror_xshelld() {
        let h = Path::new("/h");
        assert_eq!(
            local_socket_path(h, Some(Path::new("/r"))),
            PathBuf::from("/r/xshell/daemon.sock")
        );
        assert_eq!(
            local_socket_path(h, None),
            PathBuf::from("/h/.xshell/run/daemon.sock")
        );
        assert_eq!(
            local_socket_path(h, Some(Path::new("r"))),
            local_socket_path(h, None)
        );
        assert_eq!(
            local_log_path(h),
            PathBuf::from("/h/.xshell/log/xshelld.log")
        );
        assert_eq!(local_mode_path(h), PathBuf::from("/h/.xshell/daemon/mode"));
        assert_eq!(
            local_daemon_ring_dir(h),
            PathBuf::from("/h/.xshell/daemon/ring")
        );
        assert_eq!(
            local_pid_path(Path::new("/r/xshell/daemon.sock")),
            PathBuf::from("/r/xshell/daemon.pid")
        );
    }

    #[test]
    fn read_local_mode_values() {
        let t = tempfile::tempdir().unwrap();
        let m = t.path().join("mode");
        assert_eq!(read_local_mode(&m), None);
        std::fs::write(&m, "gui-bound\n").unwrap();
        assert_eq!(read_local_mode(&m), Some(MODE_GUI_BOUND));
        std::fs::write(&m, "persistent\n").unwrap();
        assert_eq!(read_local_mode(&m), Some(MODE_PERSISTENT));
        std::fs::write(&m, "other").unwrap();
        assert_eq!(read_local_mode(&m), None);
    }

    #[test]
    fn gui_bound_dialer_spawns_only_on_missing_socket() {
        let dir = tempfile::tempdir().unwrap();
        let d = dialer(dir.path(), "exec sleep 30");
        // Something listens: it is used and nothing starts.
        let l = UnixListener::bind(dir.path().join("s.sock")).unwrap();
        let ok = d.dial(&CancelToken::new());
        assert!(ok.is_ok());
        assert!(starts(dir.path()).is_empty());
        drop(ok);
        drop(l);
        // A child another test forks meanwhile may hold the listener until it execs: wait
        // until the socket file is really stale.
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::os::unix::net::UnixStream::connect(dir.path().join("s.sock")).is_ok() {
            assert!(Instant::now() < deadline, "the listener stays open");
            std::thread::sleep(Duration::from_millis(10));
        }
        // A stale socket file refuses: a Daemon is started, with the GUI-bound flags.
        let r = d.dial(&cancel_after(500)).map(|_| ());
        assert!(matches!(r, Err(DialError::Cancelled)), "{r:?}");
        let s = wait_starts(dir.path(), 1);
        assert_eq!(
            s,
            vec![format!(
                "serve --gui-bound --parent-pid {}",
                std::process::id()
            )]
        );
        assert!(!d.upgradable());
        // Still running: a second dial starts no other.
        let c = CancelToken::new();
        c.cancel();
        let _ = d.dial(&c);
        assert_eq!(starts(dir.path()).len(), 1);
        d.daemon.terminate(Duration::from_secs(2));
        assert_eq!(d.daemon.pid(), None);
    }

    #[test]
    fn local_dialer_spawns_persistent_flags() {
        let dir = tempfile::tempdir().unwrap();
        let d = dialer(dir.path(), "exec sleep 30");
        d.daemon.set_persistent(true);
        assert!(d.upgradable());
        assert!(matches!(
            d.dial(&cancel_after(500)),
            Err(DialError::Cancelled)
        ));
        assert_eq!(
            wait_starts(dir.path(), 1),
            vec!["serve --interactive-env".to_string()]
        );
        // It runs from the installed copy, in a session of its own.
        let installed = dir.path().join("home/.xshell/server/1.5.0/xshelld");
        assert_eq!(
            std::fs::read(&installed).unwrap(),
            std::fs::read(dir.path().join("xshelld")).unwrap()
        );
        let pid = d.daemon.pid().expect("a starting Persistent child");
        assert_eq!(unsafe { libc::getsid(pid as i32) }, pid as i32);
        assert_eq!(d.daemon.gui_pid(), None);
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }

    /// Quitting while a Persistent Daemon is still starting neither signals nor kills it.
    #[test]
    fn hang_up_leaves_persistent_child() {
        let dir = tempfile::tempdir().unwrap();
        let d = dialer(dir.path(), "exec sleep 30");
        d.daemon.set_persistent(true);
        let pid = d.daemon.ensure_spawned().unwrap();
        let t0 = Instant::now();
        d.daemon.hang_up();
        d.daemon.reap(Instant::now() + Duration::from_secs(5));
        assert!(t0.elapsed() < Duration::from_secs(1), "{:?}", t0.elapsed());
        std::thread::sleep(Duration::from_millis(200));
        assert!(alive(pid), "the Persistent Daemon was ended at quit");
        assert!(d.daemon.ensure_spawned().is_err(), "started after quit");
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        // The background reaper collects it: kill(0) fails once nobody holds the zombie.
        let deadline = Instant::now() + Duration::from_secs(2);
        while alive(pid) {
            assert!(Instant::now() < deadline, "not reaped");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A GUI-bound child is still ended at quit.
    #[test]
    fn hang_up_ends_gui_bound_child() {
        let dir = tempfile::tempdir().unwrap();
        let d = dialer(dir.path(), "exec sleep 30");
        let pid = d.daemon.ensure_spawned().unwrap();
        d.daemon.terminate(Duration::from_secs(2));
        assert!(!alive(pid));
    }

    #[test]
    fn stop_gui_child_does_not_quit() {
        let dir = tempfile::tempdir().unwrap();
        let d = dialer(dir.path(), "exec sleep 30");
        let first = d.daemon.ensure_spawned().unwrap();
        assert_eq!(d.daemon.gui_pid(), Some(first));
        assert!(d.daemon.stop_gui_child(Duration::from_secs(2)));
        assert!(!alive(first));
        assert_eq!(d.daemon.pid(), None);
        assert!(!d.daemon.stop_gui_child(Duration::from_secs(2)));
        // Not quitting: the next start works.
        let second = d.daemon.ensure_spawned().unwrap();
        assert_ne!(second, first);
        d.daemon.terminate(Duration::from_secs(2));
    }

    /// A Persistent child is never stopped as if it were GUI-bound.
    #[test]
    fn stop_gui_child_ignores_persistent() {
        let dir = tempfile::tempdir().unwrap();
        let d = dialer(dir.path(), "exec sleep 30");
        d.daemon.set_persistent(true);
        let pid = d.daemon.ensure_spawned().unwrap();
        assert!(!d.daemon.stop_gui_child(Duration::from_secs(1)));
        assert!(alive(pid));
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }

    /// A pidfile that names someone other than the socket's server is never signalled.
    #[test]
    fn stop_verified_checks_the_socket_peer() {
        let dir = tempfile::tempdir().unwrap();
        let d = dialer(dir.path(), "exec sleep 30");
        set_mode(dir.path(), "persistent");
        let _l = UnixListener::bind(dir.path().join("s.sock")).unwrap();
        let mut stranger = Command::new("sleep").arg("30").spawn().unwrap();
        std::fs::write(
            dir.path().join("daemon.pid"),
            format!("{}\n", stranger.id()),
        )
        .unwrap();
        let e = d.daemon.stop_verified(Duration::from_secs(1)).unwrap_err();
        assert!(
            matches!(&e, SwitchError::Failed(m) if m.contains("serves")),
            "{e:?}"
        );
        assert!(
            stranger.try_wait().unwrap().is_none(),
            "the stranger was signalled"
        );
        let _ = stranger.kill();
        let _ = stranger.wait();
        // Nothing listening: nothing to stop.
        drop(_l);
        std::fs::remove_file(dir.path().join("s.sock")).unwrap();
        assert_eq!(d.daemon.stop_verified(Duration::from_secs(1)), Ok(()));
        assert!(d.stop_incompatible(&CancelToken::new()).is_none());
    }

    fn set_mode(dir: &Path, mode: &str) {
        let m = local_mode_path(&dir.join("home"));
        std::fs::create_dir_all(m.parent().unwrap()).unwrap();
        std::fs::write(m, format!("{mode}\n")).unwrap();
    }

    /// Only a Persistent Daemon is stopped: a GUI-bound one belongs to an xshell window.
    #[test]
    fn stop_verified_refuses_gui_bound() {
        let dir = tempfile::tempdir().unwrap();
        let d = dialer(dir.path(), "exec sleep 30");
        set_mode(dir.path(), "gui-bound");
        let _l = UnixListener::bind(dir.path().join("s.sock")).unwrap();
        let mut other = Command::new("sleep").arg("30").spawn().unwrap();
        std::fs::write(dir.path().join("daemon.pid"), format!("{}\n", other.id())).unwrap();
        assert_eq!(
            d.daemon.stop_verified(Duration::from_secs(1)),
            Err(SwitchError::OtherApp)
        );
        d.daemon.set_persistent(true);
        let e = d
            .stop_incompatible(&CancelToken::new())
            .unwrap()
            .unwrap_err();
        assert_eq!(e.code, crate::HostErrorCode::Incompatible);
        assert!(other.try_wait().unwrap().is_none());
        let _ = other.kill();
        let _ = other.wait();
    }

    /// A pinned handle never signals a process that later took the place of the pinned one.
    #[cfg(target_os = "linux")]
    #[test]
    fn pinned_signal_never_reaches_a_replacement() {
        let mut a = Command::new("sleep").arg("30").spawn().unwrap();
        let p = Pinned::open(a.id() as i32).unwrap();
        assert!(!p.exited());
        let _ = a.kill();
        let _ = a.wait();
        assert!(p.exited());
        let mut b = Command::new("sleep").arg("30").spawn().unwrap();
        let e = p
            .signal(Path::new("/nonexistent"), libc::SIGTERM)
            .unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ESRCH));
        assert!(
            b.try_wait().unwrap().is_none(),
            "the replacement was signalled"
        );
        let _ = b.kill();
        let _ = b.wait();
    }

    /// A Unix socket server in its own process (python3), ready once `ready` exists.
    #[cfg(target_os = "linux")]
    fn socket_server(sock: &Path, ready: &Path) -> Option<std::process::Child> {
        let script = "import socket,os,sys\n\
try:\n    os.unlink(sys.argv[1])\nexcept OSError:\n    pass\n\
s=socket.socket(socket.AF_UNIX)\ns.bind(sys.argv[1])\ns.listen(8)\n\
open(sys.argv[2],'w').close()\nconns=[]\n\
while True:\n    conns.append(s.accept()[0])\n";
        let _ = std::fs::remove_file(ready);
        let c = Command::new("python3")
            .args(["-I", "-c", script])
            .arg(sock)
            .arg(ready)
            .stdin(Stdio::null())
            .spawn()
            .ok()?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready.exists() {
            assert!(Instant::now() < deadline, "the socket server did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        Some(c)
    }

    /// The verified Daemon exits and another process serves the socket before the signal:
    /// nobody is signalled.
    #[cfg(target_os = "linux")]
    #[test]
    fn stop_verified_never_signals_a_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let d = dialer(dir.path(), "exec sleep 30");
        set_mode(dir.path(), "persistent");
        let sock = dir.path().join("s.sock");
        let ready = dir.path().join("ready");
        let Some(mut a) = socket_server(&sock, &ready) else {
            xshell_protocol::diag!("skipped: no python3");
            return;
        };
        std::fs::write(dir.path().join("daemon.pid"), format!("{}\n", a.id())).unwrap();
        let b = Arc::new(Mutex::new(None::<std::process::Child>));
        let b2 = b.clone();
        let (sock2, ready2) = (sock.clone(), ready.clone());
        let a_pid = a.id() as i32;
        *d.daemon.before_signal.lock().unwrap() = Some(Box::new(move || {
            unsafe { libc::kill(a_pid, libc::SIGKILL) };
            std::thread::sleep(Duration::from_millis(100));
            *b2.lock().unwrap() = socket_server(&sock2, &ready2);
        }));
        assert_eq!(d.daemon.stop_verified(Duration::from_secs(2)), Ok(()));
        let _ = a.wait();
        let mut b = b.lock().unwrap().take().expect("the replacement");
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            b.try_wait().unwrap().is_none(),
            "the replacement was signalled"
        );
        let _ = b.kill();
        let _ = b.wait();
    }

    #[test]
    fn gui_bound_dialer_retries_after_lost_lock() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("s.sock");
        // The fake loses the lock at once; the winner listens a little later.
        let d = dialer(dir.path(), "exit 3");
        let s2 = sock.clone();
        let winner = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(600));
            let l = UnixListener::bind(&s2).unwrap();
            let _ = l.accept();
        });
        let t0 = Instant::now();
        let r = d.dial(&CancelToken::new());
        assert!(r.is_ok(), "{:?}", r.err());
        assert!(t0.elapsed() >= Duration::from_millis(500));
        assert_eq!(starts(dir.path()).len(), 1);
        drop(r);
        winner.join().unwrap();
    }

    #[test]
    fn gui_bound_dialer_cancel_is_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let d = dialer(dir.path(), "exec sleep 30");
        let t0 = Instant::now();
        assert!(matches!(
            d.dial(&cancel_after(200)),
            Err(DialError::Cancelled)
        ));
        assert!(t0.elapsed() < Duration::from_secs(1), "{:?}", t0.elapsed());
        d.daemon.terminate(Duration::from_secs(2));
    }

    #[test]
    fn gui_bound_dialer_spawn_failure_is_failed() {
        let dir = tempfile::tempdir().unwrap();
        // The child exits at once with an error.
        let d = dialer(dir.path(), "exit 1");
        let log = d.daemon.log.display().to_string();
        match d.dial(&CancelToken::new()) {
            Err(DialError::Failed { message, .. }) => {
                assert!(message.contains("exited with 1"), "{message}");
                assert!(message.contains(&log), "{message}");
            }
            Err(e) => panic!("{e:?}"),
            Ok(_) => panic!("connected to nothing"),
        }
        // A binary that cannot run at all, in either mode.
        let d = LocalDialer {
            daemon: daemon_with(dir.path(), dir.path().join("absent")),
        };
        for persistent in [false, true] {
            d.daemon.set_persistent(persistent);
            match d.dial(&CancelToken::new()) {
                Err(DialError::Failed { message, .. }) => {
                    assert!(message.contains("cannot start"), "{message}")
                }
                Err(e) => panic!("{e:?}"),
                Ok(_) => panic!("connected to nothing"),
            }
        }
    }

    /// Failures other than a missing listener never start a Daemon.
    #[test]
    fn gui_bound_dialer_other_failures_never_spawn() {
        let dir = tempfile::tempdir().unwrap();
        // Permission denied: the socket's directory is not searchable.
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        let _l = UnixListener::bind(locked.join("s.sock")).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let root = unsafe { libc::geteuid() } == 0;
        let bin = fake_bin(dir.path(), "exec sleep 30");
        let at = |socket: PathBuf| {
            let home = dir.path().join("home");
            std::fs::create_dir_all(&home).unwrap();
            LocalDialer {
                daemon: Arc::new(
                    LocalDaemon::new(LocalDaemonConfig {
                        bin: bin.clone(),
                        env: vec![],
                        home,
                        socket,
                        version: "1.5.0".into(),
                        build: None,
                    })
                    .unwrap(),
                ),
            }
        };
        if !root {
            let d = at(locked.join("s.sock"));
            assert!(matches!(
                d.dial(&CancelToken::new()),
                Err(DialError::Failed { .. })
            ));
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        // An invalid path: too long for `sun_path`.
        let d = at(dir.path().join("x".repeat(200)));
        assert!(matches!(
            d.dial(&CancelToken::new()),
            Err(DialError::Failed { .. })
        ));
        assert!(starts(dir.path()).is_empty());
        d.daemon.terminate(Duration::from_secs(2));
    }

    /// A listener whose backlog stays full times out without ever starting a Daemon.
    #[cfg(target_os = "linux")]
    #[test]
    fn gui_bound_dialer_full_backlog_never_spawns() {
        use std::os::fd::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        let d = dialer(dir.path(), "exec sleep 30");
        let l = UnixListener::bind(d.daemon.socket()).unwrap();
        assert_eq!(unsafe { libc::listen(l.as_raw_fd(), 0) }, 0);
        let mut queued = Vec::new();
        loop {
            match crate::dial::connect_nb(d.daemon.socket()) {
                Ok(crate::dial::Pending::Done(s)) => queued.push(s),
                Ok(crate::dial::Pending::InProgress(_)) => panic!("unexpected in-progress connect"),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("{e}"),
            }
            assert!(queued.len() < 1000, "the backlog never filled");
        }
        let r = d.dial(&cancel_after(300));
        assert!(matches!(r, Err(DialError::Cancelled)), "{:?}", r.err());
        assert!(starts(dir.path()).is_empty());
        drop(l);
    }

    fn build(commit: &str) -> BuildId {
        BuildId {
            commit: commit.into(),
            dirty: None,
            time: 1,
        }
    }

    /// A fake `xshelld` of `build` (`--version` answers with it); any other call logs its
    /// arguments to `log`, then runs `body`.
    fn fake_build_bin(path: &Path, build: Option<&BuildId>, log: &Path, body: &str) {
        let json = build.map_or("null".to_string(), |b| serde_json::to_string(b).unwrap());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            format!(
                "#!/bin/sh\nif [ \"$1\" = --version ]; then echo '{{\"name\":\"xshelld\",\"version\":\"1.5.0\",\"protocol\":{{\"min\":1,\"max\":1}},\"build\":{json}}}'; exit 0; fi\necho \"$@\" >> '{}'\n{body}\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn daemon_of(dir: &Path, bin: PathBuf, build: Option<BuildId>) -> Arc<LocalDaemon> {
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        Arc::new(
            LocalDaemon::new(LocalDaemonConfig {
                bin,
                env: vec![],
                home,
                socket: dir.join("s.sock"),
                version: "1.5.0".into(),
                build,
            })
            .unwrap(),
        )
    }

    /// The app's `xshelld` (or `XSHELL_DAEMON_BIN`) of another build starts nothing, in
    /// either mode, and says how to rebuild it.
    #[test]
    fn stale_sidecar_starts_nothing() {
        for persistent in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path().join("xshelld");
            let log = dir.path().join("starts");
            fake_build_bin(&bin, Some(&build("000000000000")), &log, "exec sleep 30");
            let d = daemon_of(dir.path(), bin.clone(), Some(build("85ee920a1b2c")));
            d.set_persistent(persistent);
            let e = d.ensure_spawned().unwrap_err();
            assert_eq!(
                e.to_string(),
                format!(
                    "the bundled xshelld at {} reports 000000000000; this Desktop expects 85ee920a1b2c; rebuild it: cargo build -p xshelld",
                    bin.display()
                )
            );
            assert!(!log.exists(), "something started");
            assert!(!dir.path().join("home/.xshell/server").exists());
            // A rebuilt binary is checked again (the cache follows the file).
            std::thread::sleep(Duration::from_millis(20));
            fake_build_bin(&bin, Some(&build("85ee920a1b2c")), &log, "exec sleep 30");
            let pid = d.ensure_spawned().unwrap();
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            // An unknown own build checks nothing.
            let d = daemon_of(dir.path(), bin.clone(), None);
            fake_build_bin(&bin, None, &log, "exec sleep 30");
            let pid = d.ensure_spawned().unwrap();
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
    }

    /// A Persistent Daemon installs this build into its own directory, and starts the build
    /// the machine's `selected` record names.
    #[test]
    fn spawn_persistent_starts_the_selected_build() {
        let dir = tempfile::tempdir().unwrap();
        let ours = build("85ee920a1b2c");
        let bin = dir.path().join("xshelld");
        let log = dir.path().join("starts");
        fake_build_bin(&bin, Some(&ours), &log, "exec sleep 30");
        let d = daemon_of(dir.path(), bin, Some(ours));
        d.set_persistent(true);
        let home = dir.path().join("home");
        // Another build of this version, selected by another Desktop's replace.
        let other_log = dir.path().join("other-starts");
        fake_build_bin(
            &home.join(".xshell/server/1.5.0+000000000000/xshelld"),
            Some(&build("000000000000")),
            &other_log,
            "exec sleep 30",
        );
        for p in [
            home.join(".xshell"),
            home.join(".xshell/server"),
            home.join(".xshell/server/1.5.0+000000000000"),
        ] {
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        xshell_core::server::write_selected(&home, "1.5.0+000000000000").unwrap();
        let pid = d.ensure_spawned().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !other_log.exists() {
            assert!(
                Instant::now() < deadline,
                "the selected build did not start"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        assert!(!dir.path().join("starts").exists());
        // This build was installed into its own directory all the same.
        assert!(home
            .join(".xshell/server/1.5.0+85ee920a1b2c/xshelld")
            .is_file());
        // Replace (C1): select this build, which the next start uses.
        let dialer = LocalDialer { daemon: d.clone() };
        assert_eq!(dialer.select_build("1.5.0+85ee920a1b2c"), Some(Ok(())));
        assert_eq!(
            std::fs::read_to_string(home.join(".xshell/server/selected")).unwrap(),
            "1.5.0+85ee920a1b2c\n"
        );
        // SIGKILL is asynchronous. Until the old child exits, ensure_spawned correctly
        // returns its PID rather than starting a second Daemon. Retry the public start
        // seam until that child has ended and the replacement has actually started.
        let previous_pid = pid;
        let deadline = Instant::now() + Duration::from_secs(10);
        let pid = loop {
            let next = d.ensure_spawned().unwrap();
            if next != previous_pid {
                break next;
            }
            assert!(Instant::now() < deadline, "the old build did not exit");
            std::thread::sleep(Duration::from_millis(10));
        };
        while !log.exists() {
            assert!(Instant::now() < deadline, "this build did not start");
            std::thread::sleep(Duration::from_millis(10));
        }
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        // GUI-bound: nothing to select.
        d.set_persistent(false);
        assert_eq!(dialer.select_build("1.5.0+85ee920a1b2c"), None);
    }

    /// Back to Persistent (a rollback) with a stale sidecar: this build's installed copy
    /// still starts, and the stale bytes are never copied. Without that copy: refused.
    #[test]
    fn persistent_start_uses_the_installed_build_when_the_sidecar_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let ours = build("85ee920a1b2c");
        let bin = dir.path().join("xshelld");
        let log = dir.path().join("starts");
        fake_build_bin(&bin, Some(&build("000000000000")), &log, "exec sleep 30");
        let d = daemon_of(dir.path(), bin.clone(), Some(ours.clone()));
        d.set_persistent(true);
        assert!(d
            .ensure_spawned()
            .unwrap_err()
            .to_string()
            .contains("rebuild it"));
        let home = dir.path().join("home");
        let installed = home.join(".xshell/server/1.5.0+85ee920a1b2c/xshelld");
        let installed_log = dir.path().join("installed-starts");
        fake_build_bin(&installed, Some(&ours), &installed_log, "exec sleep 30");
        for p in [
            home.join(".xshell"),
            home.join(".xshell/server"),
            home.join(".xshell/server/1.5.0+85ee920a1b2c"),
        ] {
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let before = std::fs::read(&installed).unwrap();
        let pid = d.ensure_spawned().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !installed_log.exists() {
            assert!(
                Instant::now() < deadline,
                "the installed build did not start"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        assert_eq!(std::fs::read(&installed).unwrap(), before);
        assert!(!log.exists());
        while d.take_exit().is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
        // GUI-bound starts from the sidecar only: still refused.
        d.set_persistent(false);
        assert!(d.ensure_spawned().is_err());
    }

    // ── Always-on start path (ADR-0017) ──────────────────────────────────

    #[test]
    fn prepare_error_is_start_error_and_nothing_spawns() {
        let dir = tempfile::tempdir().unwrap();
        let d = dialer(dir.path(), "exec sleep 30");
        d.daemon.set_persistent(true);
        d.daemon
            .set_prepare(Arc::new(|| Err("this build carries no xshelld".into())));
        let r = d.dial(&CancelToken::new()).map(|_| ());
        assert!(
            matches!(&r, Err(e) if format!("{e:?}").contains("carries no xshelld")),
            "{r:?}"
        );
        assert_eq!(
            d.daemon.start_error().as_deref(),
            Some("this build carries no xshelld")
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(starts(dir.path()).is_empty());
        assert_eq!(d.daemon.pid(), None);
    }

    #[test]
    fn prepare_that_starts_listener_spawns_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let d = dialer(dir.path(), "exec sleep 30");
        d.daemon.set_persistent(true);
        let sock = dir.path().join("s.sock");
        let held = Arc::new(Mutex::new(None));
        let (h, calls) = (
            held.clone(),
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        let c = calls.clone();
        d.daemon.set_prepare(Arc::new(move || {
            c.fetch_add(1, Ordering::SeqCst);
            *h.lock().unwrap() = Some(UnixListener::bind(&sock).map_err(|e| e.to_string())?);
            Ok(())
        }));
        assert!(d.dial(&CancelToken::new()).is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(starts(dir.path()).is_empty());
        assert_eq!(d.daemon.start_error(), None);
        // Listening now: prepare does not run again.
        assert!(d.dial(&CancelToken::new()).is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn start_error_clears_on_connect() {
        let dir = tempfile::tempdir().unwrap();
        let d = dialer(dir.path(), "exit 7");
        d.daemon.set_persistent(true);
        let r = d.dial(&CancelToken::new()).map(|_| ());
        assert!(r.is_err());
        let e = d.daemon.start_error().expect("a start error");
        assert!(
            e.contains("exited with 7") && e.contains("xshelld.log"),
            "{e}"
        );
        let _l = UnixListener::bind(dir.path().join("s.sock")).unwrap();
        assert!(d.dial(&CancelToken::new()).is_ok());
        assert_eq!(d.daemon.start_error(), None);
        d.daemon.clear_start_error();
    }

    #[test]
    fn stale_gui_bound_marker_rewritten_before_spawn() {
        let dir = tempfile::tempdir().unwrap();
        set_mode(dir.path(), MODE_GUI_BOUND);
        let mode = local_mode_path(&dir.path().join("home"));
        let seen = dir.path().join("seen");
        let d = dialer(
            dir.path(),
            &format!(
                "cat '{}' >> '{}'\nexec sleep 30",
                mode.display(),
                seen.display()
            ),
        );
        d.daemon.set_persistent(true);
        let r = d.dial(&cancel_after(500)).map(|_| ());
        assert!(matches!(r, Err(DialError::Cancelled)), "{r:?}");
        wait_starts(dir.path(), 1);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !seen.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(std::fs::read_to_string(&seen).unwrap().trim(), "persistent");
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::metadata(&mode).unwrap().permissions().mode();
        assert_eq!(m & 0o777, 0o600);
        if let Some(pid) = d.daemon.pid() {
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
    }

    /// An older Desktop that still runs without a listening Daemon blocks the start (A10);
    /// once it is gone, the same Daemon setup starts its Daemon.
    #[test]
    fn blocker_refuses_the_start_until_it_clears() {
        let dir = tempfile::tempdir().unwrap();
        let d = dialer(dir.path(), "exec sleep 30");
        d.daemon.set_persistent(true);
        let older = Arc::new(AtomicBool::new(true));
        let o = older.clone();
        d.daemon.set_blocker(Arc::new(move || {
            o.load(Ordering::SeqCst).then(|| OLDER_DESKTOP.to_string())
        }));
        let r = d.dial(&CancelToken::new()).map(|_| ());
        assert!(
            matches!(&r, Err(e) if format!("{e:?}").contains("Close the other xshell window first")),
            "{r:?}"
        );
        assert!(d
            .daemon
            .start_error()
            .is_some_and(|e| e.starts_with("older-desktop:")));
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            starts(dir.path()).is_empty(),
            "started despite the older window"
        );
        older.store(false, Ordering::SeqCst);
        let r = d.dial(&cancel_after(500)).map(|_| ());
        assert!(matches!(r, Err(DialError::Cancelled)), "{r:?}");
        assert_eq!(
            wait_starts(dir.path(), 1),
            vec!["serve --interactive-env".to_string()]
        );
        if let Some(pid) = d.daemon.pid() {
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
    }

    /// Lesani/xshell#160: while the shared start gate is closed nothing is prepared or
    /// started, also by a Daemon object that replaced the first (a Retry); when it opens
    /// again, the next dial starts the Daemon.
    #[test]
    fn start_gate_refuses_starts_across_replacements_until_opened() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_bin(dir.path(), "exec sleep 30");
        let gate = StartGate::default();
        let new = |gate: &StartGate| {
            let home = dir.path().join("home");
            std::fs::create_dir_all(&home).unwrap();
            LocalDialer {
                daemon: Arc::new(
                    LocalDaemon::new_with_gate(
                        LocalDaemonConfig {
                            bin: bin.clone(),
                            env: vec![],
                            home,
                            socket: dir.path().join("s.sock"),
                            version: "1.5.0".into(),
                            build: None,
                        },
                        gate.clone(),
                    )
                    .unwrap(),
                ),
            }
        };
        let first = new(&gate);
        let prepared = Arc::new(AtomicBool::new(false));
        let p = prepared.clone();
        first.daemon.set_prepare(Arc::new(move || {
            p.store(true, Ordering::SeqCst);
            Ok(())
        }));
        gate.store(true, Ordering::SeqCst);
        let r = first.dial(&CancelToken::new()).map(|_| ());
        assert!(
            matches!(&r, Err(e) if format!("{e:?}").contains("xshell is quitting")),
            "{r:?}"
        );
        assert!(first.daemon.ensure_spawned().is_err());
        assert!(!prepared.load(Ordering::SeqCst));
        // The replacement a Retry installs obeys the same gate.
        let second = new(&gate);
        assert!(Arc::ptr_eq(&second.daemon.start_gate(), &gate));
        assert!(second.daemon.ensure_spawned().is_err());
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            starts(dir.path()).is_empty(),
            "started while the gate was closed"
        );
        gate.store(false, Ordering::SeqCst);
        let r = first.dial(&cancel_after(500)).map(|_| ());
        assert!(matches!(r, Err(DialError::Cancelled)), "{r:?}");
        assert!(prepared.load(Ordering::SeqCst));
        assert_eq!(wait_starts(dir.path(), 1).len(), 1);
        first.daemon.terminate(Duration::from_secs(5));
    }

    /// Lesani/xshell#160: a start already past its checks (its build probed) when the gate
    /// closes starts no process: the keeper checks the gate right before it starts one.
    #[test]
    fn keeper_rechecks_the_start_gate_right_before_it_starts() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon_with(dir.path(), fake_bin(dir.path(), "exec sleep 30"));
        d.start_gate().store(true, Ordering::SeqCst);
        let r = d.spawn_gui_bound();
        assert!(
            matches!(&r, Err(e) if e.to_string() == QUITTING),
            "{:?}",
            r.as_ref().map(|c| c.id())
        );
        std::thread::sleep(Duration::from_millis(100));
        assert!(starts(dir.path()).is_empty());
    }

    /// A10: an old Desktop's live GUI-bound Daemon is never used as the always-on Daemon.
    #[test]
    fn live_gui_bound_marker_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        set_mode(dir.path(), MODE_GUI_BOUND);
        let d = dialer(dir.path(), "exec sleep 30");
        d.daemon.set_persistent(true);
        let _l = UnixListener::bind(dir.path().join("s.sock")).unwrap();
        let r = d.dial(&CancelToken::new()).map(|_| ());
        assert!(
            matches!(&r, Err(e) if format!("{e:?}").contains("Close the other xshell window first")),
            "{r:?}"
        );
        assert!(d
            .daemon
            .start_error()
            .is_some_and(|e| e.starts_with("older-desktop:")));
        assert_eq!(
            read_local_mode(&local_mode_path(&dir.path().join("home"))),
            Some(MODE_GUI_BOUND)
        );
        assert!(starts(dir.path()).is_empty());
        // The GUI-bound mode (Windows) uses it as before.
        d.daemon.set_persistent(false);
        assert!(d.dial(&CancelToken::new()).is_ok());
        assert_eq!(d.daemon.start_error(), None);
    }

    /// A2 / P1-b: the Daemon's record is followed only while its owner lock is held; a
    /// record naming a live but unrelated PID is stale and removed.
    #[test]
    fn live_socket_follows_the_endpoint_record() {
        let dir = tempfile::tempdir().unwrap();
        let d = dialer(dir.path(), "exec sleep 30");
        let home = dir.path().join("home");
        assert_eq!(d.daemon.live_socket(), dir.path().join("s.sock"));
        let rec = local_endpoint_path(&home);
        std::fs::create_dir_all(rec.parent().unwrap()).unwrap();
        std::fs::write(
            &rec,
            format!("{}\n/other/daemon.sock\n", std::process::id()),
        )
        .unwrap();
        assert_eq!(
            read_local_endpoint(&rec),
            Some((std::process::id(), PathBuf::from("/other/daemon.sock")))
        );
        assert_eq!(d.daemon.live_socket(), dir.path().join("s.sock"));
        assert!(!rec.exists(), "a record without its owner is removed");
        // Owner lock held (another open file description): followed.
        let owner = std::fs::File::create(local_owner_path(&home)).unwrap();
        owner.lock().unwrap();
        std::fs::write(&rec, "999999999\n/other/daemon.sock\n").unwrap();
        assert_eq!(d.daemon.live_socket(), PathBuf::from("/other/daemon.sock"));
        assert!(lock_held(&local_owner_path(&home)));
        owner.unlock().unwrap();
        assert_eq!(d.daemon.live_socket(), dir.path().join("s.sock"));
    }
}

#[cfg(test)]
mod update_flags_tests {
    use super::gui_bound_update_flags;

    /// Slice 5: only the registered installation asks for owner updates; selected restart
    /// is never asked for any more.
    #[test]
    fn gui_bound_update_flags_follow_the_installation() {
        assert_eq!(gui_bound_update_flags(true), &["--owner-updates"]);
        assert!(gui_bound_update_flags(false).is_empty());
        assert!(!gui_bound_update_flags(true).contains(&"--supports-selected-restart"));
    }
}
