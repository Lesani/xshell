//! Errors the frontend sees, and the hint that turns ssh's stderr into a remedy.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::io;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostErrorCode {
    UnknownHost,
    Offline,
    Incompatible,
    Timeout,
    /// The Daemon answered with an error string (the same text a local command returns).
    Remote,
    Busy,
    Invalid,
    /// An open whose cleanup is unconfirmed, or a custom-name write installed without
    /// confirmed durability. Reconcile observed state; this is not a clean refusal.
    Indeterminate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostError {
    pub code: HostErrorCode,
    pub message: String,
}

impl HostError {
    pub fn new(code: HostErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
    pub fn offline(m: impl Into<String>) -> Self {
        Self::new(HostErrorCode::Offline, m)
    }
    pub fn busy() -> Self {
        Self::new(HostErrorCode::Busy, "the connection's send queue is full")
    }
    pub fn invalid(m: impl Into<String>) -> Self {
        Self::new(HostErrorCode::Invalid, m)
    }
    pub fn remote(m: impl Into<String>) -> Self {
        Self::new(HostErrorCode::Remote, m)
    }
    /// The Daemon's error text as an error: [`HostErrorCode::Indeterminate`] when it says
    /// the outcome is open, otherwise [`HostErrorCode::Remote`].
    pub fn from_daemon(m: String) -> Self {
        if m.starts_with(xshell_protocol::OPEN_INDETERMINATE)
            || m.starts_with(xshell_protocol::CUSTOM_TITLE_NOT_DURABLE)
        {
            Self::new(HostErrorCode::Indeterminate, m)
        } else {
            Self::remote(m)
        }
    }
    pub fn timeout(m: impl Into<String>) -> Self {
        Self::new(HostErrorCode::Timeout, m)
    }
    pub(crate) fn mutation_outcome(self) -> Self {
        match self.code {
            HostErrorCode::Offline | HostErrorCode::Timeout => Self::new(HostErrorCode::Indeterminate,
                format!("Host mutation outcome unknown; reconcile actual Terminals before another action: {}", self.message)),
            _ => self,
        }
    }
    /// A connection lost after the request was sent: the Daemon may have applied it, so the
    /// outcome is unknown (`indeterminate`), unlike `offline` before anything was sent. A
    /// timeout keeps its own code.
    pub(crate) fn lost_after_send(self) -> Self {
        match self.code {
            HostErrorCode::Offline => Self::new(
                HostErrorCode::Indeterminate,
                format!(
                    "the connection closed before the Daemon answered; outcome unknown: {}",
                    self.message
                ),
            ),
            _ => self,
        }
    }
    pub fn unknown_host(id: &str) -> Self {
        Self::new(HostErrorCode::UnknownHost, format!("unknown host {id}"))
    }
}

/// The refusal of `term.rights` before anything is sent: the Host's Daemon lacks
/// `agent.control`, or the broker owner lacks the `rights` feature. [`RightsError`] names it
/// `update-needed`.
pub const RIGHTS_UNSUPPORTED: &str = "Agent access needs a newer xshell";

/// The error of a change of a Terminal's rights (`host_term_rights`), as the frontend sees
/// it: `code` is the Daemon's error code (snake_case, `already_held`, …) when the Daemon
/// refused the change, `update-needed` when nothing was sent because the Daemon or the
/// broker owner is too old, else the [`HostErrorCode`] (kebab-case).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RightsError {
    pub code: String,
    pub message: String,
}

impl RightsError {
    pub const UPDATE_NEEDED: &'static str = "update-needed";

    /// Read a Daemon refusal (`code: "remote"`, text `<code>: <message>`, D8) and the
    /// update refusal out of a [`HostError`]; anything else keeps its own code.
    pub fn from_host(e: HostError) -> RightsError {
        use xshell_protocol::agent_control::ErrorCode;
        match e.code {
            HostErrorCode::Remote => {
                if let Some((code, message)) = e.message.split_once(": ") {
                    if let Some(code) = ErrorCode::parse(code) {
                        return RightsError {
                            code: code.as_str().to_string(),
                            message: message.to_string(),
                        };
                    }
                }
            }
            HostErrorCode::Invalid if e.message.starts_with(RIGHTS_UNSUPPORTED) => {
                return RightsError {
                    code: Self::UPDATE_NEEDED.into(),
                    message: e.message,
                }
            }
            _ => {}
        }
        let code = serde_json::to_value(e.code)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| "remote".into());
        RightsError {
            code,
            message: e.message,
        }
    }
}

impl From<HostError> for RightsError {
    fn from(e: HostError) -> Self {
        RightsError::from_host(e)
    }
}

impl fmt::Display for RightsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HostError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostErrorHint {
    HostKey,
    PermissionDenied,
    Unresolved,
    Unreachable,
    SshMissing,
    UnsupportedPlatform,
    BinaryUnavailable,
    DaemonCommandFailed,
    /// The Host's Daemon is run by xshell there, and xshell is closed (ADR-0005).
    XshellNotRunning,
    /// An explicit update failed; retain its error while ordinary reconnect retries continue.
    UpdateFailed,
}

