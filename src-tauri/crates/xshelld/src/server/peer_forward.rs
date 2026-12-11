//! The calling Host's side of operations across Hosts (slice 5): an operation of this Host's
//! agent surface that names a Terminal on another Host is sent there over the Peer link
//! ([`super::peer_dial::Peers::call`]) and that Host decides; this Host adds only who calls
//! (one of its Terminals, or the user) and keeps its own per-caller limits. `terminals` and
//! `projects` ask every other Daemon of the Ring at once, within
//! [`RING_LIST_DEADLINE`], and report how each answered.
//!
//! A Terminal on another Host is named `<host>:<terminal>` by `ctl` and `mcp`, where `<host>`
//! is its sign key or its Roster name; this Host's own key or name means this Host.

use super::registry::Daemon;
use super::rights_caller::Caller;
use super::rights_ops::tab_name;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_protocol::agent_control::{
    AgentError, AgentOp, ErrorCode, HostState, HostStatus, ProjectEntry, ProjectList, TerminalArg,
    TerminalEntry, TerminalList, WAIT_DEFAULT_S, WAIT_MAX_S,
};
use xshell_protocol::msg::ClientMsg;
use xshell_protocol::peer::{PeerCaller, PeerLinkList, RING_LIST_DEADLINE, WAIT_SLACK};
use xshell_protocol::ring::SignKey;

/// How long a forwarded operation other than `wait` may take, dial included.
const FORWARD_TIMEOUT: Duration = Duration::from_secs(60);

fn err(code: ErrorCode, message: impl Into<String>) -> AgentError {
    AgentError::new(code, message)
}

/// Where an operation runs.
pub(crate) enum Route {
    Local(AgentOp),
    Remote(SignKey, AgentOp),
}

/// The Host `name` names (a sign key or a Roster name): `None` for this Host.
fn host_key(d: &Daemon, name: &str) -> Result<Option<SignKey>, AgentError> {
    let name = name.trim();
    let own = d.ring.sign_key_if_any();
    if own.as_deref() == Some(name) || name == super::ring::host_name() {
        return Ok(None);
    }
    if let Ok(k) = SignKey::parse(name) {
        return Ok(Some(k));
    }
    let hosts = d.peers.hosts();
    let mut named = hosts.iter().filter(|h| h.name == name);
    match (named.next(), named.next()) {
        (Some(h), None) => Ok(Some(h.key)),
        (Some(_), Some(_)) => Err(err(
            ErrorCode::BadRequest,
            format!("more than one Host is named {name:?}; give its key"),
        )),
        (None, _) => Err(err(
            ErrorCode::UnknownHost,
            format!("no Host {name:?} in this Ring"),
        )),
    }
}

/// `op` with its Terminal argument's `host` resolved: this Host's own (dropped) or another's.
pub(crate) fn remote(d: &Daemon, op: AgentOp) -> Result<Route, AgentError> {
    fn split(d: &Daemon, a: &mut TerminalArg) -> Result<Option<SignKey>, AgentError> {
        let Some(h) = a.host.take() else {
            return Ok(None);
        };
        host_key(d, &h)
    }
    let mut op = op;
    let host = match &mut op {
        AgentOp::OpenOn { host, .. } => match host_key(d, host)? {
            None => {
                *host = d.ring.sign_key_if_any().unwrap_or_default();
                None
            }
            Some(k) => {
                *host = k.to_b64();
                Some(k)
            }
        },
        AgentOp::Send { target, .. }
        | AgentOp::Read { target, .. }
        | AgentOp::Wait { target, .. }
        | AgentOp::Answer { target, .. } => split(d, target)?,
        AgentOp::Close { terminal }
        | AgentOp::Name { terminal, .. }
        | AgentOp::Relaunch { terminal, .. } => split(d, terminal)?,
        _ => None,
    };
    Ok(match host {
        Some(k) => Route::Remote(k, op),
        None => Route::Local(op),
    })
}

/// The Terminal an operation names, for the audit line and reconciling.
fn named(op: &AgentOp) -> Option<&str> {
    match op {
        AgentOp::Send { target, .. }
        | AgentOp::Read { target, .. }
        | AgentOp::Wait { target, .. }
        | AgentOp::Answer { target, .. } => Some(&target.terminal),
        AgentOp::Close { terminal }
        | AgentOp::Name { terminal, .. }
        | AgentOp::Relaunch { terminal, .. } => Some(&terminal.terminal),
        _ => None,
    }
}

/// The audit line's target of a forwarded operation: `peer:<key8>:<terminal>`.
pub(crate) fn audit_target(host: &SignKey, op: &AgentOp) -> String {
    format!(
        "peer:{}:{}",
        super::peer_serve::key8(host),
        named(op).unwrap_or("-")
    )
}

