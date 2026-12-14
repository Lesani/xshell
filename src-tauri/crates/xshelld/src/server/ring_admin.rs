//! Ring administration by agents (ADR-0023, slice 6, #178). A Daemon cannot enroll devices
//! or remove active ones: an agent's `ring-*` operation is checked here (Control, limits)
//! and carried out by this machine's own Desktop on the local socket
//! (`desktop.ring-admin`), through the paths its UI uses.
//!
//! - Which Desktop: a Desktop-role connection whose hello lists `ring.admin` and that is this
//!   machine's own ([`eligible`]): on Linux and Windows an identified local process that is
//!   not `xshelld` (never the SSH bridge), of this user, outside every Terminal; on macOS the
//!   app that started this Daemon. The owning one first, then the newest. One that answers
//!   `not_owner` (another window owns the Ring connection) passes to the next, once each.
//! - Every request is signed with this Host's Ring device key over a nonce the Desktop gave
//!   for that operation on that connection (R1); results are accepted from the connection
//!   asked, for that operation, of the kind expected, once (R2).
//! - A removal waits for a person: [`Removals`] holds it beside the requester's record
//!   (`RequestedRight::RingRemove`) until a Desktop grants it, a person declines it, or it
//!   expires. The grant claims it atomically, and the Desktop asks again right before it
//!   publishes the Roster (`desktop.ring-admin-check`, R3).
//!
//! Device Code words are never logged, echoed or kept: they travel in the request and are
//! wiped with it.

use super::conn::Ingress;
use super::outbox::Outbox;
use super::registry::{now_ms, Daemon, Registry};
use super::rights_caller::Caller;
use super::role::{self, Role};
use super::terminal::Terminal;
use super::transport::Stream;
use super::ConnId;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_protocol::agent_control::{
    AgentError, AnsweredOutcome, ErrorCode, OutcomeState, RequestState, RequestedRight,
    RightRequest, RightsChange,
};
use xshell_protocol::msg::ServerMsg;
use xshell_protocol::ring_admin::{
    signed_bytes, RemovalError, RemovalMember, RemovalPhase, RemovalResume, RemovalState,
    RingAdminAuth, RingAdminOutcome, RingAdminRequest, RingStatusView,
    APPROVE_FAILURES_PER_DAEMON_MINUTE, APPROVE_FAILURES_PER_TERMINAL, REMOVAL_REASON_MAX_CHARS,
    REMOVAL_WAIT_DEFAULT_S, REMOVAL_WAIT_MAX_S, REQUEST_TTL_MS,
};

fn err(code: ErrorCode, message: impl Into<String>) -> AgentError {
    AgentError::new(code, message)
}

/// Ended removals are kept this long for `ring-removal`.
/// How long a positive `desktop.ring-admin-check` lets the Desktop enqueue the removal's
/// publication (Sol F2).
pub(crate) const CHECK_LEASE_MS: u64 = 1_500;
const ENDED_KEEP: Duration = Duration::from_secs(3600);
/// At most this many removals are remembered.
const REMOVALS_MAX: usize = 256;
/// How long a Terminal is `rate_limited` after too many refused codes.
const FAILURE_BLOCK: Duration = Duration::from_secs(600);

// ── Which Desktop ───────────────────────────────────────────────────────

/// Whether a Desktop-role connection is this machine's own Desktop, which may be asked to
/// carry out an agent's Ring operation (D1, R2, R5).
pub(crate) fn eligible(
    d: &Daemon,
    reg: &Registry,
    ingress: Ingress,
    pid: Option<u32>,
    sock: &Stream,
) -> bool {
    let local = match ingress {
        Ingress::Relay => false,
        // A test's in-process connection stands for the local socket with the pid the
        // transport reported; the embedding program (no pid) is not a Desktop window.
        Ingress::InProcess => pid.is_some(),
        // Where executables are read, the SSH bridge and unidentified processes are
        // `Bridged`: never asked. Where they are not (macOS) every local connection is
        // `Bridged`, and only the app that started this Daemon is asked.
        Ingress::LocalOrSsh => true,
        Ingress::Bridged => !super::rights_caller::OBSERVES,
    };
    if !local || !same_user(sock, ingress) {
        return false;
    }
    super::rights_person::check(d, reg, ingress, pid).is_ok()
}

/// On Linux, the peer process runs as this Daemon's user.
fn same_user(sock: &Stream, ingress: Ingress) -> bool {
    #[cfg(target_os = "linux")]
    {
        if ingress == Ingress::InProcess {
            return true;
        }
        super::peer::peer_cred(sock).is_some_and(|(_, uid)| uid == unsafe { libc::geteuid() })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (sock, ingress);
        true
    }
}

/// The Desktops to ask, in order: the owning one first, then the newest.
fn candidates(d: &Daemon) -> Vec<(ConnId, Arc<Outbox>)> {
    let reg = d.reg.lock().unwrap();
    let mut c: Vec<(bool, ConnId, Arc<Outbox>)> = reg
        .conns
        .iter()
        .filter(|(_, p)| p.ring_admin && p.role == Role::Desktop)
        .map(|(id, p)| (p.owner, *id, p.ob.clone()))
        .collect();
    c.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    c.into_iter().map(|(_, id, ob)| (id, ob)).collect()
}

// ── Asking the Desktop ──────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Want {
    Nonce,
    Answer(&'static str),
}

struct Ask {
    conn: ConnId,
    want: Want,
    outcome: Option<RingAdminOutcome>,
    /// The connection ended.
    gone: bool,
}

