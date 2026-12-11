#[cfg(unix)]
mod agent_events;
mod build_id;
mod desktop_update;
mod drag_out;
mod exit;
mod foreground;
mod hosts;
mod links;
mod local_migration;
mod local_pty;
mod log;
mod open_copies;
mod ring;
mod transfer;

use local_pty::LocalPtys;
use std::fs;
use std::sync::Arc;
use tauri::ipc::{Channel, Response};
use tauri::State;
use xshell_core::agents::AgentBinaryProbe;
use xshell_core::antigravity::AntigravityContext;
use xshell_core::claude::BranchInfo;
use xshell_core::codex::{CodexContext, CodexUsage};
use xshell_core::cursor::CursorContext;
use xshell_core::files::DirItem;
use xshell_core::git::{GitBranch, GitCommit, GitStatus};
use xshell_core::memories::ProjectMemories;
use xshell_core::opencode::OpencodeContext;
use xshell_core::pi::PiContext;
use xshell_core::sessions::{CodexProjectInfo, MessagePreview, ProjectInfo, SessionInfo};
use xshell_core::skills::ProjectSkills;
use xshell_core::stats::{ClaudeCostSummary, GlobalRateLimits, StatuslineProbe};
use xshell_core::transfer::{Begun, FileStat, OnClash, ReadChunk, Transferred, Written};
use xshell_core::{HostCtx, LaunchSpec};

pub struct AppState {
    ptys: Arc<LocalPtys>,
}

/// The command line the Desktop executable handles itself, before any window: `event …`, the
/// agent hook client of Local Host Terminals. `None`: start the app.
fn cli_args(args: &[std::ffi::OsString]) -> Option<&[std::ffi::OsString]> {
    (args.get(1)? == "event").then(|| &args[2..])
}

/// `xshell pair [--name N] [--relay URL]` (#118): the arguments the Local Host's Daemon is
/// run with, `pair` and everything after it unchanged. `None`: not this command.
fn pair_cli_args(args: &[std::ffi::OsString]) -> Option<Vec<std::ffi::OsString>> {
    (args.get(1)? == "pair").then(|| args[1..].to_vec())
}

/// Run `<the Local Host's Daemon> pair …` with this process's streams and return its exit
/// code. The Daemon binary is the one the running Desktop uses; the command itself starts
/// no window, takes no single-instance lock and never opens the Ring store: `xshelld pair`
/// asks the open xshell app (or says to open it). Its errors are command-line output, plain
/// on stderr, not lines of the Desktop log (`log`).
fn pair_main(daemon_args: Vec<std::ffi::OsString>) -> i32 {
    let bin = match hosts::local_daemon_bin_for_cli() {
        Ok(bin) => bin,
        Err(reason) => {
            eprintln!("xshell: cannot start pairing: {reason}");
            return 1;
        }
    };
    let mut cmd = std::process::Command::new(&bin);
    cmd.args(daemon_args);
    // Unix: become the Daemon command, so Ctrl-C and its exit code are its own.
    #[cfg(unix)]
    let error = std::os::unix::process::CommandExt::exec(&mut cmd);
    #[cfg(not(unix))]
    let error = {
        // Windows: this is a GUI program. The Daemon shares the caller's console when
        // there is one (its output and Ctrl+C); otherwise it runs without a window on the
        // inherited handles.
        #[cfg(windows)]
        xshell_core::parent_console::share_with_child(&mut cmd);
        match cmd.status() {
            Ok(status) => return status.code().unwrap_or(1),
            Err(error) => error,
        }
    };
    eprintln!("xshell: cannot run {}: {error}", bin.display());
    1
}

/// `xshell --version` (or `-V`).
fn is_version_cli(args: &[std::ffi::OsString]) -> bool {
    args.len() == 2 && (args[1] == "--version" || args[1] == "-V")
}

/// The `--version` line: `{"version":…,"build":…,"updateKey":…}`, in this key order. The
/// publish scripts read it from the AppImage's binary (version, release key id); `build` is
/// this binary's build identity (`null` when unknown), `updateKey` the key id of the key it
/// verifies updates with (`"invalid"` for an unusable key).
fn version_json() -> String {
    format!(
        r#"{{"version":{},"build":{},"updateKey":{}}}"#,
        serde_json::Value::from(env!("CARGO_PKG_VERSION")),
        serde_json::to_string(&*build_id::BUILD).expect("a BuildId serializes"),
        serde_json::Value::from(
            xshell_release::key_id(xshell_release::PUBLIC_KEY).unwrap_or_else(|_| "invalid".into())
        ),
    )
}

/// Handle `--version`, `pairing-access`, `pair` or the local agent hook (`event`) before
/// Tauri starts. Public Pairing-access descriptors and redacted outcomes use the helper's
/// inherited streams.
pub fn run_cli() -> Option<i32> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if is_version_cli(&args) {
        println!("{}", version_json());
        return Some(0);
    }
    if args.get(1).is_some_and(|arg| arg == "pairing-access") {
        return Some(xshell_pairing_access::cli_main(&args[2..]));
    }
    if let Some(daemon_args) = pair_cli_args(&args) {
        return Some(pair_main(daemon_args));
    }
    let rest = cli_args(&args)?;
    Some(xshell_core::agent_status::event_main(
        rest,
        &|k| std::env::var_os(k),
        None,
    ))
}

/// Payload of the `local:agent-status` event: a Local Host Tab's Agent Status (`None`: none),
/// numbered so the frontend keeps the latest when events arrive out of order.
#[cfg(unix)]
#[derive(serde::Serialize, Clone)]
struct LocalAgentStatus {
    id: String,
    status: Option<xshell_core::agent_status::AgentStatus>,
    seq: u64,
}

#[cfg(unix)]
struct AgentEventSocket(agent_events::EventSocket);

/// Agent Status for Local Host Tabs: publish changes to the frontend, then open the event
/// socket and enable the agents' hooks. Without a socket, agents launch as before.
#[cfg(unix)]
fn setup_agent_status(app: &tauri::App) {
    use tauri::{Emitter as _, Manager as _};
    let ptys = app.state::<AppState>().ptys.clone();
    let handle = app.handle().clone();
    ptys.set_observer(Arc::new(move |id, status, seq| {
        let _ = handle.emit(
            "local:agent-status",
            LocalAgentStatus {
                id: id.to_string(),
                status,
                seq,
            },
        );
    }));
    let home = dirs::home_dir();
    let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from);
    let socket = agent_events::socket_path(home.as_deref(), xdg.as_deref(), std::process::id());
    let (Ok(exe), Ok(data), Some(socket)) =
        (std::env::current_exe(), app.path().app_data_dir(), socket)
    else {
        return;
    };
    match agent_events::start(ptys, exe, &data.join("agent-hooks"), socket) {
        Ok(s) => {
            app.manage(AgentEventSocket(s));
        }
        Err(e) => crate::log!("WARN", "xshell: agents launch without status hooks: {e}"),
    }
}

