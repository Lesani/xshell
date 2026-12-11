//! The fence between rights changes and the writes they authorize (ADR-0023; review F1, F2).
//!
//! A message or a prompt answer of the agent surface is checked against the rights right
//! before each of its writes to the PTY, and that check and the write it allows happen under
//! the read side of [`Fence`]. Everything that changes what such a check sees takes the write
//! side, under the registry lock: a rights change from before its candidate rights are set
//! until they are saved or put back, the close of a Terminal that ends Links, and a Relaunch
//! listing its replacement. So:
//!
//! - a change is answered only after no write that the old rights allowed can still happen
//!   (it waits for the read side to drain), and
//! - a grant allows a write only once its save succeeded (a writer never sees candidate
//!   rights; a failed save puts the old ones back before the fence opens).
//!
//! A write resolves the records it is checked against (its target, its sender) under the
//! registry lock first, then takes the read side and checks that no change landed in between
//! (the epoch). Lock order: registry, then this fence, then a Terminal's own locks. Nothing
//! takes the registry lock while holding the read side.

use super::registry::Registry;
use super::terminal::Terminal;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use uuid::Uuid;
use xshell_protocol::agent_control::TerminalRef;

/// The write of a guarded message or key was not checked: a change landed between resolving
/// its records and taking the fence. The writer resolves again.
pub(crate) const FENCE_MOVED: &str = "rights changed while checking; checking again";

#[derive(Default)]
pub(crate) struct Fence {
    lock: RwLock<()>,
    /// Bumped by every holder of the write side.
    epoch: AtomicU64,
}

impl Fence {
    /// The write side: held by a change of what guarded writes are checked against (registry
    /// locked).
    pub fn change(&self) -> RwLockWriteGuard<'_, ()> {
        let g = self.lock.write().unwrap_or_else(|e| e.into_inner());
        self.epoch.fetch_add(1, Ordering::SeqCst);
        g
    }

    /// The read side: held by one guarded write, from its check to the write.
    pub fn read(&self) -> RwLockReadGuard<'_, ()> {
        self.lock.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }
}

/// What a message or a prompt answer of the agent surface needs at each of its writes: its
/// target's run it was admitted for, and its sender's right as the current records have it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WriteCheck {
    pub target: Uuid,
    /// The target's run the write was admitted for: a Relaunch in between cancels it.
    pub target_run: u64,
    pub sender: Sender,
    /// It answers a Permission Prompt: a Link with Answer prompts is needed (Control is not
    /// enough).
    pub answer: bool,
    /// The message, to record its Enter for `wait` (none for a prompt answer).
    pub reply: Option<Uuid>,
}

/// Who sends a guarded write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Sender {
    /// The user on this Host.
    User,
    /// A Terminal on this Host, in its run.
    Local(Uuid, u64),
    /// A Terminal on another Host (slice 5): its Link in the target's record, or its Control
    /// across Hosts in this Host's record, at each write, while the session its request came
    /// on lives (review of B2, finding 1).
    Peer(TerminalRef, super::peer_serve::PeerSession),
}

/// The records a [`WriteCheck`] is checked against, resolved under the registry lock.
pub(crate) struct Resolved {
    target: Option<Arc<Terminal>>,
    sender: Option<Arc<Terminal>>,
    /// A Peer sender's Control across Hosts, as this Host's record has it.
    peer_control: bool,
    /// A Peer sender's Host is an effective Daemon member now (review of B2, finding 5).
    peer_member: bool,
    epoch: u64,
}