#[derive(Default)]
struct ApproveLimits {
    /// Refused codes per Terminal, and until when one is blocked.
    failures: HashMap<Uuid, VecDeque<Instant>>,
    blocked: HashMap<Uuid, Instant>,
    /// Refused codes of the whole Daemon.
    daemon: VecDeque<Instant>,
}

/// The Daemon's state for agents' Ring operations.
#[derive(Default)]
pub(crate) struct RingAdmin {
    asks: Mutex<HashMap<Uuid, Ask>>,
    cv: Condvar,
    approve: Mutex<ApproveLimits>,
    /// One approval at a time per Daemon.
    approving: AtomicBool,
    removals: Mutex<HashMap<Uuid, Removal>>,
    removals_cv: Condvar,
    expiry: AtomicBool,
}

enum Waited {
    Outcome(RingAdminOutcome),
    Gone,
    Timeout,
}

impl RingAdmin {
    fn register(&self, op: Uuid, conn: ConnId, want: Want) {
        self.asks.lock().unwrap().insert(
            op,
            Ask {
                conn,
                want,
                outcome: None,
                gone: false,
            },
        );
    }

    fn wait(&self, op: Uuid, until: Instant, cancel: &AtomicBool) -> Waited {
        let mut asks = self.asks.lock().unwrap();
        loop {
            let Some(a) = asks.get_mut(&op) else {
                return Waited::Gone;
            };
            if let Some(o) = a.outcome.take() {
                asks.remove(&op);
                return Waited::Outcome(o);
            }
            if a.gone {
                asks.remove(&op);
                return Waited::Gone;
            }
            let now = Instant::now();
            if now >= until || cancel.load(Ordering::SeqCst) {
                asks.remove(&op);
                return Waited::Timeout;
            }
            let step = (until - now).min(Duration::from_millis(250));
            asks = self.cv.wait_timeout(asks, step).unwrap().0;
        }
    }
}

/// `desktop.ring-admin-result`: accepted only from the connection asked, for that op, of
/// the kind expected, once (R2).
pub(crate) fn result(
    d: &Daemon,
    conn: ConnId,
    op: Uuid,
    outcome: RingAdminOutcome,
) -> Result<(), String> {
    let ra = &d.agent_ops.ring_admin;
    let mut asks = ra.asks.lock().unwrap();
    let Some(a) = asks.get_mut(&op) else {
        return Err("not_found: no such operation is waiting".into());
    };
    if a.conn != conn {
        crate::log!(
            "WARN",
            "ring-admin op={op}: a result from conn {conn}, which was not asked; ignored"
        );
        return Err("not_found: no such operation is waiting".into());
    }
    let fits = match a.want {
        Want::Nonce => matches!(outcome, RingAdminOutcome::Nonce { .. }),
        Want::Answer(kind) => {
            matches!(outcome, RingAdminOutcome::Refused { .. }) || outcome.kind() == kind
        }
    };
    if !fits || a.outcome.is_some() || a.gone {
        return Err("bad_request: not the answer this operation waits for".into());
    }
    a.outcome = Some(outcome);
    ra.cv.notify_all();
    Ok(())
}

/// Connection `conn` ended: what it was asked ends without its answer.
pub(crate) fn closed(d: &Daemon, conn: ConnId) {
    let ra = &d.agent_ops.ring_admin;
    let mut asks = ra.asks.lock().unwrap();
    let mut any = false;
    for a in asks.values_mut().filter(|a| a.conn == conn) {
        a.gone = true;
        any = true;
    }
    if any {
        ra.cv.notify_all();
    }
}

/// The answer kind that carries out `req`.
fn answer_kind(req: &RingAdminRequest) -> &'static str {
    match req {
        RingAdminRequest::Status => "status",
        RingAdminRequest::Approve { .. } => "approved",
        RingAdminRequest::Remove { .. } => "removed",
        RingAdminRequest::Update { .. } => "updates",
    }
}

fn push(ob: &Outbox, m: &ServerMsg) -> bool {
    match xshell_protocol::msg::encode_msg(m, None) {
        Ok(f) => {
            ob.push_control(f.into());
            true
        }
        Err(_) => false,
    }
}

/// Whether some Desktop could be asked.
pub(crate) fn has_desktop(d: &Daemon) -> bool {
    !candidates(d).is_empty()
}

fn no_desktop() -> AgentError {
    err(
        ErrorCode::NoDesktop,
        "no xshell app runs on this Host; run this on a Host where the xshell app runs, or open \
         xshell here",
    )
}

