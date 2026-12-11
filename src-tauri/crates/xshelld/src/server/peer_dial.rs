//! This Host's links to other Hosts' Daemons (ADR-0023 "Daemons meet as Peers"): H opens a
//! Relay session to G's Daemon on the outbound side of its session pair and speaks the
//! protocol over it as a Peer client (`hostlink::Link::establish_bare`, hello with
//! `agent.peer` only). G gives that session the role Peer.
//!
//! - One link per Host, shared by every request to it (correlated by `id`). Dialing is
//!   single-flight: callers that come while a dial runs wait for it and share its outcome.
//! - A Host the Relay reports offline is answered `host_offline` without dialing. A failed
//!   dial is remembered for `peer_dial_backoff` (5 s): calls in that time get its error.
//! - A link with nothing in flight for `peer_idle_initiator` is closed; a dropped link's
//!   session is closed before the next dial (else the session layer answers
//!   `ALREADY_OPEN`).
//! - A Host that is no longer an effective Daemon member loses its link at once
//!   ([`Peers::on_membership`]); its sessions in both directions are swept by the pair.
//!
//! Errors: the Host is not an effective Daemon member → `unknown_host`; G refuses the
//! handshake `forbidden`, closes the session `forbidden` at once (a build before Peers), or
//! its hello lacks `agent.peer` → `host_needs_update`; offline, no answer, link lost →
//! `host_offline`; everything G answers is passed on as G's `<code>: <message>`.

use super::registry::Daemon;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_hostlink::link::{Link, LinkEvents, LinkIo, LinkLimits};
use xshell_hostlink::{HostError, HostErrorCode};
use xshell_protocol::agent_control::{AgentError, ErrorCode};
use xshell_protocol::msg::{ClientMsg, TerminalInfo};
use xshell_protocol::peer::PEER_INFLIGHT_MAX;
use xshell_protocol::ring::relay::sessions::{
    SessionError, SessionPair, SessionStream, ALREADY_OPEN, DAEMON_OPENS_DAEMONS,
};
use xshell_protocol::ring::relay::wire::MemberPresence;
use xshell_protocol::ring::relay::Connector;
use xshell_protocol::ring::{Role as RingRole, RosterChain, SignKey};

/// How a refusal a Peer's G sends reads: an older G's bridge closes the session with it.
const FORBIDDEN: &str = "forbidden";

fn err(code: ErrorCode, m: impl Into<String>) -> AgentError {
    AgentError::new(code, m)
}

fn needs_update(name: &str) -> AgentError {
    err(
        ErrorCode::HostNeedsUpdate,
        format!("{name} needs an update"),
    )
}

/// One Host's link: the protocol connection over the session this Host opened.
struct PeerLink {
    link: Arc<Link>,
    stream: SessionStream,
    name: String,
    /// Requests using it; reserved under the links' lock, so the reaper never retires a
    /// link a caller just took (review of B1, finding 5).
    busy: AtomicUsize,
    used: Mutex<Instant>,
    /// Requests in a row that were sent and got no answer.
    misses: AtomicUsize,
}

/// Unanswered requests in a row after which a link is retired and its Host backed off.
const MISSES_MAX: usize = 3;

