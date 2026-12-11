//! `term.relaunch`: end a Terminal's process and start it again under the same UUID with its
//! settings changed (`skipPermissions`, Startup Parameters; each absent keeps the Terminal's
//! value), resuming the agent's session. Attached connections stay attached: they see the
//! old output, a reset, then the new process's output, and never a `term.exit`. A Relaunch
//! that fails after the old process ended leaves the Terminal listed as ended with its spec
//! unchanged, as if the process had exited by itself.
//!
//! A Terminal whose process ended by itself (a Startup Parameter the agent refused, an agent
//! update that dropped a flag) can be relaunched too, when it has a session to resume and no
//! other Terminal holds that session (A1, A11): nothing is signalled, and every connection
//! that still shows the Terminal gets the new process (A15). The same settings start it
//! again; there is no no-op for an ended Terminal.
//!
//! The new settings are stored for the session (`session_settings`) with the save that lists
//! the replacement; a Relaunch whose save failed says so in its reply.

use super::registry::SaveError;
use super::registry::{Daemon, Registry};
use super::role::{self, Role};
use super::terminal::{self, SpawnError, Terminal};
use super::TestPoint;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_core::launch::{relaunch_spec, LaunchSpec, RelaunchChange};
use xshell_core::terminal::state::Leader;
use xshell_protocol::msg::SESSION_OPEN;

/// How long past the kill grace the old process may take to end before the Relaunch gives
/// up. SIGKILL is sent at the grace, so this only covers reaping and draining its output.
const EXIT_SLACK: Duration = Duration::from_secs(3);

/// Where a Relaunch's answer goes, once.
pub(crate) type Done = Box<dyn FnOnce(Result<Value, String>) + Send>;

/// Checked under the registry lock when the Relaunch is accepted and again right before the
/// old process is signalled (ADR-0023, review F3: a Relaunch an agent asked for still needs
/// its right when it takes effect). `Err` refuses it, with the process untouched.
/// The right a Relaunch was asked with, checked again under the registry lock.
pub(crate) type RecheckFn = Arc<dyn Fn(&Registry) -> Result<(), String> + Send + Sync>;

pub(crate) struct Recheck {
    pub check: RecheckFn,
    /// A Peer caller's session (review of B2, finding 1): entered from the recheck to the
    /// signal, so a cut session never signals the old process.
    pub session: Option<super::peer_serve::PeerSession>,
}

/// Validate and reserve the Terminal, then end and restart it on a worker thread. Answers
/// `{pid, relaunched}`; `relaunched` is false when a running Terminal has the requested
/// settings already.
pub(crate) fn start(
    d: &Arc<Daemon>,
    terminal: Uuid,
    change: RelaunchChange,
    role: Role,
    recheck: Option<Recheck>,
    done: Done,
) {
    let mut reg = d.reg.lock().unwrap();
    if let Some(Err(e)) = recheck.as_ref().map(|c| (c.check)(&reg)) {
        drop(reg);
        done(Err(e));
        return;
    }
    let (t, ended) = match reserve(d, &reg, terminal, &change, role) {
        Ok(Reserved::Started(t, ended)) => (t, ended),
        Ok(Reserved::Unchanged(pid)) => {
            drop(reg);
            done(Ok(json!({ "pid": pid, "relaunched": false })));
            return;
        }
        Err(e) => {
            drop(reg);
            done(Err(e));
            return;
        }
    };
    // The intent is saved before anything is signalled: the pending spec and, laid over the
    // store, its session's settings, in one snapshot. A restart from here on restores the
    // Terminal with the new settings and opens the session with them too. Not saved:
    // the Relaunch fails here and the process is untouched.
    if let Err(SaveError::NotSaved(e)) = d.commit_staged(&reg, None, d.stage_settings()) {
        let rollback = t.abort_relaunch(d, &mut reg);
        drop(reg);
        done(Err(with_rollback(
            format!("cannot save the relaunch: {e}"),
            rollback,
        )));
        return;
    }
    let d2 = d.clone();
    let t2 = t.clone();
    // The worker answers; if it cannot start, this thread does.
    let slot = Arc::new(std::sync::Mutex::new(Some(done)));
    let slot2 = slot.clone();
    let r = if d.test_point(terminal, TestPoint::StartWorker) {
        Err(std::io::Error::other("refused by a test hook"))
    } else {
        std::thread::Builder::new()
            .name(format!("relaunch-{}", &terminal.simple().to_string()[..8]))
            .spawn(move || {
                let done = slot2.lock().unwrap().take().expect("answered once");
                run(&d2, &t2, &change, ended, role, recheck.as_ref(), done)
            })
            .map(drop)
    };
    if let Err(e) = r {
        let rollback = t.abort_relaunch(d, &mut reg);
        drop(reg);
        let done = slot.lock().unwrap().take().expect("answered once");
        done(Err(with_rollback(
            format!("cannot start the relaunch: {e}"),
            rollback,
        )));
    }
}

