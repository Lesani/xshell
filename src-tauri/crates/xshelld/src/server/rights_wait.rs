//! `wait` of the agent surface: until an agent Terminal is finished, needs you or ended
//! (B6). A wait about a sent message counts only a status stamped after that message's
//! Enter was written (the stamp is kept with the message when it is typed); a message that
//! is returned, or pasted without a confirmed Enter, ends the wait with that outcome. A wait
//! with `run` whose target was relaunched since ends `relaunched`. The right is checked
//! again on every wake-up: a Link taken back ends the wait with `no_right`.
//!
//! Wake-ups come from every `terminals` broadcast and every typed message, plus a 100 ms
//! poll of the message's state.

use super::registry::Daemon;
use super::rights_caller::Caller;
use super::terminal::Terminal;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_protocol::agent_control::{
    AgentError, ErrorCode, TerminalArg, WaitOutcome, WaitResume, Waited, WAITS_MAX,
    WAITS_PER_CALLER, WAIT_DEFAULT_S, WAIT_MAX_S,
};
use xshell_protocol::msg::{AgentStatus, ReplyState};

const POLL: Duration = Duration::from_millis(100);

fn err(code: ErrorCode, message: impl Into<String>) -> AgentError {
    AgentError::new(code, message)
}

#[derive(Default)]
struct Count {
    all: usize,
    per: HashMap<Uuid, usize>,
    /// Waits per Peer Host.
    hosts: HashMap<Uuid, usize>,
    /// Bumped by every notification.
    gen: u64,
}

/// The waits of the Daemon: how many run, and their wake-up.
#[derive(Default)]
pub(crate) struct Waits {
    n: Mutex<Count>,
    cv: Condvar,
}

impl Waits {
    /// Something a wait may be waiting for changed.
    pub fn notify(&self) {
        self.n.lock().unwrap().gen += 1;
        self.cv.notify_all();
    }

    fn enter(&self, who: Option<Uuid>) -> Result<Slot<'_>, AgentError> {
        let mut n = self.n.lock().unwrap();
        if n.all >= WAITS_MAX {
            return Err(err(
                ErrorCode::LimitReached,
                format!("at most {WAITS_MAX} waits run at once"),
            ));
        }
        if let Some(w) = who {
            let mine = n.per.entry(w).or_default();
            if *mine >= WAITS_PER_CALLER {
                return Err(err(
                    ErrorCode::LimitReached,
                    format!("a Terminal waits at most {WAITS_PER_CALLER} times at once"),
                ));
            }
            *mine += 1;
        }
        n.all += 1;
        Ok(Slot { w: self, who })
    }

    /// A wait of a Peer Host's caller, counted against `max` per Host (the caller's own
    /// slot holds its place in the Daemon's total).
    fn enter_host(&self, host: Uuid, max: usize) -> Result<HostSlot<'_>, AgentError> {
        let mut n = self.n.lock().unwrap();
        let mine = n.hosts.entry(host).or_default();
        if *mine >= max {
            return Err(err(
                ErrorCode::LimitReached,
                format!("another Host's Terminals wait at most {max} times at once here"),
            ));
        }
        *mine += 1;
        Ok(HostSlot { w: self, host })
    }

    /// Sleep until a notification after `gen`, or `until`.
    pub(crate) fn sleep(&self, gen: u64, until: Instant) -> u64 {
        let mut n = self.n.lock().unwrap();
        while n.gen == gen {
            let now = Instant::now();
            if now >= until {
                break;
            }
            n = self.cv.wait_timeout(n, until - now).unwrap().0;
        }
        n.gen
    }

    pub(crate) fn gen(&self) -> u64 {
        self.n.lock().unwrap().gen
    }
}

struct Slot<'a> {
    w: &'a Waits,
    who: Option<Uuid>,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut n = self.w.n.lock().unwrap();
        n.all -= 1;
        if let Some(w) = self.who {
            if let Some(c) = n.per.get_mut(&w) {
                *c -= 1;
                if *c == 0 {
                    n.per.remove(&w);
                }
            }
        }
    }
}

