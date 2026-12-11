//! What a Peer connection's requests do (ADR-0023 "Daemons meet as Peers"): the seam between
//! the transport ([`super::peer_serve`]) and the rights engine.
//!
//! By the time one of these functions runs, `peer_serve` has already:
//! - taken the session as another Daemon's, authenticated against this Host's trusted head
//!   (`host` is that Roster member, never a field of the request);
//! - required `agent.peer` in the Peer's hello;
//! - allowed only `peer.op`, `peer.forget` and `peer.links`;
//! - read the frame within [`xshell_protocol::peer::PEER_FRAME_MAX`] and decoded it;
//! - checked `terminals` / `holders` against [`xshell_protocol::peer::PEER_TERMINALS_MAX`];
//! - counted the request against the connection's, the Host's and the Daemon's caps.
//!
//! Here, on the receiving Host, and only from its own records (nothing a Peer says about
//! rights is trusted): the caller is bound as `Caller::Peer` (its Host from the session),
//! `caller: null` gets empty listings and `person_only` otherwise, every operation goes
//! through [`super::rights_ops::serve_peer_op`]'s own allowlist (E3), effects are fenced by
//! the session's gate (an operation whose session ended does nothing more), and a Peer never
//! reaches a shell (E7).

use super::peer_serve::{PeerGate, PeerSession};
use super::registry::Daemon;
use super::rights_caller::Caller;
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;
use xshell_protocol::agent_control::{AgentError, AgentOp, ErrorCode, ProjectList, TerminalList};
use xshell_protocol::peer::{Forgot, PeerCaller, PeerWrite};
use xshell_protocol::ring::{Member, RosterChain};

fn err(code: ErrorCode, message: impl Into<String>) -> AgentError {
    AgentError::new(code, message)
}

fn to_value<T: serde::Serialize>(v: T) -> Result<Value, AgentError> {
    serde_json::to_value(v).map_err(|e| err(ErrorCode::Failed, e.to_string()))
}

fn ended() -> AgentError {
    err(ErrorCode::Failed, "the Peer session ended")
}

/// Whether `op` only reads (it may run without holding the gate; a `wait` looks at the cut).
fn reads(op: &AgentOp) -> bool {
    matches!(
        op,
        AgentOp::Terminals
            | AgentOp::Projects
            | AgentOp::Rights { .. }
            | AgentOp::Read { .. }
            | AgentOp::Wait { .. }
            | AgentOp::Whoami
    )
}

/// `peer.op`: operation `op` for `caller` (a Terminal on `host`, or the user there when
/// `None`), with the condition `write` of a Link write.
pub(crate) fn serve_peer(
    d: &Arc<Daemon>,
    host: &Member,
    caller: Option<PeerCaller>,
    write: Option<PeerWrite>,
    op: AgentOp,
    gate: &Arc<PeerGate>,
    target: &mut String,
) -> Result<Value, AgentError> {
    let Some(pc) = caller else {
        // The user on the other Host: nothing of this Host's is theirs to use from there.
        return match op {
            AgentOp::Terminals => to_value(TerminalList::default()),
            AgentOp::Projects => to_value(ProjectList::default()),
            _ => Err(err(
                ErrorCode::PersonOnly,
                format!(
                    "the user on another Host acts here from a Desktop or with xshelld ctl on {}",
                    clean_name(&super::ring::host_name())
                ),
            )),
        };
    };
    let hb64 = host.sign_key.to_b64();
    let caller = {
        let reg = d.reg.lock().unwrap();
        if reg.closed {
            return Err(err(ErrorCode::ShuttingDown, "xshelld is exiting"));
        }
        // An effective Daemon member of the bound Ring, as the registry has it now.
        if !reg.peer.member(&hb64) {
            return Err(err(
                ErrorCode::UnknownHost,
                "the calling Host is no Daemon of this Ring now",
            ));
        }
        let holder = xshell_protocol::agent_control::TerminalRef {
            host: Some(hb64.clone()),
            terminal: pc.terminal,
        };
        Caller::Peer {
            host: hb64,
            host_name: host.name.clone(),
            terminal: pc.terminal,
            run: pc.run,
            name: pc.name.as_deref().map(clean_name),
            agent: pc.agent,
            control: reg.peer.active(&holder),
            issued: pc.generation,
            session: PeerSession(gate.clone()),
        }
    };
    if let Some(key) = caller.limit_key() {
        d.agent_ops.hit_op(key)?;
    }
    if reads(&op) {
        return super::rights_ops::serve_peer_op(d, &caller, write, op, gate.flag(), target);
    }
    // An effect happens only while the session lives, and the cut waits for it.
    let Some(_open) = gate.enter() else {
        return Err(ended());
    };
    super::rights_ops::serve_peer_op(d, &caller, write, op, gate.flag(), target)
}

/// `peer.forget`: `host`'s Terminals `terminals` were closed.
pub(crate) fn serve_forget(
    d: &Arc<Daemon>,
    host: &Member,
    terminals: Vec<Uuid>,
    control: bool,
    links: bool,
    gate: &PeerGate,
) -> Result<Value, AgentError> {
    let Some(_open) = gate.enter() else {
        return Err(ended());
    };
    let (forgot, unbarred) =
        super::peer_rights::forget(d, &host.sign_key.to_b64(), &terminals, control, links)?;
    crate::log!(
        "INFO",
        "rights: peer {} closed {} Terminals; {forgot} records dropped",
        super::peer_serve::key8(&host.sign_key),
        terminals.len()
    );
    to_value(Forgot { forgot, unbarred })
}

/// `peer.links`: the Links this Host authorizes whose holder is on `host`.
pub(crate) fn serve_links(
    d: &Arc<Daemon>,
    host: &Member,
    holders: Vec<Uuid>,
    _gate: &PeerGate,
) -> Result<Value, AgentError> {
    to_value(super::peer_rights::links_of(
        d,
        &host.sign_key.to_b64(),
        &holders,
    ))
}

/// `ring.control` from a Desktop connection (a Mobile and a Peer are refused before this):
/// Control of a Terminal on another Host as this Host knows it (E1, E2). Answers
/// `ControlAnswer` (`set`, `remove`) or `ControlHolders` (`list`).
pub(crate) fn ring_control(
    d: &Arc<Daemon>,
    change: xshell_protocol::peer::ControlChange,
) -> Result<Value, AgentError> {
    super::peer_rights::ring_control(d, change)
}

/// Membership changed: `chain` is a newly trusted head (`epoch` from the head hook, ordered:
/// a lower one is stale and was dropped before this) or, with `epoch: None`, the Connector's
/// effective chain after a roster callback. Records naming Hosts it no longer authorizes as
/// Daemons end (E6); a chain of another Ring ends them all (E5).
pub(crate) fn on_membership(d: &Arc<Daemon>, _epoch: Option<u64>, chain: &RosterChain) {
    super::peer_rights::on_membership(d, chain, d.ring.sign_key_if_any());
}

/// The membership was set aside: every cross-Host right of that Ring ends (E5).
pub(crate) fn on_aside(d: &Daemon) {
    super::peer_rights::on_aside(d);
}

/// A name a Peer or a Roster gives, fit for a log line or a sender line: at most 64
/// characters, no quotes and no control characters.
pub(crate) fn clean_name(s: &str) -> String {
    s.chars()
        .filter(|c| *c != '"' && !c.is_control())
        .take(xshell_protocol::agent_control::SENDER_NAME_MAX_CHARS)
        .collect()
}
