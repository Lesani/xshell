//! Rights across Hosts on this Host (slice 5, ADR-0023 "Daemons meet as Peers").
//!
//! As the target's Host (G) this Host keeps, and alone decides on:
//! - inbound Links whose holder is on another Host, in the target Terminal's record
//!   (`TerminalRights.inbound` with `holder.host`), each with a revision that survives its
//!   removal (`TerminalRights.removed`): every write names the revision it expects
//!   ([`inbound_add`], [`inbound_set_answer`], [`inbound_remove`]; review P1, E4);
//! - Control of other Hosts' Terminals as this Host knows it ([`PeerState::control`]): a
//!   durable record per holder with a generation (E1, E2), changed by a person only
//!   (`ring.control`, [`ring_control`]) or removed by the holder's own Host (`peer.forget`).
//!   A removal of generation N drops every Link that holder gave under a generation <= N,
//!   whatever the outcome (review P2).
//!
//! As the holder's Host (H) it keeps cleanup it owes other Hosts ([`PeerState::owed`]):
//! the Terminals closed here whose Links and Control there must end, delivered at the next
//! contact, surviving a restart (E5).
//!
//! Everything here is scoped to one Ring: a reset or leaving it drops all of it
//! ([`on_aside`]), and so does a membership of another Ring ([`on_membership`]). Control and
//! owed cleanup are saved in `peer-rights.json` beside the Ring's files (0600, atomic),
//! changed under the registry lock and the rights fence, like the Terminal records.

use super::registry::{now_ms, Daemon, Registry};
use super::rights;
use super::terminal::Terminal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};
use std::time::Duration;
use uuid::Uuid;
use xshell_protocol::agent_control::{
    AgentError, ErrorCode, Grantor, InboundLink, RemovedLink, TerminalRef, TerminalRights,
};
use xshell_protocol::peer::{
    survives_cleanup, ControlAnswer, ControlChange, ControlHolder, ControlHolders, ControlRecord,
    PeerLinkEntry, PeerLinkList, PeerWrite, Revision, WriteCheck, PEER_TERMINALS_MAX,
};
use xshell_protocol::ring::{RosterChain, SignKey};

pub(crate) const FILE: &str = "peer-rights.json";
/// Slots (inbound Links and tombstones) of holders on other Hosts per Terminal. Never
/// evicted: a slot's revision is a barrier for as long as the enrollment lives (review of B2,
/// finding 2); a new holder's first write at capacity is refused `limit_reached`.
const SLOTS_MAX: usize = 256;
/// Holders of Control across Hosts this Host keeps records of (active or ended, a barrier
/// each); a new holder at capacity is refused `limit_reached`.
const CONTROL_MAX: usize = 4096;
/// Closed Terminals remembered per Host for cleanup owed there; past it a close is refused
/// (final review, finding 3): a Terminal is never closed without its cleanup recorded.
pub(crate) const OWED_MAX: usize = 4096;
/// Closed Terminals of other Hosts this Host keeps a barrier for ([`PeerState::closed`]);
/// past it a `peer.forget` still ends their rights but is answered `limit_reached` (the
/// holder's Host keeps owing it), never evicting an older barrier.
pub(crate) const CLOSED_MAX: usize = 16384;

fn err(code: ErrorCode, message: impl Into<String>) -> AgentError {
    AgentError::new(code, message)
}

/// One holder's Control across Hosts, as this Host knows it.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ForeignControl {
    pub holder: TerminalRef,
    pub record: ControlRecord,
    pub by: Grantor,
    #[serde(default)]
    pub at_ms: u64,
}

/// Rights across Hosts kept outside the Terminal records (in the registry, saved apart).
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PeerState {
    /// The Ring these records belong to (absent: not known yet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ring: Option<String>,
    /// This Host's sign key in that Ring: the enrollment the records belong to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub me: Option<String>,
    /// The other effective Daemon members of the Ring as last seen (review of B2, findings 3
    /// and 5): who may hold authority over this Host's Terminals (cleanup is owed to all of
    /// them) and whose records here are served.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub hosts: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub control: Vec<ForeignControl>,
    /// Per other Host (its sign key): Terminals closed here whose Links and Control there
    /// must end.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub owed: BTreeMap<String, BTreeSet<Uuid>>,
    /// Per other Host: its Terminals it said were closed (`peer.forget`). A barrier for the
    /// enrollment's lifetime, also for a holder this Host never saw: none of them gets a
    /// right here again, by `ring.control set` or by an inbound Link (final review, finding
    /// 3).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub closed: BTreeMap<String, BTreeSet<Uuid>>,
    /// As the holder's Host (H): Control across Hosts of this Host's Terminals, the
    /// generation issued and the removals owed (final review, finding 2).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub held: BTreeMap<Uuid, Held>,
    /// Bound to the running Ring and enrollment ([`on_membership`]): until then nothing of
    /// another Host is served (review of B2, finding 6).
    #[serde(skip)]
    pub bound: bool,
    /// The Roster names of the other Daemon members (sign key → name), for messages.
    #[serde(skip)]
    pub names: BTreeMap<String, String>,
}

/// Control across Hosts a Terminal of this Host holds, as this Host issued it.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Held {
    /// The generation issued when Control was last turned on (0: never).
    #[serde(default)]
    pub generation: u64,
    /// The highest generation turned off.
    #[serde(default)]
    pub removed: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_by: Option<Grantor>,
    /// Per other Host: the generation whose removal is owed there, until a Desktop reports
    /// it delivered (`term.control.removed`) or the Terminal's `peer.forget` is.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub owed: BTreeMap<String, u64>,
}

impl PeerState {
    /// Whether `host` is an effective Daemon member of the bound Ring now: read under the
    /// registry lock, which membership changes take too (review of B2, finding 5).
    pub fn member(&self, host: &str) -> bool {
        self.bound && self.hosts.contains(host)
    }

    /// Whether `holder`'s Host said it was closed (a barrier, final review finding 3).
    pub fn is_closed(&self, holder: &TerminalRef) -> bool {
        holder
            .host
            .as_ref()
            .and_then(|h| self.closed.get(h))
            .is_some_and(|s| s.contains(&holder.terminal))
    }

    /// Host `host` as a message names it: its Roster name and key prefix.
    pub fn host_label(&self, host: &str) -> String {
        match self.names.get(host) {
            Some(n) => format!("{n} ({})", key8(host)),
            None => key8(host).to_string(),
        }
    }

    fn closed_count(&self) -> usize {
        self.closed.values().map(BTreeSet::len).sum()
    }

    /// The generation of Control `holder` holds now, as this Host knows it.
    pub fn active(&self, holder: &TerminalRef) -> Option<u64> {
        self.control
            .iter()
            .find(|c| &c.holder == holder)
            .and_then(|c| c.record.active)
    }

