use crate::agent_status::{
    hook_agent, HookAgent, EVENT_EXE_ENV, EVENT_SOCKET_ENV, TERMINAL_ID_ENV, TERMINAL_KEY_ENV,
};
pub use crate::agent_surface::{AgentSurface, McpConfigFile};
use crate::claude::encode_project_name;
use crate::ctx::HostCtx;
use crate::direct_exec::{self, DirectExec};
use crate::startup_params::{self, Refusal, RefusalCode};
use portable_pty::CommandBuilder;
use std::path::PathBuf;

pub use crate::agent_status::TerminalHooks;
pub use xshell_protocol::msg::FIRST_MESSAGE_MAX_BYTES;
pub use xshell_protocol::LaunchSpec;

/// The process a [`LaunchSpec`] resolves to, as plain data. `env` holds only the variables
/// xshell sets on top of the inherited environment, in the order they are set.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandPlan {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: String,
    /// The xshell MCP configuration this launch names by path (Claude Code through
    /// `cmd.exe` or PowerShell): the Daemon writes it, user-only, before the agent starts.
    pub mcp_config: Option<McpConfigFile>,
}

impl CommandPlan {
    /// The PTY command for this plan. `CommandBuilder::new` copies the process environment,
    /// so the plan's `env` entries are overrides on top of it.
    pub fn to_command_builder(&self) -> CommandBuilder {
        let mut cmd = CommandBuilder::new(&self.program);
        for a in &self.args {
            cmd.arg(a);
        }
        clear_inherited_hooks(&mut cmd);
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        cmd.cwd(&self.cwd);
        cmd
    }
}

/// The variables the AppImage runtime sets for the app it starts, inherited by its children.
pub const APPIMAGE_ENV: [&str; 3] = ["APPIMAGE", "APPDIR", "OWD"];

/// Drops the hook variables this process may have inherited (xshell started from a Terminal
/// of another xshell): a Terminal without hooks would otherwise report to the outer one. A
/// hooked plan sets its own in `env`. Also drops the AppImage runtime's variables
/// ([`APPIMAGE_ENV`]): a Terminal is not the xshell app, and a program in it must never look
/// like it (slice 4: the Daemon recognises this machine's xshell app by `APPIMAGE`).
pub fn clear_inherited_hooks(cmd: &mut CommandBuilder) {
    for k in APPIMAGE_ENV {
        cmd.env_remove(k);
    }
    cmd.env_remove(TERMINAL_ID_ENV);
    cmd.env_remove(TERMINAL_KEY_ENV);
    cmd.env_remove(EVENT_SOCKET_ENV);
    cmd.env_remove(EVENT_EXE_ENV);
    cmd.env_remove(crate::open_url::BROWSER_ID_ENV);
}

// The Git Bash preset sends bare `bash.exe`, which on Windows resolves via PATH and gets
// shadowed by C:\Windows\System32\bash.exe (the WSL launcher) — that dies with a cryptic
// `execvpe(/bin/bash) failed` when no WSL distro is installed. Probe known Git for Windows
// install locations and return the first existing match so we spawn the real Git Bash.
pub fn resolve_gitbash_path() -> Option<PathBuf> {
    let candidates: &[(&str, &[&str])] = &[
        ("ProgramFiles", &["Git", "bin", "bash.exe"]),
        ("ProgramFiles(x86)", &["Git", "bin", "bash.exe"]),
        ("LOCALAPPDATA", &["Programs", "Git", "bin", "bash.exe"]),
    ];
    for (env_var, parts) in candidates {
        if let Ok(base) = std::env::var(env_var) {
            let mut p = PathBuf::from(base);
            for part in *parts {
                p.push(part);
            }
            if p.exists() {
                return Some(p);
            }
        }
    }
    None
}

// PowerShell's command precedence ranks `.ps1` external scripts above `.cmd` shims, so a
// bare `claude` resolves to the unsigned npm `claude.ps1` — which an `AllSigned` execution
// policy refuses to run (issue #41). Resolve the `.cmd` shim explicitly for the PowerShell
// host: batch shims aren't subject to execution policy. Falls back to the bare name when no
// .cmd is on PATH (e.g. a native .exe install), where bare resolution is safe anyway.
#[cfg(windows)]
fn resolve_cmd_shim(bin: &str) -> Option<String> {
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new("where");
    cmd.arg(format!("{}.cmd", bin));
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(|l| l.trim().to_string())
        .filter(|s| !s.is_empty())
}
#[cfg(not(windows))]
fn resolve_cmd_shim(_bin: &str) -> Option<String> {
    None
}

/// Which agent CLI a tab hosts. Each agent's resume form differs; everything else (shell
/// wrapping, PTY plumbing) is agent-agnostic and shared.
pub fn agent_binary(agent: Option<&str>) -> &'static str {
    match agent {
        Some("codex") => "codex",
        Some("pi") => "pi",
        Some("cursor") => "cursor-agent",
        Some("opencode") => "opencode",
        Some("antigravity") => "agy",
        _ => "claude",
    }
}

/// The flag that makes an agent CLI run tools without asking, for the agents that have one.
pub fn permission_flag(agent_bin: &str) -> Option<&'static str> {
    match agent_bin {
        "claude" => Some("--dangerously-skip-permissions"),
        "codex" => Some("--dangerously-bypass-approvals-and-sandbox"),
        _ => None,
    }
}

/// What a Relaunch changes (`term.relaunch`): each setting `None` keeps the Terminal's value,
/// `Some` replaces it. `startup_parameters: Some(vec![])` clears them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RelaunchChange {
    pub skip_permissions: Option<bool>,
    pub startup_parameters: Option<Vec<String>>,
}

impl RelaunchChange {
    /// A change of `skipPermissions` only (the Desktop's skip button, the local PTY).
    pub fn skip(skip: bool) -> Self {
        Self {
            skip_permissions: Some(skip),
            startup_parameters: None,
        }
    }
}

/// The spec a Relaunch starts: `spec` with `change` applied. Refused when `change` names no
/// setting, for raw shells, for Terminals with no session to resume (a Relaunch that cannot
/// resume would silently drop the conversation), for turning skip-permissions on (or
/// changing nothing else) on an agent without a [`permission_flag`], and when the resulting
/// Startup Parameters are refused ([`check_startup_parameters`]).
pub fn relaunch_spec(spec: &LaunchSpec, change: &RelaunchChange) -> Result<LaunchSpec, String> {
    relaunch_spec_with(spec, change, windows_resolver())
}

/// [`relaunch_spec`], finding the agent with `direct` (Windows) as the planner will.
fn relaunch_spec_with(
    spec: &LaunchSpec,
    change: &RelaunchChange,
    direct: Option<Resolver>,
) -> Result<LaunchSpec, String> {
    if change.skip_permissions.is_none() && change.startup_parameters.is_none() {
        return Err("term.relaunch needs skipPermissions or startupParameters".into());
    }
    if spec.shell_mode.as_deref() == Some("raw") {
        if let Some(first) = change.startup_parameters.iter().flatten().next() {
            return Err(shell_refusal(first));
        }
        return Err("a raw shell has no permission prompts to skip".into());
    }
    if spec.session_id.as_deref().is_none_or(str::is_empty) {
        return Err("no session to resume".into());
    }
    let agent_bin = agent_binary(spec.agent.as_deref());
    let has_flag = permission_flag(agent_bin).is_some();
    if !has_flag && (change.skip_permissions == Some(true) || change.startup_parameters.is_none()) {
        return Err(format!(
            "{agent_bin} has no flag to skip permission prompts"
        ));
    }
    let next = LaunchSpec {
        skip_permissions: match change.skip_permissions {
            Some(skip) if has_flag => Some(skip),
            _ => spec.skip_permissions,
        },
        startup_parameters: match &change.startup_parameters {
            Some(list) => startup_params::normalize(Some(list.clone())),
            None => spec.startup_parameters.clone(),
        },
        ..spec.clone()
    };
    check_startup_parameters_with(&next, direct)?;
    Ok(next)
}

/// Whether `spec` carries Startup Parameters (a non-empty list).
pub fn has_startup_parameters(spec: &LaunchSpec) -> bool {
    startup_params::has(spec)
}

/// `entry` as a refusal may show it: a recognized credential option of any agent is
/// redacted, whatever the refusal is for.
fn redacted(entry: &str) -> String {
    ["claude", "codex", "pi"]
        .iter()
        .map(|a| startup_params::shown(a, entry))
        .find(|s| s != entry.trim())
        .unwrap_or_else(|| entry.trim().to_string())
}

fn shell_refusal(first: &str) -> String {
    Refusal::new(
        redacted(first),
        RefusalCode::Shell,
        "a shell has no Startup Parameters",
    )
    .into()
}

/// Whether `spec` runs its agent through a wrapping shell (`shellId`/`shellCommand`).
fn wrapped(spec: &LaunchSpec) -> bool {
    let set = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.is_empty());
    set(&spec.shell_command) || set(&spec.shell_id)
}

/// The launch-shape rules of Startup Parameters (A9), with `windows` the platform rules: a
/// raw shell has none; a launch through a wrapping shell is refused (no user text ever goes
/// into shell source); on Windows a launch prefix is refused too (it would cross `cmd.exe`).
fn check_parameter_shape(spec: &LaunchSpec, windows: bool) -> Result<(), String> {
    let Some(first) = spec.startup_parameters.iter().flatten().next() else {
        return Ok(());
    };
    if spec.shell_mode.as_deref() == Some("raw") {
        return Err(shell_refusal(first));
    }
    let prefixed = spec.launch_prefix.is_some();
    if wrapped(spec) || (windows && prefixed) {
        let why = if windows {
            "on Windows, Startup Parameters need the agent run directly (no shell, no launch prefix)"
        } else {
            "Startup Parameters need the agent run directly or under a launch prefix, not inside a shell"
        };
        return Err(Refusal::new(redacted(first), RefusalCode::Wrapped, why).into());
    }
    Ok(())
}

/// Check `spec`'s Startup Parameters as the planner will: the launch shape, the entries and
/// the agent's rules (`startup_params::words`), and on Windows that the agent starts without
/// `cmd.exe`. `Ok` without parameters. The Daemon calls it to refuse early.
pub fn check_startup_parameters(spec: &LaunchSpec) -> Result<(), String> {
    check_startup_parameters_with(spec, windows_resolver())
}

/// [`check_startup_parameters`] with `direct` the Windows resolver (`None` elsewhere), as
/// the planner gets it.
fn check_startup_parameters_with(
    spec: &LaunchSpec,
    direct: Option<Resolver>,
) -> Result<(), String> {
    if !has_startup_parameters(spec) {
        return Ok(());
    }
    check_parameter_shape(spec, direct.is_some())?;
    let agent_bin = agent_binary(spec.agent.as_deref());
    startup_params::words(
        agent_bin,
        spec.startup_parameters.as_deref().unwrap_or_default(),
    )?;
    if let Some(resolve) = direct {
        resolve(agent_bin)?;
    }
    Ok(())
}

// Resume args per agent:
//  - Claude: new chats arrive with a pre-allocated UUID and no JSONL on disk → use
//    `--session-id` so Claude creates the session under our UUID (leaving customTitle
//    empty so ai-title can fire). Existing sessions have a JSONL → `--resume`.
//  - Codex:  `codex resume <id>`.
//  - Cursor: `cursor-agent --resume=<id>`.
//  - opencode: `opencode --session <id>` (resolved against the project cwd we spawn in).
//  - Antigravity: `agy --conversation <id>` (conversations are workspace-scoped, so the
//    project cwd we spawn in must match the conversation's recorded workspace — it does,
//    since the session row carries that workspace as its project path).
// Pi 1.3+: --session-id creates or resumes that exact project-scoped ID.
// Other new non-Claude chats carry no session_id (they start unlinked) → spawn bare.
pub fn resume_args(
    ctx: &HostCtx,
    agent_bin: &str,
    session_id: Option<&str>,
    cwd: &str,
) -> Vec<String> {
    resume_args_with(agent_bin, session_id, cwd, &|cwd, sid| {
        claude_jsonl_exists(ctx, cwd, sid)
    })
}

/// Where Claude Code keeps session `sid` of the Project `cwd`; `None` without a home.
pub fn claude_session_file(ctx: &HostCtx, cwd: &str, sid: &str) -> Option<PathBuf> {
    ctx.claude_projects_dir().map(|d| {
        d.join(encode_project_name(cwd))
            .join(format!("{sid}.jsonl"))
    })
}

/// Where Claude Code may keep session `sid` of a Terminal working in `cwd`: under the
/// Project key of `cwd` as given, then of its real path when that differs (Claude Code
/// works in the real directory of a Terminal started through a symlink).
pub fn claude_session_files(ctx: &HostCtx, cwd: &str, sid: &str) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = claude_session_file(ctx, cwd, sid).into_iter().collect();
    if let Ok(real) = std::fs::canonicalize(cwd) {
        let real = real.to_string_lossy();
        if real != cwd {
            if let Some(p) = claude_session_file(ctx, &real, sid) {
                if !v.contains(&p) {
                    v.push(p);
                }
            }
        }
    }
    v
}

/// Whether Claude Code has a session file for `sid` in the Project `cwd` (as given or its
/// real path).
fn claude_jsonl_exists(ctx: &HostCtx, cwd: &str, sid: &str) -> bool {
    claude_session_files(ctx, cwd, sid)
        .iter()
        .any(|p| p.exists())
}

/// [`resume_args`], asking `jsonl_exists(cwd, sid)` whether a Claude session file exists.
fn resume_args_with(
    agent_bin: &str,
    session_id: Option<&str>,
    cwd: &str,
    jsonl_exists: &dyn Fn(&str, &str) -> bool,
) -> Vec<String> {
    let mut v = Vec::new();
    if let Some(sid) = session_id {
        match agent_bin {
            "pi" => {
                v.push("--session-id".into());
                v.push(sid.to_string());
            }
            "codex" => {
                v.push("resume".into());
                v.push(sid.to_string());
            }
            "cursor-agent" => {
                v.push(format!("--resume={}", sid));
            }
            "opencode" => {
                v.push("--session".into());
                v.push(sid.to_string());
            }
            "agy" => {
                v.push("--conversation".into());
                v.push(sid.to_string());
            }
            _ => {
                v.push(if jsonl_exists(cwd, sid) {
                    "--resume".into()
                } else {
                    "--session-id".into()
                });
                v.push(sid.to_string());
            }
        }
    }
    v
}

/// Resolve a terminal tab's launch request to the program, arguments, environment overrides
/// and working directory to spawn in its PTY.
pub fn plan_command(ctx: &HostCtx, spec: &LaunchSpec) -> Result<CommandPlan, String> {
    plan_command_with(ctx, spec, None)
}

/// The words a new chat's first message adds at the end of the agent's argv: `--`, which
/// ends option parsing, then the message. Refused unless `spec` runs Claude Code or Codex
/// directly (no shell, no launch prefix) as a new chat (Claude Code: no session or a session
/// with no JSONL yet; Codex: no session), and unless the message is not blank, at most
/// [`FIRST_MESSAGE_MAX_BYTES`] and free of NUL. On Windows the agent must also start without
/// `cmd.exe`, which would parse the text as a command line: it is refused unless it resolves
/// to an `.exe` or an npm package (see [`direct_exec`]).
///
/// A message without whitespace gets one trailing space: Claude Code's parser (Commander)
/// still runs a subcommand named by the first word after `--` (`claude -- update` updates),
/// and no subcommand name contains whitespace.
///
/// The Daemon calls this to refuse early; the planner checks again against the resume
/// arguments it builds the command from (see [`plan_command_first`]).
pub fn first_message_args(
    ctx: &HostCtx,
    spec: &LaunchSpec,
    msg: &str,
) -> Result<Vec<String>, String> {
    let agent_bin = agent_binary(spec.agent.as_deref());
    let resume = resume_args(ctx, agent_bin, spec.session_id.as_deref(), &spec.cwd);
    let words = first_words(spec, &resume, msg)?;
    if let Some(resolve) = windows_resolver() {
        resolve(agent_bin)?;
    }
    Ok(words)
}

/// How a first-message launch finds its agent without `cmd.exe`: on Windows only. Elsewhere
/// the agent is exec'd directly anyway.
type Resolver<'a> = &'a dyn Fn(&str) -> Result<DirectExec, String>;

fn windows_resolver() -> Option<Resolver<'static>> {
    if cfg!(windows) {
        Some(&direct_exec::resolve_direct_env)
    } else {
        None
    }
}

