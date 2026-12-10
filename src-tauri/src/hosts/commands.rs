//! The `host_*` / `hosts_*` commands. Errors are `HostError` objects, except where the
//! contract says `String` (invalid configuration). `host_term_input` and `host_term_resize`
//! are sync so they run in IPC order on the main thread; they only enqueue.

use super::{ChannelSink, Hosts, RemoteExit};
use serde::Serialize;
use serde_json::{Map, Value};
use std::sync::Arc;
use tauri::ipc::{Channel, JavaScriptChannelId, Response};
use tauri::State;
use tokio::sync::oneshot;
use uuid::Uuid;
use xshell_core::LaunchSpec;
use xshell_hostlink::config::validate_one;
use xshell_hostlink::{
    HostAccess, HostConfig, HostError, HostSnapshot, HostTestResult, RightsError,
};
use xshell_protocol::agent_control::{RightsChange, TerminalRights};
use xshell_protocol::msg::OpenSpec;

pub(crate) fn handle(state: &Hosts, host: &str) -> Result<HostAccess, HostError> {
    state
        .manager
        .access(host)
        .ok_or_else(|| HostError::unknown_host(host))
}

fn uuid(s: &str) -> Result<Uuid, HostError> {
    Uuid::parse_str(s).map_err(|_| HostError::invalid(format!("invalid terminal id {s:?}")))
}

/// Bridge a hostlink callback to an await.
async fn reply<T: Send + 'static>(
    start: impl FnOnce(Box<dyn FnOnce(Result<T, HostError>) + Send>),
) -> Result<T, HostError> {
    let (tx, rx) = oneshot::channel();
    start(Box::new(move |r| {
        let _ = tx.send(r);
    }));
    rx.await
        .unwrap_or_else(|_| Err(HostError::offline("the request was dropped")))
}

#[tauri::command]
pub async fn hosts_configure(
    state: State<'_, Hosts>,
    hosts: Vec<HostConfig>,
) -> Result<(), String> {
    let m = state.manager.clone();
    // Restarting a Host joins its supervisor (bounded); keep that off the runtime workers.
    tauri::async_runtime::spawn_blocking(move || m.configure(hosts))
        .await
        .map_err(|e| e.to_string())?
}

/// How local Tabs run (`daemon`, `in-process` or `failed`), the Daemon's state and what
/// keeps it running.
#[tauri::command]
pub fn local_host_info(state: State<'_, Hosts>) -> super::local::LocalHostInfo {
    state.local_info()
}