impl WriteCheck {
    /// A Peer sender's session entry, held from the check to the end of the write: `Err` once
    /// that session is cut (its message is refused, never typed). Other senders: `Ok(None)`.
    pub fn enter_session(&self) -> Result<Option<super::peer_serve::GateEntry<'_>>, ()> {
        match &self.sender {
            Sender::Peer(_, s) => s.0.enter().map(Some).ok_or(()),
            _ => Ok(None),
        }
    }

    /// The current records (registry locked).
    pub fn resolve(&self, fence: &Fence, reg: &Registry) -> Resolved {
        Resolved {
            target: reg.terminals.get(&self.target).cloned(),
            sender: match &self.sender {
                Sender::Local(id, _) => reg.terminals.get(id).cloned(),
                _ => None,
            },
            peer_control: match &self.sender {
                Sender::Peer(holder, _) => reg.peer.active(holder).is_some(),
                _ => false,
            },
            peer_member: match &self.sender {
                Sender::Peer(holder, _) => {
                    holder.host.as_deref().is_some_and(|h| reg.peer.member(h))
                }
                _ => false,
            },
            epoch: fence.epoch(),
        }
    }

    /// Whether a write to `on` may happen now, with the fence's read side held and `r` its
    /// records: `Err(FENCE_MOVED)` when a change landed since `r` was resolved.
    pub fn allows(&self, fence: &Fence, r: &Resolved, on: &Terminal) -> Result<bool, &'static str> {
        if fence.epoch() != r.epoch {
            return Err(FENCE_MOVED);
        }
        // The Terminal being written is the listed one, in the run the write was admitted for.
        let Some(target) = &r.target else {
            return Ok(false);
        };
        if !std::ptr::eq(Arc::as_ptr(target), on) || on.id != self.target {
            return Ok(false);
        }
        if on.run != self.target_run {
            return Ok(false);
        }
        let (sender_id, sender_run) = match &self.sender {
            Sender::User => return Ok(true),
            Sender::Local(id, run) => (*id, *run),
            Sender::Peer(holder, session) => {
                if session.0.is_cut() || !r.peer_member {
                    return Ok(false);
                }
                let link = on.rights().inbound_from(holder).cloned();
                return Ok(match link {
                    Some(l) if l.answer_prompts => true,
                    Some(_) if !self.answer => true,
                    _ => !self.answer && r.peer_control,
                });
            }
        };
        // The sender is the listed Terminal in the run that sent it, not being closed.
        let Some(sender) = &r.sender else {
            return Ok(false);
        };
        if sender.run != sender_run || sender.close_intent() || sender.is_exited() {
            return Ok(false);
        }
        let link = on
            .rights()
            .inbound_from(&TerminalRef::local(sender_id))
            .cloned();
        Ok(match link {
            Some(l) if l.answer_prompts => true,
            Some(_) if !self.answer => true,
            _ => !self.answer && sender.rights().control,
        })
    }
}

/// The gate of a guarded prompt answer to `on` (`super::terminal::Input::Keys`): its records
/// resolved under the registry lock, checked under the fence's read side, then the write.
pub(crate) fn keys_gate(
    d: &Arc<super::registry::Daemon>,
    on: &Arc<Terminal>,
) -> super::terminal::KeysGateFactory {
    let (dw, tw) = (Arc::downgrade(d), Arc::downgrade(on));
    Box::new(move |check: WriteCheck| -> super::terminal::KeysGate {
        Box::new(move |write| {
            let refused = || super::terminal::REVOKED.to_string();
            let (Some(d), Some(t)) = (dw.upgrade(), tw.upgrade()) else {
                return Err(refused());
            };
            for _ in 0..16 {
                let resolved = {
                    let reg = d.reg.lock().unwrap();
                    check.resolve(&d.agent_ops.fence, &reg)
                };
                let _held = d.agent_ops.fence.read();
                let Ok(_session) = check.enter_session() else {
                    return Err(refused());
                };
                match check.allows(&d.agent_ops.fence, &resolved, &t) {
                    Err(_) => continue,
                    Ok(false) => return Err(refused()),
                    Ok(true) => {
                        d.test_point(t.id, super::TestPoint::KeysRightsChecked);
                        return Ok(write());
                    }
                }
            }
            Err(FENCE_MOVED.to_string())
        })
    })
}
