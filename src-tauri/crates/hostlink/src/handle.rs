//! One Host as the Desktop sees it: status, the last `terminals` list, the current link, and
//! the attachment table (Terminal → output sink). Attachments outlive links: after a
//! reconnect, or a replaced configuration, the supervisor attaches them again.
//!
//! Locking: `State` is one mutex. Link methods may be called under it (they only enqueue);
//! `Link::close` and user callbacks never are. Sinks and the observer are called under it,
//! which keeps their events in order; they must not call back into the handle.
//!
//! The sync paths the UI thread uses (input, resize, status snapshots, kick) never take
//! `State`: they read small separately locked copies (`ep`, `sizes`, `snap`) that are only
//! ever held for a copy or an enqueue, so a sink blocked inside a delivery cannot stall them.
//! Stopping never takes `State` either (see `stop_begin`).

use crate::cancel::CancelToken;
use crate::config::{HostConfig, HostDefinition, HostRoute};
use crate::errors::{HostError, HostErrorCode};
use crate::link::{Link, LinkEvents, Waiter};
use crate::manager::ManagerConfig;
use crate::status::{HostSnapshot, HostStatus, Phase, StatusKind};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_core::transfer::UPLOAD_OUTCOME_UNKNOWN;
use xshell_protocol::msg::{ClientMsg, JoinExpect, OpenReply, OpenSpec, TerminalInfo};

/// Where one Tab's output goes.
pub trait TermSink: Send + Sync {
    /// `false`: the receiver is gone; the handle retires this sink.
    fn data(&self, bytes: &[u8]) -> bool;
    /// The Terminal ended. `bytes` is everything this sink received through `data`, so the
    /// receiver can apply the exit only after that much output (the exit watermark).
    fn exit(&self, code: i32, bytes: u64);
    /// The Terminal's PTY size, `cols`×`rows`: at attach and on every change after it, in
    /// wire order with the output. Only from a Daemon with `term.size.desktop`; a sink never
    /// told one treats the size as unknown.
    fn size(&self, _cols: u16, _rows: u16) {}
    /// Before replay from a replacement Link; byte watermarks remain cumulative.
    fn generation_reset(&self) {}
    /// This viewer exceeded its output budget and must explicitly reattach.
    fn resync_required(&self) {
        self.generation_reset();
    }
    /// A shared physical sink may reattach only while at least one viewer still proves
    /// its identity/configuration. Plain low-level sinks retain their existing behavior.
    fn can_reattach(&self) -> bool {
        true
    }
    fn reset_for_generation(&self, _generation: u64) {
        self.generation_reset();
    }
    /// Supply a replay cut to a Direct viewer joining an already attached broker sink.
    fn replay_snapshot(&self) -> Option<Vec<u8>> {
        None
    }
    /// `None` uses the low-level remembered size; `Some(None)` deliberately sends no
    /// resize because no currently authorized shared viewer has actually interacted.
    fn reattach_size(&self) -> Option<Option<(u16, u16)>> {
        None
    }
}

const SAVE_FILE_TIMEOUT: Duration = Duration::from_secs(120);
/// The hello capability of Daemons that serve `term.relaunch`.
const RELAUNCH_CAPABILITY: &str = xshell_protocol::cap::TERM_RELAUNCH;
/// The hello capability of Daemons that serve `ring.identity` and `ring.join`.
pub const RING_CAPABILITY: &str = "ring";
/// `ring.join` takes `expect`: the Daemon refuses the join unless its membership is still
/// the expected one.
pub const RING_CJOIN_CAPABILITY: &str = "ring.cjoin";
const RING_REFUSED: &str = "this Host's xshelld cannot join a ring; upgrade it first";
/// A Ring Host whose xshell cannot take an update over the Ring (copy `update.tooOld`).
pub fn ring_update_unsupported(name: &str) -> String {
    format!(
        "{name} is too old to update through your Ring. Update xshell directly on that machine."
    )
}

/// A Ring Host that did not come back after an update (copy `update.notBack`).
pub fn ring_not_back(name: &str) -> String {
    format!("{name} hasn't reconnected after the update. Check that machine, then try connecting again.")
}
/// This Desktop has no build for the Ring Host's platform (copy `update.noBuild`).
pub const RING_NO_BUILD: &str =
    "This xshell cannot update this type of machine. Update xshell directly on that machine.";

/// A Ring Host that is not online (copy `update.offline`).
pub fn ring_offline(name: &str) -> String {
    format!("{name} is offline. Try updating it when it is online.")
}

/// An update that the Ring Host rolled back (copy `update.rolledBack`).
pub fn ring_rolled_back(name: &str, old: &str) -> String {
    format!("The update failed. {name} is back on version {old}. Try again.")
}

/// A Ring Host busy with another update (copy `update.busy`).
pub fn ring_busy(name: &str) -> String {
    format!("{name} is busy with another change. This update was skipped. Try again when that change finishes.")
}

/// A Ring Host that could not download the latest release, or failed to update from it for
/// another reason (copy `update.downloadFailed`).
pub fn release_download_failed(name: &str) -> String {
    format!("{name} couldn’t download the update. Check that machine’s internet connection, then try again.")
}

/// A downloaded release that failed its checks on the Ring Host (copy `update.verifyFailed`).
pub fn release_bad(name: &str) -> String {
    format!("Couldn’t verify the update on {name}. Nothing was installed.")
}

/// The markers the frontend turns into the approved words (`updateErrorLine`): a message
/// starts with one, followed by the same words for logs.
pub const MARK_DESKTOP_BAD: &str = "update-desktop-bad";
pub const MARK_DESKTOP_BUSY: &str = "update-desktop-busy";
pub const MARK_DESKTOP_NO_ROOM: &str = "update-desktop-no-room";
/// No frontend copy yet: the frontend shows its fallback for it.
pub const MARK_DESKTOP_CHANGED: &str = "update-desktop-changed";
pub const MARK_OWNER_UNAVAILABLE: &str = "update-owner-unavailable";

/// The xshell app update failed its checks (marker for copy `update.desktopBad`).
pub fn desktop_bad(name: &str) -> String {
    format!("{MARK_DESKTOP_BAD}: Couldn’t verify the xshell app update for {name}. Nothing was installed.")
}

/// The xshell app on the Ring Host is updating itself (marker for `update.desktopBusy`).
pub fn desktop_busy(name: &str) -> String {
    format!(
        "{MARK_DESKTOP_BUSY}: The xshell app on {name} is updating itself. This update was skipped. Try again shortly."
    )
}

/// The xshell app update does not fit (marker for `update.desktopNoRoom`).
pub fn desktop_no_room(name: &str) -> String {
    format!("{MARK_DESKTOP_NO_ROOM}: The xshell app update is too large to send to {name} through this connection, or that machine has too little space. Nothing was installed.")
}

/// The xshell app on the Ring Host is no longer registered (or changed) while it was asked
/// to update it. No approved copy yet.
pub fn desktop_changed(name: &str) -> String {
    format!("{MARK_DESKTOP_CHANGED}: The xshell app on {name} changed meanwhile. Nothing was installed.")
}

/// The xshell app on the Ring Host is not older than the update (copy
/// `update.alreadyCurrent`, an approved text).
pub fn desktop_current(name: &str) -> String {
    format!("{name} is already up to date.")
}

/// A refusal about the xshell app part of a machine update, in approved words (slice 4).
fn desktop_failure(name: &str, e: &HostError) -> Option<HostError> {
    use xshell_protocol::msg::{
        UPDATE_DESKTOP_BAD_BUILD, UPDATE_DESKTOP_BUSY, UPDATE_DESKTOP_NONE,
        UPDATE_DESKTOP_NOT_NEWER, UPDATE_DESKTOP_NO_ROOM,
    };
    if e.code != HostErrorCode::Remote {
        return None;
    }
    let m = e.message.as_str();
    Some(if m.starts_with(UPDATE_DESKTOP_BUSY) {
        HostError::new(HostErrorCode::Busy, desktop_busy(name))
    } else if m.starts_with(UPDATE_DESKTOP_BAD_BUILD) {
        HostError::offline(desktop_bad(name))
    } else if m.starts_with(UPDATE_DESKTOP_NO_ROOM) {
        HostError::offline(desktop_no_room(name))
    } else if m.starts_with(UPDATE_DESKTOP_NOT_NEWER) {
        HostError::invalid(desktop_current(name))
    } else if m.starts_with(UPDATE_DESKTOP_NONE) {
        HostError::invalid(desktop_changed(name))
    } else {
        return None;
    })
}

/// How long a Ring Host may take to download and install the latest release (D5).
const UPDATE_LATEST_WAIT: Duration = Duration::from_secs(150);
/// The same for a machine update (slice 4 amendment 17): the Host first downloads the xshell
/// app (its own deadline is 15 min after the manifest's 2 min), then the Daemon build (2 min),
/// then verifies and prepares both. Longer than all of them together, so a Retry never finds
/// the Host's update slot still held by the request that timed out here.
const MACHINE_UPDATE_WAIT: Duration = Duration::from_secs(22 * 60);

/// How long the asking side waits for a `daemon.update-latest` answer.
fn update_latest_wait(machine: bool) -> Duration {
    if machine {
        MACHINE_UPDATE_WAIT
    } else {
        UPDATE_LATEST_WAIT
    }
}

/// The Daemon refused an update because another one is in progress or still on trial.
fn update_busy(e: &HostError) -> bool {
    e.code == HostErrorCode::Remote
        && (e.message.starts_with(xshell_protocol::msg::STAGE_BUSY)
            || e.message.starts_with(xshell_protocol::msg::UPDATE_ON_TRIAL))
}

/// A failed update from the latest release.
struct ReleaseFailure {
    /// In approved words; the detail goes to the log only.
    error: HostError,
    /// The Host itself is fine and answered that it cannot reach the release server: this
    /// Desktop downloads the signed release build for it and sends it over the link (D13).
    /// Never for "no build" or a build that failed its checks.
    fetch_here: bool,
}

impl ReleaseFailure {
    fn plain(error: HostError) -> Self {
        ReleaseFailure {
            error,
            fetch_here: false,
        }
    }
}

/// A failed `daemon.update-latest` in approved words; the detail goes to the log only.
fn release_failure(name: &str, e: HostError) -> ReleaseFailure {
    use xshell_protocol::msg::{
        UPDATE_LATEST_BAD_BUILD, UPDATE_LATEST_NO_BUILD, UPDATE_LATEST_UNREACHABLE,
    };
    xshell_protocol::diag!(
        "xshell: host {name}: update from the release failed: {}",
        e.message
    );
    let remote = e.code == HostErrorCode::Remote;
    if remote && e.message.starts_with(UPDATE_LATEST_UNREACHABLE) {
        ReleaseFailure {
            error: HostError::offline(release_download_failed(name)),
            fetch_here: true,
        }
    } else if remote && e.message.starts_with(UPDATE_LATEST_NO_BUILD) {
        ReleaseFailure::plain(HostError::offline(RING_NO_BUILD))
    } else if remote && e.message.starts_with(UPDATE_LATEST_BAD_BUILD) {
        ReleaseFailure::plain(HostError::offline(release_bad(name)))
    } else if let Some(d) = desktop_failure(name, &e) {
        ReleaseFailure::plain(d)
    } else if update_busy(&e) {
        ReleaseFailure::plain(HostError::new(HostErrorCode::Busy, ring_busy(name)))
    } else if matches!(e.code, HostErrorCode::Offline | HostErrorCode::Timeout) {
        ReleaseFailure::plain(HostError::offline(ring_offline(name)))
    } else {
        ReleaseFailure::plain(HostError::offline(release_download_failed(name)))
    }
}
/// The hello capability of Daemons that run a [`LaunchSpec`]'s `launchPrefix`.
///
/// [`LaunchSpec`]: xshell_core::launch::LaunchSpec
const LAUNCH_PREFIX_CAPABILITY: &str = "launch.prefix";
/// The hello capability of Daemons that resume an agent session at most once: a `term.open`
/// may set `adoptExisting` and is answered with the Terminal that already runs it.
const OPEN_EXISTING_CAPABILITY: &str = xshell_protocol::cap::TERM_OPEN_EXISTING;
/// The `call` methods a Daemon serves only with capability `file.transfer`.
const FILE_TRANSFER_METHODS: &[&str] = &[
    "file_stat",
    "file_read",
    "make_dir",
    "upload_begin",
    "upload_chunk",
    "upload_commit",
    "upload_abort",
];

/// A Ring alias is access to an identity on this configured route, not unrestricted
/// access to every later Daemon reached by that route.
#[derive(Clone, Copy)]
struct IdentityTarget {
    daemon_key: xshell_protocol::ring::SignKey,
    config_generation: u64,
}
impl IdentityTarget {
    fn matches(
        self,
        config_generation: u64,
        identity: Option<xshell_protocol::ring::SignKey>,
    ) -> bool {
        self.config_generation == config_generation && identity == Some(self.daemon_key)
    }
    fn check(
        self,
        config_generation: u64,
        identity: Option<xshell_protocol::ring::SignKey>,
    ) -> Result<(), HostError> {
        self.matches(config_generation, identity)
            .then_some(())
            .ok_or_else(|| {
                HostError::offline("this Ring alias is not verified on the current Host connection")
            })
    }
}

pub(crate) struct SinkSlot {
    sink: Arc<dyn TermSink>,
    bytes: u64,
    identity: Option<IdentityTarget>,
}

impl SinkSlot {
    fn new(sink: Arc<dyn TermSink>, identity: Option<IdentityTarget>) -> Self {
        Self {
            sink,
            bytes: 0,
            identity,
        }
    }
}

pub(crate) struct Attachment {
    /// Receives output now. `None`: its receiver went away while a replacement is pending.
    sink: Option<SinkSlot>,
    /// A replacement installed before its `term.attach` was sent; it takes over when that
    /// request's reply arrives (output before the reply belongs to the previous attach).
    pending: Option<(u64, SinkSlot)>,
    /// The link generation of the latest attach that was actually sent.
    pub(crate) attached_gen: u64,
    /// The epoch of the latest attach request.
    epoch: u64,
    /// Attach requests (by epoch) awaiting a reply. Lists never prune an attachment with
    /// one in flight.
    inflight: HashSet<u64>,
}

/// Identity of the connection shown when the user confirmed. Never retarget a queued action.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateTarget {
    pub config_generation: u64,
    pub link_generation: u64,
    pub daemon_version: Option<String>,
    pub daemon_build: Option<xshell_protocol::build::BuildId>,
}

/// The connection observed at a Desktop input action; checked before enqueue, never replayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputTarget {
    pub config_generation: u64,
    pub link_generation: u64,
}

pub(crate) struct State {
    pub cfg: HostDefinition,
    pub status: HostStatus,
    published: Option<HostStatus>,
    pub terminals: Option<Vec<TerminalInfo>>,
    /// The generation of the newest link (events of older links are ignored).
    pub gen: u64,
    /// The usable link; always of generation `gen`. Change it only through `set_link`.
    link: Option<Arc<Link>>,
    /// Proof for exactly `gen`, cleared before a different Link can be selected.
    identity: Option<xshell_protocol::ring::SignKey>,
    pub link_closed: bool,
    /// Owner updates this generation's Daemon pushed before the supervisor adopted its link
    /// (the Daemon marks the owner at the hello): delivered once by [`Shared::adopt`],
    /// dropped when the generation closes or a newer one begins.
    owner_pending: Vec<crate::link::OwnerPush>,
    /// Slice 6: agents' Ring operations this generation's Daemon sent before the supervisor
    /// adopted its link, as `owner_pending`.
    ring_pending: Vec<crate::link::RingAdminPush>,
    /// Slice 6 (R1): the nonce issued per operation on this generation's link, until it is
    /// used once or expires. Cleared with the generation.
    ring_nonces: HashMap<Uuid, (String, Instant)>,
    pub close_reason: Option<String>,
    /// The generation of the newest `terminals` list.
    pub list_gen: u64,
    pub atts: HashMap<Uuid, Attachment>,
    epoch: u64,
    /// An upgrade is in progress: phase `upgrading` until connected again.
    pub upgrading: bool,
    /// The Daemon acknowledged `daemon.upgrade`; it must close the link by then.
    pub upgrade_deadline: Option<Instant>,
    /// After an accepted stop, the next usable connection must report the expected version/build.
    pub upgrade_expect: bool,
    pub upgrade_operation: Option<u64>,
    pub upgrade_complete_deadline: Option<Instant>,
    /// A Ring Host update this Desktop sent (S4): the install directory and when. While set,
    /// a reconnect of another build asks the Daemon whether that update was rolled back.
    pub ring_update: Option<(String, Instant)>,
    /// The connected (or last) Daemon offers `daemon.update-latest`: over the Relay it is
    /// offered the latest release, never this Desktop's build (D4). Kept while reconnecting.
    pub release_updates: bool,
    /// The version and build the running update must come back with when it is not this
    /// Desktop's (a release the Host installed, D5).
    /// The version (and, when known, the build) an update must come back on; a Windows owner
    /// update (slice 5) knows only the version: an installer carries no readable stamp.
    pub upgrade_identity: Option<(String, Option<xshell_protocol::build::BuildId>)>,
    /// The Host answered `daemon.update-latest` with "current" while this Desktop's latest
    /// value was `.0` and the Host ran `.1`: while both hold, nothing is offered for it.
    /// Another latest value or another Host version clears it.
    /// `.2`: the xshell app version the Host reported then (slice 4).
    pub release_current: Option<(semver::Version, String, Option<String>)>,
    /// The offered version and Host version a running release update was asked with; a
    /// "current" answer withdraws exactly that offer.
    pub release_asked: Option<(semver::Version, String)>,
    /// What a running release update asked for per part: D13 sends exactly that.
    pub machine_asked: Option<MachineAsk>,
    /// The Ring Host's target triple (`daemon.update-info`), when known.
    pub target: Option<String>,
    /// The link generation whose Daemon accepted this Desktop's registration
    /// (`daemon.desktop-register`, Local Host only). A `desktop.restart` is heard only on it.
    pub desktop_registered: Option<u64>,
    /// The last `daemon.desktop` of a link generation, kept so that its adoption (which runs
    /// after the first list and, over the Relay, a platform probe) does not overwrite a
    /// newer value with the one its hello carried.
    pub desktop_pushed: Option<(u64, Option<String>)>,
}

/// The parts of a release update of a Ring Host (slice 4), as it was asked.
#[derive(Clone, Debug)]
pub(crate) struct MachineAsk {
    /// The release its Daemon is updated to; `None`: the Daemon is current.
    pub daemon: Option<semver::Version>,
    /// The xshell app release its registered app is updated to; `None`: not part of it.
    pub desktop: Option<xshell_release::LatestDesktop>,
    /// The Release Channel the machine's xshell app adopts (this Desktop's), sent with
    /// `daemon.update-machine` only.
    pub adopt: Option<crate::release::Channel>,
}

impl State {
    fn next_epoch(&mut self) -> u64 {
        self.epoch += 1;
        self.epoch
    }

    pub(crate) fn link(&self) -> Option<&Arc<Link>> {
        self.link.as_ref()
    }
}

/// The refusal of `term_attended` for a Daemon without the capability.
pub const ATTENDED_UNSUPPORTED: &str = "this Daemon does not take term.attended";

/// This Desktop process as an attendant (`term.attended`): one id for its lifetime, so the
/// Desktops that share one link to a Host keep separate sets there.
pub fn attendant() -> Uuid {
    static ID: std::sync::OnceLock<Uuid> = std::sync::OnceLock::new();
    *ID.get_or_init(Uuid::new_v4)
}

/// What the sync paths need: the link to enqueue on, or why there is none.
struct Endpoint {
    input_target: InputTarget,
    identity: Option<xshell_protocol::ring::SignKey>,
    completion_attention: bool,
    /// The Daemon of this link takes `term.attended`.
    attended: bool,
    /// The Daemon of this link takes `term.reply`.
    reply: bool,
    link: Option<Arc<Link>>,
    down: HostError,
}

pub(crate) struct Shared {
    pub id: String,
    pub mc: Arc<ManagerConfig>,
    pub st: Mutex<State>,
    pub cv: Condvar,
    /// Set by `kick`; the supervisor polls it (no `State` lock needed to kick).
    pub kick: AtomicBool,
    /// The current transport process (0: none), for tests.
    child_pid: AtomicU32,
    ep: Mutex<Endpoint>,
    relay: Option<crate::ring::dial::RelayDialer>,
    /// Last identity accepted on a current link for this configured target. A contradiction
    /// survives reconnects until new current proof; retarget/reset clears it.
    observed_identity: Mutex<Option<xshell_protocol::ring::SignKey>>,
    /// The last size this Desktop set per Terminal, re-sent after a re-attach.
    sizes: Mutex<HashMap<Uuid, (u16, u16)>>,
    /// The latest status and list, for `snapshot`.
    snap: Mutex<HostSnapshot>,
    hubs: Mutex<HashMap<Uuid, Arc<crate::attachments::Hub>>>,
    direct_viewer: Uuid,
    facade_lock: Mutex<()>,
    /// Keeps this Host registered for a new publish when a release's machine types become
    /// known ([`crate::release::BuildTargets`]); Relay Hosts only.
    republish: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// This is the Local Host ([`crate::Manager::set_local`]): this machine's own Daemon,
    /// reached by the direct dialer. Only its link registers this Desktop's AppImage and is
    /// heard when it says to restart or to adopt a channel (slice 4, amendment 8).
    pub(crate) local_host: AtomicBool,
}

type Callback<T> = Box<dyn FnOnce(T) + Send>;
type Reply = Result<Value, HostError>;

/// Joins the replies of `term.open` and its `term.attach`: (how many arrived, the first).
type Joined = Arc<Mutex<(u8, Option<Reply>)>>;

/// Calls the wrapped callback at most once, whichever path gets there first.
struct Once<T>(Mutex<Option<Callback<T>>>);

impl<T> Once<T> {
    fn new(f: Callback<T>) -> Arc<Self> {
        Arc::new(Self(Mutex::new(Some(f))))
    }
    fn call(&self, v: T) {
        let f = self.0.lock().unwrap().take();
        if let Some(f) = f {
            f(v);
        }
    }
}

fn unusable(st: &State) -> HostError {
    match st.status.status {
        StatusKind::Incompatible => HostError::new(
            HostErrorCode::Incompatible,
            st.status
                .last_error
                .clone()
                .unwrap_or_else(|| "the host's xshelld is incompatible".into()),
        ),
        k => HostError::offline(format!(
            "{} is {}",
            st.cfg.name,
            serde_json::to_value(k)
                .ok()
                .and_then(|v| v.as_str().map(String::from))
                .unwrap_or_default()
        )),
    }
}

/// Take a briefly held lock without ever waiting long: the holders only copy or enqueue.
/// Contention past a few retries reports `busy` instead of blocking the caller.
fn quick<T>(m: &Mutex<T>) -> Result<MutexGuard<'_, T>, HostError> {
    for i in 0..64 {
        match m.try_lock() {
            Ok(g) => return Ok(g),
            Err(TryLockError::Poisoned(p)) => return Ok(p.into_inner()),
            Err(TryLockError::WouldBlock) => {
                if i < 32 {
                    std::hint::spin_loop();
                } else {
                    std::thread::yield_now();
                }
            }
        }
    }
    Err(HostError::busy())
}

/// What happened to an attach request.
enum Done<'a> {
    Ok,
    Err(&'a HostError),
}

impl Shared {
    pub(crate) fn new(cfg: HostConfig, mc: Arc<ManagerConfig>, config_generation: u64) -> Self {
        Self::new_definition(cfg.into(), mc, config_generation)
    }