impl PeerLink {
    /// The guard of a use reserved by [`Peers::link`].
    fn busy(&self) -> Busy<'_> {
        Busy(self)
    }

    fn answered(&self) {
        self.misses.store(0, Ordering::SeqCst);
    }

    /// One more sent request without an answer; how many in a row.
    fn unanswered(&self) -> usize {
        self.misses.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn alive(&self) -> bool {
        !self.link.is_closed() && self.stream.is_open()
    }

    fn touch(&self) {
        *self.used.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    fn idle_for(&self) -> Duration {
        self.used
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed()
    }

    /// Ends the link and its session (in order: G is told inside the encryption).
    fn close(&self, why: &str) {
        self.stream.close(why);
        self.link.close();
    }
}

enum Slot {
    Dialing,
    Up(Arc<PeerLink>),
    /// Being torn down: kept until its session is closed, so no dial meets `ALREADY_OPEN`.
    Closing,
}

#[derive(Default)]
struct St {
    links: HashMap<SignKey, Slot>,
    /// The last failed dial per Host, answered for `peer_dial_backoff`.
    down: HashMap<SignKey, (Instant, AgentError)>,
    /// The highest head-hook epoch seen; a lower one is stale.
    epoch: u64,
    stopped: bool,
    reaper: bool,
}

#[derive(Default)]
struct Inner {
    st: Mutex<St>,
    cv: Condvar,
    dials: AtomicU64,
    /// Memberships set aside so far (tests).
    asides: AtomicU64,
}

impl Inner {
    fn lock(&self) -> std::sync::MutexGuard<'_, St> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// This Host's Peer links, one per Host.
#[derive(Default)]
pub(crate) struct Peers {
    daemon: OnceLock<Weak<Daemon>>,
    inner: Arc<Inner>,
}

/// The link's events: a Peer link carries only answers; nothing else is expected.
struct Quiet;

impl LinkEvents for Quiet {
    fn output(&self, _terminal: Uuid, _data: &[u8]) {}
    fn terminals(&self, _list: Vec<TerminalInfo>) {}
    fn term_exit(&self, _terminal: Uuid, _code: i32) {}
    fn closed(&self, _why: String) {}
}

/// Counts a request on a link while it runs.
struct Busy<'a>(&'a PeerLink);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.busy.fetch_sub(1, Ordering::SeqCst);
        self.0.touch();
    }
}

/// An effective Daemon member of the Ring as this Host sees it: its sign key, Roster name
/// and whether the Relay reports it online.
#[derive(Debug, Clone)]
#[allow(dead_code)] // `name`: for the Ring-wide listings of Part B2.
pub(crate) struct PeerHost {
    pub key: SignKey,
    pub name: String,
    pub online: bool,
}

impl Peers {
    /// The Daemon the links are of; set once it exists.
    pub fn bind(&self, d: Weak<Daemon>) {
        let _ = self.daemon.set(d);
    }

    fn daemon(&self) -> Result<Arc<Daemon>, AgentError> {
        self.daemon
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(|| err(ErrorCode::ShuttingDown, "xshelld is exiting"))
    }

