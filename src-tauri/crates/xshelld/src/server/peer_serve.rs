//! Serving a Peer connection (ADR-0023 "Daemons meet as Peers"): another Daemon H of the
//! Ring opened a Relay session to this Host G. The connection role is [`Role::Peer`]: it is
//! sent no `terminals` list and no broadcast (it is never registered as a client), and of
//! all protocol messages it may send only `peer.op`, `peer.forget` and `peer.links`. Each
//! is answered by the rights engine ([`super::peer_ops`]) for the session's Roster member:
//! the calling Host is never a field of the request.
//!
//! Bounds (E9), all enforced here before the rights engine runs:
//! - a frame is at most [`PEER_FRAME_MAX`], refused from its header (never allocated);
//! - each request gets a worker thread of its own: at most `peer_inflight` per connection,
//!   `peer_host_workers` per Peer Host over all its sessions (the workers of a session that
//!   was replaced count until they end) and `peer_workers` in all; more are refused
//!   `limit_reached`;
//! - at most `peer_ops_per_minute` requests per Peer Host (`rate_limited`);
//! - `peer.forget` and `peer.links` name at most [`PEER_TERMINALS_MAX`] Terminals;
//! - a connection with nothing in flight and nothing received for `peer_idle_responder` is
//!   closed;
//! - when the session ends (cut, closed, killed by a Roster change or presence), every
//!   worker's cancel flag is set at once and the waits are woken.
//!
//! [`Role::Peer`]: super::role::Role::Peer

use super::outbox::Outbox;
use super::registry::Daemon;
use super::{ConnId, TestPoint};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_protocol::agent_control::{AgentError, AgentOp, ErrorCode};
use xshell_protocol::frame::{Frame, FrameDecoder};
use xshell_protocol::msg::{decode_inbound, ClientMsg, DecodeError, Inbound};
use xshell_protocol::peer::{PeerCaller, PeerWrite, PEER_FRAME_MAX, PEER_TERMINALS_MAX};
use xshell_protocol::ring::{Member, SignKey};

/// The first 8 characters of a sign key, for logs.
pub(crate) fn key8(k: &SignKey) -> String {
    k.to_b64().chars().take(8).collect()
}

/// The workers serving Peer connections: in all and per Peer Host, and each Host's recent
/// requests. Shared by every Peer connection of this Daemon.
#[derive(Default)]
pub(crate) struct Budget {
    st: Mutex<BudgetSt>,
}

#[derive(Default)]
struct BudgetSt {
    workers: usize,
    per_host: HashMap<SignKey, usize>,
    recent: HashMap<SignKey, VecDeque<Instant>>,
    connections: usize,
}

impl Budget {
    pub fn workers(&self) -> usize {
        self.lock().workers
    }

    pub fn connections(&self) -> usize {
        self.lock().connections
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BudgetSt> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// One admitted request: its share of every cap, given back when it is dropped.
struct Slot {
    d: Arc<Daemon>,
    host: SignKey,
    conn: Arc<AtomicUsize>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.conn.fetch_sub(1, Ordering::SeqCst);
        let mut st = self.d.peer_budget.lock();
        st.workers = st.workers.saturating_sub(1);
        if let Some(n) = st.per_host.get_mut(&self.host) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                st.per_host.remove(&self.host);
            }
        }
    }
}

fn limit(what: String) -> AgentError {
    AgentError::new(ErrorCode::LimitReached, what)
}

/// Admit one request of `host` on a connection with `conn` requests in flight.
fn admit(d: &Arc<Daemon>, host: &SignKey, conn: &Arc<AtomicUsize>) -> Result<Slot, AgentError> {
    let cfg = &d.cfg;
    let mut st = d.peer_budget.lock();
    if conn.load(Ordering::SeqCst) >= cfg.peer_inflight {
        return Err(limit(format!(
            "{} requests in flight on this Peer connection; wait for one to end",
            cfg.peer_inflight
        )));
    }
    if st.per_host.get(host).copied().unwrap_or(0) >= cfg.peer_host_workers {
        return Err(limit(format!(
            "{} requests of this Host in flight; wait for one to end",
            cfg.peer_host_workers
        )));
    }
    if st.workers >= cfg.peer_workers {
        return Err(limit(
            "this Host serves as many Peer requests as it can; try again later".into(),
        ));
    }
    let now = Instant::now();
    let minute = Duration::from_secs(60);
    let recent = st.recent.entry(*host).or_default();
    while recent
        .front()
        .is_some_and(|t| now.duration_since(*t) >= minute)
    {
        recent.pop_front();
    }
    if recent.len() >= cfg.peer_ops_per_minute as usize {
        let wait = recent
            .front()
            .map_or(minute, |t| minute.saturating_sub(now.duration_since(*t)));
        return Err(AgentError::new(
            ErrorCode::RateLimited,
            format!("retry after {} ms", wait.as_millis().max(1)),
        ));
    }
    recent.push_back(now);
    // Hosts that stopped asking take no memory.
    st.recent.retain(|_, q| {
        q.back()
            .is_some_and(|t| now.duration_since(*t) < Duration::from_secs(60))
    });
    st.workers += 1;
    *st.per_host.entry(*host).or_default() += 1;
    conn.fetch_add(1, Ordering::SeqCst);
    Ok(Slot {
        d: d.clone(),
        host: *host,
        conn: conn.clone(),
    })
}

