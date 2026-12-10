//! Who calls the agent surface (ADR-0023, amendment B1). The Daemon decides, not the caller:
//!
//! 1. The calling process is found in a Terminal (Linux: its session is the Terminal's, or a
//!    Terminal's leader is among its ancestors; Windows: it is in the Terminal's Job): that
//!    Terminal, whatever its environment says.
//! 2. Otherwise a claim (`XSHELL_TERMINAL_ID` and `XSHELL_TERMINAL_KEY`) that names a listed
//!    Terminal's current run with its key: that Terminal.
//! 3. A claim that does not hold is refused, never taken for the user.
//! 4. No claim: the user.
//!
//! macOS reads no process tree (xshell#145): there a caller is known by its key only.

use super::registry::Registry;
use super::terminal::Terminal;
use std::sync::Arc;
use uuid::Uuid;
use xshell_protocol::agent_control::{AgentError, CallerClaim, ErrorCode};

/// The caller of one `agent.op`.
#[derive(Clone)]
pub(crate) enum Caller {
    /// A Terminal's run.
    Terminal { t: Arc<Terminal>, run: u64 },
    /// The user on this Host: a process outside xshell's Terminals.
    User { pid: Option<u32> },
}

#[allow(dead_code)] // used by the operations (step A4)
impl Caller {
    pub fn terminal(&self) -> Option<&Arc<Terminal>> {
        match self {
            Caller::Terminal { t, .. } => Some(t),
            Caller::User { .. } => None,
        }
    }

    pub fn is_user(&self) -> bool {
        matches!(self, Caller::User { .. })
    }

    /// The caller in the audit line: `<uuid>.<run>` or `user(<pid>)`.
    pub fn audit(&self) -> String {
        match self {
            Caller::Terminal { t, run } => format!("{}.{run}", t.id),
            Caller::User { pid: Some(p) } => format!("user({p})"),
            Caller::User { pid: None } => "user(-)".into(),
        }
    }
}

fn err(code: ErrorCode, message: impl Into<String>) -> AgentError {
    AgentError::new(code, message)
}

/// Bind the caller of an operation (registry locked): `pid` is the process at the other end
/// of the connection, when known.
pub(crate) fn bind(
    reg: &Registry,
    claim: Option<&CallerClaim>,
    pid: Option<u32>,
) -> Result<Caller, AgentError> {
    if let Some(t) = pid.and_then(|p| observe(reg, p)) {
        let run = t.run;
        if let Some(c) = claim {
            if c.terminal != t.id {
                crate::log!(
                    "INFO",
                    "agent surface: a caller in terminal {} claims {}; taken for {}",
                    t.id,
                    c.terminal,
                    t.id
                );
            }
        }
        return Ok(Caller::Terminal { t, run });
    }
    let Some(c) = claim else {
        return Ok(Caller::User { pid });
    };
    let t = reg.terminals.get(&c.terminal).ok_or_else(|| {
        err(
            ErrorCode::CallerUnknown,
            format!("no terminal {} on this Host", c.terminal),
        )
    })?;
    if t.run != c.run {
        return Err(err(
            ErrorCode::CallerStaleRun,
            format!(
                "terminal {} was relaunched or restarted since this process started",
                c.terminal
            ),
        ));
    }
    if !t.caller_key_is(&c.key) {
        return Err(err(
            ErrorCode::CallerUnverified,
            format!("the key does not match terminal {}", c.terminal),
        ));
    }
    if t.is_exited() {
        return Err(err(
            ErrorCode::CallerStaleRun,
            format!("terminal {}'s process has ended", c.terminal),
        ));
    }
    Ok(Caller::Terminal {
        t: t.clone(),
        run: c.run,
    })
}

