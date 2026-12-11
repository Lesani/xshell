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
use xshell_protocol::agent_control::{AgentError, CallerClaim, ErrorCode, TerminalRef};

/// The caller of one `agent.op`.
#[derive(Clone)]
pub(crate) enum Caller {
    /// A Terminal's run.
    Terminal { t: Arc<Terminal>, run: u64 },
    /// The user on this Host: a process outside xshell's Terminals.
    User { pid: Option<u32> },
    /// A Terminal on another Host, calling through that Host's Peer connection (slice 5).
    /// `host` (its sign key) and `host_name` are the authenticated session's Roster member,
    /// never a request field; `terminal` is which of its own Terminals that Host says calls
    /// (a taken-over Host can name any of its own, never another Host's); `run`, `name` and
    /// `agent` are informational (cleaned). `control`: the generation of Control across Hosts
    /// this Host's record gives that Terminal, as read under the registry lock (rechecked at
    /// every effect, `rights_ops::current_caller`).
    Peer {
        host: String,
        host_name: String,
        terminal: Uuid,
        run: u64,
        name: Option<String>,
        agent: Option<String>,
        control: Option<u64>,
        /// The Control generation the request says it was issued under (a Link write is
        /// refused under any other).
        issued: Option<u64>,
        /// The session the request came on: every effect and every PTY write of the request
        /// (a queued message's included) holds it, so nothing happens once it is cut.
        session: super::peer_serve::PeerSession,
    },
}

impl Caller {
    pub fn terminal(&self) -> Option<&Arc<Terminal>> {
        match self {
            Caller::Terminal { t, .. } => Some(t),
            Caller::User { .. } | Caller::Peer { .. } => None,
        }
    }

    /// A Peer caller as the holder of a Link in this Host's records.
    pub fn peer_ref(&self) -> Option<TerminalRef> {
        match self {
            Caller::Peer { host, terminal, .. } => Some(TerminalRef {
                host: Some(host.clone()),
                terminal: *terminal,
            }),
            _ => None,
        }
    }

    /// What this caller's rate limits and waits are counted under: a Terminal's id, a key
    /// for a Peer's (Host, Terminal); the user: none.
    pub fn limit_key(&self) -> Option<Uuid> {
        match self {
            Caller::Terminal { t, .. } => Some(t.id),
            Caller::Peer { host, terminal, .. } => Some(peer_key(host, Some(*terminal))),
            Caller::User { .. } => None,
        }
    }

    /// A Peer caller's session, cut when that session ends.
    pub fn session(&self) -> Option<&super::peer_serve::PeerSession> {
        match self {
            Caller::Peer { session, .. } => Some(session),
            _ => None,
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
            Caller::Peer {
                host,
                terminal,
                run,
                ..
            } => format!("peer:{}:{terminal}.{run}", &host[..host.len().min(8)]),
        }
    }
}

/// A stable key for a Peer Host (`terminal: None`) or one of its Terminals, to count limits
/// and waits under.
pub(crate) fn peer_key(host: &str, terminal: Option<Uuid>) -> Uuid {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"xshell-peer\0");
    h.update(host.as_bytes());
    h.update(b"\0");
    if let Some(t) = terminal {
        h.update(t.as_bytes());
    }
    let mut b = [0u8; 16];
    b.copy_from_slice(&h.finalize()[..16]);
    Uuid::from_bytes(b)
}

fn err(code: ErrorCode, message: impl Into<String>) -> AgentError {
    AgentError::new(code, message)
}