/// Who calls, as the other Host is told: one of this Host's Terminals, or the user (`None`).
fn peer_caller(caller: &Caller) -> Result<Option<PeerCaller>, AgentError> {
    match caller {
        Caller::User { .. } => Ok(None),
        Caller::Terminal { t, run } => {
            let info = t.info();
            Ok(Some(PeerCaller {
                terminal: t.id,
                run: *run,
                name: tab_name(&info.meta),
                agent: info.spec.agent.clone(),
                generation: None,
            }))
        }
        Caller::Peer { .. } => Err(err(
            ErrorCode::RemoteUnsupported,
            "a Peer's operation is not sent on to a third Host",
        )),
    }
}

/// Send `op` to Host `host` for `caller` and return its answer.
pub(crate) fn forward(
    d: &Arc<Daemon>,
    caller: &Caller,
    host: &SignKey,
    op: AgentOp,
    cancel: &AtomicBool,
) -> Result<Value, AgentError> {
    let pc = peer_caller(caller)?;
    let wait = matches!(op, AgentOp::Wait { .. });
    let timeout = match &op {
        AgentOp::Wait { timeout_s, .. } => {
            Duration::from_secs(timeout_s.unwrap_or(WAIT_DEFAULT_S).min(WAIT_MAX_S)) + WAIT_SLACK
        }
        _ => FORWARD_TIMEOUT,
    };
    let target = named(&op).map(str::to_string);
    let msg = ClientMsg::PeerOp {
        caller: pc,
        write: None,
        op,
    };
    match d.peers.call(host, msg, timeout, cancel) {
        Ok(mut v) => {
            // The resume names the target on its Host, for the next `wait`.
            if wait {
                if let Some(t) = v.get_mut("resume").and_then(|r| r.get_mut("target")) {
                    if let Some(o) = t.as_object_mut() {
                        o.insert("host".into(), Value::String(host.to_b64()));
                    }
                }
            }
            Ok(v)
        }
        Err(mut e) => {
            if wait && e.code == ErrorCode::HostOffline {
                e.message = format!("{}; call wait again with resume", e.message);
            }
            // The target's Host says this caller may not: drop the display copy only if its
            // authoritative list says the Link does not exist (E4).
            if matches!(e.code, ErrorCode::NoRight | ErrorCode::UnknownTerminal) {
                if let (Caller::Terminal { t, .. }, Some(target)) = (caller, target) {
                    reconcile(d, t.id, host, &target);
                }
            }
            Err(e)
        }
    }
}

