//! The Connector: keeps one device connected to its Ring's Relay. [`RingClient`] dials once
//! and stops at the first loss; the Connector dials again with the shared backoff
//! ([`crate::backoff`]), follows the Roster when a new head names another Relay, says
//! farewell to the old Relays it left, and says goodbye when it stops. The Daemon and the
//! Desktop use it as is; the Mobile can use it through UniFFI later.
//!
//! **One attempt at a time.** One thread owns the lifecycle and makes every connect attempt
//! itself, so an attempt never starts before the one it supersedes has ended. Every attempt
//! has a generation: callbacks of an attempt that was superseded or stopped are ignored.
//! [`Connector::stop`] waits for an attempt in flight (bounded by the client's connect
//! timeout) and then says goodbye on it if it authenticated, so a successor never connects
//! while an older socket could still come up.
//!
//! **Following a move.** The connection is always to the Relay the trusted head names. A head
//! from the Relay that names another Relay is followed, but first the rest of what this
//! Relay holds is fetched (`roster.get` until nothing new comes): a Relay that commits several
//! versions at once broadcasts each of them, and a device must not dial an intermediate
//! Relay when the newest head names a later one. When that fetch does not finish (the
//! connection drops, the Relay refuses or does not answer), the Connector follows the head it
//! has, and the rest becomes a **fetch job** for the same background worker as the farewells:
//! a short connection to that Relay that asks for what it holds beyond this device's head,
//! retried with the farewell backoff until it succeeds (also with nothing newer) or the head
//! names that Relay again. A newer head it brings is followed like any other. Fetch jobs live
//! in memory only, and report nothing: no link state, quota or held Relay.
//!
//! **Farewells** (ADR-0012). A Desktop that changes the Relay URL owes each old Relay a
//! [`Farewell`], or the devices still connected there never learn of the move. The Connector
//! never waits for one: the link moves at once, and a worker of its own sends the farewells
//! in the background (see `farewell.rs`), each with the newest head, retried with a backoff
//! for as long as the Connector runs. The owner keeps them on disk, passes them in
//! [`ConnectorConfig::farewells`] and [`Connector::set_farewells`], and drops one when its
//! [`FarewellState::Done`] comes. [`ConnectorEvents::held`] tells the owner which Relays hold
//! the Ring: no farewell is owed to one that never did.

use super::super::chain::RosterChain;
use super::super::{RingError, RosterError, SignKey, SignedRoster};
use super::client::{MemberStatus, PushRequest, RingClient, RingClientConfig, RingEvents, Ticket};
use super::farewell::{Farewell, FarewellState, FetchJob, FwJob, Job};
use super::wire::{close, ByeReason, CloseReason, ErrorCode, MemberPresence};
use crate::backoff::Backoff;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct ConnectorConfig {
    /// The chain this device trusts, its signer, TLS and timeouts. The chain's head names
    /// the Relay.
    pub client: RingClientConfig,
    /// The backoff schedule's unit (1 s in production).
    pub backoff_unit: Duration,
    /// A connection up this long resets the backoff.
    pub stable_after: Duration,
    /// The farewells owed to old Relays (at most one per Relay counts); those the chain no
    /// longer owes are dropped.
    pub farewells: Vec<Farewell>,
    /// The first wait after a failed farewell (5 s in production); it doubles with each
    /// further failure …
    pub farewell_backoff_unit: Duration,
    /// … up to this (15 min in production), and stays there.
    pub farewell_backoff_max: Duration,
}

impl ConnectorConfig {
    pub fn new(client: RingClientConfig) -> Self {
        ConnectorConfig {
            client,
            backoff_unit: Duration::from_secs(1),
            stable_after: Duration::from_secs(10),
            farewells: Vec::new(),
            farewell_backoff_unit: Duration::from_secs(5),
            farewell_backoff_max: Duration::from_secs(15 * 60),
        }
    }
}

/// Where the Relay connection stands.
#[derive(Debug, Clone, PartialEq)]
pub enum LinkState {
    /// Dialing; `attempt` counts the failures since the last stable connection.
    Connecting { attempt: u32 },
    /// Authenticated and synced. `limited`: a Hosted Relay without a Hosted entitlement.
    Connected { limited: bool },
    /// The last attempt failed or the connection dropped; the next attempt starts after
    /// `retry_in` (from when this state was entered).
    Waiting { retry_in: Duration, error: String },
    /// No more attempts: stopped by the owner (`error: None`), or this device is no longer
    /// in the Ring. A new chain ([`Connector::set_chain`]) starts it again.
    Stopped { error: Option<String> },
}

/// What a Connector reports. Called on the Connector's or the client's threads, never under
/// a Connector lock, and only for the current attempt.
pub trait ConnectorEvents: Send + Sync {
    fn state(&self, _state: &LinkState) {}
    /// A newer verified chain (from the Relay, or a version this device published). Persist
    /// all of it.
    fn roster(&self, _chain: &RosterChain) {}
    fn presence(&self, _key: SignKey, _presence: &MemberPresence) {}
    /// A farewell's new state (see [`FarewellState`]). Never called from
    /// [`Connector::set_farewells`] or [`Connector::set_chain`] themselves.
    fn farewell(&self, _state: &FarewellState) {}
    /// The Relay refused or closed this device's connection as removed / not a member, and
    /// the Connector stopped (once per stop, after the `Stopped` state report). The Relay is
    /// untrusted: the owner must verify a signed removal (for example with
    /// [`super::check_removal`]) before it acts, and [`Connector::kick`] it when the check
    /// says this device is still a member.
    fn removed(&self) {}
    /// `relay` holds this Ring, at least up to `version`: the main connection authenticated
    /// there (`version` is then the newest the Relay holds that names `relay`), a farewell was
    /// acknowledged there, or it refused this Ring for quota (only a Relay that holds a Ring
    /// counts its traffic). A report can cross a change of the chain: the owner fences it
    /// by its own state.
    fn held(&self, _relay: &str, _version: u64) {}
    /// An envelope from a member of the trusted head (its `from` is the Relay's word until a
    /// Noise session authenticates it).
    fn envelope(&self, _from: SignKey, _payload: Vec<u8>) {}
    /// An `error` the Relay sent that answers no request (`offline`, `unknown_recipient`,
    /// `entitlement_required`, …), `to` naming the envelope's addressee. Every `quota`
    /// refusal comes here too, also one that answers a request (an
    /// [`Connector::put_entitlement`], say): its caller gets the error as its result first,
    /// so one place can show the Ring's quota notice. Quota refusals come through
    /// [`ConnectorEvents::quota`], which by default passes them on here.
    fn error(&self, _code: &ErrorCode, _to: Option<SignKey>) {}
    /// A `quota` refusal on a connection to `relay` (the Relay the attempt dialed), `to` as
    /// for [`ConnectorEvents::error`]. A connect the Relay refused for quota and a close for
    /// quota ([`close::QUOTA`]) come here as `to: None`. Reported only while `relay` is the
    /// one the trusted head names: nothing comes from a farewell to an old Relay, whose quota
    /// is no longer the Ring's. A report can still cross a change of the
    /// Relay, so an owner that keeps quota state checks `relay` against its own head when it
    /// applies the report. By default: [`ConnectorEvents::error`] with [`ErrorCode::Quota`].
    fn quota(&self, _relay: &str, to: Option<SignKey>) {
        self.error(&ErrorCode::Quota, to);
    }
    /// The Relay accepted a counted frame of the current connection (see
    /// [`RingEvents::accepted`]): it ends a run of `quota` refusals there.
    fn accepted(&self) {}
    /// The Relay's entitlement slot as this connection sees it: called after every
    /// `Connected` report (with the token from `welcome`, or the latest broadcast) and on
    /// every `entitlement` broadcast. Calls from the Connector's thread and the client's may
    /// cross, and the same token may come again: the live slot is [`Connector::entitlement`].
    /// A broadcast arrives on the client's IO thread, so this must not wait on the Relay
    /// (no [`Connector::put_entitlement`] from here).
    fn entitlement(&self, _token: Option<&str>) {}
}

pub(super) struct Stop {
    /// `None`: drop the connection without a goodbye.
    pub(super) reason: Option<ByeReason>,
}

pub(super) struct St {
    pub(super) chain: RosterChain,
    /// The current attempt's generation. Bumped for every attempt and when an attempt is
    /// abandoned, so the callbacks of older ones are ignored.
    gen: u64,
    client: Option<Arc<RingClient>>,
    /// The current attempt's connection ended.
    closed: Option<CloseReason>,
    link: LinkState,
    /// `set_chain` (or a head naming another Relay) since the worker last looked.
    pub(super) dirty: bool,
    /// The current connection's Relay sent a head naming another Relay: fetch the rest of
    /// what it holds before following.
    follow: bool,
    kick: bool,
    /// Limited state changed (entitlement); the worker re-reports `Connected`.
    refresh: bool,
    pub(super) stop: Option<Stop>,
    /// The foreground state a Mobile last set: sent again on every new connection.
    foreground: Option<bool>,
    /// The farewells owed, by old Relay.
    pub(super) farewells: BTreeMap<String, FwJob>,
    /// The farewells or the chain changed since the farewell worker last looked.
    pub(super) fw_dirty: bool,
    /// Unfinished catch-ups, by the Relay to ask again.
    pub(super) fetches: BTreeMap<String, FetchJob>,
    /// The worker attempt's generation, apart from `gen`: bumped for every attempt and when a
    /// job is removed, so the callbacks of its attempt in flight are ignored.
    pub(super) fw_gen: u64,
    /// The job of the worker attempt in flight.
    pub(super) fw_inflight: Option<Job>,
    /// That attempt's connection, once it is up.
    pub(super) fw_client: Option<Arc<RingClient>>,
}