/// Map an ssh failure to a hint. `stderr` is ssh's (and the remote command's) stderr.
pub fn classify_ssh_failure(
    stderr: &str,
    spawn_err: Option<&io::Error>,
    exit: Option<i32>,
) -> Option<HostErrorHint> {
    if spawn_err.is_some_and(|e| e.kind() == io::ErrorKind::NotFound) {
        return Some(HostErrorHint::SshMissing);
    }
    let s = stderr;
    let has = |needle: &str| s.contains(needle);
    if exit == Some(xshell_protocol::NOT_RUNNING_EXIT) && has(xshell_protocol::NOT_RUNNING_MESSAGE)
    {
        return Some(HostErrorHint::XshellNotRunning);
    }
    if has("Host key verification failed")
        || has("REMOTE HOST IDENTIFICATION HAS CHANGED")
        || has("host key is known for")
        || has("No matching host key")
    {
        return Some(HostErrorHint::HostKey);
    }
    if has("Permission denied (") || has("Too many authentication failures") {
        return Some(HostErrorHint::PermissionDenied);
    }
    if has("Could not resolve hostname")
        || has("Name or service not known")
        || has("nodename nor servname")
        || has("Temporary failure in name resolution")
    {
        return Some(HostErrorHint::Unresolved);
    }
    if has("Connection refused")
        || has("timed out")
        || has("No route to host")
        || has("Network is unreachable")
        || has("Connection reset")
        || has("Connection closed by")
    {
        return Some(HostErrorHint::Unreachable);
    }
    if exit == Some(127)
        || exit == Some(126)
        || has("not found")
        || has("No such file")
        || has("Permission denied")
    {
        return Some(HostErrorHint::DaemonCommandFailed);
    }
    None
}

/// Why a switch of the Local Host's Daemon mode (`LocalDaemon::switch`) did not end in the
/// mode asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchError {
    /// Another xshell's GUI-bound Daemon runs the Terminals; it is never ended from here.
    OtherApp,
    /// The Daemon of the target mode did not become usable in time.
    Timeout,
    /// More Terminals run than the user confirmed would restart (the count now running).
    ConfirmAgain(usize),
    Failed(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use HostErrorHint::*;

    #[test]
    fn classify_ssh_failure_table() {
        let c = |s: &str| classify_ssh_failure(s, None, Some(255));
        assert_eq!(c("Host key verification failed.\r\n"), Some(HostKey));
        assert_eq!(
            c("user@h: Permission denied (publickey)."),
            Some(PermissionDenied)
        );
        assert_eq!(
            c("ssh: Could not resolve hostname nope.invalid: Name or service not known"),
            Some(Unresolved)
        );
        assert_eq!(
            c("ssh: connect to host h port 22: Connection refused"),
            Some(Unreachable)
        );
        assert_eq!(
            c("ssh: connect to host h port 22: Operation timed out"),
            Some(Unreachable)
        );
        assert_eq!(
            classify_ssh_failure("", None, Some(127)),
            Some(DaemonCommandFailed)
        );
        assert_eq!(
            classify_ssh_failure("sh: 1: /x/xshelld: not found", None, Some(2)),
            Some(DaemonCommandFailed)
        );
        let nf = io::Error::from(io::ErrorKind::NotFound);
        assert_eq!(classify_ssh_failure("", Some(&nf), None), Some(SshMissing));
        assert_eq!(classify_ssh_failure("weird", None, Some(1)), None);
    }

    #[test]
    fn classify_xshell_not_running() {
        let text = format!("xshelld: {}\n", xshell_protocol::NOT_RUNNING_MESSAGE);
        assert_eq!(
            classify_ssh_failure(&text, None, Some(4)),
            Some(XshellNotRunning)
        );
        // Only with the exit code that goes with it.
        assert_eq!(classify_ssh_failure(&text, None, Some(1)), None);
        assert_eq!(
            serde_json::to_string(&XshellNotRunning).unwrap(),
            r#""xshell-not-running""#
        );
    }

    #[test]
    fn custom_title_not_durable_is_indeterminate() {
        let message = format!("{} sync failed", xshell_protocol::CUSTOM_TITLE_NOT_DURABLE);
        let e = HostError::from_daemon(message.clone());
        assert_eq!(e.code, HostErrorCode::Indeterminate);
        assert_eq!(e.message, message);
        assert_eq!(
            HostError::from_daemon("cannot save the terminal list".into()).code,
            HostErrorCode::Remote
        );
    }

    #[test]
    fn rights_error_reads_the_daemon_code() {
        let e = RightsError::from_host(HostError::remote(
            "already_held: a41d already holds a Link to b2",
        ));
        assert_eq!(e.code, "already_held");
        assert_eq!(e.message, "a41d already holds a Link to b2");
        // Not a known code: the whole text, code remote.
        let e = RightsError::from_host(HostError::remote("unknown thing: x"));
        assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            ("remote", "unknown thing: x")
        );
        let e = RightsError::from_host(HostError::invalid(format!(
            "{RIGHTS_UNSUPPORTED}: update it"
        )));
        assert_eq!(e.code, "update-needed");
        assert_eq!(
            RightsError::from_host(HostError::offline("gone")).code,
            "offline"
        );
        assert_eq!(
            RightsError::from_host(HostError::unknown_host("h")).code,
            "unknown-host"
        );
        assert_eq!(
            RightsError::from_host(HostError::timeout("t").mutation_outcome()).code,
            "indeterminate"
        );
        assert_eq!(
            serde_json::to_string(&RightsError::from_host(HostError::remote(
                "not_found: no request"
            )))
            .unwrap(),
            r#"{"code":"not_found","message":"no request"}"#
        );
    }

    #[test]
    fn host_error_json() {
        assert_eq!(
            serde_json::to_string(&HostError::offline("m")).unwrap(),
            r#"{"code":"offline","message":"m"}"#
        );
        assert_eq!(
            serde_json::to_string(&HostError::unknown_host("h")).unwrap(),
            r#"{"code":"unknown-host","message":"unknown host h"}"#
        );
        assert_eq!(
            serde_json::to_string(&HostErrorHint::DaemonCommandFailed).unwrap(),
            r#""daemon-command-failed""#
        );
    }
}
