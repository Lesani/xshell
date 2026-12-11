//! Rights across Hosts, given by the person at this Desktop (slice 5 Part C, ADR-0023,
//! Lesani/xshell#177). The Desktop is connected to every Host of the Ring and is the only
//! party that writes a person's rights across Hosts.
//!
//! The rule under everything here: **a cached `terminals` list is not a causal read, and
//! absence from it is not a negative.** Every decision is taken on an authoritative read of
//! the Host that decides ([`HostPort::read_rights`]), on the answer of a write, or on a
//! `ring.control list`; missing data stays "not confirmed".
//!
//! - **A Link H:T1 → G:T2.** G's record (T2's `inbound`) decides; H's (T1's `links`) is a
//!   display copy. Write G first with a conditional, idempotent write (E4, review P1), then
//!   H; if H fails, roll G back at exactly the revision our verified write made. A lost
//!   answer is sent again with the same write; if that does not settle it, one
//!   authoritative read decides: our write landed only if the slot's current write id is
//!   ours. A change names the slot revision the person saw; a slot that moved through
//!   someone else's write stops the change ("Agent access changed").
//! - **A Link removal** succeeds only when an authoritative read of G shows the slot removed
//!   at or after our revision. While G is offline, or after a conflict or a failed save, it
//!   stays owed in a durable file and is shown; it is never rebased onto a revision the
//!   person did not see, and never deletes a grant made after it was requested.
//! - **Control across Hosts of H:T1.** Generations come from what was observed (the Hosts'
//!   `ring.control list`, the holder's read, what this Desktop issued) plus one, never from
//!   a clock. On: Control on H, then `set` on every other Host. Off: `remove` naming a
//!   generation at or above every Set this Desktop issued or observed (so a delayed Set is
//!   fenced), on every other Host, then Control off on H. A removal stays owed until a Host
//!   acknowledges it with no Control left; a refusal, `stale` or a surviving `current`
//!   keeps it and is shown (the residual the ADR states).
//!
//! Everything here is blocking and talks to the Hosts through [`HostPort`], so the sequences
//! are tested against fake Daemons that apply the protocol's own rules.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;
use xshell_protocol::agent_control::{InboundLink, RightsChange, TerminalRef, TerminalRights};
use xshell_protocol::peer::{
    ControlAnswer, ControlChange, ControlHolders, ControlOutcome, PeerWrite, Revision,
};

use crate::RightsError;

/// One Host of the Ring as this Desktop knows it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortHost {
    /// The Host id every `host_*` command takes.
    pub id: String,
    /// Its Ring sign key as the Roster encodes it (what a `TerminalRef.host` names).
    pub key: String,
    pub name: String,
}

/// A Terminal's own Control on its Host, as an authoritative read reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct HolderControl {
    pub on: bool,
    /// The Control generation (across Hosts) it holds Control under, when the Host knows it.
    pub generation: Option<u64>,
}

/// An authoritative, current read of one Terminal's rights on its Host: its Links and
/// inbound Links with their revisions and the write ids that made them, the tombstoned
/// slots, and its own Control.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct RightsRead {
    pub rights: TerminalRights,
    pub control: HolderControl,
}

impl RightsRead {
    /// The Daemon's `term.rights.read` answer as the sequences use it: the record, with every
    /// slot of a holder on another Host taken from `slots` (live: the Link's revision and
    /// write id; tombstoned: the removal's), and the Terminal's own Control on its Host. A
    /// Daemon not yet bound to the running Ring serves nothing of another Host: no proof,
    /// asked again later (`busy`).
    pub fn from_daemon(read: xshell_protocol::peer::RightsRead) -> Result<RightsRead, RightsError> {
        if !read.bound {
            return Err(rerr(
                "busy",
                "the Host has not bound its rights across Hosts to the Ring yet",
            ));
        }
        let mut rights = read.rights;
        for slot in read.slots {
            if slot.removed {
                rights.inbound.retain(|l| l.holder != slot.holder);
                rights.removed.retain(|t| t.holder != slot.holder);
                rights
                    .removed
                    .push(xshell_protocol::agent_control::RemovedLink {
                        holder: slot.holder,
                        rev: slot.rev,
                        write: slot.write,
                    });
            } else {
                rights.removed.retain(|t| t.holder != slot.holder);
                if let Some(l) = rights.inbound.iter_mut().find(|l| l.holder == slot.holder) {
                    l.rev = slot.rev;
                    l.write = slot.write;
                    l.answer_prompts = slot.answer_prompts;
                }
            }
        }
        let on = rights.control;
        Ok(RightsRead {
            rights,
            // Its own Control on its own Host has no generation across Hosts.
            control: HolderControl {
                on,
                generation: None,
            },
        })
    }
}

/// What the sequences need from this Desktop's Host links.
pub trait HostPort: Send + Sync {
    /// Every Host of the Ring with a Daemon this Desktop knows (with a sign key), this
    /// computer's included.
    fn hosts(&self) -> Vec<PortHost>;
    /// Whether rights across Hosts can be sent to Host `id` now: `offline` when it is not
    /// connected, `update-needed` when its Daemon lacks `agent.control` or `agent.peer`.
    fn ready(&self, id: &str) -> Result<(), RightsError>;
    /// An authoritative read of Terminal `terminal` on Host `id` (never a cached list).
    /// `Ok(None)`: the Host answered that it has no such Terminal.
    fn read_rights(&self, id: &str, terminal: Uuid) -> Result<Option<RightsRead>, RightsError>;
    /// `term.rights` on Host `id`.
    fn term_rights(
        &self,
        id: &str,
        terminal: Uuid,
        change: RightsChange,
    ) -> Result<TerminalRights, RightsError>;
    /// `ring.control` on Host `id`: the Daemon's JSON answer.
    fn ring_control(&self, id: &str, change: ControlChange) -> Result<Value, RightsError>;
}

fn rerr(code: &str, message: impl Into<String>) -> RightsError {
    RightsError {
        code: code.into(),
        message: message.into(),
    }
}

/// The outcome of a sent change is unknown.
fn uncertain(e: &RightsError) -> bool {
    e.code == "timeout" || e.code == "indeterminate"
}