/// Ask this machine's Desktop to carry out `req` within `wait`. `dispatched(op)` runs right
/// before the signed request is sent under `op`; its error ends the ask, nothing sent. After dispatch a lost answer is
/// `uncertain` (the action may have happened), except for `status`.
pub(crate) fn ask(
    d: &Arc<Daemon>,
    req: &RingAdminRequest,
    wait: Duration,
    cancel: &AtomicBool,
    dispatched: &dyn Fn(Uuid) -> Result<(), AgentError>,
) -> Result<RingAdminOutcome, AgentError> {
    let ra = &d.agent_ops.ring_admin;
    let t0 = Instant::now();
    let until = t0 + wait;
    let kind = req.kind();
    let cands = candidates(d);
    if cands.is_empty() {
        return Err(no_desktop());
    }
    let mut last_unavailable = false;
    for (conn, ob) in cands {
        if Instant::now() >= until || cancel.load(Ordering::SeqCst) {
            break;
        }
        let op = Uuid::new_v4();
        // One: a nonce of this Desktop for this operation.
        ra.register(op, conn, Want::Nonce);
        if !push(&ob, &ServerMsg::DesktopRingAdminNonce { op }) {
            ra.asks.lock().unwrap().remove(&op);
            continue;
        }
        let nonce_until = until.min(Instant::now() + d.cfg.ring_admin_wait.nonce);
        let nonce = match ra.wait(op, nonce_until, cancel) {
            Waited::Outcome(RingAdminOutcome::Nonce { nonce }) => nonce,
            _ => continue,
        };
        // Two: the request, signed over it (R1).
        let left = until.saturating_duration_since(Instant::now());
        let expires_at_ms = now_ms() + (left.as_millis() as u64).min(REQUEST_TTL_MS);
        let signed = d
            .ring
            .sign_ring_admin(&|ring| signed_bytes(&op, req, ring, &nonce, expires_at_ms));
        let (key, sig, ring) = match signed {
            Ok(s) => s,
            Err(e) => {
                return Err(err(
                    ErrorCode::NotInRing,
                    format!("this Host cannot sign for a Ring: {e}"),
                ))
            }
        };
        ra.register(op, conn, Want::Answer(answer_kind(req)));
        if let Err(e) = dispatched(op) {
            ra.asks.lock().unwrap().remove(&op);
            return Err(e);
        }
        let sent = push(
            &ob,
            &ServerMsg::DesktopRingAdmin {
                op,
                request: req.clone(),
                auth: RingAdminAuth {
                    ring,
                    nonce,
                    expires_at_ms,
                    key,
                    sig,
                },
            },
        );
        let w = if sent {
            ra.wait(op, until, cancel)
        } else {
            ra.asks.lock().unwrap().remove(&op);
            Waited::Gone
        };
        let outcome = match w {
            // Another window owns the Ring connection, or this connection has no handler
            // (another link of a Desktop process): the next one, nothing was done.
            Waited::Outcome(RingAdminOutcome::Refused { code, .. })
                if code == "not_owner" || code == "unavailable" =>
            {
                audit(op, kind, conn, &code, t0);
                last_unavailable = code == "unavailable";
                continue;
            }
            Waited::Outcome(o) => o,
            Waited::Gone | Waited::Timeout if kind == "status" => {
                audit(op, kind, conn, "lost", t0);
                return Err(no_desktop());
            }
            Waited::Gone | Waited::Timeout => {
                audit(op, kind, conn, "uncertain", t0);
                return Err(err(
                    ErrorCode::Uncertain,
                    "the xshell app did not answer in time; it may have done it: check ring-status",
                ));
            }
        };
        let code = match &outcome {
            RingAdminOutcome::Refused { code, .. } => code.as_str(),
            _ => "ok",
        };
        audit(op, kind, conn, desktop_code(code), t0);
        return Ok(outcome);
    }
    if last_unavailable {
        return Err(refused("unavailable"));
    }
    Err(no_desktop())
}

fn audit(op: Uuid, kind: &str, conn: ConnId, outcome: &str, t0: Instant) {
    crate::log!(
        "INFO",
        "ring-admin op={op} kind={kind} conn={conn} outcome={outcome} ms={}",
        t0.elapsed().as_millis()
    );
}

/// The refusal codes a Desktop may answer; anything else is `other` (Sol F6).
const DESKTOP_CODES: &[&str] = &[
    "busy",
    "other_window",
    "finishing",
    "not_owner",
    "not_in_ring",
    "offline",
    "relay_busy",
    "uncertain",
    "conflict",
    "bad_code",
    "code_refused",
    "wrong_kind",
    "would_replace",
    "unknown_member",
    "own_host",
    "member_changed",
    "expired",
    "no_right",
    "caller_stale_run",
    "unavailable",
    "unauthenticated",
];

/// A Desktop's refusal code as logged and mapped: one of [`DESKTOP_CODES`], or `other`.
pub(crate) fn desktop_code(code: &str) -> &'static str {
    DESKTOP_CODES
        .iter()
        .find(|c| **c == code)
        .copied()
        .unwrap_or("other")
}

/// An error for the Desktop's refusal `code`: a fixed text per allowed code; the Desktop's
/// own detail text is never passed on or logged (R6, Sol F6).
pub(crate) fn refused(code: &str) -> AgentError {
    let d = |s: &str| s.to_string();
    match desktop_code(code) {
        "busy" | "other_window" | "finishing" => err(
            ErrorCode::DesktopBusy,
            d("the xshell app is busy with another change to the Ring; try again shortly"),
        ),
        "not_in_ring" => err(ErrorCode::NotInRing, d("this computer is in no Ring")),
        "offline" => err(ErrorCode::RelayOffline, d("the Relay cannot be reached")),
        "relay_busy" => err(
            ErrorCode::RelayBusy,
            d("the Relay refused more pairing attempts from this address for now; wait a minute"),
        ),
        "uncertain" => err(
            ErrorCode::Uncertain,
            d("it may or may not have happened: check ring-status"),
        ),
        "conflict" => err(
            ErrorCode::Conflict,
            d("the Ring changed meanwhile; check ring-status and try again"),
        ),
        "bad_code" => err(
            ErrorCode::BadCode,
            d("the Device Code is not eight words from the list"),
        ),
        "code_refused" => err(
            ErrorCode::CodeRefused,
            d("the code is unknown, expired, already used or closed"),
        ),
        "wrong_kind" => err(
            ErrorCode::WrongKind,
            d("the code belongs to another kind of device"),
        ),
        "would_replace" => err(
            ErrorCode::WouldReplace,
            d("the device would replace one in the Ring; approve it in Settings → Ring"),
        ),
        "unknown_member" => err(ErrorCode::UnknownMember, d("no such member in the Ring")),
        "own_host" => err(
            ErrorCode::OwnHost,
            d("this computer can't be removed by an agent; remove it in Settings → Ring"),
        ),
        "member_changed" => err(
            ErrorCode::MemberChanged,
            d("the device changed since the person approved; ask again"),
        ),
        "expired" => err(
            ErrorCode::Expired,
            d("the approval ended before it was carried out"),
        ),
        "no_right" => err(
            ErrorCode::NoRight,
            d("the requester no longer holds Control"),
        ),
        "caller_stale_run" => err(
            ErrorCode::CallerStaleRun,
            d("the requester was relaunched or closed"),
        ),
        "unavailable" => err(
            ErrorCode::NoDesktop,
            d("the xshell app on this Host cannot do this; update it"),
        ),
        "unauthenticated" => err(
            ErrorCode::Failed,
            d("the xshell app could not verify this Daemon"),
        ),
        _ => err(ErrorCode::Failed, d("the xshell app could not do it")),
    }
}

