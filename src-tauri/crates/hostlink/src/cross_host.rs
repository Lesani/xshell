//! Rights across Hosts, given by the person at this Desktop (slice 5 Part C, ADR-0023,
//! Lesani/xshell#177). The Desktop is connected to every Host of the Ring and is the only
//! party that writes a person's rights across Hosts:
//!
//! - **A Link H:T1 → G:T2.** G's record (T2's `inbound`) decides; H's (T1's `links`) is a
//!   display copy. Write G first with a conditional, idempotent write (E4, review P1), then
//!   H; if H fails, roll G back with a write that expects the revision G's write made (it
//!   never removes a newer grant). A lost answer is resolved by sending the same write again
//!   (G answers `unchanged` if it had landed) and, if that conflicts, by reading G's record:
//!   never by assuming. A rollback that cannot be done leaves the Link "half-linked" (G has
//!   it, H does not), which the dialog shows with a Remove button.
//! - **Control across Hosts of H:T1.** On: Control on H, then `ring.control set` with a
//!   generation on every other Host. Off: `ring.control remove` on every other Host, then
//!   Control off on H. A Host that cannot be reached keeps its change pending in a durable
//!   file of this Desktop and gets it when it is back (E1, E2): until a removal is delivered,
//!   T1 still holds Control on that Host ("removal not yet confirmed on <Host>"; the residual
//!   the ADR states).
//! - **A Link removal while G is offline** waits the same way: G's Link stays valid until G
//!   is back and takes the removal.
//!
//! Everything here is blocking and talks to the Hosts through [`HostPort`], so the sequences
//! are tested against fake Daemons that apply the protocol's own rules.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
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

/// What the sequences need from this Desktop's Host links.
pub trait HostPort: Send + Sync {
    /// Every Host of the Ring with a Daemon this Desktop knows (with a sign key), this
    /// computer's included.
    fn hosts(&self) -> Vec<PortHost>;
    /// Whether rights across Hosts can be sent to Host `id` now: `offline` when it is not
    /// connected, `update-needed` when its Daemon lacks `agent.control` or `agent.peer`.
    fn ready(&self, id: &str) -> Result<(), RightsError>;
    /// The Terminals of Host `id` with their rights, from its latest list (`None`: no list).
    fn terminals(&self, id: &str) -> Option<Vec<(Uuid, TerminalRights)>>;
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

/// The code of a refusal: the Link that a write leaves behind cannot be cleaned up.
pub const HALF_LINKED: &str = "half-linked";

// ── The durable file ──────────────────────────────────────────────────────

/// Where one Host stands with a Control change of this Desktop.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum HostState {
    /// The Host took it (`applied` / `unchanged`).
    Done,
    /// Not yet delivered (offline, update needed, or the answer was lost): sent when the
    /// Host is back.
    Pending,
    /// The Host refused a `set`: a newer Control change is there (`stale`), or it does not
    /// count the holder's Host as a member. Sent again only on the person's say-so.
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
    /// Hosts (sign key) that still owe the removal of an earlier generation when Control was
    /// turned on again before they took it: sent first, so the Links the holder gave under
    /// that generation go (E2).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub remove_first: BTreeMap<String, u64>,
}

/// A Link removal that waits for the target's Host.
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
    /// This Desktop had no list of the target's Host when the person removed it: the
    /// revision is read from the first list after the Host is back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_rev: bool,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct CrossState {
    #[serde(default)]
    pub control: Vec<ControlEntry>,
    #[serde(default)]
    pub removals: Vec<LinkRemoval>,
    /// The highest Control generation this Desktop gave or removed per holder
    /// (`<host key>/<terminal>`): a new one is always greater.
    #[serde(default)]
    pub generations: BTreeMap<String, u64>,
}

fn holder_key(h: &TerminalRef) -> String {
    format!("{}/{}", h.host.as_deref().unwrap_or(""), h.terminal)
}

