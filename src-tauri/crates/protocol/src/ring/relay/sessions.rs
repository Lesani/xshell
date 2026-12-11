//! Pairwise Noise sessions over a [`Connector`] (blocking): [`Sessions`] opens sessions to
//! other members ([`Sessions::open`]) and, with an [`Acceptor`], answers them, and turns each
//! into a [`SessionStream`], an ordered byte stream (`Read + Write`) that the xshell
//! protocol's frame codec runs on unchanged.
//!
//! The owner forwards its [`ConnectorEvents`] here ([`Sessions::envelope`], `error`,
//! `state`, `presence`, and [`Sessions::sweep`] for every head it adopts), or uses
//! [`SessionEvents`], which does it. A session dies, and its stream fails, when:
//! - a head is adopted that no longer lists the peer with the same keys and role;
//! - the Relay reports the peer offline, or refuses an envelope to it (any `error` with `to`);
//! - the connection leaves `Connected`, or becomes limited (envelopes may have been lost);
//! - a message fails to decrypt, or is not the next one;
//! - a newer session with the same peer is confirmed (see below);
//! - either side closes it.
//!
//! One session per peer. A responder accepts a first message only if its timestamp is newer
//! than any it accepted from that peer ([`Freshness`]), so a replayed one never replaces a
//! live session. An initiator retries with a new session id every `hs_timeout` until
//! `open_timeout`, which covers a responder that has not seen the head listing it yet.
//!
//! **Confirmation** (xshell #132): a responder keeps the peer's session it has (the
//! *confirmed* one) while it answers a new first message. The new session is a *candidate*
//! until the peer's first message on it authenticates: only then is it confirmed, handed to
//! the [`Acceptor`] (that message is the first its stream delivers), and the old session
//! killed. DATA is routed by session id, so during the overlap both sessions carry their own
//! traffic, each with its own nonce order. An answer the Relay loses, or that cannot be
//! queued, therefore costs only the candidate, never the session the initiator still uses.
//! - At most one candidate per peer: a newer one replaces it. A first message whose session
//!   id the peer already has (confirmed, candidate or expired) gets no answer.
//! - A candidate with no authenticated message within `candidate_timeout` of its answer
//!   expires: one expiry worker per [`Sessions`] watches the deadlines. The responder then
//!   sends an authenticated close on it (best effort), so an initiator that did get the
//!   answer sees its stream end and opens again instead of waiting on a dead session. It
//!   keeps the expired candidate's keys (one per peer, for another `candidate_timeout`) and
//!   answers its first authenticated late DATA (a first message that lost the race with the
//!   deadline included) with one more close, then drops them; it never delivers anything on
//!   it. Nothing is sent to a peer no longer authorized.
//! - The initiator speaks first (every shipped one does), so nothing waits for the
//!   responder; the responder cannot write on a candidate, it has no stream yet.
//! - Retiring the old session ends its stream; the bridge that served it shuts down
//!   asynchronously, as it always did when a session was replaced.
//! - A Relay that withholds the new session's DATA keeps the old session alive; it cannot
//!   create authenticated traffic on either.
//! - Every kill path (removal, offline, a refused envelope, link loss, stop) ends both. A
//!   Relay `error` names only the peer, not the envelope (it may have been confirmed DATA),
//!   so it still kills both: the guarantee covers a silently lost answer and a failed local
//!   enqueue, not a refusal.
//! - An initiator has no candidates: it installs a session when the answer arrives.
//!
//! **Versions** (ADR-0021): a responder answers v1 and v2 first messages alike, under one
//! Freshness fence per peer. An initiator opens [`SessionsConfig::open_version`] on every
//! attempt (v1 until release B), each with a new session id, timestamp and, for v2, KEM key.
//! Nothing ever falls back to another version.
//!
//! **Roles** (ADR-0023 "Daemons meet as Peers"): a responder maps the initiator's Roster role
//! with [`session_role`] and its own role in the head it trusts; it does not answer at all
//! while that head does not list it. A Daemon takes sessions from Desktops, Mobiles and
//! other Daemons (role `Daemon`, served as a Peer); a Desktop or Mobile responder refuses a
//! Daemon. An initiator that is a Daemon opens sessions only to Daemons ([`may_open`]):
//! refused locally, nothing sent ([`DAEMON_OPENS_DAEMONS`]).
//!
//! **Two managers on one Connector** ([`SessionPair`]): a Daemon both answers sessions and
//! opens its own to other Daemons. One [`Sessions`] keeps one live session per peer, so the
//! two directions with the same peer live in two managers with directional ownership: the
//! inbound one only answers (an Acceptor; it never opens), the outbound one only opens (no
//! Acceptor). First messages go to the inbound one, answers to the outbound one, and DATA to
//! exactly the one that holds its session id: the inbound one never answers a first message
//! whose session id the outbound one holds with that peer, and the outbound one never opens
//! under a session id the inbound one holds. Relay state, presence, errors and every head
//! (effective membership included) reach both. The outbound one dials each peer once at a
//! time and never replaces a live session: a second open to the same peer is refused
//! ([`ALREADY_OPEN`]), so its owner keeps one link per peer and closes it before it dials
//! again.

use super::super::chain::RosterChain;
use super::super::noise::{
    inner, may_open, read_hello, session_role, Freshness, Header, Initiator, Kind, NoiseError,
    Opener, Sealer, Sid, Version,
};
use super::super::{DeviceKeys, Member, RingError, Role, SignKey, SignedRoster};
use super::connector::{Connector, ConnectorEvents, LinkState};
use super::farewell::FarewellState;
use super::wire::{ErrorCode, MemberPresence};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone)]
pub struct SessionsConfig {
    pub keys: Arc<DeviceKeys>,
    /// An initiator waits this long for an answer before it tries again with a new id.
    pub hs_timeout: Duration,
    /// A responder waits this long after its answer for the first message on the new
    /// session; then the candidate expires (see the module docs). As long as the Daemon
    /// waits for a client's Hello.
    pub candidate_timeout: Duration,
    /// [`Sessions::open`] gives up after this long.
    pub open_timeout: Duration,
    /// Received messages a stream may hold unread; more kills the session.
    pub queue_messages: usize,
    /// … and bytes.
    pub queue_bytes: usize,
    /// A write waits this long for the Relay connection's queue to drain before it kills
    /// the session.
    pub write_stall: Duration,
    /// The version [`Sessions::open`] opens. v1 by default (release A); release B opens v2.
    /// There is no fallback: an open that fails in this version fails.
    pub open_version: Version,
}

impl SessionsConfig {
    pub fn new(keys: Arc<DeviceKeys>) -> Self {
        SessionsConfig {
            keys,
            hs_timeout: Duration::from_secs(5),
            candidate_timeout: Duration::from_secs(30),
            open_timeout: Duration::from_secs(15),
            queue_messages: 64,
            queue_bytes: 4 * 1024 * 1024,
            write_stall: Duration::from_secs(60),
            open_version: Version::V1,
        }
    }
}

/// A session a peer opened, accepted.
pub struct Incoming {
    pub stream: SessionStream,
    /// The peer as the head listed it.
    pub member: Member,
    /// `Desktop` or `Mobile`; `Daemon` only on a responder that is itself a Daemon (another
    /// Daemon's session, to be served as a Peer). See [`session_role`].
    pub role: Role,
}

/// [`SessionError::Refused`] of an open a Daemon tried to a Desktop or Mobile: refused
/// before anything was sent.
pub const DAEMON_OPENS_DAEMONS: &str = "a daemon opens sessions only to daemons";
/// [`SessionError::Refused`] of an open on the inbound side of a [`SessionPair`].
pub const ANSWERS_ONLY: &str = "these sessions only answer";
/// [`SessionError::Refused`] of an open on the outbound side of a [`SessionPair`] while
/// another open to that peer runs or a session with it is live.
pub const ALREADY_OPEN: &str = "a session to this peer is open or opening";

/// Which manager of a [`SessionPair`] a [`Sessions`] is, if any.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Side {
    /// A lone manager (a Desktop, a Mobile, or a Daemon that only answers).
    Lone,
    /// Answers only.
    Inbound,
    /// Opens only, one session per peer, never replacing a live one.
    Outbound,
}

/// Takes accepted sessions once confirmed: the peer's first message on the session has
/// authenticated, and is the first the stream delivers. Called on the Relay's IO thread: it
/// must not block.
pub type Acceptor = Arc<dyn Fn(Incoming) + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    /// Not attached to a Connector, or it stopped.
    Detached,
    /// The caller cancelled only this Open attempt.
    Cancelled,
    /// The peer is not a member of the trusted head.
    NotMember,
    /// The responder refused (`forbidden`).
    Refused(String),
    /// No answer before the open deadline.
    Timeout,
    /// The handshake failed.
    Noise(NoiseError),
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionError::Cancelled => f.write_str("session open cancelled"),
            SessionError::Detached => f.write_str("not connected to the relay"),
            SessionError::NotMember => f.write_str("not a member of the ring"),
            SessionError::Refused(e) => write!(f, "refused: {e}"),
            SessionError::Timeout => f.write_str("no answer in time"),
            SessionError::Noise(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SessionError {}

/// How a stream ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum End {
    /// Closed by either side: reads return 0.
    Clean(String),
    /// Killed: reads and writes fail.
    Killed(String),
}

struct Rx {
    queue: VecDeque<Vec<u8>>,
    bytes: usize,
    end: Option<End>,
}

struct Shared {
    member: Member,
    role: Role,
    sid: Sid,
    version: Version,
    /// Taken for sealing and queueing each message, so wire order is nonce order.
    sealer: Mutex<Sealer>,
    /// Set (under `sealer`) once a close is being sent: no write follows it.
    closing: std::sync::atomic::AtomicBool,
    opener: Mutex<Opener>,
    rx: Mutex<Rx>,
    cv: Condvar,
}

fn lk<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn new(member: Member, role: Role, session: super::super::noise::Session) -> Arc<Shared> {
        let sid = session.sid();
        let version = session.version();
        let (sealer, opener) = session.split();
        Arc::new(Shared {
            member,
            role,
            sid,
            version,
            sealer: Mutex::new(sealer),
            closing: std::sync::atomic::AtomicBool::new(false),
            opener: Mutex::new(opener),
            rx: Mutex::new(Rx {
                queue: VecDeque::new(),
                bytes: 0,
                end: None,
            }),
            cv: Condvar::new(),
        })
    }

    /// Ends the stream. A kill discards what was received and not yet read: nothing from
    /// a session that failed reaches the reader. Only an orderly close lets it drain.
    fn end(&self, end: End) {
        let mut rx = lk(&self.rx);
        if rx.end.is_none() {
            if matches!(end, End::Killed(_)) {
                rx.queue.clear();
                rx.bytes = 0;
            }
            rx.end = Some(end);
        }
        self.cv.notify_all();
    }

    fn killed(&self) -> Option<String> {
        match &lk(&self.rx).end {
            Some(End::Killed(why)) => Some(why.clone()),
            _ => None,
        }
    }

    fn ended(&self) -> bool {
        lk(&self.rx).end.is_some()
    }
}

/// How [`Inner::reserve`] went. Short-lived (returned and matched at once), so the large
/// `Taken` is not boxed.
#[allow(clippy::large_enum_variant)]
enum Reserved<R> {
    /// Recorded; the open it replaced and what the first send answered.
    Taken(Option<Pending>, R),
    /// The other manager of the pair holds the session id with that peer: draw again.
    SiblingHolds,
    /// The manager was stopped: nothing recorded, nothing sent.
    Detached,
}

#[cfg(test)]
impl<R> Reserved<R> {
    fn taken(&self) -> bool {
        matches!(self, Reserved::Taken(..))
    }
}

struct Pending {
    init: Initiator,
    member: Member,
    /// The attempt's deadline: an answer after it is a timeout, whoever runs first.
    until: Instant,
    /// The session, live as soon as the answer arrived (DATA may follow it at once).
    done: Option<Result<Arc<Shared>, SessionError>>,
}

/// A responder's answered session, not yet confirmed by the peer's first message.
struct Candidate {
    s: Arc<Shared>,
    /// Confirmed by then, or it dies.
    until: Instant,
}

/// A candidate that expired: its keys, kept to answer its late first DATA with one more
/// close. Dropped once that close is spent, or at `until`.
struct Expired {
    s: Arc<Shared>,
    until: Instant,
}

/// One peer's sessions: the one in use and, on a responder, the one that may replace it.
#[derive(Default)]
struct Slot {
    confirmed: Option<Arc<Shared>>,
    candidate: Option<Candidate>,
    expired: Option<Expired>,
}

/// Where a DATA envelope goes.
enum Route {
    Confirmed(Arc<Shared>),
    Candidate(Arc<Shared>),
    Expired(Arc<Shared>),
}

impl Slot {
    fn is_empty(&self) -> bool {
        self.confirmed.is_none() && self.candidate.is_none() && self.expired.is_none()
    }

    /// Whether any session of this peer, expired ones included, has this id.
    fn holds_sid(&self, sid: &Sid) -> bool {
        self.route(sid).is_some()
    }

    /// The session with this id.
    fn route(&self, sid: &Sid) -> Option<Route> {
        if let Some(c) = self.candidate.as_ref().filter(|c| c.s.sid == *sid) {
            return Some(Route::Candidate(c.s.clone()));
        }
        if let Some(s) = self.confirmed.as_ref().filter(|s| s.sid == *sid) {
            return Some(Route::Confirmed(s.clone()));
        }
        self.expired
            .as_ref()
            .filter(|e| e.s.sid == *sid)
            .map(|e| Route::Expired(e.s.clone()))
    }