    fn new_definition(cfg: HostDefinition, mc: Arc<ManagerConfig>, config_generation: u64) -> Self {
        mc.action_targets.register(&cfg.id, config_generation);
        let status = HostStatus::initial(
            &cfg.id,
            &mc.desktop_version,
            mc.desktop_build.clone(),
            config_generation,
        );
        let down = HostError::offline(format!("{} is reconnecting", cfg.name));
        Self {
            observed_identity: Mutex::new(None),
            relay: match &cfg.route {
                HostRoute::Relay(d) => Some(d.clone()),
                _ => None,
            },
            id: cfg.id.clone(),
            mc,
            hubs: Mutex::new(HashMap::new()),
            direct_viewer: Uuid::new_v4(),
            facade_lock: Mutex::new(()),
            republish: Mutex::new(None),
            local_host: AtomicBool::new(false),
            snap: Mutex::new(HostSnapshot {
                status: status.clone(),
                terminals: None,
            }),
            st: Mutex::new(State {
                cfg,
                status,
                published: None,
                terminals: None,
                gen: 0,
                identity: None,
                link: None,
                link_closed: false,
                owner_pending: Vec::new(),
                ring_pending: Vec::new(),
                ring_nonces: HashMap::new(),
                close_reason: None,
                list_gen: 0,
                atts: HashMap::new(),
                epoch: 0,
                upgrading: false,
                upgrade_deadline: None,
                upgrade_expect: false,
                upgrade_operation: None,
                upgrade_complete_deadline: None,
                ring_update: None,
                release_updates: false,
                upgrade_identity: None,
                release_current: None,
                release_asked: None,
                machine_asked: None,
                target: None,
                desktop_registered: None,
                desktop_pushed: None,
            }),
            cv: Condvar::new(),
            kick: AtomicBool::new(false),
            child_pid: AtomicU32::new(0),
            ep: Mutex::new(Endpoint {
                identity: None,
                link: None,
                down,
                completion_attention: false,
                attended: false,
                reply: false,
                input_target: InputTarget {
                    config_generation,
                    link_generation: 0,
                },
            }),
            sizes: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap()
    }

    fn sync_ep(&self, st: &State) {
        let mut ep = self.ep.lock().unwrap();
        ep.link = st.link.clone();
        ep.identity = st.identity;
        ep.input_target = InputTarget {
            config_generation: st.status.config_generation,
            // Adoption exposes this link before publishing its status. The internal
            // generation already identifies it; status may still name its predecessor.
            link_generation: st.gen,
        };
        ep.completion_attention = st
            .status
            .daemon_capabilities
            .iter()
            .any(|c| c == xshell_protocol::cap::TERM_COMPLETION_ATTENTION);
        ep.attended = st
            .status
            .daemon_capabilities
            .iter()
            .any(|c| c == xshell_protocol::cap::TERM_ATTENDED);
        ep.reply = st
            .status
            .daemon_capabilities
            .iter()
            .any(|c| c == xshell_protocol::cap::TERM_REPLY);
        ep.down = unusable(st);
    }

    /// The only way the usable link changes, so the sync paths see it too.
    pub(crate) fn set_link(&self, st: &mut State, link: Option<Arc<Link>>) {
        st.link = link;
        self.sync_ep(st);
    }

    /// Emit the status if it changed since the last emit.
    pub(crate) fn publish(&self, st: &mut State) {
        // Over the Relay a Daemon that updates itself (`daemon.update-latest`) is offered
        // only a release (D4, ADR-0022), one older than that nothing (D21). Every other Host
        // is offered this Desktop's version when it runs an older one.
        // Slice 5: a Windows machine whose owning Desktop updates it is offered its
        // channel's installer on any route.
        let owner = crate::status::owner_updatable(&st.status.daemon_capabilities);
        let release_route = self.relay.is_some() || owner;
        let release_capable = release_route && st.release_updates;
        let target = if release_capable {
            self.release_offer(st)
        } else {
            None
        };
        let offered_version = target.as_ref().map(|t| t.version.clone());
        let includes_desktop = target.as_ref().is_some_and(|t| t.desktop.is_some());
        if let Some(c) = &st.release_current {
            let still = offered_version.as_ref() == Some(&c.0)
                && st.status.daemon_version.as_deref() == Some(c.1.as_str())
                && st.status.installed_desktop_version == c.2;
            if !still {
                st.release_current = None;
            }
        }
        let withdrawn = release_capable
            && crate::version::release_withdrawn(
                st.release_current.as_ref(),
                offered_version.as_ref(),
                st.status.daemon_version.as_deref().unwrap_or(""),
                st.status.installed_desktop_version.as_deref(),
            );
        let offered = if release_route {
            offered_version.filter(|_| !withdrawn).map(|v| {
                (
                    crate::status::UpdateAction::Update,
                    v.to_string(),
                    crate::status::UpdateSource::Release,
                )
            })
        } else {
            st.status
                .daemon_version
                .as_deref()
                .and_then(|v| crate::version::offered_update(&self.mc.desktop_version, v))
        };
        if release_capable && st.status.usable() {
            st.status.set_kind(match &offered {
                Some(_) => StatusKind::UpgradePending,
                None => StatusKind::Connected,
            });
        }
        let (action, version, source) = match offered {
            Some((a, v, s)) => (Some(a), Some(v), Some(s)),
            None => (None, None, None),
        };
        st.status.update_includes_desktop = includes_desktop && action.is_some();
        st.status.update_action = action;
        st.status.update_version = version;
        st.status.update_source = source;
        if st.status.route_update_unavailable.is_some() {
            st.status.update_action = None;
            st.status.update_version = None;
            st.status.update_source = None;
            st.status.update_includes_desktop = false;
        }
        if st.published.as_ref() != Some(&st.status) {
            st.published = Some(st.status.clone());
            self.snap.lock().unwrap().status = st.status.clone();
            self.sync_ep(st);
            self.mc.observer.status(&st.status);
        }
    }

    pub(crate) fn snapshot(&self) -> HostSnapshot {
        self.snap.lock().unwrap().clone()
    }

    /// The update a release-capable Ring Host is offered and the channel its request names
    /// ([`crate::version::machine_target`]): its Daemon per the Host's machine type, so a
    /// dev build without one for it is never offered (amendment 13), and with
    /// `daemon.update-machine` its registered xshell app too (slice 4). A Host whose type is
    /// unknown is offered what it gets on stable, and no xshell app.
    pub(crate) fn release_offer(&self, st: &State) -> Option<crate::version::MachineTarget> {
        let daemon = st.status.daemon_version.as_deref()?;
        let has = |cap: &str| st.status.daemon_capabilities.iter().any(|c| c == cap);
        let latest = self.mc.latest_releases();
        if crate::status::owner_updatable(&st.status.daemon_capabilities) {
            // Slice 5: its xshell is its Daemon's version (`Hello.desktop` says so too).
            let installed = st
                .status
                .installed_desktop_version
                .as_deref()
                .unwrap_or(daemon);
            return crate::version::owner_target(&latest, installed);
        }
        let platform = st
            .target
            .as_deref()
            .is_some_and(crate::release::desktop_platform);
        crate::version::machine_target(
            &latest,
            has(xshell_protocol::cap::DAEMON_UPDATE_CHANNEL),
            has(xshell_protocol::cap::DAEMON_UPDATE_MACHINE),
            daemon,
            st.status.installed_desktop_version.as_deref(),
            |v| match st.target.as_deref() {
                Some(t) => self.mc.has_build(v, t),
                None => Some(false),
            },
            |ch| latest.desktop(ch).map(|d| (d.version.clone(), platform)),
        )
    }

    /// Start a new link generation: everything from older links is ignored from now on.
    pub(crate) fn begin_link(&self, child_pid: Option<u32>) -> u64 {
        let mut st = self.lock();
        st.gen += 1;
        st.identity = None;
        self.set_link(&mut st, None);
        for hub in self.hubs.lock().unwrap().values() {
            hub.reset_for_generation(st.gen);
        }
        st.link_closed = false;
        st.owner_pending.clear();
        st.ring_pending.clear();
        st.ring_nonces.clear();
        st.close_reason = None;
        self.child_pid
            .store(child_pid.unwrap_or(0), Ordering::SeqCst);
        st.gen
    }

    pub(crate) fn observe_identity(
        self: &Arc<Self>,
        gen: u64,
        key: xshell_protocol::ring::SignKey,
    ) -> bool {
        let mut st = self.lock();
        if st.gen != gen || st.link_closed || st.link().is_none_or(|link| link.is_closed()) {
            return false;
        }
        *self.observed_identity.lock().unwrap() = Some(key);
        if st.identity.is_some_and(|previous| previous != key) {
            for hub in self.hubs.lock().unwrap().values() {
                hub.generation_reset();
            }
        }
        st.identity = Some(key);
        self.sync_ep(&st);
        for hub in self.hubs.lock().unwrap().values() {
            hub.refresh_proof();
        }
        if let Some(link) = st.link().cloned() {
            if self.reattach_locked(&mut st, gen, &link) > 0 {
                // Adoption may have skipped these while identity was unknown. Reuse the
                // supervisor's bounded retry loop if proof arrives under queue pressure.
                self.kick.store(true, Ordering::SeqCst);
                self.cv.notify_all();
            }
        }
        true
    }

    pub(crate) fn events(self: &Arc<Self>, gen: u64) -> Arc<dyn LinkEvents> {
        Arc::new(LinkObs {
            sh: Arc::downgrade(self),
            gen,
        })
    }

    pub(crate) fn wait_first_list(&self, gen: u64, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut st = self.lock();
        loop {
            if st.list_gen == gen {
                return true;
            }
            if st.gen != gen || st.link_closed || !st.cfg.authorized() {
                return false;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            st = self.cv.wait_timeout(st, left).unwrap().0;
        }
    }

    /// Make `link` (generation `gen`) the usable one: re-attach every attachment the list
    /// still has, then let `set` publish the status, all in one critical section. Returns
    /// how many attachments could not be sent yet (queue full), or `None` when a newer
    /// generation exists or the link already closed.
    pub(crate) fn adopt(
        self: &Arc<Self>,
        gen: u64,
        link: &Arc<Link>,
        set: impl FnOnce(&mut State),
    ) -> Option<usize> {
        let mut st = self.lock();
        if st.gen != gen || st.link_closed || !st.cfg.authorized() {
            return None;
        }
        self.set_link(&mut st, Some(link.clone()));
        for hub in self.hubs.lock().unwrap().values() {
            hub.refresh_proof();
        }
        let listed: HashSet<Uuid> = st
            .terminals
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|i| i.terminal)
            .collect();
        st.atts.retain(|t, _| listed.contains(t));
        let left = self.reattach_locked(&mut st, gen, link);
        set(&mut st);
        st.status.link_generation = gen;
        self.publish(&mut st);
        self.cv.notify_all();
        let pending = std::mem::take(&mut st.owner_pending);
        let ring_pending = std::mem::take(&mut st.ring_pending);
        let owner_link = self.local_host.load(Ordering::SeqCst) && self.relay.is_none();
        drop(st);
        if owner_link {
            for push in pending {
                self.dispatch_owner(link, push);
            }
            for push in ring_pending {
                self.dispatch_ring_admin(gen, link, push);
            }
        }
        Some(left)
    }

    /// Slice 6: an agent's Ring operation from this machine's own Daemon on `link` (of
    /// generation `gen`). A nonce is issued here, once per operation; a request is handed
    /// to the observer only with the nonce issued for its op on this generation, which is
    /// used up (R1: the observer then verifies the Daemon's signature over it).
    fn dispatch_ring_admin(&self, gen: u64, link: &Arc<Link>, push: crate::link::RingAdminPush) {
        use xshell_protocol::ring_admin::{RingAdminOutcome, NONCE_TTL_MS};
        let now = Instant::now();
        match push {
            crate::link::RingAdminPush::Nonce { op } => {
                let nonce = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
                {
                    let mut st = self.lock();
                    if st.gen != gen {
                        return;
                    }
                    st.ring_nonces.retain(|_, (_, at)| {
                        now.duration_since(*at) < Duration::from_millis(NONCE_TTL_MS)
                    });
                    if st.ring_nonces.len() >= RING_NONCES_MAX || st.ring_nonces.contains_key(&op) {
                        return;
                    }
                    st.ring_nonces.insert(op, (nonce.clone(), now));
                }
                crate::manager::RingAdminCall::send_result(
                    Arc::downgrade(link),
                    op,
                    RingAdminOutcome::Nonce { nonce },
                );
            }
            crate::link::RingAdminPush::Request { op, request, auth } => {
                let issued = {
                    let mut st = self.lock();
                    if st.gen != gen {
                        return;
                    }
                    st.ring_nonces.remove(&op)
                };
                let fresh = issued.is_some_and(|(n, at)| {
                    n == auth.nonce && now.duration_since(at) < Duration::from_millis(NONCE_TTL_MS)
                });
                if !fresh {
                    xshell_protocol::diag!(
                        "xshell: host {}: ignored a Ring request without a nonce of this link",
                        self.id
                    );
                    return;
                }
                let call =
                    crate::manager::RingAdminCall::new(Arc::downgrade(link), op, request, auth);
                self.mc.observer.ring_admin(call);
            }
        }
    }

    /// Hand owner update `push` to the Desktop; its answers go back on `link`.
    fn dispatch_owner(&self, link: &Arc<Link>, push: crate::link::OwnerPush) {
        let weak = Arc::downgrade(link);
        let answer: crate::manager::OwnerAnswer = Arc::new(move |reply| {
            if let Some(link) = weak.upgrade() {
                let msg = match reply {
                    crate::manager::OwnerReply::Result { op, outcome } => {
                        ClientMsg::DesktopUpdateResult { op, outcome }
                    }
                    crate::manager::OwnerReply::Ack { op } => ClientMsg::DesktopUpdateAck { op },
                };
                let _ = link.request(
                    msg,
                    Duration::from_secs(30),
                    Box::new(|r| {
                        if let Err(e) = r {
                            xshell_protocol::diag!(
                                "xshell: the Daemon refused an update result: {}",
                                e.message
                            );
                        }
                    }),
                );
            }
        });
        self.mc.observer.owner_update(push, answer);
    }

    /// Send `term.attach` (and the remembered size) for every attachment not yet attached
    /// on `gen`. An attachment counts as attached only once its request is enqueued; the
    /// ones refused (queue full) are left for a retry. Returns how many are left.
    pub(crate) fn reattach_locked(
        self: &Arc<Self>,
        st: &mut State,
        gen: u64,
        link: &Arc<Link>,
    ) -> usize {
        if st.gen != gen {
            return 0;
        }
        let mut left = 0;
        let ids: Vec<Uuid> = st.atts.keys().copied().collect();
        for t in ids {
            let desired = st
                .atts
                .get(&t)
                .and_then(|a| a.pending.as_ref().map(|p| &p.1).or(a.sink.as_ref()));
            if desired.is_none_or(|slot| {
                !slot.sink.can_reattach()
                    || slot.identity.is_some_and(|target| {
                        !target.matches(st.status.config_generation, st.identity)
                    })
            }) {
                continue;
            }
            match st.atts.get_mut(&t) {
                // An explicit attach on this link already replayed into the newest sink.
                None => continue,
                Some(a) if a.attached_gen == gen => continue,
                // Requests of older links can no longer complete (they are fenced).
                Some(a) => a.inflight.clear(),
            }
            if let Some(slot) = st
                .atts
                .get(&t)
                .and_then(|a| a.pending.as_ref().map(|p| &p.1).or(a.sink.as_ref()))
            {
                slot.sink.reset_for_generation(gen);
            }
            let epoch = st.next_epoch();
            let sh = Arc::downgrade(self);
            let w: Waiter = Box::new(move |r| {
                if let Some(sh) = sh.upgrade() {
                    sh.attach_done(t, epoch, gen, done_of(&r), attach_size(&r));
                }
            });
            match link.request(
                ClientMsg::TermAttach { terminal: t },
                self.mc.term_timeout,
                w,
            ) {
                Ok(()) => {
                    let a = st.atts.get_mut(&t).expect("listed");
                    // The superseded attach intent of an old link takes over now: nothing
                    // reaches this Terminal on the new link before this request's reply.
                    if let Some((_, p)) = a.pending.take() {
                        a.sink = Some(p);
                    }
                    a.attached_gen = gen;
                    a.epoch = epoch;
                    a.inflight.insert(epoch);
                    let size = a
                        .sink
                        .as_ref()
                        .and_then(|slot| slot.sink.reattach_size())
                        .unwrap_or_else(|| self.sizes.lock().unwrap().get(&t).copied());
                    if let Some((cols, rows)) = size {
                        let _ = link.notify(ClientMsg::TermResize {
                            terminal: t,
                            cols,
                            rows,
                        });
                    }
                }
                Err(_) => left += 1,
            }
        }
        left
    }

    /// An attach request finished. Only the request it belongs to, on the link generation
    /// it was sent on, may change anything. A reply promotes its pending sink; a refusal
    /// from the Daemon rolls it back; a timeout on a live link is ambiguous (the late reply
    /// would be dropped), so the link is closed and the reconnect re-attaches everything.
    /// `size`: the PTY size the attach `res` carried; told to the sink now in place when the
    /// Daemon sends `term.size` to this Desktop (else nothing would follow a change).
    fn attach_done(&self, t: Uuid, epoch: u64, gen: u64, done: Done<'_>, size: Option<(u16, u16)>) {
        let closing = {
            let mut st = self.lock();
            if st.gen != gen {
                return;
            }
            let desired = st
                .atts
                .get(&t)
                .and_then(|a| a.pending.as_ref().map(|p| &p.1).or(a.sink.as_ref()));
            if desired.is_some_and(|slot| {
                slot.identity
                    .is_some_and(|target| !target.matches(st.status.config_generation, st.identity))
            }) {
                return;
            }
            let Some(a) = st.atts.get_mut(&t) else {
                return;
            };
            if !a.inflight.remove(&epoch) {
                return;
            }
            let pending_is_ours = a.pending.as_ref().map(|p| p.0) == Some(epoch);
            match done {
                Done::Ok => {
                    if pending_is_ours {
                        a.sink = a.pending.take().map(|p| p.1);
                    }
                    let sizes = st
                        .status
                        .daemon_capabilities
                        .iter()
                        .any(|c| c == xshell_protocol::cap::TERM_SIZE_DESKTOP);
                    if let (true, Some((cols, rows)), Some(slot)) =
                        (sizes, size, st.atts.get(&t).and_then(|a| a.sink.as_ref()))
                    {
                        slot.sink.size(cols, rows);
                    }
                    None
                }
                Done::Err(e) if e.code == HostErrorCode::Remote => {
                    if pending_is_ours {
                        a.pending = None;
                    }
                    let orphan = a.sink.is_none() && a.pending.is_none();
                    if orphan || (!pending_is_ours && a.epoch == epoch) {
                        Self::detach_locked(&mut st, t, &self.sizes);
                    }
                    None
                }
                Done::Err(e) if e.code == HostErrorCode::Timeout => {
                    let link = st.link.take();
                    self.sync_ep(&st);
                    st.link_closed = true;
                    st.close_reason = Some("term.attach timed out; reconnecting".into());
                    self.cv.notify_all();
                    link
                }
                Done::Err(_) => None,
            }
        };
        if let Some(l) = closing {
            l.close();
        }
    }

    fn usable_link(st: &State) -> Result<(Arc<Link>, u64), HostError> {
        if !st.cfg.authorized() {
            return Err(HostError::offline("the Ring Host authorization changed"));
        }
        match &st.link {
            Some(l) if !l.is_closed() => Ok((l.clone(), st.gen)),
            _ => Err(unusable(st)),
        }
    }

    /// Install `sink` for `t` and send `term.attach`, under the caller's lock.
    fn begin_attach(
        self: &Arc<Self>,
        st: &mut State,
        (link, gen): (&Arc<Link>, u64),
        (t, sink): (Uuid, Arc<dyn TermSink>),
        identity: Option<IdentityTarget>,
        done: Callback<Reply>,
    ) -> Result<(), HostError> {
        let epoch = st.next_epoch();
        let fresh = !st.atts.contains_key(&t);
        if fresh {
            st.atts.insert(
                t,
                Attachment {
                    sink: Some(SinkSlot::new(sink, identity)),
                    pending: None,
                    attached_gen: gen,
                    epoch,
                    inflight: HashSet::from([epoch]),
                },
            );
        } else {
            let a = st.atts.get_mut(&t).expect("exists");
            a.pending = Some((epoch, SinkSlot::new(sink, identity)));
            a.attached_gen = gen;
            a.epoch = epoch;
            a.inflight.insert(epoch);
        }
        let sh = Arc::downgrade(self);
        let w: Waiter = Box::new(move |r| {
            if let Some(sh) = sh.upgrade() {
                sh.attach_done(t, epoch, gen, done_of(&r), attach_size(&r));
            }
            done(r);
        });
        let sent = link.request(
            ClientMsg::TermAttach { terminal: t },
            self.mc.term_timeout,
            w,
        );
        if sent.is_err() {
            // Not sent: undo exactly what this call installed.
            if fresh {
                st.atts.remove(&t);
            } else if let Some(a) = st.atts.get_mut(&t) {
                a.inflight.remove(&epoch);
                if a.pending.as_ref().map(|p| p.0) == Some(epoch) {
                    a.pending = None;
                }
            }
        }
        sent
    }

    fn detach_locked(st: &mut State, t: Uuid, sizes: &Mutex<HashMap<Uuid, (u16, u16)>>) {
        if st.atts.remove(&t).is_some() {
            sizes.lock().unwrap().remove(&t);
            if let Some(l) = &st.link {
                let _ = l.notify(ClientMsg::TermDetach { terminal: t });
            }
        }
    }
}

/// The PTY size an attach `res` carries (`{exitCode, cols, rows}`), if any.
fn attach_size(r: &Result<Value, HostError>) -> Option<(u16, u16)> {
    let v = r.as_ref().ok()?;
    let dim = |k: &str| v.get(k)?.as_u64().and_then(|n| u16::try_from(n).ok());
    Some((dim("cols")?, dim("rows")?))
}

fn done_of(r: &Result<Value, HostError>) -> Done<'_> {
    match r {
        Ok(_) => Done::Ok,
        Err(e) => Done::Err(e),
    }
}

/// Link events for one generation; anything from a link that is no longer current is
/// dropped here (generation fencing).
struct LinkObs {
    sh: Weak<Shared>,
    gen: u64,
}

impl LinkEvents for LinkObs {
    fn output(&self, t: Uuid, data: &[u8]) {
        let Some(sh) = self.sh.upgrade() else { return };
        let mut st = sh.lock();
        if st.gen != self.gen {
            return;
        }
        let config_generation = st.status.config_generation;
        let identity = st.identity;
        let Some(a) = st.atts.get_mut(&t) else {
            return;
        };
        let Some(slot) = a.sink.as_mut() else {
            // The previous sink is retired and the replacement's reply has not arrived:
            // this output belongs to the previous attach.
            return;
        };
        if slot
            .identity
            .is_some_and(|target| !target.matches(config_generation, identity))
        {
            return;
        }
        if slot.sink.data(data) {
            slot.bytes += data.len() as u64;
        } else if a.pending.is_some() {
            // Retire only the gone receiver; the pending replacement stays and takes over
            // when its reply arrives (the reader handles both, in wire order).
            a.sink = None;
        } else {
            Shared::detach_locked(&mut st, t, &sh.sizes);
        }
    }

    fn terminals(&self, list: Vec<TerminalInfo>) {
        let Some(sh) = self.sh.upgrade() else { return };
        let mut st = sh.lock();
        if st.gen != self.gen {
            return;
        }
        let listed: HashSet<Uuid> = list.iter().map(|i| i.terminal).collect();
        st.atts
            .retain(|t, a| listed.contains(t) || !a.inflight.is_empty());
        sh.mc.observer.terminals(&sh.id, &list);
        sh.snap.lock().unwrap().terminals = Some(list.clone());
        st.terminals = Some(list);
        st.list_gen = self.gen;
        sh.cv.notify_all();
    }

    fn open_url(&self, t: Uuid, url: String) {
        let Some(sh) = self.sh.upgrade() else { return };
        if sh.lock().gen != self.gen {
            return;
        }
        sh.mc.observer.open_url(&sh.id, t, &url);
    }

    fn desktop_version(&self, version: Option<String>) {
        let Some(sh) = self.sh.upgrade() else { return };
        let mut st = sh.lock();
        if st.gen != self.gen {
            return;
        }
        st.desktop_pushed = Some((self.gen, version.clone()));
        st.status.installed_desktop_version = version;
        sh.publish(&mut st);
    }

    fn desktop_restart(&self, channel: Option<String>) {
        let Some(sh) = self.sh.upgrade() else { return };
        // Amendment 8: heard only from this machine's own Daemon, on the link that accepted
        // this Desktop's registration. The same message from any other Host (over the Ring
        // or an SSH route) is ignored.
        let heard = {
            let st = sh.lock();
            st.gen == self.gen
                && sh.local_host.load(Ordering::SeqCst)
                && sh.relay.is_none()
                && st.desktop_registered == Some(self.gen)
        };
        if !heard {
            xshell_protocol::diag!(
                "xshell: host {}: ignored a restart request that did not come from this machine's own registered Daemon link",
                sh.id
            );
            return;
        }
        let channel = channel.as_deref().and_then(crate::release::Channel::parse);
        sh.mc.observer.desktop_restart(channel);
    }

    fn owner_update(&self, push: crate::link::OwnerPush) {
        let Some(sh) = self.sh.upgrade() else {
            xshell_protocol::diag!(
                "xshell: an owner update request arrived for a host that is gone"
            );
            return;
        };
        xshell_protocol::diag!("xshell: host {}: owner update request received", sh.id);
        // Amendment 8 (slice 4) for owner updates: only this machine's own Daemon, on the
        // current Local Host link. The same message over the Ring or SSH is ignored. The
        // Daemon may push before the supervisor adopted this generation's link: held until
        // then (delivered once by `adopt`).
        let link = {
            let mut st = sh.lock();
            let ours =
                st.gen == self.gen && sh.local_host.load(Ordering::SeqCst) && sh.relay.is_none();
            match st.link().cloned() {
                Some(link) if ours => Some(link),
                None if ours && !st.link_closed => {
                    if st.owner_pending.len() < OWNER_PENDING_MAX {
                        st.owner_pending.push(push);
                    }
                    return;
                }
                _ => None,
            }
        };
        let Some(link) = link else {
            xshell_protocol::diag!(
                "xshell: host {}: ignored an update request that did not come from this machine's own Daemon",
                sh.id
            );
            return;
        };
        sh.dispatch_owner(&link, push);
    }

    fn ring_admin(&self, push: crate::link::RingAdminPush) {
        let Some(sh) = self.sh.upgrade() else { return };
        // Only this machine's own Daemon, on the current Local Host link: the same message
        // over the Ring or SSH is ignored. Held until the link is adopted.
        let link = {
            let mut st = sh.lock();
            let ours =
                st.gen == self.gen && sh.local_host.load(Ordering::SeqCst) && sh.relay.is_none();
            match st.link().cloned() {
                Some(link) if ours => Some(link),
                None if ours && !st.link_closed => {
                    if st.ring_pending.len() < RING_PENDING_MAX {
                        st.ring_pending.push(push);
                    }
                    return;
                }
                _ => None,
            }
        };
        let Some(link) = link else {
            xshell_protocol::diag!(
                "xshell: host {}: ignored a Ring request that did not come from this machine's own Daemon",
                sh.id
            );
            return;
        };
        sh.dispatch_ring_admin(self.gen, &link, push);
    }

    fn term_exit(&self, t: Uuid, code: i32) {
        let Some(sh) = self.sh.upgrade() else { return };
        let st = sh.lock();
        if st.gen != self.gen {
            return;
        }
        // The Terminal stays listed, so the attachment stays too.
        if let Some(Some(s)) = st.atts.get(&t).map(|a| a.sink.as_ref()) {
            if s.identity
                .is_none_or(|target| target.matches(st.status.config_generation, st.identity))
            {
                s.sink.exit(code, s.bytes);
            }
        }
    }

    fn term_size(&self, t: Uuid, cols: u16, rows: u16) {
        let Some(sh) = self.sh.upgrade() else { return };
        let st = sh.lock();
        if st.gen != self.gen {
            return;
        }
        if let Some(Some(s)) = st.atts.get(&t).map(|a| a.sink.as_ref()) {
            if s.identity
                .is_none_or(|target| target.matches(st.status.config_generation, st.identity))
            {
                s.sink.size(cols, rows);
            }
        }
    }

    fn closed(&self, why: String) {
        let Some(sh) = self.sh.upgrade() else { return };
        let mut st = sh.lock();
        if st.gen != self.gen {
            return;
        }
        st.link_closed = true;
        st.owner_pending.clear();
        st.ring_pending.clear();
        st.ring_nonces.clear();
        st.close_reason = Some(why);
        sh.set_link(&mut st, None);
        sh.cv.notify_all();
    }
}

struct Running {
    cancel: CancelToken,
    join: JoinHandle<()>,
}

struct IdentityAccess {
    owner: Arc<HostHandle>,
    target: IdentityTarget,
}

/// Host access. The canonical instance owns its supervisor; an identity-bound alias view
/// shares its State and owner lifetime, but carries its own immutable admission target.
/// Replacing a configuration restarts the canonical supervisor, not its alias views.
pub struct HostHandle {
    pub(crate) sh: Arc<Shared>,
    identity_access: Option<IdentityAccess>,
    generation_access: Option<InputTarget>,
    run: Mutex<Option<Running>>,
    /// Shut down for good: `start` does nothing any more.
    retired: AtomicBool,
}

/// A `term.open` reply; an older Daemon's `{pid}` (or anything unexpected) reads as a
/// started Terminal with that pid.
fn open_reply(v: &Value) -> OpenReply {
    serde_json::from_value(v.clone()).unwrap_or_else(|_| OpenReply {
        pid: opt_u32(v, "pid"),
        ..OpenReply::default()
    })
}

fn opt_u32(v: &Value, k: &str) -> Option<u32> {
    v.get(k).and_then(Value::as_u64).map(|n| n as u32)
}

impl HostHandle {
    pub(crate) fn new(cfg: HostConfig, mc: Arc<ManagerConfig>, config_generation: u64) -> Self {
        Self {
            sh: Arc::new(Shared::new(cfg, mc, config_generation)),
            identity_access: None,
            generation_access: None,
            run: Mutex::new(None),
            retired: AtomicBool::new(false),
        }
    }

    /// An identity-bound view shares the owner Link/attachments, never another supervisor.
    pub(crate) fn for_identity(
        owner: Arc<Self>,
        daemon_key: xshell_protocol::ring::SignKey,
    ) -> Arc<Self> {
        let config_generation = owner.sh.ep.lock().unwrap().input_target.config_generation;
        Arc::new(Self {
            sh: owner.sh.clone(),
            identity_access: Some(IdentityAccess {
                owner,
                target: IdentityTarget {
                    daemon_key,
                    config_generation,
                },
            }),
            generation_access: None,
            run: Mutex::new(None),
            retired: AtomicBool::new(true),
        })
    }

    /// The connection an input sent now would be bound to (its configuration and the
    /// newest link attempt).
    pub(crate) fn input_target(&self) -> InputTarget {
        self.sh.ep.lock().unwrap().input_target
    }

    /// Whether a Kick through this view may reach its Host. A Kick names no connection, so
    /// a newer link attempt is fine, but an identity-bound view (a configured
    /// representative of a Ring alias) refuses while its endpoint currently proves another
    /// Daemon or its configuration changed. An unproven link (`identity` unknown) is
    /// allowed: retrying is how it gets proven.
    pub(crate) fn kick_admitted(&self) -> Result<(), HostError> {
        let Some(target) = self.identity_target() else {
            return Ok(());
        };
        let ep = self.sh.ep.lock().unwrap();
        if ep.input_target.config_generation != target.config_generation
            || ep.identity.is_some_and(|key| key != target.daemon_key)
        {
            return Err(HostError::offline(
                "this Ring alias is not verified on the current Host connection",
            ));
        }
        Ok(())
    }

    /// A dispatch view checks the expected connection under the actual admission lock.
    pub(crate) fn for_generation(
        owner: Arc<Self>,
        target: InputTarget,
    ) -> Result<Arc<Self>, HostError> {
        // Refuse a guessed future target before it can escape the broker's resolution
        // admission. Every later enqueue still rechecks this exact connection.
        if owner.sh.ep.lock().unwrap().input_target != target {
            return Err(HostError::offline("the broker connection changed"));
        }
        Ok(Arc::new(Self {
            sh: owner.sh.clone(),
            identity_access: owner.identity_access.as_ref().map(|access| IdentityAccess {
                owner: access.owner.clone(),
                target: access.target,
            }),
            generation_access: Some(target),
            run: Mutex::new(None),
            retired: AtomicBool::new(true),
        }))
    }

    fn identity_target(&self) -> Option<IdentityTarget> {
        self.identity_access.as_ref().map(|access| access.target)
    }

    fn usable_link(&self, st: &State) -> Result<(Arc<Link>, u64), HostError> {
        if let Some(target) = self.identity_target() {
            target.check(st.status.config_generation, st.identity)?;
        }
        if self.generation_access.is_some_and(|target| {
            target.config_generation != st.status.config_generation
                || target.link_generation != st.gen
        }) {
            return Err(HostError::offline("the broker connection changed"));
        }
        Shared::usable_link(st)
    }

    fn usable_endpoint(&self, ep: &Endpoint) -> Result<Arc<Link>, HostError> {
        if self
            .generation_access
            .is_some_and(|target| target != ep.input_target)
        {
            return Err(HostError::offline("the broker connection changed"));
        }
        if let Some(target) = self.identity_target() {
            target.check(ep.input_target.config_generation, ep.identity)?;
        }
        if self
            .sh
            .relay
            .as_ref()
            .is_some_and(|dialer| !dialer.authorized())
        {
            return Err(HostError::offline("the Ring Host authorization changed"));
        }
        match &ep.link {
            Some(link) if !link.is_closed() => Ok(link.clone()),
            _ => Err(ep.down.clone()),
        }
    }

    /// Start the supervisor. Takes no `State` lock (a blocked sink cannot delay it).
    pub(crate) fn start(&self) {
        let mut run = self.run.lock().unwrap();
        if self.retired.load(Ordering::SeqCst) || run.is_some() {
            return;
        }
        let cancel = CancelToken::new();
        let sh = self.sh.clone();
        let c = cancel.clone();
        let join = std::thread::Builder::new()
            .name(format!("host-{}", self.sh.id))
            .spawn(move || crate::supervisor::run(sh, c))
            .expect("spawn supervisor");
        *run = Some(Running { cancel, join });
    }

    /// Never start again (manager shutdown).
    pub(crate) fn retire(&self) {
        self.retired.store(true, Ordering::SeqCst);
    }

    /// Cancel the supervisor (killing its children); the caller joins. Needs no lock a
    /// delivery callback could hold: the supervisor polls the token.
    pub(crate) fn stop_begin(&self) -> Option<JoinHandle<()>> {
        let r = self.run.lock().unwrap().take()?;
        r.cancel.cancel();
        if let Ok(_st) = self.sh.st.try_lock() {
            self.sh.cv.notify_all();
        }
        Some(r.join)
    }

    /// The running supervisor's token, for helper work such as the upgrade kill script.
    fn cancel_token(&self) -> CancelToken {
        if let Some(access) = &self.identity_access {
            return access.owner.cancel_token();
        }
        self.run
            .lock()
            .unwrap()
            .as_ref()
            .map(|r| r.cancel.clone())
            .unwrap_or_default()
    }

    /// After a stop: take the new configuration, fence the old links, keep attachments.
    pub(crate) fn reset(&self, cfg: HostConfig, config_generation: u64) {
        self.sh
            .mc
            .action_targets
            .register(&self.sh.id, config_generation);
        let closing = {
            let mut st = self.sh.lock();
            st.gen += 1;
            let link = st.link.take();
            st.cfg = cfg.into();
            st.identity = None;
            *self.sh.observed_identity.lock().unwrap() = None;
            st.terminals = None;
            st.list_gen = 0;
            st.link_closed = false;
            st.close_reason = None;
            self.sh.child_pid.store(0, Ordering::SeqCst);
            st.upgrading = false;
            st.upgrade_deadline = None;
            st.upgrade_expect = false;
            st.upgrade_identity = None;
            st.release_updates = false;
            st.release_current = None;
            st.release_asked = None;
            st.upgrade_operation = None;
            st.upgrade_complete_deadline = None;
            self.sh.kick.store(false, Ordering::SeqCst);
            for a in st.atts.values_mut() {
                a.attached_gen = 0;
                a.inflight.clear();
            }
            st.status = HostStatus::initial(
                &self.sh.id,
                &self.sh.mc.desktop_version,
                self.sh.mc.desktop_build.clone(),
                config_generation,
            );
            self.sh.snap.lock().unwrap().terminals = None;
            self.sh.publish(&mut st);
            link
        };
        if let Some(l) = closing {
            l.close();
        }
    }

    pub fn id(&self) -> &str {
        &self.sh.id
    }

    /// Saved/configured route only; discovered Relay Hosts have no SSH configuration.
    pub fn saved_config(&self) -> Option<HostConfig> {
        self.sh.lock().cfg.configured().cloned()
    }

    pub fn display_name(&self) -> String {
        self.sh.lock().cfg.name.clone()
    }

    pub(crate) fn allows_ring_identity(&self, key: &xshell_protocol::ring::SignKey) -> bool {
        self.sh
            .observed_identity
            .lock()
            .unwrap()
            .is_none_or(|observed| observed == *key)
    }

    pub(crate) fn relay_route(&self) -> Option<crate::ring::dial::RelayDialer> {
        self.sh.relay.clone()
    }

    pub(crate) fn new_relay(
        dialer: crate::ring::dial::RelayDialer,
        mc: Arc<ManagerConfig>,
        generation: u64,
    ) -> Self {
        let sh = Shared::new_definition(
            HostDefinition {
                id: dialer.host.id(),
                name: dialer.host.name.clone(),
                route: HostRoute::Relay(dialer),
            },
            mc,
            generation,
        );
        let sh = Arc::new(sh);
        let weak = Arc::downgrade(&sh);
        let handle = sh.mc.build_targets.register(Box::new(move || {
            if let Some(sh) = weak.upgrade() {
                let mut st = sh.lock();
                sh.publish(&mut st);
            }
        }));
        *sh.republish.lock().unwrap() = Some(handle);
        Self {
            sh,
            identity_access: None,
            generation_access: None,
            run: Mutex::new(None),
            retired: AtomicBool::new(false),
        }
    }

    /// The Desktop refreshed the latest release (`changed`: to another value). A withdrawal
    /// after a "current" answer lasts until such a refresh: it is cleared, and the status
    /// emitted again when it changed or a withdrawal was cleared.
    pub(crate) fn latest_refreshed(&self, changed: bool) {
        let mut st = self.sh.lock();
        let had = st.release_current.take().is_some();
        if changed || had {
            self.sh.publish(&mut st);
        }
    }