impl CrossState {
    /// Whether anything waits for a Host.
    pub fn has_pending(&self) -> bool {
        !self.removals.is_empty()
            || self.control.iter().any(|e| {
                !e.remove_first.is_empty() || e.hosts.values().any(|s| *s == HostState::Pending)
            })
    }
    fn entry(&self, holder: &TerminalRef) -> Option<&ControlEntry> {
        self.control.iter().find(|e| &e.holder == holder)
    }
    fn put(&mut self, entry: ControlEntry) {
        let k = holder_key(&entry.holder);
        let g = self.generations.entry(k).or_default();
        *g = (*g).max(entry.generation);
        self.control.retain(|e| e.holder != entry.holder);
        self.control.push(entry);
    }
    /// A removal everywhere confirmed is forgotten (its generation is kept).
    fn prune(&mut self) {
        self.control
            .retain(|e| e.on || e.hosts.values().any(|s| *s == HostState::Pending));
    }
}

/// The durable file of what this Desktop still owes Hosts (Control changes, Link removals)
/// and the Control generations it used. Saved before anything is sent; read again before
/// every change (another window of this profile may have written it).
pub struct Store {
    path: Option<PathBuf>,
    st: Mutex<CrossState>,
}

impl Store {
    /// A store kept in `path` (created when first needed). An unreadable file starts empty.
    pub fn open(path: PathBuf) -> Store {
        let st = Self::load(&path).unwrap_or_default();
        Store {
            path: Some(path),
            st: Mutex::new(st),
        }
    }
    /// A store in memory only (tests).
    pub fn memory() -> Store {
        Store {
            path: None,
            st: Mutex::new(CrossState::default()),
        }
    }
    fn load(path: &PathBuf) -> Option<CrossState> {
        let bytes = std::fs::read(path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }
    pub fn state(&self) -> CrossState {
        let mut st = self.st.lock().unwrap();
        if let Some(p) = &self.path {
            if let Some(disk) = Self::load(p) {
                *st = disk;
            }
        }
        st.clone()
    }
    /// Change the state and save it before returning.
    pub fn update<R>(&self, f: impl FnOnce(&mut CrossState) -> R) -> Result<R, RightsError> {
        let mut st = self.st.lock().unwrap();
        if let Some(p) = &self.path {
            if let Some(disk) = Self::load(p) {
                *st = disk;
            }
        }
        let r = f(&mut st);
        if let Some(p) = &self.path {
            save(p, &st)
                .map_err(|e| rerr("failed", format!("cannot save {}: {e}", p.display())))?;
        }
        Ok(r)
    }
}

fn save(path: &PathBuf, st: &CrossState) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if st == &CrossState::default() {
        return match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    let tmp = path.with_extension("json.tmp");
    {
        use std::io::Write as _;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(st).map_err(std::io::Error::other)?)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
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

/// A person's change of a Link across Hosts.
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
    },
    #[serde(rename_all = "camelCase")]
    SetAnswer { answer_prompts: bool },
    /// Remove it (also a half-linked one, and a holder's copy G does not have).
    Remove,
}

/// How a Link change across Hosts ended, when it did not fail.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct LinkDone {
    /// The holder's Host did not take its part after the target's Host did (its display
    /// copy, or recording a request as given). The target's record is in effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder_error: Option<RightsError>,
    /// The removal waits until the target's Host is back; until then the Link stays valid.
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
}

/// What the dialog shows of the durable file: changes not confirmed everywhere.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct CrossView {
    pub control: Vec<ControlView>,
    pub removals: Vec<RemovalView>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ControlView {
    /// The holder; `host` = its Host's sign key.
    pub holder: TerminalRef,
    pub on: bool,
    pub hosts: Vec<HostControl>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemovalView {
    pub holder: TerminalRef,
    pub target: TerminalRef,
    pub target_name: String,
    pub at_ms: u64,
}

// ── The sequences ─────────────────────────────────────────────────────────

/// How often a write whose answer was lost is sent again before the outcome is reported as
/// unknown.
const WRITE_TRIES: usize = 3;
/// A Control record younger than this is never removed by a reconcile: the holder's Host's
/// list may not show Control yet.
pub const RECONCILE_GRACE_MS: u64 = 120_000;

pub struct CrossHost<P: HostPort> {
    pub port: P,
    pub store: Store,
    now: Box<dyn Fn() -> u64 + Send + Sync>,
    pause: Duration,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn inbound_of<'a>(r: &'a TerminalRights, holder: &TerminalRef) -> Option<&'a InboundLink> {
    r.inbound.iter().find(|l| &l.holder == holder)
}