/// Not sent, or its outcome unknown: worth sending again later.
fn transient(e: &RightsError) -> bool {
    uncertain(e) || e.code == "offline" || e.code == "busy" || e.code == "host_offline"
}

fn changed(what: &str) -> RightsError {
    rerr(
        "conflict",
        format!("Agent access changed on {what}; review it"),
    )
}

/// The code of a refusal: the Link that a write leaves behind cannot be cleaned up.
pub const HALF_LINKED: &str = "half-linked";

/// A holder's slot on a target, as an authoritative read shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Slot {
    link: Option<InboundLink>,
    rev: Revision,
}

fn slot_of(r: &TerminalRights, holder: &TerminalRef) -> Slot {
    if let Some(l) = r.inbound.iter().find(|l| &l.holder == holder) {
        return Slot {
            rev: Revision {
                rev: l.rev,
                write: l.write,
            },
            link: Some(l.clone()),
        };
    }
    let rev = r
        .removed
        .iter()
        .find(|t| &t.holder == holder)
        .map(|t| Revision {
            rev: t.rev,
            write: t.write,
        })
        .unwrap_or_default();
    Slot { link: None, rev }
}

// ── The durable file ──────────────────────────────────────────────────────

/// Where one Host stands with a Control change of this Desktop.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum HostState {
    /// The Host took it: for a removal, it acknowledged and reports no Control left.
    Done,
    /// Not yet taken (offline, update needed, a refusal, or the answer was lost): sent again
    /// every round while the Host is reachable.
    Pending,
    /// A `set` blocked by a newer change there; or a removal after which the Host still
    /// reports Control (a newer generation): owed, shown, sent again every round.
    Stale,
}

/// The last Control change this Desktop made for one holder, and where each other Host
/// stands with it.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ControlEntry {
    /// The holder; `host` is its Host's sign key.
    pub holder: TerminalRef,
    pub on: bool,
    pub generation: u64,
    pub at_ms: u64,
    /// Per other Host (sign key).
    #[serde(default)]
    pub hosts: BTreeMap<String, HostState>,
    /// Per Host (sign key): the Control generation it still reports after our change.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub surviving: BTreeMap<String, u64>,
    /// Hosts (sign key) that still owe the removal of an earlier generation when Control was
    /// turned on again before they took it: sent first, cleared only when acknowledged.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub remove_first: BTreeMap<String, u64>,
}

impl ControlEntry {
    /// Whether Host state `s` is still owed: a pending change; for a removal also one the
    /// Host has not acknowledged with no Control left (a refused Set waits for the person).
    fn owed(&self, s: HostState) -> bool {
        s == HostState::Pending || (!self.on && s == HostState::Stale)
    }
    fn owes_host(&self, key: &str) -> bool {
        self.remove_first.contains_key(key) || self.hosts.get(key).is_some_and(|s| self.owed(*s))
    }
    fn owes(&self) -> bool {
        !self.remove_first.is_empty() || self.hosts.values().any(|s| self.owed(*s))
    }
}

/// Where an owed Link removal stands.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "kebab-case")]
pub enum RemovalState {
    /// Waiting for the target's Host (offline, or the answer was lost).
    #[default]
    Pending,
    /// The slot moved through someone else's write: not sent; the person reviews it.
    Conflict,
    /// The Host refused or could not save it: sent again every round.
    Failed,
}

/// A Link removal owed to the target's Host.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct LinkRemoval {
    /// `host` = the holder's Host key.
    pub holder: TerminalRef,
    /// `host` = the target's Host key.
    pub target: TerminalRef,
    /// The write it sends: expects the revision the person saw when removing it.
    pub write: PeerWrite,
    pub at_ms: u64,
    #[serde(default)]
    pub state: RemovalState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct CrossState {
    #[serde(default)]
    pub control: Vec<ControlEntry>,
    #[serde(default)]
    pub removals: Vec<LinkRemoval>,
    /// The highest Control generation this Desktop issued (set or removed) per holder
    /// (`<host key>/<terminal>`).
    #[serde(default)]
    pub issued: BTreeMap<String, u64>,
}

fn holder_key(h: &TerminalRef) -> String {
    format!("{}/{}", h.host.as_deref().unwrap_or(""), h.terminal)
}

impl CrossState {
    /// The Hosts (sign keys) something is owed to.
    pub fn owed_hosts(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for e in &self.control {
            out.extend(e.remove_first.keys().cloned());
            out.extend(
                e.hosts
                    .iter()
                    .filter(|(_, s)| e.owed(**s))
                    .map(|(k, _)| k.clone()),
            );
        }
        out.extend(self.removals.iter().filter_map(|r| r.target.host.clone()));
        out
    }
    pub fn has_pending(&self) -> bool {
        !self.owed_hosts().is_empty()
    }
    fn entry(&self, holder: &TerminalRef) -> Option<&ControlEntry> {
        self.control.iter().find(|e| &e.holder == holder)
    }
    fn issue(&mut self, holder: &TerminalRef, generation: u64) {
        let g = self.issued.entry(holder_key(holder)).or_default();
        *g = (*g).max(generation);
    }
    fn put(&mut self, entry: ControlEntry) {
        self.issue(&entry.holder, entry.generation);
        self.control.retain(|e| e.holder != entry.holder);
        self.control.push(entry);
    }
    /// A removal everywhere confirmed is forgotten (its generation stays in `issued`).
    fn prune(&mut self) {
        self.control.retain(|e| e.on || e.owes());
    }
}

/// The durable file of what this Desktop still owes Hosts (Control changes, Link removals)
/// and the Control generations it issued. Saved before anything is sent. Writes from every
/// window of the profile are serialized by a lock file and go through a temp file of their
/// own; an unreadable file is kept aside and reported, never silently replaced.
pub struct Store {
    path: Option<PathBuf>,
    st: Mutex<CrossState>,
    error: Mutex<Option<String>>,
}

/// A lock older than this is from a process that died while holding it.
const LOCK_STALE: Duration = Duration::from_secs(30);
const LOCK_WAIT: Duration = Duration::from_secs(5);

