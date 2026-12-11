//! Settings → Ring: Tauri glue over `xshell_hostlink::ring`. Commands `ring_status` and
//! `ring_remove_member` (any member, this computer included); the event `ring:status`.
//! Phone pairing (#9): `ring_pair_phone_start`, `ring_pair_phone_cancel`; the event
//! `ring:pairing`. Create, Join and Add a machine: [`join`]. Add to Ring for a saved SSH
//! Host: [`ssh_host`].
//!
//! Every Host's Daemon (the Local Host's and each Remote Host's) joins the Ring whenever
//! its Host connects: the Host Observer records the connection in [`HOST_SYNC`], and
//! `xshell_hostlink::ring::SyncWorker` does the work on its own thread.

use serde::Serialize;
use std::sync::Arc;
use xshell_hostlink::ring::{
    configured_hosts, default_relay_url, DesktopRing, DesktopRingConfig, HostRingState, HostSync,
    PairingEvent, PairingFlow, PairingObserver, RingObserver, RingView, SyncWorker,
};
use xshell_hostlink::{HostStatus, LOCAL_HOST_ID};
use xshell_protocol::ring::SignKey;

pub mod join;
pub mod ssh_host;

/// The one the app's Host Observer feeds.
pub static HOST_SYNC: HostSync = HostSync::new();

/// The Observer's hook: records the Host's connection. No work here (see the module docs).
pub fn observe(sync: &HostSync, s: &HostStatus) {
    sync.observe(s);
}

/// The removal notice: which Ring removed this machine, and when (seconds).
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RemovedView {
    pub ring_id: String,
    pub at: u64,
}

/// A format-1 Ring was set aside at start (seconds).
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OldRingView {
    pub at: u64,
}

/// What the frontend gets: the Ring's view plus how this computer's terminals and the
/// Remote Hosts stand.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct RingStatus {
    #[serde(flatten)]
    pub view: RingView,
    /// `daemon` (can join) or `too-old`.
    pub local: &'static str,
    /// The Remote Hosts not in the Ring, and why.
    pub hosts: Vec<HostRingState>,
    /// `none` (in no Ring), `member`, `finishing` (earlier Join/Create/approval work is
    /// finished automatically; Create and Join wait) or `removed` (another device removed
    /// this machine; Join again or Create).
    pub membership: &'static str,
    /// Set while `membership` is `removed`.
    pub removed: Option<RemovedView>,
    /// Set after a stored format-1 Ring was set aside at start, until Create or Join.
    pub old_ring: Option<OldRingView>,
    /// `membership` is `finishing` and the Relay cannot be reached right now.
    pub finishing_offline: bool,
    /// An adoption, approval or registration runs here now: nothing new can start.
    pub busy: bool,
}

pub struct RingState {
    pub worker: Arc<SyncWorker>,
    pub joins: Arc<join::JoinRegistry>,
    /// `RingStatus.membership`, cached: computed by commands and the owner thread, never
    /// inside the RingObserver callback.
    pub membership: std::sync::Mutex<&'static str>,
    /// `RingStatus.busy`, cached the same way.
    pub busy: std::sync::Mutex<bool>,
    /// Carries out agents' Ring operations this machine's own Daemon asks for (slice 6).
    pub agent_admin: Option<Arc<xshell_hostlink::ring::agent_admin::RingAdmin>>,
    _pairing_ipc: Option<xshell_pairing_access::local::Server>,
}

/// The name other members see: `XSHELL_MACHINE_NAME` when set (several test Desktops on
/// one host), else the hostname.
fn host_name() -> String {
    if let Ok(name) = std::env::var("XSHELL_MACHINE_NAME") {
        if !name.trim().is_empty() {
            return xshell_protocol::ring::member_name(name.trim(), "this computer");
        }
    }
    #[cfg(unix)]
    let raw = {
        let mut buf = [0u8; 256];
        let r = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if r == 0 {
            let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
            String::from_utf8_lossy(&buf[..end]).into_owned()
        } else {
            String::new()
        }
    };
    #[cfg(not(unix))]
    let raw = std::env::var("COMPUTERNAME").unwrap_or_default();
    xshell_protocol::ring::member_name(&raw, "this computer")
}

use tauri::{AppHandle, Emitter, Manager as _};