impl<P: HostPort> CrossHost<P> {
    pub fn new(port: P, store: Store) -> Self {
        CrossHost {
            port,
            store,
            now: Box::new(now_ms),
            pause: Duration::from_millis(500),
        }
    }
    /// With a clock and no pause between retries (tests).
    pub fn with_clock(
        port: P,
        store: Store,
        now: impl Fn() -> u64 + Send + Sync + 'static,
    ) -> Self {
        CrossHost {
            port,
            store,
            now: Box::new(now),
            pause: Duration::ZERO,
        }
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

    /// T2's rights in G's latest list.
    fn listed(&self, g: &str, t2: Uuid) -> Option<TerminalRights> {
        self.port
            .terminals(g)?
            .into_iter()
            .find(|(t, _)| *t == t2)
            .map(|(_, r)| r)
    }
    /// The revision of `holder`'s slot on T2 as G's latest list shows it (P1): its inbound
    /// Link, else its tombstone, else 0.
    fn slot(&self, g: &str, t2: Uuid, holder: &TerminalRef) -> Revision {
        let Some(r) = self.listed(g, t2) else {
            return Revision::default();
        };
        if let Some(l) = inbound_of(&r, holder) {
            return Revision {
                rev: l.rev,
                write: l.write,
            };
        }
        r.removed
            .iter()
            .find(|t| &t.holder == holder)
            .map(|t| Revision {
                rev: t.rev,
                write: t.write,
            })
            .unwrap_or_default()
    }

    /// A conditional write on G (the target's Host), sent again with the same id while its
    /// answer is lost. A `conflict` after a lost answer, or an answer still unknown, is
    /// settled by G's record: the write landed when the slot names it.
    fn write_target(
        &self,
        g: &str,
        t2: Uuid,
        holder: &TerminalRef,
        change: RightsChange,
        write: Uuid,
    ) -> Result<TerminalRights, RightsError> {
        let landed = |me: &Self| {
            (me.slot(g, t2, holder).write == Some(write))
                .then(|| me.listed(g, t2).unwrap_or_default())
        };
        let mut lost: Option<RightsError> = None;
        for attempt in 0..WRITE_TRIES {
            if attempt > 0 && !self.pause.is_zero() {
                std::thread::sleep(self.pause);
            }
            match self.port.term_rights(g, t2, change.clone()) {
                Ok(r) => return Ok(r),
                Err(e) if uncertain(&e) => lost = Some(e),
                // Not sent this time; an earlier attempt may have landed.
                Err(e) if e.code == "offline" && lost.is_some() => {}
                Err(e) if e.code == "conflict" && lost.is_some() => {
                    return landed(self).ok_or(e);
                }
                Err(e) => return Err(e),
            }
        }
        landed(self).ok_or_else(|| {
            let e = lost.unwrap_or_else(|| rerr("indeterminate", "no answer"));
            rerr("indeterminate", e.message)
        })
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
            } => self.link_add(&h, &g, &holder, &target, answer_prompts, request),
            LinkChange::SetAnswer { answer_prompts } => {
                self.link_set_answer(&h, &g, &holder, &target, answer_prompts)
            }
            LinkChange::Remove => self.link_remove(&h, &g, &holder, &target),
        }
    }

    fn link_add(
        &self,
        h: &PortHost,
        g: &PortHost,
        holder: &TerminalRef,
        target: &TerminalRef,
        answer_prompts: bool,
        request: Option<Uuid>,
    ) -> Result<LinkDone, RightsError> {
        // Both Hosts first: nothing is written when either cannot take its part.
        self.port.ready(&g.id)?;
        self.port.ready(&h.id)?;
        let write = PeerWrite {
            id: Uuid::new_v4(),
            expect: self.slot(&g.id, target.terminal, holder).rev,
        };
        let rights = self.write_target(
            &g.id,
            target.terminal,
            holder,
            RightsChange::InboundAdd {
                holder: holder.clone(),
                answer_prompts,
                write,
            },
            write.id,
        )?;
        let made = inbound_of(&rights, holder)
            .map(|l| l.rev)
            .unwrap_or(write.expect + 1);
        let copy = match self.write_holder(
            &h.id,
            holder.terminal,
            RightsChange::LinkAdd {
                target: target.clone(),
                answer_prompts,
            },
        ) {
            // A copy left from before: make it say what G says.
            Err(e) if e.code == "already_held" => self.write_holder(
                &h.id,
                holder.terminal,
                RightsChange::LinkSetAnswer {
                    target: target.clone(),
                    answer_prompts,
                },
            ),
            r => r,
        };
        if let Err(e) = copy {
            return Err(self.roll_back_add(g, holder, target, made, e));
        }
        let mut done = LinkDone::default();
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

    /// Undo G's inbound Link after H refused its copy: only the revision G's write made is
    /// removed (a newer grant stays). The error to report: H's, or `half-linked`.
    fn roll_back_add(
        &self,
        g: &PortHost,
        holder: &TerminalRef,
        target: &TerminalRef,
        made: u64,
        cause: RightsError,
    ) -> RightsError {
        let back = PeerWrite {
            id: Uuid::new_v4(),
            expect: made,
        };
        match self.write_target(
            &g.id,
            target.terminal,
            holder,
            RightsChange::InboundRemove {
                holder: holder.clone(),
                write: back,
            },
            back.id,
        ) {
            Ok(_) => cause,
            Err(c) if c.code == "conflict" => cause,
            Err(c) => rerr(
                HALF_LINKED,
                format!(
                    "{} has the Link but its holder's Host refused it ({}: {}), and removing it \
                     failed ({}: {})",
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
    ) -> Result<LinkDone, RightsError> {
        self.port.ready(&g.id)?;
        self.port.ready(&h.id)?;
        let listed = self.listed(&g.id, target.terminal).unwrap_or_default();
        let Some(was) = inbound_of(&listed, holder).cloned() else {
            return Err(rerr(
                "not_found",
                format!("{} has no Link from this Terminal", g.name),
            ));
        };
        let write = PeerWrite {
            id: Uuid::new_v4(),
            expect: was.rev,
        };
        let rights = self.write_target(
            &g.id,
            target.terminal,
            holder,
            RightsChange::InboundSetAnswer {
                holder: holder.clone(),
                answer_prompts,
                write,
            },
            write.id,
        )?;
        let made = inbound_of(&rights, holder)
            .map(|l| l.rev)
            .unwrap_or(write.expect + 1);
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
            Err(e) => {
                let back = PeerWrite {
                    id: Uuid::new_v4(),
                    expect: made,
                };
                match self.write_target(
                    &g.id,
                    target.terminal,
                    holder,
                    RightsChange::InboundSetAnswer {
                        holder: holder.clone(),
                        answer_prompts: was.answer_prompts,
                        write: back,
                    },
                    back.id,
                ) {
                    Ok(_) => Err(e),
                    Err(c) if c.code == "conflict" => Err(e),
                    Err(c) => Err(rerr(
                        HALF_LINKED,
                        format!(
                            "{} lets the Link answer Permission Prompts but its holder's Host \
                             refused the change ({}: {}), and undoing it failed ({}: {})",
                            g.name, e.code, e.message, c.code, c.message
                        ),
                    )),
                }
            }
        }
    }

    fn link_remove(
        &self,
        h: &PortHost,
        g: &PortHost,
        holder: &TerminalRef,
        target: &TerminalRef,
    ) -> Result<LinkDone, RightsError> {
        let at = self.slot(&g.id, target.terminal, holder);
        let on_g = self
            .listed(&g.id, target.terminal)
            .is_some_and(|r| inbound_of(&r, holder).is_some());
        let mut done = LinkDone::default();
        match self.port.ready(&g.id) {
            Ok(()) => {}
            // G cannot take the removal now: it waits, durably, and the Link stays valid on
            // G until then.
            Err(e) if e.code == "offline" => {
                let unknown = self.listed(&g.id, target.terminal).is_none();
                if on_g || unknown {
                    self.queue_removal(holder, target, at.rev, unknown)?;
                    done.pending = true;
                    return Ok(done);
                }
            }
            Err(e) => return Err(e),
        }
        if on_g {
            let write = PeerWrite {
                id: Uuid::new_v4(),
                expect: at.rev,
            };
            match self.write_target(
                &g.id,
                target.terminal,
                holder,
                RightsChange::InboundRemove {
                    holder: holder.clone(),
                    write,
                },
                write.id,
            ) {
                Ok(_) => {}
                // Changed meanwhile: done if it is gone now, else the newer grant stays.
                Err(e) if e.code == "conflict" => {
                    let still = self
                        .listed(&g.id, target.terminal)
                        .is_some_and(|r| inbound_of(&r, holder).is_some());
                    if still {
                        return Err(e);
                    }
                }
                Err(e) if e.code == "offline" => {
                    self.queue_removal(holder, target, at.rev, false)?;
                    done.pending = true;
                    return Ok(done);
                }
                Err(e) if e.code == "unknown_terminal" => {}
                Err(e) => return Err(e),
            }
        }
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

    fn queue_removal(
        &self,
        holder: &TerminalRef,
        target: &TerminalRef,
        rev: u64,
        read_rev: bool,
    ) -> Result<(), RightsError> {
        let at_ms = (self.now)();
        self.store.update(|s| {
            s.removals
                .retain(|r| !(&r.holder == holder && &r.target == target));
            s.removals.push(LinkRemoval {
                holder: holder.clone(),
                target: target.clone(),
                write: PeerWrite {
                    id: Uuid::new_v4(),
                    expect: rev,
                },
                at_ms,
                read_rev,
            });
        })
    }

    // ── Control ──

    /// Turn Control of Terminal `terminal` on Host `host` on or off, on that Host and on every
    /// other Host of the Ring (the person confirmed turning it on).
    pub fn control(
        &self,
        host: &str,
        terminal: Uuid,
        on: bool,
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
        let now = (self.now)();
        if on {
            self.port
                .term_rights(&h.id, terminal, RightsChange::Control { on: true })?;
        }
        let last = self
            .store
            .state()
            .generations
            .get(&holder_key(&holder))
            .copied()
            .unwrap_or(0);
        let generation = if on {
            now.max(last + 1)
        } else {
            // Everything given so far, by this Desktop or another one (every Desktop picks
            // at most its own clock, or one more than what it saw).
            let listed = others
                .iter()
                .filter(|g| self.port.ready(&g.id).is_ok())
                .filter_map(|g| self.port.ring_control(&g.id, ControlChange::List).ok())
                .filter_map(|v| serde_json::from_value::<ControlHolders>(v).ok())
                .flat_map(|l| l.holders)
                .filter(|c| c.holder == holder)
                .map(|c| c.generation)
                .max()
                .unwrap_or(0);
            now.max(last).max(listed)
        };
        // Removals still owed from an earlier "off" go first.
        let remove_first = self
            .store
            .state()
            .entry(&holder)
            .map(|e| {
                let mut owed = e.remove_first.clone();
                if !e.on {
                    for (k, s) in &e.hosts {
                        if *s == HostState::Pending {
                            owed.insert(k.clone(), e.generation);
                        }
                    }
                }
                owed
            })
            .unwrap_or_default();
        let mut entry = ControlEntry {
            holder: holder.clone(),
            on,
            generation,
            at_ms: now,
            hosts: others
                .iter()
                .map(|g| (g.key.clone(), HostState::Pending))
                .collect(),
            remove_first: if on { remove_first } else { BTreeMap::new() },
        };
        // Durable before anything is sent (E1): a removal not delivered stays owed.
        self.store.update(|s| s.put(entry.clone()))?;
        for g in &others {
            let (state, removed) = self.deliver_control(g, &entry);
            entry.hosts.insert(g.key.clone(), state);
            if removed {
                entry.remove_first.remove(&g.key);
            }
        }
        self.store.update(|s| {
            if s.entry(&holder).map(|e| e.generation) == Some(generation) {
                s.put(entry.clone());
            }
        })?;
        if !on {
            self.port
                .term_rights(&h.id, terminal, RightsChange::Control { on: false })?;
            self.store.update(CrossState::prune)?;
        }
        Ok(self.report(&entry))
    }

    fn report(&self, e: &ControlEntry) -> ControlReport {
        ControlReport {
            on: e.on,
            generation: e.generation,
            hosts: self.host_states(e),
        }
    }

    fn host_states(&self, e: &ControlEntry) -> Vec<HostControl> {
        let hosts = self.port.hosts();
        e.hosts
            .iter()
            .map(|(key, state)| {
                let h = hosts.iter().find(|h| &h.key == key);
                HostControl {
                    key: key.clone(),
                    host: h.map(|h| h.id.clone()),
                    name: h.map(|h| h.name.clone()).unwrap_or_default(),
                    state: *state,
                }
            })
            .collect()
    }

    /// Send `entry`'s change to Host `g` now (after a removal it still owes): where `g`
    /// stands afterwards, and whether that owed removal was delivered.
    fn deliver_control(&self, g: &PortHost, entry: &ControlEntry) -> (HostState, bool) {
        if self.port.ready(&g.id).is_err() {
            return (HostState::Pending, false);
        }
        let mut removed = false;
        if let Some(&old) = entry.remove_first.get(&g.key) {
            let r = self.port.ring_control(
                &g.id,
                ControlChange::Remove {
                    holder: entry.holder.clone(),
                    generation: old,
                    at_ms: entry.at_ms,
                },
            );
            match r {
                Err(e) if uncertain(&e) || e.code == "offline" || e.code == "busy" => {
                    return (HostState::Pending, false)
                }
                _ => removed = true,
            }
        }
        (self.send_control(g, entry), removed)
    }

    fn send_control(&self, g: &PortHost, entry: &ControlEntry) -> HostState {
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
        match self.port.ring_control(&g.id, change) {
            Ok(v) => match serde_json::from_value::<ControlAnswer>(v).map(|a| a.outcome) {
                Ok(ControlOutcome::Applied | ControlOutcome::Unchanged) => HostState::Done,
                // A newer generation is there (another Desktop's): a removal still ran its
                // cleanup of everything up to ours.
                Ok(ControlOutcome::Stale) if !entry.on => HostState::Done,
                Ok(ControlOutcome::Stale) => HostState::Stale,
                Err(_) => HostState::Pending,
            },
            Err(e) if uncertain(&e) || e.code == "offline" || e.code == "busy" => {
                HostState::Pending
            }
            // A Daemon without rights across Hosts holds no Control of another Host's
            // Terminal: nothing to remove; a `set` waits for its update.
            Err(e) if e.code == "update-needed" => {
                if entry.on {
                    HostState::Pending
                } else {
                    HostState::Done
                }
            }
            Err(_) if !entry.on => HostState::Done,
            Err(_) => HostState::Stale,
        }
    }

    /// Deliver what waits for Hosts that are back (after a reconnect, also after this
    /// Desktop restarted: the file is durable). Answers whether the file changed.
    pub fn deliver_pending(&self) -> Result<bool, RightsError> {
        let st = self.store.state();
        if !st.has_pending() {
            return Ok(false);
        }
        let mut changed = false;
        for entry in &st.control {
            for (key, state) in &entry.hosts {
                if *state != HostState::Pending {
                    continue;
                }
                let Some(g) = self.by_key(key) else { continue };
                if self.port.ready(&g.id).is_err() {
                    continue;
                }
                let (next, removed) = self.deliver_control(&g, entry);
                if next == HostState::Pending && !removed {
                    continue;
                }
                changed = true;
                let (holder, generation) = (entry.holder.clone(), entry.generation);
                self.store.update(|s| {
                    if let Some(e) = s
                        .control
                        .iter_mut()
                        .find(|e| e.holder == holder && e.generation == generation)
                    {
                        e.hosts.insert(g.key.clone(), next);
                        if removed {
                            e.remove_first.remove(&g.key);
                        }
                    }
                    s.prune();
                })?;
            }
        }
        for r in &st.removals {
            let Some(g) = r.target.host.as_deref().and_then(|k| self.by_key(k)) else {
                continue;
            };
            if self.port.ready(&g.id).is_err() {
                continue;
            }
            let mut write = r.write;
            let outcome = if r.read_rev {
                match self.listed(&g.id, r.target.terminal) {
                    // No list yet: try again next round.
                    None if self.port.terminals(&g.id).is_none() => continue,
                    Some(l) if inbound_of(&l, &r.holder).is_some() => {
                        write.expect = self.slot(&g.id, r.target.terminal, &r.holder).rev;
                        self.port.term_rights(
                            &g.id,
                            r.target.terminal,
                            RightsChange::InboundRemove {
                                holder: r.holder.clone(),
                                write,
                            },
                        )
                    }
                    // G has no such Link (or no such Terminal): nothing to remove there.
                    _ => Ok(TerminalRights::default()),
                }
            } else {
                self.port.term_rights(
                    &g.id,
                    r.target.terminal,
                    RightsChange::InboundRemove {
                        holder: r.holder.clone(),
                        write,
                    },
                )
            };
            match &outcome {
                Err(e) if uncertain(e) || e.code == "offline" || e.code == "busy" => continue,
                // Done, or G's record moved on (a newer grant stays), or it is gone.
                _ => {}
            }
            changed = true;
            let done = r.clone();
            self.store.update(|s| s.removals.retain(|x| x != &done))?;
            if let Some(h) = r.holder.host.as_deref().and_then(|k| self.by_key(k)) {
                if self.port.ready(&h.id).is_ok() {
                    let _ = self.port.term_rights(
                        &h.id,
                        r.holder.terminal,
                        RightsChange::LinkRemove {
                            target: r.target.clone(),
                        },
                    );
                }
            }
        }
        Ok(changed)
    }

    /// E1/E2 reconcile, delete-only: on every Host this Desktop reaches, remove Control of a
    /// Terminal on another Host when that Host answers that the Terminal does not hold
    /// Control (its list shows it without Control, or no longer lists it). Never adds, and
    /// never acts on missing data (Host offline, no list) or on a record younger than
    /// [`RECONCILE_GRACE_MS`]. Answers how many records were removed.
    pub fn reconcile(&self) -> usize {
        let now = (self.now)();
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
                if now.saturating_sub(c.at_ms) < RECONCILE_GRACE_MS {
                    continue;
                }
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
                let Some(terminals) = self.port.terminals(&h.id) else {
                    continue;
                };
                let holds = terminals
                    .iter()
                    .find(|(t, _)| *t == c.holder.terminal)
                    .map(|(_, r)| r.control);
                if holds == Some(true) {
                    continue;
                }
                let change = ControlChange::Remove {
                    holder: c.holder.clone(),
                    generation: c.generation,
                    at_ms: now,
                };
                if self.port.ring_control(&g.id, change).is_ok() {
                    removed += 1;
                }
            }
        }
        removed
    }

    /// The changes not yet confirmed everywhere, with Host names as this Desktop knows them.
    pub fn view(&self) -> CrossView {
        let st = self.store.state();
        let hosts = self.port.hosts();
        CrossView {
            control: st
                .control
                .iter()
                .filter(|e| e.hosts.values().any(|s| *s != HostState::Done))
                .map(|e| ControlView {
                    holder: e.holder.clone(),
                    on: e.on,
                    hosts: self
                        .host_states(e)
                        .into_iter()
                        .filter(|h| h.state != HostState::Done)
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
                })
                .collect(),
        }
    }
}

#[cfg(test)]
#[path = "cross_host_tests.rs"]
mod tests;