#[tauri::command]
fn read_image_base64(path: String) -> Result<String, String> {
    let data = fs::read(&path).map_err(|e| format!("Failed to read image: {}", e))?;
    let ext = std::path::Path::new(&path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("png")
        .to_lowercase();
    let mime = match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        _ => "image/png",
    };
    use std::fmt::Write as FmtWrite;
    let mut base64 = String::new();
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut i = 0;
    while i < data.len() {
        let b0 = data[i] as u32;
        let b1 = if i + 1 < data.len() {
            data[i + 1] as u32
        } else {
            0
        };
        let b2 = if i + 2 < data.len() {
            data[i + 2] as u32
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        base64.push(alphabet[((triple >> 18) & 0x3F) as usize] as char);
        base64.push(alphabet[((triple >> 12) & 0x3F) as usize] as char);
        if i + 1 < data.len() {
            base64.push(alphabet[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            base64.push('=');
        }
        if i + 2 < data.len() {
            base64.push(alphabet[(triple & 0x3F) as usize] as char);
        } else {
            base64.push('=');
        }
        i += 3;
    }
    let _ = write!(base64, "");
    Ok(format!("data:{};base64,{}", mime, base64))
}

#[tauri::command]
fn reveal_in_explorer(path: String) -> Result<(), String> {
    use std::process::Command;
    // For file paths we want to open the containing folder (with the file selected on
    // platforms that support it). Without this, Windows' `explorer.exe <file>` would *open*
    // the file in its default app — e.g. launching VS Code for a .md — which is not what
    // "Reveal in Explorer" should do.
    let p = std::path::Path::new(&path);
    let is_file = p.is_file();
    let mut cmd;
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd = Command::new("explorer.exe");
        cmd.raw_arg(explorer_reveal_args(&path, is_file)?);
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    #[cfg(target_os = "macos")]
    {
        cmd = Command::new("open");
        if is_file {
            cmd.arg("-R");
        } // reveal in Finder
        cmd.arg(&path);
    }
    #[cfg(target_os = "linux")]
    {
        cmd = Command::new("xdg-open");
        let target = if is_file {
            p.parent()
                .map(|pp| pp.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.clone())
        } else {
            path.clone()
        };
        cmd.arg(target);
    }
    cmd.spawn()
        .map_err(|e| format!("Failed to open explorer: {}", e))?;
    Ok(())
}

/// Windows: the command line after `explorer.exe` for Reveal, passed as it is (`raw_arg`).
/// Explorer reads its command line itself: `/select,<path>` opens the parent folder and
/// selects the file only when the path stands quoted after the comma. `Command::arg` quoted
/// the whole `/select,…` argument once the path had a space, and Explorer then opened
/// Documents (Lesani/xshell#157). A folder opens itself; its trailing separators go, so no
/// `\"` ends the quoted path, except for a drive root, which has no space to quote.
/// The line is passed raw, so only an absolute path (a drive or UNC path) without `"` or a
/// control character is accepted (a Windows path has neither): it can neither end the quotes
/// nor read as an Explorer option.
#[cfg(any(windows, test))]
fn explorer_reveal_args(path: &str, is_file: bool) -> Result<String, String> {
    let path = path.replace('/', "\\");
    let b = path.as_bytes();
    let absolute = (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\')
        || path.starts_with("\\\\");
    if !absolute || path.chars().any(|c| c == '"' || c.is_control()) {
        return Err(format!(
            "cannot reveal {path:?}: not an absolute Windows path"
        ));
    }
    if is_file {
        return Ok(format!("/select,\"{path}\""));
    }
    let trimmed = path.trim_end_matches('\\');
    if trimmed.ends_with(':') {
        return Ok(path);
    }
    Ok(format!("\"{trimmed}\""))
}

/// What Settings → About shows: this Desktop's version and build (Lesani/xshell#49).
#[derive(serde::Serialize)]
struct AppBuild {
    version: &'static str,
    build: Option<xshell_protocol::build::BuildId>,
    /// Where this build's releases are published (the manual update line names it).
    #[serde(rename = "releasePage")]
    release_page: String,
}

#[tauri::command]
fn app_build() -> AppBuild {
    AppBuild {
        version: env!("CARGO_PKG_VERSION"),
        build: build_id::BUILD.clone(),
        release_page: format!(
            "https://github.com/{}/releases",
            hosts::binaries::release_repo()
        ),
    }
}

/// Open a link a person clicked (http/https only, see `links`).
#[tauri::command]
fn open_url(url: String) -> Result<(), String> {
    links::open_external(&url)
}

/// A Tab's output and exit channels.
struct ChannelSink {
    data: Channel<Response>,
    exit: Channel<i32>,
}

impl local_pty::Sink for ChannelSink {
    fn data(&self, bytes: Vec<u8>) -> bool {
        self.data.send(Response::new(bytes)).is_ok()
    }
    fn exit(&self, code: i32) {
        let _ = self.exit.send(code);
    }
}

/// A4 (ADR-0017, W2): every local Terminal runs in the Daemon, on Windows too (in-process
/// Terminals are invisible to the Ring); the in-process PTY commands refuse unless the test
/// override `XSHELL_LOCAL_DAEMON=0` is set.
fn in_process_allowed(env: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Result<(), String> {
    if env("XSHELL_LOCAL_DAEMON").as_deref() != Some("0".as_ref()) {
        return Err(
            "in-process: local terminals run in this computer's Daemon (host \"local\")".into(),
        );
    }
    Ok(())
}

/// Run an in-process PTY command when [`in_process_allowed`].
fn local_pty_command<T>(
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    f: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    in_process_allowed(env)?;
    f()
}

fn process_env(k: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(k)
}

// The argument list is the frontend IPC contract (`invoke('spawn_terminal', {...})`).
#[allow(clippy::too_many_arguments)]
#[tauri::command]
fn spawn_terminal(
    state: State<'_, AppState>,
    id: String,
    session_id: Option<String>,
    cwd: String,
    cols: u16,
    rows: u16,
    shell_mode: Option<String>,
    shell_command: Option<String>,
    shell_id: Option<String>,
    agent: Option<String>,
    fullscreen_rendering: Option<bool>,
    force_sync_output: Option<bool>,
    skip_permissions: Option<bool>,
    on_data: Channel<Response>,
    on_exit: Channel<i32>,
) -> Result<(), String> {
    let spec = LaunchSpec {
        agent,
        session_id,
        cwd,
        shell_mode,
        shell_command,
        shell_id,
        fullscreen_rendering,
        force_sync_output,
        skip_permissions,
        // Launch prefixes are per Remote Host; local Terminals run the agent directly.
        launch_prefix: None,
        // The in-process PTY is a test override only (F9): no Startup Parameters.
        startup_parameters: None,
        exec_from_path: None,
    };
    let sink = Arc::new(ChannelSink {
        data: on_data,
        exit: on_exit,
    });
    local_pty_command(&process_env, || {
        state.ptys.spawn(id, spec, cols, rows, sink)
    })
}

#[tauri::command]
fn write_terminal(state: State<'_, AppState>, id: String, data: String) -> Result<(), String> {
    local_pty_command(&process_env, || state.ptys.write(&id, data.as_bytes()))
}

#[tauri::command]
fn resize_terminal(
    state: State<'_, AppState>,
    id: String,
    cols: u16,
    rows: u16,
) -> Result<(), String> {
    local_pty_command(&process_env, || state.ptys.resize(&id, cols, rows))
}

#[tauri::command]
fn close_terminal(state: State<'_, AppState>, id: String) -> Result<(), String> {
    local_pty_command(&process_env, || {
        state.ptys.close(&id);
        Ok(())
    })
}

/// Restart a Terminal with `skipPermissions` changed, resuming `session_id` (the Tab's
/// current session). Answers whether it restarted (`false`: the value already applied).
#[tauri::command]
async fn relaunch_terminal(
    state: State<'_, AppState>,
    id: String,
    skip_permissions: bool,
    session_id: Option<String>,
    agent: Option<String>,
) -> Result<bool, String> {
    in_process_allowed(&process_env)?;
    let ptys = state.ptys.clone();
    // Ending the old process waits for it; keep that off the runtime workers.
    tauri::async_runtime::spawn_blocking(move || {
        ptys.relaunch(&id, skip_permissions, session_id, agent)
    })
    .await
    .map_err(|e| e.to_string())?
}

// ── Host commands ──────────────────────────────────────────────────────
// Thin wrappers over `xshell_core`. Parameter names are the frontend IPC contract (Tauri maps
// them to camelCase keys). The `async` ones stay `async` so Tauri runs them off the main
// thread; core itself is fully synchronous.

// Commands that only make sense on the machine running the window, so a remote host never
// serves them: project icons are local files, some open local apps, the local migration
// commands guard this machine's settings file, the transfer pumps write local paths, and the
// open-copies and drag commands manage this machine's copies of opened and dragged files and
// its native drags. The tests below check
// that these two lists plus `xshell_core::METHODS` cover every registered command.
#[cfg(test)]
const DESKTOP_ONLY_COMMANDS: &[&str] = &[
    "app_build",
    "window_foreground",
    "desktop_update_state",
    "desktop_update_check",
    "desktop_update_install",
    "desktop_update_dismiss",
    "open_url",
    "reveal_in_explorer",
    "read_image_base64",
    "list_ssh_hosts",
    "local_migration_lock",
    "local_migration_unlock",
    "local_migration_journal_read",
    "local_migration_journal_write",
    "local_migration_journal_clear",
    "local_migration_guard",
    "local_migration_sync_settings",
    "ring_status",
    "ring_remove_member",
    "ring_pair_phone_start",
    "ring_pair_phone_cancel",
    "ring_create_computer",
    "ring_join_start",
    "ring_join_cancel",
    "ring_join_overview",
    "ring_approve_device_code",
    "ring_add_ssh_host",
    "ring_ssh_host_keep_running",
    "transfer_download",
    "transfer_upload_path",
    "transfer_cancel",
    "transfer_reserve_dir",
    "open_local_path",
    "open_copy_path",
    "open_copy_stat",
    "open_copy_meta",
    "open_copy_snapshot",
    "open_copy_install",
    "open_copy_release",
    "open_copies_pending",
    "drag_copy_path",
    "drag_copy_release",
    "drag_out_start",
];
// The Remote Host connection commands (`hosts::commands`).
#[cfg(test)]
const HOST_LINK_COMMANDS: &[&str] = &[
    "hosts_configure",
    "hosts_status",
    "hosts_available",
    "hosts_kick",
    "host_call",
    "host_term_open",
    "host_term_attach",
    "host_term_detach",
    "host_term_input",
    "host_term_resize",
    "host_term_attended",
    "host_term_close",
    "host_term_update",
    "host_term_relaunch",
    "host_term_rights",
    "host_link_across",
    "host_control_across",
    "host_control_report",
    "cross_host_pending",
    "host_upgrade",
    "host_install_command",
    "hosts_release_channel",
    "hosts_set_release_channel",
    "host_test",
    "local_host_info",
    "local_daemon_set_persistent",
    "local_daemon_retry",
    "local_quit_prompt_ready",
    "local_quit_check",
    "local_quit_resolve",
    "local_quit_bypass",
    "local_keep_sessions_get",
    "local_keep_sessions_set",
];
// The PTY commands; a remote host serves terminals through its own protocol.
#[cfg(test)]
const TERMINAL_COMMANDS: &[&str] = &[
    "spawn_terminal",
    "write_terminal",
    "resize_terminal",
    "close_terminal",
    "relaunch_terminal",
];

// Built per call, as each command used to call `dirs::home_dir()` per call.
fn ctx() -> HostCtx {
    HostCtx::from_env()
}

#[tauri::command]
fn list_claude_projects() -> Vec<ProjectInfo> {
    xshell_core::claude::list_claude_projects(&ctx())
}

#[tauri::command]
fn get_sessions(encoded_name: String, project_path: Option<String>) -> Vec<SessionInfo> {
    xshell_core::sessions::get_sessions_for_project(&ctx(), encoded_name, project_path.as_deref())
}

#[tauri::command]
fn get_all_recent_sessions(limit: usize) -> Vec<SessionInfo> {
    xshell_core::sessions::get_all_recent_sessions(&ctx(), limit)
}

#[tauri::command]
fn get_session_messages(
    encoded_name: String,
    session_id: String,
    limit: usize,
) -> Vec<MessagePreview> {
    xshell_core::claude::get_session_messages(&ctx(), encoded_name, session_id, limit)
}

#[tauri::command]
fn save_dropped_file(bytes_base64: String, name: String) -> Result<String, String> {
    xshell_core::files::save_dropped_file(&ctx(), bytes_base64, name)
}

#[tauri::command]
fn read_text_file(path: String) -> Result<String, String> {
    xshell_core::files::read_text_file(path)
}

#[tauri::command]
async fn list_dir(path: String) -> Result<Vec<DirItem>, String> {
    xshell_core::files::list_dir(path)
}

#[tauri::command]
async fn search_dir(root: String, query: String, limit: Option<usize>) -> Vec<DirItem> {
    xshell_core::files::search_dir(root, query, limit)
}

#[tauri::command]
fn get_username() -> String {
    xshell_core::files::get_username()
}

#[tauri::command]
fn get_home_dir() -> String {
    xshell_core::files::get_home_dir(&ctx())
}

#[tauri::command]
fn get_project_skills(project_path: String) -> ProjectSkills {
    xshell_core::skills::get_project_skills(&ctx(), project_path)
}

#[tauri::command]
fn get_project_memories(project_path: String) -> ProjectMemories {
    xshell_core::memories::get_project_memories(&ctx(), project_path)
}

#[tauri::command]
async fn get_git_status(cwd: String) -> GitStatus {
    xshell_core::git::get_git_status(cwd)
}

#[tauri::command]
async fn get_git_log(cwd: String, limit: Option<u32>) -> Vec<GitCommit> {
    xshell_core::git::get_git_log(cwd, limit)
}

#[tauri::command]
async fn git_diff(cwd: String, path: String, mode: String) -> Result<String, String> {
    xshell_core::git::git_diff(cwd, path, mode)
}

#[tauri::command]
fn git_stage(cwd: String, paths: Vec<String>) -> Result<(), String> {
    xshell_core::git::git_stage(cwd, paths)
}

#[tauri::command]
fn git_unstage(cwd: String, paths: Vec<String>) -> Result<(), String> {
    xshell_core::git::git_unstage(cwd, paths)
}

#[tauri::command]
async fn git_discard(cwd: String, path: String, mode: String) -> Result<(), String> {
    xshell_core::git::git_discard(cwd, path, mode)
}

#[tauri::command]
fn list_git_branches(cwd: String) -> Vec<GitBranch> {
    xshell_core::git::list_git_branches(cwd)
}

#[tauri::command]
fn git_checkout(cwd: String, branch: String) -> Result<(), String> {
    xshell_core::git::git_checkout(cwd, branch)
}

#[tauri::command]
fn list_project_session_ids(cwd: String) -> Vec<String> {
    xshell_core::claude::list_project_session_ids(&ctx(), cwd)
}

#[tauri::command]
fn detect_session_branch(
    cwd: String,
    current_session_id: String,
    known_session_ids: Vec<String>,
) -> Option<BranchInfo> {
    xshell_core::claude::detect_session_branch(&ctx(), cwd, current_session_id, known_session_ids)
}

#[tauri::command]
fn probe_statusline_setup() -> StatuslineProbe {
    xshell_core::stats::probe_statusline_setup(&ctx())
}

#[tauri::command]
fn get_global_rate_limits() -> GlobalRateLimits {
    xshell_core::stats::get_global_rate_limits(&ctx())
}

#[tauri::command]
async fn detect_agent_binary(binary: String) -> Result<AgentBinaryProbe, String> {
    xshell_core::agents::detect_agent_binary(binary)
}

/// One Project's past Claude Code and Codex sessions, newest first and paged; served to a
/// Mobile by the Daemon (`project.sessions`). On its own thread: it reads session files.
#[tauri::command]
async fn get_project_sessions(
    cwd: String,
    limit: Option<u32>,
    before: Option<xshell_protocol::msg::PastSessionsCursor>,
) -> xshell_protocol::msg::PastSessionsPage {
    xshell_core::sessions::project_sessions(&ctx(), &cwd, limit, before.as_ref())
}

#[tauri::command]
fn list_codex_projects() -> Vec<CodexProjectInfo> {
    xshell_core::codex::list_codex_projects(&ctx())
}

#[tauri::command]
fn list_cursor_projects() -> Vec<CodexProjectInfo> {
    xshell_core::cursor::list_cursor_projects(&ctx())
}

#[tauri::command]
fn list_opencode_projects() -> Vec<CodexProjectInfo> {
    xshell_core::opencode::list_opencode_projects(&ctx())
}

#[tauri::command]
fn list_pi_projects() -> Vec<CodexProjectInfo> {
    xshell_core::pi::list_pi_projects(&ctx())
}

#[tauri::command]
fn get_pi_context(project_path: String) -> PiContext {
    xshell_core::pi::get_pi_context(&ctx(), project_path)
}

#[tauri::command]
fn list_antigravity_projects() -> Vec<CodexProjectInfo> {
    xshell_core::antigravity::list_antigravity_projects(&ctx())
}

#[tauri::command]
fn get_codex_context(project_path: String) -> CodexContext {
    xshell_core::codex::get_codex_context(&ctx(), project_path)
}

#[tauri::command]
fn get_cursor_context(project_path: String) -> CursorContext {
    xshell_core::cursor::get_cursor_context(&ctx(), project_path)
}

#[tauri::command]
fn get_opencode_context(project_path: String) -> OpencodeContext {
    xshell_core::opencode::get_opencode_context(&ctx(), project_path)
}

#[tauri::command]
fn get_antigravity_context(project_path: String) -> AntigravityContext {
    xshell_core::antigravity::get_antigravity_context(&ctx(), project_path)
}

#[tauri::command]
fn get_claude_cost_summary() -> ClaudeCostSummary {
    xshell_core::stats::get_claude_cost_summary(&ctx())
}

#[tauri::command]
fn get_codex_usage() -> CodexUsage {
    xshell_core::codex::get_codex_usage(&ctx())
}

// File transfers (`xshell_core::transfer`). Core is synchronous and a hash or read can take
// long: each runs on a blocking thread, off the main thread and the runtime's workers.

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn file_stat(path: String, version: Option<bool>) -> Result<FileStat, String> {
    blocking(move || xshell_core::transfer::file_stat(&path, version.unwrap_or(false))).await
}

#[tauri::command]
async fn file_read(path: String, offset: u64, len: u64) -> Result<ReadChunk, String> {
    blocking(move || xshell_core::transfer::file_read(&path, offset, len)).await
}

#[tauri::command]
async fn make_dir(path: String) -> Result<(), String> {
    blocking(move || xshell_core::transfer::make_dir(&path)).await
}

#[tauri::command]
async fn upload_begin(
    dir: String,
    name: String,
    size: u64,
    on_clash: OnClash,
) -> Result<Begun, String> {
    blocking(move || xshell_core::transfer::upload_begin(&dir, &name, size, on_clash)).await
}

#[tauri::command]
async fn upload_chunk(
    upload_id: String,
    offset: u64,
    bytes_base64: String,
) -> Result<Written, String> {
    blocking(move || xshell_core::transfer::upload_chunk(&upload_id, offset, &bytes_base64)).await
}

#[tauri::command]
async fn upload_commit(
    upload_id: String,
    if_version: Option<String>,
    on_clash: Option<OnClash>,
) -> Result<Transferred, String> {
    blocking(move || xshell_core::transfer::upload_commit(&upload_id, if_version, on_clash)).await
}

#[tauri::command]
async fn upload_abort(upload_id: String) -> Result<(), String> {
    blocking(move || {
        xshell_core::transfer::upload_abort(&upload_id);
        Ok(())
    })
    .await
}

/// Makes aws-lc-rs (X25519MLKEM768 first, X25519 still offered) the process-wide rustls
/// provider that reqwest uses (the release server, Daemon downloads, the updater). Fails only
/// if a provider is already installed, which is then this one: nothing else installs one.
pub(crate) fn install_tls_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }
}

#[cfg(test)]
mod tls_provider_tests {
    /// Without a process provider, reqwest (`rustls-no-provider`) panics when it builds its
    /// first client: the install must leave aws-lc-rs with the hybrid group first.
    #[test]
    fn install_leaves_aws_lc_rs_with_the_hybrid_group_first() {
        super::install_tls_provider();
        let p = rustls::crypto::CryptoProvider::get_default().expect("a process provider");
        assert_eq!(p.kx_groups[0].name(), rustls::NamedGroup::X25519MLKEM768);
        assert!(p
            .kx_groups
            .iter()
            .any(|g| g.name() == rustls::NamedGroup::X25519));
        reqwest::Client::builder()
            .build()
            .expect("a reqwest client with the installed provider");
    }
}

/// A touch event as the pinch filter sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
enum TouchPhase {
    Begin,
    Update,
    End,
}

/// A touch contact: the GDK device and the sequence on it (two seats may reuse an id).
type TouchContact = (usize, usize);

/// No touch event for this long and a new touch starts from a clean state: an end that went
/// elsewhere (a grab, a removed device) never blocks one-finger input for longer.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const TOUCH_STALE: std::time::Duration = std::time::Duration::from_secs(3);

/// Keeps a touchscreen pinch from WebKitGTK's zoom gesture (#139). A touch sequence that
/// begins while another one of the same device is down is a second finger: all its events
/// are dropped. The gesture then never has two points, while taps, drags and one-finger
/// scrolling pass. `reset` forgets everything (grab broken, unmap, focus out).
#[derive(Default)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct TouchPinchFilter {
    down: std::collections::HashSet<TouchContact>,
    dropped: std::collections::HashSet<TouchContact>,
    last: Option<std::time::Instant>,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl TouchPinchFilter {
    /// Whether this event of touch contact `c` must be dropped.
    fn drop_event(&mut self, phase: TouchPhase, c: TouchContact, now: std::time::Instant) -> bool {
        let stale = self
            .last
            .is_none_or(|t| now.saturating_duration_since(t) >= TOUCH_STALE);
        self.last = Some(now);
        match phase {
            TouchPhase::Begin => {
                if stale {
                    self.reset();
                    self.last = Some(now);
                }
                let second = self.down.iter().any(|&(device, _)| device == c.0);
                self.down.insert(c);
                if second {
                    self.dropped.insert(c);
                }
                second
            }
            TouchPhase::Update => self.dropped.contains(&c),
            TouchPhase::End => {
                self.down.remove(&c);
                self.dropped.remove(&c)
            }
        }
    }

    fn reset(&mut self) {
        self.down.clear();
        self.dropped.clear();
        self.last = None;
    }
}

/// The page never zooms; only a Tab's font size does (#139, Z1). The config already keeps
/// `zoomHotkeysEnabled` off: on Windows wry then sets WebView2's `IsZoomControlEnabled` and
/// `IsPinchZoomEnabled` to false, and on Linux and macOS tauri injects no zoom-key script.
/// What is left is the pinch, which each webview handles natively:
/// - Linux: WebKitGTK has no setting for it, and CSS `touch-action` does not stop it. Its
///   `GtkGestureZoom` on the webview (GTK 3, bubble phase) magnifies the page on
///   `GDK_TOUCHPAD_PINCH` and on two touchscreen sequences. The webview's `event` signal
///   runs before bubble-phase gestures; its handler drops every touchpad pinch and every
///   second touch finger, so the gesture never sees a pinch.
/// - macOS: WKWebView magnifies when `allowsMagnification` is set. Its default is off; it is
///   set off here so that nothing else can turn it on unnoticed.
fn disable_page_zoom(window: &tauri::WebviewWindow) -> tauri::Result<()> {
    #[cfg(target_os = "linux")]
    window.with_webview(|webview| {
        use gtk::gdk::EventType;
        use gtk::glib::translate::ToGlibPtr as _;
        use gtk::prelude::WidgetExt as _;
        let filter = std::rc::Rc::new(std::cell::RefCell::new(TouchPinchFilter::default()));
        let view = webview.inner();
        let f = filter.clone();
        view.connect_event(move |_, event| {
            let phase = match event.event_type() {
                EventType::TouchpadPinch => return gtk::glib::Propagation::Stop,
                // A grab ended: touch ends may have gone elsewhere.
                EventType::GrabBroken => {
                    f.borrow_mut().reset();
                    return gtk::glib::Propagation::Proceed;
                }
                EventType::TouchBegin => TouchPhase::Begin,
                EventType::TouchUpdate => TouchPhase::Update,
                EventType::TouchEnd | EventType::TouchCancel => TouchPhase::End,
                _ => return gtk::glib::Propagation::Proceed,
            };
            // GDK and GTK's gestures tell contacts apart by device and sequence pointer.
            let device = event.device().map_or(0, |d| {
                let raw: *mut gtk::gdk::ffi::GdkDevice = d.to_glib_none().0;
                raw as usize
            });
            let seq = event.event_sequence().map_or(0, |s| {
                let raw: *mut gtk::gdk::ffi::GdkEventSequence = s.to_glib_none().0;
                raw as usize
            });
            let now = std::time::Instant::now();
            if f.borrow_mut().drop_event(phase, (device, seq), now) {
                gtk::glib::Propagation::Stop
            } else {
                gtk::glib::Propagation::Proceed
            }
        });
        let f = filter.clone();
        view.connect_unmap(move |_| f.borrow_mut().reset());
        let f = filter;
        view.connect_focus_out_event(move |_, _| {
            f.borrow_mut().reset();
            gtk::glib::Propagation::Proceed
        });
    })?;
    #[cfg(target_os = "macos")]
    window.with_webview(|webview| {
        let view = webview.inner().cast::<objc2::runtime::AnyObject>();
        if !view.is_null() {
            // SAFETY: `inner()` is the live WKWebView of this window; the call runs on the
            // main thread, where `with_webview` runs its closure.
            unsafe {
                let _: () = objc2::msg_send![&*view, setAllowsMagnification: false];
            }
        }
    })?;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = window;
    Ok(())
}

#[cfg(test)]
mod touch_pinch_filter_tests {
    use super::{TouchPhase::*, TouchPinchFilter, TOUCH_STALE};
    use std::time::{Duration, Instant};

    const A: usize = 1; // device A
    const B: usize = 2; // device B

    #[test]
    fn one_finger_passes() {
        let (mut f, t) = (TouchPinchFilter::default(), Instant::now());
        assert!(!f.drop_event(Begin, (A, 1), t));
        assert!(!f.drop_event(Update, (A, 1), t));
        assert!(!f.drop_event(End, (A, 1), t));
        assert!(!f.drop_event(Begin, (A, 2), t));
        assert!(!f.drop_event(End, (A, 2), t));
    }

    #[test]
    fn a_second_finger_is_dropped_until_it_lifts() {
        let (mut f, t) = (TouchPinchFilter::default(), Instant::now());
        assert!(!f.drop_event(Begin, (A, 1), t));
        assert!(f.drop_event(Begin, (A, 2), t));
        assert!(!f.drop_event(Update, (A, 1), t));
        assert!(f.drop_event(Update, (A, 2), t));
        assert!(f.drop_event(End, (A, 2), t));
        assert!(!f.drop_event(Update, (A, 1), t));
        assert!(!f.drop_event(End, (A, 1), t));
    }

    #[test]
    fn the_second_finger_stays_dropped_after_the_first_lifts() {
        let (mut f, t) = (TouchPinchFilter::default(), Instant::now());
        f.drop_event(Begin, (A, 1), t);
        assert!(f.drop_event(Begin, (A, 2), t));
        assert!(!f.drop_event(End, (A, 1), t));
        assert!(f.drop_event(Update, (A, 2), t));
        assert!(f.drop_event(End, (A, 2), t));
        assert!(!f.drop_event(Begin, (A, 3), t));
    }

    #[test]
    fn devices_are_apart_even_with_the_same_sequence_id() {
        let (mut f, t) = (TouchPinchFilter::default(), Instant::now());
        assert!(!f.drop_event(Begin, (A, 1), t));
        // Device B's first finger, same id: a first finger of its own.
        assert!(!f.drop_event(Begin, (B, 1), t));
        assert!(f.drop_event(Begin, (B, 2), t));
        // B's contacts ending does not erase A's live one: A's next finger is still second.
        assert!(!f.drop_event(End, (B, 1), t));
        assert!(f.drop_event(End, (B, 2), t));
        assert!(f.drop_event(Begin, (A, 2), t));
    }

    #[test]
    fn a_lost_end_is_forgotten_after_a_quiet_spell() {
        let (mut f, t) = (TouchPinchFilter::default(), Instant::now());
        f.drop_event(Begin, (A, 1), t);
        f.drop_event(Begin, (A, 2), t);
        f.drop_event(End, (A, 1), t);
        // (A, 2)'s end went elsewhere. Soon after, a new finger still counts as second ...
        assert!(f.drop_event(Begin, (A, 3), t + Duration::from_millis(500)));
        f.drop_event(End, (A, 3), t + Duration::from_millis(600));
        // ... but after a quiet spell one-finger input passes again.
        let later = t + Duration::from_millis(600) + TOUCH_STALE;
        assert!(!f.drop_event(Begin, (A, 4), later));
        assert!(!f.drop_event(Update, (A, 4), later));
    }

    #[test]
    fn reset_forgets_everything() {
        let (mut f, t) = (TouchPinchFilter::default(), Instant::now());
        f.drop_event(Begin, (A, 1), t);
        f.drop_event(Begin, (A, 2), t);
        f.reset();
        assert!(!f.drop_event(Begin, (A, 3), t));
        assert!(!f.drop_event(Update, (A, 2), t));
    }

    #[test]
    fn unknown_contacts_pass() {
        let (mut f, t) = (TouchPinchFilter::default(), Instant::now());
        assert!(!f.drop_event(Update, (A, 9), t));
        assert!(!f.drop_event(End, (A, 9), t));
    }
}

pub fn run() {
    log::init();
    install_tls_provider();
    xshell_core::files::cleanup_old_dropped_files(&ctx());
    let mut context = tauri::generate_context!();
    // The local release-server stub of tests and end-to-end runs is plain http.
    let (get_base, https_only) = hosts::latest::get_base(&|k| std::env::var_os(k));
    desktop_update::plugin::allow_loopback_http(context.config_mut(), (&get_base, https_only));
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(
            tauri_plugin_store::Builder::new()
                .default_serialize_fn(local_migration::serialize_settings)
                .build(),
        )
        .plugin(
            tauri_plugin_updater::Builder::new()
                .pubkey(xshell_release::PUBLIC_KEY)
                .build(),
        );
    builder
        .manage(local_migration::MigrationLock::default())
        .manage(transfer::Transfers::default())
        .manage(AppState {
            ptys: Arc::new(LocalPtys::new(Arc::new(|spec, hooks| {
                xshell_core::plan_command_with(&ctx(), spec, hooks)
            }))),
        })
        .setup(|app| {
            use tauri::Manager as _;
            app.manage(hosts::Hosts::new(app.handle()));
            hosts::cross::setup(app.handle());
            // The quit prompt's presence lives in a machine-local runtime dir (A6).
            #[cfg(unix)]
            let presence = hosts::presence::Presence::register(&hosts::presence::default_dir())
                .map_err(|e| crate::log!("WARN", "xshell: quit prompt presence unavailable: {e}"))
                .ok();
            // Windows: no election; closing confirms by Daemon ownership instead (W4).
            #[cfg(not(unix))]
            let presence = None;
            app.manage(hosts::quit::QuitState::new(presence));
            desktop_update::setup(app);
            ring::setup(app.handle());
            open_copies::sweep_in_background(app.handle());
            #[cfg(unix)]
            setup_agent_status(app);
            // The main window is built here, after the state its page calls into, rather than
            // from tauri.conf.json (`create: false`): the config cannot enable clipboard
            // access. Without it WebKitGTK rejects `navigator.clipboard` reads, so Ctrl+V and
            // right-click paste did nothing on Linux. macOS ignores the flag.
            let main = app
                .config()
                .app
                .windows
                .first()
                .ok_or("tauri.conf.json defines no window")?
                .clone();
            let window = tauri::WebviewWindowBuilder::from_config(app.handle(), &main)?
                .enable_clipboard_access()
                .build()?;
            disable_page_zoom(&window)?;
            #[cfg(windows)]
            watch_session_end(app.handle());
            Ok(())
        })
        // A GUI Device Code dies when its window loses focus (#87, BINDING AMENDMENT 3:
        // each xshell window is its own process).
        .on_window_event(|window, event| match event {
            tauri::WindowEvent::Focused(false) => {
                use tauri::Manager as _;
                ring::join::window_blurred(window.app_handle());
            }
            // Closing the last window with local Terminals running asks (ADR-0017).
            tauri::WindowEvent::CloseRequested { api, .. } => {
                hosts::quit::close_requested(window, api);
            }
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            app_build,
            foreground::window_foreground,
            desktop_update::desktop_update_state,
            desktop_update::desktop_update_check,
            desktop_update::desktop_update_install,
            desktop_update::desktop_update_dismiss,
            list_claude_projects,
            get_sessions,
            get_all_recent_sessions,
            get_session_messages,
            read_image_base64,
            save_dropped_file,
            read_text_file,
            reveal_in_explorer,
            list_dir,
            search_dir,
            open_url,
            get_username,
            get_home_dir,
            get_project_skills,
            get_project_memories,
            get_git_status,
            get_git_log,
            git_diff,
            git_stage,
            git_unstage,
            git_discard,
            list_git_branches,
            git_checkout,
            list_project_session_ids,
            detect_session_branch,
            probe_statusline_setup,
            get_global_rate_limits,
            detect_agent_binary,
            list_codex_projects,
            list_cursor_projects,
            list_opencode_projects,
            list_antigravity_projects,
            list_pi_projects,
            get_pi_context,
            get_codex_context,
            get_cursor_context,
            get_opencode_context,
            get_antigravity_context,
            get_claude_cost_summary,
            get_codex_usage,
            get_project_sessions,
            file_stat,
            file_read,
            make_dir,
            upload_begin,
            upload_chunk,
            upload_commit,
            upload_abort,
            transfer::transfer_download,
            transfer::transfer_upload_path,
            transfer::transfer_cancel,
            transfer::transfer_reserve_dir,
            open_copies::open_local_path,
            open_copies::open_copy_path,
            open_copies::open_copy_stat,
            open_copies::open_copy_meta,
            open_copies::open_copy_snapshot,
            open_copies::open_copy_install,
            open_copies::open_copy_release,
            open_copies::open_copies_pending,
            open_copies::drag_copy_path,
            open_copies::drag_copy_release,
            drag_out::drag_out_start,
            spawn_terminal,
            write_terminal,
            resize_terminal,
            close_terminal,
            relaunch_terminal,
            hosts::commands::hosts_configure,
            hosts::commands::hosts_status,
            hosts::available::hosts_available,
            hosts::commands::hosts_kick,
            hosts::commands::host_call,
            hosts::commands::host_term_open,
            hosts::commands::host_term_attach,
            hosts::commands::host_term_detach,
            hosts::commands::host_term_input,
            hosts::commands::host_term_resize,
            hosts::commands::host_term_attended,
            hosts::commands::host_term_close,
            hosts::commands::host_term_update,
            hosts::commands::host_term_relaunch,
            hosts::commands::host_term_rights,
            hosts::cross::host_link_across,
            hosts::cross::host_control_across,
            hosts::cross::host_control_report,
            hosts::cross::cross_host_pending,
            hosts::commands::host_upgrade,
            hosts::commands::host_install_command,
            hosts::commands::hosts_release_channel,
            hosts::commands::hosts_set_release_channel,
            hosts::commands::host_test,
            hosts::commands::local_host_info,
            hosts::commands::local_daemon_set_persistent,
            hosts::commands::local_daemon_retry,
            hosts::commands::local_quit_prompt_ready,
            hosts::commands::local_quit_check,
            hosts::commands::local_quit_resolve,
            hosts::commands::local_quit_bypass,
            hosts::commands::local_keep_sessions_get,
            hosts::commands::local_keep_sessions_set,
            hosts::commands::list_ssh_hosts,
            local_migration::local_migration_lock,
            local_migration::local_migration_unlock,
            local_migration::local_migration_journal_read,
            local_migration::local_migration_journal_write,
            local_migration::local_migration_journal_clear,
            local_migration::local_migration_guard,
            local_migration::local_migration_sync_settings,
            ring::ring_status,
            ring::ring_remove_member,
            ring::ring_pair_phone_start,
            ring::ring_pair_phone_cancel,
            ring::join::ring_create_computer,
            ring::join::ring_join_start,
            ring::join::ring_join_cancel,
            ring::join::ring_join_overview,
            ring::join::ring_approve_device_code,
            ring::ssh_host::ring_add_ssh_host,
            ring::ssh_host::ring_ssh_host_keep_running
        ])
        .build(context)
        .expect("error while building tauri application")
        .run(|app, ev| {
            // An application quit, `code: None` (the platform quits, or the windows are gone)
            // or `Some` (a programmatic exit), goes through the same decision as closing the
            // last window (A7); the Desktop update's restart bypasses it; with no window left
            // nothing asks.
            if let tauri::RunEvent::ExitRequested { api, .. } = &ev {
                if hosts::quit::exit_requested(app) {
                    api.prevent_exit();
                }
            }
            if let tauri::RunEvent::Exit = ev {
                // At a logoff or shutdown the event loop may end before the session-end
                // window hears WM_ENDSESSION: the same short bounds, and the cause named.
                match session_end_pending() {
                    Some(why) => {
                        orderly_exit_within(app, SESSION_END_EXIT_WAIT, SESSION_END_EXIT_WAIT);
                        log::write_within("INFO", log::exit_line(why), SESSION_END_LOG_WAIT);
                    }
                    None => {
                        orderly_exit(app);
                        crate::log!("INFO", "{}", log::exit_line("quit"));
                    }
                }
            }
        });
}

/// Windows: logoff and shutdown (Lesani/xshell#160). They send no close request, and
/// Windows may end this process as soon as it has answered `WM_ENDSESSION`. When the session
/// may end, the start gate closes (no local Daemon starts: its own Daemon may already be
/// ending); when it ends, the orderly exit runs within Windows' wait (the Daemon stops in
/// order, no prompt) and the process exits with its exit line.
///
/// The window procedure's answer to `WM_QUERYENDSESSION` and to a cancelled end only sets
/// atomics and wakes the logging thread: no lock and no I/O, so neither the answer nor the
/// reopened gate can wait on a slow start or a stalled log write.
///
/// How long an exit at the end of the session may take, from its start: the local Daemon's
/// stop and the Relay's goodbye run at once within it, inside the 5 s Windows gives.
const SESSION_END_EXIT_WAIT: std::time::Duration = std::time::Duration::from_millis(3500);
/// How long a line written at the end of the session may hold the exit.
const SESSION_END_LOG_WAIT: std::time::Duration = std::time::Duration::from_millis(300);

/// The end of the session Windows announced (`WM_QUERYENDSESSION`) and nobody called off:
/// 0 none, 1 logoff, 2 shutdown.
static SESSION_END: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// `logoff` or `shutdown` while the session may be ending.
fn session_end_pending() -> Option<&'static str> {
    session_end_name(SESSION_END.load(std::sync::atomic::Ordering::SeqCst))
}

#[cfg_attr(not(windows), allow(dead_code))]
fn session_end_name(n: u8) -> Option<&'static str> {
    match n {
        1 => Some("logoff"),
        2 => Some("shutdown"),
        _ => None,
    }
}

/// The session may end (`Some`) or goes on after all (`None`): atomics only, so a window
/// procedure may call it.
#[cfg(any(windows, test))]
fn session_end_announced(kind: Option<u8>) {
    use std::sync::atomic::Ordering;
    match kind {
        Some(n) => {
            SESSION_END.store(n, Ordering::SeqCst);
            hosts::START_GATE.store(true, Ordering::SeqCst);
        }
        None => {
            SESSION_END.store(0, Ordering::SeqCst);
            // An exit already under way keeps the gate closed.
            if !exit::EXIT.started() {
                hosts::START_GATE.store(false, Ordering::SeqCst);
            }
        }
    }
}

/// Logs what [`session_end_announced`] changed, off the window's thread: woken by `unpark`.
#[cfg(windows)]
fn session_end_logger() -> std::io::Result<std::thread::Thread> {
    let t = std::thread::Builder::new()
        .name("session-end-log".into())
        .spawn(|| {
            let mut logged = 0u8;
            loop {
                std::thread::park();
                let now = SESSION_END.load(std::sync::atomic::Ordering::SeqCst);
                if now == logged {
                    continue;
                }
                match session_end_name(now) {
                    Some(kind) => crate::log!(
                        "INFO",
                        "xshell: the session may end ({kind}); no Daemon starts"
                    ),
                    None => crate::log!("INFO", "xshell: the session goes on"),
                }
                logged = now;
            }
        })?;
    Ok(t.thread().clone())
}

#[cfg(windows)]
fn watch_session_end(app: &tauri::AppHandle) {
    use xshell_core::session_end::{watch, Handlers, SessionEnd};
    let logger = match session_end_logger() {
        Ok(t) => t,
        Err(e) => {
            crate::log!(
                "WARN",
                "xshell: cannot watch for the end of the session: {e}"
            );
            return;
        }
    };
    let (q, c) = (logger.clone(), logger);
    let e = app.clone();
    let watched = watch(Handlers {
        query: Box::new(move |kind| {
            session_end_announced(Some(match kind {
                SessionEnd::Logoff => 1,
                SessionEnd::Shutdown => 2,
            }));
            q.unpark();
        }),
        cancelled: Box::new(move || {
            session_end_announced(None);
            c.unpark();
        }),
        ending: Box::new(move |kind| {
            let why = kind.as_str();
            orderly_exit_within(&e, SESSION_END_EXIT_WAIT, SESSION_END_EXIT_WAIT);
            log::write_within(
                "INFO",
                format!("xshell: the session ends ({why}); exiting"),
                SESSION_END_LOG_WAIT,
            );
            log::write_within("INFO", log::exit_line(why), SESSION_END_LOG_WAIT);
            std::process::exit(0);
        }),
    });
    if let Err(e) = watched {
        crate::log!(
            "WARN",
            "xshell: cannot watch for the end of the session: {e}"
        );
    }
}

/// What every exit of this process does: the start gate closes, the Relay hears goodbye
/// while the Host links end (every ssh is killed; on Unix the always-on Daemon keeps running,
/// on Windows the GUI-bound Daemon ends in order, so its outbox drains and its records are
/// written). Run by `RunEvent::Exit`, by the updater's `on_before_exit` before the installer
/// starts (slice 5: the plugin then exits the process without `RunEvent::Exit`), and on
/// Windows at the end of the session. However many of them run, the cleanup runs once and
/// each returns when it has finished or its one deadline has passed ([`exit::EXIT`]).
pub(crate) fn orderly_exit(app: &tauri::AppHandle) {
    orderly_exit_within(
        app,
        std::time::Duration::from_secs(10),
        std::time::Duration::from_millis(2500),
    );
}

/// [`orderly_exit`] with one deadline `within` from the first exit's start; the goodbye to
/// the Relay is waited for at most `relay` of it.
fn orderly_exit_within(
    app: &tauri::AppHandle,
    within: std::time::Duration,
    relay: std::time::Duration,
) {
    let app = app.clone();
    exit::EXIT.run(within, move |deadline| {
        use tauri::Manager as _;
        hosts::START_GATE.store(true, std::sync::atomic::Ordering::SeqCst);
        let relay_until = std::cmp::min(deadline, std::time::Instant::now() + relay);
        // Say goodbye to the Relay while the local Daemon ends.
        let a = app.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let bye = std::thread::Builder::new()
            .name("ring-quit".into())
            .spawn(move || {
                ring::quit(&a);
                let _ = tx.send(());
            });
        if let Some(h) = app.try_state::<hosts::Hosts>() {
            h.quit_by(deadline);
        }
        if bye.is_ok() {
            let _ =
                rx.recv_timeout(relay_until.saturating_duration_since(std::time::Instant::now()));
        }
        #[cfg(unix)]
        if let Some(s) = app.try_state::<AgentEventSocket>() {
            s.0.remove();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// Lesani/xshell#160: the session may end, then goes on: the start gate closes and opens
    /// again, and the pending cause is named while it may end.
    #[test]
    fn session_end_query_and_cancel_close_and_open_the_start_gate() {
        use std::sync::atomic::Ordering;
        session_end_announced(Some(1));
        assert!(hosts::START_GATE.load(Ordering::SeqCst));
        assert_eq!(session_end_pending(), Some("logoff"));
        session_end_announced(Some(2));
        assert_eq!(session_end_pending(), Some("shutdown"));
        session_end_announced(None);
        assert!(!hosts::START_GATE.load(Ordering::SeqCst));
        assert_eq!(session_end_pending(), None);
    }

    // The names inside `tauri::generate_handler![...]` in this file.
    fn registered_commands() -> BTreeSet<String> {
        let src = include_str!("lib.rs");
        let start =
            src.find("generate_handler![").expect("handler list") + "generate_handler![".len();
        let end = start + src[start..].find(']').expect("handler list end");
        src[start..end]
            .split(',')
            .map(|s| s.trim().rsplit("::").next().unwrap_or("").to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }

    #[test]
    fn explorer_reveal_quotes_the_path_after_select() {
        let a = |p: &str, f: bool| explorer_reveal_args(p, f).unwrap();
        assert_eq!(
            a(r"C:\Users\t\w4\big file.bin", true),
            r#"/select,"C:\Users\t\w4\big file.bin""#
        );
        assert_eq!(
            a(r"C:\t\a&b, c (1).txt", true),
            r#"/select,"C:\t\a&b, c (1).txt""#
        );
        assert_eq!(
            a("C:\\t\\Prüfung ü €.txt", true),
            "/select,\"C:\\t\\Prüfung ü €.txt\""
        );
        assert_eq!(a("C:/t/small.txt", true), r#"/select,"C:\t\small.txt""#);
        // Names that look like Explorer options stay inside the quoted path.
        assert_eq!(a(r"C:\t\,select", true), r#"/select,"C:\t\,select""#);
        assert_eq!(a(r"C:\t\-e, x.txt", true), r#"/select,"C:\t\-e, x.txt""#);
        assert_eq!(a(r"C:\t\dir with space", false), r#""C:\t\dir with space""#);
        assert_eq!(
            a(r"C:\t\dir with space\\", false),
            r#""C:\t\dir with space""#
        );
        // UNC: a share's root, a folder and a file in it.
        assert_eq!(a(r"\\srv\share\", false), r#""\\srv\share""#);
        assert_eq!(a(r"\\srv\share\a b\", false), r#""\\srv\share\a b""#);
        assert_eq!(
            a(r"\\srv\share\a b\c d.txt", true),
            r#"/select,"\\srv\share\a b\c d.txt""#
        );
        assert_eq!(a(r"C:\", false), r"C:\");
        // Not absolute, a quote or a control character: refused.
        for bad in [
            "",
            "rel\\x",
            "/e,C:\\",
            "C:x",
            "C:\\a\" /root,\"C:\\b",
            "C:\\a\nb",
        ] {
            assert!(explorer_reveal_args(bad, true).is_err(), "{bad:?}");
            assert!(explorer_reveal_args(bad, false).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn cli_only_takes_event() {
        let a = |v: &[&str]| v.iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
        let ev = a(&["xshell", "event", "-", "working"]);
        assert_eq!(cli_args(&ev), Some(&ev[2..]));
        assert_eq!(cli_args(&a(&["xshell"])), None);
        assert_eq!(cli_args(&a(&["xshell", "--flag"])), None);
    }

    #[test]
    fn version_cli_prints_version_build_and_key() {
        let a = |v: &[&str]| v.iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
        assert!(is_version_cli(&a(&["xshell", "--version"])));
        assert!(is_version_cli(&a(&["xshell", "-V"])));
        assert!(!is_version_cli(&a(&["xshell"])));
        assert!(!is_version_cli(&a(&["xshell", "--version", "x"])));
        assert_eq!(cli_args(&a(&["xshell", "--version"])), None);
        let line = version_json();
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"version": env!("CARGO_PKG_VERSION"), "build": *build_id::BUILD,
                "updateKey": xshell_release::key_id(xshell_release::PUBLIC_KEY).unwrap()})
        );
        assert!(line.starts_with(r#"{"version":"#), "{line}");
        assert!(line.contains(r#","updateKey":""#), "{line}");
    }

    #[test]
    fn pair_passes_its_arguments_to_the_daemon_unchanged() {
        let a = |v: &[&str]| v.iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
        assert_eq!(pair_cli_args(&a(&["xshell", "pair"])), Some(a(&["pair"])));
        assert_eq!(
            pair_cli_args(&a(&[
                "xshell",
                "pair",
                "--name",
                "my laptop",
                "--relay",
                "ws://127.0.0.1:8787"
            ])),
            Some(a(&[
                "pair",
                "--name",
                "my laptop",
                "--relay",
                "ws://127.0.0.1:8787"
            ]))
        );
        // Options the Daemon refuses are its to refuse, with its own message.
        assert_eq!(
            pair_cli_args(&a(&["xshell", "pair", "--bogus=1"])),
            Some(a(&["pair", "--bogus=1"]))
        );
        assert_eq!(pair_cli_args(&a(&["xshell"])), None);
        assert_eq!(pair_cli_args(&a(&["xshell", "--pair"])), None);
        assert_eq!(pair_cli_args(&a(&["xshell", "event", "pair"])), None);
        assert_eq!(cli_args(&a(&["xshell", "pair"])), None);
    }

    #[test]
    fn every_host_command_is_dispatchable() {
        let excluded: BTreeSet<&str> = DESKTOP_ONLY_COMMANDS
            .iter()
            .chain(TERMINAL_COMMANDS)
            .chain(HOST_LINK_COMMANDS)
            .copied()
            .collect();
        let host: BTreeSet<String> = registered_commands()
            .into_iter()
            .filter(|c| !excluded.contains(c.as_str()))
            .collect();
        let methods: BTreeSet<String> =
            xshell_core::METHODS.iter().map(|s| s.to_string()).collect();
        assert_eq!(host, methods);
    }

    #[test]
    fn host_link_and_desktop_lists_registered() {
        let registered = registered_commands();
        assert_eq!(registered.len(), 126);
        for c in DESKTOP_ONLY_COMMANDS
            .iter()
            .chain(TERMINAL_COMMANDS)
            .chain(HOST_LINK_COMMANDS)
        {
            assert!(registered.contains(*c), "{c} is not registered");
        }
    }

    /// A4 through the real command: `spawn_terminal` invoked over (mock) IPC refuses on Unix;
    /// without the guard it would start the Terminal and answer `null`.
    #[test]
    fn spawn_terminal_command_refuses_on_every_platform() {
        use tauri::test::{get_ipc_response, mock_builder, mock_context, noop_assets, INVOKE_KEY};
        if std::env::var_os("XSHELL_LOCAL_DAEMON").as_deref() == Some("0".as_ref()) {
            return;
        }
        let app = mock_builder()
            .manage(AppState {
                ptys: Arc::new(LocalPtys::new(Arc::new(|spec, hooks| {
                    xshell_core::plan_command_with(&ctx(), spec, hooks)
                }))),
            })
            .invoke_handler(tauri::generate_handler![spawn_terminal, write_terminal])
            .build(mock_context(noop_assets()))
            .unwrap();
        let w = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        let call = |cmd: &str, body: serde_json::Value| {
            get_ipc_response(
                &w,
                tauri::webview::InvokeRequest {
                    cmd: cmd.into(),
                    callback: tauri::ipc::CallbackFn(0),
                    error: tauri::ipc::CallbackFn(1),
                    // The app's own origin: since tauri 2.12 a request from any other origin
                    // needs a capability even for app commands.
                    url: if cfg!(windows) {
                        "http://tauri.localhost"
                    } else {
                        "tauri://localhost"
                    }
                    .parse()
                    .unwrap(),
                    body: tauri::ipc::InvokeBody::Json(body),
                    headers: Default::default(),
                    invoke_key: INVOKE_KEY.to_string(),
                },
            )
        };
        let r = call(
            "spawn_terminal",
            serde_json::json!({
                "id": "t1", "cwd": std::env::temp_dir(), "cols": 80, "rows": 24,
                "shellMode": "command", "shellCommand": "true",
                "onData": "__CHANNEL__:1", "onExit": "__CHANNEL__:2"
            }),
        );
        let w2 = call(
            "write_terminal",
            serde_json::json!({"id": "t1", "data": "x"}),
        );
        let e = r.expect_err("spawn_terminal must refuse");
        assert!(e.to_string().contains("in-process:"), "{e}");
        assert!(w2.unwrap_err().to_string().contains("in-process:"));
    }

    /// A4: the in-process PTY commands refuse on every platform (unless the test override is
    /// set), and nothing starts.
    #[test]
    fn in_process_commands_refuse_on_every_platform() {
        let ptys = Arc::new(LocalPtys::new(Arc::new(|spec, hooks| {
            xshell_core::plan_command_with(&ctx(), spec, hooks)
        })));
        let none = |_: &str| None;
        let off = |k: &str| (k == "XSHELL_LOCAL_DAEMON").then(|| "0".into());
        let sink = Arc::new(ChannelSink {
            data: Channel::new(|_| Ok(())),
            exit: Channel::new(|_| Ok(())),
        });
        let spec = LaunchSpec {
            agent: None,
            session_id: None,
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            shell_mode: Some("command".into()),
            shell_command: Some("true".into()),
            shell_id: None,
            fullscreen_rendering: None,
            force_sync_output: None,
            skip_permissions: None,
            launch_prefix: None,
            startup_parameters: None,
            exec_from_path: None,
        };
        let mut ran = false;
        let r = local_pty_command(&none, || {
            ran = true;
            ptys.spawn("t1".into(), spec.clone(), 80, 24, sink.clone())
        });
        let w = local_pty_command(&none, || ptys.write("t1", b"x"));
        assert!(r.unwrap_err().starts_with("in-process:"));
        assert!(w.unwrap_err().starts_with("in-process:"));
        assert!(in_process_allowed(&none).is_err());
        // Nothing was spawned.
        assert!(!ran, "the PTY was started");
        assert!(in_process_allowed(&off).is_ok());
    }

    #[test]
    fn app_build_is_the_stamped_build() {
        let a = serde_json::to_value(app_build()).unwrap();
        assert_eq!(a["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(a["build"], serde_json::json!(*build_id::BUILD));
        assert_eq!(
            xshell_protocol::build::parse_stamp(build_id::STAMP),
            Ok(build_id::BUILD.clone())
        );
    }

    // The Desktop installs the xshelld of its own version on Remote Hosts.
    #[test]
    fn versions_agree() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let daemon = include_str!("../crates/xshelld/Cargo.toml")
            .lines()
            .find_map(|l| l.strip_prefix("version = "))
            .map(|v| v.trim().trim_matches('"'))
            .expect("xshelld version");
        assert_eq!(conf["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(daemon, env!("CARGO_PKG_VERSION"));
    }
}
