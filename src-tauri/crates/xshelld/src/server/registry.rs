//! The shared Daemon state: Terminals, connections, persistence, idle tracking and exit.

use super::orphans::{self, Cleanup};
use super::outbox::Outbox;
use super::terminal::{self, SessionHold, Terminal};
use super::transport::{self, Listener};
use super::{conn, role, Config, ConnId, ExitReason, Role, TestPoint};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_core::launch::LaunchSpec;
use xshell_core::terminal::state;
use xshell_core::HostCtx;
use xshell_protocol::msg::{encode_msg, ServerMsg, TerminalInfo};
use xshell_protocol::terminal_meta::{
    sanitize_restored_custom_title, validate_custom_title_record,
};

pub(crate) struct Daemon {
    pub cfg: Config,
    pub ctx: Arc<HostCtx>,
    pub reg: Mutex<Registry>,
    /// Set once by the first `exit`.
    pub exiting: AtomicBool,
    /// The accept loop stops when it sees this.
    pub stopping: AtomicBool,
    pub exit: Mutex<Option<ExitReason>>,
    pub exit_cv: Condvar,
    pub lock_file: Mutex<Option<fs::File>>,
    /// The home's owner lock (`daemon.owner`, Unix), released after the endpoint record.
    pub owner_file: Mutex<Option<fs::File>>,
    pub store_admission: Arc<super::ring::ownership::StoreAdmission>,
    #[cfg(any(unix, windows))]
    pub companion: Mutex<Option<xshell_core::local_ipc::Server>>,
    pub next_conn: AtomicU64,
    /// How agents report their Agent Status; `None` when they launch without hooks.
    pub hooks: Option<xshell_core::agent_status::AgentHooks>,
    /// The `BROWSER` helper script every Terminal gets (#129); `None`: none is set.
    pub browser: Option<std::path::PathBuf>,
    /// The next Terminal process's run number (see `Terminal::run`).
    pub next_run: AtomicU64,
    /// Hung-up process groups whose SIGKILL is still due, Terminal listed or not.
    pub escalations: Arc<orphans::Escalations>,
    /// This Host's Ring membership and Relay connection.
    pub ring: super::ring::Ring,
    /// Push notifications to the Ring's Mobiles.
    pub push: Arc<super::push::Push>,
    /// Reads agent Terminals' last lines.
    pub last_lines: super::last_line::LastLines,
    /// Reads agent Terminals' Permission Prompts off their screens.
    pub prompts: super::prompts::Prompts,
    /// The state file's writes: the version of the snapshot last put in place. Taken after
    /// `Registry` (every save under it), or alone (a prompt-id floor), and nothing under it.
    pub saves: Mutex<SaveStatus>,
    /// Snapshot versions, drawn under the registry lock: a higher one holds newer state.
    pub snap_seq: AtomicU64,
    /// Streams agent Terminals' conversations to subscribed connections.
    pub session_streams: super::session_stream::SessionStreams,
    /// The dropped files replies hold, kept out of the sweep.
    pub drops: Arc<super::drops::Drops>,
    /// A build being received over a link (`daemon.stage-*`, S4).
    pub staging: super::staging::Staging,
    /// Terminal records the last restore could not start again (an update trial fails on
    /// any, S4 C1).
    pub restore_failures: std::sync::atomic::AtomicUsize,
    /// The Desktop installed beside this Daemon (slice 4).
    pub desktop: super::desktop::DesktopState,
    /// The update its owning Windows Desktop carries out (slice 5, `--owner-updates`).
    pub owner_updates: super::owner_update::OwnerUpdates,
}

/// Installed snapshots suppress older prepared writes, but only a confirmed durable
/// supersession may confirm a waiting prompt floor. Access only under `Daemon.saves`.
#[derive(Default)]
pub(crate) struct SaveStatus {
    version: u64,
    durable: bool,
}