// ── Approve limits ──────────────────────────────────────────────────────

/// Holds the one approval slot while an approval runs.
pub(crate) struct Approving<'a>(&'a AtomicBool);

impl Drop for Approving<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn retry(wait: Duration) -> AgentError {
    err(
        ErrorCode::RateLimited,
        format!("retry after {} ms", wait.as_millis().max(1)),
    )
}

impl RingAdmin {
    /// Refuse an approval now: `rate_limited` after too many refused codes (of `who`, a
    /// Terminal, or of the whole Daemon), `desktop_busy` while another runs. Otherwise the
    /// slot is taken until the returned guard drops.
    pub(crate) fn admit_approve(&self, who: Option<Uuid>) -> Result<Approving<'_>, AgentError> {
        let now = Instant::now();
        {
            let mut l = self.approve.lock().unwrap();
            while l
                .daemon
                .front()
                .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60))
            {
                l.daemon.pop_front();
            }
            if l.daemon.len() >= APPROVE_FAILURES_PER_DAEMON_MINUTE as usize {
                let wait = Duration::from_secs(60).saturating_sub(now.duration_since(l.daemon[0]));
                return Err(retry(wait));
            }
            if let Some(w) = who {
                l.blocked.retain(|_, until| *until > now);
                if let Some(until) = l.blocked.get(&w) {
                    return Err(retry(until.saturating_duration_since(now)));
                }
            }
        }
        if self
            .approving
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(err(
                ErrorCode::DesktopBusy,
                "another approval is running on this Host; try again when it ends",
            ));
        }
        Ok(Approving(&self.approving))
    }

    /// A refused code (`code_refused`): counted per Terminal and per Daemon.
    pub(crate) fn approve_failed(&self, who: Option<Uuid>) {
        let now = Instant::now();
        let mut l = self.approve.lock().unwrap();
        l.daemon.push_back(now);
        if let Some(w) = who {
            let q = l.failures.entry(w).or_default();
            while q
                .front()
                .is_some_and(|t| now.duration_since(*t) >= FAILURE_BLOCK)
            {
                q.pop_front();
            }
            q.push_back(now);
            if q.len() >= APPROVE_FAILURES_PER_TERMINAL as usize {
                q.clear();
                l.blocked.insert(w, now + FAILURE_BLOCK);
            }
            if l.failures.len() > 4096 {
                l.failures.retain(|_, q| !q.is_empty());
            }
        }
    }
}

// ── Removals ────────────────────────────────────────────────────────────

/// One removal an agent asked for.
#[derive(Clone, Debug)]
struct Removal {
    id: Uuid,
    requester: Uuid,
    run: u64,
    request: Uuid,
    member: RemovalMember,
    enrollment: String,
    ring: String,
    expires_at_ms: u64,
    phase: RemovalPhase,
    version: Option<u64>,
    error: Option<RemovalError>,
    /// Once granted: the operation it is carried out under (set at dispatch) and the
    /// deadline for publication.
    op: Option<Uuid>,
    commit_by_ms: u64,
    ended: Option<Instant>,
}

impl Removal {
    fn state(&self) -> RemovalState {
        RemovalState {
            removal: self.id,
            state: self.phase,
            member: self.member.clone(),
            expires_at_ms: self.expires_at_ms,
            version: self.version,
            error: self.error.clone(),
            resume: None,
        }
    }

    fn end(&mut self, phase: RemovalPhase) {
        self.phase = phase;
        self.ended = Some(Instant::now());
    }
}

fn short(key: &str) -> &str {
    key.get(..8).unwrap_or(key)
}

/// What a person's grant claimed: carried out by [`finish_grant`].
pub(crate) type Claim = Result<GrantClaim, AgentError>;

pub(crate) struct GrantClaim {
    removal: Uuid,
    holder: Arc<Terminal>,
    /// The `ring-remove` request the person granted.
    asked: Uuid,
    request: RingAdminRequest,
}

/// `term.rights` `grant` of a removal request (R3): `None` when `change` is no grant of a
/// removal (the normal path takes it). Under the registry lock: the person-only check, the
/// request exists, is pending and not expired, its removal is claimed exactly once, the
/// requester is listed in the same run, not closing, and holds Control. A failure ends the
/// request. On success the request ends `given` and the removal is `removing`.
pub(crate) fn removal_grant(
    d: &Arc<Daemon>,
    reg: &Registry,
    role: Role,
    ingress: Ingress,
    pid: Option<u32>,
    terminal: Uuid,
    change: &RightsChange,
) -> Option<Claim> {
    let RightsChange::Grant { request, .. } = change else {
        return None;
    };
    let holder = role::listed(reg, role, &terminal).ok()?.clone();
    let rights = holder.rights();
    let req = rights.requests.iter().find(|r| r.id == *request)?;
    let RequestedRight::RingRemove { removal, .. } = &req.right else {
        return None;
    };
    let removal = *removal;
    Some(claim(d, reg, ingress, pid, &holder, req.clone(), removal))
}

