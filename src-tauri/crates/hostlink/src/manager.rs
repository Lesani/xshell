//! Every configured Host. The frontend pushes the whole list (`configure`); the manager
//! keeps, restarts or stops each Host by id.

use crate::cancel::CancelToken;
use crate::config::{validate, validate_one, HostConfig};
use crate::handle::HostHandle;
use crate::install::{probe_override, probe_script, run_probe, target_triple, BinarySource};
use crate::link::LinkLimits;
use crate::ring::dial::RelayDialer;
use crate::ring::hosts::{AvailableHost, Reachability, RingHosts, RouteKind, VerifiedRingHost};
use crate::status::{HostSnapshot, HostStatus, HostTestResult};
use crate::transport::TransportFactory;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use xshell_protocol::msg::{ProtocolRange, TerminalInfo};

/// Receives every status change and every `terminals` list. Called under a Host's lock, in
/// order; must not call back into the manager.
pub trait Observer: Send + Sync {
    fn status(&self, s: &HostStatus);
    fn terminals(&self, host: &str, list: &[TerminalInfo]);
    /// `configure` changed a Host's display settings (its name, say) without touching its
    /// connection. Called outside any Host's lock; must not block or call back into the
    /// manager either.
    fn renamed(&self, _host: &str) {}
    /// Effective availability changed. Called outside Host/Connector locks.
    fn available(&self, _hosts: &[AvailableHost]) {}
    /// The current link of `host` asks this Desktop to open `url` for a program in
    /// `terminal` (`term.open-url`, #129): the Daemon sends it only to the Desktop attending
    /// that Terminal. Unchecked: the implementation checks it before it opens anything.
    /// Called on the link's reader thread, outside every Host lock; must not block.
    fn open_url(&self, _host: &str, _terminal: uuid::Uuid, _url: &str) {}
    /// This machine's own Daemon (the Local Host link, which registered this Desktop's
    /// AppImage) says a machine update replaced that AppImage and was accepted: store
    /// `channel` when given, then restart into the new file, but only when the file really
    /// changed since this process started (slice 4). Never called for another Host's link.
    /// Called on the link's reader thread, outside every Host lock; must not block.
    fn desktop_restart(&self, _channel: Option<crate::release::Channel>) {}
    /// This machine's own Daemon says a machine update chose `channel` for this Desktop
    /// (the answer to its registration): follow it. Same rules as
    /// [`Observer::desktop_restart`].
    fn adopt_channel(&self, _channel: crate::release::Channel) {}
    /// This machine's own Daemon (the Local Host link; never a Ring or SSH link) hands this
    /// Desktop an owner update (slice 5, Windows): prepare it, or install what was prepared.
    /// `answer` sends the `desktop.update-result` on that link. Called on the link's reader
    /// thread, outside every Host lock; must not block (work goes to a thread of its own).
    fn owner_update(&self, _push: crate::link::OwnerPush, _answer: OwnerAnswer) {}
    /// This machine's own Daemon (the Local Host link only) asks this Desktop to carry out
    /// an agent's Ring operation (slice 6), with the nonce this link issued for it. The
    /// implementation verifies `call.auth` against this computer's Daemon key in the
    /// verified Roster before it acts (R1), and answers once. Called on the link's reader
    /// thread, outside every Host lock; must not block. Without an implementation the
    /// answer is `unavailable`.
    fn ring_admin(&self, call: RingAdminCall) {
        call.answer(xshell_protocol::ring_admin::RingAdminOutcome::Refused {
            code: "unavailable".into(),
            detail: None,
        });
    }
}

/// One agent's Ring operation from this machine's own Daemon (slice 6).
pub struct RingAdminCall {
    link: std::sync::Weak<crate::link::Link>,
    pub op: uuid::Uuid,
    pub request: xshell_protocol::ring_admin::RingAdminRequest,
    pub auth: xshell_protocol::ring_admin::RingAdminAuth,
}

impl std::fmt::Debug for RingAdminCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RingAdminCall")
            .field("op", &self.op)
            .field("kind", &self.request.kind())
            .finish_non_exhaustive()
    }
}

impl RingAdminCall {
    pub(crate) fn new(
        link: std::sync::Weak<crate::link::Link>,
        op: uuid::Uuid,
        request: xshell_protocol::ring_admin::RingAdminRequest,
        auth: xshell_protocol::ring_admin::RingAdminAuth,
    ) -> Self {
        RingAdminCall {
            link,
            op,
            request,
            auth,
        }
    }

    pub(crate) fn send_result(
        link: std::sync::Weak<crate::link::Link>,
        op: uuid::Uuid,
        outcome: xshell_protocol::ring_admin::RingAdminOutcome,
    ) {
        let Some(link) = link.upgrade() else { return };
        let _ = link.request(
            xshell_protocol::msg::ClientMsg::DesktopRingAdminResult { op, outcome },
            Duration::from_secs(30),
            Box::new(|r| {
                if let Err(e) = r {
                    xshell_protocol::diag!(
                        "xshell: the Daemon refused a Ring operation result: {}",
                        e.message
                    );
                }
            }),
        );
    }

    /// Answer the Daemon (consumes the call: once).
    pub fn answer(self, outcome: xshell_protocol::ring_admin::RingAdminOutcome) {
        Self::send_result(self.link.clone(), self.op, outcome);
    }

    /// The last moment this call may change anything (R8, Sol F2/F3): the Daemon's signed
    /// expiry, which lies within the Daemon's own wait. Past it the Daemon has told the agent
    /// `uncertain` or given up, and nothing may be published.
    pub fn deadline(&self) -> Instant {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(u64::MAX);
        Instant::now() + Duration::from_millis(self.auth.expires_at_ms.saturating_sub(now))
    }

    /// R3: right before publishing a removal, ask the Daemon whether it still stands. `Ok`:
    /// the end of the lease the Daemon gave (counted from before the question), within which
    /// the publication may be enqueued (Sol F2). `Err` with the Daemon's `<code>: <message>`,
    /// or when the link is gone or silent.
    pub fn check(&self) -> Result<Instant, String> {
        let asked = Instant::now();
        let Some(link) = self.link.upgrade() else {
            return Err("expired: the link to this computer's Daemon closed".into());
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let wait = self
            .deadline()
            .saturating_duration_since(asked)
            .min(Duration::from_secs(5));
        if wait.is_zero() {
            return Err("expired: the removal's deadline passed".into());
        }
        link.request(
            xshell_protocol::msg::ClientMsg::DesktopRingAdminCheck { op: self.op },
            wait,
            Box::new(move |r| {
                let _ = tx.send(r.map_err(|e| e.message));
            }),
        )
        .map_err(|e| format!("expired: {}", e.message))?;
        let v = rx
            .recv_timeout(wait + Duration::from_secs(1))
            .unwrap_or_else(|_| Err("expired: the Daemon did not confirm the removal".into()))?;
        lease_end(asked, &v, self.deadline())
    }

    /// A call for tests, answering into `link`.
    #[cfg(test)]
    pub(crate) fn for_test(
        op: uuid::Uuid,
        request: xshell_protocol::ring_admin::RingAdminRequest,
        auth: xshell_protocol::ring_admin::RingAdminAuth,
    ) -> Self {
        Self::new(std::sync::Weak::new(), op, request, auth)
    }
}

/// The end of the lease in a `desktop.ring-admin-check` answer (`{"leaseMs": n}`), counted
/// from `asked`, never past `deadline`.
pub(crate) fn lease_end(
    asked: Instant,
    v: &serde_json::Value,
    deadline: Instant,
) -> Result<Instant, String> {
    let ms = v
        .get("leaseMs")
        .and_then(serde_json::Value::as_u64)
        .ok_or("expired: the Daemon's answer carries no lease")?;
    Ok((asked + Duration::from_millis(ms)).min(deadline))
}

/// What the owning Desktop sends back for an owner update (slice 5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerReply {
    /// The preparation's result (`desktop.update-result`).
    Result {
        op: uuid::Uuid,
        outcome: xshell_protocol::msg::OwnerOutcome,
    },
    /// The commit was taken; the installer starts now (`desktop.update-ack`, amendment 12).
    Ack { op: uuid::Uuid },
}

/// Sends an owner update's reply to the Daemon that asked (slice 5).
pub type OwnerAnswer = std::sync::Arc<dyn Fn(OwnerReply) + Send + Sync>;

#[derive(Clone)]
pub struct ManagerConfig {
    pub desktop_version: String,
    /// This Desktop's build (#49); `None` when unknown. It keys the install directory, is
    /// sent in the Desktop's hello, and the build an update must come back on.
    pub desktop_build: Option<xshell_protocol::build::BuildId>,
    pub ours: ProtocolRange,
    pub transports: Arc<dyn TransportFactory>,
    pub binaries: Arc<dyn BinarySource>,
    pub observer: Arc<dyn Observer>,
    /// 1 s in production; the backoff schedule is in these units.
    pub backoff_unit: Duration,
    /// A connection up this long resets the backoff.
    pub stable_after: Duration,
    pub hello_timeout: Duration,
    pub call_timeout: Duration,
    /// `upload_commit` and `file_stat`, which may hash a large file on the Host.
    pub long_call_timeout: Duration,
    /// After `daemon.upgrade` is acknowledged, the old Daemon must close the link by then;
    /// otherwise it gets a SIGTERM through its pidfile.
    pub upgrade_close_timeout: Duration,
    /// `term.open`, `term.attach`, `term.close`, `term.update` and `daemon.upgrade`.
    pub term_timeout: Duration,
    pub link_limits: LinkLimits,
    pub(crate) replay_budget: crate::attachments::ReplayBudget,
    pub(crate) action_targets: crate::action_targets::ActionTargets,
    pub(crate) user_observer: Arc<dyn Observer>,
    pub(crate) output_bytes: Arc<std::sync::atomic::AtomicUsize>,
    /// The latest releases this run learned from the release server (D3) and the Release
    /// Channel this Desktop follows. Shared by every clone of this configuration (the Relay
    /// Hosts' too), so one [`Manager::set_latest_releases`] reaches them all.
    pub(crate) latest_releases: Arc<Mutex<crate::release::LatestReleases>>,
    /// Where release builds are downloaded for a Ring Host that cannot reach the release
    /// server (D13), and asked which machine types a dev build has.
    pub releases: Arc<dyn crate::release::ReleaseSource>,
    /// The public key release builds must be signed with (`xshell_release::PUBLIC_KEY`).
    pub update_key: String,
    /// Which machine types a dev build has a build for (the offer is per machine type).
    pub(crate) build_targets: Arc<crate::release::BuildTargets>,
    /// The AppImage this Desktop runs from (Linux), registered with this machine's own
    /// Daemon on the Local Host link (slice 4); `None` when it runs from anything else.
    pub desktop_install: Option<crate::desktop_reg::DesktopInstall>,
}

impl ManagerConfig {
    pub fn new(
        desktop_version: impl Into<String>,
        transports: Arc<dyn TransportFactory>,
        binaries: Arc<dyn BinarySource>,
        observer: Arc<dyn Observer>,
    ) -> Self {
        Self {
            desktop_version: desktop_version.into(),
            desktop_build: None,
            ours: xshell_protocol::PROTOCOL,
            transports,
            binaries,
            user_observer: observer.clone(),
            observer,
            action_targets: Default::default(),
            backoff_unit: Duration::from_secs(1),
            stable_after: Duration::from_secs(10),
            hello_timeout: Duration::from_secs(30),
            call_timeout: Duration::from_secs(60),
            long_call_timeout: Duration::from_secs(300),
            upgrade_close_timeout: Duration::from_secs(15),
            term_timeout: Duration::from_secs(30),
            link_limits: LinkLimits::default(),
            replay_budget: Default::default(),
            output_bytes: Default::default(),
            latest_releases: Default::default(),
            releases: Arc::new(crate::release::NoReleases),
            update_key: xshell_release::PUBLIC_KEY.to_string(),
            build_targets: Default::default(),
            desktop_install: None,
        }
    }

    /// The latest releases this run knows of, and the followed channel.
    pub(crate) fn latest_releases(&self) -> crate::release::LatestReleases {
        self.latest_releases.lock().unwrap().clone()
    }

    /// Whether release `version` has a build for `triple` (`None` while that is asked).
    pub(crate) fn has_build(&self, version: &semver::Version, triple: &str) -> Option<bool> {
        self.build_targets.lookup(&self.releases, version, triple)
    }

    /// The directory this Desktop's Daemon build is installed in under `~/.xshell/server`.
    pub fn install_dir(&self) -> String {
        xshell_protocol::build::install_dir_name(&self.desktop_version, self.desktop_build.as_ref())
    }
}

/// Stopping is bounded: whatever has not finished by then is abandoned (its children are
/// already killed by the cancel).
const STOP_DEADLINE: Duration = Duration::from_secs(3);

#[derive(Clone)]
struct HostAlias {
    host: String,
    daemon_key: Option<xshell_protocol::ring::SignKey>,
}

// Relay status/output is exposed through the broker facade even in the owner process.
// Raw owner generations must not race facade generations on the UI Observer. A link to open
// (`term.open-url`) is no status: the owner opens it, on this computer, for every window of
// the profile (the Daemon chose this connection because one of them attends the Terminal).
struct OwnerRelayObserver(Arc<dyn Observer>);
impl Observer for OwnerRelayObserver {
    fn status(&self, _: &HostStatus) {}
    fn terminals(&self, _: &str, _: &[TerminalInfo]) {}
    fn open_url(&self, host: &str, terminal: uuid::Uuid, url: &str) {
        self.0.open_url(host, terminal, url);
    }
}

/// [`Manager::ssh_route`].
pub struct SshRoute {
    pub handle: Arc<HostHandle>,
    pub config: HostConfig,
    pub transport: Box<dyn crate::transport::Transport>,
    pub install_dir: String,
}

pub struct Manager {
    mc: Arc<ManagerConfig>,
    broker: Mutex<Option<Arc<crate::ring::broker::BrokerClient>>>,
    broker_follower: AtomicBool,
    action_refresh: Mutex<()>,
    hosts: Mutex<Vec<Arc<HostHandle>>>,
    /// The Local Host when its Terminals run in a Daemon ([`Manager::set_local`]). Outside
    /// `configure`: the frontend's Host list never names it.
    local: Mutex<Option<Arc<HostHandle>>>,
    ring: Mutex<Option<RingHosts>>,
    ring_generation: AtomicU64,
    relay: Mutex<Vec<Arc<HostHandle>>>,
    /// The Relay Hosts whose presence was Online in the last committed projection: a
    /// retained Relay HostHandle is kicked only on its own Host's transition to Online.
    relay_online: Mutex<HashSet<xshell_protocol::ring::SignKey>>,
    available: Mutex<Vec<AvailableHost>>,
    aliases: Mutex<HashMap<String, HostAlias>>,
    configure_lock: Mutex<()>,
    config_gen: AtomicU64,
    shut: AtomicBool,
    /// Manager-wide work outside any Host (connection tests); cancelled by `shutdown`.
    cancel: CancelToken,
}

fn join_all(joins: Vec<JoinHandle<()>>, deadline: Instant) {
    for j in joins {
        while !j.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if j.is_finished() {
            let _ = j.join();
        }
    }
}

/// A retained association is corroboration only for the exact saved target. Names and
/// paths are never identity, and changing the command invalidates the association too.
fn saved_alias_matches(
    association: &crate::ring::HostMember,
    key: &xshell_protocol::ring::SignKey,
    cfg: &HostConfig,
) -> bool {
    association.sign_key == *key && association.target == crate::ring::sync::target_of(cfg)
}

impl Manager {
    pub fn new(mut cfg: ManagerConfig) -> Self {
        // A cloned configuration must not share another Manager's public action tokens, nor
        // its latest release.
        cfg.action_targets = Default::default();
        cfg.latest_releases = Default::default();
        cfg.build_targets = Default::default();
        cfg.user_observer = cfg.observer.clone();
        cfg.observer = Arc::new(crate::action_targets::PublicObserver {
            targets: cfg.action_targets.clone(),
            inner: cfg.user_observer.clone(),
        });
        Self {
            mc: Arc::new(cfg),
            broker: Mutex::new(None),
            broker_follower: AtomicBool::new(false),
            action_refresh: Mutex::new(()),
            hosts: Mutex::new(Vec::new()),
            local: Mutex::new(None),
            ring: Mutex::new(None),
            ring_generation: AtomicU64::new(0),
            relay: Mutex::new(Vec::new()),
            relay_online: Mutex::new(HashSet::new()),
            available: Mutex::new(Vec::new()),
            aliases: Mutex::new(HashMap::new()),
            configure_lock: Mutex::new(()),
            config_gen: AtomicU64::new(0),
            shut: AtomicBool::new(false),
            cancel: CancelToken::new(),
        }
    }