fn status_of(app: &AppHandle, view: RingView) -> RingStatus {
    let state = app.try_state::<RingState>();
    let membership = state
        .as_ref()
        .map(|r| *r.membership.lock().unwrap_or_else(|e| e.into_inner()))
        .unwrap_or("none");
    let busy = state
        .as_ref()
        .is_some_and(|r| *r.busy.lock().unwrap_or_else(|e| e.into_inner()));
    let worker = state.as_ref().map(|r| r.worker.clone());
    let profile = worker.as_ref().and_then(|w| w.ring.notices().ok());
    let (removed, old_ring) = profile.unwrap_or_default();
    let finishing_offline =
        membership == "finishing" && worker.as_ref().is_some_and(|w| w.ring.finishing_offline());
    let too_old = worker
        .as_ref()
        .is_some_and(|w| w.state_of(LOCAL_HOST_ID) == Some("too-old"));
    let hosts = worker
        .map(|w| w.host_states())
        .unwrap_or_default()
        .into_iter()
        // The Local Host has its own line (`local`).
        .filter(|h| h.host != LOCAL_HOST_ID)
        .collect();
    RingStatus {
        view,
        local: if too_old { "too-old" } else { "daemon" },
        hosts,
        removed: removed
            .filter(|_| membership == "removed")
            .map(|n| RemovedView {
                ring_id: n.ring_id.to_string(),
                at: n.at,
            }),
        old_ring: old_ring.map(|at| OldRingView { at }),
        membership,
        finishing_offline,
        busy,
    }
}

struct TauriRingObserver(AppHandle);

impl RingObserver for TauriRingObserver {
    fn changed(&self, view: &RingView) {
        let _ = self.0.emit("ring:status", status_of(&self.0, view.clone()));
    }
}