fn claim(
    d: &Arc<Daemon>,
    reg: &Registry,
    ingress: Ingress,
    pid: Option<u32>,
    holder: &Arc<Terminal>,
    req: RightRequest,
    removal: Uuid,
) -> Claim {
    super::rights_person::check(d, reg, ingress, pid)?;
    let ra = &d.agent_ops.ring_admin;
    let mut table = ra.removals.lock().unwrap();
    let Some(r) = table.get_mut(&removal) else {
        drop(table);
        end_request(d, reg, holder, req.id, RequestState::Expired);
        return Err(err(
            ErrorCode::NotFound,
            "this removal is no longer pending",
        ));
    };
    if r.phase != RemovalPhase::Pending || r.request != req.id || r.requester != holder.id {
        return Err(err(
            ErrorCode::NotFound,
            "this removal is no longer pending",
        ));
    }
    let now = now_ms();
    let fail = |r: &mut Removal, phase, code: ErrorCode, msg: &str| {
        r.error = Some(RemovalError {
            code: code.as_str().into(),
            message: msg.into(),
        });
        r.end(phase);
        err(code, msg)
    };
    let refusal = if now >= r.expires_at_ms {
        Some(fail(
            r,
            RemovalPhase::Expired,
            ErrorCode::Expired,
            "the approval window for this removal ended",
        ))
    } else if holder.run != r.run || holder.close_intent() {
        Some(fail(
            r,
            RemovalPhase::Failed,
            ErrorCode::CallerStaleRun,
            "the agent's Terminal was relaunched or closed since it asked",
        ))
    } else if !holder.rights().control {
        Some(fail(
            r,
            RemovalPhase::Failed,
            ErrorCode::NoRight,
            "the agent no longer holds Control",
        ))
    } else {
        None
    };
    if let Some(e) = refusal {
        let state = if r.phase == RemovalPhase::Expired {
            RequestState::Expired
        } else {
            RequestState::Declined
        };
        crate::log!(
            "INFO",
            "ring-removal {removal} refused at grant: {}",
            e.code.as_str()
        );
        ra.removals_cv.notify_all();
        drop(table);
        end_request(d, reg, holder, req.id, state);
        if state != RequestState::Expired {
            set_outcome(d, reg, holder.id, req.id, outcome_of(Err(&e)));
        }
        return Err(e);
    }
    // Claimed: nobody else can grant it from now on. It is carried out before the request's
    // own deadline: a late grant does not extend it (Sol F2).
    r.phase = RemovalPhase::Removing;
    r.commit_by_ms = r.expires_at_ms;
    let request = RingAdminRequest::Remove {
        member: r.member.key.clone(),
        enrollment: r.enrollment.clone(),
        ring: r.ring.clone(),
    };
    let (member, enrollment) = (
        short(&r.member.key).to_string(),
        short(&r.enrollment).to_string(),
    );
    drop(table);
    if let Err(e) = end_request_checked(d, reg, holder, req.id, RequestState::Given) {
        let mut table = ra.removals.lock().unwrap();
        if let Some(r) = table.get_mut(&removal) {
            r.error = Some(RemovalError {
                code: e.code.as_str().into(),
                message: e.message.clone(),
            });
            r.end(RemovalPhase::Failed);
        }
        ra.removals_cv.notify_all();
        return Err(e);
    }
    crate::log!(
        "INFO",
        "ring-removal {removal} granted by=desktop member={member} enrollment={enrollment}"
    );
    Ok(GrantClaim {
        removal,
        holder: holder.clone(),
        asked: req.id,
        request,
    })
}

fn end_request_checked(
    d: &Daemon,
    reg: &Registry,
    holder: &Arc<Terminal>,
    request: Uuid,
    state: RequestState,
) -> Result<(), AgentError> {
    let mut next = holder.rights();
    if next.end_request(request, state, now_ms()).is_none() {
        return Ok(());
    }
    super::rights::apply(d, reg, vec![(holder.clone(), next)]).map(|_| ())
}

fn end_request(
    d: &Daemon,
    reg: &Registry,
    holder: &Arc<Terminal>,
    request: Uuid,
    state: RequestState,
) {
    if let Err(e) = end_request_checked(d, reg, holder, request, state) {
        crate::log!(
            "WARN",
            "could not end removal request {request}: {}",
            e.message
        );
    }
}

/// Answer the `term.rights` grant once the Desktop removed the device (or refused), on a
/// thread: the requester's rights, or `<code>: <message>`.
pub(crate) fn finish_grant(d: &Arc<Daemon>, claim: Claim, ob: Arc<Outbox>, id: Option<u64>) {
    let c = match claim {
        Ok(c) => c,
        Err(e) => {
            super::conn::reply(&ob, id, Err(e.wire()));
            return;
        }
    };
    let d2 = d.clone();
    let r = std::thread::Builder::new()
        .name("ring-removal".into())
        .spawn(move || {
            let r = carry_out(&d2, &c);
            let r = r.and_then(|()| {
                serde_json::to_value(c.holder.rights())
                    .map_err(|e| err(ErrorCode::Failed, e.to_string()))
            });
            super::conn::reply(&ob, id, r.map_err(|e| e.wire()));
        });
    if r.is_err() {
        crate::log!("WARN", "ring-removal: no thread to carry it out");
    }
}