    /// Record the latest xshell release (D3). Only a change republishes the status of every
    /// Host; a Host offers the release only when it can update itself from it (a Relay Host
    /// with `daemon.update-latest`), so configured and Local Hosts publish nothing new.
    ///
    /// Every refresh, also with an unchanged value, ends the withdrawal a "current" answer
    /// made (so it lasts at most one refresh period): the Host is asked again next time.
    pub fn set_latest_release(&self, v: semver::Version) {
        self.update_latest(|l| l.stable = Some(v));
    }

    /// Record what the release server answered; `None` (not asked, or no answer) keeps the
    /// last value known.
    pub fn set_latest_releases(
        &self,
        stable: Option<semver::Version>,
        dev: Option<semver::Version>,
    ) {
        self.update_latest(|l| {
            if stable.is_some() {
                l.stable = stable;
            }
            if dev.is_some() {
                l.dev = dev;
            }
        });
    }

    /// What `channel`'s `latest.json` announces for the Linux xshell app (slice 4), after a
    /// successful read: `None` when it lists no AppImage. A failed read changes nothing.
    pub fn set_latest_desktop(
        &self,
        channel: crate::release::Channel,
        release: Option<xshell_release::LatestDesktop>,
    ) {
        self.update_latest(|l| match channel {
            crate::release::Channel::Stable => l.desktop_stable = release,
            crate::release::Channel::Dev => l.desktop_dev = release,
        });
    }

    /// The Windows installer `channel`'s `latest.json` announces (slice 5).
    pub fn set_latest_windows(
        &self,
        channel: crate::release::Channel,
        release: Option<xshell_release::LatestDesktop>,
    ) {
        self.update_latest(|l| match channel {
            crate::release::Channel::Stable => l.windows_stable = release,
            crate::release::Channel::Dev => l.windows_dev = release,
        });
    }

    /// Follow `channel` from now on (D18): every Relay Host's offer is worked out again.
    pub fn set_release_channel(&self, channel: crate::release::Channel) {
        self.update_latest(|l| {
            if l.channel != channel {
                l.channel = channel;
                if channel == crate::release::Channel::Stable {
                    l.dev = None;
                    l.desktop_dev = None;
                }
            }
        });
    }

    /// The Release Channel this Desktop follows.
    pub fn release_channel(&self) -> crate::release::Channel {
        self.mc.latest_releases().channel
    }

    /// The latest releases this run knows of.
    pub fn latest_releases(&self) -> crate::release::LatestReleases {
        self.mc.latest_releases()
    }

    fn update_latest(&self, edit: impl FnOnce(&mut crate::release::LatestReleases)) {
        let changed = {
            let mut cur = self.mc.latest_releases.lock().unwrap();
            let before = cur.clone();
            edit(&mut cur);
            *cur != before
        };
        // Every refresh asks again which machine types a dev build has.
        self.mc.build_targets.clear();
        let mut handles: Vec<Arc<HostHandle>> = self.hosts.lock().unwrap().clone();
        handles.extend(self.local.lock().unwrap().clone());
        handles.extend(self.relay.lock().unwrap().iter().cloned());
        for h in handles {
            h.latest_refreshed(changed);
        }
    }

    /// The latest stable release this run knows of.
    pub fn latest_release(&self) -> Option<semver::Version> {
        self.mc.latest_releases().stable
    }

    pub(crate) fn replay_budget(&self) -> crate::attachments::ReplayBudget {
        self.mc.replay_budget.clone()
    }