/// A registered connection: its outbox and the role that decides what it is told.
pub(crate) struct Peer {
    pub ob: Arc<Outbox>,
    pub role: Role,
    /// Its hello lists `term.open-url`: it opens the links its Terminals' programs open.
    pub open_url: bool,
    /// Its hello lists `daemon.update-machine`: it is told `daemon.desktop` (slice 4).
    pub machine: bool,
    /// The AppImage this connection registered (`daemon.desktop-register`); at most one
    /// connection holds a path. Only it is told `desktop.restart`.
    pub desktop_path: Option<std::path::PathBuf>,
    /// The connection of the Desktop that started this Daemon (slice 5, `--owner-updates`):
    /// a Desktop connection from process `GuiBound::parent_pid` whose hello lists
    /// `daemon.update-machine`. Only it is told `desktop.update*`; the newest one wins.
    pub owner: bool,
}

#[derive(Default)]
pub(crate) struct Registry {
    pub terminals: BTreeMap<Uuid, Arc<Terminal>>,
    pub conns: HashMap<ConnId, Peer>,
    /// `Some` iff there are no Terminals and no connections.
    pub idle_since: Option<Instant>,
    /// Upgrading or shutting down: no persistence, no `term.open`, no list changes.
    pub frozen: bool,
    /// Shutting down: no new connections are registered.
    pub closed: bool,
    /// How many stops or updates are resolving the waiting session reports
    /// (`session_link::settle_all`): while any is, new reports are refused.
    pub links_closed: u32,
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Output a connection dropped from its queue for one Terminal: the Terminal, and the
/// connection's outbox when it is a Mobile's (whose recovery differs; see
/// [`Terminal::recover_mobile_overflow`]).
pub(crate) type Overflow = (Uuid, Option<Arc<Outbox>>);

/// The Terminals `ob` dropped output of, as [`Overflow`]s.
pub(crate) fn overflowed(ob: &Arc<Outbox>, ids: Vec<Uuid>) -> impl Iterator<Item = Overflow> {
    let mobile = ob.is_mobile().then(|| ob.clone());
    ids.into_iter().map(move |id| (id, mobile.clone()))
}

/// Encode a server message. Never panics: a message that does not fit in a frame is logged
/// and dropped (the list budget keeps `terminals` far below the limit).
pub(crate) fn frame(msg: &ServerMsg) -> Option<Arc<[u8]>> {
    match encode_msg(msg, None) {
        Ok(f) => Some(Arc::from(f)),
        Err(e) => {
            crate::log!("ERROR", "cannot encode a server message: {e}");
            None
        }
    }
}

impl Daemon {
    /// Run the test hook at `point`; `false` when there is none.
    pub fn test_point(&self, terminal: Uuid, point: TestPoint) -> bool {
        self.cfg
            .test_hook
            .as_ref()
            .is_some_and(|h| (h.0)(terminal, point))
    }

    /// Whether `t` is the Terminal listed under its UUID. A Relaunch lists a new one under the
    /// same UUID, and a replacement that failed to start is never listed.
    pub fn is_current(&self, reg: &Registry, t: &Arc<Terminal>) -> bool {
        reg.terminals.get(&t.id).is_some_and(|c| Arc::ptr_eq(c, t))
    }

    /// The listed Terminal that holds `agent`'s session `sid` (capability
    /// `term.open-existing`), with how it holds it: a live one (also one in the middle of a
    /// Relaunch) first, then one being closed, then an unresolved restored one. Among several
    /// (older duplicates, a relinked Terminal) the oldest wins, then the lowest UUID. A
    /// Terminal whose process ended holds nothing. Call with `reg` locked, so an open that
    /// finds no holder starts its Terminal before any other open looks.
    pub fn session_owner(
        &self,
        reg: &Registry,
        agent: &str,
        sid: &str,
        cwd: &str,
    ) -> Option<(Arc<Terminal>, SessionHold)> {
        let rank = |h: SessionHold| match h {
            SessionHold::Live => 0,
            SessionHold::Closing => 1,
            SessionHold::Unresolved => 2,
            SessionHold::Ended => 3,
        };
        reg.terminals
            .values()
            .filter(|t| t.runs_session(agent, sid, cwd))
            .map(|t| (t.clone(), t.session_hold()))
            .filter(|(_, h)| *h != SessionHold::Ended)
            .min_by_key(|(t, h)| (rank(*h), t.created_at_ms(), t.id))
    }

