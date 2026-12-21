//! The shared Daemon state: Terminals, connections, persistence, idle tracking and exit.

use super::orphans::{self, Cleanup};
use super::outbox::Outbox;
use super::session_settings::SessionSettings;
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
    /// The agent surface (ADR-0023): its limits, sent messages and waits.
    pub agent_ops: super::rights_ops::AgentOps,
    /// This Host's links to other Hosts' Daemons (ADR-0023 Peers): one per Host.
    pub peers: Arc<super::peer_dial::Peers>,
    /// The workers serving Peer connections, counted per Host and in all.
    pub peer_budget: super::peer_serve::Budget,
    /// Which user messages the Daemon typed for an agent (ADR-0023, M5).
    pub attribution: super::attribution::Attribution,
    /// The `terminals` list every connected Mobile was sent last (under the registry
    /// lock); `None` while none is connected. An edit a Mobile cannot see (a hidden
    /// Terminal's rights) sends it nothing.
    pub mobile_list: Mutex<Option<Arc<[u8]>>>,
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
    /// Where launched agents find the xshell MCP server (slice 4); `None` without an event
    /// executable.
    pub surface: Option<xshell_core::AgentSurface>,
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
    /// The platform's part of a Terminal's readiness for a Chat View reply.
    pub reply_gate: Box<dyn super::reply_gate::ReplyGate>,
    /// The Chat View replies waiting for their Terminals, and their worker.
    pub replies: super::replies::Replies,
    /// The Daemon's reply write fence, `true` while the registry is frozen for an update or
    /// a stop: no reply writes a byte (`Terminal::write_if_ready`) until a thaw clears it. A
    /// reply write holds it shared from its checks through its syscall; it is set holding
    /// it exclusive ([`Daemon::fence_replies`]).
    pub reply_fence: std::sync::RwLock<bool>,
    /// Bumped by every change of `reply_fence` (a freeze, a thaw): the reply queue's idle
    /// clock restarts, also when both came and went between two of its looks.
    pub reply_pauses: std::sync::atomic::AtomicU64,
    /// Each Terminal UUID's reply watch count ([`super::terminal::WatchHold`]), shared by
    /// all its runs while any of them or a hold keeps it.
    pub reply_watches: Mutex<HashMap<Uuid, std::sync::Weak<std::sync::atomic::AtomicUsize>>>,
    /// A build being received over a link (`daemon.stage-*`, S4).
    pub staging: super::staging::Staging,
    /// Terminal records the last restore could not start again (an update trial fails on
    /// any, S4 C1).
    pub restore_failures: std::sync::atomic::AtomicUsize,
    /// The Desktop installed beside this Daemon (slice 4).
    pub desktop: super::desktop::DesktopState,
    /// The update its owning Windows Desktop carries out (slice 5, `--owner-updates`).
    pub owner_updates: super::owner_update::OwnerUpdates,
    /// The settings of agent sessions (Startup Parameters, #141). Taken only under the
    /// registry lock, never while `saves` is held; changed only together with the save that
    /// holds the change ([`Daemon::commit_staged`]).
    pub session_settings: Mutex<SessionSettings>,
}

/// Why a staged save did not take.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SaveError {
    /// Nothing was installed: the state file and the Daemon are as before.
    NotSaved(String),
    /// The snapshot was put in place but could not be confirmed durable; the Daemon took the
    /// change (it matches the state file).
    Uncertain(String),
}

impl From<SaveError> for String {
    fn from(e: SaveError) -> String {
        match e {
            SaveError::NotSaved(e) => e,
            // A custom title's own form is the client's contract.
            SaveError::Uncertain(e) if e.starts_with(xshell_protocol::CUSTOM_TITLE_NOT_DURABLE) => {
                e
            }
            SaveError::Uncertain(e) => format!("saved, but not confirmed durable: {e}"),
        }
    }
}

