//! The client side of the agent surface (ADR-0023), shared by `xshelld ctl` and
//! `xshelld mcp`: one connection to the Daemon's local socket per operation.
//!
//! The Daemon sends its `hello` first. The client answers with its own, which lists
//! `agent.surface`, then sends one `agent.op` and reads frames until its `res`. The
//! Daemon sends nothing else on such a connection. A Daemon whose hello lacks
//! `agent.control` does not serve the surface: that is "unreachable" to the caller, not a
//! refusal.
//!
//! The caller claim comes from the Terminal's environment ([`claim_from_env`]). It is
//! no credential for the user's own machine: the Daemon observes the caller too, and what
//! it observes wins over the claim.

use serde_json::Value;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_protocol::agent_control::{AgentError, AgentOp, CallerClaim};
use xshell_protocol::frame::{read_frame, Frame, MAX_FRAME_LEN};
use xshell_protocol::msg::{decode_server, encode_msg, ClientMsg, Hello, ServerMsg};
use xshell_protocol::{cap, PROTOCOL};

/// Why an operation gave no answer, or which one the Daemon refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallError {
    /// No Daemon, no `agent.control`, a broken connection, or no answer in time.
    Unreachable(String),
    /// The Daemon answered with a refusal.
    Refused(AgentError),
}

/// [`SendFn`] without the thread bounds, for a borrowed closure.
pub type CallFn<'a> =
    dyn Fn(&Path, Option<&CallerClaim>, &AgentOp, Duration) -> Result<Value, CallError> + 'a;

/// Sends one operation and returns its result. Injected in unit tests.
pub type SendFn = dyn Fn(&Path, Option<&CallerClaim>, &AgentOp, Duration) -> Result<Value, CallError>
    + Send
    + Sync;

/// How long a connection waits for an operation: the wait's own limit plus ten seconds, else
/// fifteen seconds.
pub fn call_timeout(op: &AgentOp) -> Duration {
    match op {
        AgentOp::Wait { timeout_s, .. } => Duration::from_secs(
            timeout_s.unwrap_or(xshell_protocol::agent_control::WAIT_DEFAULT_S) + 10,
        ),
        // R8: longer than the Daemon waits for its Desktop (approve 45 s, remove 45 s).
        AgentOp::RingApprove { .. } | AgentOp::RingStatus | AgentOp::RingUpdate { .. } => {
            Duration::from_secs(60)
        }
        AgentOp::RingRemove { .. } => Duration::from_secs(30),
        AgentOp::Held {
            after: Some(_),
            timeout_s,
        } => Duration::from_secs(
            timeout_s
                .unwrap_or(xshell_protocol::agent_control::HELD_WAIT_DEFAULT_S)
                .min(xshell_protocol::agent_control::HELD_WAIT_MAX_S)
                + 10,
        ),
        AgentOp::RingRemoval { timeout_s, .. } => Duration::from_secs(
            timeout_s
                .unwrap_or(xshell_protocol::ring_admin::REMOVAL_WAIT_DEFAULT_S)
                .min(xshell_protocol::ring_admin::REMOVAL_WAIT_MAX_S)
                + 10,
        ),
        _ => Duration::from_secs(15),
    }
}