/// Opens the Ring state and starts the worker. After `Hosts` is managed.
pub fn setup(app: &AppHandle) {
    let dir = match app.path().app_data_dir() {
        Ok(d) => d.join("ring"),
        Err(e) => {
            crate::log!(
                "WARN",
                "xshell: mobile access is unavailable: no app data dir: {e}"
            );
            return;
        }
    };
    let mut cfg = DesktopRingConfig::new(dir, host_name());
    cfg.default_relay_url = default_relay_url(&|k| std::env::var(k).ok());
    let ring = DesktopRing::open(cfg, Arc::new(TauriRingObserver(app.clone())));
    // Unfinished Join, Create and approval work is finished automatically.
    ring.start_reconciler();
    if let Some(hosts) = app.try_state::<crate::hosts::Hosts>() {
        if let Err(e) = ring.attach_manager(&hosts.manager) {
            crate::log!("WARN", "xshell: cannot attach Ring Host routing: {e}");
        }
    }
    // Persist denial before a sidecar/endpoint can fail. This metadata grants no policy
    // or key authority and is also required when local terminals run in-process.
    #[cfg(unix)]
    if let Some(home) = dirs::home_dir().and_then(|h| h.canonicalize().ok()) {
        if let Err(error) = ring.reserve_local_companion(&home) {
            crate::log!(
                "WARN",
                "xshell: cannot reserve local Computer association: {error}"
            );
        }
    }
    // Register even before membership, and again whenever the registration is missing or
    // stale: after a set-aside (removal, format 1) this Desktop has a new identity, and
    // the Daemon may have rotated its own. Followers never register another profile. The
    // registration child cannot start serve or release Computer consent. Windows registers
    // with the live GUI-bound Daemon over its pipe, the same way (W3).
    #[cfg(any(unix, windows))]
    {
        let startup_ring = Arc::downgrade(&ring);
        let registration_app = app.clone();
        std::thread::spawn(move || {
            // Retried every 2 s; a lasting refusal (e.g. an unsafe directory the owner has
            // to fix) is logged once, not on every attempt. The Local Daemon is looked up
            // on every turn: it can appear later (Retry after a failed start).
            let mut last_error = None;
            loop {
                let Some(ring) = startup_ring.upgrade() else {
                    break;
                };
                if ring.is_quitting() {
                    break;
                }
                let daemon = registration_app
                    .try_state::<crate::hosts::Hosts>()
                    .and_then(|h| h.local_daemon_now());
                let Some(daemon) = daemon.filter(|_| ring.companion_registration_needed()) else {
                    last_error = None;
                    drop(ring);
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    continue;
                };
                match ring.register_local_companion(&daemon) {
                    Ok(Some(_)) => last_error = None,
                    Ok(None) => {} // followers wait; only an elected successor may register
                    Err(error) => {
                        if last_error.as_ref() != Some(&error) {
                            crate::log!(
                                "WARN",
                                "xshell: local Computer registration pending: {error}"
                            );
                        }
                        last_error = Some(error);
                    }
                }
                drop(ring);
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
        });
    }
    #[cfg(any(unix, windows))]
    {
        let owner_ring = Arc::downgrade(&ring);
        let focus_app = app.clone();
        std::thread::spawn(move || {
            let mut tick = 0u32;
            let mut last_owner = false;
            loop {
                std::thread::sleep(std::time::Duration::from_millis(100));
                let Some(ring) = owner_ring.upgrade() else {
                    break;
                };
                if ring.is_quitting() {
                    break;
                }
                // Offers `xshelld pair` started on this computer are shown in the Ring page.
                join::track_cli_joins(&focus_app, &ring);
                tick = tick.wrapping_add(1);
                if tick.is_multiple_of(10) {
                    if let Some(r) = focus_app.try_state::<RingState>() {
                        let before = (
                            *r.membership.lock().unwrap_or_else(|e| e.into_inner()),
                            *r.busy.lock().unwrap_or_else(|e| e.into_inner()),
                        );
                        let approval = join::refresh_approval(&focus_app);
                        let busy = *r.busy.lock().unwrap_or_else(|e| e.into_inner());
                        // Election ownership can move between windows with no membership
                        // (an unpaired takeover): the status carries it to the page.
                        let owner = ring.pairing_ipc_owner();
                        if (approval, busy) != before || owner != last_owner {
                            last_owner = owner;
                            let _ =
                                focus_app.emit("ring:status", status_of(&focus_app, ring.view()));
                        }
                    }
                }
            }
        });
    }
    let (a, b) = (app.clone(), app.clone());
    let worker = SyncWorker::new(
        ring,
        &HOST_SYNC,
        Box::new(move |id| {
            a.try_state::<crate::hosts::Hosts>()
                .and_then(|h| h.manager.sync_host(id))
        }),
        Box::new(move || {
            if let Some(r) = b.try_state::<RingState>() {
                let _ = b.emit("ring:status", status_of(&b, r.worker.ring.view()));
            }
        }),
    );
    // A Host counts as configured when this window has it or `settings.json` on disk lists
    // it (another window may have saved it): its Daemon is not offered for removal.
    match app
        .path()
        .resolve("settings.json", tauri::path::BaseDirectory::AppData)
    {
        Ok(settings) => {
            let c = app.clone();
            worker
                .ring
                .set_configured_hosts(configured_hosts(settings, move |id| {
                    c.try_state::<crate::hosts::Hosts>()
                        .is_some_and(|h| h.manager.host(id).is_some())
                }));
        }
        Err(e) => crate::log!("WARN", "xshell: cannot find settings.json: {e}"),
    }
    // The pairing facade exists on Linux only; elsewhere it would only log a failure.
    #[cfg(target_os = "linux")]
    let pairing_ipc = {
        let r = xshell_pairing_access::local::endpoint()
            .and_then(|path| xshell_pairing_access::local::serve(worker.ring.clone(), path));
        if let Err(error) = &r {
            crate::log!("WARN", "xshell: pairing access: {error}");
        }
        r.ok()
    };
    #[cfg(not(target_os = "linux"))]
    let pairing_ipc: Option<xshell_pairing_access::local::Server> = None;
    let agent_admin = app.try_state::<crate::hosts::Hosts>().map(|h| {
        let changed = app.clone();
        Arc::new(xshell_hostlink::ring::agent_admin::RingAdmin::new(
            worker.ring.clone(),
            Arc::downgrade(&h.manager),
            app.package_info().version.to_string(),
            Box::new(move || {
                HOST_SYNC.poke_all();
                join::refresh_approval(&changed);
                if let Some(r) = changed.try_state::<RingState>() {
                    let _ = changed.emit("ring:status", status_of(&changed, r.worker.ring.view()));
                }
            }),
        ))
    });
    app.manage(RingState {
        worker: worker.clone(),
        joins: Arc::default(),
        membership: std::sync::Mutex::new("none"),
        busy: std::sync::Mutex::new(false),
        agent_admin,
        _pairing_ipc: pairing_ipc,
    });
    join::refresh_approval(app);
    // Hosts may be connected already: record them before attaching, so the start
    // reconciles them.
    if let Some(h) = app.try_state::<crate::hosts::Hosts>() {
        for s in h.manager.snapshot() {
            observe(&HOST_SYNC, &s.status);
        }
    }
    if let Err(e) = worker.start() {
        crate::log!("WARN", "xshell: cannot start the ring worker: {e}");
    }
}

/// An agent's Ring operation from this machine's own Daemon (slice 6): carried out on a
/// thread of its own; `unavailable` while the Ring is not set up.
pub fn agent_admin(app: &AppHandle, call: xshell_hostlink::RingAdminCall) {
    let admin = app
        .try_state::<RingState>()
        .and_then(|r| r.agent_admin.clone());
    let Some(admin) = admin else {
        call.answer(xshell_protocol::ring_admin::RingAdminOutcome::Refused {
            code: "unavailable".into(),
            detail: None,
        });
        return;
    };
    let r = std::thread::Builder::new()
        .name("ring-admin".into())
        .spawn(move || admin.handle(call));
    if r.is_err() {
        crate::log!("WARN", "xshell: no thread for an agent's Ring operation");
    }
}

/// Quitting: no more jobs, and the Relay hears goodbye. Blocks up to the goodbye.
pub fn quit(app: &AppHandle) {
    HOST_SYNC.shutdown();
    if let Some(r) = app.try_state::<RingState>() {
        r.worker.ring.quit();
    }
}

fn worker(app: &AppHandle) -> Result<Arc<SyncWorker>, String> {
    app.try_state::<RingState>()
        .map(|r| r.worker.clone())
        .ok_or_else(|| "mobile access is unavailable".to_string())
}

async fn run<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn ring_status(app: AppHandle) -> Result<RingStatus, String> {
    let w = worker(&app)?;
    run(move || {
        join::refresh_approval(&app);
        Ok(status_of(&app, w.ring.view()))
    })
    .await
}

/// `ring_remove_member`'s error in `code: detail` form: `offline`, `conflict`, `uncertain`,
/// `busy`, `other_window`, `not_enabled` or `other`.
pub fn remove_error(error: String) -> String {
    for (from, to) in [
        ("remove_offline:", "offline:"),
        ("remove_conflict:", "conflict:"),
        ("remove_uncertain:", "uncertain:"),
    ] {
        if let Some(rest) = error.strip_prefix(from) {
            return format!("{to}{rest}");
        }
    }
    if ["busy:", "other_window:", "not_enabled:"]
        .iter()
        .any(|c| error.starts_with(c))
    {
        return error;
    }
    format!("other: {error}")
}

/// Removes a device from the Ring: its whole unit goes in one new Roster version, this
/// computer's own included (it then sets its membership aside and is in no Ring). Needs a
/// connection to the Relay; nothing is queued.
#[tauri::command]
pub async fn ring_remove_member(app: AppHandle, sign_key: String) -> Result<RingStatus, String> {
    let w = worker(&app)?;
    run(move || {
        let key = SignKey::parse(&sign_key).map_err(|e| format!("other: {e}"))?;
        w.remove_member(&key).map_err(remove_error)?;
        HOST_SYNC.poke_all();
        join::refresh_approval(&app);
        Ok(status_of(&app, w.ring.view()))
    })
    .await
}

// ── Pairing (#9) ──────────────────────────────────────────────────────────

/// A QR code as the UI draws it: `size` rows of `size` modules, `'1'` dark and `'0'` light.
/// No quiet zone; the UI adds the margin.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Qr {
    pub size: usize,
    pub rows: Vec<String>,
}