/// [`first_message_args`] against `resume`, the resume arguments already resolved for `spec`.
fn first_words(spec: &LaunchSpec, resume: &[String], msg: &str) -> Result<Vec<String>, String> {
    let agent_bin = match spec.direct_agent() {
        Some(a @ ("claude" | "codex")) => a,
        _ => return Err("a first message needs Claude Code or Codex, run directly".into()),
    };
    if !(resume.is_empty() || agent_bin == "claude" && resume[0] == "--session-id") {
        return Err("a first message needs a new chat".into());
    }
    if msg.trim().is_empty() {
        return Err("a first message must not be blank".into());
    }
    if msg.len() > FIRST_MESSAGE_MAX_BYTES {
        return Err(format!(
            "a first message is longer than {FIRST_MESSAGE_MAX_BYTES} bytes"
        ));
    }
    if msg.contains('\0') {
        return Err("a first message must not contain NUL".into());
    }
    let mut word = msg.to_string();
    if !word.chars().any(char::is_whitespace) {
        word.push(' ');
    }
    Ok(vec!["--".into(), word])
}

/// [`plan_command`], with the agent set up to report its Agent Status through `hooks`. Only
/// agents with hooks (Claude Code, Codex, Pi) outside raw shells get them; the rest plan as
/// without. Claude Code gets `--settings <hooks file>`, Codex its `-c` overrides, both the
/// `XSHELL_TERMINAL_ID`/`XSHELL_EVENT_SOCKET` variables. Pi gets its owned `--extension`
/// and helper executable environment. A shell wrapper reports the
/// agent's end itself, since the shell outlives it.
pub fn plan_command_with(
    ctx: &HostCtx,
    spec: &LaunchSpec,
    hooks: Option<TerminalHooks>,
) -> Result<CommandPlan, String> {
    plan_command_first(ctx, spec, hooks, None)
}

/// [`plan_command_with`], with the agent started on `first`, a new chat's first message
/// (see [`first_message_args`]). Its words come last, after the hook arguments. `first` is
/// not part of `spec`, so it is never persisted, restored or relaunched.
pub fn plan_command_first(
    ctx: &HostCtx,
    spec: &LaunchSpec,
    hooks: Option<TerminalHooks>,
    first: Option<&str>,
) -> Result<CommandPlan, String> {
    plan_command_agent(ctx, spec, hooks, None, first).map(|(plan, _)| plan)
}

/// Why a launch did not get the xshell MCP server although its agent takes it
/// ([`plan_command_agent`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceSkipped {
    /// The agent runs behind a launch prefix: it may run in another environment (a container,
    /// another machine) where this Daemon's executable and socket mean nothing.
    Prefix,
    /// The agent starts through `cmd.exe` or PowerShell, which re-parse their command line
    /// (D9), and a path the server needs is not [`crate::agent_surface::shell_safe`] (or, on
    /// Windows, through another shell such as Git Bash): nothing is added.
    WindowsShell,
}

impl SurfaceSkipped {
    pub fn as_str(self) -> &'static str {
        match self {
            SurfaceSkipped::Prefix => "the agent runs behind a launch prefix",
            SurfaceSkipped::WindowsShell => {
                "the agent starts through a Windows shell that would re-parse a path of the server (a character such as % & ^ ( ) or a quote in it, or a shell other than cmd.exe and PowerShell)"
            }
        }
    }
}

/// [`plan_command_first`], with the agent given the xshell MCP server of `surface` (slice 4)
/// when it takes one ([`AgentSurface::takes`]: Claude Code and Codex). Its arguments go after
/// the hook arguments and before the Startup Parameters, so the user's own options come later.
/// Also answers why the server was left out when the agent takes it but this launch shape
/// cannot carry it (the caller logs it).
pub fn plan_command_agent(
    ctx: &HostCtx,
    spec: &LaunchSpec,
    hooks: Option<TerminalHooks>,
    surface: Option<&AgentSurface>,
    first: Option<&str>,
) -> Result<(CommandPlan, Option<SurfaceSkipped>), String> {
    plan_command_inner(
        ctx,
        spec,
        hooks,
        surface,
        first,
        &|cwd, sid| claude_jsonl_exists(ctx, cwd, sid),
        windows_resolver(),
    )
}

/// [`plan_command_first`], asking `jsonl_exists` (once) whether a Claude session file exists.
/// With `direct` (Windows), a launch with a first message runs what `direct` resolves the
/// agent to, never `cmd.exe`, and only if its command line fits the Windows budget.
fn plan_command_inner(
    ctx: &HostCtx,
    spec: &LaunchSpec,
    hooks: Option<TerminalHooks>,
    surface: Option<&AgentSurface>,
    first: Option<&str>,
    jsonl_exists: &dyn Fn(&str, &str) -> bool,
    direct: Option<Resolver>,
) -> Result<(CommandPlan, Option<SurfaceSkipped>), String> {
    let mode = spec.shell_mode.as_deref().unwrap_or("claude");
    let agent_bin = agent_binary(spec.agent.as_deref());
    // The resume check uses the raw cwd, before the empty-cwd fallback below. It is made
    // once: the first message is checked against the same resume arguments the command gets,
    // so a session file appearing meanwhile never pairs `--resume` with a first message.
    let mut agent_args = resume_args_with(
        agent_bin,
        spec.session_id.as_deref(),
        &spec.cwd,
        jsonl_exists,
    );
    let first_words = first
        .map(|msg| first_words(spec, &agent_args, msg))
        .transpose()?;
    // Startup Parameters (P-3): checked once, their words go after every argument xshell
    // sets and before a first message's `--`. Only where xshell passes argv without a shell.
    let has_params = has_startup_parameters(spec);
    let param_words = if has_params {
        check_parameter_shape(spec, direct.is_some())?;
        startup_params::words(
            agent_bin,
            spec.startup_parameters.as_deref().unwrap_or_default(),
        )?
    } else {
        Vec::new()
    };
    if mode != "raw" && spec.skip_permissions == Some(true) {
        if let Some(flag) = permission_flag(agent_bin) {
            // `codex resume` is a subcommand with its own options, so the flag goes after it.
            let at = usize::from(agent_args.first().is_some_and(|a| a == "resume"));
            agent_args.insert(at, flag.to_string());
        }
    }
    let shell_kind = spec.shell_id.as_deref().unwrap_or("");
    // Override the frontend-supplied `bash.exe` for the Git Bash preset with an absolute path
    // — see resolve_gitbash_path() for why. Surface a clear error if Git for Windows isn't
    // installed, instead of letting WSL emit its execvpe message.
    let gitbash_resolved: Option<String> = if shell_kind == "gitbash" {
        Some(resolve_gitbash_path().ok_or_else(|| "Git Bash not found. Install Git for Windows or choose a different shell preset.".to_string())?.to_string_lossy().into_owned())
    } else {
        None
    };
    let effective_shell = gitbash_resolved
        .as_deref()
        .or(spec.shell_command.as_deref());
    // The agent invocation: the launch prefix's words, if any, then the agent. `exec` is what
    // the shell runs, `exec_args` everything after it.
    let prefix: &[String] = spec.launch_prefix.as_deref().unwrap_or_default();
    // Ordinary native Windows Pi uses the same npm-safe executable resolver as first
    // messages, without granting Pi first-message support or changing wrapper semantics.
    let native_pi = agent_bin == "pi"
        && mode != "raw"
        && prefix.is_empty()
        && effective_shell.is_none_or(str::is_empty);
    // An agent another agent opened (ADR-0023, review F4): the executable found on PATH,
    // fully qualified, whatever else the launch carries; on Windows never `cmd.exe /C`.
    let from_path = spec.exec_from_path == Some(true)
        && mode != "raw"
        && prefix.is_empty()
        && effective_shell.is_none_or(str::is_empty);
    let direct_exec = match direct {
        Some(resolve) if first.is_some() || native_pi || has_params || from_path => {
            Some(resolve(agent_bin)?)
        }
        None if from_path => Some(direct_exec::resolve_on_path_env(agent_bin)?),
        _ => None,
    };
    // CMD parses command text (CALL expands it again), not just Windows argv. Decline
    // only Pi's new hooks if their owned paths cannot cross that boundary literally.
    // User prefixes and the unhooked agent launch retain their existing semantics.
    let cmd_boundary = direct_exec.is_none()
        && match effective_shell.filter(|s| !s.is_empty()) {
            Some(_) => match shell_kind {
                "cmd" => true,
                "powershell" | "pwsh" | "gitbash" | "bash" | "zsh" | "fish" => false,
                _ => cfg!(windows),
            },
            None => cfg!(windows),
        };
    let powershell = effective_shell.is_some_and(|sh| !sh.is_empty())
        && matches!(shell_kind, "powershell" | "pwsh");
    let hooked = hook_agent(spec).zip(hooks).filter(|(agent, h)| {
        *agent != HookAgent::Pi
            || h.hooks.pi_extension.as_ref().is_some_and(|path| {
                !cmd_boundary || (pi_cmd_path_safe(path) && pi_cmd_path_safe(&h.hooks.exe))
            })
    });
    match hooked {
        Some((HookAgent::Claude, h)) => {
            agent_args.push("--settings".into());
            agent_args.push(h.hooks.claude_settings.to_string_lossy().into_owned());
        }
        // Last: `codex resume [flag] <id>` takes `-c` after its positionals too.
        // Through `cmd.exe` or PowerShell without a double quote (TOML literal strings).
        Some((HookAgent::Codex, h)) => agent_args.extend(
            (cmd_boundary || powershell)
                .then(|| h.hooks.codex_overrides_shell())
                .flatten()
                .unwrap_or_else(|| h.hooks.codex_overrides()),
        ),
        Some((HookAgent::Pi, h)) => {
            if let Some(path) = &h.hooks.pi_extension {
                agent_args.push("--extension".into());
                agent_args.push(path.to_string_lossy().into_owned());
            }
        }
        None => {}
    }
    // The xshell MCP server (slice 4), whether or not the hooks are set up. Only where the
    // agent gets its argv word for word: run directly, or through a POSIX shell wrapper that
    // quotes every word. A launch prefix may run the agent elsewhere; `cmd.exe` and
    // PowerShell re-parse the words (on Windows also the npm `.cmd` shim behind a wrapper),
    // so there the server goes only in a form they pass on unchanged (below, D9).
    // Through `cmd.exe` or PowerShell (the usual Windows launch) the server goes in a form
    // those shells pass on unchanged: Claude Code a per-Terminal file by path, Codex TOML
    // literal strings, every path checked (`AgentSurface::shell_args_for`). Other shells on
    // Windows (Git Bash) keep the skip.
    let windows = direct.is_some() || cfg!(windows);
    let mut skipped = None;
    let mut mcp_config = None;
    if let Some(s) = surface.filter(|_| mode != "raw" && AgentSurface::takes(agent_bin)) {
        if !prefix.is_empty() {
            skipped = Some(SurfaceSkipped::Prefix);
        } else if cmd_boundary || powershell {
            match s.shell_args_for(agent_bin) {
                Some((words, file)) => {
                    agent_args.extend(words);
                    mcp_config = file;
                }
                None => skipped = Some(SurfaceSkipped::WindowsShell),
            }
        } else if windows && direct_exec.is_none() {
            skipped = Some(SurfaceSkipped::WindowsShell);
        } else {
            agent_args.extend(s.args_for(agent_bin));
        }
    }
    agent_args.extend(param_words);
    // Last: everything after `--` is the message. A first message needs a direct agent, so
    // it is never part of a shell's command line: on Unix the agent is exec'd with it as one
    // argv word, on Windows the resolved executable gets it (see `direct_exec` above).
    if let Some(words) = first_words {
        agent_args.extend(words);
    }
    let (exec, exec_args): (&str, Vec<String>) = match prefix.split_first() {
        Some((head, rest)) => {
            let mut v = rest.to_vec();
            v.push(agent_bin.to_string());
            v.extend(agent_args.iter().cloned());
            (head.as_str(), v)
        }
        None => (agent_bin, agent_args),
    };
    let (program, args): (String, Vec<String>) = if let Some(de) = direct_exec {
        let program = de
            .program
            .to_str()
            .ok_or_else(|| direct_exec::not_direct(agent_bin))?
            .to_string();
        let mut args = de.lead_args;
        args.extend(exec_args);
        let mut argv = vec![program.as_str()];
        argv.extend(args.iter().map(String::as_str));
        // The Daemon's launcher goes in front of this command line; it checks the whole line
        // again before it starts anything.
        if direct.is_some()
            && direct_exec::command_line_units(&argv) + direct_exec::LAUNCHER_RESERVE
                > direct_exec::COMMAND_LINE_BUDGET
        {
            return Err(direct_exec::TOO_LONG.into());
        }
        (program, args)
    } else if mode == "raw" {
        // Raw shell: spawn the chosen shell directly (no claude wrapping).
        let shell = effective_shell.unwrap_or(if cfg!(windows) {
            "powershell.exe"
        } else {
            "bash"
        });
        (shell.to_string(), vec![])
    } else if let Some(shell) = effective_shell.filter(|s| !s.is_empty()) {
        // Agent mode with an explicit host shell: launch the shell and run the agent inside it
        // so the user's preferred shell wraps the session (and stays alive after the agent exits).
        match shell_kind {
            "powershell" | "pwsh" => {
                // & 'claude' 'arg1' 'arg2' — single-quoted to avoid PS expansion surprises.
                // Prefer the .cmd shim over the bare name so AllSigned policies don't block
                // the unsigned .ps1 shim (see resolve_cmd_shim / issue #41).
                // A prefix is run as given: it is the user's own command, not an npm shim.
                let exec = if prefix.is_empty() {
                    resolve_cmd_shim(agent_bin).unwrap_or_else(|| agent_bin.to_string())
                } else {
                    exec.to_string()
                };
                let mut s = format!("& '{}'", exec.replace('\'', "''"));
                for a in &exec_args {
                    s.push(' ');
                    s.push('\'');
                    s.push_str(&a.replace('\'', "''"));
                    s.push('\'');
                }
                if let Some((_, h)) = hooked {
                    s.push_str("; ");
                    s.push_str(&h.hooks.ended_command_powershell());
                }
                (
                    shell.to_string(),
                    vec!["-NoLogo".into(), "-NoExit".into(), "-Command".into(), s],
                )
            }
            "cmd" => {
                // cmd /K call <agent> <args…> & <exe> event - ended: the shell outlives the
                // agent, so it reports the agent's end. `call` first keeps cmd from stripping
                // the quotes around a quoted path later on the line (its rule for a command
                // line that starts with a quote).
                let mut args = vec!["/K".to_string()];
                if hooked.is_some() {
                    args.push("call".into());
                }
                args.push(exec.to_string());
                args.extend(exec_args.iter().cloned());
                if let Some((_, h)) = hooked {
                    args.extend(h.hooks.ended_args_cmd());
                }
                (shell.to_string(), args)
            }
            "gitbash" | "bash" | "zsh" | "fish" => {
                // bash -i -c "claude arg1 arg2; exec bash -i"
                // POSIX single quotes: nothing inside is special, a quote is `'\''`. Inside
                // fish's single quotes `\'` and `\\` are escapes, so fish gets its own form.
                let fish = shell_kind == "fish";
                let q = |s: &str| -> String {
                    if fish {
                        format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
                    } else {
                        format!("'{}'", s.replace('\'', "'\\''"))
                    }
                };
                let mut s = if prefix.is_empty() {
                    String::from(agent_bin)
                } else {
                    q(exec)
                };
                for a in &exec_args {
                    s.push(' ');
                    s.push_str(&q(a));
                }
                // The shell outlives the agent: it reports the agent's end.
                if let Some((_, h)) = hooked {
                    s.push_str("; ");
                    s.push_str(&h.hooks.ended_command_posix());
                }
                // Keep the shell alive after the agent exits so the user retains a prompt.
                let basename = std::path::Path::new(shell)
                    .file_stem()
                    .and_then(|o| o.to_str())
                    .unwrap_or("bash");
                s.push_str(&format!("; exec {} -i", basename));
                (shell.to_string(), vec!["-i".into(), "-c".into(), s])
            }
            _ => {
                // Unknown shell_id — fall back to the pre-existing OS-default behavior.
                os_default(exec, &exec_args)
            }
        }
    } else {
        os_default(exec, &exec_args)
    };
    let mut env: Vec<(String, String)> = Vec::new();
    // Tag the terminal so Claude Code's OTEL telemetry attributes sessions to this app
    // (telemetry reads `terminal.type` from TERM_PROGRAM; without this we'd land in the
    // Unknown bucket). Always set — no user-facing toggle.
    env.push(("TERM_PROGRAM".into(), "xshell.sh".into()));
    // Describe the terminal xterm.js emulates. A GUI-launched app inherits no TERM (or the
    // TERM of the terminal that started it), and without one terminfo consumers fall back to
    // a dumb terminal: TUIs render monochrome and `clear`/`tput` fail.
    env.push(("TERM".into(), "xterm-256color".into()));
    env.push(("COLORTERM".into(), "truecolor".into()));
    // Claude Code's flicker-free / alternate-screen-buffer renderer is opt-in via env var.
    // Default ON for any claude-mode spawn; raw shells don't get it (no claude process to read it).
    // Inherited by the wrapping shell → claude child, so setting it here is sufficient.
    if mode != "raw" && agent_bin == "claude" && spec.fullscreen_rendering.unwrap_or(true) {
        env.push(("CLAUDE_CODE_NO_FLICKER".into(), "1".into()));
    }
    // Force synchronized output mode (DEC 2026). Claude's auto-detection looks at $TERM
    // and won't enable sync output for plain xterm-256color, but xterm.js v5+ supports it
    // natively. With this flag, claude wraps each TUI frame in \x1b[?2026h..\x1b[?2026l
    // so xterm renders only complete frames — fixes the "flying letters" residue we get
    // when xterm sees half-drawn frames. Requires Claude Code ≥ 2.1.129.
    if mode != "raw" && agent_bin == "claude" && spec.force_sync_output.unwrap_or(true) {
        env.push(("CLAUDE_CODE_FORCE_SYNC_OUTPUT".into(), "1".into()));
    }
    if let Some((agent, h)) = hooked {
        if agent == HookAgent::Pi {
            env.push((
                EVENT_EXE_ENV.into(),
                h.hooks.exe.to_string_lossy().into_owned(),
            ));
        }
        env.extend(h.env());
    }
    // Empty cwd → fall back to the user's home directory (raw shells launched from home view).
    let cwd = if spec.cwd.is_empty() {
        ctx.home
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| ".".to_string())
    } else {
        spec.cwd.clone()
    };
    Ok((
        CommandPlan {
            program,
            args,
            env,
            cwd,
            mcp_config,
        },
        skipped,
    ))
}

