//! Rights per Terminal (ADR-0023): Links, Answer prompts, Control and pending requests, kept
//! in each Terminal's record like its custom name. They survive restore and Relaunch, are
//! listed in `terminals` (`TerminalInfo.rights`) and end when the Terminal is closed, at
//! either end of a Link.
//!
//! A Link is kept twice on this Host: in the holder's record (`links`, to show it) and in the
//! target's (`inbound`), which is the one that authorizes. Both change together, in one save:
//! [`apply`] sets the candidate rights, saves one snapshot of every record, and puts the old
//! ones back when the save did not take. Every change runs under the registry lock.
//!
//! Who may change what is decided by the callers: a person at a Desktop (`term.rights`,
//! [`change`] with [`Grantor::Desktop`]), the user or a Control Terminal on the agent surface
//! (`super::rights_ops`). This module keeps the records consistent.

use super::registry::{now_ms, Daemon, Registry, SaveError};
use super::terminal::Terminal;
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;
use xshell_core::launch::LaunchSpec;
use xshell_protocol::agent_control::{
    AgentError, ErrorCode, Grantor, InboundLink, Link, RequestState, RequestedRight, RightsChange,
    TerminalRef, TerminalRights, LINKS_MAX,
};

/// Per-entry overhead of rights in the `terminals` list on top of their JSON.
const RIGHTS_OVERHEAD: usize = 16;

/// What `rights` add to a Terminal's entry in the `terminals` list (and its record).
pub(crate) fn rights_bytes(rights: &TerminalRights) -> usize {
    if rights.is_empty() {
        return 0;
    }
    serde_json::to_vec(rights).map_or(usize::MAX / 4, |b| b.len()) + RIGHTS_OVERHEAD
}

/// Whether `spec` runs an agent (anything but a raw shell): only such a Terminal holds rights
/// or is the target of a Link.
pub(crate) fn is_agent(spec: &LaunchSpec) -> bool {
    spec.shell_mode.as_deref() != Some("raw")
}

fn err(code: ErrorCode, message: impl Into<String>) -> AgentError {
    AgentError::new(code, message)
}

/// The old rights of the Terminals an edit changed, to put back.
#[must_use]
pub(crate) struct Undo(Vec<(Arc<Terminal>, TerminalRights)>);

