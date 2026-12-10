//! The xshell MCP server in agent launches (ADR-0023, slice 4): the arguments that make an
//! agent CLI start `xshelld mcp --terminal-only --socket <socket>` as its MCP server named
//! [`SERVER_NAME`], for this one launch, without writing into the user's agent configuration.
//!
//! Verified against the installed CLIs (2026-12-10):
//! - Claude Code 2.1.341: `--mcp-config <configs...>` takes "JSON files or strings". The
//!   definition goes inline, as one word in the `=` form: the option takes several values, and
//!   only `--mcp-config=<json>` keeps the words after it (Startup Parameters, a first message)
//!   out of it. No file is written. The user's own MCP configuration still loads (we never
//!   pass `--strict-mcp-config`).
//! - Codex 0.175: `-c mcp_servers.xshell.{command,args,env_vars}`. Codex starts an MCP server
//!   with a short allowlist of environment variables; `env_vars` names the Terminal identity
//!   variables it must forward, so the server can say which Terminal it serves (on macOS the
//!   Daemon has nothing else to go by).
//!
//! The server runs with `--terminal-only`: without a complete Terminal identity in its
//! environment it exits 2 and never calls the Daemon, so a CLI that strips the variables gets
//! no xshell tools instead of tools acting as the user.
//!
//! Which launches get it: every launch of Claude Code or Codex that can hold rights, that is
//! every agent Terminal (`is_agent`: anything but a raw shell, xshelld `server/rights.rs`),
//! run directly or through a POSIX shell wrapper (bash, zsh, fish, sh). A wrapped agent holds
//! rights like a direct one, and the server adds no authority: the Daemon knows its caller by
//! the process tree (Linux) and by the Terminal's own `XSHELL_TERMINAL_*` variables, which
//! every process of the Terminal already has (`caller_env`, every Terminal, shells included),
//! and a wrapper's startup files are the user's own. Skipped: behind a launch prefix (a
//! program of the user's we have not checked runs the agent) and on every Windows shell path
//! (cmd, PowerShell) until the native Windows run proves the quoting; see
//! [`crate::launch::SurfaceSkipped`].
//!
//! Other agents get nothing: Pi has no MCP; opencode, Cursor and Antigravity have no CLI on the
//! build machine to verify a per-launch mechanism against (slice 4 report, issue #176).

use crate::agent_status::{TERMINAL_ID_ENV, TERMINAL_KEY_ENV};
use std::path::PathBuf;

/// The MCP server's name in every agent's configuration: its tools are `mcp__xshell__*` in
/// Claude Code.
pub const SERVER_NAME: &str = "xshell";

/// The flag of `xshelld mcp` that refuses to serve without a Terminal identity.
pub const TERMINAL_ONLY_FLAG: &str = "--terminal-only";

/// Where a launched agent finds the Daemon's MCP server: the `xshelld` executable and the
/// Daemon's local socket (a named pipe on Windows).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSurface {
    pub exe: PathBuf,
    pub socket: String,
}

impl AgentSurface {
    /// Whether an agent CLI gets the server ([`AgentSurface::args_for`] is not empty).
    pub fn takes(agent_bin: &str) -> bool {
        matches!(agent_bin, "claude" | "codex")
    }

    /// The server's own argv after the executable.
    pub fn server_args(&self) -> Vec<String> {
        vec![
            "mcp".into(),
            TERMINAL_ONLY_FLAG.into(),
            "--socket".into(),
            self.socket.clone(),
        ]
    }

    /// The arguments that add the server to one launch of `agent_bin`; empty for an agent
    /// that does not take it.
    pub fn args_for(&self, agent_bin: &str) -> Vec<String> {
        let exe = self.exe.to_string_lossy().into_owned();
        match agent_bin {
            "claude" => {
                let config = serde_json::json!({
                    "mcpServers": {
                        SERVER_NAME: {
                            "type": "stdio",
                            "command": exe,
                            "args": self.server_args(),
                        }
                    }
                });
                vec![format!("--mcp-config={config}")]
            }
            "codex" => {
                // JSON strings and arrays of strings are TOML values too.
                let s = |v: &str| serde_json::to_string(v).expect("strings serialize");
                let list = |v: &[&str]| serde_json::to_string(v).expect("strings serialize");
                let args: Vec<String> = self.server_args();
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                // A later `-c mcp_servers.xshell.*` among the Startup Parameters replaces any
                // of these: that is the person's own choice (a Terminal caller may pass only
                // the model/effort allowlist, slice 3 B3), and the server keeps checking the
                // identity whatever runs it.
                vec![
                    "-c".into(),
                    format!("mcp_servers.{SERVER_NAME}.command={}", s(&exe)),
                    "-c".into(),
                    format!("mcp_servers.{SERVER_NAME}.args={}", list(&args)),
                    "-c".into(),
                    format!(
                        "mcp_servers.{SERVER_NAME}.env_vars={}",
                        list(&[TERMINAL_ID_ENV, TERMINAL_KEY_ENV])
                    ),
                ]
            }
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn surface() -> AgentSurface {
        AgentSurface {
            exe: PathBuf::from("/opt/x shell/xshelld"),
            socket: "/run/user/1000/xshell/d.sock".into(),
        }
    }

    #[test]
    fn claude_gets_one_inline_word() {
        let a = surface().args_for("claude");
        assert_eq!(
            a,
            vec![
                r#"--mcp-config={"mcpServers":{"xshell":{"args":["mcp","--terminal-only","--socket","/run/user/1000/xshell/d.sock"],"command":"/opt/x shell/xshelld","type":"stdio"}}}"#
            ]
        );
    }

    #[test]
    fn codex_gets_six_words() {
        assert_eq!(
            surface().args_for("codex"),
            vec![
                "-c",
                r#"mcp_servers.xshell.command="/opt/x shell/xshelld""#,
                "-c",
                r#"mcp_servers.xshell.args=["mcp","--terminal-only","--socket","/run/user/1000/xshell/d.sock"]"#,
                "-c",
                r#"mcp_servers.xshell.env_vars=["XSHELL_TERMINAL_ID","XSHELL_TERMINAL_KEY"]"#,
            ]
        );
    }

    #[test]
    fn windows_paths_are_escaped() {
        let s = AgentSurface {
            exe: PathBuf::from(r"C:\Program Files\xshell\xshelld.exe"),
            socket: r"\\.\pipe\xshelld-u".into(),
        };
        let c = &s.args_for("codex")[1];
        assert_eq!(
            c,
            r#"mcp_servers.xshell.command="C:\\Program Files\\xshell\\xshelld.exe""#
        );
        let j = s.args_for("claude")[0]
            .strip_prefix("--mcp-config=")
            .unwrap()
            .to_string();
        let v: serde_json::Value = serde_json::from_str(&j).unwrap();
        assert_eq!(
            v["mcpServers"]["xshell"]["command"],
            r"C:\Program Files\xshell\xshelld.exe"
        );
        assert_eq!(v["mcpServers"]["xshell"]["args"][3], r"\\.\pipe\xshelld-u");
    }

    #[test]
    fn other_agents_get_nothing() {
        for a in ["pi", "cursor-agent", "opencode", "agy", "bash"] {
            assert!(surface().args_for(a).is_empty(), "{a}");
            assert!(!AgentSurface::takes(a));
        }
    }
}