    pub(crate) fn set_display(&self, cfg: HostConfig) {
        self.sh.lock().cfg = cfg.into();
    }

    pub fn status(&self) -> HostStatus {
        self.snapshot().status
    }

    pub fn terminals(&self) -> Option<Vec<TerminalInfo>> {
        self.snapshot().terminals
    }

    /// The latest status and list. Never waits on deliveries.
    pub fn snapshot(&self) -> HostSnapshot {
        let mut snapshot = self.sh.snapshot();
        if self.identity_access.is_some() {
            snapshot.status.route_update_unavailable =
                Some(crate::status::RouteUpdateUnavailable::IdentityBoundAlias);
            snapshot.status.update_action = None;
            snapshot.status.update_version = None;
            snapshot.status.update_source = None;
            let admitted = quick(&self.sh.ep).and_then(|ep| self.usable_endpoint(&ep));
            if let Err(error) = admitted {
                snapshot.status.set_kind(StatusKind::Offline);
                snapshot.status.last_error = Some(error.message);
                snapshot.terminals = None;
            }
        }
        snapshot
    }

    pub(crate) fn access_snapshot(&self) -> HostSnapshot {
        let mut snapshot = self.snapshot();
        if let Some(status) = self.sh.mc.action_targets.direct_status(&snapshot.status) {
            snapshot.status = status;
        } else {
            snapshot.status.set_kind(StatusKind::Offline);
            snapshot.status.config_generation = 0;
            snapshot.status.link_generation = 0;
        }
        snapshot
    }
    /// The pid of the current transport process (ssh), for tests.
    #[doc(hidden)]
    pub fn child_pid(&self) -> Option<u32> {
        Some(self.sh.child_pid.load(Ordering::SeqCst)).filter(|p| *p != 0)
    }

    fn request(&self, msg: ClientMsg, timeout: Duration, w: Waiter) {
        self.request_mapped(msg, timeout, w, |e| e)
    }

    /// [`Self::request`], with `in_flight` applied to the errors of a request that was sent
    /// (its timeout, a lost connection); one that never left keeps its error.
    fn request_mapped(
        &self,
        msg: ClientMsg,
        timeout: Duration,
        w: Waiter,
        in_flight: fn(HostError) -> HostError,
    ) {
        let once = Once::new(w);
        let broker_mutation = self.generation_access.is_some();
        let sent = {
            let st = self.sh.lock();
            self.usable_link(&st).and_then(|(l, _)| {
                let o = once.clone();
                l.request(
                    msg,
                    timeout,
                    Box::new(move |r| {
                        o.call(r.map_err(|e| {
                            let e = in_flight(e);
                            if broker_mutation {
                                e.mutation_outcome()
                            } else {
                                e
                            }
                        }))
                    }),
                )
            })
        };
        if let Err(e) = sent {
            once.call(Err(e));
        }
    }

    fn configured_lifecycle_refusal(&self) -> Option<HostError> {
        self.identity_access.as_ref().map(|_| HostError::invalid(
            "Identity-bound alias access cannot manage the Daemon or Ring; use the explicitly configured Host"))
    }

    pub fn call(&self, method: String, params: Value, w: Waiter) {
        if method.starts_with("daemon.") || method.starts_with("ring.") {
            if let Some(error) = self.configured_lifecycle_refusal() {
                w(Err(error));
                return;
            }
        }
        if self.sh.relay.is_some() && (method.starts_with("daemon.") || method.starts_with("ring."))
        {
            w(Err(HostError::invalid(
                "Relay-only access cannot change Daemon lifecycle or Ring membership",
            )));
            return;
        }
        // An older Daemon would answer "unknown method": refuse with the remedy instead.
        if FILE_TRANSFER_METHODS.contains(&method.as_str()) {
            let lacking = {
                let st = self.sh.lock();
                self.usable_link(&st).is_ok()
                    && !st
                        .status
                        .daemon_capabilities
                        .iter()
                        .any(|c| c == xshell_protocol::cap::FILE_TRANSFER)
            };
            if lacking {
                w(Err(HostError::invalid(
                    "this Host's xshelld cannot transfer files; upgrade it first",
                )));
                return;
            }
        }
        let timeout = match method.as_str() {
            "save_dropped_file" => SAVE_FILE_TIMEOUT,
            "upload_commit" | "file_stat" => self.sh.mc.long_call_timeout,
            _ => self.sh.mc.call_timeout,
        };
        // A commit sent without an answer (timed out, connection lost) may have published
        // the file or not: say so, so the client checks the target instead of retrying.
        let in_flight: fn(HostError) -> HostError = if method == "upload_commit" {
            |e| match e.code {
                HostErrorCode::Timeout | HostErrorCode::Offline => HostError::new(
                    HostErrorCode::Indeterminate,
                    format!("{UPLOAD_OUTCOME_UNKNOWN}: {}", e.message),
                ),
                _ => e,
            }
        } else {
            |e| e
        };
        self.request_mapped(ClientMsg::Call { method, params }, timeout, w, in_flight);
    }

    pub(crate) fn direct_viewer(&self) -> Uuid {
        self.sh.direct_viewer
    }

    fn register_viewer(
        &self,
        terminal: Uuid,
        key: Uuid,
        sink: Arc<dyn TermSink>,
        opening: bool,
    ) -> Result<
        (
            Arc<crate::attachments::Hub>,
            crate::attachments::Registration,
        ),
        HostError,
    > {
        let mut hubs = self.sh.hubs.lock().unwrap();
        hubs.retain(|_, hub| !hub.empty());
        if !hubs.contains_key(&terminal) && hubs.len() >= 64 {
            return Err(HostError::busy());
        }
        let hub = hubs
            .entry(terminal)
            .or_insert_with(|| crate::attachments::Hub::new(self.sh.mc.replay_budget.clone()))
            .clone();
        let direct = key == self.sh.direct_viewer;
        let sink = if direct {
            crate::ring::broker::queued_sink(sink, self.sh.mc.output_bytes.clone())
        } else {
            sink
        };
        let config = self.sh.ep.lock().unwrap().input_target.config_generation;
        let sh = Arc::downgrade(&self.sh);
        let identity = self.identity_target();
        let resize: crate::attachments::ScopedResize = Box::new(move |cols, rows| {
            let sh = sh
                .upgrade()
                .ok_or_else(|| HostError::offline("Host retired"))?;
            let ep = quick(&sh.ep)?;
            if ep.input_target.config_generation != config
                || identity.is_some_and(|target| {
                    !target.matches(ep.input_target.config_generation, ep.identity)
                })
                || sh.relay.as_ref().is_some_and(|route| !route.authorized())
            {
                return Err(HostError::offline("attachment connection changed"));
            }
            ep.link
                .as_ref()
                .filter(|link| !link.is_closed())
                .ok_or_else(|| HostError::offline("Host offline"))?
                .notify(ClientMsg::TermResize {
                    terminal,
                    cols,
                    rows,
                })?;
            quick(&sh.sizes)?.insert(terminal, (cols, rows));
            Ok(())
        });
        let first = hub.register(
            key,
            sink,
            crate::attachments::ViewerAccess {
                fence: self.attachment_fence(),
                config,
                resize,
                direct,
            },
            opening,
        )?;
        Ok((hub, first))
    }
    fn attachment_fence(&self) -> crate::attachments::Fence {
        let sh = Arc::downgrade(&self.sh);
        let identity = self.identity_target();
        let config = self.sh.ep.lock().unwrap().input_target.config_generation;
        Box::new(move || {
            let Some(sh) = sh.upgrade() else {
                return false;
            };
            let ep = sh.ep.lock().unwrap();
            ep.input_target.config_generation == config
                && ep.link.as_ref().is_some_and(|l| !l.is_closed())
                && identity.is_none_or(|target| {
                    target.matches(ep.input_target.config_generation, ep.identity)
                })
                && sh.relay.as_ref().is_none_or(|route| route.authorized())
        })
    }
    pub(crate) fn access_term_open(
        &self,
        key: Uuid,
        spec: OpenSpec,
        sink: Arc<dyn TermSink>,
        w: Box<dyn FnOnce(Result<OpenReply, HostError>) + Send>,
    ) {
        let admission = self.sh.facade_lock.lock().unwrap();
        let (hub, registration) = match self.register_viewer(spec.terminal, key, sink, true) {
            Ok(hub) => hub,
            Err(error) => {
                drop(admission);
                w(Err(error));
                return;
            }
        };
        let _ = hub.interaction(key, Some((spec.cols, spec.rows)));
        let terminal = spec.terminal;
        let done = hub.clone();
        self.term_open_slot(
            spec,
            hub,
            Box::new(move |result| {
                done.complete(
                    registration.epoch,
                    result.as_ref().map(|_| None).map_err(Clone::clone),
                );
                if result
                    .as_ref()
                    .is_err_and(|e| e.code != HostErrorCode::Indeterminate)
                    || result
                        .as_ref()
                        .is_ok_and(|r| r.existed && r.terminal.is_some_and(|id| id != terminal))
                {
                    done.remove_current(registration.epoch, key);
                }
                w(result);
            }),
            true,
            Some(admission),
        );
    }
    pub(crate) fn access_term_attach(
        &self,
        key: Uuid,
        terminal: Uuid,
        sink: Arc<dyn TermSink>,
        w: Box<dyn FnOnce(Result<Option<i32>, HostError>) + Send>,
    ) {
        let admission = self.sh.facade_lock.lock().unwrap();
        let (hub, registration) = match self.register_viewer(terminal, key, sink, false) {
            Ok(result) => result,
            Err(e) => {
                drop(admission);
                w(Err(e));
                return;
            }
        };
        if registration.physical {
            let done = hub.clone();
            self.term_attach_slot(
                terminal,
                hub,
                Box::new(move |result| {
                    // Joining error callbacks may retry before this callback returns.
                    if result.is_err() {
                        done.remove_current(registration.epoch, key);
                    }
                    done.complete(registration.epoch, result.clone());
                    w(result);
                }),
                true,
                Some(admission),
            );
        } else {
            drop(admission);
            let done = hub.clone();
            hub.wait(
                registration.epoch,
                Box::new(move |result| {
                    if result.is_err() {
                        done.remove_current(registration.epoch, key);
                    }
                    w(result);
                }),
            );
        }
    }
    pub(crate) fn access_term_detach(&self, key: Uuid, terminal: Uuid) -> Result<(), HostError> {
        let _admission = self.sh.facade_lock.lock().unwrap();
        let hub = self.sh.hubs.lock().unwrap().get(&terminal).cloned();
        if let Some(hub) = hub {
            let (empty, _) = hub.remove(key);
            if empty {
                self.sh.hubs.lock().unwrap().remove(&terminal);
                let mut st = self.sh.lock();
                // Forgetting an invalid alias's own subscription is local, not permission
                // to notify a different Daemon. Independent Direct access remains valid.
                if self.usable_link(&st).is_ok() {
                    Shared::detach_locked(&mut st, terminal, &self.sh.sizes);
                } else {
                    st.atts.remove(&terminal);
                }
            }
        }
        Ok(())
    }
    pub(crate) fn restore_viewer_size(
        &self,
        key: Uuid,
        terminal: Uuid,
        size: (u16, u16),
        sequence: u64,
    ) {
        if let Some(hub) = self.sh.hubs.lock().unwrap().get(&terminal).cloned() {
            hub.restore_viewer_size(key, size, sequence);
        }
    }
    pub(crate) fn access_term_input(
        &self,
        key: Uuid,
        terminal: Uuid,
        data: String,
        observed: Option<Uuid>,
        target: Option<InputTarget>,
    ) -> Result<u64, HostError> {
        let hub = self.sh.hubs.lock().unwrap().get(&terminal).cloned();
        let dispatch = |size: Option<(u16, u16)>, config: Option<u64>| {
            let ep = quick(&self.sh.ep)?;
            let target = target
                .map(|target| {
                    if key == self.sh.direct_viewer {
                        self.sh
                            .mc
                            .action_targets
                            .direct(&self.sh.id, target, ep.input_target)
                    } else {
                        Ok(target)
                    }
                })
                .transpose()?;
            if target.is_some_and(|target| target != ep.input_target)
                || config.is_some_and(|config| config != ep.input_target.config_generation)
            {
                return Err(HostError::offline("the input connection changed"));
            }
            let link = self.usable_endpoint(&ep)?;
            if let Some((cols, rows)) = size {
                link.notify(ClientMsg::TermResize {
                    terminal,
                    cols,
                    rows,
                })?;
                quick(&self.sh.sizes)?.insert(terminal, (cols, rows));
            }
            link.notify(ClientMsg::TermInput {
                terminal,
                data,
                handled_completion_id: observed.filter(|_| ep.completion_attention),
            })
        };
        if let Some(hub) = hub {
            hub.perform(key, None, dispatch)
        } else {
            dispatch(None, None).map(|_| crate::attachments::interaction())
        }
    }
    /// What the Tab's terminal emulator answered by itself (Lesani/xshell#127): it reaches the
    /// program but is no interaction, so it takes no size, here or on the Daemon
    /// (`term.reply`; a Daemon without it gets `term.input`, as before).
    pub(crate) fn access_term_reply(
        &self,
        key: Uuid,
        terminal: Uuid,
        data: String,
        target: Option<InputTarget>,
    ) -> Result<(), HostError> {
        let ep = quick(&self.sh.ep)?;
        let target = target
            .map(|target| {
                if key == self.sh.direct_viewer {
                    self.sh
                        .mc
                        .action_targets
                        .direct(&self.sh.id, target, ep.input_target)
                } else {
                    Ok(target)
                }
            })
            .transpose()?;
        if target.is_some_and(|target| target != ep.input_target) {
            return Err(HostError::offline("the input connection changed"));
        }
        let link = self.usable_endpoint(&ep)?;
        link.notify(if ep.reply {
            ClientMsg::TermReply { terminal, data }
        } else {
            ClientMsg::TermInput {
                terminal,
                data,
                handled_completion_id: None,
            }
        })
    }
    pub(crate) fn access_term_resize(
        &self,
        key: Uuid,
        terminal: Uuid,
        cols: u16,
        rows: u16,
    ) -> Result<u64, HostError> {
        let hub = self.sh.hubs.lock().unwrap().get(&terminal).cloned();
        let dispatch = |_: Option<(u16, u16)>, config: Option<u64>| {
            let ep = quick(&self.sh.ep)?;
            if config.is_some_and(|config| config != ep.input_target.config_generation) {
                return Err(HostError::offline("the resize connection changed"));
            }
            self.usable_endpoint(&ep)?.notify(ClientMsg::TermResize {
                terminal,
                cols,
                rows,
            })?;
            quick(&self.sh.sizes)?.insert(terminal, (cols, rows));
            Ok(())
        };
        if let Some(hub) = hub {
            hub.perform(key, Some((cols, rows)), dispatch)
        } else {
            dispatch(None, None).map(|_| crate::attachments::interaction())
        }
    }

    /// `term.open`, then `term.attach` with `sink` installed first. Answers the open's reply.
    ///
    /// `spec.adopt_existing` is the caller's wish; it is sent only to a Daemon with capability
    /// `term.open-existing` (an older one answers just the pid). When the Daemon answers that
    /// another Terminal already runs the session (`existed`), the attach to the requested UUID
    /// fails by design: its sink and size are dropped and the owner's id is answered.
    pub fn term_open(
        &self,
        spec: OpenSpec,
        sink: Arc<dyn TermSink>,
        w: Box<dyn FnOnce(Result<OpenReply, HostError>) + Send>,
    ) {
        self.term_open_slot(spec, sink, w, false, None);
    }

    fn term_open_slot(
        &self,
        spec: OpenSpec,
        sink: Arc<dyn TermSink>,
        w: Box<dyn FnOnce(Result<OpenReply, HostError>) + Send>,
        shared: bool,
        admission: Option<MutexGuard<'_, ()>>,
    ) {
        let once = Once::new(w);
        let t = spec.terminal;
        let size = (spec.cols, spec.rows);
        // Both replies are joined; the second one to finish answers.
        let joined: Joined = Arc::new(Mutex::new((0, None)));
        let broker_mutation = self.generation_access.is_some();
        let finish = {
            let once = once.clone();
            let sh = Arc::downgrade(&self.sh);
            let identity = self.identity_target();
            move |open: Option<Reply>, attach: Reply| {
                let open = open.map(|r| {
                    r.map_err(|e| {
                        if broker_mutation {
                            e.mutation_outcome()
                        } else {
                            e
                        }
                    })
                    .map(|v| open_reply(&v))
                });
                let attach = attach.map_err(|e| {
                    if broker_mutation {
                        e.mutation_outcome()
                    } else {
                        e
                    }
                });
                let r = match (open, attach) {
                    // Another Terminal runs the session: nothing listens on `t`.
                    (Some(Ok(o)), _) if o.existed && o.terminal.is_some_and(|o| o != t) => {
                        if let Some(sh) = sh.upgrade() {
                            let mut st = sh.lock();
                            if identity.is_none_or(|target| {
                                target.matches(st.status.config_generation, st.identity)
                            }) {
                                Shared::detach_locked(&mut st, t, &sh.sizes);
                                sh.sizes.lock().unwrap().remove(&t);
                            }
                        }
                        Ok(o)
                    }
                    (Some(Err(e)), _) | (_, Err(e)) => Err(e),
                    (Some(Ok(o)), Ok(_)) => Ok(o),
                    (None, Ok(_)) => Ok(OpenReply::default()),
                };
                once.call(r);
            }
        };
        let finish = Arc::new(Mutex::new(Some(finish)));
        let on_attach = {
            let (j2, f2) = (joined.clone(), finish.clone());
            Arc::new(move |r: Reply| {
                let mut j = j2.lock().unwrap();
                j.0 += 1;
                if j.0 == 2 {
                    let open = j.1.take();
                    drop(j);
                    if let Some(f) = f2.lock().unwrap().take() {
                        f(open, r);
                    }
                } else {
                    j.1 = Some(r);
                }
            })
        };
        let timeout = self.sh.mc.term_timeout;
        let mut spec = spec;
        let sent = {
            let mut st = self.sh.lock();
            self.usable_link(&st).and_then(|(link, gen)| {
                // The Host's configuration decides the prefix, never the request. A Daemon
                // that predates prefixes would drop it and run the agent bare, so it is
                // refused instead.
                spec.launch.launch_prefix = st.cfg.launch_prefix(&spec.launch);
                let caps = &st.status.daemon_capabilities;
                if spec.launch.launch_prefix.is_some()
                    && !caps.iter().any(|c| c == LAUNCH_PREFIX_CAPABILITY)
                {
                    return Err(HostError::invalid(
                        "this Host's xshelld cannot run launch prefixes; upgrade it first",
                    ));
                }
                spec.adopt_existing &= caps.iter().any(|c| c == OPEN_EXISTING_CAPABILITY);
                let (j1, f1) = (joined.clone(), finish.clone());
                let w_open: Waiter = Box::new(move |r| {
                    let mut j = j1.lock().unwrap();
                    j.0 += 1;
                    if j.0 == 2 {
                        let attach = j.1.take().unwrap_or(Ok(Value::Null));
                        drop(j);
                        if let Some(f) = f1.lock().unwrap().take() {
                            f(Some(r), attach);
                        }
                    } else {
                        j.1 = Some(r);
                    }
                });
                link.request(ClientMsg::TermOpen { spec }, timeout, w_open)?;
                self.sh.sizes.lock().unwrap().insert(t, size);
                let a = on_attach.clone();
                let done: Callback<Reply> = Box::new(move |r| a(r));
                // If this fails, the open still runs: its answer decides (an adopted owner,
                // or the Terminal shows up in the list), so the failure joins it below,
                // outside the lock.
                Ok(self
                    .sh
                    .begin_attach(
                        &mut st,
                        (&link, gen),
                        (t, sink),
                        if shared { None } else { self.identity_target() },
                        done,
                    )
                    .err())
            })
        };
        drop(admission);
        match sent {
            Err(e) => once.call(Err(e)),
            Ok(Some(e)) => on_attach(Err(e)),
            Ok(None) => {}
        }
    }

    /// Attach `sink` to an existing Terminal (replacing any earlier sink once the reply
    /// arrives). Answers the Terminal's exit code, if it already ended.
    pub fn term_attach(
        &self,
        t: Uuid,
        sink: Arc<dyn TermSink>,
        w: Box<dyn FnOnce(Result<Option<i32>, HostError>) + Send>,
    ) {
        self.term_attach_slot(t, sink, w, false, None);
    }

    fn term_attach_slot(
        &self,
        t: Uuid,
        sink: Arc<dyn TermSink>,
        w: Box<dyn FnOnce(Result<Option<i32>, HostError>) + Send>,
        shared: bool,
        admission: Option<MutexGuard<'_, ()>>,
    ) {
        let once = Once::new(w);
        let o = once.clone();
        let done: Callback<Reply> = Box::new(move |r| {
            o.call(r.map(|v| v.get("exitCode").and_then(Value::as_i64).map(|c| c as i32)))
        });
        let sent = {
            let mut st = self.sh.lock();
            self.usable_link(&st).and_then(|(link, gen)| {
                self.sh.begin_attach(
                    &mut st,
                    (&link, gen),
                    (t, sink),
                    if shared { None } else { self.identity_target() },
                    done,
                )
            })
        };
        drop(admission);
        if let Err(e) = sent {
            once.call(Err(e));
        }
    }

    /// Forget the sink. Independent configured access can detach offline; an alias must
    /// still prove its current identity before changing shared attachments or notifying.
    pub fn term_detach(&self, t: Uuid) -> Result<(), HostError> {
        let mut st = self.sh.lock();
        if self.identity_access.is_some() {
            self.usable_link(&st)?;
        }
        Shared::detach_locked(&mut st, t, &self.sh.sizes);
        Ok(())
    }

    /// Sync paths check identity and enqueue under the same Endpoint lock that Link
    /// changes/proof observations update. They never wait for a sink's Host State lock.
    pub fn term_input(
        &self,
        t: Uuid,
        data: String,
        observed: Option<Uuid>,
        target: Option<InputTarget>,
    ) -> Result<(), HostError> {
        let ep = quick(&self.sh.ep)?;
        if target.is_some_and(|target| target != ep.input_target) {
            return Err(HostError::offline("the input connection changed"));
        }
        self.usable_endpoint(&ep)?.notify(ClientMsg::TermInput {
            terminal: t,
            data,
            handled_completion_id: observed.filter(|_| ep.completion_attention),
        })
    }

    /// The size is remembered offline for independent configured access, never from a
    /// refused identity-bound alias that could otherwise resize a different Daemon later.
    pub fn term_resize(&self, t: Uuid, cols: u16, rows: u16) -> Result<(), HostError> {
        if self.identity_access.is_none() {
            quick(&self.sh.sizes)?.insert(t, (cols, rows));
        }
        let ep = quick(&self.sh.ep)?;
        let link = self.usable_endpoint(&ep)?;
        if self.identity_access.is_some() {
            quick(&self.sh.sizes)?.insert(t, (cols, rows));
        }
        link.notify(ClientMsg::TermResize {
            terminal: t,
            cols,
            rows,
        })
    }

    /// `term.attended`: the Terminals a person attends on Desktop process `attendant`, as
    /// a lease of `ttl_ms` on the current link (an empty set ends it). A notice: the Daemon
    /// does not answer. Refused without sending anything when the Daemon of the current link
    /// does not advertise the capability; a new link starts without a lease, so the caller
    /// reports again after a reconnect.
    pub fn term_attended(
        &self,
        attendant: Uuid,
        terminals: Vec<Uuid>,
        ttl_ms: u64,
    ) -> Result<(), HostError> {
        let ep = quick(&self.sh.ep)?;
        let link = self.usable_endpoint(&ep)?;
        if !ep.attended {
            return Err(HostError::invalid(ATTENDED_UNSUPPORTED));
        }
        link.notify(ClientMsg::TermAttended {
            terminals,
            ttl_ms,
            attendant,
        })
    }

    pub fn term_close(&self, t: Uuid, w: Waiter) {
        self.request(
            ClientMsg::TermClose { terminal: t },
            self.sh.mc.term_timeout,
            w,
        );
    }

    pub fn term_update(
        &self,
        t: Uuid,
        session_id: Option<String>,
        meta: Option<Map<String, Value>>,
        w: Waiter,
    ) {
        let custom = meta
            .as_ref()
            .is_some_and(|m| m.contains_key(xshell_protocol::terminal_meta::CUSTOM_TITLE_KEY));
        let msg = ClientMsg::TermUpdate {
            terminal: t,
            session_id,
            meta,
        };
        if custom {
            self.gated(
                msg,
                &[xshell_protocol::cap::TERM_CUSTOM_TITLE],
                "this Daemon does not support custom Tab names; update it first",
                None,
                w,
            );
        } else {
            self.request(msg, self.sh.mc.term_timeout, w);
        }
    }

    /// `term.relaunch`: restart the Terminal with `skipPermissions` set to `skip` and its
    /// Startup Parameters replaced by `startup_parameters` (each `None`: keep the
    /// Terminal's). Answers the pid now running it. Refused without sending anything when
    /// the Daemon of the current link does not advertise the `term.relaunch` capability.
    pub fn term_relaunch(
        &self,
        t: Uuid,
        skip: Option<bool>,
        startup_parameters: Option<Vec<String>>,
        w: Box<dyn FnOnce(Result<Option<u32>, HostError>) + Send>,
    ) {
        let once = Once::new(w);
        let broker_mutation = self.generation_access.is_some();
        let sent = {
            // The capability and the link are checked and used under one lock: `adopt`
            // replaces both together.
            let st = self.sh.lock();
            self.usable_link(&st).and_then(|(l, _)| {
                if !st
                    .status
                    .daemon_capabilities
                    .iter()
                    .any(|c| c == RELAUNCH_CAPABILITY)
                {
                    return Err(HostError::invalid(
                        "this Host's xshelld cannot restart terminals; upgrade it first",
                    ));
                }
                let o = once.clone();
                l.request(
                    ClientMsg::TermRelaunch {
                        terminal: t,
                        skip_permissions: skip,
                        startup_parameters: startup_parameters.clone(),
                    },
                    self.sh.mc.term_timeout,
                    Box::new(move |r: Reply| {
                        o.call(
                            r.map_err(|e| {
                                if broker_mutation {
                                    e.mutation_outcome()
                                } else {
                                    e
                                }
                            })
                            .map(|v| opt_u32(&v, "pid")),
                        )
                    }),
                )
            })
        };
        if let Err(e) = sent {
            once.call(Err(e));
        }
    }

    /// `term.rights`: change Terminal `t`'s rights as a person on this Desktop (slice 4).
    /// Answers its rights after the change. Refused without sending anything when the
    /// Daemon of the current link does not advertise `agent.control`
    /// ([`crate::errors::RIGHTS_UNSUPPORTED`]). The Daemon's refusals come back as
    /// [`HostErrorCode::Remote`] with its `<code>: <message>` text
    /// ([`crate::RightsError::from_host`] reads them).
    pub fn term_rights(
        &self,
        t: Uuid,
        change: xshell_protocol::agent_control::RightsChange,
        w: Box<
            dyn FnOnce(Result<xshell_protocol::agent_control::TerminalRights, HostError>) + Send,
        >,
    ) {
        let once = Once::new(w);
        let broker_mutation = self.generation_access.is_some();
        let sent = {
            // The capability and the link are checked and used under one lock: `adopt`
            // replaces both together.
            let st = self.sh.lock();
            self.usable_link(&st).and_then(|(l, _)| {
                if !st
                    .status
                    .daemon_capabilities
                    .iter()
                    .any(|c| c == xshell_protocol::cap::AGENT_CONTROL)
                {
                    return Err(HostError::invalid(format!(
                        "{}: this Host's xshelld has no agent control; update it first",
                        crate::errors::RIGHTS_UNSUPPORTED
                    )));
                }
                let o = once.clone();
                // Slice 6 (R8): a grant of a removal is answered after the removal.
                let timeout = match change {
                    xshell_protocol::agent_control::RightsChange::Grant { .. } => {
                        self.sh.mc.term_timeout.max(GRANT_TIMEOUT)
                    }
                    _ => self.sh.mc.term_timeout,
                };
                l.request(
                    ClientMsg::TermRights {
                        terminal: t,
                        change: change.clone(),
                    },
                    timeout,
                    Box::new(move |r: Reply| {
                        o.call(
                            r.map_err(|e| {
                                if broker_mutation {
                                    e.mutation_outcome()
                                } else {
                                    e.lost_after_send()
                                }
                            })
                            .and_then(|v| {
                                serde_json::from_value(v).map_err(|e| {
                                    HostError::remote(format!(
                                        "the Daemon's rights answer is unreadable: {e}"
                                    ))
                                })
                            }),
                        )
                    }),
                )
            })
        };
        if let Err(e) = sent {
            once.call(Err(e));
        }
    }

    /// `ring.control`: Control across Hosts as this Host knows it (slice 5, E2), sent as the
    /// person on this Desktop. Answers the Daemon's JSON (`ControlAnswer` for `set` /
    /// `remove`, `ControlHolders` for `list`). Refused without sending anything when the
    /// Daemon does not advertise `agent.peer` ([`crate::errors::RIGHTS_UNSUPPORTED`]); a
    /// connection lost after sending is `indeterminate`, like [`Self::term_rights`].
    pub fn ring_control(
        &self,
        change: xshell_protocol::peer::ControlChange,
        w: Box<dyn FnOnce(Result<Value, HostError>) + Send>,
    ) {
        let once = Once::new(w);
        let broker_mutation = self.generation_access.is_some();
        let sent = {
            let st = self.sh.lock();
            self.usable_link(&st).and_then(|(l, _)| {
                if !st
                    .status
                    .daemon_capabilities
                    .iter()
                    .any(|c| c == xshell_protocol::cap::AGENT_PEER)
                {
                    return Err(HostError::invalid(format!(
                        "{}: this Host's xshelld has no rights across Hosts; update it first",
                        crate::errors::RIGHTS_UNSUPPORTED
                    )));
                }
                let o = once.clone();
                l.request(
                    ClientMsg::RingControl {
                        change: change.clone(),
                    },
                    self.sh.mc.term_timeout,
                    Box::new(move |r: Reply| {
                        o.call(r.map_err(|e| {
                            if broker_mutation {
                                e.mutation_outcome()
                            } else {
                                e.lost_after_send()
                            }
                        }))
                    }),
                )
            })
        };
        if let Err(e) = sent {
            once.call(Err(e));
        }
    }

    /// `term.rights.read`: Terminal `terminal`'s rights as its Daemon holds them now
    /// ([`xshell_protocol::peer::RightsRead`], read under its registry lock: the proof a
    /// person's change across Hosts is decided on). Gated on `term.rights.read`; a Daemon
    /// without it is refused before anything is sent (`update-needed`). A read changes
    /// nothing, so a lost answer stays a plain error.
    pub fn term_rights_read(
        &self,
        terminal: Uuid,
        w: Box<dyn FnOnce(Result<Value, HostError>) + Send>,
    ) {
        let once = Once::new(w);
        let sent = {
            let st = self.sh.lock();
            self.usable_link(&st).and_then(|(l, _)| {
                if !st
                    .status
                    .daemon_capabilities
                    .iter()
                    .any(|c| c == xshell_protocol::cap::TERM_RIGHTS_READ)
                {
                    return Err(HostError::invalid(format!(
                        "{}: this Host's xshelld cannot report rights authoritatively; update it first",
                        crate::errors::RIGHTS_UNSUPPORTED
                    )));
                }
                let o = once.clone();
                l.request(
                    ClientMsg::TermRightsRead { terminal },
                    self.sh.mc.term_timeout,
                    Box::new(move |r: Reply| o.call(r)),
                )
            })
        };
        if let Err(e) = sent {
            once.call(Err(e));
        }
    }