    fn entry(&mut self, holder: &TerminalRef) -> Result<&mut ForeignControl, AgentError> {
        if let Some(i) = self.control.iter().position(|c| &c.holder == holder) {
            return Ok(&mut self.control[i]);
        }
        if self.control.len() >= CONTROL_MAX {
            return Err(err(
                ErrorCode::LimitReached,
                format!("this Host keeps Control records of {CONTROL_MAX} Terminals of other Hosts at most"),
            ));
        }
        self.control.push(ForeignControl {
            holder: holder.clone(),
            record: ControlRecord::default(),
            by: Grantor::Desktop,
            at_ms: 0,
        });
        Ok(self.control.last_mut().expect("just pushed"))
    }

    fn holders(&self) -> ControlHolders {
        let entry = |c: &ForeignControl, generation, on| ControlHolder {
            holder: c.holder.clone(),
            generation,
            by: c.by.clone(),
            at_ms: c.at_ms,
            on,
            closed: c.record.removed == u64::MAX,
        };
        ControlHolders {
            holders: self
                .control
                .iter()
                .filter_map(|c| c.record.active.map(|g| entry(c, g, true)))
                .collect(),
            removed: self
                .control
                .iter()
                .filter(|c| c.record.active.is_none() && c.record.removed > 0)
                .map(|c| entry(c, c.record.removed, false))
                .collect(),
        }
    }
}

fn path(d: &Daemon) -> std::path::PathBuf {
    d.cfg.paths.ring_dir.join(FILE)
}

/// Save `st` (registry locked).
fn save(d: &Daemon, st: &PeerState) -> Result<(), AgentError> {
    let fail = |e: String| err(ErrorCode::SaveFailed, format!("cannot save {FILE}: {e}"));
    let dir = &d.cfg.paths.ring_dir;
    if st.control.is_empty()
        && st.owed.is_empty()
        && st.hosts.is_empty()
        && st.closed.is_empty()
        && st.held.is_empty()
    {
        return match std::fs::remove_file(path(d)) {
            Ok(()) => super::ring::sync_dir(dir).map_err(fail),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(fail(e.to_string())),
        };
    }
    let bytes = serde_json::to_vec_pretty(st).map_err(|e| fail(e.to_string()))?;
    std::fs::create_dir_all(dir).map_err(|e| fail(e.to_string()))?;
    super::ring::write_private(&path(d), &bytes).map_err(|e| fail(e.to_string()))?;
    // It carries revocations: durable before anything is answered (review of B2, finding 6).
    super::ring::sync_dir(dir).map_err(fail)
}

/// At start (registry locked, before the restore sweep): the saved records, and the cleanup
/// every removal they hold owes the Terminal records (a removal saved but whose Links were
/// not dropped before a crash). The restore saves the records.
pub(crate) fn restore(d: &Daemon, reg: &mut Registry) {
    let st: PeerState = match std::fs::read(path(d)) {
        Ok(b) => match serde_json::from_slice(&b) {
            Ok(st) => st,
            Err(e) => {
                crate::log!(
                    "WARN",
                    "{FILE} is unreadable ({e}); rights across Hosts dropped"
                );
                PeerState::default()
            }
        },
        Err(_) => PeerState::default(),
    };
    for c in &st.control {
        for (t, r) in cleanup_edits(reg, &c.holder, c.record.removed) {
            t.set_rights(r);
        }
    }
    // Served only once bound to the running Ring and enrollment (`on_membership`).
    reg.peer = PeerState { bound: false, ..st };
}

/// The edits that drop every Link `holder` gave under a Control generation <= `upto`.
fn cleanup_edits(
    reg: &Registry,
    holder: &TerminalRef,
    upto: u64,
) -> Vec<(Arc<Terminal>, TerminalRights)> {
    reg.terminals
        .values()
        .filter_map(|t| {
            let mut r = t.rights();
            let gone: Vec<_> = r
                .inbound
                .iter()
                .filter(|l| !survives_cleanup(l, holder, upto))
                .map(|l| (l.holder.clone(), l.rev))
                .collect();
            if gone.is_empty() {
                return None;
            }
            r.inbound.retain(|l| survives_cleanup(l, holder, upto));
            // Each dropped Link leaves a tombstone one revision on, so that a delayed write
            // naming the old revision is a conflict, not a new Link.
            for (h, rev) in gone {
                bury(&mut r, h, rev + 1, None);
            }
            Some((t.clone(), r))
        })
        .collect()
}

/// A holder on another Host, as a change names it: its `host` set, a sign key, not this
/// Host's own, and (`member`: for a change that gives a right) an effective Daemon member of
/// the Ring now (E6).
pub(crate) fn remote_holder(
    d: &Daemon,
    peer: &PeerState,
    holder: &TerminalRef,
    member: bool,
) -> Result<(), AgentError> {
    let Some(host) = &holder.host else {
        return Err(err(
            ErrorCode::BadRequest,
            "the holder is on this Host: give it with link-add or control",
        ));
    };
    SignKey::parse(host).map_err(|_| err(ErrorCode::BadRequest, "holder.host is no Host key"))?;
    if d.ring.sign_key_if_any().as_deref() == Some(host.as_str()) {
        return Err(err(
            ErrorCode::BadRequest,
            "the holder is on this Host: give it with link-add or control",
        ));
    }
    if member && !peer.member(host) {
        return Err(err(
            ErrorCode::UnknownHost,
            "the holder's Host is no Daemon of this Ring",
        ));
    }
    if member && peer.is_closed(holder) {
        return Err(closed_holder());
    }
    Ok(())
}

pub(crate) fn closed_holder() -> AgentError {
    err(
        ErrorCode::NoRight,
        "that Terminal was closed on its Host: it gets no right here again",
    )
}

