//! What a Peer connection's requests do (ADR-0023 "Daemons meet as Peers"): the seam between
//! the transport ([`super::peer_serve`], Part B1) and the rights engine (Part B2).
//!
//! By the time one of these functions runs, `peer_serve` has already:
//! - taken the session as another Daemon's, authenticated against this Host's trusted head
//!   (`host` is that Roster member, never a field of the request);
//! - required `agent.peer` in the Peer's hello;
//! - allowed only `peer.op`, `peer.forget` and `peer.links` (every other message is refused
//!   `unsupported` without reaching here);
//! - read the frame within [`xshell_protocol::peer::PEER_FRAME_MAX`] and decoded it;
//! - checked `terminals` / `holders` against [`xshell_protocol::peer::PEER_TERMINALS_MAX`];
//! - counted the request against the connection's, the Host's and the Daemon's worker caps
//!   and the Host's operations per minute.
//!
//! What is NOT checked yet, and is this module's to do: every right (E3: an exhaustive
//! allowlist of operations, never the user-only or forwarding paths; `caller: null` gets
//! empty listings and `person_only` otherwise), `write` conditions (E4), effective
//! membership at each effect (E6), shells (E7). `cancel` is set when the session ends
//! (E9): a long operation (a `wait`) must look at it, and `d.agent_ops.waits` is notified.
//!
//! Until Part B2 fills them in, every request is answered `unsupported`.

use super::peer_serve::PeerGate;
use super::registry::Daemon;
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;
use xshell_protocol::agent_control::{AgentError, AgentOp, ErrorCode};
use xshell_protocol::peer::{PeerCaller, PeerWrite};
use xshell_protocol::ring::{Member, RosterChain};

fn unsupported(what: &str) -> AgentError {
    AgentError::new(
        ErrorCode::Unsupported,
        format!("{what} is not served by this Host yet"),
    )
}

/// `peer.op`: operation `op` for `caller` (a Terminal on `host`, or the user there when
/// `None`), with the condition `write` of a Link write.
pub(crate) fn serve_peer(
    _d: &Arc<Daemon>,
    _host: &Member,
    _caller: Option<PeerCaller>,
    _write: Option<PeerWrite>,
    op: AgentOp,
    _gate: &PeerGate,
    _target: &mut String,
) -> Result<Value, AgentError> {
    Err(unsupported(&format!("peer.op {}", op.name())))
}

/// `peer.forget`: `host`'s Terminals `terminals` were closed.
pub(crate) fn serve_forget(
    _d: &Arc<Daemon>,
    _host: &Member,
    _terminals: Vec<Uuid>,
    _control: bool,
    _links: bool,
    _gate: &PeerGate,
) -> Result<Value, AgentError> {
    Err(unsupported("peer.forget"))
}

/// `peer.links`: the Links this Host authorizes whose holder is on `host`.
pub(crate) fn serve_links(
    _d: &Arc<Daemon>,
    _host: &Member,
    _holders: Vec<Uuid>,
    _gate: &PeerGate,
) -> Result<Value, AgentError> {
    Err(unsupported("peer.links"))
}

/// `ring.control` from a Desktop connection (a Mobile and a Peer are refused before this):
/// Control of a Terminal on another Host as this Host knows it (E1, E2). Answers
/// `ControlAnswer` (`set`, `remove`) or `ControlHolders` (`list`).
pub(crate) fn ring_control(
    _d: &Arc<Daemon>,
    _change: xshell_protocol::peer::ControlChange,
) -> Result<Value, AgentError> {
    Err(unsupported("ring.control"))
}

/// Membership changed: `chain` is a newly trusted head (`epoch` from the head hook, ordered:
/// a lower one is stale) or, with `epoch: None`, the Connector's effective chain after a
/// roster callback (same-head terminal evidence included; unordered, so act only on what
/// it no longer authorizes). Peer links and sessions of removed Hosts are already dropped
/// when this runs; Part B2 drops their rights here.
pub(crate) fn on_membership(_d: &Arc<Daemon>, _epoch: Option<u64>, _chain: &RosterChain) {}

/// The membership was set aside: every cross-Host right of that Ring ends (E5).
pub(crate) fn on_aside(_d: &Daemon) {}

/// A name a Peer or a Roster gives, fit for a log line or a sender line: at most 64
/// characters, no quotes and no control characters.
pub(crate) fn clean_name(s: &str) -> String {
    s.chars()
        .filter(|c| *c != '"' && !c.is_control())
        .take(xshell_protocol::agent_control::SENDER_NAME_MAX_CHARS)
        .collect()
}