struct FileLock(PathBuf);
impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Store {
    /// A store kept in `path` (created when first needed).
    pub fn open(path: PathBuf) -> Store {
        let s = Store {
            path: Some(path),
            st: Mutex::new(CrossState::default()),
            error: Mutex::new(None),
        };
        let _ = s.state();
        s
    }
    /// A store in memory only (tests).
    pub fn memory() -> Store {
        Store {
            path: None,
            st: Mutex::new(CrossState::default()),
            error: Mutex::new(None),
        }
    }
    /// The last storage problem (unreadable file, failed save), for the dialog.
    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }
    fn set_error(&self, e: Option<String>) {
        *self.error.lock().unwrap() = e;
    }

    fn lock(&self, path: &Path) -> Result<FileLock, String> {
        let lock = path.with_extension("json.lock");
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let start = std::time::Instant::now();
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock)
            {
                Ok(_) => return Ok(FileLock(lock)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let stale = std::fs::metadata(&lock)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age > LOCK_STALE);
                    if stale {
                        let _ = std::fs::remove_file(&lock);
                        continue;
                    }
                    if start.elapsed() > LOCK_WAIT {
                        return Err(format!("{} is held by another window", lock.display()));
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(e.to_string()),
            }
        }
    }

    /// Read the file; an unreadable one is moved aside (kept for the person) and reported.
    fn load(&self, path: &Path) -> Option<CrossState> {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Some(CrossState::default())
            }
            Err(e) => {
                self.set_error(Some(format!("cannot read {}: {e}", path.display())));
                return None;
            }
        };
        match serde_json::from_slice(&bytes) {
            Ok(st) => Some(st),
            Err(e) => {
                let aside = path.with_extension(format!("corrupt-{}.json", Uuid::new_v4()));
                let _ = std::fs::rename(path, &aside);
                self.set_error(Some(format!(
                    "{} was unreadable ({e}); kept as {}",
                    path.display(),
                    aside.display()
                )));
                Some(CrossState::default())
            }
        }
    }

    pub fn state(&self) -> CrossState {
        let mut st = self.st.lock().unwrap();
        if let Some(p) = &self.path {
            if let Some(disk) = self.load(p) {
                *st = disk;
            }
        }
        st.clone()
    }

    /// Change the state and save it before returning (under the profile's lock).
    pub fn update<R>(&self, f: impl FnOnce(&mut CrossState) -> R) -> Result<R, RightsError> {
        let mut st = self.st.lock().unwrap();
        let Some(p) = self.path.clone() else {
            return Ok(f(&mut st));
        };
        let fail = |me: &Self, e: String| {
            let msg = format!("cannot save {}: {e}", p.display());
            me.set_error(Some(msg.clone()));
            rerr("save_failed", msg)
        };
        let _lock = self.lock(&p).map_err(|e| fail(self, e))?;
        match self.load(&p) {
            Some(disk) => *st = disk,
            None => return Err(fail(self, "the file could not be read".into())),
        }
        let mut next = st.clone();
        let r = f(&mut next);
        save(&p, &next).map_err(|e| fail(self, e.to_string()))?;
        *st = next;
        Ok(r)
    }
}

fn save(path: &Path, st: &CrossState) -> std::io::Result<()> {
    if st == &CrossState::default() {
        return match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let tmp = path.with_extension(format!("{}.{}.tmp", std::process::id(), Uuid::new_v4()));
    let written = (|| {
        use std::io::Write as _;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(st).map_err(std::io::Error::other)?)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

// ── Requests from the frontend ────────────────────────────────────────────

/// The two ends of a Link across Hosts, as the frontend names them (Host ids).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LinkEnds {
    pub holder_host: String,
    pub holder: Uuid,
    pub target_host: String,
    pub target: Uuid,
}

/// A person's change of a Link across Hosts. `rev`: the holder's slot revision on the
/// target's Host that the person saw (absent: no list of that Host was shown).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum LinkChange {
    /// Give it; with `request`, it answers that request of the holder (E10).
    #[serde(rename_all = "camelCase")]
    Add {
        #[serde(default)]
        answer_prompts: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rev: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    SetAnswer {
        answer_prompts: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rev: Option<u64>,
    },
    /// Remove it (also a half-linked one, and a holder's copy G does not have).
    Remove {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rev: Option<u64>,
    },
}

/// How a Link change across Hosts ended, when it did not fail.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct LinkDone {
    /// The holder's Host did not take its part after the target's Host did (its display
    /// copy, or recording a request as given). The target's record is in effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder_error: Option<RightsError>,
    /// The removal is owed to the target's Host; until it takes it the Link stays valid.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
}

/// Where Control across Hosts of one holder stands after a change.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ControlReport {
    pub on: bool,
    pub generation: u64,
    pub hosts: Vec<HostControl>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HostControl {
    pub key: String,
    /// The Host id, when this Desktop knows the Host now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub name: String,
    pub state: HostState,
    /// The Control generation the Host still reports after our change, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surviving: Option<u64>,
}

/// One Host's own report of a holder's Control there (`ring.control list`), whoever gave it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteControl {
    pub key: String,
    pub host: String,
    pub name: String,
    /// Answered: whether the holder holds Control there and under which generation.
    /// Absent: the Host could not be asked (offline, needs update, no answer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<Option<u64>>,
}

/// What the dialog shows of the durable file: everything still owed, whether or not a row
/// for it is on screen.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct CrossView {
    pub control: Vec<ControlView>,
    pub removals: Vec<RemovalView>,
    /// A storage problem: what is owed may not be kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ControlView {
    /// The holder; `host` = its Host's sign key.
    pub holder: TerminalRef,
    pub on: bool,
    /// Hosts that have not taken the last change.
    pub hosts: Vec<HostControl>,
    /// Hosts that still owe the removal of an earlier generation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owed: Vec<HostControl>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemovalView {
    pub holder: TerminalRef,
    pub target: TerminalRef,
    pub target_name: String,
    pub at_ms: u64,
    pub state: RemovalState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

// ── The sequences ─────────────────────────────────────────────────────────

/// How often a write whose answer was lost is sent before one authoritative read decides.
const WRITE_TRIES: usize = 3;

type Notify = Box<dyn Fn() + Send + Sync>;