fn carry_out(d: &Arc<Daemon>, c: &GrantClaim) -> Result<(), AgentError> {
    let ra = &d.agent_ops.ring_admin;
    let removal = c.removal;
    let cancel = AtomicBool::new(false);
    // The Desktop's signed expiry, and so its last moment to publish, is within this wait:
    // never past the request's deadline.
    let commit_by = ra
        .removals
        .lock()
        .unwrap()
        .get(&removal)
        .map_or(0, |r| r.commit_by_ms);
    let left = Duration::from_millis(commit_by.saturating_sub(now_ms()));
    let wait = (d.cfg.ring_admin_wait.remove + d.cfg.ring_admin_wait.nonce).min(left);
    let r = if wait.is_zero() {
        Err(err(
            ErrorCode::Expired,
            "the removal was not carried out in time",
        ))
    } else {
        ask(d, &c.request, wait, &cancel, &|op| {
            if let Some(r) = ra.removals.lock().unwrap().get_mut(&removal) {
                r.op = Some(op);
            }
            Ok(())
        })
    };
    let mut table = ra.removals.lock().unwrap();
    let out = match r {
        Ok(RingAdminOutcome::Removed { version }) => {
            if let Some(r) = table.get_mut(&removal) {
                r.version = Some(version);
                r.end(RemovalPhase::Removed);
            }
            crate::log!("INFO", "ring-removal {removal} removed version={version}");
            Ok(())
        }
        Ok(RingAdminOutcome::Refused { code, .. }) => Err(refused(&code)),
        Ok(_) => Err(err(
            ErrorCode::Failed,
            "the xshell app answered something else",
        )),
        Err(e) => Err(e),
    };
    if let Err(e) = &out {
        if let Some(r) = table.get_mut(&removal) {
            r.error = Some(RemovalError {
                code: e.code.as_str().into(),
                message: e.message.clone(),
            });
            r.end(if e.code == ErrorCode::Expired {
                RemovalPhase::Expired
            } else {
                RemovalPhase::Failed
            });
        }
        crate::log!(
            "INFO",
            "ring-removal {removal} failed code={}",
            e.code.as_str()
        );
    }
    ra.removals_cv.notify_all();
    drop(table);
    // The person's answered row shows what came of it (Sol F7).
    let reg = d.reg.lock().unwrap();
    set_outcome(d, &reg, c.holder.id, c.asked, outcome_of(out.as_ref()));
    drop(reg);
    out
}

/// What a carried-out (or refused) removal ends as on the granted request.
fn outcome_of(r: Result<&(), &AgentError>) -> AnsweredOutcome {
    match r {
        Ok(()) => AnsweredOutcome {
            state: OutcomeState::Removed,
            code: None,
        },
        Err(e) if e.code == ErrorCode::Uncertain => AnsweredOutcome {
            state: OutcomeState::Uncertain,
            code: None,
        },
        Err(e) => AnsweredOutcome {
            state: OutcomeState::Failed,
            code: Some(e.code.as_str().into()),
        },
    }
}

/// Record `outcome` on answered request `request` of Terminal `holder` (under the registry
/// lock), if both are still there.
fn set_outcome(d: &Daemon, reg: &Registry, holder: Uuid, request: Uuid, outcome: AnsweredOutcome) {
    let Some(t) = reg.terminals.get(&holder) else {
        return;
    };
    let mut next = t.rights();
    let Some(a) = next.answered.iter_mut().find(|a| a.id == request) else {
        return;
    };
    a.outcome = Some(outcome);
    if let Err(e) = super::rights::apply(d, reg, vec![(t.clone(), next)]) {
        crate::log!(
            "WARN",
            "could not record the outcome of removal request {request}: {}",
            e.message
        );
    }
}

/// `desktop.ring-admin-check`: right before it publishes (R3), the Desktop asked for op
/// `op` asks whether the removal still stands: claimed, dispatched under that op to that
/// connection, before its deadline, the requester listed in the same run, not closing, and
/// holding Control. Under the registry lock, as every rights change is: a revocation is
/// either seen here or ordered after this answer. The answer is a lease (Sol F2): the
/// Desktop enqueues the publication only before it ends (checked under the Connector's
/// state lock, right before the enqueue) and asks again before every further attempt, so a
/// revocation, Relaunch or deadline seen here stops every enqueue that starts more than
/// [`CHECK_LEASE_MS`] later. The lease never outlasts the request's deadline.
pub(crate) fn check(d: &Daemon, conn: ConnId, op: Uuid) -> Result<u64, AgentError> {
    let ra = &d.agent_ops.ring_admin;
    let asked = ra
        .asks
        .lock()
        .unwrap()
        .get(&op)
        .is_some_and(|a| a.conn == conn && a.want == Want::Answer("removed"));
    let reg = d.reg.lock().unwrap();
    let table = ra.removals.lock().unwrap();
    let Some(r) = table
        .values()
        .find(|r| r.op == Some(op) && r.phase == RemovalPhase::Removing)
    else {
        return Err(err(
            ErrorCode::NotFound,
            "no such removal is being carried out",
        ));
    };
    if !asked {
        return Err(err(
            ErrorCode::NotFound,
            "no such removal is being carried out",
        ));
    }
    let now = now_ms();
    if now >= r.commit_by_ms {
        return Err(err(
            ErrorCode::Expired,
            "the removal was not carried out in time",
        ));
    }
    let lease = (r.commit_by_ms - now).min(CHECK_LEASE_MS);
    match reg.terminals.get(&r.requester) {
        Some(t) if t.run == r.run && !t.close_intent() => {
            if !t.rights().control {
                return Err(err(
                    ErrorCode::NoRight,
                    "the requester no longer holds Control",
                ));
            }
        }
        _ => {
            return Err(err(
                ErrorCode::CallerStaleRun,
                "the requester was relaunched or closed",
            ))
        }
    }
    Ok(lease)
}