/// The QR code of `payload`, at error-correction level M.
pub fn qr_rows(payload: &str) -> Result<Qr, String> {
    use qrcode::{Color, EcLevel, QrCode};
    let code = QrCode::with_error_correction_level(payload.as_bytes(), EcLevel::M)
        .map_err(|e| format!("cannot build the QR code: {e}"))?;
    let size = code.width();
    let rows = code
        .to_colors()
        .chunks(size)
        .map(|row| {
            row.iter()
                .map(|c| if *c == Color::Dark { '1' } else { '0' })
                .collect()
        })
        .collect();
    Ok(Qr { size, rows })
}

/// What `ring_pair_phone_start` answers: the pairing text, its QR code, and when it expires
/// (unix seconds; shown only, the Desktop enforces the expiry itself).
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PhoneStart {
    pub operation: uuid::Uuid,
    pub payload: String,
    pub qr: Qr,
    pub expires_at: u64,
}

/// The `ring:pairing` event: `{flow, state, name?, role?, code?}`.
#[derive(Serialize, Clone)]
struct PairingPayload<'a> {
    operation: uuid::Uuid,
    flow: PairingFlow,
    #[serde(flatten)]
    event: &'a PairingEvent,
}

struct TauriPairingObserver<R: tauri::Runtime = tauri::Wry>(AppHandle<R>, uuid::Uuid);

