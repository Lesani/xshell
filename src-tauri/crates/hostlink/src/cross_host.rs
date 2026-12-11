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
//! - **A removal that finds no Link** still writes a conditional tombstone at the revision
//!   it read, so an earlier Add whose answer was lost cannot land after it.
//! - **Control across Hosts of H:T1 rests on H**, the single source of truth (capability
//!   `term.control.debt`). H issues the generation when Control is turned on, and when it is
//!   turned off (by anyone: this Desktop, another one, a Mobile) H records the removal as
//!   owed to every other Host. Every Desktop spreads H's **current** generation to every Host
//!   that does not report it ([`CrossHost::spread`], each tick and at once after this
//!   Desktop's Control on), whoever turned Control on: it delivers the removals H owes that
//!   Host first, then registers the destination on H (`term.control.sent`, refused unless
//!   Control is on there at exactly that generation), then sends the `set`. Off: Control off
//!   on H, then every removal H owes is delivered (`ring.control remove` there, then
//!   `term.control.removed` on H); turning it on again never clears a debt. Nothing of
//!   Control is kept here.
//! - **The durable file** holds only Link removals owed to a target Host. Without it (no
//!   app-data directory) a change that may need it is refused.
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
    ControlAnswer, ControlChange, ControlHolders, ControlOutcome, HeldControl, OwedRemoval,
    PeerWrite, Revision,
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