/// `error`, and a rollback save that failed after it.
fn with_rollback(error: String, rollback: Result<(), String>) -> String {
    match rollback {
        Ok(()) => error,
        Err(e) => format!("{error}; the rollback is not saved either: {e}"),
    }
}

enum Reserved {
    /// Reserved; whether its process had ended already.
    Started(Arc<Terminal>, bool),
    /// Already at the requested value: the current pid.
    Unchanged(Option<u32>),
}

/// The checks that need no process change, in order: the Daemon, the Terminal and the role,
/// the Terminal's lifecycle, the spec, the no-op case, the list budget. Then the reservation.
fn reserve(
    d: &Arc<Daemon>,
    reg: &Registry,
    terminal: Uuid,
    change: &RelaunchChange,
    role: Role,
) -> Result<Reserved, String> {
    if reg.frozen {
        return Err("xshelld is upgrading or shutting down".into());
    }
    let t = role::listed(reg, role, &terminal)?.clone();
    let ended = t.check_relaunch()?;
    let current = t.spec();
    role::check_relaunch(role, &current)?;
    let spec = relaunch_spec(&current, change)?;
    let same = current.skip_permissions.unwrap_or(false) == spec.skip_permissions.unwrap_or(false)
        && xshell_core::startup_params::normalize(current.startup_parameters.clone())
            == spec.startup_parameters;
    if same && !ended {
        return Ok(Reserved::Unchanged(t.info().pid));
    }
    if ended {
        check_session_free(d, reg, &t, &spec)?;
    }
    let (_, meta, _, _) = t.relaunch_parts();
    d.check_budget(reg, terminal, &spec, &meta)?;
    let ended = t.begin_relaunch(change)?;
    Ok(Reserved::Started(t, ended))
}

/// A11: no other listed Terminal (live, closing, relaunching or unresolved) holds the session
/// `spec` names. Under the registry lock.
fn check_session_free(
    d: &Daemon,
    reg: &Registry,
    t: &Terminal,
    spec: &LaunchSpec,
) -> Result<(), String> {
    let Some((agent, sid)) = spec.agent_session() else {
        return Ok(());
    };
    match d.session_owner_except(reg, agent, sid, &spec.cwd, Some(t.id)) {
        Some(_) => Err(SESSION_OPEN.to_string()),
        None => Ok(()),
    }
}