impl<R: tauri::Runtime> PairingObserver for TauriPairingObserver<R> {
    fn pairing(&self, flow: PairingFlow, event: &PairingEvent) {
        let _ = self.0.emit(
            "ring:pairing",
            PairingPayload {
                operation: self.1,
                flow,
                event,
            },
        );
    }
}

fn pairing_observer(app: &AppHandle, operation: uuid::Uuid) -> Arc<dyn PairingObserver> {
    Arc::new(TauriPairingObserver(app.clone(), operation))
}

/// Shows a new phone offer (cancelling the previous one). Progress arrives as `ring:pairing`.
#[tauri::command]
pub async fn ring_pair_phone_start(
    app: AppHandle,
    operation: uuid::Uuid,
) -> Result<PhoneStart, String> {
    let w = worker(&app)?;
    let obs = pairing_observer(&app, operation);
    run(move || {
        let offer = w.ring.pair_phone_owned(operation, obs)?;
        let qr = qr_rows(&offer.payload)?;
        Ok(PhoneStart {
            operation,
            payload: offer.payload,
            qr,
            expires_at: offer.expires_at,
        })
    })
    .await
}

#[tauri::command]
pub async fn ring_pair_phone_cancel(app: AppHandle, operation: uuid::Uuid) -> Result<(), String> {
    let w = worker(&app)?;
    run(move || {
        w.ring.cancel_pairing_owned(PairingFlow::Phone, operation);
        Ok(())
    })
    .await
}

#[cfg(test)]
mod pairing_tests {
    use super::*;

    #[test]
    fn sync_worker_uses_enrollment_lookup() {
        let source = include_str!("ring.rs");
        let lookup = source
            .split("let worker = SyncWorker::new(")
            .nth(1)
            .unwrap()
            .split("Box::new(move ||")
            .next()
            .unwrap();
        assert!(lookup.contains("h.manager.sync_host(id)"));
        assert!(!lookup.contains("h.manager.host(id)"));
    }

    #[test]
    fn qr_rows_are_square_bits() {
        let payload = format!("xsp1.{}", "A".repeat(300));
        let qr = qr_rows(&payload).unwrap();
        assert!(qr.size >= 21);
        assert_eq!(qr.rows.len(), qr.size);
        for r in &qr.rows {
            assert_eq!(r.len(), qr.size);
            assert!(r.chars().all(|c| c == '0' || c == '1'));
        }
        // Finder pattern: the top-left module is dark.
        assert!(qr.rows[0].starts_with("1111111"));
    }

    #[test]
    fn tauri_pairing_delivery_preserves_operation_identity() {
        use tauri::Listener;
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        app.listen_any("ring:pairing", move |event| {
            tx.send(event.payload().to_string()).unwrap();
        });
        let operation = uuid::Uuid::from_u128(19);
        let observer = TauriPairingObserver(app.handle().clone(), operation);
        observer.pairing(PairingFlow::Phone, &PairingEvent::Waiting);
        observer.pairing(PairingFlow::Phone, &PairingEvent::Expired);
        for state in ["waiting", "expired"] {
            let payload: serde_json::Value =
                serde_json::from_str(&rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap())
                    .unwrap();
            assert_eq!(payload["operation"], operation.to_string());
            assert_eq!(payload["state"], state);
        }
    }

    #[test]
    fn pairing_event_flattens_next_to_flow() {
        let v = |flow, event: PairingEvent| {
            serde_json::to_value(PairingPayload {
                operation: uuid::Uuid::nil(),
                flow,
                event: &event,
            })
            .unwrap()
        };
        assert_eq!(
            v(PairingFlow::Phone, PairingEvent::Waiting),
            serde_json::json!({"operation": uuid::Uuid::nil(), "flow": "phone", "state": "waiting"})
        );
        assert_eq!(
            v(
                PairingFlow::Computer,
                PairingEvent::Failed {
                    code: "not_found".into()
                }
            ),
            serde_json::json!({"operation": uuid::Uuid::nil(), "flow": "computer", "state": "failed", "code": "not_found"})
        );
    }
}