/// `holder`'s display copies of Links to Terminals on `host`, checked against that Host's
/// `peer.links`: a copy it does not list is dropped.
fn reconcile(d: &Arc<Daemon>, holder: Uuid, host: &SignKey, target: &str) {
    let hb64 = host.to_b64();
    // The exact copies seen before asking (review of B2, finding 7): only those may go, so a
    // copy the Desktop wrote anew meanwhile (a new grant) is never dropped by this answer.
    let seen: Vec<super::rights::SeenCopy> = {
        let reg = d.reg.lock().unwrap();
        reg.terminals
            .get(&holder)
            .map(|t| {
                t.rights()
                    .links
                    .into_iter()
                    .filter(|l| {
                        l.target.host.as_deref() == Some(hb64.as_str())
                            && l.target.terminal.to_string().starts_with(target.trim())
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    if seen.is_empty() {
        return;
    }
    let no = AtomicBool::new(false);
    let msg = ClientMsg::PeerLinks {
        holders: vec![holder],
    };
    let Ok(v) = d.peers.call(host, msg, Duration::from_secs(10), &no) else {
        return;
    };
    let Ok(list) = serde_json::from_value::<PeerLinkList>(v) else {
        return;
    };
    d.test_point(holder, super::TestPoint::PeerReconcileAnswered);
    let keep: Vec<Uuid> = list
        .links
        .iter()
        .filter(|l| l.holder == holder)
        .map(|l| l.target)
        .collect();
    let reg = d.reg.lock().unwrap();
    match super::rights::drop_copies(d, &reg, holder, &seen, &keep) {
        Ok(0) => {}
        Ok(n) => crate::log!(
            "INFO",
            "rights: {holder} lost {n} Links on {}; copies dropped",
            super::peer_serve::key8(host)
        ),
        Err(e) => crate::log!("WARN", "rights: copies not dropped: {}", e.message),
    }
}

fn status(host: &super::peer_dial::PeerHost, r: Result<(), &AgentError>) -> HostStatus {
    let (status, error) = match r {
        Ok(()) => (HostState::Ok, None),
        Err(e) => match e.code {
            ErrorCode::HostOffline => (HostState::Offline, Some(e.message.clone())),
            ErrorCode::HostNeedsUpdate => (HostState::NeedsUpdate, Some(e.message.clone())),
            _ => (HostState::Failed, Some(e.wire())),
        },
    };
    HostStatus {
        host: host.key.to_b64(),
        name: super::peer_ops::clean_name(&host.name),
        status,
        error,
    }
}

/// `op` (`terminals` or `projects`) asked of every other Daemon of the Ring at once; each
/// answer or failure in order of `peers.hosts()`, within the deadline.
fn ask_all(
    d: &Arc<Daemon>,
    caller: &Caller,
    op: AgentOp,
    cancel: &AtomicBool,
) -> Vec<(super::peer_dial::PeerHost, Result<Value, AgentError>)> {
    let hosts = d.peers.hosts();
    if hosts.is_empty() {
        return Vec::new();
    }
    let pc = match peer_caller(caller) {
        Ok(pc) => pc,
        Err(e) => return hosts.into_iter().map(|h| (h, Err(e.clone()))).collect(),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    for (i, h) in hosts.iter().enumerate() {
        let (d, tx, stop, key) = (d.clone(), tx.clone(), stop.clone(), h.key);
        let msg = ClientMsg::PeerOp {
            caller: pc.clone(),
            write: None,
            op: op.clone(),
        };
        let _ = std::thread::Builder::new()
            .name("ring-list".into())
            .spawn(move || {
                let r = d.peers.call(&key, msg, RING_LIST_DEADLINE, &stop);
                let _ = tx.send((i, r));
            });
    }
    drop(tx);
    let mut got: Vec<Option<Result<Value, AgentError>>> = hosts.iter().map(|_| None).collect();
    let deadline = Instant::now() + RING_LIST_DEADLINE;
    while got.iter().any(Option::is_none) {
        if cancel.load(Ordering::SeqCst) {
            break;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match rx.recv_timeout(left.min(Duration::from_millis(100))) {
            Ok((i, r)) => got[i] = Some(r),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    stop.store(true, Ordering::SeqCst);
    hosts
        .into_iter()
        .zip(got)
        .map(|(h, r)| {
            let r = r.unwrap_or_else(|| {
                Err(err(
                    ErrorCode::HostOffline,
                    format!("{} did not answer in time", h.name),
                ))
            });
            (h, r)
        })
        .collect()
}

/// This Host's Terminals the caller sees, and every other Host's.
pub(crate) fn ring_terminals(
    d: &Arc<Daemon>,
    caller: &Caller,
    mut terminals: Vec<TerminalEntry>,
    cancel: &AtomicBool,
) -> TerminalList {
    let mut hosts = Vec::new();
    for (h, r) in ask_all(d, caller, AgentOp::Terminals, cancel) {
        let r = r.and_then(|v| {
            serde_json::from_value::<TerminalList>(v)
                .map_err(|e| err(ErrorCode::Failed, format!("a bad answer: {e}")))
        });
        match r {
            Ok(list) => {
                hosts.push(status(&h, Ok(())));
                terminals.extend(list.terminals.into_iter().map(|mut t| {
                    t.host = Some(h.key.to_b64());
                    t
                }));
            }
            Err(e) => hosts.push(status(&h, Err(&e))),
        }
    }
    TerminalList { terminals, hosts }
}

/// This Host's Projects, and every other Host's the caller may see.
pub(crate) fn ring_projects(
    d: &Arc<Daemon>,
    caller: &Caller,
    mut projects: Vec<ProjectEntry>,
    cancel: &AtomicBool,
) -> ProjectList {
    let mut hosts = Vec::new();
    for (h, r) in ask_all(d, caller, AgentOp::Projects, cancel) {
        let r = r.and_then(|v| {
            serde_json::from_value::<ProjectList>(v)
                .map_err(|e| err(ErrorCode::Failed, format!("a bad answer: {e}")))
        });
        match r {
            Ok(list) => {
                hosts.push(status(&h, Ok(())));
                projects.extend(list.projects.into_iter().map(|mut p| {
                    p.host = Some(h.key.to_b64());
                    p
                }));
            }
            // A Terminal without Control may not list another Host's Projects: that Host
            // answered, there is just nothing for it.
            Err(e) if e.code == ErrorCode::NoRight => hosts.push(status(&h, Ok(()))),
            Err(e) => hosts.push(status(&h, Err(&e))),
        }
    }
    ProjectList { projects, hosts }
}