/// The listed, running Terminal process `pid` belongs to.
#[cfg(target_os = "linux")]
fn observe(reg: &Registry, pid: u32) -> Option<Arc<Terminal>> {
    let leaders: Vec<(u32, &Arc<Terminal>)> = reg
        .terminals
        .values()
        .filter_map(|t| t.leader_pid().map(|p| (p, t)))
        .collect();
    let find = |p: u32| {
        leaders
            .iter()
            .find(|(l, _)| *l == p)
            .map(|(_, t)| (*t).clone())
    };
    // Its session: a Terminal's leader is the session leader (`setsid`).
    if let Some(t) = session_of(pid).and_then(find) {
        return Some(t);
    }
    // A process that left the session (its own `setsid`): its ancestors.
    let mut p = pid;
    for _ in 0..64 {
        if let Some(t) = find(p) {
            return Some(t);
        }
        match parent_of(p) {
            Some(pp) if pp > 1 && pp != p => p = pp,
            _ => break,
        }
    }
    None
}

#[cfg(windows)]
fn observe(reg: &Registry, pid: u32) -> Option<Arc<Terminal>> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        return None;
    }
    let found = reg
        .terminals
        .values()
        .filter(|t| t.leader_pid().is_some())
        .find(|t| {
            t.job().is_some_and(|j| {
                j.contains(h as std::os::windows::io::RawHandle)
                    .unwrap_or(false)
            })
        })
        .cloned();
    unsafe { CloseHandle(h) };
    found
}

/// macOS and others: no process tree is read (xshell#145); the key decides.
#[cfg(not(any(target_os = "linux", windows)))]
fn observe(_reg: &Registry, _pid: u32) -> Option<Arc<Terminal>> {
    None
}

/// `/proc/<pid>/stat`: the fields after the command name (which may hold spaces and
/// parentheses).
#[cfg(target_os = "linux")]
fn stat_fields(pid: u32) -> Option<Vec<String>> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &s[s.rfind(')')? + 1..];
    Some(rest.split_whitespace().map(str::to_string).collect())
}

/// The session id of process `pid`.
#[cfg(target_os = "linux")]
pub(crate) fn session_of(pid: u32) -> Option<u32> {
    // state ppid pgrp session …
    stat_fields(pid)?.get(3)?.parse().ok()
}

#[cfg(target_os = "linux")]
fn parent_of(pid: u32) -> Option<u32> {
    stat_fields(pid)?.get(1)?.parse().ok()
}

#[allow(dead_code)] // used by the operations (step A4)
/// A Terminal named by a caller: a full UUID, or a unique prefix of at least 8 hex digits
/// among `candidates`.
pub(crate) fn resolve<'a>(
    candidates: impl Iterator<Item = &'a Arc<Terminal>>,
    name: &str,
) -> Result<Arc<Terminal>, AgentError> {
    let name = name.trim().to_ascii_lowercase();
    let all: Vec<&Arc<Terminal>> = candidates.collect();
    if let Ok(id) = Uuid::parse_str(&name) {
        return all
            .into_iter()
            .find(|t| t.id == id)
            .cloned()
            .ok_or_else(|| err(ErrorCode::UnknownTerminal, format!("unknown terminal {id}")));
    }
    let hex: String = name.chars().filter(|c| *c != '-').collect();
    if hex.len() < 8 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(err(
            ErrorCode::BadRequest,
            format!("{name:?} is no terminal id (a UUID or at least 8 hex digits)"),
        ));
    }
    let mut hits = all
        .into_iter()
        .filter(|t| t.id.simple().to_string().starts_with(&hex));
    match (hits.next(), hits.next()) {
        (Some(t), None) => Ok(t.clone()),
        (None, _) => Err(err(
            ErrorCode::UnknownTerminal,
            format!("no terminal starts with {name}"),
        )),
        (Some(_), Some(_)) => Err(err(
            ErrorCode::AmbiguousTerminal,
            format!("more than one terminal starts with {name}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_has_a_session_and_a_parent() {
        let me = std::process::id();
        assert!(super::session_of(me).is_some());
        assert!(super::parent_of(me).is_some_and(|p| p > 0));
        assert_eq!(super::session_of(u32::MAX), None);
    }
}