    fn next_gen(&self) -> u64 {
        self.config_gen.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Idempotent. Unchanged Hosts keep running; a changed SSH target or daemon command
    /// restarts the Host but keeps its attachments (re-attached on the new link); removed
    /// Hosts are stopped.
    pub fn configure(&self, hosts: Vec<HostConfig>) -> Result<(), String> {
        validate(&hosts)?;
        let _one = self.configure_lock.lock().unwrap();
        if self.shut.load(Ordering::SeqCst) {
            return Ok(());
        }
        let current: HashMap<String, Arc<HostHandle>> = self
            .hosts
            .lock()
            .unwrap()
            .iter()
            .map(|h| (h.id().to_string(), h.clone()))
            .collect();
        // Retargeting invalidates a retained Ring association before any successor run
        // starts. A delayed r_ lookup must not reach the new, unverified SSH target.
        let unchanged: std::collections::HashSet<_> = current
            .iter()
            .filter_map(|(id, h)| {
                hosts
                    .iter()
                    .find(|cfg| cfg.id == *id)
                    .filter(|cfg| {
                        !cfg.connection_differs(&h.saved_config().expect("configured route"))
                    })
                    .map(|_| id.clone())
            })
            .collect();
        // A Host callback may hold its State indefinitely. Never read it while holding
        // aliases: shutdown must remain independent of blocked deliveries/configure.
        self.aliases.lock().unwrap().retain(|_, representative| {
            unchanged.contains(&representative.host) || representative.host == crate::LOCAL_HOST_ID
        });
        let mut joins = Vec::new();
        let mut replaced = Vec::new();
        let mut next = Vec::new();
        for cfg in &hosts {
            match current.get(&cfg.id) {
                Some(h) => {
                    if cfg.connection_differs(&h.saved_config().expect("configured route")) {
                        joins.extend(h.stop_begin());
                        replaced.push((h.clone(), cfg.clone()));
                    } else {
                        let before = h.saved_config().expect("configured route").name;
                        h.set_display(cfg.clone());
                        if before != cfg.name {
                            self.mc.observer.renamed(&cfg.id);
                        }
                    }
                    next.push(h.clone());
                }
                None => {
                    let h = Arc::new(HostHandle::new(
                        cfg.clone(),
                        self.mc.clone(),
                        self.next_gen(),
                    ));
                    next.push(h);
                }
            }
        }
        for (id, h) in &current {
            if !hosts.iter().any(|c| &c.id == id) {
                joins.extend(h.stop_begin());
            }
        }
        join_all(joins, Instant::now() + STOP_DEADLINE);
        for (h, cfg) in &replaced {
            h.reset(cfg.clone(), self.next_gen());
        }
        // Serialized with `shutdown` by the hosts lock: either it already took the list
        // (and `shut` is set, so nothing starts) or it will take the new one.
        let mut hs = self.hosts.lock().unwrap();
        if self.shut.load(Ordering::SeqCst) {
            return Ok(());
        }
        *hs = next;
        drop(hs);
        self.reconcile_available();
        Ok(())
    }

    /// Run the Local Host's Terminals in a Daemon, reached through `cfg` (its id is
    /// [`crate::LOCAL_HOST_ID`]; the transport factory's `direct` dialer reaches it). Once; a
    /// second call is ignored, as is any after `shutdown`.
    pub fn set_local(&self, cfg: HostConfig) {
        let mut local = self.local.lock().unwrap();
        if local.is_some() || self.shut.load(Ordering::SeqCst) {
            return;
        }
        let h = Arc::new(HostHandle::new(cfg, self.mc.clone(), self.next_gen()));
        h.sh.local_host.store(true, Ordering::SeqCst);
        h.start();
        *local = Some(h);
        drop(local);
        let _one = self.configure_lock.lock().unwrap();
        self.reconcile_available();
    }

    fn local(&self) -> Option<Arc<HostHandle>> {
        self.local.lock().unwrap().clone()
    }

    /// The local Host's handle, when this Desktop has one.
    pub(crate) fn local_handle(&self) -> Option<Arc<HostHandle>> {
        self.local()
    }

    pub fn host(&self, id: &str) -> Option<Arc<HostHandle>> {
        let resolved = self.aliases.lock().unwrap().get(id).cloned();
        let target = resolved
            .as_ref()
            .map(|alias| alias.host.as_str())
            .unwrap_or(id);
        let handle = self
            .local()
            .filter(|local| local.id() == target)
            .or_else(|| {
                self.hosts
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|h| h.id() == target)
                    .cloned()
            })
            .or_else(|| {
                self.relay
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|h| h.id() == target)
                    .cloned()
            })?;
        if id != target {
            if let Some(key) = resolved.and_then(|alias| alias.daemon_key) {
                if !handle.allows_ring_identity(&key) {
                    return None;
                }
                return Some(HostHandle::for_identity(handle, key));
            }
        }
        Some(handle)
    }

    /// UI/transfer lookup. Independent configured routes remain explicit direct access;
    /// Relay and identity aliases never expose the owner's private handle.
    pub fn access(&self, id: &str) -> Option<crate::HostAccess> {
        let broker = self.broker.lock().unwrap().clone();
        let explicit_saved = self.hosts.lock().unwrap().iter().any(|h| h.id() == id)
            || (id == crate::LOCAL_HOST_ID && self.local().is_some());
        if !explicit_saved {
            if let Some(client) = broker {
                let proxy = client.proxy(id)?;
                let authorized = self.ring.lock().unwrap().as_ref().is_some_and(|ring| {
                    VerifiedRingHost::project(&ring.state.chain)
                        .iter()
                        .any(|host| host.sign_key == proxy.canonical())
                });
                if !authorized {
                    return None;
                }
                return Some(crate::HostAccess::Broker(proxy));
            }
        }
        self.host(id).map(crate::HostAccess::Direct)
    }

    /// Update Host `id` to this Desktop's build, for a target the UI read (`hosts_status`).
    /// A Ring Host is reached through the elected broker everywhere else
    /// ([`Manager::access`]), and the broker cannot update a Daemon. The elected owner (not a
    /// follower window) holds the Host's own link, and a Ring update is staged over exactly
    /// that link (S4): the public target is checked against the broker publication it was
    /// read from, then the update runs on that link with the generations it names. A
    /// follower keeps the broker's refusal; a configured route updates as before.
    pub fn upgrade_target(&self, id: &str, target: crate::handle::UpdateTarget, w: crate::Waiter) {
        let Some(access) = self.access(id) else {
            return w(Err(crate::HostError::unknown_host(id)));
        };
        let proxy = match &access {
            crate::HostAccess::Broker(proxy) if !self.broker_follower.load(Ordering::Acquire) => {
                proxy.clone()
            }
            _ => return access.upgrade_target(Some(target), w),
        };
        let owned = (|| {
            let changed =
                || crate::HostError::invalid("the Host update target changed; review it again");
            let client = self
                .broker
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| crate::HostError::offline("Host broker reconnecting"))?;
            let publication = client.publication();
            let epoch = publication
                .epoch
                .ok_or_else(|| crate::HostError::offline("Host broker reconnecting"))?;
            let row = publication
                .hosts
                .iter()
                .find(|row| {
                    row.daemon_key == Some(proxy.canonical()) && row.aliases.iter().any(|a| a == id)
                })
                .ok_or_else(changed)?;
            let snapshot = publication
                .snapshots
                .iter()
                .find(|s| s.status.host == row.id)
                .ok_or_else(changed)?;
            let raw = self.action_targets().remote(
                id,
                proxy.canonical(),
                crate::handle::InputTarget {
                    config_generation: target.config_generation,
                    link_generation: target.link_generation,
                },
                epoch,
                crate::handle::InputTarget {
                    config_generation: snapshot.status.config_generation,
                    link_generation: snapshot.status.link_generation,
                },
            )?;
            let handle = self.host(&row.id).ok_or_else(changed)?;
            Ok::<_, crate::HostError>((
                handle,
                crate::handle::UpdateTarget {
                    config_generation: raw.config_generation,
                    link_generation: raw.link_generation,
                    ..target
                },
            ))
        })();
        match owned {
            Ok((handle, raw)) => handle.upgrade_target(Some(raw), w),
            Err(e) => w(Err(e)),
        }
    }

    /// A saved Host reached over SSH (Add to Ring, #115): its handle, its configuration,
    /// the transport its connect command runs through and this Desktop's install directory.
    /// `None` for the Local Host, a Ring Host, an identity alias and a direct route.
    pub fn ssh_route(&self, id: &str) -> Option<SshRoute> {
        let handle = self
            .hosts
            .lock()
            .unwrap()
            .iter()
            .find(|h| h.id() == id)?
            .clone();
        let config = handle.saved_config().filter(|cfg| cfg.id == id)?;
        if self.mc.transports.direct(&config).is_some() {
            return None;
        }
        Some(SshRoute {
            transport: self.mc.transports.for_host(&config),
            install_dir: self.mc.install_dir(),
            config,
            handle,
        })
    }

    /// Enrollment lookup must never enroll a Relay discovery or an identity-bound alias.
    pub fn sync_host(&self, id: &str) -> Option<Arc<HostHandle>> {
        let h = self.host(id)?;
        let cfg = h.saved_config().filter(|cfg| cfg.id == id)?;
        if self.ring.lock().unwrap().as_ref().is_some_and(|ring| {
            ring.state.host_members.get(id).is_some_and(|member| {
                saved_alias_matches(member, &member.sign_key, &cfg)
                    && (ring
                        .state
                        .chain
                        .authorized_member(&member.sign_key)
                        .is_none()
                        || ring
                            .owner
                            .as_ref()
                            .is_some_and(|owner| owner.revoked_key(&member.sign_key)))
            })
        }) {
            return None;
        }
        Some(h)
    }

    pub(crate) fn set_broker(
        &self,
        client: Arc<crate::ring::broker::BrokerClient>,
        follower: bool,
    ) {
        self.broker_follower.store(follower, Ordering::Release);
        *self.broker.lock().unwrap() = Some(client);
    }

    fn refresh_action_targets(
        &self,
        client: &crate::ring::broker::BrokerClient,
    ) -> (Vec<AvailableHost>, crate::ring::broker::BrokerPublication) {
        let _refresh = self.action_refresh.lock().unwrap();
        let publication = client.publication();
        let rows = self.available_hosts();
        let roots = self
            .hosts
            .lock()
            .unwrap()
            .iter()
            .map(|h| h.snapshot())
            .chain(self.local().iter().map(|h| h.snapshot()))
            .chain(self.relay.lock().unwrap().iter().map(|h| h.snapshot()))
            .collect::<Vec<_>>();
        self.mc.action_targets.reconcile(&rows, &roots);
        let keys: std::collections::HashSet<_> =
            rows.iter().filter_map(|row| row.daemon_key).collect();
        let broker_rows: Vec<_> = publication
            .hosts
            .iter()
            .filter(|row| row.daemon_key.is_some_and(|key| keys.contains(&key)))
            .cloned()
            .collect();
        self.mc
            .action_targets
            .broker(publication.epoch, &broker_rows, &publication.snapshots);
        (rows, publication)
    }
    pub(crate) fn broker_changed(&self) {
        let client = self.broker.lock().unwrap().clone();
        if let Some(client) = client {
            let (rows, publication) = self.refresh_action_targets(&client);
            for snapshot in publication.snapshots {
                if let Some(row) = rows.iter().find(|row| row.id == snapshot.status.host) {
                    if row.active_route != RouteKind::Relay {
                        if let Some(direct) = self.host(&row.id) {
                            self.mc.observer.status(&direct.status());
                            continue;
                        }
                    }
                    let key = publication
                        .hosts
                        .iter()
                        .find(|h| h.id == snapshot.status.host)
                        .and_then(|h| h.daemon_key);
                    if let Some(status) = key.and_then(|key| {
                        self.mc.action_targets.broker_status(
                            &snapshot.status,
                            publication.epoch,
                            key,
                        )
                    }) {
                        self.mc.user_observer.status(&status);
                        if let Some(terminals) = snapshot.terminals {
                            self.mc
                                .user_observer
                                .terminals(&snapshot.status.host, &terminals);
                        }
                    }
                }
            }
            self.mc.user_observer.available(&rows);
        }
    }
    pub(crate) fn action_targets(&self) -> crate::action_targets::ActionTargets {
        self.mc.action_targets.clone()
    }

    /// The Local Host first, then the configured Hosts in their order.
    pub fn snapshot(&self) -> Vec<HostSnapshot> {
        let client = self.broker.lock().unwrap().clone();
        if let Some(client) = &client {
            self.refresh_action_targets(client);
        }
        let mut snapshots: Vec<_> = self.all().iter().map(|h| h.access_snapshot()).collect();
        if let Some(client) = client {
            let hosts = self.available_hosts();
            let broker_snapshots = client.snapshots();
            for row in hosts.iter().filter(|h| {
                h.active_route == RouteKind::Relay
                    || (self.broker_follower.load(Ordering::Acquire) && self.host(&h.id).is_none())
            }) {
                snapshots.retain(|s| s.status.host != row.id);
                snapshots.push(
                    broker_snapshots
                        .iter()
                        .find(|s| s.status.host == row.id)
                        .cloned()
                        .unwrap_or_else(|| HostSnapshot {
                            status: HostStatus::initial(
                                &row.id,
                                &self.mc.desktop_version,
                                self.mc.desktop_build.clone(),
                                0,
                            ),
                            terminals: None,
                        }),
                );
            }
        }
        snapshots
    }

    fn all(&self) -> Vec<Arc<HostHandle>> {
        let mut all: Vec<_> = self.local().into_iter().collect();
        let aliases = self.aliases.lock().unwrap().clone();
        all.extend(
            self.hosts
                .lock()
                .unwrap()
                .iter()
                .filter(|h| aliases.get(h.id()).is_none_or(|alias| alias.host == h.id()))
                .cloned(),
        );
        all.extend(self.relay.lock().unwrap().iter().cloned());
        all
    }

    /// Trusted Desktop projection only: callers cannot authorize a Host with a display row.
    pub(crate) fn set_ring_hosts(&self, hosts: Option<RingHosts>) {
        let _one = self.configure_lock.lock().unwrap();
        {
            let mut ring = self.ring.lock().unwrap();
            *ring = hosts;
            self.ring_generation.fetch_add(1, Ordering::SeqCst);
        }
        self.reconcile_available();
    }

    /// The owner generation was already fenced. Do not wait on configure: a saved SSH
    /// delivery may hold its State while another thread reconfigures it. Retire just the
    /// Relay handles, independently of those callbacks, before releasing the election.
    pub(crate) fn retire_ring_hosts(&self) {
        let mut relay = self.relay.lock().unwrap();
        {
            let mut ring = self.ring.lock().unwrap();
            *ring = None;
            self.ring_generation.fetch_add(1, Ordering::SeqCst);
        }
        let retired = std::mem::take(&mut *relay);
        let rows = {
            let mut available = self.available.lock().unwrap();
            available.retain(|row| row.active_route != RouteKind::Relay);
            for row in available.iter_mut() {
                row.routes.retain(|route| *route != RouteKind::Relay);
            }
            available.clone()
        };
        self.aliases
            .lock()
            .unwrap()
            .retain(|_, id| rows.iter().any(|row| row.id == id.host));
        drop(relay);
        let mut joins = Vec::new();
        for host in retired {
            host.retire();
            joins.extend(host.stop_begin());
        }
        join_all(joins, Instant::now() + STOP_DEADLINE);
        self.mc.observer.available(&rows);
    }

    /// Synthetic public projection for source-local broker ordering negatives only;
    /// no membership/Noise authority or running Host is manufactured by this fixture.
    #[cfg(test)]
    // Used only by broker.rs's Unix-only ordering tests.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn test_publish_broker_target(
        &self,
        cfg: HostConfig,
        key: xshell_protocol::ring::SignKey,
    ) -> Arc<HostHandle> {
        let host = Arc::new(HostHandle::new(cfg.clone(), self.mc.clone(), 1));
        self.hosts.lock().unwrap().push(host.clone());
        self.available.lock().unwrap().push(AvailableHost {
            id: cfg.id.clone(),
            aliases: vec![cfg.id],
            name: cfg.name,
            color: None,
            daemon_key: Some(key),
            routes: vec![RouteKind::Ssh],
            active_route: RouteKind::Ssh,
            reachability: Reachability::Unknown,
        });
        host
    }

    /// Test hook: `h` as this Desktop's local Host handle.
    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn test_set_local_handle(&self, h: Arc<HostHandle>) {
        *self.local.lock().unwrap() = Some(h);
    }

    pub fn available_hosts(&self) -> Vec<AvailableHost> {
        let mut rows = self.available.lock().unwrap().clone();
        if self.broker_follower.load(Ordering::Acquire) {
            if let Some(client) = self.broker.lock().unwrap().clone() {
                let keys: std::collections::HashSet<_> = self
                    .ring
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|ring| {
                        VerifiedRingHost::project(&ring.state.chain)
                            .into_iter()
                            .map(|h| h.sign_key)
                            .collect()
                    })
                    .unwrap_or_default();
                for row in client.hosts() {
                    if row.daemon_key.is_some_and(|key| keys.contains(&key)) {
                        rows.retain(|existing| {
                            existing.daemon_key != row.daemon_key
                                && !row.aliases.contains(&existing.id)
                        });
                        rows.push(row);
                    }
                }
            }
        }
        rows
    }

    // Called on the routing worker/configure thread, never a Connector callback.
    fn reconcile_available(&self) {
        if self.shut.load(Ordering::SeqCst) {
            return;
        }
        let saved = self.hosts.lock().unwrap().clone();
        let local = self.local();
        let (ring, ring_generation) = {
            let ring = self.ring.lock().unwrap();
            (ring.clone(), self.ring_generation.load(Ordering::SeqCst))
        };
        let mut rows: Vec<AvailableHost> = local
            .iter()
            .chain(saved.iter())
            .map(|h| {
                let cfg = h.saved_config().expect("configured route");
                let kind = if h.id() == crate::LOCAL_HOST_ID {
                    RouteKind::Local
                } else {
                    RouteKind::Ssh
                };
                AvailableHost {
                    id: h.id().into(),
                    aliases: vec![h.id().into()],
                    name: cfg.name,
                    color: cfg.color,
                    daemon_key: None,
                    routes: vec![kind],
                    active_route: kind,
                    reachability: Reachability::Unknown,
                }
            })
            .collect();
        let mut desired = Vec::new();
        let mut online = HashSet::new();
        if let Some(ring) = ring {
            for descriptor in VerifiedRingHost::project(&ring.state.chain) {
                if ring
                    .owner
                    .as_ref()
                    .is_some_and(|owner| !owner.authorized(&descriptor))
                {
                    continue;
                }
                let relay_id = descriptor.id();
                let mut equivalent = Vec::new();
                if local
                    .as_ref()
                    .is_some_and(|host| host.allows_ring_identity(&descriptor.sign_key))
                    && ring.state.local_member == Some(descriptor.sign_key)
                {
                    equivalent.push(crate::LOCAL_HOST_ID.to_string());
                }
                for h in &saved {
                    let cfg = h.saved_config().expect("configured route");
                    if ring
                        .state
                        .host_members
                        .get(h.id())
                        .is_some_and(|m| saved_alias_matches(m, &descriptor.sign_key, &cfg))
                        && h.allows_ring_identity(&descriptor.sign_key)
                    {
                        equivalent.push(h.id().to_string());
                    }
                }
                let representative = equivalent
                    .first()
                    .cloned()
                    .unwrap_or_else(|| relay_id.clone());
                let presence = ring
                    .owner
                    .as_ref()
                    .map(|o| o.reachability(&descriptor))
                    .unwrap_or(Reachability::Unknown);
                if equivalent.is_empty() {
                    let is_online = presence == Reachability::Online;
                    rows.push(AvailableHost {
                        id: relay_id.clone(),
                        aliases: vec![relay_id.clone()],
                        name: descriptor.name.clone(),
                        color: None,
                        daemon_key: Some(descriptor.sign_key),
                        routes: vec![RouteKind::Relay],
                        active_route: RouteKind::Relay,
                        reachability: presence,
                    });
                    if let Some(owner) = &ring.owner {
                        if owner.authorized(&descriptor) {
                            if is_online {
                                online.insert(descriptor.sign_key);
                            }
                            desired.push(RelayDialer {
                                host: descriptor,
                                owner: owner.clone(),
                            });
                        }
                    }
                } else {
                    let mut aliases = equivalent.clone();
                    aliases.push(relay_id);
                    rows.retain(|row| row.id == representative || !equivalent.contains(&row.id));
                    if let Some(row) = rows.iter_mut().find(|row| row.id == representative) {
                        row.aliases = aliases;
                        row.daemon_key = Some(descriptor.sign_key);
                        row.routes.push(RouteKind::Relay);
                        row.reachability = presence;
                    }
                }
            }
        }
        let aliases: HashMap<_, _> = rows
            .iter()
            .flat_map(|row| {
                row.aliases.iter().map(|alias| {
                    (
                        alias.clone(),
                        HostAlias {
                            host: row.id.clone(),
                            daemon_key: row.daemon_key,
                        },
                    )
                })
            })
            .collect();
        let current = std::mem::take(&mut *self.relay.lock().unwrap());
        let mut next = Vec::new();
        let mut retained = Vec::new();
        let mut joins = Vec::new();
        for dialer in desired {
            if let Some(h) = current
                .iter()
                .find(|h| h.relay_route().is_some_and(|old| old.same_route(&dialer)))
            {
                next.push(h.clone());
                retained.push((dialer.host.sign_key, h.clone()));
            } else {
                let mut mc = (*self.mc).clone();
                mc.observer = Arc::new(OwnerRelayObserver(self.mc.observer.clone()));
                next.push(Arc::new(HostHandle::new_relay(
                    dialer,
                    Arc::new(mc),
                    self.next_gen(),
                )));
            }
        }
        for old in &current {
            if !next.iter().any(|h| Arc::ptr_eq(old, h)) {
                old.retire();
                joins.extend(old.stop_begin());
            }
        }
        // Keep only the representative's saved route running for a verified alias group.
        for h in &saved {
            if aliases
                .get(h.id())
                .is_some_and(|alias| alias.host != h.id())
            {
                joins.extend(h.stop_begin());
            } else {
                h.start();
            }
        }
        join_all(joins, Instant::now() + STOP_DEADLINE);
        let mut relay = self.relay.lock().unwrap();
        if self.shut.load(Ordering::SeqCst)
            || self.ring_generation.load(Ordering::SeqCst) != ring_generation
        {
            for host in next {
                host.retire();
                let _ = host.stop_begin();
            }
            return;
        }
        let roots = saved
            .iter()
            .chain(local.iter())
            .chain(next.iter())
            .map(|h| h.snapshot())
            .collect::<Vec<_>>();
        for h in &next {
            h.start();
        }
        // A retained handle whose Host just came Online retries now instead of waiting out
        // its backoff (its dials failed locally while the Host was offline). Only its own
        // transition counts: another Host's presence churn never bypasses its backoff. A
        // Host in the middle of an update keeps that flow's own reconnect timing (its
        // "restarting" phase stays visible).
        {
            let mut was_online = self.relay_online.lock().unwrap();
            for (key, h) in &retained {
                let status = h.status();
                if online.contains(key)
                    && !was_online.contains(key)
                    && !status.usable()
                    && status.phase.is_none()
                {
                    h.kick();
                }
            }
            *was_online = online;
        }
        *relay = next;
        *self.aliases.lock().unwrap() = aliases;
        let changed = {
            let mut available = self.available.lock().unwrap();
            let changed = *available != rows;
            *available = rows.clone();
            changed
        };
        drop(relay);
        let client = self.broker.lock().unwrap().clone();
        if let Some(client) = client {
            self.refresh_action_targets(&client);
        } else {
            let _refresh = self.action_refresh.lock().unwrap();
            self.mc
                .action_targets
                .reconcile(&self.available_hosts(), &roots);
        }
        if changed {
            self.mc.observer.available(&rows);
        }
    }

    pub fn kick_all(&self) {
        for row in self.available_hosts() {
            if let Some(access) = self.access(&row.id) {
                access.kick();
            }
        }
    }

    /// Probe only: SSH works, the platform, the installed version. Never installs or starts
    /// a Daemon.
    pub fn test(&self, cfg: &HostConfig) -> HostTestResult {
        let mut r = HostTestResult {
            ok: false,
            os: None,
            arch: None,
            triple: None,
            installed_version: None,
            error: None,
            error_hint: None,
        };
        if let Err(e) = validate_one(cfg) {
            r.error = Some(e);
            return r;
        }
        let t = self.mc.transports.for_host(cfg);
        if let Some(cmd) = cfg.daemon_override() {
            match probe_override(&*t, cmd, &self.cancel) {
                Ok(p) => {
                    r.ok = true;
                    r.installed_version = Some(p.installed.version);
                    if let (Some(os), Some(arch)) = (&p.os, &p.arch) {
                        r.triple = target_triple(os, arch).ok().map(Into::into);
                    }
                    r.os = p.os;
                    r.arch = p.arch;
                }
                Err(e) => {
                    r.error = Some(e.message);
                    r.error_hint = e.hint;
                }
            }
            return r;
        }
        let script = probe_script(&self.mc.install_dir());
        match run_probe(&*t, &script, &self.cancel) {
            Ok(p) => {
                r.installed_version = p.installed.map(|d| d.version);
                match target_triple(&p.os, &p.arch) {
                    Ok(tr) => {
                        r.ok = true;
                        r.triple = Some(tr.into());
                    }
                    Err(e) => {
                        r.error = Some(e);
                        r.error_hint = Some(crate::errors::HostErrorHint::UnsupportedPlatform);
                    }
                }
                r.os = Some(p.os);
                r.arch = Some(p.arch);
            }
            Err(e) => {
                r.error = Some(e.message);
                r.error_hint = e.hint;
            }
        }
        r
    }

    /// Stop every Host in parallel: kill each ssh, join, and return within 3 s of entry
    /// whatever else is going on (a configure in progress, a sink blocked in a delivery).
    /// No new configuration starts anything afterwards. Daemons and their Terminals keep
    /// running. Idempotent.
    pub fn shutdown(&self) {
        let deadline = Instant::now() + STOP_DEADLINE;
        self.shut.store(true, Ordering::SeqCst);
        self.cancel.cancel();
        let client = self.broker.lock().unwrap().take();
        if let Some(client) = client {
            client.stop();
        }
        let mut hosts: Vec<Arc<HostHandle>> = std::mem::take(&mut *self.hosts.lock().unwrap());
        hosts.extend(self.local.lock().unwrap().take());
        hosts.extend(std::mem::take(&mut *self.relay.lock().unwrap()));
        self.available.lock().unwrap().clear();
        self.mc.action_targets.reconcile(&[], &[]);
        self.aliases.lock().unwrap().clear();
        let mut joins = Vec::new();
        for h in &hosts {
            h.retire();
            joins.extend(h.stop_begin());
        }
        join_all(joins, deadline);
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::test_host;
    use crate::install::testutil::Fails;
    use crate::status::StatusKind;
    use crate::transport::{CommandSpec, LocalShellTransport, Transport};
    use std::sync::Condvar;

    pub struct NullObserver;
    impl Observer for NullObserver {
        fn status(&self, _: &HostStatus) {}
        fn terminals(&self, _: &str, _: &[TerminalInfo]) {}
    }

    #[test]
    fn owner_relay_and_public_observers_pass_links_on() {
        let rec = Recorder::new();
        let t = uuid::Uuid::new_v4();
        let public = crate::action_targets::PublicObserver {
            targets: Default::default(),
            inner: rec.clone(),
        };
        let owner = super::OwnerRelayObserver(Arc::new(public));
        owner.open_url("r_x", t, "https://example.com/x");
        assert_eq!(
            *rec.urls.lock().unwrap(),
            vec![("r_x".to_string(), t, "https://example.com/x".to_string())]
        );
    }

    /// Slice 4, amendment 8: the public observer passes a restart and a channel to adopt
    /// on (the Local Host's link uses it); the Relay owner's observer never does, so a Ring
    /// Host's link cannot restart this Desktop even if it got past the link's own check.
    #[test]
    fn restart_and_adopt_pass_the_public_observer_but_never_the_relay_owner() {
        use crate::release::Channel;
        let rec = Recorder::new();
        let public = Arc::new(crate::action_targets::PublicObserver {
            targets: Default::default(),
            inner: rec.clone(),
        });
        let owner = super::OwnerRelayObserver(public.clone());
        owner.desktop_restart(Some(Channel::Dev));
        owner.adopt_channel(Channel::Dev);
        assert!(rec.restarts.lock().unwrap().is_empty());
        assert!(rec.adopted.lock().unwrap().is_empty());
        public.desktop_restart(Some(Channel::Dev));
        public.adopt_channel(Channel::Stable);
        assert_eq!(*rec.restarts.lock().unwrap(), vec![Some(Channel::Dev)]);
        assert_eq!(*rec.adopted.lock().unwrap(), vec![Channel::Stable]);
    }

    #[derive(Default)]
    pub struct Recorder {
        pub st: Mutex<Vec<HostStatus>>,
        pub lists: Mutex<Vec<(String, Vec<TerminalInfo>)>>,
        pub urls: Mutex<Vec<(String, uuid::Uuid, String)>>,
        /// `desktop_restart` calls (slice 4).
        pub restarts: Mutex<Vec<Option<crate::release::Channel>>>,
        /// `adopt_channel` calls (slice 4).
        pub adopted: Mutex<Vec<crate::release::Channel>>,
        cv: Condvar,
    }

    impl Recorder {
        pub fn new() -> Arc<Recorder> {
            Arc::new(Recorder::default())
        }
        pub fn statuses(&self) -> Vec<HostStatus> {
            self.st.lock().unwrap().clone()
        }
        pub fn wait_status(&self, pred: impl Fn(&HostStatus) -> bool) -> HostStatus {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut g = self.st.lock().unwrap();
            loop {
                if let Some(s) = g.iter().find(|s| pred(s)) {
                    return s.clone();
                }
                let left = deadline.saturating_duration_since(Instant::now());
                assert!(!left.is_zero(), "no matching status in {:#?}", *g);
                g = self.cv.wait_timeout(g, left).unwrap().0;
            }
        }
    }

    impl Observer for Recorder {
        fn desktop_restart(&self, channel: Option<crate::release::Channel>) {
            self.restarts.lock().unwrap().push(channel);
            self.cv.notify_all();
        }
        fn adopt_channel(&self, channel: crate::release::Channel) {
            self.adopted.lock().unwrap().push(channel);
            self.cv.notify_all();
        }
        fn open_url(&self, host: &str, terminal: uuid::Uuid, url: &str) {
            self.urls
                .lock()
                .unwrap()
                .push((host.into(), terminal, url.into()));
            self.cv.notify_all();
        }
        fn status(&self, s: &HostStatus) {
            self.st.lock().unwrap().push(s.clone());
            self.cv.notify_all();
        }
        fn terminals(&self, host: &str, list: &[TerminalInfo]) {
            self.lists
                .lock()
                .unwrap()
                .push((host.into(), list.to_vec()));
            self.cv.notify_all();
        }
    }

    /// Every remote command runs this local script instead.
    /// Runs its script for every command, except the Daemon command Host's `selected` probe
    /// (#55), which finds no selected build.
    pub struct ScriptTransport(pub String);
    impl Transport for ScriptTransport {
        fn command(&self, remote: &str) -> CommandSpec {
            if remote.contains(crate::install::SELECTED_MARKER)
                || (self.0 == "exec sleep 1000" && remote.ends_with(" --version"))
            {
                return LocalShellTransport::default().command("exit 0");
            }
            LocalShellTransport::default().command(&self.0)
        }
        fn describe(&self) -> String {
            "script".into()
        }
    }

    pub struct ScriptFactory(pub String);
    impl TransportFactory for ScriptFactory {
        fn for_host(&self, _: &HostConfig) -> Box<dyn Transport> {
            Box::new(ScriptTransport(self.0.clone()))
        }
    }

    pub fn script_factory(s: &str) -> Arc<dyn TransportFactory> {
        Arc::new(ScriptFactory(s.into()))
    }

    pub fn test_config(observer: Arc<dyn Observer>) -> ManagerConfig {
        let mut c = ManagerConfig::new(
            "1.5.0",
            script_factory("exit 1"),
            Arc::new(Fails("no binaries in this test")),
            observer,
        );
        c.backoff_unit = Duration::from_millis(10);
        c.stable_after = Duration::from_millis(500);
        c.hello_timeout = Duration::from_secs(5);
        c
    }

    #[test]
    fn saved_alias_matches_rejects_retarget_command_and_key_changes() {
        let key = xshell_protocol::ring::DeviceKeys::generate()
            .unwrap()
            .sign_key();
        let mut cfg = test_host("h_aaaaaaaa", "old-target");
        let association = crate::ring::HostMember {
            sign_key: key,
            target: "old-target|".into(),
        };
        assert!(saved_alias_matches(&association, &key, &cfg));
        cfg.name = "same display name".into();
        cfg.ssh_target = "new-target".into();
        assert!(!saved_alias_matches(&association, &key, &cfg));
        cfg.ssh_target = "old-target".into();
        cfg.daemon_command = Some("other-command".into());
        assert!(!saved_alias_matches(&association, &key, &cfg));
        cfg.daemon_command = None;
        let replaced_key = xshell_protocol::ring::DeviceKeys::generate()
            .unwrap()
            .sign_key();
        assert!(!saved_alias_matches(&association, &replaced_key, &cfg));
    }

    #[test]
    fn configure_validates_and_diffs() {
        let rec = Recorder::new();
        let m = Manager::new(test_config(rec.clone()));
        assert!(m.configure(vec![test_host("local", "x")]).is_err());
        let a = test_host("h_aaaaaaaa", "a");
        let b = test_host("h_bbbbbbbb", "b");
        m.configure(vec![a.clone(), b.clone()]).unwrap();
        let ha = m.host("h_aaaaaaaa").unwrap();
        let gen_a = ha.status().config_generation;
        let gen_b = m.host("h_bbbbbbbb").unwrap().status().config_generation;
        assert_ne!(gen_a, gen_b);
        // Renaming keeps the running Host; retargeting replaces its configuration.
        let mut a2 = a.clone();
        a2.name = "renamed".into();
        let mut b2 = b.clone();
        b2.ssh_target = "b2".into();
        m.configure(vec![b2.clone(), a2.clone()]).unwrap();
        assert!(Arc::ptr_eq(&ha, &m.host("h_aaaaaaaa").unwrap()));
        assert_eq!(ha.saved_config().expect("configured route").name, "renamed");
        assert_eq!(ha.status().config_generation, gen_a);
        let hb = m.host("h_bbbbbbbb").unwrap();
        assert!(hb.status().config_generation > gen_b);
        assert_eq!(
            hb.saved_config().expect("configured route").ssh_target,
            "b2"
        );
        let order: Vec<String> = m.snapshot().iter().map(|s| s.status.host.clone()).collect();
        assert_eq!(order, ["h_bbbbbbbb", "h_aaaaaaaa"]);
        // Removing stops it.
        m.configure(vec![a2]).unwrap();
        assert!(m.host("h_bbbbbbbb").is_none());
        assert_eq!(m.snapshot().len(), 1);
        assert!(m.snapshot()[0].terminals.is_none());
        m.shutdown();
        m.configure(vec![b]).unwrap();
        assert!(m.snapshot().is_empty());
        let _ = StatusKind::Connected;
    }

    #[cfg(unix)]
    #[test]
    fn test_reports_probe() {
        let mut mc = test_config(Arc::new(NullObserver));
        mc.transports = script_factory(
            "echo 'Welcome'; echo 'Linux aarch64'; echo @@XSHELL@@; echo '{\"name\":\"xshelld\",\"version\":\"1.4.0\",\"protocol\":{\"min\":1,\"max\":1}}'",
        );
        let m = Manager::new(mc);
        let r = m.test(&test_host("h_aaaaaaaa", "a"));
        assert_eq!(
            r,
            HostTestResult {
                ok: true,
                os: Some("Linux".into()),
                arch: Some("aarch64".into()),
                triple: Some("aarch64-unknown-linux-musl".into()),
                installed_version: Some("1.4.0".into()),
                error: None,
                error_hint: None,
            }
        );
        let mut mc = test_config(Arc::new(NullObserver));
        mc.transports = script_factory(
            "echo 'ssh: Could not resolve hostname x: Name or service not known' >&2; exit 255",
        );
        let r = Manager::new(mc).test(&test_host("h_aaaaaaaa", "a"));
        assert!(!r.ok);
        assert_eq!(r.error_hint, Some(crate::errors::HostErrorHint::Unresolved));
    }

    /// A Daemon-command host may allow only `<cmd> --version` / `<cmd> connect` over ssh
    /// (ForceCommand): the test must send exactly `<cmd> --version`, nothing else.
    #[cfg(unix)]
    #[test]
    fn test_with_daemon_command_sends_exactly_cmd_version() {
        struct Recording(Arc<Mutex<Vec<String>>>);
        impl TransportFactory for Recording {
            fn for_host(&self, _: &HostConfig) -> Box<dyn Transport> {
                struct T(Arc<Mutex<Vec<String>>>);
                impl Transport for T {
                    fn command(&self, remote: &str) -> CommandSpec {
                        self.0.lock().unwrap().push(remote.to_string());
                        // Behave like a ForceCommand that only knows the exact form.
                        let script = if remote == "xshelld --version" {
                            r#"echo '{"name":"xshelld","version":"1.5.0","protocol":{"min":1,"max":1},"os":"Linux","arch":"x86_64"}'"#
                        } else {
                            "echo 'usage: agent <name>' >&2; exit 2"
                        };
                        LocalShellTransport::default().command(script)
                    }
                    fn describe(&self) -> String {
                        "recording".into()
                    }
                }
                Box::new(T(self.0.clone()))
            }
        }
        let sent = Arc::new(Mutex::new(Vec::new()));
        let mut mc = test_config(Arc::new(NullObserver));
        mc.transports = Arc::new(Recording(sent.clone()));
        let mut host = test_host("h_aaaaaaaa", "a");
        host.daemon_command = Some("xshelld".into());
        let r = Manager::new(mc).test(&host);
        assert_eq!(*sent.lock().unwrap(), vec!["xshelld --version".to_string()]);
        assert_eq!(
            r,
            HostTestResult {
                ok: true,
                os: Some("Linux".into()),
                arch: Some("x86_64".into()),
                triple: Some("x86_64-unknown-linux-musl".into()),
                installed_version: Some("1.5.0".into()),
                error: None,
                error_hint: None,
            }
        );
    }

    /// An older Daemon without os/arch in `--version` still passes; a refused command fails
    /// with the host's own message and the daemon-command hint.
    #[cfg(unix)]
    #[test]
    fn test_with_daemon_command_old_daemon_and_refusal() {
        let mut host = test_host("h_aaaaaaaa", "a");
        host.daemon_command = Some("xshelld".into());
        let mut mc = test_config(Arc::new(NullObserver));
        mc.transports = script_factory(
            r#"echo noise; echo '{"name":"xshelld","version":"1.4.0","protocol":{"min":1,"max":1}}'"#,
        );
        let r = Manager::new(mc).test(&host);
        assert!(r.ok);
        assert_eq!(r.installed_version.as_deref(), Some("1.4.0"));
        assert_eq!((r.os, r.arch, r.triple), (None, None, None));

        let mut mc = test_config(Arc::new(NullObserver));
        mc.transports = script_factory("echo 'usage: agent <name>' >&2; exit 2");
        let r = Manager::new(mc).test(&host);
        assert!(!r.ok);
        assert_eq!(r.error.as_deref(), Some("usage: agent <name>"));
        assert_eq!(
            r.error_hint,
            Some(crate::errors::HostErrorHint::DaemonCommandFailed)
        );
    }

    /// Picks the local script by what the remote command is for.
    #[cfg(unix)]
    struct ByPurpose {
        probe: String,
        upload: String,
        connect: String,
    }

    #[cfg(unix)]
    impl TransportFactory for ByPurpose {
        fn for_host(&self, _: &HostConfig) -> Box<dyn Transport> {
            struct T(String, String, String);
            impl Transport for T {
                fn command(&self, remote: &str) -> CommandSpec {
                    // The Daemon command `selected` probe (#55) finds nothing here.
                    let s = if remote.contains(crate::install::SELECTED_MARKER) {
                        "exit 0"
                    } else if remote.contains("@@XSHELL@@") {
                        &self.0
                    } else if remote.contains("cat >") {
                        &self.1
                    } else {
                        &self.2
                    };
                    LocalShellTransport::default().command(s)
                }
                fn describe(&self) -> String {
                    "by-purpose".into()
                }
            }
            Box::new(T(
                self.probe.clone(),
                self.upload.clone(),
                self.connect.clone(),
            ))
        }
    }

    #[cfg(unix)]
    fn shutdown_during(
        probe: &str,
        upload: &str,
        connect: &str,
        override_: bool,
        phase_ok: impl Fn(&HostStatus) -> bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let pidf = dir.path().join("pid");
        let stall = format!("echo $$ > '{}'; exec sleep 1000", pidf.display());
        let pick = |s: &str| {
            if s == "STALL" {
                stall.clone()
            } else {
                s.to_string()
            }
        };
        let rec = Recorder::new();
        let mut mc = test_config(rec.clone());
        mc.transports = Arc::new(ByPurpose {
            probe: pick(probe),
            upload: pick(upload),
            connect: pick(connect),
        });
        // Bigger than any pipe buffer: an upload to a reader that never reads stalls.
        mc.binaries = Arc::new(crate::install::testutil::Bytes(vec![0u8; 8 << 20]));
        let m = Manager::new(mc);
        let mut h = test_host("h_aaaaaaaa", "a");
        if override_ {
            h.daemon_command = Some("xd".into());
        }
        m.configure(vec![h]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let pid: i32 = loop {
            if let Some(p) = std::fs::read_to_string(&pidf)
                .ok()
                .and_then(|s| s.trim().parse().ok())
            {
                break p;
            }
            assert!(
                Instant::now() < deadline,
                "the stalling command never started"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        std::thread::sleep(Duration::from_millis(100));
        rec.wait_status(&phase_ok);
        let start = Instant::now();
        m.shutdown();
        assert!(
            start.elapsed() <= Duration::from_secs(3),
            "{:?}",
            start.elapsed()
        );
        // Reaped and gone (no zombie: kill(0) fails only once it is reaped).
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "child {pid} survived");
    }

    #[cfg(unix)]
    const PROBE_NOT_INSTALLED: &str = "echo 'Linux x86_64'; echo @@XSHELL@@";

    #[cfg(unix)]
    #[test]
    fn shutdown_during_probe() {
        shutdown_during("STALL", "exit 1", "exit 1", false, |s| {
            s.phase == Some(crate::status::Phase::Probing)
        });
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_during_upload() {
        shutdown_during(PROBE_NOT_INSTALLED, "STALL", "exit 1", false, |s| {
            s.phase == Some(crate::status::Phase::Installing)
        });
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_during_handshake() {
        shutdown_during("exit 1", "exit 1", "STALL", true, |s| {
            s.status == StatusKind::Reconnecting && s.phase.is_none()
        });
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_cancels_a_stalled_connection_test() {
        let dir = tempfile::tempdir().unwrap();
        let pidf = dir.path().join("pid");
        let mut mc = test_config(Arc::new(NullObserver));
        mc.transports = script_factory(&format!("echo $$ > '{}'; exec sleep 1000", pidf.display()));
        let m = Arc::new(Manager::new(mc));
        let m2 = m.clone();
        // An unsaved host: the probe runs outside every configured Host.
        let t = std::thread::spawn(move || m2.test(&test_host("h_cccccccc", "c")));
        let deadline = Instant::now() + Duration::from_secs(5);
        let pid: i32 = loop {
            if let Some(p) = std::fs::read_to_string(&pidf)
                .ok()
                .and_then(|s| s.trim().parse().ok())
            {
                break p;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        };
        let start = Instant::now();
        m.shutdown();
        let r = t.join().unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "{:?}",
            start.elapsed()
        );
        assert!(!r.ok);
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "probe {pid} survived");
        // And nothing runs after the shutdown.
        assert!(!m.test(&test_host("h_cccccccc", "c")).ok);
    }

    /// A Daemon command Host is offered an update (an older version) like a managed one
    /// (#55); another build of this version is just connected (D21).
    #[cfg(unix)]
    #[test]
    fn daemon_command_host_is_offered_an_update_only_when_older() {
        use crate::link::testpeer::{hello_frame, terminals_frame};
        for (daemon, want) in [
            ("1.5.0", StatusKind::Connected),
            ("1.4.0", StatusKind::UpgradePending),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let frames = dir.path().join("frames");
            let mut b = hello_frame(1, 1, daemon);
            b.extend(terminals_frame(vec![]));
            std::fs::write(&frames, b).unwrap();
            let rec = Recorder::new();
            let mut mc = test_config(rec.clone());
            mc.desktop_build = Some(xshell_protocol::build::BuildId {
                commit: "85ee920a1b2c".into(),
                dirty: None,
                time: 1,
            });
            mc.transports = script_factory(&format!("cat '{}'; sleep 0.3", frames.display()));
            let m = Manager::new(mc);
            let mut h = test_host("h_dddddddd", "d");
            h.daemon_command = Some("xd".into());
            m.configure(vec![h]).unwrap();
            let s = rec.wait_status(|s| s.status == want);
            assert_eq!(s.daemon_version.as_deref(), Some(daemon));
            assert_eq!(
                s.update_action.is_some(),
                want == StatusKind::UpgradePending,
                "{daemon}"
            );
            m.shutdown();
        }
    }

    /// The latest release is for Ring Hosts that update themselves from it: a configured Host
    /// whose Daemon offers `daemon.update-latest` keeps this Desktop's version as its update,
    /// and a new latest value emits no new status for it (nor for the Local Host).
    #[cfg(unix)]
    #[test]
    fn set_latest_release_leaves_configured_hosts_alone() {
        use crate::link::testpeer::{msg_frame, terminals_frame};
        use crate::status::{UpdateAction, UpdateSource};
        use xshell_protocol::msg::{Hello, ServerMsg};
        let dir = tempfile::tempdir().unwrap();
        let frames = dir.path().join("frames");
        let mut b = msg_frame(&ServerMsg::Hello(Hello {
            protocol: xshell_protocol::msg::ProtocolRange { min: 1, max: 1 },
            version: "1.4.0".into(),
            capabilities: vec![
                xshell_protocol::cap::DAEMON_STAGE.into(),
                xshell_protocol::cap::DAEMON_UPDATE_LATEST.into(),
            ],
            build: None,
            desktop: None,
        }));
        b.extend(terminals_frame(vec![]));
        std::fs::write(&frames, b).unwrap();
        let rec = Recorder::new();
        let mut mc = test_config(rec.clone());
        mc.desktop_build = Some(xshell_protocol::build::BuildId {
            commit: "85ee920a1b2c".into(),
            dirty: None,
            time: 1,
        });
        // The link stays up (no reconnects that would publish anyway); other commands end.
        struct Held(String);
        impl Transport for Held {
            fn command(&self, remote: &str) -> CommandSpec {
                if remote.trim_end().ends_with("connect") {
                    LocalShellTransport::default().command(&self.0)
                } else {
                    LocalShellTransport::default().command("exit 0")
                }
            }
            fn describe(&self) -> String {
                "held".into()
            }
        }
        impl TransportFactory for Held {
            fn for_host(&self, _: &HostConfig) -> Box<dyn Transport> {
                Box::new(Held(self.0.clone()))
            }
        }
        mc.transports = Arc::new(Held(format!("cat '{}'; sleep 30", frames.display())));
        let m = Manager::new(mc);
        let mut h = test_host("h_dddddddd", "d");
        h.daemon_command = Some("xd".into());
        m.configure(vec![h]).unwrap();
        let s = rec.wait_status(|s| s.status == StatusKind::UpgradePending);
        assert_eq!(
            (
                s.update_action,
                s.update_version.as_deref(),
                s.update_source
            ),
            (
                Some(UpdateAction::Update),
                Some("1.5.0"),
                Some(UpdateSource::Desktop)
            )
        );
        std::thread::sleep(Duration::from_millis(200));
        let before = rec.statuses().len();
        m.set_latest_release(semver::Version::parse("9.0.0").unwrap());
        assert_eq!(m.latest_release().unwrap().to_string(), "9.0.0");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(rec.statuses().len(), before, "{:#?}", rec.statuses());
        let now = m.host("h_dddddddd").unwrap().status();
        assert_eq!(now.status, StatusKind::UpgradePending);
        assert_eq!(now.update_source, Some(UpdateSource::Desktop));
        m.shutdown();
    }

    /// A Daemon command Host connects through the Host's selected build when the probe finds
    /// one, and through exactly `<command> connect` once it no longer does (#55).
    #[cfg(unix)]
    #[test]
    fn daemon_command_host_connects_through_the_selected_build() {
        use crate::link::testpeer::{msg_frame, terminals_frame};
        use xshell_protocol::msg::{Hello, ServerMsg};
        let dir = tempfile::tempdir().unwrap();
        let ours = xshell_protocol::build::BuildId {
            commit: "85ee920a1b2c".into(),
            dirty: None,
            time: 1,
        };
        let frames = |name: &str, build: Option<xshell_protocol::build::BuildId>| {
            let mut b = msg_frame(&ServerMsg::Hello(Hello {
                protocol: xshell_protocol::msg::ProtocolRange { min: 1, max: 1 },
                version: "1.5.0".into(),
                capabilities: vec![],
                build,
                desktop: None,
            }));
            b.extend(terminals_frame(vec![]));
            let p = dir.path().join(name);
            std::fs::write(&p, b).unwrap();
            p
        };
        let new = frames("new", Some(ours.clone()));
        let old = frames("old", None);
        let selected = dir.path().join("selected");
        std::fs::write(&selected, "").unwrap();
        struct T {
            selected: std::path::PathBuf,
            new: std::path::PathBuf,
            old: std::path::PathBuf,
            sent: Arc<Mutex<Vec<String>>>,
        }
        impl Transport for T {
            fn command(&self, remote: &str) -> CommandSpec {
                self.sent.lock().unwrap().push(remote.to_string());
                let s = if remote == "xd --version" {
                    r#"echo '{"name":"xshelld","version":"1.5.0","protocol":{"min":1,"max":1},"os":"Linux","arch":"x86_64"}'"#.into()
                } else if remote.contains(crate::install::SELECTED_MARKER) {
                    format!("cat '{}'", self.selected.display())
                } else if remote.contains("/.xshell/server/1.5.0+85ee920a1b2c/xshelld\" connect") {
                    format!("cat '{}'; sleep 0.3", self.new.display())
                } else if remote == "xd connect" {
                    format!("cat '{}'; sleep 0.3", self.old.display())
                } else {
                    "exit 1".into()
                };
                LocalShellTransport::default().command(&s)
            }
            fn describe(&self) -> String {
                "selected".into()
            }
        }
        struct F(
            std::path::PathBuf,
            std::path::PathBuf,
            std::path::PathBuf,
            Arc<Mutex<Vec<String>>>,
        );
        impl TransportFactory for F {
            fn for_host(&self, _: &HostConfig) -> Box<dyn Transport> {
                Box::new(T {
                    selected: self.0.clone(),
                    new: self.1.clone(),
                    old: self.2.clone(),
                    sent: self.3.clone(),
                })
            }
        }
        let sent = Arc::new(Mutex::new(Vec::new()));
        std::fs::write(
            &selected,
            "@@XSHELL-SELECTED@@\nselected 1.5.0+85ee920a1b2c\n@@XSHELL-OWN@@\n",
        )
        .unwrap();
        let rec = Recorder::new();
        let mut mc = test_config(rec.clone());
        mc.desktop_build = Some(ours);
        mc.transports = Arc::new(F(selected.clone(), new, old, sent.clone()));
        let m = Manager::new(mc);
        let mut h = test_host("h_dddddddd", "d");
        h.daemon_command = Some("xd".into());
        m.configure(vec![h]).unwrap();
        let s = rec.wait_status(|s| s.status == StatusKind::Connected);
        assert_eq!(
            s.daemon_build.map(|b| b.commit),
            Some("85ee920a1b2c".into())
        );
        // The selection goes away: the next connection uses the command itself.
        std::fs::write(&selected, "@@XSHELL-SELECTED@@\n").unwrap();
        rec.wait_status(|s| s.status == StatusKind::Connected && s.daemon_build.is_none());
        assert!(sent.lock().unwrap().iter().any(|c| c == "xd connect"));
        m.shutdown();
    }

    /// A simulated Windows transport, but the real supervisor/Hello adoption and public
    /// action. Slice 5, amendment 1: a Windows Daemon without owner updates is Desktop-owned
    /// with or without selected restart, and an update stages and selects nothing (its
    /// Desktop needs one manual installer run). No Windows machine is contacted.
    #[cfg(unix)]
    #[test]
    fn desktop_owned_windows_selected_capability_preserves_update_authority() {
        use crate::link::testpeer::{msg_frame, res_frame, terminals_frame};
        use crate::status::{UpdateAction, UpdateUnavailable};
        use crate::transport::sh_quote;
        use xshell_protocol::msg::{encode_msg, ClientMsg, Hello, ServerMsg};
        let dir = tempfile::tempdir().unwrap();
        let build = xshell_protocol::build::BuildId {
            commit: "85ee920a1b2c".into(),
            dirty: None,
            time: 7,
        };
        for selected in [false, true] {
            let mut caps = vec![xshell_protocol::cap::DAEMON_DESKTOP_OWNED.into()];
            if selected {
                caps.push(xshell_protocol::cap::DAEMON_UPGRADE_SELECTED.into());
            }
            let mut frames = msg_frame(&ServerMsg::Hello(Hello {
                protocol: xshell_protocol::PROTOCOL,
                version: "1.4.0".into(),
                capabilities: caps,
                build: None,
                desktop: None,
            }));
            frames.extend(terminals_frame(vec![]));
            let hello = encode_msg(
                &ClientMsg::Hello(Hello {
                    protocol: xshell_protocol::PROTOCOL,
                    version: "1.5.0".into(),
                    capabilities: xshell_protocol::CAPABILITIES
                        .iter()
                        .map(|s| s.to_string())
                        .collect(),
                    build: Some(build.clone()),
                    desktop: None,
                }),
                None,
            )
            .unwrap();
            let selected_request = encode_msg(
                &ClientMsg::DaemonUpgradeSelected {
                    version: "1.5.0".into(),
                    build: build.clone(),
                    channel: None,
                    desktop: None,
                },
                Some(1),
            )
            .unwrap();
            let sent = dir.path().join("sent");
            let received = dir.path().join("received");
            let response = dir.path().join("response");
            let staged = dir.path().join("staged");
            std::fs::write(&sent, frames).unwrap();
            std::fs::write(&response, res_frame(1, Ok(serde_json::Value::Null))).unwrap();
            let connect = format!(
                "cat {}; dd bs=1 count={} of={} 2>/dev/null; cat {}; exec sleep 1000",
                sh_quote(sent.to_str().unwrap()),
                hello.len() + selected_request.len(),
                sh_quote(received.to_str().unwrap()),
                sh_quote(response.to_str().unwrap())
            );
            struct NativeTransport {
                commands: Arc<Mutex<Vec<String>>>,
                connect: String,
                staged: String,
            }
            impl TransportFactory for NativeTransport {
                fn for_host(&self, _: &HostConfig) -> Box<dyn Transport> {
                    struct T(Arc<Mutex<Vec<String>>>, String, String);
                    impl Transport for T {
                        fn command(&self, remote: &str) -> CommandSpec {
                            self.0.lock().unwrap().push(remote.into());
                            let script = if remote == "native --version" {
                                r#"echo '{"name":"xshelld","version":"1.5.0","protocol":{"min":1,"max":1},"os":"windows","arch":"x86_64"}'"#.into()
                            } else if remote.starts_with("native stage-build ") {
                                format!("cat > {}", self.2)
                            } else {
                                assert_eq!(remote, "native connect");
                                self.1.clone()
                            };
                            LocalShellTransport::default().command(&script)
                        }
                        fn describe(&self) -> String {
                            "simulated Windows".into()
                        }
                    }
                    Box::new(T(
                        self.commands.clone(),
                        self.connect.clone(),
                        self.staged.clone(),
                    ))
                }
            }
            let commands = Arc::new(Mutex::new(Vec::new()));
            let rec = Recorder::new();
            let mut cfg = test_config(rec.clone());
            cfg.desktop_build = Some(build.clone());
            cfg.binaries = Arc::new(crate::install::testutil::Bytes(
                b"PE fixture @@XSHELL-BUILD-V1:85ee920a1b2c:7@@".to_vec(),
            ));
            cfg.transports = Arc::new(NativeTransport {
                commands: commands.clone(),
                connect,
                staged: sh_quote(staged.to_str().unwrap()),
            });
            let manager = Manager::new(cfg);
            let mut config = test_host("h_aaaaaaaa", "windows-target");
            config.daemon_command = Some("native".into());
            manager.configure(vec![config]).unwrap();
            let status = rec.wait_status(|s| s.status == StatusKind::UpgradePending);
            assert_eq!(status.daemon_build, None, "explicit unknown-build fixture");
            assert_eq!(status.update_action, Some(UpdateAction::Update));
            assert_eq!(
                status.update_unavailable,
                Some(UpdateUnavailable::DesktopOwned)
            );
            let before = commands.lock().unwrap().len();
            let (tx, rx) = std::sync::mpsc::channel();
            manager
                .host("h_aaaaaaaa")
                .unwrap()
                .upgrade(Box::new(move |r| {
                    tx.send(r).unwrap();
                }));
            let result = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(result.unwrap_err().code, crate::HostErrorCode::Invalid);
            assert_eq!(commands.lock().unwrap().len(), before);
            assert!(!staged.exists(), "nothing staged (selected={selected})");
            let bytes = std::fs::read(&received).unwrap_or_default();
            assert!(
                !bytes
                    .windows(selected_request.len())
                    .any(|w| w == selected_request.as_slice()),
                "no selected restart requested"
            );
            assert!(!commands
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.contains("kill") || c.contains("sh -c") || c.contains("/selected")));
            manager.shutdown();
        }
    }

    /// A Daemon that completes the handshake and hangs up at once, every time.
    #[cfg(unix)]
    #[test]
    fn flapping_connection_goes_offline() {
        use crate::link::testpeer::{hello_frame, terminals_frame};
        let dir = tempfile::tempdir().unwrap();
        let frames = dir.path().join("frames");
        let mut b = hello_frame(1, 1, "1.5.0");
        b.extend(terminals_frame(vec![]));
        std::fs::write(&frames, b).unwrap();
        let rec = Recorder::new();
        let mut mc = test_config(rec.clone());
        mc.transports = script_factory(&format!("cat '{}'; sleep 0.05", frames.display()));
        mc.stable_after = Duration::from_secs(10);
        let m = Manager::new(mc);
        let mut h = test_host("h_dddddddd", "d");
        h.daemon_command = Some("xd".into());
        m.configure(vec![h]).unwrap();
        let s = rec.wait_status(|s| s.status == StatusKind::Offline);
        assert!(s.next_retry_at.is_some());
        let connected = rec
            .statuses()
            .iter()
            .filter(|s| s.status == StatusKind::Connected)
            .count();
        assert!(connected >= 3, "it did connect each time ({connected})");
        m.shutdown();
    }

    /// A scripted Daemon on a local socket: every connection gets `greeting`, then either
    /// stays open until the Desktop hangs up or is hung up on shortly.
    #[cfg(unix)]
    struct SocketPeer {
        path: std::path::PathBuf,
        accepts: Arc<std::sync::atomic::AtomicUsize>,
        _dir: tempfile::TempDir,
    }

    #[cfg(unix)]
    fn socket_peer(greeting: Vec<u8>, hang_up: bool) -> SocketPeer {
        use std::io::{Read, Write};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.sock");
        let l = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = accepts.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { return };
                n.fetch_add(1, Ordering::SeqCst);
                let _ = s.write_all(&greeting);
                std::thread::spawn(move || {
                    if hang_up {
                        std::thread::sleep(Duration::from_millis(50));
                        return;
                    }
                    let mut buf = [0u8; 4096];
                    while matches!(s.read(&mut buf), Ok(n) if n > 0) {}
                });
            }
        });
        SocketPeer {
            path,
            accepts,
            _dir: dir,
        }
    }

    #[cfg(unix)]
    fn greeting(min: u32, max: u32) -> Vec<u8> {
        use crate::link::testpeer::{hello_frame, terminals_frame};
        let mut b = hello_frame(min, max, "1.5.0");
        b.extend(terminals_frame(vec![]));
        b
    }

    /// Hosts whose target is `sock` are dialed directly; every transport command (of any
    /// Host) is recorded and fails.
    #[cfg(unix)]
    struct DirectFactory {
        path: std::path::PathBuf,
        sent: Arc<Mutex<Vec<String>>>,
    }

    #[cfg(unix)]
    impl TransportFactory for DirectFactory {
        fn for_host(&self, _: &HostConfig) -> Box<dyn Transport> {
            struct T(Arc<Mutex<Vec<String>>>);
            impl Transport for T {
                fn command(&self, remote: &str) -> CommandSpec {
                    self.0.lock().unwrap().push(remote.to_string());
                    LocalShellTransport::default().command("exit 1")
                }
                fn describe(&self) -> String {
                    "recording".into()
                }
            }
            Box::new(T(self.sent.clone()))
        }

        fn direct(&self, cfg: &HostConfig) -> Option<Box<dyn crate::dial::Dialer>> {
            (cfg.ssh_target == "sock").then(|| {
                Box::new(crate::dial::UnixSocketDialer {
                    path: self.path.clone(),
                }) as Box<dyn crate::dial::Dialer>
            })
        }
    }

    #[cfg(unix)]
    fn direct_manager(peer: &SocketPeer, rec: Arc<Recorder>) -> (Manager, Arc<Mutex<Vec<String>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let mut mc = test_config(rec);
        mc.transports = Arc::new(DirectFactory {
            path: peer.path.clone(),
            sent: sent.clone(),
        });
        (Manager::new(mc), sent)
    }

    #[cfg(unix)]
    #[test]
    fn direct_host_connects_without_probe_or_install() {
        let peer = socket_peer(greeting(1, 1), false);
        let rec = Recorder::new();
        let (m, sent) = direct_manager(&peer, rec.clone());
        m.configure(vec![test_host("h_aaaaaaaa", "sock")]).unwrap();
        rec.wait_status(|s| s.status == StatusKind::Connected);
        let phases: Vec<_> = rec.statuses().iter().filter_map(|s| s.phase).collect();
        assert!(
            !phases.iter().any(|p| matches!(
                p,
                crate::status::Phase::Probing | crate::status::Phase::Installing
            )),
            "{phases:?}"
        );
        assert_eq!(m.host("h_aaaaaaaa").unwrap().child_pid(), None);
        assert!(
            sent.lock().unwrap().is_empty(),
            "{:?}",
            sent.lock().unwrap()
        );
        m.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn direct_host_reconnects_after_peer_hangup() {
        let peer = socket_peer(greeting(1, 1), true);
        let rec = Recorder::new();
        let (m, _) = direct_manager(&peer, rec.clone());
        m.configure(vec![test_host("h_aaaaaaaa", "sock")]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let kinds: Vec<StatusKind> = rec.statuses().iter().map(|s| s.status).collect();
            let first = kinds.iter().position(|k| *k == StatusKind::Connected);
            let again = first.and_then(|i| {
                let r = kinds[i..]
                    .iter()
                    .position(|k| *k == StatusKind::Reconnecting)?;
                kinds[i + r..]
                    .iter()
                    .position(|k| *k == StatusKind::Connected)
            });
            if again.is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "{kinds:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(peer.accepts.load(Ordering::SeqCst) >= 2);
        m.shutdown();
    }

    #[cfg(unix)]
    fn upgrade_is_refused_without_script(m: &Manager, rec: &Recorder, sent: &Mutex<Vec<String>>) {
        rec.wait_status(|s| s.status == StatusKind::Incompatible && s.next_retry_at.is_some());
        let before = sent.lock().unwrap().len();
        let (w, rx) = crate::link::testpeer::slot();
        m.host("h_aaaaaaaa").unwrap().upgrade(w);
        let r = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            r.unwrap_err().code,
            crate::errors::HostErrorCode::Incompatible
        );
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            sent.lock().unwrap().len(),
            before,
            "{:?}",
            sent.lock().unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn direct_host_upgrade_kill_sends_no_script() {
        let peer = socket_peer(greeting(2, 3), false);
        let rec = Recorder::new();
        let (m, sent) = direct_manager(&peer, rec.clone());
        m.configure(vec![test_host("h_aaaaaaaa", "sock")]).unwrap();
        upgrade_is_refused_without_script(&m, &rec, &sent);
        assert!(sent.lock().unwrap().is_empty());
        m.shutdown();
    }

    /// The direct mode follows the configuration: a Host retargeted from a command to a
    /// socket is refused the kill script too.
    #[cfg(unix)]
    #[test]
    fn retargeted_direct_host_upgrade_kill_sends_no_script() {
        let peer = socket_peer(greeting(2, 3), false);
        let rec = Recorder::new();
        let (m, sent) = direct_manager(&peer, rec.clone());
        let mut h = test_host("h_aaaaaaaa", "x");
        h.daemon_command = Some("xd".into());
        m.configure(vec![h.clone()]).unwrap();
        rec.wait_status(|s| s.next_retry_at.is_some());
        assert!(
            !sent.lock().unwrap().is_empty(),
            "the command Host ran nothing"
        );
        h.ssh_target = "sock".into();
        h.daemon_command = None;
        m.configure(vec![h]).unwrap();
        upgrade_is_refused_without_script(&m, &rec, &sent);
        m.shutdown();
    }

    /// A direct dialer whose upgradable flag the test flips.
    #[cfg(unix)]
    struct FlagDialer {
        path: std::path::PathBuf,
        on: Arc<std::sync::atomic::AtomicBool>,
        stops: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[cfg(unix)]
    impl crate::dial::Dialer for FlagDialer {
        fn dial(&self, c: &crate::CancelToken) -> Result<crate::Dialed, crate::DialError> {
            crate::dial::UnixSocketDialer {
                path: self.path.clone(),
            }
            .dial(c)
        }
        fn describe(&self) -> String {
            "flag".into()
        }
        fn upgradable(&self) -> bool {
            self.on.load(Ordering::SeqCst)
        }
        fn stop_incompatible(
            &self,
            _: &crate::CancelToken,
        ) -> Option<Result<(), crate::HostError>> {
            self.upgradable().then(|| {
                self.stops.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    #[cfg(unix)]
    struct FlagFactory(
        std::path::PathBuf,
        Arc<std::sync::atomic::AtomicBool>,
        Arc<std::sync::atomic::AtomicUsize>,
    );

    #[cfg(unix)]
    impl TransportFactory for FlagFactory {
        fn for_host(&self, _: &HostConfig) -> Box<dyn Transport> {
            Box::new(LocalShellTransport::default())
        }
        fn direct(&self, _: &HostConfig) -> Option<Box<dyn crate::dial::Dialer>> {
            Some(Box::new(FlagDialer {
                path: self.0.clone(),
                on: self.1.clone(),
                stops: self.2.clone(),
            }))
        }
    }

    /// An older direct Daemon is upgrade pending exactly while its dialer says it may be
    /// upgraded, read anew on every connection of the same supervisor.
    #[cfg(unix)]
    #[test]
    fn direct_upgradable_reports_pending() {
        use crate::link::testpeer::{hello_frame, terminals_frame};
        let mut older = hello_frame(1, 1, "1.4.0");
        older.extend(terminals_frame(vec![]));
        let peer = socket_peer(older, true);
        let on = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let rec = Recorder::new();
        let mut mc = test_config(rec.clone());
        mc.transports = Arc::new(FlagFactory(
            peer.path.clone(),
            on.clone(),
            Default::default(),
        ));
        mc.stable_after = Duration::ZERO;
        let m = Manager::new(mc);
        m.configure(vec![test_host("h_aaaaaaaa", "sock")]).unwrap();
        let count = || rec.statuses().len();
        rec.wait_status(|s| s.status == StatusKind::Connected);
        assert!(!rec
            .statuses()
            .iter()
            .any(|s| s.status == StatusKind::UpgradePending));
        on.store(true, Ordering::SeqCst);
        let from = count();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !rec.statuses()[from..]
            .iter()
            .any(|s| s.status == StatusKind::UpgradePending)
        {
            assert!(Instant::now() < deadline, "never upgrade pending");
            std::thread::sleep(Duration::from_millis(10));
        }
        on.store(false, Ordering::SeqCst);
        // Settle: the next connections are plain again.
        std::thread::sleep(Duration::from_millis(200));
        let from = count();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !rec.statuses()[from..]
            .iter()
            .any(|s| s.status == StatusKind::Connected)
        {
            assert!(Instant::now() < deadline, "still upgrade pending");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!rec.statuses()[from..]
            .iter()
            .any(|s| s.status == StatusKind::UpgradePending));
        m.shutdown();
    }

    /// "Upgrade now" on an incompatible direct Host asks its dialer to stop the Daemon when
    /// the dialer may upgrade it, and is refused otherwise, never running a script.
    #[cfg(unix)]
    #[test]
    fn direct_upgradable_incompatible_upgrade_stops_through_dialer() {
        let peer = socket_peer(crate::link::testpeer::hello_frame(2, 3, "1.4.0"), false);
        let on = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rec = Recorder::new();
        let mut mc = test_config(rec.clone());
        mc.transports = Arc::new(FlagFactory(peer.path.clone(), on.clone(), stops.clone()));
        let m = Manager::new(mc);
        m.configure(vec![test_host("h_aaaaaaaa", "sock")]).unwrap();
        rec.wait_status(|s| s.status == StatusKind::Incompatible);
        let up = || {
            let (w, rx) = crate::link::testpeer::slot();
            m.host("h_aaaaaaaa").unwrap().upgrade(w);
            rx.recv_timeout(Duration::from_secs(5)).unwrap()
        };
        let e = up().unwrap_err();
        assert_eq!(e.code, crate::errors::HostErrorCode::Incompatible);
        assert_eq!(stops.load(Ordering::SeqCst), 0);
        assert_eq!(m.host("h_aaaaaaaa").unwrap().status().phase, None);
        on.store(true, Ordering::SeqCst);
        up().unwrap();
        assert_eq!(stops.load(Ordering::SeqCst), 1);
        m.shutdown();
    }

    /// A real supervisor handshake boundary, with an explicitly controlled old-to-new
    /// peer transition. RPC updates acknowledge before closing; direct stops expose the
    /// successor while their return is still held by the test.
    #[cfg(unix)]
    fn completion_peer(
        initial: Vec<u8>,
        successor: Vec<u8>,
        ready: Arc<std::sync::atomic::AtomicBool>,
    ) -> SocketPeer {
        use std::io::Write;
        use xshell_protocol::frame::{read_frame, Frame, MAX_FRAME_LEN};
        use xshell_protocol::msg::{decode_inbound, ClientMsg};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("completion.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = accepts.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                count.fetch_add(1, Ordering::SeqCst);
                stream
                    .write_all(if ready.load(Ordering::SeqCst) {
                        &successor
                    } else {
                        &initial
                    })
                    .unwrap();
                let ready = ready.clone();
                std::thread::spawn(move || {
                    while let Ok(Some(Frame::Json(bytes))) = read_frame(&mut stream, MAX_FRAME_LEN)
                    {
                        let request = decode_inbound(&bytes).unwrap();
                        if request.msg == ClientMsg::DaemonUpgrade {
                            ready.store(true, Ordering::SeqCst);
                            stream
                                .write_all(&crate::link::testpeer::res_frame(
                                    request.id.unwrap(),
                                    Ok(serde_json::Value::Null),
                                ))
                                .unwrap();
                            return;
                        }
                    }
                });
            }
        });
        SocketPeer {
            path,
            accepts,
            _dir: dir,
        }
    }

    #[cfg(unix)]
    fn exact_successor(build: &xshell_protocol::build::BuildId) -> Vec<u8> {
        use crate::link::testpeer::{msg_frame, terminals_frame};
        use xshell_protocol::msg::{Hello, ProtocolRange, ServerMsg};
        let mut bytes = msg_frame(&ServerMsg::Hello(Hello {
            protocol: ProtocolRange { min: 1, max: 1 },
            version: "1.5.0".into(),
            capabilities: vec![],
            build: Some(build.clone()),
            desktop: None,
        }));
        bytes.extend(terminals_frame(vec![]));
        bytes
    }

    #[cfg(unix)]
    fn assert_update_completed(host: &crate::HostHandle) {
        let state = host.sh.lock();
        assert_eq!(state.status.phase, None);
        assert!(!state.upgrading && !state.upgrade_expect);
        assert_eq!(state.upgrade_operation, None);
        assert!(state.upgrade_deadline.is_none());
        assert!(state.upgrade_complete_deadline.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn accepted_mode_switch_completes_when_gui_successor_is_not_upgradable() {
        let build = xshell_protocol::build::BuildId {
            commit: "85ee920a1b2c".into(),
            dirty: None,
            time: 7,
        };
        let peer = completion_peer(greeting(1, 1), exact_successor(&build), Default::default());
        let on = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let rec = Recorder::new();
        let mut config = test_config(rec.clone());
        config.desktop_build = Some(build);
        config.transports = Arc::new(FlagFactory(
            peer.path.clone(),
            on.clone(),
            Default::default(),
        ));
        let manager = Manager::new(config);
        manager.set_local(local_host());
        let first = rec.wait_status(|s| s.usable());
        let host = manager.host(crate::LOCAL_HOST_ID).unwrap();
        // LocalDaemon::switch does this before restart_for_mode, not after adoption.
        on.store(false, Ordering::SeqCst);
        let (waiter, reply) = crate::link::testpeer::slot();
        host.restart_for_mode(waiter);
        reply.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        rec.wait_status(|s| s.usable() && s.link_generation > first.link_generation);
        assert_update_completed(&host);
        manager.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn successful_direct_stop_reconciles_successor_adopted_before_stop_returns() {
        use std::sync::mpsc;
        struct HeldStop {
            path: std::path::PathBuf,
            ready: Arc<std::sync::atomic::AtomicBool>,
            started: mpsc::Sender<()>,
            release: Mutex<mpsc::Receiver<()>>,
        }
        struct HeldDialer(Arc<HeldStop>);
        impl crate::dial::Dialer for HeldDialer {
            fn dial(&self, cancel: &crate::CancelToken) -> Result<crate::Dialed, crate::DialError> {
                crate::dial::UnixSocketDialer {
                    path: self.0.path.clone(),
                }
                .dial(cancel)
            }
            fn describe(&self) -> String {
                "held direct stop".into()
            }
            fn upgradable(&self) -> bool {
                true
            }
            fn stop_incompatible(
                &self,
                _: &crate::CancelToken,
            ) -> Option<Result<(), crate::HostError>> {
                self.0.ready.store(true, Ordering::SeqCst);
                self.0.started.send(()).unwrap();
                self.0
                    .release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
                Some(Ok(()))
            }
        }
        struct HeldFactory(Arc<HeldStop>);
        impl TransportFactory for HeldFactory {
            fn for_host(&self, _: &HostConfig) -> Box<dyn Transport> {
                Box::new(LocalShellTransport::default())
            }
            fn direct(&self, _: &HostConfig) -> Option<Box<dyn crate::dial::Dialer>> {
                Some(Box::new(HeldDialer(self.0.clone())))
            }
        }
        let build = xshell_protocol::build::BuildId {
            commit: "85ee920a1b2c".into(),
            dirty: None,
            time: 7,
        };
        let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let peer = completion_peer(
            crate::link::testpeer::hello_frame(2, 3, "1.4.0"),
            exact_successor(&build),
            ready.clone(),
        );
        let (started, on_stop) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let rec = Recorder::new();
        let mut config = test_config(rec.clone());
        config.desktop_build = Some(build);
        config.transports = Arc::new(HeldFactory(Arc::new(HeldStop {
            path: peer.path.clone(),
            ready,
            started,
            release: Mutex::new(wait),
        })));
        let manager = Manager::new(config);
        manager
            .configure(vec![test_host("h_aaaaaaaa", "sock")])
            .unwrap();
        rec.wait_status(|s| s.status == StatusKind::Incompatible);
        let host = manager.host("h_aaaaaaaa").unwrap();
        let old_generation = host.link_generation();
        let (waiter, reply) = crate::link::testpeer::slot();
        host.upgrade(waiter);
        on_stop.recv_timeout(Duration::from_secs(5)).unwrap();
        host.kick();
        rec.wait_status(|s| s.usable() && s.link_generation > old_generation);
        {
            let state = host.sh.lock();
            assert!(state.upgrading);
            assert!(!state.upgrade_expect);
            assert!(
                state.upgrade_complete_deadline.is_none(),
                "deadline must not precede successful stop return"
            );
        }
        release.send(()).unwrap();
        reply.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        assert_update_completed(&host);
        manager.shutdown();
    }

    #[cfg(unix)]
    fn local_host() -> HostConfig {
        test_host(crate::LOCAL_HOST_ID, "sock")
    }

    /// A Daemon with `daemon.update-machine` that reports an installed xshell app, records
    /// each `daemon.desktop-register`, answers it with a channel to adopt, then pushes
    /// `desktop.restart`. Right after its greeting it pushes a forged `desktop.restart` that
    /// no registration preceded.
    /// `(path, version, channel)` of each registration a peer received.
    #[cfg(unix)]
    type Registrations = Arc<Mutex<Vec<(String, String, String)>>>;

    #[cfg(unix)]
    fn registering_peer() -> (SocketPeer, Registrations) {
        use crate::link::testpeer::{msg_frame, res_frame, terminals_frame};
        use std::io::Write;
        use xshell_protocol::frame::{read_frame, Frame, MAX_FRAME_LEN};
        use xshell_protocol::msg::{decode_inbound, ClientMsg, Hello, ProtocolRange, ServerMsg};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.sock");
        let l = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let registered: Registrations = Arc::default();
        let (n, reg) = (accepts.clone(), registered.clone());
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { return };
                n.fetch_add(1, Ordering::SeqCst);
                let mut b = msg_frame(&ServerMsg::Hello(Hello {
                    protocol: ProtocolRange { min: 1, max: 1 },
                    version: "1.5.0".into(),
                    capabilities: vec![xshell_protocol::cap::DAEMON_UPDATE_MACHINE.into()],
                    build: None,
                    desktop: Some("1.4.0".into()),
                }));
                b.extend(terminals_frame(vec![]));
                b.extend(msg_frame(&ServerMsg::DesktopRestart {
                    channel: Some("stable".into()),
                }));
                let _ = s.write_all(&b);
                let reg = reg.clone();
                std::thread::spawn(move || {
                    while let Ok(Some(Frame::Json(bytes))) = read_frame(&mut s, MAX_FRAME_LEN) {
                        let Ok(r) = decode_inbound(&bytes) else {
                            continue;
                        };
                        if let ClientMsg::DaemonDesktopRegister {
                            path,
                            version,
                            channel,
                        } = r.msg
                        {
                            reg.lock().unwrap().push((path, version, channel));
                            let mut b = res_frame(
                                r.id.unwrap(),
                                Ok(serde_json::json!({"adoptChannel": "dev", "restart": false})),
                            );
                            b.extend(msg_frame(&ServerMsg::DesktopRestart {
                                channel: Some("dev".into()),
                            }));
                            let _ = s.write_all(&b);
                        }
                    }
                });
            }
        });
        (
            SocketPeer {
                path,
                accepts,
                _dir: dir,
            },
            registered,
        )
    }

    #[cfg(unix)]
    fn app_manager(peer: &SocketPeer, rec: Arc<Recorder>) -> Manager {
        let mut mc = test_config(rec);
        mc.transports = Arc::new(DirectFactory {
            path: peer.path.clone(),
            sent: Default::default(),
        });
        mc.desktop_install = Some(installed_app());
        Manager::new(mc)
    }

    #[cfg(unix)]
    fn installed_app() -> crate::desktop_reg::DesktopInstall {
        crate::desktop_reg::DesktopInstall {
            path: "/home/u/.xshell/bin/xshell.AppImage".into(),
            version: "1.5.0".into(),
            file: (1, 2),
        }
    }

    #[cfg(unix)]
    fn wait_for(what: &str, f: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !f() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Slice 4, amendment 8: on the Local Host link this Desktop registers its AppImage, is
    /// told the channel to adopt, and hears `desktop.restart` only after its registration
    /// was accepted on that link; the forged push before it is ignored. The installed app's
    /// version from the hello reaches the status.
    #[cfg(unix)]
    #[test]
    fn local_host_registers_the_app_and_hears_only_its_own_restart() {
        use crate::release::Channel;
        let (peer, registered) = registering_peer();
        let rec = Recorder::new();
        let m = app_manager(&peer, rec.clone());
        m.set_local(local_host());
        let st = rec.wait_status(|s| s.host == "local" && s.usable());
        assert_eq!(st.installed_desktop_version.as_deref(), Some("1.4.0"));
        wait_for("a restart", || !rec.restarts.lock().unwrap().is_empty());
        assert_eq!(
            *registered.lock().unwrap(),
            vec![(
                "/home/u/.xshell/bin/xshell.AppImage".to_string(),
                "1.5.0".to_string(),
                "stable".to_string()
            )]
        );
        assert_eq!(*rec.adopted.lock().unwrap(), vec![Channel::Dev]);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(*rec.restarts.lock().unwrap(), vec![Some(Channel::Dev)]);
        m.shutdown();
    }

    /// Amendment 8: another Host's link (here a configured route to the same kind of
    /// Daemon) never registers this Desktop, and its `desktop.restart` is ignored.
    #[cfg(unix)]
    #[test]
    fn another_hosts_link_never_registers_or_restarts_this_desktop() {
        let (peer, registered) = registering_peer();
        let rec = Recorder::new();
        let m = app_manager(&peer, rec.clone());
        m.configure(vec![test_host("h_aaaaaaaa", "sock")]).unwrap();
        let st = rec.wait_status(|s| s.host == "h_aaaaaaaa" && s.usable());
        assert_eq!(st.installed_desktop_version.as_deref(), Some("1.4.0"));
        std::thread::sleep(Duration::from_millis(300));
        assert!(registered.lock().unwrap().is_empty());
        assert!(rec.restarts.lock().unwrap().is_empty());
        assert!(rec.adopted.lock().unwrap().is_empty());
        m.shutdown();
    }

    /// The Local Host is outside the configured list: `configure` neither lists nor stops it.
    #[cfg(unix)]
    #[test]
    fn local_host_survives_configure() {
        let peer = socket_peer(greeting(1, 1), false);
        let rec = Recorder::new();
        let (m, _) = direct_manager(&peer, rec.clone());
        m.set_local(local_host());
        rec.wait_status(|s| s.host == "local" && s.status == StatusKind::Connected);
        let local = m.host("local").unwrap();
        m.configure(vec![test_host("h_aaaaaaaa", "sock")]).unwrap();
        m.configure(vec![]).unwrap();
        assert!(Arc::ptr_eq(&local, &m.host("local").unwrap()));
        assert_eq!(local.status().status, StatusKind::Connected);
        // The frontend can never configure it.
        assert!(m.configure(vec![local_host()]).is_err());
        // Set once.
        m.set_local(test_host(crate::LOCAL_HOST_ID, "elsewhere"));
        assert_eq!(
            m.host("local")
                .unwrap()
                .saved_config()
                .expect("configured route")
                .ssh_target,
            "sock"
        );
        m.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn local_host_in_snapshot_and_lookup() {
        let peer = socket_peer(greeting(1, 1), false);
        let rec = Recorder::new();
        let (m, _) = direct_manager(&peer, rec.clone());
        assert!(m.host("local").is_none());
        m.configure(vec![test_host("h_aaaaaaaa", "sock")]).unwrap();
        m.set_local(local_host());
        let order: Vec<String> = m.snapshot().iter().map(|s| s.status.host.clone()).collect();
        assert_eq!(order, ["local", "h_aaaaaaaa"]);
        assert_eq!(m.host("local").unwrap().id(), "local");
        assert!(m.host("h_aaaaaaaa").is_some());
        m.kick_all();
        m.shutdown();
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_stops_local() {
        let peer = socket_peer(greeting(1, 1), false);
        let rec = Recorder::new();
        let (m, _) = direct_manager(&peer, rec.clone());
        m.set_local(local_host());
        rec.wait_status(|s| s.host == "local" && s.status == StatusKind::Connected);
        let t0 = Instant::now();
        m.shutdown();
        assert!(t0.elapsed() < STOP_DEADLINE + Duration::from_millis(500));
        assert!(m.host("local").is_none());
        assert!(m.snapshot().is_empty());
        // Nothing starts it again.
        m.set_local(local_host());
        assert!(m.host("local").is_none());
    }

    /// A direct Host whose Daemon (a socket peer) runs this version from an unknown build:
    /// every connection greets without a build; a `daemon.upgrade` is recorded, then the
    /// connection drops as the old Daemon would. The dialer records `select_build`.
    #[cfg(unix)]
    struct ReplacePeer {
        path: std::path::PathBuf,
        events: Arc<Mutex<Vec<String>>>,
        select: Arc<Mutex<Result<(), String>>>,
        _dir: tempfile::TempDir,
    }

    #[cfg(unix)]
    fn replace_peer() -> ReplacePeer {
        use std::io::{Read, Write};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.sock");
        let l = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let ev = events.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { return };
                let _ = s.write_all(&{
                    use crate::link::testpeer::{hello_frame, terminals_frame};
                    let mut b = hello_frame(1, 1, "1.4.0");
                    b.extend(terminals_frame(vec![]));
                    b
                });
                let ev = ev.clone();
                std::thread::spawn(move || {
                    let mut seen = Vec::new();
                    let mut buf = [0u8; 4096];
                    const ASK: &[u8] = br#","t":"daemon.upgrade"}"#;
                    while let Ok(n @ 1..) = s.read(&mut buf) {
                        seen.extend_from_slice(&buf[..n]);
                        let Some(end) = seen.windows(ASK.len()).position(|w| w == ASK) else {
                            continue;
                        };
                        // `{"id":N,"t":"daemon.upgrade"}`: acknowledge, then exit.
                        let start = seen[..end].iter().rposition(|b| *b == b':').unwrap() + 1;
                        let id: u64 = std::str::from_utf8(&seen[start..end])
                            .unwrap()
                            .parse()
                            .unwrap();
                        ev.lock().unwrap().push("upgrade".to_string());
                        let _ = s.write_all(&crate::link::testpeer::res_frame(
                            id,
                            Ok(serde_json::Value::Null),
                        ));
                        std::thread::sleep(Duration::from_millis(20));
                        return;
                    }
                });
            }
        });
        ReplacePeer {
            path,
            events,
            select: Arc::new(Mutex::new(Ok(()))),
            _dir: dir,
        }
    }

    #[cfg(unix)]
    struct SelectingDialer {
        path: std::path::PathBuf,
        events: Arc<Mutex<Vec<String>>>,
        select: Arc<Mutex<Result<(), String>>>,
    }

    #[cfg(unix)]
    impl crate::dial::Dialer for SelectingDialer {
        fn dial(&self, c: &crate::CancelToken) -> Result<crate::Dialed, crate::DialError> {
            crate::dial::UnixSocketDialer {
                path: self.path.clone(),
            }
            .dial(c)
        }
        fn describe(&self) -> String {
            "selecting".into()
        }
        fn upgradable(&self) -> bool {
            true
        }
        fn select_build(&self, dir: &str) -> Option<Result<(), String>> {
            self.events.lock().unwrap().push(format!("select {dir}"));
            Some(self.select.lock().unwrap().clone())
        }
    }

    #[cfg(unix)]
    struct SelectingFactory(
        std::path::PathBuf,
        Arc<Mutex<Vec<String>>>,
        Arc<Mutex<Result<(), String>>>,
    );

    #[cfg(unix)]
    impl TransportFactory for SelectingFactory {
        fn for_host(&self, _: &HostConfig) -> Box<dyn Transport> {
            Box::new(LocalShellTransport::default())
        }
        fn direct(&self, _: &HostConfig) -> Option<Box<dyn crate::dial::Dialer>> {
            Some(Box::new(SelectingDialer {
                path: self.0.clone(),
                events: self.1.clone(),
                select: self.2.clone(),
            }))
        }
    }

    #[cfg(unix)]
    fn replace_manager(peer: &ReplacePeer, rec: Arc<Recorder>) -> Manager {
        let mut mc = test_config(rec);
        mc.desktop_build = Some(xshell_protocol::build::BuildId {
            commit: "85ee920a1b2c".into(),
            dirty: None,
            time: 1,
        });
        mc.transports = Arc::new(SelectingFactory(
            peer.path.clone(),
            peer.events.clone(),
            peer.select.clone(),
        ));
        mc.stable_after = Duration::ZERO;
        let m = Manager::new(mc);
        m.configure(vec![test_host("h_aaaaaaaa", "sock")]).unwrap();
        m
    }

    /// An update selects this Desktop's build before it asks the Daemon to exit (C1). When
    /// the Daemon that comes back still runs the older version (another Desktop's connector
    /// won the restart), the Host stays outdated with the reason, and the update can be
    /// repeated (C4).
    #[cfg(unix)]
    #[test]
    fn update_selects_first_and_reports_a_lost_race() {
        let peer = replace_peer();
        let rec = Recorder::new();
        let m = replace_manager(&peer, rec.clone());
        let s = rec.wait_status(|s| s.status == StatusKind::UpgradePending);
        assert!(s.usable());
        assert_eq!(s.daemon_build, None);
        assert!(s.last_error.is_none());
        let from = rec.statuses().len();
        let (w, rx) = crate::link::testpeer::slot();
        m.host("h_aaaaaaaa").unwrap().upgrade(w);
        rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let after = loop {
            let got = rec.statuses()[from..]
                .iter()
                .find(|s| s.status == StatusKind::UpgradePending && s.last_error.is_some())
                .cloned();
            if let Some(s) = got {
                break s;
            }
            assert!(Instant::now() < deadline, "{:#?}", &rec.statuses()[from..]);
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(
            *peer.events.lock().unwrap(),
            ["select 1.5.0+85ee920a1b2c", "upgrade"]
        );
        assert_eq!(
            after.last_error.as_deref(),
            Some("xshelld 1.4.0 is still running after the upgrade to 1.5.0")
        );
        assert_eq!(after.phase, None);
        // Retryable.
        let (w, rx) = crate::link::testpeer::slot();
        m.host("h_aaaaaaaa").unwrap().upgrade(w);
        rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
        assert_eq!(peer.events.lock().unwrap().len(), 4);
        m.shutdown();
    }

    /// A refused selection (a stale bundled xshelld, say) ends the update before the Daemon
    /// is asked to exit, and the reason shows on the still usable Host.
    #[cfg(unix)]
    #[test]
    fn refused_selection_stops_nothing() {
        let peer = replace_peer();
        *peer.select.lock().unwrap() = Err("the bundled xshelld is stale".into());
        let rec = Recorder::new();
        let m = replace_manager(&peer, rec.clone());
        rec.wait_status(|s| s.status == StatusKind::UpgradePending);
        let (w, rx) = crate::link::testpeer::slot();
        m.host("h_aaaaaaaa").unwrap().upgrade(w);
        let e = rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap_err();
        assert_eq!(e.message, "the bundled xshelld is stale");
        let s =
            rec.wait_status(|s| s.last_error.as_deref() == Some("the bundled xshelld is stale"));
        assert_eq!(
            s.status,
            StatusKind::UpgradePending,
            "{:#?}",
            rec.statuses()
        );
        assert_eq!(s.phase, None);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(*peer.events.lock().unwrap(), ["select 1.5.0+85ee920a1b2c"]);
        m.shutdown();
    }
    /// A `daemon.desktop` that arrives before the link is adopted (here: before the first
    /// list; over the Relay also during the platform probe) is not overwritten by the
    /// value the hello carried.
    #[cfg(unix)]
    #[test]
    fn installed_app_pushed_before_adoption_is_kept() {
        use crate::link::testpeer::{msg_frame, terminals_frame};
        use xshell_protocol::msg::{Hello, ProtocolRange, ServerMsg};
        let mut greeting = msg_frame(&ServerMsg::Hello(Hello {
            protocol: ProtocolRange { min: 1, max: 1 },
            version: "1.5.0".into(),
            capabilities: vec![xshell_protocol::cap::DAEMON_UPDATE_MACHINE.into()],
            build: None,
            desktop: None,
        }));
        greeting.extend(msg_frame(&ServerMsg::DaemonDesktop {
            version: Some("1.4.0".into()),
        }));
        greeting.extend(terminals_frame(vec![]));
        let peer = socket_peer(greeting, false);
        let rec = Recorder::new();
        let (m, _) = direct_manager(&peer, rec.clone());
        m.configure(vec![test_host("h_aaaaaaaa", "sock")]).unwrap();
        let s = rec.wait_status(|s| s.usable());
        assert_eq!(s.installed_desktop_version.as_deref(), Some("1.4.0"));
        m.shutdown();
    }

    /// Slice 5: how the scripted owner Daemon answers `daemon.update-latest`.
    #[cfg(unix)]
    #[derive(Clone, Copy, PartialEq)]
    enum OwnerMode {
        Ready,
        Unreachable,
        NoBuild,
    }

    /// A Windows Daemon whose owning Desktop updates the machine (slice 5), version 1.5.0
    /// until a `daemon.update-commit` arrives; then it hangs up and greets as 1.6.0. Every
    /// request is recorded.
    #[cfg(unix)]
    fn owner_peer(
        mode: OwnerMode,
    ) -> (SocketPeer, Arc<Mutex<Vec<xshell_protocol::msg::ClientMsg>>>) {
        use crate::link::testpeer::{msg_frame, res_frame, terminals_frame};
        use std::io::Write;
        use xshell_protocol::frame::{read_frame, Frame, MAX_FRAME_LEN};
        use xshell_protocol::msg::{decode_inbound, ClientMsg, Hello, ProtocolRange, ServerMsg};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.sock");
        let l = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let log: Arc<Mutex<Vec<ClientMsg>>> = Arc::default();
        let updated = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (n, log2) = (accepts.clone(), log.clone());
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { return };
                n.fetch_add(1, Ordering::SeqCst);
                let version = if updated.load(Ordering::SeqCst) {
                    "1.6.0"
                } else {
                    "1.5.0"
                };
                let mut b = msg_frame(&ServerMsg::Hello(Hello {
                    protocol: ProtocolRange { min: 1, max: 1 },
                    version: version.into(),
                    capabilities: vec![
                        xshell_protocol::cap::DAEMON_DESKTOP_OWNED.into(),
                        xshell_protocol::cap::DAEMON_UPDATE_MACHINE.into(),
                        xshell_protocol::cap::DAEMON_UPDATE_CHANNEL.into(),
                    ],
                    build: None,
                    desktop: Some(version.into()),
                }));
                b.extend(terminals_frame(vec![]));
                let _ = s.write_all(&b);
                let (log, updated) = (log2.clone(), updated.clone());
                std::thread::spawn(move || {
                    let op = uuid::Uuid::new_v4();
                    while let Ok(Some(Frame::Json(bytes))) = read_frame(&mut s, MAX_FRAME_LEN) {
                        let Ok(r) = decode_inbound(&bytes) else {
                            continue;
                        };
                        log.lock().unwrap().push(r.msg.clone());
                        let Some(id) = r.id else { continue };
                        let answer = match &r.msg {
                            ClientMsg::DaemonUpdateLatest { .. } => match mode {
                                OwnerMode::Ready => Ok(serde_json::json!({
                                    "current": false, "version": "1.6.0", "owner": true, "op": op})),
                                OwnerMode::Unreachable => {
                                    Err(xshell_protocol::msg::UPDATE_LATEST_UNREACHABLE.to_string())
                                }
                                OwnerMode::NoBuild => {
                                    Err(xshell_protocol::msg::UPDATE_LATEST_NO_BUILD.to_string())
                                }
                            },
                            ClientMsg::DaemonUpdateInfo => Ok(serde_json::json!({
                                "target": "x86_64-pc-windows-msvc", "maxBytes": 1 << 26,
                                "maxChunk": 1 << 20, "desktopMaxBytes": 1 << 28})),
                            ClientMsg::DaemonStageBegin { .. } => {
                                Ok(serde_json::json!({"stage": op, "installed": false}))
                            }
                            ClientMsg::DaemonStageChunk { offset, data, .. } => {
                                use base64::Engine;
                                let len = base64::engine::general_purpose::STANDARD
                                    .decode(data)
                                    .unwrap()
                                    .len() as u64;
                                Ok(serde_json::json!({"received": offset + len}))
                            }
                            ClientMsg::DaemonStageCommit { .. } => Ok(serde_json::json!({
                                "dir": "1.6.0", "owner": true, "op": op})),
                            ClientMsg::DaemonUpdateCommit { .. } => Ok(serde_json::Value::Null),
                            _ => Ok(serde_json::Value::Null),
                        };
                        let commit = matches!(r.msg, ClientMsg::DaemonUpdateCommit { .. });
                        let _ = s.write_all(&res_frame(id, answer));
                        if commit {
                            // The owning Desktop installs and exits: the Daemon goes too.
                            updated.store(true, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(50));
                            let _ = s.shutdown(std::net::Shutdown::Both);
                            return;
                        }
                    }
                });
            }
        });
        (
            SocketPeer {
                path,
                accepts,
                _dir: dir,
            },
            log,
        )
    }

    /// The installer the scripted release server serves, signed for 1.6.0 with `key`.
    #[cfg(unix)]
    struct InstallerSource {
        bytes: Vec<u8>,
        signature: String,
        fetched: std::sync::atomic::AtomicUsize,
    }

    #[cfg(unix)]
    impl crate::release::ReleaseSource for InstallerSource {
        fn fetch(
            &self,
            _: &semver::Version,
            _: &str,
            _: &crate::CancelToken,
        ) -> Result<crate::release::ReleaseDownload, crate::release::ReleaseFetchError> {
            Err(crate::release::ReleaseFetchError::Failed(
                "no Daemon builds".into(),
            ))
        }
        fn has_build(&self, _: &semver::Version, _: &str) -> Result<bool, String> {
            Ok(false)
        }
        fn fetch_desktop(
            &self,
            _release: &xshell_release::LatestDesktop,
            _cancel: &crate::CancelToken,
        ) -> Result<crate::release::DesktopDownload, crate::release::ReleaseFetchError> {
            self.fetched.fetch_add(1, Ordering::SeqCst);
            Ok(crate::release::DesktopDownload {
                bytes: self.bytes.clone(),
                signature: self.signature.clone(),
            })
        }
    }

    #[cfg(unix)]
    fn owner_manager(
        peer: &SocketPeer,
        rec: Arc<Recorder>,
        tampered: bool,
    ) -> (Manager, Arc<InstallerSource>) {
        let key = xshell_release::test_sign::keygen();
        let bytes = b"MZ\x90\0installer 1.6.0".to_vec();
        let signature = key.sign_with_comment(
            &bytes,
            "timestamp:1\tfile:xshell-windows-x86_64-setup.exe\tversion:1.6.0",
        );
        let mut served = bytes.clone();
        if tampered {
            *served.last_mut().unwrap() ^= 1;
        }
        let source = Arc::new(InstallerSource {
            bytes: served,
            signature,
            fetched: Default::default(),
        });
        let mut mc = test_config(rec);
        mc.transports = Arc::new(DirectFactory {
            path: peer.path.clone(),
            sent: Default::default(),
        });
        mc.update_key = key.public_b64();
        mc.releases = source.clone();
        let m = Manager::new(mc);
        m.set_release_channel(crate::release::Channel::Dev);
        // The dev manifest lists no Windows installer: the stable one is offered on dev.
        m.set_latest_windows(
            crate::release::Channel::Stable,
            Some(xshell_release::LatestDesktop {
                version: semver::Version::parse("1.6.0").unwrap(),
                url: "http://127.0.0.1:9/setup.exe".into(),
                signature: "unused".into(),
            }),
        );
        (m, source)
    }

    #[cfg(unix)]
    fn upgrade_now(host: &crate::HostHandle) -> Result<serde_json::Value, crate::HostError> {
        let (waiter, reply) = crate::link::testpeer::slot();
        host.upgrade(waiter);
        reply.recv_timeout(Duration::from_secs(10)).unwrap()
    }

    /// Slice 5: an owner machine is offered its channel's installer (with the app), asked
    /// once, committed with the operation and version it answered, and done when it is back
    /// on that version (no build is known or compared).
    #[cfg(unix)]
    #[test]
    fn owner_machine_update_commits_and_settles_on_the_version() {
        use xshell_protocol::msg::ClientMsg;
        let (peer, log) = owner_peer(OwnerMode::Ready);
        let rec = Recorder::new();
        let (m, source) = owner_manager(&peer, rec.clone(), false);
        m.configure(vec![test_host("h_aaaaaaaa", "sock")]).unwrap();
        let s = rec.wait_status(|s| s.usable() && s.update_version.is_some());
        assert_eq!(s.update_version.as_deref(), Some("1.6.0"));
        assert!(s.update_includes_desktop);
        assert_eq!(s.update_unavailable, None);
        let host = m.host("h_aaaaaaaa").unwrap();
        upgrade_now(&host).unwrap();
        rec.wait_status(|s| s.daemon_version.as_deref() == Some("1.6.0") && s.phase.is_none());
        assert_update_completed(&host);
        assert_eq!(host.sh.lock().status.last_error, None);
        let log = log.lock().unwrap().clone();
        let latest: Vec<_> = log
            .iter()
            .filter_map(|m| match m {
                ClientMsg::DaemonUpdateLatest { channel, machine } => {
                    Some((channel.clone(), *machine))
                }
                _ => None,
            })
            .collect();
        assert_eq!(latest, vec![(Some("dev".to_string()), true)]);
        assert!(log.iter().any(|m| matches!(m,
            ClientMsg::DaemonUpdateCommit { version, .. } if version == "1.6.0")));
        assert!(!log
            .iter()
            .any(|m| matches!(m, ClientMsg::DaemonStageBegin { .. })));
        assert_eq!(source.fetched.load(Ordering::SeqCst), 0);
        m.shutdown();
    }

    /// D13 on Windows: the machine cannot reach the release server; this Desktop downloads
    /// the installer, verifies it and stages it (`windows-installer`, with the channel), then
    /// commits the operation the stage answered.
    #[cfg(unix)]
    #[test]
    fn owner_machine_unreachable_gets_the_installer_from_here() {
        use xshell_protocol::msg::{ClientMsg, StageArtefact};
        let (peer, log) = owner_peer(OwnerMode::Unreachable);
        let rec = Recorder::new();
        let (m, source) = owner_manager(&peer, rec.clone(), false);
        m.configure(vec![test_host("h_aaaaaaaa", "sock")]).unwrap();
        rec.wait_status(|s| s.usable() && s.update_version.is_some());
        let host = m.host("h_aaaaaaaa").unwrap();
        upgrade_now(&host).unwrap();
        rec.wait_status(|s| s.daemon_version.as_deref() == Some("1.6.0") && s.phase.is_none());
        assert_eq!(source.fetched.load(Ordering::SeqCst), 1);
        let log = log.lock().unwrap().clone();
        assert!(log.iter().any(|m| matches!(m, ClientMsg::DaemonStageBegin {
            artefact: Some(StageArtefact::WindowsInstaller), channel: Some(c), version, .. }
            if c == "dev" && version == "1.6.0")));
        assert!(log
            .iter()
            .any(|m| matches!(m, ClientMsg::DaemonUpdateCommit { .. })));
        m.shutdown();
    }

    /// A tampered installer is never sent; "no build" fetches nothing.
    #[cfg(unix)]
    #[test]
    fn owner_machine_failures_send_nothing() {
        use xshell_protocol::msg::ClientMsg;
        for (mode, tampered, fetched, text) in [
            (OwnerMode::Unreachable, true, 1, "Couldn’t verify"),
            (OwnerMode::NoBuild, false, 0, "cannot update this type"),
        ] {
            let (peer, log) = owner_peer(mode);
            let rec = Recorder::new();
            let (m, source) = owner_manager(&peer, rec.clone(), tampered);
            m.configure(vec![test_host("h_aaaaaaaa", "sock")]).unwrap();
            rec.wait_status(|s| s.usable() && s.update_version.is_some());
            let host = m.host("h_aaaaaaaa").unwrap();
            let e = upgrade_now(&host).unwrap_err();
            assert!(e.message.contains(text), "{}", e.message);
            assert_eq!(source.fetched.load(Ordering::SeqCst), fetched);
            let log = log.lock().unwrap().clone();
            assert!(!log.iter().any(|m| matches!(
                m,
                ClientMsg::DaemonStageBegin { .. } | ClientMsg::DaemonUpdateCommit { .. }
            )));
            m.shutdown();
        }
    }
}

#[cfg(test)]
mod sync_lookup_tests {
    use super::*;
    use crate::config::test_host;
    use crate::manager::tests::{test_config, NullObserver};
    use xshell_protocol::ring::{DeviceKeys, Member, Role, RosterChain, SignedRoster};
    #[test]
    fn revoked_saved_association_suppresses_sync_without_disabling_independent_direct_access() {
        let m = Manager::new(test_config(Arc::new(NullObserver)));
        let mut cfg = test_host("h_abcdefgh", "original");
        m.configure(vec![cfg.clone()]).unwrap();
        let keys = Arc::new(DeviceKeys::generate().unwrap());
        let daemon = DeviceKeys::generate().unwrap();
        let first = SignedRoster::genesis(
            keys.as_ref(),
            keys.noise_key(),
            "Desktop",
            "ws://127.0.0.1:9",
            1,
        )
        .unwrap();
        let joined = first
            .next(keys.as_ref(), 2, |r| {
                r.add(Member::new(
                    "Host",
                    Role::Daemon,
                    daemon.sign_key(),
                    daemon.noise_key(),
                    2,
                ));
            })
            .unwrap();
        let removed = joined
            .next(keys.as_ref(), 3, |r| {
                r.remove(&daemon.sign_key());
            })
            .unwrap();
        let state = crate::ring::store::RingState {
            keys,
            chain: RosterChain::from_chain(vec![first, joined, removed]).unwrap(),
            local_member: None,
            farewells: Vec::new(),
            held_relays: Default::default(),
            host_members: std::collections::BTreeMap::from([(
                cfg.id.clone(),
                crate::ring::HostMember {
                    sign_key: daemon.sign_key(),
                    target: crate::ring::sync::target_of(&cfg),
                },
            )]),
        };
        m.set_ring_hosts(Some(RingHosts { state, owner: None }));
        assert!(m.sync_host(&cfg.id).is_none());
        assert!(matches!(
            m.access(&cfg.id),
            Some(crate::HostAccess::Direct(_))
        ));
        assert!(m.host(&cfg.id).is_some());
        cfg.ssh_target = "independently-retargeted".into();
        m.configure(vec![cfg.clone()]).unwrap();
        assert!(m.sync_host(&cfg.id).is_some());
        m.shutdown();
    }

    /// Sol F2: a removal's lease counts from before the question and never outlasts the
    /// Daemon's deadline; an answer without one admits nothing.
    #[test]
    fn ring_admin_lease_is_bounded_by_the_deadline() {
        let asked = Instant::now();
        let far = asked + Duration::from_secs(60);
        let v = serde_json::json!({ "leaseMs": 1500 });
        assert_eq!(
            super::lease_end(asked, &v, far).unwrap(),
            asked + Duration::from_millis(1500)
        );
        let near = asked + Duration::from_millis(200);
        assert_eq!(super::lease_end(asked, &v, near).unwrap(), near);
        let e = super::lease_end(asked, &serde_json::Value::Null, far).unwrap_err();
        assert!(e.starts_with("expired"), "{e}");
    }
}