/// `ring.control` (a person at a Desktop): Control of a Terminal on another Host as this
/// Host knows it. Saved before the answer; a removal drops that holder's Links given under
/// the removed generations in the same change.
pub(crate) fn ring_control(
    d: &Arc<Daemon>,
    change: ControlChange,
) -> Result<serde_json::Value, AgentError> {
    let holder = match &change {
        ControlChange::List => {
            let reg = d.reg.lock().unwrap();
            // Restored records are not served before they are bound to the running Ring
            // (final review, checks).
            if !reg.peer.bound {
                return Err(not_bound());
            }
            return to_value(reg.peer.holders());
        }
        ControlChange::Set { holder, .. } | ControlChange::Remove { holder, .. } => holder.clone(),
    };
    // Under the registry lock, which membership changes take too (review of B2, finding 5).
    let mut reg = d.reg.lock().unwrap();
    let set = matches!(change, ControlChange::Set { .. });
    // A closed holder's Control ended for good, also when this Host never saw it: a set is
    // `stale` (final review, finding 3).
    if set && reg.peer.is_closed(&holder) && reg.peer.active(&holder).is_none() {
        remote_holder(d, &reg.peer, &holder, false)?;
        return to_value(ControlAnswer {
            outcome: xshell_protocol::peer::ControlOutcome::Stale,
            current: None,
        });
    }
    remote_holder(d, &reg.peer, &holder, set)?;
    if reg.frozen {
        return Err(err(
            ErrorCode::ShuttingDown,
            "xshelld is upgrading or shutting down",
        ));
    }
    let before = reg.peer.clone();
    let fence = d.agent_ops.fence.change();
    let e = reg.peer.entry(&holder)?;
    let step = e.record.apply(&change);
    match &change {
        ControlChange::Set { .. }
            if step.outcome == xshell_protocol::peer::ControlOutcome::Applied =>
        {
            e.by = Grantor::Desktop;
            e.at_ms = now_ms();
        }
        ControlChange::Remove { at_ms, .. } => e.at_ms = *at_ms,
        _ => {}
    }
    let current = e.record.active.map(|generation| ControlHolder {
        holder: holder.clone(),
        generation,
        by: e.by.clone(),
        at_ms: e.at_ms,
        on: true,
        closed: false,
    });
    let outcome = step.outcome;
    let edits = step
        .cleanup
        .map(|n| cleanup_edits(&reg, &holder, n))
        .unwrap_or_default();
    commit(d, &mut reg, before, edits)?;
    drop(fence);
    // Person clients see what changed, cleanup included (Part C review, addition B).
    d.broadcast_terminals(&reg);
    crate::log!(
        "INFO",
        "ring.control {} holder={}:{} outcome={outcome:?}",
        match change {
            ControlChange::Set { .. } => "set",
            _ => "remove",
        },
        key8(holder.host.as_deref().unwrap_or("")),
        holder.terminal
    );
    to_value(ControlAnswer { outcome, current })
}

/// Saves `reg.peer` and the Terminal records `edits` change as one change (fence held,
/// registry locked); when either does not take, both go back to what they were.
fn commit(
    d: &Daemon,
    reg: &mut Registry,
    before: PeerState,
    edits: Vec<(Arc<Terminal>, TerminalRights)>,
) -> Result<(), AgentError> {
    if reg.peer != before {
        if let Err(e) = save(d, &reg.peer) {
            reg.peer = before;
            return Err(e);
        }
    }
    if let Err(e) = rights::apply_fenced(d, reg, edits) {
        let after = std::mem::replace(&mut reg.peer, before);
        if after != reg.peer {
            if let Err(e2) = save(d, &reg.peer) {
                crate::log!(
                    "WARN",
                    "rights across Hosts: cannot put back {FILE}: {}",
                    e2.message
                );
            }
        }
        return Err(e);
    }
    Ok(())
}

fn not_bound() -> AgentError {
    err(
        ErrorCode::Busy,
        "rights across Hosts are not bound to the running Ring yet; try again shortly",
    )
}

fn to_value<T: Serialize>(v: T) -> Result<serde_json::Value, AgentError> {
    serde_json::to_value(v).map_err(|e| err(ErrorCode::Failed, e.to_string()))
}

pub(crate) fn key8(host: &str) -> &str {
    host.get(..8).unwrap_or(host)
}

// ── Inbound Links from other Hosts: conditional writes (review P1) ──────────

/// How a conditional write went.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Wrote {
    Applied,
    /// The same write again (its answer was lost): nothing changed.
    Unchanged,
}

