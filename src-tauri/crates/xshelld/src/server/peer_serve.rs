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
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_protocol::agent_control::{AgentError, AgentOp, ErrorCode};
use xshell_protocol::frame::{Frame, FrameDecoder};
use xshell_protocol::msg::{decode_inbound, ClientMsg, DecodeError, Inbound};
use xshell_protocol::peer::{PeerCaller, PeerWrite, PEER_FRAME_MAX, PEER_TERMINALS_MAX};
use xshell_protocol::ring::relay::sessions::SessionStream;
use xshell_protocol::ring::{Member, SignKey};

/// The first 8 characters of a sign key, for logs.
pub(crate) fn key8(k: &SignKey) -> String {
    k.to_b64().chars().take(8).collect()
}

/// The fence between the end of a Peer session and what its requests do (review of B1,
/// finding 1). The session's end cuts it directly (the bridge's watcher, the serving loop's
/// end, the Daemon's exit), not only once the reader notices. Every effect of a Peer request
/// and every answer is made holding [`PeerGate::enter`]; [`PeerGate::cut`] takes the other
/// side, so once it returns no effect or answer of that connection starts, and every one that
/// had started is done. A request read after the cut (buffered before it) is never admitted.
///
/// It is a counter, not a lock (review of B2, finding 1): [`PeerGate::enter`] never blocks,
/// so it may be entered again on the same thread (a message typed while its `peer.op` is
/// still running) and from the threads that type a queued message long after the operation
/// returned: each paste and Enter of a Peer's message holds it (`rights_fence::Sender`), so a
/// cut session's queued message is refused at its next write, never typed.
#[derive(Default)]
pub(crate) struct PeerGate {
    cut: AtomicBool,
    /// Entries in progress.
    active: Mutex<usize>,
    idle: Condvar,
    /// The session, to end it from this side (exit, tests).
    stream: Mutex<Option<SessionStream>>,
}

/// One effect, answer or PTY write of a Peer session in progress ([`PeerGate::enter`]).
pub(crate) struct GateEntry<'a>(&'a PeerGate);

impl Drop for GateEntry<'_> {
    fn drop(&mut self) {
        let mut n = self.0.active.lock().unwrap_or_else(|e| e.into_inner());
        *n -= 1;
        if *n == 0 {
            self.0.idle.notify_all();
        }
    }
}

/// A Peer session, as what its requests carry to every write they make (by identity).
#[derive(Clone)]
pub(crate) struct PeerSession(pub Arc<PeerGate>);

impl PartialEq for PeerSession {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for PeerSession {}

impl std::fmt::Debug for PeerSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PeerSession(cut: {})", self.0.is_cut())
    }
}

impl PeerGate {
    pub fn is_cut(&self) -> bool {
        self.cut.load(Ordering::SeqCst)
    }

    /// The cut as a cancel flag (a `wait` looks at it).
    pub fn flag(&self) -> &AtomicBool {
        &self.cut
    }