/// A snapshot of the state file: its version, the Terminal records and the session settings.
pub(crate) type Snapshot = (
    u64,
    Vec<state::PersistedTerminal>,
    Vec<state::PersistedSessionSettings>,
);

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
    /// Slice 6: this machine's own Desktop on the local socket, whose hello lists
    /// `ring.admin`: it may be asked to carry out an agent's Ring operation
    /// ([`super::ring_admin::eligible`]).
    pub ring_admin: bool,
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
    /// Rights across Hosts kept outside the Terminal records (slice 5): Control of other
    /// Hosts' Terminals as this Host knows it, and cleanup owed to other Hosts.
    pub peer: super::peer_rights::PeerState,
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
    let recovery = (cfg!(feature = "ghostty-vt") || ob.is_mobile()).then(|| ob.clone());
    ids.into_iter().map(move |id| (id, recovery.clone()))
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
        self.session_owner_except(reg, agent, sid, cwd, None)
    }

    /// [`Daemon::session_owner`] among the Terminals other than `except`: the one ownership
    /// check every record move uses (open, Relaunch, a `term.update` relink, a session link).
    pub fn session_owner_except(
        &self,
        reg: &Registry,
        agent: &str,
        sid: &str,
        cwd: &str,
        except: Option<Uuid>,
    ) -> Option<(Arc<Terminal>, SessionHold)> {
        let rank = |h: SessionHold| match h {
            SessionHold::Live => 0,
            SessionHold::Closing => 1,
            SessionHold::Unresolved => 2,
            SessionHold::Ended => 3,
        };
        reg.terminals
            .values()
            .filter(|t| Some(t.id) != except && t.runs_session(agent, sid, cwd))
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
        if role == Role::Mobile {
            let shown = super::rights_mobile::Shown::of(reg);
            list.iter_mut().for_each(|i| shown.info(i));
            let f = frame(&ServerMsg::Terminals { list });
            *self.mobile_list.lock().unwrap() = f.clone();
            return f;
        }
        frame(&ServerMsg::Terminals { list })
    }

    /// Send every connection the current `terminals` list for its role. Both lists come from
    /// one snapshot, each is encoded once, and only for a role that is connected.
    pub fn broadcast_terminals(&self, reg: &Registry) {
        // A wait of the agent surface looks again.
        self.agent_ops.waits.notify();
        let (desk, mob) = reg.conns.values().fold((false, false), |(d, m), p| {
            (d || p.role == Role::Desktop, m || p.role == Role::Mobile)
        });
        if !mob {
            *self.mobile_list.lock().unwrap() = None;
        }
        if !desk && !mob {
            return;
        }
        let list = self.list(reg);
        // Only the entries a Mobile sees are copied, and only when a Mobile is connected.
        let mobile = mob
            .then(|| {
                let shown = super::rights_mobile::Shown::of(reg);
                let list = list
                    .iter()
                    .filter(|i| role::sees(Role::Mobile, &i.spec))
                    .map(|i| {
                        let mut i = i.clone();
                        shown.info(&mut i);
                        i
                    })
                    .collect();
                frame(&ServerMsg::Terminals { list })
            })
            .flatten()
            // The same list as the one every Mobile has: nothing to send.
            .filter(|f| {
                let mut last = self.mobile_list.lock().unwrap();
                if last.as_deref() == Some(&f[..]) {
                    return false;
                }
                *last = Some(f.clone());
                true
            });
        let full = desk
            .then(|| frame(&ServerMsg::Terminals { list }))
            .flatten();
        for p in reg.conns.values() {
            let f = match p.role {
                Role::Desktop => &full,
                Role::Mobile => &mobile,
                // Never registered; and a Peer is told about no Terminal.
                Role::Peer => continue,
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
        // Its own rights count too (ADR-0023, review F11): they are listed with it.
        let n = terminal::entry_bytes(spec, meta)
            + reg
                .terminals
                .get(&id)
                .map_or(0, |t| super::rights::rights_bytes(&t.rights()));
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

    /// Make `spec` and `meta` `t`'s record, as a `term.update` and the Daemon's own session
    /// link do: checked against the list budget first (refused: nothing changes), then saved
    /// as one staged snapshot with the session settings it implies (a new session gets the
    /// Terminal's settings, P-7), and only then installed and published. A save that fails
    /// before it is put in place changes nothing ([`SaveError::NotSaved`]); one put in place
    /// but not confirmed durable is installed and reported ([`SaveError::Uncertain`]). A
    /// changed session drops the previous session's last line, reads the new one's and
    /// resets its session streams.
    pub fn apply_record(
        &self,
        reg: &Registry,
        t: &Terminal,
        spec: LaunchSpec,
        meta: Map<String, Value>,
    ) -> Result<(), SaveError> {
        self.apply_record_update(reg, t, spec, meta, false)
    }

    pub fn apply_record_update(
        &self,
        reg: &Registry,
        t: &Terminal,
        spec: LaunchSpec,
        meta: Map<String, Value>,
        custom_title_touched: bool,
    ) -> Result<(), SaveError> {
        let refuse = |e: String| SaveError::NotSaved(e);
        validate_custom_title_record(&meta).map_err(|e| refuse(e.to_string()))?;
        self.check_budget(reg, t.id, &spec, &meta).map_err(refuse)?;
        let title = custom_title_touched || t.custom_title_changed(&meta);
        if title && !conn::offered(&self.cfg, xshell_protocol::cap::TERM_CUSTOM_TITLE) {
            return Err(refuse(
                "this Daemon does not support custom Tab names; update it first".into(),
            ));
        }
        let relinked = spec.session_id != t.spec().session_id;
        // A move to a session another Terminal holds is refused: never two agents on one
        // session, whoever names it (a Desktop's `term.update`, an agent's report).
        if relinked {
            if let Some((agent, sid)) = spec.agent_session() {
                if self
                    .session_owner_except(reg, agent, sid, &spec.cwd, Some(t.id))
                    .is_some()
                {
                    return Err(refuse(xshell_protocol::msg::SESSION_OPEN.to_string()));
                }
            }
        }
        let mut staged = self.stage_settings();
        if relinked {
            staged.remember(&spec);
        }
        let saved = self.commit_staged(reg, Some((t, &spec, &meta)), staged);
        if let Err(SaveError::NotSaved(e)) = saved {
            return Err(SaveError::NotSaved(e));
        }
        t.set_record(spec, meta);
        if relinked {
            t.set_last_line(None);
            self.last_lines.request(t.id);
            self.session_streams.wake(t.id);
        }
        self.broadcast_terminals(reg);
        match saved {
            Err(SaveError::Uncertain(e)) if title => Err(SaveError::Uncertain(format!(
                "{} {e}",
                xshell_protocol::CUSTOM_TITLE_NOT_DURABLE
            ))),
            r => r,
        }
    }

    /// A copy of the session settings to stage a change on. Under the registry lock.
    pub fn stage_settings(&self) -> SessionSettings {
        self.session_settings.lock().unwrap().clone()
    }

    /// Save one snapshot: every Terminal's record (`record`: `t`'s replaced by the candidate
    /// spec and metadata) and the `staged` session settings. `staged` becomes the Daemon's
    /// settings when the snapshot was put in place (durable or not); a save that failed
    /// before changes nothing. Under the registry lock; refused while frozen.
    pub fn commit_staged(
        &self,
        reg: &Registry,
        record: Option<(&Terminal, &LaunchSpec, &Map<String, Value>)>,
        staged: SessionSettings,
    ) -> Result<(), SaveError> {
        if reg.frozen {
            return Err(SaveError::NotSaved(
                "xshelld is upgrading or shutting down".into(),
            ));
        }
        let version = self.snap_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let list: Vec<_> = reg
            .terminals
            .values()
            .map(|entry| match record {
                Some((t, spec, meta)) if entry.id == t.id => {
                    entry.persisted_with_record(spec, meta)
                }
                _ => entry.persisted(),
            })
            .collect();
        let settings = self.settings_view(reg, &staged, record.map(|(t, spec, _)| (t.id, spec)));
        let r = {
            let mut last = self.saves.lock().unwrap();
            match state::prepare_with(&self.cfg.paths.state, &list, Some(&settings), "tmp") {
                Err(e) => Err(SaveError::NotSaved(self.save_failed(e))),
                Ok(prepared) => {
                    let id = record.map(|(t, _, _)| t.id);
                    let r = prepared.commit_staged_with_sync_hook(|| self.sync_hook(id));
                    match r {
                        Ok(()) => {
                            last.version = version;
                            last.durable = true;
                            Ok(())
                        }
                        Err(e) if e.installed => {
                            last.version = version;
                            last.durable = false;
                            Err(SaveError::Uncertain(self.save_failed(e.error)))
                        }
                        Err(e) => Err(SaveError::NotSaved(self.save_failed(e.error))),
                    }
                }
            }
        };
        // Never under `saves`.
        if !matches!(r, Err(SaveError::NotSaved(_))) {
            *self.session_settings.lock().unwrap() = staged;
        }
        r
    }

    /// The session settings a snapshot holds: `committed` (the store, or a change staged on
    /// it) with each Relaunch in progress laid over it: its session gets the settings of the
    /// pending spec, derived from the same pending spec as the record the snapshot writes
    /// (also when the agent linked another session meanwhile; `record` is a candidate spec of
    /// one Terminal). The store itself changes only when the Relaunch succeeds, so a failed
    /// one leaves it exactly as it was, evicted entries included.
    fn settings_view(
        &self,
        reg: &Registry,
        committed: &SessionSettings,
        record: Option<(Uuid, &LaunchSpec)>,
    ) -> Vec<state::PersistedSessionSettings> {
        let mut view = None::<SessionSettings>;
        for t in reg.terminals.values() {
            let base = match record {
                Some((id, spec)) if id == t.id => spec.clone(),
                _ => t.spec(),
            };
            if let Some(pending) = t.pending_spec_on(&base) {
                view.get_or_insert_with(|| committed.clone())
                    .remember(&pending);
            }
        }
        view.as_ref().unwrap_or(committed).list()
    }

    /// The test seams after the rename, before the directory sync.
    fn sync_hook(&self, record: Option<Uuid>) -> std::io::Result<()> {
        if record.is_some_and(|id| self.test_point(id, TestPoint::CustomTitleDirectorySync)) {
            return Err(std::io::Error::other(
                "injected custom-title directory sync failure",
            ));
        }
        if self.test_point(Uuid::nil(), TestPoint::StateDirectorySync) {
            return Err(std::io::Error::other(
                "injected state directory sync failure",
            ));
        }
        Ok(())
    }

    /// Send `f`, a message about `terminal` (running `spec`), to every connection that
    /// [`sees`](role::sees) that Terminal: a barrier its output never crosses
    /// ([`Outbox::push_about`]).
    /// Freeze the registry for an update or a stop: also no reply writes from now on.
    pub fn freeze(&self, reg: &mut Registry) {
        reg.frozen = true;
        self.fence_replies(true);
    }

    /// Set the reply write fence (`frozen`): taken exclusive, so a reply write already
    /// checked has its syscall behind it, and every later one sees the change
    /// (`Terminal::write_if_ready`).
    ///
    /// A thaw (`false`) after the Daemon began to exit leaves it frozen: the exit's fence is
    /// never undone by a thaw that passed an earlier check.
    pub fn fence_replies(&self, frozen: bool) {
        let mut f = super::terminal::fence_exclusive(&self.reply_fence);
        *f = frozen || self.exiting.load(std::sync::atomic::Ordering::SeqCst);
        self.reply_pauses
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// The reply watch count of Terminal `id` (every run of it shares one).
    pub fn reply_watch(&self, id: Uuid) -> Arc<std::sync::atomic::AtomicUsize> {
        let mut w = self.reply_watches.lock().unwrap();
        if let Some(c) = w.get(&id).and_then(std::sync::Weak::upgrade) {
            return c;
        }
        w.retain(|_, c| c.strong_count() > 0);
        let c = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        w.insert(id, Arc::downgrade(&c));
        c
    }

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
        self.commit_staged(reg, None, self.stage_settings())
            .map_err(String::from)
    }

    /// What the state file would hold now, and the snapshot's version.
    pub fn snapshot(&self, reg: &Registry) -> Snapshot {
        let version = self.snap_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let list = reg.terminals.values().map(|t| t.persisted()).collect();
        let committed = self.session_settings.lock().unwrap().clone();
        (version, list, self.settings_view(reg, &committed, None))
    }

    /// Save a snapshot taken for `terminal`'s new prompt-id floor, with no registry lock held:
    /// written and synced aside, then put in place only if no newer snapshot is there already
    /// (a newer one holds the floor too: a floor waiting to be saved is in every snapshot).
    pub fn save_snapshot(
        &self,
        terminal: Uuid,
        (version, list, settings): Snapshot,
    ) -> Result<(), String> {
        self.test_point(terminal, TestPoint::PromptPersist);
        let tag = format!("{version}.tmp");
        let prepared = state::prepare_with(&self.cfg.paths.state, &list, Some(&settings), &tag)
            .map_err(|e| self.save_failed(e))?;
        let mut last = self.saves.lock().unwrap();
        if version <= last.version {
            prepared.discard();
            return if last.durable {
                Ok(())
            } else {
                Err("superseding terminal snapshot is not confirmed durable".into())
            };
        }
        let r = prepared.commit_staged_with_sync_hook(|| self.sync_hook(None));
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
    /// run first. A Terminal that fails to start is dropped. Of several records that run one
    /// agent session only one starts (A12): the one with a recorded process, else the newest;
    /// the others are listed as ended. The session settings are the file's; a file of an
    /// older build (no `sessionSettings` key) seeds them from the records once. `false`:
    /// [`Config::abort`] fired, so restore stopped early and saved nothing (the state file
    /// keeps every Terminal for the next start).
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
        {
            let (max, max_bytes) = (
                self.cfg.session_settings_max,
                self.cfg.session_settings_max_bytes,
            );
            let mut settings = match loaded.session_settings {
                Some(list) => SessionSettings::from_loaded(list, max, max_bytes),
                None => {
                    // The upgrade from a build before Startup Parameters: the records name
                    // each session's last settings (oldest record first, so the newest wins
                    // a shared session and is evicted last).
                    let mut s = SessionSettings::new(max, max_bytes);
                    let mut records: Vec<_> = loaded.terminals.iter().collect();
                    records.sort_by_key(|p| p.created_at_ms);
                    for p in records {
                        s.remember(&p.spec);
                    }
                    s
                }
            };
            std::mem::swap(&mut *self.session_settings.lock().unwrap(), &mut settings);
        }
        let starts = session_starters(&loaded.terminals);
        let mut unresolved_sessions: Vec<SessionKey> = Vec::new();
        let mut pending: Vec<(state::PersistedTerminal, bool)> = Vec::new();
        for mut p in loaded.terminals {
            if sanitize_restored_custom_title(&mut p.meta) {
                crate::log!("WARN", "sanitized restored customTitle for {}", p.terminal);
            }
            if self.aborted() {
                // Under the lock: no exit of a Terminal restored so far saves a shorter list.
                reg.frozen = true;
                return false;
            }
            // Every leftover is ended (or found unresolved) before anything starts, so a
            // session one of them may still run is known before its other records start.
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
                    unresolved_sessions.extend(session_key(&p.spec));
                    let closing = p.closing;
                    let t = terminal::unresolved(self, p);
                    // A closed one keeps its intent: the next start retries ending it.
                    t.set_close_intent(closing);
                    reg.terminals.insert(t.id, t);
                    self.restore_failures.fetch_add(1, Ordering::SeqCst);
                    continue;
                }
            }
            if p.closing {
                // Closed before the stop: its leftovers are ended above; it stays gone.
                crate::log!("INFO", "not restoring {}: it was closed", p.terminal);
                continue;
            }
            let start = starts.contains(&p.terminal);
            pending.push((p, start));
        }
        for (mut p, start) in pending {
            self.test_point(p.terminal, TestPoint::Restore);
            if self.aborted() {
                reg.frozen = true;
                return false;
            }
            // Another record of its session starts, or one restored without a process (its
            // leftovers may still run) holds it: listed as ended, never a second agent.
            let held = session_key(&p.spec).is_some_and(|k| unresolved_sessions.contains(&k));
            if !start || held {
                crate::log!(
                    "WARN",
                    "not relaunching {}: another restored terminal runs its session; listed as ended",
                    p.terminal
                );
                p.leader = None;
                let t = terminal::ended(self, p);
                reg.terminals.insert(t.id, t);
                continue;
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
                    t.set_rights(p.rights);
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
        // Rights across Hosts, and the cleanup their saved removals owe (saved below).
        super::peer_rights::restore(self, &mut reg);
        // A Link whose other end did not come back ends on both sides (saved below).
        super::rights::sweep_restored(&reg);
        // Who typed the messages of Terminals that did not come back goes too.
        self.attribution.retain(|t| reg.terminals.contains_key(t));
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
            {
                let reg = self.reg.lock().unwrap();
                super::rights::sweep_requests(&self, &reg);
            }
            g = self.exit.lock().unwrap();
        }
    }

    /// End every Terminal, close every connection, release the socket and the lock.
    /// Idempotent; only the first caller does the work.
    pub fn exit(self: &Arc<Self>, reason: ExitReason) {
        if !self.store_admission.close(&self.exiting) {
            return;
        }
        // First: no reply write from here on (a thaw cannot undo it, `fence_replies`).
        self.fence_replies(true);
        // No Peer request is admitted from now on, and every one being served is cut, its
        // session ended from this side without waiting on a write (review of B1, finding 6).
        self.peer_budget.stop();
        self.agent_ops.waits.notify();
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
        // Before the connections close: the replies still waiting are returned to them. No
        // reply write is between its check and its syscall once the fence is up, and none
        // starts after it.
        self.fence_replies(true);
        self.replies.stop();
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
        // This Host's links to other Hosts end first: nothing more is forwarded. Cut, never
        // closed in order: a close could wait behind a blocked write or a full Relay queue.
        self.peers.stop();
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
            self.freeze(&mut reg);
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
            let mut obs: Vec<Arc<Outbox>> = reg.conns.values().map(|p| p.ob.clone()).collect();
            // The agent surface's connections too: their waits end, their readers stop.
            obs.extend(self.agent_ops.close_all());
            obs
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

/// The key of the agent session a spec runs: agent, session id, and for Pi the Project.
type SessionKey = (String, String, String);

fn session_key(spec: &LaunchSpec) -> Option<SessionKey> {
    let (a, s) = spec.agent_session()?;
    let project = if a == "pi" {
        xshell_core::pi::project_key(&spec.cwd)
    } else {
        String::new()
    };
    Some((a.to_string(), s.to_string(), project))
}

/// The records restore starts (A12): every record without a session, and of each session's
/// records one: the newest with a recorded process (it was running), else the newest.
fn session_starters(records: &[state::PersistedTerminal]) -> std::collections::HashSet<Uuid> {
    let mut best: BTreeMap<SessionKey, (bool, u64, Uuid)> = BTreeMap::new();
    let mut out = std::collections::HashSet::new();
    for p in records.iter().filter(|p| !p.closing) {
        let Some(k) = session_key(&p.spec) else {
            out.insert(p.terminal);
            continue;
        };
        let cand = (p.leader.is_some(), p.created_at_ms, p.terminal);
        let e = best.entry(k).or_insert(cand);
        if cand > *e {
            *e = cand;
        }
    }
    out.extend(best.into_values().map(|(_, _, id)| id));
    out
}

/// Log every agent session more than one restored Terminal names (a state file written
/// before capability `term.open-existing`, or a relinked Terminal). All of them are kept
/// listed; only one runs (see [`session_starters`]).
fn warn_restored_duplicates(reg: &Registry) {
    let mut seen: BTreeMap<SessionKey, Vec<Uuid>> = BTreeMap::new();
    for t in reg.terminals.values() {
        if let Some(k) = session_key(&t.spec()) {
            seen.entry(k).or_default().push(t.id);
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
            "{} restored terminals name {agent} session {sid}{scope}: {ids:?}; all are kept, one runs",
            ids.len()
        );
    }
}