/// A person declined removal request `request` (`term.rights` decline).
pub(crate) fn declined(d: &Daemon, right: &RequestedRight) {
    let RequestedRight::RingRemove { removal, .. } = right else {
        return;
    };
    let ra = &d.agent_ops.ring_admin;
    if let Some(r) = ra.removals.lock().unwrap().get_mut(removal) {
        if r.phase == RemovalPhase::Pending {
            r.end(RemovalPhase::Declined);
            crate::log!("INFO", "ring-removal {removal} declined by=person");
        }
    }
    ra.removals_cv.notify_all();
}

/// What `ring-remove` resolved, for [`request_removal`].
pub(crate) struct Resolved {
    pub member: RemovalMember,
    pub enrollment: String,
    pub ring: String,
}

/// Resolve `member` (a member's key, or a computer's Daemon key) in `status` (D4).
pub(crate) fn resolve(status: &RingStatusView, member: &str) -> Result<Resolved, AgentError> {
    let member = member.trim();
    let ring = status
        .ring
        .as_ref()
        .filter(|_| status.in_ring)
        .ok_or_else(|| err(ErrorCode::NotInRing, "this computer is in no Ring"))?;
    let m = status
        .members
        .iter()
        .find(|m| m.key == member || m.daemon_key.as_deref() == Some(member))
        .ok_or_else(|| {
            err(
                ErrorCode::UnknownMember,
                "no member of the Ring has that key; see ring-status",
            )
        })?;
    let this = &status.this_host.key;
    if m.this_computer
        || (!this.is_empty() && (m.key == *this || m.daemon_key.as_deref() == Some(this)))
    {
        return Err(err(
            ErrorCode::OwnHost,
            "this computer can't be removed by an agent; remove it in Settings → Ring",
        ));
    }
    let enrollment = m.enrollment.clone().ok_or_else(|| {
        err(
            ErrorCode::Failed,
            "that member has no enrollment this Daemon can name; remove it in Settings → Ring",
        )
    })?;
    Ok(Resolved {
        member: RemovalMember {
            key: m.key.clone(),
            name: m.name.clone(),
            role: m.role.clone(),
            kind: m.kind.clone(),
        },
        enrollment,
        ring: ring.id.clone(),
    })
}

/// Check a removal's reason.
pub(crate) fn reason(r: Option<String>) -> Result<Option<String>, AgentError> {
    let r = r.map(|r| r.trim().to_string()).filter(|r| !r.is_empty());
    if r.as_ref()
        .is_some_and(|r| r.chars().count() > REMOVAL_REASON_MAX_CHARS)
    {
        return Err(err(
            ErrorCode::BadRequest,
            format!("the reason is longer than {REMOVAL_REASON_MAX_CHARS} characters"),
        ));
    }
    Ok(r)
}

/// Whether Terminal `who` has a removal waiting for a person.
/// Whether Terminal `who` has a removal of its own that `ring-removal` still reads, in any
/// phase.
pub(crate) fn has_removal(d: &Daemon, who: Uuid) -> bool {
    d.agent_ops
        .ring_admin
        .removals
        .lock()
        .unwrap()
        .values()
        .any(|r| r.requester == who)
}

pub(crate) fn pending_of(d: &Daemon, who: Uuid) -> bool {
    d.agent_ops
        .ring_admin
        .removals
        .lock()
        .unwrap()
        .values()
        .any(|r| r.requester == who && r.phase == RemovalPhase::Pending)
}

/// Record removal `res` for Terminal `t` (its run `run`) under the registry lock: the
/// request on its record and the removal beside it.
pub(crate) fn request_removal(
    d: &Arc<Daemon>,
    reg: &Registry,
    t: &Arc<Terminal>,
    run: u64,
    res: Resolved,
    reason: Option<String>,
) -> Result<RemovalState, AgentError> {
    let id = Uuid::new_v4();
    let request = Uuid::new_v4();
    let at = now_ms();
    let expires_at_ms = at + d.cfg.ring_admin_wait.removal.as_millis() as u64;
    // The limits again, under the registry lock that every removal request and grant holds
    // (Sol F5): of two requests that both passed the early check while the Desktop was
    // asked, one is recorded.
    if pending_of(d, t.id) {
        return Err(err(
            ErrorCode::LimitReached,
            "this Terminal already has a removal waiting for a person",
        ));
    }
    let mut next = t.rights();
    next.prune(at);
    if next.requests.len() >= xshell_protocol::agent_control::REQUESTS_MAX {
        return Err(err(
            ErrorCode::LimitReached,
            format!(
                "at most {} requests wait at once",
                xshell_protocol::agent_control::REQUESTS_MAX
            ),
        ));
    }
    next.requests.push(RightRequest {
        id: request,
        right: RequestedRight::RingRemove {
            member: res.member.clone(),
            enrollment: res.enrollment.clone(),
            ring: res.ring.clone(),
            expires_at_ms,
            removal: id,
        },
        reason,
        at_ms: at,
    });
    super::rights::apply(d, reg, vec![(t.clone(), next)])?;
    // It needs a person: pushed as `asks-access` like any other request (slice 7 rules).
    d.push.notify_access(t.id, run, request);
    let removal = Removal {
        id,
        requester: t.id,
        run,
        request,
        member: res.member,
        enrollment: res.enrollment,
        ring: res.ring,
        expires_at_ms,
        phase: RemovalPhase::Pending,
        version: None,
        error: None,
        op: None,
        commit_by_ms: 0,
        ended: None,
    };
    let state = removal.state();
    let enrollment8 = removal.enrollment.clone();
    let ra = &d.agent_ops.ring_admin;
    {
        let mut table = ra.removals.lock().unwrap();
        table.retain(|_, r| r.ended.is_none_or(|e| e.elapsed() < ENDED_KEEP));
        while table.len() >= REMOVALS_MAX {
            let oldest = table
                .values()
                .filter(|r| r.ended.is_some())
                .min_by_key(|r| r.ended)
                .map(|r| r.id);
            match oldest {
                Some(k) => table.remove(&k),
                None => break,
            };
        }
        table.insert(id, removal);
    }
    crate::log!(
        "INFO",
        "ring-removal {id} requested caller={}.{run} member={} enrollment={}",
        t.id,
        short(&state.member.key),
        short(&enrollment8)
    );
    start_expiry(d);
    Ok(state)
}