pub struct CrossHost<P: HostPort> {
    pub port: P,
    pub store: Store,
    now: Box<dyn Fn() -> u64 + Send + Sync>,
    pause: Duration,
    /// Hosts (sign key) a delivery runs for now ([`CrossHost::spawn_deliveries`]).
    in_flight: Mutex<HashSet<String>>,
    notify: Mutex<Option<Arc<Notify>>>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl<P: HostPort> CrossHost<P> {
    pub fn new(port: P, store: Store) -> Self {
        CrossHost {
            port,
            store,
            now: Box::new(now_ms),
            pause: Duration::from_millis(500),
            in_flight: Mutex::new(HashSet::new()),
            notify: Mutex::new(None),
        }
    }
    /// With a clock (display times only) and no pause between retries (tests).
    pub fn with_clock(
        port: P,
        store: Store,
        now: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> Self {
        CrossHost {
            pause: Duration::ZERO,
            now: Box::new(now),
            ..Self::new(port, store)
        }
    }
    /// Called after a background delivery changed the durable file.
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.notify.lock().unwrap() = Some(Arc::new(Box::new(f)));
    }

    fn resolve(&self, id: &str) -> Result<PortHost, RightsError> {
        self.port
            .hosts()
            .into_iter()
            .find(|h| h.id == id)
            .ok_or_else(|| rerr("unknown-host", format!("{id} is not a Host of your Ring")))
    }
    fn by_key(&self, key: &str) -> Option<PortHost> {
        self.port.hosts().into_iter().find(|h| h.key == key)
    }

    /// `holder`'s slot on T2, read authoritatively from G. A Terminal G does not have is
    /// `unknown_terminal`.
    fn read_slot(&self, g: &str, t2: Uuid, holder: &TerminalRef) -> Result<Slot, RightsError> {
        match self.port.read_rights(g, t2)? {
            Some(r) => Ok(slot_of(&r.rights, holder)),
            None => Err(rerr(
                "unknown_terminal",
                format!("{g} has no Terminal {t2}"),
            )),
        }
    }

    /// A conditional write on G, sent again with the same id while its answer is lost. When
    /// that does not settle it, one authoritative read does: the write landed only if the
    /// slot's current write id is ours; a slot at another revision is a conflict; no read
    /// leaves it unknown.
    fn write_target(
        &self,
        g: &str,
        t2: Uuid,
        holder: &TerminalRef,
        change: RightsChange,
        write: PeerWrite,
    ) -> Result<(), RightsError> {
        let mut lost: Option<RightsError> = None;
        for attempt in 0..WRITE_TRIES {
            if attempt > 0 && !self.pause.is_zero() {
                std::thread::sleep(self.pause);
            }
            match self.port.term_rights(g, t2, change.clone()) {
                Ok(_) => return Ok(()),
                Err(e) if uncertain(&e) => lost = Some(e),
                // Not sent this time; an earlier attempt may have landed.
                Err(e) if e.code == "offline" && lost.is_some() => {}
                Err(e) if e.code == "conflict" && lost.is_some() => break,
                Err(e) => return Err(e),
            }
        }
        let lost = lost.unwrap_or_else(|| rerr("indeterminate", "no answer"));
        match self.read_slot(g, t2, holder) {
            Ok(s) if s.rev.write == Some(write.id) => Ok(()),
            Ok(s) if s.rev.rev != write.expect => Err(changed(g)),
            // Not there yet, but a lost request may still land: not confirmed either way.
            Ok(_) | Err(_) => Err(rerr("indeterminate", lost.message)),
        }
    }

    /// A write of the holder's display copy on H, sent once more when its answer is lost.
    fn write_holder(
        &self,
        h: &str,
        t1: Uuid,
        change: RightsChange,
    ) -> Result<TerminalRights, RightsError> {
        match self.port.term_rights(h, t1, change.clone()) {
            Err(e) if uncertain(&e) => self.port.term_rights(h, t1, change),
            r => r,
        }
    }

    /// Make H's copy say what G says (a copy left from before is updated).
    fn copy_on_holder(
        &self,
        h: &str,
        holder: &TerminalRef,
        target: &TerminalRef,
        answer_prompts: bool,
    ) -> Result<(), RightsError> {
        match self.write_holder(
            h,
            holder.terminal,
            RightsChange::LinkAdd {
                target: target.clone(),
                answer_prompts,
            },
        ) {
            Err(e) if e.code == "already_held" => self
                .write_holder(
                    h,
                    holder.terminal,
                    RightsChange::LinkSetAnswer {
                        target: target.clone(),
                        answer_prompts,
                    },
                )
                .map(|_| ()),
            r => r.map(|_| ()),
        }
    }

    /// A person's change of the Link `ends` (holder and target on two Hosts).
    pub fn link(&self, ends: &LinkEnds, change: LinkChange) -> Result<LinkDone, RightsError> {
        let h = self.resolve(&ends.holder_host)?;
        let g = self.resolve(&ends.target_host)?;
        if h.key == g.key {
            return Err(rerr(
                "invalid",
                "both Terminals are on one Host: change the Link with term.rights",
            ));
        }
        let holder = TerminalRef {
            host: Some(h.key.clone()),
            terminal: ends.holder,
        };
        let target = TerminalRef {
            host: Some(g.key.clone()),
            terminal: ends.target,
        };
        match change {
            LinkChange::Add {
                answer_prompts,
                request,
                rev,
            } => self.link_add(&h, &g, &holder, &target, answer_prompts, request, rev),
            LinkChange::SetAnswer {
                answer_prompts,
                rev,
            } => self.link_set_answer(&h, &g, &holder, &target, answer_prompts, rev),
            LinkChange::Remove { rev } => self.link_remove(&h, &g, &holder, &target, rev),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn link_add(
        &self,
        h: &PortHost,
        g: &PortHost,
        holder: &TerminalRef,
        target: &TerminalRef,
        answer_prompts: bool,
        request: Option<Uuid>,
        seen: Option<u64>,
    ) -> Result<LinkDone, RightsError> {
        // Both Hosts first: nothing is written when either cannot take its part.
        self.port.ready(&g.id)?;
        self.port.ready(&h.id)?;
        let slot = self.read_slot(&g.id, target.terminal, holder)?;
        if seen.is_some_and(|s| s != slot.rev.rev) {
            return Err(changed(&g.name));
        }
        let mut done = LinkDone::default();
        let answer = match &slot.link {
            // E10 onto a Link G has (read just now): raise Answer prompts if chosen, then
            // record the request as given. A plain Add of an existing Link is refused.
            Some(l) => {
                let Some(_) = request else {
                    return Err(rerr("already_held", "this agent already has this Link"));
                };
                if answer_prompts && !l.answer_prompts {
                    let write = PeerWrite {
                        id: Uuid::new_v4(),
                        expect: slot.rev.rev,
                    };
                    self.write_target(
                        &g.id,
                        target.terminal,
                        holder,
                        RightsChange::InboundSetAnswer {
                            holder: holder.clone(),
                            answer_prompts: true,
                            write,
                        },
                        write,
                    )?;
                }
                if let Err(e) =
                    self.copy_on_holder(&h.id, holder, target, answer_prompts || l.answer_prompts)
                {
                    done.holder_error = Some(e);
                }
                None
            }
            None => Some(()),
        };
        if answer.is_some() {
            let write = PeerWrite {
                id: Uuid::new_v4(),
                expect: slot.rev.rev,
            };
            self.write_target(
                &g.id,
                target.terminal,
                holder,
                RightsChange::InboundAdd {
                    holder: holder.clone(),
                    answer_prompts,
                    write,
                },
                write,
            )?;
            if let Err(e) = self.copy_on_holder(&h.id, holder, target, answer_prompts) {
                return Err(self.roll_back(g, holder, target, write.expect + 1, None, e));
            }
        }
        if let Some(request) = request {
            if let Err(e) = self.write_holder(
                &h.id,
                holder.terminal,
                RightsChange::GrantGiven {
                    request,
                    target: Some(target.clone()),
                },
            ) {
                done.holder_error = Some(e);
            }
        }
        Ok(done)
    }

    /// Undo our verified write on G after H refused its part: only at `made`, the revision
    /// our write made (a newer write stays). `back_to`: the Answer prompts to restore
    /// (`None`: remove the Link). The error to report: H's, or `half-linked`.
    fn roll_back(
        &self,
        g: &PortHost,
        holder: &TerminalRef,
        target: &TerminalRef,
        made: u64,
        back_to: Option<bool>,
        cause: RightsError,
    ) -> RightsError {
        let write = PeerWrite {
            id: Uuid::new_v4(),
            expect: made,
        };
        let change = match back_to {
            None => RightsChange::InboundRemove {
                holder: holder.clone(),
                write,
            },
            Some(answer_prompts) => RightsChange::InboundSetAnswer {
                holder: holder.clone(),
                answer_prompts,
                write,
            },
        };
        match self.write_target(&g.id, target.terminal, holder, change, write) {
            Ok(()) => cause,
            Err(c) if c.code == "conflict" => cause,
            Err(c) => rerr(
                HALF_LINKED,
                format!(
                    "{} took the change but the holder's Host refused it ({}: {}), and undoing \
                     it failed ({}: {})",
                    g.name, cause.code, cause.message, c.code, c.message
                ),
            ),
        }
    }

    fn link_set_answer(
        &self,
        h: &PortHost,
        g: &PortHost,
        holder: &TerminalRef,
        target: &TerminalRef,
        answer_prompts: bool,
        seen: Option<u64>,
    ) -> Result<LinkDone, RightsError> {
        self.port.ready(&g.id)?;
        self.port.ready(&h.id)?;
        let slot = self.read_slot(&g.id, target.terminal, holder)?;
        let (Some(was), Some(seen)) = (slot.link.clone(), seen) else {
            return Err(changed(&g.name));
        };
        if seen != slot.rev.rev {
            return Err(changed(&g.name));
        }
        let write = PeerWrite {
            id: Uuid::new_v4(),
            expect: seen,
        };
        self.write_target(
            &g.id,
            target.terminal,
            holder,
            RightsChange::InboundSetAnswer {
                holder: holder.clone(),
                answer_prompts,
                write,
            },
            write,
        )?;
        match self.write_holder(
            &h.id,
            holder.terminal,
            RightsChange::LinkSetAnswer {
                target: target.clone(),
                answer_prompts,
            },
        ) {
            Ok(_) => Ok(LinkDone::default()),
            // Taking a permission away stands on G (the authority); H's copy catches up.
            Err(e) if !answer_prompts => Ok(LinkDone {
                holder_error: Some(e),
                pending: false,
            }),
            Err(e) => Err(self.roll_back(
                g,
                holder,
                target,
                write.expect + 1,
                Some(was.answer_prompts),
                e,
            )),
        }
    }

    fn link_remove(
        &self,
        h: &PortHost,
        g: &PortHost,
        holder: &TerminalRef,
        target: &TerminalRef,
        seen: Option<u64>,
    ) -> Result<LinkDone, RightsError> {
        let mut done = LinkDone::default();
        match self.port.ready(&g.id) {
            Ok(()) => {}
            // G cannot take it now: owed, at the revision the person saw. Without one there
            // is nothing the removal could safely name.
            Err(e) if e.code == "offline" => {
                let Some(rev) = seen else {
                    return Err(rerr(
                        "offline",
                        format!(
                            "{} is offline; reconnect both Hosts to remove this Link",
                            g.name
                        ),
                    ));
                };
                self.owe_removal(holder, target, rev, RemovalState::Pending, None)?;
                done.pending = true;
                return Ok(done);
            }
            Err(e) => return Err(e),
        }
        let slot = match self.read_slot(&g.id, target.terminal, holder) {
            Ok(s) => Some(s),
            // G has no such Terminal: its Links went with it.
            Err(e) if e.code == "unknown_terminal" => None,
            Err(e) => return Err(e),
        };
        if let Some(slot) = slot.filter(|s| s.link.is_some()) {
            // The person must have seen exactly this Link on G.
            let Some(seen) = seen.filter(|s| *s == slot.rev.rev) else {
                return Err(changed(&g.name));
            };
            let write = PeerWrite {
                id: Uuid::new_v4(),
                expect: seen,
            };
            match self.write_target(
                &g.id,
                target.terminal,
                holder,
                RightsChange::InboundRemove {
                    holder: holder.clone(),
                    write,
                },
                write,
            ) {
                Ok(()) => {}
                Err(e) if e.code == "conflict" => return Err(e),
                // Not taken for now (lost, offline, a failed save): owed, and shown.
                Err(e) => {
                    let state = if transient(&e) {
                        RemovalState::Pending
                    } else {
                        RemovalState::Failed
                    };
                    self.owe_removal_write(holder, target, write, state, Some(e.message))?;
                    done.pending = true;
                    return Ok(done);
                }
            }
            // Success only when G shows the slot removed at or after our revision.
            match self.read_slot(&g.id, target.terminal, holder) {
                Ok(s) if s.link.is_none() && s.rev.rev > seen => {}
                Err(e) if e.code == "unknown_terminal" => {}
                Ok(_) => return Err(changed(&g.name)),
                Err(e) => {
                    self.owe_removal_write(
                        holder,
                        target,
                        write,
                        RemovalState::Pending,
                        Some(e.message),
                    )?;
                    done.pending = true;
                    return Ok(done);
                }
            }
        }
        // A removal owed for this Link is settled.
        self.store.update(|s| {
            s.removals
                .retain(|r| !(&r.holder == holder && &r.target == target))
        })?;
        // The holder's display copy: H also drops it by itself once G lacks the Link.
        if let Err(e) = self.port.ready(&h.id).and_then(|()| {
            self.write_holder(
                &h.id,
                holder.terminal,
                RightsChange::LinkRemove {
                    target: target.clone(),
                },
            )
            .map(|_| ())
        }) {
            if e.code != "not_found" && e.code != "unknown_terminal" {
                done.holder_error = Some(e);
            }
        }
        Ok(done)
    }

    fn owe_removal(
        &self,
        holder: &TerminalRef,
        target: &TerminalRef,
        rev: u64,
        state: RemovalState,
        error: Option<String>,
    ) -> Result<(), RightsError> {
        let write = PeerWrite {
            id: Uuid::new_v4(),
            expect: rev,
        };
        self.owe_removal_write(holder, target, write, state, error)
    }

    fn owe_removal_write(
        &self,
        holder: &TerminalRef,
        target: &TerminalRef,
        write: PeerWrite,
        state: RemovalState,
        error: Option<String>,
    ) -> Result<(), RightsError> {
        let at_ms = (self.now)();
        self.store.update(|s| {
            s.removals
                .retain(|r| !(&r.holder == holder && &r.target == target));
            s.removals.push(LinkRemoval {
                holder: holder.clone(),
                target: target.clone(),
                write,
                at_ms,
                state,
                error,
            });
        })
    }

    // ── Control ──

    /// The highest Control generation of `holder` anyone reachable reports: the other
    /// Hosts' `ring.control list` (generations in force and removed ones, the barriers a new
    /// `set` must exceed) and the holder's own read.
    fn observed(&self, h: &PortHost, holder: &TerminalRef, others: &[PortHost]) -> u64 {
        let listed = others
            .iter()
            .filter(|g| self.port.ready(&g.id).is_ok())
            .filter_map(|g| self.port.ring_control(&g.id, ControlChange::List).ok())
            .filter_map(|v| serde_json::from_value::<ControlHolders>(v).ok())
            .flat_map(|l| l.holders.into_iter().chain(l.removed))
            // A holder closed on its Host has Control ended there for good (u64::MAX): no
            // generation goes above it, and it is no reason to pick one elsewhere.
            .filter(|c| &c.holder == holder && !c.closed)
            .map(|c| c.generation)
            .max()
            .unwrap_or(0);
        let own = self
            .port
            .read_rights(&h.id, holder.terminal)
            .ok()
            .flatten()
            .and_then(|r| r.control.generation)
            .unwrap_or(0);
        listed.max(own)
    }

    /// Turn Control of Terminal `terminal` on Host `host` on or off, on that Host and on every
    /// other Host of the Ring (the person confirmed turning it on). With `request`, turning
    /// it on grants that Control request of the Terminal.
    pub fn control(
        &self,
        host: &str,
        terminal: Uuid,
        on: bool,
        request: Option<Uuid>,
    ) -> Result<ControlReport, RightsError> {
        let h = self.resolve(host)?;
        let holder = TerminalRef {
            host: Some(h.key.clone()),
            terminal,
        };
        let others: Vec<PortHost> = self
            .port
            .hosts()
            .into_iter()
            .filter(|g| g.key != h.key)
            .collect();
        let before = self.store.state();
        let issued = before
            .issued
            .get(&holder_key(&holder))
            .copied()
            .unwrap_or(0);
        let observed = self.observed(&h, &holder, &others);
        if on {
            let change = match request {
                Some(request) => RightsChange::Grant {
                    request,
                    target: None,
                    answer_prompts: false,
                },
                None => RightsChange::Control { on: true },
            };
            self.port.term_rights(&h.id, terminal, change)?;
        }
        // On: above everything seen. Off: at or above every Set issued or observed, so a
        // delayed Set of ours is fenced (a Set at or below a removed generation is stale).
        let generation = if on {
            issued.max(observed).saturating_add(1)
        } else {
            issued.max(observed)
        };
        let remove_first = match before.entry(&holder) {
            Some(e) if on => {
                let mut owed = e.remove_first.clone();
                if !e.on {
                    for (k, s) in &e.hosts {
                        if *s != HostState::Done {
                            owed.insert(k.clone(), e.generation);
                        }
                    }
                }
                owed
            }
            _ => BTreeMap::new(),
        };
        let entry = ControlEntry {
            holder: holder.clone(),
            on,
            generation,
            at_ms: (self.now)(),
            hosts: others
                .iter()
                .map(|g| (g.key.clone(), HostState::Pending))
                .collect(),
            surviving: BTreeMap::new(),
            remove_first,
        };
        // Durable before anything is sent (E1): a removal not delivered stays owed.
        self.store.update(|s| s.put(entry.clone()))?;
        // Every Host at once: one slow Host does not hold up the others.
        std::thread::scope(|scope| {
            for g in &others {
                let entry = &entry;
                scope.spawn(move || self.deliver_one(g, entry));
            }
        });
        if !on {
            self.port
                .term_rights(&h.id, terminal, RightsChange::Control { on: false })?;
        }
        let now = self.store.state().entry(&holder).cloned().unwrap_or(entry);
        Ok(self.report(&now))
    }

    fn report(&self, e: &ControlEntry) -> ControlReport {
        ControlReport {
            on: e.on,
            generation: e.generation,
            hosts: self.host_states(e),
        }
    }

    fn named(
        &self,
        hosts: &[PortHost],
        key: &str,
        state: HostState,
        surviving: Option<u64>,
    ) -> HostControl {
        let h = hosts.iter().find(|h| h.key == key);
        HostControl {
            key: key.to_string(),
            host: h.map(|h| h.id.clone()),
            name: h.map(|h| h.name.clone()).unwrap_or_default(),
            state,
            surviving,
        }
    }

    fn host_states(&self, e: &ControlEntry) -> Vec<HostControl> {
        let hosts = self.port.hosts();
        e.hosts
            .iter()
            .map(|(key, state)| self.named(&hosts, key, *state, e.surviving.get(key).copied()))
            .collect()
    }

    /// Send `entry`'s change (after a removal it still owes) to Host `g` now and record
    /// where `g` stands, if the entry is still the current one.
    fn deliver_one(&self, g: &PortHost, entry: &ControlEntry) {
        if self.port.ready(&g.id).is_err() {
            return;
        }
        let mut acked_first = false;
        if let Some(&old) = entry.remove_first.get(&g.key) {
            let r = self.port.ring_control(
                &g.id,
                ControlChange::Remove {
                    holder: entry.holder.clone(),
                    generation: old,
                    at_ms: entry.at_ms,
                },
            );
            // Cleared only when the Host acknowledged it (and so ran its cleanup).
            if r.is_err() {
                return;
            }
            acked_first = true;
        }
        let (state, surviving) = self.send_control(g, entry);
        let (holder, generation) = (entry.holder.clone(), entry.generation);
        let _ = self.store.update(|s| {
            if let Some(e) = s
                .control
                .iter_mut()
                .find(|e| e.holder == holder && e.generation == generation)
            {
                e.hosts.insert(g.key.clone(), state);
                match surviving {
                    Some(n) => e.surviving.insert(g.key.clone(), n),
                    None => e.surviving.remove(&g.key),
                };
                if acked_first {
                    e.remove_first.remove(&g.key);
                }
            }
            s.prune();
        });
    }

    /// Where `g` stands after `entry`'s change, and the generation it still reports.
    fn send_control(&self, g: &PortHost, entry: &ControlEntry) -> (HostState, Option<u64>) {
        let change = if entry.on {
            ControlChange::Set {
                holder: entry.holder.clone(),
                generation: entry.generation,
            }
        } else {
            ControlChange::Remove {
                holder: entry.holder.clone(),
                generation: entry.generation,
                at_ms: entry.at_ms,
            }
        };
        let answer = self.port.ring_control(&g.id, change).and_then(|v| {
            serde_json::from_value::<ControlAnswer>(v)
                .map_err(|e| rerr("failed", format!("unreadable answer: {e}")))
        });
        match answer {
            Ok(a) => {
                let current = a.current.map(|c| c.generation);
                match (entry.on, a.outcome) {
                    (true, ControlOutcome::Applied | ControlOutcome::Unchanged) => {
                        (HostState::Done, current)
                    }
                    (true, ControlOutcome::Stale) => (HostState::Stale, current),
                    // A removal is done only when no Control is left there.
                    (false, _) if current.is_some() => (HostState::Stale, current),
                    (false, ControlOutcome::Stale) => (HostState::Stale, None),
                    (false, _) => (HostState::Done, None),
                }
            }
            // A Set refused for good (the holder's Host is no member there): the person
            // decides. Not sent, a failed save or an old Daemon: sent again.
            Err(e) if entry.on && e.code == "unknown_host" => (HostState::Stale, None),
            // A removal keeps its debt on every refusal.
            Err(_) => (HostState::Pending, None),
        }
    }

    /// Each Host's own report of `terminal`'s Control there (`ring.control list`): what
    /// another Desktop gave or removed included, so Control that survives shows even without
    /// this profile's file.
    pub fn control_report(
        &self,
        host: &str,
        terminal: Uuid,
    ) -> Result<Vec<RemoteControl>, RightsError> {
        let h = self.resolve(host)?;
        let holder = TerminalRef {
            host: Some(h.key.clone()),
            terminal,
        };
        let others: Vec<PortHost> = self
            .port
            .hosts()
            .into_iter()
            .filter(|g| g.key != h.key)
            .collect();
        Ok(std::thread::scope(|scope| {
            let jobs: Vec<_> = others
                .iter()
                .map(|g| {
                    let holder = &holder;
                    scope.spawn(move || {
                        let generation = self
                            .port
                            .ready(&g.id)
                            .and_then(|()| self.port.ring_control(&g.id, ControlChange::List))
                            .ok()
                            .and_then(|v| serde_json::from_value::<ControlHolders>(v).ok())
                            .map(|l| {
                                l.holders
                                    .into_iter()
                                    .find(|c| &c.holder == holder)
                                    .map(|c| c.generation)
                            });
                        RemoteControl {
                            key: g.key.clone(),
                            host: g.id.clone(),
                            name: g.name.clone(),
                            generation,
                        }
                    })
                })
                .collect();
            jobs.into_iter().filter_map(|j| j.join().ok()).collect()
        }))
    }

    // ── Delivery ──

    /// Deliver what is owed to Host `key`, if it is reachable: Control changes and Link
    /// removals. Answers whether the durable file changed.
    pub fn deliver_host(&self, key: &str) -> bool {
        let Some(g) = self.by_key(key) else {
            return false;
        };
        if self.port.ready(&g.id).is_err() {
            return false;
        }
        let before = self.store.state();
        for entry in &before.control {
            if entry.owes_host(key) {
                self.deliver_one(&g, entry);
            }
        }
        for r in before
            .removals
            .iter()
            .filter(|r| r.target.host.as_deref() == Some(key))
        {
            self.deliver_removal(&g, r);
        }
        self.store.state() != before
    }

    /// One owed Link removal (see the module notes): settled only by an authoritative read
    /// showing the slot removed at or after our revision; a slot moved by someone else's
    /// write is a conflict, kept and shown, never sent.
    fn deliver_removal(&self, g: &PortHost, r: &LinkRemoval) {
        let settle = |state: Option<(RemovalState, Option<String>)>| {
            let _ = self.store.update(|s| match state {
                None => s.removals.retain(|x| x.write.id != r.write.id),
                Some((st, err)) => {
                    if let Some(x) = s.removals.iter_mut().find(|x| x.write.id == r.write.id) {
                        x.state = st;
                        x.error = err;
                    }
                }
            });
        };
        let gone = |me: &Self| {
            settle(None);
            if let Some(h) = r.holder.host.as_deref().and_then(|k| me.by_key(k)) {
                if me.port.ready(&h.id).is_ok() {
                    let _ = me.port.term_rights(
                        &h.id,
                        r.holder.terminal,
                        RightsChange::LinkRemove {
                            target: r.target.clone(),
                        },
                    );
                }
            }
        };
        let slot = match self.read_slot(&g.id, r.target.terminal, &r.holder) {
            Ok(s) => s,
            Err(e) if e.code == "unknown_terminal" => return gone(self),
            Err(_) => return,
        };
        // No Link there (removed, by us or anyone): nothing is left to revoke.
        if slot.link.is_none() {
            return gone(self);
        }
        if slot.rev.rev != r.write.expect {
            if r.state != RemovalState::Conflict {
                settle(Some((
                    RemovalState::Conflict,
                    Some(format!("Agent access changed on {}", g.name)),
                )));
            }
            return;
        }
        match self.port.term_rights(
            &g.id,
            r.target.terminal,
            RightsChange::InboundRemove {
                holder: r.holder.clone(),
                write: r.write,
            },
        ) {
            Ok(_) => match self.read_slot(&g.id, r.target.terminal, &r.holder) {
                Ok(s) if s.link.is_none() && s.rev.rev > r.write.expect => gone(self),
                _ => {}
            },
            Err(e) if transient(&e) => {}
            Err(e) if e.code == "conflict" => {
                settle(Some((RemovalState::Conflict, Some(e.message))))
            }
            Err(e) => settle(Some((RemovalState::Failed, Some(e.message)))),
        }
    }

    /// Deliver to every Host something is owed to, one after the other (tests).
    pub fn deliver_pending(&self) -> bool {
        let mut changed = false;
        for key in self.store.state().owed_hosts() {
            changed |= self.deliver_host(&key);
        }
        changed
    }

    /// E1/E2 reconcile, delete-only: remove a Host's Control record of a Terminal on another
    /// Host only when the holder's Host, read authoritatively now, says that Terminal exists
    /// and holds no Control at that generation or above. A missing Terminal, missing rights
    /// or a Host that cannot be read is no negative. Answers how many records were removed.
    pub fn reconcile(&self) -> usize {
        let hosts = self.port.hosts();
        let mut removed = 0;
        for g in &hosts {
            if self.port.ready(&g.id).is_err() {
                continue;
            }
            let Some(list) = self
                .port
                .ring_control(&g.id, ControlChange::List)
                .ok()
                .and_then(|v| serde_json::from_value::<ControlHolders>(v).ok())
            else {
                continue;
            };
            for c in list.holders {
                let Some(h) = c
                    .holder
                    .host
                    .as_deref()
                    .and_then(|k| hosts.iter().find(|h| h.key == k))
                else {
                    continue;
                };
                if h.key == g.key || self.port.ready(&h.id).is_err() {
                    continue;
                }
                let Ok(Some(read)) = self.port.read_rights(&h.id, c.holder.terminal) else {
                    continue;
                };
                let negative =
                    !read.control.on || read.control.generation.is_some_and(|n| n < c.generation);
                if !negative {
                    continue;
                }
                let change = ControlChange::Remove {
                    holder: c.holder.clone(),
                    generation: c.generation,
                    at_ms: (self.now)(),
                };
                if self.port.ring_control(&g.id, change).is_ok() {
                    removed += 1;
                }
            }
        }
        removed
    }

    /// Everything owed, with Host names as this Desktop knows them, and any storage problem.
    pub fn view(&self) -> CrossView {
        let st = self.store.state();
        let hosts = self.port.hosts();
        CrossView {
            control: st
                .control
                .iter()
                .filter(|e| e.owes() || e.hosts.values().any(|s| *s == HostState::Stale))
                .map(|e| ControlView {
                    holder: e.holder.clone(),
                    on: e.on,
                    hosts: self
                        .host_states(e)
                        .into_iter()
                        .filter(|h| h.state != HostState::Done)
                        .collect(),
                    owed: e
                        .remove_first
                        .keys()
                        .map(|k| self.named(&hosts, k, HostState::Pending, None))
                        .collect(),
                })
                .collect(),
            removals: st
                .removals
                .iter()
                .map(|r| RemovalView {
                    holder: r.holder.clone(),
                    target: r.target.clone(),
                    target_name: r
                        .target
                        .host
                        .as_deref()
                        .and_then(|k| hosts.iter().find(|h| h.key == k))
                        .map(|h| h.name.clone())
                        .unwrap_or_default(),
                    at_ms: r.at_ms,
                    state: r.state,
                    error: r.error.clone(),
                })
                .collect(),
            error: self.store.error(),
        }
    }
}

impl<P: HostPort + 'static> CrossHost<P> {
    /// Start a delivery for every Host something is owed to and none runs for yet, each on
    /// its own thread: one slow Host holds up neither the others nor the next round.
    pub fn spawn_deliveries(self: &Arc<Self>) {
        for key in self.store.state().owed_hosts() {
            if !self.in_flight.lock().unwrap().insert(key.clone()) {
                continue;
            }
            let me = self.clone();
            let spawned = std::thread::Builder::new()
                .name("cross-host-deliver".into())
                .spawn({
                    let key = key.clone();
                    move || {
                        let changed = me.deliver_host(&key);
                        me.in_flight.lock().unwrap().remove(&key);
                        if changed {
                            let notify = me.notify.lock().unwrap().clone();
                            if let Some(f) = notify {
                                f();
                            }
                        }
                    }
                });
            if spawned.is_err() {
                self.in_flight.lock().unwrap().remove(&key);
            }
        }
    }
}

#[cfg(test)]
#[path = "cross_host_tests.rs"]
mod tests;