/// The claim of `XSHELL_TERMINAL_ID` (`<uuid>.<run>`) and `XSHELL_TERMINAL_KEY`: `None` when
/// either is unset or empty; an error when the id is malformed.
pub fn claim_from_env(
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Option<CallerClaim>, String> {
    let get = |k: &str| env(k).filter(|v| !v.is_empty());
    let (Some(id), Some(key)) = (
        get(xshell_core::agent_status::TERMINAL_ID_ENV),
        get(xshell_core::agent_status::TERMINAL_KEY_ENV),
    ) else {
        return Ok(None);
    };
    let bad = || {
        format!(
            "{} is malformed (expected <terminal>.<run>)",
            xshell_core::agent_status::TERMINAL_ID_ENV
        )
    };
    let (terminal, run) = id
        .to_str()
        .and_then(|s| s.rsplit_once('.'))
        .and_then(|(t, r)| Some((t.parse::<Uuid>().ok()?, r.parse::<u64>().ok()?)))
        .ok_or_else(bad)?;
    let key = key
        .into_string()
        .map_err(|_| "XSHELL_TERMINAL_KEY is not UTF-8".to_string())?;
    Ok(Some(CallerClaim { terminal, run, key }))
}

/// Run `op` against the Daemon at `socket`, all within `timeout`, connecting included.
pub fn call(
    socket: &Path,
    claim: Option<&CallerClaim>,
    op: &AgentOp,
    timeout: Duration,
) -> Result<Value, CallError> {
    let deadline = Instant::now() + timeout;
    let mut s = connect(socket, deadline).map_err(|e| {
        CallError::Unreachable(format!(
            "cannot reach the xshell Daemon at {}: {e}",
            socket.display()
        ))
    })?;
    exchange(&mut s, claim, op, deadline)
}

fn unreachable(e: impl std::fmt::Display) -> CallError {
    CallError::Unreachable(e.to_string())
}

/// Hello both ways, the operation, and its `res`.
fn exchange(
    s: &mut (impl Read + Write),
    claim: Option<&CallerClaim>,
    op: &AgentOp,
    deadline: Instant,
) -> Result<Value, CallError> {
    // The Daemon's hello comes first and says whether it serves the surface.
    loop {
        match read_frame(s, MAX_FRAME_LEN).map_err(unreachable)? {
            None => return Err(unreachable("the Daemon closed the connection")),
            Some(Frame::Json(j)) => match decode_server(&j) {
                Ok(ServerMsg::Hello(h)) => {
                    if !h.capabilities.iter().any(|c| c == cap::AGENT_CONTROL) {
                        return Err(unreachable(
                            "this xshell Daemon is too old for agent control (no agent.control)",
                        ));
                    }
                    break;
                }
                Ok(ServerMsg::Error { message, .. }) => return Err(unreachable(message)),
                _ => {}
            },
            Some(_) => {}
        }
        if Instant::now() >= deadline {
            return Err(unreachable("no answer in time"));
        }
    }
    let hello = ClientMsg::Hello(Hello {
        protocol: PROTOCOL,
        version: env!("CARGO_PKG_VERSION").into(),
        capabilities: vec![cap::AGENT_SURFACE.into()],
        build: None,
        desktop: None,
    });
    let request = ClientMsg::AgentOp {
        caller: claim.cloned(),
        op: op.clone(),
    };
    let mut out = encode_msg(&hello, None).map_err(unreachable)?;
    out.extend(encode_msg(&request, Some(1)).map_err(unreachable)?);
    s.write_all(&out)
        .and_then(|_| s.flush())
        .map_err(unreachable)?;
    loop {
        if Instant::now() >= deadline {
            return Err(unreachable("no answer in time"));
        }
        match read_frame(s, MAX_FRAME_LEN).map_err(unreachable)? {
            None => {
                return Err(unreachable(
                    "the Daemon closed the connection before it answered (it is shutting down, \
                     or an idle surface connection was closed); try the operation again",
                ))
            }
            Some(Frame::Json(j)) => match decode_server(&j) {
                Ok(ServerMsg::Res(r)) if r.id == 1 => {
                    return r
                        .outcome
                        .into_result()
                        .map_err(|e| CallError::Refused(AgentError::parse(&e)))
                }
                Ok(ServerMsg::Error { message, .. }) => return Err(unreachable(message)),
                _ => {}
            },
            Some(_) => {}
        }
    }
}

/// A stream whose every read and write is bounded by one deadline.
#[cfg(unix)]
struct Bound {
    s: std::os::unix::net::UnixStream,
    deadline: Instant,
}

#[cfg(unix)]
impl Bound {
    fn left(&self) -> io::Result<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(io::Error::from(io::ErrorKind::TimedOut))
        } else {
            Ok(left)
        }
    }
}

#[cfg(unix)]
impl Read for Bound {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.s.set_read_timeout(Some(self.left()?))?;
        self.s.read(buf).map_err(timed_out)
    }
}

#[cfg(unix)]
impl Write for Bound {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.s.set_write_timeout(Some(self.left()?))?;
        self.s.write(buf).map_err(timed_out)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(unix)]
fn timed_out(e: io::Error) -> io::Error {
    if e.kind() == io::ErrorKind::WouldBlock {
        io::Error::new(io::ErrorKind::TimedOut, "no answer in time")
    } else {
        e
    }
}

#[cfg(unix)]
fn connect(socket: &Path, deadline: Instant) -> io::Result<Bound> {
    // A listener whose backlog is full blocks a connect: do it on a thread the deadline
    // can abandon.
    let (tx, rx) = std::sync::mpsc::channel();
    let path = socket.to_path_buf();
    std::thread::spawn(move || {
        let _ = tx.send(std::os::unix::net::UnixStream::connect(path));
    });
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(r) => Ok(Bound { s: r?, deadline }),
        Err(_) => Err(io::Error::from(io::ErrorKind::TimedOut)),
    }
}

/// A pipe bound by an absolute deadline: each operation waits only for the time left.
#[cfg(windows)]
struct Bound {
    s: xshell_core::pipe::PipeStream,
    deadline: Instant,
}

#[cfg(windows)]
impl Bound {
    fn left(&self) -> io::Result<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        Ok(left)
    }
}

#[cfg(windows)]
impl Read for Bound {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.left()?;
        self.s.read_within(buf, Some(left))
    }
}

#[cfg(windows)]
impl Write for Bound {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let left = self.left()?;
        self.s.write_within(buf, Some(left))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
fn connect(socket: &Path, deadline: Instant) -> io::Result<Bound> {
    let s = xshell_core::pipe::connect(socket, deadline, &|| false)?;
    Ok(Bound { s, deadline })
}

#[cfg(not(any(unix, windows)))]
struct Bound;

#[cfg(not(any(unix, windows)))]
impl Read for Bound {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("no local socket on this platform"))
    }
}

#[cfg(not(any(unix, windows)))]
impl Write for Bound {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::other("no local socket on this platform"))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(not(any(unix, windows)))]
fn connect(_: &Path, _: Instant) -> io::Result<Bound> {
    Err(io::Error::other("no local socket on this platform"))
}
