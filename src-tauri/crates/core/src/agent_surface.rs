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
//! program of the user's we have not checked runs the agent), through `cmd.exe` or
//! PowerShell when a path is not [`shell_safe`], and through other shells on Windows (Git
//! Bash); see [`crate::launch::SurfaceSkipped`].
//!
//! Through `cmd.exe` or PowerShell (Windows, the usual launch) nothing goes inline that the
//! shell could re-parse: Claude Code gets `--mcp-config=<file>`, a per-Terminal file the
//! Daemon writes before the launch, and Codex gets its `-c` overrides as TOML literal strings
//! (single quotes, no escapes, no double quote anywhere). Every path in those words must be
//! made of characters neither shell treats specially ([`shell_safe`]); otherwise the launch
//! is skipped as before.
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
    /// The per-Terminal file a launch through `cmd.exe` or PowerShell names for Claude Code
    /// (`None`: such a launch gets no server). Written by the Daemon only when the plan says
    /// so ([`crate::launch::CommandPlan::mcp_config`]).
    pub mcp_config: Option<PathBuf>,
}

/// A file the launch reads: written (user-only) before the agent starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpConfigFile {
    pub path: PathBuf,
    pub contents: String,
}

/// Whether `s` can stand in a word that `cmd.exe` and PowerShell both pass on unchanged:
/// letters, digits, space and `_.-\:+~/`. Nothing that expands (`%`, `!`, `$`), chains
/// (`&`, `|`, `;`), redirects (`<`, `>`), escapes (`^`, `` ` ``), groups (`(`, `)`, `{`, `}`)
/// or quotes (`"`, `'`, PowerShell's typographic quotes, which are not alphanumeric).
pub fn shell_safe(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_alphanumeric() || " _.-\\:+~/".contains(c))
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
            "claude" => vec![format!("--mcp-config={}", self.claude_config())],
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

    /// Claude Code's `--mcp-config` document: the one server.
    pub fn claude_config(&self) -> String {
        serde_json::json!({
            "mcpServers": {
                SERVER_NAME: {
                    "type": "stdio",
                    "command": self.exe.to_string_lossy(),
                    "args": self.server_args(),
                }
            }
        })
        .to_string()
    }

    /// The words that add the server to a launch through `cmd.exe` or PowerShell, and the
    /// file the launch reads. `None`: not safely possible (a path with a character either
    /// shell treats specially, no file for Claude Code, or an agent that takes no server).
    pub fn shell_args_for(&self, agent_bin: &str) -> Option<(Vec<String>, Option<McpConfigFile>)> {
        let exe = self.exe.to_str()?;
        match agent_bin {
            "claude" => {
                let path = self.mcp_config.as_ref()?;
                let p = path.to_str()?;
                // The file is read by the agent, but its contents never cross a shell.
                shell_safe(p).then(|| {
                    (
                        vec![format!("--mcp-config={p}")],
                        Some(McpConfigFile {
                            path: path.clone(),
                            contents: self.claude_config(),
                        }),
                    )
                })
            }
            "codex" => {
                if !shell_safe(exe) || !shell_safe(&self.socket) {
                    return None;
                }
                // TOML literal strings: no escapes, so the backslashes go as they are, and no
                // double quote that cmd.exe or PowerShell would pair up.
                let lit = |v: &[&str]| {
                    let words: Vec<String> = v.iter().map(|w| format!("'{w}'")).collect();
                    format!("[{}]", words.join(","))
                };
                let args = self.server_args();
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                Some((
                    vec![
                        "-c".into(),
                        format!("mcp_servers.{SERVER_NAME}.command='{exe}'"),
                        "-c".into(),
                        format!("mcp_servers.{SERVER_NAME}.args={}", lit(&args)),
                        "-c".into(),
                        format!(
                            "mcp_servers.{SERVER_NAME}.env_vars={}",
                            lit(&[TERMINAL_ID_ENV, TERMINAL_KEY_ENV])
                        ),
                    ],
                    None,
                ))
            }
            _ => None,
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
            mcp_config: None,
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
            mcp_config: None,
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

    fn windows() -> AgentSurface {
        AgentSurface {
            exe: PathBuf::from(r"C:\Users\Ann Lee\.xshell\server\1.6.0+abc\xshelld.exe"),
            socket: r"\\.\pipe\xshelld-S-1-5-21-1".into(),
            mcp_config: Some(PathBuf::from(
                r"C:\Users\Ann Lee\.xshell\daemon\mcp\0cdaf782-6046-49ea-95a3-36200bdf1f82.json",
            )),
        }
    }

    /// Through a Windows shell Claude Code gets the file, whose JSON is the inline one.
    #[test]
    fn claude_through_a_shell_gets_a_file() {
        let s = windows();
        let (words, file) = s.shell_args_for("claude").unwrap();
        assert_eq!(
            words,
            vec![
                r"--mcp-config=C:\Users\Ann Lee\.xshell\daemon\mcp\0cdaf782-6046-49ea-95a3-36200bdf1f82.json"
            ]
        );
        let file = file.unwrap();
        assert_eq!(file.path, s.mcp_config.clone().unwrap());
        assert_eq!(
            format!("--mcp-config={}", file.contents),
            s.args_for("claude")[0]
        );
        // No file to name: nothing.
        let none = AgentSurface {
            mcp_config: None,
            ..s
        };
        assert_eq!(none.shell_args_for("claude"), None);
    }

    /// Codex through a Windows shell: TOML literal strings, no double quote.
    #[test]
    fn codex_through_a_shell_gets_literal_strings() {
        let (words, file) = windows().shell_args_for("codex").unwrap();
        assert_eq!(file, None);
        assert_eq!(
            words,
            vec![
                "-c",
                r"mcp_servers.xshell.command='C:\Users\Ann Lee\.xshell\server\1.6.0+abc\xshelld.exe'",
                "-c",
                r"mcp_servers.xshell.args=['mcp','--terminal-only','--socket','\\.\pipe\xshelld-S-1-5-21-1']",
                "-c",
                r"mcp_servers.xshell.env_vars=['XSHELL_TERMINAL_ID','XSHELL_TERMINAL_KEY']",
            ]
        );
        assert!(words.iter().all(|w| !w.contains('"')));
    }

    /// A path with a character either shell treats specially: no server.
    #[test]
    fn unsafe_paths_skip() {
        for bad in [
            "100%",
            "a&b",
            "a^b",
            "it's",
            "a\"b",
            "a!b",
            "a(b)",
            "a$b",
            "a;b",
            "a`b",
            "a\u{201c}b",
            "",
        ] {
            assert!(!shell_safe(bad), "{bad}");
            let mut s = windows();
            s.mcp_config = Some(PathBuf::from(format!(r"C:\Users\{bad}\x.json")));
            if !bad.is_empty() {
                assert_eq!(s.shell_args_for("claude"), None, "{bad}");
            }
            let mut s = windows();
            s.exe = PathBuf::from(format!(r"C:\Users\{bad}\xshelld.exe"));
            if !bad.is_empty() {
                assert_eq!(s.shell_args_for("codex"), None, "{bad}");
            }
        }
        assert!(shell_safe(
            r"C:\Users\Jürgen Ö\.xshell\1.6.0+a~1/x-y_z.json"
        ));
        assert_eq!(windows().shell_args_for("pi"), None);
    }

    #[test]
    fn other_agents_get_nothing() {
        for a in ["pi", "cursor-agent", "opencode", "agy", "bash"] {
            assert!(surface().args_for(a).is_empty(), "{a}");
            assert!(!AgentSurface::takes(a));
        }
    }
}