    /// Moves the candidate, if it is `s` (or any, for `None`), to `expired` until `until`.
    fn expire(&mut self, s: Option<&Arc<Shared>>, until: Instant) -> Option<Arc<Shared>> {
        if !s.is_none_or(|s| self.is_candidate(s)) {
            return None;
        }
        let c = self.candidate.take()?;
        self.expired = Some(Expired {
            s: c.s.clone(),
            until,
        });
        Some(c.s)
    }

    fn is_expired(&self, s: &Arc<Shared>) -> bool {
        self.expired.as_ref().is_some_and(|e| Arc::ptr_eq(&e.s, s))
    }

    fn is_candidate(&self, s: &Arc<Shared>) -> bool {
        self.candidate
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(&c.s, s))
    }

    fn all(&self) -> impl Iterator<Item = &Arc<Shared>> {
        self.confirmed
            .iter()
            .chain(self.candidate.as_ref().map(|c| &c.s))
    }

    /// The live sessions (an expired candidate's keys are dropped with it).
    fn into_all(self) -> Vec<Arc<Shared>> {
        self.confirmed
            .into_iter()
            .chain(self.candidate.map(|c| c.s))
            .collect()
    }
}

const EXPIRED: &str = "the new session was not confirmed in time";

#[derive(Default)]
struct St {
    live: HashMap<SignKey, Slot>,
    pending: HashMap<SignKey, Pending>,
    fresh_in: Freshness,
    fresh_out: Freshness,
    detached: bool,
    /// The newest head [`Sessions::sweep`] saw: a session is installed only if this head
    /// (and the Connector's) still lists its peer as the handshake found it.
    swept: Option<SignedRoster>,
    terminal: std::collections::HashSet<String>,
    /// The candidate expiry worker is running.
    worker: bool,
    /// Peers an open runs for (the outbound side of a [`SessionPair`]: one at a time).
    dialing: std::collections::HashSet<SignKey>,
    /// Answered first messages per peer, for [`HELLO_BUDGET`].
    hellos: Hellos,
}

/// The most first messages one member gets answered per [`HELLO_WINDOW`] (each costs key
/// agreement and replaces that member's candidate). A real device needs a few.
pub const HELLO_BUDGET: usize = 30;
pub const HELLO_WINDOW: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Hellos(HashMap<SignKey, VecDeque<Instant>>);

impl Hellos {
    /// Spends one answer for `peer` at `now`, if its window has one left.
    fn spend(&mut self, peer: SignKey, now: Instant) -> bool {
        // Forget peers whose window has passed (bounded by the members of the Ring).
        self.0.retain(|_, q| {
            while q
                .front()
                .is_some_and(|t| now.duration_since(*t) >= HELLO_WINDOW)
            {
                q.pop_front();
            }
            !q.is_empty()
        });
        let q = self.0.entry(peer).or_default();
        if q.len() >= HELLO_BUDGET {
            return false;
        }
        q.push_back(now);
        true
    }
}

/// Whether `head` lists `m` with the same keys and role.
fn listed(head: &SignedRoster, m: &Member) -> bool {
    head.member(&m.sign_key)
        .is_some_and(|x| x.noise_key == m.noise_key && x.role == m.role)
}

fn effective_member(
    head: &SignedRoster,
    member: &Member,
    terminal: &std::collections::HashSet<String>,
) -> bool {
    listed(head, member)
        && (head.roster().v != 2
            || head
                .roster()
                .membership()
                .ok()
                .and_then(|m| m.unit_for(&member.sign_key).cloned())
                .is_some_and(|u| !terminal.contains(&u.id)))
}

/// Whether `head` still makes this device (`me`) an effective member.
fn self_effective(
    head: &SignedRoster,
    me: &SignKey,
    terminal: &std::collections::HashSet<String>,
) -> bool {
    head.member(me)
        .is_some_and(|m| effective_member(head, m, terminal))
}

struct Inner {
    cfg: SessionsConfig,
    accept: Option<Acceptor>,
    transport: Mutex<Weak<Connector>>,
    st: Mutex<St>,
    cv: Condvar,
    /// Wakes the expiry worker (paired with `st`): a candidate came, went, or these
    /// sessions stopped.
    expiry: Condvar,
    /// Expiry workers started (one per [`Sessions`], unless one could not start).
    workers_started: std::sync::atomic::AtomicUsize,
    side: Side,
    /// The other manager of its [`SessionPair`]. Its state lock is never taken while this
    /// one's is held (nor the other way round).
    sibling: Mutex<Weak<Inner>>,
    /// Shared by the two managers of a [`SessionPair`]: held from the check that the sibling
    /// does not hold `(peer, sid)` until this manager has recorded it, so the two can never
    /// both take one id. Taken before either state lock, never while one is held.
    gate: Arc<Mutex<()>>,
    /// Test only: runs while the gate is held, between the sibling check and the record.
    #[cfg(test)]
    after_sibling_check: Mutex<Option<TestHook>>,
    /// Test only: runs in [`Inner::promote`] between the swap and the Acceptor.
    #[cfg(test)]
    before_accept: Mutex<Option<TestHook>>,
    /// Test only: runs at the [`OpenStep`]s of each [`Sessions::open`] attempt.
    #[cfg(test)]
    open_step: Mutex<Option<OpenHook>>,
}

#[cfg(test)]
type TestHook = Box<dyn Fn(&Inner) + Send + Sync>;

#[cfg(test)]
type OpenHook = Arc<dyn Fn(OpenStep) + Send + Sync>;

/// Test only: where an open attempt calls [`Inner::open_step`] (no lock held).
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenStep {
    /// The attempt began: nothing of it is pending or sent yet.
    Begun,
    /// Its handshake is pending and its HS1 sent (or waiting out a full queue).
    Queued,
}

/// How long the expiry worker waits at most, so it notices its [`Sessions`] dropped.
const WORKER_IDLE: Duration = Duration::from_secs(1);