    /// Sends `msg` (`peer.op`, `peer.forget` or `peer.links`) to the Daemon of Host `host`
    /// over this Host's link to it, dialing first when there is none, and waits up to
    /// `timeout` (dial included) for G's answer. `cancel` gives up at once (the answer, if
    /// it comes, is dropped; G is not told). Never blocks on another Host's link.
    pub fn call(
        &self,
        host: &SignKey,
        msg: ClientMsg,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<Value, AgentError> {
        let t0 = Instant::now();
        let what = match &msg {
            ClientMsg::PeerOp { op, .. } => format!("peer.op {}", op.name()),
            m => super::role::msg_name(m).to_string(),
        };
        let r = self.call_inner(host, msg, timeout, cancel);
        crate::log!(
            "INFO",
            "agent-op via=peer host={} {what} outcome={} ms={}",
            super::peer_serve::key8(host),
            match &r {
                Ok(_) => "ok",
                Err(e) => e.code.as_str(),
            },
            t0.elapsed().as_millis()
        );
        r
    }

    fn call_inner(
        &self,
        host: &SignKey,
        msg: ClientMsg,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<Value, AgentError> {
        let d = self.daemon()?;
        let deadline = Instant::now() + timeout;
        let changes = changes(&msg);
        let cancelled = || err(ErrorCode::Failed, "cancelled");
        if cancel.load(Ordering::SeqCst) {
            return Err(cancelled());
        }
        let pl = self.link(&d, host, deadline, cancel)?;
        let _busy = pl.busy();
        // Nothing is sent for a caller that gave up or ran out of time meanwhile
        // (review of B1, finding 3).
        if cancel.load(Ordering::SeqCst) {
            return Err(cancelled());
        }
        let late = || {
            err(
                ErrorCode::HostOffline,
                format!("{} did not answer in time", pl.name),
            )
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(late());
        }
        let (tx, rx) = mpsc::channel();
        let written = Arc::new(AtomicBool::new(false));
        let id = pl
            .link
            .request_marked(
                msg,
                left,
                Box::new(move |r| {
                    let _ = tx.send(r);
                }),
                Some(written.clone()),
            )
            .map_err(|e| host_error(&pl.name, e))?;
        // Once the request went out, a change that is not answered may have been done.
        let uncertain = |e: AgentError| -> AgentError {
            if changes && written.load(Ordering::SeqCst) {
                err(
                    ErrorCode::Indeterminate,
                    format!(
                        "{} did not answer, so it is not known whether it was done: read its state again ({})",
                        pl.name, e.message
                    ),
                )
            } else {
                e
            }
        };
        let r = loop {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(r) => break r,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if cancel.load(Ordering::SeqCst) {
                        // Decided under the lock the writer marks write-start with
                        // (review of B2, finding 4): unsent → taken back, a definite
                        // `cancelled`; started → it may have been done.
                        return match pl.link.withdraw(id) {
                            xshell_hostlink::link::Withdrawn::Unsent => Err(cancelled()),
                            _ => Err(uncertain(cancelled())),
                        };
                    }
                    // The link's own deadline answers first; this is a backstop.
                    if Instant::now() > deadline + Duration::from_secs(5) {
                        break Err(HostError::new(HostErrorCode::Timeout, "no answer"));
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    break Err(HostError::offline("connection lost"))
                }
            }
        };
        match r {
            Ok(v) => {
                pl.answered();
                Ok(v)
            }
            Err(e) if e.code == HostErrorCode::Remote => {
                pl.answered();
                Err(host_error(&pl.name, e))
            }
            Err(e) => {
                if e.code == HostErrorCode::Timeout
                    && written.load(Ordering::SeqCst)
                    && pl.unanswered() >= MISSES_MAX
                {
                    self.retire(host, &pl);
                }
                Err(uncertain(host_error(&pl.name, e)))
            }
        }
    }

    /// The effective Daemon members of the Ring other than this Host, with their presence.
    /// Empty while no Connector runs.
    pub fn hosts(&self) -> Vec<PeerHost> {
        let Ok(d) = self.daemon() else {
            return vec![];
        };
        let Some((connector, _, chain)) = d.ring.peer_link() else {
            return vec![];
        };
        let me = d.ring.sign_key_if_any();
        let statuses = connector.members().unwrap_or_default();
        chain
            .head()
            .roster()
            .members
            .iter()
            .filter(|m| m.role == RingRole::Daemon)
            .filter(|m| Some(m.sign_key.to_b64()) != me)
            .filter(|m| {
                chain
                    .authorized_member(&m.sign_key)
                    .is_some_and(|a| a.role == RingRole::Daemon)
            })
            .map(|m| PeerHost {
                key: m.sign_key,
                name: m.name.clone(),
                online: statuses.iter().any(|s| {
                    s.member.sign_key == m.sign_key
                        && matches!(s.presence, MemberPresence::Online { .. })
                }),
            })
            .collect()
    }

    /// The link to `host`: the live one, the one being dialed (waited for), or a new one.
    fn link(
        &self,
        d: &Arc<Daemon>,
        host: &SignKey,
        deadline: Instant,
        cancel: &AtomicBool,
    ) -> Result<Arc<PeerLink>, AgentError> {
        let Some((connector, pair, chain)) = d.ring.peer_link() else {
            return Err(if d.ring.trusted_chain().is_none() {
                err(ErrorCode::UnknownHost, "this Host is in no Ring")
            } else {
                err(
                    ErrorCode::HostOffline,
                    "this Host is not connected to the Relay; try again",
                )
            });
        };
        if d.ring.sign_key_if_any() == Some(host.to_b64()) {
            return Err(err(ErrorCode::BadRequest, "that is this Host"));
        }
        let name = match chain.authorized_member(host) {
            Some(m) if m.role == RingRole::Daemon => m.name.clone(),
            _ => {
                return Err(err(
                    ErrorCode::UnknownHost,
                    format!(
                        "{} is not a Host of this Ring",
                        super::peer_serve::key8(host)
                    ),
                ))
            }
        };
        let mut checked_presence = false;
        loop {
            {
                let mut st = self.inner.lock();
                if st.stopped {
                    return Err(err(ErrorCode::ShuttingDown, "xshelld is exiting"));
                }
                match st.links.get(host) {
                    Some(Slot::Up(l)) if l.alive() => {
                        l.busy.fetch_add(1, Ordering::SeqCst);
                        l.touch();
                        return Ok(l.clone());
                    }
                    Some(Slot::Up(_)) => {
                        if let Some(Slot::Up(l)) = st.links.insert(*host, Slot::Closing) {
                            drop(st);
                            l.close("gone");
                            self.inner.lock().links.remove(host);
                            self.inner.cv.notify_all();
                        }
                        continue;
                    }
                    Some(Slot::Dialing | Slot::Closing) => {
                        // Share the dial that runs.
                        if cancel.load(Ordering::SeqCst) {
                            return Err(err(ErrorCode::Failed, "cancelled"));
                        }
                        if Instant::now() >= deadline {
                            return Err(err(
                                ErrorCode::HostOffline,
                                format!("{name} did not answer in time"),
                            ));
                        }
                        let _ = self
                            .inner
                            .cv
                            .wait_timeout(st, Duration::from_millis(50))
                            .unwrap_or_else(|e| e.into_inner());
                        continue;
                    }
                    None => {}
                }
                if checked_presence {
                    if let Some((at, e)) = st.down.get(host) {
                        if at.elapsed() < d.cfg.peer_dial_backoff {
                            return Err(e.clone());
                        }
                    }
                    st.links.insert(*host, Slot::Dialing);
                    break;
                }
            }
            // Never dial a Host the Relay says is offline (outside the lock: the
            // Connector's own lock is taken).
            presence(&connector, host, &name)?;
            checked_presence = true;
        }
        self.inner.dials.fetch_add(1, Ordering::SeqCst);
        let r = dial(d, &pair, host, &name, deadline, cancel);
        let mut st = self.inner.lock();
        let out = match r {
            Ok(l) if !st.stopped => {
                l.busy.fetch_add(1, Ordering::SeqCst);
                st.links.insert(*host, Slot::Up(l.clone()));
                st.down.remove(host);
                let start_reaper = !st.reaper;
                st.reaper = true;
                drop(st);
                if start_reaper {
                    self.start_reaper(d.cfg.peer_idle_initiator);
                }
                Ok(l)
            }
            Ok(l) => {
                st.links.remove(host);
                drop(st);
                l.close("xshelld is exiting");
                Err(err(ErrorCode::ShuttingDown, "xshelld is exiting"))
            }
            Err(e) => {
                st.links.remove(host);
                if matches!(e.code, ErrorCode::HostOffline | ErrorCode::HostNeedsUpdate) {
                    st.down.insert(*host, (Instant::now(), e.clone()));
                }
                drop(st);
                crate::log!(
                    "INFO",
                    "peer: cannot reach {name} ({}): {}",
                    super::peer_serve::key8(host),
                    e.wire()
                );
                Err(e)
            }
        };
        self.inner.cv.notify_all();
        out
    }

    fn start_reaper(&self, idle: Duration) {
        let inner = Arc::downgrade(&self.inner);
        let tick = (idle / 4).clamp(Duration::from_millis(20), Duration::from_secs(1));
        let _ = std::thread::Builder::new()
            .name("peer-reaper".into())
            .spawn(move || loop {
                std::thread::sleep(tick);
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                let gone: Vec<(SignKey, Arc<PeerLink>, &str)> = {
                    let mut st = inner.lock();
                    if st.stopped {
                        return;
                    }
                    let mut gone = Vec::new();
                    for (k, slot) in st.links.iter_mut() {
                        let why = match slot {
                            Slot::Up(l) if !l.alive() => "gone",
                            Slot::Up(l)
                                if l.busy.load(Ordering::SeqCst) == 0 && l.idle_for() >= idle =>
                            {
                                "idle"
                            }
                            _ => continue,
                        };
                        if let Slot::Up(l) = std::mem::replace(slot, Slot::Closing) {
                            gone.push((*k, l, why));
                        }
                    }
                    gone
                };
                for (k, l, why) in gone {
                    if why == "idle" {
                        crate::log!("INFO", "peer: link to {} idle; closing", l.name);
                    }
                    l.close(why);
                    let mut st = inner.lock();
                    if matches!(st.links.get(&k), Some(Slot::Closing)) {
                        st.links.remove(&k);
                    }
                    drop(st);
                    inner.cv.notify_all();
                }
            });
    }

    /// Drops the link to `host` (its session closed) and forgets a failed dial.
    pub fn drop_host(&self, host: &SignKey) {
        let l = {
            let mut st = self.inner.lock();
            st.down.remove(host);
            // A dial in flight is failed by the pair's sweep (`NotMember`).
            if matches!(st.links.get(host), Some(Slot::Up(_))) {
                match st.links.insert(*host, Slot::Closing) {
                    Some(Slot::Up(l)) => Some(l),
                    _ => None,
                }
            } else {
                None
            }
        };
        if let Some(l) = l {
            l.close("removed from the ring");
            let mut st = self.inner.lock();
            if matches!(st.links.get(host), Some(Slot::Closing)) {
                st.links.remove(host);
            }
        }
        self.inner.cv.notify_all();
    }

    /// Retires the link to `host` that kept sending requests nobody answered, and backs the
    /// Host off for `peer_dial_backoff` (review of B1, finding 5).
    fn retire(&self, host: &SignKey, pl: &Arc<PeerLink>) {
        let mine = {
            let mut st = self.inner.lock();
            let mine = matches!(st.links.get(host), Some(Slot::Up(l)) if Arc::ptr_eq(l, pl));
            if mine {
                st.links.insert(*host, Slot::Closing);
                st.down.insert(
                    *host,
                    (
                        Instant::now(),
                        err(
                            ErrorCode::HostOffline,
                            format!("{} does not answer", pl.name),
                        ),
                    ),
                );
            }
            mine
        };
        if mine {
            crate::log!(
                "INFO",
                "peer: {} left {MISSES_MAX} requests in a row unanswered; link closed",
                pl.name
            );
            pl.close("no answers");
            let mut st = self.inner.lock();
            if matches!(st.links.get(host), Some(Slot::Closing)) {
                st.links.remove(host);
            }
        }
        self.inner.cv.notify_all();
    }

    /// Membership changed (`epoch` from the head hook; `None`: the Connector's effective
    /// chain after a roster callback). Links to Hosts `chain` no longer authorizes as
    /// Daemons are dropped; then the rights engine is told.
    pub fn on_membership(&self, epoch: Option<u64>, chain: &RosterChain) {
        let removed: Vec<SignKey> = {
            let mut st = self.inner.lock();
            if let Some(e) = epoch {
                if e < st.epoch {
                    return;
                }
                st.epoch = e;
            }
            let gone = |k: &SignKey| {
                chain
                    .authorized_member(k)
                    .is_none_or(|m| m.role != RingRole::Daemon)
            };
            st.down.retain(|k, _| !gone(k));
            st.links.keys().filter(|k| gone(k)).copied().collect()
        };
        for host in &removed {
            crate::log!(
                "INFO",
                "peer: {} is no longer a Host of this Ring; link dropped",
                super::peer_serve::key8(host)
            );
            self.drop_host(host);
        }
        if let Some(d) = self.daemon.get().and_then(Weak::upgrade) {
            super::peer_ops::on_membership(&d, epoch, chain);
        }
    }

    /// The membership was set aside (a reset, a removal, another Ring joined): every link,
    /// every remembered failure and every session served to a Peer of that Ring end now
    /// (E5; review of B1, finding 2). Dials start again for the next Ring.
    pub fn drop_all(&self) {
        self.inner.asides.fetch_add(1, Ordering::SeqCst);
        let links: Vec<Arc<PeerLink>> = {
            let mut st = self.inner.lock();
            st.down.clear();
            let ups: Vec<SignKey> = st
                .links
                .iter()
                .filter(|(_, s)| matches!(s, Slot::Up(_)))
                .map(|(k, _)| *k)
                .collect();
            ups.iter()
                .filter_map(|k| match st.links.remove(k) {
                    Some(Slot::Up(l)) => Some(l),
                    _ => None,
                })
                .collect()
        };
        self.inner.cv.notify_all();
        for l in links {
            l.link.close();
        }
        if let Some(d) = self.daemon.get().and_then(Weak::upgrade) {
            d.peer_budget.abort_all();
            d.agent_ops.waits.notify();
            super::peer_ops::on_aside(&d);
        }
    }

    /// Ends every link at once (each is cut, without waiting behind its writer or the Relay
    /// queue); no dial starts afterwards.
    pub fn stop(&self) {
        let links: Vec<Arc<PeerLink>> = {
            let mut st = self.inner.lock();
            st.stopped = true;
            st.down.clear();
            st.links
                .drain()
                .filter_map(|(_, s)| match s {
                    Slot::Up(l) => Some(l),
                    Slot::Dialing | Slot::Closing => None,
                })
                .collect()
        };
        self.inner.cv.notify_all();
        for l in links {
            // The link's cut aborts its session (`SessionStream::abort`, never blocking).
            l.link.close();
        }
    }

    /// Memberships set aside so far (tests).
    pub fn asides(&self) -> u64 {
        self.inner.asides.load(Ordering::SeqCst)
    }

    /// Dials started so far (tests).
    pub fn dials(&self) -> u64 {
        self.inner.dials.load(Ordering::SeqCst)
    }

    /// Live links (tests).
    pub fn live(&self) -> usize {
        self.inner
            .lock()
            .links
            .values()
            .filter(|s| matches!(s, Slot::Up(l) if l.alive()))
            .count()
    }
}

/// `host_offline` when the Relay reports `host` anything but online (no dial is tried).
fn presence(connector: &Connector, host: &SignKey, name: &str) -> Result<(), AgentError> {
    let Some(members) = connector.members() else {
        return Err(err(
            ErrorCode::HostOffline,
            "this Host is not connected to the Relay; try again",
        ));
    };
    let online = members
        .iter()
        .find(|s| &s.member.sign_key == host)
        .is_some_and(|s| matches!(s.presence, MemberPresence::Online { .. }));
    if online {
        Ok(())
    } else {
        Err(err(ErrorCode::HostOffline, format!("{name} is offline")))
    }
}

fn open_error(e: SessionError, name: &str) -> AgentError {
    match e {
        SessionError::NotMember => err(
            ErrorCode::UnknownHost,
            format!("{name} is not a Host of this Ring"),
        ),
        SessionError::Refused(r) if r == DAEMON_OPENS_DAEMONS => err(
            ErrorCode::UnknownHost,
            format!("{name} is not a Host of this Ring"),
        ),
        SessionError::Refused(r) if r == ALREADY_OPEN => err(
            ErrorCode::Failed,
            format!("the session to {name} is still closing; try again"),
        ),
        SessionError::Refused(r) if r.contains(FORBIDDEN) => needs_update(name),
        SessionError::Refused(r) => err(
            ErrorCode::Failed,
            format!("{name} refused the session: {r}"),
        ),
        SessionError::Cancelled => err(ErrorCode::Failed, "cancelled"),
        SessionError::Timeout | SessionError::Detached => err(
            ErrorCode::HostOffline,
            format!("{name} did not answer: {e}"),
        ),
        SessionError::Noise(e) => err(
            ErrorCode::Failed,
            format!("cannot open a session to {name}: {e}"),
        ),
    }
}

/// Opens a session to `host` and speaks the Peer hello over it.
fn dial(
    d: &Arc<Daemon>,
    pair: &SessionPair,
    host: &SignKey,
    name: &str,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<Arc<PeerLink>, AgentError> {
    let stream = pair
        .open(host, &|| {
            cancel.load(Ordering::SeqCst) || Instant::now() >= deadline
        })
        .map_err(|e| match e {
            SessionError::Cancelled if !cancel.load(Ordering::SeqCst) => err(
                ErrorCode::HostOffline,
                format!("{name} did not answer in time"),
            ),
            e => open_error(e, name),
        })?;
    let cut = stream.try_clone();
    let io = LinkIo {
        read: Box::new(stream.try_clone()),
        write: Box::new(stream.try_clone()),
    };
    let left = deadline.saturating_duration_since(Instant::now());
    let r = Link::establish_bare(
        io,
        d.cfg.protocol,
        env!("CARGO_PKG_VERSION"),
        vec![xshell_protocol::cap::AGENT_PEER.to_string()],
        Arc::new(Quiet),
        d.cfg
            .hello_timeout
            .min(left)
            .max(Duration::from_millis(100)),
        LinkLimits {
            queue_bytes: 4 * 1024 * 1024,
            max_pending: PEER_INFLIGHT_MAX,
        },
        Box::new(move |why: &str| cut.abort(why)),
    );
    match r {
        Ok((link, hello)) => {
            if !hello
                .capabilities
                .iter()
                .any(|c| c == xshell_protocol::cap::AGENT_PEER)
            {
                stream.close("needs_update");
                link.close();
                return Err(needs_update(name));
            }
            crate::log!(
                "INFO",
                "peer: link to {name} ({}) up",
                super::peer_serve::key8(host)
            );
            Ok(Arc::new(PeerLink {
                link,
                stream,
                name: name.to_string(),
                busy: AtomicUsize::new(0),
                used: Mutex::new(Instant::now()),
                misses: AtomicUsize::new(0),
            }))
        }
        Err(e) => {
            // An older G's bridge closes the session `forbidden` as soon as it is confirmed;
            // a G that does not take this Host's hello says `needs_update`.
            let ended = stream.ended().unwrap_or_default();
            let text = e.to_string();
            stream.close("disconnected");
            if ended == FORBIDDEN || text.contains("needs_update") || text.contains(FORBIDDEN) {
                Err(needs_update(name))
            } else if cancel.load(Ordering::SeqCst) {
                Err(err(ErrorCode::Failed, "cancelled"))
            } else {
                Err(err(
                    ErrorCode::HostOffline,
                    format!("{name} did not answer: {text}"),
                ))
            }
        }
    }
}

/// Whether `msg` changes something on the other Host (its outcome is uncertain when it is
/// sent and not answered).
fn changes(msg: &ClientMsg) -> bool {
    use xshell_protocol::agent_control::AgentOp as O;
    match msg {
        ClientMsg::PeerOp { op, .. } => !matches!(
            op,
            O::Whoami
                | O::Rights { .. }
                | O::Terminals
                | O::Projects
                | O::Read { .. }
                | O::Wait { .. }
        ),
        ClientMsg::PeerForget { .. } => true,
        _ => false,
    }
}

/// What a link's failure means to the caller.
fn host_error(name: &str, e: HostError) -> AgentError {
    match e.code {
        HostErrorCode::Remote | HostErrorCode::Indeterminate => AgentError::parse(&e.message),
        HostErrorCode::Busy => err(
            ErrorCode::LimitReached,
            format!("too many requests in flight to {name}"),
        ),
        HostErrorCode::Invalid => err(ErrorCode::BadRequest, e.message),
        HostErrorCode::Timeout => err(
            ErrorCode::HostOffline,
            format!("{name} did not answer in time"),
        ),
        HostErrorCode::Offline | HostErrorCode::UnknownHost | HostErrorCode::Incompatible => {
            if e.message.contains("needs_update") {
                needs_update(name)
            } else {
                err(
                    ErrorCode::HostOffline,
                    format!("{name} is unreachable: {}", e.message),
                )
            }
        }
    }
}
