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
/// Closed Terminals remembered per Host for cleanup owed there; past it the close goes on
/// and the debt is refused loudly (logged).
const OWED_MAX: usize = 4096;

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
    /// Bound to the running Ring and enrollment ([`on_membership`]): until then nothing of
    /// another Host is served (review of B2, finding 6).
    #[serde(skip)]
    pub bound: bool,
}

impl PeerState {
    /// Whether `host` is an effective Daemon member of the bound Ring now: read under the
    /// registry lock, which membership changes take too (review of B2, finding 5).
    pub fn member(&self, host: &str) -> bool {
        self.bound && self.hosts.contains(host)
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
    if st.control.is_empty() && st.owed.is_empty() && st.hosts.is_empty() {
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
    Ok(())
}

/// `ring.control` (a person at a Desktop): Control of a Terminal on another Host as this
/// Host knows it. Saved before the answer; a removal drops that holder's Links given under
/// the removed generations in the same change.
pub(crate) fn ring_control(
    d: &Arc<Daemon>,
    change: ControlChange,
) -> Result<serde_json::Value, AgentError> {
    let holder = match &change {
        ControlChange::List => return to_value(d.reg.lock().unwrap().peer.holders()),
        ControlChange::Set { holder, .. } | ControlChange::Remove { holder, .. } => holder.clone(),
    };
    // Under the registry lock, which membership changes take too (review of B2, finding 5).
    let mut reg = d.reg.lock().unwrap();
    remote_holder(
        d,
        &reg.peer,
        &holder,
        matches!(change, ControlChange::Set { .. }),
    )?;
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

/// Remove `holder`'s inbound Link, leaving its tombstone.
pub(crate) fn inbound_remove(
    r: &mut TerminalRights,
    holder: &TerminalRef,
    w: &PeerWrite,
) -> Result<Wrote, AgentError> {
    let at = slot(r, holder);
    match at.check(w) {
        WriteCheck::Unchanged => Ok(Wrote::Unchanged),
        WriteCheck::Conflict => Err(conflict(holder, at)),
        WriteCheck::Apply(_) if r.inbound_from(holder).is_none() => Err(conflict(holder, at)),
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
) -> Result<usize, AgentError> {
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
    Ok(n)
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
    }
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
    let mut reg = d.reg.lock().unwrap();
    if reg.frozen {
        return;
    }
    let other_ring = reg.peer.ring.as_deref().is_some_and(|r| r != ring);
    let other_me = reg.peer.me.is_some() && reg.peer.me != me;
    if other_ring || other_me {
        drop_hosts(d, &mut reg, &|_| true, "another Ring or enrollment");
        reg.peer.control.clear();
        reg.peer.owed.clear();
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
        if set.len() >= OWED_MAX && !set.contains(&closing) {
            crate::log!(
                "ERROR",
                "rights across Hosts: {OWED_MAX} closed Terminals already owed to {}; {closing}'s rights there are not cleaned up until it is reached",
                key8(&h)
            );
            continue;
        }
        set.insert(closing);
    }
    if reg.peer == before {
        return Ok(());
    }
    if let Err(e) = save(d, &reg.peer) {
        reg.peer = before;
        return Err(e.message);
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
                Ok(_) => {
                    let mut reg = d.reg.lock().unwrap();
                    if let Some(s) = reg.peer.owed.get_mut(&host) {
                        for t in chunk {
                            s.remove(t);
                        }
                        if s.is_empty() {
                            reg.peer.owed.remove(&host);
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
                        chunk.len()
                    );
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
        inbound_remove(&mut r, &h, &w(4, 3)).unwrap();
        assert!(r.inbound_from(&h).is_none());
        assert_eq!(r.removed[0].rev, 4);
        // The delayed add: conflict; the remove's retry: unchanged.
        let e = inbound_add(&mut r, &h, false, Grantor::Desktop, None, &add).unwrap_err();
        assert_eq!(e.code, ErrorCode::Conflict);
        assert_eq!(
            inbound_remove(&mut r, &h, &w(4, 3)).unwrap(),
            Wrote::Unchanged
        );
        // A fresh add names the tombstone's revision.
        inbound_add(&mut r, &h, false, Grantor::Desktop, None, &w(5, 4)).unwrap();
        assert_eq!(r.inbound_from(&h).unwrap().rev, 5);
        assert!(r.removed.is_empty());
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
            inbound_remove(&mut r, &at(n), &w(10_000 + n, 1)).unwrap();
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
