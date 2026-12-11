//! Rights across Hosts (slice 5 Part C, Lesani/xshell#177): Tauri glue over
//! [`xshell_hostlink::cross_host`]. The sequences block on Host replies, so commands run them
//! on the blocking pool. A background thread starts, every few seconds, one delivery per
//! Host something is owed to (Control changes and Link removals, durable in
//! `cross-host.json` in the app data directory), so one slow Host never holds up another;
//! a second thread runs the delete-only reconcile. Every change of the file is announced to
//! the frontend as `cross-host:changed`.

use std::sync::Arc;
use std::time::Duration;

use tauri::{AppHandle, Emitter as _, Manager as _, State};
use uuid::Uuid;
use xshell_hostlink::cross_host::{
    ControlReport, CrossHost, CrossView, HostPort, LinkChange, LinkDone, LinkEnds, PortHost,
    RemoteControl, RightsRead, Store,
};
use xshell_hostlink::{Manager, RightsError};
use xshell_protocol::agent_control::{RightsChange, TerminalRights};
use xshell_protocol::peer::ControlChange;

/// How long a blocking call waits for the Host's answer at most (the link has its own,
/// shorter timeout; this only bounds a lost callback).
const CALL_BOUND: Duration = Duration::from_secs(120);
/// How often the background thread looks for Hosts that are back.
const DELIVER_EVERY: Duration = Duration::from_secs(5);
/// How often the delete-only reconcile runs.
const RECONCILE_EVERY: Duration = Duration::from_secs(60);

pub const EVENT: &str = "cross-host:changed";

/// The Hosts of this Desktop's Manager as [`HostPort`].
pub struct ManagerPort(pub Arc<Manager>);

fn key_string(k: &xshell_protocol::ring::SignKey) -> Option<String> {
    serde_json::to_value(k).ok()?.as_str().map(str::to_string)
}

fn wait<T>(
    start: impl FnOnce(Box<dyn FnOnce(Result<T, RightsError>) + Send>),
) -> Result<T, RightsError>
where
    T: Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel();
    start(Box::new(move |r| {
        let _ = tx.send(r);
    }));
    rx.recv_timeout(CALL_BOUND).unwrap_or_else(|_| {
        Err(RightsError {
            code: "indeterminate".into(),
            message: "no answer from the Host".into(),
        })
    })
}

impl HostPort for ManagerPort {
    fn hosts(&self) -> Vec<PortHost> {
        self.0
            .available_hosts()
            .into_iter()
            .filter_map(|row| {
                Some(PortHost {
                    key: key_string(row.daemon_key.as_ref()?)?,
                    id: row.id,
                    name: row.name,
                })
            })
            .collect()
    }
    fn ready(&self, id: &str) -> Result<(), RightsError> {
        let Some(access) = self.0.access(id) else {
            return Err(RightsError {
                code: "unknown-host".into(),
                message: format!("unknown host {id}"),
            });
        };
        let status = access.status();
        if !status.usable() {
            return Err(RightsError {
                code: "offline".into(),
                message: format!("{id} is not connected"),
            });
        }
        let has = |c: &str| status.daemon_capabilities.iter().any(|x| x == c);
        if !has(xshell_protocol::cap::AGENT_CONTROL)
            || !has(xshell_protocol::cap::AGENT_PEER)
            || !has(xshell_protocol::cap::TERM_RIGHTS_READ)
        {
            return Err(RightsError {
                code: RightsError::UPDATE_NEEDED.into(),
                message: format!("{id} needs an update for rights across Hosts"),
            });
        }
        Ok(())
    }
    /// `term.rights.read` on the direct link or through the broker owner: the Daemon's own
    /// record at the moment of the read (never the cached `terminals` list). A Terminal the
    /// Host answers it does not have is `None`.
    fn read_rights(&self, id: &str, terminal: Uuid) -> Result<Option<RightsRead>, RightsError> {
        self.ready(id)?;
        let access = self.0.access(id).ok_or_else(|| RightsError {
            code: "unknown-host".into(),
            message: format!("unknown host {id}"),
        })?;
        match wait(|w| access.term_rights_read(terminal, w)) {
            Ok(read) => RightsRead::from_daemon(read).map(Some),
            Err(e) if e.code == "unknown_terminal" => Ok(None),
            Err(e) => Err(e),
        }
    }
    fn term_rights(
        &self,
        id: &str,
        terminal: Uuid,
        change: RightsChange,
    ) -> Result<TerminalRights, RightsError> {
        let access = self.0.access(id).ok_or_else(|| RightsError {
            code: "unknown-host".into(),
            message: format!("unknown host {id}"),
        })?;
        wait(|w| access.term_rights(terminal, change, w))
    }
    fn ring_control(
        &self,
        id: &str,
        change: ControlChange,
    ) -> Result<serde_json::Value, RightsError> {
        let access = self.0.access(id).ok_or_else(|| RightsError {
            code: "unknown-host".into(),
            message: format!("unknown host {id}"),
        })?;
        wait(|w| access.ring_control(change, w))
    }
}

pub struct CrossHosts(pub Arc<CrossHost<ManagerPort>>);