fn start_expiry(d: &Arc<Daemon>) {
    let ra = &d.agent_ops.ring_admin;
    if ra.expiry.swap(true, Ordering::SeqCst) {
        ra.removals_cv.notify_all();
        return;
    }
    let weak: Weak<Daemon> = Arc::downgrade(d);
    let r = std::thread::Builder::new()
        .name("ring-removals".into())
        .spawn(move || expiry_loop(weak));
    if r.is_err() {
        ra.expiry.store(false, Ordering::SeqCst);
    }
}

/// Ends removals nobody answered in time: the request leaves the record (`expired`).
fn expiry_loop(weak: Weak<Daemon>) {
    loop {
        let Some(d) = weak.upgrade() else { return };
        if d.exiting.load(Ordering::SeqCst) {
            return;
        }
        let ra = &d.agent_ops.ring_admin;
        let now = now_ms();
        let due: Vec<Removal> = ra
            .removals
            .lock()
            .unwrap()
            .values()
            .filter(|r| r.phase == RemovalPhase::Pending && now >= r.expires_at_ms)
            .cloned()
            .collect();
        if !due.is_empty() {
            let reg = d.reg.lock().unwrap();
            for r in &due {
                {
                    let mut table = ra.removals.lock().unwrap();
                    match table.get_mut(&r.id) {
                        Some(x) if x.phase == RemovalPhase::Pending => x.end(RemovalPhase::Expired),
                        _ => continue,
                    }
                }
                if let Some(t) = reg.terminals.get(&r.requester).cloned() {
                    end_request(&d, &reg, &t, r.request, RequestState::Expired);
                }
                crate::log!("INFO", "ring-removal {} expired", r.id);
            }
            drop(reg);
            ra.removals_cv.notify_all();
        }
        let next = ra
            .removals
            .lock()
            .unwrap()
            .values()
            .filter(|r| r.phase == RemovalPhase::Pending)
            .map(|r| r.expires_at_ms)
            .min();
        let step = next
            .map(|t| Duration::from_millis(t.saturating_sub(now_ms()).max(5)))
            .unwrap_or(Duration::from_secs(1))
            .min(Duration::from_secs(1));
        let table = ra.removals.lock().unwrap();
        drop(ra.removals_cv.wait_timeout(table, step).unwrap());
        drop(d);
    }
}

/// `ring-removal`: wait until removal `id` ends, for the Terminal that asked (or the user).
pub(crate) fn wait_removal(
    d: &Daemon,
    caller: &Caller,
    id: Uuid,
    timeout_s: Option<u64>,
    cancel: &AtomicBool,
) -> Result<RemovalState, AgentError> {
    let ra = &d.agent_ops.ring_admin;
    let timeout = Duration::from_secs(
        timeout_s
            .unwrap_or(REMOVAL_WAIT_DEFAULT_S)
            .min(REMOVAL_WAIT_MAX_S),
    );
    let until = Instant::now() + timeout;
    let mut table = ra.removals.lock().unwrap();
    loop {
        let r = table
            .get(&id)
            .filter(|r| caller.terminal().is_none_or(|t| t.id == r.requester))
            .ok_or_else(|| {
                err(
                    ErrorCode::NotFound,
                    format!("no removal {id} of this caller"),
                )
            })?;
        if !matches!(r.phase, RemovalPhase::Pending | RemovalPhase::Removing) {
            return Ok(r.state());
        }
        let now = Instant::now();
        if now >= until || cancel.load(Ordering::SeqCst) {
            let mut s = r.state();
            s.state = RemovalPhase::Timeout;
            s.resume = Some(RemovalResume { removal: id });
            return Ok(s);
        }
        let step = (until - now).min(Duration::from_millis(250));
        table = ra.removals_cv.wait_timeout(table, step).unwrap().0;
    }
}

/// The JSON of an outcome.
pub(crate) fn value<T: serde::Serialize>(v: T) -> Result<Value, AgentError> {
    serde_json::to_value(v).map_err(|e| err(ErrorCode::Failed, e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sol F6: a Desktop's refusal is mapped from an allowlist with fixed texts; an unknown
    /// code (which might quote anything) is `other`, and no detail is passed on.
    #[test]
    fn desktop_refusals_are_allowlisted_and_never_quoted() {
        assert_eq!(desktop_code("code_refused"), "code_refused");
        assert_eq!(desktop_code("alpha bravo charlie"), "other");
        let e = refused("alpha bravo charlie");
        assert_eq!(e.code, ErrorCode::Failed);
        assert!(!e.message.contains("alpha"), "{}", e.message);
        let e = refused("code_refused");
        assert_eq!(e.code, ErrorCode::CodeRefused);
    }
}