    /// `term.control.removed` (slice 5, final review): a removal of Control across Hosts that
    /// this Host owed Host `host` was delivered there. Sent only to a Daemon that lists
    /// `term.control.debt` (`update-needed` otherwise). Answers `{"cleared": bool}`.
    pub fn term_control_removed(
        &self,
        terminal: Uuid,
        host: String,
        generation: u64,
        w: Box<dyn FnOnce(Result<Value, HostError>) + Send>,
    ) {
        self.gated(
            ClientMsg::TermControlRemoved {
                terminal,
                host,
                generation,
            },
            &[xshell_protocol::cap::TERM_CONTROL_DEBT],
            &format!(
                "{}: this Host's xshelld cannot keep Control removals across Hosts; update it first",
                crate::errors::RIGHTS_UNSUPPORTED
            ),
            None,
            w,
        );
    }

    /// `term.control.sent` (slice 5, last review B): before this Host's Control generation of
    /// `terminal` is sent to Host `host`, this Host checks Control is on at exactly that
    /// generation and `host` is a member it owes removals to. Gated like
    /// [`Self::term_control_removed`].
    pub fn term_control_sent(
        &self,
        terminal: Uuid,
        host: String,
        generation: u64,
        w: Box<dyn FnOnce(Result<Value, HostError>) + Send>,
    ) {
        self.gated(
            ClientMsg::TermControlSent {
                terminal,
                host,
                generation,
            },
            &[xshell_protocol::cap::TERM_CONTROL_DEBT],
            &format!(
                "{}: this Host's xshelld cannot keep Control removals across Hosts; update it first",
                crate::errors::RIGHTS_UNSUPPORTED
            ),
            None,
            w,
        );
    }

    /// `desktop.origin` (slice 6, R2): whether local process `pid` runs inside one of this
    /// Host's Terminals. Answers `Ok(true)`/`Ok(false)`; an error when it cannot be told or
    /// the Daemon has no agent control. Asked of the local Host only, by the Host broker.
    pub fn desktop_origin(&self, pid: u32, w: Box<dyn FnOnce(Result<bool, HostError>) + Send>) {
        self.gated(
            ClientMsg::DesktopOrigin { pid },
            &[xshell_protocol::cap::AGENT_CONTROL],
            crate::errors::RIGHTS_UNSUPPORTED,
            None,
            Box::new(move |r| {
                w(r.and_then(|v| {
                    v.get("inTerminal").and_then(Value::as_bool).ok_or_else(|| {
                        HostError::remote("the Daemon's origin answer is unreadable")
                    })
                }))
            }),
        );
    }

    /// A request sent only when the Daemon of the current link advertises every one of
    /// `capabilities`; refused with `refusal` without sending anything otherwise. With
    /// `link_gen`, only on that link generation (the connection the caller saw): after a
    /// reconnect it is refused as offline, unsent.
    fn gated(
        &self,
        msg: ClientMsg,
        capabilities: &[&str],
        refusal: &str,
        link_gen: Option<u64>,
        w: Waiter,
    ) {
        let once = Once::new(w);
        let broker_mutation = self.generation_access.is_some();
        let sent = {
            // The capability, the generation and the link are checked and used under one
            // lock: `adopt` replaces them together.
            let st = self.sh.lock();
            self.usable_link(&st).and_then(|(l, gen)| {
                if link_gen.is_some_and(|g| g != gen) {
                    return Err(HostError::offline(format!("{} reconnected", st.cfg.name)));
                }
                let has = |c: &&str| st.status.daemon_capabilities.iter().any(|x| x == c);
                if !capabilities.iter().all(has) {
                    return Err(HostError::invalid(refusal));
                }
                let o = once.clone();
                l.request(
                    msg,
                    self.sh.mc.term_timeout,
                    Box::new(move |r| {
                        o.call(r.map_err(|e| {
                            if broker_mutation {
                                e.mutation_outcome()
                            } else {
                                e
                            }
                        }))
                    }),
                )
            })
        };
        if let Err(e) = sent {
            once.call(Err(e));
        }
    }

    /// Typed completion administration on this authorized Host generation. No request
    /// here can register a counterpart, confirm its GUI, or sign arbitrary bytes.
    pub fn companion_pending(
        &self,
        request: xshell_protocol::ring::companion::CompanionAdminRequest,
        w: Waiter,
    ) {
        self.gated(
            ClientMsg::RingCompanion { request },
            &[RING_CAPABILITY],
            RING_REFUSED,
            Some(self.link_generation()),
            w,
        );
    }

    /// `ring.identity`: the Host's Ring keys, name and membership, on link generation
    /// `link_gen` only ([`HostStatus::link_generation`]). Refused without sending anything
    /// when the Daemon does not advertise the `ring` capability.
    pub fn ring_identity(&self, link_gen: u64, w: Waiter) {
        self.gated(
            ClientMsg::RingIdentity,
            &[RING_CAPABILITY],
            RING_REFUSED,
            Some(link_gen),
            Box::new({
                let sh = self.sh.clone();
                move |reply| {
                    // Identity contradictions are routing evidence, not enrollment results.
                    // Record before a caller can reject a foreign Ring or a refused join.
                    if let Ok(value) = &reply {
                        if let Ok(identity) = crate::ring::LocalIdentity::from_json(value) {
                            sh.observe_identity(link_gen, identity.sign_key);
                        }
                    }
                    w(reply);
                }
            }),
        );
    }

    /// `ring.join` with the whole Roster chain, on link generation `link_gen` only. Refused
    /// like [`HostHandle::ring_identity`]; with `expect` (a conditional join) also when the
    /// Daemon does not advertise `ring.cjoin`, since an older one would ignore the condition.
    pub fn ring_join(
        &self,
        rosters: Vec<String>,
        expect: Option<JoinExpect>,
        link_gen: u64,
        w: Waiter,
    ) {
        if let Some(error) = self.configured_lifecycle_refusal() {
            w(Err(error));
            return;
        }
        if self.sh.relay.is_some() {
            w(Err(HostError::invalid(
                "discovered Relay Hosts cannot be automatically enrolled",
            )));
            return;
        }

        let caps: &[&str] = if expect.is_some() {
            &[RING_CAPABILITY, RING_CJOIN_CAPABILITY]
        } else {
            &[RING_CAPABILITY]
        };
        self.gated(
            ClientMsg::RingJoin { rosters, expect },
            caps,
            RING_REFUSED,
            Some(link_gen),
            w,
        );
    }

    /// "Upgrade now" to this Desktop's version (ADR-0003, #49, D21). First, while
    /// the old Daemon still runs, this Desktop's build is installed (its identity checked)
    /// and recorded as the Host's `selected` build, so a refusal touches no Terminal. Then:
    /// connected, `daemon.upgrade`, and the supervisor waits for the old Daemon to close the
    /// link before reconnecting; incompatible, SIGTERM the Daemon through its pidfile (a
    /// direct Host: its dialer's own stop), then reconnect. The supervisor's check after the
    /// switch decides whether it worked.
    pub fn upgrade(&self, w: Waiter) {
        self.upgrade_target(None, w);
    }

    pub fn upgrade_target(&self, target: Option<UpdateTarget>, w: Waiter) {
        self.upgrade_inner(target, false, false, w);
    }

    /// Explicit local mode switches may restart the same exact build; not a remote update.
    pub(crate) fn restart_for_mode(&self, w: Waiter) {
        self.upgrade_inner(None, true, false, w);
    }

    pub(crate) fn access_upgrade_target(&self, target: Option<UpdateTarget>, w: Waiter) {
        self.upgrade_inner(target, false, true, w);
    }
    fn upgrade_inner(
        &self,
        target: Option<UpdateTarget>,
        mode_switch: bool,
        public: bool,
        w: Waiter,
    ) {
        if let Some(error) = self.configured_lifecycle_refusal() {
            w(Err(error));
            return;
        }
        // A Ring Host is updated over its link: no SSH, no configured route (S4); so is a
        // Windows machine whose owning Desktop updates it, on any route (slice 5).
        let owner = crate::status::owner_updatable(&self.sh.lock().status.daemon_capabilities);
        if (self.sh.relay.is_some() || owner) && !mode_switch {
            return self.upgrade_ring(target, public, w);
        }
        let once = Once::new(w);
        let reservation = (|| {
            let mut st = self.sh.lock();
            if st.status.route_update_unavailable.is_some() {
                return Err(HostError::invalid("Relay-only access cannot update or stop the Daemon; use its owning Desktop or an independent SSH route"));
            }
            if st.upgrading {
                return Err(HostError::new(
                    crate::HostErrorCode::Busy,
                    "a Host update is already in progress",
                ));
            }
            let mut target = target;
            if public {
                if let Some(t) = &mut target {
                    let raw = self
                        .sh
                        .mc
                        .action_targets
                        .direct(
                            &self.sh.id,
                            InputTarget {
                                config_generation: t.config_generation,
                                link_generation: t.link_generation,
                            },
                            InputTarget {
                                config_generation: st.status.config_generation,
                                link_generation: st.status.link_generation,
                            },
                        )
                        .map_err(|_| {
                            HostError::invalid("the Host update target changed; review it again")
                        })?;
                    t.config_generation = raw.config_generation;
                    t.link_generation = raw.link_generation;
                }
            }
            if let Some(t) = &target {
                if t.config_generation != st.status.config_generation
                    || t.link_generation != st.status.link_generation
                    || t.daemon_version != st.status.daemon_version
                    || t.daemon_build != st.status.daemon_build
                {
                    return Err(HostError::new(
                        crate::HostErrorCode::Invalid,
                        "the Host update target changed; review it again",
                    ));
                }
            }
            if !(mode_switch && st.cfg.id == crate::LOCAL_HOST_ID) {
                if let Some(reason) = st.status.update_unavailable {
                    return Err(
                        if reason == crate::status::UpdateUnavailable::DesktopOwned {
                            HostError::invalid(reason.message())
                        } else {
                            HostError::offline(reason.message())
                        },
                    );
                }
            }
            if !mode_switch
                && self
                    .sh
                    .mc
                    .transports
                    .direct(st.cfg.configured().expect("configured update route"))
                    .is_some_and(|d| !d.upgradable())
            {
                return Err(HostError::new(
                    crate::HostErrorCode::Incompatible,
                    "this Daemon cannot be upgraded here",
                ));
            }
            if !(mode_switch && st.cfg.id == crate::LOCAL_HOST_ID)
                && !crate::version::update_eligible(
                    &self.sh.mc.desktop_version,
                    st.status.daemon_version.as_deref().unwrap_or(""),
                )
            {
                return Err(HostError::new(
                    crate::HostErrorCode::Invalid,
                    "this Host does not need this Desktop's build",
                ));
            }
            let windows = st.status.os.as_deref() == Some("windows");
            let stop = match self.usable_link(&st) {
                Ok((link, _)) => {
                    if windows
                        && !st
                            .status
                            .daemon_capabilities
                            .iter()
                            .any(|c| c == xshell_protocol::cap::DAEMON_UPGRADE_SELECTED)
                    {
                        return Err(HostError::offline("update and reopen xshell on that Windows Host first; its owning Desktop must support Daemon updates"));
                    }
                    Stop::Request(link)
                }
                Err(_)
                    if st.status.status == StatusKind::Incompatible
                        && (matches!(st.status.os.as_deref(), Some("linux" | "macos"))
                            || (cfg!(unix)
                                && self
                                    .sh
                                    .mc
                                    .transports
                                    .direct(st.cfg.configured().expect("configured update route"))
                                    .is_some_and(|d| d.upgradable()))) =>
                {
                    Stop::Script
                }
                Err(e) => return Err(e),
            };
            let cfg = st
                .cfg
                .configured()
                .expect("configured update route")
                .clone();
            let gen = st.gen;
            let op = st.next_epoch();
            st.upgrade_operation = Some(op);
            st.upgrading = true;
            st.upgrade_expect = false;
            st.upgrade_identity = None;
            st.status.update_resolved_version = Some(self.sh.mc.desktop_version.clone());
            st.status.phase = Some(Phase::Preparing);
            st.status.last_error = None;
            st.status.error_hint = None;
            self.sh.publish(&mut st);
            Ok((cfg, gen, op, windows, stop))
        })();
        let (cfg, gen, op, windows, mut stop) = match reservation {
            Ok(r) => r,
            Err(e) => return once.call(Err(e)),
        };
        let direct = self.sh.mc.transports.direct(&cfg);
        if matches!(stop, Stop::Script) {
            if let Some(d) = &direct {
                if !d.upgradable() {
                    let e = HostError::new(
                        crate::HostErrorCode::Incompatible,
                        "this Daemon cannot be upgraded here",
                    );
                    finish_upgrade(&self.sh, op, Some(&e));
                    return once.call(Err(e));
                }
                stop = Stop::Direct;
            }
        }
        let sh = self.sh.clone();
        let o = once.clone();
        let cancel = self.cancel_token();
        let spawned = std::thread::Builder::new()
            .name("host-upgrade".into())
            .spawn(move || {
                let result = (|| {
                    check_upgrade(&sh, op, gen, &cancel)?;
                    if windows {
                        let cmd = cfg.daemon_override().ok_or_else(|| {
                            HostError::offline(
                                "Windows updates require a configured Daemon command",
                            )
                        })?;
                        crate::install::stage_windows(
                            &*sh.mc.transports.for_host(&cfg),
                            &*sh.mc.binaries,
                            cmd,
                            &sh.mc.desktop_version,
                            sh.mc.desktop_build.as_ref(),
                            &cancel,
                        )
                        .map_err(|e| HostError::offline(e.message))?;
                    } else {
                        prepare_switch(&sh, &cfg, direct.as_deref(), &cancel, op, gen)?;
                    }
                    check_upgrade(&sh, op, gen, &cancel)?;
                    match stop {
                        Stop::Request(link) => {
                            request_upgrade(
                                &sh,
                                &link,
                                op,
                                gen,
                                windows,
                                None,
                                Machine::default(),
                                o.clone(),
                            );
                            return Ok(());
                        }
                        Stop::Script => crate::supervisor::kill_daemon(
                            &*sh.mc.transports.for_host(&cfg),
                            &cancel,
                        )?,
                        Stop::Direct => {
                            match direct.as_deref().and_then(|d| d.stop_incompatible(&cancel)) {
                                Some(r) => r?,
                                None => {
                                    return Err(HostError::offline(
                                        "this Daemon cannot be upgraded here",
                                    ))
                                }
                            }
                        }
                    }
                    accept_upgrade(&sh, op, gen, false);
                    sh.kick.store(true, Ordering::SeqCst);
                    o.call(Ok(Value::Null));
                    Ok(())
                })();
                if let Err(e) = result {
                    finish_upgrade(&sh, op, Some(&e));
                    o.call(Err(e));
                } else {
                    wait_upgrade_completion(&sh, op, &cancel);
                }
            });
        if spawned.is_err() {
            let e = HostError::offline("cannot start the upgrade");
            finish_upgrade(&self.sh, op, Some(&e));
            once.call(Err(e));
        }
    }

    /// The confirmed target must still be what the Host shows (a public request names it by
    /// the alias-free generations it saw).
    fn check_target(
        &self,
        st: &State,
        target: Option<UpdateTarget>,
        public: bool,
    ) -> Result<(), HostError> {
        let mut target = target;
        if public {
            if let Some(t) = &mut target {
                let raw = self
                    .sh
                    .mc
                    .action_targets
                    .direct(
                        &self.sh.id,
                        InputTarget {
                            config_generation: t.config_generation,
                            link_generation: t.link_generation,
                        },
                        InputTarget {
                            config_generation: st.status.config_generation,
                            link_generation: st.status.link_generation,
                        },
                    )
                    .map_err(|_| {
                        HostError::invalid("the Host update target changed; review it again")
                    })?;
                t.config_generation = raw.config_generation;
                t.link_generation = raw.link_generation;
            }
        }
        if let Some(t) = &target {
            if t.config_generation != st.status.config_generation
                || t.link_generation != st.status.link_generation
                || t.daemon_version != st.status.daemon_version
                || t.daemon_build != st.status.daemon_build
            {
                return Err(HostError::new(
                    crate::HostErrorCode::Invalid,
                    "the Host update target changed; review it again",
                ));
            }
        }
        Ok(())
    }

    /// Update a Ring Host over its link (S4; ADR-0019, ADR-0022). Only a Host that updates
    /// itself from a release (`daemon.update-latest`, D5) is updated: it downloads, verifies
    /// and installs the offered release of the named channel; when it cannot reach the
    /// release server this Desktop sends it the signed build (D13). Then
    /// `daemon.upgrade-selected`: the Daemon re-executes itself into it and comes back on
    /// the same link route. Never touches a configured route.
    fn upgrade_ring(&self, target: Option<UpdateTarget>, public: bool, w: Waiter) {
        let once = Once::new(w);
        let reservation = (|| {
            let mut st = self.sh.lock();
            let name = st.cfg.name.clone();
            // A machine with the xshell app is updated there: say that, not "too old".
            if let Some(reason @ crate::status::UpdateUnavailable::DesktopOwned) =
                st.status.update_unavailable
            {
                return Err(HostError::invalid(reason.message()));
            }
            // Slice 5: a Windows machine whose owning Desktop updates it.
            let owner = crate::status::owner_updatable(&st.status.daemon_capabilities);
            if st.status.route_update_unavailable.is_some()
                || (!st.status.daemon_capabilities.is_empty()
                    && !owner
                    && !st
                        .status
                        .daemon_capabilities
                        .iter()
                        .any(|c| c == xshell_protocol::cap::DAEMON_STAGE))
            {
                return Err(HostError::invalid(ring_update_unsupported(&name)));
            }
            if st.upgrading {
                return Err(HostError::new(
                    crate::HostErrorCode::Busy,
                    "a Host update is already in progress",
                ));
            }
            self.check_target(&st, target, public)?;
            if let Some(reason) = st.status.update_unavailable {
                return Err(
                    if reason == crate::status::UpdateUnavailable::DesktopOwned {
                        HostError::invalid(reason.message())
                    } else {
                        HostError::offline(reason.message())
                    },
                );
            }
            let (link, _) = self
                .usable_link(&st)
                .map_err(|_| HostError::offline(ring_offline(&name)))?;
            if !owner
                && !st
                    .status
                    .daemon_capabilities
                    .iter()
                    .any(|c| c == xshell_protocol::cap::DAEMON_STAGE)
            {
                return Err(HostError::invalid(ring_update_unsupported(&name)));
            }
            let daemon_version = st.status.daemon_version.clone().unwrap_or_default();
            // Only a Host that updates itself from a release is updated over the Ring
            // (minimum 1.6.0-rjw.4); the offer it was shown (`Shared::publish`) is the
            // release it is asked to install, unless withdrawn after a "current" answer.
            let offer = if st.release_updates {
                self.sh.release_offer(&st)
            } else {
                None
            };
            let Some(target) = offer.filter(|t| {
                !crate::version::release_withdrawn(
                    st.release_current.as_ref(),
                    Some(&t.version),
                    &daemon_version,
                    st.status.installed_desktop_version.as_deref(),
                )
            }) else {
                return Err(HostError::new(
                    crate::HostErrorCode::Invalid,
                    "this Host does not need an update",
                ));
            };
            let has = |cap: &str| st.status.daemon_capabilities.iter().any(|c| c == cap);
            // An older Daemon takes no channel: it installs the stable release.
            let channel =
                has(xshell_protocol::cap::DAEMON_UPDATE_CHANNEL).then_some(target.channel);
            // Slice 4: with `daemon.update-machine` on both sides the Host also updates the
            // xshell app registered there, and that app follows this Desktop's channel.
            let machine = has(xshell_protocol::cap::DAEMON_UPDATE_MACHINE)
                && xshell_protocol::CAPABILITIES
                    .contains(&xshell_protocol::cap::DAEMON_UPDATE_MACHINE);
            let latest = self.sh.mc.latest_releases();
            st.machine_asked = Some(if owner {
                // Slice 5: one installer, and the machine adopts the channel only once it
                // installed (the owning Desktop's pending record).
                MachineAsk {
                    daemon: None,
                    desktop: latest.windows(target.channel).cloned(),
                    adopt: Some(target.channel),
                }
            } else {
                MachineAsk {
                    daemon: target.daemon.clone(),
                    desktop: target
                        .desktop
                        .as_ref()
                        .and_then(|_| latest.desktop(target.channel).cloned()),
                    adopt: machine.then_some(latest.channel),
                }
            });
            let channel = if owner { Some(target.channel) } else { channel };
            let version = target.version;
            st.status.update_resolved_version = Some(version.to_string());
            st.release_asked = Some((version, daemon_version.clone()));
            let gen = st.gen;
            let op = st.next_epoch();
            st.upgrade_operation = Some(op);
            st.upgrading = true;
            st.upgrade_expect = false;
            st.upgrade_identity = None;
            // A release update records its install directory once the Host answers.
            st.ring_update = None;
            st.status.phase = Some(Phase::Preparing);
            st.status.last_error = None;
            st.status.error_hint = None;
            self.sh.publish(&mut st);
            Ok((link, gen, op, channel, machine, name, owner))
        })();
        let (link, gen, op, channel, machine, name, owner) = match reservation {
            Ok(r) => r,
            Err(e) => return once.call(Err(e)),
        };
        let sh = self.sh.clone();
        let o = once.clone();
        let cancel = self.cancel_token();
        let spawned = std::thread::Builder::new()
            .name("host-release-upgrade".into())
            .spawn(move || {
                if owner {
                    owner_upgrade(&sh, &link, op, gen, &name, channel, &cancel, &o);
                    return wait_upgrade_completion(&sh, op, &cancel);
                }
                let failure = match upgrade_from_release(
                    &sh, &link, op, gen, &name, channel, machine, &cancel, &o,
                ) {
                    Ok(false) => return,
                    Ok(true) => return wait_upgrade_completion(&sh, op, &cancel),
                    Err(f) => f,
                };
                // D13: the Host cannot reach the release server. This Desktop downloads the
                // signed release build for it and sends it over the link; the Host verifies
                // it again. Never for "no build" or a build that failed its checks.
                let result = if failure.fetch_here {
                    xshell_protocol::diag!(
                        "xshell: host {name}: sending the release build from this Desktop"
                    );
                    send_release_build(&sh, &link, op, gen, &name, &cancel, &o)
                } else {
                    Err(failure.error)
                };
                match result {
                    Err(e) => {
                        finish_upgrade(&sh, op, Some(&e));
                        o.call(Err(e));
                    }
                    Ok(()) => wait_upgrade_completion(&sh, op, &cancel),
                }
            });
        if spawned.is_err() {
            let e = HostError::offline("cannot start the upgrade");
            finish_upgrade(&self.sh, op, Some(&e));
            once.call(Err(e));
        }
    }

    /// The generation of the newest link: it grows with each connection attempt.
    pub fn link_generation(&self) -> u64 {
        self.sh.lock().gen
    }

    /// Retry now instead of waiting out the backoff. Never waits on `State`.
    pub fn kick(&self) {
        self.sh.kick.store(true, Ordering::SeqCst);
        if let Ok(_st) = self.sh.st.try_lock() {
            self.sh.cv.notify_all();
        }
    }
}

/// How [`HostHandle::upgrade`] ends the old Daemon once the new build is selected.
enum Stop {
    /// `daemon.upgrade` over the usable link.
    Request(Arc<Link>),
    /// The pidfile SIGTERM script over the Host's transport.
    Script,
    /// The direct dialer's own stop.
    Direct,
}

/// Install this Desktop's build where the Daemon runs, check it, and record it as the Host's
/// `selected` build (#49, C1). A Daemon command Host too (#55): its connect command prefers
/// the selected build. A direct dialer that cannot select (a GUI-bound Local Daemon)
/// selects nothing.
fn prepare_switch(
    sh: &Shared,
    cfg: &HostConfig,
    direct: Option<&dyn crate::dial::Dialer>,
    cancel: &CancelToken,
    op: u64,
    gen: u64,
) -> Result<(), HostError> {
    let mc = &sh.mc;
    let dir = mc.install_dir();
    if let Some(d) = direct {
        return match d.select_build(&dir) {
            None | Some(Ok(())) => Ok(()),
            Some(Err(e)) => Err(HostError::offline(e)),
        };
    }
    let t = mc.transports.for_host(cfg);
    let failed = |e: crate::install::InstallError| {
        if e.cancelled {
            HostError::offline("the upgrade was cancelled")
        } else {
            HostError::offline(e.message)
        }
    };
    crate::install::ensure_installed(
        &*t,
        &*mc.binaries,
        &mc.desktop_version,
        mc.desktop_build.as_ref(),
        mc.ours,
        cancel,
        &|| {},
    )
    .map_err(failed)?;
    check_upgrade(sh, op, gen, cancel)?;
    crate::install::select_remote(&*t, &dir, cancel).map_err(failed)
}

fn check_upgrade(sh: &Shared, op: u64, gen: u64, cancel: &CancelToken) -> Result<(), HostError> {
    let st = sh.lock();
    if cancel.is_cancelled() || st.upgrade_operation != Some(op) || st.gen != gen {
        Err(HostError::offline(
            "the Host update was cancelled or its connection changed",
        ))
    } else {
        Ok(())
    }
}

/// D13: the Ring Host of release update `op` cannot reach the release server. Download what
/// it was asked to install for its machine type (`daemon.update-info`) from this Desktop's
/// release source and verify all of it before anything is sent (signature, checksum, stamp;
/// for the xshell app the signature, the version it names and the AppImage format; the Host
/// checks again). Then send the xshell app build first, then the Daemon build, with their
/// signatures (`daemon.stage-*`, phase `installing`), and ask the Host to restart into them
/// (`daemon.upgrade-selected`), or, when only its xshell app is updated, to replace it
/// (`daemon.desktop-apply`). A dev build without a Daemon build for that machine type falls
/// back to the stable release when that is newer than the Host, as the Host itself would
/// (amendment 13); the version actually sent is the one the Host must come back on.
fn send_release_build(
    sh: &Arc<Shared>,
    link: &Arc<Link>,
    op: u64,
    gen: u64,
    name: &str,
    cancel: &CancelToken,
    once: &Arc<Once<Reply>>,
) -> Result<(), HostError> {
    check_upgrade(sh, op, gen, cancel)?;
    let (daemon, ask) = {
        let st = sh.lock();
        let (Some((_, d)), Some(ask)) = (st.release_asked.clone(), st.machine_asked.clone()) else {
            return Err(HostError::offline(release_download_failed(name)));
        };
        (d, ask)
    };
    let between = || check_upgrade(sh, op, gen, cancel);
    let info = crate::stage::update_info(link).map_err(|e| {
        xshell_protocol::diag!("xshell: host {name}: update-info: {}", e.message);
        HostError::offline(ring_offline(name))
    })?;
    between()?;
    let failed = |e: &dyn std::fmt::Display| {
        xshell_protocol::diag!("xshell: host {name}: cannot download the release here: {e}");
        HostError::offline(release_download_failed(name))
    };
    // The xshell app first (slice 4): a Host that cannot take it gets nothing.
    let desktop = match &ask.desktop {
        None => None,
        Some(_) if info.desktop_max_bytes.is_none() => {
            xshell_protocol::diag!("xshell: host {name}: it cannot receive the xshell app build");
            return Err(HostError::offline(desktop_no_room(name)));
        }
        Some(release) => {
            let download = match sh.mc.releases.fetch_desktop(release, cancel) {
                Err(crate::release::ReleaseFetchError::NotFound(e)) => {
                    xshell_protocol::diag!(
                        "xshell: host {name}: the xshell app build is missing: {e}"
                    );
                    return Err(HostError::offline(RING_NO_BUILD));
                }
                r => r.map_err(|e| failed(&e))?,
            };
            between()?;
            let signed = crate::release::verify_desktop(&sh.mc.update_key, release, download)
                .map_err(|e| {
                    xshell_protocol::diag!(
                        "xshell: host {name}: the downloaded xshell app failed verification: {e}"
                    );
                    HostError::offline(desktop_bad(name))
                })?;
            Some(signed)
        }
    };
    let signed = match &ask.daemon {
        None => None,
        Some(asked) => {
            let mut version = asked.clone();
            let download = match sh.mc.releases.fetch(&version, &info.target, cancel) {
                Err(crate::release::ReleaseFetchError::NotFound(e))
                    if xshell_release::is_dev_version(&version) =>
                {
                    let stable = sh
                        .mc
                        .latest_releases()
                        .stable
                        .filter(|s| crate::version::release_outdated(Some(s), &daemon));
                    match stable {
                        Some(s) => {
                            xshell_protocol::diag!(
                                "xshell: host {name}: {version} has no build for {}: {e}; sending {s}",
                                info.target
                            );
                            version = s;
                            sh.mc
                                .releases
                                .fetch(&version, &info.target, cancel)
                                .map_err(|e| failed(&e))?
                        }
                        None => return Err(HostError::offline(RING_NO_BUILD)),
                    }
                }
                Err(crate::release::ReleaseFetchError::NotFound(e)) => {
                    xshell_protocol::diag!(
                        "xshell: host {name}: no build for {}: {e}",
                        info.target
                    );
                    return Err(HostError::offline(RING_NO_BUILD));
                }
                r => r.map_err(|e| failed(&e))?,
            };
            between()?;
            let signed = crate::release::verify_download(&sh.mc.update_key, &version, download)
                .map_err(|e| {
                    xshell_protocol::diag!(
                        "xshell: host {name}: the downloaded release failed verification: {e}"
                    );
                    HostError::offline(release_bad(name))
                })?;
            Some(signed)
        }
    };
    if desktop.is_none() && signed.is_none() {
        return Err(HostError::offline(release_download_failed(name)));
    }
    {
        let mut st = sh.lock();
        if st.upgrade_operation == Some(op) {
            st.status.phase = Some(Phase::Installing);
            st.release_asked = None;
            sh.publish(&mut st);
        }
    }
    let staged = |e: crate::stage::StageError, bad: &str| match e {
        crate::stage::StageError::NoBuild { target, detail } => {
            xshell_protocol::diag!(
                "xshell: host {name}: cannot send the build for {target}: {detail}"
            );
            HostError::offline(if bad == "desktop" {
                desktop_no_room(name)
            } else {
                RING_NO_BUILD.to_string()
            })
        }
        // The Host refused the build: it failed the Host's own checks.
        crate::stage::StageError::Failed(e) if e.code == HostErrorCode::Remote => {
            xshell_protocol::diag!(
                "xshell: host {name}: the Host refused the {bad} build: {}",
                e.message
            );
            desktop_failure(name, &e).unwrap_or_else(|| {
                HostError::offline(if bad == "desktop" {
                    desktop_bad(name)
                } else {
                    release_bad(name)
                })
            })
        }
        // The transfer itself was lost (the link or the Relay dropped it, or it timed
        // out): say so in approved words, never "hasn't reconnected".
        crate::stage::StageError::Failed(e)
            if matches!(
                e.code,
                crate::HostErrorCode::Offline | crate::HostErrorCode::Timeout
            ) =>
        {
            xshell_protocol::diag!("xshell: host {name}: update transfer failed: {}", e.message);
            HostError::offline(ring_offline(name))
        }
        crate::stage::StageError::Failed(e) => e,
    };
    if let Some(d) = &desktop {
        crate::stage::stage_desktop_over_link(link, &info, d, &between)
            .map_err(|e| staged(e, "desktop"))?;
    }
    let dir = match &signed {
        Some(b) => Some(
            crate::stage::stage_over_link(link, &info, b, &between)
                .map_err(|e| staged(e, "Daemon"))?,
        ),
        None => None,
    };
    let desktop_version = desktop.map(|d| d.version);
    let adopt = ask.adopt.map(|c| c.as_str().to_string());
    let Some((signed, dir)) = signed.zip(dir) else {
        // Only the xshell app: replaced without a Daemon update.
        let version = desktop_version.expect("a part was sent");
        apply_desktop(sh, link, op, gen, name, version, adopt, cancel, once);
        return Ok(());
    };
    {
        let mut st = sh.lock();
        if cancel.is_cancelled() || st.upgrade_operation != Some(op) || st.gen != gen {
            return Err(HostError::offline(
                "the Host update was cancelled or its connection changed",
            ));
        }
        st.upgrade_identity = Some((signed.version.clone(), Some(signed.build.clone())));
        st.status.update_resolved_version = Some(signed.version.clone());
        st.ring_update = Some((dir, Instant::now()));
        st.status.phase = Some(Phase::Preparing);
        sh.publish(&mut st);
    }
    request_upgrade(
        sh,
        link,
        op,
        gen,
        true,
        Some((signed.version, signed.build)),
        Machine {
            desktop: desktop_version,
            channel: adopt,
        },
        once.clone(),
    );
    Ok(())
}