pub(super) struct Inner {
    pub(super) st: Mutex<St>,
    pub(super) cv: Condvar,
    pub(super) events: Arc<dyn ConnectorEvents>,
    pub(super) base: RingClientConfig,
    backoff_unit: Duration,
    stable_after: Duration,
    pub(super) farewell_unit: Duration,
    pub(super) farewell_max: Duration,
    /// The farewell and fetch worker, started with its first job.
    worker: Mutex<Option<JoinHandle<()>>>,
    /// Test-only coordination of actual attempt generation transitions, never authority.
    #[cfg(feature = "test-relay")]
    test_attempt_gate: Mutex<()>,
    /// Test hook: runs on the worker right before a quota report's fence.
    #[cfg(test)]
    before_quota: Mutex<Option<Box<dyn Fn() + Send>>>,
}

/// Keeps a device connected to its Ring's Relay; see the module docs.
pub struct Connector {
    inner: Arc<Inner>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

/// A bounded-admission local accepted-install transaction. The owner holds its own
/// lifecycle/cache locks before this guard and may take only its private file lock next.
/// No network, session/event callback, stop or worker join is allowed while it is held.
pub struct AcceptedChainGuard<'a> {
    connector: &'a Connector,
    state: MutexGuard<'a, St>,
}
/// Deferred connection cleanup/wakeup, run only after the owner's installation locks end.
pub struct AcceptedChainCommit {
    inner: Arc<Inner>,
    cut: Option<Arc<RingClient>>,
}
impl AcceptedChainCommit {
    pub fn finish(self) {
        if let Some(client) = self.cut {
            client.shutdown();
        }
        self.inner.cv.notify_all();
    }
}
impl AcceptedChainGuard<'_> {
    pub fn current(&self) -> &RosterChain {
        &self.state.chain
    }

    /// Verify successors under this owner's known terminal fences. Candidate-only
    /// evidence is learned in history order, then retained even for an unchanged head.
    pub fn extend(&self, candidate: &RosterChain) -> Result<RosterChain, RingError> {
        if self.state.stop.is_some() || candidate.ring_id() != self.state.chain.ring_id() {
            return Err(RingError::Invalid(
                "accepted-install owner ended or changed Ring".into(),
            ));
        }
        // Keep fences already known by this owner during replay. Suffix Expire
        // transitions teach their own evidence in order, not before earlier signers.
        let mut current = self.state.chain.extended(candidate.versions())?.0;
        current.merge_terminal_from(candidate);
        Ok(current)
    }
    pub fn commit(mut self, chain: &RosterChain) -> Result<AcceptedChainCommit, RingError> {
        let effective = self.extend(chain)?;
        self.state.chain = effective;
        self.state.dirty = true;
        self.state.fw_dirty = true;
        let cut = Inner::prune_farewells(&mut self.state);
        Ok(AcceptedChainCommit {
            inner: self.connector.inner.clone(),
            cut,
        })
    }
}

pub(super) fn lock(m: &Mutex<St>) -> MutexGuard<'_, St> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The chain `theirs` makes of `ours` if it is newer and extends it.
pub(super) fn merge(ours: &RosterChain, theirs: &RosterChain) -> Option<RosterChain> {
    if theirs.ring_id() != ours.ring_id() {
        return None;
    }
    let mut result = if theirs.head().version() > ours.head().version() {
        ours.extended(theirs.since(ours.head().version())).ok()?.0
    } else {
        ours.clone()
    };
    let learned = result.merge_terminal_from(theirs);
    (learned || result.head().version() > ours.head().version()).then_some(result)
}

/// The newest version of `chain` that names `relay`.
fn named_by(chain: &RosterChain, relay: &str) -> Option<u64> {
    chain
        .versions()
        .iter()
        .rev()
        .find(|r| r.roster().relay_url == relay)
        .map(|r| r.version())
}

/// Whether the Relay said this device is no longer in the Ring: no point in dialing again.
/// A Device Code approver: a Computer's Desktop or a Mobile, never a Daemon.
fn approver_role(role: crate::ring::Role) -> bool {
    matches!(role, crate::ring::Role::Desktop | crate::ring::Role::Mobile)
}

fn removed_close(why: &CloseReason) -> bool {
    match why {
        CloseReason::Relay { close_code, error } => {
            matches!(error, Some(ErrorCode::Removed) | Some(ErrorCode::NotMember))
                || *close_code == Some(close::REMOVED)
        }
        _ => false,
    }
}

/// The owner's terminal fence for `next`: when the owner holds `next`'s predecessor, a
/// signer whose enrollment the owner knows is terminal may only clean up itself.
fn owner_fence(owner: &RosterChain, next: &SignedRoster) -> Result<(), RingError> {
    let Some(prev) = next
        .version()
        .checked_sub(1)
        .and_then(|v| owner.get(v))
        .filter(|p| next.roster().prev.as_deref() == Some(p.hash().as_str()))
    else {
        return Ok(());
    };
    crate::ring::membership::verify_terminal_authority(prev, next, owner.terminal_enrollments())?;
    Ok(())
}

/// Whether the Relay `c` is connected to holds exactly `next` (as far as `c` has seen).
fn holds(c: &RingClient, next: &SignedRoster) -> bool {
    c.chain()
        .get(next.version())
        .is_some_and(|r| r.token() == next.token())
}

/// Whether the Relay closed the connection because the Ring is over its daily quota. Only
/// the close code says so: a close's `error` is the last error of the connection, not why it
/// closed.
fn quota_close(why: &CloseReason) -> bool {
    matches!(
        why,
        CloseReason::Relay {
            close_code: Some(close::QUOTA),
            ..
        }
    )
}

/// Whether a connect failed because the Ring is over its Relay's daily quota.
pub(super) fn quota_error(e: &RingError) -> bool {
    match e {
        RingError::Relay { code, .. } => *code == ErrorCode::Quota,
        RingError::Closed(why) => quota_close(why),
        _ => false,
    }
}

fn removed_error(e: &RingError) -> bool {
    match e {
        RingError::Relay { code, .. } => matches!(code, ErrorCode::NotMember | ErrorCode::Removed),
        RingError::Closed(why) => removed_close(why),
        RingError::Invalid(m) => m.contains("not in its Roster"),
        _ => false,
    }
}

struct Attempt {
    inner: Weak<Inner>,
    gen: u64,
    /// The Relay this attempt dialed. Nothing about the quota is reported once the trusted
    /// head names another (a Relay change since).
    dialed: String,
}

impl RingEvents for Attempt {
    fn envelope(&self, from: SignKey, payload: Vec<u8>) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        if inner.is_current(self.gen) {
            inner.events.envelope(from, payload);
        }
    }

    fn presence(&self, key: SignKey, presence: MemberPresence) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        if inner.is_current(self.gen) {
            inner.events.presence(key, &presence);
        }
    }

    fn roster(&self, _roster: &SignedRoster) {}

    fn chain(&self, chain: &RosterChain) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let (merged, cut) = {
            let mut st = lock(&inner.st);
            if st.gen != self.gen || st.stop.is_some() {
                return;
            }
            let Some(m) = merge(&st.chain, chain) else {
                return;
            };
            let moved = m.head().roster().relay_url != st.chain.head().roster().relay_url;
            st.chain = m.clone();
            st.fw_dirty = true;
            if moved {
                // The Ring moved: follow it, once the rest of what this Relay holds is in.
                st.dirty = true;
                st.follow = true;
            }
            inner.cv.notify_all();
            (m, Inner::prune_farewells(&mut st))
        };
        if let Some(c) = cut {
            c.shutdown();
        }
        inner.events.roster(&merged);
    }

    fn roster_rejected(&self, _error: super::super::RosterError) {}

    fn error(&self, code: ErrorCode, to: Option<SignKey>, _detail: Option<String>) {
        if code == ErrorCode::EntitlementRequired {
            self.refresh();
        }
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        if code == ErrorCode::Quota {
            if inner.quota_current(self.gen, &self.dialed) {
                inner.events.quota(&self.dialed, to);
            }
            return;
        }
        if inner.is_current(self.gen) {
            inner.events.error(&code, to);
        }
    }

    fn accepted(&self) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        if inner.quota_current(self.gen, &self.dialed) {
            inner.events.accepted();
        }
    }

    fn entitlement(&self, token: Option<&str>) {
        self.refresh();
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        if inner.is_current(self.gen) {
            inner.events.entitlement(token);
        }
    }

    fn closed(&self, why: CloseReason) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let mut st = lock(&inner.st);
        if st.gen == self.gen {
            st.closed = Some(why);
            inner.cv.notify_all();
        }
    }
}

impl Attempt {
    fn refresh(&self) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let mut st = lock(&inner.st);
        if st.gen == self.gen {
            st.refresh = true;
            inner.cv.notify_all();
        }
    }
}

/// What ended a wait.
enum Woke {
    Stop,
    Dirty,
    Kick,
    Closed(CloseReason),
    Refresh,
    Timeout,
}

impl Inner {
    fn is_current(&self, gen: u64) -> bool {
        let st = lock(&self.st);
        st.gen == gen && st.stop.is_none()
    }

    /// Whether attempt `gen`, which dialed `dialed`, may report about the quota: it is
    /// current, no stop was asked for, and the trusted head still names that Relay.
    fn quota_current(&self, gen: u64, dialed: &str) -> bool {
        let st = lock(&self.st);
        st.gen == gen && st.stop.is_none() && st.chain.head().roster().relay_url == dialed
    }