    /// Ends it: no effect, answer or write starts after the flag, and this returns once every
    /// one in progress is done. Never call it inside [`PeerGate::enter`] or holding the
    /// registry lock.
    pub fn cut(&self) {
        let mut n = self.active.lock().unwrap_or_else(|e| e.into_inner());
        self.cut.store(true, Ordering::SeqCst);
        while *n > 0 {
            n = self.idle.wait(n).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Held across one effect, answer or write; `None` once cut. Never blocks.
    pub fn enter(&self) -> Option<GateEntry<'_>> {
        let mut n = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_cut() {
            return None;
        }
        *n += 1;
        Some(GateEntry(self))
    }

    /// Ends the session from this side at once, without waiting behind a blocked write.
    fn abort(&self, why: &str) {
        let s = self.stream.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(s) = s {
            s.abort(why);
        }
    }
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
    /// Each Peer connection's gate, from the bridge (or the serving loop) until it ends.
    gates: HashMap<ConnId, Arc<PeerGate>>,
    /// The Daemon is exiting: no Peer connection is admitted; new gates are born cut.
    stopped: bool,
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

    /// A new Peer session's gate (`stream`: the session, kept to end it from this side).
    pub fn gate(&self, conn: ConnId, stream: SessionStream) -> Arc<PeerGate> {
        self.gate_inner(conn, Some(stream))
    }

    fn gate_inner(&self, conn: ConnId, stream: Option<SessionStream>) -> Arc<PeerGate> {
        let mut st = self.lock();
        let stopped = st.stopped;
        let g = st.gates.entry(conn).or_default().clone();
        *g.stream.lock().unwrap_or_else(|e| e.into_inner()) = stream;
        drop(st);
        if stopped {
            g.cut();
        }
        g
    }

    /// Connection `conn`'s gate, if its session still runs: the bridge makes it, the
    /// session's end forgets it.
    fn existing(&self, conn: ConnId) -> Option<Arc<PeerGate>> {
        self.lock().gates.get(&conn).cloned()
    }

    pub fn forget_gate(&self, conn: ConnId) {
        self.lock().gates.remove(&conn);
    }

    /// The Daemon begins to exit (review of B1, finding 6): no Peer connection is admitted
    /// any more, every gate is cut and every Peer session ended from this side, without
    /// waiting behind a blocked write or a full Relay queue.
    pub fn stop(&self) {
        let gates: Vec<Arc<PeerGate>> = {
            let mut st = self.lock();
            st.stopped = true;
            st.gates.values().cloned().collect()
        };
        for g in gates {
            g.cut();
            g.abort("xshelld is exiting");
        }
    }

    /// Ends every Peer session served now, from this side: its requests are cut at once (a
    /// set-aside membership; a hard cut in tests).
    pub fn abort_all(&self) {
        let gates: Vec<Arc<PeerGate>> = self.lock().gates.values().cloned().collect();
        for g in gates {
            g.cut();
            g.abort("cut");
        }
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
    /// Reads requests until the connection ends, idles out, or breaks a rule; then cuts its
    /// gate (every worker it started is cancelled). The caller closes the Outbox.
    pub fn serve(self, reader: &mut impl Read) {
        let me = Arc::new(self);
        // Made by the bridge before this connection was served; gone: the session ended.
        let Some(gate) = me.d.peer_budget.existing(me.conn) else {
            return;
        };
        me.d.peer_budget.lock().connections += 1;
        let inflight = Arc::new(AtomicUsize::new(0));
        let mut frames = FrameDecoder::with_max(PEER_FRAME_MAX as u32);
        let mut buf = vec![0u8; 16 * 1024];
        let mut idle = Instant::now();
        // The inbound traffic budget (review of B1, finding 4): every frame and byte counts,
        // before it is decoded, whether it is then served, refused or invalid.
        let mut traffic = Traffic::new(
            me.d.cfg.peer_frames_per_minute,
            me.d.cfg.peer_bytes_per_minute,
        );
        crate::log!(
            "INFO",
            "conn {}: Peer {} ({})",
            me.conn,
            me.member.name,
            key8(&me.member.sign_key)
        );
        'conn: loop {
            if !me.ob.is_open() || gate.is_cut() {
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
            if !traffic.bytes(n) {
                over_budget(&me, "bytes");
                break;
            }
            frames.feed(&buf[..n]);
            loop {
                // What was buffered before the session ended is never served.
                if gate.is_cut() {
                    break 'conn;
                }
                let next = frames.next_frame();
                if matches!(next, Ok(Some(_))) && !traffic.frame() {
                    over_budget(&me, "requests");
                    break 'conn;
                }
                let j = match next {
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
                    Ok(Inbound { id, msg }) => me.on_msg(id, msg, &inflight, &gate),
                    Err(DecodeError::Malformed(e)) => {
                        crate::log!(
                            "INFO",
                            "conn {}: malformed Peer message ({}); closing",
                            me.conn,
                            super::peer_ops::clean_name(&e)
                        );
                        break 'conn;
                    }
                    // Refused in words of this Host's own: nothing the Peer wrote is echoed.
                    Err(DecodeError::UnknownType { id, .. }) => answer(
                        &gate,
                        &me.ob,
                        id,
                        Err(AgentError::new(
                            ErrorCode::BadRequest,
                            "unknown message type",
                        )),
                    ),
                    Err(DecodeError::Invalid { id, t, .. }) => answer(
                        &gate,
                        &me.ob,
                        id,
                        Err(AgentError::new(
                            ErrorCode::BadRequest,
                            format!("invalid {}: bad fields", known_type(&t)),
                        )),
                    ),
                }
            }
        }
        // Whatever runs ends now: a wait sees the cut at its next wake-up.
        gate.cut();
        me.d.agent_ops.waits.notify();
        me.d.peer_budget.forget_gate(me.conn);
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
        gate: &Arc<PeerGate>,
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
                    gate,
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
                gate,
                &self.ob,
                Some(id),
                Err(AgentError::new(
                    ErrorCode::BadRequest,
                    format!("at most {PEER_TERMINALS_MAX} Terminals"),
                )),
            );
        }
        self.d.test_point(
            req.caller().map_or(Uuid::nil(), |c| c.terminal),
            TestPoint::PeerAdmit,
        );
        // Admission: never once the session ended (finding 1).
        if gate.is_cut() {
            return;
        }
        let slot = match admit(&self.d, &self.member.sign_key, inflight) {
            Ok(s) => s,
            Err(e) => return answer(gate, &self.ob, Some(id), Err(e)),
        };
        let (me, worker_gate) = (self.clone(), gate.clone());
        let spawned = std::thread::Builder::new()
            .name(format!("peer-{}-{id}", self.conn))
            .spawn(move || {
                let _slot = slot;
                let gate = worker_gate;
                // Worker entry: the session may have ended since admission.
                if gate.is_cut() {
                    return;
                }
                let r = me.run(req, &gate);
                answer(&gate, &me.ob, Some(id), r);
            });
        if spawned.is_err() {
            answer(
                gate,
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
    fn run(&self, req: Req, gate: &Arc<PeerGate>) -> Result<Value, AgentError> {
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
        let mut target = "-".to_string();
        let r = if test_wait {
            let until = Instant::now() + Duration::from_secs(30);
            while !gate.is_cut() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(AgentError::new(ErrorCode::Failed, "cancelled"))
        } else {
            let (d, host) = (&self.d, &self.member);
            match req {
                Req::Op { caller, write, op } => {
                    super::peer_ops::serve_peer(d, host, caller, write, op, gate, &mut target)
                }
                Req::Forget {
                    terminals,
                    control,
                    links,
                } => super::peer_ops::serve_forget(d, host, terminals, control, links, gate),
                Req::Links { holders } => super::peer_ops::serve_links(d, host, holders, gate),
            }
        };
        let outcome = match &r {
            Ok(_) => "ok",
            Err(e) => e.code.as_str(),
        };
        crate::log!(
            "INFO",
            "agent-op peer={}({}) caller={}:{caller} op={name} target={target} outcome={outcome} ms={}",
            super::peer_ops::clean_name(&self.member.name),
            key8(&self.member.sign_key),
            key8(&self.member.sign_key),
            t0.elapsed().as_millis()
        );
        r
    }
}

/// A message type for a refusal: one this build knows, else nothing of what was sent.
fn known_type(t: &str) -> &'static str {
    ["peer.op", "peer.forget", "peer.links"]
        .into_iter()
        .find(|k| *k == t)
        .unwrap_or("message")
}

fn over_budget(me: &PeerServe, what: &str) {
    crate::log!(
        "INFO",
        "conn {}: Peer {} sends too many {what}; closing",
        me.conn,
        key8(&me.member.sign_key)
    );
    super::conn::push_error(
        &me.ob,
        ErrorCode::RateLimited.as_str(),
        format!(
            "{}: too many {what} on this Peer connection",
            ErrorCode::RateLimited
        ),
    );
}

/// One Peer connection's inbound frames and bytes in the last minute, in one-second
/// buckets (at most 60 kept, whatever the Peer sends).
struct Traffic {
    buckets: VecDeque<(Instant, usize, usize)>,
    frames: usize,
    bytes: usize,
    max_frames: usize,
    max_bytes: usize,
}

impl Traffic {
    fn new(max_frames: u32, max_bytes: usize) -> Traffic {
        Traffic {
            buckets: VecDeque::new(),
            frames: 0,
            bytes: 0,
            max_frames: max_frames as usize,
            max_bytes,
        }
    }

    fn add(&mut self, frames: usize, bytes: usize) -> bool {
        let now = Instant::now();
        while let Some((t, f, b)) = self.buckets.front().copied() {
            if now.duration_since(t) < Duration::from_secs(60) {
                break;
            }
            self.frames -= f;
            self.bytes -= b;
            self.buckets.pop_front();
        }
        match self.buckets.back_mut() {
            Some((t, f, b)) if now.duration_since(*t) < Duration::from_secs(1) => {
                *f += frames;
                *b += bytes;
            }
            _ => self.buckets.push_back((now, frames, bytes)),
        }
        self.frames += frames;
        self.bytes += bytes;
        self.frames <= self.max_frames && self.bytes <= self.max_bytes
    }

    fn frame(&mut self) -> bool {
        self.add(1, 0)
    }

    fn bytes(&mut self, n: usize) -> bool {
        self.add(0, n)
    }
}

/// Answers a request, unless the session ended (finding 1: the answer is fenced like an
/// effect).
fn answer(gate: &PeerGate, ob: &Outbox, id: Option<u64>, r: Result<Value, AgentError>) {
    let r = bounded(r);
    if let Some(_open) = gate.enter() {
        super::conn::reply(ob, id, r.map_err(|e| e.wire()));
    }
}

/// Room a `res` frame needs besides its value.
const RES_OVERHEAD: usize = 1024;

/// An answer that fits in a frame the calling Host reads ([`PEER_FRAME_MAX`]); a larger one
/// is answered `too_large`, so the link (and every other call on it) survives (review of
/// B1, finding 7).
fn bounded(r: Result<Value, AgentError>) -> Result<Value, AgentError> {
    let n = match &r {
        Ok(v) => serde_json::to_vec(v).map_or(usize::MAX, |b| b.len()),
        Err(e) => e.wire().len(),
    };
    if n + RES_OVERHEAD <= PEER_FRAME_MAX {
        return r;
    }
    Err(AgentError::new(
        ErrorCode::TooLarge,
        format!(
            "the answer is {n} bytes, more than a Peer link carries ({} bytes); ask for less",
            PEER_FRAME_MAX - RES_OVERHEAD
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review of B1, finding 7: an answer too large for the calling Host's frame limit is
    /// refused `too_large` instead of killing its link.
    #[test]
    fn an_oversized_answer_is_refused_too_large() {
        let small = serde_json::json!({"x": "y"});
        assert_eq!(bounded(Ok(small.clone())), Ok(small));
        let big = serde_json::json!({"x": "y".repeat(PEER_FRAME_MAX)});
        let e = bounded(Ok(big)).unwrap_err();
        assert_eq!(e.code, ErrorCode::TooLarge);
        assert!(e.wire().len() < 200);
    }

    /// Review of B1, finding 6: once the Daemon begins to exit, every Peer gate is cut and a
    /// session that arrives afterwards is born cut (never admitted).
    #[test]
    fn exit_cuts_every_gate_and_admits_no_new_one() {
        let b = Budget::default();
        let early = Arc::new(PeerGate::default());
        b.lock().gates.insert(1, early.clone());
        assert!(early.enter().is_some());
        b.stop();
        assert!(early.is_cut());
        assert!(early.enter().is_none());
        // A session that arrives afterwards: its gate is cut before anything reads it.
        assert!(b.gate_inner(2, None).is_cut());
    }
}