/// Bind the caller of an operation (registry locked): `pid` is the process at the other end
/// of the connection, when known; `embedded`: an in-process connection of the program that
/// runs this Daemon.
///
/// Where process membership can be read (Linux, Windows), a reading that failed is not a
/// verified non-member (review F5): without a valid claim such a caller is refused
/// (`caller_unverified`), never taken for the user.
pub(crate) fn bind(
    reg: &Registry,
    claim: Option<&CallerClaim>,
    pid: Option<u32>,
    embedded: bool,
) -> Result<Caller, AgentError> {
    let seen = match pid {
        Some(p) => observe(reg, p),
        // The process that runs this Daemon in-process (the Desktop, a test): the user.
        None if embedded => Seen::Outside,
        None if OBSERVES => Seen::Unknown,
        None => Seen::Outside,
    };
    if let Seen::In(t) = seen {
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
        return match seen {
            Seen::Unknown => Err(err(
                ErrorCode::CallerUnverified,
                "the calling process could not be checked; run it from a Terminal of xshell \
                 (with its XSHELL_TERMINAL_ID and XSHELL_TERMINAL_KEY) or outside xshell",
            )),
            _ => Ok(Caller::User { pid }),
        };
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

/// What reading a process's membership found.
pub(crate) enum Seen {
    /// It runs in this listed Terminal.
    #[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
    In(Arc<Terminal>),
    /// Verified: in none of them.
    Outside,
    /// It could not be read.
    Unknown,
}

/// Whether this platform reads process membership (macOS does not, xshell#145).
pub(crate) const OBSERVES: bool = cfg!(any(target_os = "linux", windows));

/// Where process `pid` runs, as far as this platform can tell: on one that reads no process
/// membership (macOS) every process is [`Seen::Unknown`], never a verified non-member
/// (slice 6, R2).
pub(crate) fn seen(reg: &Registry, pid: u32) -> Seen {
    if OBSERVES {
        observe(reg, pid)
    } else {
        Seen::Unknown
    }
}

/// The listed Terminal process `pid` belongs to (Linux): its session is a Terminal's (the
/// leader started it with `setsid`; the session lives on, and its id stays reserved, while
/// any process of it runs, also after the leader ended), or a Terminal's leader is among its
/// ancestors (a process that left the session with its own `setsid`).
#[cfg(target_os = "linux")]
fn observe(reg: &Registry, pid: u32) -> Seen {
    observe_with(reg, pid, &stat_fields)
}

#[cfg(target_os = "linux")]
fn observe_with(reg: &Registry, pid: u32, stat: &dyn Fn(u32) -> Option<Stat>) -> Seen {
    let sessions: Vec<(u32, &Arc<Terminal>)> = reg
        .terminals
        .values()
        .filter_map(|t| t.session_leader().map(|p| (p, t)))
        .collect();
    let leaders: Vec<(u32, &Arc<Terminal>)> = reg
        .terminals
        .values()
        .filter_map(|t| t.leader_pid().map(|p| (p, t)))
        .collect();
    let find = |list: &[(u32, &Arc<Terminal>)], p: u32| {
        list.iter()
            .find(|(l, _)| *l == p)
            .map(|(_, t)| (*t).clone())
    };
    let Some(me) = stat(pid) else {
        return Seen::Unknown;
    };
    if let Some(t) = find(&sessions, me.session) {
        return Seen::In(t);
    }
    let mut p = pid;
    let mut st = me;
    for _ in 0..64 {
        if let Some(t) = find(&leaders, p) {
            return Seen::In(t);
        }
        match st.parent {
            0 | 1 => return Seen::Outside,
            pp if pp == p => return Seen::Outside,
            pp => {
                p = pp;
                st = match stat(p) {
                    Some(s) => s,
                    // The parent ended meanwhile: its child was re-parented (to 1 or a
                    // subreaper); read the child again.
                    None => return Seen::Unknown,
                };
            }
        }
    }
    Seen::Unknown
}

#[cfg(windows)]
fn observe(reg: &Registry, pid: u32) -> Seen {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        return Seen::Unknown;
    }
    let mut seen = Seen::Outside;
    for t in reg.terminals.values() {
        let Some(j) = t.job() else { continue };
        match j.contains(h as std::os::windows::io::RawHandle) {
            Ok(true) => {
                seen = Seen::In(t.clone());
                break;
            }
            Ok(false) => {}
            Err(_) => seen = Seen::Unknown,
        }
    }
    unsafe { CloseHandle(h) };
    seen
}

/// macOS and others: no process tree is read (xshell#145); the key decides.
#[cfg(not(any(target_os = "linux", windows)))]
fn observe(_reg: &Registry, _pid: u32) -> Seen {
    Seen::Outside
}

/// What `/proc/<pid>/stat` says about a process's place.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stat {
    pub parent: u32,
    pub session: u32,
}