/// An authoritative, current read of one Terminal's rights on its Host: its Links and
/// inbound Links with their revisions and the write ids that made them, the tombstoned
/// slots, and the Control across Hosts its Host keeps for it (`held`: absent when the Host
/// does not report it).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct RightsRead {
    pub rights: TerminalRights,
    pub held: Option<HeldControl>,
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
        Ok(RightsRead {
            rights,
            held: read.held_control,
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
    /// `term.control.removed` on Host `id`: the removal of Control of its Terminal `terminal`
    /// that it owed Host `host` (sign key) was delivered there. Answers whether it cleared.
    fn control_removed(
        &self,
        id: &str,
        terminal: Uuid,
        host: &str,
        generation: u64,
    ) -> Result<bool, RightsError>;
    /// `term.control.sent` on Host `id` (the holder's Host): a `set` of its Terminal
    /// `terminal`'s Control at `generation` is about to go to Host `host` (sign key). Refused
    /// unless Control is on there at exactly that generation and `host` is a member it owes
    /// removals to.
    fn control_sent(
        &self,
        id: &str,
        terminal: Uuid,
        host: &str,
        generation: u64,
    ) -> Result<(), RightsError>;
    /// The agent Terminals Host `id` lists now: only which ones to read (never a decision).
    fn terminals(&self, id: &str) -> Vec<Uuid>;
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

/// Whether a Host's own report (`list`) says it will not take `holder`'s Control at
/// `generation`: it removed that one or a newer one, or the holder was closed there.
fn blocks(list: &ControlHolders, holder: &TerminalRef, generation: u64) -> bool {
    list.removed
        .iter()
        .any(|c| &c.holder == holder && (c.closed || c.generation >= generation))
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

/// Where one Host stands with a Control change.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum HostState {
    /// The Host took it: for a removal, it acknowledged and H's debt for it is cleared.
    Done,
    /// Not yet taken (offline, update needed, a refusal, H does not count it as a member yet,
    /// or the answer was lost): spread again every tick while H keeps that generation.
    Pending,
    /// A `set` blocked there by a newer change, a closed holder or a refused membership, or
    /// one H no longer has in force; or a removal after which the Host still reports Control
    /// (a newer generation): shown.
    Stale,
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
    pub removals: Vec<LinkRemoval>,
}

impl CrossState {
    /// The Hosts (sign keys) something is owed to.
    pub fn owed_hosts(&self) -> BTreeSet<String> {
        self.removals
            .iter()
            .filter_map(|r| r.target.host.clone())
            .collect()
    }
    pub fn has_pending(&self) -> bool {
        !self.owed_hosts().is_empty()
    }
}

/// The durable file of what this Desktop still owes Hosts and they cannot keep themselves
/// (Link removals). Saved before anything is sent. Writes from every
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
    /// No store, because the durable one is not available (`why`): reported to the dialog,
    /// and every change that would need it is refused (fail closed, [`Store::available`]).
    pub fn unsaved(why: String) -> Store {
        let s = Store::memory();
        s.set_error(Some(why));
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
    /// Whether what is owed can be kept: refused (`save_failed`, the reason) when the
    /// durable store is not available at all ([`Store::unsaved`]).
    pub fn available(&self) -> Result<(), RightsError> {
        match (&self.path, self.error()) {
            (None, Some(why)) => Err(rerr(
                "save_failed",
                format!("xshell cannot keep pending changes: {why}"),
            )),
            _ => Ok(()),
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
                // Windows refuses to create a lock file another window just removed while
                // its delete is still pending: busy, like one that exists.
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists || busy(&e) => {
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
        self.available()?;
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

/// Windows' transient sharing refusal (a file being deleted, or still open in a virus scan or
/// another window's read): worth a short retry. Never on Unix.
fn busy(e: &std::io::Error) -> bool {
    cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied
}

/// `std::fs::rename`, retried for up to a second while Windows reports the target busy.
fn replace(from: &Path, to: &Path) -> std::io::Result<()> {
    let start = std::time::Instant::now();
    loop {
        match std::fs::rename(from, to) {
            Err(e) if busy(&e) && start.elapsed() < Duration::from_secs(1) => {
                std::thread::sleep(Duration::from_millis(10))
            }
            r => return r,
        }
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
        drop(f);
        replace(&tmp, path)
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
    /// That Host will not take the generation its holder's Host keeps now: it removed that
    /// one or a newer one, or the holder was closed there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub blocked: bool,
}

/// What the dialog shows of the durable file: everything still owed, whether or not a row
/// for it is on screen.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct CrossView {
    pub removals: Vec<RemovalView>,
    /// A storage problem: what is owed may not be kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The dialog's view of one Terminal's Control across Hosts ([`CrossHost::control_report`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ControlStatus {
    /// What its Host keeps; absent when it could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<HeldView>,
    /// Each other Host's own report.
    pub hosts: Vec<RemoteControl>,
}

/// [`HeldControl`] with Host names: `owed` = the Hosts its Host still owes a removal.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HeldView {
    pub on: bool,
    pub generation: u64,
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
                // The grant completes onto exactly the Link its confirmation showed (last
                // review, G): its revision is required, and checked again before the request
                // is recorded as given.
                if seen != Some(slot.rev.rev) {
                    return Err(changed(&g.name));
                }
                let mut made = slot.rev;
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
                    made = Revision {
                        rev: write.expect + 1,
                        write: Some(write.id),
                    };
                }
                if let Err(e) =
                    self.copy_on_holder(&h.id, holder, target, answer_prompts || l.answer_prompts)
                {
                    done.holder_error = Some(e);
                }
                let now = self.read_slot(&g.id, target.terminal, holder)?;
                if now.link.is_none() || now.rev != made {
                    return Err(changed(&g.name));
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
        // A removal may have to be owed: refused when nothing could keep it (fail closed).
        self.store.available()?;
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
        if let Some(slot) = slot.clone().filter(|s| s.link.is_some()) {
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
        } else if let Some(slot) = slot {
            // No Link on G: an Add whose answer was lost may still arrive. A tombstone fences it
            // before the removal counts as done, at the revision the person saw only (never one
            // the slot moved to since: last review, E).
            if seen.is_some_and(|s| s != slot.rev.rev) {
                return Err(changed(&g.name));
            }
            if let Err((write, e)) = self.fence(g, holder, target, &slot) {
                let state = if e.code == "conflict" {
                    RemovalState::Conflict
                } else if transient(&e) {
                    RemovalState::Pending
                } else {
                    RemovalState::Failed
                };
                self.owe_removal_write(holder, target, write, state, Some(e.message))?;
                done.pending = true;
                return Ok(done);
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

    /// A conditional tombstone on an empty slot at the revision `slot` was read at (our
    /// tombstone there already counts). The write it sent, and why it did not settle.
    fn fence(
        &self,
        g: &PortHost,
        holder: &TerminalRef,
        target: &TerminalRef,
        slot: &Slot,
    ) -> Result<(), (PeerWrite, RightsError)> {
        let write = PeerWrite {
            id: Uuid::new_v4(),
            expect: slot.rev.rev,
        };
        self.write_target(
            &g.id,
            target.terminal,
            holder,
            RightsChange::InboundRemove {
                holder: holder.clone(),
                write,
            },
            write,
        )
        .map_err(|e| (write, e))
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

    /// What H keeps of `holder`'s Control across Hosts, read authoritatively now. A Host
    /// that does not report it cannot take Control across Hosts (`update-needed`).
    fn held(&self, h: &PortHost, holder: &TerminalRef) -> Result<HeldControl, RightsError> {
        match self.port.read_rights(&h.id, holder.terminal)? {
            Some(r) => r.held.ok_or_else(|| {
                rerr(
                    crate::RightsError::UPDATE_NEEDED,
                    format!("{} needs an update for Control across Hosts", h.name),
                )
            }),
            None => Err(rerr(
                "unknown_terminal",
                format!("{} has no Terminal {}", h.name, holder.terminal),
            )),
        }
    }

    fn others(&self, h: &PortHost) -> Vec<PortHost> {
        self.port
            .hosts()
            .into_iter()
            .filter(|g| g.key != h.key)
            .collect()
    }

    /// Turn Control of Terminal `terminal` on Host `host` on or off, on that Host and on every
    /// other Host of the Ring (the person confirmed turning it on). With `request`, turning
    /// it on grants that Control request of the Terminal. On: Control on H, then H's
    /// generation is spread to every other Host at once ([`Self::spread_to`]); a Host not
    /// reached now gets it at a later tick from any Desktop. Off: Control off on H (it owes
    /// the removal to every other Host), then every removal H owes is delivered.
    pub fn control(
        &self,
        host: &str,
        terminal: Uuid,
        on: bool,
        request: Option<Uuid>,
    ) -> Result<ControlReport, RightsError> {
        let h = self.resolve(host)?;
        self.port.ready(&h.id)?;
        let holder = TerminalRef {
            host: Some(h.key.clone()),
            terminal,
        };
        let others = self.others(&h);
        // A holder's Host that cannot keep Control across Hosts takes no change of it.
        self.held(&h, &holder)?;
        if !on {
            // H records the removal as owed to every other Host before it turns the flag off.
            self.port
                .term_rights(&h.id, terminal, RightsChange::Control { on: false })?;
            let held = self.held(&h, &holder)?;
            let states = std::thread::scope(|scope| {
                let jobs: Vec<_> = others
                    .iter()
                    .map(|g| {
                        let (h, holder, held) = (&h, &holder, &held);
                        scope.spawn(move || (g.key.clone(), self.deliver_owed(h, g, holder, held)))
                    })
                    .collect();
                jobs.into_iter()
                    .filter_map(|j| j.join().ok())
                    .collect::<BTreeMap<_, _>>()
            });
            return Ok(ControlReport {
                on: false,
                generation: held.removed_generation,
                hosts: self.named_states(&states),
            });
        }
        let change = match request {
            Some(request) => RightsChange::Grant {
                request,
                target: None,
                answer_prompts: false,
            },
            None => RightsChange::Control { on: true },
        };
        // Nothing is kept here: a lost answer is settled by the next tick, which spreads
        // whatever H has in force.
        self.port.term_rights(&h.id, terminal, change)?;
        let held = self.held(&h, &holder)?;
        if !held.on || held.generation == 0 {
            return Err(changed(&h.name));
        }
        let generation = held.generation;
        let states = std::thread::scope(|scope| {
            let jobs: Vec<_> = others
                .iter()
                .map(|g| {
                    let (h, holder, held) = (&h, &holder, &held);
                    scope.spawn(move || {
                        (
                            g.key.clone(),
                            (self.spread_to(h, g, holder, held, None), None),
                        )
                    })
                })
                .collect();
            jobs.into_iter()
                .filter_map(|j| j.join().ok())
                .collect::<BTreeMap<_, _>>()
        });
        Ok(ControlReport {
            on: true,
            generation,
            hosts: self.named_states(&states),
        })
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

    fn named_states(
        &self,
        states: &BTreeMap<String, (HostState, Option<u64>)>,
    ) -> Vec<HostControl> {
        let hosts = self.port.hosts();
        states
            .iter()
            .map(|(key, (state, surviving))| self.named(&hosts, key, *state, *surviving))
            .collect()
    }

    /// Deliver every removal H owes Host `g` for `holder`: `ring.control remove` there, then
    /// `term.control.removed` on H. Where `g` stands afterwards, and a generation it still
    /// reports.
    fn deliver_owed(
        &self,
        h: &PortHost,
        g: &PortHost,
        holder: &TerminalRef,
        held: &HeldControl,
    ) -> (HostState, Option<u64>) {
        let owed: Vec<&OwedRemoval> = held.owed.iter().filter(|o| o.host == g.key).collect();
        if owed.is_empty() {
            return (HostState::Done, None);
        }
        if self.port.ready(&g.id).is_err() {
            return (HostState::Pending, None);
        }
        let mut surviving = None;
        for o in owed {
            let answer = self
                .port
                .ring_control(
                    &g.id,
                    ControlChange::Remove {
                        holder: holder.clone(),
                        generation: o.generation,
                        at_ms: (self.now)(),
                    },
                )
                .and_then(|v| {
                    serde_json::from_value::<ControlAnswer>(v)
                        .map_err(|e| rerr("failed", format!("unreadable answer: {e}")))
                });
            // Applied, unchanged or stale: G ran its cleanup for that generation. Anything
            // else keeps the debt on H.
            let Ok(a) = answer else {
                return (HostState::Pending, None);
            };
            surviving = a.current.map(|c| c.generation).or(surviving);
            if self
                .port
                .control_removed(&h.id, holder.terminal, &g.key, o.generation)
                .is_err()
            {
                return (HostState::Pending, surviving);
            }
        }
        match surviving {
            Some(n) if !held.on || n != held.generation => (HostState::Stale, Some(n)),
            _ => (HostState::Done, None),
        }
    }

    /// Spread H's generation in force (`held`, just read) to Host `g`: the removals H owes `g`
    /// first; then the destination is registered on H (`term.control.sent`, refused unless
    /// Control is on there at exactly that generation: H is reread right before the Set);
    /// then the `set`. `there`: what `g` reported of the holder this round (`Some(true)`: it
    /// already holds that generation). Where `g` stands afterwards.
    fn spread_to(
        &self,
        h: &PortHost,
        g: &PortHost,
        holder: &TerminalRef,
        held: &HeldControl,
        there: Option<bool>,
    ) -> HostState {
        if !held.on || held.generation == 0 {
            return HostState::Stale;
        }
        if self.port.ready(&g.id).is_err() {
            return HostState::Pending;
        }
        // Turning Control on again never clears an owed removal: it goes first.
        let (owed, _) = self.deliver_owed(h, g, holder, held);
        if owed == HostState::Pending {
            return HostState::Pending;
        }
        if there == Some(true) {
            return HostState::Done;
        }
        let generation = held.generation;
        match self
            .port
            .control_sent(&h.id, holder.terminal, &g.key, generation)
        {
            Ok(()) => {}
            // H does not have that generation in force any more: never sent.
            Err(e) if e.code == "conflict" => return HostState::Stale,
            // H does not count `g` as a member yet (or could not be asked): later.
            Err(_) => return HostState::Pending,
        }
        let answer = self
            .port
            .ring_control(
                &g.id,
                ControlChange::Set {
                    holder: holder.clone(),
                    generation,
                },
            )
            .and_then(|v| {
                serde_json::from_value::<ControlAnswer>(v)
                    .map_err(|e| rerr("failed", format!("unreadable answer: {e}")))
            });
        match answer {
            Ok(a) => match a.outcome {
                ControlOutcome::Applied | ControlOutcome::Unchanged => HostState::Done,
                ControlOutcome::Stale => HostState::Stale,
            },
            // A Set refused for good (the holder's Host is no member there): shown. Not sent,
            // a failed save or an old Daemon: spread again at the next tick.
            Err(e) if e.code == "unknown_host" => HostState::Stale,
            Err(_) => HostState::Pending,
        }
    }

    /// The dialog's view of `terminal`'s Control across Hosts: what its Host keeps (on, the
    /// generation, the removals it still owes, whoever turned it off) and each other Host's
    /// own report (`ring.control list`), whoever gave it.
    pub fn control_report(&self, host: &str, terminal: Uuid) -> Result<ControlStatus, RightsError> {
        let h = self.resolve(host)?;
        let holder = TerminalRef {
            host: Some(h.key.clone()),
            terminal,
        };
        let others = self.others(&h);
        let hosts = self.port.hosts();
        let held = self
            .port
            .ready(&h.id)
            .and_then(|()| self.held(&h, &holder))
            .ok()
            .map(|c| HeldView {
                on: c.on,
                generation: c.generation,
                owed: c
                    .owed
                    .iter()
                    .map(|o| self.named(&hosts, &o.host, HostState::Pending, None))
                    .collect(),
            });
        // The generation in force on H, which the other Hosts are expected to report.
        let held_gen = held.as_ref().filter(|c| c.on).map(|c| c.generation);
        let remote = std::thread::scope(|scope| {
            let jobs: Vec<_> = others
                .iter()
                .map(|g| {
                    let holder = &holder;
                    scope.spawn(move || {
                        let list = self
                            .port
                            .ready(&g.id)
                            .and_then(|()| self.port.ring_control(&g.id, ControlChange::List))
                            .ok()
                            .and_then(|v| serde_json::from_value::<ControlHolders>(v).ok());
                        let blocked = match (&list, held_gen) {
                            (Some(l), Some(n)) => blocks(l, holder, n),
                            _ => false,
                        };
                        let generation = list.map(|l| {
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
                            blocked,
                        }
                    })
                })
                .collect();
            jobs.into_iter().filter_map(|j| j.join().ok()).collect()
        });
        Ok(ControlStatus {
            held,
            hosts: remote,
        })
    }

    // ── Delivery ──

    /// Deliver the Link removals owed to Host `key`, if it is reachable. Answers whether the
    /// durable file changed.
    pub fn deliver_host(&self, key: &str) -> bool {
        let Some(g) = self.by_key(key) else {
            return false;
        };
        if self.port.ready(&g.id).is_err() {
            return false;
        }
        let before = self.store.state();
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
        // Our removal landed: settled.
        if slot.link.is_none() && slot.rev.write == Some(r.write.id) {
            return gone(self);
        }
        // The slot moved since the person removed the Link: never rebased onto the revision
        // there now (an empty one may be fenced against someone else's fresh Add); kept as a
        // conflict and shown (last review, E). When neither Host has the Link any more, both
        // records agree there is nothing to remove or show, and it goes without a write.
        if slot.rev.rev != r.write.expect {
            if slot.link.is_none() && self.holder_copy(r) == Some(false) {
                settle(None);
                return;
            }
            if r.state != RemovalState::Conflict {
                settle(Some((
                    RemovalState::Conflict,
                    Some(format!("Agent access changed on {}", g.name)),
                )));
            }
            return;
        }
        // At the revision the person saw: our write (on an empty slot, the fence at exactly
        // that revision).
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

    /// Whether the holder's Host, read authoritatively now, still keeps its display copy of
    /// `r`'s Link (`None`: it could not be read).
    fn holder_copy(&self, r: &LinkRemoval) -> Option<bool> {
        let h = r.holder.host.as_deref().and_then(|k| self.by_key(k))?;
        match self.port.read_rights(&h.id, r.holder.terminal) {
            Ok(Some(read)) => Some(read.rights.links.iter().any(|l| l.target == r.target)),
            Ok(None) => Some(false),
            Err(_) => None,
        }
    }

    /// One tick of Control across Hosts, whoever changed it (this Desktop, another one, a
    /// Mobile, the user on the agent surface): each reachable Host's agent Terminals are read
    /// authoritatively; every removal H says it owes a reachable Host is delivered, and the
    /// generation H has in force is spread to every reachable Host that does not report it
    /// ([`Self::spread_to`]). Two Desktops doing this at once is harmless: a `set` of the same
    /// generation is `unchanged`, a removal already taken is too. Answers how many Hosts took
    /// something.
    pub fn deliver_held(&self) -> usize {
        let hosts = self.port.hosts();
        // Each Host's own report, read once per tick: who holds which generation there, and
        // which generations it removed (a Set at or below one is never taken).
        let reports: BTreeMap<String, Option<ControlHolders>> = hosts
            .iter()
            .map(|g| {
                let list = self
                    .port
                    .ready(&g.id)
                    .and_then(|()| self.port.ring_control(&g.id, ControlChange::List))
                    .ok()
                    .and_then(|v| serde_json::from_value::<ControlHolders>(v).ok());
                (g.key.clone(), list)
            })
            .collect();
        let mut delivered = 0;
        for h in &hosts {
            if self.port.ready(&h.id).is_err() {
                continue;
            }
            for terminal in self.port.terminals(&h.id) {
                let holder = TerminalRef {
                    host: Some(h.key.clone()),
                    terminal,
                };
                let Ok(held) = self.held(h, &holder) else {
                    continue;
                };
                let targets: Vec<(&PortHost, Option<bool>)> = hosts
                    .iter()
                    .filter(|g| g.key != h.key)
                    .filter_map(|g| {
                        let owed = held.owed.iter().any(|o| o.host == g.key);
                        let spread = held.on && held.generation > 0;
                        let report = reports.get(&g.key).and_then(|r| r.as_ref());
                        let there = report.map(|l| {
                            l.holders
                                .iter()
                                .any(|c| c.holder == holder && c.generation == held.generation)
                        });
                        let blocked = report.is_some_and(|l| blocks(l, &holder, held.generation));
                        let wanted = spread && there != Some(true) && !blocked;
                        (owed || wanted).then_some((g, if wanted { there } else { Some(true) }))
                    })
                    .collect();
                if targets.is_empty() {
                    continue;
                }
                // One Host after another would let a slow one hold up the rest.
                let took = std::thread::scope(|scope| {
                    let jobs: Vec<_> = targets
                        .iter()
                        .map(|(g, there)| {
                            let (holder, held) = (&holder, &held);
                            scope.spawn(move || {
                                if held.on && held.generation > 0 {
                                    self.spread_to(h, g, holder, held, *there)
                                } else {
                                    self.deliver_owed(h, g, holder, held).0
                                }
                            })
                        })
                        .collect();
                    jobs.into_iter()
                        .filter_map(|j| j.join().ok())
                        .filter(|s| *s != HostState::Pending)
                        .count()
                });
                delivered += took;
            }
        }
        delivered
    }

    /// Spread Control in force and deliver owed removals once (an alias of
    /// [`Self::deliver_held`] under the name of what it mostly does).
    pub fn spread(&self) -> usize {
        self.deliver_held()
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
                // H keeps the generation it issued: a record of another one, or of Control H
                // has off, is not in force. A read without it is no negative.
                let Some(held) = read.held else {
                    continue;
                };
                let negative = !held.on || held.generation != c.generation;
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