/// Manage the state and start the delivery thread. Call after [`super::Hosts`] is managed.
pub fn setup(app: &AppHandle) {
    let manager = app.state::<super::Hosts>().manager.clone();
    let store = match app.path().app_data_dir() {
        Ok(dir) => Store::open(dir.join("cross-host.json")),
        Err(e) => {
            crate::log!(
                "WARN",
                "xshell: no app data dir; pending removals across Hosts are kept in memory only: {e}"
            );
            Store::memory()
        }
    };
    let cross = Arc::new(CrossHost::new(ManagerPort(manager), store));
    app.manage(CrossHosts(cross.clone()));
    {
        let app = app.clone();
        cross.on_change(move || {
            let _ = app.emit(EVENT, ());
        });
    }
    let deliver = cross.clone();
    let spawned = std::thread::Builder::new()
        .name("cross-host".into())
        .spawn(move || loop {
            std::thread::sleep(DELIVER_EVERY);
            deliver.spawn_deliveries();
        });
    if let Err(e) = spawned {
        crate::log!("WARN", "xshell: cannot start the cross-host thread: {e}");
    }
    let spawned = std::thread::Builder::new()
        .name("cross-host-reconcile".into())
        .spawn(move || loop {
            std::thread::sleep(RECONCILE_EVERY);
            let n = cross.reconcile();
            if n > 0 {
                crate::log!(
                    "INFO",
                    "xshell: removed {n} Control record(s) across Hosts their holder's Host no longer holds"
                );
            }
        });
    if let Err(e) = spawned {
        crate::log!("WARN", "xshell: cannot start the reconcile thread: {e}");
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, RightsError> + Send + 'static,
) -> Result<T, RightsError> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| {
            Err(RightsError {
                code: "failed".into(),
                message: e.to_string(),
            })
        })
}

/// A person's change of a Link whose holder and target are on two Hosts (Part C): target's
/// Host first, then the holder's, rolled back on failure. Errors are `{code, message}` like
/// `host_term_rights`'s, plus `half-linked` (`slice5-b2-notes.md` §1, §2).
#[tauri::command]
pub async fn host_link_across(
    app: AppHandle,
    state: State<'_, CrossHosts>,
    ends: LinkEnds,
    change: LinkChange,
) -> Result<LinkDone, RightsError> {
    let cross = state.0.clone();
    let r = blocking(move || cross.link(&ends, change)).await;
    let _ = app.emit(EVENT, ());
    r
}

/// Turn Control of a Terminal on or off on its Host and on every other Host of the Ring
/// (`ring.control`, generations; `slice5-b2-notes.md` §3).
#[tauri::command]
pub async fn host_control_across(
    app: AppHandle,
    state: State<'_, CrossHosts>,
    host: String,
    terminal: String,
    on: bool,
    request: Option<Uuid>,
) -> Result<ControlReport, RightsError> {
    let t = terminal_id(&terminal)?;
    let cross = state.0.clone();
    let r = blocking(move || cross.control(&host, t, on, request)).await;
    let _ = app.emit(EVENT, ());
    r
}

fn terminal_id(terminal: &str) -> Result<Uuid, RightsError> {
    Uuid::parse_str(terminal).map_err(|_| RightsError {
        code: "invalid".into(),
        message: format!("invalid terminal id {terminal:?}"),
    })
}

/// Each other Host's own report of a Terminal's Control there (`ring.control list`), whoever
/// gave it: Control that survives shows even on a Desktop that never gave it.
#[tauri::command]
pub async fn host_control_report(
    state: State<'_, CrossHosts>,
    host: String,
    terminal: String,
) -> Result<Vec<RemoteControl>, RightsError> {
    let t = terminal_id(&terminal)?;
    let cross = state.0.clone();
    blocking(move || cross.control_report(&host, t)).await
}

/// What waits for Hosts: Control changes and Link removals not yet confirmed everywhere.
#[tauri::command]
pub async fn cross_host_pending(state: State<'_, CrossHosts>) -> Result<CrossView, RightsError> {
    let cross = state.0.clone();
    blocking(move || Ok(cross.view())).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontend_shapes() {
        let ends: LinkEnds = serde_json::from_value(serde_json::json!({
            "holderHost": "local", "holder": Uuid::from_u128(1),
            "targetHost": "r_x", "target": Uuid::from_u128(2)
        }))
        .unwrap();
        assert_eq!(ends.target_host, "r_x");
        let c: LinkChange = serde_json::from_value(
            serde_json::json!({"op": "add", "answerPrompts": true, "request": Uuid::from_u128(9)}),
        )
        .unwrap();
        assert_eq!(
            c,
            LinkChange::Add {
                answer_prompts: true,
                request: Some(Uuid::from_u128(9)),
                rev: None,
            }
        );
        let c: LinkChange = serde_json::from_value(
            serde_json::json!({"op": "set-answer", "answerPrompts": false, "rev": 3}),
        )
        .unwrap();
        assert_eq!(
            c,
            LinkChange::SetAnswer {
                answer_prompts: false,
                rev: Some(3),
            }
        );
        let c: LinkChange =
            serde_json::from_value(serde_json::json!({"op": "remove", "rev": 2})).unwrap();
        assert_eq!(c, LinkChange::Remove { rev: Some(2) });
    }
}