/// Slice 4: the Ring Host's Daemon is current and only its xshell app is updated, to
/// `version` prepared there (`daemon.desktop-apply`). The Host replaces the app and
/// restarts it; the operation ends with its answer (no Daemon restart). The new app version
/// arrives as `daemon.desktop`.
#[allow(clippy::too_many_arguments)]
fn apply_desktop(
    sh: &Arc<Shared>,
    link: &Arc<Link>,
    op: u64,
    gen: u64,
    name: &str,
    version: String,
    channel: Option<String>,
    cancel: &CancelToken,
    once: &Arc<Once<Reply>>,
) {
    if let Err(e) = check_upgrade(sh, op, gen, cancel) {
        finish_upgrade(sh, op, Some(&e));
        return once.call(Err(e));
    }
    {
        let mut st = sh.lock();
        if st.upgrade_operation == Some(op) {
            st.status.update_resolved_version = Some(version.clone());
            sh.publish(&mut st);
        }
    }
    let weak = Arc::downgrade(sh);
    let o = once.clone();
    let name = name.to_string();
    let w: Waiter = Box::new(move |r| {
        let r = r.map_err(|e| {
            xshell_protocol::diag!(
                "xshell: host {name}: replacing the xshell app failed: {}",
                e.message
            );
            desktop_failure(&name, &e).unwrap_or_else(|| {
                if matches!(e.code, HostErrorCode::Offline | HostErrorCode::Timeout) {
                    HostError::offline(ring_offline(&name))
                } else {
                    HostError::offline(desktop_bad(&name))
                }
            })
        });
        if let Some(sh) = weak.upgrade() {
            finish_upgrade(&sh, op, r.as_ref().err());
        }
        o.call(r);
    });
    if let Err(e) = link.request(
        ClientMsg::DaemonDesktopApply { version, channel },
        sh.mc.term_timeout,
        w,
    ) {
        finish_upgrade(sh, op, Some(&e));
        once.call(Err(e));
    }
}

/// D5: the Ring Host downloads and installs the latest release (`daemon.update-latest`,
/// phase `preparing`), then restarts into it like any Ring update, expected back on the
/// version and build it answered. With `machine` (slice 4) it also prepares the xshell app
/// registered there, which the restart then replaces too; when its Daemon is current and
/// only the app was prepared, the app is replaced without a Daemon restart
/// ([`apply_desktop`]). `Ok(false)`: the operation is finished (current already, or the app
/// replaced) without a Daemon restart; `Ok(true)`: the restart was requested.
#[allow(clippy::too_many_arguments)]
fn upgrade_from_release(
    sh: &Arc<Shared>,
    link: &Arc<Link>,
    op: u64,
    gen: u64,
    name: &str,
    channel: Option<crate::release::Channel>,
    machine: bool,
    cancel: &CancelToken,
    once: &Arc<Once<Reply>>,
) -> Result<bool, ReleaseFailure> {
    check_upgrade(sh, op, gen, cancel).map_err(ReleaseFailure::plain)?;
    let (tx, rx) = std::sync::mpsc::channel();
    link.request(
        ClientMsg::DaemonUpdateLatest {
            channel: channel.map(|c| c.as_str().to_string()),
            machine,
        },
        update_latest_wait(machine),
        Box::new(move |r| {
            let _ = tx.send(r);
        }),
    )
    .map_err(|e| release_failure(name, e))?;
    let answer = loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(r) => break r.map_err(|e| release_failure(name, e))?,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                check_upgrade(sh, op, gen, cancel).map_err(ReleaseFailure::plain)?
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(release_failure(
                    name,
                    HostError::offline("the update request was dropped"),
                ))
            }
        }
    };
    let answer = serde_json::from_value::<xshell_protocol::msg::UpdateLatest>(answer)
        .map_err(|e| release_failure(name, HostError::new(HostErrorCode::Remote, e.to_string())))?;
    let adopt = {
        let st = sh.lock();
        st.machine_asked
            .as_ref()
            .and_then(|a| a.adopt)
            .map(|c| c.as_str().to_string())
    };
    if let (true, Some(desktop)) = (answer.current, answer.desktop.clone()) {
        apply_desktop(sh, link, op, gen, name, desktop, adopt, cancel, once);
        return Ok(false);
    }
    if answer.current {
        // Nothing newer for this Host after all (this Desktop's latest value is ahead of
        // what the release server gave it): withdraw the release this update was asked
        // with, only while the Host still runs the version it ran then, and only until the
        // Desktop's next refresh of the latest value. A value learnt meanwhile stays offered.
        {
            let mut st = sh.lock();
            if st.upgrade_operation == Some(op) {
                let asked = st.release_asked.take();
                let desktop = st.status.installed_desktop_version.clone();
                st.release_current = asked
                    .filter(|(_, v)| st.status.daemon_version.as_deref() == Some(v.as_str()))
                    .map(|(l, v)| (l, v, desktop));
            }
        }
        finish_upgrade(sh, op, None);
        once.call(Ok(Value::Null));
        return Ok(false);
    }
    let (Some(build), Some(dir)) = (answer.build, answer.dir) else {
        return Err(release_failure(
            name,
            HostError::new(
                HostErrorCode::Remote,
                "an answer without build or directory",
            ),
        ));
    };
    {
        // Only the operation that asked restarts the Host, on the link it asked over.
        let mut st = sh.lock();
        if cancel.is_cancelled() || st.upgrade_operation != Some(op) || st.gen != gen {
            return Err(ReleaseFailure::plain(HostError::offline(
                "the Host update was cancelled or its connection changed",
            )));
        }
        st.upgrade_identity = Some((answer.version.clone(), Some(build.clone())));
        st.status.update_resolved_version = Some(answer.version.clone());
        // A reconnect of another build then asks whether this update was rolled back.
        st.ring_update = Some((dir, Instant::now()));
    }
    request_upgrade(
        sh,
        link,
        op,
        gen,
        true,
        Some((answer.version, build)),
        // The machine follows this Desktop's channel (`update.channel.description`),
        // whether or not its app was part of this update.
        Machine {
            channel: adopt,
            desktop: answer.desktop,
        },
        once.clone(),
    );
    Ok(true)
}

/// The xshell app on a Windows machine is not ready to take an update (copy
/// `update.ownerUnavailable`, slice 5).
pub fn owner_unavailable(name: &str) -> String {
    format!(
        "{MARK_OWNER_UNAVAILABLE}: The xshell app on {name} is still starting and cannot take the update yet. Try again in a moment."
    )
}

/// How long an owner `daemon.update-latest` may take: the owning Desktop downloads the
/// installer within the Daemon's wait (slice 5).
/// At most this many owner updates are held for a link not adopted yet (the Daemon sends one
/// at a time; the bound only keeps a misbehaving peer from growing the buffer).
const OWNER_PENDING_MAX: usize = 4;
/// How long a `term.rights` grant may take: a removal's is answered once the Desktop removed
/// the device, which the Daemon waits up to 45 s for (slice 6, R8).
pub(crate) const GRANT_TIMEOUT: Duration = Duration::from_secs(60);
/// Ring operations held before adoption, and nonces open at once, per link (slice 6).
const RING_PENDING_MAX: usize = 8;
const RING_NONCES_MAX: usize = 16;

fn owner_update_wait() -> Duration {
    Duration::from_secs(xshell_protocol::msg::OWNER_UPDATE_WAIT_SECS + 60)
}

/// A refusal of an owner update, in approved words (slice 5); `None`: not one of its own.
fn owner_failure(name: &str, e: &HostError) -> Option<HostError> {
    if e.code != HostErrorCode::Remote {
        return None;
    }
    let m = e.message.as_str();
    if m.starts_with(xshell_protocol::msg::OWNER_UPDATE_UNAVAILABLE) {
        Some(HostError::new(HostErrorCode::Busy, owner_unavailable(name)))
    } else if m.starts_with(xshell_protocol::msg::OWNER_UPDATE_UNKNOWN) {
        Some(HostError::offline(release_download_failed(name)))
    } else {
        desktop_failure(name, e)
    }
}

/// Slice 5: update a Windows machine whose owning Desktop updates it (`--owner-updates`).
/// Its Daemon asks that Desktop to download and verify its channel's installer
/// (`daemon.update-latest`, answered with an `owner` [`xshell_protocol::msg::UpdateLatest`]);
/// when the machine cannot reach the release server, this Desktop downloads the installer,
/// verifies it and stages it (`windows-installer`, D13). Then `daemon.update-commit`: the
/// Desktop there installs and restarts, and the machine is expected back on the version
/// alone (an installer has no readable build stamp).
#[allow(clippy::too_many_arguments)]
fn owner_upgrade(
    sh: &Arc<Shared>,
    link: &Arc<Link>,
    op: u64,
    gen: u64,
    name: &str,
    channel: Option<crate::release::Channel>,
    cancel: &CancelToken,
    once: &Arc<Once<Reply>>,
) {
    let fail = |e: HostError| {
        finish_upgrade(sh, op, Some(&e));
        once.call(Err(e));
    };
    if let Err(e) = check_upgrade(sh, op, gen, cancel) {
        return fail(e);
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let asked = link.request(
        ClientMsg::DaemonUpdateLatest {
            channel: channel.map(|c| c.as_str().to_string()),
            machine: true,
        },
        owner_update_wait(),
        Box::new(move |r| {
            let _ = tx.send(r);
        }),
    );
    if let Err(e) = asked {
        return fail(release_failure(name, e).error);
    }
    let answer = loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(r) => break r,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if let Err(e) = check_upgrade(sh, op, gen, cancel) {
                    return fail(e);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return fail(HostError::offline(ring_offline(name)));
            }
        }
    };
    let answer = match answer {
        Ok(v) => v,
        Err(e) => {
            if let Some(mapped) = owner_failure(name, &e) {
                xshell_protocol::diag!("xshell: host {name}: owner update refused: {}", e.message);
                return fail(mapped);
            }
            let failure = release_failure(name, e);
            if !failure.fetch_here {
                return fail(failure.error);
            }
            // D13: this Desktop downloads the installer and sends it.
            xshell_protocol::diag!(
                "xshell: host {name}: sending the xshell installer from this Desktop"
            );
            match send_owner_installer(sh, link, op, gen, name, cancel) {
                Ok((op_id, version)) => {
                    return owner_commit(sh, link, op, gen, name, op_id, version, once)
                }
                Err(e) => return fail(e),
            }
        }
    };
    let answer = match serde_json::from_value::<xshell_protocol::msg::UpdateLatest>(answer) {
        Ok(a) if a.owner => a,
        Ok(_) => return fail(HostError::offline(release_download_failed(name))),
        Err(e) => return fail(HostError::new(HostErrorCode::Remote, e.to_string())),
    };
    if answer.current {
        // Nothing newer for this machine after all: withdraw the offer as for a Ring Host.
        {
            let mut st = sh.lock();
            if st.upgrade_operation == Some(op) {
                let asked = st.release_asked.take();
                let desktop = st.status.installed_desktop_version.clone();
                st.release_current = asked
                    .filter(|(_, v)| st.status.daemon_version.as_deref() == Some(v.as_str()))
                    .map(|(l, v)| (l, v, desktop));
            }
        }
        finish_upgrade(sh, op, None);
        return once.call(Ok(Value::Null));
    }
    let Some(op_id) = answer.op else {
        return fail(HostError::new(
            HostErrorCode::Remote,
            "an owner answer without an operation",
        ));
    };
    owner_commit(sh, link, op, gen, name, op_id, answer.version, once)
}

/// D13 for a Windows machine (slice 5): the installer its channel announces, downloaded,
/// verified (signature, the version it names, a Windows program) and staged for its owning
/// Desktop. Returns the owner operation and the version.
fn send_owner_installer(
    sh: &Arc<Shared>,
    link: &Arc<Link>,
    op: u64,
    gen: u64,
    name: &str,
    cancel: &CancelToken,
) -> Result<(uuid::Uuid, String), HostError> {
    check_upgrade(sh, op, gen, cancel)?;
    let ask = sh
        .lock()
        .machine_asked
        .clone()
        .ok_or_else(|| HostError::offline(release_download_failed(name)))?;
    let Some(release) = ask.desktop else {
        return Err(HostError::offline(RING_NO_BUILD));
    };
    let between = || check_upgrade(sh, op, gen, cancel);
    let info = crate::stage::update_info(link).map_err(|e| {
        xshell_protocol::diag!("xshell: host {name}: update-info: {}", e.message);
        HostError::offline(ring_offline(name))
    })?;
    between()?;
    let download = match sh.mc.releases.fetch_desktop(&release, cancel) {
        Err(crate::release::ReleaseFetchError::NotFound(e)) => {
            xshell_protocol::diag!("xshell: host {name}: the xshell installer is missing: {e}");
            return Err(HostError::offline(RING_NO_BUILD));
        }
        Err(e) => {
            xshell_protocol::diag!("xshell: host {name}: cannot download the installer here: {e}");
            return Err(HostError::offline(release_download_failed(name)));
        }
        Ok(d) => d,
    };
    between()?;
    // Nothing that fails here is ever sent.
    let signed =
        crate::release::verify_installer(&sh.mc.update_key, &release, download).map_err(|e| {
            xshell_protocol::diag!(
                "xshell: host {name}: the downloaded installer failed verification: {e}"
            );
            HostError::offline(desktop_bad(name))
        })?;
    {
        let mut st = sh.lock();
        if st.upgrade_operation == Some(op) {
            st.status.phase = Some(Phase::Installing);
            st.release_asked = None;
            sh.publish(&mut st);
        }
    }
    let channel = ask.adopt.map(|c| c.as_str().to_string());
    let op_id = crate::stage::stage_installer_over_link(link, &info, &signed, channel, &between)
        .map_err(|e| match e {
            crate::stage::StageError::NoBuild { target, detail } => {
                xshell_protocol::diag!(
                    "xshell: host {name}: cannot send the installer to {target}: {detail}"
                );
                HostError::offline(desktop_no_room(name))
            }
            crate::stage::StageError::Failed(e) => {
                xshell_protocol::diag!(
                    "xshell: host {name}: the installer was refused: {}",
                    e.message
                );
                owner_failure(name, &e).unwrap_or_else(|| {
                    if matches!(e.code, HostErrorCode::Offline | HostErrorCode::Timeout) {
                        HostError::offline(ring_offline(name))
                    } else if e.code == HostErrorCode::Remote {
                        HostError::offline(desktop_bad(name))
                    } else {
                        e
                    }
                })
            }
        })?;
    Ok((op_id, signed.version))
}

/// Slice 5: install owner operation `op_id` (`daemon.update-commit`); the machine restarts
/// and the supervisor waits for a link whose hello names `version`.
#[allow(clippy::too_many_arguments)]
fn owner_commit(
    sh: &Arc<Shared>,
    link: &Arc<Link>,
    op: u64,
    gen: u64,
    name: &str,
    op_id: uuid::Uuid,
    version: String,
    once: &Arc<Once<Reply>>,
) {
    {
        let mut st = sh.lock();
        if st.upgrade_operation != Some(op) || st.gen != gen {
            drop(st);
            let e = HostError::offline("the Host update was cancelled or its connection changed");
            finish_upgrade(sh, op, Some(&e));
            return once.call(Err(e));
        }
        st.upgrade_identity = Some((version.clone(), None));
        st.status.update_resolved_version = Some(version.clone());
        st.status.phase = Some(Phase::Preparing);
        sh.publish(&mut st);
    }
    let weak = Arc::downgrade(sh);
    let o = once.clone();
    let name = name.to_string();
    let w: Waiter = Box::new(move |r| {
        // As for `daemon.upgrade-selected`: a link lost after the commit was sent counts as
        // accepted; the machine coming back (or not) on `version` decides.
        let r = if r.as_ref().err().is_some_and(link_lost) {
            Ok(Value::Null)
        } else {
            r
        };
        let r = r.map_err(|e| {
            xshell_protocol::diag!("xshell: host {name}: update commit refused: {}", e.message);
            owner_failure(&name, &e).unwrap_or_else(|| {
                if update_busy(&e) || e.message.contains("busy") {
                    HostError::new(HostErrorCode::Busy, ring_busy(&name))
                } else if matches!(e.code, HostErrorCode::Offline | HostErrorCode::Timeout) {
                    HostError::offline(ring_offline(&name))
                } else {
                    e
                }
            })
        });
        if let Some(sh) = weak.upgrade() {
            match &r {
                Ok(_) => accept_upgrade(&sh, op, gen, true),
                Err(e) => finish_upgrade(&sh, op, Some(e)),
            }
        }
        o.call(r);
    });
    if let Err(e) = link.request(
        ClientMsg::DaemonUpdateCommit { op: op_id, version },
        sh.mc.term_timeout,
        w,
    ) {
        finish_upgrade(sh, op, Some(&e));
        once.call(Err(e));
    }
}

/// The link closed while a request waited for its answer (not a refusal, not a timeout).
fn link_lost(e: &HostError) -> bool {
    e.code == HostErrorCode::Offline && e.message.starts_with("connection lost")
}

fn finish_upgrade(sh: &Shared, op: u64, error: Option<&HostError>) {
    let mut st = sh.lock();
    if st.upgrade_operation != Some(op) {
        return;
    }
    st.upgrade_operation = None;
    st.upgrading = false;
    st.upgrade_expect = false;
    st.upgrade_identity = None;
    st.upgrade_deadline = None;
    st.upgrade_complete_deadline = None;
    st.status.phase = None;
    if let Some(e) = error {
        st.status.last_error = Some(e.message.clone());
        st.status.error_hint = Some(crate::HostErrorHint::UpdateFailed);
    }
    sh.publish(&mut st);
}

/// The preparation worker stays alive until this operation finishes. Its deadline is
/// independent of an SSH probe/dial that may currently block the supervisor.
fn wait_upgrade_completion(sh: &Shared, op: u64, cancel: &CancelToken) {
    let mut st = sh.lock();
    loop {
        if st.upgrade_operation != Some(op) {
            return;
        }
        if cancel.is_cancelled() {
            drop(st);
            finish_upgrade(
                sh,
                op,
                Some(&HostError::offline("the Host update was cancelled")),
            );
            return;
        }
        expire_upgrade(sh, &mut st);
        if st.upgrade_operation != Some(op) {
            return;
        }
        st = sh.cv.wait_timeout(st, Duration::from_millis(50)).unwrap().0;
    }
}

pub(crate) fn expire_upgrade(sh: &Shared, st: &mut State) {
    if st
        .upgrade_complete_deadline
        .is_some_and(|d| d <= Instant::now())
    {
        st.upgrade_operation = None;
        st.upgrading = false;
        st.upgrade_expect = false;
        st.upgrade_identity = None;
        st.upgrade_deadline = None;
        st.upgrade_complete_deadline = None;
        st.status.phase = None;
        st.status.last_error = Some(if matches!(st.cfg.route, HostRoute::Relay(_)) {
            ring_not_back(&st.cfg.name)
        } else {
            "This Host did not reconnect with this Desktop’s build. Check that xshell is still open there, then reconnect.".into()
        });
        st.status.error_hint = Some(crate::HostErrorHint::UpdateFailed);
        sh.publish(st);
    }
}

pub(crate) fn accept_upgrade(sh: &Shared, op: u64, original_gen: u64, rpc: bool) {
    let mut st = sh.lock();
    if st.upgrade_operation != Some(op) {
        return;
    }
    // A successful blocking stop can return after the supervisor has already adopted
    // its successor. Only a newer usable exact connection can complete this operation;
    // the original connection (notably a same-build mode switch) never counts.
    if !rpc
        && st.gen > original_gen
        && st.status.link_generation == st.gen
        && !st.link_closed
        && st.link().is_some()
        && st.status.usable()
        && st.status.daemon_version.as_deref() == Some(sh.mc.desktop_version.as_str())
        && sh
            .mc
            .desktop_build
            .as_ref()
            .is_none_or(|build| crate::version::same_build(st.status.daemon_build.as_ref(), build))
    {
        st.upgrade_operation = None;
        st.upgrading = false;
        st.upgrade_expect = false;
        st.upgrade_identity = None;
        st.upgrade_deadline = None;
        st.upgrade_complete_deadline = None;
        st.status.phase = None;
        st.status.last_error = None;
        st.status.error_hint = None;
        sh.publish(&mut st);
        sh.cv.notify_all();
        return;
    }
    st.upgrade_expect = true;
    st.status.phase = Some(Phase::Upgrading);
    sh.publish(&mut st);
    st.upgrade_complete_deadline = Some(Instant::now() + Duration::from_secs(120));
    if rpc {
        st.upgrade_deadline = Some(Instant::now() + sh.mc.upgrade_close_timeout);
    }
    sh.cv.notify_all();
}

/// The xshell app part of `daemon.upgrade-selected` (slice 4): the app version prepared on
/// the Host, replaced together with the Daemon, and the channel it adopts.
#[derive(Default)]
struct Machine {
    desktop: Option<String>,
    channel: Option<String>,
}

