//! Daemons meet as Peers (ADR-0023, slice 5): the wire types a Daemon H sends another
//! Daemon G over a Relay session that H opened, and a Desktop's record of Control across
//! Hosts (`ring.control`).
//!
//! G gives such a session the connection role **Peer**. The calling Host is never named in
//! a frame: it is the Roster member the session proved to be. A Peer connection's hello
//! lists [`crate::cap::AGENT_PEER`]; it is sent no `terminals` list and no broadcast and may
//! send only `peer.op`, `peer.forget` and `peer.links`
//! ([`crate::msg::ClientMsg::PeerOp`], [`crate::msg::ClientMsg::PeerForget`],
//! [`crate::msg::ClientMsg::PeerLinks`]). Every answer is a `res`; a refusal's `err` is
//! `<code>: <message>` ([`crate::agent_control::AgentError`]).
//!
//! Terminals in a Peer frame are named relative to G: a [`TerminalRef`] or
//! [`crate::agent_control::TerminalArg`] without `host` is on G; one with `host` names H's
//! sign key (a holder on H). See `slice5-wire.md` for every shape and the rules of each.

use crate::agent_control::{Grantor, TerminalRef};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use uuid::Uuid;

/// The largest `peer.*` frame G reads, in bytes of the frame (checked before it is
/// allocated).
pub const PEER_FRAME_MAX: usize = 256 * 1024;
/// The largest first frame (the hello) either side of a Peer connection reads, in bytes of
/// the frame: a hello is small, and nothing larger is buffered before the protocol is agreed.
pub const PEER_HELLO_MAX: usize = 16 * 1024;
/// Requests one Peer connection may have in flight on G; more are refused `limit_reached`.
pub const PEER_INFLIGHT_MAX: usize = 32;
/// Operations per minute G takes from one Peer Host (over all its sessions).
pub const PEER_OPS_PER_MINUTE: u32 = 600;
/// Waits G holds at once for one Peer Host (each remote caller also has
/// [`crate::agent_control::WAITS_PER_CALLER`], and the Daemon
/// [`crate::agent_control::WAITS_MAX`]).
pub const PEER_WAITS_PER_HOST: usize = 16;
/// The most Terminals one `peer.forget` or `peer.links` names.
pub const PEER_TERMINALS_MAX: usize = 256;
/// H's whole deadline for a Ring-wide `terminals` or `projects`.
pub const RING_LIST_DEADLINE: Duration = Duration::from_secs(10);
/// H's deadline for a forwarded `wait` is its `timeoutS` plus this.
pub const WAIT_SLACK: Duration = Duration::from_secs(15);
/// H closes its session to a Host after this long with nothing in flight.
pub const PEER_IDLE_INITIATOR: Duration = Duration::from_secs(300);
/// G closes a Peer connection after this long with nothing in flight.
pub const PEER_IDLE_RESPONDER: Duration = Duration::from_secs(600);
/// H does not dial a Host again for this long after an open failed.
pub const PEER_DIAL_BACKOFF: Duration = Duration::from_secs(5);

/// The Terminal on H that a `peer.op` is made for, as H names it. G trusts only that H
/// says so (a taken-over H can name any of its own Terminals); the Host is the session's
/// member. `run` is informational. `name` and `agent` go, cleaned, into the sender line G
/// writes (`agent` only when it is one of the known agents).
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PeerCaller {
    pub terminal: Uuid,
    pub run: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// The generation of Control across Hosts on the target's Host that a Link write
    /// (`link-add`) was issued under (review of B2, finding 2): the target's Host refuses
    /// the write under any other generation, so a delayed write never lands under a later
    /// grant. Required with `link-add`; ignored otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
}

/// The condition of a write across Hosts (E4, review P1): idempotent and conditional.
///
/// Every cross-Host record (one holder's inbound Link slot on a target) has a revision,
/// 0 before its first write, that survives a removal (a tombstone). A write names the
/// revision it expects (`expect`) and its own id (`id`, new per write, kept across its
/// retries). It applies only while the slot is at `expect`, and advances it by one; a
/// retry of the write that made the slot what it is (the answer was lost) is answered
/// `unchanged`; anything else, a delayed retry of an older add, enable or remove
/// included, is `conflict`. Answer prompts changes are writes like the others.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PeerWrite {
    pub id: Uuid,
    pub expect: u64,
}