    pub fn list(&self, reg: &Registry) -> Vec<TerminalInfo> {
        reg.terminals
            .values()
            .map(|t| {
                let mut info = t.info();
                if !super::conn::offered(&self.cfg, xshell_protocol::cap::TERM_COMPLETION_ATTENTION)
                {
                    info.completion_attention = None;
                }
                info
            })
            .collect()
    }

    /// The `terminals` frame for a connection of `role`: the Terminals it [`sees`](role::sees).
    pub fn terminals_frame(&self, reg: &Registry, role: Role) -> Option<Arc<[u8]>> {
        let mut list = self.list(reg);
        list.retain(|i| role::sees(role, &i.spec));
        frame(&ServerMsg::Terminals { list })
    }

    /// Send every connection the current `terminals` list for its role. Both lists come from
    /// one snapshot, each is encoded once, and only for a role that is connected.
    pub fn broadcast_terminals(&self, reg: &Registry) {
        let (desk, mob) = reg.conns.values().fold((false, false), |(d, m), p| {
            (d || p.role == Role::Desktop, m || p.role == Role::Mobile)
        });
        if !desk && !mob {
            return;
        }
        let list = self.list(reg);
        // Only the entries a Mobile sees are copied, and only when a Mobile is connected.
        let mobile = mob
            .then(|| {
                let list = list
                    .iter()
                    .filter(|i| role::sees(Role::Mobile, &i.spec))
                    .cloned()
                    .collect();
                frame(&ServerMsg::Terminals { list })
            })
            .flatten();
        let full = desk
            .then(|| frame(&ServerMsg::Terminals { list }))
            .flatten();
        for p in reg.conns.values() {
            let f = match p.role {
                Role::Desktop => &full,
                Role::Mobile => &mobile,
            };
            if let Some(f) = f {
                p.ob.push_terminals(f.clone());
            }
        }
    }

    /// Refuse a Terminal entry (new, or `id` updated) that would make one entry or the whole
    /// `terminals` list exceed its budget. Checked before anything is changed.
    pub fn check_budget(
        &self,
        reg: &Registry,
        id: Uuid,
        spec: &LaunchSpec,
        meta: &Map<String, Value>,
    ) -> Result<(), String> {
        let n = terminal::entry_bytes(spec, meta);
        if n > self.cfg.max_terminal_bytes {
            return Err(format!(
                "terminal metadata too large ({n} bytes, max {})",
                self.cfg.max_terminal_bytes
            ));
        }
        let others: usize = reg
            .terminals
            .values()
            .filter(|t| t.id != id)
            .map(|t| t.entry_bytes())
            .sum();
        if others + n > self.cfg.max_list_bytes {
            return Err(format!(
                "terminal list too large ({} bytes, max {})",
                others + n,
                self.cfg.max_list_bytes
            ));
        }
        Ok(())
    }

    /// Make `spec` and `meta` `t`'s record, as a `term.update` and the Daemon's own Codex
    /// link do: checked against the list budget first (refused: nothing changes), then
    /// stored, persisted and published. A changed session drops the previous session's last
    /// line, reads the new one's and resets its session streams.
    pub fn apply_record(
        &self,
        reg: &Registry,
        t: &Terminal,
        spec: LaunchSpec,
        meta: Map<String, Value>,
    ) -> Result<(), String> {
        self.apply_record_update(reg, t, spec, meta, false)
    }

