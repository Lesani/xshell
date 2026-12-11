//! Changes only a person may make need a connection a person can be at (slice 6, amendment
//! R2). A Desktop-role connection on the local socket whose process runs inside one of this
//! Host's Terminals is an agent speaking the Desktop protocol, not a person: it is refused
//! Control on, Answer prompts on and every grant (`person_only`). Like every right per
//! Terminal this is a guard against an agent that errs or was misled (ADR-0023), not a
//! boundary against a process that sets out to defeat it.
//!
//! - The Relay: an authenticated Ring Desktop of another computer; accepted.
//! - In process without a pid (the program that runs this Daemon): accepted.
//! - The local socket, direct or through the SSH bridge (`xshelld connect` run inside a
//!   Terminal is caught too): the peer process must be verified outside every Terminal
//!   (Linux: session and ancestors; Windows: the Terminals' Jobs). A process that cannot be
//!   read is refused.
//! - Where process membership is not read (macOS, xshell#145): only the connection of the
//!   app that started this Daemon (`serve --gui-bound --parent-pid`, the peer pid equal to
//!   that parent) is accepted; anything else is refused.
//!
//! The Host broker (other windows of the Desktop forward through the window that owns the
//! link) asks [`origin`] about the window it forwards for (`desktop.origin`) and refuses on
//! its own when the answer is not "outside".

use super::conn::Ingress;
use super::registry::Registry;
use super::rights_caller::{seen, Seen, OBSERVES};
use super::Daemon;
use xshell_protocol::agent_control::{AgentError, ErrorCode, RightsChange};

/// Refuse a change only a person may make on this connection, unless the connection is one a
/// person can be at. `pid` is the peer process of a local connection (for an in-process
/// connection, the pid the transport reported, `None` for the embedding program).
pub(crate) fn check(
    d: &Daemon,
    reg: &Registry,
    ingress: Ingress,
    pid: Option<u32>,
) -> Result<(), AgentError> {
    match ingress {
        Ingress::Relay => Ok(()),
        Ingress::InProcess if pid.is_none() => Ok(()),
        Ingress::InProcess | Ingress::LocalOrSsh | Ingress::Bridged => local(d, reg, pid),
    }
}

/// [`check`] for a `term.rights` change that only a person may make; other changes pass.
pub(crate) fn check_change(
    d: &Daemon,
    reg: &Registry,
    ingress: Ingress,
    pid: Option<u32>,
    change: &RightsChange,
) -> Result<(), AgentError> {
    if change.person_only() {
        check(d, reg, ingress, pid)
    } else {
        Ok(())
    }
}

/// macOS: only the window of the app that runs this Daemon makes person-only changes; a
/// second window (or any other process) is told so explicitly (Sol F1).
fn main_window_only() -> AgentError {
    AgentError::new(
        ErrorCode::MainWindowOnly,
        "on this computer only the xshell window that runs this Daemon can make this change; \
         make it there",
    )
}

fn refused(message: &str) -> AgentError {
    AgentError::new(ErrorCode::PersonOnly, message)
}

fn local(d: &Daemon, reg: &Registry, pid: Option<u32>) -> Result<(), AgentError> {
    let Some(pid) = pid else {
        return Err(refused(
            "the process of this connection could not be identified; only a person at the xshell \
             app can make this change",
        ));
    };
    if !OBSERVES {
        // macOS: the app that runs this Daemon, and nothing else.
        return if d.cfg.gui_bound.is_some_and(|g| g.parent_pid == pid) {
            Ok(())
        } else {
            Err(main_window_only())
        };
    }
    match seen(reg, pid) {
        Seen::Outside => Ok(()),
        Seen::In(t) => {
            crate::log!(
                "INFO",
                "term.rights: a change only a person may make came from a process in terminal {}; \
                 refused",
                t.id
            );
            Err(refused(
                "this connection comes from a process inside an xshell Terminal; only a person at \
                 the xshell app can make this change",
            ))
        }
        Seen::Unknown => Err(refused(
            "the process of this connection could not be checked; only a person at the xshell \
             app can make this change",
        )),
    }
}

/// `desktop.origin`: whether local process `pid` runs inside one of this Host's Terminals.
/// Asked only by a local connection that may itself make person-only changes.
pub(crate) fn origin(
    d: &Daemon,
    reg: &Registry,
    ingress: Ingress,
    asker: Option<u32>,
    pid: u32,
) -> Result<bool, AgentError> {
    if matches!(ingress, Ingress::Relay) {
        return Err(AgentError::new(
            ErrorCode::NotLocal,
            "desktop.origin is answered on the local socket only",
        ));
    }
    check(d, reg, ingress, asker)?;
    if !OBSERVES {
        // macOS: no process is inspected; a forwarded window is never verified (Sol F1).
        return Err(main_window_only());
    }
    match seen(reg, pid) {
        Seen::Outside => Ok(false),
        Seen::In(_) => Ok(true),
        Seen::Unknown => Err(AgentError::new(
            ErrorCode::CallerUnverified,
            "that process could not be checked",
        )),
    }
}