struct HostSlot<'a> {
    w: &'a Waits,
    host: Uuid,
}

impl Drop for HostSlot<'_> {
    fn drop(&mut self) {
        let mut n = self.w.n.lock().unwrap();
        if let Some(c) = n.hosts.get_mut(&self.host) {
            *c -= 1;
            if *c == 0 {
                n.hosts.remove(&self.host);
            }
        }
    }
}

/// Wait on target `t` (resolved and authorized by the caller of this function).
#[allow(clippy::too_many_arguments)]
pub(crate) fn wait(
    d: &Arc<Daemon>,
    caller: &Caller,
    t: &Arc<Terminal>,
    arg: TerminalArg,
    reply: Option<Uuid>,
    after: Option<u64>,
    run: Option<u64>,
    timeout_s: Option<u64>,
    cancel: &AtomicBool,
) -> Result<Waited, AgentError> {
    let id = t.id;
    if xshell_core::agent_status::hook_agent(&t.spec()).is_none() && !t.is_exited() {
        return Err(err(
            ErrorCode::NoStatus,
            format!(
                "{} reports no Agent Status; read it instead",
                t.spec().agent.as_deref().unwrap_or("this agent")
            ),
        ));
    }
    let record = match reply {
        Some(r) => Some(
            d.agent_ops
                .send_record(r)
                .filter(|s| s.target == id)
                .ok_or_else(|| {
                    d.agent_ops.unknown_reply(
                        r,
                        |b| d.attribution.reply_mac(b),
                        format!("no message {r} was sent to {id} through xshell"),
                    )
                })?,
        ),
        None => None,
    };
    // The run the wait is about: the resume's, else the message's, else the current one.
    let run = run.or(record.as_ref().map(|r| r.run)).unwrap_or(t.run);
    let _slot = d.agent_ops.waits.enter(caller.limit_key())?;
    // A Peer Host's callers together wait at most PEER_WAITS_PER_HOST times at once.
    let _host_slot = match caller {
        Caller::Peer { host, .. } => Some(d.agent_ops.waits.enter_host(
            super::rights_caller::peer_key(host, None),
            xshell_protocol::peer::PEER_WAITS_PER_HOST,
        )?),
        _ => None,
    };
    let timeout = Duration::from_secs(timeout_s.unwrap_or(WAIT_DEFAULT_S).min(WAIT_MAX_S));
    let deadline = Instant::now() + timeout;
    let mut floor = after;
    let resume = |floor: Option<u64>| WaitResume {
        target: arg.clone(),
        reply,
        after: floor,
        run: Some(run),
    };
    loop {
        let gen = d.agent_ops.waits.gen();
        if cancel.load(Ordering::SeqCst) {
            return Err(err(ErrorCode::Failed, "the connection ended"));
        }
        // The Terminal as listed now, and the caller as listed now (review F2).
        let (cur, me) = {
            let reg = d.reg.lock().unwrap();
            if reg.closed {
                return Err(err(ErrorCode::ShuttingDown, "xshelld is exiting"));
            }
            let me = super::rights_ops::current_caller(&reg, caller)?;
            (reg.terminals.get(&id).cloned(), me)
        };
        let Some(cur) = cur else {
            return Ok(done(WaitOutcome::Ended, None, reply, resume(floor)));
        };
        // Closing: its Links ended with the close, but the wait is answered by the close.
        if cur.close_intent() {
            return Ok(done(WaitOutcome::Ended, Some(&cur), reply, resume(floor)));
        }
        if !still_may(&me, &cur) {
            return Err(err(
                ErrorCode::NoRight,
                format!("the Link to {id} was taken back"),
            ));
        }
        if cur.run != run {
            return Ok(done(
                WaitOutcome::Relaunched,
                Some(&cur),
                reply,
                resume(floor),
            ));
        }
        // One reading of the message per poll: its state and its Enter (review F7).
        let mut ready = true;
        if let Some(r) = reply {
            let typed = d.agent_ops.send_record(r).and_then(|s| s.typed);
            let state = d
                .replies
                .status(id, &[r])
                .into_iter()
                .next()
                .map(|s| s.state)
                .unwrap_or(ReplyState::Unknown);
            match (state, typed) {
                (ReplyState::Returned { reason }, _) => {
                    let mut w = done(WaitOutcome::Returned, Some(&cur), reply, resume(floor));
                    w.reason = Some(reason);
                    return Ok(w);
                }
                (ReplyState::Unconfirmed, _) => {
                    let mut w = done(WaitOutcome::Unconfirmed, Some(&cur), reply, resume(floor));
                    w.left_in_input = true;
                    return Ok(w);
                }
                (_, Some((typed_run, at))) => {
                    if typed_run != run {
                        return Ok(done(
                            WaitOutcome::Relaunched,
                            Some(&cur),
                            reply,
                            resume(floor),
                        ));
                    }
                    floor = Some(floor.map_or(at, |f| f.max(at)));
                }
                (ReplyState::Unknown, None) => {
                    return Err(err(
                        ErrorCode::UnknownReply,
                        format!("message {r} is no longer known to {id}"),
                    ))
                }
                // Queued, typing, or sent and its Enter not recorded yet: statuses do not
                // count before it.
                _ => ready = false,
            }
        }
        let info = cur.info();
        if info.exit_code.is_some() {
            return Ok(done(WaitOutcome::Ended, Some(&cur), reply, resume(floor)));
        }
        if ready {
            if let (Some(st), Some(at)) = (info.agent_status, info.status_at_ms) {
                let outcome = match st {
                    AgentStatus::Finished => Some(WaitOutcome::Finished),
                    AgentStatus::NeedsYou => Some(WaitOutcome::NeedsYou),
                    AgentStatus::Ended => Some(WaitOutcome::Ended),
                    AgentStatus::Working => None,
                };
                if let (Some(o), true) = (outcome, floor.is_none_or(|f| at > f)) {
                    if o == WaitOutcome::Finished {
                        // The Stop hook can come before the agent wrote its last answer to
                        // its transcript: give the file a short, bounded settle (G1).
                        super::rights_read::settle(d, &cur, floor, cancel);
                    }
                    let mut w = done(o, Some(&cur), reply, resume(Some(at)));
                    w.permission_prompt = info.permission_prompt.clone();
                    return Ok(w);
                }
            }
        }
        let now = Instant::now();
        if now >= deadline {
            let mut w = done(WaitOutcome::Timeout, Some(&cur), reply, resume(floor));
            w.done = false;
            return Ok(w);
        }
        let until = if reply.is_some() {
            (now + POLL).min(deadline)
        } else {
            deadline.min(now + Duration::from_secs(1))
        };
        d.agent_ops.waits.sleep(gen, until);
    }
}

/// Whether the caller still may use `t`.
fn still_may(caller: &Caller, t: &Terminal) -> bool {
    match caller {
        Caller::User { .. } => true,
        // A Peer's Link in the target's record, or its Control across Hosts now (E6: the
        // records of a Host that left the Ring are gone).
        Caller::Peer { control, .. } => {
            super::rights::is_agent(&t.spec())
                && (caller
                    .peer_ref()
                    .is_some_and(|h| t.rights().inbound_from(&h).is_some())
                    || control.is_some())
        }
        Caller::Terminal { t: me, .. } => {
            t.rights()
                .inbound_from(&xshell_protocol::agent_control::TerminalRef::local(me.id))
                .is_some()
                || me.rights().control
        }
    }
}

fn done(
    outcome: WaitOutcome,
    t: Option<&Terminal>,
    reply: Option<Uuid>,
    resume: WaitResume,
) -> Waited {
    let (agent_status, status_at_ms) = t
        .map(|t| {
            let i = t.info();
            (i.agent_status, i.status_at_ms)
        })
        .unwrap_or((None, None));
    Waited {
        done: true,
        outcome,
        agent_status,
        status_at_ms,
        reply,
        reason: None,
        left_in_input: false,
        permission_prompt: None,
        resume,
    }
}