    pub fn apply_record_update(
        &self,
        reg: &Registry,
        t: &Terminal,
        spec: LaunchSpec,
        meta: Map<String, Value>,
        custom_title_touched: bool,
    ) -> Result<(), String> {
        validate_custom_title_record(&meta).map_err(|e| e.to_string())?;
        self.check_budget(reg, t.id, &spec, &meta)?;
        let durable = custom_title_touched || t.custom_title_changed(&meta);
        let mut uncertain = None;
        if durable {
            if !conn::offered(&self.cfg, xshell_protocol::cap::TERM_CUSTOM_TITLE) {
                return Err(
                    "this Daemon does not support custom Tab names; update it first".into(),
                );
            }
            if reg.frozen {
                return Err("xshelld is upgrading or shutting down".into());
            }
            let version = self.snap_seq.fetch_add(1, Ordering::SeqCst) + 1;
            let list: Vec<_> = reg
                .terminals
                .values()
                .map(|entry| {
                    if entry.id == t.id {
                        entry.persisted_with_record(&spec, &meta)
                    } else {
                        entry.persisted()
                    }
                })
                .collect();
            let mut last = self.saves.lock().unwrap();
            let prepared = state::prepare(&self.cfg.paths.state, &list, "tmp")
                .map_err(|e| self.save_failed(e))?;
            let result = prepared.commit_staged_with_sync_hook(|| {
                if self.test_point(t.id, TestPoint::CustomTitleDirectorySync) {
                    Err(std::io::Error::other(
                        "injected custom-title directory sync failure",
                    ))
                } else {
                    Ok(())
                }
            });
            match result {
                Ok(()) => {
                    last.version = version;
                    last.durable = true;
                }
                Err(e) if e.installed => {
                    last.version = version;
                    last.durable = false;
                    uncertain = Some(format!(
                        "{} {}",
                        xshell_protocol::CUSTOM_TITLE_NOT_DURABLE,
                        self.save_failed(e.error)
                    ));
                }
                Err(e) => return Err(self.save_failed(e.error)),
            }
            // Never take a Terminal lock, relink or broadcast under saves.
            drop(last);
        }
        let relinked = spec.session_id != t.spec().session_id;
        t.set_record(spec, meta);
        if relinked {
            t.set_last_line(None);
            self.last_lines.request(t.id);
            self.session_streams.wake(t.id);
        }
        if !durable {
            self.persist(reg);
        }
        self.broadcast_terminals(reg);
        match uncertain {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Send `f`, a message about `terminal` (running `spec`), to every connection that
    /// [`sees`](role::sees) that Terminal: a barrier its output never crosses
    /// ([`Outbox::push_about`]).
    pub fn broadcast_about(&self, reg: &Registry, terminal: Uuid, spec: &LaunchSpec, f: Arc<[u8]>) {
        for p in reg.conns.values() {
            if role::sees(p.role, spec) {
                p.ob.push_about(terminal, f.clone());
            }
        }
    }

    pub fn persist(&self, reg: &Registry) {
        let _ = self.try_persist(reg);
    }

    /// [`Daemon::persist`], reporting a failed write (already logged). Frozen: nothing is
    /// written, and that is not a failure.
    pub fn try_persist(&self, reg: &Registry) -> Result<(), String> {
        if reg.frozen {
            return Ok(());
        }
        let (version, list) = self.snapshot(reg);
        let mut last = self.saves.lock().unwrap();
        let prepared =
            state::prepare(&self.cfg.paths.state, &list, "tmp").map_err(|e| self.save_failed(e))?;
        self.commit_snapshot(&mut last, version, prepared)
    }

    /// What the state file would hold now, and the snapshot's version.
    pub fn snapshot(&self, reg: &Registry) -> (u64, Vec<state::PersistedTerminal>) {
        let version = self.snap_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let list = reg.terminals.values().map(|t| t.persisted()).collect();
        (version, list)
    }

    /// Save a snapshot taken for `terminal`'s new prompt-id floor, with no registry lock held:
    /// written and synced aside, then put in place only if no newer snapshot is there already
    /// (a newer one holds the floor too: a floor waiting to be saved is in every snapshot).
    pub fn save_snapshot(
        &self,
        terminal: Uuid,
        (version, list): (u64, Vec<state::PersistedTerminal>),
    ) -> Result<(), String> {
        self.test_point(terminal, TestPoint::PromptPersist);
        let tag = format!("{version}.tmp");
        let prepared =
            state::prepare(&self.cfg.paths.state, &list, &tag).map_err(|e| self.save_failed(e))?;
        let mut last = self.saves.lock().unwrap();
        if version <= last.version {
            prepared.discard();
            return if last.durable {
                Ok(())
            } else {
                Err("superseding terminal snapshot is not confirmed durable".into())
            };
        }
        self.commit_snapshot(&mut last, version, prepared)
    }

    /// All saves record installation even on a post-rename failure, so no older prompt
    /// snapshot can overwrite it or falsely confirm its pending floor.
    fn commit_snapshot(
        &self,
        last: &mut SaveStatus,
        version: u64,
        prepared: state::Prepared,
    ) -> Result<(), String> {
        let r = prepared.commit_staged_with_sync_hook(|| {
            if self.test_point(Uuid::nil(), TestPoint::StateDirectorySync) {
                Err(std::io::Error::other(
                    "injected state directory sync failure",
                ))
            } else {
                Ok(())
            }
        });
        match r {
            Ok(()) => {
                last.version = version;
                last.durable = true;
                Ok(())
            }
            Err(e) => {
                if e.installed {
                    last.version = version;
                    last.durable = false;
                }
                Err(self.save_failed(e.error))
            }
        }
    }

    fn save_failed(&self, e: std::io::Error) -> String {
        crate::log!(
            "ERROR",
            "cannot save {}: {e}",
            self.cfg.paths.state.display()
        );
        format!("cannot save the terminal list: {e}")
    }

    pub fn touch_idle(&self, reg: &mut Registry) {
        if reg.terminals.is_empty() && reg.conns.is_empty() {
            reg.idle_since.get_or_insert_with(Instant::now);
        } else {
            reg.idle_since = None;
        }
    }

    /// Recover Terminals whose queued output a connection just dropped: nudge them to
    /// redraw (rate-limited), or for a Mobile see [`Terminal::recover_mobile_overflow`].
    pub fn nudge_overflowed(&self, ids: Vec<Overflow>) {
        if ids.is_empty() {
            return;
        }
        let ts: Vec<(Arc<Terminal>, Option<Arc<Outbox>>)> = {
            let reg = self.reg.lock().unwrap();
            ids.into_iter()
                .filter_map(|(id, mobile)| Some((reg.terminals.get(&id)?.clone(), mobile)))
                .collect()
        };
        for (t, mobile) in ts {
            match mobile {
                None => t.overflow_nudge(self.cfg.nudge_delay),
                Some(ob) => t.recover_mobile_overflow(&ob, self.cfg.nudge_delay),
            }
        }
    }

    /// Whether [`Config::abort`] fired.
    fn aborted(&self) -> bool {
        self.cfg.abort.as_ref().is_some_and(|a| a.is_set())
    }

    /// Relaunch every persisted Terminal under its UUID, ending leftovers of the previous
    /// run first. A Terminal that fails to start is dropped. `false`: [`Config::abort`]
    /// fired, so restore stopped early and saved nothing (the state file keeps every
    /// Terminal for the next start).
    pub fn restore(self: &Arc<Self>) -> bool {
        let loaded = match state::load(&self.cfg.paths.state) {
            Ok(l) => l,
            Err(e) => {
                crate::log!(
                    "ERROR",
                    "cannot read {}: {e}",
                    self.cfg.paths.state.display()
                );
                if self.cfg.strict_restore {
                    self.restore_failures.fetch_add(1, Ordering::SeqCst);
                }
                state::Loaded::default()
            }
        };
        if let Some(p) = &loaded.moved_aside {
            crate::log!("WARN", "corrupt state file moved to {}", p.display());
            if self.cfg.strict_restore {
                self.restore_failures.fetch_add(1, Ordering::SeqCst);
            }
        }
        let mut reg = self.reg.lock().unwrap();
        let had = loaded.terminals.len();
        for mut p in loaded.terminals {
            if sanitize_restored_custom_title(&mut p.meta) {
                crate::log!("WARN", "sanitized restored customTitle for {}", p.terminal);
            }
            self.test_point(p.terminal, TestPoint::Restore);
            if self.aborted() {
                // Under the lock: no exit of a Terminal restored so far saves a shorter list.
                reg.frozen = true;
                return false;
            }
            // No budget check here: budgets bound new mutations, and a record saved under an
            // earlier limit is never dropped for its size.
            if let Some(leader) = &p.leader {
                let cleanup = self.cfg.cleanup_override.unwrap_or(orphans::end_leftovers)(
                    leader,
                    self.cfg.kill_grace,
                );
                if cleanup == Cleanup::Unresolved {
                    crate::log!(
                        "WARN",
                        "not relaunching {}: leftovers of its previous run may still be running; \
                         listed as exited ({})",
                        p.terminal,
                        terminal::UNRESOLVED_EXIT
                    );
                    let t = terminal::unresolved(self, p);
                    reg.terminals.insert(t.id, t);
                    self.restore_failures.fetch_add(1, Ordering::SeqCst);
                    continue;
                }
            }
            let floor = p.prompt_id_floor.unwrap_or(0);
            if self.cfg.test_fail_restore && self.restore_failures.load(Ordering::SeqCst) == 0 {
                crate::log!(
                    "WARN",
                    "dropping {}: test hook fails its restore",
                    p.terminal
                );
                self.restore_failures.fetch_add(1, Ordering::SeqCst);
                continue;
            }
            match terminal::spawn(
                self,
                p.terminal,
                p.spec,
                p.meta,
                p.cols,
                p.rows,
                p.created_at_ms,
            ) {
                Ok(t) => {
                    // Prompt ids continue above the previous run's, whatever the clock says.
                    t.restore_prompt_floor(floor);
                    reg.terminals.insert(t.id, t);
                }
                Err(e) => {
                    self.restore_failures.fetch_add(1, Ordering::SeqCst);
                    crate::log!("WARN", "dropping {}: relaunch failed: {e}", p.terminal)
                }
            }
        }
        if self.aborted() {
            reg.frozen = true;
            return false;
        }
        for t in reg.terminals.values() {
            self.last_lines.request(t.id);
        }
        warn_restored_duplicates(&reg);
        if had > 0 || self.cfg.paths.state.exists() {
            self.persist(&reg);
        }
        self.touch_idle(&mut reg);
        true
    }

    pub fn accept_loop(self: Arc<Self>, listener: Listener) {
        loop {
            let s = transport::accept(&listener);
            if self.stopping.load(Ordering::SeqCst) {
                break;
            }
            match s {
                Ok(sock) => {
                    let id = self.next_conn.fetch_add(1, Ordering::SeqCst);
                    let d = self.clone();
                    // The socket carries Desktops only: local ones and `xshelld connect`
                    // (bridged, amendment 14), told apart by the process at the other end.
                    let ingress = if super::peer::bridged(&sock) {
                        conn::Ingress::Bridged
                    } else {
                        conn::Ingress::LocalOrSsh
                    };
                    let r = std::thread::Builder::new()
                        .name(format!("conn-{id}-r"))
                        .spawn(move || conn::handle(d, sock, id, Role::Desktop, None, ingress));
                    if let Err(e) = r {
                        crate::log!("ERROR", "cannot start connection thread: {e}");
                    }
                }
                Err(e) => {
                    crate::log!("WARN", "accept failed: {e}");
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }

    pub fn supervise(self: Arc<Self>) {
        // A GUI-bound Daemon lives exactly as long as the app; any other is always on
        // (ADR-0017) unless a test set an idle timeout.
        let Some(idle_timeout) = self
            .cfg
            .idle_timeout
            .filter(|_| self.cfg.gui_bound.is_none())
        else {
            return;
        };
        let tick = (idle_timeout / 4).min(Duration::from_secs(1));
        loop {
            std::thread::sleep(tick);
            if self.exiting.load(Ordering::SeqCst) {
                return;
            }
            let idle = {
                let reg = self.reg.lock().unwrap();
                reg.idle_since.is_some_and(|t| t.elapsed() >= idle_timeout)
            };
            if idle {
                crate::log!("INFO", "idle for {idle_timeout:?}; exiting");
                self.exit(ExitReason::Idle);
                return;
            }
        }
    }

    /// Sweep the drop directory of files older than `Config::drop_max_age`, and idle uploads
    /// with their part files, every `Config::drop_sweep` until the Daemon has exited, whether
    /// or not anything is dropped.
    pub fn sweep_drops(self: Arc<Self>) {
        let mut g = self.exit.lock().unwrap();
        loop {
            // Checked before every wait: the exit's notice may have come while sweeping.
            let due = Instant::now() + self.cfg.drop_sweep;
            while g.is_none() && !self.exiting.load(Ordering::SeqCst) && Instant::now() < due {
                g = self
                    .exit_cv
                    .wait_timeout(g, due.saturating_duration_since(Instant::now()))
                    .unwrap()
                    .0;
            }
            if g.is_some() || self.exiting.load(Ordering::SeqCst) {
                return;
            }
            drop(g);
            self.drops.sweep(
                &self.ctx,
                self.cfg.drop_max_age,
                std::time::SystemTime::now(),
            );
            xshell_core::transfer::sweep_idle(Instant::now());
            g = self.exit.lock().unwrap();
        }
    }

    /// End every Terminal, close every connection, release the socket and the lock.
    /// Idempotent; only the first caller does the work.
    pub fn exit(self: &Arc<Self>, reason: ExitReason) {
        if !self.store_admission.close(&self.exiting) {
            return;
        }
        // No registry/Ring/handler lock is held while cancellation drains workers. The
        // endpoint and all admitted requests end before the elected owner can transfer.
        #[cfg(any(unix, windows))]
        {
            let endpoint = { self.companion.lock().unwrap().take() };
            if let Some(mut endpoint) = endpoint {
                endpoint.shutdown();
            }
        }
        // Before the last save: a session an agent reported and the Daemon has not linked
        // yet (an update froze the registry already: then its own path did this).
        let _settled = super::session_link::settle_all(self);
        self.push.stop();
        self.last_lines.stop();
        self.prompts.stop();
        self.session_streams.stop();
        // An upgrade exits right after answering the request that started it: let queued
        // answers reach the transports first (bounded), so the goodbye (which closes the
        // Relay sessions) does not overtake them.
        if matches!(reason, ExitReason::Upgrade) {
            let obs: Vec<Arc<Outbox>> = {
                let reg = self.reg.lock().unwrap();
                reg.conns.values().map(|p| p.ob.clone()).collect()
            };
            let until = Instant::now() + Duration::from_secs(1);
            while Instant::now() < until && obs.iter().any(|o| o.queued_bytes() > 0) {
                std::thread::sleep(Duration::from_millis(10));
            }
            // The writer took the last frame; give it and a Relay session a moment.
            std::thread::sleep(Duration::from_millis(100));
        }
        // The goodbye runs alongside ending the Terminals and is over before the lock is
        // released, so an upgraded successor connects only after it.
        let me = self.clone();
        let bye = std::thread::Builder::new()
            .name("ring-bye".into())
            .spawn(move || me.ring.stop(reason.bye_reason()));
        let bye = match bye {
            Ok(h) => Some(h),
            Err(_) => {
                self.ring.stop(reason.bye_reason());
                None
            }
        };
        let terms: Vec<Arc<Terminal>> = {
            let mut reg = self.reg.lock().unwrap();
            reg.frozen = true;
            reg.terminals.values().cloned().collect()
        };
        let hung_up = Instant::now();
        for t in &terms {
            t.kill(self.cfg.kill_grace);
        }
        let deadline = hung_up + self.cfg.kill_grace * 2 + Duration::from_secs(2);
        for t in &terms {
            if !t.wait_exited(deadline) {
                crate::log!("WARN", "terminal {} did not end in time", t.id);
            }
        }
        // A Terminal's exit is its leader's; a process of its group that ignores the hangup
        // must still get its SIGKILL before this process, and the kill timers, are gone.
        // That includes Terminals closed earlier, which left the list already.
        self.escalations.drain(deadline);

        self.stopping.store(true, Ordering::SeqCst);
        // Wake the accept loop.
        transport::wake(&self.cfg.paths.socket);
        let conns: Vec<Arc<Outbox>> = {
            let mut reg = self.reg.lock().unwrap();
            reg.closed = true;
            reg.conns.values().map(|p| p.ob.clone()).collect()
        };
        for ob in &conns {
            ob.close();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        for ob in &conns {
            ob.wait_done(deadline);
        }
        // No connection is left to finish an upload; its part files go now.
        xshell_core::transfer::abort_all();
        let _ = transport::remove_endpoint(&self.cfg.paths.socket);
        let _ = fs::remove_file(&self.cfg.paths.pid);
        #[cfg(unix)]
        crate::paths::remove_endpoint_of(&self.cfg.paths.endpoint, std::process::id());
        if let Some(o) = self.owner_file.lock().unwrap().take() {
            let _ = o.unlock();
        }
        if let Some(h) = bye {
            let _ = h.join();
        }
        // The Relay connection is gone, so pushes in flight end at once; none writes once
        // the lock is released.
        self.push.shutdown(Instant::now() + Duration::from_secs(5));
        // Released last: a successor may start as soon as this is gone.
        // Unlocked explicitly: a child forked meanwhile may still share the file.
        if let Some(l) = self.lock_file.lock().unwrap().take() {
            let _ = l.unlock();
        }
        self.store_admission.release();
        *self.exit.lock().unwrap() = Some(reason);
        self.exit_cv.notify_all();
    }
}

/// Log every agent session more than one restored Terminal resumes (a state file written
/// before capability `term.open-existing`, or a relinked Terminal). All of them are kept: a
/// Terminal is never ended silently; `term.open` resumes the oldest.
fn warn_restored_duplicates(reg: &Registry) {
    let mut seen: BTreeMap<(String, String, String), Vec<Uuid>> = BTreeMap::new();
    for t in reg.terminals.values() {
        let spec = t.spec();
        if let Some((a, s)) = spec.agent_session() {
            let project = if a == "pi" {
                xshell_core::pi::project_key(&spec.cwd)
            } else {
                String::new()
            };
            seen.entry((a.to_string(), s.to_string(), project))
                .or_default()
                .push(t.id);
        }
    }
    for ((agent, sid, project), ids) in seen.into_iter().filter(|(_, ids)| ids.len() > 1) {
        let scope = if project.is_empty() {
            String::new()
        } else {
            format!(" in {project}")
        };
        crate::log!(
            "WARN",
            "{} restored terminals resume {agent} session {sid}{scope}: {ids:?}; all are kept",
            ids.len()
        );
    }
}