/// `holder`'s slot on this record: its Link's revision, else its tombstone's, else 0.
fn slot(r: &TerminalRights, holder: &TerminalRef) -> Revision {
    if let Some(l) = r.inbound_from(holder) {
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

fn conflict(holder: &TerminalRef, at: Revision) -> AgentError {
    err(
        ErrorCode::Conflict,
        format!(
            "the Link record of {} is at revision {}; read it again",
            holder.terminal, at.rev
        ),
    )
}

/// Add `holder`'s inbound Link (given by `by`, under Control generation `control`).
pub(crate) fn inbound_add(
    r: &mut TerminalRights,
    holder: &TerminalRef,
    answer_prompts: bool,
    by: Grantor,
    control: Option<u64>,
    w: &PeerWrite,
) -> Result<Wrote, AgentError> {
    let at = slot(r, holder);
    match at.check(w) {
        WriteCheck::Unchanged => Ok(Wrote::Unchanged),
        WriteCheck::Conflict => Err(conflict(holder, at)),
        WriteCheck::Apply(_) if r.inbound_from(holder).is_some() => Err(conflict(holder, at)),
        WriteCheck::Apply(_) if !has_slot(r, holder) && slots(r) >= SLOTS_MAX => Err(err(
            ErrorCode::LimitReached,
            format!(
                "this Terminal keeps {SLOTS_MAX} Link records of other Hosts' Terminals at most"
            ),
        )),
        WriteCheck::Apply(next) => {
            r.removed.retain(|t| &t.holder != holder);
            r.inbound.push(InboundLink {
                holder: holder.clone(),
                answer_prompts,
                by,
                at_ms: now_ms(),
                rev: next.rev,
                write: next.write,
                control,
            });
            Ok(Wrote::Applied)
        }
    }
}

/// Change Answer prompts of `holder`'s inbound Link.
pub(crate) fn inbound_set_answer(
    r: &mut TerminalRights,
    holder: &TerminalRef,
    answer_prompts: bool,
    w: &PeerWrite,
) -> Result<Wrote, AgentError> {
    let at = slot(r, holder);
    match at.check(w) {
        WriteCheck::Unchanged => Ok(Wrote::Unchanged),
        WriteCheck::Conflict => Err(conflict(holder, at)),
        WriteCheck::Apply(next) => {
            let Some(l) = r.inbound.iter_mut().find(|l| &l.holder == holder) else {
                return Err(conflict(holder, at));
            };
            l.answer_prompts = answer_prompts;
            l.rev = next.rev;
            l.write = next.write;
            Ok(Wrote::Applied)
        }
    }
}

/// Remove `holder`'s inbound Link, leaving its tombstone. With no Link there: with `fence`
/// (the person's path, a Desktop) the tombstone alone, a fence at the revision the writer
/// read; without it (a Peer) nothing is written and nothing allocated: `unchanged` at that
/// revision, else `conflict` (final review, finding 4).
pub(crate) fn inbound_remove(
    r: &mut TerminalRights,
    holder: &TerminalRef,
    w: &PeerWrite,
    fence: bool,
) -> Result<Wrote, AgentError> {
    let at = slot(r, holder);
    match at.check(w) {
        WriteCheck::Unchanged => Ok(Wrote::Unchanged),
        WriteCheck::Conflict => Err(conflict(holder, at)),
        WriteCheck::Apply(_) if !fence && r.inbound_from(holder).is_none() => Ok(Wrote::Unchanged),
        // No Link there: the removal still leaves its tombstone at the next revision, a fence
        // a delayed Add at the revision the Desktop read cannot land behind (final review,
        // finding 4). A new slot counts like an Add's.
        WriteCheck::Apply(_) if !has_slot(r, holder) && slots(r) >= SLOTS_MAX => Err(err(
            ErrorCode::LimitReached,
            format!(
                "this Terminal keeps {SLOTS_MAX} Link records of other Hosts' Terminals at most"
            ),
        )),
        WriteCheck::Apply(next) => {
            r.inbound.retain(|l| &l.holder != holder);
            bury(r, holder.clone(), next.rev, next.write);
            Ok(Wrote::Applied)
        }
    }
}

/// Leaves `holder`'s tombstone at `rev` in place of its Link (never evicted: the slot count
/// stays what it was).
fn bury(r: &mut TerminalRights, holder: TerminalRef, rev: u64, write: Option<Uuid>) {
    r.removed.retain(|t| t.holder != holder);
    r.removed.push(RemovedLink { holder, rev, write });
}

fn has_slot(r: &TerminalRights, holder: &TerminalRef) -> bool {
    r.inbound_from(holder).is_some() || r.removed.iter().any(|t| &t.holder == holder)
}

/// Slots of holders on other Hosts.
fn slots(r: &TerminalRights) -> usize {
    r.inbound.iter().filter(|l| l.holder.host.is_some()).count() + r.removed.len()
}

/// Ends `holder`'s Link (if any) with a tombstone one revision on.
fn end_link(r: &mut TerminalRights, holder: &TerminalRef) -> bool {
    let Some(rev) = r.inbound_from(holder).map(|l| l.rev) else {
        return false;
    };
    r.inbound.retain(|l| &l.holder != holder);
    bury(r, holder.clone(), rev + 1, None);
    true
}

// ── peer.forget, peer.links (G side) ────────────────────────────────────────

/// `peer.forget` from Host `host`: its Terminals `terminals` were closed. Drops their inbound
/// Links (`links`) and their Control records with every Link given under it (`control`).
/// Only `host`'s own Terminals: the scope is the session's member.
pub(crate) fn forget(
    d: &Daemon,
    host: &str,
    terminals: &[Uuid],
    control: bool,
    links: bool,
) -> Result<(usize, Vec<Uuid>), AgentError> {
    let mut reg = d.reg.lock().unwrap();
    if reg.frozen {
        return Err(err(
            ErrorCode::ShuttingDown,
            "xshelld is upgrading or shutting down",
        ));
    }
    let gone: Vec<TerminalRef> = terminals
        .iter()
        .map(|t| TerminalRef {
            host: Some(host.to_string()),
            terminal: *t,
        })
        .collect();
    let before = reg.peer.clone();
    let fence = d.agent_ops.fence.change();
    let mut n = 0;
    // The barrier first, for every closed Terminal, seen here or not (final review, finding
    // 3): never evicted; past the bound the rest is still cleaned up, and the answer names
    // them (`unbarred`) so the holder's Host keeps owing exactly those (last review, D).
    let mut unbarred = Vec::new();
    for t in terminals {
        if reg.peer.closed.get(host).is_some_and(|s| s.contains(t)) {
            continue;
        }
        if reg.peer.closed_count() >= d.cfg.peer_closed_max {
            unbarred.push(*t);
            continue;
        }
        reg.peer
            .closed
            .entry(host.to_string())
            .or_default()
            .insert(*t);
    }
    if control {
        // The record stays as a barrier (review of B2, finding 2): Control of a closed
        // Terminal ends for good, so a delayed set is `stale`.
        for c in reg
            .peer
            .control
            .iter_mut()
            .filter(|c| gone.contains(&c.holder))
        {
            if c.record.active.is_some() || c.record.removed != u64::MAX {
                c.record.active = None;
                c.record.removed = u64::MAX;
                n += 1;
            }
        }
    }
    let mut edits = Vec::new();
    for t in reg.terminals.values() {
        let mut r = t.rights();
        let mut dropped = 0;
        let ending: Vec<TerminalRef> = r
            .inbound
            .iter()
            .filter(|l| {
                let held = links && gone.contains(&l.holder);
                let given = control
                    && l.control.is_some()
                    && matches!(&l.by, Grantor::Terminal { terminal } if gone.contains(terminal));
                held || given
            })
            .map(|l| l.holder.clone())
            .collect();
        for h in ending {
            if end_link(&mut r, &h) {
                dropped += 1;
            }
        }
        if dropped > 0 {
            n += dropped;
            edits.push((t.clone(), r));
        }
    }
    commit(d, &mut reg, before, edits)?;
    drop(fence);
    if n > 0 {
        d.broadcast_terminals(&reg);
    }
    if !unbarred.is_empty() {
        crate::log!(
            "ERROR",
            "rights across Hosts: {} closed Terminals of other Hosts already barred; {} of {} cleaned up but not barred (it keeps owing them; resolved when this Ring's barriers end: a Ring reset or that Host's removal)",
            d.cfg.peer_closed_max,
            unbarred.len(),
            reg.peer.host_label(host)
        );
    }
    Ok((n, unbarred))
}

/// `peer.links` from Host `host`: the Links this Host authorizes whose holder is on `host`
/// (among `holders`, unless empty).
pub(crate) fn links_of(d: &Daemon, host: &str, holders: &[Uuid]) -> PeerLinkList {
    let reg = d.reg.lock().unwrap();
    let mut links = Vec::new();
    for t in reg.terminals.values() {
        for l in t.rights().inbound {
            if l.holder.host.as_deref() == Some(host)
                && (holders.is_empty() || holders.contains(&l.holder.terminal))
            {
                links.push(PeerLinkEntry {
                    holder: l.holder.terminal,
                    target: t.id,
                    rev: l.rev,
                    answer_prompts: l.answer_prompts,
                });
            }
        }
    }
    PeerLinkList { links }
}

// ── The authoritative read (term.rights.read) ───────────────────────────────

/// Terminal `t`'s rights as held now (registry locked): its record, its slots of holders on
/// other Hosts (live and tombstoned), and every Control across Hosts this Host keeps.
pub(crate) fn read(reg: &Registry, t: &Terminal) -> xshell_protocol::peer::RightsRead {
    use xshell_protocol::peer::{ControlState, RightsSlot};
    let rights = t.rights();
    let rights_control = rights.control;
    let mut slots: Vec<RightsSlot> = rights
        .inbound
        .iter()
        .filter(|l| l.holder.host.is_some())
        .map(|l| RightsSlot {
            holder: l.holder.clone(),
            rev: l.rev,
            write: l.write,
            removed: false,
            answer_prompts: l.answer_prompts,
            control: l.control,
        })
        .collect();
    slots.extend(rights.removed.iter().map(|x| RightsSlot {
        holder: x.holder.clone(),
        rev: x.rev,
        write: x.write,
        removed: true,
        answer_prompts: false,
        control: None,
    }));
    xshell_protocol::peer::RightsRead {
        terminal: t.id,
        rights,
        slots,
        control: reg
            .peer
            .control
            .iter()
            .map(|c| ControlState {
                holder: c.holder.clone(),
                on: c.record.active.is_some(),
                generation: c.record.active.unwrap_or(c.record.removed),
                closed: c.record.removed == u64::MAX,
                active: c.record.active,
                removed: c.record.removed,
                by: c.by.clone(),
                at_ms: c.at_ms,
            })
            .collect(),
        bound: reg.peer.bound,
        held_control: Some(held_control(reg, t.id, rights_control)),
    }
}

/// `terminal`'s [`xshell_protocol::peer::HeldControl`] (`on`: its own flag).
fn held_control(reg: &Registry, terminal: Uuid, on: bool) -> xshell_protocol::peer::HeldControl {
    let h = reg.peer.held.get(&terminal).cloned().unwrap_or_default();
    xshell_protocol::peer::HeldControl {
        on,
        generation: h.generation,
        removed_generation: h.removed,
        removed_by: h.removed_by,
        owed: h
            .owed
            .into_iter()
            .map(|(host, generation)| xshell_protocol::peer::OwedRemoval { host, generation })
            .collect(),
    }
}

// ── Control this Host's Terminals hold on other Hosts (H side) ──────────────

/// Terminal `terminal`'s Control flag is about to change to `on` (registry locked, before
/// the Terminal record is saved; final review, finding 2). On: a new generation is issued,
/// above every one issued or removed. Off: the generation in force is removed, by `by`, and
/// its removal is owed to every other Daemon of the Ring, kept across a re-enable until
/// acknowledged. Saved before the flag is; what was there before, to put back if the flag's
/// save fails ([`held_undo`]).
pub(crate) fn held_change(
    d: &Daemon,
    reg: &mut Registry,
    terminal: Uuid,
    on: bool,
    by: &Grantor,
) -> Result<PeerState, AgentError> {
    let before = reg.peer.clone();
    let hosts = reg.peer.hosts.clone();
    let h = reg.peer.held.entry(terminal).or_default();
    if on {
        h.generation = now_ms().max(h.generation + 1).max(h.removed + 1);
    } else {
        h.removed = h.removed.max(h.generation);
        h.removed_by = Some(by.clone());
        if h.removed > 0 {
            for host in hosts {
                let g = h.owed.entry(host).or_default();
                *g = (*g).max(h.removed);
            }
        }
    }
    if reg.peer != before {
        if let Err(e) = save(d, &reg.peer) {
            reg.peer = before;
            return Err(e);
        }
    }
    Ok(before)
}

/// The flag's save did not take: the Control record goes back to `before`.
pub(crate) fn held_undo(d: &Daemon, reg: &mut Registry, before: PeerState) {
    if reg.peer == before {
        return;
    }
    reg.peer = before;
    if let Err(e) = save(d, &reg.peer) {
        crate::log!(
            "WARN",
            "rights across Hosts: cannot put back {FILE}: {}",
            e.message
        );
    }
}

/// `term.control.removed`: a Desktop delivered the removal of `terminal`'s Control up to
/// `generation` to Host `host`. Clears the debt if it covers what is owed there; whether it
/// did.
pub(crate) fn control_removed(
    d: &Daemon,
    terminal: Uuid,
    host: &str,
    generation: u64,
) -> Result<serde_json::Value, AgentError> {
    let mut reg = d.reg.lock().unwrap();
    if !reg.terminals.contains_key(&terminal) && !reg.peer.held.contains_key(&terminal) {
        return Err(err(
            ErrorCode::UnknownTerminal,
            format!("unknown terminal {terminal}"),
        ));
    }
    let before = reg.peer.clone();
    let covered = reg
        .peer
        .held
        .get(&terminal)
        .and_then(|h| h.owed.get(host))
        .is_some_and(|g| *g <= generation);
    if covered {
        if let Some(h) = reg.peer.held.get_mut(&terminal) {
            h.owed.remove(host);
        }
        if !reg.terminals.contains_key(&terminal)
            && reg
                .peer
                .held
                .get(&terminal)
                .is_some_and(|h| h.owed.is_empty())
        {
            reg.peer.held.remove(&terminal);
        }
        if let Err(e) = save(d, &reg.peer) {
            reg.peer = before;
            return Err(e);
        }
        d.broadcast_terminals(&reg);
        crate::log!(
            "INFO",
            "rights across Hosts: Control removal of {terminal} up to {generation} delivered to {}",
            key8(host)
        );
    }
    to_value(serde_json::json!({ "cleared": covered }))
}

/// `term.control.sent` (last review, B): a Desktop is about to send `ring.control set` of
/// `terminal`'s Control at `generation` to Host `host`. Answered only while Control is on here
/// at exactly that generation and `host` is a Daemon member here (a Set never goes out for a
/// generation this Host no longer has in force). Every member is owed the removal at the
/// next Off ([`held_change`]) and the cleanup at Close ([`owe_before_close`]), so `host` is
/// owed both from this answer on. A Host this Host does not count as a member yet is refused
/// (`unknown_host`): it cannot tell one it has not learned of from one that left, and a
/// membership update would drop a record of it again; the Desktop asks again later.
pub(crate) fn control_sent(
    d: &Daemon,
    terminal: Uuid,
    host: &str,
    generation: u64,
) -> Result<serde_json::Value, AgentError> {
    let reg = d.reg.lock().unwrap();
    let Some(t) = reg.terminals.get(&terminal) else {
        return Err(err(
            ErrorCode::UnknownTerminal,
            format!("unknown terminal {terminal}"),
        ));
    };
    if !reg.peer.bound {
        return Err(not_bound());
    }
    SignKey::parse(host).map_err(|_| err(ErrorCode::BadRequest, "host is no Host key"))?;
    if d.ring.sign_key_if_any().as_deref() == Some(host) {
        return Err(err(ErrorCode::BadRequest, "host is this Host"));
    }
    if !reg.peer.member(host) {
        return Err(err(
            ErrorCode::UnknownHost,
            "that Host is no Daemon of this Ring here yet; try again shortly",
        ));
    }
    let issued = reg.peer.held.get(&terminal).map_or(0, |h| h.generation);
    if !t.rights().control || generation == 0 || issued != generation {
        return Err(err(
            ErrorCode::Conflict,
            format!(
                "Control of {terminal} is not on here at generation {generation}; read it again"
            ),
        ));
    }
    to_value(serde_json::json!({ "registered": true }))
}

// ── Membership and the Ring ─────────────────────────────────────────────────

/// Whether `rights` name Host `host` (as a remote holder, target or tombstone).
fn names(rights: &TerminalRights, gone: &dyn Fn(&str) -> bool) -> bool {
    rights
        .inbound
        .iter()
        .any(|l| l.holder.host.as_deref().is_some_and(gone))
        || rights
            .links
            .iter()
            .any(|l| l.target.host.as_deref().is_some_and(gone))
        || rights
            .removed
            .iter()
            .any(|t| t.holder.host.as_deref().is_some_and(gone))
}

/// Drops every record naming a Host `gone` says is gone, saved as one change.
fn drop_hosts(d: &Daemon, reg: &mut Registry, gone: &dyn Fn(&str) -> bool, why: &str) {
    let before = reg.peer.clone();
    reg.peer
        .control
        .retain(|c| !c.holder.host.as_deref().is_some_and(gone));
    reg.peer.owed.retain(|h, _| !gone(h));
    reg.peer.closed.retain(|h, _| !gone(h));
    for h in reg.peer.held.values_mut() {
        h.owed.retain(|k, _| !gone(k));
    }
    let edits: Vec<_> = reg
        .terminals
        .values()
        .filter_map(|t| {
            let r = t.rights();
            if !names(&r, gone) {
                return None;
            }
            let mut n = r.clone();
            n.inbound
                .retain(|l| !l.holder.host.as_deref().is_some_and(gone));
            n.links
                .retain(|l| !l.target.host.as_deref().is_some_and(gone));
            n.removed
                .retain(|t| !t.holder.host.as_deref().is_some_and(gone));
            Some((t.clone(), n))
        })
        .collect();
    if reg.peer == before && edits.is_empty() {
        return;
    }
    crate::log!("INFO", "rights across Hosts: {why}; their records dropped");
    let fence = d.agent_ops.fence.change();
    if let Err(e) = commit(d, reg, before.clone(), edits.clone()) {
        // Not saved: still dropped in memory (a removal only narrows rights); the next
        // change or start saves it.
        crate::log!("WARN", "rights across Hosts: not saved: {}", e.message);
        reg.peer
            .control
            .retain(|c| !c.holder.host.as_deref().is_some_and(gone));
        reg.peer.owed.retain(|h, _| !gone(h));
        reg.peer.closed.retain(|h, _| !gone(h));
        for h in reg.peer.held.values_mut() {
            h.owed.retain(|k, _| !gone(k));
        }
        for (t, r) in edits {
            t.set_rights(r);
        }
    }
    drop(fence);
    d.broadcast_terminals(reg);
}

/// Membership changed (`chain`, the effective chain; `me`, this Host's sign key): records
/// naming a Host that is no longer an effective Daemon member end; records of another Ring
/// or enrollment end them all (E5, E6). The new member set is what effects are checked
/// against from now on, changed under the registry lock and the rights fence, so no grant
/// or write checked against the old set lands after this (review of B2, finding 5); the
/// first call after a start binds the restored records (finding 6).
pub(crate) fn on_membership(d: &Daemon, chain: &RosterChain, me: Option<String>) {
    let ring = chain.ring_id().as_str().to_string();
    let hosts: BTreeSet<String> = chain
        .head()
        .roster()
        .members
        .iter()
        .filter(|m| {
            chain
                .authorized_member(&m.sign_key)
                .is_some_and(|a| a.role == xshell_protocol::ring::Role::Daemon)
        })
        .map(|m| m.sign_key.to_b64())
        .filter(|k| Some(k) != me.as_ref())
        .collect();
    let names: BTreeMap<String, String> = chain
        .head()
        .roster()
        .members
        .iter()
        .filter(|m| hosts.contains(&m.sign_key.to_b64()))
        .map(|m| (m.sign_key.to_b64(), m.name.clone()))
        .collect();
    let mut reg = d.reg.lock().unwrap();
    if reg.frozen {
        return;
    }
    reg.peer.names = names;
    let other_ring = reg.peer.ring.as_deref().is_some_and(|r| r != ring);
    let other_me = reg.peer.me.is_some() && reg.peer.me != me;
    if other_ring || other_me {
        drop_hosts(d, &mut reg, &|_| true, "another Ring or enrollment");
        reg.peer.control.clear();
        reg.peer.owed.clear();
        reg.peer.closed.clear();
        reg.peer.held.clear();
    }
    drop_hosts(d, &mut reg, &|h| !hosts.contains(h), "Hosts left the Ring");
    let changed = reg.peer.ring.as_deref() != Some(ring.as_str())
        || reg.peer.me != me
        || reg.peer.hosts != hosts;
    if changed || !reg.peer.bound {
        let fence = d.agent_ops.fence.change();
        reg.peer.ring = Some(ring);
        reg.peer.me = me;
        reg.peer.hosts = hosts;
        reg.peer.bound = true;
        drop(fence);
        d.broadcast_terminals(&reg);
        if changed {
            let st = reg.peer.clone();
            if let Err(e) = save(d, &st) {
                crate::log!("WARN", "rights across Hosts: {}", e.message);
            }
        }
    }
}

/// The membership was set aside (a reset, a removal, leaving): every record of the Ring ends.
/// The file was moved aside with the reset ([`super::ring`]); if it is still here it is
/// removed, and a removal that fails is logged and repeated at the next start (the restored
/// records are never served before they are bound to a Ring and enrollment).
pub(crate) fn on_aside(d: &Daemon) {
    let mut reg = d.reg.lock().unwrap();
    if reg.frozen {
        return;
    }
    drop_hosts(d, &mut reg, &|_| true, "the Ring was left or reset");
    let fence = d.agent_ops.fence.change();
    reg.peer = PeerState::default();
    drop(fence);
    d.broadcast_terminals(&reg);
    if let Err(e) = save(d, &reg.peer) {
        crate::log!(
            "ERROR",
            "rights across Hosts: the old Ring's records are not removed: {}",
            e.message
        );
    }
}

// ── Cleanup owed to other Hosts (H side, E5) ────────────────────────────────

/// Terminal `closing` is about to be closed here (registry locked, before its close is
/// saved; review of B2, finding 3): every other Daemon of the Ring that may hold authority
/// for it (a Link there, with or without a display copy here; Control there, whatever the
/// flag here says) is owed a `peer.forget`, saved durably before the close. A close that
/// does not take leaves an entry for a Terminal still listed, which delivery drops; a crash
/// in between does the same at the next start. At capacity for a Host the debt is refused
/// loudly (logged), never dropped silently; the close goes on.
pub(crate) fn owe_before_close(
    d: &Daemon,
    reg: &mut Registry,
    closing: Uuid,
    r: &TerminalRights,
) -> Result<(), String> {
    let mut hosts: BTreeSet<String> = reg.peer.hosts.clone();
    hosts.extend(r.links.iter().filter_map(|l| l.target.host.clone()));
    if hosts.is_empty() {
        return Ok(());
    }
    let before = reg.peer.clone();
    for h in hosts {
        let set = reg.peer.owed.entry(h.clone()).or_default();
        let max = d.cfg.peer_owed_max;
        if set.len() >= max && !set.contains(&closing) {
            let label = before.host_label(&h);
            crate::log!(
                "ERROR",
                "rights across Hosts: {max} closed Terminals already owed to {label}; {closing} is not closed. \
                 Resolved when {label} reconnects and takes its cleanup, or when it is removed from the Ring \
                 (which drops what is owed to it)"
            );
            reg.peer = before;
            return Err(err(
                ErrorCode::LimitReached,
                format!(
                    "this Host still owes {label} the cleanup of {max} closed Terminals; the \
                     Terminal is not closed until {label} is reached or removed from the Ring"
                ),
            )
            .wire());
        }
        set.insert(closing);
    }
    if reg.peer == before {
        return Ok(());
    }
    if let Err(e) = save(d, &reg.peer) {
        reg.peer = before;
        return Err(e.wire());
    }
    Ok(())
}

/// The close of `closing` did not take: its debt goes (best effort; delivery drops it too).
pub(crate) fn unowe(d: &Daemon, reg: &mut Registry, closing: Uuid) {
    let before = reg.peer.clone();
    for set in reg.peer.owed.values_mut() {
        set.remove(&closing);
    }
    reg.peer.owed.retain(|_, s| !s.is_empty());
    if reg.peer != before {
        let _ = save(d, &reg.peer);
    }
}

/// Delivers what is owed now, in the background.
pub(crate) fn deliver_soon(d: &Arc<Daemon>) {
    let w = Arc::downgrade(d);
    let _ = std::thread::Builder::new()
        .name("peer-owed".into())
        .spawn(move || deliver(&w));
}

/// One round of delivering what is owed to every Host that is online.
fn deliver(w: &Weak<Daemon>) {
    let Some(d) = w.upgrade() else { return };
    let owed: Vec<(String, Vec<Uuid>)> = {
        let mut reg = d.reg.lock().unwrap();
        if !reg.peer.bound {
            return;
        }
        // A Terminal still listed and not being closed: its close did not take (or a crash
        // came before it was saved); nothing is owed for it.
        let alive: Vec<Uuid> = reg
            .terminals
            .values()
            .filter(|t| !t.close_intent())
            .map(|t| t.id)
            .collect();
        let before = reg.peer.clone();
        for set in reg.peer.owed.values_mut() {
            set.retain(|t| !alive.contains(t));
        }
        reg.peer.owed.retain(|_, s| !s.is_empty());
        if reg.peer != before {
            let st = reg.peer.clone();
            let _ = save(&d, &st);
        }
        reg.peer
            .owed
            .iter()
            .map(|(h, s)| (h.clone(), s.iter().copied().collect()))
            .collect()
    };
    if owed.is_empty() {
        return;
    }
    let online: Vec<String> = d
        .peers
        .hosts()
        .into_iter()
        .filter(|h| h.online)
        .map(|h| h.key.to_b64())
        .collect();
    for (host, terminals) in owed {
        if !online.contains(&host) {
            continue;
        }
        let Ok(key) = SignKey::parse(&host) else {
            continue;
        };
        for chunk in terminals.chunks(PEER_TERMINALS_MAX) {
            let msg = xshell_protocol::msg::ClientMsg::PeerForget {
                terminals: chunk.to_vec(),
                control: true,
                links: true,
            };
            let no = std::sync::atomic::AtomicBool::new(false);
            match d.peers.call(&key, msg, Duration::from_secs(20), &no) {
                Ok(v) => {
                    // Each Terminal is acknowledged on its own: one whose barrier that Host
                    // could not keep stays owed, the others go (last review, D).
                    let unbarred = serde_json::from_value::<xshell_protocol::peer::Forgot>(v)
                        .map(|f| f.unbarred)
                        .unwrap_or_default();
                    let taken: Vec<Uuid> = chunk
                        .iter()
                        .copied()
                        .filter(|t| !unbarred.contains(t))
                        .collect();
                    let mut reg = d.reg.lock().unwrap();
                    if let Some(s) = reg.peer.owed.get_mut(&host) {
                        for t in &taken {
                            s.remove(t);
                        }
                        if s.is_empty() {
                            reg.peer.owed.remove(&host);
                        }
                    }
                    // Control that Host had from them ended with the forget too.
                    for t in &taken {
                        if let Some(h) = reg.peer.held.get_mut(t) {
                            h.owed.remove(&host);
                        }
                        if !reg.terminals.contains_key(t)
                            && reg.peer.held.get(t).is_some_and(|h| h.owed.is_empty())
                        {
                            reg.peer.held.remove(t);
                        }
                    }
                    if let Err(e) = save(&d, &reg.peer) {
                        crate::log!("WARN", "rights across Hosts: {}", e.message);
                    }
                    d.broadcast_terminals(&reg);
                    crate::log!(
                        "INFO",
                        "rights across Hosts: {} told {} Terminals were closed",
                        key8(&host),
                        taken.len()
                    );
                    if !unbarred.is_empty() {
                        crate::log!(
                            "ERROR",
                            "rights across Hosts: {} could not bar {} closed Terminals; still owed",
                            key8(&host),
                            unbarred.len()
                        );
                    }
                }
                Err(e) => {
                    crate::log!(
                        "INFO",
                        "rights across Hosts: cleanup owed to {} not delivered yet ({})",
                        key8(&host),
                        e.code.as_str()
                    );
                    break;
                }
            }
        }
    }
}

/// Delivers owed cleanup every `every` while the Daemon runs.
pub(crate) fn start_delivery(d: &Arc<Daemon>, every: Duration) {
    let w = Arc::downgrade(d);
    let _ = std::thread::Builder::new()
        .name("peer-owed-loop".into())
        .spawn(move || loop {
            std::thread::sleep(every);
            match w.upgrade() {
                Some(d) if !d.exiting.load(std::sync::atomic::Ordering::SeqCst) => {}
                _ => return,
            }
            deliver(&w);
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(n: u128, expect: u64) -> PeerWrite {
        PeerWrite {
            id: Uuid::from_u128(n),
            expect,
        }
    }

    fn holder() -> TerminalRef {
        TerminalRef {
            host: Some("H".into()),
            terminal: Uuid::from_u128(7),
        }
    }

    /// Review P1: delayed add after remove, delayed enable after disable, duplicate retry.
    #[test]
    fn revisions_refuse_delayed_writes_and_answer_retries_unchanged() {
        let mut r = TerminalRights::default();
        let h = holder();
        let add = w(1, 0);
        assert_eq!(
            inbound_add(&mut r, &h, false, Grantor::Desktop, None, &add).unwrap(),
            Wrote::Applied
        );
        // The same add again (a lost answer): unchanged.
        assert_eq!(
            inbound_add(&mut r, &h, false, Grantor::Desktop, None, &add).unwrap(),
            Wrote::Unchanged
        );
        // Enable, then disable.
        let on = w(2, 1);
        inbound_set_answer(&mut r, &h, true, &on).unwrap();
        inbound_set_answer(&mut r, &h, false, &w(3, 2)).unwrap();
        // The delayed enable arrives again: conflict, still off.
        let e = inbound_set_answer(&mut r, &h, true, &on).unwrap_err();
        assert_eq!(e.code, ErrorCode::Conflict);
        assert!(!r.inbound_from(&h).unwrap().answer_prompts);
        // Remove leaves a tombstone at revision 4.
        inbound_remove(&mut r, &h, &w(4, 3), true).unwrap();
        assert!(r.inbound_from(&h).is_none());
        assert_eq!(r.removed[0].rev, 4);
        // The delayed add: conflict; the remove's retry: unchanged.
        let e = inbound_add(&mut r, &h, false, Grantor::Desktop, None, &add).unwrap_err();
        assert_eq!(e.code, ErrorCode::Conflict);
        assert_eq!(
            inbound_remove(&mut r, &h, &w(4, 3), true).unwrap(),
            Wrote::Unchanged
        );
        // A fresh add names the tombstone's revision.
        inbound_add(&mut r, &h, false, Grantor::Desktop, None, &w(5, 4)).unwrap();
        assert_eq!(r.inbound_from(&h).unwrap().rev, 5);
        assert!(r.removed.is_empty());
    }

    /// Final review, finding 4: a removal that finds no Link (an Add whose answer was lost and
    /// that has not arrived yet) leaves a tombstone at the next revision, so the delayed Add
    /// conflicts; a removal at another revision conflicts and writes nothing.
    #[test]
    fn a_removal_of_an_empty_slot_fences_a_delayed_add() {
        let mut r = TerminalRights::default();
        let h = holder();
        let add = w(1, 0);
        // The Desktop read rev 0 (no slot) and removes at it.
        assert_eq!(
            inbound_remove(&mut r, &h, &w(2, 0), true).unwrap(),
            Wrote::Applied
        );
        assert_eq!(r.removed[0].rev, 1);
        let e = inbound_add(&mut r, &h, false, Grantor::Desktop, None, &add).unwrap_err();
        assert_eq!(e.code, ErrorCode::Conflict);
        assert!(r.inbound_from(&h).is_none());
        // Over a tombstone: the next revision; at a stale revision: conflict.
        inbound_remove(&mut r, &h, &w(3, 1), true).unwrap();
        assert_eq!(r.removed[0].rev, 2);
        let e = inbound_remove(&mut r, &h, &w(4, 1), true).unwrap_err();
        assert_eq!(e.code, ErrorCode::Conflict);
        assert_eq!(r.removed.len(), 1);
    }

    /// Final review, finding 4 (Peer path): a Peer removing a Link that is not there writes
    /// nothing and allocates no slot, at capacity or not; a delayed one at another revision is
    /// a conflict.
    #[test]
    fn a_peer_removal_of_an_empty_slot_allocates_nothing() {
        let mut r = TerminalRights::default();
        let h = holder();
        assert_eq!(
            inbound_remove(&mut r, &h, &w(1, 0), false).unwrap(),
            Wrote::Unchanged
        );
        assert!(r.removed.is_empty() && r.inbound.is_empty());
        let e = inbound_remove(&mut r, &h, &w(2, 3), false).unwrap_err();
        assert_eq!(e.code, ErrorCode::Conflict);
        assert!(r.removed.is_empty());
        // Over an existing tombstone at its revision: nothing new either.
        inbound_remove(&mut r, &h, &w(3, 0), true).unwrap();
        assert_eq!(
            inbound_remove(&mut r, &h, &w(4, 1), false).unwrap(),
            Wrote::Unchanged
        );
        assert_eq!((r.removed.len(), r.removed[0].rev), (1, 1));
        // A Link there: a Peer's own removal still leaves its tombstone.
        inbound_add(&mut r, &h, false, Grantor::Desktop, None, &w(5, 1)).unwrap();
        inbound_remove(&mut r, &h, &w(6, 2), false).unwrap();
        assert!(r.inbound.is_empty());
        assert_eq!(r.removed[0].rev, 3);
    }

    /// Review of B2, finding 2: tombstones are never evicted (a slot's revision is a barrier
    /// for the enrollment's lifetime); a new holder's first write at capacity is refused.
    #[test]
    fn slots_are_never_recycled_to_revision_zero() {
        let mut r = TerminalRights::default();
        let at = |n: u128| TerminalRef {
            host: Some("H".into()),
            terminal: Uuid::from_u128(1000 + n),
        };
        for n in 0..SLOTS_MAX as u128 {
            inbound_add(&mut r, &at(n), false, Grantor::Desktop, None, &w(n, 0)).unwrap();
            inbound_remove(&mut r, &at(n), &w(10_000 + n, 1), true).unwrap();
        }
        // The first holder's tombstone is still there: its delayed add conflicts.
        let e = inbound_add(&mut r, &at(0), false, Grantor::Desktop, None, &w(0, 0)).unwrap_err();
        assert_eq!(e.code, ErrorCode::Conflict);
        // A new holder: refused, nothing evicted.
        let e = inbound_add(
            &mut r,
            &at(9999),
            false,
            Grantor::Desktop,
            None,
            &w(99_999, 0),
        )
        .unwrap_err();
        assert_eq!(e.code, ErrorCode::LimitReached);
        assert_eq!(r.removed.len(), SLOTS_MAX);
        // An existing slot still takes its next write.
        inbound_add(&mut r, &at(3), false, Grantor::Desktop, None, &w(77, 2)).unwrap();
    }
}