/// A cross-Host record's revision and the write that made it (a tombstone keeps both).
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct Revision {
    pub rev: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<Uuid>,
}

/// What a [`PeerWrite`] may do to a record at a [`Revision`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WriteCheck {
    /// Apply it; the record's revision becomes this.
    Apply(Revision),
    /// It is what made the record what it is: answer as applied, change nothing.
    Unchanged,
    /// The record moved on: `conflict`, change nothing.
    Conflict,
}

impl Revision {
    pub fn check(&self, w: &PeerWrite) -> WriteCheck {
        if self.rev > 0 && self.write == Some(w.id) {
            WriteCheck::Unchanged
        } else if self.rev != w.expect {
            WriteCheck::Conflict
        } else {
            WriteCheck::Apply(Revision {
                rev: self.rev + 1,
                write: Some(w.id),
            })
        }
    }
}

/// A Desktop's change of Control across Hosts on the Daemon it is connected to
/// (`ring.control`, Desktop role only): whether a Terminal on another Host holds Control
/// as this Host knows it. The record is durable on this Host (E1, E2).
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum ControlChange {
    /// Terminal `holder` (its `host` set: another Host) holds Control, as granted under
    /// `generation` (chosen by the granting Desktop, greater than every generation it gave
    /// or removed for that holder). Applies when this Host has no record of `holder`, or an
    /// older generation, and has removed no generation at or above it.
    Set {
        holder: TerminalRef,
        generation: u64,
    },
    /// Remove `holder`'s Control of `generation` and every older one; `atMs` is the
    /// person's removal time, kept for display only (no clock decides anything). A newer
    /// generation stays. Whatever the outcome (`stale` included), it drops every Link the
    /// holder gave under a generation at or below `generation` (review P2: each Link
    /// records the generation that authorized it, see [`ControlRecord::apply`]).
    #[serde(rename_all = "camelCase")]
    Remove {
        holder: TerminalRef,
        generation: u64,
        at_ms: u64,
    },
    /// The records: answered with [`ControlHolders`].
    List,
}

/// One Terminal on another Host that holds Control, as this Host knows it.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ControlHolder {
    pub holder: TerminalRef,
    /// `on`: the generation in force; not `on`: the highest generation removed (a tombstone:
    /// a new `set` must be above it).
    pub generation: u64,
    pub by: Grantor,
    #[serde(default)]
    pub at_ms: u64,
    /// Whether Control is in force (`true` in `holders`, `false` in `removed`).
    #[serde(default = "in_force")]
    pub on: bool,
    /// The holder was closed on its Host: Control there ended for good (`generation` is then
    /// u64::MAX, beyond what JavaScript numbers hold exactly; test this flag instead).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub closed: bool,
}

fn in_force() -> bool {
    true
}

/// A Host's durable record of one holder's Control across Hosts (E1, E2, review P2): the
/// generation it holds now, if any, and the highest generation removed (a tombstone).
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct ControlRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<u64>,
    #[serde(default)]
    pub removed: u64,
}

/// What applying a [`ControlChange`] does: its outcome, and the generation up to which the
/// holder's Links given under Control must be dropped (`cleanup`), outcome regardless.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ControlStep {
    pub outcome: ControlOutcome,
    pub cleanup: Option<u64>,
}

impl ControlRecord {
    /// Applies a `set` or `remove` (`list` changes nothing).
    pub fn apply(&mut self, change: &ControlChange) -> ControlStep {
        match *change {
            ControlChange::Set { generation, .. } => {
                let outcome = if self.active == Some(generation) {
                    ControlOutcome::Unchanged
                } else if generation <= self.removed || self.active.is_some_and(|a| a > generation)
                {
                    ControlOutcome::Stale
                } else {
                    self.active = Some(generation);
                    ControlOutcome::Applied
                };
                ControlStep {
                    outcome,
                    cleanup: None,
                }
            }
            ControlChange::Remove { generation, .. } => {
                let raised = generation > self.removed;
                self.removed = self.removed.max(generation);
                let outcome = match self.active {
                    Some(a) if a <= generation => {
                        self.active = None;
                        ControlOutcome::Applied
                    }
                    Some(_) => ControlOutcome::Stale,
                    None if raised => ControlOutcome::Applied,
                    None => ControlOutcome::Unchanged,
                };
                ControlStep {
                    outcome,
                    cleanup: Some(generation),
                }
            }
            ControlChange::List => ControlStep {
                outcome: ControlOutcome::Unchanged,
                cleanup: None,
            },
        }
    }
}

