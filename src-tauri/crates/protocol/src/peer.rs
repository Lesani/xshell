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
}

/// The condition of a Link write across Hosts (E4): idempotent and conditional.
///
/// - `link-add`: the new inbound Link gets the id `grant`. It applies when G holds no Link
///   from that holder (`replaces` absent) or the one it holds has the id `replaces`. When G
///   already holds it with the id `grant` (the earlier answer was lost) it is answered as
///   applied, unchanged. Anything else: `conflict`.
/// - `link-remove`: removes the Link only while its id is `grant` (a rollback never removes
///   a newer grant); already gone: answered as done. `replaces` is ignored.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PeerWrite {
    pub grant: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<Uuid>,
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
    /// Remove `holder`'s Control of `generation` and every older one, given at `atMs`
    /// (the person's removal time). A newer generation stays. Applying it also drops every
    /// Link this holder gave (grantor that Terminal) at or after `atMs`.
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
    pub generation: u64,
    pub by: Grantor,
    #[serde(default)]
    pub at_ms: u64,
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
    pub holders: Vec<ControlHolder>,
}

/// The answer to a `peer.forget`.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub struct Forgot {
    /// Records dropped (Links and Control together).
    pub forgot: usize,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<Uuid>,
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
        };
        let v = json!({"terminal": t(1), "run": 4, "name": "api fixer", "agent": "claude"});
        assert_eq!(serde_json::to_value(&c).unwrap(), v);
        assert_eq!(serde_json::from_value::<PeerCaller>(v).unwrap(), c);
        let bare = PeerCaller {
            terminal: t(1),
            run: 0,
            name: None,
            agent: None,
        };
        let v = json!({"terminal": t(1), "run": 0});
        assert_eq!(serde_json::to_value(&bare).unwrap(), v);
        assert_eq!(serde_json::from_value::<PeerCaller>(v).unwrap(), bare);
    }

    #[test]
    fn peer_write_wire_shape() {
        for (w, v) in [
            (
                PeerWrite {
                    grant: t(7),
                    replaces: None,
                },
                json!({"grant": t(7)}),
            ),
            (
                PeerWrite {
                    grant: t(7),
                    replaces: Some(t(6)),
                },
                json!({"grant": t(7), "replaces": t(6)}),
            ),
        ] {
            assert_eq!(serde_json::to_value(&w).unwrap(), v);
            assert_eq!(serde_json::from_value::<PeerWrite>(v).unwrap(), w);
        }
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
        };
        let a = ControlAnswer {
            outcome: ControlOutcome::Applied,
            current: Some(holder.clone()),
        };
        let v = json!({"outcome": "applied", "current": {"holder": {"host": "hkey",
            "terminal": t(2)}, "generation": 3, "by": {"kind": "desktop"}, "atMs": 5}});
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
        let l = ControlHolders {
            holders: vec![holder],
        };
        let v = serde_json::to_value(&l).unwrap();
        assert_eq!(v["holders"][0]["generation"], 3);
        assert_eq!(serde_json::from_value::<ControlHolders>(v).unwrap(), l);
        assert_eq!(
            serde_json::to_value(ControlHolders::default()).unwrap(),
            json!({"holders": []})
        );
    }

    #[test]
    fn forget_and_links_answers_wire_shapes() {
        let f = Forgot { forgot: 2 };
        assert_eq!(serde_json::to_value(f).unwrap(), json!({"forgot": 2}));
        let l = PeerLinkList {
            links: vec![
                PeerLinkEntry {
                    holder: t(1),
                    target: t(2),
                    grant: Some(t(9)),
                    answer_prompts: true,
                },
                PeerLinkEntry {
                    holder: t(1),
                    target: t(3),
                    grant: None,
                    answer_prompts: false,
                },
            ],
        };
        let v = json!({"links": [
            {"holder": t(1), "target": t(2), "grant": t(9), "answerPrompts": true},
            {"holder": t(1), "target": t(3), "answerPrompts": false},
        ]});
        assert_eq!(serde_json::to_value(&l).unwrap(), v);
        assert_eq!(serde_json::from_value::<PeerLinkList>(v).unwrap(), l);
    }
}