/// Retry the Local Host's Daemon: clear the start error and dial again; in mode `failed` set
/// the Daemon up again; rerun the service install when it failed. Answers the new info.
#[tauri::command]
pub async fn local_daemon_retry(
    app: tauri::AppHandle,
) -> Result<super::local::LocalHostInfo, String> {
    use tauri::Manager as _;
    tauri::async_runtime::spawn_blocking(move || {
        app.try_state::<Hosts>()
            .map(|h| h.retry_local())
            .ok_or_else(|| "not ready".to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The frontend listens for `local:quit-prompt`: closing may now ask, and a window-bound
/// prompt raised before this is shown now.
#[tauri::command]
pub fn local_quit_prompt_ready(app: tauri::AppHandle) {
    super::quit::prompt_ready(&app);
}

/// Whether closing now would ask, and why (informational).
#[tauri::command]
pub fn local_quit_check(app: tauri::AppHandle) -> Result<super::quit::QuitCheck, String> {
    super::quit::check(&app).ok_or_else(|| "not ready".into())
}

/// Answer the prompt `id`: `keep` (with `remember`: never ask again), `stop` (ends exactly
/// the Terminals shown), or `cancel`. `null`, `{changed:{id, added}}` (new Terminals since
/// the prompt: the shown ones are stopped, ask again about `added`), or an error
/// (`failed:<n> …`: n did not stop; `stale…`).
#[tauri::command]
pub async fn local_quit_resolve(
    app: tauri::AppHandle,
    id: String,
    choice: String,
    remember: bool,
) -> Result<Option<Value>, String> {
    tauri::async_runtime::spawn_blocking(move || super::quit::resolve(&app, &id, &choice, remember))
        .await
        .map_err(|e| e.to_string())?
}

/// The updater relaunches: no prompt from here on.
#[tauri::command]
pub fn local_quit_bypass(quit: State<'_, super::quit::QuitState>) {
    quit.set_bypass();
}

/// `local_keep_sessions`: `"ask"` (default) or `"always"`.
#[tauri::command]
pub fn local_keep_sessions_get(state: State<'_, Hosts>) -> &'static str {
    super::local::read_keep_sessions(state.store.as_deref()).as_str()
}

/// Save `local_keep_sessions` durably.
#[tauri::command]
pub fn local_keep_sessions_set(state: State<'_, Hosts>, value: String) -> Result<(), String> {
    let v = super::local::KeepSessions::parse(&value)
        .ok_or_else(|| format!("invalid value {value:?}: ask or always"))?;
    let store = state.store.as_deref().ok_or("settings are unavailable")?;
    store.set_saved(super::local::KEEP_SESSIONS_KEY, Value::from(v.as_str()))
}

/// How long a switch may take for its Daemon to come up before it is undone.
const SWITCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Turn the Persistent Daemon setting on or off: the local Terminals move to a Daemon of the
/// other mode (they restart; the frontend confirmed that). Answers the new info, or an error
/// code: `unsupported`, `other-app`, `timeout`, `confirm-again:<n>` (more Terminals run now
/// than the `confirmed` count the user agreed to restart), `failed:<message>`. Whatever
/// happens, the setting then matches what runs.
#[tauri::command]
pub async fn local_daemon_set_persistent(
    state: State<'_, Hosts>,
    enabled: bool,
    confirmed: u32,
) -> Result<super::local::LocalHostInfo, String> {
    use super::local::{apply_switch, persistent_supported};
    let _one = state.switch_lock.lock().await;
    let supported = persistent_supported(&state.local_mode, super::linux_or_macos());
    let (Some(d), Some(store), true) = (state.local_daemon.clone(), state.store.clone(), supported)
    else {
        return Err("unsupported".into());
    };
    let host = state
        .manager
        .host(xshell_hostlink::LOCAL_HOST_ID)
        .ok_or("unsupported")?;
    let r = tauri::async_runtime::spawn_blocking(move || {
        let mut first = true;
        apply_switch(&*store, enabled, |target| {
            // A reconciliation after a failed save restarts what the user already agreed
            // to restart.
            let n = if first {
                confirmed as usize
            } else {
                usize::MAX
            };
            first = false;
            let r = d.switch(&host, target, n, SWITCH_TIMEOUT);
            (r, d.persistent())
        })
    })
    .await
    .map_err(|e| format!("failed:{e}"))?;
    r.map(|_| state.local_info())
}

#[tauri::command]
pub fn hosts_status(state: State<'_, Hosts>) -> Vec<HostSnapshot> {
    state.manager.snapshot()
}

#[tauri::command]
pub fn hosts_kick(state: State<'_, Hosts>, host: Option<String>) {
    match host {
        Some(h) => {
            if let Some(h) = state.manager.access(&h) {
                h.kick();
            }
        }
        None => state.manager.kick_all(),
    }
}

#[tauri::command]
pub async fn host_call(
    state: State<'_, Hosts>,
    host: String,
    method: String,
    params: Value,
) -> Result<Value, HostError> {
    let h = handle(&state, &host)?;
    reply(|w| h.call(method, params, w)).await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenResult {
    pid: Option<u32>,
    /// The Terminal that runs the spec: the requested one, or (`existed`) the one that
    /// already ran its agent session. `None` from a Daemon that predates this.
    terminal: Option<String>,
    /// Nothing was started: `terminal` already ran this agent session.
    existed: bool,
}

#[derive(Serialize)]
pub struct RelaunchResult {
    pid: Option<u32>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachResult {
    exit_code: Option<i32>,
}

// Decided (review): the reply's `saveUncertain` is not forwarded to the frontend.
// The argument list is the frontend IPC contract.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn host_term_open(
    webview: tauri::Webview,
    state: State<'_, Hosts>,
    host: String,
    terminal: String,
    spec: LaunchSpec,
    meta: Map<String, Value>,
    cols: u16,
    rows: u16,
    on_data: Channel<Response>,
    on_exit: Channel<RemoteExit>,
    on_resync: Option<JavaScriptChannelId>,
    adopt: Option<bool>,
    on_size: Option<JavaScriptChannelId>,
) -> Result<OpenResult, HostError> {
    let h = handle(&state, &host)?;
    // `adopt`: answer the Terminal that already runs this agent session instead of a refusal
    // (only a Daemon with capability `term.open-existing`). Local migration leaves it off.
    let open = OpenSpec {
        terminal: uuid(&terminal)?,
        launch: spec,
        cols,
        rows,
        meta,
        first_message: None,
        adopt_existing: adopt.unwrap_or(false),
    };
    let sink = Arc::new(ChannelSink::new(
        on_data,
        on_exit,
        on_resync.map(|id| id.channel_on(webview.clone())),
        on_size.map(|id| id.channel_on(webview)),
    ));
    let r = reply(|w| h.term_open(open, sink, w)).await?;
    Ok(OpenResult {
        pid: r.pid,
        terminal: r.terminal.map(|t| t.to_string()),
        existed: r.existed,
    })
}

// The argument list is the frontend IPC contract.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn host_term_attach(
    webview: tauri::Webview,
    state: State<'_, Hosts>,
    host: String,
    terminal: String,
    on_data: Channel<Response>,
    on_exit: Channel<RemoteExit>,
    on_resync: Option<JavaScriptChannelId>,
    on_size: Option<JavaScriptChannelId>,
) -> Result<AttachResult, HostError> {
    let h = handle(&state, &host)?;
    let t = uuid(&terminal)?;
    let sink = Arc::new(ChannelSink::new(
        on_data,
        on_exit,
        on_resync.map(|id| id.channel_on(webview.clone())),
        on_size.map(|id| id.channel_on(webview)),
    ));
    let exit_code = reply(|w| h.term_attach(t, sink, w)).await?;
    Ok(AttachResult { exit_code })
}

// Async (the JS call is the same): forgetting a sink takes the Host's state lock, which a
// delivery may hold; that wait must not land on the main thread.
#[tauri::command]
pub async fn host_term_detach(
    state: State<'_, Hosts>,
    host: String,
    terminal: String,
) -> Result<(), HostError> {
    let h = handle(&state, &host)?;
    let t = uuid(&terminal)?;
    tauri::async_runtime::spawn_blocking(move || h.term_detach(t))
        .await
        .map_err(|e| HostError::offline(e.to_string()))?
}

#[tauri::command]
pub fn host_term_input(
    state: State<'_, Hosts>,
    host: String,
    terminal: String,
    data: String,
    handled_completion_id: Option<String>,
    input_target: Option<xshell_hostlink::handle::InputTarget>,
    reply: Option<bool>,
) -> Result<(), HostError> {
    // `reply`: the terminal emulator answered the program by itself (#127): no interaction.
    if reply == Some(true) {
        return handle(&state, &host)?.term_reply(uuid(&terminal)?, data, input_target);
    }
    let observed = handled_completion_id.and_then(|id| Uuid::parse_str(&id).ok());
    handle(&state, &host)?.term_input(uuid(&terminal)?, data, observed, input_target)
}

#[tauri::command]
pub fn host_term_resize(
    state: State<'_, Hosts>,
    host: String,
    terminal: String,
    cols: u16,
    rows: u16,
) -> Result<(), HostError> {
    handle(&state, &host)?.term_resize(uuid(&terminal)?, cols, rows)
}

/// The Terminals of `host` a person attends in this Desktop (`term.attended`): a lease of
/// `ttl_ms` on the Host's current link, an empty list ends it. Fails when the Host is not
/// usable or its Daemon does not take the message; the caller reports again later.
#[tauri::command]
pub fn host_term_attended(
    state: State<'_, Hosts>,
    host: String,
    terminals: Vec<String>,
    ttl_ms: u64,
) -> Result<(), HostError> {
    let terminals = terminals
        .iter()
        .map(|t| uuid(t))
        .collect::<Result<Vec<_>, _>>()?;
    handle(&state, &host)?.term_attended(terminals, ttl_ms)
}

#[tauri::command]
pub async fn host_term_close(
    state: State<'_, Hosts>,
    host: String,
    terminal: String,
) -> Result<(), HostError> {
    let h = handle(&state, &host)?;
    let t = uuid(&terminal)?;
    reply(|w| h.term_close(t, w)).await.map(|_| ())
}

#[tauri::command]
pub async fn host_term_update(
    state: State<'_, Hosts>,
    host: String,
    terminal: String,
    session_id: Option<String>,
    meta: Option<Map<String, Value>>,
) -> Result<(), HostError> {
    let h = handle(&state, &host)?;
    let t = uuid(&terminal)?;
    reply(|w| h.term_update(t, session_id, meta, w))
        .await
        .map(|_| ())
}

/// Restart a Terminal with its settings changed (`term.relaunch`): `skipPermissions` and
/// `startupParameters` (#141), each absent keeping the Terminal's value. Answers the pid now
/// running it.
#[tauri::command]
pub async fn host_term_relaunch(
    state: State<'_, Hosts>,
    host: String,
    terminal: String,
    skip_permissions: Option<bool>,
    startup_parameters: Option<Vec<String>>,
) -> Result<RelaunchResult, HostError> {
    let h = handle(&state, &host)?;
    let t = uuid(&terminal)?;
    let pid = reply(|w| h.term_relaunch(t, skip_permissions, startup_parameters, w)).await?;
    Ok(RelaunchResult { pid })
}

/// Change a Terminal's rights as the person at this Desktop (`term.rights`, slice 4):
/// `terminal` is the holder (or requester), `change` the Daemon's `RightsChange` as is.
/// Answers the Terminal's rights after the change. Errors are `{code, message}` with the
/// Daemon's own code where it refused (`/scratch/sprint14/slice4-command.md`).
#[tauri::command]
pub async fn host_term_rights(
    state: State<'_, Hosts>,
    host: String,
    terminal: String,
    change: RightsChange,
) -> Result<TerminalRights, RightsError> {
    let h = handle(&state, &host)?;
    let t = uuid(&terminal)?;
    let (tx, rx) = oneshot::channel();
    h.term_rights(
        t,
        change,
        Box::new(move |r| {
            let _ = tx.send(r);
        }),
    );
    rx.await
        .unwrap_or_else(|_| Err(HostError::offline("the request was dropped").into()))
}

#[tauri::command]
pub async fn host_upgrade(
    state: State<'_, Hosts>,
    host: String,
    target: xshell_hostlink::handle::UpdateTarget,
) -> Result<(), HostError> {
    // Not the UI access: a Ring Host's update is staged over the owning window's own link
    // (the broker cannot update a Daemon); the Manager checks the UI's target first.
    let manager = state.manager.clone();
    reply(move |w| manager.upgrade_target(&host, target, w))
        .await
        .map(|_| ())
}

#[tauri::command]
pub async fn host_test(
    state: State<'_, Hosts>,
    config: HostConfig,
) -> Result<HostTestResult, String> {
    validate_one(&config)?;
    let m = state.manager.clone();
    tauri::async_runtime::spawn_blocking(move || m.test(&config))
        .await
        .map_err(|e| e.to_string())
}

/// The command that installs or updates xshell on a machine whose xshell cannot be updated
/// over the Ring (S4): the latest release's `install.sh`, or for a machine whose `os` is
/// `windows` its `install.ps1` (rjw.9 D5).
#[tauri::command]
pub fn host_install_command(os: Option<String>) -> String {
    if os.as_deref() == Some("windows") {
        super::binaries::GET_INSTALL_COMMAND_WINDOWS
    } else {
        super::binaries::GET_INSTALL_COMMAND
    }
    .to_string()
}

/// This Desktop's Release Channel: `"stable"` or `"dev"` (D18).
#[tauri::command]
pub fn hosts_release_channel(state: State<'_, Hosts>) -> String {
    state.release_channel().as_str().to_string()
}

/// Follow Release Channel `channel` (`"stable"` or `"dev"`; anything else is refused): saved
/// as `release_channel` in `settings.json` and in effect at once, without a restart.
#[tauri::command]
pub fn hosts_set_release_channel(
    state: State<'_, Hosts>,
    desktop: State<'_, crate::desktop_update::DesktopUpdate>,
    channel: String,
) -> Result<(), String> {
    // Refused while the Desktop updates itself; a change discards its offer and checks
    // again on the new channel (slice 3, amendment 9).
    desktop.change_channel(|| state.set_release_channel(&channel))
}

#[tauri::command]
pub fn list_ssh_hosts() -> Vec<String> {
    match dirs::home_dir() {
        Some(home) => xshell_hostlink::ssh_config::list_hosts(&home),
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The `change` argument exactly as the frontend sends it (camelCase, `op` kebab-case;
    /// `/scratch/sprint14/slice4-command.md`), for all six ops.
    #[test]
    fn host_term_rights_change_from_frontend_shape() {
        use xshell_protocol::agent_control::TerminalRef;
        let (b, r) = (Uuid::new_v4(), Uuid::new_v4());
        let tb = TerminalRef::local(b);
        let cases = [
            (
                json!({"op": "link-add", "target": {"terminal": b}}),
                RightsChange::LinkAdd {
                    target: tb.clone(),
                    answer_prompts: false,
                },
            ),
            (
                json!({"op": "link-add", "target": {"terminal": b}, "answerPrompts": true}),
                RightsChange::LinkAdd {
                    target: tb.clone(),
                    answer_prompts: true,
                },
            ),
            (
                json!({"op": "link-set-answer", "target": {"terminal": b}, "answerPrompts": false}),
                RightsChange::LinkSetAnswer {
                    target: tb.clone(),
                    answer_prompts: false,
                },
            ),
            (
                json!({"op": "link-remove", "target": {"terminal": b}}),
                RightsChange::LinkRemove { target: tb.clone() },
            ),
            (
                json!({"op": "control", "on": true}),
                RightsChange::Control { on: true },
            ),
            (
                json!({"op": "grant", "request": r, "target": {"terminal": b}, "answerPrompts": true}),
                RightsChange::Grant {
                    request: r,
                    target: Some(tb.clone()),
                    answer_prompts: true,
                },
            ),
            (
                json!({"op": "grant", "request": r}),
                RightsChange::Grant {
                    request: r,
                    target: None,
                    answer_prompts: false,
                },
            ),
            (
                json!({"op": "decline", "request": r}),
                RightsChange::Decline { request: r },
            ),
        ];
        for (j, want) in cases {
            assert_eq!(
                serde_json::from_value::<RightsChange>(j.clone()).unwrap(),
                want,
                "{j}"
            );
        }
        // A required field missing is refused, not defaulted.
        assert!(serde_json::from_value::<RightsChange>(
            json!({"op": "link-set-answer", "target": {"terminal": b}})
        )
        .is_err());
        // The error the frontend gets: the Daemon's code, else the Host code.
        assert_eq!(
            serde_json::to_value(RightsError::from(HostError::remote(
                "self_target: a Terminal cannot hold a Link to itself"
            )))
            .unwrap(),
            json!({"code": "self_target", "message": "a Terminal cannot hold a Link to itself"})
        );
        assert_eq!(
            serde_json::to_value(RightsError::from(HostError::unknown_host("h"))).unwrap()["code"],
            json!("unknown-host")
        );
    }
}