/// Whether `link` survives a removal of `holder`'s Control up to generation `upto`: only a
/// Link that holder gave under a newer generation (or one a person gave) does.
pub fn survives_cleanup(
    link: &crate::agent_control::InboundLink,
    holder: &TerminalRef,
    upto: u64,
) -> bool {
    let by_holder = matches!(&link.by, Grantor::Terminal { terminal } if terminal == holder);
    !(by_holder && link.control.is_some_and(|g| g <= upto))
}

/// How a `ring.control` `set` or `remove` went.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum ControlOutcome {
    /// Saved durably.
    Applied,
    /// Nothing to do: the record already says so (a repeated change).
    Unchanged,
    /// Not applied: a newer generation was given or removed meanwhile.
    Stale,
}

/// The answer to a `ring.control` `set` or `remove`: what happened and the holder's record
/// after it (absent: none).
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ControlAnswer {
    pub outcome: ControlOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<ControlHolder>,
}

/// The answer to a `ring.control` `list`.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct ControlHolders {
    /// Holders with Control in force (`on: true`).
    pub holders: Vec<ControlHolder>,
    /// Holders without Control in force whose removal is remembered (`on: false`,
    /// `generation` = the highest removed): a Desktop turning Control on picks a generation
    /// above it.
    #[serde(default)]
    pub removed: Vec<ControlHolder>,
}

/// The answer to `term.rights.read` ([`crate::cap::TERM_RIGHTS_READ`]): one Terminal's
/// rights as its Daemon holds them at the moment of the read, taken under the registry lock
/// (never a cached list). A person's client verifies its own writes against it: a slot's
/// `write` is the id of the write that produced its current revision.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct RightsRead {
    pub terminal: Uuid,
    /// Its record: `links` (as holder; a target on another Host is a display copy),
    /// `inbound` (authoritative, with `rev`/`write`/`control`), `removed` (tombstones), its
    /// own `control` flag, `requests` and `answered` (none for a Mobile).
    pub rights: crate::agent_control::TerminalRights,
    /// Every slot of a holder on another Host on this Terminal: live (`removed: false`, the
    /// Link's revision) or tombstoned (`removed: true`, the removal's revision).
    pub slots: Vec<RightsSlot>,
    /// Control across Hosts this Host keeps for other Hosts' Terminals: every holder it has a
    /// record of, active or ended (an ended one is a barrier: `removed` ≥ any generation set
    /// again is `stale`; a forgotten, closed holder has `removed` = 2^64-1).
    pub control: Vec<ControlState>,
    /// Rights across Hosts are bound to the running Ring and this Host's enrollment; until
    /// then nothing of another Host is served.
    pub bound: bool,
    /// As the holder's Host (H): Control across Hosts of this Terminal, with the removals H
    /// owes other Hosts (final review, finding 2). A Desktop read only (capability
    /// [`crate::cap::TERM_CONTROL_DEBT`]); absent for a Mobile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_control: Option<HeldControl>,
}

/// [`RightsRead::held_control`]: Control this Terminal holds on other Hosts, as its own Host
/// issued it.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct HeldControl {
    /// Control is on (the Terminal's own flag).
    pub on: bool,
    /// The generation this Host issued when Control was last turned on (0: never). While
    /// `on`, the generation to `ring.control set` on every other Host.
    pub generation: u64,
    /// The highest generation turned off (0: none).
    pub removed_generation: u64,
    /// Who turned it off last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_by: Option<crate::agent_control::Grantor>,
    /// Removals this Host owes other Hosts: `ring.control remove {holder, generation}` there,
    /// then `term.control.removed` here. Kept across a re-enable until acknowledged.
    #[serde(default)]
    pub owed: Vec<OwedRemoval>,
}