/// The worker: end the old process, then, under the registry lock, start the replacement
/// from the record as it is now (a `term.update` in the meantime counts) and list it in the
/// old one's place.
fn run(
    d: &Arc<Daemon>,
    t: &Arc<Terminal>,
    change: &RelaunchChange,
    ended: bool,
    role: Role,
    recheck: Option<&Recheck>,
    done: Done,
) {
    // The right it was asked with, checked again under the lock it is signalled under: a
    // refusal leaves the process running and the reservation undone.
    if let Some(check) = recheck {
        d.test_point(t.id, TestPoint::RelaunchRecheck);
        let entry = match &check.session {
            Some(s) => s.0.enter().map(Some).ok_or(()),
            None => Ok(None),
        };
        let mut reg = d.reg.lock().unwrap();
        let checked = match entry {
            Ok(_) => (check.check)(&reg),
            Err(()) => Err(format!(
                "{}: the Peer session ended",
                xshell_protocol::agent_control::ErrorCode::Failed.as_str()
            )),
        };
        if let Err(e) = checked {
            let rollback = t.abort_relaunch(d, &mut reg);
            drop(reg);
            done(Err(with_rollback(e, rollback)));
            return;
        }
        if !ended {
            t.signal_groups(d.cfg.kill_grace);
        }
    } else if !ended {
        // An ended process is not signalled: its pid may belong to another process by now.
        t.signal_groups(d.cfg.kill_grace);
    }
    let deadline = Instant::now() + d.cfg.kill_grace + EXIT_SLACK;
    d.test_point(t.id, TestPoint::Signalled);
    let exited = t.wait_exited(deadline);
    let timed_out = d.test_point(t.id, TestPoint::Waited { exited }) || !exited;
    if !timed_out {
        // The old process reports no more: a session it reported and the Daemon has not
        // checked yet is resolved now, so the replacement resumes it.
        super::session_link::finish_for_relaunch(d, t);
    }

    let mut reg = d.reg.lock().unwrap();
    if timed_out {
        // Its exit may have landed since the wait gave up; it is published now, once.
        let rollback = t.abort_relaunch(d, &mut reg);
        drop(reg);
        done(Err(with_rollback(
            "previous process did not exit".into(),
            rollback,
        )));
        return;
    }
    if !d.is_current(&reg, t) {
        drop(reg);
        done(Err("terminal was closed during the relaunch".into()));
        return;
    }
    match replacement(d, &reg, t, change, role) {
        Ok(next) => {
            // Guarded writes resolve the listed Terminal: none runs while it changes.
            let fence = d.agent_ops.fence.change();
            let dropped = t.hand_over(&next);
            let pid = next.info().pid;
            let mut staged = d.stage_settings();
            staged.remember(&next.spec());
            reg.terminals.insert(next.id, next);
            drop(fence);
            // Replies waiting through the Relaunch go to the replacement's run, also when its
            // save fails below: it runs and is listed either way.
            d.replies.kick(t.id);
            let saved = d.commit_staged(&reg, None, staged);
            d.broadcast_terminals(&reg);
            drop(reg);
            d.last_lines.request(t.id);
            d.nudge_overflowed(dropped);
            // The replacement runs either way; the client learns whether it is saved (A13).
            let r = match saved {
                Ok(()) => Ok(json!({ "pid": pid, "relaunched": true })),
                Err(SaveError::NotSaved(e)) => Err(format!(
                    "relaunched (pid {}), but cannot save the terminal list: {e}",
                    pid.unwrap_or(0)
                )),
                Err(SaveError::Uncertain(e)) => Err(format!(
                    "relaunched (pid {}), but the terminal list is not confirmed saved: {e}",
                    pid.unwrap_or(0)
                )),
            };
            done(r);
        }
        Err(e) => {
            if let Some(failed) = e.started {
                // Its process exists but not all of its threads: it is being ended. The state
                // file keeps naming it until it is confirmed gone; its exit needs the lock.
                drop(reg);
                let gone = failed.wait_exited(Instant::now() + d.cfg.kill_grace + EXIT_SLACK);
                reg = d.reg.lock().unwrap();
                if gone {
                    t.set_replacement(None);
                }
            }
            let rollback = t.abort_relaunch(d, &mut reg);
            drop(reg);
            done(Err(with_rollback(e.message, rollback)));
        }
    }
}

/// Start the replacement. Its identity is persisted (as the old Terminal's leader) before
/// any of its threads start, so a crash from then on leaves a record that ends it. The role
/// is checked again on the spec it starts, which a `term.update` may have changed.
fn replacement(
    d: &Arc<Daemon>,
    reg: &Registry,
    t: &Arc<Terminal>,
    change: &RelaunchChange,
    role: Role,
) -> Result<Arc<Terminal>, SpawnError> {
    if reg.frozen {
        return Err(String::from("xshelld is upgrading or shutting down").into());
    }
    let (spec, meta, created_at_ms, size) = t.relaunch_parts();
    role::check_relaunch(role, &spec)?;
    let spec = relaunch_spec(&spec, change)?;
    d.check_budget(reg, t.id, &spec, &meta)?;
    // Immediately before the spawn, under the lock: never two processes for one session
    // (A11). The session may have changed since the reservation (a link).
    check_session_free(d, reg, t, &spec)?;
    let spawned = |leader: &Leader| {
        t.set_replacement(Some(leader.clone()));
        d.persist(reg);
        d.test_point(t.id, TestPoint::ReplacementSpawned { pid: leader.pid });
    };
    terminal::spawn_with(d, t.id, spec, meta, size, created_at_ms, None, spawned).map_err(|e| {
        SpawnError {
            message: format!("restart failed: {}", e.message),
            started: e.started,
        }
    })
}
