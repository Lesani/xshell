//! Agent Status: the hooks agents launch with, `term.event` reports from them, and
//! publishing a changed status in the `terminals` list.

use super::conn::reply;
use super::outbox::Outbox;
use super::registry::Daemon;
use super::terminal::Terminal;
use super::Config;
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;
use xshell_core::agent_status::{AgentHooks, AgentStatus};

/// The hooks for this Daemon's agents, with their Claude Code settings file written. `None`
/// (agents launch without hooks) without an event executable or when the file cannot be
/// written.
pub(crate) fn hooks(cfg: &Config) -> Option<AgentHooks> {
    let mut hooks = AgentHooks {
        exe: cfg.event_exe.clone()?,
        endpoint: cfg.paths.socket.to_string_lossy().into_owned(),
        claude_settings: cfg.paths.claude_hooks.clone(),
        pi_extension: None,
    };
    if let Err(e) = hooks.prepare_pi_extension() {
        crate::log!("WARN", "Pi status integration unavailable: {e}");
    }
    match hooks.write_claude_settings() {
        Ok(()) => Some(hooks),
        Err(e) => {
            crate::log!(
                "WARN",
                "agents launch without status hooks: cannot write {}: {e}",
                hooks.claude_settings.display()
            );
            None
        }
    }
}

/// `term.event`: a hook reports `status` for `terminal`'s process `run`. Refused for an
/// unknown Terminal, an older run and a Terminal whose agent reports none. A `session` it
/// names is checked and linked later, by the last-line worker (`session_link`): no file is
/// read here, the hook client is waiting.
pub(crate) fn on_event(
    d: &Arc<Daemon>,
    ob: &Outbox,
    id: Option<u64>,
    terminal: Uuid,
    run: u64,
    status: AgentStatus,
    session: Option<String>,
) {
    let reg = d.reg.lock().unwrap();
    let r = match reg.terminals.get(&terminal) {
        None => Err(format!("unknown terminal {terminal}")),
        Some(t) => t
            .on_agent_event(d, run, status)
            .inspect(|_| {
                if let Some(sid) = session {
                    // Before the request below: its read checks the link first.
                    t.request_link(sid);
                }
                // Accepted: the agent's session has a new message, also when the status
                // repeats (another turn finished).
                d.last_lines.request(terminal);
                d.session_streams.wake(terminal);
            })
            .map(|changed| {
                if changed && !reg.frozen {
                    d.broadcast_terminals(&reg);
                    // The agent reported it itself: a push may go out (input never pushes).
                    d.push.notify(terminal, run, status);
                }
                Value::Null
            }),
    };
    drop(reg);
    reply(ob, id, r);
}

/// `t`'s Agent Status changed by itself (input, output, exit): tell every connection, if
/// `t` is the Terminal listed under its UUID.
pub(crate) fn changed(d: &Daemon, t: &Terminal) {
    let reg = d.reg.lock().unwrap();
    let listed = reg
        .terminals
        .get(&t.id)
        .is_some_and(|c| std::ptr::eq(Arc::as_ptr(c), t));
    if listed && !reg.frozen {
        d.broadcast_terminals(&reg);
    }
    drop(reg);
    if listed {
        d.last_lines.request(t.id);
        d.session_streams.wake(t.id);
    }
}