/// `identity`: the installed build to select when it is not this Desktop's (a release the
/// Host installed itself); used only with `selected`, as is `machine`.
#[allow(clippy::too_many_arguments)]
fn request_upgrade(
    sh: &Arc<Shared>,
    link: &Arc<Link>,
    op: u64,
    original_gen: u64,
    selected: bool,
    identity: Option<(String, xshell_protocol::build::BuildId)>,
    machine: Machine,
    once: Arc<Once<Reply>>,
) {
    let msg = if selected {
        let (version, build) = match identity {
            Some(i) => i,
            None => {
                let Some(build) = sh.mc.desktop_build.clone() else {
                    let e = HostError::offline("this Desktop's exact build is unknown");
                    finish_upgrade(sh, op, Some(&e));
                    return once.call(Err(e));
                };
                (sh.mc.desktop_version.clone(), build)
            }
        };
        ClientMsg::DaemonUpgradeSelected {
            version,
            build,
            desktop: machine.desktop,
            channel: machine.channel,
        }
    } else {
        ClientMsg::DaemonUpgrade
    };
    let weak = Arc::downgrade(sh);
    let o = once.clone();
    let w: Waiter = Box::new(move |r| {
        let mut r = r;
        // The Daemon answers and then restarts; its goodbye can overtake the answer (over
        // the Relay especially). A link lost after the request was sent therefore counts as
        // accepted: what comes back (version and build) decides the outcome.
        if r.as_ref().err().is_some_and(link_lost) {
            xshell_protocol::diag!("xshell: the link closed before the update request was answered; waiting for the Host");
            r = Ok(Value::Null);
        }
        if let Some(sh) = weak.upgrade() {
            // The Host is busy with another update (one still on trial), or refused the
            // xshell app part: say so in the approved words, at once.
            if let Err(e) = &r {
                let name = sh.lock().cfg.name.clone();
                if let Some(d) = desktop_failure(&name, e) {
                    xshell_protocol::diag!("xshell: host {name}: update refused: {}", e.message);
                    r = Err(d);
                } else if update_busy(e) {
                    xshell_protocol::diag!("xshell: host {name}: update refused: {}", e.message);
                    r = Err(HostError::new(HostErrorCode::Busy, ring_busy(&name)));
                }
            }
            match &r {
                Ok(_) => accept_upgrade(&sh, op, original_gen, true),
                Err(e) => {
                    if e.code == crate::HostErrorCode::Remote
                        && e.message == xshell_protocol::DESKTOP_OWNED_UPGRADE_REFUSED
                    {
                        let mut st = sh.lock();
                        if st.gen == original_gen && st.upgrade_operation == Some(op) {
                            st.status.update_unavailable =
                                Some(crate::status::UpdateUnavailable::DesktopOwned);
                        }
                    }
                    finish_upgrade(&sh, op, Some(e));
                }
            }
        }
        o.call(r);
    });
    if let Err(e) = link.request(msg, sh.mc.term_timeout, w) {
        finish_upgrade(sh, op, Some(&e));
        once.call(Err(e));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// M3: every refusal of the xshell app part ends the update with the marker the
    /// frontend turns into its approved words (`updateErrorLine`); "not older" is the
    /// approved "already up to date" text. Also through the release-update mapping.
    #[test]
    fn desktop_part_refusals_carry_the_frontend_markers() {
        use xshell_protocol::msg::{
            OWNER_UPDATE_UNAVAILABLE, UPDATE_DESKTOP_BAD_BUILD, UPDATE_DESKTOP_BUSY,
            UPDATE_DESKTOP_NONE, UPDATE_DESKTOP_NOT_NEWER, UPDATE_DESKTOP_NO_ROOM,
        };
        let remote = |m: &str| HostError::new(HostErrorCode::Remote, format!("{m}: detail"));
        for (refusal, marker) in [
            (UPDATE_DESKTOP_BAD_BUILD, Some(MARK_DESKTOP_BAD)),
            (UPDATE_DESKTOP_BUSY, Some(MARK_DESKTOP_BUSY)),
            (UPDATE_DESKTOP_NO_ROOM, Some(MARK_DESKTOP_NO_ROOM)),
            (UPDATE_DESKTOP_NONE, Some(MARK_DESKTOP_CHANGED)),
            (UPDATE_DESKTOP_NOT_NEWER, None),
        ] {
            let e = desktop_failure("b3", &remote(refusal)).expect(refusal);
            let via = release_failure("b3", remote(refusal));
            assert!(!via.fetch_here, "{refusal}");
            assert_eq!(via.error.message, e.message, "{refusal}");
            match marker {
                Some(m) => assert!(e.message.starts_with(m), "{refusal}: {}", e.message),
                None => assert_eq!(e.message, "b3 is already up to date."),
            }
        }
        let e = owner_failure("w1", &remote(OWNER_UPDATE_UNAVAILABLE)).unwrap();
        assert!(
            e.message.starts_with(MARK_OWNER_UNAVAILABLE),
            "{}",
            e.message
        );
        // Not a Desktop-part refusal: no marker invented.
        assert!(desktop_failure("b3", &remote("something else")).is_none());
        assert!(desktop_failure("b3", &HostError::offline(UPDATE_DESKTOP_BUSY)).is_none());
    }

    /// Amendment 17: a machine update's request outlasts the Host's own deadlines (manifest
    /// 2 min, app download 15 min, Daemon fetch 2 min, `xshelld::latest`).
    #[test]
    fn machine_update_wait_covers_the_app_download() {
        assert_eq!(update_latest_wait(false), UPDATE_LATEST_WAIT);
        assert!(update_latest_wait(true) > Duration::from_secs((2 + 15 + 2) * 60 + 120));
    }
    use crate::link::testpeer::*;
    use crate::manager::tests::{test_config, NullObserver};
    use serde_json::json;
    use std::sync::mpsc;
    use xshell_core::launch::LaunchSpec;
    use xshell_protocol::msg::{Hello, ProtocolRange, ServerMsg};

    #[derive(Default)]
    pub struct VecSink {
        pub data: Mutex<Vec<u8>>,
        pub exits: Mutex<Vec<(i32, u64)>>,
        pub sizes: Mutex<Vec<(u16, u16)>>,
        pub gone: std::sync::atomic::AtomicBool,
    }

    impl TermSink for VecSink {
        fn data(&self, b: &[u8]) -> bool {
            if self.gone.load(std::sync::atomic::Ordering::SeqCst) {
                return false;
            }
            self.data.lock().unwrap().extend_from_slice(b);
            true
        }
        fn exit(&self, code: i32, bytes: u64) {
            self.exits.lock().unwrap().push((code, bytes));
        }
        fn size(&self, cols: u16, rows: u16) {
            self.sizes.lock().unwrap().push((cols, rows));
        }
    }

    impl VecSink {
        pub fn text(&self) -> String {
            String::from_utf8_lossy(&self.data.lock().unwrap()).into_owned()
        }
        pub fn wait_text(&self, needle: &str) -> String {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let t = self.text();
                if t.contains(needle) {
                    return t;
                }
                assert!(Instant::now() < deadline, "no {needle:?} in {t:?}");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    pub fn info(t: Uuid) -> TerminalInfo {
        TerminalInfo {
            rights: None,
            completion_attention: None,
            terminal: t,
            spec: LaunchSpec::default(),
            meta: Default::default(),
            created_at_ms: 1,
            pid: Some(2),
            exit_code: None,
            agent_status: None,
            status_at_ms: None,
            last_line: None,
            permission_prompt: None,
        }
    }

    fn shared() -> Arc<Shared> {
        shared_with(|_| {})
    }

    fn shared_with(tweak: impl FnOnce(&mut ManagerConfig)) -> Arc<Shared> {
        let mut mc = test_config(Arc::new(NullObserver));
        tweak(&mut mc);
        let mc = Arc::new(mc);
        Arc::new(Shared::new(
            crate::config::test_host("h_ab12cd34", "x"),
            mc,
            1,
        ))
    }

    /// What the supervisor does for one connection, over a scripted peer whose first list
    /// is `list`.
    fn connect(sh: &Arc<Shared>, list: Vec<TerminalInfo>) -> (Peer, Arc<Link>, u64) {
        let (p, l, g, left) = connect_with(sh, list, crate::link::LinkLimits::default());
        assert_eq!(left, 0);
        (p, l, g)
    }

    fn connect_with(
        sh: &Arc<Shared>,
        list: Vec<TerminalInfo>,
        limits: crate::link::LinkLimits,
    ) -> (Peer, Arc<Link>, u64, usize) {
        connect_full(sh, list, limits, &[])
    }

    /// [`connect`] to a Daemon advertising `caps`, adopted the way the supervisor does.
    /// [`connect`] to a Daemon that serves the file-transfer methods.
    fn connect_files(sh: &Arc<Shared>) -> (Peer, Arc<Link>, u64) {
        let (p, l, g, _) = connect_full(
            sh,
            vec![],
            crate::link::LinkLimits::default(),
            &[xshell_protocol::cap::FILE_TRANSFER],
        );
        (p, l, g)
    }

    pub(crate) fn connect_capable(
        sh: &Arc<Shared>,
        list: Vec<TerminalInfo>,
        caps: &[&str],
    ) -> Peer {
        connect_full(sh, list, crate::link::LinkLimits::default(), caps).0
    }

    pub(crate) fn connect_full(
        sh: &Arc<Shared>,
        list: Vec<TerminalInfo>,
        limits: crate::link::LinkLimits,
        caps: &[&str],
    ) -> (Peer, Arc<Link>, u64, usize) {
        let (io, mut peer) = pair();
        let caps: Vec<String> = caps.iter().map(|c| c.to_string()).collect();
        let mut b = msg_frame(&ServerMsg::Hello(Hello {
            protocol: ProtocolRange { min: 1, max: 1 },
            version: "1.5.0".into(),
            capabilities: caps.clone(),
            build: None,
            desktop: None,
        }));
        b.extend(terminals_frame(list));
        peer.write(&b);
        let gen = sh.begin_link(None);
        let (link, _, _) = Link::establish_with(
            io,
            ProtocolRange { min: 1, max: 1 },
            "1.5.0",
            None,
            sh.events(gen),
            Duration::from_secs(5),
            limits,
        )
        .unwrap();
        assert!(sh.wait_first_list(gen, Duration::from_secs(5)));
        let left = sh
            .adopt(gen, &link, |st| {
                st.status.set_kind(StatusKind::Connected);
                st.status.daemon_capabilities = caps;
            })
            .expect("adopted");
        peer.expect("hello");
        (peer, link, gen, left)
    }

    fn handle(sh: &Arc<Shared>) -> HostHandle {
        HostHandle {
            sh: sh.clone(),
            identity_access: None,
            generation_access: None,
            run: Mutex::new(None),
            retired: AtomicBool::new(false),
        }
    }

    #[test]
    fn identity_observations_are_link_bound_and_stale_results_cannot_restore_aliases() {
        let sh = shared();
        let (_old_peer, _old_link, old_gen) = connect(&sh, vec![]);
        let original = xshell_protocol::ring::DeviceKeys::generate()
            .unwrap()
            .sign_key();
        let changed = xshell_protocol::ring::DeviceKeys::generate()
            .unwrap()
            .sign_key();
        let h = handle(&sh);
        assert!(sh.observe_identity(old_gen, original));
        let (_new_peer, _new_link, current_gen) = connect(&sh, vec![]);
        assert!(sh.observe_identity(current_gen, changed));
        assert!(!sh.observe_identity(old_gen, original));
        assert!(
            !h.allows_ring_identity(&original),
            "stale original proof restored a contradictory alias"
        );
        assert!(sh.observe_identity(current_gen, original));
        assert!(!sh.observe_identity(old_gen, changed));
        assert!(
            h.allows_ring_identity(&original),
            "stale contradiction invalidated current proof"
        );
        h.reset(crate::config::test_host("h_ab12cd34", "new-target"), 2);
        let (_retarget_peer, _retarget_link, retarget_gen) = connect(&sh, vec![]);
        assert!(sh.observe_identity(retarget_gen, original));
        assert!(!sh.observe_identity(current_gen, changed));
        assert!(
            h.allows_ring_identity(&original),
            "pre-retarget proof changed the new target's association"
        );
    }

    /// Sol's review of #110: a broker Kick takes the endpoint's newest link generation, but
    /// a configured representative's identity-bound view must not kick a different Daemon
    /// now proven behind the same endpoint (same configuration, newer link).
    #[test]
    fn kick_through_identity_view_refuses_a_proven_foreign_daemon() {
        let sh = shared();
        let a = xshell_protocol::ring::DeviceKeys::generate()
            .unwrap()
            .sign_key();
        let b = xshell_protocol::ring::DeviceKeys::generate()
            .unwrap()
            .sign_key();
        let (_pa, _la, gen_a) = connect(&sh, vec![]);
        assert!(sh.observe_identity(gen_a, a));
        let owner = Arc::new(handle(&sh));
        let alias_a = HostHandle::for_identity(owner.clone(), a);
        let stale = owner.input_target();
        assert!(alias_a.kick_admitted().is_ok(), "A proven: Kick allowed");
        // The same endpoint now reaches B: config unchanged, link generation advanced.
        let (_pb, _lb, gen_b) = connect(&sh, vec![]);
        assert_eq!(
            owner.input_target().config_generation,
            stale.config_generation
        );
        assert_ne!(owner.input_target().link_generation, stale.link_generation);
        // Unproven newer link: retrying is allowed (that is how it gets proven).
        assert!(alias_a.kick_admitted().is_ok());
        assert!(sh.observe_identity(gen_b, b));
        assert_eq!(
            alias_a.kick_admitted().unwrap_err().code,
            HostErrorCode::Offline,
            "a stale Kick for A reached B"
        );
        // The broker's Kick generation (configuration only) would pass; identity refuses.
        assert!(HostHandle::for_generation(
            alias_a.clone(),
            InputTarget {
                config_generation: stale.config_generation,
                link_generation: owner.input_target().link_generation,
            }
        )
        .is_ok());
        // A view for B, and the unbound owner handle, may kick.
        assert!(HostHandle::for_identity(owner.clone(), b)
            .kick_admitted()
            .is_ok());
        assert!(owner.kick_admitted().is_ok());
    }

    fn res_slot<T: Send + 'static>() -> (Box<dyn FnOnce(T) + Send>, mpsc::Receiver<T>) {
        let (tx, rx) = mpsc::channel();
        (
            Box::new(move |r| {
                let _ = tx.send(r);
            }),
            rx,
        )
    }

    const T5: Duration = Duration::from_secs(5);

    fn assert_identity_access_refused(access: &HostHandle, terminal: Uuid) {
        let (waiter, receiver) = slot();
        access.call("list_dir".into(), json!({"path":"/"}), waiter);
        assert_eq!(
            receiver.recv_timeout(T5).unwrap().unwrap_err().code,
            HostErrorCode::Offline
        );
        let (waiter, receiver) = res_slot();
        access.term_open(
            OpenSpec {
                terminal,
                launch: LaunchSpec::default(),
                cols: 80,
                rows: 24,
                meta: Default::default(),
                first_message: None,
                adopt_existing: false,
            },
            Arc::new(VecSink::default()),
            waiter,
        );
        assert_eq!(
            receiver.recv_timeout(T5).unwrap().unwrap_err().code,
            HostErrorCode::Offline
        );
        let (waiter, receiver) = res_slot();
        access.term_attach(terminal, Arc::new(VecSink::default()), waiter);
        assert_eq!(
            receiver.recv_timeout(T5).unwrap().unwrap_err().code,
            HostErrorCode::Offline
        );
        let (waiter, receiver) = res_slot();
        access.term_relaunch(terminal, Some(true), None, waiter);
        assert_eq!(
            receiver.recv_timeout(T5).unwrap().unwrap_err().code,
            HostErrorCode::Offline
        );
        let (waiter, receiver) = slot();
        access.term_close(terminal, waiter);
        assert_eq!(
            receiver.recv_timeout(T5).unwrap().unwrap_err().code,
            HostErrorCode::Offline
        );
        let (waiter, receiver) = slot();
        access.term_update(terminal, Some("session".into()), None, waiter);
        assert_eq!(
            receiver.recv_timeout(T5).unwrap().unwrap_err().code,
            HostErrorCode::Offline
        );
        assert_eq!(
            access
                .term_input(terminal, "must not send".into(), None, None)
                .unwrap_err()
                .code,
            HostErrorCode::Offline
        );
        assert_eq!(
            access.term_resize(terminal, 1, 1).unwrap_err().code,
            HostErrorCode::Offline
        );
        assert_eq!(
            access.term_detach(terminal).unwrap_err().code,
            HostErrorCode::Offline
        );
    }

    #[test]
    fn identity_bound_access_admits_only_current_proven_links_and_keeps_direct_access() {
        let sh = shared();
        let terminal = Uuid::new_v4();
        let (mut first, _first_link, first_gen) = connect(&sh, vec![info(terminal)]);
        let owner = Arc::new(handle(&sh));
        let original = xshell_protocol::ring::DeviceKeys::generate()
            .unwrap()
            .sign_key();
        let changed = xshell_protocol::ring::DeviceKeys::generate()
            .unwrap()
            .sign_key();
        let access = HostHandle::for_identity(owner.clone(), original);
        assert!(Arc::ptr_eq(&access.sh, &owner.sh));
        assert!(Arc::ptr_eq(
            &access.identity_access.as_ref().unwrap().owner,
            &owner
        ));
        assert!(
            access.run.lock().unwrap().is_none(),
            "an alias view owns no second supervisor"
        );
        assert_identity_access_refused(&access, terminal);
        assert!(!access.status().usable());
        owner
            .term_input(terminal, "direct unknown".into(), None, None)
            .unwrap();
        assert_eq!(
            first.read_json()["data"],
            "direct unknown",
            "refused alias work escaped to the peer"
        );
        assert!(sh.observe_identity(first_gen, original));
        let (waiter, receiver) = slot();
        access.call("get_home_dir".into(), json!({}), waiter);
        let request = first.read_json();
        assert_eq!(request["t"], "call");
        first.reply(request["id"].as_u64().unwrap(), Ok(json!("original home")));
        assert_eq!(
            receiver.recv_timeout(T5).unwrap().unwrap(),
            json!("original home")
        );
        {
            let _blocked_delivery = sh.lock();
            let bounded_view = HostHandle::for_identity(owner.clone(), original);
            bounded_view
                .term_input(terminal, "identity proven".into(), None, None)
                .unwrap();
            bounded_view.term_resize(terminal, 100, 40).unwrap();
        }
        assert_eq!(first.read_json()["data"], "identity proven");
        assert_eq!(first.read_json()["cols"], 100);
        let (mut replacement, _replacement_link, replacement_gen) =
            connect(&sh, vec![info(terminal)]);
        assert!(
            !sh.observe_identity(first_gen, original),
            "old positive proof was accepted"
        );
        assert_identity_access_refused(&access, terminal);
        assert_eq!(
            sh.sizes.lock().unwrap().get(&terminal),
            Some(&(100, 40)),
            "refused Resize changed later replay state"
        );
        assert!(sh.observe_identity(replacement_gen, changed));
        assert_identity_access_refused(&access, terminal);
        owner
            .term_input(terminal, "independent changed identity".into(), None, None)
            .unwrap();
        assert_eq!(
            replacement.read_json()["data"],
            "independent changed identity",
            "alias request/notification reached replacement"
        );
        assert!(owner.status().usable());
        assert!(!access.status().usable());
        owner.reset(crate::config::test_host("h_ab12cd34", "retargeted"), 2);
        let (mut retargeted, _retargeted_link, retargeted_gen) = connect(&sh, vec![info(terminal)]);
        assert!(sh.observe_identity(retargeted_gen, original));
        assert_identity_access_refused(&access, terminal);
        owner
            .term_input(terminal, "independent retarget".into(), None, None)
            .unwrap();
        assert_eq!(retargeted.read_json()["data"], "independent retarget");
    }

    #[test]
    fn identity_bound_attachments_wait_for_current_proof_without_replaying_to_another_daemon() {
        let sh = shared();
        let terminal = Uuid::new_v4();
        let (mut first, _first_link, first_gen) = connect(&sh, vec![info(terminal)]);
        let owner = Arc::new(handle(&sh));
        let original = xshell_protocol::ring::DeviceKeys::generate()
            .unwrap()
            .sign_key();
        let changed = xshell_protocol::ring::DeviceKeys::generate()
            .unwrap()
            .sign_key();
        assert!(sh.observe_identity(first_gen, original));
        let access = HostHandle::for_identity(owner.clone(), original);
        let sink = Arc::new(VecSink::default());
        let (waiter, receiver) = res_slot();
        access.term_attach(terminal, sink.clone(), waiter);
        let request = first.read_json();
        assert_eq!(request["t"], "term.attach");
        first.reply(
            request["id"].as_u64().unwrap(),
            Ok(json!({"exitCode":null})),
        );
        receiver.recv_timeout(T5).unwrap().unwrap();
        access.term_resize(terminal, 100, 40).unwrap();
        assert_eq!(first.read_json()["t"], "term.resize");
        let (mut replacement, _replacement_link, replacement_gen) =
            connect(&sh, vec![info(terminal)]);
        replacement.write(&out_frame(terminal, b"UNPROVEN OUTPUT"));
        assert!(sh.observe_identity(replacement_gen, changed));
        replacement.write(&out_frame(terminal, b"FOREIGN OUTPUT"));
        let (waiter, receiver) = slot();
        owner.call("get_home_dir".into(), json!({}), waiter);
        let request = replacement.read_json();
        assert_eq!(
            request["t"], "call",
            "automatic Attach/Resize escaped before proof or to K2"
        );
        replacement.reply(
            request["id"].as_u64().unwrap(),
            Ok(json!("replacement home")),
        );
        receiver.recv_timeout(T5).unwrap().unwrap();
        assert_eq!(
            sink.text(),
            "",
            "a retained identity-bound sink received another Daemon's output"
        );
        let (mut returning, _returning_link, returning_gen) = connect(&sh, vec![info(terminal)]);
        owner
            .term_input(terminal, "unknown again".into(), None, None)
            .unwrap();
        assert_eq!(returning.read_json()["t"], "term.input");
        assert!(sh.observe_identity(returning_gen, original));
        let attach = returning.read_json();
        assert_eq!(attach["t"], "term.attach");
        assert_eq!(returning.read_json()["cols"], 100);
        returning.reply(attach["id"].as_u64().unwrap(), Ok(json!({"exitCode":null})));
        returning.write(&out_frame(terminal, b"ORIGINAL OUTPUT"));
        sink.wait_text("ORIGINAL OUTPUT");
    }

    #[test]
    fn identity_proof_under_backpressure_requests_bounded_attachment_retry() {
        let sh = shared();
        let terminals = [Uuid::new_v4(), Uuid::new_v4()];
        let (mut first, _first_link, first_gen) =
            connect(&sh, terminals.iter().copied().map(info).collect());
        let owner = Arc::new(handle(&sh));
        let key = xshell_protocol::ring::DeviceKeys::generate()
            .unwrap()
            .sign_key();
        assert!(sh.observe_identity(first_gen, key));
        let access = HostHandle::for_identity(owner.clone(), key);
        for terminal in terminals {
            let (waiter, receiver) = res_slot();
            access.term_attach(terminal, Arc::new(VecSink::default()), waiter);
            let request = first.read_json();
            first.reply(
                request["id"].as_u64().unwrap(),
                Ok(json!({"exitCode":null})),
            );
            receiver.recv_timeout(T5).unwrap().unwrap();
        }
        let (mut returning, _returning_link, returning_gen, left) = connect_with(
            &sh,
            terminals.iter().copied().map(info).collect(),
            crate::link::LinkLimits {
                max_pending: 1,
                ..Default::default()
            },
        );
        assert_eq!(
            left, 0,
            "unknown identity does not start an attachment retry/reconnect loop"
        );
        assert!(sh.observe_identity(returning_gen, key));
        assert!(
            sh.kick.load(Ordering::SeqCst),
            "proof-time backpressure did not wake bounded retries"
        );
        let request = returning.read_json();
        assert_eq!(request["t"], "term.attach");
        returning.reply(
            request["id"].as_u64().unwrap(),
            Ok(json!({"exitCode":null})),
        );
        let until = Instant::now() + T5;
        loop {
            let mut state = sh.lock();
            let link = state.link().unwrap().clone();
            if sh.reattach_locked(&mut state, returning_gen, &link) == 0 {
                break;
            }
            drop(state);
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(returning.read_json()["t"], "term.attach");
    }

    #[test]
    fn identity_bound_alias_lifecycle_limitation_is_typed_and_has_no_transport_effects() {
        use std::sync::atomic::AtomicUsize;
        struct NoLifecycle(Arc<AtomicUsize>);
        impl crate::TransportFactory for NoLifecycle {
            fn for_host(&self, _: &HostConfig) -> Box<dyn crate::Transport> {
                panic!("alias must not probe/stage/select/stop via SSH")
            }
            fn direct(&self, _: &HostConfig) -> Option<Box<dyn crate::Dialer>> {
                self.0.fetch_add(1, Ordering::SeqCst);
                struct NotUpgradable;
                impl crate::Dialer for NotUpgradable {
                    fn dial(&self, _: &CancelToken) -> Result<crate::Dialed, crate::DialError> {
                        panic!("no extra supervisor")
                    }
                    fn describe(&self) -> String {
                        "independent configured control".into()
                    }
                    fn select_build(&self, _: &str) -> Option<Result<(), String>> {
                        panic!("alias must not select")
                    }
                    fn stop_incompatible(&self, _: &CancelToken) -> Option<Result<(), HostError>> {
                        panic!("alias must not stop")
                    }
                }
                Some(Box::new(NotUpgradable))
            }
        }
        impl crate::BinarySource for NoLifecycle {
            fn fetch(&self, _: &crate::Wanted, _: &CancelToken) -> Result<crate::Fetched, String> {
                panic!("alias must not fetch or stage a Daemon");
            }
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let sh = shared_with(|config| {
            config.transports = Arc::new(NoLifecycle(calls.clone()));
            config.binaries = Arc::new(NoLifecycle(calls.clone()));
        });
        let (_peer, _link, gen) = connect(&sh, vec![]);
        let owner = Arc::new(handle(&sh));
        let key = xshell_protocol::ring::DeviceKeys::generate()
            .unwrap()
            .sign_key();
        assert!(sh.observe_identity(gen, key));
        {
            let mut state = sh.lock();
            state.status.daemon_version = Some("1.4.0".into());
            state.status.update_unavailable = Some(crate::status::UpdateUnavailable::DesktopOwned);
            sh.publish(&mut state);
        }
        let access = HostHandle::for_identity(owner.clone(), key);
        let status = access.status();
        assert_eq!(
            status.route_update_unavailable,
            Some(crate::status::RouteUpdateUnavailable::IdentityBoundAlias)
        );
        assert_eq!(
            serde_json::to_value(status.route_update_unavailable).unwrap(),
            json!("identity-bound-alias")
        );
        assert_eq!(
            status.update_unavailable,
            owner.status().update_unavailable,
            "ownership diagnosis is independent"
        );
        assert_eq!(status.update_action, None);
        for reason in [
            crate::status::UpdateUnavailable::DesktopOwned,
            crate::status::UpdateUnavailable::WindowsOwner,
        ] {
            let mut state = sh.lock();
            state.status.update_unavailable = Some(reason);
            sh.publish(&mut state);
            drop(state);
            assert_eq!(access.status().update_unavailable, Some(reason));
            assert_eq!(
                access.status().route_update_unavailable,
                Some(crate::status::RouteUpdateUnavailable::IdentityBoundAlias)
            );
        }
        assert_eq!(owner.status().route_update_unavailable, None);
        assert!(owner.status().update_action.is_some());
        for mode in [false, true] {
            let (waiter, receiver) = slot();
            if mode {
                access.restart_for_mode(waiter);
            } else {
                access.upgrade(waiter);
            }
            assert_eq!(
                receiver.recv_timeout(T5).unwrap().unwrap_err().code,
                HostErrorCode::Invalid
            );
        }
        for method in ["daemon.upgrade", "daemon.upgrade-selected", "ring.join"] {
            let (waiter, receiver) = slot();
            access.call(method.into(), json!({}), waiter);
            assert_eq!(
                receiver.recv_timeout(T5).unwrap().unwrap_err().code,
                HostErrorCode::Invalid
            );
        }
        let (waiter, receiver) = slot();
        access.ring_join(vec![], None, gen, waiter);
        assert_eq!(
            receiver.recv_timeout(T5).unwrap().unwrap_err().code,
            HostErrorCode::Invalid
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        {
            let mut state = sh.lock();
            state.status.update_unavailable = None;
            sh.publish(&mut state);
        }
        let (waiter, receiver) = slot();
        owner.upgrade(waiter);
        assert_eq!(
            receiver.recv_timeout(T5).unwrap().unwrap_err().code,
            HostErrorCode::Incompatible
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "independent configured lifecycle policy was globally disabled"
        );
    }

    #[test]
    fn completion_attention_input_captures_token_and_gates_on_exact_link() {
        let sh = shared();
        let t = Uuid::new_v4();
        let f = Uuid::new_v4();
        let mut p = connect_capable(
            &sh,
            vec![info(t)],
            &[xshell_protocol::cap::TERM_COMPLETION_ATTENTION],
        );
        let h = handle(&sh);
        let original = sh.ep.lock().unwrap().input_target;
        // A newer cached completion never replaces the caller's observation.
        sh.lock().terminals.as_mut().unwrap()[0].completion_attention =
            Some(xshell_protocol::msg::CompletionAttention {
                completion_id: Uuid::new_v4(),
                input_handled: false,
            });
        h.term_input(t, "ö".into(), Some(f), Some(original))
            .unwrap();
        let raw = p.expect("term.input");
        assert_eq!(raw["handledCompletionId"], f.to_string());
        assert_eq!(raw["data"], "ö");
        let mut old = connect_capable(&sh, vec![info(t)], &[]);
        assert!(h
            .term_input(t, "old link".into(), Some(f), Some(original))
            .is_err());
        let current = sh.ep.lock().unwrap().input_target;
        assert!(h
            .term_input(
                t,
                "old config".into(),
                Some(f),
                Some(InputTarget {
                    config_generation: current.config_generation + 1,
                    ..current
                })
            )
            .is_err());
        h.term_input(t, "x".into(), Some(f), None).unwrap();
        assert!(old
            .expect("term.input")
            .get("handledCompletionId")
            .is_none());
        sh.set_link(&mut sh.lock(), None);
        assert!(h
            .term_input(t, "not replayed".into(), Some(f), None)
            .is_err());
        let mut back = connect_capable(
            &sh,
            vec![info(t)],
            &[xshell_protocol::cap::TERM_COMPLETION_ATTENTION],
        );
        h.term_input(t, "next action".into(), Some(f), None)
            .unwrap();
        assert_eq!(back.expect("term.input")["data"], "next action");
    }

    /// An observer that records owner updates and answers each Prepare with `current`.
    #[derive(Default)]
    struct OwnerRec(Mutex<Vec<String>>);
    impl crate::Observer for OwnerRec {
        fn status(&self, _: &HostStatus) {}
        fn terminals(&self, _: &str, _: &[TerminalInfo]) {}
        fn owner_update(&self, push: crate::link::OwnerPush, answer: crate::manager::OwnerAnswer) {
            self.0.lock().unwrap().push(format!("{push:?}"));
            if let crate::link::OwnerPush::Prepare { op, .. } = push {
                answer(crate::manager::OwnerReply::Result {
                    op,
                    outcome: xshell_protocol::msg::OwnerOutcome::Current {
                        version: "1.5.0".into(),
                    },
                });
            }
        }
    }

    /// A local link established (reader running) but not yet adopted, the Daemon's hello and
    /// first list already read.
    fn local_unadopted(sh: &Arc<Shared>) -> (Peer, Arc<Link>, u64) {
        sh.local_host.store(true, Ordering::SeqCst);
        let (io, mut peer) = pair();
        let mut b = msg_frame(&ServerMsg::Hello(Hello {
            protocol: ProtocolRange { min: 1, max: 1 },
            version: "1.5.0".into(),
            capabilities: vec![],
            build: None,
            desktop: None,
        }));
        b.extend(terminals_frame(vec![]));
        peer.write(&b);
        let gen = sh.begin_link(None);
        let (link, _, _) = Link::establish_with(
            io,
            ProtocolRange { min: 1, max: 1 },
            "1.5.0",
            None,
            sh.events(gen),
            Duration::from_secs(5),
            crate::link::LinkLimits::default(),
        )
        .unwrap();
        assert!(sh.wait_first_list(gen, Duration::from_secs(5)));
        peer.expect("hello");
        (peer, link, gen)
    }

    fn wait_pending(sh: &Arc<Shared>, n: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while sh.lock().owner_pending.len() != n {
            assert!(std::time::Instant::now() < deadline, "owner push not held");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Slice 5 (Sol): the Daemon marks the owner at the hello and may push a preparation
    /// before the supervisor adopted the link. It is held, then delivered exactly once on
    /// adoption, and its answer goes back to the Daemon.
    #[test]
    fn an_owner_push_before_adoption_is_delivered_once_after_it() {
        let rec = Arc::new(OwnerRec::default());
        let obs = rec.clone();
        let sh = shared_with(move |mc| mc.observer = obs);
        let (mut peer, link, gen) = local_unadopted(&sh);
        let op = Uuid::new_v4();
        peer.write(&msg_frame(&ServerMsg::DesktopUpdate {
            op,
            channel: "dev".into(),
            staged: None,
        }));
        wait_pending(&sh, 1);
        assert!(
            rec.0.lock().unwrap().is_empty(),
            "not delivered before adoption"
        );
        sh.adopt(gen, &link, |st| st.status.set_kind(StatusKind::Connected))
            .expect("adopted");
        assert_eq!(rec.0.lock().unwrap().len(), 1, "delivered once on adoption");
        let r = peer.expect("desktop.update-result");
        assert_eq!(r["op"], op.to_string());
        assert!(sh.lock().owner_pending.is_empty());
        // A later push on the adopted link goes straight through, still once each.
        peer.write(&msg_frame(&ServerMsg::DesktopUpdateCommit { op }));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while rec.0.lock().unwrap().len() < 2 {
            assert!(std::time::Instant::now() < deadline, "commit not delivered");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(rec.0.lock().unwrap().len(), 2);
    }

    /// Records the Ring operations handed to the observer (slice 6).
    #[derive(Default)]
    struct RingRec(Mutex<Vec<Uuid>>);
    impl crate::Observer for RingRec {
        fn status(&self, _: &HostStatus) {}
        fn terminals(&self, _: &str, _: &[TerminalInfo]) {}
        fn ring_admin(&self, call: crate::manager::RingAdminCall) {
            self.0.lock().unwrap().push(call.op);
        }
    }

    fn ring_request(op: Uuid, nonce: &str) -> ServerMsg {
        ServerMsg::DesktopRingAdmin {
            op,
            request: xshell_protocol::ring_admin::RingAdminRequest::Status,
            auth: xshell_protocol::ring_admin::RingAdminAuth {
                ring: "r".into(),
                nonce: nonce.into(),
                expires_at_ms: 1,
                key: "k".into(),
                sig: "s".into(),
            },
        }
    }

    fn nonce_of(peer: &mut Peer, op: Uuid) -> String {
        let r = peer.expect("desktop.ring-admin-result");
        assert_eq!(r["op"], op.to_string());
        assert_eq!(r["outcome"]["kind"], "nonce");
        r["outcome"]["nonce"].as_str().unwrap().to_string()
    }

    fn wait_ring(rec: &RingRec, n: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while rec.0.lock().unwrap().len() < n {
            assert!(
                std::time::Instant::now() < deadline,
                "ring request not delivered"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Slice 6 (R1): a Ring request reaches the observer only with the nonce this link
    /// issued for its op, once; held before adoption; never from another Host's link.
    #[test]
    fn ring_admin_heard_only_on_local_host_link_with_its_nonce_once() {
        let rec = Arc::new(RingRec::default());
        let obs = rec.clone();
        let sh = shared_with(move |mc| mc.observer = obs);
        let (mut peer, link, gen) = local_unadopted(&sh);
        // Before adoption: held, then answered.
        let op = Uuid::new_v4();
        peer.write(&msg_frame(&ServerMsg::DesktopRingAdminNonce { op }));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while sh.lock().ring_pending.len() != 1 {
            assert!(std::time::Instant::now() < deadline, "not held");
            std::thread::sleep(Duration::from_millis(5));
        }
        sh.adopt(gen, &link, |st| st.status.set_kind(StatusKind::Connected))
            .expect("adopted");
        let nonce = nonce_of(&mut peer, op);
        assert_eq!(nonce.len(), 64);
        // A request without a nonce, with another op's nonce, or a wrong one: ignored.
        peer.write(&msg_frame(&ring_request(Uuid::new_v4(), &nonce)));
        let op2 = Uuid::new_v4();
        peer.write(&msg_frame(&ServerMsg::DesktopRingAdminNonce { op: op2 }));
        let nonce2 = nonce_of(&mut peer, op2);
        assert_ne!(nonce, nonce2);
        peer.write(&msg_frame(&ring_request(op2, "guess")));
        // The right one, then the same again (used up), then op2 with its nonce (used up by
        // the wrong guess).
        peer.write(&msg_frame(&ring_request(op, &nonce)));
        peer.write(&msg_frame(&ring_request(op, &nonce)));
        peer.write(&msg_frame(&ring_request(op2, &nonce2)));
        // A fresh op delivered after all of them proves they were read.
        let op3 = Uuid::new_v4();
        peer.write(&msg_frame(&ServerMsg::DesktopRingAdminNonce { op: op3 }));
        let nonce3 = nonce_of(&mut peer, op3);
        peer.write(&msg_frame(&ring_request(op3, &nonce3)));
        wait_ring(&rec, 2);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(*rec.0.lock().unwrap(), vec![op, op3]);
        // Another Host's link (not this machine's own Daemon): no nonce, nothing delivered.
        sh.local_host.store(false, Ordering::SeqCst);
        let op4 = Uuid::new_v4();
        peer.write(&msg_frame(&ServerMsg::DesktopRingAdminNonce { op: op4 }));
        peer.write(&msg_frame(&ring_request(op4, "x")));
        std::thread::sleep(Duration::from_millis(200));
        assert!(sh.lock().ring_nonces.is_empty());
        assert_eq!(rec.0.lock().unwrap().len(), 2);
    }

    /// A push held for a generation that is superseded before adoption is dropped: neither
    /// the old generation's late adoption nor the next link delivers it.
    #[test]
    fn a_held_owner_push_of_a_superseded_generation_is_dropped() {
        let rec = Arc::new(OwnerRec::default());
        let obs = rec.clone();
        let sh = shared_with(move |mc| mc.observer = obs);
        let (mut peer, old, gen) = local_unadopted(&sh);
        peer.write(&msg_frame(&ServerMsg::DesktopUpdate {
            op: Uuid::new_v4(),
            channel: "stable".into(),
            staged: None,
        }));
        wait_pending(&sh, 1);
        let (_peer2, new, gen2) = local_unadopted(&sh);
        assert!(
            sh.lock().owner_pending.is_empty(),
            "dropped with its generation"
        );
        assert!(
            sh.adopt(gen, &old, |_| {}).is_none(),
            "the old generation is not adopted"
        );
        sh.adopt(gen2, &new, |st| st.status.set_kind(StatusKind::Connected))
            .expect("adopted");
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            rec.0.lock().unwrap().is_empty(),
            "{:?}",
            rec.0.lock().unwrap()
        );
    }

    #[test]
    fn open_url_from_the_current_link_reaches_the_observer() {
        let rec = crate::manager::tests::Recorder::new();
        let obs = rec.clone();
        let sh = shared_with(move |mc| mc.observer = obs);
        let t = Uuid::new_v4();
        let mut p = connect_capable(&sh, vec![info(t)], &[xshell_protocol::cap::TERM_OPEN_URL]);
        p.write(&msg_frame(&ServerMsg::TermOpenUrl {
            terminal: t,
            url: "https://example.com/x".into(),
        }));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while rec.urls.lock().unwrap().is_empty() {
            assert!(std::time::Instant::now() < deadline, "no open_url");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            *rec.urls.lock().unwrap(),
            vec![(sh.id.clone(), t, "https://example.com/x".to_string())]
        );
    }

    #[test]
    fn attended_is_a_notice_gated_on_the_capability_of_the_current_link() {
        let sh = shared();
        let (t, who) = (Uuid::new_v4(), Uuid::new_v4());
        // A Daemon from before the capability: nothing is sent.
        let mut old = connect_capable(&sh, vec![info(t)], &[]);
        let h = handle(&sh);
        let refused = h.term_attended(who, vec![t], 90_000).unwrap_err();
        assert_eq!(refused.code, HostErrorCode::Invalid);
        h.term_resize(t, 80, 24).unwrap();
        assert_eq!(old.expect("term.resize")["terminal"], t.to_string());
        // A capable one: a notice with the whole set, the time and the attendant.
        let mut p = connect_capable(&sh, vec![info(t)], &[xshell_protocol::cap::TERM_ATTENDED]);
        h.term_attended(who, vec![t], 90_000).unwrap();
        let raw = p.expect("term.attended");
        assert!(raw.get("id").is_none());
        assert_eq!(raw["terminals"], json!([t]));
        assert_eq!(raw["ttlMs"], 90_000);
        assert_eq!(raw["attendant"], who.to_string());
        h.term_attended(who, vec![], 0).unwrap();
        assert_eq!(p.expect("term.attended")["terminals"], json!([]));
        // No link: an error, and nothing replayed on the next one.
        sh.set_link(&mut sh.lock(), None);
        assert!(h.term_attended(who, vec![t], 90_000).is_err());
        // One id for the life of the process.
        assert_eq!(attendant(), attendant());
        assert!(!attendant().is_nil());
    }

    #[test]
    fn completion_attention_input_refuses_predecessor_during_successor_adoption() {
        let sh = shared();
        let t = Uuid::new_v4();
        let (_old_peer, _old_link, _) = connect(&sh, vec![info(t)]);
        let h = handle(&sh);
        let predecessor = sh.ep.lock().unwrap().input_target;
        let gen = sh.begin_link(None);
        let (io, mut successor) = pair();
        let mut greeting = hello_frame(1, 1, "1.5.0");
        greeting.extend(terminals_frame(vec![info(t)]));
        successor.write(&greeting);
        let (link, _, _) = Link::establish(
            io,
            ProtocolRange { min: 1, max: 1 },
            "1.5.0",
            sh.events(gen),
            T5,
        )
        .unwrap();
        assert!(sh.wait_first_list(gen, T5));
        successor.expect("hello");
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let adopting = sh.clone();
        let adoption = std::thread::spawn(move || {
            adopting.adopt(gen, &link, |st| {
                // The successor endpoint is installed, State is held, and status has not yet
                // been published. Input intentionally uses the separate nonblocking endpoint.
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(T5).unwrap();
                st.status.set_kind(StatusKind::Connected);
            })
        });
        entered_rx.recv_timeout(T5).unwrap();
        assert!(sh.st.try_lock().is_err());
        assert_eq!(h.status().link_generation, predecessor.link_generation);
        let during = h.term_input(t, "obsolete action".into(), None, Some(predecessor));
        release_tx.send(()).unwrap();
        assert_eq!(adoption.join().unwrap(), Some(0));
        assert_eq!(during.unwrap_err().code, HostErrorCode::Offline);
        let current = InputTarget {
            config_generation: h.status().config_generation,
            link_generation: gen,
        };
        h.term_input(t, "current action".into(), None, Some(current))
            .unwrap();
        // No predecessor bytes may have reached the successor ahead of this action.
        let next = successor.read_json();
        assert_eq!(next["t"], "term.input");
        assert_eq!(next["data"], "current action");
    }

    #[test]
    fn update_reservation_stale_target_and_late_callback_guards() {
        let sh = shared();
        let _peer = connect(&sh, vec![]);
        let h = handle(&sh);
        {
            let mut st = sh.lock();
            st.status.daemon_version = Some("1.4.0".into());
            st.upgrading = true;
            st.upgrade_operation = Some(11);
        }
        let (w, rx) = res_slot();
        h.upgrade(w);
        assert_eq!(
            rx.recv_timeout(T5).unwrap().unwrap_err().code,
            crate::HostErrorCode::Busy
        );
        let old = HostError::offline("late failure");
        finish_upgrade(&sh, 10, Some(&old));
        assert_eq!(sh.lock().upgrade_operation, Some(11));
        accept_upgrade(&sh, 10, 0, true);
        assert!(sh.lock().upgrade_complete_deadline.is_none());
        finish_upgrade(&sh, 11, None);
        let (w, rx) = res_slot();
        h.upgrade_target(
            Some(UpdateTarget {
                config_generation: 0,
                link_generation: 0,
                daemon_version: Some("1.4.0".into()),
                daemon_build: None,
            }),
            w,
        );
        assert_eq!(
            rx.recv_timeout(T5).unwrap().unwrap_err().code,
            crate::HostErrorCode::Invalid
        );
        assert!(!sh.lock().upgrading);
    }

    #[test]
    fn completion_deadline_runs_without_a_supervisor_and_eligibility_is_rechecked() {
        let sh = shared();
        let _peer = connect(&sh, vec![]);
        let h = handle(&sh);
        for version in ["1.6.0", "dev", "1.5.0"] {
            sh.lock().status.daemon_version = Some(version.into());
            let (w, rx) = res_slot();
            h.upgrade(w);
            assert_eq!(
                rx.recv_timeout(T5).unwrap().unwrap_err().code,
                crate::HostErrorCode::Invalid
            );
            assert!(!sh.lock().upgrading);
        }
        {
            let mut st = sh.lock();
            st.status.daemon_version = Some("1.4.0".into());
            st.status.os = Some("windows".into());
        }
        let (w, rx) = res_slot();
        h.upgrade(w);
        assert!(rx
            .recv_timeout(T5)
            .unwrap()
            .unwrap_err()
            .message
            .contains("owning Desktop"));
        assert!(!sh.lock().upgrading);
        {
            let mut st = sh.lock();
            st.upgrade_operation = Some(3);
            st.upgrading = true;
            st.upgrade_complete_deadline = Some(Instant::now() + Duration::from_millis(10));
        }
        wait_upgrade_completion(&sh, 3, &CancelToken::new());
        let st = sh.lock();
        assert!(!st.upgrading);
        assert_eq!(
            st.status.error_hint,
            Some(crate::HostErrorHint::UpdateFailed)
        );
    }

    #[test]
    fn update_acknowledgement_is_not_completion() {
        let sh = shared();
        let (mut peer, link, _) = connect(&sh, vec![]);
        {
            let mut st = sh.lock();
            st.upgrading = true;
            st.upgrade_operation = Some(7);
        }
        let (w, rx) = res_slot();
        request_upgrade(
            &sh,
            &link,
            7,
            0,
            false,
            None,
            Machine::default(),
            Once::new(w),
        );
        let id = peer.expect("daemon.upgrade")["id"].as_u64().unwrap();
        peer.write(&res_frame(id, Ok(Value::Null)));
        rx.recv_timeout(T5).unwrap().unwrap();
        let st = sh.lock();
        assert!(st.upgrading && st.upgrade_expect);
        assert_eq!(st.status.phase, Some(Phase::Upgrading));
        assert!(st.upgrade_complete_deadline.unwrap() > Instant::now() + Duration::from_secs(119));
    }

    #[test]
    fn legacy_ownership_refusal_is_exact_and_preserves_the_remote_error() {
        for message in [
            xshell_protocol::DESKTOP_OWNED_UPGRADE_REFUSED.to_string(),
            format!(
                "{} (different error)",
                xshell_protocol::DESKTOP_OWNED_UPGRADE_REFUSED
            ),
            "cannot save the Terminal list".into(),
        ] {
            let sh = shared();
            let (mut peer, link, generation) = connect(&sh, vec![]);
            {
                let mut st = sh.lock();
                st.upgrading = true;
                st.upgrade_operation = Some(7);
            }
            let (waiter, reply) = res_slot();
            request_upgrade(
                &sh,
                &link,
                7,
                generation,
                false,
                None,
                Machine::default(),
                Once::new(waiter),
            );
            let id = peer.expect("daemon.upgrade")["id"].as_u64().unwrap();
            peer.write(&res_frame(id, Err(message.clone())));
            let error = reply.recv_timeout(T5).unwrap().unwrap_err();
            assert_eq!(error, HostError::remote(message.clone()));
            let st = sh.lock();
            assert_eq!(st.status.last_error.as_deref(), Some(message.as_str()));
            assert_eq!(
                st.status.error_hint,
                Some(crate::HostErrorHint::UpdateFailed)
            );
            assert_eq!(
                st.status.update_unavailable,
                (message == xshell_protocol::DESKTOP_OWNED_UPGRADE_REFUSED)
                    .then_some(crate::status::UpdateUnavailable::DesktopOwned)
            );
            assert!(!st.upgrading);
        }
    }

    #[test]
    fn sink_before_attach() {
        let sh = shared();
        let t = Uuid::new_v4();
        let (mut peer, _link, _) = connect(&sh, vec![info(t)]);
        let h = handle(&sh);
        let sink = Arc::new(VecSink::default());
        let (w, rx) = res_slot();
        h.term_attach(t, sink.clone(), w);
        let id = peer.expect("term.attach")["id"].as_u64().unwrap();
        // Reply, replay and live output in one write.
        let mut b = res_frame(id, Ok(json!({"exitCode": null})));
        b.extend(out_frame(t, b"\x1bcREPLAY"));
        b.extend(out_frame(t, b"LIVE"));
        peer.write(&b);
        assert_eq!(rx.recv_timeout(T5).unwrap(), Ok(None));
        assert_eq!(sink.wait_text("LIVE"), "\x1bcREPLAYLIVE");
    }

    #[test]
    fn attach_error_rolls_back() {
        let sh = shared();
        let t = Uuid::new_v4();
        let (mut peer, _link, _) = connect(&sh, vec![info(t)]);
        let h = handle(&sh);
        let (w, rx) = res_slot();
        h.term_attach(t, Arc::new(VecSink::default()), w);
        let id = peer.expect("term.attach")["id"].as_u64().unwrap();
        peer.reply(id, Err("unknown terminal".into()));
        assert_eq!(
            rx.recv_timeout(T5).unwrap().unwrap_err().code,
            HostErrorCode::Remote
        );
        assert!(sh.lock().atts.is_empty());
    }

    #[test]
    fn exit_watermark_counts_delivered_bytes() {
        let sh = shared();
        let t = Uuid::new_v4();
        let (mut peer, _link, _) = connect(&sh, vec![info(t)]);
        let h = handle(&sh);
        let sink = Arc::new(VecSink::default());
        let (w, rx) = res_slot();
        h.term_attach(t, sink.clone(), w);
        let id = peer.expect("term.attach")["id"].as_u64().unwrap();
        let mut b = res_frame(id, Ok(json!({"exitCode": null})));
        b.extend(out_frame(t, b"12345"));
        b.extend(out_frame(t, b"678"));
        b.extend(msg_frame(&ServerMsg::TermExit {
            terminal: t,
            code: 4,
        }));
        peer.write(&b);
        rx.recv_timeout(T5).unwrap().unwrap();
        let deadline = Instant::now() + T5;
        while sink.exits.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(sink.exits.lock().unwrap().as_slice(), &[(4, 8)]);
        // The attachment survives the exit: the Terminal is still listed.
        assert!(sh.lock().atts.contains_key(&t));
    }

    /// Review of Lesani/xshell#127: an emulator's own answer goes as `term.reply` to a Daemon
    /// that takes it (no size, no interaction), else as plain `term.input` as before; never
    /// preceded by a resize.
    #[test]
    fn reply_goes_as_term_reply_where_offered() {
        let sh = shared();
        let t = Uuid::new_v4();
        let mut p = connect_capable(&sh, vec![info(t)], &[xshell_protocol::cap::TERM_REPLY]);
        let h = handle(&sh);
        h.access_term_reply(h.direct_viewer(), t, "\u{1b}[1;1R".into(), None)
            .unwrap();
        let v = p.read_json();
        assert_eq!(v["t"], "term.reply");
        assert_eq!(v["data"], "\u{1b}[1;1R");
        assert!(v.get("id").is_none());
        let mut old = connect_capable(&sh, vec![info(t)], &[]);
        h.access_term_reply(h.direct_viewer(), t, "\u{1b}[1;1R".into(), None)
            .unwrap();
        let v = old.read_json();
        assert_eq!(v["t"], "term.input");
        assert!(v.get("handledCompletionId").is_none());
    }

    /// Lesani/xshell#128: from a Daemon with `term.size.desktop`, the sink learns the PTY size
    /// from the attach `res` and from every `term.size` after it, in wire order with the output.
    #[test]
    fn term_size_reaches_the_sink() {
        let sh = shared();
        let t = Uuid::new_v4();
        let mut peer = connect_capable(
            &sh,
            vec![info(t)],
            &[xshell_protocol::cap::TERM_SIZE_DESKTOP],
        );
        let h = handle(&sh);
        let sink = Arc::new(VecSink::default());
        let (w, rx) = res_slot();
        h.term_attach(t, sink.clone(), w);
        let id = peer.expect("term.attach")["id"].as_u64().unwrap();
        let mut b = res_frame(id, Ok(json!({"exitCode": null, "cols": 120, "rows": 40})));
        b.extend(out_frame(t, b"abc"));
        b.extend(msg_frame(&ServerMsg::TermSize {
            terminal: t,
            cols: 80,
            rows: 20,
        }));
        b.extend(msg_frame(&ServerMsg::TermSize {
            terminal: Uuid::new_v4(),
            cols: 1,
            rows: 1,
        }));
        b.extend(out_frame(t, b"done"));
        peer.write(&b);
        rx.recv_timeout(T5).unwrap().unwrap();
        sink.wait_text("done");
        assert_eq!(
            sink.sizes.lock().unwrap().as_slice(),
            &[(120, 40), (80, 20)]
        );
    }

    /// A Daemon without the capability: the size in its attach `res` is not taken as known
    /// (no notice would follow a change), so the sink hears nothing.
    #[test]
    fn no_term_size_from_a_daemon_without_the_capability() {
        let sh = shared();
        let t = Uuid::new_v4();
        let mut peer = connect_capable(&sh, vec![info(t)], &[]);
        let h = handle(&sh);
        let sink = Arc::new(VecSink::default());
        let (w, rx) = res_slot();
        h.term_attach(t, sink.clone(), w);
        let id = peer.expect("term.attach")["id"].as_u64().unwrap();
        let mut b = res_frame(id, Ok(json!({"exitCode": null, "cols": 120, "rows": 40})));
        b.extend(out_frame(t, b"done"));
        peer.write(&b);
        rx.recv_timeout(T5).unwrap().unwrap();
        sink.wait_text("done");
        assert!(sink.sizes.lock().unwrap().is_empty());
    }

    #[test]
    fn old_link_events_are_fenced() {
        let sh = shared();
        let t = Uuid::new_v4();
        let (mut p1, _l1, _) = connect(&sh, vec![info(t)]);
        let h = handle(&sh);
        let sink = Arc::new(VecSink::default());
        let (w, rx) = res_slot();
        h.term_attach(t, sink.clone(), w);
        let id = p1.expect("term.attach")["id"].as_u64().unwrap();
        p1.reply(id, Ok(json!({"exitCode": null})));
        rx.recv_timeout(T5).unwrap().unwrap();
        // A second link takes over (the first one never closed: a stalled ssh).
        let (mut p2, _l2, _) = connect(&sh, vec![info(t)]);
        let re = p2.expect("term.attach")["id"].as_u64().unwrap();
        let mut b = res_frame(re, Ok(json!({"exitCode": null})));
        b.extend(out_frame(t, b"NEW"));
        p2.write(&b);
        sink.wait_text("NEW");
        // Late output, exit and close from the old link reach nothing.
        let mut b = out_frame(t, b"OLD");
        b.extend(msg_frame(&ServerMsg::TermExit {
            terminal: t,
            code: 9,
        }));
        b.extend(terminals_frame(vec![]));
        p1.write(&b);
        drop(p1);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!sink.text().contains("OLD"));
        assert!(sink.exits.lock().unwrap().is_empty());
        let st = sh.lock();
        assert!(st.link.is_some() && !st.link_closed);
        assert!(st.atts.contains_key(&t));
        assert_eq!(st.terminals.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn explicit_attach_racing_reconnect_gets_one_replay() {
        let sh = shared();
        let t = Uuid::new_v4();
        let a = Arc::new(VecSink::default());
        // Attached on link 1.
        let (mut p1, _l1, _) = connect(&sh, vec![info(t)]);
        let h = handle(&sh);
        let (w, rx) = res_slot();
        h.term_attach(t, a.clone(), w);
        let id = p1.expect("term.attach")["id"].as_u64().unwrap();
        p1.reply(id, Ok(json!({"exitCode": null})));
        rx.recv_timeout(T5).unwrap().unwrap();
        // Reconnect: the supervisor re-attaches sink A; the frontend attaches sink B before
        // the re-attach's reply arrives.
        let (mut p2, _l2, _) = connect(&sh, vec![info(t)]);
        let r1 = p2.expect("term.attach")["id"].as_u64().unwrap();
        let b = Arc::new(VecSink::default());
        let (w, rx) = res_slot();
        h.term_attach(t, b.clone(), w);
        let r2 = p2.expect("term.attach")["id"].as_u64().unwrap();
        let mut bytes = res_frame(r1, Ok(json!({"exitCode": null})));
        bytes.extend(out_frame(t, b"\x1bcR1"));
        bytes.extend(res_frame(r2, Ok(json!({"exitCode": null}))));
        bytes.extend(out_frame(t, b"\x1bcR2"));
        bytes.extend(out_frame(t, b"live"));
        p2.write(&bytes);
        rx.recv_timeout(T5).unwrap().unwrap();
        assert_eq!(b.wait_text("live"), "\x1bcR2live");
        assert_eq!(a.text().matches("\x1bc").count(), 1, "{:?}", a.text());
        // And when the explicit attach comes first, the supervisor skips its re-attach.
        let c = Arc::new(VecSink::default());
        let gen = sh.begin_link(None);
        let (io, mut p3) = pair();
        let mut hb = hello_frame(1, 1, "1.5.0");
        hb.extend(terminals_frame(vec![info(t)]));
        p3.write(&hb);
        let (l3, _, _) = Link::establish(
            io,
            ProtocolRange { min: 1, max: 1 },
            "1.5.0",
            sh.events(gen),
            T5,
        )
        .unwrap();
        {
            let mut st = sh.lock();
            sh.set_link(&mut st, Some(l3.clone()));
        }
        let (w, _rx) = res_slot();
        h.term_attach(t, c.clone(), w);
        assert_eq!(sh.adopt(gen, &l3, |_| {}), Some(0));
        p3.expect("hello");
        p3.expect("term.attach");
        // No second attach was sent: the next message is our probe.
        h.term_input(t, "probe".into(), None, None).unwrap();
        assert_eq!(p3.read_json()["t"], "term.input");
    }

    #[test]
    fn dead_sink_detaches() {
        let sh = shared();
        let t = Uuid::new_v4();
        let (mut peer, _link, _) = connect(&sh, vec![info(t)]);
        let h = handle(&sh);
        let sink = Arc::new(VecSink::default());
        let (w, rx) = res_slot();
        h.term_attach(t, sink.clone(), w);
        let id = peer.expect("term.attach")["id"].as_u64().unwrap();
        peer.reply(id, Ok(json!({"exitCode": null})));
        rx.recv_timeout(T5).unwrap().unwrap();
        sink.gone.store(true, std::sync::atomic::Ordering::SeqCst);
        peer.write(&out_frame(t, b"x"));
        assert_eq!(peer.expect("term.detach")["terminal"], json!(t));
        assert!(sh.lock().atts.is_empty());
    }

    #[test]
    fn upload_commit_timeout_is_outcome_unknown() {
        let sh = shared_with(|mc| mc.long_call_timeout = Duration::from_millis(100));
        let (mut peer, _link, _) = connect_files(&sh);
        let h = handle(&sh);
        let (w, rx) = slot();
        h.call("upload_commit".into(), json!({"uploadId": "u"}), w);
        let id = peer.expect("call")["id"].as_u64().unwrap();
        let e = rx.recv_timeout(T5).unwrap().unwrap_err();
        assert_eq!(e.code, HostErrorCode::Indeterminate);
        assert!(e.message.starts_with(UPLOAD_OUTCOME_UNKNOWN), "{e:?}");
        // The commit's late answer reaches nobody; the link still serves calls.
        peer.reply(
            id,
            Ok(json!({"path": "/p", "size": 1, "version": "sha256:00"})),
        );
        let (w, rx) = slot();
        h.call("file_stat".into(), json!({"path": "/p"}), w);
        let id = peer.expect("call")["id"].as_u64().unwrap();
        peer.reply(id, Ok(json!({"size": 1})));
        assert_eq!(rx.recv_timeout(T5).unwrap(), Ok(json!({"size": 1})));
        // Another call's timeout stays a timeout.
        let sh = shared_with(|mc| mc.call_timeout = Duration::from_millis(100));
        let (mut peer, _link, _) = connect_files(&sh);
        let h = handle(&sh);
        let (w, rx) = slot();
        h.call("upload_chunk".into(), json!({}), w);
        peer.expect("call");
        let e = rx.recv_timeout(T5).unwrap().unwrap_err();
        assert_eq!(e.code, HostErrorCode::Timeout);
    }

    #[test]
    fn upload_commit_lost_connection_is_outcome_unknown() {
        // Never sent (no link): the ordinary error.
        let sh = shared();
        let h = handle(&sh);
        let (w, rx) = slot();
        h.call("upload_commit".into(), json!({"uploadId": "u"}), w);
        assert_eq!(
            rx.recv_timeout(T5).unwrap().unwrap_err().code,
            HostErrorCode::Offline
        );
        // Sent, the Daemon published, then the connection dropped before the answer.
        let sh = shared();
        let (mut peer, _link, _) = connect_files(&sh);
        let h = handle(&sh);
        let (w, rx) = slot();
        h.call("upload_commit".into(), json!({"uploadId": "u"}), w);
        peer.expect("call");
        drop(peer);
        let e = rx.recv_timeout(T5).unwrap().unwrap_err();
        assert_eq!(e.code, HostErrorCode::Indeterminate);
        assert!(e.message.starts_with(UPLOAD_OUTCOME_UNKNOWN), "{e:?}");
        // Other calls keep a plain offline.
        let sh = shared();
        let (mut peer, _link, _) = connect_files(&sh);
        let h = handle(&sh);
        let (w, rx) = slot();
        h.call("upload_chunk".into(), json!({}), w);
        peer.expect("call");
        drop(peer);
        let e = rx.recv_timeout(T5).unwrap().unwrap_err();
        assert_eq!(e.code, HostErrorCode::Offline);
        // The Daemon's own refusal is not ambiguous.
        let sh = shared();
        let (mut peer, _link, _) = connect_files(&sh);
        let h = handle(&sh);
        let (w, rx) = slot();
        h.call("upload_commit".into(), json!({"uploadId": "u"}), w);
        let id = peer.expect("call")["id"].as_u64().unwrap();
        peer.reply(id, Err("file exists: /p".into()));
        let e = rx.recv_timeout(T5).unwrap().unwrap_err();
        assert_eq!(
            (e.code, e.message.as_str()),
            (HostErrorCode::Remote, "file exists: /p")
        );
    }

    #[test]
    fn transfer_calls_to_a_daemon_without_the_capability_are_refused_unsent() {
        let sh = shared();
        let (mut peer, _link, _) = connect(&sh, vec![]);
        let h = handle(&sh);
        for m in FILE_TRANSFER_METHODS {
            let (w, rx) = slot();
            h.call(m.to_string(), json!({}), w);
            let e = rx.recv_timeout(T5).unwrap().unwrap_err();
            assert_eq!(e.code, HostErrorCode::Invalid, "{m}");
            assert!(e.message.contains("upgrade it first"), "{e:?}");
        }
        // Other calls still go out.
        let (w, rx) = slot();
        h.call("get_home_dir".into(), json!({}), w);
        let id = peer.expect("call")["id"].as_u64().unwrap();
        peer.reply(id, Ok(json!("/home/x")));
        assert_eq!(rx.recv_timeout(T5).unwrap(), Ok(json!("/home/x")));
    }

    #[test]
    fn calls_fail_fast_when_not_usable() {
        let sh = shared();
        let h = handle(&sh);
        let (w, rx) = slot();
        h.call("get_home_dir".into(), json!({}), w);
        assert_eq!(
            rx.recv_timeout(T5).unwrap().unwrap_err().code,
            HostErrorCode::Offline
        );
        assert_eq!(
            h.term_input(Uuid::nil(), "x".into(), None, None)
                .unwrap_err()
                .code,
            HostErrorCode::Offline
        );
        {
            let mut st = sh.lock();
            st.status.set_kind(StatusKind::Incompatible);
            sh.publish(&mut st);
        }
        assert_eq!(
            h.term_resize(Uuid::nil(), 1, 1).unwrap_err().code,
            HostErrorCode::Incompatible
        );
        assert!(h.term_detach(Uuid::nil()).is_ok());
    }

    #[test]
    fn open_installs_sink_and_returns_pid() {
        let sh = shared();
        let (mut peer, _link, _) = connect(&sh, vec![]);
        let h = handle(&sh);
        let t = Uuid::new_v4();
        let sink = Arc::new(VecSink::default());
        let (w, rx) = res_slot();
        h.term_open(
            OpenSpec {
                terminal: t,
                launch: LaunchSpec::default(),
                cols: 90,
                rows: 30,
                meta: Map::new(),
                first_message: None,
                adopt_existing: false,
            },
            sink.clone(),
            w,
        );
        let open = peer.expect("term.open");
        assert_eq!(open["spec"]["cols"], 90);
        let attach = peer.expect("term.attach");
        let mut b = terminals_frame(vec![info(t)]);
        b.extend(res_frame(
            open["id"].as_u64().unwrap(),
            Ok(json!({"pid": 77})),
        ));
        b.extend(res_frame(
            attach["id"].as_u64().unwrap(),
            Ok(json!({"exitCode": null})),
        ));
        b.extend(out_frame(t, b"hi"));
        peer.write(&b);
        assert_eq!(rx.recv_timeout(T5).unwrap().map(|r| r.pid), Ok(Some(77)));
        sink.wait_text("hi");
        assert_eq!(sh.sizes.lock().unwrap().get(&t), Some(&(90, 30)));
        // A failed open reports the open's error and removes the attachment.
        let t2 = Uuid::new_v4();
        let (w, rx) = res_slot();
        h.term_open(
            OpenSpec {
                terminal: t2,
                launch: LaunchSpec::default(),
                cols: 80,
                rows: 24,
                meta: Map::new(),
                first_message: None,
                adopt_existing: false,
            },
            Arc::new(VecSink::default()),
            w,
        );
        let open = peer.expect("term.open");
        let attach = peer.expect("term.attach");
        let mut b = res_frame(open["id"].as_u64().unwrap(), Err("no such cwd".into()));
        b.extend(res_frame(
            attach["id"].as_u64().unwrap(),
            Err("unknown terminal".into()),
        ));
        peer.write(&b);
        assert_eq!(
            rx.recv_timeout(T5).unwrap(),
            Err(HostError::remote("no such cwd"))
        );
        assert!(!sh.lock().atts.contains_key(&t2));
    }

    fn adopting_spec(t: Uuid) -> OpenSpec {
        OpenSpec {
            adopt_existing: true,
            ..open_spec(
                t,
                LaunchSpec {
                    agent: Some("claude".into()),
                    session_id: Some("s1".into()),
                    ..LaunchSpec::default()
                },
            )
        }
    }

    #[test]
    fn term_open_sends_adopt_only_with_capability() {
        // An older Daemon would answer a Terminal the caller did not ask for: never sent.
        let sh = shared();
        let mut peer = connect_capable(&sh, vec![], &["term"]);
        let h = handle(&sh);
        let (w, _rx) = res_slot();
        h.term_open(
            adopting_spec(Uuid::new_v4()),
            Arc::new(VecSink::default()),
            w,
        );
        let open = peer.expect("term.open");
        assert!(open["spec"].get("adoptExisting").is_none(), "{open}");

        let sh = shared();
        let mut peer = connect_capable(&sh, vec![], &["term", "term.open-existing"]);
        let h = handle(&sh);
        let (w, _rx) = res_slot();
        h.term_open(
            adopting_spec(Uuid::new_v4()),
            Arc::new(VecSink::default()),
            w,
        );
        let open = peer.expect("term.open");
        assert_eq!(open["spec"]["adoptExisting"], json!(true));
        // The caller's "no" stays no (local migration).
        let (w, _rx) = res_slot();
        h.term_open(
            open_spec(Uuid::new_v4(), LaunchSpec::default()),
            Arc::new(VecSink::default()),
            w,
        );
        let open = peer.expect("term.open");
        assert!(open["spec"].get("adoptExisting").is_none(), "{open}");
    }

    #[test]
    fn term_open_existed_returns_owner_and_drops_requested_sink() {
        let sh = shared();
        let owner = Uuid::new_v4();
        let mut peer = connect_capable(&sh, vec![info(owner)], &["term", "term.open-existing"]);
        let h = handle(&sh);
        let t = Uuid::new_v4();
        let (w, rx) = res_slot();
        h.term_open(adopting_spec(t), Arc::new(VecSink::default()), w);
        let open = peer.expect("term.open");
        let attach = peer.expect("term.attach");
        assert_eq!(attach["terminal"], json!(t));
        let mut b = res_frame(
            open["id"].as_u64().unwrap(),
            Ok(json!({"pid": 77, "terminal": owner, "existed": true})),
        );
        // The Daemon has no Terminal under the requested UUID.
        b.extend(res_frame(
            attach["id"].as_u64().unwrap(),
            Err(format!("unknown terminal {t}")),
        ));
        peer.write(&b);
        assert_eq!(
            rx.recv_timeout(T5).unwrap(),
            Ok(OpenReply {
                pid: Some(77),
                terminal: Some(owner),
                existed: true,
                save_uncertain: false
            })
        );
        assert!(!sh.lock().atts.contains_key(&t));
        assert!(!sh.sizes.lock().unwrap().contains_key(&t));
        // An older Daemon's `{pid}` reads as the requested Terminal started.
        let t2 = Uuid::new_v4();
        let (w, rx) = res_slot();
        h.term_open(
            open_spec(t2, LaunchSpec::default()),
            Arc::new(VecSink::default()),
            w,
        );
        let open = peer.expect("term.open");
        let attach = peer.expect("term.attach");
        let mut b = res_frame(open["id"].as_u64().unwrap(), Ok(json!({"pid": 5})));
        b.extend(res_frame(
            attach["id"].as_u64().unwrap(),
            Ok(json!({"exitCode": null})),
        ));
        peer.write(&b);
        assert_eq!(
            rx.recv_timeout(T5).unwrap(),
            Ok(OpenReply {
                pid: Some(5),
                terminal: None,
                existed: false,
                save_uncertain: false
            })
        );
        assert!(sh.lock().atts.contains_key(&t2));
    }

    /// A2: the attach could not even be queued (no request slot left). The open's answer
    /// still decides: an adoption wins, anything else reports the attach's failure.
    #[test]
    fn term_open_attach_enqueue_failure_waits_for_the_open() {
        let sh = shared();
        let owner = Uuid::new_v4();
        let limits = crate::link::LinkLimits {
            max_pending: 1,
            ..Default::default()
        };
        let (mut peer, _l, _, _) = connect_full(
            &sh,
            vec![info(owner)],
            limits,
            &["term", "term.open-existing"],
        );
        let h = handle(&sh);
        let t = Uuid::new_v4();
        let (w, rx) = res_slot();
        h.term_open(adopting_spec(t), Arc::new(VecSink::default()), w);
        let open = peer.expect("term.open");
        // Not answered before the open is.
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        peer.reply(
            open["id"].as_u64().unwrap(),
            Ok(json!({"pid": 9, "terminal": owner, "existed": true})),
        );
        assert_eq!(
            rx.recv_timeout(T5).unwrap(),
            Ok(OpenReply {
                pid: Some(9),
                terminal: Some(owner),
                existed: true,
                save_uncertain: false
            })
        );
        assert!(!sh.lock().atts.contains_key(&t));
        assert!(!sh.sizes.lock().unwrap().contains_key(&t));

        // A started Terminal whose attach was never sent: the attach's failure is answered.
        let t2 = Uuid::new_v4();
        let (w, rx) = res_slot();
        h.term_open(adopting_spec(t2), Arc::new(VecSink::default()), w);
        let open = peer.expect("term.open");
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        peer.reply(
            open["id"].as_u64().unwrap(),
            Ok(json!({"pid": 10, "terminal": t2, "existed": false})),
        );
        let err = rx.recv_timeout(T5).unwrap().unwrap_err();
        assert_eq!(err.code, HostErrorCode::Busy, "{err:?}");
    }

    /// Attach `sink` and complete it with a reply (no output).
    fn attached(h: &HostHandle, peer: &mut Peer, t: Uuid, sink: Arc<VecSink>) {
        let (w, rx) = res_slot();
        h.term_attach(t, sink, w);
        let id = peer.expect("term.attach")["id"].as_u64().unwrap();
        peer.reply(id, Ok(json!({"exitCode": null})));
        rx.recv_timeout(T5).unwrap().unwrap();
    }

    #[test]
    fn retiring_the_old_sink_keeps_the_pending_replacement() {
        let sh = shared();
        let t = Uuid::new_v4();
        let (mut peer, _link, _) = connect(&sh, vec![info(t)]);
        let h = handle(&sh);
        let a = Arc::new(VecSink::default());
        attached(&h, &mut peer, t, a.clone());
        // Remount: B's attach is pending while A's receiver goes away.
        let b = Arc::new(VecSink::default());
        let (w, rx) = res_slot();
        h.term_attach(t, b.clone(), w);
        let id = peer.expect("term.attach")["id"].as_u64().unwrap();
        a.gone.store(true, std::sync::atomic::Ordering::SeqCst);
        let mut bytes = out_frame(t, b"for A");
        bytes.extend(res_frame(id, Ok(json!({"exitCode": null}))));
        bytes.extend(out_frame(t, b"\x1bcREPLAY"));
        peer.write(&bytes);
        rx.recv_timeout(T5).unwrap().unwrap();
        assert_eq!(b.wait_text("REPLAY"), "\x1bcREPLAY");
        assert!(sh.lock().atts.contains_key(&t));
        // No detach went out: the next message is our probe.
        h.term_input(t, "probe".into(), None, None).unwrap();
        assert_eq!(peer.read_json()["t"], "term.input");
    }

    #[test]
    fn stale_attach_completion_is_fenced() {
        let sh = shared();
        let t = Uuid::new_v4();
        let (mut p1, _l1, _) = connect(&sh, vec![info(t)]);
        let h = handle(&sh);
        let (w, _rx) = res_slot();
        h.term_attach(t, Arc::new(VecSink::default()), w);
        let old = p1.expect("term.attach")["id"].as_u64().unwrap();
        // A new link takes over and re-attaches; then the old link's reply arrives late.
        let (mut p2, _l2, _) = connect(&sh, vec![info(t)]);
        p2.expect("term.attach");
        let inflight = sh.lock().atts[&t].inflight.clone();
        assert_eq!(inflight.len(), 1);
        p1.reply(old, Ok(json!({"exitCode": null})));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(sh.lock().atts[&t].inflight, inflight);
        // So a list without the Terminal cannot prune it while its re-attach is in flight.
        p2.write(&terminals_frame(vec![]));
        std::thread::sleep(Duration::from_millis(100));
        assert!(sh.lock().atts.contains_key(&t));
    }

    #[test]
    fn attach_timeout_reconnects_and_restores() {
        let sh = shared_with(|c| c.term_timeout = Duration::from_millis(150));
        let t = Uuid::new_v4();
        let (mut p1, _l1, _) = connect(&sh, vec![info(t)]);
        let h = handle(&sh);
        attached(&h, &mut p1, t, Arc::new(VecSink::default()));
        let b = Arc::new(VecSink::default());
        let (w, rx) = res_slot();
        h.term_attach(t, b.clone(), w);
        p1.expect("term.attach"); // never answered
        let e = rx.recv_timeout(T5).unwrap().unwrap_err();
        assert_eq!(e.code, HostErrorCode::Timeout);
        {
            let st = sh.lock();
            assert!(
                st.link_closed && st.link().is_none(),
                "the link is given up"
            );
            assert!(st.atts[&t].pending.is_some(), "the replacement is kept");
        }
        // The reconnect re-attaches into the replacement.
        let (mut p2, _l2, _) = connect(&sh, vec![info(t)]);
        let id = p2.expect("term.attach")["id"].as_u64().unwrap();
        let mut bytes = res_frame(id, Ok(json!({"exitCode": null})));
        bytes.extend(out_frame(t, b"\x1bcBACK"));
        p2.write(&bytes);
        assert_eq!(b.wait_text("BACK"), "\x1bcBACK");
    }

    #[test]
    fn adoption_retries_attachments_refused_by_a_full_queue() {
        let sh = shared();
        let ts: Vec<Uuid> = (0..3).map(|_| Uuid::new_v4()).collect();
        let list: Vec<TerminalInfo> = ts.iter().map(|t| info(*t)).collect();
        let (mut p1, _l1, _) = connect(&sh, list.clone());
        let h = handle(&sh);
        for t in &ts {
            attached(&h, &mut p1, *t, Arc::new(VecSink::default()));
        }
        // The new link takes one request at a time.
        let limits = crate::link::LinkLimits {
            max_pending: 1,
            ..Default::default()
        };
        let (mut p2, l2, gen, left) = connect_with(&sh, list, limits);
        assert_eq!(left, 2);
        let sent_on = |sh: &Shared| {
            sh.lock()
                .atts
                .values()
                .filter(|a| a.attached_gen == gen)
                .count()
        };
        assert_eq!(sent_on(&sh), 1, "only enqueued attaches count as attached");
        for expect_left in [1, 0] {
            let id = p2.expect("term.attach")["id"].as_u64().unwrap();
            // Still full until the reply frees the slot.
            assert_eq!(
                sh.reattach_locked(&mut sh.lock(), gen, &l2),
                expect_left + 1
            );
            p2.reply(id, Ok(json!({"exitCode": null})));
            let deadline = Instant::now() + T5;
            loop {
                let n = sh.reattach_locked(&mut sh.lock(), gen, &l2);
                if n == expect_left {
                    break;
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        p2.expect("term.attach");
        assert_eq!(sent_on(&sh), 3);
    }

    /// Sends `term.close` and checks it is the next message on the wire, so nothing was
    /// queued before it.
    fn assert_nothing_sent(h: &HostHandle, peer: &mut Peer, t: Uuid) {
        let (w, _rx) = res_slot();
        h.term_close(t, w);
        let next = peer.read_json();
        assert_eq!(next["t"], "term.close", "{next}");
    }

    fn open_spec(t: Uuid, launch: LaunchSpec) -> OpenSpec {
        OpenSpec {
            terminal: t,
            launch,
            cols: 80,
            rows: 24,
            meta: Map::new(),
            first_message: None,
            adopt_existing: false,
        }
    }

    fn prefixed_shared() -> Arc<Shared> {
        let sh = shared();
        if let HostRoute::Configured(cfg) = &mut sh.lock().cfg.route {
            cfg.launch_prefixes
                .insert("claude".into(), "wrap --x".into());
        }
        sh
    }

    #[test]
    fn open_sends_configured_prefix() {
        let sh = prefixed_shared();
        let mut peer = connect_capable(&sh, vec![], &["term", "launch.prefix"]);
        let h = handle(&sh);
        let (w, _rx) = res_slot();
        // A prefix in the request is replaced by the Host's.
        let launch = LaunchSpec {
            launch_prefix: Some(vec!["evil".into()]),
            ..LaunchSpec::default()
        };
        h.term_open(
            open_spec(Uuid::new_v4(), launch),
            Arc::new(VecSink::default()),
            w,
        );
        let open = peer.expect("term.open");
        assert_eq!(open["spec"]["launchPrefix"], json!(["wrap", "--x"]));

        // Agents without a prefix, and raw shells, are sent without one.
        for launch in [
            LaunchSpec {
                agent: Some("codex".into()),
                launch_prefix: Some(vec!["evil".into()]),
                ..LaunchSpec::default()
            },
            LaunchSpec {
                shell_mode: Some("raw".into()),
                ..LaunchSpec::default()
            },
        ] {
            let (w, _rx) = res_slot();
            h.term_open(
                open_spec(Uuid::new_v4(), launch),
                Arc::new(VecSink::default()),
                w,
            );
            let open = peer.expect("term.open");
            assert!(open["spec"].get("launchPrefix").is_none(), "{open}");
        }
    }

    #[test]
    fn open_with_prefix_refused_without_capability() {
        let sh = prefixed_shared();
        let (mut peer, _link, _) = connect(&sh, vec![]);
        let h = handle(&sh);
        let t = Uuid::new_v4();
        let (w, rx) = res_slot();
        h.term_open(
            open_spec(t, LaunchSpec::default()),
            Arc::new(VecSink::default()),
            w,
        );
        let e = rx.recv_timeout(T5).unwrap().unwrap_err();
        assert_eq!(e.code, HostErrorCode::Invalid);
        assert_nothing_sent(&h, &mut peer, t);

        // Without a prefix to run, the same Daemon opens the Terminal as before.
        let (w, _rx) = res_slot();
        let launch = LaunchSpec {
            agent: Some("codex".into()),
            ..LaunchSpec::default()
        };
        h.term_open(open_spec(t, launch), Arc::new(VecSink::default()), w);
        peer.expect("term.open");
    }

    #[test]
    fn custom_title_update_gate_tracks_current_link_and_classifies_reply() {
        let sh = shared();
        let t = Uuid::new_v4();
        let h = handle(&sh);
        let patch = || {
            Some(
                json!({"customTitle": "Review"})
                    .as_object()
                    .unwrap()
                    .clone(),
            )
        };
        let mut peer = connect_capable(&sh, vec![info(t)], &["term"]);
        for value in [
            patch(),
            Some(json!({"customTitle": null}).as_object().unwrap().clone()),
        ] {
            let (w, rx) = res_slot();
            h.term_update(t, None, value, w);
            assert_eq!(
                rx.recv_timeout(T5).unwrap().unwrap_err().code,
                HostErrorCode::Invalid
            );
            assert_nothing_sent(&h, &mut peer, t);
        }
        // Ordinary title updates remain ungated on the same old Daemon.
        let (w, _rx) = res_slot();
        h.term_update(
            t,
            None,
            Some(json!({"title": "automatic"}).as_object().unwrap().clone()),
            w,
        );
        assert_eq!(peer.expect("term.update")["meta"]["title"], "automatic");

        let mut peer = connect_capable(
            &sh,
            vec![info(t)],
            &[xshell_protocol::cap::TERM_CUSTOM_TITLE],
        );
        let (w, rx) = res_slot();
        h.term_update(t, None, patch(), w);
        let sent = peer.expect("term.update");
        assert_eq!(sent["meta"]["customTitle"], "Review");
        peer.reply(
            sent["id"].as_u64().unwrap(),
            Err(format!(
                "{} sync failure",
                xshell_protocol::CUSTOM_TITLE_NOT_DURABLE
            )),
        );
        assert_eq!(
            rx.recv_timeout(T5).unwrap().unwrap_err().code,
            HostErrorCode::Indeterminate
        );

        // The old capability must not survive reconnect, even for a clear.
        let mut peer = connect_capable(&sh, vec![info(t)], &["term"]);
        let (w, rx) = res_slot();
        h.term_update(t, None, patch(), w);
        assert_eq!(
            rx.recv_timeout(T5).unwrap().unwrap_err().code,
            HostErrorCode::Invalid
        );
        assert_nothing_sent(&h, &mut peer, t);
    }

    #[test]
    fn relaunch_sent_with_capability() {
        let sh = shared();
        let t = Uuid::new_v4();
        let mut peer = connect_capable(&sh, vec![info(t)], &["term", "term.relaunch"]);
        let h = handle(&sh);
        let (w, rx) = res_slot();
        h.term_relaunch(t, Some(true), None, w);
        let m = peer.expect("term.relaunch");
        assert_eq!(m["terminal"], json!(t));
        assert_eq!(m["skipPermissions"], json!(true));
        assert!(m.get("startupParameters").is_none(), "{m}");
        peer.reply(
            m["id"].as_u64().unwrap(),
            Ok(json!({"pid": 7, "relaunched": true})),
        );
        assert_eq!(rx.recv_timeout(T5).unwrap(), Ok(Some(7)));
    }

    #[test]
    fn relaunch_sends_startup_parameters() {
        let sh = shared();
        let t = Uuid::new_v4();
        let mut peer = connect_capable(&sh, vec![info(t)], &["term", "term.relaunch"]);
        let h = handle(&sh);
        let (w, rx) = res_slot();
        h.term_relaunch(t, None, Some(vec!["--model opus".into()]), w);
        let m = peer.expect("term.relaunch");
        assert!(m.get("skipPermissions").is_none(), "{m}");
        assert_eq!(m["startupParameters"], json!(["--model opus"]));
        peer.reply(
            m["id"].as_u64().unwrap(),
            Ok(json!({"pid": 8, "relaunched": true})),
        );
        assert_eq!(rx.recv_timeout(T5).unwrap(), Ok(Some(8)));
        let (w, rx) = res_slot();
        h.term_relaunch(t, Some(false), Some(vec![]), w);
        let m = peer.expect("term.relaunch");
        assert_eq!(m["skipPermissions"], json!(false));
        assert_eq!(m["startupParameters"], json!([]));
        peer.reply(
            m["id"].as_u64().unwrap(),
            Ok(json!({"pid": 9, "relaunched": true})),
        );
        assert_eq!(rx.recv_timeout(T5).unwrap(), Ok(Some(9)));
    }

    #[test]
    fn term_rights_gated_without_agent_control() {
        use xshell_protocol::agent_control::RightsChange;
        let sh = shared();
        let t = Uuid::new_v4();
        let mut peer = connect_capable(&sh, vec![info(t)], &["term", "term.relaunch"]);
        let h = handle(&sh);
        let (tx, rx) = std::sync::mpsc::channel();
        h.term_rights(
            t,
            RightsChange::Control { on: true },
            Box::new(move |r| tx.send(r).unwrap()),
        );
        let e = rx.recv_timeout(T5).unwrap().unwrap_err();
        assert_eq!(e.code, HostErrorCode::Invalid);
        assert_eq!(crate::RightsError::from_host(e).code, "update-needed");
        assert_nothing_sent(&h, &mut peer, t);
    }

    #[test]
    fn term_rights_wire_shape_and_reply() {
        use xshell_protocol::agent_control::{RightsChange, TerminalRef};
        let sh = shared();
        let (t, b) = (Uuid::new_v4(), Uuid::new_v4());
        let req = Uuid::new_v4();
        let mut peer = connect_capable(&sh, vec![info(t)], &["term", "agent.control"]);
        let h = handle(&sh);
        let (tx, rx) = std::sync::mpsc::channel();
        let tx2 = tx.clone();
        h.term_rights(
            t,
            RightsChange::Grant {
                request: req,
                target: Some(TerminalRef::local(b)),
                answer_prompts: false,
            },
            Box::new(move |r| tx.send(r).unwrap()),
        );
        let m = peer.expect("term.rights");
        assert_eq!(
            m,
            json!({"t": "term.rights", "id": m["id"], "terminal": t,
                   "change": {"op": "grant", "request": req, "target": {"terminal": b},
                              "answerPrompts": false}})
        );
        let link = json!({"target": {"terminal": b}, "answerPrompts": false,
                          "by": {"kind": "desktop"}, "atMs": 5});
        peer.reply(m["id"].as_u64().unwrap(), Ok(json!({"links": [link]})));
        let rights = rx.recv_timeout(T5).unwrap().unwrap();
        assert_eq!(rights.links.len(), 1);
        assert_eq!(rights.links[0].target, TerminalRef::local(b));

        // A Daemon refusal keeps its code through to the frontend error.
        h.term_rights(
            t,
            RightsChange::Control { on: true },
            Box::new(move |r| tx2.send(r).unwrap()),
        );
        let m = peer.expect("term.rights");
        peer.reply(
            m["id"].as_u64().unwrap(),
            Err("already_held: it already holds Control".into()),
        );
        let e = crate::RightsError::from_host(rx.recv_timeout(T5).unwrap().unwrap_err());
        assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            ("already_held", "it already holds Control")
        );
    }

    #[test]
    fn ring_control_gated_on_agent_peer_and_wire_shape() {
        use xshell_protocol::agent_control::TerminalRef;
        use xshell_protocol::peer::ControlChange;
        let sh = shared();
        let t = Uuid::new_v4();
        let holder = TerminalRef {
            host: Some("hkey".into()),
            terminal: t,
        };
        let set = ControlChange::Set {
            holder: holder.clone(),
            generation: 7,
        };
        // A Daemon without rights across Hosts: refused, nothing sent.
        let mut old = connect_capable(&sh, vec![info(t)], &["term", "agent.control"]);
        let h = handle(&sh);
        let (tx, rx) = std::sync::mpsc::channel();
        h.ring_control(set.clone(), Box::new(move |r| tx.send(r).unwrap()));
        let e = crate::RightsError::from_host(rx.recv_timeout(T5).unwrap().unwrap_err());
        assert_eq!(e.code, "update-needed");
        assert_nothing_sent(&h, &mut old, t);

        let sh = shared();
        let mut peer =
            connect_capable(&sh, vec![info(t)], &["term", "agent.control", "agent.peer"]);
        let h = handle(&sh);
        let (tx, rx) = std::sync::mpsc::channel();
        let tx2 = tx.clone();
        h.ring_control(set, Box::new(move |r| tx.send(r).unwrap()));
        let m = peer.expect("ring.control");
        assert_eq!(
            m,
            json!({"t": "ring.control", "id": m["id"],
                   "change": {"op": "set", "holder": {"host": "hkey", "terminal": t}, "generation": 7}})
        );
        peer.reply(m["id"].as_u64().unwrap(), Ok(json!({"outcome": "applied"})));
        assert_eq!(
            rx.recv_timeout(T5).unwrap().unwrap(),
            json!({"outcome": "applied"})
        );
        // Sent, then the connection closed: the outcome is unknown.
        h.ring_control(
            ControlChange::Remove {
                holder,
                generation: 7,
                at_ms: 9,
            },
            Box::new(move |r| tx2.send(r).unwrap()),
        );
        let m = peer.expect("ring.control");
        assert_eq!(m["change"]["atMs"], json!(9));
        drop(peer);
        let e = crate::RightsError::from_host(rx.recv_timeout(T5).unwrap().unwrap_err());
        assert_eq!(e.code, "indeterminate", "{e:?}");
    }

    #[test]
    fn term_rights_read_gated_on_its_capability_and_wire_shape() {
        let sh = shared();
        let t = Uuid::new_v4();
        // A Daemon without the read: refused, nothing sent.
        let mut old = connect_capable(&sh, vec![info(t)], &["term", "agent.control", "agent.peer"]);
        let h = handle(&sh);
        let (tx, rx) = std::sync::mpsc::channel();
        h.term_rights_read(t, Box::new(move |r| tx.send(r).unwrap()));
        let e = crate::RightsError::from_host(rx.recv_timeout(T5).unwrap().unwrap_err());
        assert_eq!(e.code, "update-needed");
        assert_nothing_sent(&h, &mut old, t);

        let sh = shared();
        let mut peer = connect_capable(
            &sh,
            vec![info(t)],
            &["term", "agent.control", "agent.peer", "term.rights.read"],
        );
        let h = handle(&sh);
        let (tx, rx) = std::sync::mpsc::channel();
        let tx2 = tx.clone();
        h.term_rights_read(t, Box::new(move |r| tx.send(r).unwrap()));
        let m = peer.expect("term.rights.read");
        assert_eq!(
            m,
            json!({"t": "term.rights.read", "id": m["id"], "terminal": t})
        );
        let answer =
            json!({"terminal": t, "rights": {}, "slots": [], "control": [], "bound": true});
        peer.reply(m["id"].as_u64().unwrap(), Ok(answer.clone()));
        assert_eq!(rx.recv_timeout(T5).unwrap().unwrap(), answer);
        // The Daemon's refusal reaches the caller with its code.
        h.term_rights_read(t, Box::new(move |r| tx2.send(r).unwrap()));
        let m = peer.expect("term.rights.read");
        peer.reply(
            m["id"].as_u64().unwrap(),
            Err("unknown_terminal: unknown terminal".into()),
        );
        let e = crate::RightsError::from_host(rx.recv_timeout(T5).unwrap().unwrap_err());
        assert_eq!(e.code, "unknown_terminal", "{e:?}");
    }

    #[test]
    fn term_control_removed_gated_on_the_debt_capability_and_wire_shape() {
        let sh = shared();
        let t = Uuid::new_v4();
        let mut old = connect_capable(
            &sh,
            vec![info(t)],
            &["term", "agent.control", "agent.peer", "term.rights.read"],
        );
        let h = handle(&sh);
        let (tx, rx) = std::sync::mpsc::channel();
        h.term_control_removed(t, "gkey".into(), 4, Box::new(move |r| tx.send(r).unwrap()));
        let e = crate::RightsError::from_host(rx.recv_timeout(T5).unwrap().unwrap_err());
        assert_eq!(e.code, "update-needed");
        assert_nothing_sent(&h, &mut old, t);

        let sh = shared();
        let mut peer = connect_capable(
            &sh,
            vec![info(t)],
            &[
                "term",
                "agent.control",
                "agent.peer",
                "term.rights.read",
                "term.control.debt",
            ],
        );
        let h = handle(&sh);
        let (tx, rx) = std::sync::mpsc::channel();
        h.term_control_removed(t, "gkey".into(), 4, Box::new(move |r| tx.send(r).unwrap()));
        let m = peer.expect("term.control.removed");
        assert_eq!(
            m,
            json!({"t": "term.control.removed", "id": m["id"], "terminal": t,
                   "host": "gkey", "generation": 4})
        );
        peer.reply(m["id"].as_u64().unwrap(), Ok(json!({"cleared": true})));
        assert_eq!(
            rx.recv_timeout(T5).unwrap().unwrap(),
            json!({"cleared": true})
        );
    }

    #[test]
    fn term_control_sent_gated_on_the_debt_capability_and_wire_shape() {
        let sh = shared();
        let t = Uuid::new_v4();
        let mut old = connect_capable(
            &sh,
            vec![info(t)],
            &["term", "agent.control", "agent.peer", "term.rights.read"],
        );
        let h = handle(&sh);
        let (tx, rx) = std::sync::mpsc::channel();
        h.term_control_sent(t, "gkey".into(), 4, Box::new(move |r| tx.send(r).unwrap()));
        let e = crate::RightsError::from_host(rx.recv_timeout(T5).unwrap().unwrap_err());
        assert_eq!(e.code, "update-needed");
        assert_nothing_sent(&h, &mut old, t);

        let sh = shared();
        let mut peer = connect_capable(
            &sh,
            vec![info(t)],
            &[
                "term",
                "agent.control",
                "agent.peer",
                "term.rights.read",
                "term.control.debt",
            ],
        );
        let h = handle(&sh);
        let (tx, rx) = std::sync::mpsc::channel();
        h.term_control_sent(t, "gkey".into(), 4, Box::new(move |r| tx.send(r).unwrap()));
        let m = peer.expect("term.control.sent");
        assert_eq!(
            m,
            json!({"t": "term.control.sent", "id": m["id"], "terminal": t,
                   "host": "gkey", "generation": 4})
        );
        peer.reply(m["id"].as_u64().unwrap(), Ok(json!({"registered": true})));
        assert_eq!(
            rx.recv_timeout(T5).unwrap().unwrap(),
            json!({"registered": true})
        );
    }

    #[test]
    fn term_rights_connection_lost_after_send_is_indeterminate() {
        use xshell_protocol::agent_control::RightsChange;
        // Not sent (no link): offline, the change certainly did not happen.
        let sh = shared();
        let h = handle(&sh);
        let (tx, rx) = std::sync::mpsc::channel();
        h.term_rights(
            Uuid::new_v4(),
            RightsChange::Control { on: true },
            Box::new(move |r| tx.send(r).unwrap()),
        );
        let e = crate::RightsError::from_host(rx.recv_timeout(T5).unwrap().unwrap_err());
        assert_eq!(e.code, "offline");
        // Sent, then the peer read it and closed without answering: the Daemon may have
        // applied it.
        let sh = shared();
        let t = Uuid::new_v4();
        let mut peer = connect_capable(&sh, vec![info(t)], &["term", "agent.control"]);
        let h = handle(&sh);
        let (tx, rx) = std::sync::mpsc::channel();
        h.term_rights(
            t,
            RightsChange::Control { on: true },
            Box::new(move |r| tx.send(r).unwrap()),
        );
        peer.expect("term.rights");
        drop(peer);
        let e = crate::RightsError::from_host(rx.recv_timeout(T5).unwrap().unwrap_err());
        assert_eq!(e.code, "indeterminate", "{e:?}");
    }

    #[test]
    fn relaunch_refused_without_capability() {
        let sh = shared();
        let t = Uuid::new_v4();
        let (mut peer, _link, _) = connect(&sh, vec![info(t)]);
        let h = handle(&sh);
        let (w, rx) = res_slot();
        h.term_relaunch(t, Some(true), None, w);
        let e = rx.recv_timeout(T5).unwrap().unwrap_err();
        assert_eq!(e.code, HostErrorCode::Invalid);
        assert_nothing_sent(&h, &mut peer, t);
    }

    #[test]
    fn ring_join_sent_with_capability() {
        let sh = shared();
        let mut peer = connect_capable(&sh, vec![], &["term", "ring"]);
        let h = handle(&sh);
        let gen = h.status().link_generation;
        assert_eq!(gen, h.link_generation());
        let (w, rx) = res_slot();
        h.ring_join(vec!["xro1.a.b".into()], None, gen, w);
        let m = peer.expect("ring.join");
        assert_eq!(m["rosters"], json!(["xro1.a.b"]));
        assert!(m.get("expect").is_none());
        peer.reply(m["id"].as_u64().unwrap(), Ok(json!({"version": 1})));
        assert_eq!(rx.recv_timeout(T5).unwrap(), Ok(json!({"version": 1})));
        let (w, rx) = res_slot();
        h.ring_identity(gen, w);
        let m = peer.expect("ring.identity");
        peer.reply(m["id"].as_u64().unwrap(), Ok(json!({"name": "x"})));
        assert_eq!(rx.recv_timeout(T5).unwrap(), Ok(json!({"name": "x"})));
    }

    /// A conditional join needs `ring.cjoin`: an older Daemon would ignore the condition.
    #[test]
    fn conditional_ring_join_needs_cjoin() {
        let sh = shared();
        let t = Uuid::new_v4();
        let expect = || {
            Some(JoinExpect {
                ring_id: None,
                version: None,
            })
        };
        let mut peer = connect_capable(&sh, vec![], &["term", "ring"]);
        let h = handle(&sh);
        let (w, rx) = res_slot();
        h.ring_join(vec![], expect(), h.status().link_generation, w);
        assert_eq!(
            rx.recv_timeout(T5).unwrap().unwrap_err().code,
            HostErrorCode::Invalid
        );
        assert_nothing_sent(&h, &mut peer, t);
        let mut peer = connect_capable(&sh, vec![], &["term", "ring", "ring.cjoin"]);
        let (w, rx) = res_slot();
        h.ring_join(vec![], expect(), h.status().link_generation, w);
        let m = peer.expect("ring.join");
        assert_eq!(m["expect"], json!({"ringId": null}));
        peer.reply(m["id"].as_u64().unwrap(), Ok(json!({"version": 1})));
        assert!(rx.recv_timeout(T5).unwrap().is_ok());
    }

    /// A request for the connection the caller saw is never sent on a newer one.
    #[test]
    fn ring_requests_are_fenced_to_their_link_generation() {
        let sh = shared();
        let t = Uuid::new_v4();
        let _old = connect_capable(&sh, vec![], &["term", "ring"]);
        let h = handle(&sh);
        let seen = h.status().link_generation;
        // A reconnect between the caller's check and its dispatch.
        let mut peer = connect_capable(&sh, vec![], &["term", "ring"]);
        assert!(h.status().link_generation > seen);
        let (w, rx) = res_slot();
        h.ring_identity(seen, w);
        assert_eq!(
            rx.recv_timeout(T5).unwrap().unwrap_err().code,
            HostErrorCode::Offline
        );
        let (w, rx) = res_slot();
        h.ring_join(vec![], None, seen, w);
        assert_eq!(
            rx.recv_timeout(T5).unwrap().unwrap_err().code,
            HostErrorCode::Offline
        );
        assert_nothing_sent(&h, &mut peer, t);
    }

    #[test]
    fn ring_join_refused_without_capability() {
        let sh = shared();
        let t = Uuid::new_v4();
        let (mut peer, _link, _) = connect(&sh, vec![]);
        let h = handle(&sh);
        let gen = h.status().link_generation;
        let (w, rx) = res_slot();
        h.ring_join(vec![], None, gen, w);
        assert_eq!(
            rx.recv_timeout(T5).unwrap().unwrap_err().code,
            HostErrorCode::Invalid
        );
        let (w, rx) = res_slot();
        h.ring_identity(gen, w);
        assert_eq!(
            rx.recv_timeout(T5).unwrap().unwrap_err().code,
            HostErrorCode::Invalid
        );
        assert_nothing_sent(&h, &mut peer, t);
    }

    /// The capability belongs to the link it came with: after a reconnect to a Daemon
    /// without it, the request is refused even though the previous Daemon had it.
    #[test]
    fn relaunch_refused_after_reconnect_to_incapable_daemon() {
        let sh = shared();
        let t = Uuid::new_v4();
        let _old = connect_capable(&sh, vec![info(t)], &["term.relaunch"]);
        let (mut peer, _link, _) = connect(&sh, vec![info(t)]);
        let h = handle(&sh);
        let (w, rx) = res_slot();
        h.term_relaunch(t, Some(false), None, w);
        assert_eq!(
            rx.recv_timeout(T5).unwrap().unwrap_err().code,
            HostErrorCode::Invalid
        );
        assert_nothing_sent(&h, &mut peer, t);
    }
}