/// One request a Peer may make (moved once, into its worker).
#[allow(clippy::large_enum_variant)]
enum Req {
    Op {
        caller: Option<PeerCaller>,
        write: Option<PeerWrite>,
        op: AgentOp,
    },
    Forget {
        terminals: Vec<Uuid>,
        control: bool,
        links: bool,
    },
    Links {
        holders: Vec<Uuid>,
    },
}

impl Req {
    fn name(&self) -> &'static str {
        match self {
            Req::Op { op, .. } => op.name(),
            Req::Forget { .. } => "peer.forget",
            Req::Links { .. } => "peer.links",
        }
    }

    fn caller(&self) -> Option<&PeerCaller> {
        match self {
            Req::Op { caller, .. } => caller.as_ref(),
            _ => None,
        }
    }
}

/// A Peer connection, after its hello listed `agent.peer`.
pub(crate) struct PeerServe {
    pub d: Arc<Daemon>,
    pub ob: Arc<Outbox>,
    pub conn: ConnId,
    /// The session's Roster member: the calling Host.
    pub member: Member,
}

impl PeerServe {
    /// Reads requests until the connection ends, idles out, or breaks a rule; then cancels
    /// every worker it started. The caller closes the Outbox.
    pub fn serve(self, reader: &mut impl Read) {
        let me = Arc::new(self);
        me.d.peer_budget.lock().connections += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        let inflight = Arc::new(AtomicUsize::new(0));
        let mut frames = FrameDecoder::with_max(PEER_FRAME_MAX as u32);
        let mut buf = vec![0u8; 16 * 1024];
        let mut idle = Instant::now();
        crate::log!(
            "INFO",
            "conn {}: Peer {} ({})",
            me.conn,
            me.member.name,
            key8(&me.member.sign_key)
        );
        'conn: loop {
            if !me.ob.is_open() {
                break;
            }
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if inflight.load(Ordering::SeqCst) > 0 {
                        idle = Instant::now();
                    } else if idle.elapsed() >= me.d.cfg.peer_idle_responder {
                        crate::log!("INFO", "conn {}: Peer idle; closing", me.conn);
                        break;
                    }
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            idle = Instant::now();
            frames.feed(&buf[..n]);
            loop {
                let j = match frames.next_frame() {
                    Ok(Some(Frame::Json(j))) => j,
                    Ok(Some(Frame::Unknown { .. })) => continue,
                    Ok(None) => break,
                    Ok(Some(Frame::Output { .. })) => {
                        crate::log!(
                            "INFO",
                            "conn {}: output frame from a Peer; closing",
                            me.conn
                        );
                        break 'conn;
                    }
                    Err(e) => {
                        crate::log!(
                            "INFO",
                            "conn {}: Peer frame refused ({e}); closing",
                            me.conn
                        );
                        super::conn::push_error(
                            &me.ob,
                            ErrorCode::TooLarge.as_str(),
                            format!("{}: {e}", ErrorCode::TooLarge),
                        );
                        break 'conn;
                    }
                };
                match decode_inbound(&j) {
                    Ok(Inbound { id, msg }) => me.on_msg(id, msg, &inflight, &cancel),
                    Err(DecodeError::Malformed(e)) => {
                        crate::log!(
                            "INFO",
                            "conn {}: malformed Peer message ({e}); closing",
                            me.conn
                        );
                        break 'conn;
                    }
                    Err(
                        e @ (DecodeError::UnknownType { id, .. } | DecodeError::Invalid { id, .. }),
                    ) => answer(
                        &me.ob,
                        id,
                        Err(AgentError::new(ErrorCode::BadRequest, e.to_string())),
                    ),
                }
            }
        }
        // Whatever runs ends now: a wait sees `cancel` at its next wake-up.
        cancel.store(true, Ordering::SeqCst);
        me.d.agent_ops.waits.notify();
        let mut st = me.d.peer_budget.lock();
        st.connections = st.connections.saturating_sub(1);
    }

    /// The allowlist: `peer.op`, `peer.forget` and `peer.links` get a worker; everything
    /// else is refused here, never dispatched.
    fn on_msg(
        self: &Arc<Self>,
        id: Option<u64>,
        msg: ClientMsg,
        inflight: &Arc<AtomicUsize>,
        cancel: &Arc<AtomicBool>,
    ) {
        let req = match msg {
            ClientMsg::PeerOp { caller, write, op } => Req::Op { caller, write, op },
            ClientMsg::PeerForget {
                terminals,
                control,
                links,
            } => Req::Forget {
                terminals,
                control,
                links,
            },
            ClientMsg::PeerLinks { holders } => Req::Links { holders },
            other => {
                let e = super::role::check(super::role::Role::Peer, &self.d.ctx, &other)
                    .err()
                    .unwrap_or_default();
                return answer(
                    &self.ob,
                    id,
                    Err(AgentError::new(
                        ErrorCode::Unsupported,
                        format!("{e}; a Peer connection carries peer.op, peer.forget and peer.links only"),
                    )),
                );
            }
        };
        let Some(id) = id else {
            // Nothing to answer to: nothing is done.
            return;
        };
        let names = match &req {
            Req::Forget { terminals, .. } => terminals.len(),
            Req::Links { holders } => holders.len(),
            Req::Op { .. } => 0,
        };
        if names > PEER_TERMINALS_MAX {
            return answer(
                &self.ob,
                Some(id),
                Err(AgentError::new(
                    ErrorCode::BadRequest,
                    format!("at most {PEER_TERMINALS_MAX} Terminals"),
                )),
            );
        }
        let slot = match admit(&self.d, &self.member.sign_key, inflight) {
            Ok(s) => s,
            Err(e) => return answer(&self.ob, Some(id), Err(e)),
        };
        let (me, cancel) = (self.clone(), cancel.clone());
        let spawned = std::thread::Builder::new()
            .name(format!("peer-{}-{id}", self.conn))
            .spawn(move || {
                let _slot = slot;
                let r = me.run(req, &cancel);
                if !cancel.load(Ordering::SeqCst) {
                    answer(&me.ob, Some(id), r);
                }
            });
        if spawned.is_err() {
            answer(
                &self.ob,
                Some(id),
                Err(AgentError::new(
                    ErrorCode::Failed,
                    "no worker for this request",
                )),
            );
        }
    }

    /// One request, done and logged.
    fn run(&self, req: Req, cancel: &AtomicBool) -> Result<Value, AgentError> {
        let t0 = Instant::now();
        let (name, caller) = (
            req.name(),
            req.caller()
                .map_or("user".to_string(), |c| format!("{}.{}", c.terminal, c.run)),
        );
        let test_wait = self.d.test_point(
            req.caller().map_or(Uuid::nil(), |c| c.terminal),
            TestPoint::PeerWorker,
        );
        let r = if test_wait {
            let until = Instant::now() + Duration::from_secs(30);
            while !cancel.load(Ordering::SeqCst) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(AgentError::new(ErrorCode::Failed, "cancelled"))
        } else {
            let (d, host) = (&self.d, &self.member);
            match req {
                Req::Op { caller, write, op } => {
                    super::peer_ops::serve_peer(d, host, caller, write, op, cancel)
                }
                Req::Forget {
                    terminals,
                    control,
                    links,
                } => super::peer_ops::serve_forget(d, host, terminals, control, links, cancel),
                Req::Links { holders } => super::peer_ops::serve_links(d, host, holders, cancel),
            }
        };
        let outcome = match &r {
            Ok(_) => "ok",
            Err(e) => e.code.as_str(),
        };
        crate::log!(
            "INFO",
            "agent-op peer={}({}) caller={}:{caller} op={name} outcome={outcome} ms={}",
            self.member.name,
            key8(&self.member.sign_key),
            key8(&self.member.sign_key),
            t0.elapsed().as_millis()
        );
        r
    }
}

fn answer(ob: &Outbox, id: Option<u64>, r: Result<Value, AgentError>) {
    super::conn::reply(ob, id, r.map_err(|e| e.wire()));
}