    /// The Relay refused attempt `gen` for quota (a connect or a close): reported with
    /// `to: None`, only while [`Inner::quota_current`].
    fn report_quota(&self, gen: u64, dialed: &str) {
        #[cfg(test)]
        if let Some(h) = self
            .before_quota
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            h();
        }
        if self.quota_current(gen, dialed) {
            self.events.quota(dialed, None);
        }
    }

    fn set_link(&self, link: LinkState) {
        lock(&self.st).link = link.clone();
        self.events.state(&link);
    }

    /// Reports `Connected` for `c`, then the slot it holds (only for the current attempt).
    fn connected(&self, c: &RingClient, gen: u64) {
        self.set_link(LinkState::Connected {
            limited: c.limited(),
        });
        if self.is_current(gen) {
            self.events.entitlement(c.entitlement().as_deref());
        }
    }

    /// `relay` holds the Ring at least up to `version`: reported for attempt `gen` only.
    fn report_held(&self, gen: u64, relay: &str, version: u64) {
        if self.is_current(gen) {
            self.events.held(relay, version);
        }
    }

    /// Waits until something the worker must act on, or `until`. `closed` and `refresh`
    /// count only while connected.
    fn wait(&self, until: Option<Instant>, connected: bool) -> Woke {
        let mut st = lock(&self.st);
        loop {
            if st.stop.is_some() {
                return Woke::Stop;
            }
            if st.dirty {
                st.dirty = false;
                return Woke::Dirty;
            }
            if connected {
                if let Some(why) = st.closed.take() {
                    return Woke::Closed(why);
                }
                if std::mem::take(&mut st.refresh) {
                    return Woke::Refresh;
                }
            } else if std::mem::take(&mut st.kick) {
                return Woke::Kick;
            }
            match until {
                None => st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner()),
                Some(t) => {
                    let left = t.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Woke::Timeout;
                    }
                    st = self
                        .cv
                        .wait_timeout(st, left)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
            }
        }
    }

    /// Ends the current attempt's connection without a goodbye and fences its callbacks.
    fn abandon(&self) {
        let c = {
            #[cfg(feature = "test-relay")]
            let _attempt = self
                .test_attempt_gate
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut st = lock(&self.st);
            st.gen += 1;
            st.closed = None;
            st.client.take()
        };
        drop(c);
    }

    /// Publishes every version of the trusted chain after `from` on `c`, oldest first.
    fn publish_since(&self, c: &RingClient, from: u64) -> Result<(), RingError> {
        let versions: Vec<SignedRoster> = lock(&self.st).chain.since(from).to_vec();
        for r in &versions {
            match c.publish_roster(r) {
                Ok(()) => {}
                // The Relay already holds it (another device published it first).
                Err(RingError::Roster(super::super::RosterError::Stale)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Fetches what the Relay `c` is connected to holds beyond `c`'s head, until it sends
    /// nothing new, bounded by the request timeout. Each version comes through the attempt's
    /// `chain` callback.
    /// `true`: complete; `false`: the Relay refused, did not answer or closed first.
    fn catch_up(&self, c: &RingClient) -> bool {
        let until = Instant::now() + self.base.timeouts.request;
        loop {
            let before = c.chain().head().version();
            let r = c
                .probe_start()
                .and_then(|t| t.wait_until(until, || lock(&self.st).stop.is_some()));
            if r.is_err() {
                return false;
            }
            if c.chain().head().version() == before {
                return true;
            }
        }
    }

    /// Starts the worker for farewells and fetch jobs once one is owed (and the Connector
    /// runs).
    pub(super) fn start_worker(self: &Arc<Self>) -> std::io::Result<()> {
        let mut t = self.worker.lock().unwrap_or_else(|e| e.into_inner());
        {
            let st = lock(&self.st);
            if t.is_some()
                || st.stop.is_some()
                || (st.farewells.is_empty() && st.fetches.is_empty())
            {
                return Ok(());
            }
        }
        let i = self.clone();
        *t = Some(
            std::thread::Builder::new()
                .name("ring-farewell".into())
                .spawn(move || i.run_farewells())?,
        );
        Ok(())
    }

    /// The stop request: says goodbye on `c` if there is one.
    fn finish(&self, c: Option<Arc<RingClient>>) {
        let reason = {
            #[cfg(feature = "test-relay")]
            let _attempt = self
                .test_attempt_gate
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut st = lock(&self.st);
            st.gen += 1;
            st.client = None;
            st.stop.as_ref().and_then(|s| s.reason.clone())
        };
        if let (Some(c), Some(reason)) = (c, reason) {
            let _ = c.goodbye(reason);
        }
    }

    fn run(self: Arc<Self>) {
        let mut backoff = Backoff::default();
        'attempt: loop {
            // One attempt: what to dial, under a new generation.
            let (target, gen) = {
                #[cfg(feature = "test-relay")]
                let _attempt = self
                    .test_attempt_gate
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let mut st = lock(&self.st);
                if st.stop.is_some() {
                    break;
                }
                st.dirty = false;
                st.follow = false;
                st.kick = false;
                st.closed = None;
                st.refresh = false;
                st.gen += 1;
                (st.chain.clone(), st.gen)
            };
            self.set_link(LinkState::Connecting {
                attempt: backoff.failures,
            });
            // The Relay this attempt dials: the target head's, whatever the chain says later.
            let dialed = target.head().roster().relay_url.clone();
            let dialed_version = target.head().version();
            let mut cfg = self.base.clone();
            cfg.chain = target;
            let events = Arc::new(Attempt {
                inner: Arc::downgrade(&self),
                gen,
                dialed: dialed.clone(),
            });
            let r = RingClient::connect(cfg, events);
            let c = {
                let mut st = lock(&self.st);
                match r {
                    Ok(c) => {
                        let c = Arc::new(c);
                        if st.stop.is_some() {
                            drop(st);
                            self.finish(Some(c));
                            break;
                        }
                        st.client = Some(c.clone());
                        if let Some(f) = st.foreground {
                            // Fire and forget, as every `state`.
                            let _ = c.set_foreground(f);
                        }
                        Ok(c)
                    }
                    Err(e) => {
                        if st.stop.is_some() {
                            drop(st);
                            self.finish(None);
                            break;
                        }
                        Err(e)
                    }
                }
            };
            let c = match c {
                Ok(c) => c,
                Err(e) if removed_error(&e) => {
                    self.set_link(LinkState::Stopped {
                        error: Some(e.to_string()),
                    });
                    self.events.removed();
                    match self.wait(None, false) {
                        Woke::Stop => {
                            self.finish(None);
                            break;
                        }
                        _ => continue,
                    }
                }
                Err(e) => {
                    if quota_error(&e) {
                        // Only a Relay that holds the Ring counts its traffic.
                        self.report_held(gen, &dialed, dialed_version);
                        self.report_quota(gen, &dialed);
                    }
                    let retry_in = backoff.failed(self.backoff_unit);
                    if self.backoff_wait(retry_in, e.to_string()) {
                        break;
                    }
                    continue;
                }
            };
            let up_at = Instant::now();

            // Versions set while the connect ran.
            if c.chain().head().version() < lock(&self.st).chain.head().version() {
                let _ = self.sync(&c, &dialed);
            }
            self.connected(&c, gen);
            let held = named_by(&c.chain(), &dialed).unwrap_or(dialed_version);
            self.report_held(gen, &dialed, held);
            loop {
                match self.wait(None, true) {
                    Woke::Stop => {
                        self.finish(Some(c));
                        break 'attempt;
                    }
                    Woke::Refresh => self.connected(&c, gen),
                    Woke::Kick | Woke::Timeout => {}
                    Woke::Dirty => {
                        if std::mem::take(&mut lock(&self.st).follow) && !self.catch_up(&c) {
                            // Follow what this device has; the rest comes later.
                            self.owe_fetch(&dialed);
                        }
                        if !self.sync(&c, &dialed) {
                            // Another Ring or another Relay: dial again, at once.
                            self.abandon();
                            continue 'attempt;
                        }
                    }
                    Woke::Closed(why) => {
                        let quota = quota_close(&why);
                        if quota {
                            // Before `abandon`, which fences this attempt off.
                            let held = named_by(&c.chain(), &dialed).unwrap_or(dialed_version);
                            self.report_held(gen, &dialed, held);
                            self.report_quota(gen, &dialed);
                        }
                        self.abandon();
                        if removed_close(&why) {
                            self.set_link(LinkState::Stopped {
                                error: Some(why.to_string()),
                            });
                            self.events.removed();
                            match self.wait(None, false) {
                                Woke::Stop => {
                                    self.finish(None);
                                    break 'attempt;
                                }
                                _ => continue 'attempt,
                            }
                        }
                        // A close for quota is a failure however long the connection was up:
                        // a busy Ring must not redial through its quota closes at once.
                        let retry_in = if quota {
                            backoff.failed(self.backoff_unit)
                        } else {
                            backoff.ended(up_at.elapsed(), self.stable_after, self.backoff_unit)
                        };
                        if !retry_in.is_zero() && self.backoff_wait(retry_in, why.to_string()) {
                            break 'attempt;
                        }
                        continue 'attempt;
                    }
                }
            }
        }
        self.set_link(LinkState::Stopped { error: None });
    }

    /// Brings the Relay `c` is connected to up to the trusted chain. `false`: the chain is
    /// of another Ring or names another Relay, so `c` is the wrong connection.
    fn sync(&self, c: &RingClient, dialed: &str) -> bool {
        let ours = lock(&self.st).chain.clone();
        let theirs = c.chain();
        if ours.ring_id() != theirs.ring_id() || ours.head().roster().relay_url != dialed {
            return false;
        }
        let from = theirs.head().version();
        if ours.head().version() > from && self.publish_since(c, from).is_err() {
            // The next connect stages what the Relay lacks.
            return false;
        }
        true
    }

    /// `relay` may hold more than this device has: a fetch job asks it again, unless the head
    /// names it (the link covers it then).
    fn owe_fetch(self: &Arc<Self>, relay: &str) {
        {
            let mut st = lock(&self.st);
            if st.stop.is_some() || st.chain.head().roster().relay_url == relay {
                return;
            }
            st.fetches
                .entry(relay.to_string())
                .or_insert_with(FetchJob::new);
            st.fw_dirty = true;
            self.cv.notify_all();
        }
        if let Err(e) = self.start_worker() {
            crate::diag!("xshell: cannot start the farewell worker: {e}");
        }
    }

    /// Reports `Waiting` and waits out `retry_in`. `true`: stopped.
    fn backoff_wait(&self, retry_in: Duration, error: String) -> bool {
        self.set_link(LinkState::Waiting { retry_in, error });
        match self.wait(Some(Instant::now() + retry_in), false) {
            Woke::Stop => {
                self.finish(None);
                true
            }
            _ => false,
        }
    }
}

impl Connector {
    /// Starts connecting at once, on a thread of its own.
    pub fn start(
        cfg: ConnectorConfig,
        events: Arc<dyn ConnectorEvents>,
    ) -> std::io::Result<Connector> {
        Connector::launch(Connector::inner(cfg, events))
    }

    fn inner(cfg: ConnectorConfig, events: Arc<dyn ConnectorEvents>) -> Inner {
        let farewells = cfg
            .farewells
            .into_iter()
            .filter(|f| f.still_owed(&cfg.client.chain))
            .map(|f| (f.source.clone(), FwJob::new(f)))
            .collect();
        Inner {
            st: Mutex::new(St {
                chain: cfg.client.chain.clone(),
                gen: 0,
                client: None,
                closed: None,
                link: LinkState::Connecting { attempt: 0 },
                dirty: false,
                follow: false,
                kick: false,
                refresh: false,
                stop: None,
                foreground: None,
                farewells,
                fetches: BTreeMap::new(),
                fw_dirty: false,
                fw_gen: 0,
                fw_inflight: None,
                fw_client: None,
            }),
            cv: Condvar::new(),
            events,
            base: cfg.client,
            backoff_unit: cfg.backoff_unit,
            stable_after: cfg.stable_after,
            farewell_unit: cfg.farewell_backoff_unit,
            farewell_max: cfg.farewell_backoff_max,
            worker: Mutex::new(None),
            #[cfg(feature = "test-relay")]
            test_attempt_gate: Mutex::new(()),
            #[cfg(test)]
            before_quota: Mutex::new(None),
        }
    }

    fn launch(inner: Inner) -> std::io::Result<Connector> {
        let inner = Arc::new(inner);
        let i = inner.clone();
        let thread = std::thread::Builder::new()
            .name("ring-connector".into())
            .spawn(move || i.run())?;
        let c = Connector {
            inner,
            thread: Mutex::new(Some(thread)),
        };
        c.inner.start_worker()?;
        Ok(c)
    }

    /// Trust `chain` from now on (it replaces the one held). Versions the Relay lacks are
    /// published; a head naming another Relay, or another Ring, makes the Connector dial
    /// again at once. A farewell the chain no longer owes is dropped, and so is a fetch job
    /// at the Relay the head names (another Ring drops them all). A chain held already, or an
    /// older prefix of it (the owner persisting what the Connector reported), changes nothing.
    /// Never
    /// blocks, and reports nothing itself.
    pub fn set_chain(&self, chain: RosterChain) {
        let cut = {
            let mut st = lock(&self.inner.st);
            // The chain held already, or an older prefix of it: an echo (the owner persisting
            // what it was told, perhaps after a newer version came in).
            let held = st
                .chain
                .get(chain.head().version())
                .is_some_and(|r| r.token() == chain.head().token());
            if st.chain.ring_id() == chain.ring_id() && held {
                return;
            }
            if st.chain.ring_id() != chain.ring_id() {
                st.farewells.clear();
                st.fetches.clear();
            }
            st.chain = chain;
            st.dirty = true;
            st.fw_dirty = true;
            self.inner.cv.notify_all();
            Inner::prune_farewells(&mut st)
        };
        if let Some(c) = cut {
            c.shutdown();
        }
    }

    /// Replaces the farewells owed: one per old Relay (the last given counts), those the
    /// trusted chain no longer owes left out. A farewell to a Relay already in the set keeps
    /// its schedule; an attempt in flight at one left out is cut without a goodbye. Never
    /// blocks, and reports nothing itself: states come from the farewell worker.
    pub fn set_farewells(&self, farewells: Vec<Farewell>) {
        let cut = {
            let mut st = lock(&self.inner.st);
            let mut next = BTreeMap::new();
            for f in farewells {
                if !f.still_owed(&st.chain) {
                    continue;
                }
                let kept = next
                    .remove(&f.source)
                    .or_else(|| st.farewells.remove(&f.source));
                let job = match kept {
                    Some(mut j) => {
                        j.farewell = f.clone();
                        j
                    }
                    None => FwJob::new(f.clone()),
                };
                next.insert(f.source, job);
            }
            st.farewells = next;
            st.fw_dirty = true;
            self.inner.cv.notify_all();
            Inner::prune_farewells(&mut st)
        };
        if let Some(c) = cut {
            c.shutdown();
        }
        if let Err(e) = self.inner.start_worker() {
            // Retried with the next set; the link itself is unaffected.
            crate::diag!("xshell: cannot start the farewell worker: {e}");
        }
    }

    /// Every farewell owed, with its last state (`Sending` before its first attempt).
    pub fn farewells(&self) -> Vec<FarewellState> {
        lock(&self.inner.st)
            .farewells
            .values()
            .map(FwJob::view)
            .collect()
    }

    /// Uploads `next` on the current connection and waits for the Relay's answer. Best
    /// effort: `Err` when not connected (the next connect stages it anyway once it is in the
    /// chain given to [`Connector::set_chain`]). A caller that must know the Relay has it
    /// uses [`Connector::publish_until`].
    pub fn publish(&self, next: &SignedRoster) -> Result<(), RingError> {
        let c = lock(&self.inner.st).client.clone();
        match c {
            Some(c) if !c.is_closed() => c.publish_roster(next),
            _ => Err(RingError::Closed(CloseReason::Local)),
        }
    }

    /// Gets `next` to the Relay by `until`: done once the Relay holds exactly this version
    /// (same bytes), whether this call uploaded it or the worker's sync (or another device)
    /// did. Unlike [`Connector::publish`], it waits for a connection (kicking a Connector in
    /// backoff once), for the versions before `next` that the worker is still publishing
    /// (when `next` is in the trusted chain), and retries an upload the connection lost.
    /// Every wait, an unanswered upload included, ends at `until`, when the Connector stops,
    /// or when `cancel` is set (`Err(Closed)`). `Err` otherwise: the last error seen
    /// (`Closed` when never connected), or the Relay's refusal of different bytes.
    pub fn publish_until(
        &self,
        next: &SignedRoster,
        until: Instant,
        cancel: Option<&AtomicBool>,
    ) -> Result<(), RingError> {
        let cancelled = || cancel.is_some_and(|c| c.load(Ordering::Acquire));
        let halted = || cancelled() || lock(&self.inner.st).stop.is_some();
        let closed = || RingError::Closed(CloseReason::Local);
        let mut kicked = false;
        let mut last: Option<RingError> = None;
        loop {
            if halted() {
                return Err(closed());
            }
            let c = lock(&self.inner.st)
                .client
                .clone()
                .filter(|c| !c.is_closed());
            match c {
                Some(c) if holds(&c, next) => {
                    // Recheck: a cancelled pairing does not report success.
                    return if halted() { Err(closed()) } else { Ok(()) };
                }
                Some(c) => {
                    if Instant::now() >= until {
                        return Err(last.unwrap_or_else(closed));
                    }
                    let r = c
                        .publish_roster_start(next)
                        .and_then(|t| t.wait_until(until, || halted() || c.is_closed()));
                    if halted() {
                        return Err(closed());
                    }
                    match r {
                        Ok(()) => return Ok(()),
                        Err(_) if holds(&c, next) => return Ok(()),
                        Err(e) if self.retryable(&e, next) => last = Some(e),
                        Err(e) => return Err(e),
                    }
                }
                None => {
                    if !kicked {
                        kicked = true;
                        self.kick();
                    }
                }
            }
            if Instant::now() >= until {
                return Err(last.unwrap_or_else(closed));
            }
            let left = until.saturating_duration_since(Instant::now());
            std::thread::sleep(left.min(Duration::from_millis(25)));
        }
    }

    /// [`Connector::publish_until`] for a candidate that is not in the trusted chain yet
    /// (a v2 Remove the owner commits only once the Relay has it), fenced by this owner's
    /// effective terminal evidence at every upload: checked against the owner's chain, and
    /// queued by the client under its state lock with the owner's evidence merged in
    /// ([`RingClient::publish_roster_start_fenced`]) while this Connector's state is held,
    /// so no observation lands between the check and the enqueue. Neither lock is held
    /// while waiting for the Relay's answer. A refusal by the fence is `Err(Roster)`.
    pub fn publish_fenced_until(
        &self,
        next: &SignedRoster,
        until: Instant,
        cancel: Option<&AtomicBool>,
    ) -> Result<(), RingError> {
        self.publish_admitted_until(next, until, cancel, None)
    }

    /// [`Connector::publish_fenced_until`] where every enqueue also needs a fresh admission:
    /// `admit` runs before each upload attempt (the first and every retry after a lost
    /// connection), outside every lock, and answers until when an enqueue is allowed (or
    /// refuses, which ends the publication with its error). That moment is checked again
    /// under this Connector's state lock right before the enqueue; past it the attempt asks
    /// again. An agent's removal is admitted by its Daemon this way (slice 6, Sol F2).
    pub fn publish_admitted_until(
        &self,
        next: &SignedRoster,
        until: Instant,
        cancel: Option<&AtomicBool>,
        admit: Option<&dyn Fn() -> Result<Instant, RingError>>,
    ) -> Result<(), RingError> {
        let cancelled = || cancel.is_some_and(|c| c.load(Ordering::Acquire));
        let halted = || cancelled() || lock(&self.inner.st).stop.is_some();
        let closed = || RingError::Closed(CloseReason::Local);
        let mut kicked = false;
        let mut last: Option<RingError> = None;
        loop {
            if halted() {
                return Err(closed());
            }
            // The owner's fence, even with no connection: never wait to upload a candidate
            // the owner already refuses.
            let c = {
                let st = lock(&self.inner.st);
                owner_fence(&st.chain, next)?;
                st.client.clone().filter(|c| !c.is_closed())
            };
            match c {
                Some(c) if holds(&c, next) => {
                    return if halted() { Err(closed()) } else { Ok(()) };
                }
                Some(c) => {
                    if Instant::now() >= until {
                        return Err(last.unwrap_or_else(closed));
                    }
                    let lease = match admit {
                        Some(a) => Some(a()?.min(until)),
                        None => None,
                    };
                    let ticket = {
                        let st = lock(&self.inner.st);
                        owner_fence(&st.chain, next)?;
                        if lease.is_some_and(|l| Instant::now() >= l) {
                            // Admitted too long ago: ask again, nothing enqueued.
                            None
                        } else {
                            Some(c.publish_roster_start_fenced(next, &st.chain))
                        }
                    };
                    let Some(ticket) = ticket else {
                        continue;
                    };
                    let r = ticket.and_then(|t| t.wait_until(until, || halted() || c.is_closed()));
                    if halted() {
                        return Err(closed());
                    }
                    match r {
                        Ok(()) => return Ok(()),
                        Err(_) if holds(&c, next) => return Ok(()),
                        Err(e) if self.retryable(&e, next) => last = Some(e),
                        Err(e) => return Err(e),
                    }
                }
                None => {
                    if !kicked {
                        kicked = true;
                        self.kick();
                    }
                }
            }
            if Instant::now() >= until {
                return Err(last.unwrap_or_else(closed));
            }
            let left = until.saturating_duration_since(Instant::now());
            std::thread::sleep(left.min(Duration::from_millis(25)));
        }
    }

    /// Whether [`Connector::publish_until`] tries again after `e`: the connection was lost
    /// or the answer did not come, the Relay holds a newer version this client has not seen
    /// yet (the local check then decides), or the client lacks versions before `next` that
    /// the worker publishes in order (only when `next` is in the trusted chain).
    fn retryable(&self, e: &RingError, next: &SignedRoster) -> bool {
        match e {
            RingError::Closed(_) | RingError::Timeout => true,
            RingError::Relay {
                code: ErrorCode::RosterStale,
                ..
            } => true,
            RingError::Roster(RosterError::Gap) => lock(&self.inner.st)
                .chain
                .get(next.version())
                .is_some_and(|r| r.token() == next.token()),
            _ => false,
        }
    }

    /// Sends one envelope on the current connection. `Err(Backpressure)` when its queue is
    /// full, `Err(Closed)` when not connected. Delivery failures come back as
    /// [`ConnectorEvents::error`].
    pub fn send(&self, to: &SignKey, payload: &[u8]) -> Result<(), RingError> {
        let c = lock(&self.inner.st).client.clone();
        match c {
            Some(c) if !c.is_closed() => c.send(to, payload),
            _ => Err(RingError::Closed(CloseReason::Local)),
        }
    }

    /// What the current connection's Relay lists in `welcome.caps`; `None` while not
    /// connected.
    pub fn relay_caps(&self) -> Option<Vec<String>> {
        let c = lock(&self.inner.st).client.clone()?;
        (!c.is_closed()).then(|| c.relay_caps())
    }

    /// The current connection's generation: it changes with every new connection. `None`
    /// while not connected.
    pub fn connection(&self) -> Option<u64> {
        let st = lock(&self.inner.st);
        st.client
            .as_ref()
            .filter(|c| !c.is_closed())
            .map(|_| st.gen)
    }

    /// A Mobile entering or leaving the foreground: sent now if connected, and again on
    /// every connection from now on. Never blocks.
    pub fn set_foreground(&self, foreground: bool) {
        let c = {
            let mut st = lock(&self.inner.st);
            st.foreground = Some(foreground);
            st.client.clone()
        };
        if let Some(c) = c.filter(|c| !c.is_closed()) {
            let _ = c.set_foreground(foreground);
        }
    }

    /// Asks the Relay to forward one push (see [`RingClient::push`]); `Err(Closed)` when not
    /// connected. Nothing is queued for a later connection.
    pub fn push(&self, req: &PushRequest, timeout: Duration) -> Result<(), RingError> {
        let c = lock(&self.inner.st).client.clone();
        match c {
            Some(c) if !c.is_closed() => c.push(req, timeout),
            _ => Err(RingError::Closed(CloseReason::Local)),
        }
    }

    /// [`Connector::push`] in two steps (see [`RingClient::push_start`]): never blocks.
    pub fn push_start(&self, req: &PushRequest) -> Result<Ticket, RingError> {
        let c = lock(&self.inner.st).client.clone();
        match c {
            Some(c) if !c.is_closed() => c.push_start(req),
            _ => Err(RingError::Closed(CloseReason::Local)),
        }
    }

    /// The token in the Relay's entitlement slot as the current connection last saw it (from
    /// `welcome` or a broadcast); `None` while not connected or when the slot is empty.
    pub fn entitlement(&self) -> Option<String> {
        let c = lock(&self.inner.st).client.clone()?;
        (!c.is_closed()).then(|| c.entitlement()).flatten()
    }

    /// Puts a Push Gateway entitlement token in the Ring's slot on the Relay and waits for
    /// its answer (see [`RingClient::put_entitlement`]). A Hosted Relay acknowledges a valid
    /// token that is not better than the one it holds without storing it (protocol section
    /// 12): the slot then stays as [`Connector::entitlement`] reports it. `Err(Closed)` when
    /// not connected; nothing is queued for a later connection.
    pub fn put_entitlement(&self, token: &str) -> Result<(), RingError> {
        let c = lock(&self.inner.st).client.clone();
        match c {
            Some(c) if !c.is_closed() => c.put_entitlement(token),
            _ => Err(RingError::Closed(CloseReason::Local)),
        }
    }

    /// [`Connector::put_entitlement`] in two steps: queues the `entitlement.put` on the
    /// current connection without blocking (so a caller can do it under its own locks, right
    /// after its last check) and returns the ticket its answer comes through. `Err(Closed)`
    /// when not connected.
    pub fn put_entitlement_start(&self, token: &str) -> Result<Ticket, RingError> {
        let c = lock(&self.inner.st).client.clone();
        match c {
            Some(c) if !c.is_closed() => c.put_entitlement_start(token),
            _ => Err(RingError::Closed(CloseReason::Local)),
        }
    }

    /// Probes the Relay with a counted frame without side effects (see
    /// [`RingClient::probe_start`]): `Ok` says the Relay accepts this Ring's traffic,
    /// `Err(Relay{quota})` that the Ring is over its daily quota. Never blocks; `Err(Closed)`
    /// when not connected.
    pub fn probe_start(&self) -> Result<Ticket, RingError> {
        let c = lock(&self.inner.st).client.clone();
        match c {
            Some(c) if !c.is_closed() => c.probe_start(),
            _ => Err(RingError::Closed(CloseReason::Local)),
        }
    }

    /// Whether the current connection is up and this Ring's envelopes are routed (not a
    /// limited session).
    pub fn routing(&self) -> bool {
        let c = lock(&self.inner.st).client.clone();
        c.is_some_and(|c| !c.is_closed() && !c.limited())
    }

    /// Every member of the trusted head with what the Relay says about it; `None` while not
    /// connected.
    pub fn members(&self) -> Option<Vec<MemberStatus>> {
        let c = lock(&self.inner.st).client.clone()?;
        (!c.is_closed()).then(|| c.members())
    }

    pub fn chain(&self) -> RosterChain {
        lock(&self.inner.st).chain.clone()
    }

    /// Nonblocking admission; the owner supplies its original deadline/cancellation.
    pub fn try_accepted_install(&self) -> Option<AcceptedChainGuard<'_>> {
        let state = match self.inner.st.try_lock() {
            Ok(state) => state,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        Some(AcceptedChainGuard {
            connector: self,
            state,
        })
    }

    /// Nonblocking effective-chain snapshot for bounded owner queries. Includes verified
    /// same-head terminal observations, even when the connection has since stopped.
    pub fn try_chain(&self) -> Option<RosterChain> {
        match self.inner.st.try_lock() {
            Ok(state) => Some(state.chain.clone()),
            Err(std::sync::TryLockError::Poisoned(error)) => Some(error.into_inner().chain.clone()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    pub fn state(&self) -> LinkState {
        lock(&self.inner.st).link.clone()
    }

    /// Retry now instead of waiting out the backoff (or a stop for removal). A live
    /// connection is left alone.
    pub fn kick(&self) {
        let mut st = lock(&self.inner.st);
        st.kick = true;
        self.inner.cv.notify_all();
    }

    /// Stops for good: says goodbye with `reason` if connected (a farewell's connection
    /// included), after waiting for an attempt in flight to finish (bounded by the connect
    /// timeout). Idempotent.
    pub fn stop(&self, reason: ByeReason) {
        self.stop_with(Some(reason));
    }

    /// Stops without a goodbye: the Relay reports this device unreachable.
    pub fn abandon(&self) {
        self.stop_with(None);
    }

    fn stop_with(&self, reason: Option<ByeReason>) {
        {
            let mut st = lock(&self.inner.st);
            if st.stop.is_none() {
                st.stop = Some(Stop { reason });
            }
            self.inner.cv.notify_all();
        }
        let handles: Vec<JoinHandle<()>> = [&self.thread, &self.inner.worker]
            .into_iter()
            .filter_map(|t| t.lock().unwrap_or_else(|e| e.into_inner()).take())
            .collect();
        // Each worker ends within the connect timeout (an attempt in flight) plus the
        // goodbye; past that it is left to finish on its own, fenced by the stop flag.
        let t = self.inner.base.timeouts;
        let deadline = Instant::now() + t.connect + t.bye + Duration::from_secs(1);
        while handles.iter().any(|h| !h.is_finished()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        for h in handles {
            if h.is_finished() {
                let _ = h.join();
            }
        }
    }
}

impl Drop for Connector {
    fn drop(&mut self) {
        let mut st = lock(&self.inner.st);
        if st.stop.is_none() {
            st.stop = Some(Stop { reason: None });
        }
        self.inner.cv.notify_all();
    }
}

#[cfg(all(test, feature = "test-relay"))]
mod tests {
    use super::*;
    use crate::ring::relay::contract::{config, connect, RawConn, TestRing, WAIT};
    use crate::ring::relay::test_relay::{TestRelay, TestRelayOptions};
    use crate::ring::relay::wire::{ClientFrame, RelayFrame};
    use std::sync::mpsc;

    use crate as protocol;
    mod chronology_fixture {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/recovery_chronology.rs"
        ));
    }

    // Only the socket-identity holder uses legacy TestRelay. The v2 snapshot read is
    // substituted cryptographic evidence, never claimed as Relay transport acceptance.
    fn snapshot_owner(relay: &TestRelay, f: &chronology_fixture::RecoveryChronology) -> Connector {
        let client = RingClient::connect(
            config(&relay.target(), &f.legacy, f.reader.clone()),
            super::super::contract::Recorder::new(),
        )
        .unwrap();
        let owner = Connector {
            inner: Arc::new(Connector::inner(
                ConnectorConfig::new(RingClientConfig::new(f.known.clone(), f.reader.clone())),
                Arc::new(Errors::default()),
            )),
            thread: Mutex::new(None),
        };
        lock(&owner.inner.st).client = Some(Arc::new(client));
        owner
    }

    #[test]
    fn recovery_snapshot_replays_cleanup_after_the_authorized_enroll() {
        let relay = TestRelay::start();
        let f = chronology_fixture::recovery_chronology(&relay.url());
        let owner = snapshot_owner(&relay, &f);
        let pin = super::super::ChainPin {
            version: f.known.head().version(),
            hash: f.known.head().hash(),
        };
        let accepted = owner
            .read_accepted_chain_with(&pin, |_, captured| {
                assert_eq!(captured, &pin);
                assert_eq!(owner.chain().head(), f.known.head());
                assert!(
                    owner.inner.st.try_lock().is_ok(),
                    "no state lock across snapshot read"
                );
                Ok(f.accepted.clone())
            })
            .expect("later cleanup must not forbid its earlier authorized signer");
        assert_eq!(accepted.head(), f.accepted.head());
        assert!(accepted.terminal_enrollments().contains(&f.terminal_id));
        assert!(accepted.authorized_member(&f.b.sign_key()).is_none());
        assert_eq!(
            owner.chain().head(),
            f.known.head(),
            "snapshot remains read-only"
        );
    }

    #[test]
    fn recovery_snapshot_preserves_preexisting_terminal_and_capture_fences() {
        let relay = TestRelay::start();
        let f = chronology_fixture::recovery_chronology(&relay.url());
        let owner = snapshot_owner(&relay, &f);
        let pin = super::super::ChainPin {
            version: f.known.head().version(),
            hash: f.known.head().hash(),
        };
        let wrong_pin = super::super::ChainPin {
            version: pin.version,
            hash: crate::ring::b64::encode(&[99; 32]),
        };
        assert!(owner
            .read_accepted_chain_with(&wrong_pin, |_, _| Ok(f.accepted.clone()))
            .unwrap_err()
            .to_string()
            .contains("snapshot pin mismatch"));
        lock(&owner.inner.st)
            .chain
            .observe_activity(&f.evidence)
            .unwrap();
        assert!(owner
            .read_accepted_chain_with(&pin, |_, _| Ok(f.accepted.clone()))
            .unwrap_err()
            .to_string()
            .contains("terminal-expired signer"));
        assert!(
            owner
                .read_accepted_chain_with(&pin, |_, _| {
                    lock(&owner.inner.st).gen += 1;
                    Ok(f.accepted.clone())
                })
                .is_err(),
            "stale generation must refuse even verified evidence"
        );
        assert!(
            owner
                .read_accepted_chain_with(&pin, |_, _| {
                    lock(&owner.inner.st).client = None;
                    Ok(f.accepted.clone())
                })
                .is_err(),
            "replaced socket must refuse even verified evidence"
        );
        assert_eq!(owner.chain().head(), f.known.head());
        assert!(owner.chain().authorized_member(&f.b.sign_key()).is_none());
    }

    /// The owner's same-head terminal evidence refuses a fenced candidate before any
    /// upload is attempted, even with no connection.
    #[test]
    #[cfg(feature = "test-relay")]
    fn fenced_publication_refuses_a_terminal_signer_before_upload() {
        let (chain, candidate, evidence) = super::super::client::fenced_tests::fixture();
        let k1 = crate::ring::DeviceKeys::from_seeds(&[11; 32], &[12; 32]);
        let principal = k1.sign_key();
        let pin = super::super::ChainPin {
            version: chain.head().version(),
            hash: chain.head().hash(),
        };
        let connector = Connector {
            inner: Arc::new(Connector::inner(
                ConnectorConfig::new(RingClientConfig::new(chain, Arc::new(k1))),
                Arc::new(Errors::default()),
            )),
            thread: Mutex::new(None),
        };
        // Authorized: no refusal; with no connection it only runs out of time.
        let soon = Instant::now() + Duration::from_millis(50);
        assert!(matches!(
            connector.publish_fenced_until(&candidate, soon, None),
            Err(RingError::Closed(_))
        ));
        connector
            .test_with_stable_attempt(|| {
                connector.test_observe_activity(&pin, principal, &evidence, || {})
            })
            .unwrap();
        let later = Instant::now() + Duration::from_secs(5);
        let started = Instant::now();
        let e = connector
            .publish_fenced_until(&candidate, later, None)
            .unwrap_err();
        assert!(e.to_string().contains("terminal"), "{e}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "refused at once"
        );
    }

    fn signed_same_head_terminal_fixture() -> (crate::ring::DeviceKeys, RosterChain, String) {
        use crate::ring::{
            activity::{policy_hash, ActivityEvidence, UnitActivity},
            b64,
            membership::{Enrollment, EnrollmentKind, Membership, RingPolicy, RosterChange},
            DeviceKeys,
        };
        let keys = DeviceKeys::from_seeds(&[1; 32], &[2; 32]);
        let source = DeviceKeys::from_seeds(&[3; 32], &[4; 32]);
        let g = SignedRoster::genesis(
            &keys,
            keys.noise_key(),
            "retained",
            "ws://127.0.0.1:8787",
            100,
        )
        .unwrap();
        let mut r = g.roster().clone();
        r.v = 2;
        r.version = 2;
        r.prev = Some(g.hash());
        r.issued_at = 101;
        let unit = Enrollment {
            id: b64::encode(&[7; 32]),
            kind: EnrollmentKind::LegacyDesktop,
            members: vec![keys.sign_key()],
            enrolled_at: 101,
        };
        let policy = RingPolicy {
            inactivity_seconds: Some(30),
            activity_key: source.sign_key(),
        };
        r.set_membership(&Membership {
            enrollments: vec![unit.clone()],
            retired: vec![],
            policy: policy.clone(),
            change: RosterChange::Upgrade { proofs: vec![] },
        });
        let u = r.sign(&keys).unwrap();
        let ours = RosterChain::from_chain(vec![g, u]).unwrap();
        let report = ActivityEvidence {
            ring_id: ours.ring_id().clone(),
            relay_url: r.relay_url,
            policy_head_hash: ours.head().hash(),
            policy_hash: policy_hash(&policy),
            observed_at: 140,
            units: vec![UnitActivity {
                enrollment_id: unit.id,
                member_keys: unit.members,
                online: false,
                last_active: 101,
                terminal_expired: true,
            }],
        }
        .sign(&source)
        .unwrap();
        (keys, ours, report)
    }

    #[test]
    fn same_head_terminal_evidence_merges_without_rewriting_roster() {
        let (keys, ours, report) = signed_same_head_terminal_fixture();
        let mut learned = ours.clone();
        learned.observe_activity(&report).unwrap();
        let merged =
            merge(&ours, &learned).expect("same-head evidence is a new authorization observation");
        assert_eq!(merged.head(), ours.head());
        assert!(merged.authorized_member(&keys.sign_key()).is_none());
        assert!(
            merge(&merged, &ours).is_none(),
            "an older observation cannot resurrect authority"
        );
    }

    #[test]
    fn test_activity_observation_rejects_stale_generation_without_stopping_owner() {
        let (keys, chain, token) = signed_same_head_terminal_fixture();
        let principal = keys.sign_key();
        let pin = super::super::ChainPin {
            version: chain.head().version(),
            hash: chain.head().hash(),
        };
        let connector = Connector {
            inner: Arc::new(Connector::inner(
                ConnectorConfig::new(RingClientConfig::new(chain, Arc::new(keys))),
                Arc::new(Errors::default()),
            )),
            thread: Mutex::new(None),
        };
        assert!(connector
            .test_observe_activity(&pin, principal, &token, || {
                connector.inner.abandon();
            })
            .unwrap_err()
            .to_string()
            .contains("generation changed"));
        let state = lock(&connector.inner.st);
        assert!(
            state.stop.is_none(),
            "isolate replacement-generation gate from stopped-owner gate"
        );
        assert!(state.chain.authorized_member(&principal).is_some());
        drop(state);
        connector
            .test_with_stable_attempt(|| {
                connector.test_observe_activity(&pin, principal, &token, || {})
            })
            .unwrap();
        assert!(
            connector.chain().authorized_member(&principal).is_none(),
            "fresh verified capture after controlled transition must deliver"
        );
    }

    #[derive(Default)]
    struct Errors(Mutex<Vec<(ErrorCode, Option<SignKey>)>>);

    impl ConnectorEvents for Errors {
        fn error(&self, code: &ErrorCode, to: Option<SignKey>) {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((code.clone(), to));
        }
    }

    /// A stop asked for while a connect refused for quota is about to be reported: the
    /// report is fenced off, and nothing about the quota comes during the stop either.
    #[test]
    fn a_stop_while_a_quota_report_is_held_reports_nothing() {
        let r = TestRelay::start_with(TestRelayOptions {
            auth_timeout: Duration::from_millis(500),
            quota_frames_per_day: Some(8),
            ..TestRelayOptions::default()
        });
        let mut ring = TestRing::new(&r.url());
        // The Relay is ahead of the Daemon's chain, so its connect asks for version 3 …
        let (desk, _) = connect(&r.target(), &ring.chain, ring.desktop.clone());
        let v3 = ring.next(|_| {});
        desk.publish_roster(&v3).unwrap();
        // … and the Ring's quota is used up, so the Relay refuses that.
        let mut m = RawConn::login(&r.target(), &ring.chain, &*ring.mobile);
        let mut refused = false;
        for id in 1..=100 {
            m.send(&ClientFrame::RosterGet { id, since: 3 }.encode())
                .unwrap();
            if let Some(RelayFrame::Error {
                code: ErrorCode::Quota,
                ..
            }) = m.frame(WAIT)
            {
                refused = true;
                break;
            }
        }
        assert!(refused, "the quota was never reached");

        let (held_tx, held_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let mut cc = ConnectorConfig::new(config(&r.target(), &ring.up_to(2), ring.daemon.clone()));
        cc.backoff_unit = Duration::from_secs(30);
        let rec = Arc::new(Errors::default());
        let inner = Connector::inner(cc, rec.clone());
        *inner.before_quota.lock().unwrap() = Some(Box::new(move || {
            let _ = held_tx.send(());
            let _ = go_rx.recv_timeout(WAIT);
        }));
        let c = Connector::launch(inner).unwrap();
        held_rx
            .recv_timeout(WAIT)
            .expect("the worker reaches the quota report");
        // The stop is asked for while the worker is held right before the report.
        {
            let mut st = lock(&c.inner.st);
            st.stop = Some(Stop {
                reason: Some(ByeReason::quit()),
            });
            c.inner.cv.notify_all();
        }
        go_tx.send(()).unwrap();
        c.stop(ByeReason::quit());
        assert_eq!(c.state(), LinkState::Stopped { error: None });
        let errors = rec.0.lock().unwrap().clone();
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[derive(Default)]
    struct Quotas(Mutex<Vec<String>>);

    impl ConnectorEvents for Quotas {
        fn quota(&self, relay: &str, _to: Option<SignKey>) {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(relay.to_string());
        }
        fn accepted(&self) {
            self.0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push("accepted".into());
        }
    }

    /// A quota refusal of a current attempt whose Relay the trusted head no longer names (it
    /// arrived after a Relay change, before the worker abandoned the attempt) is not
    /// reported; one about the head's Relay is, with that Relay.
    #[test]
    fn a_quota_refusal_from_a_relay_the_head_no_longer_names_is_dropped() {
        let ring = TestRing::new("ws://127.0.0.1:1");
        let rec = Arc::new(Quotas::default());
        let cc = ConnectorConfig::new(RingClientConfig::new(
            ring.chain.clone(),
            ring.desktop.clone(),
        ));
        let inner = Arc::new(Connector::inner(cc, rec.clone()));
        let attempt = |dialed: &str| Attempt {
            inner: Arc::downgrade(&inner),
            gen: lock(&inner.st).gen,
            dialed: dialed.to_string(),
        };
        let old = attempt("ws://127.0.0.1:2");
        old.error(ErrorCode::Quota, None, None);
        old.accepted();
        inner.report_quota(old.gen, &old.dialed);
        assert!(rec.0.lock().unwrap().is_empty());
        let ours = attempt("ws://127.0.0.1:1");
        ours.error(ErrorCode::Quota, None, None);
        assert_eq!(*rec.0.lock().unwrap(), vec!["ws://127.0.0.1:1".to_string()]);
    }
}

/// A frozen proposal belongs to one authenticated creator connection. Unlike ordinary
/// Connector publication this lane never reconnects, rebases, or stages a candidate.
pub struct ProposalConnection {
    inner: Weak<Inner>,
    generation: u64,
    client: Arc<RingClient>,
    predecessor: SignedRoster,
    frozen: Mutex<Option<crate::ring::Roster>>,
    grant: Mutex<Option<super::proposal::ProposalHandle>>,
    created: std::sync::atomic::AtomicBool,
    published: std::sync::atomic::AtomicBool,
    published_token: Mutex<Option<String>>,
}

impl Connector {
    /// Coordinate a positive observation with actual attempt transitions. The caller
    /// still runs all observation verification; no network or stop/join is allowed here.
    #[cfg(feature = "test-relay")]
    #[doc(hidden)]
    pub fn test_with_stable_attempt<T>(
        &self,
        observe: impl FnOnce() -> Result<T, RingError>,
    ) -> Result<T, RingError> {
        self.test_coordinate_attempt(None, observe)
    }

    /// Request a real worker-attempt transition, then freshly verify exactly once at
    /// a coordinated current generation. A refused observation is never retried.
    #[cfg(feature = "test-relay")]
    #[doc(hidden)]
    pub fn test_with_next_attempt<T>(
        &self,
        observe: impl FnOnce() -> Result<T, RingError>,
    ) -> Result<T, RingError> {
        let previous = lock(&self.inner.st).gen;
        self.kick();
        self.test_coordinate_attempt(Some(previous), observe)
    }

    #[cfg(feature = "test-relay")]
    fn test_coordinate_attempt<T>(
        &self,
        previous: Option<u64>,
        observe: impl FnOnce() -> Result<T, RingError>,
    ) -> Result<T, RingError> {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if Instant::now() >= until {
                return Err(RingError::Timeout);
            }
            let attempt = match self.inner.test_attempt_gate.try_lock() {
                Ok(guard) => Some(guard),
                Err(std::sync::TryLockError::Poisoned(error)) => Some(error.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => None,
            };
            if let Some(_attempt) = attempt {
                let ready = match previous {
                    None => true,
                    Some(previous) => {
                        let state = lock(&self.inner.st);
                        if state.stop.is_some() {
                            return Err(RingError::Closed(CloseReason::Local));
                        }
                        state.gen != previous
                    }
                };
                if ready {
                    return observe();
                }
            }
            std::thread::yield_now();
        }
    }

    /// Deliver verified same-head activity through the normal generation-fenced owner
    /// observation path. Test support only; never a production observation ingress.
    #[cfg(feature = "test-relay")]
    #[doc(hidden)]
    pub fn test_observe_activity(
        &self,
        pin: &super::ChainPin,
        principal: SignKey,
        token: &str,
        before_apply: impl FnOnce(),
    ) -> Result<(), RingError> {
        let (mut chain, generation) = {
            let state = lock(&self.inner.st);
            if state.stop.is_some()
                || principal != self.inner.base.signer.sign_key()
                || state.chain.head().version() != pin.version
                || state.chain.head().hash() != pin.hash
            {
                return Err(RingError::Invalid("test activity owner/pin changed".into()));
            }
            (state.chain.clone(), state.gen)
        };
        chain.observe_activity(token)?;
        before_apply();
        {
            let state = lock(&self.inner.st);
            if state.stop.is_some() || state.gen != generation || state.chain.head() != chain.head()
            {
                return Err(RingError::Invalid(
                    "test activity owner generation changed".into(),
                ));
            }
        }
        Attempt {
            inner: Arc::downgrade(&self.inner),
            gen: generation,
            dialed: chain.head().roster().relay_url.clone(),
        }
        .chain(&chain);
        Ok(())
    }

    /// Read-only recovery on the normal owner's existing socket. Never stages a chain,
    /// creates a proposal, or opens a competing connection with the same identity.
    pub fn read_accepted_chain(&self, pin: &super::ChainPin) -> Result<RosterChain, RingError> {
        self.read_accepted_chain_with(pin, |client, pin| client.read_accepted_chain(pin))
    }

    fn read_accepted_chain_with(
        &self,
        pin: &super::ChainPin,
        read: impl FnOnce(&RingClient, &super::ChainPin) -> Result<RosterChain, RingError>,
    ) -> Result<RosterChain, RingError> {
        let (client, generation) = {
            let st = lock(&self.inner.st);
            if st.stop.is_some() {
                return Err(RingError::Closed(CloseReason::Local));
            }
            let client = st
                .client
                .as_ref()
                .filter(|c| !c.is_closed())
                .cloned()
                .ok_or(RingError::Closed(CloseReason::Local))?;
            (client, st.gen)
        };
        let accepted = read(&client, pin)?;
        let st = lock(&self.inner.st);
        if st.stop.is_some()
            || st.gen != generation
            || !st.client.as_ref().is_some_and(|c| Arc::ptr_eq(c, &client))
        {
            return Err(RingError::Closed(CloseReason::Local));
        }
        if accepted
            .get(pin.version)
            .is_none_or(|r| r.hash() != pin.hash)
        {
            return Err(RingError::Invalid("accepted snapshot pin mismatch".into()));
        }
        let mut current = st.chain.extended(accepted.versions())?.0;
        current.merge_terminal_from(&accepted);
        Ok(current)
    }

    pub fn proposal_connection(&self) -> Result<ProposalConnection, RingError> {
        let st = lock(&self.inner.st);
        let client = st
            .client
            .as_ref()
            .filter(|c| !c.is_closed())
            .ok_or(RingError::Closed(CloseReason::Local))?;
        if st.stop.is_some()
            || client.roster().hash() != st.chain.head().hash()
            || !st
                .chain
                .authorized_member(&self.inner.base.signer.sign_key())
                .is_some_and(|m| approver_role(m.role))
        {
            return Err(RingError::Invalid(
                "proposal connection is not at the accepted head".into(),
            ));
        }
        Ok(ProposalConnection {
            inner: Arc::downgrade(&self.inner),
            generation: st.gen,
            client: client.clone(),
            predecessor: st.chain.head().clone(),
            frozen: Mutex::new(None),
            grant: Mutex::new(None),
            created: std::sync::atomic::AtomicBool::new(false),
            published: std::sync::atomic::AtomicBool::new(false),
            published_token: Mutex::new(None),
        })
    }
}

impl ProposalConnection {
    pub fn predecessor(&self) -> &SignedRoster {
        &self.predecessor
    }
    /// Read back this exact candidate on the captured creator socket after publication.
    /// A replacement connection or a different signed token is not a recovery anchor.
    pub fn read_accepted(&self, signed: &SignedRoster) -> Result<RosterChain, RingError> {
        let inner = self
            .inner
            .upgrade()
            .ok_or(RingError::Closed(CloseReason::Local))?;
        {
            let state = lock(&inner.st);
            if !self.published.load(std::sync::atomic::Ordering::Acquire)
                || state.stop.is_some()
                || state.gen != self.generation
                || !state
                    .client
                    .as_ref()
                    .is_some_and(|client| Arc::ptr_eq(client, &self.client))
                || self.client.is_closed()
            {
                return Err(RingError::Invalid(
                    "proposal creator connection ended; reconcile instead".into(),
                ));
            }
        }
        if self
            .published_token
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_deref()
            != Some(signed.token())
        {
            return Err(RingError::Invalid(
                "accepted read is not this exact published candidate".into(),
            ));
        }
        self.client.read_accepted_chain(&super::ChainPin {
            version: signed.version(),
            hash: signed.hash(),
        })
    }

    fn current(&self) -> Result<(), RingError> {
        let inner = self
            .inner
            .upgrade()
            .ok_or(RingError::Closed(CloseReason::Local))?;
        let st = lock(&inner.st);
        if st.stop.is_some()
            || st.gen != self.generation
            || self.client.is_closed()
            || !st
                .client
                .as_ref()
                .is_some_and(|c| Arc::ptr_eq(c, &self.client))
            || st.chain.head().hash() != self.predecessor.hash()
            || self.client.roster().hash() != self.predecessor.hash()
            || !st
                .chain
                .authorized_member(&inner.base.signer.sign_key())
                .is_some_and(|m| approver_role(m.role))
        {
            return Err(RingError::Invalid(
                "proposal creator connection or predecessor changed".into(),
            ));
        }
        Ok(())
    }

    /// Revalidate the captured creator/head after a local wait, before proof release.
    pub fn check_current(&self) -> Result<(), RingError> {
        self.current()
    }

    /// Local Upgrade/completion has no pairing transcript or Worker proposal grant. Freeze its
    /// exact unsigned successor on the same authorized creator connection instead.
    pub fn freeze_completion(&self, proposal: &crate::ring::Roster) -> Result<(), RingError> {
        self.current()?;
        if !matches!(
            proposal.membership()?.change,
            crate::ring::membership::RosterChange::CompleteComputer { .. }
                | crate::ring::membership::RosterChange::Upgrade { .. }
        ) {
            return Err(RingError::Invalid(
                "not local Upgrade or Computer completion".into(),
            ));
        }
        crate::ring::membership::verify_local_proposal(Some(&self.predecessor), proposal)?;
        let inner = self
            .inner
            .upgrade()
            .ok_or(RingError::Closed(CloseReason::Local))?;
        if proposal.signed_by != inner.base.signer.sign_key()
            || self.created.swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return Err(RingError::Invalid(
                "completion creator mismatch or already frozen".into(),
            ));
        }
        *self.frozen.lock().unwrap_or_else(|e| e.into_inner()) = Some(proposal.clone());
        Ok(())
    }

    pub fn create(
        &self,
        intent: &crate::ring::pairing::adoption::AdoptionIntent,
        final_noise_hash: [u8; 32],
        proposal: &crate::ring::Roster,
    ) -> Result<super::proposal::ProposalHandle, RingError> {
        self.current()?;
        intent
            .validate()
            .map_err(|e| RingError::Invalid(e.to_string()))?;
        intent
            .target
            .matches_proposal(proposal)
            .map_err(|e| RingError::Invalid(e.to_string()))?;
        let inner = self
            .inner
            .upgrade()
            .ok_or(RingError::Closed(CloseReason::Local))?;
        if proposal.signed_by != inner.base.signer.sign_key() {
            return Err(RingError::Invalid(
                "proposal signer is not the captured creator".into(),
            ));
        }
        if self.created.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return Err(RingError::Invalid("proposal creation is one-shot".into()));
        }
        *self.frozen.lock().unwrap_or_else(|e| e.into_inner()) = Some(proposal.clone());
        let result = self.client.create_proposal(
            intent.operation.clone(),
            intent.target.principal().sign_key,
            final_noise_hash,
            intent.expires_at,
            proposal,
        );
        match result {
            Ok(handle) => {
                if let Err(error) = self.current() {
                    let _ = self.client.cancel_proposal(&handle);
                    return Err(error);
                }
                *self.grant.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle.clone());
                Ok(handle)
            }
            Err(error) => {
                // A lost create reply does not reveal a grant to cancel. Ending precisely
                // its creator connection invalidates it; never guess/retry another create.
                self.client.shutdown();
                Err(error)
            }
        }
    }

    pub fn cancel(&self, handle: &super::proposal::ProposalHandle) -> Result<(), RingError> {
        // Cleanup deliberately uses the old captured client, not a replacement connection.
        if self
            .grant
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            != Some(handle)
        {
            return Err(RingError::Invalid(
                "not this operation's proposal grant".into(),
            ));
        }
        self.client.cancel_proposal(handle)
    }

    pub fn publish_once(&self, next: &SignedRoster) -> Result<(), RingError> {
        self.publish_once_classified(next)
            .map_err(PublishFailure::into_error)
    }

    /// [`Self::publish_once`], telling whether a failure happened before the candidate could
    /// reach the Relay ([`PublishFailure::NotSent`]: proven nothing published by this call)
    /// or at/after the send boundary ([`PublishFailure::MaybeSent`]: outcome unknown).
    pub fn publish_once_classified(&self, next: &SignedRoster) -> Result<(), PublishFailure> {
        let not_sent = PublishFailure::NotSent;
        self.current().map_err(not_sent)?;
        if !self.created.load(std::sync::atomic::Ordering::Acquire)
            || next.roster().prev != Some(self.predecessor.hash())
            || next.version() != self.predecessor.version() + 1
        {
            return Err(not_sent(RingError::Invalid(
                "publication is not the frozen proposal successor".into(),
            )));
        }
        let mut unsigned = next.roster().clone();
        let mut membership = unsigned.membership().map_err(|e| not_sent(e.into()))?;
        let proofs = match &mut membership.change {
            crate::ring::membership::RosterChange::Enroll { proofs, .. }
            | crate::ring::membership::RosterChange::CompleteComputer { proofs, .. }
            | crate::ring::membership::RosterChange::Upgrade { proofs } => proofs,
            _ => {
                return Err(not_sent(RingError::Invalid(
                    "publication must be frozen adoption".into(),
                )))
            }
        };
        proofs.clear();
        unsigned.set_membership(&membership);
        if self
            .frozen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            != Some(&unsigned)
        {
            return Err(not_sent(RingError::Invalid(
                "publication differs from frozen proposal".into(),
            )));
        }
        crate::ring::verify_successor(&self.predecessor, next).map_err(|e| not_sent(e.into()))?;
        if self
            .published
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            // An earlier call may already have sent it.
            return Err(PublishFailure::MaybeSent(RingError::Invalid(
                "proposal publication is one-shot; reconcile instead".into(),
            )));
        }
        *self
            .published_token
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(next.token().into());
        self.client
            .publish_roster(next)
            .map_err(PublishFailure::MaybeSent)
    }
}

/// Why [`ProposalConnection::publish_once_classified`] failed, relative to the send boundary.
#[derive(Debug)]
pub enum PublishFailure {
    /// Refused before the candidate was handed to the socket: nothing was sent.
    NotSent(RingError),
    /// The candidate was (or may have been) handed to the Relay: the outcome is unknown.
    MaybeSent(RingError),
}
impl PublishFailure {
    pub fn into_error(self) -> RingError {
        match self {
            Self::NotSent(e) | Self::MaybeSent(e) => e,
        }
    }
}