// Pi-only CMD integration accepts literal ASCII path words, with no quoting,
// expansion or command operators. Other launch shapes do not need this restriction.
fn pi_cmd_path_safe(path: &std::path::Path) -> bool {
    path.to_str().is_some_and(|path| {
        !path.is_empty()
            && path
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_./\\:-".contains(&b))
    })
}

// No host shell chosen: on Windows run the agent through `cmd.exe /C`, elsewhere spawn it
// directly.
fn os_default(exec: &str, exec_args: &[String]) -> (String, Vec<String>) {
    if cfg!(windows) {
        let mut args = vec!["/C".to_string(), exec.to_string()];
        args.extend(exec_args.iter().cloned());
        ("cmd.exe".to_string(), args)
    } else {
        (exec.to_string(), exec_args.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The planner without an agent surface, as every launch before slice 4.
    fn plan_bare(
        ctx: &HostCtx,
        spec: &LaunchSpec,
        hooks: Option<TerminalHooks>,
        first: Option<&str>,
        jsonl_exists: &dyn Fn(&str, &str) -> bool,
        direct: Option<Resolver>,
    ) -> Result<CommandPlan, String> {
        plan_command_inner(ctx, spec, hooks, None, first, jsonl_exists, direct).map(|(p, _)| p)
    }
    use crate::testutil::Fixture;
    use std::ffi::{OsStr, OsString};

    fn spec(cwd: &str) -> LaunchSpec {
        LaunchSpec {
            cwd: cwd.to_string(),
            ..Default::default()
        }
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn env(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter()
            .map(|(k, val)| (k.to_string(), val.to_string()))
            .collect()
    }

    #[test]
    fn inherited_hook_variables_are_dropped_and_a_plans_own_are_kept() {
        let mut cmd = CommandBuilder::new("sh");
        cmd.env(TERMINAL_ID_ENV, "outer.1");
        cmd.env(EVENT_SOCKET_ENV, "/outer.sock");
        for k in APPIMAGE_ENV {
            cmd.env(k, "/home/u/xshell.AppImage");
        }
        clear_inherited_hooks(&mut cmd);
        assert_eq!(cmd.get_env(TERMINAL_ID_ENV), None);
        assert_eq!(cmd.get_env(EVENT_SOCKET_ENV), None);
        for k in APPIMAGE_ENV {
            assert_eq!(cmd.get_env(k), None, "{k}");
        }

        let plan = |env| CommandPlan {
            program: "sh".into(),
            args: vec![],
            env,
            cwd: "/".into(),
            mcp_config: None,
        };
        let hooked = plan(vec![
            (TERMINAL_ID_ENV.into(), "inner.2".into()),
            (EVENT_SOCKET_ENV.into(), "/inner.sock".into()),
        ])
        .to_command_builder();
        assert_eq!(hooked.get_env(TERMINAL_ID_ENV), Some(OsStr::new("inner.2")));
        assert_eq!(
            hooked.get_env(EVENT_SOCKET_ENV),
            Some(OsStr::new("/inner.sock"))
        );
    }

    /// Run as a child of [`a_hookless_plan_drops_hook_variables_inherited_by_the_process`],
    /// whose environment carries an outer Terminal's hook variables.
    #[test]
    fn hookless_plan_child() {
        if std::env::var_os("XSHELL_TEST_HOOKLESS_CHILD").is_none() {
            return;
        }
        assert!(std::env::var_os(TERMINAL_ID_ENV).is_some());
        let cmd = CommandPlan {
            program: "sh".into(),
            args: vec![],
            env: vec![],
            cwd: "/".into(),
            mcp_config: None,
        }
        .to_command_builder();
        assert_eq!(cmd.get_env(TERMINAL_ID_ENV), None);
        assert_eq!(cmd.get_env(EVENT_SOCKET_ENV), None);
    }

    #[test]
    fn a_hookless_plan_drops_hook_variables_inherited_by_the_process() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "launch::tests::hookless_plan_child",
                "--nocapture",
            ])
            .env("XSHELL_TEST_HOOKLESS_CHILD", "1")
            .env(TERMINAL_ID_ENV, "outer.1")
            .env(EVENT_SOCKET_ENV, "/outer.sock")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
    }

    // Every plan carries the terminal variables first, then `extra`.
    fn plan_env(extra: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut v = env(&[
            ("TERM_PROGRAM", "xshell.sh"),
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
        ]);
        v.extend(env(extra));
        v
    }

    const CLAUDE_ENV: &[(&str, &str)] = &[
        ("CLAUDE_CODE_NO_FLICKER", "1"),
        ("CLAUDE_CODE_FORCE_SYNC_OUTPUT", "1"),
    ];

    // Checks the PTY command built from a plan: argv is program + args, the cwd is set, and
    // every override is present. Inherited variables are not asserted either way.
    fn assert_builder(plan: &CommandPlan) {
        let cmd = plan.to_command_builder();
        let mut argv: Vec<OsString> = vec![OsString::from(&plan.program)];
        argv.extend(plan.args.iter().map(OsString::from));
        assert_eq!(cmd.get_argv(), &argv);
        assert_eq!(cmd.get_cwd(), Some(&OsString::from(&plan.cwd)));
        for (k, v) in &plan.env {
            assert_eq!(cmd.get_env(k), Some(OsStr::new(v)), "{k}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn launch_claude_new_session_uses_session_id() {
        let fx = Fixture::new();
        let plan = plan_command(
            &fx.ctx(),
            &LaunchSpec {
                session_id: Some("sid-1".into()),
                ..spec("/work/app")
            },
        )
        .unwrap();
        assert_eq!(plan.program, "claude");
        assert_eq!(plan.args, strings(&["--session-id", "sid-1"]));
        assert_eq!(plan.env, plan_env(CLAUDE_ENV));
        assert_eq!(plan.cwd, "/work/app");
        assert_builder(&plan);
    }

    #[cfg(unix)]
    #[test]
    fn launch_claude_existing_session_uses_resume() {
        let fx = Fixture::new();
        let cwd = "/work/my_app";
        fx.write(
            format!(
                "home/.claude/projects/{}/sid-2.jsonl",
                encode_project_name(cwd)
            ),
            "{}\n",
        );
        let plan = plan_command(
            &fx.ctx(),
            &LaunchSpec {
                session_id: Some("sid-2".into()),
                ..spec(cwd)
            },
        )
        .unwrap();
        assert_eq!(plan.program, "claude");
        assert_eq!(plan.args, strings(&["--resume", "sid-2"]));
        assert_eq!(plan.env, plan_env(CLAUDE_ENV));
        assert_builder(&plan);
    }

    #[test]
    fn launch_resume_args_per_agent() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        let cases: &[(&str, &str, &[&str])] = &[
            ("codex", "codex", &["resume", "id1"]),
            ("cursor", "cursor-agent", &["--resume=id1"]),
            ("opencode", "opencode", &["--session", "id1"]),
            ("antigravity", "agy", &["--conversation", "id1"]),
        ];
        for (agent, bin, args) in cases {
            assert_eq!(agent_binary(Some(agent)), *bin);
            assert_eq!(
                resume_args(&ctx, bin, Some("id1"), "/w"),
                strings(args),
                "{agent}"
            );
            let plan = plan_command(
                &ctx,
                &LaunchSpec {
                    agent: Some(agent.to_string()),
                    session_id: Some("id1".into()),
                    ..spec("/w")
                },
            )
            .unwrap();
            // Only Claude reads the two renderer variables.
            assert_eq!(plan.env, plan_env(&[]), "{agent}");
            if !cfg!(windows) {
                assert_eq!(plan.program, *bin);
                assert_eq!(plan.args, strings(args));
            }
        }
        assert_eq!(agent_binary(None), "claude");
        assert_eq!(agent_binary(Some("unknown")), "claude");
        // New non-Claude chats carry no session id and spawn bare.
        assert!(resume_args(&ctx, "codex", None, "/w").is_empty());
    }

    #[test]
    fn launch_flags_can_disable_claude_env() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        let base = spec("/w");
        let off = |nf: Option<bool>, fs: Option<bool>| {
            plan_command(
                &ctx,
                &LaunchSpec {
                    fullscreen_rendering: nf,
                    force_sync_output: fs,
                    ..base.clone()
                },
            )
            .unwrap()
            .env
        };
        assert_eq!(off(None, None), plan_env(CLAUDE_ENV));
        assert_eq!(off(Some(true), Some(true)), plan_env(CLAUDE_ENV));
        assert_eq!(
            off(Some(false), None),
            plan_env(&[("CLAUDE_CODE_FORCE_SYNC_OUTPUT", "1")])
        );
        assert_eq!(
            off(None, Some(false)),
            plan_env(&[("CLAUDE_CODE_NO_FLICKER", "1")])
        );
        assert_eq!(off(Some(false), Some(false)), plan_env(&[]));
    }

    #[test]
    fn launch_raw_mode_spawns_shell_directly() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        let raw = LaunchSpec {
            shell_mode: Some("raw".into()),
            session_id: Some("ignored".into()),
            ..spec("/w")
        };
        let plan = plan_command(
            &ctx,
            &LaunchSpec {
                shell_command: Some("zsh".into()),
                ..raw.clone()
            },
        )
        .unwrap();
        assert_eq!(plan.program, "zsh");
        assert!(plan.args.is_empty());
        // Raw shells host no claude process, so only the terminal variables are set.
        assert_eq!(plan.env, plan_env(&[]));
        assert_builder(&plan);

        let default = plan_command(&ctx, &raw).unwrap();
        let expected = if cfg!(windows) {
            "powershell.exe"
        } else {
            "bash"
        };
        assert_eq!(default.program, expected);
        assert!(default.args.is_empty());
        assert_builder(&default);
    }

    #[cfg(unix)]
    #[test]
    fn launch_bash_wrapper_quotes_args_and_keeps_shell() {
        let fx = Fixture::new();
        let cwd = "/w";
        fx.write(
            format!(
                "home/.claude/projects/{}/a'b.jsonl",
                encode_project_name(cwd)
            ),
            "{}\n",
        );
        let plan = plan_command(
            &fx.ctx(),
            &LaunchSpec {
                session_id: Some("a'b".into()),
                shell_id: Some("bash".into()),
                shell_command: Some("/usr/bin/bash".into()),
                ..spec(cwd)
            },
        )
        .unwrap();
        assert_eq!(plan.program, "/usr/bin/bash");
        assert_eq!(
            plan.args,
            strings(&["-i", "-c", "claude '--resume' 'a'\\''b'; exec bash -i"])
        );
        assert_eq!(plan.env, plan_env(CLAUDE_ENV));
        assert_builder(&plan);

        // zsh keeps zsh alive afterwards, and an empty session list runs the bare agent.
        let zsh = plan_command(
            &fx.ctx(),
            &LaunchSpec {
                shell_id: Some("zsh".into()),
                shell_command: Some("zsh".into()),
                agent: Some("codex".into()),
                ..spec(cwd)
            },
        )
        .unwrap();
        assert_eq!(zsh.args, strings(&["-i", "-c", "codex; exec zsh -i"]));
    }

    #[cfg(not(windows))]
    #[test]
    fn launch_powershell_wrapper() {
        let fx = Fixture::new();
        let plan = plan_command(
            &fx.ctx(),
            &LaunchSpec {
                session_id: Some("sid".into()),
                shell_id: Some("pwsh".into()),
                shell_command: Some("pwsh".into()),
                ..spec("/w")
            },
        )
        .unwrap();
        assert_eq!(plan.program, "pwsh");
        assert_eq!(
            plan.args,
            strings(&[
                "-NoLogo",
                "-NoExit",
                "-Command",
                "& 'claude' '--session-id' 'sid'"
            ])
        );
    }

    #[test]
    fn launch_cmd_wrapper() {
        let fx = Fixture::new();
        let plan = plan_command(
            &fx.ctx(),
            &LaunchSpec {
                agent: Some("codex".into()),
                session_id: Some("id1".into()),
                shell_id: Some("cmd".into()),
                shell_command: Some("cmd.exe".into()),
                ..spec("/w")
            },
        )
        .unwrap();
        assert_eq!(plan.program, "cmd.exe");
        assert_eq!(plan.args, strings(&["/K", "codex", "resume", "id1"]));
    }

    #[cfg(not(windows))]
    #[test]
    fn launch_gitbash_without_git_for_windows_errors() {
        let fx = Fixture::new();
        let err = plan_command(
            &fx.ctx(),
            &LaunchSpec {
                shell_id: Some("gitbash".into()),
                shell_command: Some("bash.exe".into()),
                ..spec("/w")
            },
        )
        .unwrap_err();
        assert_eq!(
            err,
            "Git Bash not found. Install Git for Windows or choose a different shell preset."
        );
    }

    #[test]
    fn launch_empty_cwd_falls_back_to_home_then_dot() {
        let fx = Fixture::new();
        let plan = plan_command(&fx.ctx(), &spec("")).unwrap();
        assert_eq!(plan.cwd, fx.home().to_string_lossy());
        assert_builder(&plan);

        let no_home = HostCtx {
            home: None,
            temp_dir: fx.dir.path().join("tmp"),
        };
        assert_eq!(plan_command(&no_home, &spec("")).unwrap().cwd, ".");
    }

    #[test]
    fn launch_spec_deserializes_frontend_shape() {
        // The `spawn_terminal` invoke arguments minus id, cols, rows and the channels.
        let v = serde_json::json!({
            "sessionId": "sid",
            "cwd": "/w",
            "shellMode": "claude",
            "shellCommand": "bash",
            "shellId": "bash",
            "agent": "codex",
            "fullscreenRendering": false,
            "forceSyncOutput": true,
            "skipPermissions": true,
        });
        let s: LaunchSpec = serde_json::from_value(v).unwrap();
        assert_eq!(
            s,
            LaunchSpec {
                agent: Some("codex".into()),
                session_id: Some("sid".into()),
                cwd: "/w".into(),
                shell_mode: Some("claude".into()),
                shell_command: Some("bash".into()),
                shell_id: Some("bash".into()),
                fullscreen_rendering: Some(false),
                force_sync_output: Some(true),
                skip_permissions: Some(true),
                launch_prefix: None,
                startup_parameters: None,
                exec_from_path: None,
            }
        );
        // Optional fields may be missing.
        let s: LaunchSpec = serde_json::from_value(serde_json::json!({"cwd": ""})).unwrap();
        assert_eq!(s, LaunchSpec::default());
    }

    fn skipping(s: LaunchSpec) -> LaunchSpec {
        LaunchSpec {
            skip_permissions: Some(true),
            ..s
        }
    }

    #[cfg(unix)]
    #[test]
    fn launch_skip_permissions_claude_flag() {
        let fx = Fixture::new();
        let cwd = "/work/app";
        let s = skipping(LaunchSpec {
            session_id: Some("sid".into()),
            ..spec(cwd)
        });
        let plan = plan_command(&fx.ctx(), &s).unwrap();
        assert_eq!(
            plan.args,
            strings(&["--dangerously-skip-permissions", "--session-id", "sid"])
        );
        assert_builder(&plan);

        fx.write(
            format!(
                "home/.claude/projects/{}/sid.jsonl",
                encode_project_name(cwd)
            ),
            "{}\n",
        );
        let plan = plan_command(&fx.ctx(), &s).unwrap();
        assert_eq!(
            plan.args,
            strings(&["--dangerously-skip-permissions", "--resume", "sid"])
        );
    }

    #[cfg(unix)]
    #[test]
    fn launch_skip_permissions_codex_after_subcommand() {
        let fx = Fixture::new();
        let codex = |sid: Option<&str>| {
            plan_command(
                &fx.ctx(),
                &skipping(LaunchSpec {
                    agent: Some("codex".into()),
                    session_id: sid.map(str::to_string),
                    ..spec("/w")
                }),
            )
            .unwrap()
            .args
        };
        assert_eq!(
            codex(Some("id1")),
            strings(&[
                "resume",
                "--dangerously-bypass-approvals-and-sandbox",
                "id1"
            ])
        );
        // A new codex chat has no `resume` subcommand: the flag is the only argument.
        assert_eq!(
            codex(None),
            strings(&["--dangerously-bypass-approvals-and-sandbox"])
        );
    }

    #[test]
    fn launch_skip_permissions_ignored_unsupported_and_raw() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        for agent in ["cursor", "opencode", "antigravity"] {
            let s = LaunchSpec {
                agent: Some(agent.into()),
                session_id: Some("id1".into()),
                ..spec("/w")
            };
            assert_eq!(
                plan_command(&ctx, &skipping(s.clone())).unwrap(),
                plan_command(&ctx, &s).unwrap(),
                "{agent}"
            );
        }
        let raw = LaunchSpec {
            shell_mode: Some("raw".into()),
            shell_command: Some("zsh".into()),
            ..spec("/w")
        };
        let plan = plan_command(&ctx, &skipping(raw)).unwrap();
        assert_eq!(plan.program, "zsh");
        assert!(plan.args.is_empty());
    }

    #[test]
    fn launch_skip_permissions_false_none_unchanged() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        for agent in ["claude", "codex"] {
            let s = LaunchSpec {
                agent: Some(agent.into()),
                session_id: Some("id1".into()),
                ..spec("/w")
            };
            let off = LaunchSpec {
                skip_permissions: Some(false),
                ..s.clone()
            };
            let expected = resume_args(&ctx, agent_binary(Some(agent)), Some("id1"), "/w");
            assert_eq!(
                plan_command(&ctx, &s).unwrap(),
                plan_command(&ctx, &off).unwrap()
            );
            if !cfg!(windows) {
                assert_eq!(plan_command(&ctx, &s).unwrap().args, expected, "{agent}");
            }
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn launch_skip_permissions_in_wrappers() {
        let fx = Fixture::new();
        let cwd = "/w";
        fx.write(
            format!(
                "home/.claude/projects/{}/sid.jsonl",
                encode_project_name(cwd)
            ),
            "{}\n",
        );
        let wrapped = |shell_id: &str, shell: &str, agent: &str| {
            plan_command(
                &fx.ctx(),
                &skipping(LaunchSpec {
                    agent: Some(agent.into()),
                    session_id: Some("sid".into()),
                    shell_id: Some(shell_id.into()),
                    shell_command: Some(shell.into()),
                    ..spec(cwd)
                }),
            )
            .unwrap()
            .args
        };
        assert_eq!(
            wrapped("bash", "bash", "claude"),
            strings(&[
                "-i",
                "-c",
                "claude '--dangerously-skip-permissions' '--resume' 'sid'; exec bash -i"
            ])
        );
        assert_eq!(
            wrapped("pwsh", "pwsh", "claude"),
            strings(&[
                "-NoLogo",
                "-NoExit",
                "-Command",
                "& 'claude' '--dangerously-skip-permissions' '--resume' 'sid'"
            ])
        );
        assert_eq!(
            wrapped("cmd", "cmd.exe", "codex"),
            strings(&[
                "/K",
                "codex",
                "resume",
                "--dangerously-bypass-approvals-and-sandbox",
                "sid"
            ])
        );
    }

    #[cfg(unix)]
    fn prefixed(s: LaunchSpec) -> LaunchSpec {
        LaunchSpec {
            launch_prefix: Some(strings(&["/opt/proxy exec", "--quiet"])),
            ..s
        }
    }

    #[cfg(unix)]
    #[test]
    fn launch_prefix_runs_agent_under_it() {
        let fx = Fixture::new();
        let plan = plan_command(
            &fx.ctx(),
            &skipping(prefixed(LaunchSpec {
                agent: Some("codex".into()),
                session_id: Some("id1".into()),
                ..spec("/w")
            })),
        )
        .unwrap();
        assert_eq!(plan.program, "/opt/proxy exec");
        assert_eq!(
            plan.args,
            strings(&[
                "--quiet",
                "codex",
                "resume",
                "--dangerously-bypass-approvals-and-sandbox",
                "id1"
            ])
        );
        // The prefix is transparent to the agent's environment.
        assert_eq!(plan.env, plan_env(&[]));
        assert_builder(&plan);

        // An empty prefix is no prefix.
        let bare = plan_command(
            &fx.ctx(),
            &LaunchSpec {
                launch_prefix: Some(vec![]),
                ..spec("/w")
            },
        )
        .unwrap();
        assert_eq!(bare.program, "claude");
        assert!(bare.args.is_empty());
    }

    #[cfg(not(windows))]
    #[test]
    fn launch_prefix_in_wrappers_and_raw() {
        let fx = Fixture::new();
        let wrapped = |shell_id: &str, shell: &str| {
            plan_command(
                &fx.ctx(),
                &prefixed(LaunchSpec {
                    session_id: Some("sid".into()),
                    shell_id: Some(shell_id.into()),
                    shell_command: Some(shell.into()),
                    ..spec("/w")
                }),
            )
            .unwrap()
            .args
        };
        assert_eq!(
            wrapped("bash", "bash"),
            strings(&[
                "-i",
                "-c",
                "'/opt/proxy exec' '--quiet' 'claude' '--session-id' 'sid'; exec bash -i"
            ])
        );
        assert_eq!(
            wrapped("pwsh", "pwsh"),
            strings(&[
                "-NoLogo",
                "-NoExit",
                "-Command",
                "& '/opt/proxy exec' '--quiet' 'claude' '--session-id' 'sid'"
            ])
        );
        assert_eq!(
            wrapped("cmd", "cmd.exe"),
            strings(&[
                "/K",
                "/opt/proxy exec",
                "--quiet",
                "claude",
                "--session-id",
                "sid"
            ])
        );

        // A raw shell runs no agent, so there is nothing to prefix.
        let raw = plan_command(
            &fx.ctx(),
            &prefixed(LaunchSpec {
                shell_mode: Some("raw".into()),
                shell_command: Some("zsh".into()),
                ..spec("/w")
            }),
        )
        .unwrap();
        assert_eq!(raw.program, "zsh");
        assert!(raw.args.is_empty());
    }

    #[test]
    fn launch_prefix_serde() {
        let s: LaunchSpec =
            serde_json::from_value(serde_json::json!({"cwd": "/w", "launchPrefix": ["p", "-x"]}))
                .unwrap();
        assert_eq!(s.launch_prefix, Some(strings(&["p", "-x"])));
        // Absent stays absent on the wire, so older Daemons read the spec unchanged.
        let v = serde_json::to_value(LaunchSpec::default()).unwrap();
        assert!(v.get("launchPrefix").is_none());
    }

    #[test]
    fn relaunch_spec_validation() {
        let base = LaunchSpec {
            agent: Some("codex".into()),
            session_id: Some("id1".into()),
            shell_id: Some("bash".into()),
            shell_command: Some("bash".into()),
            fullscreen_rendering: Some(false),
            force_sync_output: Some(true),
            ..spec("/w")
        };
        assert_eq!(
            relaunch_spec(&base, &RelaunchChange::skip(true)),
            Ok(LaunchSpec {
                skip_permissions: Some(true),
                ..base.clone()
            })
        );
        assert_eq!(
            relaunch_spec(&skipping(base.clone()), &RelaunchChange::skip(false))
                .unwrap()
                .skip_permissions,
            Some(false)
        );
        // Claude is the default agent.
        let claude = LaunchSpec {
            agent: None,
            ..base.clone()
        };
        assert!(relaunch_spec(&claude, &RelaunchChange::skip(true)).is_ok());

        let refused = |s: LaunchSpec| relaunch_spec(&s, &RelaunchChange::skip(true)).unwrap_err();
        assert_eq!(
            refused(LaunchSpec {
                shell_mode: Some("raw".into()),
                ..base.clone()
            }),
            "a raw shell has no permission prompts to skip"
        );
        assert_eq!(
            refused(LaunchSpec {
                agent: Some("cursor".into()),
                ..base.clone()
            }),
            "cursor-agent has no flag to skip permission prompts"
        );
        for sid in [None, Some(String::new())] {
            assert_eq!(
                refused(LaunchSpec {
                    session_id: sid,
                    ..base.clone()
                }),
                "no session to resume"
            );
        }
    }

    #[test]
    fn relaunch_keeps_direct_agent() {
        // Who sees a Terminal (a Mobile only direct agents) must not change under its UUID.
        let agent = LaunchSpec {
            agent: Some("claude".into()),
            shell_mode: Some("claude".into()),
            session_id: Some("id1".into()),
            ..spec("/w")
        };
        let wrapped = LaunchSpec {
            shell_command: Some("/bin/sh".into()),
            shell_id: Some("bash".into()),
            ..agent.clone()
        };
        let prefixed = LaunchSpec {
            launch_prefix: Some(strings(&["env"])),
            ..agent.clone()
        };
        for s in [&agent, &wrapped, &prefixed] {
            for skip in [true, false] {
                let next = relaunch_spec(s, &RelaunchChange::skip(skip)).unwrap();
                assert_eq!(next.is_direct_agent(), s.is_direct_agent(), "{s:?}");
            }
        }
        assert!(agent.is_direct_agent());
        assert!(!wrapped.is_direct_agent() && !prefixed.is_direct_agent());
    }

    // ── Agent hooks ──

    fn hooks() -> crate::agent_status::AgentHooks {
        crate::agent_status::AgentHooks {
            exe: "/opt/x shell/xshelld".into(),
            endpoint: "/run/x/daemon.sock".into(),
            claude_settings: "/h/.xshell/daemon/claude-hooks.json".into(),
            pi_extension: None,
        }
    }

    #[test]
    fn pi_owned_extension_is_optional_and_argv_safe_across_launch_shapes() {
        let fx = Fixture::new();
        let plan_for = |spec: &LaunchSpec, h: &crate::agent_status::AgentHooks| {
            plan_bare(
                &fx.ctx(),
                spec,
                Some(TerminalHooks {
                    hooks: h,
                    terminal: TID.parse().unwrap(),
                    run: 3,
                }),
                None,
                &|_, _| false,
                None,
            )
            .unwrap()
        };
        let mut h = hooks();
        let base = LaunchSpec {
            agent: Some("pi".into()),
            session_id: Some("session".into()),
            ..spec("/w")
        };
        let unhooked = plan_for(&base, &h);
        assert!(!unhooked.args.iter().any(|a| a == "--extension"));
        assert!(!unhooked.env.iter().any(|(k, _)| k == EVENT_EXE_ENV));
        let path = "/private/a b/'q';$meta&/pi-status.js";
        h.pi_extension = Some(path.into());
        let plan = plan_for(&base, &h);
        if cfg!(windows) {
            assert_eq!(plan, unhooked);
        } else {
            assert!(plan.args.windows(2).any(|a| a == ["--extension", path]));
            assert!(plan.env.iter().any(|(key, _)| key == EVENT_EXE_ENV));
        }
        for (id, command) in [
            ("bash", "/bin/bash"),
            ("powershell", "pwsh"),
            ("cmd", "cmd.exe"),
        ] {
            let s = LaunchSpec {
                shell_id: Some(id.into()),
                shell_command: Some(command.into()),
                ..base.clone()
            };
            let p = plan_for(&s, &h);
            if id == "cmd" {
                let baseline = plan_bare(&fx.ctx(), &s, None, None, &|_, _| false, None).unwrap();
                assert_eq!(p, baseline);
                continue;
            }
            assert!(p.args.iter().any(|a| a.contains("--extension")), "{p:?}");
            assert!(p.args.iter().any(|a| a.contains("ended")), "{p:?}");
            let quoted = match id {
                "bash" => crate::agent_status::posix_quote(path),
                "powershell" => format!("'{}'", path.replace('\'', "''")),
                _ => path.into(),
            };
            assert!(p.args.iter().any(|a| a.contains(&quoted)), "{p:?}");
            assert!(p.env.iter().any(|(key, _)| key == EVENT_EXE_ENV));
        }
        let prefixed = LaunchSpec {
            launch_prefix: Some(vec!["wrapper".into(), "a b".into()]),
            ..base.clone()
        };
        let p = plan_for(&prefixed, &h);
        if cfg!(windows) {
            assert_eq!(
                p,
                plan_bare(&fx.ctx(), &prefixed, None, None, &|_, _| false, None).unwrap()
            );
        } else {
            assert!(p.args.windows(2).any(|a| a == ["--extension", path]));
        }
        let raw = plan_for(
            &LaunchSpec {
                shell_mode: Some("raw".into()),
                ..base.clone()
            },
            &h,
        );
        assert!(!raw.env.iter().any(|(k, _)| k == EVENT_EXE_ENV));
        assert!(plan_command_first(&fx.ctx(), &base, None, Some("hello")).is_err());
        let mut cmd = CommandBuilder::new("pi");
        cmd.env(EVENT_EXE_ENV, "outer-helper");
        clear_inherited_hooks(&mut cmd);
        assert_eq!(cmd.get_env(EVENT_EXE_ENV), None);
    }

    #[test]
    fn pi_cmd_owned_paths_fail_closed_without_changing_other_agents() {
        let fx = Fixture::new();
        for unsafe_path in [
            r"C:\A&B\pi-status.js",
            r"C:\%EXPAND%\pi-status.js",
            r"C:\space dir\pi-status.js",
            r"C:\A!B\pi-status.js",
            r"C:\A^B\pi-status.js",
            "",
        ] {
            assert!(!pi_cmd_path_safe(std::path::Path::new(unsafe_path)));
            for poison_helper in [false, true] {
                let mut h = hooks();
                h.exe = r"C:\owned\xshelld.exe".into();
                h.pi_extension = Some(r"C:\owned\pi-status.js".into());
                if poison_helper {
                    h.exe = unsafe_path.into();
                } else {
                    h.pi_extension = Some(unsafe_path.into());
                }
                let spec = LaunchSpec {
                    agent: Some("pi".into()),
                    shell_id: Some("cmd".into()),
                    shell_command: Some("cmd.exe".into()),
                    ..spec("/w")
                };
                assert_eq!(
                    hooked(&fx.ctx(), &spec, &h),
                    plan_command_with(&fx.ctx(), &spec, None).unwrap()
                );
                let claude = LaunchSpec {
                    agent: Some("claude".into()),
                    ..spec
                };
                assert!(hooked(&fx.ctx(), &claude, &h)
                    .args
                    .iter()
                    .any(|a| a == "--settings"));
            }
        }
        for path in [
            r"C:\Users\tester\.xshell\pi-status.js",
            "C:/owned/pi-status.js",
        ] {
            assert!(pi_cmd_path_safe(std::path::Path::new(path)));
            let mut h = hooks();
            h.exe = r"C:\owned\xshelld.exe".into();
            h.pi_extension = Some(path.into());
            let spec = LaunchSpec {
                agent: Some("pi".into()),
                shell_id: Some("cmd".into()),
                shell_command: Some("cmd.exe".into()),
                ..spec("/w")
            };
            let plan = hooked(&fx.ctx(), &spec, &h);
            assert!(plan.args.windows(2).any(|a| a == ["--extension", path]));
            assert!(plan.args.iter().any(|a| a == "ended"));
            assert!(plan.env.iter().any(|(key, _)| key == EVENT_EXE_ENV));
        }
    }

    const TID: &str = "6f1c1a8e-0000-4000-8000-000000000001";

    fn hooked(ctx: &HostCtx, s: &LaunchSpec, h: &crate::agent_status::AgentHooks) -> CommandPlan {
        plan_command_with(
            ctx,
            s,
            Some(TerminalHooks {
                hooks: h,
                terminal: TID.parse().unwrap(),
                run: 3,
            }),
        )
        .unwrap()
    }

    #[cfg(unix)]
    fn hook_env() -> Vec<(String, String)> {
        env(&[
            ("XSHELL_TERMINAL_ID", &format!("{TID}.3")),
            ("XSHELL_EVENT_SOCKET", "/run/x/daemon.sock"),
        ])
    }

    #[cfg(unix)]
    fn codex_overrides() -> Vec<String> {
        hooks().codex_overrides()
    }

    #[cfg(unix)]
    #[test]
    fn launch_claude_with_hooks_adds_settings_and_env() {
        let fx = Fixture::new();
        let h = hooks();
        let plan = hooked(
            &fx.ctx(),
            &LaunchSpec {
                session_id: Some("sid".into()),
                ..spec("/w")
            },
            &h,
        );
        assert_eq!(plan.program, "claude");
        assert_eq!(
            plan.args,
            strings(&[
                "--session-id",
                "sid",
                "--settings",
                "/h/.xshell/daemon/claude-hooks.json"
            ])
        );
        let mut want = plan_env(CLAUDE_ENV);
        want.extend(hook_env());
        assert_eq!(plan.env, want);
        assert_builder(&plan);
    }

    #[cfg(unix)]
    #[test]
    fn launch_codex_with_hooks_appends_overrides_after_resume() {
        let fx = Fixture::new();
        let h = hooks();
        let plan = hooked(
            &fx.ctx(),
            &LaunchSpec {
                agent: Some("codex".into()),
                session_id: Some("id1".into()),
                ..spec("/w")
            },
            &h,
        );
        let mut want = strings(&["resume", "id1"]);
        want.extend(codex_overrides());
        assert_eq!(plan.args, want);
        let mut env = plan_env(&[]);
        env.extend(hook_env());
        assert_eq!(plan.env, env);
        // A new chat: the overrides are the only arguments.
        let bare = hooked(
            &fx.ctx(),
            &LaunchSpec {
                agent: Some("codex".into()),
                ..spec("/w")
            },
            &h,
        );
        assert_eq!(bare.args, codex_overrides());
    }

    #[cfg(unix)]
    #[test]
    fn launch_codex_hooks_with_skip_permissions() {
        let fx = Fixture::new();
        let h = hooks();
        let plan = hooked(
            &fx.ctx(),
            &skipping(LaunchSpec {
                agent: Some("codex".into()),
                session_id: Some("id1".into()),
                ..spec("/w")
            }),
            &h,
        );
        let mut want = strings(&[
            "resume",
            "--dangerously-bypass-approvals-and-sandbox",
            "id1",
        ]);
        want.extend(codex_overrides());
        assert_eq!(plan.args, want);
        let claude = hooked(&fx.ctx(), &skipping(spec("/w")), &h);
        assert_eq!(
            claude.args,
            strings(&[
                "--dangerously-skip-permissions",
                "--settings",
                "/h/.xshell/daemon/claude-hooks.json"
            ])
        );
    }

    #[test]
    fn launch_hooks_ignored_for_raw_and_other_agents() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        let h = hooks();
        let raw = LaunchSpec {
            shell_mode: Some("raw".into()),
            shell_command: Some("zsh".into()),
            ..spec("/w")
        };
        assert_eq!(hooked(&ctx, &raw, &h), plan_command(&ctx, &raw).unwrap());
        for agent in ["cursor", "opencode", "antigravity"] {
            let s = LaunchSpec {
                agent: Some(agent.into()),
                session_id: Some("id1".into()),
                ..spec("/w")
            };
            assert_eq!(
                hooked(&ctx, &s, &h),
                plan_command(&ctx, &s).unwrap(),
                "{agent}"
            );
        }
    }

    #[test]
    fn launch_cmd_wrapper_reports_agent_end() {
        let fx = Fixture::new();
        let h = hooks();
        let plan = hooked(
            &fx.ctx(),
            &LaunchSpec {
                agent: Some("codex".into()),
                shell_id: Some("cmd".into()),
                shell_command: Some("cmd.exe".into()),
                ..spec("/w")
            },
            &h,
        );
        assert_eq!(plan.program, "cmd.exe");
        let mut want = strings(&["/K", "call", "codex"]);
        // Through cmd.exe the hook words carry no double quote.
        want.extend(h.codex_overrides_shell().unwrap());
        want.extend(strings(&[
            "&",
            "/opt/x shell/xshelld",
            "event",
            "-",
            "ended",
        ]));
        assert_eq!(plan.args, want);
        assert_eq!(
            h.ended_args_cmd(),
            strings(&["&", "/opt/x shell/xshelld", "event", "-", "ended"])
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn launch_hooks_inside_shell_wrapper() {
        let fx = Fixture::new();
        let h = hooks();
        let wrapped = |shell_id: &str, shell: &str, agent: &str| {
            hooked(
                &fx.ctx(),
                &LaunchSpec {
                    agent: Some(agent.into()),
                    shell_id: Some(shell_id.into()),
                    shell_command: Some(shell.into()),
                    ..spec("/w")
                },
                &h,
            )
        };
        let bash = wrapped("bash", "/bin/bash", "claude");
        assert_eq!(
            bash.args,
            strings(&[
                "-i",
                "-c",
                "claude '--settings' '/h/.xshell/daemon/claude-hooks.json'; \
                 '/opt/x shell/xshelld' event - ended; exec bash -i"
            ])
        );
        assert!(bash.env.ends_with(&hook_env()));
        let zsh = wrapped("zsh", "zsh", "codex");
        let s = &zsh.args[2];
        assert!(s.starts_with("codex '-c' 'notify=["), "{s}");
        assert!(
            s.ends_with("; '/opt/x shell/xshelld' event - ended; exec zsh -i"),
            "{s}"
        );
        let pwsh = wrapped("pwsh", "pwsh", "claude");
        assert_eq!(
            pwsh.args[3],
            "& 'claude' '--settings' '/h/.xshell/daemon/claude-hooks.json'; \
             & '/opt/x shell/xshelld' 'event' '-' 'ended'"
        );
    }

    // ── First message ──

    #[cfg(unix)]
    fn first(
        ctx: &HostCtx,
        s: &LaunchSpec,
        h: Option<&crate::agent_status::AgentHooks>,
        msg: &str,
    ) -> CommandPlan {
        plan_command_first(
            ctx,
            s,
            h.map(|h| TerminalHooks {
                hooks: h,
                terminal: TID.parse().unwrap(),
                run: 3,
            }),
            Some(msg),
        )
        .unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn first_message_appended_last_after_hooks() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        let h = hooks();
        let claude = LaunchSpec {
            session_id: Some("sid".into()),
            ..spec("/w")
        };
        let plan = first(&ctx, &skipping(claude.clone()), Some(&h), "fix the bug");
        assert_eq!(plan.program, "claude");
        assert_eq!(
            plan.args,
            strings(&[
                "--dangerously-skip-permissions",
                "--session-id",
                "sid",
                "--settings",
                "/h/.xshell/daemon/claude-hooks.json",
                "--",
                "fix the bug"
            ])
        );
        assert_builder(&plan);
        // Without hooks, and with no session at all.
        assert_eq!(
            first(&ctx, &claude, None, "a b").args,
            strings(&["--session-id", "sid", "--", "a b"])
        );
        assert_eq!(
            first(&ctx, &spec("/w"), None, "a b").args,
            strings(&["--", "a b"])
        );
        let codex = LaunchSpec {
            agent: Some("codex".into()),
            ..spec("/w")
        };
        let plan = first(&ctx, &codex, Some(&h), "hello\nworld");
        assert_eq!(plan.program, "codex");
        let mut want = codex_overrides();
        want.extend(strings(&["--", "hello\nworld"]));
        assert_eq!(plan.args, want);
        assert_eq!(
            first(&ctx, &skipping(codex), None, "go on").args,
            strings(&["--dangerously-bypass-approvals-and-sandbox", "--", "go on"])
        );
        // The plan without a message is unchanged.
        assert_eq!(
            plan_command_first(&ctx, &claude, None, None).unwrap(),
            plan_command(&ctx, &claude).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn first_message_single_word_gets_space() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        for agent in ["claude", "codex"] {
            let s = LaunchSpec {
                agent: Some(agent.into()),
                ..spec("/w")
            };
            assert_eq!(
                first(&ctx, &s, None, "update").args,
                strings(&["--", "update "]),
                "{agent}"
            );
            // Whitespace anywhere means no subcommand name matches: kept as given.
            assert_eq!(first(&ctx, &s, None, "update\t").args[1], "update\t");
            assert_eq!(first(&ctx, &s, None, " update").args[1], " update");
        }
    }

    #[cfg(unix)]
    #[test]
    fn first_message_leading_dash_after_separator() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        assert_eq!(
            first(&ctx, &spec("/w"), None, "-rf").args,
            strings(&["--", "-rf "])
        );
        assert_eq!(
            first(&ctx, &spec("/w"), None, "--version please").args,
            strings(&["--", "--version please"])
        );
    }

    #[cfg(unix)]
    #[test]
    fn first_message_refused_for_resume_shell_other_agents_blank_nul_oversize() {
        let fx = Fixture::new();
        let cwd = "/w";
        fx.write(
            format!(
                "home/.claude/projects/{}/old.jsonl",
                encode_project_name(cwd)
            ),
            "{}\n",
        );
        let ctx = fx.ctx();
        let refused = |s: LaunchSpec, msg: &str| {
            let e = first_message_args(&ctx, &s, msg).unwrap_err();
            // The plan is refused too, so nothing starts.
            assert_eq!(
                plan_command_first(&ctx, &s, None, Some(msg)).unwrap_err(),
                e
            );
            e
        };
        let new_chat = refused(
            LaunchSpec {
                session_id: Some("old".into()),
                ..spec(cwd)
            },
            "hi there",
        );
        assert_eq!(new_chat, "a first message needs a new chat");
        assert_eq!(
            refused(
                LaunchSpec {
                    agent: Some("codex".into()),
                    session_id: Some("id1".into()),
                    ..spec(cwd)
                },
                "hi there"
            ),
            "a first message needs a new chat"
        );
        let not_direct = [
            LaunchSpec {
                shell_mode: Some("raw".into()),
                ..spec(cwd)
            },
            LaunchSpec {
                shell_id: Some("bash".into()),
                shell_command: Some("bash".into()),
                ..spec(cwd)
            },
            prefixed(spec(cwd)),
            LaunchSpec {
                agent: Some("cursor".into()),
                ..spec(cwd)
            },
            LaunchSpec {
                agent: Some("opencode".into()),
                ..spec(cwd)
            },
            LaunchSpec {
                agent: Some("antigravity".into()),
                ..spec(cwd)
            },
            LaunchSpec {
                agent: Some("something-else".into()),
                ..spec(cwd)
            },
        ];
        for s in not_direct {
            assert_eq!(
                refused(s.clone(), "hi there"),
                "a first message needs Claude Code or Codex, run directly",
                "{s:?}"
            );
        }
        let ok = spec(cwd);
        assert_eq!(refused(ok.clone(), ""), "a first message must not be blank");
        assert_eq!(
            refused(ok.clone(), " \n\t "),
            "a first message must not be blank"
        );
        assert_eq!(
            refused(ok.clone(), "a\0b c"),
            "a first message must not contain NUL"
        );
        let max = "x ".repeat(FIRST_MESSAGE_MAX_BYTES / 2);
        assert_eq!(max.len(), FIRST_MESSAGE_MAX_BYTES);
        assert_eq!(first_message_args(&ctx, &ok, &max).unwrap()[1], max);
        assert!(refused(ok, &format!("{max}x")).contains("longer than 16384 bytes"));
    }

    /// The Windows planning, with a stub in place of the PATH search, so it runs on every OS.
    fn direct_plan(
        ctx: &HostCtx,
        s: &LaunchSpec,
        h: Option<&crate::agent_status::AgentHooks>,
        first: Option<&str>,
        resolve: Resolver,
    ) -> Result<CommandPlan, String> {
        plan_bare(
            ctx,
            s,
            h.map(|h| TerminalHooks {
                hooks: h,
                terminal: TID.parse().unwrap(),
                run: 3,
            }),
            first,
            &|_, _| false,
            Some(resolve),
        )
    }

    const NODE: &str = "C:\\Program Files\\nodejs\\node.exe";
    const CLI: &str = "C:\\npm\\node_modules\\@anthropic-ai\\claude-code\\cli.js";

    fn npm(bin: &str) -> Result<DirectExec, String> {
        Ok(DirectExec {
            program: NODE.into(),
            lead_args: vec![format!("{CLI}:{bin}")],
        })
    }

    #[test]
    fn plan_first_message_windows_direct() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        let h = hooks();
        let msg = "a & b | c\r\nline2 %PATH% \"q\"";
        let claude = LaunchSpec {
            session_id: Some("sid".into()),
            ..spec("C:\\w")
        };
        let plan = direct_plan(&ctx, &skipping(claude.clone()), Some(&h), Some(msg), &npm).unwrap();
        assert_eq!(plan.program, NODE);
        assert_eq!(
            plan.args,
            strings(&[
                &format!("{CLI}:claude"),
                "--dangerously-skip-permissions",
                "--session-id",
                "sid",
                "--settings",
                "/h/.xshell/daemon/claude-hooks.json",
                "--",
                msg
            ])
        );
        assert_builder(&plan);
        // The renderer and hook variables are as without a message.
        let mut want = plan_env(CLAUDE_ENV);
        want.extend(
            TerminalHooks {
                hooks: &h,
                terminal: TID.parse().unwrap(),
                run: 3,
            }
            .env(),
        );
        assert_eq!(plan.env, want);
        // An .exe install: the agent itself, no lead arguments.
        let exe = |_: &str| {
            Ok(DirectExec {
                program: "C:\\Users\\u\\.local\\bin\\claude.exe".into(),
                lead_args: vec![],
            })
        };
        let plan = direct_plan(&ctx, &claude, None, Some("hi there"), &exe).unwrap();
        assert_eq!(plan.program, "C:\\Users\\u\\.local\\bin\\claude.exe");
        assert_eq!(
            plan.args,
            strings(&["--session-id", "sid", "--", "hi there"])
        );
        // Codex: the `-c` overrides come before `--`.
        let codex = LaunchSpec {
            agent: Some("codex".into()),
            ..spec("C:\\w")
        };
        let plan = direct_plan(&ctx, &codex, Some(&h), Some("go"), &npm).unwrap();
        let mut want = vec![format!("{CLI}:codex")];
        want.extend(h.codex_overrides());
        want.extend(strings(&["--", "go "]));
        assert_eq!(plan.program, NODE);
        assert_eq!(plan.args, want);
        // Never `cmd.exe`, and without a message the resolver is not asked.
        let never = |_: &str| -> Result<DirectExec, String> { panic!("resolved") };
        let plain = direct_plan(&ctx, &claude, None, None, &never).unwrap();
        assert_eq!(
            plain,
            plan_bare(&ctx, &claude, None, None, &|_, _| false, None).unwrap()
        );
    }

    #[test]
    fn plan_first_message_windows_refusals() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        let claude = spec("C:\\w");
        // The resolver's refusal is the plan's: nothing starts.
        let refuse = |bin: &str| Err(direct_exec::not_direct(bin));
        assert_eq!(
            direct_plan(&ctx, &claude, None, Some("hi there"), &refuse).unwrap_err(),
            direct_exec::not_direct("claude")
        );
        // The message rules come first: the resolver is not asked for a refused message.
        let never = |_: &str| -> Result<DirectExec, String> { panic!("resolved") };
        assert_eq!(
            direct_plan(&ctx, &claude, None, Some("  "), &never).unwrap_err(),
            "a first message must not be blank"
        );
        // A quote-heavy maximum-size message does not fit the Windows command line.
        let quotes = format!("{} ", "\"".repeat(FIRST_MESSAGE_MAX_BYTES - 1));
        assert_eq!(quotes.len(), FIRST_MESSAGE_MAX_BYTES);
        assert_eq!(
            direct_plan(&ctx, &claude, None, Some(&quotes), &npm).unwrap_err(),
            direct_exec::TOO_LONG
        );
        // A plain maximum-size one does.
        let plain = "x ".repeat(FIRST_MESSAGE_MAX_BYTES / 2);
        let plan = direct_plan(&ctx, &claude, None, Some(&plain), &npm).unwrap();
        assert_eq!(plan.args.last().unwrap(), &plain);
    }

    /// The message rules are the same on every OS (the Unix tests cover them through the
    /// planner).
    #[test]
    fn first_words_rules_unchanged() {
        let ok = spec("C:\\w");
        let none: &[String] = &[];
        assert_eq!(first_words(&ok, none, "a b"), Ok(strings(&["--", "a b"])));
        assert_eq!(
            first_words(&ok, none, "update"),
            Ok(strings(&["--", "update "]))
        );
        assert_eq!(
            first_words(&ok, &strings(&["--session-id", "s"]), "a b"),
            Ok(strings(&["--", "a b"]))
        );
        assert_eq!(
            first_words(&ok, &strings(&["--resume", "s"]), "a b").unwrap_err(),
            "a first message needs a new chat"
        );
        assert_eq!(
            first_words(&ok, none, " \n").unwrap_err(),
            "a first message must not be blank"
        );
        assert_eq!(
            first_words(&ok, none, "a\0 b").unwrap_err(),
            "a first message must not contain NUL"
        );
        let max = "x ".repeat(FIRST_MESSAGE_MAX_BYTES / 2);
        assert!(first_words(&ok, none, &max).is_ok());
        assert!(first_words(&ok, none, &format!("{max}x"))
            .unwrap_err()
            .contains("longer than 16384 bytes"));
        let wrapped = LaunchSpec {
            shell_id: Some("cmd".into()),
            shell_command: Some("cmd.exe".into()),
            ..ok
        };
        assert_eq!(
            first_words(&wrapped, none, "a b").unwrap_err(),
            "a first message needs Claude Code or Codex, run directly"
        );
    }

    /// The planner resolves the resume mode once and checks the first message against that
    /// same result, whatever the session file does in between.
    #[cfg(unix)]
    #[test]
    fn first_message_checked_against_the_resume_args_used() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        let s = LaunchSpec {
            session_id: Some("sid".into()),
            ..spec("/w")
        };
        // The session file "appears" right after the first look (and vanishes after the
        // second): every later look disagrees with the first.
        for first_answer in [false, true] {
            let looks = std::cell::Cell::new(0);
            let exists = |_: &str, _: &str| {
                looks.set(looks.get() + 1);
                if looks.get() == 1 {
                    first_answer
                } else {
                    !first_answer
                }
            };
            let r = plan_bare(&ctx, &s, None, Some("hi there"), &exists, None);
            assert_eq!(looks.get(), 1, "one look at the session file");
            if first_answer {
                assert_eq!(r.unwrap_err(), "a first message needs a new chat");
            } else {
                assert_eq!(
                    r.unwrap().args,
                    strings(&["--session-id", "sid", "--", "hi there"])
                );
            }
        }
        // The early check and the plan agree as the file appears.
        assert!(first_message_args(&ctx, &s, "hi there").is_ok());
        fx.write(
            format!(
                "home/.claude/projects/{}/sid.jsonl",
                encode_project_name("/w")
            ),
            "{}\n",
        );
        assert_eq!(
            plan_command_first(&ctx, &s, None, Some("hi there")).unwrap_err(),
            "a first message needs a new chat"
        );
    }
    #[test]
    fn launch_pi_new_and_resume_use_exact_session_id() {
        let fx = Fixture::new();
        let s = LaunchSpec {
            agent: Some("pi".into()),
            session_id: Some("custom-id".into()),
            ..spec("/work")
        };
        for exists in [false, true] {
            let p = plan_bare(&fx.ctx(), &s, None, None, &|_, _| exists, None).unwrap();
            let (_, expected) = os_default("pi", &strings(&["--session-id", "custom-id"]));
            assert_eq!(p.args, expected);
        }
        assert_eq!(agent_binary(Some("pi")), "pi");
        assert!(resume_args(&fx.ctx(), "pi", None, "/work").is_empty());
    }

    #[test]
    fn launch_pi_windows_direct_npm_shim() {
        use crate::direct_exec::{resolve_direct, Probe};
        let fx = Fixture::new();
        // The observed standard npm %_prog% run line, with Pi's actual package path.
        let shim = r#"@ECHO off
SET dp0=%~dp0
IF EXIST "%dp0%\node.exe" (
  SET "_prog=%dp0%\node.exe"
) ELSE (
  SET "_prog=node"
)
endLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & "%_prog%"  "%dp0%\node_modules\@earendil-works\pi-coding-agent\dist\bundle\cli.js" %*
"#;
        let npm = fx.dir.path().join("npm");
        let script = npm
            .join("node_modules")
            .join("@earendil-works")
            .join("pi-coding-agent")
            .join("dist")
            .join("bundle")
            .join("cli.js");
        let node = npm.join("node.exe");
        let cmd = npm.join("pi.cmd");
        let paths = vec![npm.to_string_lossy().into_owned()];
        let is_file = |p: &std::path::Path| p == node || p == script || p == cmd;
        let read = |p: &std::path::Path| (p == cmd).then(|| shim.to_string());
        let resolve = |bin: &str| {
            resolve_direct(
                bin,
                &paths,
                &strings(&[".exe", ".cmd"]),
                &Probe {
                    is_file: &is_file,
                    read: &read,
                },
            )
        };
        let s = LaunchSpec {
            agent: Some("pi".into()),
            session_id: Some("custom-id".into()),
            ..spec("/work")
        };
        let p = direct_plan(&fx.ctx(), &s, Some(&hooks()), None, &resolve).unwrap();
        assert_eq!(p.program, node.to_string_lossy());
        assert_eq!(
            p.args,
            vec![
                script.to_string_lossy().into_owned(),
                "--session-id".into(),
                "custom-id".into()
            ]
        );
        assert_eq!(p.env, plan_env(&[]));
        let mut h = hooks();
        let extension = r"C:\private dir\pi's & status.js";
        h.pi_extension = Some(extension.into());
        let hooked = direct_plan(&fx.ctx(), &s, Some(&h), None, &resolve).unwrap();
        let mut expected = p.args.clone();
        expected.extend(strings(&["--extension", extension]));
        assert_eq!(hooked.program, p.program);
        assert_eq!(hooked.args, expected);
        assert!(hooked
            .env
            .iter()
            .any(|(k, v)| k == EVENT_EXE_ENV && v == &h.exe.to_string_lossy()));

        assert_eq!(
            direct_plan(&fx.ctx(), &s, None, None, &|_| Err(
                "unsupported shim".into()
            ))
            .unwrap_err(),
            "unsupported shim"
        );
        let long = LaunchSpec {
            session_id: Some("x".repeat(direct_exec::COMMAND_LINE_BUDGET)),
            ..s
        };
        assert_eq!(
            direct_plan(&fx.ctx(), &long, None, None, &resolve).unwrap_err(),
            direct_exec::TOO_LONG
        );
    }

    #[test]
    fn launch_pi_prefix_and_wrappers_preserved() {
        let fx = Fixture::new();
        let base = LaunchSpec {
            agent: Some("pi".into()),
            session_id: Some("sid".into()),
            ..spec("/work")
        };
        let no_resolve = |_: &str| -> Result<DirectExec, String> {
            panic!("wrapped Pi must not resolve as native Pi")
        };
        let prefix = LaunchSpec {
            launch_prefix: Some(strings(&["headroom", "--profile", "pi"])),
            ..base.clone()
        };
        let p = direct_plan(&fx.ctx(), &prefix, None, None, &no_resolve).unwrap();
        let (program, args) = os_default(
            "headroom",
            &strings(&["--profile", "pi", "pi", "--session-id", "sid"]),
        );
        assert_eq!((p.program, p.args), (program, args));
        for wrapped in [&base, &prefix] {
            for (id, shell) in [
                ("bash", "bash"),
                ("powershell", "powershell.exe"),
                ("cmd", "cmd.exe"),
            ] {
                let s = LaunchSpec {
                    shell_id: Some(id.into()),
                    shell_command: Some(shell.into()),
                    ..wrapped.clone()
                };
                let p = direct_plan(&fx.ctx(), &s, None, None, &no_resolve).unwrap();
                assert_eq!(p.program, shell);
                assert!(p.args.join(" ").contains("--session-id"));
                assert!(p.args.join(" ").contains("sid"));
                if wrapped.launch_prefix.is_some() {
                    assert!(p.args.join(" ").contains("headroom"));
                }
            }
        }
        let raw = LaunchSpec {
            shell_mode: Some("raw".into()),
            shell_command: Some("shell".into()),
            ..base.clone()
        };
        let p = direct_plan(&fx.ctx(), &raw, None, None, &no_resolve).unwrap();
        assert_eq!(p.program, "shell");
        assert!(p.args.is_empty());
        let empty_prefix = LaunchSpec {
            launch_prefix: Some(vec![]),
            ..base
        };
        let p = direct_plan(&fx.ctx(), &empty_prefix, None, None, &|_| {
            Ok(DirectExec {
                program: "/node.exe".into(),
                lead_args: vec![],
            })
        })
        .unwrap();
        assert_eq!(p.program, "/node.exe");
    }

    /// Review F4: an agent another agent opened runs the resolved executable, also with no
    /// arguments at all (where a Windows launch otherwise goes through `cmd.exe /C claude`
    /// and finds a Project's `claude.cmd` first).
    #[test]
    fn an_agent_opened_by_an_agent_runs_the_resolved_executable_even_without_arguments() {
        let fx = Fixture::new();
        let s = LaunchSpec {
            agent: Some("claude".into()),
            exec_from_path: Some(true),
            ..spec("/work")
        };
        let resolved = |bin: &str| {
            assert_eq!(bin, "claude");
            Ok(DirectExec {
                program: "/opt/agents/claude".into(),
                lead_args: vec![],
            })
        };
        let p = direct_plan(&fx.ctx(), &s, None, None, &resolved).unwrap();
        assert_eq!(p.program, "/opt/agents/claude");
        assert!(!p.args.iter().any(|a| a == "/C"), "{:?}", p.args);
        // Unresolvable: refused, never run by bare name.
        let none = |_: &str| Err("not installed".to_string());
        assert!(direct_plan(&fx.ctx(), &s, None, None, &none).is_err());
        // Without the flag a zero-argument launch keeps the OS default.
        let plain = LaunchSpec {
            exec_from_path: None,
            ..s.clone()
        };
        let p = direct_plan(&fx.ctx(), &plain, None, None, &|_| unreachable!()).unwrap();
        assert_ne!(p.program, "/opt/agents/claude");
        // Off this OS's Windows resolver, the PATH resolver is used and gives a qualified path.
        let p = plan_bare(&fx.ctx(), &s, None, None, &|_, _| false, None);
        if let Ok(p) = p {
            assert!(
                std::path::Path::new(&p.program).is_absolute(),
                "{}",
                p.program
            );
        }
    }

    #[test]
    fn pi_has_no_bypass_or_first_message_and_missing_extension_adds_no_hooks() {
        let fx = Fixture::new();
        let s = LaunchSpec {
            agent: Some("pi".into()),
            skip_permissions: Some(true),
            ..spec("/work")
        };
        assert_eq!(permission_flag("pi"), None);
        assert!(first_message_args(&fx.ctx(), &s, "hello").is_err());
        let p = plan_bare(
            &fx.ctx(),
            &s,
            Some(TerminalHooks {
                hooks: &hooks(),
                terminal: TID.parse().unwrap(),
                run: 3,
            }),
            None,
            &|_, _| false,
            None,
        )
        .unwrap();
        assert_eq!(p.env, plan_env(&[]));
        let (_, expected) = os_default("pi", &[]);
        assert_eq!(p.args, expected);
        assert!(relaunch_spec(&s, &RelaunchChange::skip(true)).is_err());
    }

    /// A Terminal started through a symlink: Claude Code keeps its sessions under the real
    /// directory's Project key, and the resume decision looks there too.
    #[cfg(unix)]
    #[test]
    fn claude_session_under_the_real_directory_of_a_symlinked_cwd() {
        let fx = Fixture::new();
        let real = fx.dir.path().join("proj");
        std::fs::create_dir_all(&real).unwrap();
        let link = fx.dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let (real, link) = (
            real.to_string_lossy().into_owned(),
            link.to_string_lossy().into_owned(),
        );
        let sid = "aaaaaaaa-0000-4000-8000-000000000001";
        assert!(!claude_jsonl_exists(&fx.ctx(), &link, sid));
        let files = claude_session_files(&fx.ctx(), &link, sid);
        assert_eq!(files.len(), 2);
        let under_real = claude_session_file(&fx.ctx(), &real, sid).unwrap();
        assert_eq!(files[1], under_real);
        std::fs::create_dir_all(under_real.parent().unwrap()).unwrap();
        std::fs::write(&under_real, "{}\n").unwrap();
        assert!(claude_jsonl_exists(&fx.ctx(), &link, sid));
        // A plain directory has one place.
        assert_eq!(
            claude_session_files(&fx.ctx(), &real, sid),
            vec![under_real]
        );
    }

    // ── Startup Parameters (#141) ──

    fn with_params(s: LaunchSpec, list: &[&str]) -> LaunchSpec {
        LaunchSpec {
            startup_parameters: Some(strings(list)),
            ..s
        }
    }

    /// The resolver the planner gets on this platform (`windows_resolver`), with every agent
    /// installed natively (`C:\\agents\\<bin>.exe`) on Windows: a Windows launch is never
    /// planned without one, and with none it would run through `cmd.exe /C` instead.
    fn native() -> Option<Resolver<'static>> {
        fn exe(bin: &str) -> Result<DirectExec, String> {
            Ok(DirectExec {
                program: PathBuf::from(format!(r"C:\agents\{bin}.exe")),
                lead_args: Vec::new(),
            })
        }
        cfg!(windows).then_some(&exe)
    }

    fn plan_inner(
        ctx: &HostCtx,
        s: &LaunchSpec,
        first: Option<&str>,
        jsonl: bool,
        resolve: Option<Resolver>,
    ) -> Result<CommandPlan, String> {
        let h = hooks();
        plan_bare(
            ctx,
            s,
            Some(TerminalHooks {
                hooks: &h,
                terminal: TID.parse().unwrap(),
                run: 3,
            }),
            first,
            &|_, _| jsonl,
            resolve,
        )
    }

    #[test]
    fn params_after_hooks_claude() {
        let fx = Fixture::new();
        let s = with_params(
            LaunchSpec {
                session_id: Some("SID".into()),
                skip_permissions: Some(true),
                ..spec("/w")
            },
            &["--model opus"],
        );
        let p = plan_inner(&fx.ctx(), &s, None, true, native()).unwrap();
        assert_eq!(
            p.args,
            strings(&[
                "--dangerously-skip-permissions",
                "--resume",
                "SID",
                "--settings",
                "/h/.xshell/daemon/claude-hooks.json",
                "--model",
                "opus"
            ])
        );
    }

    #[test]
    fn params_codex_new_and_resume() {
        let fx = Fixture::new();
        let base = with_params(
            LaunchSpec {
                agent: Some("codex".into()),
                skip_permissions: Some(true),
                ..spec("/w")
            },
            &["-m o3"],
        );
        let overrides = hooks().codex_overrides();
        let p = plan_inner(&fx.ctx(), &base, None, false, native()).unwrap();
        let mut want = strings(&["--dangerously-bypass-approvals-and-sandbox"]);
        want.extend(overrides.clone());
        want.extend(strings(&["-m", "o3"]));
        assert_eq!(p.args, want);
        let resumed = LaunchSpec {
            session_id: Some("SID".into()),
            ..base
        };
        let p = plan_inner(&fx.ctx(), &resumed, None, false, native()).unwrap();
        let mut want = strings(&[
            "resume",
            "--dangerously-bypass-approvals-and-sandbox",
            "SID",
        ]);
        want.extend(overrides);
        want.extend(strings(&["-m", "o3"]));
        assert_eq!(p.args, want);
    }

    #[test]
    fn params_pi_after_extension() {
        let fx = Fixture::new();
        let mut h = hooks();
        h.pi_extension = Some("/x/pi-status.js".into());
        let s = with_params(
            LaunchSpec {
                agent: Some("pi".into()),
                session_id: Some("SID".into()),
                ..spec("/w")
            },
            &["--thinking high"],
        );
        let p = plan_bare(
            &fx.ctx(),
            &s,
            Some(TerminalHooks {
                hooks: &h,
                terminal: TID.parse().unwrap(),
                run: 3,
            }),
            None,
            &|_, _| false,
            native(),
        )
        .unwrap();
        assert_eq!(
            p.args,
            strings(&[
                "--session-id",
                "SID",
                "--extension",
                "/x/pi-status.js",
                "--thinking",
                "high"
            ])
        );
    }

    #[test]
    fn params_before_first_message() {
        let fx = Fixture::new();
        for agent in ["claude", "codex"] {
            let s = with_params(
                LaunchSpec {
                    agent: Some(agent.into()),
                    session_id: (agent == "claude").then(|| "SID".into()),
                    ..spec("/w")
                },
                &["--model opus"],
            );
            let p = plan_inner(&fx.ctx(), &s, Some("hi there"), false, None).unwrap();
            let n = p.args.len();
            assert_eq!(
                p.args[n - 4..],
                strings(&["--model", "opus", "--", "hi there"]),
                "{agent}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn params_with_launch_prefix() {
        let fx = Fixture::new();
        let s = with_params(
            LaunchSpec {
                session_id: Some("SID".into()),
                launch_prefix: Some(strings(&["w", "--flag"])),
                ..spec("/w")
            },
            &["--model opus"],
        );
        let p = plan_bare(&fx.ctx(), &s, None, None, &|_, _| true, None).unwrap();
        assert_eq!(p.program, "w");
        assert_eq!(
            p.args,
            strings(&["--flag", "claude", "--resume", "SID", "--model", "opus"])
        );
    }

    /// A9: a launch through a wrapping shell is refused on every platform; no user text ever
    /// goes into shell source.
    #[test]
    fn params_wrapped_refused() {
        let fx = Fixture::new();
        let base = with_params(
            LaunchSpec {
                session_id: Some("SID".into()),
                ..spec("/w")
            },
            &["--append-system-prompt \"it's\""],
        );
        for (id, cmd) in [
            ("bash", "/bin/bash"),
            ("zsh", "/bin/zsh"),
            ("fish", "/usr/bin/fish"),
            ("gitbash", "bash.exe"),
            ("powershell", "pwsh"),
            ("cmd", "cmd.exe"),
            ("", "/bin/sh"),
            ("bash", ""),
        ] {
            let s = LaunchSpec {
                shell_id: Some(id.into()).filter(|s: &String| !s.is_empty()),
                shell_command: Some(cmd.into()).filter(|s: &String| !s.is_empty()),
                ..base.clone()
            };
            let e = plan_inner(&fx.ctx(), &s, None, false, native()).unwrap_err();
            let r = Refusal::parse(&e).unwrap_or_else(|| panic!("{id}: {e}"));
            assert_eq!(r.code, RefusalCode::Wrapped, "{id}");
            assert_eq!(r.entry, "--append-system-prompt \"it's\"");
            assert_eq!(check_startup_parameters_with(&s, native()).unwrap_err(), e);
            // The Daemon's early check refuses alike (on Windows it names the stricter rule).
            assert_eq!(
                Refusal::parse(&check_startup_parameters(&s).unwrap_err()).map(|r| r.code),
                Some(RefusalCode::Wrapped),
                "{id}"
            );
            // Without parameters the same launch plans as before.
            let plain = LaunchSpec {
                startup_parameters: None,
                ..s.clone()
            };
            if id != "gitbash" {
                assert!(
                    plan_inner(&fx.ctx(), &plain, None, false, native()).is_ok(),
                    "{id}"
                );
            }
        }
    }

    #[test]
    fn params_raw_shell_refused() {
        let fx = Fixture::new();
        let s = with_params(
            LaunchSpec {
                shell_mode: Some("raw".into()),
                ..spec("/w")
            },
            &["--model x"],
        );
        let e = plan_inner(&fx.ctx(), &s, None, false, None).unwrap_err();
        assert_eq!(Refusal::parse(&e).unwrap().code, RefusalCode::Shell);
        let e = relaunch_spec(
            &LaunchSpec {
                session_id: Some("s".into()),
                ..s.clone()
            },
            &RelaunchChange {
                skip_permissions: None,
                startup_parameters: Some(strings(&["--model x"])),
            },
        )
        .unwrap_err();
        assert_eq!(Refusal::parse(&e).unwrap().code, RefusalCode::Shell);
    }

    #[test]
    fn params_refused_entry_fails_the_plan() {
        let fx = Fixture::new();
        let s = with_params(
            LaunchSpec {
                session_id: Some("SID".into()),
                ..spec("/w")
            },
            &["--model opus", "--resume x"],
        );
        let e = plan_inner(&fx.ctx(), &s, None, false, None).unwrap_err();
        let r = Refusal::parse(&e).unwrap();
        assert_eq!(
            (r.code, r.entry.as_str()),
            (RefusalCode::Managed, "--resume x")
        );
    }

    /// F8: inside fish single quotes `\'` and `\\` are escapes; the fish wrapper quotes them.
    #[test]
    fn fish_wrapper_quotes_backslash_and_quote() {
        let fx = Fixture::new();
        let s = LaunchSpec {
            session_id: Some(r"x\';cmd;'".into()),
            shell_id: Some("fish".into()),
            shell_command: Some("/usr/bin/fish".into()),
            ..spec("/w")
        };
        let p = plan_bare(&fx.ctx(), &s, None, None, &|_, _| false, None).unwrap();
        assert_eq!(
            p.args[2],
            r"claude '--session-id' 'x\\\';cmd;\'' ; exec fish -i".replace(" ;", ";")
        );
        // bash keeps the POSIX form.
        let bash = LaunchSpec {
            shell_id: Some("bash".into()),
            shell_command: Some("/bin/bash".into()),
            ..s
        };
        let p = plan_bare(&fx.ctx(), &bash, None, None, &|_, _| false, None).unwrap();
        assert_eq!(
            p.args[2],
            r"claude '--session-id' 'x\'\'';cmd;'\'''; exec bash -i"
        );
    }

    fn fake_exe() -> DirectExec {
        DirectExec {
            program: PathBuf::from(r"C:\npm\node.exe"),
            lead_args: strings(&[r"C:\npm\node_modules\claude\cli.js"]),
        }
    }

    #[test]
    fn params_windows_direct() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        let s = with_params(
            LaunchSpec {
                session_id: Some("SID".into()),
                ..spec("C:\\w")
            },
            &[r#"--append-system-prompt 'a&b|c%PATH%^"d"!'"#],
        );
        let npm = |_: &str| Ok(fake_exe());
        let p = direct_plan(&ctx, &s, None, None, &npm).unwrap();
        assert_eq!(p.program, r"C:\npm\node.exe");
        assert_eq!(
            p.args,
            strings(&[
                r"C:\npm\node_modules\claude\cli.js",
                "--session-id",
                "SID",
                "--append-system-prompt",
                r#"a&b|c%PATH%^"d"!"#
            ])
        );
    }

    #[test]
    fn params_windows_wrapped_or_prefixed_refused() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        let base = with_params(
            LaunchSpec {
                session_id: Some("SID".into()),
                ..spec("C:\\w")
            },
            &["--model opus"],
        );
        let npm = |_: &str| Ok(fake_exe());
        for s in [
            LaunchSpec {
                shell_id: Some("cmd".into()),
                shell_command: Some("cmd.exe".into()),
                ..base.clone()
            },
            LaunchSpec {
                shell_id: Some("powershell".into()),
                shell_command: Some("powershell.exe".into()),
                ..base.clone()
            },
            LaunchSpec {
                shell_id: Some("gitbash".into()),
                ..base.clone()
            },
            LaunchSpec {
                launch_prefix: Some(strings(&["wrap.exe"])),
                ..base.clone()
            },
        ] {
            let e = direct_plan(&ctx, &s, None, None, &npm).unwrap_err();
            assert_eq!(
                Refusal::parse(&e).map(|r| r.code),
                Some(RefusalCode::Wrapped),
                "{s:?}: {e}"
            );
        }
        // Without parameters a prefix plans as before.
        let prefixed = LaunchSpec {
            launch_prefix: Some(strings(&["wrap.exe"])),
            startup_parameters: None,
            ..base
        };
        assert!(direct_plan(&ctx, &prefixed, None, None, &npm).is_ok());
    }

    #[test]
    fn params_windows_unresolvable_refused() {
        let fx = Fixture::new();
        let s = with_params(
            LaunchSpec {
                session_id: Some("SID".into()),
                ..spec("C:\\w")
            },
            &["--model opus"],
        );
        let refuse = |bin: &str| Err(direct_exec::not_direct(bin));
        assert_eq!(
            direct_plan(&fx.ctx(), &s, None, None, &refuse).unwrap_err(),
            direct_exec::not_direct("claude")
        );
    }

    #[test]
    fn relaunch_spec_rules() {
        let claude = LaunchSpec {
            session_id: Some("SID".into()),
            startup_parameters: Some(strings(&["--model opus"])),
            ..spec("/w")
        };
        let change = |skip: Option<bool>, params: Option<&[&str]>| RelaunchChange {
            skip_permissions: skip,
            startup_parameters: params.map(strings),
        };
        // As the planner finds the agent: on Windows a natively installed one (the real
        // resolver would depend on what this machine has installed).
        let relaunch = |s: &LaunchSpec, c: &RelaunchChange| relaunch_spec_with(s, c, native());
        // None keeps the parameters.
        let next = relaunch(&claude, &change(Some(true), None)).unwrap();
        assert_eq!(next.startup_parameters, claude.startup_parameters);
        assert_eq!(next.skip_permissions, Some(true));
        // Some([]) clears to None; skip absent keeps the spec's.
        let next = relaunch(&skipping(claude.clone()), &change(None, Some(&[]))).unwrap();
        assert_eq!(next.startup_parameters, None);
        assert_eq!(next.skip_permissions, Some(true));
        // Some replaces and trims.
        let next = relaunch(&claude, &change(None, Some(&[" --effort high "]))).unwrap();
        assert_eq!(next.startup_parameters, Some(strings(&["--effort high"])));
        // Neither field: refused.
        assert!(relaunch(&claude, &change(None, None)).is_err());
        // Pi: parameters only is allowed; skip true refused; nothing to change refused.
        let pi = LaunchSpec {
            agent: Some("pi".into()),
            ..claude.clone()
        };
        let next = relaunch(&pi, &change(Some(false), Some(&["--thinking high"]))).unwrap();
        assert_eq!(next.startup_parameters, Some(strings(&["--thinking high"])));
        assert_eq!(next.skip_permissions, None);
        assert_eq!(
            relaunch(&pi, &change(Some(true), Some(&["--thinking high"]))).unwrap_err(),
            "pi has no flag to skip permission prompts"
        );
        assert_eq!(
            relaunch(&pi, &change(Some(false), None)).unwrap_err(),
            "pi has no flag to skip permission prompts"
        );
        // No session: refused.
        let new_chat = LaunchSpec {
            session_id: None,
            ..claude.clone()
        };
        assert_eq!(
            relaunch(&new_chat, &change(None, Some(&["--a"]))).unwrap_err(),
            "no session to resume"
        );
        // A refused entry fails the Relaunch.
        let e = relaunch(&claude, &change(None, Some(&["--resume x"]))).unwrap_err();
        assert_eq!(Refusal::parse(&e).unwrap().code, RefusalCode::Managed);
    }

    /// Review finding 3: the wrapped-launch and raw-shell refusals never echo a credential.
    #[test]
    fn shape_refusals_redact_credentials() {
        let fx = Fixture::new();
        let wrapped = with_params(
            LaunchSpec {
                agent: Some("pi".into()),
                session_id: Some("SID".into()),
                shell_id: Some("bash".into()),
                shell_command: Some("/bin/bash".into()),
                ..spec("/w")
            },
            &["--session x --api-key KEY123"],
        );
        let raw = LaunchSpec {
            shell_mode: Some("raw".into()),
            ..wrapped.clone()
        };
        for s in [&wrapped, &raw] {
            let e = plan_inner(&fx.ctx(), s, None, false, None).unwrap_err();
            assert!(!e.contains("KEY123"), "{e}");
            assert_eq!(Refusal::parse(&e).unwrap().entry, "--api-key …");
        }
    }

    /// Re-review finding 2: a wrapped launch never shows inline configuration either.
    #[test]
    fn wrapped_refusal_hides_inline_configuration() {
        let fx = Fixture::new();
        let s = with_params(
            LaunchSpec {
                session_id: Some("SID".into()),
                shell_id: Some("bash".into()),
                shell_command: Some("/bin/bash".into()),
                ..spec("/w")
            },
            &[r#"--settings '{"env":{"TOKEN":"abc"}}'"#],
        );
        let e = plan_inner(&fx.ctx(), &s, None, false, None).unwrap_err();
        assert!(!e.contains("abc"), "{e}");
        assert_eq!(Refusal::parse(&e).unwrap().entry, "--settings …");
    }

    // ── The xshell MCP server in agent launches (slice 4) ──

    fn surface() -> AgentSurface {
        AgentSurface {
            exe: "/opt/x shell/xshelld".into(),
            socket: "/run/x/daemon.sock".into(),
            mcp_config: None,
        }
    }

    const CLAUDE_MCP: &str = r#"--mcp-config={"mcpServers":{"xshell":{"args":["mcp","--terminal-only","--socket","/run/x/daemon.sock"],"command":"/opt/x shell/xshelld","type":"stdio"}}}"#;

    #[cfg(unix)]
    fn codex_mcp() -> Vec<String> {
        strings(&[
            "-c",
            r#"mcp_servers.xshell.command="/opt/x shell/xshelld""#,
            "-c",
            r#"mcp_servers.xshell.args=["mcp","--terminal-only","--socket","/run/x/daemon.sock"]"#,
            "-c",
            r#"mcp_servers.xshell.env_vars=["XSHELL_TERMINAL_ID","XSHELL_TERMINAL_KEY"]"#,
        ])
    }

    /// The planner with the surface and the test hooks; `jsonl`: the Claude session file
    /// exists (a resume).
    fn with_surface(
        ctx: &HostCtx,
        s: &LaunchSpec,
        hooked: bool,
        first: Option<&str>,
        jsonl: bool,
        direct: Option<Resolver>,
    ) -> Result<(CommandPlan, Option<SurfaceSkipped>), String> {
        let h = hooks();
        let sf = surface();
        plan_command_inner(
            ctx,
            s,
            hooked.then_some(TerminalHooks {
                hooks: &h,
                terminal: TID.parse().unwrap(),
                run: 3,
            }),
            Some(&sf),
            first,
            &|_, _| jsonl,
            direct,
        )
    }

    fn without_surface(
        ctx: &HostCtx,
        s: &LaunchSpec,
        hooked: bool,
        first: Option<&str>,
        jsonl: bool,
        direct: Option<Resolver>,
    ) -> Result<CommandPlan, String> {
        let h = hooks();
        plan_bare(
            ctx,
            s,
            hooked.then_some(TerminalHooks {
                hooks: &h,
                terminal: TID.parse().unwrap(),
                run: 3,
            }),
            first,
            &|_, _| jsonl,
            direct,
        )
    }

    /// Claude Code: resume or session id, then the permission flag's place, then the hook
    /// settings, then the one inline `--mcp-config=` word, then the Startup Parameters (a
    /// user's own `--mcp-config` stays after ours, both load), then `--` and the message.
    #[cfg(unix)]
    #[test]
    fn mcp_claude_new_resume_skip_params_first() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        let s = LaunchSpec {
            session_id: Some("sid".into()),
            skip_permissions: Some(true),
            startup_parameters: Some(strings(&["--model opus", "--mcp-config ./mine.json"])),
            ..spec("/w")
        };
        let (p, skipped) = with_surface(&ctx, &s, true, Some("hi there"), false, None).unwrap();
        assert_eq!(skipped, None);
        assert_eq!(p.program, "claude");
        assert_eq!(
            p.args,
            strings(&[
                "--dangerously-skip-permissions",
                "--session-id",
                "sid",
                "--settings",
                "/h/.xshell/daemon/claude-hooks.json",
                CLAUDE_MCP,
                "--model",
                "opus",
                "--mcp-config",
                "./mine.json",
                "--",
                "hi there",
            ])
        );
        // The surface sets no variable: the identity is the Terminal's own environment.
        assert_eq!(
            p.env,
            without_surface(&ctx, &s, true, Some("hi there"), false, None)
                .unwrap()
                .env
        );
        assert_builder(&p);
        // A resume (Relaunch, restore) gets the same server.
        let (p, _) = with_surface(&ctx, &s, true, None, true, None).unwrap();
        assert_eq!(
            p.args,
            strings(&[
                "--dangerously-skip-permissions",
                "--resume",
                "sid",
                "--settings",
                "/h/.xshell/daemon/claude-hooks.json",
                CLAUDE_MCP,
                "--model",
                "opus",
                "--mcp-config",
                "./mine.json",
            ])
        );
        // Without hooks (their file failed) the server is still there.
        let (p, _) = with_surface(&ctx, &spec("/w"), false, None, false, None).unwrap();
        assert_eq!(p.args, strings(&[CLAUDE_MCP]));
    }

    /// Codex: after `resume <id>` and the eight hook words come the six server words; a
    /// user's `-c mcp_servers.xshell.enabled=false` comes last and wins (the opt-out).
    #[cfg(unix)]
    #[test]
    fn mcp_codex_after_resume_positionals() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        let s = LaunchSpec {
            agent: Some("codex".into()),
            session_id: Some("019a-sid".into()),
            skip_permissions: Some(true),
            startup_parameters: Some(strings(&["-c mcp_servers.xshell.enabled=false"])),
            ..spec("/w")
        };
        let (p, skipped) = with_surface(&ctx, &s, true, None, false, None).unwrap();
        assert_eq!(skipped, None);
        let hook_words = codex_overrides();
        assert_eq!(hook_words.len(), 8);
        let mut want = strings(&[
            "resume",
            "--dangerously-bypass-approvals-and-sandbox",
            "019a-sid",
        ]);
        want.extend(hook_words);
        want.extend(codex_mcp());
        want.extend(strings(&["-c", "mcp_servers.xshell.enabled=false"]));
        assert_eq!(p.program, "codex");
        assert_eq!(p.args, want);
        // A new chat with a first message: the server words come before `--`.
        let s = LaunchSpec {
            agent: Some("codex".into()),
            ..spec("/w")
        };
        let (p, _) = with_surface(&ctx, &s, false, Some("go"), false, None).unwrap();
        let mut want = codex_mcp();
        want.extend(strings(&["--", "go "]));
        assert_eq!(p.args, want);
    }

    /// Agents without a verified per-launch MCP form, and raw shells, plan exactly as without.
    #[test]
    fn mcp_cursor_antigravity_opencode_pi_raw_unchanged() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        for agent in ["cursor", "antigravity", "opencode", "pi"] {
            let s = LaunchSpec {
                agent: Some(agent.into()),
                ..spec("/w")
            };
            let (p, skipped) = with_surface(&ctx, &s, true, None, false, None).unwrap();
            assert_eq!(skipped, None, "{agent}");
            assert_eq!(
                p,
                without_surface(&ctx, &s, true, None, false, None).unwrap(),
                "{agent}"
            );
        }
        let raw = LaunchSpec {
            shell_mode: Some("raw".into()),
            shell_command: Some("bash".into()),
            ..spec("/w")
        };
        let (p, skipped) = with_surface(&ctx, &raw, true, None, false, None).unwrap();
        assert_eq!(skipped, None);
        assert_eq!(
            p,
            without_surface(&ctx, &raw, true, None, false, None).unwrap()
        );
    }

    /// The Desktop's own launches (no surface) are what they were.
    #[test]
    fn mcp_none_matches_plan_command_first() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        let h = hooks();
        let th = TerminalHooks {
            hooks: &h,
            terminal: TID.parse().unwrap(),
            run: 3,
        };
        // Windows starts Pi only as an installed `.exe` or npm package, which the fixture has not.
        let agents: &[&str] = if cfg!(windows) {
            &["claude", "codex"]
        } else {
            &["claude", "codex", "pi"]
        };
        for &agent in agents {
            let s = LaunchSpec {
                agent: Some(agent.into()),
                ..spec("/w")
            };
            let (p, skipped) = plan_command_agent(&ctx, &s, Some(th), None, None).unwrap();
            assert_eq!(skipped, None);
            assert_eq!(p, plan_command_first(&ctx, &s, Some(th), None).unwrap());
            assert!(!p.args.iter().any(|a| a.contains("mcp")), "{agent}");
        }
    }

    /// POSIX shell wrappers quote the words; PowerShell and `cmd` would re-parse them, so
    /// there the server is left out and the reason given (D9).
    #[cfg(unix)]
    #[test]
    fn mcp_in_wrappers() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        let wrapped = |shell_id: &str, shell: &str, agent: &str| {
            with_surface(
                &ctx,
                &LaunchSpec {
                    agent: Some(agent.into()),
                    shell_id: Some(shell_id.into()),
                    shell_command: Some(shell.into()),
                    ..spec("/w")
                },
                false,
                None,
                false,
                None,
            )
            .unwrap()
        };
        let (p, skipped) = wrapped("bash", "bash", "claude");
        assert_eq!(skipped, None);
        assert_eq!(
            p.args,
            strings(&["-i", "-c", &format!("claude '{CLAUDE_MCP}'; exec bash -i"),])
        );
        let (p, _) = wrapped("fish", "fish", "codex");
        let quoted: Vec<String> = codex_mcp()
            .iter()
            .map(|w| format!("'{}'", w.replace('\\', "\\\\").replace('\'', "\\'")))
            .collect();
        assert_eq!(
            p.args[2],
            format!("codex {}; exec fish -i", quoted.join(" "))
        );
        for (id, sh) in [
            ("powershell", "powershell.exe"),
            ("pwsh", "pwsh"),
            ("cmd", "cmd.exe"),
        ] {
            let (p, skipped) = wrapped(id, sh, "claude");
            assert_eq!(skipped, Some(SurfaceSkipped::WindowsShell), "{id}");
            assert!(!p.args.iter().any(|a| a.contains("mcp")), "{id}: {p:?}");
        }
    }

    /// The usual Windows launch, through `cmd.exe` or PowerShell: Claude Code names its
    /// per-Terminal file (the plan carries it for the Daemon to write), Codex gets TOML
    /// literal strings; a resume is the same; an unsafe path skips as before.
    #[test]
    fn mcp_through_cmd_and_powershell() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        let file = r"C:\Users\Ann Lee\.xshell\daemon\mcp\6f1c1a8e-0000-4000-8000-000000000001.json";
        let sf = AgentSurface {
            exe: r"C:\Users\Ann Lee\.xshell\server\1.6.0+abc\xshelld.exe".into(),
            socket: r"\\.\pipe\xshelld-S-1-5-21-1".into(),
            mcp_config: Some(file.into()),
        };
        let h = hooks();
        let plan =
            |sf: &AgentSurface, shell_id: &str, shell: &str, agent: &str, sid: Option<&str>| {
                plan_command_inner(
                    &ctx,
                    &LaunchSpec {
                        agent: Some(agent.into()),
                        session_id: sid.map(str::to_string),
                        shell_id: Some(shell_id.into()),
                        shell_command: Some(shell.into()),
                        ..spec("C:\\w")
                    },
                    Some(TerminalHooks {
                        hooks: &h,
                        terminal: TID.parse().unwrap(),
                        run: 3,
                    }),
                    Some(sf),
                    None,
                    &|_, _| true,
                    None,
                )
                .unwrap()
            };
        let mcp_word = format!("--mcp-config={file}");
        let want_file = Some(McpConfigFile {
            path: file.into(),
            contents: sf.claude_config(),
        });
        // cmd.exe: the file's path as one word, the agent's end reported after it.
        let (p, skipped) = plan(&sf, "cmd", "cmd.exe", "claude", None);
        assert_eq!(skipped, None);
        assert_eq!(p.program, "cmd.exe");
        let mut want = strings(&[
            "/K",
            "call",
            "claude",
            "--settings",
            "/h/.xshell/daemon/claude-hooks.json",
        ]);
        want.push(mcp_word.clone());
        want.extend(strings(&[
            "&",
            "/opt/x shell/xshelld",
            "event",
            "-",
            "ended",
        ]));
        assert_eq!(p.args, want);
        assert_eq!(p.mcp_config, want_file);
        // PowerShell: the same word, single-quoted.
        let (p, skipped) = plan(&sf, "powershell", "powershell.exe", "claude", None);
        assert_eq!(skipped, None);
        assert_eq!(
            p.args,
            strings(&[
                "-NoLogo",
                "-NoExit",
                "-Command",
                &format!(
                    "& 'claude' '--settings' '/h/.xshell/daemon/claude-hooks.json' '{mcp_word}'; \
                     & '/opt/x shell/xshelld' 'event' '-' 'ended'"
                ),
            ])
        );
        assert_eq!(p.mcp_config, want_file);
        // A resume: the same server, after the resume words.
        let (p, _) = plan(&sf, "cmd", "cmd.exe", "claude", Some("sid-1"));
        assert_eq!(p.args[3..5], strings(&["--resume", "sid-1"]));
        assert!(p.args.contains(&mcp_word), "{p:?}");
        assert_eq!(p.mcp_config, want_file);
        // Codex through PowerShell: literal strings, each `'` doubled by PowerShell quoting.
        let (p, skipped) = plan(&sf, "powershell", "powershell.exe", "codex", None);
        assert_eq!(skipped, None);
        assert_eq!(p.mcp_config, None);
        let want = [
            "'-c'",
            r"'mcp_servers.xshell.command=''C:\Users\Ann Lee\.xshell\server\1.6.0+abc\xshelld.exe'''",
            "'-c'",
            r"'mcp_servers.xshell.args=[''mcp'',''--terminal-only'',''--socket'',''\\.\pipe\xshelld-S-1-5-21-1'']'",
            "'-c'",
            r"'mcp_servers.xshell.env_vars=[''XSHELL_TERMINAL_ID'',''XSHELL_TERMINAL_KEY'']'",
        ]
        .join(" ");
        assert!(p.args[3].contains(&want), "{}", p.args[3]);
        // Codex through cmd.exe: the six words as they are.
        let (p, _) = plan(&sf, "cmd", "cmd.exe", "codex", None);
        let codex_words = sf.shell_args_for("codex").unwrap().0;
        assert!(
            p.args.windows(6).any(|w| w == codex_words.as_slice()),
            "{p:?}"
        );
        // An unsafe path: no server, no file, the skip given.
        let bad = AgentSurface {
            mcp_config: Some(r"C:\Users\100%\x.json".into()),
            exe: r"C:\Users\a&b\xshelld.exe".into(),
            ..sf.clone()
        };
        for (id, sh) in [("cmd", "cmd.exe"), ("powershell", "powershell.exe")] {
            for agent in ["claude", "codex"] {
                let (p, skipped) = plan(&bad, id, sh, agent, None);
                assert_eq!(skipped, Some(SurfaceSkipped::WindowsShell), "{id} {agent}");
                assert_eq!(p.mcp_config, None);
                assert!(
                    !p.args.iter().any(|a| a.contains("mcp")),
                    "{id} {agent}: {p:?}"
                );
            }
        }
    }

    /// Windows with no shell chosen: `cmd.exe /C claude …` names the file too.
    #[cfg(windows)]
    #[test]
    fn mcp_through_cmd_c() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        let sf = AgentSurface {
            exe: r"C:\x\xshelld.exe".into(),
            socket: r"\\.\pipe\xshelld-u".into(),
            mcp_config: Some(r"C:\x\mcp\t.json".into()),
        };
        let (p, skipped) = plan_command_inner(
            &ctx,
            &spec("C:\\w"),
            None,
            Some(&sf),
            None,
            &|_, _| false,
            windows_resolver(),
        )
        .unwrap();
        assert_eq!(skipped, None);
        assert_eq!(p.program, "cmd.exe");
        assert_eq!(
            p.args,
            strings(&["/C", "claude", r"--mcp-config=C:\x\mcp\t.json"])
        );
        assert!(p.mcp_config.is_some());
    }

    /// Codex's hook words through `cmd.exe` and PowerShell: TOML literal strings, no double
    /// quote (PowerShell passed a native argument's `"` unescaped, and Codex refused
    /// `tui.notifications=[approval-requested,plan-mode-prompt]`). A POSIX wrapper and a
    /// direct launch keep the JSON form.
    #[test]
    fn codex_hook_words_through_cmd_and_powershell() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        let h = hooks();
        let plan = |shell_id: Option<&str>, shell: Option<&str>| {
            plan_command_inner(
                &ctx,
                &LaunchSpec {
                    agent: Some("codex".into()),
                    shell_id: shell_id.map(str::to_string),
                    shell_command: shell.map(str::to_string),
                    ..spec("C:\\w")
                },
                Some(TerminalHooks {
                    hooks: &h,
                    terminal: TID.parse().unwrap(),
                    run: 3,
                }),
                None,
                None,
                &|_, _| false,
                None,
            )
            .unwrap()
            .0
        };
        let p = plan(Some("powershell"), Some("powershell.exe"));
        assert_eq!(
            p.args,
            strings(&[
                "-NoLogo",
                "-NoExit",
                "-Command",
                "& 'codex' \
                 '-c' 'notify=[''/opt/x shell/xshelld'',''event'',''-'',''finished'']' \
                 '-c' 'tui.notifications=[''approval-requested'',''plan-mode-prompt'']' \
                 '-c' 'tui.notification_method=''osc9''' \
                 '-c' 'tui.notification_condition=''always'''; \
                 & '/opt/x shell/xshelld' 'event' '-' 'ended'",
            ])
        );
        let p = plan(Some("cmd"), Some("cmd.exe"));
        assert_eq!(p.program, "cmd.exe");
        assert_eq!(
            p.args,
            strings(&[
                "/K",
                "call",
                "codex",
                "-c",
                "notify=['/opt/x shell/xshelld','event','-','finished']",
                "-c",
                "tui.notifications=['approval-requested','plan-mode-prompt']",
                "-c",
                "tui.notification_method='osc9'",
                "-c",
                "tui.notification_condition='always'",
                "&",
                "/opt/x shell/xshelld",
                "event",
                "-",
                "ended",
            ])
        );
        assert!(p.args.iter().all(|a| !a.contains('"')), "{p:?}");
        // A POSIX wrapper (and a direct launch, Unix) keep the JSON words.
        let p = plan(Some("bash"), Some("bash"));
        let json: Vec<String> = h
            .codex_overrides()
            .iter()
            .map(|w| format!("'{}'", w.replace('\'', "'\\''")))
            .collect();
        assert_eq!(
            p.args[2],
            format!(
                "codex {}; '/opt/x shell/xshelld' event - ended; exec bash -i",
                json.join(" ")
            )
        );
        if cfg!(unix) {
            assert_eq!(plan(None, None).args, h.codex_overrides());
        }
        // An executable path a literal string cannot hold: the JSON words, as before.
        let mut odd = hooks();
        odd.exe = "C:\\it's\\xshelld.exe".into();
        assert_eq!(odd.codex_overrides_shell(), None);
    }

    /// A launch prefix may run the agent elsewhere: no server, the reason given.
    #[cfg(unix)]
    #[test]
    fn mcp_with_prefix() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        let s = LaunchSpec {
            launch_prefix: Some(strings(&["docker", "exec", "-it", "box"])),
            ..spec("/w")
        };
        let (p, skipped) = with_surface(&ctx, &s, false, None, false, None).unwrap();
        assert_eq!(skipped, Some(SurfaceSkipped::Prefix));
        assert_eq!(
            p,
            without_surface(&ctx, &s, false, None, false, None).unwrap()
        );
    }

    /// Windows: through `cmd.exe /C` (no direct executable) the server is left out; with the
    /// agent run directly it is in the argv, and counts against the command-line budget.
    #[test]
    fn mcp_windows_direct_and_budget() {
        let fx = Fixture::new();
        let ctx = fx.ctx();
        let s = spec("C:\\w");
        let (p, skipped) = with_surface(&ctx, &s, false, None, false, Some(&npm)).unwrap();
        assert_eq!(skipped, Some(SurfaceSkipped::WindowsShell));
        // (`cmd.exe /C` on Windows; the stub resolver plans the same words elsewhere.)
        assert_eq!(p.program, if cfg!(windows) { "cmd.exe" } else { "claude" });
        assert!(!p.args.iter().any(|a| a.contains("mcp")), "{p:?}");
        let (p, skipped) =
            with_surface(&ctx, &s, false, Some("hi there"), false, Some(&npm)).unwrap();
        assert_eq!(skipped, None);
        assert_eq!(p.program, NODE);
        assert_eq!(
            p.args,
            strings(&[&format!("{CLI}:claude"), CLAUDE_MCP, "--", "hi there"])
        );
        // The server's words count against the budget: a definition that does not fit
        // refuses the launch rather than dropping words.
        let h = hooks();
        let long = AgentSurface {
            exe: "C:\\xshell\\xshelld.exe".into(),
            socket: format!(
                "\\\\.\\pipe\\{}",
                "p".repeat(direct_exec::COMMAND_LINE_BUDGET)
            ),
            mcp_config: None,
        };
        let th = TerminalHooks {
            hooks: &h,
            terminal: TID.parse().unwrap(),
            run: 3,
        };
        assert!(without_surface(&ctx, &s, true, Some("hi there"), false, Some(&npm)).is_ok());
        assert_eq!(
            plan_command_inner(
                &ctx,
                &s,
                Some(th),
                Some(&long),
                Some("hi there"),
                &|_, _| false,
                Some(&npm)
            )
            .unwrap_err(),
            direct_exec::TOO_LONG
        );
    }
}