/// The sessions of one device over one [`Connector`]; see the module docs.
#[derive(Clone)]
pub struct Sessions {
    inner: Arc<Inner>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl Inner {
    #[cfg(test)]
    fn open_step(&self, step: OpenStep) {
        let hook = lk(&self.open_step).clone();
        if let Some(hook) = hook {
            hook(step);
        }
    }

    fn connector(&self) -> Option<Arc<Connector>> {
        lk(&self.transport).upgrade()
    }

    /// Whether a session (live, candidate, expired or an open in flight) with `peer` has the
    /// id `sid` here. Takes this manager's state lock.
    fn holds(&self, peer: &SignKey, sid: &Sid) -> bool {
        let st = lk(&self.st);
        st.live.get(peer).is_some_and(|slot| slot.holds_sid(sid))
            || st.pending.get(peer).is_some_and(|p| p.init.sid() == *sid)
    }

    /// Whether the other manager of this one's [`SessionPair`] holds `sid` with `peer`.
    /// Never called with this one's state lock held.
    fn sibling_holds(&self, peer: &SignKey, sid: &Sid) -> bool {
        lk(&self.sibling)
            .upgrade()
            .is_some_and(|s| s.holds(peer, sid))
    }

    /// Records `p` as the open in flight to `peer`, unless (on a pair's outbound side) the
    /// inbound side holds its session id with `peer` ([`Reserved::SiblingHolds`]) or the
    /// manager was stopped ([`Reserved::Detached`], checked under the state lock, so a
    /// `stop()` after the timestamp was drawn sends nothing). The check and the record are one
    /// step under the pair's gate. `then` (the open's first send) runs under the same hold of
    /// the state lock as the record (xshell #180). [`Reserved::Taken`] carries the open it
    /// replaced and what `then` answered.
    fn reserve<R>(&self, peer: &SignKey, p: Pending, then: impl FnOnce() -> R) -> Reserved<R> {
        let _gate = (self.side == Side::Outbound).then(|| lk(&self.gate));
        if self.side == Side::Outbound && self.sibling_holds(peer, &p.init.sid()) {
            return Reserved::SiblingHolds;
        }
        #[cfg(test)]
        if let Some(hook) = lk(&self.after_sibling_check).as_ref() {
            hook(self);
        }
        let mut st = lk(&self.st);
        if st.detached {
            return Reserved::Detached;
        }
        let previous = st.pending.insert(*peer, p);
        Reserved::Taken(previous, then())
    }

    /// This device's own role, as `chain` authorizes it (none: not a member of it).
    fn my_role(&self, chain: &RosterChain) -> Option<Role> {
        chain
            .authorized_member(&self.cfg.keys.sign_key())
            .map(|m| m.role)
    }

    /// Under the state lock: whether a session with `m` may be installed now. The heads it
    /// is checked against are updated before every sweep takes this lock, so an install
    /// either sees the newer head or is swept after it.
    /// Both ends count: the peer, and this device itself (a Daemon whose own membership
    /// was revoked installs nothing, whatever the peer's standing).
    fn may_install(&self, st: &St, m: &Member) -> bool {
        let me = self.cfg.keys.sign_key();
        let connector_ok = self.connector().is_some_and(|c| {
            let chain = c.chain();
            chain.authorized_member(&me).is_some()
                && chain
                    .authorized_member(&m.sign_key)
                    .is_some_and(|member| member.noise_key == m.noise_key && member.role == m.role)
        });
        let swept_ok = st.swept.as_ref().is_none_or(|h| {
            effective_member(h, m, &st.terminal) && self_effective(h, &me, &st.terminal)
        });
        connector_ok && swept_ok
    }

    /// Sends one envelope, waiting out a full queue until `until`.
    fn send(&self, to: &SignKey, env: &[u8], until: Instant) -> Result<(), RingError> {
        self.send_cancellable(to, env, until, &|| false)
    }

    fn send_cancellable(
        &self,
        to: &SignKey,
        env: &[u8],
        until: Instant,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), RingError> {
        let c = self
            .connector()
            .ok_or(RingError::Closed(super::wire::CloseReason::Local))?;
        loop {
            if cancelled() {
                return Err(RingError::Closed(super::wire::CloseReason::Local));
            }
            match c.send(to, env) {
                Err(RingError::Backpressure) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                r => return r,
            }
        }
    }

    /// Ends `s` and forgets it, if it is still the peer's session.
    fn kill(&self, s: &Arc<Shared>, why: &str) {
        self.forget(s);
        s.end(End::Killed(why.to_string()));
    }

    /// Removes `s` from the live sessions, if it is still one of the peer's.
    fn forget(&self, s: &Arc<Shared>) {
        let key = s.member.sign_key;
        let mut st = lk(&self.st);
        let Some(slot) = st.live.get_mut(&key) else {
            return;
        };
        if slot.confirmed.as_ref().is_some_and(|c| Arc::ptr_eq(c, s)) {
            slot.confirmed = None;
        }
        if slot.is_candidate(s) {
            slot.candidate = None;
        }
        if slot.is_empty() {
            st.live.remove(&key);
        }
    }

    /// Sends `s` an authenticated close, without waiting: tells an initiator that installed
    /// a candidate which expired that its session is gone. Best effort.
    fn send_close(&self, s: &Shared) {
        s.closing.store(true, std::sync::atomic::Ordering::Release);
        let Ok(env) = lk(&s.sealer).seal_close(EXPIRED) else {
            return;
        };
        if let Some(c) = self.connector() {
            let _ = c.send(&s.member.sign_key, &env);
        }
    }

    /// Closes the expired candidate `s`, under the state lock, only while it is still its
    /// slot's expired entry and the peer still authorized: nothing is sent after a drain or
    /// a removal. `reply`: the one close for its late first DATA, which also drops the
    /// entry (and its keys).
    fn close_expired(&self, s: &Arc<Shared>, reply: bool) {
        let key = s.member.sign_key;
        let mut st = lk(&self.st);
        if !st.live.get(&key).is_some_and(|slot| slot.is_expired(s)) {
            return;
        }
        let authorized = !st.detached && self.may_install(&st, &s.member);
        if reply {
            let slot = st.live.get_mut(&key).expect("checked");
            slot.expired = None;
            if slot.is_empty() {
                st.live.remove(&key);
            }
        }
        if authorized {
            self.send_close(s);
        }
    }

    /// An expired candidate (already moved to its slot's `expired`): told and ended.
    fn retire_expired(&self, s: &Arc<Shared>) {
        self.close_expired(s, false);
        s.end(End::Killed(EXPIRED.into()));
    }

    /// Under the state lock: the expiry worker runs, or is started now. False if it cannot
    /// start: then no candidate may be installed (it would never expire).
    fn ensure_worker(self: &Arc<Self>, st: &mut St) -> bool {
        if st.worker {
            return true;
        }
        let hub = Arc::downgrade(self);
        let started = std::thread::Builder::new()
            .name("session-expiry".into())
            .spawn(move || expiry_worker(hub));
        if started.is_ok() {
            st.worker = true;
            self.workers_started
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        started.is_ok()
    }

    /// The candidate `s` carried its first authenticated message: under the state lock,
    /// if it is still the peer's candidate, its deadline not passed, not ended, the peer
    /// still authorized and these sessions not stopped, it becomes the confirmed session and
    /// the old one dies. Then, if it is still confirmed (a stop or kill may have drained it
    /// meanwhile), the Acceptor gets its stream. Otherwise false, and the message is
    /// dropped; if the candidate expired (now, or by the worker just before), the message
    /// spends the one close for late DATA, so a lost expiry close gets one more chance.
    fn promote(self: &Arc<Self>, s: &Arc<Shared>) -> bool {
        enum Lost {
            Expired { now: bool },
            Refused,
        }
        let key = s.member.sign_key;
        let grace = self.cfg.candidate_timeout;
        let outcome = {
            let mut st = lk(&self.st);
            let now = Instant::now();
            let ok = !st.detached && !s.ended() && self.may_install(&st, &s.member);
            match st.live.get_mut(&key) {
                Some(slot)
                    if slot.is_candidate(s)
                        && slot.candidate.as_ref().is_some_and(|c| c.until <= now) =>
                {
                    slot.expire(Some(s), now + grace);
                    Err(Lost::Expired { now: true })
                }
                Some(slot) if slot.is_expired(s) => Err(Lost::Expired { now: false }),
                Some(slot) if ok && slot.is_candidate(s) => {
                    slot.candidate = None;
                    slot.expired = None;
                    Ok(slot.confirmed.replace(s.clone()))
                }
                _ => Err(Lost::Refused),
            }
        };
        let old = match outcome {
            Ok(old) => old,
            Err(Lost::Expired { now }) => {
                if now {
                    self.retire_expired(s);
                }
                self.close_expired(s, true);
                return false;
            }
            Err(Lost::Refused) => {
                self.kill(s, "the new session cannot be confirmed");
                return false;
            }
        };
        self.expiry.notify_all();
        if let Some(old) = old {
            old.end(End::Killed("replaced by a newer session".into()));
        }
        #[cfg(test)]
        if let Some(hook) = lk(&self.before_accept).as_ref() {
            hook(self);
        }
        let still = {
            let st = lk(&self.st);
            !st.detached
                && st
                    .live
                    .get(&key)
                    .and_then(|slot| slot.confirmed.as_ref())
                    .is_some_and(|c| Arc::ptr_eq(c, s))
        };
        if !still || s.ended() {
            return false;
        }
        if let Some(accept) = &self.accept {
            accept(Incoming {
                stream: self.stream(s.clone()),
                member: s.member.clone(),
                role: s.role,
            });
        }
        true
    }

    fn kill_peer(&self, peer: &SignKey, why: &str) {
        let (s, pending) = {
            let mut st = lk(&self.st);
            let p = st.pending.get_mut(peer).map(|p| {
                if p.done.is_none() {
                    p.init.abandon();
                    p.done = Some(Err(SessionError::Timeout));
                }
            });
            (st.live.remove(peer).map(Slot::into_all), p.is_some())
        };
        if pending {
            self.cv.notify_all();
        }
        for s in s.into_iter().flatten() {
            s.end(End::Killed(why.to_string()));
        }
    }

    fn kill_all(&self, why: &str) {
        let all: Vec<Arc<Shared>> = {
            let mut st = lk(&self.st);
            for p in st.pending.values_mut() {
                if p.done.is_none() {
                    p.init.abandon();
                    p.done = Some(Err(SessionError::Timeout));
                }
            }
            st.live
                .drain()
                .flat_map(|(_, slot)| slot.into_all())
                .collect()
        };
        self.cv.notify_all();
        self.expiry.notify_all();
        for s in all {
            s.end(End::Killed(why.to_string()));
        }
    }

    fn stream(self: &Arc<Self>, s: Arc<Shared>) -> SessionStream {
        SessionStream {
            s,
            hub: Arc::downgrade(self),
            buf: Vec::new(),
            pos: 0,
        }
    }

    fn on_hello(self: &Arc<Self>, from: SignKey, env: &[u8]) {
        // Only a responder (one with an Acceptor) answers.
        if self.accept.is_none() {
            return;
        }
        let Some(c) = self.connector() else {
            return;
        };
        if !c.routing() {
            return;
        }
        let chain = c.chain();
        // Unknown keys, a `from` the handshake does not bind, junk: dropped without an
        // answer, so a stranger learns nothing.
        let Ok(hello) = read_hello(&self.cfg.keys, chain.ring_id(), &from, chain.head(), env)
        else {
            return;
        };
        // A device its own trusted head does not list answers nothing: it cannot know which
        // sessions its role may take.
        let Some(me) = self.my_role(&chain) else {
            return;
        };
        // A session id the other manager of a pair holds with this peer: never a second
        // session under it (DATA goes to exactly one manager). No answer. The gate stays
        // held until the candidate is recorded below (or this returns).
        let gate = (self.side == Side::Inbound).then(|| lk(&self.gate));
        if self.side == Side::Inbound && self.sibling_holds(&from, &hello.sid()) {
            return;
        }
        #[cfg(test)]
        if let Some(hook) = lk(&self.after_sibling_check).as_ref() {
            hook(self);
        }
        let role = session_role(hello.member().role, me);
        if role.is_none() && hello.version() == Version::V1 {
            // v1 as it always was: refused at once.
            if let Ok(reply) = hello.refuse("forbidden") {
                let _ = self.send(&from, &reply, Instant::now());
            }
            return;
        }
        let member = hello.member().clone();
        let (previous, s, reply) = {
            let mut st = lk(&self.st);
            if st.detached || !st.fresh_in.fresh(&from, hello.ts()) {
                return;
            }
            if !self.may_install(&st, &member) {
                return;
            }
            // A session id this peer already has: never a second session under it (DATA is
            // routed by it). No answer, and the fence stays where it was.
            if st
                .live
                .get(&from)
                .is_some_and(|slot| slot.holds_sid(&hello.sid()))
            {
                return;
            }
            // Each answer (a refusal too) costs key agreement and may replace the peer's
            // candidate: a member gets at most HELLO_BUDGET of them per HELLO_WINDOW; past
            // that, no answer.
            if !st.hellos.spend(from, Instant::now()) {
                return;
            }
            let ts = hello.ts();
            // v2 encapsulates only past this point: the sender is effectively authorized and
            // the HS1 fresh. A key that fails the FIPS 203 check gets no answer and leaves
            // the fence as it was.
            let Some(role) = role else {
                // A v2 refusal is authenticated like an acceptance and fences its replays.
                let Ok(reply) = hello.refuse("forbidden") else {
                    return;
                };
                st.fresh_in.accept(from, ts);
                drop(st);
                let _ = self.send(&from, &reply, Instant::now());
                return;
            };
            // Every candidate expires: without the worker, none is made (and none answered).
            if !self.ensure_worker(&mut st) {
                return;
            }
            let Ok((session, reply)) = hello.accept() else {
                return;
            };
            st.fresh_in.accept(from, ts);
            // A candidate: the confirmed session, if any, stays until the peer's first
            // message on this one (see the module docs).
            let s = Shared::new(member, role, session);
            let until = Instant::now() + self.cfg.candidate_timeout;
            let previous = st
                .live
                .entry(from)
                .or_default()
                .candidate
                .replace(Candidate {
                    s: s.clone(),
                    until,
                });
            (previous, s, reply)
        };
        drop(gate);
        self.expiry.notify_all();
        if let Some(previous) = previous {
            previous
                .s
                .end(End::Killed("replaced by a newer handshake".into()));
        }
        if self.send(&from, &reply, Instant::now()).is_err() {
            // Only the candidate: the confirmed session never depended on this answer.
            self.kill(&s, "could not answer");
        }
    }

    /// DATA on an expired candidate: if it authenticates, the initiator installed that
    /// session after all; it gets one more close (the first may have been lost), nothing
    /// is delivered.
    /// A forged or reordered envelope leaves the retained opener as it was, so a genuine
    /// one after it still gets the close.
    fn late_data(&self, s: &Arc<Shared>, env: &[u8]) {
        if lk(&s.opener).open_or_keep(env).is_ok() {
            self.close_expired(s, true);
        }
    }

    fn on_answer(&self, from: SignKey, env: &[u8]) {
        let mut st = lk(&self.st);
        let Some(p) = st.pending.get_mut(&from) else {
            return;
        };
        if p.done.is_some() {
            return;
        }
        if Instant::now() >= p.until {
            // Too late for this attempt, even if its waiter has not woken yet: it retries
            // with a new one, and this answer never becomes a session.
            p.init.abandon();
            p.done = Some(Err(SessionError::Timeout));
            drop(st);
            self.cv.notify_all();
            return;
        }
        let member = p.member.clone();
        let r = match p.init.finish(env) {
            Err(NoiseError::WrongSession) | Err(NoiseError::Header(_)) => return,
            Ok(_) if !self.may_install(&st, &member) => {
                Err(SessionError::Noise(NoiseError::UnknownPeer))
            }
            Ok(session) => {
                let role = member.role;
                Ok(Shared::new(member, role, session))
            }
            Err(NoiseError::Refused(e)) => Err(SessionError::Refused(e)),
            Err(e) => Err(SessionError::Noise(e)),
        };
        // Live at once, on this (the IO) thread: the responder's first DATA may be next.
        // An initiator never has a candidate: the answer itself confirms.
        let old = match &r {
            Ok(s) => st
                .live
                .entry(from)
                .or_default()
                .confirmed
                .replace(s.clone()),
            Err(_) => None,
        };
        if let Some(p) = st.pending.get_mut(&from) {
            p.done = Some(r);
        }
        drop(st);
        if let Some(old) = old {
            old.end(End::Killed("replaced by a newer session".into()));
        }
        self.cv.notify_all();
    }

    fn on_data(self: &Arc<Self>, from: SignKey, env: &[u8]) {
        let Ok((h, _)) = Header::parse(env) else {
            return;
        };
        // Routed by peer and session id; a message of another version than its session's
        // touches neither session.
        let Some(route) = lk(&self.st)
            .live
            .get(&from)
            .and_then(|slot| slot.route(&h.sid))
        else {
            return;
        };
        let (s, candidate) = match route {
            Route::Confirmed(s) => (s, false),
            // Its deadline is checked when it would be confirmed (`promote`).
            Route::Candidate(s) => (s, true),
            Route::Expired(s) => {
                if h.ver == s.version {
                    self.late_data(&s, env);
                }
                return;
            }
        };
        if h.ver != s.version {
            return;
        }
        let r = lk(&s.opener).open(env);
        // The first authenticated message on a candidate (any type, a close too) confirms
        // it, and reaches its stream after the Acceptor took it, in order: every DATA is
        // handled on this one thread.
        if candidate && r.is_ok() && !self.promote(&s) {
            return;
        }
        match r {
            Ok((inner::STREAM, body)) => {
                if body.is_empty() {
                    return;
                }
                let mut rx = lk(&s.rx);
                if rx.end.is_some() {
                    return;
                }
                if rx.queue.len() >= self.cfg.queue_messages
                    || rx.bytes + body.len() > self.cfg.queue_bytes
                {
                    drop(rx);
                    self.kill(&s, "the reader fell behind");
                    return;
                }
                rx.bytes += body.len();
                rx.queue.push_back(body);
                s.cv.notify_all();
            }
            Ok((inner::CLOSE, reason)) => {
                self.forget(&s);
                s.end(End::Clean(String::from_utf8_lossy(&reason).into_owned()));
            }
            // Reserved types (ping, rekey): authenticated, ignored in v1.
            Ok(_) => {}
            Err(NoiseError::WrongSession) | Err(NoiseError::Header(_)) => {}
            Err(e) => self.kill(&s, &e.to_string()),
        }
    }
}

impl Sessions {
    /// `accept`: take sessions peers open (a Daemon); `None`: only open them.
    pub fn new(cfg: SessionsConfig, accept: Option<Acceptor>) -> Sessions {
        Sessions::with_side(cfg, accept, Side::Lone, Arc::default())
    }

    fn with_side(
        cfg: SessionsConfig,
        accept: Option<Acceptor>,
        side: Side,
        gate: Arc<Mutex<()>>,
    ) -> Sessions {
        Sessions {
            inner: Arc::new(Inner {
                cfg,
                accept,
                transport: Mutex::new(Weak::new()),
                st: Mutex::new(St::default()),
                cv: Condvar::new(),
                expiry: Condvar::new(),
                workers_started: std::sync::atomic::AtomicUsize::new(0),
                side,
                sibling: Mutex::new(Weak::new()),
                gate,
                #[cfg(test)]
                after_sibling_check: Mutex::new(None),
                #[cfg(test)]
                before_accept: Mutex::new(None),
                #[cfg(test)]
                open_step: Mutex::new(None),
            }),
        }
    }

    /// The Connector whose envelopes these are. Kept weakly.
    pub fn attach(&self, c: &Arc<Connector>) {
        *lk(&self.inner.transport) = Arc::downgrade(c);
    }

    /// Ends every session for good; later handshakes are ignored.
    pub fn stop(&self) {
        lk(&self.inner.st).detached = true;
        self.inner.kill_all("stopped");
    }

    /// The peers with a live (confirmed) session.
    pub fn peers(&self) -> Vec<SignKey> {
        lk(&self.inner.st)
            .live
            .iter()
            .filter(|(_, slot)| slot.confirmed.is_some())
            .map(|(k, _)| *k)
            .collect()
    }

    /// The session id of `peer`'s unconfirmed candidate, if it has one (tests).
    #[doc(hidden)]
    pub fn candidate_sid(&self, peer: &SignKey) -> Option<Sid> {
        lk(&self.inner.st)
            .live
            .get(peer)
            .and_then(|slot| slot.candidate.as_ref())
            .map(|c| c.s.sid)
    }

    /// An envelope from the Connector.
    pub fn envelope(&self, from: SignKey, payload: &[u8]) {
        let Ok((h, _)) = Header::parse(payload) else {
            return;
        };
        match h.kind {
            Kind::Hs1 => self.inner.on_hello(from, payload),
            Kind::Hs2 => self.inner.on_answer(from, payload),
            Kind::Data => self.inner.on_data(from, payload),
        }
    }

    /// An `error` from the Relay: a refused envelope (any code, with `to`) kills that
    /// peer's sessions, confirmed and candidate, since one of its messages may be lost and
    /// the error does not say which; `entitlement_required` kills all of them.
    pub fn error(&self, code: &ErrorCode, to: Option<SignKey>) {
        if *code == ErrorCode::EntitlementRequired {
            self.inner
                .kill_all("the relay stopped routing (limited session)");
        } else if let Some(to) = to {
            self.inner
                .kill_peer(&to, &format!("the relay refused a message ({code})"));
        }
    }

    /// The Connector's state: anything but an unlimited `Connected` kills every session.
    pub fn state(&self, s: &LinkState) {
        if !matches!(s, LinkState::Connected { limited: false }) {
            self.inner.kill_all("the relay connection changed");
        }
    }

    pub fn presence(&self, key: SignKey, p: &MemberPresence) {
        if !matches!(p, MemberPresence::Online { .. }) {
            self.inner.kill_peer(&key, "the peer went offline");
        }
    }

    /// Same-head terminal observations are authorization changes, not a fabricated Roster.
    pub fn sweep_chain(&self, chain: &RosterChain) {
        {
            let mut st = lk(&self.inner.st);
            if st
                .swept
                .as_ref()
                .is_some_and(|h| h.ring_id() != chain.ring_id())
            {
                st.terminal.clear();
            }
            st.terminal
                .extend(chain.terminal_enrollments().iter().cloned());
        }
        self.sweep(chain.head());
    }

    /// A head this device adopted: sessions with peers it no longer lists (with the same
    /// keys and role) die. Judged against the newest head of the Ring this manager has
    /// swept: a delayed older head never ends a session a newer one allows (review of B1,
    /// finding 2).
    pub fn sweep(&self, head: &SignedRoster) {
        let dead: Vec<Arc<Shared>> = {
            let mut st = lk(&self.inner.st);
            if st
                .swept
                .as_ref()
                .is_none_or(|h| h.ring_id() != head.ring_id() || h.version() <= head.version())
            {
                st.swept = Some(head.clone());
            }
            let newest = st.swept.clone().unwrap_or_else(|| head.clone());
            let head = &newest;
            let terminal = st.terminal.clone();
            // This device no longer an effective member (a removal, or same-head terminal
            // evidence): every session dies, in both directions, whether or not the Relay
            // has dropped it yet.
            let me_ok = self_effective(head, &self.inner.cfg.keys.sign_key(), &terminal);
            let gone = |m: &Member| !me_ok || !effective_member(head, m, &terminal);
            // Handshakes in flight with a peer the head no longer lists as they began: an
            // answer that arrives later never becomes a session.
            for p in st.pending.values_mut() {
                if p.done.is_none() && gone(&p.member) {
                    p.init.abandon();
                    p.done = Some(Err(SessionError::NotMember));
                }
            }
            let dead = st
                .live
                .values()
                .flat_map(Slot::all)
                .filter(|s| gone(&s.member))
                .cloned()
                .collect();
            // Nor does an expired candidate keep its keys.
            st.live.retain(|_, slot| {
                if slot.expired.as_ref().is_some_and(|e| gone(&e.s.member)) {
                    slot.expired = None;
                }
                !slot.is_empty()
            });
            dead
        };
        self.inner.cv.notify_all();
        for s in dead {
            self.inner.kill(&s, "removed from the ring");
        }
    }

    /// Opens a session to `peer`.
    pub fn open(&self, peer: &SignKey) -> Result<SessionStream, SessionError> {
        self.open_cancellable(peer, &|| false)
    }

    /// Open without abandoning a worker: routing, backpressure and handshake waits all
    /// poll cancellation. Cleanup is bound to this handshake's SID, never another Open.
    ///
    /// A Daemon opens only to a Daemon: to anyone else this is refused with
    /// [`DAEMON_OPENS_DAEMONS`] before anything is sent (checked against the head on every
    /// attempt). On a [`SessionPair`]'s inbound side it is refused ([`ANSWERS_ONLY`]); on its
    /// outbound side, while another open to `peer` runs or a session with it is live
    /// ([`ALREADY_OPEN`]).
    pub fn open_cancellable(
        &self,
        peer: &SignKey,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<SessionStream, SessionError> {
        let inner = &self.inner;
        match inner.side {
            Side::Lone => {}
            Side::Inbound => return Err(SessionError::Refused(ANSWERS_ONLY.into())),
            Side::Outbound => {
                let mut st = lk(&inner.st);
                if st.detached {
                    return Err(SessionError::Detached);
                }
                let live = st
                    .live
                    .get(peer)
                    .is_some_and(|slot| slot.confirmed.as_ref().is_some_and(|s| !s.ended()));
                if live || !st.dialing.insert(*peer) {
                    return Err(SessionError::Refused(ALREADY_OPEN.into()));
                }
            }
        }
        let _dialing = Dialing { inner, peer: *peer };
        self.open_once(peer, cancelled)
    }

    fn open_once(
        &self,
        peer: &SignKey,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<SessionStream, SessionError> {
        let inner = &self.inner;
        let deadline = Instant::now() + inner.cfg.open_timeout;
        loop {
            if cancelled() {
                return Err(SessionError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(SessionError::Timeout);
            }
            if lk(&inner.st).detached {
                return Err(SessionError::Detached);
            }
            let c = inner.connector().ok_or(SessionError::Detached)?;
            if !c.routing() {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            let chain = c.chain();
            let member = chain
                .authorized_member(peer)
                .cloned()
                .ok_or(SessionError::NotMember)?;
            // The initiator guard (ADR-0023): a Daemon never sends a first message to a
            // Desktop or Mobile. The outbound side of a pair is a Daemon's, to Daemons only.
            let me = inner.my_role(&chain);
            let allowed = match inner.side {
                Side::Outbound => me == Some(Role::Daemon) && member.role == Role::Daemon,
                Side::Lone | Side::Inbound => me.is_none_or(|me| may_open(me, member.role)),
            };
            if !allowed {
                return Err(SessionError::Refused(DAEMON_OPENS_DAEMONS.into()));
            }
            #[cfg(test)]
            inner.open_step(OpenStep::Begun);
            // xshell #180: the timestamp, the pending entry and the HS1's send happen under
            // one hold of the state lock, and an HS1 goes out only while its attempt is the
            // pending one. Concurrent opens of one peer thus send their HS1s in timestamp
            // order, and an attempt another Open replaced sends nothing. Otherwise its newer
            // HS1 could reach the responder after the pending attempt's, replace that
            // candidate there, and this side would return a session the responder no longer
            // has: every read on it waits forever.
            let (sid, hs1, attempt_end, previous, first) = if inner.side == Side::Outbound {
                // A pair's outbound side runs one open per peer at a time (`dialing`), so its
                // timestamps are in order by themselves. Its check that the inbound side does
                // not hold the session id, the record and the first send are one step under
                // the pair's gate (`reserve`); a session id the inbound side holds: drawn
                // again.
                let ts = {
                    let mut st = lk(&inner.st);
                    if st.detached {
                        return Err(SessionError::Detached);
                    }
                    st.fresh_out.next(*peer, now_ms())
                };
                let (init, hs1) = Initiator::start_version(
                    &inner.cfg.keys,
                    chain.ring_id(),
                    &member,
                    ts,
                    inner.cfg.open_version,
                )
                .map_err(SessionError::Noise)?;
                let sid = init.sid();
                let attempt_end = (Instant::now() + inner.cfg.hs_timeout).min(deadline);
                let pending = Pending {
                    init,
                    member,
                    until: attempt_end,
                    done: None,
                };
                // Never blocks: a full queue is retried below.
                let (previous, first) = match inner.reserve(peer, pending, || c.send(peer, &hs1)) {
                    Reserved::Taken(previous, first) => (previous, first),
                    Reserved::SiblingHolds => continue,
                    Reserved::Detached => return Err(SessionError::Detached),
                };
                (sid, hs1, attempt_end, previous, first)
            } else {
                let mut st = lk(&inner.st);
                if st.detached {
                    return Err(SessionError::Detached);
                }
                let ts = st.fresh_out.next(*peer, now_ms());
                // A new session id, timestamp and (v2) KEM key per attempt, always this
                // version.
                let (init, hs1) = Initiator::start_version(
                    &inner.cfg.keys,
                    chain.ring_id(),
                    &member,
                    ts,
                    inner.cfg.open_version,
                )
                .map_err(SessionError::Noise)?;
                let sid = init.sid();
                let attempt_end = (Instant::now() + inner.cfg.hs_timeout).min(deadline);
                let previous = st.pending.insert(
                    *peer,
                    Pending {
                        init,
                        member,
                        until: attempt_end,
                        done: None,
                    },
                );
                // Never blocks: a full queue is retried below.
                let first = c.send(peer, &hs1);
                (sid, hs1, attempt_end, previous, first)
            };
            if let Some(Pending {
                done: Some(Ok(s)), ..
            }) = previous
            {
                inner.kill(&s, "replaced before Open returned");
            }
            #[cfg(test)]
            inner.open_step(OpenStep::Queued);
            let attempt = OpenAttempt {
                inner,
                peer: *peer,
                sid,
            };
            let mut result = first;
            let sent = loop {
                match result {
                    Err(super::super::RingError::Backpressure) if Instant::now() < attempt_end => {}
                    result => break result.is_ok(),
                }
                std::thread::sleep(Duration::from_millis(10));
                if cancelled() {
                    return Err(SessionError::Cancelled);
                }
                // Never sends this attempt's HS1 after its deadline (a full queue that drains
                // late): a fresh timestamp could still replace a live session there.
                if Instant::now() >= attempt_end {
                    break false;
                }
                let st = lk(&inner.st);
                if st.detached {
                    return Err(SessionError::Detached);
                }
                // Replaced by another Open meanwhile: this HS1 never goes out (see above).
                if !st.pending.get(peer).is_some_and(|p| p.init.sid() == sid) {
                    return Err(SessionError::Detached);
                }
                result = c.send(peer, &hs1);
            };
            if !sent {
                drop(attempt);
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            let done = loop {
                if cancelled() {
                    return Err(SessionError::Cancelled);
                }
                let mut st = lk(&inner.st);
                if st.detached {
                    return Err(SessionError::Detached);
                }
                let p = st
                    .pending
                    .get_mut(peer)
                    .filter(|p| p.init.sid() == sid)
                    .ok_or(SessionError::Detached)?;
                if let Some(done) = p.done.take() {
                    st.pending.remove(peer);
                    break Some(done);
                }
                let left = attempt_end.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    // Retired under the same lock an answer takes: a late HS2 for this
                    // attempt finds nothing pending and is dropped, never installed.
                    st.pending.remove(peer);
                    break None;
                }
                drop(
                    inner
                        .cv
                        .wait_timeout(st, left.min(Duration::from_millis(10)))
                        .unwrap_or_else(|e| e.into_inner()),
                );
            };
            drop(attempt);
            match done {
                Some(Ok(s)) => {
                    if cancelled() {
                        inner.kill(&s, "session open cancelled");
                        return Err(SessionError::Cancelled);
                    }
                    return Ok(inner.stream(s));
                }
                Some(Err(
                    e @ (SessionError::Refused(_)
                    | SessionError::Noise(_)
                    | SessionError::NotMember),
                )) => return Err(e),
                Some(Err(_)) => std::thread::sleep(Duration::from_millis(10)),
                None => {}
            }
        }
    }
}

/// Marks an open to `peer` as running for its whole duration (a pair's outbound side).
struct Dialing<'a> {
    inner: &'a Arc<Inner>,
    peer: SignKey,
}
impl Drop for Dialing<'_> {
    fn drop(&mut self) {
        if self.inner.side == Side::Outbound {
            lk(&self.inner.st).dialing.remove(&self.peer);
        }
    }
}

/// Owns only one pending handshake and its already-answered (but not handed-out) stream.
struct OpenAttempt<'a> {
    inner: &'a Arc<Inner>,
    peer: SignKey,
    sid: Sid,
}
impl Drop for OpenAttempt<'_> {
    fn drop(&mut self) {
        let pending = {
            let mut st = lk(&self.inner.st);
            if st
                .pending
                .get(&self.peer)
                .is_some_and(|p| p.init.sid() == self.sid)
            {
                st.pending.remove(&self.peer)
            } else {
                None
            }
        };
        if let Some(Pending {
            done: Some(Ok(s)), ..
        }) = pending
        {
            self.inner.kill(&s, "session open abandoned");
        }
    }
}

/// One session's byte stream. Clones share the session; [`SessionStream::close`] ends it for
/// all of them.
pub struct SessionStream {
    s: Arc<Shared>,
    hub: Weak<Inner>,
    buf: Vec<u8>,
    pos: usize,
}

impl SessionStream {
    /// Another handle on the same session (a reader and a writer thread each own one).
    pub fn try_clone(&self) -> SessionStream {
        SessionStream {
            s: self.s.clone(),
            hub: self.hub.clone(),
            buf: Vec::new(),
            pos: 0,
        }
    }

    /// The peer as the head listed it when the session opened.
    pub fn member(&self) -> &Member {
        &self.s.member
    }

    pub fn peer(&self) -> SignKey {
        self.s.member.sign_key
    }

    /// The peer's role: as the responder maps it for a session it accepted, the Roster's
    /// for one this side opened.
    pub fn role(&self) -> Role {
        self.s.role
    }

    pub fn sid(&self) -> Sid {
        self.s.sid
    }

    /// The session's negotiated version (the version its HS1 had).
    pub fn version(&self) -> Version {
        self.s.version
    }

    pub fn is_open(&self) -> bool {
        !self.s.ended()
    }

    /// Whether the session was killed (not closed in order): what was received and not
    /// yet read is gone.
    pub fn is_killed(&self) -> bool {
        self.s.killed().is_some()
    }

    /// Why the session ended, if it did.
    pub fn ended(&self) -> Option<String> {
        lk(&self.s.rx).end.as_ref().map(|e| match e {
            End::Clean(r) | End::Killed(r) => r.clone(),
        })
    }

    /// Waits up to `timeout` for the session to end; whether it did.
    pub fn wait_closed(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut rx = lk(&self.s.rx);
        while rx.end.is_none() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            rx = self
                .s
                .cv
                .wait_timeout(rx, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }

    /// Abort only this stream, without waiting behind a blocked encrypted write. Used by
    /// transport cancellation; unlike a clean close this promises no delivery to the peer.
    pub fn abort(&self, reason: &str) {
        let notify = !self
            .s
            .closing
            .swap(true, std::sync::atomic::Ordering::AcqRel);
        if let Some(hub) = self.hub.upgrade() {
            hub.kill(&self.s, reason);
            // In the ordinary idle case, retire the remote Host connection too. Never
            // wait behind a writer or a full Relay queue during transport cancellation.
            if notify {
                if let Ok(mut sealer) = self.s.sealer.try_lock() {
                    if let (Ok(envelope), Some(connector)) =
                        (sealer.seal_close(reason), hub.connector())
                    {
                        let _ = connector.send(&self.s.member.sign_key, &envelope);
                    }
                }
            }
        } else {
            self.s.end(End::Killed(reason.to_string()));
        }
    }

    /// Ends the session: the peer is told (inside the encryption, so the Relay cannot forge
    /// it), and reads on this side return end of stream.
    pub fn close(&self, reason: &str) {
        if self.s.ended() {
            return;
        }
        if let Some(hub) = self.hub.upgrade() {
            {
                // Sealed and queued under the sealer's lock, like every write, and no write
                // after it: the close is the last message, in nonce order.
                let mut sealer = lk(&self.s.sealer);
                if self
                    .s
                    .closing
                    .swap(true, std::sync::atomic::Ordering::AcqRel)
                {
                    return;
                }
                if let Ok(env) = sealer.seal_close(reason) {
                    let until = Instant::now() + Duration::from_secs(1);
                    let _ = hub.send(&self.s.member.sign_key, &env, until);
                }
            }
            hub.forget(&self.s);
            self.s.end(End::Clean(reason.to_string()));
        } else {
            self.s.end(End::Clean(reason.to_string()));
        }
    }
}

fn killed(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, why.to_string())
}

impl io::Read for SessionStream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        // A killed session delivers nothing more, not even a chunk already taken.
        if let Some(why) = self.s.killed() {
            self.buf.clear();
            self.pos = 0;
            return Err(killed(&why));
        }
        if self.pos >= self.buf.len() {
            let mut rx = lk(&self.s.rx);
            loop {
                if let Some(next) = rx.queue.pop_front() {
                    rx.bytes -= next.len();
                    self.buf = next;
                    self.pos = 0;
                    break;
                }
                match &rx.end {
                    Some(End::Clean(_)) => return Ok(0),
                    Some(End::Killed(why)) => return Err(killed(why)),
                    None => {}
                }
                rx = self.s.cv.wait(rx).unwrap_or_else(|e| e.into_inner());
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl io::Write for SessionStream {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        let hub = self
            .hub
            .upgrade()
            .ok_or_else(|| killed("the relay connection is gone"))?;
        let take = data.len().min(super::super::noise::MAX_STREAM_CHUNK);
        // Sealed and queued under the sealer's lock, so wire order is nonce order.
        let mut sealer = lk(&self.s.sealer);
        if self.s.closing.load(std::sync::atomic::Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "session closing"));
        }
        if let Some(e) = lk(&self.s.rx).end.clone() {
            return Err(match e {
                End::Clean(_) => io::Error::new(io::ErrorKind::BrokenPipe, "session closed"),
                End::Killed(why) => killed(&why),
            });
        }
        let env = match sealer.seal(inner::STREAM, &data[..take]) {
            Ok(e) => e,
            Err(e) => {
                drop(sealer);
                hub.kill(&self.s, &e.to_string());
                return Err(killed(&e.to_string()));
            }
        };
        let until = Instant::now() + hub.cfg.write_stall;
        if let Err(e) =
            hub.send_cancellable(&self.s.member.sign_key, &env, until, &|| self.s.ended())
        {
            drop(sealer);
            let why = format!("cannot send: {e}");
            hub.kill(&self.s, &why);
            return Err(killed(&why));
        }
        Ok(take)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The one expiry worker of a [`Sessions`]: expires each candidate at its deadline. It
/// works on the slots themselves, under the state lock, so a candidate confirmed or replaced
/// meanwhile is not there to expire. It ends when the sessions stop or are dropped.
fn expiry_worker(hub: Weak<Inner>) {
    loop {
        let Some(inner) = hub.upgrade() else {
            return;
        };
        let due: Vec<Arc<Shared>> = {
            let mut st = lk(&inner.st);
            if st.detached {
                st.worker = false;
                return;
            }
            let now = Instant::now();
            let grace = now + inner.cfg.candidate_timeout;
            let mut due = Vec::new();
            let mut next = now + WORKER_IDLE;
            for slot in st.live.values_mut() {
                // An expired entry's grace period ends: its keys go.
                match slot.expired.as_ref().map(|e| e.until) {
                    Some(until) if until <= now => slot.expired = None,
                    Some(until) => next = next.min(until),
                    None => {}
                }
                match slot.candidate.as_ref().map(|c| c.until) {
                    Some(until) if until <= now => due.extend(slot.expire(None, grace)),
                    Some(until) => next = next.min(until),
                    None => {}
                }
            }
            st.live.retain(|_, slot| !slot.is_empty());
            if due.is_empty() {
                drop(
                    inner
                        .expiry
                        .wait_timeout(st, next.saturating_duration_since(now))
                        .unwrap_or_else(|e| e.into_inner()),
                );
                continue;
            }
            due
        };
        for s in due {
            inner.retire_expired(&s);
        }
    }
}

/// [`ConnectorEvents`] that feed a [`Sessions`] and then pass everything on to `next`.
pub struct SessionEvents {
    pub sessions: Sessions,
    pub next: Option<Arc<dyn ConnectorEvents>>,
}

impl ConnectorEvents for SessionEvents {
    fn state(&self, s: &LinkState) {
        self.sessions.state(s);
        if let Some(n) = &self.next {
            n.state(s);
        }
    }

    fn roster(&self, chain: &RosterChain) {
        self.sessions.sweep_chain(chain);
        if let Some(n) = &self.next {
            n.roster(chain);
        }
    }

    fn presence(&self, key: SignKey, p: &MemberPresence) {
        self.sessions.presence(key, p);
        if let Some(n) = &self.next {
            n.presence(key, p);
        }
    }

    fn farewell(&self, s: &FarewellState) {
        if let Some(n) = &self.next {
            n.farewell(s);
        }
    }

    fn held(&self, relay: &str, version: u64) {
        if let Some(n) = &self.next {
            n.held(relay, version);
        }
    }

    fn envelope(&self, from: SignKey, payload: Vec<u8>) {
        self.sessions.envelope(from, &payload);
        if let Some(n) = &self.next {
            n.envelope(from, payload);
        }
    }

    fn error(&self, code: &ErrorCode, to: Option<SignKey>) {
        self.sessions.error(code, to);
        if let Some(n) = &self.next {
            n.error(code, to);
        }
    }
    fn quota(&self, relay: &str, to: Option<SignKey>) {
        self.sessions.error(&ErrorCode::Quota, to);
        if let Some(n) = &self.next {
            n.quota(relay, to);
        }
    }
    fn accepted(&self) {
        if let Some(n) = &self.next {
            n.accepted();
        }
    }

    fn removed(&self) {
        if let Some(n) = &self.next {
            n.removed();
        }
    }

    fn entitlement(&self, token: Option<&str>) {
        if let Some(n) = &self.next {
            n.entitlement(token);
        }
    }
}

/// A Daemon's two session managers on one [`Connector`] (ADR-0023 "Daemons meet as Peers";
/// see the module docs): `inbound` answers sessions any member opens to this Daemon,
/// `outbound` opens this Daemon's own sessions to other Daemons. Feed it every Connector
/// event ([`SessionPair::envelope`] and the rest, or [`SessionPairEvents`]): it routes each
/// envelope to exactly one manager and everything else to both.
#[derive(Clone)]
pub struct SessionPair {
    inbound: Sessions,
    outbound: Sessions,
}

impl SessionPair {
    /// `inbound` answers with `accept`; `outbound` only opens. Both configurations must hold
    /// the same device keys.
    pub fn new(inbound: SessionsConfig, accept: Acceptor, outbound: SessionsConfig) -> Self {
        assert_eq!(
            inbound.keys.sign_key(),
            outbound.keys.sign_key(),
            "one device, one pair"
        );
        let gate = Arc::new(Mutex::new(()));
        let i = Sessions::with_side(inbound, Some(accept), Side::Inbound, gate.clone());
        let o = Sessions::with_side(outbound, None, Side::Outbound, gate);
        *lk(&i.inner.sibling) = Arc::downgrade(&o.inner);
        *lk(&o.inner.sibling) = Arc::downgrade(&i.inner);
        SessionPair {
            inbound: i,
            outbound: o,
        }
    }

    /// The sessions members open to this Daemon (answers only).
    pub fn inbound(&self) -> &Sessions {
        &self.inbound
    }

    /// The sessions this Daemon opens to other Daemons (opens only).
    pub fn outbound(&self) -> &Sessions {
        &self.outbound
    }

    /// Opens a session to the Daemon `peer` on the outbound side; see
    /// [`Sessions::open_cancellable`].
    pub fn open(
        &self,
        peer: &SignKey,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<SessionStream, SessionError> {
        self.outbound.open_cancellable(peer, cancelled)
    }

    pub fn attach(&self, c: &Arc<Connector>) {
        self.inbound.attach(c);
        self.outbound.attach(c);
    }

    pub fn stop(&self) {
        self.inbound.stop();
        self.outbound.stop();
    }

    /// An envelope from the Connector, to exactly one manager: a first message to the
    /// inbound one, an answer to the outbound one, DATA to the one that holds its session
    /// id with `from` (the inbound one when neither does: it drops it).
    pub fn envelope(&self, from: SignKey, payload: &[u8]) {
        let Ok((h, _)) = Header::parse(payload) else {
            return;
        };
        match h.kind {
            Kind::Hs1 => self.inbound.inner.on_hello(from, payload),
            Kind::Hs2 => self.outbound.inner.on_answer(from, payload),
            Kind::Data if self.outbound.inner.holds(&from, &h.sid) => {
                self.outbound.inner.on_data(from, payload)
            }
            Kind::Data => self.inbound.inner.on_data(from, payload),
        }
    }

    pub fn error(&self, code: &ErrorCode, to: Option<SignKey>) {
        self.inbound.error(code, to);
        self.outbound.error(code, to);
    }

    pub fn state(&self, s: &LinkState) {
        self.inbound.state(s);
        self.outbound.state(s);
    }

    pub fn presence(&self, key: SignKey, p: &MemberPresence) {
        self.inbound.presence(key, p);
        self.outbound.presence(key, p);
    }

    pub fn sweep_chain(&self, chain: &RosterChain) {
        self.inbound.sweep_chain(chain);
        self.outbound.sweep_chain(chain);
    }

    pub fn sweep(&self, head: &SignedRoster) {
        self.inbound.sweep(head);
        self.outbound.sweep(head);
    }
}

/// [`ConnectorEvents`] that feed a [`SessionPair`] and then pass everything on to `next`,
/// like [`SessionEvents`].
pub struct SessionPairEvents {
    pub pair: SessionPair,
    pub next: Option<Arc<dyn ConnectorEvents>>,
}

impl ConnectorEvents for SessionPairEvents {
    fn state(&self, s: &LinkState) {
        self.pair.state(s);
        if let Some(n) = &self.next {
            n.state(s);
        }
    }

    fn roster(&self, chain: &RosterChain) {
        self.pair.sweep_chain(chain);
        if let Some(n) = &self.next {
            n.roster(chain);
        }
    }

    fn presence(&self, key: SignKey, p: &MemberPresence) {
        self.pair.presence(key, p);
        if let Some(n) = &self.next {
            n.presence(key, p);
        }
    }

    fn farewell(&self, s: &FarewellState) {
        if let Some(n) = &self.next {
            n.farewell(s);
        }
    }

    fn held(&self, relay: &str, version: u64) {
        if let Some(n) = &self.next {
            n.held(relay, version);
        }
    }

    fn envelope(&self, from: SignKey, payload: Vec<u8>) {
        self.pair.envelope(from, &payload);
        if let Some(n) = &self.next {
            n.envelope(from, payload);
        }
    }

    fn error(&self, code: &ErrorCode, to: Option<SignKey>) {
        self.pair.error(code, to);
        if let Some(n) = &self.next {
            n.error(code, to);
        }
    }

    fn quota(&self, relay: &str, to: Option<SignKey>) {
        self.pair.error(&ErrorCode::Quota, to);
        if let Some(n) = &self.next {
            n.quota(relay, to);
        }
    }

    fn accepted(&self) {
        if let Some(n) = &self.next {
            n.accepted();
        }
    }

    fn removed(&self) {
        if let Some(n) = &self.next {
            n.removed();
        }
    }

    fn entitlement(&self, token: Option<&str>) {
        if let Some(n) = &self.next {
            n.entitlement(token);
        }
    }
}

#[cfg(all(test, feature = "test-relay"))]
mod tests {
    //! The responder's confirmation rule, driven envelope by envelope: a Daemon's sessions
    //! on a real Connector whose events go nowhere (the test feeds envelopes as the IO
    //! thread would), and a Mobile client that receives the answers.
    use super::*;
    use crate::ring::relay::contract::{self, Recorder, TestRing, WAIT};
    use crate::ring::relay::test_relay::TestRelay;
    use crate::ring::relay::{ConnectorConfig, RingClient};
    use std::io::Read;

    struct Quiet;
    impl ConnectorEvents for Quiet {}

    struct Rig {
        _relay: TestRelay,
        ring: TestRing,
        sessions: Sessions,
        _connector: Arc<Connector>,
        accepted: Arc<Mutex<Vec<SessionStream>>>,
        _mobile: RingClient,
        answers: Arc<Recorder>,
        ts: u64,
    }

    fn wait_until(what: &str, f: impl Fn() -> bool) {
        let deadline = Instant::now() + WAIT;
        while !f() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn rig(candidate_timeout: Duration) -> Rig {
        let relay = TestRelay::start();
        let ring = TestRing::new(&relay.url());
        let accepted: Arc<Mutex<Vec<SessionStream>>> = Arc::default();
        let acc = accepted.clone();
        let mut cfg = SessionsConfig::new(ring.daemon.clone());
        cfg.candidate_timeout = candidate_timeout;
        let sessions = Sessions::new(
            cfg,
            Some(Arc::new(move |inc: Incoming| {
                acc.lock().unwrap().push(inc.stream)
            })),
        );
        let connector = Arc::new(
            Connector::start(
                ConnectorConfig::new(contract::config(
                    &relay.target(),
                    &ring.chain,
                    ring.daemon.clone(),
                )),
                Arc::new(Quiet),
            )
            .unwrap(),
        );
        sessions.attach(&connector);
        wait_until("routing", || connector.routing());
        let (mobile, answers) =
            contract::connect(&relay.target(), &ring.chain, ring.mobile.clone());
        Rig {
            _relay: relay,
            ring,
            sessions,
            _connector: connector,
            accepted,
            _mobile: mobile,
            answers,
            ts: contract::now_ms(),
        }
    }

    impl Rig {
        fn mobile(&self) -> SignKey {
            self.ring.mobile.sign_key()
        }

        /// A fresh v1 first message from the Mobile (`sid`: a given session id).
        fn hs1(&mut self, sid: Option<Sid>) -> (Initiator, Vec<u8>) {
            self.ts += 1;
            let member = self
                .ring
                .chain
                .head()
                .member(&self.ring.daemon.sign_key())
                .unwrap()
                .clone();
            let (keys, rid) = (&self.ring.mobile, &self.ring.ring_id());
            match sid {
                None => Initiator::start_version(keys, rid, &member, self.ts, Version::V1),
                Some(sid) => Initiator::start_with(keys, rid, &member, self.ts, sid, None, None),
            }
            .unwrap()
        }

        /// What the Daemon sent the Mobile under `sid`, of `kind`.
        fn sent(&self, sid: &Sid, kind: Kind) -> Vec<Vec<u8>> {
            self.answers
                .envelopes()
                .into_iter()
                .filter(|(_, p)| {
                    Header::parse(p).is_ok_and(|(h, _)| h.kind == kind && h.sid == *sid)
                })
                .map(|(_, p)| p)
                .collect()
        }

        /// The Mobile opens a session: its first message to the Daemon, the Daemon's answer
        /// back over the Relay. Both halves of the Mobile's session.
        fn open(&mut self) -> (Sealer, Opener) {
            let (mut init, hs1) = self.hs1(None);
            let sid = init.sid();
            self.feed(&hs1);
            let deadline = Instant::now() + WAIT;
            loop {
                if let Some(answer) = self.sent(&sid, Kind::Hs2).pop() {
                    return init.finish(&answer).unwrap().split();
                }
                assert!(Instant::now() < deadline, "no answer");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        fn hello(&mut self) -> Sealer {
            self.open().0
        }

        fn feed(&self, env: &[u8]) {
            self.sessions.envelope(self.mobile(), env);
        }

        fn count(&self) -> usize {
            self.accepted.lock().unwrap().len()
        }

        fn accepted(&self, i: usize) -> SessionStream {
            self.accepted.lock().unwrap()[i].try_clone()
        }
    }

    fn data(s: &mut Sealer, body: &[u8]) -> Vec<u8> {
        s.seal(inner::STREAM, body).unwrap()
    }

    /// What `s` received and nobody read yet.
    fn queued(s: &SessionStream) -> Vec<Vec<u8>> {
        lk(&s.s.rx).queue.iter().cloned().collect()
    }

    fn v(b: &[u8]) -> Vec<u8> {
        b.to_vec()
    }

    #[test]
    fn old_session_retires_on_first_new_data_and_is_unusable_after() {
        let mut rig = rig(Duration::from_secs(5));
        let mut a = rig.hello();
        rig.feed(&data(&mut a, b"a0"));
        assert_eq!(rig.count(), 1);
        let old = rig.accepted(0);
        let mut b = rig.hello();
        // Answered, not confirmed: the old session is still the peer's only stream.
        assert_eq!(
            rig.count(),
            1,
            "a session handed out before it was confirmed"
        );
        rig.feed(&data(&mut a, b"a1"));
        assert_eq!(queued(&old), vec![v(b"a0"), v(b"a1")]);
        assert!(old.is_open());
        // The first message on the new session confirms it and ends the old one.
        rig.feed(&data(&mut b, b"b0"));
        assert_eq!(rig.count(), 2);
        let new = rig.accepted(1);
        assert_eq!(queued(&new), vec![v(b"b0")]);
        assert!(old.is_killed());
        assert_eq!(old.ended().as_deref(), Some("replaced by a newer session"));
        // The old session's next message, valid and in order, is dropped.
        rig.feed(&data(&mut a, b"a2"));
        assert!(queued(&old).is_empty());
        let mut r = old.try_clone();
        let e = r.read(&mut [0u8; 4]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(rig.count(), 2);
        assert!(new.is_open());
        assert_eq!(queued(&new), vec![v(b"b0")]);
        assert_eq!(rig.sessions.peers(), vec![rig.mobile()]);
    }

    fn slot(rig: &Rig) -> (bool, bool) {
        lk(&rig.sessions.inner.st)
            .live
            .get(&rig.mobile())
            .map_or((false, false), |s| {
                (s.confirmed.is_some(), s.candidate.is_some())
            })
    }

    /// A confirmed session `a` (stream 0) and a candidate `b`.
    fn overlap(hs_timeout: Duration) -> (Rig, Sealer, Sealer) {
        let mut rig = rig(hs_timeout);
        let mut a = rig.hello();
        rig.feed(&data(&mut a, b"a0"));
        let b = rig.hello();
        assert_eq!(slot(&rig), (true, true));
        (rig, a, b)
    }

    #[test]
    fn interleaved_data_is_routed_by_session_and_version() {
        let (rig, mut a, mut b) = overlap(Duration::from_secs(5));
        let old = rig.accepted(0);
        rig.feed(&data(&mut a, b"a1"));
        // The candidate's message in the other version: neither session moves.
        let mut wrong = data(&mut b, b"b0");
        let right = wrong.clone();
        wrong[0] = match Version::V1 {
            Version::V1 => 2,
            Version::V2 => 1,
        };
        rig.feed(&wrong);
        assert_eq!(slot(&rig), (true, true));
        assert_eq!(rig.count(), 1);
        rig.feed(&data(&mut a, b"a2"));
        assert_eq!(queued(&old), vec![v(b"a0"), v(b"a1"), v(b"a2")]);
        // The genuine one confirms; the new stream gets it first, then what follows.
        rig.feed(&right);
        rig.feed(&data(&mut b, b"b1"));
        assert_eq!(slot(&rig), (true, false));
        let new = rig.accepted(1);
        assert_eq!(queued(&new), vec![v(b"b0"), v(b"b1")]);
        assert!(old.is_killed());
    }

    #[test]
    fn a_close_as_first_message_confirms_and_ends_cleanly() {
        let (rig, _a, mut b) = overlap(Duration::from_secs(5));
        let old = rig.accepted(0);
        rig.feed(&b.seal_close("bye").unwrap());
        assert_eq!(rig.count(), 2);
        assert!(old.is_killed());
        let new = rig.accepted(1);
        assert_eq!(new.ended().as_deref(), Some("bye"));
        assert!(!new.is_killed());
        assert_eq!(slot(&rig), (false, false));
    }

    #[test]
    fn replay_and_forgery_touch_only_their_own_session() {
        // A replayed message on the old session kills it, not the candidate.
        let (rig, mut a, mut b) = overlap(Duration::from_secs(5));
        let a1 = data(&mut a, b"a1");
        rig.feed(&a1);
        rig.feed(&a1);
        assert!(rig.accepted(0).is_killed());
        assert_eq!(slot(&rig), (false, true));
        rig.feed(&data(&mut b, b"b0"));
        assert_eq!(rig.count(), 2);
        assert_eq!(queued(&rig.accepted(1)), vec![v(b"b0")]);

        // A forged candidate message kills the candidate, not the old session.
        let (rig, mut a, mut b) = overlap(Duration::from_secs(5));
        let mut forged = data(&mut b, b"b0");
        let last = forged.len() - 1;
        forged[last] ^= 1;
        rig.feed(&forged);
        assert_eq!(slot(&rig), (true, false));
        assert_eq!(rig.count(), 1);
        rig.feed(&data(&mut a, b"a1"));
        assert_eq!(queued(&rig.accepted(0)), vec![v(b"a0"), v(b"a1")]);
        // The genuine message after the forgery is too late: that session is gone.
        rig.feed(&data(&mut b, b"b1"));
        assert_eq!(rig.count(), 1);

        // A replayed first message on the now confirmed session kills it (nonce order).
        let (rig, _a, mut b) = overlap(Duration::from_secs(5));
        let b0 = data(&mut b, b"b0");
        rig.feed(&b0);
        rig.feed(&b0);
        assert!(rig.accepted(1).is_killed());
        assert_eq!(slot(&rig), (false, false));
        assert_eq!(rig.count(), 2);
    }

    #[test]
    fn a_relay_error_naming_the_peer_kills_both() {
        let (rig, mut a, mut b) = overlap(Duration::from_secs(5));
        rig.sessions
            .error(&ErrorCode::Quota, Some(rig.ring.mobile.sign_key()));
        assert_eq!(slot(&rig), (false, false));
        assert!(rig.accepted(0).is_killed());
        rig.feed(&data(&mut b, b"b0"));
        rig.feed(&data(&mut a, b"a1"));
        assert_eq!(rig.count(), 1, "the candidate died too");
    }

    #[test]
    fn both_die_on_removal_offline_stop_and_link_loss() {
        type Ending = (&'static str, fn(&mut Rig));
        let ends: [Ending; 4] = [
            ("removal", |rig| {
                let m = rig.mobile();
                let next = rig.ring.next(|d| {
                    d.remove(&m);
                });
                rig.sessions.sweep(&next);
            }),
            ("offline", |rig| {
                rig.sessions
                    .presence(rig.mobile(), &MemberPresence::NeverConnected)
            }),
            ("stop", |rig| rig.sessions.stop()),
            ("link loss", |rig| {
                rig.sessions.state(&LinkState::Waiting {
                    retry_in: Duration::from_secs(1),
                    error: "gone".into(),
                })
            }),
        ];
        for (what, end) in ends {
            let (mut rig, _a, mut b) = overlap(Duration::from_secs(5));
            end(&mut rig);
            assert_eq!(slot(&rig), (false, false), "{what}");
            assert!(rig.accepted(0).is_killed(), "{what}");
            rig.feed(&data(&mut b, b"b0"));
            assert_eq!(rig.count(), 1, "{what}: a dead candidate was confirmed");
        }
    }

    #[test]
    fn an_unconfirmed_candidate_expires_with_a_close_and_late_data_gets_one_more() {
        let mut rig = rig(Duration::from_secs(5));
        let mut a = rig.hello();
        rig.feed(&data(&mut a, b"a0"));
        let (mut b, mut b_in) = rig.open();
        let sid = rig.sessions.candidate_sid(&rig.mobile()).unwrap();
        // Expire it now (as the worker does at its deadline).
        {
            let mut st = lk(&rig.sessions.inner.st);
            st.live
                .get_mut(&rig.mobile())
                .unwrap()
                .candidate
                .as_mut()
                .unwrap()
                .until = Instant::now();
        }
        rig.sessions.inner.expiry.notify_all();
        wait_until("the candidate expired", || slot(&rig) == (true, false));
        // The initiator is told, inside the encryption.
        wait_until("the close", || rig.sent(&sid, Kind::Data).len() == 1);
        let close = rig.sent(&sid, Kind::Data).remove(0);
        assert_eq!(
            b_in.open(&close).unwrap(),
            (inner::CLOSE, EXPIRED.as_bytes().to_vec())
        );
        // The old session never noticed.
        rig.feed(&data(&mut a, b"a1"));
        assert_eq!(queued(&rig.accepted(0)), vec![v(b"a0"), v(b"a1")]);
        // The genuine late message gets one more close and confirms nothing; the next one
        // and a forged one get nothing.
        rig.feed(&data(&mut b, b"b0"));
        rig.feed(&data(&mut b, b"b1"));
        let mut forged = data(&mut b, b"b2");
        let last = forged.len() - 1;
        forged[last] ^= 1;
        rig.feed(&forged);
        assert_eq!(rig.count(), 1);
        assert!(rig.accepted(0).is_open());
        // Barrier: a later answer to the Mobile arrives after anything sent before it.
        let _c = rig.hello();
        let closes = rig.sent(&sid, Kind::Data);
        assert_eq!(
            closes.len(),
            2,
            "one close at expiry, one for the late message"
        );
    }

    #[test]
    fn promotion_rechecks_authorisation() {
        let (mut rig, _a, mut b) = overlap(Duration::from_secs(5));
        // The peer loses its authorization without a sweep reaching the sessions yet.
        let m = rig.mobile();
        let next = rig.ring.next(|d| {
            d.remove(&m);
        });
        lk(&rig.sessions.inner.st).swept = Some(next);
        rig.feed(&data(&mut b, b"b0"));
        assert_eq!(rig.count(), 1, "confirmed for a peer no longer authorized");
        assert!(!slot(&rig).1);
    }

    #[test]
    fn a_newer_candidate_replaces_the_older() {
        let (mut rig, _a, mut b) = overlap(Duration::from_secs(5));
        let mut c = rig.hello();
        rig.feed(&data(&mut b, b"b0"));
        assert_eq!(rig.count(), 1, "the replaced candidate was confirmed");
        rig.feed(&data(&mut c, b"c0"));
        assert_eq!(rig.count(), 2);
        assert_eq!(queued(&rig.accepted(1)), vec![v(b"c0")]);
        assert!(rig.accepted(0).is_killed());
    }

    /// Moves the Mobile's candidate's deadline to now and wakes the worker.
    fn due_now(rig: &Rig) {
        lk(&rig.sessions.inner.st)
            .live
            .get_mut(&rig.mobile())
            .unwrap()
            .candidate
            .as_mut()
            .unwrap()
            .until = Instant::now();
    }

    fn has_expired(rig: &Rig) -> bool {
        lk(&rig.sessions.inner.st)
            .live
            .get(&rig.mobile())
            .is_some_and(|s| s.expired.is_some())
    }

    /// A confirmed `a` and a candidate `b` (its sid) that expires now; its close is out.
    fn expired(rig: &mut Rig) -> (Sealer, Sid) {
        let mut a = rig.hello();
        rig.feed(&data(&mut a, b"a0"));
        let b = rig.hello();
        let sid = rig.sessions.candidate_sid(&rig.mobile()).unwrap();
        due_now(rig);
        rig.sessions.inner.expiry.notify_all();
        wait_until("the expiry close", || rig.sent(&sid, Kind::Data).len() == 1);
        (b, sid)
    }

    #[test]
    fn a_forged_late_message_gets_no_close() {
        let mut rig = rig(Duration::from_secs(30));
        let (mut b, sid) = expired(&mut rig);
        let mut forged = data(&mut b, b"b0");
        let last = forged.len() - 1;
        forged[last] ^= 1;
        rig.feed(&forged);
        let _c = rig.hello();
        assert_eq!(rig.sent(&sid, Kind::Data).len(), 1, "only the expiry close");
    }

    #[test]
    fn a_forged_late_message_leaves_the_close_for_the_genuine_one() {
        let mut rig = rig(Duration::from_secs(30));
        let (mut b, sid) = expired(&mut rig);
        let genuine = data(&mut b, b"b0");
        let mut forged = genuine.clone();
        let last = forged.len() - 1;
        forged[last] ^= 1;
        let reordered = data(&mut b, b"b1");
        rig.feed(&forged);
        rig.feed(&reordered);
        rig.feed(&genuine);
        let _c = rig.hello();
        assert_eq!(rig.sent(&sid, Kind::Data).len(), 2, "one more close");
        assert!(!has_expired(&rig), "the keys go once the close is spent");
    }

    #[test]
    fn a_first_message_at_its_deadline_spends_the_reply_close() {
        // The deadline passed and the message comes before or after the worker: either
        // way nothing is confirmed, and the initiator gets a close more than the expiry's.
        let mut rig = rig(Duration::from_secs(30));
        let mut a = rig.hello();
        rig.feed(&data(&mut a, b"a0"));
        let mut b = rig.hello();
        let sid = rig.sessions.candidate_sid(&rig.mobile()).unwrap();
        due_now(&rig);
        rig.feed(&data(&mut b, b"b0"));
        assert_eq!(rig.count(), 1, "confirmed after its deadline");
        assert!(rig.accepted(0).is_open());
        wait_until("two closes", || rig.sent(&sid, Kind::Data).len() == 2);
        let _c = rig.hello();
        assert_eq!(rig.sent(&sid, Kind::Data).len(), 2);
    }

    #[test]
    fn removal_while_a_candidate_expires_leaves_nothing_and_sends_nothing() {
        let mut rig = rig(Duration::from_secs(30));
        let mut a = rig.hello();
        rig.feed(&data(&mut a, b"a0"));
        let mut b = rig.hello();
        let sid = rig.sessions.candidate_sid(&rig.mobile()).unwrap();
        // Revoked (the newest head no longer lists it) as the candidate expires: the worker
        // moves it, finds the peer unauthorized, sends nothing.
        let m = rig.mobile();
        let next = rig.ring.next(|d| {
            d.remove(&m);
        });
        lk(&rig.sessions.inner.st).swept = Some(next.clone());
        due_now(&rig);
        rig.sessions.inner.expiry.notify_all();
        wait_until("expired", has_expired_or_gone(&rig));
        // The sweep drops the entry, under its lock.
        rig.sessions.sweep(&next);
        assert!(!lk(&rig.sessions.inner.st).live.contains_key(&m));
        rig.feed(&data(&mut b, b"b0"));
        // Barrier: authorized again (a later head), a new answer arrives after anything
        // sent before it.
        lk(&rig.sessions.inner.st).swept = None;
        let _c = rig.hello();
        assert!(
            rig.sent(&sid, Kind::Data).is_empty(),
            "a close after the removal"
        );
    }

    fn has_expired_or_gone(rig: &Rig) -> impl Fn() -> bool + '_ {
        move || {
            lk(&rig.sessions.inner.st)
                .live
                .get(&rig.mobile())
                .is_none_or(|s| s.candidate.is_none())
        }
    }

    #[test]
    fn an_expired_entry_goes_after_its_grace_period() {
        let mut rig = rig(Duration::from_millis(200));
        let mut a = rig.hello();
        rig.feed(&data(&mut a, b"a0"));
        let _b = rig.hello();
        wait_until("expired", || has_expired(&rig));
        wait_until("its keys dropped", || !has_expired(&rig));
        assert_eq!(slot(&rig), (true, false));
    }

    fn workers(rig: &Rig) -> usize {
        rig.sessions
            .inner
            .workers_started
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    #[test]
    fn one_expiry_worker_for_a_burst_and_stop_ends_it() {
        let mut rig = rig(Duration::from_secs(30));
        let mut a = rig.hello();
        rig.feed(&data(&mut a, b"a0"));
        assert_eq!(workers(&rig), 1);
        let mut sids = Vec::new();
        for _ in 0..25 {
            let (init, hs1) = rig.hs1(None);
            sids.push(init.sid());
            rig.feed(&hs1);
        }
        assert_eq!(workers(&rig), 1, "a worker per first message");
        assert_eq!(
            rig.sessions.candidate_sid(&rig.mobile()),
            sids.last().copied()
        );
        assert_eq!(slot(&rig), (true, true));
        {
            let st = lk(&rig.sessions.inner.st);
            assert_eq!(st.live.len(), 1);
            assert!(st.worker);
        }
        // Expiry still works after the burst: the last candidate goes at its deadline.
        lk(&rig.sessions.inner.st)
            .live
            .get_mut(&rig.mobile())
            .unwrap()
            .candidate
            .as_mut()
            .unwrap()
            .until = Instant::now();
        rig.sessions.inner.expiry.notify_all();
        wait_until("the last candidate expired", || slot(&rig) == (true, false));
        rig.sessions.stop();
        wait_until("the worker ended", || !lk(&rig.sessions.inner.st).worker);
        assert_eq!(workers(&rig), 1);
    }

    #[test]
    fn a_promoted_session_is_never_expired_by_its_old_deadline() {
        let (rig, _a, mut b) = overlap(Duration::from_millis(200));
        rig.feed(&data(&mut b, b"b0"));
        assert_eq!(rig.count(), 2);
        std::thread::sleep(Duration::from_millis(400));
        assert!(rig.accepted(1).is_open());
        assert_eq!(slot(&rig), (true, false));
    }

    #[test]
    fn a_stop_between_confirmation_and_the_acceptor_admits_nothing() {
        for stop in [true, false] {
            let (rig, _a, mut b) = overlap(Duration::from_secs(5));
            *lk(&rig.sessions.inner.before_accept) = Some(Box::new(move |inner: &Inner| {
                if stop {
                    lk(&inner.st).detached = true;
                }
                inner.kill_all("drained");
            }));
            rig.feed(&data(&mut b, b"b0"));
            assert_eq!(rig.count(), 1, "the Acceptor ran for a drained session");
            assert_eq!(slot(&rig), (false, false));
            assert!(rig.accepted(0).is_killed());
        }
    }

    #[test]
    fn a_first_message_reusing_a_live_session_id_is_ignored() {
        let mut rig = rig(Duration::from_secs(5));
        let (mut a, _) = rig.open();
        rig.feed(&data(&mut a, b"a0"));
        let a_sid = rig.accepted(0).sid();
        let (_, hs1) = rig.hs1(Some(a_sid));
        rig.feed(&hs1);
        assert_eq!(slot(&rig), (true, false), "a candidate under the live id");
        // The old session's DATA still reaches it.
        rig.feed(&data(&mut a, b"a1"));
        assert_eq!(queued(&rig.accepted(0)), vec![v(b"a0"), v(b"a1")]);
        // And a candidate's id is not reused either.
        let (b_init, hs1) = rig.hs1(None);
        rig.feed(&hs1);
        let (_, again) = rig.hs1(Some(b_init.sid()));
        rig.feed(&again);
        assert_eq!(
            rig.sessions.candidate_sid(&rig.mobile()),
            Some(b_init.sid())
        );
        let _c = rig.hello();
        assert_eq!(
            rig.sent(&a_sid, Kind::Hs2).len(),
            1,
            "the reused id got no answer"
        );
        assert_eq!(rig.sent(&b_init.sid(), Kind::Hs2).len(), 1);
    }

    /// E8: a Daemon's pair never holds one session id in both managers. A first message
    /// under an id the outbound side holds with that peer gets no answer; DATA under an id
    /// the inbound side holds goes to it alone.
    #[test]
    fn a_pair_owns_each_session_id_in_one_direction() {
        let relay = TestRelay::start();
        let ring = TestRing::new(&relay.url());
        let accepted: Arc<Mutex<Vec<SessionStream>>> = Arc::default();
        let acc = accepted.clone();
        let pair = SessionPair::new(
            SessionsConfig::new(ring.daemon.clone()),
            Arc::new(move |inc: Incoming| acc.lock().unwrap().push(inc.stream)),
            SessionsConfig::new(ring.daemon.clone()),
        );
        let connector = Arc::new(
            Connector::start(
                ConnectorConfig::new(contract::config(
                    &relay.target(),
                    &ring.chain,
                    ring.daemon.clone(),
                )),
                Arc::new(Quiet),
            )
            .unwrap(),
        );
        pair.attach(&connector);
        wait_until("routing", || connector.routing());
        let (_mobile, answers) =
            contract::connect(&relay.target(), &ring.chain, ring.mobile.clone());
        let mkey = ring.mobile.sign_key();
        let rid = ring.ring_id();
        let head = ring.chain.head();
        let (daemon_m, mobile_m) = (
            head.member(&ring.daemon.sign_key()).unwrap().clone(),
            head.member(&mkey).unwrap().clone(),
        );
        // The outbound side has an open to the Mobile in flight under `x` (as a Daemon's
        // never would: only to test the fence).
        let ts = contract::now_ms();
        let (init, _) =
            Initiator::start_version(&ring.daemon, &rid, &mobile_m, ts, Version::V1).unwrap();
        let x = init.sid();
        lk(&pair.outbound.inner.st).pending.insert(
            mkey,
            Pending {
                init,
                member: mobile_m,
                until: Instant::now() + Duration::from_secs(60),
                done: None,
            },
        );
        let sent = |sid: &Sid| {
            answers
                .envelopes()
                .into_iter()
                .filter(|(_, p)| {
                    Header::parse(p).is_ok_and(|(h, _)| h.kind == Kind::Hs2 && h.sid == *sid)
                })
                .count()
        };
        // The Mobile's first message under `x`: no answer, no candidate.
        let (_, hs1) =
            Initiator::start_with(&ring.mobile, &rid, &daemon_m, ts + 1, x, None, None).unwrap();
        pair.envelope(mkey, &hs1);
        assert_eq!(pair.inbound.candidate_sid(&mkey), None);
        // Under a fresh id: answered and, on its first DATA, handed to the Acceptor.
        let (mut init, hs1) =
            Initiator::start_version(&ring.mobile, &rid, &daemon_m, ts + 2, Version::V1).unwrap();
        let y = init.sid();
        pair.envelope(mkey, &hs1);
        wait_until("the answer", || sent(&y) == 1);
        assert_eq!(sent(&x), 0, "an answer under the outbound side's id");
        let answer = answers
            .envelopes()
            .into_iter()
            .map(|(_, p)| p)
            .find(|p| Header::parse(p).is_ok_and(|(h, _)| h.sid == y))
            .unwrap();
        let (mut sealer, _) = init.finish(&answer).unwrap().split();
        pair.envelope(mkey, &sealer.seal(inner::STREAM, b"d0").unwrap());
        assert_eq!(accepted.lock().unwrap().len(), 1);
        assert_eq!(queued(&accepted.lock().unwrap()[0]), vec![v(b"d0")]);
        // The outbound side never saw it: its open is as it was.
        let st = lk(&pair.outbound.inner.st);
        assert!(st.live.is_empty());
        assert!(st.pending.get(&mkey).is_some_and(|p| p.done.is_none()));
        drop(st);
        // An answer (HS2) goes to the outbound side only: the inbound side has no pending
        // open, and would never take it.
        assert!(lk(&pair.inbound.inner.st).pending.is_empty());
    }

    /// A pair whose inbound side answers into `accepted`, attached to its own Connector on
    /// `relay`, and a Mobile client whose received envelopes are `answers`.
    fn mobile_and_pair(
        relay: &TestRelay,
        ring: &TestRing,
    ) -> (SessionPair, Arc<Connector>, Arc<Recorder>, RingClient) {
        let pair = SessionPair::new(
            SessionsConfig::new(ring.daemon.clone()),
            Arc::new(|_inc: Incoming| {}),
            SessionsConfig::new(ring.daemon.clone()),
        );
        let connector = Arc::new(
            Connector::start(
                ConnectorConfig::new(contract::config(
                    &relay.target(),
                    &ring.chain,
                    ring.daemon.clone(),
                )),
                Arc::new(Quiet),
            )
            .unwrap(),
        );
        pair.attach(&connector);
        wait_until("routing", || connector.routing());
        let (mobile, answers) =
            contract::connect(&relay.target(), &ring.chain, ring.mobile.clone());
        (pair, connector, answers, mobile)
    }

    /// P7: the inbound side's check that the outbound side does not hold `(peer, sid)` and
    /// its record of the candidate are one step: an outbound reservation of the same id
    /// that races into the gap waits, sees the candidate and draws again.
    #[test]
    fn a_forced_sid_collision_is_reserved_by_one_side_only() {
        let relay = TestRelay::start();
        let ring = TestRing::new(&relay.url());
        let (pair, _c, _answers, _mobile) = mobile_and_pair(&relay, &ring);
        let mkey = ring.mobile.sign_key();
        let rid = ring.ring_id();
        let head = ring.chain.head();
        let (daemon_m, mobile_m) = (
            head.member(&ring.daemon.sign_key()).unwrap().clone(),
            head.member(&mkey).unwrap().clone(),
        );
        let ts = contract::now_ms();
        let (init, hs1) =
            Initiator::start_version(&ring.mobile, &rid, &daemon_m, ts, Version::V1).unwrap();
        let x = init.sid();
        // The outbound side's open under the same id, started in the gap.
        let (out_init, _) =
            Initiator::start_with(&ring.daemon, &rid, &mobile_m, ts, x, None, None).unwrap();
        let out_init = Mutex::new(Some(out_init));
        let racer: Arc<Mutex<Option<std::thread::JoinHandle<bool>>>> = Arc::default();
        let (outbound, r) = (pair.outbound.inner.clone(), racer.clone());
        *lk(&pair.inbound.inner.after_sibling_check) = Some(Box::new(move |_| {
            let Some(init) = lk(&out_init).take() else {
                return;
            };
            let outbound = outbound.clone();
            let member = mobile_m.clone();
            *lk(&r) = Some(std::thread::spawn(move || {
                outbound
                    .reserve(
                        &mkey,
                        Pending {
                            init,
                            member,
                            until: Instant::now() + Duration::from_secs(60),
                            done: None,
                        },
                        || (),
                    )
                    .taken()
            }));
            // Give the racer every chance to record first.
            std::thread::sleep(Duration::from_millis(300));
        }));
        pair.envelope(mkey, &hs1);
        let reserved = lk(&racer).take().unwrap().join().unwrap();
        let inbound_has = pair.inbound.candidate_sid(&mkey) == Some(x);
        let outbound_has = lk(&pair.outbound.inner.st)
            .pending
            .get(&mkey)
            .is_some_and(|p| p.init.sid() == x);
        assert!(inbound_has, "the inbound side recorded its candidate");
        assert!(
            !reserved && !outbound_has,
            "both sides hold one session id with one peer"
        );
        drop(init);
    }

    /// Final review (sessions): `stop()` between an open's timestamp and its reservation
    /// marks the manager detached; the reservation sees it under the state lock and neither
    /// records the open nor sends its first message.
    #[test]
    fn a_stop_before_the_reservation_sends_nothing() {
        let relay = TestRelay::start();
        let ring = TestRing::new(&relay.url());
        let (pair, _c, _answers, _mobile) = mobile_and_pair(&relay, &ring);
        let mkey = ring.mobile.sign_key();
        let rid = ring.ring_id();
        let mobile_m = ring.chain.head().member(&mkey).unwrap().clone();
        let (init, _) = Initiator::start_version(
            &ring.daemon,
            &rid,
            &mobile_m,
            contract::now_ms(),
            Version::V1,
        )
        .unwrap();
        // The stop lands after the sibling check, before the state lock is taken.
        *lk(&pair.outbound.inner.after_sibling_check) = Some(Box::new(|inner: &Inner| {
            lk(&inner.st).detached = true;
        }));
        let sent = std::sync::atomic::AtomicBool::new(false);
        let r = pair.outbound.inner.reserve(
            &mkey,
            Pending {
                init,
                member: mobile_m,
                until: Instant::now() + Duration::from_secs(60),
                done: None,
            },
            || sent.store(true, std::sync::atomic::Ordering::SeqCst),
        );
        assert!(matches!(r, Reserved::Detached));
        assert!(
            !sent.load(std::sync::atomic::Ordering::SeqCst),
            "nothing sent"
        );
        assert!(lk(&pair.outbound.inner.st).pending.is_empty());
    }

    /// P8: a member's first messages are answered at most HELLO_BUDGET times per window;
    /// the rest get no answer and replace nothing.
    #[test]
    fn repeated_first_messages_are_bounded_per_peer() {
        let relay = TestRelay::start();
        let ring = TestRing::new(&relay.url());
        let (pair, _c, answers, _mobile) = mobile_and_pair(&relay, &ring);
        let mkey = ring.mobile.sign_key();
        let rid = ring.ring_id();
        let daemon_m = ring
            .chain
            .head()
            .member(&ring.daemon.sign_key())
            .unwrap()
            .clone();
        let hs2 = || {
            answers
                .envelopes()
                .into_iter()
                .filter(|(_, p)| Header::parse(p).is_ok_and(|(h, _)| h.kind == Kind::Hs2))
                .count()
        };
        let ts = contract::now_ms();
        let mut last = None;
        for i in 0..HELLO_BUDGET as u64 + 5 {
            let (init, hs1) =
                Initiator::start_version(&ring.mobile, &rid, &daemon_m, ts + i, Version::V1)
                    .unwrap();
            pair.envelope(mkey, &hs1);
            if i < HELLO_BUDGET as u64 {
                last = Some(init.sid());
            }
        }
        wait_until("the answers", || hs2() >= HELLO_BUDGET);
        // `envelope` sends its answers before it returns: give any extra one time to land.
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(hs2(), HELLO_BUDGET);
        assert_eq!(pair.inbound.candidate_sid(&mkey), last);
    }

    /// A device on the Relay with its Sessions fed by its own Connector; `echo`: a responder
    /// that echoes what each accepted stream reads.
    fn device(
        relay: &TestRelay,
        ring: &TestRing,
        keys: &Arc<DeviceKeys>,
        echo: bool,
    ) -> (Sessions, Arc<Connector>) {
        let accept: Option<Acceptor> = echo.then(|| {
            Arc::new(|inc: Incoming| {
                let mut s = inc.stream;
                std::thread::spawn(move || {
                    use std::io::Write;
                    let mut buf = [0u8; 1024];
                    while let Ok(n @ 1..) = s.read(&mut buf) {
                        if s.write_all(&buf[..n]).is_err() {
                            return;
                        }
                    }
                });
            }) as Acceptor
        });
        let sessions = Sessions::new(SessionsConfig::new(keys.clone()), accept);
        let connector = Arc::new(
            Connector::start(
                ConnectorConfig::new(contract::config(&relay.target(), &ring.chain, keys.clone())),
                Arc::new(SessionEvents {
                    sessions: sessions.clone(),
                    next: None,
                }),
            )
            .unwrap(),
        );
        sessions.attach(&connector);
        wait_until("routing", || connector.routing());
        (sessions, connector)
    }

    /// Whether `s` echoes `data` within `within` (false, not a hang, if it never does).
    fn echoes(s: &SessionStream, data: &'static [u8], within: Duration) -> bool {
        let mut s = s.try_clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            use std::io::Write;
            let mut got = vec![0u8; data.len()];
            let ok = s.write_all(data).is_ok() && s.read_exact(&mut got).is_ok() && got == data;
            let _ = tx.send(ok);
        });
        rx.recv_timeout(within).unwrap_or(false)
    }

    /// xshell #180: two opens of the same peer at once, `y` begun first, then `x`, and `x`
    /// let on first. Before the fix `y` had its (older) timestamp at `Begun`, `x` was
    /// pending at `Queued` without having sent; then `y` replaced it and sent, and `x` sent
    /// its newer HS1 after all. The responder replaced `y`'s candidate with `x`'s, which
    /// the initiator dropped, while `y` returned its session: reads on it waited forever
    /// (nothing kills it on either side). Whatever each open returns, every stream the
    /// initiator holds open must work.
    #[test]
    fn concurrent_opens_never_leave_the_kept_session_unanswered() {
        use std::sync::mpsc;
        let relay = TestRelay::start();
        let ring = TestRing::new(&relay.url());
        let (_daemon, _dc) = device(&relay, &ring, &ring.daemon, true);
        let (mobile, _mc) = device(&relay, &ring, &ring.mobile, false);
        let dkey = ring.daemon.sign_key();

        // Each opener thread reports every step it reaches and waits for the test's go.
        let (arrived_tx, arrived) = mpsc::channel::<(String, OpenStep)>();
        let mut gates = HashMap::new();
        let mut go = HashMap::new();
        for name in ["open-x", "open-y"] {
            let (tx, rx) = mpsc::channel::<()>();
            gates.insert(name.to_string(), Mutex::new(rx));
            go.insert(name, tx);
        }
        let arrived_tx = Mutex::new(arrived_tx);
        *lk(&mobile.inner.open_step) = Some(Arc::new(move |step| {
            let name = std::thread::current().name().unwrap_or("").to_string();
            let Some(gate) = gates.get(&name) else {
                return;
            };
            lk(&arrived_tx).send((name, step)).unwrap();
            lk(gate)
                .recv_timeout(WAIT)
                .expect("the test lets the open go on");
        }));
        let spawn = |name: &str| {
            let sessions = mobile.clone();
            std::thread::Builder::new()
                .name(name.into())
                .spawn(move || sessions.open(&dkey))
                .unwrap()
        };
        let expect = |name: &str, step: OpenStep| {
            assert_eq!(
                arrived.recv_timeout(WAIT).expect("an open reached a step"),
                (name.to_string(), step)
            );
        };

        let y = spawn("open-y");
        expect("open-y", OpenStep::Begun);
        let x = spawn("open-x");
        expect("open-x", OpenStep::Begun);
        go["open-x"].send(()).unwrap();
        expect("open-x", OpenStep::Queued);
        go["open-y"].send(()).unwrap();
        expect("open-y", OpenStep::Queued);
        go["open-y"].send(()).unwrap();
        let y = y.join().unwrap();
        go["open-x"].send(()).unwrap();
        let x = x.join().unwrap();
        *lk(&mobile.inner.open_step) = None;

        let open: Vec<SessionStream> = [x, y]
            .into_iter()
            .filter_map(Result::ok)
            .filter(SessionStream::is_open)
            .collect();
        assert_eq!(open.len(), 1, "the initiator keeps one session");
        assert!(
            echoes(&open[0], b"kept", Duration::from_secs(3)),
            "the session the initiator kept is dead on the responder"
        );
    }
}