/// `/proc/<pid>/stat` as bytes: the fields after the command name (which may hold spaces,
/// parentheses and bytes that are not UTF-8).
#[cfg(target_os = "linux")]
fn stat_fields(pid: u32) -> Option<Stat> {
    parse_stat(&std::fs::read(format!("/proc/{pid}/stat")).ok()?)
}

#[cfg(target_os = "linux")]
pub(crate) fn parse_stat(b: &[u8]) -> Option<Stat> {
    let close = b.iter().rposition(|&c| c == b')')?;
    let rest = std::str::from_utf8(&b[close + 1..]).ok()?;
    // state ppid pgrp session …
    let f: Vec<&str> = rest.split_ascii_whitespace().collect();
    Some(Stat {
        parent: f.get(1)?.parse().ok()?,
        session: f.get(3)?.parse().ok()?,
    })
}

/// The session id of process `pid`.
#[cfg(all(test, target_os = "linux"))]
fn session_of(pid: u32) -> Option<u32> {
    stat_fields(pid).map(|s| s.session)
}

/// A Terminal named by a caller: a full UUID, or a unique prefix of at least 8 hex digits
/// among `candidates` (the Terminals the caller sees).
pub(crate) fn resolve<'a>(
    candidates: impl Iterator<Item = &'a Arc<Terminal>>,
    name: &str,
) -> Result<Arc<Terminal>, AgentError> {
    let all: Vec<&Arc<Terminal>> = candidates.collect();
    let ids: Vec<Uuid> = all.iter().map(|t| t.id).collect();
    let id = resolve_id(&ids, name)?;
    Ok(all
        .into_iter()
        .find(|t| t.id == id)
        .expect("resolved among them")
        .clone())
}

/// [`resolve`] among ids.
pub(crate) fn resolve_id(ids: &[Uuid], name: &str) -> Result<Uuid, AgentError> {
    let name = name.trim().to_ascii_lowercase();
    if let Ok(id) = Uuid::parse_str(&name) {
        return ids
            .iter()
            .find(|t| **t == id)
            .copied()
            .ok_or_else(|| err(ErrorCode::UnknownTerminal, format!("unknown terminal {id}")));
    }
    let hex: String = name.chars().filter(|c| *c != '-').collect();
    if hex.len() < 8 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(err(
            ErrorCode::BadRequest,
            format!("{name:?} is no terminal id (a UUID or at least 8 hex digits)"),
        ));
    }
    let mut hits = ids
        .iter()
        .filter(|t| t.simple().to_string().starts_with(&hex));
    match (hits.next(), hits.next()) {
        (Some(t), None) => Ok(*t),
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
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_has_a_session_and_a_parent() {
        let me = std::process::id();
        assert!(session_of(me).is_some());
        assert!(stat_fields(me).is_some_and(|s| s.parent > 0));
        assert_eq!(session_of(u32::MAX), None);
    }

    /// Review F5: a command name that is not UTF-8 (and holds a parenthesis and spaces) is
    /// still read.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_name_that_is_not_utf8_is_read() {
        let mut stat = b"4242 (we\xff\xfe ird) name) S 77 4242 4242 34816 4242 4194560".to_vec();
        stat.extend_from_slice(b" 0 0 0 0\n");
        assert_eq!(
            parse_stat(&stat),
            Some(Stat {
                parent: 77,
                session: 4242
            })
        );
        assert_eq!(parse_stat(b"4242 (no close S 1 2 3"), None);
    }

    /// Review F9: a prefix resolves among the given ids only.
    #[test]
    fn a_prefix_resolves_among_the_candidates_only() {
        let a = Uuid::parse_str("aaaaaaaa-0000-4000-8000-000000000001").unwrap();
        let b = Uuid::parse_str("aaaaaaaa-0000-4000-8000-000000000002").unwrap();
        assert_eq!(resolve_id(&[a], "aaaaaaaa").unwrap(), a);
        assert_eq!(
            resolve_id(&[a, b], "aaaaaaaa").unwrap_err().code,
            ErrorCode::AmbiguousTerminal
        );
        assert_eq!(
            resolve_id(&[a], &b.to_string()).unwrap_err().code,
            ErrorCode::UnknownTerminal
        );
    }
}