/// One entry of [`HeldControl::owed`].
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct OwedRemoval {
    /// The Host's sign key.
    pub host: String,
    pub generation: u64,
}

/// One slot of [`RightsRead::slots`].
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RightsSlot {
    pub holder: TerminalRef,
    pub rev: u64,
    /// The write that produced `rev` (absent: made by cleanup, not by a write).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<Uuid>,
    pub removed: bool,
    #[serde(default)]
    pub answer_prompts: bool,
    /// The Control generation a live Link was given under by a Terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<u64>,
}

/// One holder's Control across Hosts in [`RightsRead::control`].
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ControlState {
    pub holder: TerminalRef,
    /// Control in force: `generation` is the active one; else `generation` is the highest
    /// removed (the tombstone a new `set` must exceed).
    pub on: bool,
    pub generation: u64,
    /// The holder was closed on its Host (`generation` = u64::MAX): Control here ended for
    /// good.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub closed: bool,
    /// The active generation, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<u64>,
    /// The highest generation removed.
    #[serde(default)]
    pub removed: u64,
    pub by: Grantor,
    #[serde(default)]
    pub at_ms: u64,
}

/// The answer to a `peer.forget`.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug, Default)]
pub struct Forgot {
    /// Records dropped (Links and Control together).
    pub forgot: usize,
    /// The Terminals whose barrier the target's Host could not keep (at its bound): their
    /// rights there ended, but the holder's Host keeps owing them. Every other Terminal of
    /// the request is acknowledged, each on its own (last review, D).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unbarred: Vec<Uuid>,
}

/// One Link G authorizes whose holder is on the calling Host: the authoritative answer H
/// reconciles its display copies with (E4: H drops a copy only when G answers that the
/// Link does not exist).
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PeerLinkEntry {
    /// The holder, on the calling Host.
    pub holder: Uuid,
    /// The target, on G.
    pub target: Uuid,
    /// The slot's revision (review P1), which a write names as `expect`.
    #[serde(default)]
    pub rev: u64,
    #[serde(default)]
    pub answer_prompts: bool,
}