impl Undo {
    pub fn rollback(self) {
        for (t, r) in self.0.into_iter().rev() {
            t.set_rights(r);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Set each Terminal's candidate rights (registry locked); the old ones are returned.
pub(crate) fn stage(edits: Vec<(Arc<Terminal>, TerminalRights)>) -> Undo {
    Undo(
        edits
            .into_iter()
            .map(|(t, r)| {
                let old = t.rights();
                t.set_rights(r);
                (t, old)
            })
            .collect(),
    )
}

/// Refuse edits that would make an entry or the whole `terminals` list exceed its budget:
/// every edited Terminal is counted with its candidate rights.
fn check_budget(
    d: &Daemon,
    reg: &Registry,
    edits: &[(Arc<Terminal>, TerminalRights)],
) -> Result<(), AgentError> {
    let mut total = 0usize;
    for t in reg.terminals.values() {
        let n = match edits.iter().find(|(e, _)| Arc::ptr_eq(e, t)) {
            Some((_, r)) => {
                let n = t.entry_bytes_with_rights(r);
                if n > d.cfg.max_terminal_bytes {
                    return Err(err(
                        ErrorCode::LimitReached,
                        format!(
                            "terminal record too large ({n} bytes, max {})",
                            d.cfg.max_terminal_bytes
                        ),
                    ));
                }
                n
            }
            None => t.entry_bytes(),
        };
        total = total.saturating_add(n);
    }
    if total > d.cfg.max_list_bytes {
        return Err(err(
            ErrorCode::LimitReached,
            format!(
                "terminal list too large ({total} bytes, max {})",
                d.cfg.max_list_bytes
            ),
        ));
    }
    Ok(())
}

/// Put `edits` in place as one saved change and publish the list: checked against the list
/// budget, then set, then saved with every record; a save that did not take puts every old
/// value back (`save_failed`). `Ok(true)`: saved, but not confirmed durable (logged).
pub(crate) fn apply(
    d: &Daemon,
    reg: &Registry,
    edits: Vec<(Arc<Terminal>, TerminalRights)>,
) -> Result<bool, AgentError> {
    // From the candidate rights to their save (or their rollback), no guarded write runs:
    // a write the old rights allowed is done before, and a grant allows one only once saved
    // (`super::rights_fence`).
    let fence = d.agent_ops.fence.change();
    let r = apply_fenced(d, reg, edits);
    drop(fence);
    if matches!(r, Ok(true) | Ok(false)) {
        d.broadcast_terminals(reg);
    }
    r
}

/// [`apply`] by a caller that holds the rights fence's write side (and the registry lock);
/// publishes nothing.
pub(crate) fn apply_fenced(
    d: &Daemon,
    reg: &Registry,
    edits: Vec<(Arc<Terminal>, TerminalRights)>,
) -> Result<bool, AgentError> {
    if reg.frozen {
        return Err(err(
            ErrorCode::ShuttingDown,
            "xshelld is upgrading or shutting down",
        ));
    }
    let edits: Vec<_> = edits
        .into_iter()
        .filter(|(t, r)| t.rights() != *r)
        .collect();
    if edits.is_empty() {
        return Ok(false);
    }
    check_budget(d, reg, &edits)?;
    let undo = stage(edits);
    d.test_point(Uuid::nil(), super::TestPoint::RightsStaged);
    match d.commit_staged(reg, None, d.stage_settings()) {
        Ok(()) => Ok(false),
        Err(SaveError::NotSaved(e)) => {
            undo.rollback();
            Err(err(ErrorCode::SaveFailed, e))
        }
        Err(SaveError::Uncertain(e)) => {
            crate::log!("WARN", "rights changed, but not confirmed durable: {e}");
            Ok(true)
        }
    }
}

/// The listed agent Terminal `id` on this Host, for a Link's target or holder.
fn listed_agent(reg: &Registry, id: Uuid, what: &str) -> Result<Arc<Terminal>, AgentError> {
    let t = reg
        .terminals
        .get(&id)
        .ok_or_else(|| err(ErrorCode::UnknownTerminal, format!("unknown terminal {id}")))?;
    if !is_agent(&t.spec()) {
        return Err(err(
            ErrorCode::NotAgent,
            format!("the {what} {id} is a shell, not an agent Terminal"),
        ));
    }
    if t.close_intent() {
        return Err(err(
            ErrorCode::UnknownTerminal,
            format!("the {what} {id} is being closed"),
        ));
    }
    Ok(t.clone())
}

/// A Link's target on this Host; one on another Host is a later slice.
fn local_target(target: &TerminalRef) -> Result<Uuid, AgentError> {
    if !target.is_local() {
        return Err(err(
            ErrorCode::RemoteUnsupported,
            "a Terminal on another Host cannot be linked yet",
        ));
    }
    Ok(target.terminal)
}

/// Candidate rights of a set of Terminals being edited together.
struct Draft<'a> {
    reg: &'a Registry,
    rights: HashMap<Uuid, (Arc<Terminal>, TerminalRights)>,
}

impl<'a> Draft<'a> {
    fn new(reg: &'a Registry) -> Draft<'a> {
        Draft {
            reg,
            rights: HashMap::new(),
        }
    }

    fn of(&mut self, t: &Arc<Terminal>) -> &mut TerminalRights {
        &mut self
            .rights
            .entry(t.id)
            .or_insert_with(|| (t.clone(), t.rights()))
            .1
    }

    fn edits(self) -> Vec<(Arc<Terminal>, TerminalRights)> {
        self.rights.into_values().collect()
    }

    /// Add `holder`'s Link to `target` on both records (or change its Answer prompts).
    /// `exists`: what an existing Link means (`Err` refuses, `Ok` updates it).
    fn link(
        &mut self,
        holder: &Arc<Terminal>,
        target: &Arc<Terminal>,
        answer_prompts: bool,
        by: &Grantor,
        update: bool,
    ) -> Result<(), AgentError> {
        if holder.id == target.id {
            return Err(err(
                ErrorCode::SelfTarget,
                "a Terminal cannot hold a Link to itself",
            ));
        }
        let at_ms = now_ms();
        let tref = TerminalRef::local(target.id);
        let href = TerminalRef::local(holder.id);
        let hr = self.of(holder);
        match hr.links.iter_mut().find(|l| l.target == tref) {
            Some(_) if !update => {
                return Err(err(
                    ErrorCode::AlreadyHeld,
                    format!("{} already holds a Link to {}", holder.id, target.id),
                ))
            }
            Some(l) => l.answer_prompts = answer_prompts,
            None => {
                if hr.links.len() >= LINKS_MAX {
                    return Err(err(
                        ErrorCode::LimitReached,
                        format!("a Terminal holds at most {LINKS_MAX} Links"),
                    ));
                }
                hr.links.push(Link {
                    target: tref,
                    answer_prompts,
                    by: by.clone(),
                    at_ms,
                });
            }
        }
        let tr = self.of(target);
        match tr.inbound.iter_mut().find(|l| l.holder == href) {
            Some(l) => l.answer_prompts = answer_prompts,
            None => tr.inbound.push(InboundLink {
                holder: href,
                answer_prompts,
                by: by.clone(),
                at_ms,
                rev: 0,
                write: None,
                control: None,
            }),
        }
        Ok(())
    }

    /// The holder's display copy of its Link to `target` on another Host (`update`: change
    /// Answer prompts of one that exists, else refuse one that exists).
    fn copy(
        &mut self,
        holder: &Arc<Terminal>,
        target: &TerminalRef,
        answer_prompts: bool,
        by: &Grantor,
        update: bool,
    ) -> Result<(), AgentError> {
        let hr = self.of(holder);
        match hr.links.iter_mut().find(|l| &l.target == target) {
            Some(l) if update => l.answer_prompts = answer_prompts,
            Some(_) => {
                return Err(err(
                    ErrorCode::AlreadyHeld,
                    format!("{} already holds a Link to {}", holder.id, target.terminal),
                ))
            }
            None if update => {
                return Err(err(
                    ErrorCode::NotFound,
                    format!("{} holds no Link to {}", holder.id, target.terminal),
                ))
            }
            None => {
                if hr.links.len() >= LINKS_MAX {
                    return Err(err(
                        ErrorCode::LimitReached,
                        format!("a Terminal holds at most {LINKS_MAX} Links"),
                    ));
                }
                hr.links.push(Link {
                    target: target.clone(),
                    answer_prompts,
                    by: by.clone(),
                    at_ms: now_ms(),
                });
            }
        }
        Ok(())
    }

    /// Change Answer prompts of an existing Link.
    fn set_answer(
        &mut self,
        holder: &Arc<Terminal>,
        target: &Arc<Terminal>,
        answer_prompts: bool,
        by: &Grantor,
    ) -> Result<(), AgentError> {
        if self
            .of(holder)
            .link_to(&TerminalRef::local(target.id))
            .is_none()
        {
            return Err(err(
                ErrorCode::NotFound,
                format!("{} holds no Link to {}", holder.id, target.id),
            ));
        }
        self.link(holder, target, answer_prompts, by, true)
    }

    /// Remove `holder`'s Link to `target` (local ids) from whichever records are listed.
    fn unlink(&mut self, holder: Uuid, target: Uuid) -> bool {
        let (tref, href) = (TerminalRef::local(target), TerminalRef::local(holder));
        let mut found = false;
        if let Some(h) = self.reg.terminals.get(&holder).cloned() {
            let hr = self.of(&h);
            let n = hr.links.len();
            hr.links.retain(|l| l.target != tref);
            found |= hr.links.len() != n;
        }
        if let Some(t) = self.reg.terminals.get(&target).cloned() {
            let tr = self.of(&t);
            let n = tr.inbound.len();
            tr.inbound.retain(|l| l.holder != href);
            found |= tr.inbound.len() != n;
        }
        found
    }
}

/// What a granted request does, before it is removed from the requester's record. For a
/// Link, `answer_prompts` is what the person chose; what the request asked is ignored (D3).
/// Onto a Link that exists already it only raises Answer prompts, never lowers them.
fn grant_request(
    draft: &mut Draft<'_>,
    reg: &Registry,
    holder: &Arc<Terminal>,
    right: &RequestedRight,
    picked: Option<&TerminalRef>,
    answer_prompts: bool,
    by: &Grantor,
) -> Result<(), AgentError> {
    match right {
        // Only a person at a Desktop grants a removal, through `term.rights`, which
        // `super::ring_admin` takes before it reaches here (slice 6, R5).
        RequestedRight::RingRemove { .. } => Err(err(
            ErrorCode::PersonOnly,
            "a removal is approved by a person in the xshell app",
        )),
        // A kind this Daemon does not know (only read from a newer peer's record): it can
        // only be declined.
        RequestedRight::Other { .. } => Err(err(
            ErrorCode::BadRequest,
            "this request is of a kind this xshell does not know; it can only be declined",
        )),
        RequestedRight::Control => {
            draft.of(holder).control = true;
            Ok(())
        }
        RequestedRight::Link { target, .. } => {
            // The target the person picked, else the one the request named (G2).
            let target = picked.or(target.as_ref()).ok_or_else(|| {
                err(
                    ErrorCode::BadRequest,
                    "this request names no Terminal: pick the target to grant it with",
                )
            })?;
            let target = listed_agent(reg, local_target(target)?, "target")?;
            if target.id == holder.id {
                return Err(err(
                    ErrorCode::SelfTarget,
                    "a Terminal cannot hold a Link to itself",
                ));
            }
            let had = draft
                .of(holder)
                .link_to(&TerminalRef::local(target.id))
                .is_some_and(|l| l.answer_prompts);
            draft.link(holder, &target, answer_prompts || had, by, true)
        }
    }
}

/// Change Terminal `holder`'s rights as a person does (`by`: a Desktop, or the user on the
/// agent surface) and save it; its rights after the change.
pub(crate) fn change(
    d: &Daemon,
    reg: &mut Registry,
    by: &Grantor,
    holder: &Arc<Terminal>,
    c: RightsChange,
) -> Result<TerminalRights, AgentError> {
    let mut draft = Draft::new(reg);
    let agent = || -> Result<(), AgentError> {
        if is_agent(&holder.spec()) {
            Ok(())
        } else {
            Err(err(
                ErrorCode::NotAgent,
                format!(
                    "{} is a shell: only an agent Terminal holds rights",
                    holder.id
                ),
            ))
        }
    };
    let own = d.ring.sign_key_if_any();
    // A target named with this Host's own key is a local one.
    let localize = |t: TerminalRef| match &t.host {
        Some(h) if own.as_deref() == Some(h.as_str()) => TerminalRef::local(t.terminal),
        _ => t,
    };
    match c {
        // The holder's display copy of a Link to a Terminal on another Host (slice 5): the
        // record that authorizes is the target's, on its Host (written there first).
        RightsChange::LinkAdd {
            target,
            answer_prompts,
        } if !localize(target.clone()).is_local() => {
            agent()?;
            draft.copy(holder, &target, answer_prompts, by, false)?;
        }
        RightsChange::LinkSetAnswer {
            target,
            answer_prompts,
        } if !localize(target.clone()).is_local() => {
            draft.copy(holder, &target, answer_prompts, by, true)?;
        }
        RightsChange::LinkRemove { target } if !localize(target.clone()).is_local() => {
            let hr = draft.of(holder);
            let n = hr.links.len();
            hr.links.retain(|l| l.target != target);
            if hr.links.len() == n {
                return Err(err(
                    ErrorCode::NotFound,
                    format!("{} holds no Link to {}", holder.id, target.terminal),
                ));
            }
        }
        RightsChange::LinkAdd {
            target,
            answer_prompts,
        } => {
            agent()?;
            let target = listed_agent(reg, local_target(&localize(target))?, "target")?;
            draft.link(holder, &target, answer_prompts, by, false)?;
        }
        RightsChange::LinkSetAnswer {
            target,
            answer_prompts,
        } => {
            let target = listed_agent(reg, local_target(&localize(target))?, "target")?;
            draft.set_answer(holder, &target, answer_prompts, by)?;
        }
        RightsChange::LinkRemove { target } => {
            let target = localize(target);
            if !draft.unlink(holder.id, local_target(&target)?) {
                return Err(err(
                    ErrorCode::NotFound,
                    format!("{} holds no Link to {}", holder.id, target.terminal),
                ));
            }
        }
        RightsChange::Control { on } => {
            if on {
                agent()?;
            }
            draft.of(holder).control = on;
        }
        RightsChange::Grant { request, .. } | RightsChange::Decline { request } => {
            let (granted, picked, answer_prompts) = match &c {
                RightsChange::Grant {
                    target,
                    answer_prompts,
                    ..
                } => (true, target.clone(), *answer_prompts),
                _ => (false, None, false),
            };
            let Some(req) = holder
                .rights()
                .requests
                .iter()
                .find(|r| r.id == request)
                .cloned()
            else {
                return Err(err(
                    ErrorCode::NotFound,
                    format!("{} has no request {request}", holder.id),
                ));
            };
            if granted {
                grant_request(
                    &mut draft,
                    reg,
                    holder,
                    &req.right,
                    picked.as_ref(),
                    answer_prompts,
                    by,
                )?;
            }
            if !granted {
                super::ring_admin::declined(d, &req.right);
            }
            // Kept, ended, so the agent can read how its request went.
            let state = if granted {
                RequestState::Given
            } else {
                RequestState::Declined
            };
            draft.of(holder).end_request(request, state, now_ms());
        }
        // On the target's Host: the inbound Link of a holder on another Host, written only
        // at the revision the change expects (review P1).
        RightsChange::InboundAdd {
            holder: h,
            answer_prompts,
            write,
        } => {
            super::peer_rights::remote_holder(d, &reg.peer, &h, true)?;
            agent()?;
            super::peer_rights::inbound_add(
                draft.of(holder),
                &h,
                answer_prompts,
                by.clone(),
                None,
                &write,
            )?;
        }
        RightsChange::InboundSetAnswer {
            holder: h,
            answer_prompts,
            write,
        } => {
            super::peer_rights::remote_holder(d, &reg.peer, &h, true)?;
            super::peer_rights::inbound_set_answer(draft.of(holder), &h, answer_prompts, &write)?;
        }
        RightsChange::InboundRemove { holder: h, write } => {
            super::peer_rights::remote_holder(d, &reg.peer, &h, false)?;
            // The person's path (a Desktop): an empty slot is fenced with a tombstone.
            super::peer_rights::inbound_remove(draft.of(holder), &h, &write, true)?;
        }
        // On the holder's Host (E10): the request was given with a Link across Hosts the
        // Desktop already wrote on both Hosts; it ends `given`, and no Link is made here.
        // Only a Link request, and only with its display copy here (final review, finding
        // 6): any other kind is granted through `grant` (a Ring removal runs its removal).
        RightsChange::GrantGiven { request, target } => {
            let Some(req) = holder
                .rights()
                .requests
                .iter()
                .find(|r| r.id == request)
                .cloned()
            else {
                return Err(err(
                    ErrorCode::NotFound,
                    format!("{} has no request {request}", holder.id),
                ));
            };
            let RequestedRight::Link { target: named, .. } = &req.right else {
                return Err(err(
                    ErrorCode::BadRequest,
                    "grant-given records only a Link request granted across Hosts; grant this request with grant",
                ));
            };
            let target = target.or_else(|| named.clone());
            let copied = target.as_ref().is_some_and(|t| {
                !localize(t.clone()).is_local() && draft.of(holder).link_to(t).is_some()
            });
            if !copied {
                return Err(err(
                    ErrorCode::BadRequest,
                    "grant-given needs the Link to the Terminal on another Host recorded here first (link-add)",
                ));
            }
            draft
                .of(holder)
                .end_request(request, RequestState::Given, now_ms());
        }
    }
    let edits = draft.edits();
    // Control across Hosts (final review, finding 2): the generation issued, or the removal
    // owed to other Hosts, is saved before the flag is.
    let was = holder.rights().control;
    let now = edits
        .iter()
        .find(|(t, _)| t.id == holder.id)
        .map_or(was, |(_, r)| r.control);
    let undo = if was != now {
        Some(super::peer_rights::held_change(d, reg, holder.id, now, by)?)
    } else {
        None
    };
    if let Err(e) = apply(d, reg, edits) {
        if let Some(before) = undo {
            super::peer_rights::held_undo(d, reg, before);
        }
        return Err(e);
    }
    Ok(holder.rights())
}

/// A Terminal (holder `holder`) gives or removes a Link it may give (Control, or its own
/// removal): like [`change`], with `by` naming it.
pub(crate) fn link_add(
    d: &Daemon,
    reg: &Registry,
    by: &Grantor,
    holder: &Arc<Terminal>,
    target: &Arc<Terminal>,
    answer_prompts: bool,
) -> Result<TerminalRights, AgentError> {
    if !is_agent(&holder.spec()) {
        return Err(err(
            ErrorCode::NotAgent,
            format!(
                "{} is a shell: only an agent Terminal holds rights",
                holder.id
            ),
        ));
    }
    if !is_agent(&target.spec()) {
        return Err(err(
            ErrorCode::NotAgent,
            format!("the target {} is a shell, not an agent Terminal", target.id),
        ));
    }
    let mut draft = Draft::new(reg);
    draft.link(holder, target, answer_prompts, by, false)?;
    apply(d, reg, draft.edits())?;
    Ok(holder.rights())
}

/// Remove `holder`'s Link to `target`.
pub(crate) fn link_remove(
    d: &Daemon,
    reg: &Registry,
    holder: &Arc<Terminal>,
    target: &TerminalRef,
) -> Result<TerminalRights, AgentError> {
    let mut draft = Draft::new(reg);
    if !draft.unlink(holder.id, local_target(target)?) {
        return Err(err(
            ErrorCode::NotFound,
            format!("{} holds no Link to {}", holder.id, target.terminal),
        ));
    }
    apply(d, reg, draft.edits())?;
    Ok(holder.rights())
}

/// A display copy as it was seen before a `peer.links` query.
pub(crate) type SeenCopy = Link;

/// Drop those of `holder`'s display copies `seen` before the query whose target is not in
/// `keep` (the target Host's authoritative `peer.links` answer, E4).
pub(crate) fn drop_copies(
    d: &Daemon,
    reg: &Registry,
    holder: Uuid,
    seen: &[SeenCopy],
    keep: &[Uuid],
) -> Result<usize, AgentError> {
    let Some(h) = reg.terminals.get(&holder).cloned() else {
        return Ok(0);
    };
    let mut r = h.rights();
    let n = r.links.len();
    // Only a copy exactly as it was seen before the query (same target, Answer prompts,
    // grantor and time), and that the target's Host does not list.
    r.links
        .retain(|l| !seen.contains(l) || keep.contains(&l.target.terminal));
    let dropped = n - r.links.len();
    if dropped > 0 {
        apply(d, reg, vec![(h, r)])?;
    }
    Ok(dropped)
}

/// The edits that end the rights of Terminal `id`, which is being closed: every Link to it
/// and from it, on both ends, and its own record's rights. Staged in place (registry
/// locked), to be saved with the close itself; the [`Undo`] puts them back if that save does
/// not take.
pub(crate) fn on_closed(reg: &Registry, id: Uuid) -> Undo {
    let me = TerminalRef::local(id);
    let mut edits = Vec::new();
    for t in reg.terminals.values() {
        if t.id == id {
            continue;
        }
        let mut r = t.rights();
        let n = (r.links.len(), r.inbound.len());
        r.links.retain(|l| l.target != me);
        r.inbound.retain(|l| l.holder != me);
        // Requests naming it stay until a person answers them: a request's fate says nothing
        // about whether its target exists (G2, no oracle).
        if (r.links.len(), r.inbound.len()) != n || r != t.rights() {
            edits.push((t.clone(), r));
        }
    }
    if let Some(closing) = reg.terminals.get(&id) {
        if !closing.rights().is_empty() {
            edits.push((closing.clone(), TerminalRights::default()));
        }
    }
    stage(edits)
}

/// Ends the requests nobody answered within `REQUEST_TTL_MS` (`expired`) and drops answered
/// ones past their bound, in every record, saved like any rights change. Called hourly (a
/// restore does the same in [`sweep_restored`]); a record changes only when something is due.
pub(crate) fn sweep_requests(d: &Daemon, reg: &Registry) {
    let now = now_ms();
    let edits: Vec<_> = reg
        .terminals
        .values()
        .filter_map(|t| {
            let mut r = t.rights();
            r.prune(now).then(|| (t.clone(), r))
        })
        .collect();
    if edits.is_empty() {
        return;
    }
    if let Err(e) = apply(d, reg, edits) {
        crate::log!("WARN", "could not end expired requests: {}", e.message);
    }
}

/// After a restore: both records of every local Link must be there. A Link whose other end
/// was not restored (or is no agent Terminal) is dropped on both sides, and a shell keeps no
/// rights. The target's record decides Answer prompts. Registry locked; `true` when
/// something changed (the restore saves it).
pub(crate) fn sweep_restored(reg: &Registry) -> bool {
    let listed = |id: &Uuid| reg.terminals.get(id).cloned();
    let mut changed = false;
    let all: Vec<(Arc<Terminal>, TerminalRights, bool)> = reg
        .terminals
        .values()
        .map(|t| (t.clone(), t.rights(), is_agent(&t.spec())))
        .collect();
    let rights_of = |id: &Uuid| {
        all.iter()
            .find(|(t, _, _)| t.id == *id)
            .map(|(_, r, agent)| (r.clone(), *agent))
    };
    for (t, r, agent) in &all {
        let me = TerminalRef::local(t.id);
        let mut n = r.clone();
        if !agent {
            n = TerminalRights::default();
        } else {
            n.links.retain_mut(|l| {
                if !l.target.is_local() {
                    // Another Host's Terminal: kept for a later slice.
                    return true;
                }
                match rights_of(&l.target.terminal) {
                    Some((tr, true)) if listed(&l.target.terminal).is_some() => {
                        match tr.inbound_from(&me) {
                            Some(i) => {
                                l.answer_prompts = i.answer_prompts;
                                true
                            }
                            None => false,
                        }
                    }
                    _ => false,
                }
            });
            n.inbound.retain(|l| {
                if !l.holder.is_local() {
                    return true;
                }
                matches!(
                    rights_of(&l.holder.terminal),
                    Some((hr, true)) if hr.link_to(&me).is_some()
                )
            });
        }
        let links_dropped = n != *r;
        // A removal never survives a restart (slice 6): its request ends `expired`.
        let removals: Vec<Uuid> = n
            .requests
            .iter()
            .filter(|q| matches!(q.right, RequestedRight::RingRemove { .. }))
            .map(|q| q.id)
            .collect();
        for id in &removals {
            n.end_request(*id, RequestState::Expired, now_ms());
        }
        // Requests that expired while the Daemon was down end now; the history keeps its bound.
        let pruned = n.prune(now_ms()) || !removals.is_empty();
        if links_dropped {
            crate::log!(
                "WARN",
                "terminal {}: rights whose other end was not restored are dropped",
                t.id
            );
        }
        if links_dropped || pruned {
            t.set_rights(n);
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rights_cost_nothing_when_empty() {
        assert_eq!(rights_bytes(&TerminalRights::default()), 0);
        let r = TerminalRights {
            control: true,
            ..Default::default()
        };
        assert!(rights_bytes(&r) > RIGHTS_OVERHEAD);
    }

    #[test]
    fn a_raw_shell_is_no_agent() {
        let shell = LaunchSpec {
            shell_mode: Some("raw".into()),
            ..Default::default()
        };
        assert!(!is_agent(&shell));
        assert!(is_agent(&LaunchSpec::default()));
        assert!(is_agent(&LaunchSpec {
            agent: Some("pi".into()),
            shell_mode: Some("bash".into()),
            ..Default::default()
        }));
    }
}