/// The answer to a `peer.links`.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct PeerLinkList {
    pub links: Vec<PeerLinkEntry>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn t(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn remote(n: u128) -> TerminalRef {
        TerminalRef {
            host: Some("hkey".into()),
            terminal: t(n),
        }
    }

    #[test]
    fn peer_caller_wire_shape() {
        let c = PeerCaller {
            terminal: t(1),
            run: 4,
            name: Some("api fixer".into()),
            agent: Some("claude".into()),
            generation: None,
        };
        let v = json!({"terminal": t(1), "run": 4, "name": "api fixer", "agent": "claude"});
        assert_eq!(serde_json::to_value(&c).unwrap(), v);
        assert_eq!(serde_json::from_value::<PeerCaller>(v).unwrap(), c);
        let bare = PeerCaller {
            terminal: t(1),
            run: 0,
            name: None,
            agent: None,
            generation: None,
        };
        let v = json!({"terminal": t(1), "run": 0});
        assert_eq!(serde_json::to_value(&bare).unwrap(), v);
        assert_eq!(serde_json::from_value::<PeerCaller>(v).unwrap(), bare);
    }

    #[test]
    fn peer_write_wire_shape() {
        let w = PeerWrite {
            id: t(7),
            expect: 2,
        };
        let v = json!({"id": t(7), "expect": 2});
        assert_eq!(serde_json::to_value(w).unwrap(), v);
        assert_eq!(serde_json::from_value::<PeerWrite>(v).unwrap(), w);
        // Both are required.
        assert!(serde_json::from_value::<PeerWrite>(json!({"id": t(7)})).is_err());
    }

    fn write(id: u128, expect: u64) -> PeerWrite {
        PeerWrite { id: t(id), expect }
    }

    /// Review P1: a slot's revision survives a removal, so a delayed retry of an old add
    /// (or of an Answer prompts enable) is `conflict`, never a resurrection; a retry of the
    /// write that made the slot what it is answers `unchanged`.
    #[test]
    fn revisions_survive_removal_and_refuse_delayed_writes() {
        let mut slot = Revision::default();
        // add (id 1, expect 0) → rev 1.
        let add = write(1, 0);
        let WriteCheck::Apply(r) = slot.check(&add) else {
            panic!()
        };
        slot = r;
        assert_eq!(slot.rev, 1);
        // Its answer was lost: the retry changes nothing.
        assert_eq!(slot.check(&add), WriteCheck::Unchanged);
        // enable Answer prompts (id 2) → rev 2; disable (id 3) → rev 3.
        let enable = write(2, 1);
        let WriteCheck::Apply(r) = slot.check(&enable) else {
            panic!()
        };
        slot = r;
        let WriteCheck::Apply(r) = slot.check(&write(3, 2)) else {
            panic!()
        };
        slot = r;
        // A delayed retry of the enable cannot undo the newer disable.
        assert_eq!(slot.check(&enable), WriteCheck::Conflict);
        // remove (id 4) → rev 4, a tombstone.
        let remove = write(4, 3);
        let WriteCheck::Apply(r) = slot.check(&remove) else {
            panic!()
        };
        slot = r;
        assert_eq!(slot.check(&remove), WriteCheck::Unchanged);
        // A delayed retry of the original add finds the tombstone, not an empty slot.
        assert_eq!(slot.check(&add), WriteCheck::Conflict);
        // A new add names the tombstone's revision.
        assert!(matches!(
            slot.check(&write(5, 4)),
            WriteCheck::Apply(Revision { rev: 5, .. })
        ));
    }

    fn set(g: u64) -> ControlChange {
        ControlChange::Set {
            holder: remote(1),
            generation: g,
        }
    }

    fn remove(g: u64) -> ControlChange {
        ControlChange::Remove {
            holder: remote(1),
            generation: g,
            at_ms: 0,
        }
    }

    fn given(by: u128, control: Option<u64>) -> crate::agent_control::InboundLink {
        crate::agent_control::InboundLink {
            holder: TerminalRef::local(t(9)),
            answer_prompts: false,
            by: Grantor::Terminal {
                terminal: remote(by),
            },
            // A clock far behind (or ahead of) the person's: it decides nothing.
            at_ms: 0,
            rev: 0,
            write: None,
            control,
        }
    }

    /// Review P2: Links record the generation that authorized them; removing generation N
    /// drops those of generations <= N whatever the clocks, and does so even when a newer
    /// generation is already active (the removal answers `stale` and still cleans up).
    #[test]
    fn a_control_removal_drops_links_by_generation() {
        let mut rec = ControlRecord::default();
        assert_eq!(rec.apply(&set(5)).outcome, ControlOutcome::Applied);
        assert_eq!(rec.apply(&set(5)).outcome, ControlOutcome::Unchanged);
        // A newer generation arrives before the removal of 5.
        assert_eq!(rec.apply(&set(6)).outcome, ControlOutcome::Applied);
        let step = rec.apply(&remove(5));
        assert_eq!(step.outcome, ControlOutcome::Stale);
        assert_eq!(step.cleanup, Some(5));
        assert_eq!(rec.active, Some(6));
        let holder = remote(1);
        let links = [
            given(1, Some(4)),
            given(1, Some(5)),
            given(1, Some(6)),
            given(1, None),
            given(2, Some(5)),
        ];
        let kept: Vec<Option<u64>> = links
            .iter()
            .filter(|l| survives_cleanup(l, &holder, 5))
            .map(|l| l.control)
            .collect();
        // Generations 4 and 5 of this holder go; 6, a person's Link and another holder's
        // stay.
        assert_eq!(kept, vec![Some(6), None, Some(5)]);
        // Removing 6: applied; a late set of 5 or 6 is stale for good.
        assert_eq!(rec.apply(&remove(6)).outcome, ControlOutcome::Applied);
        assert_eq!(rec.active, None);
        assert_eq!(rec.apply(&set(6)).outcome, ControlOutcome::Stale);
        assert_eq!(rec.apply(&set(5)).outcome, ControlOutcome::Stale);
        assert_eq!(rec.apply(&remove(6)).outcome, ControlOutcome::Unchanged);
        assert_eq!(rec.apply(&set(7)).outcome, ControlOutcome::Applied);
    }

    #[test]
    fn control_change_wire_shapes() {
        for (c, v) in [
            (
                ControlChange::Set {
                    holder: remote(2),
                    generation: 3,
                },
                json!({"op": "set", "holder": {"host": "hkey", "terminal": t(2)}, "generation": 3}),
            ),
            (
                ControlChange::Remove {
                    holder: remote(2),
                    generation: 3,
                    at_ms: 1_765_400_000_000,
                },
                json!({"op": "remove", "holder": {"host": "hkey", "terminal": t(2)},
                    "generation": 3, "atMs": 1_765_400_000_000u64}),
            ),
            (ControlChange::List, json!({"op": "list"})),
        ] {
            assert_eq!(serde_json::to_value(&c).unwrap(), v);
            assert_eq!(serde_json::from_value::<ControlChange>(v).unwrap(), c);
        }
        // `paused`/`resume` are no operations (E1): refused at decode.
        assert!(serde_json::from_value::<ControlChange>(json!({"op": "resume"})).is_err());
        assert!(serde_json::from_value::<ControlChange>(
            json!({"op": "set", "holder": {"terminal": t(2)}})
        )
        .is_err());
    }

    #[test]
    fn control_answers_wire_shapes() {
        let holder = ControlHolder {
            holder: remote(2),
            generation: 3,
            by: Grantor::Desktop,
            at_ms: 5,
            on: true,
            closed: false,
        };
        let a = ControlAnswer {
            outcome: ControlOutcome::Applied,
            current: Some(holder.clone()),
        };
        let v = json!({"outcome": "applied", "current": {"holder": {"host": "hkey",
            "terminal": t(2)}, "generation": 3, "by": {"kind": "desktop"}, "atMs": 5, "on": true}});
        assert_eq!(serde_json::to_value(&a).unwrap(), v);
        assert_eq!(serde_json::from_value::<ControlAnswer>(v).unwrap(), a);
        for (o, s) in [
            (ControlOutcome::Applied, "applied"),
            (ControlOutcome::Unchanged, "unchanged"),
            (ControlOutcome::Stale, "stale"),
        ] {
            let a = ControlAnswer {
                outcome: o,
                current: None,
            };
            let v = json!({ "outcome": s });
            assert_eq!(serde_json::to_value(&a).unwrap(), v);
            assert_eq!(serde_json::from_value::<ControlAnswer>(v).unwrap(), a);
        }
        // A removed generation is listed as a tombstone (`on: false`).
        let gone = ControlHolder {
            generation: 7,
            on: false,
            ..holder.clone()
        };
        let l = ControlHolders {
            holders: vec![holder],
            removed: vec![gone],
        };
        let v = serde_json::to_value(&l).unwrap();
        assert_eq!(v["holders"][0]["generation"], 3);
        assert_eq!(v["removed"][0]["generation"], 7);
        assert_eq!(v["removed"][0]["on"], false);
        assert_eq!(serde_json::from_value::<ControlHolders>(v).unwrap(), l);
        assert_eq!(
            serde_json::to_value(ControlHolders::default()).unwrap(),
            json!({"holders": [], "removed": []})
        );
    }

    #[test]
    fn forget_and_links_answers_wire_shapes() {
        let f = Forgot {
            forgot: 2,
            unbarred: vec![],
        };
        assert_eq!(serde_json::to_value(f).unwrap(), json!({"forgot": 2}));
        let f = Forgot {
            forgot: 0,
            unbarred: vec![t(4)],
        };
        assert_eq!(
            serde_json::to_value(f).unwrap(),
            json!({"forgot": 0, "unbarred": [t(4)]})
        );
        let l = PeerLinkList {
            links: vec![
                PeerLinkEntry {
                    holder: t(1),
                    target: t(2),
                    rev: 3,
                    answer_prompts: true,
                },
                PeerLinkEntry {
                    holder: t(1),
                    target: t(3),
                    rev: 0,
                    answer_prompts: false,
                },
            ],
        };
        let v = json!({"links": [
            {"holder": t(1), "target": t(2), "rev": 3, "answerPrompts": true},
            {"holder": t(1), "target": t(3), "rev": 0, "answerPrompts": false},
        ]});
        assert_eq!(serde_json::to_value(&l).unwrap(), v);
        assert_eq!(serde_json::from_value::<PeerLinkList>(v).unwrap(), l);
    }
}
