#![cfg(target_os = "linux")]
//! A Desktop updates a Ring Host over the Relay (S4; ADR-0019, ADR-0022): no SSH, no
//! configured route. Production workerd, a real Desktop Manager and a real `xshelld` process
//! on the Host; the new build is this test binary with another commit (and version) stamped
//! in (see `ring_update.rs`), signed with this test process's throwaway key. The Host
//! downloads the release itself; when it cannot reach the release server, the Desktop
//! downloads the signed build and sends it over the link (D13).
mod common;
#[path = "desktop/workerd.rs"]
#[allow(dead_code)]
mod workerd;
use common::get_stub::{sign, test_public_key, GetStub};
use common::{alive, bin, closed_get_url, TestHome};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;
use workerd::Relay;
use xshell_hostlink::ring::adoption::{AdoptionOutcome, CreateDecision};
use xshell_hostlink::ring::companion_ipc::CompanionClient;
use xshell_hostlink::ring::hosts::{relay_host_id, AvailableHost};
use xshell_hostlink::ring::{
    DesktopRing, DesktopRingConfig, PairingEvent, PairingFlow, PairingObserver, RingObserver,
    RingView,
};
use xshell_hostlink::status::RouteUpdateUnavailable;
use xshell_hostlink::{
    BinarySource, CancelToken, Channel, Fetched, HostConfig, HostError, HostHandle, HostStatus,
    Manager, ManagerConfig, Observer, ReleaseDownload, ReleaseFetchError, ReleaseSource, TermSink,
    Transport, TransportFactory, Wanted,
};
use xshell_protocol::build::{install_dir_name, BuildId};
use xshell_protocol::msg::{OpenSpec, TerminalInfo};
use xshell_protocol::ring::{RosterChain, SignKey};
use xshelld::server::{Config, Server, ServerHandle};

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// A Daemon from before `daemon.update-latest` (1.6.0-rjw.3), as far as a Desktop can tell.
const RJW3: (&str, &str) = ("XSHELLD_TEST_HIDE_CAPABILITIES", "daemon.update-latest");
const WAIT: Duration = Duration::from_secs(30);

fn own_build() -> BuildId {
    xshell_protocol::build::parse_stamp(env!("XSHELL_BUILDINFO_STAMP"))
        .unwrap()
        .expect("tests run from a git checkout")
}

fn stripped() -> &'static Path {
    static P: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        let m = fs::metadata(bin()).unwrap();
        let mtime = m
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let out = PathBuf::from(format!("/tmp/xd-stripped-{}-{mtime}", m.len()));
        if out.is_file() {
            return out;
        }
        let tmp = PathBuf::from(format!("{}.{}.tmp", out.display(), std::process::id()));
        assert!(Command::new("strip")
            .arg("-o")
            .arg(&tmp)
            .arg(bin())
            .status()
            .expect("strip (binutils) is required")
            .success());
        fs::rename(&tmp, &out).unwrap();
        out
    })
}

fn patched(commit: &str) -> (Vec<u8>, BuildId) {
    let mut bytes = fs::read(stripped()).unwrap();
    let own = own_build();
    let marker = b"@@XSHELL-BUILD-V1:";
    let mut i = 0;
    while let Some(at) = bytes[i..].windows(marker.len()).position(|w| w == marker) {
        let start = i + at + marker.len();
        bytes[start..start + 12].copy_from_slice(commit.as_bytes());
        i = start + 12;
    }
    (
        bytes,
        BuildId {
            commit: commit.into(),
            ..own
        },
    )
}

/// A version newer than this build's and of the same length, so it can replace this build's
/// version in the binary: its last digit plus one, or, when that digit is 9, the patch number
/// plus one (`1.6.0-rjw.9` -> `1.6.1-rjw.9`).
fn next_version() -> String {
    let last = VERSION.chars().last().unwrap();
    let d = last.to_digit(10).expect("the version ends in a digit");
    if d < 9 {
        return format!("{}{}", &VERSION[..VERSION.len() - 1], d + 1);
    }
    let core_end = VERSION.find(['-', '+']).unwrap_or(VERSION.len());
    let patch_at = VERSION[..core_end].rfind('.').expect("major.minor.patch") + 1;
    let patch = &VERSION[patch_at..core_end];
    let p: u32 = patch.parse().expect("a numeric patch");
    let next = (p + 1).to_string();
    assert_eq!(
        next.len(),
        patch.len(),
        "next_version: {VERSION}: no newer version of the same length"
    );
    let v = format!("{}{}{}", &VERSION[..patch_at], next, &VERSION[core_end..]);
    assert!(semver::Version::parse(&v).unwrap() > semver::Version::parse(VERSION).unwrap());
    v
}

/// The release a Ring Host downloads: [`patched`] with every occurrence of this build's
/// version replaced by [`next_version`], checked through its own `--version`.
fn released(commit: &str) -> (Vec<u8>, BuildId, String) {
    released_as(commit, &next_version())
}

/// [`released`] as version `next` (of this version's length).
fn released_as(commit: &str, next: &str) -> (Vec<u8>, BuildId, String) {
    let (mut bytes, build) = patched(commit);
    let next = next.to_string();
    assert_eq!(next.len(), VERSION.len());
    let (from, to) = (VERSION.as_bytes(), next.as_bytes());
    let mut i = 0;
    let mut n = 0;
    while let Some(at) = bytes[i..].windows(from.len()).position(|w| w == from) {
        let start = i + at;
        bytes[start..start + to.len()].copy_from_slice(to);
        i = start + to.len();
        n += 1;
    }
    assert!(n > 0, "no version string in the build");
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("xshelld");
    fs::write(&p, &bytes).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
    let mut c = Command::new(&p);
    c.arg("--version").stdout(Stdio::piped());
    let out = common::spawn_retrying(&mut c)
        .unwrap()
        .wait_with_output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["version"], serde_json::json!(next), "{v}");
    assert_eq!(v["build"]["commit"], serde_json::json!(commit), "{v}");
    (bytes, build, next)
}

fn triple() -> &'static str {
    xshell_protocol::build::host_triple("Linux", std::env::consts::ARCH).unwrap()
}

/// A Desktop's build source that must never be asked: a release update sends no bytes.
struct NoFetch;
impl BinarySource for NoFetch {
    fn fetch(&self, w: &Wanted, _: &CancelToken) -> Result<Fetched, String> {
        panic!("a release update must not fetch this Desktop's build ({w:?})")
    }
}

/// The Desktop's release source (D13): builds by (version, target). Unreachable (every
/// fetch fails, every question unanswered) until [`TestReleases::reachable`]; a build it
/// does not hold is "not found" then.
#[derive(Default)]
struct TestReleases {
    builds: Mutex<std::collections::HashMap<(String, String), ReleaseDownload>>,
    /// xshell app builds by version (slice 4).
    desktops: Mutex<std::collections::HashMap<String, xshell_hostlink::release::DesktopDownload>>,
    /// Targets a version has, as the Desktop asks for them (without downloading).
    targets: Mutex<std::collections::HashMap<(String, String), bool>>,
    reachable: std::sync::atomic::AtomicBool,
    fetches: Mutex<Vec<String>>,
}

impl TestReleases {
    fn reachable(&self) {
        self.reachable
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// `bytes` as `version`'s build for `triple`, with `signature` (`None`: signed with the
    /// test key).
    fn add(&self, version: &str, triple: &str, bytes: &[u8], signature: Option<String>) {
        use sha2::Digest;
        self.reachable();
        self.builds.lock().unwrap().insert(
            (version.into(), triple.into()),
            ReleaseDownload {
                bytes: bytes.to_vec(),
                sha256: format!("{:x}", sha2::Sha256::digest(bytes)),
                signature: signature.unwrap_or_else(|| sign(bytes)),
            },
        );
    }

    /// What the Desktop learns when it asks whether `version` has a build for `triple`.
    fn has(&self, version: &str, triple: &str, has: bool) {
        self.targets
            .lock()
            .unwrap()
            .insert((version.into(), triple.into()), has);
    }

    fn fetches(&self) -> Vec<String> {
        self.fetches.lock().unwrap().clone()
    }

    /// `bytes` as the xshell app of `version`, with `signature`.
    fn add_desktop(&self, version: &str, bytes: &[u8], signature: String) {
        self.reachable();
        self.desktops.lock().unwrap().insert(
            version.into(),
            xshell_hostlink::release::DesktopDownload {
                bytes: bytes.to_vec(),
                signature,
            },
        );
    }
}

impl ReleaseSource for TestReleases {
    fn fetch(
        &self,
        version: &semver::Version,
        triple: &str,
        _: &CancelToken,
    ) -> Result<ReleaseDownload, ReleaseFetchError> {
        self.fetches
            .lock()
            .unwrap()
            .push(format!("{version} {triple}"));
        if !self.reachable.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(ReleaseFetchError::Failed("unreachable".into()));
        }
        self.builds
            .lock()
            .unwrap()
            .get(&(version.to_string(), triple.to_string()))
            .cloned()
            .ok_or_else(|| ReleaseFetchError::NotFound(format!("{version} {triple}")))
    }

    fn fetch_desktop(
        &self,
        release: &xshell_release::LatestDesktop,
        _: &CancelToken,
    ) -> Result<xshell_hostlink::release::DesktopDownload, ReleaseFetchError> {
        self.fetches
            .lock()
            .unwrap()
            .push(format!("desktop {}", release.version));
        if !self.reachable.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(ReleaseFetchError::Failed("unreachable".into()));
        }
        self.desktops
            .lock()
            .unwrap()
            .get(&release.version.to_string())
            .cloned()
            .ok_or_else(|| ReleaseFetchError::NotFound(format!("desktop {}", release.version)))
    }

    fn has_build(&self, version: &semver::Version, triple: &str) -> Result<bool, String> {
        let key = (version.to_string(), triple.to_string());
        if let Some(b) = self.targets.lock().unwrap().get(&key) {
            return Ok(*b);
        }
        Ok(self.builds.lock().unwrap().contains_key(&key))
    }
}

struct NoSsh;
impl TransportFactory for NoSsh {
    fn for_host(&self, _: &HostConfig) -> Box<dyn Transport> {
        panic!("a Ring Host update must not construct an SSH transport")
    }
    fn direct(&self, _: &HostConfig) -> Option<Box<dyn xshell_hostlink::Dialer>> {
        panic!("a Ring Host update must not probe a configured route")
    }
}

#[derive(Default)]
struct Events(Mutex<Vec<HostStatus>>);
impl Observer for Events {
    fn status(&self, s: &HostStatus) {
        self.0.lock().unwrap().push(s.clone());
    }
    fn terminals(&self, _: &str, _: &[TerminalInfo]) {}
    fn available(&self, _: &[AvailableHost]) {}
}
struct Quiet;
impl RingObserver for Quiet {
    fn changed(&self, _: &RingView) {}
}
impl PairingObserver for Quiet {
    fn pairing(&self, _: PairingFlow, _: &PairingEvent) {}
}

fn wait(what: &str, f: impl Fn() -> bool) {
    let until = Instant::now() + WAIT;
    while !f() {
        assert!(Instant::now() < until, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn reply<T: Send + 'static>(
    send: impl FnOnce(Box<dyn FnOnce(Result<T, HostError>) + Send>),
) -> Result<T, HostError> {
    let (tx, rx) = std::sync::mpsc::channel();
    send(Box::new(move |r| {
        let _ = tx.send(r);
    }));
    rx.recv_timeout(Duration::from_secs(120)).unwrap()
}

#[derive(Default)]
struct Sink(Mutex<Vec<u8>>);
impl TermSink for Sink {
    fn data(&self, b: &[u8]) -> bool {
        self.0.lock().unwrap().extend_from_slice(b);
        true
    }
    fn exit(&self, _: i32, _: u64) {}
}

/// A Desktop with its own in-process Daemon: `version`/`build` is what it sends.
struct Desktop {
    _daemon: ServerHandle,
    ring: Arc<DesktopRing>,
    manager: Arc<Manager>,
    events: Arc<Events>,
    releases: Arc<TestReleases>,
    _home: TestHome,
}

impl Desktop {
    /// A Desktop of this version from another build; it never sends its own build.
    fn new(relay: &Relay) -> Desktop {
        let build = BuildId {
            commit: "bbbbbbbbbbbb".into(),
            ..own_build()
        };
        Self::versioned(relay, VERSION, build, Arc::new(NoFetch))
    }

    /// A Desktop of another version than this build's (its own Daemon stays this build).
    fn versioned(
        relay: &Relay,
        version: &str,
        build: BuildId,
        source: Arc<dyn BinarySource>,
    ) -> Desktop {
        let home = TestHome::new();
        let mut cfg = Config::new(home.home(), home.paths());
        // Never the real release server.
        cfg.get_base = closed_get_url();
        cfg.ring_backoff_unit = Duration::from_millis(10);
        let daemon = Server::start(cfg).unwrap();
        let mut rc = DesktopRingConfig::new(home.root().join("desktop"), "desk".into());
        rc.default_relay_url = relay.url();
        rc.owner_retry = Duration::from_millis(20);
        rc.backoff_unit = Duration::from_millis(10);
        let ring = DesktopRing::open(rc, Arc::new(Quiet));
        let events = Arc::new(Events::default());
        let releases = Arc::new(TestReleases::default());
        let mut mc = ManagerConfig::new(version, Arc::new(NoSsh), source, events.clone());
        mc.desktop_build = Some(build);
        mc.releases = releases.clone();
        mc.update_key = test_public_key();
        mc.backoff_unit = Duration::from_millis(20);
        let manager = Arc::new(Manager::new(mc));
        ring.attach_manager(&manager).unwrap();
        let companion =
            CompanionClient::for_store(daemon.companion_endpoint().unwrap().parent().unwrap())
                .unwrap();
        ring.register_companion(&companion).unwrap();
        match ring
            .create_computer(&companion, |p, lease| {
                Ok(CreateDecision::Confirm(lease.confirm(&p.proposal_hash)?))
            })
            .unwrap()
        {
            AdoptionOutcome::Installed { .. } => {}
            _ => panic!("Create not installed"),
        }
        Desktop {
            _daemon: daemon,
            ring,
            manager,
            events,
            releases,
            _home: home,
        }
    }

    fn host(&self, key: SignKey) -> Arc<HostHandle> {
        let id = relay_host_id(&key);
        wait("Ring Host usable", || {
            self.manager.host(&id).is_some_and(|h| h.status().usable())
        });
        self.manager.host(&id).unwrap()
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.ring.quit();
        self.manager.shutdown();
    }
}

/// A machine whose Daemon is a real process of this build, joined to the Desktop's Ring.
struct Machine {
    h: TestHome,
    child: Option<Child>,
    ring: Option<Arc<DesktopRing>>,
}

impl Machine {
    /// `serve` from this home's installed copy of this build. `XSHELL_GET_URL` is a closed
    /// local port unless `env` names a stub.
    fn spawn(h: &TestHome, env: &[(&str, &str)]) -> Child {
        let own = install_dir_name(VERSION, Some(&own_build()));
        let exe = xshell_core::server::server_root(&h.home())
            .join(&own)
            .join("xshelld");
        let mut c = Command::new(&exe);
        c.arg("serve")
            .arg("--interactive-env")
            .env("HOME", h.home())
            .env("XDG_RUNTIME_DIR", h.run())
            .env("XSHELLD_LOGIN_ENV", "0")
            .env("XSHELL_SERVICE_MECHANISM", "none")
            .env("XSHELLD_TEST_TRIAL_SETTLE_MS", "800")
            .env("XSHELLD_TEST_TRIAL_TERM_MS", "1000")
            .env("XSHELL_GET_URL", closed_get_url())
            .env_remove("XSHELLD_IDLE_TIMEOUT_MS")
            .env_remove("XSHELLD_HOME")
            .env_remove("XSHELLD_SOCKET")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (k, v) in env {
            c.env(k, v);
        }
        let child = common::spawn_retrying(&mut c).unwrap();
        common::connect_socket(&h.paths().socket);
        child
    }

    /// End this machine's Daemon and start it again with `env` (another build, as far as
    /// a Desktop can tell, when `env` hides capabilities).
    fn restart(&mut self, env: &[(&str, &str)]) {
        if let Some(mut c) = self.child.take() {
            unsafe { libc::kill(c.id() as i32, libc::SIGTERM) };
            let _ = c.wait();
        }
        self.child = Some(Self::spawn(&self.h, env));
    }

    fn start(relay: &Relay, desktop: &Desktop, env: &[(&str, &str)]) -> (Machine, SignKey) {
        let h = TestHome::new();
        let own = install_dir_name(VERSION, Some(&own_build()));
        xshell_hostlink::install::install_local(stripped(), &h.home(), &own).unwrap();
        let child = Self::spawn(&h, env);
        let store = xshell_core::local_ipc::canonical_store(&h.paths().ring_dir).unwrap();
        let endpoint = xshell_core::local_ipc::companion_endpoint(&store).unwrap();
        wait("companion endpoint", || endpoint.exists());
        let companion = CompanionClient::for_store(endpoint.parent().unwrap()).unwrap();
        let mut rc = DesktopRingConfig::new(h.root().join("desktop"), "box".into());
        rc.default_relay_url = relay.url();
        rc.owner_retry = Duration::from_millis(20);
        rc.backoff_unit = Duration::from_millis(10);
        let ring = DesktopRing::open(rc, Arc::new(Quiet));
        ring.register_companion(&companion).unwrap();
        let offer = ring.begin_join(&companion).unwrap();
        let code = offer.code.clone();
        let chain: RosterChain = std::thread::scope(|scope| {
            let approval = scope.spawn(|| desktop.ring.approve_device_code(&code));
            let result = offer.wait().unwrap();
            approval.join().unwrap().unwrap();
            match result {
                AdoptionOutcome::Installed { chain, .. } => chain,
                _ => panic!("Join not installed"),
            }
        });
        let _ = chain;
        // This machine's Daemon key, from the Daemon itself.
        let mut c = common::Client::connect(&h.paths().socket);
        c.hello(common::range(1, 1));
        let id = c
            .request(&xshell_protocol::msg::ClientMsg::RingIdentity)
            .unwrap();
        let key = SignKey::parse(id["signKey"].as_str().unwrap()).unwrap();
        (
            Machine {
                h,
                child: Some(child),
                ring: Some(ring),
            },
            key,
        )
    }

    fn pid(&self) -> i32 {
        self.child.as_ref().unwrap().id() as i32
    }

    fn installed(&self, dir: &str) -> PathBuf {
        xshell_core::server::server_root(&self.h.home())
            .join(dir)
            .join("xshelld")
    }

    fn trial_closed(&self) -> bool {
        let root = xshell_core::server::server_root(&self.h.home());
        !root.join("trial").exists() && !xshell_hostlink::trial::held(&self.h.home())
    }

    fn log(&self) -> String {
        fs::read_to_string(self.h.paths().log).unwrap_or_default()
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        if let Some(r) = self.ring.take() {
            r.quit();
        }
        for _ in 0..3 {
            if let Some(pid) = fs::read_to_string(self.h.paths().pid)
                .ok()
                .and_then(|p| p.trim().parse::<i32>().ok())
            {
                if alive(pid) {
                    unsafe { libc::kill(pid, libc::SIGTERM) };
                    common::wait_dead(pid, Duration::from_secs(5));
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn name_of(d: &Desktop, id: &str) -> String {
    d.manager
        .available_hosts()
        .into_iter()
        .find(|h| h.id == id)
        .map(|h| h.name)
        .unwrap()
}

fn exe_of(pid: i32) -> PathBuf {
    fs::read_link(format!("/proc/{pid}/exe")).unwrap()
}

fn open_shell(host: &HostHandle, cwd: &Path) -> (Uuid, Arc<Sink>, u32) {
    let terminal = Uuid::new_v4();
    let sink = Arc::new(Sink::default());
    let spec = OpenSpec {
        terminal,
        launch: common::sh_spec(cwd),
        cols: 80,
        rows: 24,
        meta: Default::default(),
        first_message: None,
        adopt_existing: false,
    };
    let opened = reply(|w| host.term_open(spec, sink.clone(), w)).unwrap();
    (terminal, sink, opened.pid.unwrap())
}

/// D21 (minimum 1.6.0-rjw.4): a Ring Host from before `daemon.update-latest` (rjw.3) is
/// offered nothing, not this Desktop's build, also when a newer release is known; an update
/// request is refused and nothing is sent.
#[test]
fn host_without_update_latest_is_offered_nothing() {
    let relay = Relay::start();
    let desktop = Desktop::new(&relay);
    let (m, key) = Machine::start(&relay, &desktop, &[RJW3]);
    let host = desktop.host(key);
    desktop.manager.set_latest_release(ver(&next_version()));
    std::thread::sleep(Duration::from_millis(300));
    let s = host.status();
    assert!(s.daemon_capabilities.iter().any(|c| c == "daemon.stage"));
    assert_eq!(s.status, xshell_hostlink::StatusKind::Connected, "{s:?}");
    assert_eq!(offer(&s), (None, None, None));
    let pid = m.pid();
    let before = s.link_generation;
    let e = reply(|w| host.upgrade(w)).unwrap_err();
    assert!(e.message.contains("does not need an update"), "{e:?}");
    assert!(alive(pid));
    assert_eq!(host.status().link_generation, before);
    assert!(desktop.releases.fetches().is_empty());
}

/// Round 9 (D1): the Desktop's update command reaches a Ring Host the way the window does.
/// Every UI lookup of a Ring Host goes through the elected broker, which cannot update a
/// Daemon ("Update all" then failed at once, shown as "hasn't reconnected"); the update
/// route of the owning window uses its own link.
#[test]
fn update_through_the_desktop_route_reaches_the_ring_host() {
    let relay = Relay::start();
    let stub = GetStub::start();
    let (rel, build, next) = released("0123456789ab");
    stub.release(&next, triple(), &rel, None);
    let desktop = Desktop::new(&relay);
    let url = stub.url();
    let (m, key) = Machine::start(&relay, &desktop, &[("XSHELL_GET_URL", &url)]);
    let host = desktop.host(key);
    desktop.manager.set_latest_release(ver(&next));
    wait("release offered", || {
        offer(&host.status()) == release_offer(&next)
    });
    let id = host.id().to_string();
    let before = host.status().link_generation;
    // What the UI holds: the broker's view and the target it reads from it.
    let ui = desktop.manager.access(&id).unwrap();
    assert!(matches!(ui, xshell_hostlink::HostAccess::Broker(_)));
    // The UI reads the broker's publication of the connected Host (it follows the link
    // shortly after the Host is usable).
    let read = || {
        let seen = ui.snapshot().status;
        xshell_hostlink::handle::UpdateTarget {
            config_generation: seen.config_generation,
            link_generation: seen.link_generation,
            daemon_version: seen.daemon_version.clone(),
            daemon_build: seen.daemon_build.clone(),
        }
    };
    let mut target = read();
    let until = Instant::now() + Duration::from_secs(15);
    while ui.snapshot().status.link_generation == 0 || !ui.snapshot().status.usable() {
        assert!(
            Instant::now() < until,
            "the broker never published the connected Host"
        );
        std::thread::sleep(Duration::from_millis(50));
        target = read();
    }
    let refused = reply(|w| ui.upgrade_target(Some(target.clone()), w)).unwrap_err();
    assert!(refused.message.contains("broker"), "{refused:?}");
    // A stale target is refused before anything is sent.
    let stale = xshell_hostlink::handle::UpdateTarget {
        link_generation: target.link_generation + 1,
        ..target.clone()
    };
    assert!(reply(|w| desktop.manager.upgrade_target(&id, stale, w)).is_err());
    // What the update command does: the owner's own link, with the UI's target (read again
    // if the publication followed a newer link meanwhile, as a user would see it).
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        match reply(|w| desktop.manager.upgrade_target(&id, target.clone(), w)) {
            Ok(_) => break,
            Err(e) if e.message.contains("target changed") && Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(100));
                target = read();
            }
            Err(e) => panic!("{e:?}\n{}", m.log()),
        }
    }
    wait("updated and connected again", || {
        let s = host.status();
        s.usable()
            && s.phase.is_none()
            && s.link_generation > before
            && s.daemon_build.as_ref() == Some(&build)
    });
    assert_eq!(host.status().last_error, None);
}

/// A Ring Host whose xshell offers no update over the Ring shows how to update it there,
/// offers no action, and refuses an update without any SSH.
#[test]
fn old_daemon_without_capability_shows_install_command() {
    let relay = Relay::start();
    // A newer Desktop: the Host is outdated for it (versions only, D21).
    let desktop = Desktop::versioned(&relay, &next_version(), own_build(), Arc::new(NoFetch));
    let (_m, key) = Machine::start(
        &relay,
        &desktop,
        &[("XSHELLD_TEST_HIDE_CAPABILITIES", "daemon.stage")],
    );
    let host = desktop.host(key);
    let s = host.status();
    if s.daemon_capabilities.iter().any(|c| c == "daemon.stage") {
        panic!("the test Daemon still offers daemon.stage: {s:?}");
    }
    assert_eq!(
        s.route_update_unavailable,
        Some(RouteUpdateUnavailable::RingUpdateUnsupported)
    );
    assert_eq!(s.update_action, None);
    let e = reply(|w| host.upgrade(w)).unwrap_err();
    assert_eq!(
        e.message,
        format!(
            "{} is too old to update through your Ring. Update xshell directly on that machine.",
            name_of(&desktop, host.id())
        )
    );
    assert_eq!(
        serde_json::to_value(RouteUpdateUnavailable::RingUpdateUnsupported).unwrap(),
        serde_json::json!("ring-update-unsupported")
    );
}

/// A Ring Host that is not online cannot be updated; nothing is queued.
#[test]
fn ring_update_refused_offline() {
    let relay = Relay::start();
    let desktop = Desktop::new(&relay);
    let (mut m, key) = Machine::start(&relay, &desktop, &[]);
    let host = desktop.host(key);
    let pid = m.pid();
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let _ = m.child.as_mut().unwrap().wait();
    wait("offline", || !host.status().usable());
    let e = reply(|w| host.upgrade(w)).unwrap_err();
    assert_eq!(
        e.message,
        format!(
            "{} is offline. Try updating it when it is online.",
            name_of(&desktop, host.id())
        )
    );
}

// ---- Ring Hosts that update themselves from the latest release (D4, D5) ----

fn ver(v: &str) -> semver::Version {
    semver::Version::parse(v).unwrap()
}

/// Match publish-dev: a stable release cannot have a suffix appended to
/// its patch number. Start the next patch's prerelease train instead.
fn dev_after(base: &str) -> String {
    let v = ver(base);
    let prefix = if v.pre.is_empty() {
        format!("{}.{}.{}-0", v.major, v.minor, v.patch + 1)
    } else {
        base.to_owned()
    };
    let dev = format!("{prefix}.dev.2612051045");
    assert!(ver(&dev) > v);
    dev
}

/// What the Host offers: the action, the version it leads to and who supplies it.
fn offer(
    s: &HostStatus,
) -> (
    Option<xshell_hostlink::status::UpdateAction>,
    Option<String>,
    Option<xshell_hostlink::UpdateSource>,
) {
    (s.update_action, s.update_version.clone(), s.update_source)
}

fn release_offer(
    v: &str,
) -> (
    Option<xshell_hostlink::status::UpdateAction>,
    Option<String>,
    Option<xshell_hostlink::UpdateSource>,
) {
    (
        Some(xshell_hostlink::status::UpdateAction::Update),
        Some(v.to_string()),
        Some(xshell_hostlink::UpdateSource::Release),
    )
}

fn selected_of(m: &Machine) -> Option<String> {
    fs::read_to_string(xshell_core::server::server_root(&m.h.home()).join("selected"))
        .ok()
        .map(|s| s.trim().to_string())
}

fn phases(d: &Desktop, host: &str) -> Vec<xshell_hostlink::Phase> {
    d.events
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|s| s.host == host)
        .filter_map(|s| s.phase)
        .collect()
}

/// A capable Ring Host is outdated only against the latest release: another Desktop build
/// is no reason to offer anything, and an equal release neither.
#[test]
fn capable_host_offers_release_update_only_when_newer() {
    let relay = Relay::start();
    let desktop = Desktop::new(&relay);
    let (_m, key) = Machine::start(&relay, &desktop, &[]);
    let host = desktop.host(key);
    let s = host.status();
    assert!(
        s.daemon_capabilities
            .iter()
            .any(|c| c == "daemon.update-latest"),
        "{s:?}"
    );
    assert_eq!(s.status, xshell_hostlink::StatusKind::Connected, "{s:?}");
    assert_eq!(offer(&s), (None, None, None));
    desktop.manager.set_latest_release(ver(VERSION));
    std::thread::sleep(Duration::from_millis(300));
    let s = host.status();
    assert_eq!(s.status, xshell_hostlink::StatusKind::Connected, "{s:?}");
    assert_eq!(offer(&s), (None, None, None));
    let next = next_version();
    desktop.manager.set_latest_release(ver(&next));
    wait("release offered", || {
        let s = host.status();
        s.status == xshell_hostlink::StatusKind::UpgradePending && offer(&s) == release_offer(&next)
    });
    // An unknown latest release would offer nothing; a known one stays (this run).
    assert_eq!(desktop.manager.latest_release(), Some(ver(&next)));
}

/// D5 end to end over the Relay: the Host downloads the release from the (stub) release
/// server, installs and restarts into it in the same process; the Desktop sends no bytes.
#[test]
fn capable_host_updates_from_release() {
    let relay = Relay::start();
    let stub = GetStub::start();
    let (rel, rel_build, next) = released("0123456789ab");
    stub.release(&next, triple(), &rel, None);
    let desk_build = BuildId {
        commit: "bbbbbbbbbbbb".into(),
        ..own_build()
    };
    let desktop = Desktop::versioned(&relay, VERSION, desk_build, Arc::new(NoFetch));
    let url = stub.url();
    let (m, key) = Machine::start(&relay, &desktop, &[("XSHELL_GET_URL", &url)]);
    let host = desktop.host(key);
    let (t, _sink, old_terminal) = open_shell(&host, &m.h.project("p"));
    desktop.manager.set_latest_release(ver(&next));
    wait("release offered", || {
        offer(&host.status()) == release_offer(&next)
    });
    let pid = m.pid();
    let before = host.status().link_generation;
    reply(|w| host.upgrade(w)).unwrap_or_else(|e| panic!("{e:?}\n{}", m.log()));
    // The latest value moves on after the Host answered: the running update still expects
    // the version and build the Host installed.
    desktop.manager.set_latest_release(ver("99.0.0"));
    let dir = install_dir_name(&next, Some(&rel_build));
    wait("updated and connected again", || {
        let s = host.status();
        s.usable()
            && s.phase.is_none()
            && s.link_generation > before
            && s.daemon_version.as_deref() == Some(next.as_str())
            && s.daemon_build.as_ref() == Some(&rel_build)
    });
    let s = host.status();
    assert_eq!(s.last_error, None, "{s:?}");
    assert_eq!(offer(&s), release_offer("99.0.0"));
    assert!(alive(pid));
    assert_eq!(exe_of(pid), m.installed(&dir), "{}", m.log());
    wait("Terminal back under its UUID", || {
        host.terminals().is_some_and(|l| {
            l.iter()
                .any(|i| i.terminal == t && i.pid.is_some() && i.pid != Some(old_terminal))
        })
    });
    wait("trial accepted", || m.trial_closed());
    assert_eq!(exe_of(pid), m.installed(&dir));
    let seen = phases(&desktop, host.id());
    assert!(
        seen.contains(&xshell_hostlink::Phase::Preparing),
        "{seen:?}"
    );
    assert!(
        seen.contains(&xshell_hostlink::Phase::Upgrading),
        "{seen:?}"
    );
    assert!(
        !seen.contains(&xshell_hostlink::Phase::Installing),
        "nothing was sent: {seen:?}"
    );
    assert_eq!(stub.count(&GetStub::asset(&next, triple())), 1);
}

/// The Host finds nothing newer (this Desktop's latest value is stale): the update ends
/// without a restart and without an error.
#[test]
fn capable_host_current_answer_finishes_quietly() {
    let relay = Relay::start();
    let stub = GetStub::start();
    stub.body("/latest", format!("{VERSION}\n"));
    let desktop = Desktop::new(&relay);
    let url = stub.url();
    let (m, key) = Machine::start(&relay, &desktop, &[("XSHELL_GET_URL", &url)]);
    let host = desktop.host(key);
    let next = next_version();
    desktop.manager.set_latest_release(ver(&next));
    wait("release offered", || {
        offer(&host.status()) == release_offer(&next)
    });
    let pid = m.pid();
    let before = host.status().link_generation;
    assert_eq!(reply(|w| host.upgrade(w)).unwrap(), serde_json::Value::Null);
    let s = host.status();
    assert_eq!(s.link_generation, before, "no restart");
    assert_eq!(
        (s.phase, s.last_error.clone(), s.error_hint),
        (None, None, None)
    );
    assert!(s.usable());
    assert!(alive(pid));
    assert_eq!(
        exe_of(pid),
        m.installed(&install_dir_name(VERSION, Some(&own_build())))
    );
    assert!(
        stub.hits().iter().all(|h| h == "/latest"),
        "{:?}",
        stub.hits()
    );
    // The answer withdraws the offer while this Desktop's latest value stays: nothing to
    // wait for, nothing on the bar.
    let s = host.status();
    assert_eq!(s.status, xshell_hostlink::StatusKind::Connected, "{s:?}");
    assert_eq!(offer(&s), (None, None, None));
    let e = reply(|w| host.upgrade(w)).unwrap_err();
    assert!(e.message.contains("does not need an update"), "{e:?}");
    // The withdrawal lasts until the Desktop's next refresh: the same value learnt again
    // offers it again (the Host is asked again; its release server may have caught up).
    desktop.manager.set_latest_release(ver(&next));
    wait("offered again after a refresh", || {
        let s = host.status();
        s.status == xshell_hostlink::StatusKind::UpgradePending && offer(&s) == release_offer(&next)
    });
    // A newer value is offered too.
    desktop.manager.set_latest_release(ver("99.0.0"));
    wait("the newer value offered", || {
        offer(&host.status()) == release_offer("99.0.0")
    });
}

/// Sol: the Host answers "current" for the value the update was asked with (B), but the
/// Desktop learnt a newer one (C) meanwhile: C is still offered; only B was withdrawn.
#[test]
fn current_answer_for_an_older_value_keeps_a_newer_one_offered() {
    let relay = Relay::start();
    let stub = GetStub::start();
    stub.body("/latest", format!("{VERSION}\n"));
    stub.gate("/latest");
    let desktop = Desktop::new(&relay);
    let url = stub.url();
    let (_m, key) = Machine::start(&relay, &desktop, &[("XSHELL_GET_URL", &url)]);
    let host = desktop.host(key);
    let b = next_version();
    desktop.manager.set_latest_release(ver(&b));
    wait("B offered", || offer(&host.status()) == release_offer(&b));
    let (tx, rx) = std::sync::mpsc::channel();
    host.upgrade(Box::new(move |r| {
        let _ = tx.send(r);
    }));
    // The Host is asking its release server; the Desktop learns C meanwhile.
    stub.wait_hits("/latest", 1, WAIT);
    desktop.manager.set_latest_release(ver("99.0.0"));
    stub.open("/latest");
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(60)).unwrap().unwrap(),
        serde_json::Value::Null
    );
    let s = host.status();
    assert_eq!(
        s.status,
        xshell_hostlink::StatusKind::UpgradePending,
        "{s:?}"
    );
    assert_eq!(offer(&s), release_offer("99.0.0"));
    assert!(s.phase.is_none() && s.last_error.is_none(), "{s:?}");
}

/// Every failure of the download leaves the Host running its build, reachable, with nothing
/// installed, and says so in approved words (amendments 2 and 7).
#[test]
fn capable_host_failed_download_keeps_running() {
    let relay = Relay::start();
    let stub = GetStub::start();
    let (rel, rel_build, next) = released("0123456789ab");
    let desktop = Desktop::new(&relay);
    let url = stub.url();
    let (m, key) = Machine::start(&relay, &desktop, &[("XSHELL_GET_URL", &url)]);
    let host = desktop.host(key);
    let name = name_of(&desktop, host.id());
    desktop.manager.set_latest_release(ver(&next));
    wait("release offered", || {
        offer(&host.status()) == release_offer(&next)
    });
    let pid = m.pid();
    let own = install_dir_name(VERSION, Some(&own_build()));
    let check = |what: &str, want: String| {
        let before = host.status().link_generation;
        let e = reply(|w| host.upgrade(w)).unwrap_err();
        assert_eq!(e.message, want, "{what}");
        let s = host.status();
        assert_eq!(s.last_error.as_deref(), Some(want.as_str()), "{what}");
        assert_eq!(
            s.error_hint,
            Some(xshell_hostlink::HostErrorHint::UpdateFailed),
            "{what}"
        );
        assert!(s.usable() && s.phase.is_none(), "{what}: {s:?}");
        assert_eq!(s.link_generation, before, "{what}: no restart");
        assert_eq!(s.daemon_build.as_ref(), Some(&own_build()), "{what}");
        assert!(alive(pid), "{what}");
        assert_eq!(exe_of(pid), m.installed(&own), "{what}");
        assert!(
            !m.installed(&install_dir_name(&next, Some(&rel_build)))
                .exists(),
            "{what}: nothing installed"
        );
        assert_ne!(
            selected_of(&m).as_deref(),
            Some(install_dir_name(&next, Some(&rel_build)).as_str())
        );
    };
    // A wrong checksum.
    stub.release(&next, triple(), &rel, Some(&"00".repeat(32)));
    check("checksum", xshell_hostlink::handle::release_bad(&name));
    // A build that reports another version than the release's.
    let (wrong, _) = patched("0123456789ab");
    stub.release(&next, triple(), &wrong, None);
    check("version", xshell_hostlink::handle::release_bad(&name));
    // Not signed, signed with another key, or tampered after signing (ADR-0022).
    let asset = GetStub::asset(&next, triple());
    stub.release(&next, triple(), &rel, None);
    stub.remove(&format!("{asset}.sig"));
    check("unsigned", xshell_hostlink::handle::release_bad(&name));
    let foreign = xshell_release::test_sign::keygen();
    stub.body(&format!("{asset}.sig"), foreign.sign(&rel, "xshelld"));
    check("foreign key", xshell_hostlink::handle::release_bad(&name));
    let mut tampered = rel.clone();
    tampered.extend_from_slice(b"tampered");
    stub.unsigned_build(&next, triple(), &tampered, None);
    stub.body(&format!("{asset}.sig"), sign(&rel));
    check("tampered", xshell_hostlink::handle::release_bad(&name));
    // None of these made the Desktop download anything itself.
    assert!(
        desktop.releases.fetches().is_empty(),
        "{:?}",
        desktop.releases.fetches()
    );
    // No build for this machine type.
    stub.release(&next, triple(), &rel, None);
    stub.remove(&GetStub::asset(&next, triple()));
    check(
        "no build",
        xshell_hostlink::handle::RING_NO_BUILD.to_string(),
    );
    // The release server fails.
    stub.set("/latest", common::get_stub::Route::Status(500));
    check(
        "server error",
        xshell_hostlink::handle::release_download_failed(&name),
    );
}

/// D13: a Host that cannot reach the release server gets the release through the Desktop
/// that asked: the Desktop downloads the signed build for the Host's machine type, checks
/// it and sends it with its signature (phase `installing`); the Host verifies it again,
/// installs it and restarts into it, and ends on the release with no error.
#[test]
fn unreachable_host_gets_the_release_through_the_desktop() {
    let relay = Relay::start();
    let stub = GetStub::start();
    stub.set("/latest", common::get_stub::Route::Status(503));
    let (rel, rel_build, next) = released("0123456789ab");
    let desktop = Desktop::new(&relay);
    desktop.releases.add(&next, triple(), &rel, None);
    let url = stub.url();
    let (m, key) = Machine::start(&relay, &desktop, &[("XSHELL_GET_URL", &url)]);
    let host = desktop.host(key);
    let (t, _sink, old_terminal) = open_shell(&host, &m.h.project("p"));
    desktop.manager.set_latest_release(ver(&next));
    wait("release offered", || {
        offer(&host.status()) == release_offer(&next)
    });
    let pid = m.pid();
    let before = host.status().link_generation;
    reply(|w| host.upgrade(w)).unwrap_or_else(|e| panic!("{e:?}\n{}", m.log()));
    let dir = install_dir_name(&next, Some(&rel_build));
    wait("on the release and connected again", || {
        let s = host.status();
        s.usable()
            && s.phase.is_none()
            && s.link_generation > before
            && s.daemon_version.as_deref() == Some(next.as_str())
            && s.daemon_build.as_ref() == Some(&rel_build)
    });
    let s = host.status();
    assert_eq!((s.last_error.clone(), s.error_hint), (None, None), "{s:?}");
    assert_eq!(offer(&s), (None, None, None));
    assert!(alive(pid));
    assert_eq!(exe_of(pid), m.installed(&dir), "{}", m.log());
    // The Host keeps the signature beside the build it installed.
    let kept = fs::read_to_string(m.installed(&dir).with_file_name("xshelld.sig")).unwrap();
    assert_eq!(
        xshell_release::verify(&test_public_key(), &rel, &kept),
        Ok(())
    );
    assert_eq!(
        desktop.releases.fetches(),
        vec![format!("{next} {}", triple())]
    );
    wait("Terminal back under its UUID", || {
        host.terminals().is_some_and(|l| {
            l.iter()
                .any(|i| i.terminal == t && i.pid.is_some() && i.pid != Some(old_terminal))
        })
    });
    wait("trial accepted", || m.trial_closed());
    let seen = phases(&desktop, host.id());
    let at = |p| seen.iter().position(|x| *x == p);
    assert!(
        at(xshell_hostlink::Phase::Installing).is_some()
            && at(xshell_hostlink::Phase::Installing) < at(xshell_hostlink::Phase::Upgrading),
        "sent the build, then restarted: {seen:?}"
    );
}

/// D13 failure paths, each leaving the Host running its build with nothing installed: the
/// Desktop cannot download the release either (the download error); what it downloads fails
/// its own checks (not signed, another key, tampered: nothing is sent). A Host that answers
/// "no build" or "failed verification" is never sent anything.
#[test]
fn release_through_the_desktop_failures_send_nothing() {
    let relay = Relay::start();
    let stub = GetStub::start();
    stub.set("/latest", common::get_stub::Route::Status(503));
    let (rel, rel_build, next) = released("0123456789ab");
    let desktop = Desktop::new(&relay);
    let url = stub.url();
    let (m, key) = Machine::start(&relay, &desktop, &[("XSHELL_GET_URL", &url)]);
    let host = desktop.host(key);
    let name = name_of(&desktop, host.id());
    desktop.manager.set_latest_release(ver(&next));
    wait("release offered", || {
        offer(&host.status()) == release_offer(&next)
    });
    let pid = m.pid();
    let own = install_dir_name(VERSION, Some(&own_build()));
    let dir = install_dir_name(&next, Some(&rel_build));
    let check = |what: &str, want: String| {
        let before = host.status().link_generation;
        let e = reply(|w| host.upgrade(w)).unwrap_err();
        assert_eq!(e.message, want, "{what}");
        let s = host.status();
        assert!(s.usable() && s.phase.is_none(), "{what}: {s:?}");
        assert_eq!(s.link_generation, before, "{what}: no restart");
        assert!(alive(pid), "{what}");
        assert_eq!(exe_of(pid), m.installed(&own), "{what}");
        assert!(!m.installed(&dir).exists(), "{what}: nothing installed");
        assert!(
            !phases(&desktop, host.id()).contains(&xshell_hostlink::Phase::Installing),
            "{what}: nothing was sent"
        );
    };
    // The Desktop does not reach the release server either.
    check(
        "both unreachable",
        xshell_hostlink::handle::release_download_failed(&name),
    );
    assert_eq!(desktop.releases.fetches().len(), 1);
    let foreign = xshell_release::test_sign::keygen();
    let mut tampered = rel.clone();
    tampered.extend_from_slice(b"tampered");
    for (what, bytes, sig) in [
        ("unsigned", rel.clone(), Some(String::new())),
        (
            "foreign key",
            rel.clone(),
            Some(foreign.sign(&rel, "xshelld")),
        ),
        ("tampered", tampered, Some(sign(&rel))),
    ] {
        desktop.releases.add(&next, triple(), &bytes, sig);
        check(what, xshell_hostlink::handle::release_bad(&name));
    }
    // The Host reaches the server but the release has no build for it, or its build fails
    // the Host's checks: the Desktop downloads nothing.
    let n = desktop.releases.fetches().len();
    stub.body("/latest", format!("{next}\n"));
    check(
        "no build",
        xshell_hostlink::handle::RING_NO_BUILD.to_string(),
    );
    stub.release(&next, triple(), &rel, Some(&"00".repeat(32)));
    check("bad build", xshell_hostlink::handle::release_bad(&name));
    assert_eq!(desktop.releases.fetches().len(), n, "no download for those");
}

/// A dev Desktop offers a capable Host the dev build and names the channel; the Host
/// installs the dev build from `/dev/latest`. A stable Desktop on the same Host offers
/// nothing once it runs the dev build (D20), and both offer the next release.
#[test]
fn dev_desktop_offers_the_dev_build_and_stable_stays_quiet() {
    let relay = Relay::start();
    let stub = GetStub::start();
    let next = next_version();
    let dev = dev_after(VERSION);
    assert!(ver(&dev) < ver(&next));
    // The dev build's version must replace this version in the binary: same length is not
    // possible, so the dev build is a script reporting it.
    let dev_build = BuildId {
        commit: "0123456789ad".into(),
        ..own_build()
    };
    let v = serde_json::json!({"name":"xshelld","version":dev,"protocol":{"min":1,"max":1},"os":"Linux","arch":std::env::consts::ARCH,"build":dev_build});
    let dev_script = format!(
        "#!/bin/sh\n# @@XSHELL-BUILD-V1:{}:{}@@\ncase \"$1\" in --version) echo '{v}'; exit 0;; esac\nexit 3\n",
        dev_build.display(),
        dev_build.time
    )
    .into_bytes();
    stub.body("/latest", format!("{VERSION}\n"));
    stub.body("/dev/latest", format!("{dev}\n"));
    stub.build(&dev, triple(), &dev_script, None);
    let desktop = Desktop::new(&relay);
    desktop.releases.reachable();
    desktop.releases.has(&dev, triple(), true);
    let url = stub.url();
    let (m, key) = Machine::start(&relay, &desktop, &[("XSHELL_GET_URL", &url)]);
    let host = desktop.host(key);
    assert!(host
        .status()
        .daemon_capabilities
        .iter()
        .any(|c| c == "daemon.update-channel"));
    desktop
        .manager
        .set_latest_releases(Some(ver(VERSION)), Some(ver(&dev)));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(offer(&host.status()), (None, None, None), "stable: current");
    desktop.manager.set_release_channel(Channel::Dev);
    assert_eq!(desktop.manager.release_channel(), Channel::Dev);
    wait("dev offered", || {
        offer(&host.status()) == release_offer(&dev)
    });
    // The Host installs the dev build (it cannot start: a script); what it was asked for
    // is the dev channel.
    let _ = reply(|w| host.upgrade(w));
    assert!(
        stub.hits().iter().any(|h| h == "/dev/latest"),
        "{:?}",
        stub.hits()
    );
    let dir = install_dir_name(&dev, Some(&dev_build));
    wait("dev build installed", || m.installed(&dir).exists());
    // Back on stable: nothing for a Host on this version; the next release for both.
    desktop.manager.set_release_channel(Channel::Stable);
    wait("trial over", || m.trial_closed());
    wait("stable offers nothing", || {
        offer(&host.status()) == (None, None, None)
    });
    desktop.manager.set_latest_release(ver(&next));
    wait("the release offered on stable", || {
        offer(&host.status()) == release_offer(&next)
    });
    desktop.manager.set_release_channel(Channel::Dev);
    wait("the release offered on dev", || {
        offer(&host.status()) == release_offer(&next)
    });
}

/// Amendment 13 and the per-target offer: a dev build without a build for this Host's
/// machine type (as Windows or aarch64 today) is never offered to it. On stable already:
/// nothing. Older than stable: the stable release is offered, the request names stable,
/// and through the Desktop (D13) the stable build arrives; the version sent is the one the
/// Host comes back on.
#[test]
fn dev_build_without_this_machine_type_offers_stable() {
    let relay = Relay::start();
    let stub = GetStub::start();
    stub.set("/latest", common::get_stub::Route::Status(503));
    stub.set("/dev/latest", common::get_stub::Route::Status(503));
    let (rel, rel_build, next) = released("0123456789ab");
    let dev = dev_after(&next);
    let desktop = Desktop::new(&relay);
    desktop.releases.add(&next, triple(), &rel, None);
    desktop.releases.has(&dev, triple(), false);
    let url = stub.url();
    let (m, key) = Machine::start(&relay, &desktop, &[("XSHELL_GET_URL", &url)]);
    let host = desktop.host(key);
    desktop.manager.set_release_channel(Channel::Dev);
    // The Host is current on stable: nothing, although the dev build is newer.
    desktop
        .manager
        .set_latest_releases(Some(ver(VERSION)), Some(ver(&dev)));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(offer(&host.status()), (None, None, None));
    // A newer release: offered (not the dev build), and it arrives on it.
    desktop.manager.set_latest_release(ver(&next));
    wait("the stable release offered", || {
        offer(&host.status()) == release_offer(&next)
    });
    let before = host.status().link_generation;
    reply(|w| host.upgrade(w)).unwrap_or_else(|e| panic!("{e:?}\n{}", m.log()));
    wait("on the stable release", || {
        let s = host.status();
        s.usable()
            && s.phase.is_none()
            && s.link_generation > before
            && s.daemon_version.as_deref() == Some(next.as_str())
            && s.daemon_build.as_ref() == Some(&rel_build)
    });
    assert_eq!(host.status().last_error, None);
    assert_eq!(
        desktop.releases.fetches(),
        vec![format!("{next} {}", triple())]
    );
}

/// Amendment 13 inside D13: the offered dev build turns out to have no build for the
/// Host's machine type when the Desktop downloads it; the Desktop sends the stable release
/// instead (newer than the Host), and the Host comes back on that version.
#[test]
fn release_through_the_desktop_falls_back_to_stable() {
    let relay = Relay::start();
    let stub = GetStub::start();
    stub.set("/latest", common::get_stub::Route::Status(503));
    stub.set("/dev/latest", common::get_stub::Route::Status(503));
    let (rel, rel_build, next) = released("0123456789ab");
    let dev = dev_after(&next);
    let desktop = Desktop::new(&relay);
    desktop.releases.add(&next, triple(), &rel, None);
    // Asked, the dev build seems to have one; downloading finds none.
    desktop.releases.has(&dev, triple(), true);
    let url = stub.url();
    let (m, key) = Machine::start(&relay, &desktop, &[("XSHELL_GET_URL", &url)]);
    let host = desktop.host(key);
    desktop.manager.set_release_channel(Channel::Dev);
    desktop
        .manager
        .set_latest_releases(Some(ver(&next)), Some(ver(&dev)));
    wait("dev offered", || {
        offer(&host.status()) == release_offer(&dev)
    });
    let before = host.status().link_generation;
    reply(|w| host.upgrade(w)).unwrap_or_else(|e| panic!("{e:?}\n{}", m.log()));
    wait("on the stable release", || {
        let s = host.status();
        s.usable()
            && s.phase.is_none()
            && s.link_generation > before
            && s.daemon_version.as_deref() == Some(next.as_str())
            && s.daemon_build.as_ref() == Some(&rel_build)
    });
    let s = host.status();
    assert_eq!(s.last_error, None, "{s:?}");
    // Amendment 17: the status says what the update resolved to (dev offered, stable sent).
    assert_eq!(s.update_resolved_version.as_deref(), Some(next.as_str()));
    assert_eq!(
        serde_json::to_value(&s).unwrap()["updateResolvedVersion"],
        serde_json::json!(next)
    );
    assert_eq!(
        desktop.releases.fetches(),
        vec![
            format!("{dev} {}", triple()),
            format!("{next} {}", triple())
        ]
    );
}

/// A build that failed its checks on the Host is never replaced by anything from this
/// Desktop behind the user's back.
#[test]
fn unverified_release_is_not_replaced_by_the_desktop() {
    let relay = Relay::start();
    let stub = GetStub::start();
    let (rel, _, next) = released("0123456789ab");
    stub.release(&next, triple(), &rel, Some(&"00".repeat(32)));
    let desktop = Desktop::new(&relay);
    desktop.releases.add(&next, triple(), &rel, None);
    let url = stub.url();
    let (m, key) = Machine::start(&relay, &desktop, &[("XSHELL_GET_URL", &url)]);
    let host = desktop.host(key);
    let name = name_of(&desktop, host.id());
    desktop.manager.set_latest_release(ver(&next));
    wait("release offered", || {
        offer(&host.status()) == release_offer(&next)
    });
    let before = host.status().link_generation;
    let e = reply(|w| host.upgrade(w)).unwrap_err();
    assert_eq!(e.message, xshell_hostlink::handle::release_bad(&name));
    let s = host.status();
    assert!(s.usable() && s.phase.is_none(), "{s:?}");
    assert_eq!(s.link_generation, before);
    assert_eq!(s.daemon_version.as_deref(), Some(VERSION));
    assert!(alive(m.pid()));
    assert!(desktop.releases.fetches().is_empty());
}

/// Sol 5: the release does not come up; the Host goes back to its build with its live
/// Terminal restored, records the failure, and the Desktop says so in the approved words.
#[test]
fn relay_release_update_rolled_back_is_reported() {
    let relay = Relay::start();
    let stub = GetStub::start();
    let (rel, rel_build, next) = released("0123456789ab");
    stub.release(&next, triple(), &rel, None);
    let dir = install_dir_name(&next, Some(&rel_build));
    let desktop = Desktop::new(&relay);
    let url = stub.url();
    let (m, key) = Machine::start(
        &relay,
        &desktop,
        &[
            ("XSHELL_GET_URL", &url),
            ("XSHELLD_TEST_FAIL_RESTORE", &dir),
        ],
    );
    let host = desktop.host(key);
    let own = install_dir_name(VERSION, Some(&own_build()));
    let (t, _sink, _) = open_shell(&host, &m.h.project("p"));
    desktop.manager.set_latest_release(ver(&next));
    wait("release offered", || {
        offer(&host.status()) == release_offer(&next)
    });
    let _ = reply(|w| host.upgrade(w));
    wait("rolled back and connected again", || {
        let s = host.status();
        s.usable()
            && s.daemon_build.as_ref() == Some(&own_build())
            && s.last_error
                .as_deref()
                .is_some_and(|e| e.contains("back on version"))
    });
    let s = host.status();
    assert_eq!(
        s.last_error.as_deref(),
        Some(
            xshell_hostlink::handle::ring_rolled_back(&name_of(&desktop, host.id()), VERSION)
                .as_str()
        )
    );
    assert_eq!(
        s.error_hint,
        Some(xshell_hostlink::HostErrorHint::UpdateFailed)
    );
    // Still outdated against the release: offered again.
    assert_eq!(offer(&s), release_offer(&next));
    wait("trial closed", || m.trial_closed());
    assert_eq!(selected_of(&m).as_deref(), Some(own.as_str()));
    // Whichever process serves now (a rollback may start a new one), it runs the old build.
    let now: i32 = fs::read_to_string(m.h.paths().pid)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(exe_of(now), m.installed(&own));
    // The failure is recorded on the Host.
    let mut c = common::Client::connect(&m.h.paths().socket);
    c.hello(common::range(1, 1));
    let info = c
        .request(&xshell_protocol::msg::ClientMsg::DaemonUpdateInfo)
        .unwrap();
    assert_eq!(
        info["lastFailure"]["target"],
        serde_json::json!(dir),
        "{info}"
    );
    // The live Terminal is there again under the old build.
    wait("Terminal restored under the old build", || {
        host.terminals()
            .is_some_and(|l| l.iter().any(|i| i.terminal == t && i.pid.is_some()))
    });
}

/// Sol 4: a Host busy with another update (here a fetch over its local socket) refuses the
/// Desktop's in the approved words, and nothing restarts.
#[test]
fn relay_release_update_busy_is_reported() {
    let relay = Relay::start();
    let stub = GetStub::start();
    let (rel, _, next) = released("0123456789ab");
    stub.release(&next, triple(), &rel, None);
    let asset = GetStub::asset(&next, triple());
    stub.gate(&asset);
    let desktop = Desktop::new(&relay);
    let url = stub.url();
    let (m, key) = Machine::start(&relay, &desktop, &[("XSHELL_GET_URL", &url)]);
    let host = desktop.host(key);
    desktop.manager.set_latest_release(ver(&next));
    wait("release offered", || {
        offer(&host.status()) == release_offer(&next)
    });
    let mut local = common::Client::connect(&m.h.paths().socket);
    local.hello(common::range(1, 1));
    local.timeout = WAIT;
    let rid = local.request_id();
    local.send(
        &xshell_protocol::msg::ClientMsg::DaemonUpdateLatest {
            channel: None,
            machine: false,
        },
        Some(rid),
    );
    stub.wait_hits(&asset, 1, WAIT);
    let before = host.status().link_generation;
    let e = reply(|w| host.upgrade(w)).unwrap_err();
    assert_eq!(
        e.message,
        xshell_hostlink::handle::ring_busy(&name_of(&desktop, host.id()))
    );
    let s = host.status();
    assert!(s.usable() && s.phase.is_none(), "{s:?}");
    assert_eq!(s.link_generation, before);
    stub.open(&asset);
    assert_eq!(
        local.wait_res(rid).unwrap()["current"],
        serde_json::json!(false)
    );
    assert_eq!(
        stub.count(&asset),
        1,
        "the Desktop's request downloaded nothing"
    );
}

/// Sol 4: the link reconnects while the Host downloads; the stale operation never restarts
/// the Host.
#[test]
fn relay_release_update_reconnect_during_request_does_not_restart() {
    let mut relay = Relay::start();
    let stub = GetStub::start();
    let (rel, rel_build, next) = released("0123456789ab");
    stub.release(&next, triple(), &rel, None);
    let asset = GetStub::asset(&next, triple());
    stub.gate(&asset);
    let desktop = Desktop::new(&relay);
    let url = stub.url();
    let (m, key) = Machine::start(&relay, &desktop, &[("XSHELL_GET_URL", &url)]);
    let host = desktop.host(key);
    desktop.manager.set_latest_release(ver(&next));
    wait("release offered", || {
        offer(&host.status()) == release_offer(&next)
    });
    let pid = m.pid();
    let before = host.status().link_generation;
    let (tx, rx) = std::sync::mpsc::channel();
    host.upgrade(Box::new(move |r| {
        let _ = tx.send(r);
    }));
    stub.wait_hits(&asset, 1, WAIT);
    relay.restart();
    wait("connected again on a new link", || {
        let s = host.status();
        s.usable() && s.link_generation > before
    });
    stub.open(&asset);
    let r = rx.recv_timeout(Duration::from_secs(120)).unwrap();
    assert!(r.is_err(), "{r:?}");
    // Give a wrongly issued restart time to show.
    std::thread::sleep(Duration::from_secs(2));
    let own = install_dir_name(VERSION, Some(&own_build()));
    assert!(alive(pid));
    assert_eq!(exe_of(pid), m.installed(&own), "{}", m.log());
    assert_ne!(
        selected_of(&m).as_deref(),
        Some(install_dir_name(&next, Some(&rel_build)).as_str())
    );
    assert!(
        !phases(&desktop, host.id()).contains(&xshell_hostlink::Phase::Upgrading),
        "no restart was requested"
    );
    let s = host.status();
    assert!(s.usable() && s.phase.is_none(), "{s:?}");
    assert_eq!(s.daemon_version.as_deref(), Some(VERSION));
}

/// Sol 4: a Host that comes back without `daemon.update-latest` (rolled back to an older
/// build) is offered nothing (D21: not this Desktop's build).
#[test]
fn host_back_without_capability_is_offered_nothing() {
    let relay = Relay::start();
    let desktop = Desktop::new(&relay);
    let (mut m, key) = Machine::start(&relay, &desktop, &[]);
    let host = desktop.host(key);
    let next = next_version();
    desktop.manager.set_latest_release(ver(&next));
    wait("release offered", || {
        offer(&host.status()) == release_offer(&next)
    });
    let before = host.status().link_generation;
    m.restart(&[RJW3]);
    wait("back without the capability", || {
        let s = host.status();
        s.usable()
            && s.link_generation > before
            && !s
                .daemon_capabilities
                .iter()
                .any(|c| c == "daemon.update-latest")
    });
    let s = host.status();
    assert_eq!(s.status, xshell_hostlink::StatusKind::Connected, "{s:?}");
    assert_eq!(offer(&s), (None, None, None));
}

/// Sol 4: the broker view a follower window reads shows the owner's release offer, and
/// keeps refusing an update itself.
#[test]
fn broker_view_shows_release_offer_and_refuses_update() {
    let relay = Relay::start();
    let desktop = Desktop::new(&relay);
    let (_m, key) = Machine::start(&relay, &desktop, &[]);
    let host = desktop.host(key);
    let id = host.id().to_string();
    let ui = desktop.manager.access(&id).unwrap();
    assert!(matches!(ui, xshell_hostlink::HostAccess::Broker(_)));
    let next = next_version();
    desktop.manager.set_latest_release(ver(&next));
    wait("the broker publishes the release offer", || {
        offer(&ui.snapshot().status) == release_offer(&next)
    });
    let seen = ui.snapshot().status;
    let target = xshell_hostlink::handle::UpdateTarget {
        config_generation: seen.config_generation,
        link_generation: seen.link_generation,
        daemon_version: seen.daemon_version.clone(),
        daemon_build: seen.daemon_build.clone(),
    };
    let refused = reply(|w| ui.upgrade_target(Some(target), w)).unwrap_err();
    assert!(refused.message.contains("broker"), "{refused:?}");
    // What it reads is what a follower process receives: the fields survive the wire.
    let wire = serde_json::to_value(&seen).unwrap();
    assert_eq!(wire["updateVersion"], serde_json::json!(next));
    assert_eq!(wire["updateSource"], serde_json::json!("release"));
}

/// While an update of the Host is still on trial, a newer release is offered and Update is
/// clicked: the Host refuses at once as busy (approved sentence, within seconds), keeps
/// running the first target, downloads nothing, and the same Update succeeds once the trial
/// is accepted.
#[test]
fn release_update_during_open_trial_reports_busy_then_succeeds() {
    let relay = Relay::start();
    let stub = GetStub::start();
    let (first_bytes, first, next) = released("aaaaaaaaaaaa");
    let later_version = {
        let v = semver::Version::parse(&next).unwrap();
        let s = next.clone();
        let last = s.chars().last().unwrap().to_digit(10).unwrap();
        assert!(last < 9, "the fixture needs a last digit below 9: {v}");
        format!("{}{}", &s[..s.len() - 1], last + 1)
    };
    let (rel, rel_build, later) = released_as("0123456789ab", &later_version);
    stub.release(&next, triple(), &first_bytes, None);
    let desktop = Desktop::new(&relay);
    let url = stub.url();
    let (m, key) = Machine::start(
        &relay,
        &desktop,
        &[
            ("XSHELL_GET_URL", &url),
            // The first update stays on trial long enough to update again meanwhile.
            ("XSHELLD_TEST_TRIAL_SETTLE_MS", "12000"),
        ],
    );
    let host = desktop.host(key);
    let name = name_of(&desktop, host.id());
    desktop.manager.set_latest_release(ver(&next));
    wait("first release offered", || {
        offer(&host.status()) == release_offer(&next)
    });
    let before = host.status().link_generation;
    reply(|w| host.upgrade(w)).unwrap_or_else(|e| panic!("{e:?}\n{}", m.log()));
    let first_dir = install_dir_name(&next, Some(&first));
    wait("on the first target", || {
        let s = host.status();
        s.usable()
            && s.phase.is_none()
            && s.link_generation > before
            && s.daemon_build.as_ref() == Some(&first)
    });
    assert!(!m.trial_closed(), "the first update is still on trial");
    stub.release(&later, triple(), &rel, None);
    desktop.manager.set_latest_release(ver(&later));
    wait("later release offered", || {
        offer(&host.status()) == release_offer(&later)
    });
    let pid = m.pid();
    let at = Instant::now();
    let e = reply(|w| host.upgrade(w)).unwrap_err();
    assert!(
        at.elapsed() < Duration::from_secs(10),
        "answered after {:?}",
        at.elapsed()
    );
    assert_eq!(
        e.message,
        xshell_hostlink::handle::ring_busy(&name),
        "{}",
        m.log()
    );
    let s = host.status();
    assert!(s.usable() && s.phase.is_none(), "{s:?}");
    assert_eq!(s.daemon_build.as_ref(), Some(&first));
    assert!(alive(pid));
    assert_eq!(exe_of(pid), m.installed(&first_dir));
    assert_eq!(
        stub.count(&GetStub::asset(&later, triple())),
        0,
        "nothing downloaded"
    );
    // The trial is accepted; the same Update then goes through.
    wait("first trial accepted", || m.trial_closed());
    let before = host.status().link_generation;
    reply(|w| host.upgrade(w)).unwrap_or_else(|e| panic!("{e:?}\n{}", m.log()));
    wait("on the later release", || {
        let s = host.status();
        s.usable()
            && s.phase.is_none()
            && s.link_generation > before
            && s.daemon_version.as_deref() == Some(later.as_str())
            && s.daemon_build.as_ref() == Some(&rel_build)
    });
    assert_eq!(host.status().last_error, None);
}

// ---- Machine updates: the xshell app on the Ring Host too (slice 4, Lesani/xshell#136) ----

/// A file the Daemon accepts as an AppImage: an ELF header with the type-2 magic.
fn fake_appimage(tag: &str) -> Vec<u8> {
    let mut b = b"\x7fELF\x02\x01\x01\x00AI\x02\x00\x00\x00\x00\x00\x02\x00\x3e\x00".to_vec();
    b.extend_from_slice(tag.as_bytes());
    b
}

/// The xshell app of `version` as published: signed with the test key, its trusted
/// comment naming the version.
fn signed_app(version: &str, bytes: &[u8]) -> String {
    common::get_stub::test_key().sign_with_comment(
        bytes,
        &format!("timestamp:1\tfile:xshell.AppImage\tversion:{version}"),
    )
}

/// Not a test: the xshell app on a machine as its Daemon sees it (its own environment holds
/// `APPIMAGE`), started by [`register_app`]. Registers and exits.
#[test]
#[ignore]
fn app_registration_helper() {
    let Some(socket) = std::env::var_os("XSHELL_TEST_REGISTER_SOCKET") else {
        return;
    };
    let mut c = common::Client::connect(Path::new(&socket));
    c.hello_with(
        common::range(1, 1),
        &[xshell_protocol::cap::DAEMON_UPDATE_MACHINE],
    );
    let r = c.request(&xshell_protocol::msg::ClientMsg::DaemonDesktopRegister {
        path: std::env::var("APPIMAGE").unwrap(),
        version: std::env::var("XSHELL_TEST_REGISTER_VERSION").unwrap(),
        channel: "stable".into(),
    });
    assert!(r.is_ok(), "registration refused: {r:?}");
}

/// Install an xshell app of `version` on `m` (in a folder of the user's that nobody else
/// may write) and register it with its Daemon from a process whose environment names it.
fn register_app(m: &Machine, version: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let dir = m.h.home().join("Applications");
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    let path = dir.join("xshell.AppImage");
    fs::write(&path, fake_appimage("installed")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "app_registration_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("APPIMAGE", &path)
        .env("XSHELL_TEST_REGISTER_SOCKET", m.h.paths().socket)
        .env("XSHELL_TEST_REGISTER_VERSION", version)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    path
}

/// The xshell app release the Desktop learnt for the stable channel.
fn learn_app(d: &Desktop, version: &str, signature: String) {
    d.manager.set_latest_desktop(
        Channel::Stable,
        Some(xshell_release::LatestDesktop {
            version: ver(version),
            url: "http://127.0.0.1:9/xshell.AppImage".into(),
            signature,
        }),
    );
}

/// D13 for a machine update: the Ring Host cannot reach the release server, so this Desktop
/// downloads the xshell app and the Daemon build, verifies both, sends the app first and
/// then the Daemon build. The machine ends on the new Daemon and the new app (the original
/// file was replaced; the app version arrives in the status).
#[test]
fn unreachable_machine_gets_the_app_and_the_daemon_through_the_desktop() {
    let relay = Relay::start();
    let stub = GetStub::start();
    stub.set("/latest", common::get_stub::Route::Status(503));
    stub.set("/latest.json", common::get_stub::Route::Status(503));
    let (rel, rel_build, next) = released("0123456789ab");
    let app = fake_appimage("next");
    let desktop = Desktop::new(&relay);
    desktop.releases.add(&next, triple(), &rel, None);
    desktop
        .releases
        .add_desktop(&next, &app, signed_app(&next, &app));
    let url = stub.url();
    let (m, key) = Machine::start(&relay, &desktop, &[("XSHELL_GET_URL", &url)]);
    let path = register_app(&m, VERSION);
    let host = desktop.host(key);
    wait("the installed app is reported", || {
        host.status().installed_desktop_version.as_deref() == Some(VERSION)
    });
    desktop.manager.set_latest_release(ver(&next));
    learn_app(&desktop, &next, signed_app(&next, &app));
    wait("machine update offered", || {
        let s = host.status();
        offer(&s) == release_offer(&next) && s.update_includes_desktop
    });
    let before = host.status().link_generation;
    reply(|w| host.upgrade(w)).unwrap_or_else(|e| panic!("{e:?}\n{}", m.log()));
    wait("on the release and connected again", || {
        let s = host.status();
        s.usable()
            && s.phase.is_none()
            && s.link_generation > before
            && s.daemon_version.as_deref() == Some(next.as_str())
            && s.daemon_build.as_ref() == Some(&rel_build)
    });
    wait("trial accepted", || m.trial_closed());
    wait("the new app is installed and reported", || {
        fs::read(&path).ok().as_deref() == Some(&app[..])
            && host.status().installed_desktop_version.as_deref() == Some(next.as_str())
    });
    let s = host.status();
    assert_eq!((s.last_error.clone(), s.error_hint), (None, None), "{s:?}");
    assert!(!s.update_includes_desktop);
    // Both downloaded (and verified) before anything was sent, the app first.
    assert_eq!(
        desktop.releases.fetches(),
        vec![format!("desktop {next}"), format!("{next} {}", triple())]
    );
}

/// D13: when this Desktop's own download of the xshell app fails its checks, nothing is
/// sent: not the app, not the Daemon build; the machine keeps both.
#[test]
fn machine_update_with_a_bad_app_download_sends_nothing() {
    let relay = Relay::start();
    let stub = GetStub::start();
    stub.set("/latest", common::get_stub::Route::Status(503));
    stub.set("/latest.json", common::get_stub::Route::Status(503));
    let (rel, rel_build, next) = released("0123456789ab");
    let app = fake_appimage("next");
    let desktop = Desktop::new(&relay);
    desktop.releases.add(&next, triple(), &rel, None);
    let url = stub.url();
    let (m, key) = Machine::start(&relay, &desktop, &[("XSHELL_GET_URL", &url)]);
    let path = register_app(&m, VERSION);
    let host = desktop.host(key);
    let name = name_of(&desktop, host.id());
    wait("the installed app is reported", || {
        host.status().installed_desktop_version.as_deref() == Some(VERSION)
    });
    desktop.manager.set_latest_release(ver(&next));
    learn_app(&desktop, &next, signed_app(&next, &app));
    wait("machine update offered", || {
        host.status().update_includes_desktop
    });
    let pid = m.pid();
    let own = install_dir_name(VERSION, Some(&own_build()));
    let dir = install_dir_name(&next, Some(&rel_build));
    let mut tampered = app.clone();
    tampered.extend_from_slice(b"tampered");
    let foreign = xshell_release::test_sign::keygen();
    for (what, bytes, sig) in [
        ("tampered", tampered, signed_app(&next, &app)),
        (
            "another version in the signature",
            app.clone(),
            signed_app(VERSION, &app),
        ),
        (
            "foreign key",
            app.clone(),
            foreign.sign_with_comment(&app, &format!("version:{next}")),
        ),
    ] {
        desktop.releases.add_desktop(&next, &bytes, sig);
        let before = host.status().link_generation;
        let e = reply(|w| host.upgrade(w)).unwrap_err();
        assert_eq!(
            e.message,
            xshell_hostlink::handle::desktop_bad(&name),
            "{what}"
        );
        let s = host.status();
        assert!(s.usable() && s.phase.is_none(), "{what}: {s:?}");
        assert_eq!(s.link_generation, before, "{what}: no restart");
        assert!(alive(pid), "{what}");
        assert_eq!(exe_of(pid), m.installed(&own), "{what}");
        assert!(
            !m.installed(&dir).exists(),
            "{what}: no Daemon build installed"
        );
        assert_eq!(
            fs::read(&path).unwrap(),
            fake_appimage("installed"),
            "{what}"
        );
        assert!(
            !phases(&desktop, host.id()).contains(&xshell_hostlink::Phase::Installing),
            "{what}: nothing was sent"
        );
    }
    // The Daemon build was never downloaded: the app's check failed first.
    assert!(
        !desktop
            .releases
            .fetches()
            .iter()
            .any(|f| f.starts_with(&next)),
        "{:?}",
        desktop.releases.fetches()
    );
}

/// A Daemon without `daemon.update-machine` is offered (and asked for) its Daemon only,
/// even with an older xshell app on that machine: it never reads the channel's `latest.json`
/// and its app is left alone.
#[test]
fn daemon_without_the_machine_capability_gets_no_machine_flag() {
    let relay = Relay::start();
    let stub = GetStub::start();
    let (rel, rel_build, next) = released("0123456789ab");
    stub.body("/latest", format!("{next}\n"));
    stub.release(&next, triple(), &rel, None);
    let app = fake_appimage("next");
    let desktop = Desktop::new(&relay);
    let url = stub.url();
    // Registered while the Daemon took it, then started as one that does not.
    let (mut m, key) = Machine::start(&relay, &desktop, &[("XSHELL_GET_URL", &url)]);
    let path = register_app(&m, VERSION);
    let hide = ("XSHELLD_TEST_HIDE_CAPABILITIES", "daemon.update-machine");
    m.restart(&[("XSHELL_GET_URL", &url), hide]);
    let host = desktop.host(key);
    wait("reconnected to the Daemon without the capability", || {
        let s = host.status();
        s.usable()
            && !s
                .daemon_capabilities
                .iter()
                .any(|c| c == xshell_protocol::cap::DAEMON_UPDATE_MACHINE)
    });
    assert!(!host
        .status()
        .daemon_capabilities
        .iter()
        .any(|c| c == xshell_protocol::cap::DAEMON_UPDATE_MACHINE));
    desktop.manager.set_latest_release(ver(&next));
    learn_app(&desktop, &next, signed_app(&next, &app));
    wait("Daemon update offered", || {
        offer(&host.status()) == release_offer(&next)
    });
    assert!(!host.status().update_includes_desktop);
    let before = host.status().link_generation;
    reply(|w| host.upgrade(w)).unwrap_or_else(|e| panic!("{e:?}\n{}", m.log()));
    wait("on the release and connected again", || {
        let s = host.status();
        s.usable() && s.link_generation > before && s.daemon_build.as_ref() == Some(&rel_build)
    });
    assert_eq!(stub.count("/latest.json"), 0, "{:?}", stub.hits());
    assert_eq!(fs::read(&path).unwrap(), fake_appimage("installed"));
}

/// A machine of version `VERSION` with an older xshell app registered, offered a machine
/// update to the next release whose app is `app` (M3 and the other Desktop-part refusals).
struct AppMachine {
    _relay: Relay,
    stub: GetStub,
    desktop: Desktop,
    m: Machine,
    host: Arc<HostHandle>,
    name: String,
    path: PathBuf,
    next: String,
}

fn app_machine(reachable: bool, app: &[u8]) -> AppMachine {
    let relay = Relay::start();
    let stub = GetStub::start();
    stub.set("/latest", common::get_stub::Route::Status(503));
    stub.set("/latest.json", common::get_stub::Route::Status(503));
    let (rel, _rel_build, next) = released("0123456789ab");
    let desktop = Desktop::new(&relay);
    desktop.releases.add(&next, triple(), &rel, None);
    desktop
        .releases
        .add_desktop(&next, app, signed_app(&next, app));
    let url = stub.url();
    let (m, key) = Machine::start(&relay, &desktop, &[("XSHELL_GET_URL", &url)]);
    let path = register_app(&m, VERSION);
    let host = desktop.host(key);
    let name = name_of(&desktop, host.id());
    wait("the installed app is reported", || {
        host.status().installed_desktop_version.as_deref() == Some(VERSION)
    });
    desktop.manager.set_latest_release(ver(&next));
    learn_app(&desktop, &next, signed_app(&next, app));
    wait("machine update offered", || {
        host.status().update_includes_desktop
    });
    if reachable {
        // The machine reads the app from the release server itself.
        let app_path = format!("/release/v{next}/xshell-x86_64.AppImage");
        stub.body(
            "/latest.json",
            serde_json::json!({"version": next, "platforms": {"linux-x86_64-appimage": {
                "url": format!("{url}{app_path}"), "signature": signed_app(&next, app)}}})
            .to_string(),
        );
        stub.body(&app_path, app.to_vec());
    }
    AppMachine {
        _relay: relay,
        stub,
        desktop,
        m,
        host,
        name,
        path,
        next,
    }
}

impl AppMachine {
    /// Update now: refused at once with a message that starts with `marker` (the frontend
    /// shows its approved words for it), the update over and failed, nothing changed.
    fn refused_with(&self, marker: &str) {
        let before = self.host.status().link_generation;
        let pid = self.m.pid();
        let started = Instant::now();
        let e = reply(|w| self.host.upgrade(w)).unwrap_err();
        assert!(
            e.message.starts_with(marker),
            "{marker}: {e:?}\n{}",
            self.m.log()
        );
        assert!(started.elapsed() < WAIT, "answered at once");
        let s = self.host.status();
        assert!(s.usable() && s.phase.is_none(), "{s:?}");
        assert_eq!(
            s.error_hint,
            Some(xshell_hostlink::HostErrorHint::UpdateFailed)
        );
        assert!(
            s.last_error
                .as_deref()
                .is_some_and(|l| l.starts_with(marker)),
            "{s:?}"
        );
        assert_eq!(s.link_generation, before, "no restart");
        assert!(alive(pid));
        assert_eq!(fs::read(&self.path).unwrap(), fake_appimage("installed"));
        let _ = (&self.desktop, &self.name, &self.next, &self.stub);
    }
}

/// M3: the machine's Daemon downloads a tampered xshell app and refuses it; the asking
/// Desktop ends the update at once with `update-desktop-bad`, not "hasn't reconnected".
#[test]
fn machine_refusing_a_tampered_app_reports_it_at_once() {
    let app = fake_appimage("next");
    let am = app_machine(true, &app);
    let mut tampered = app.clone();
    tampered.extend_from_slice(b"tampered");
    am.stub.body(
        &format!("/release/v{}/xshell-x86_64.AppImage", am.next),
        tampered,
    );
    am.refused_with(xshell_hostlink::handle::MARK_DESKTOP_BAD);
}

/// The app on that machine is updating itself (it holds `~/.xshell/desktop.lock`).
#[test]
fn machine_with_an_app_updating_itself_reports_busy() {
    let app = fake_appimage("next");
    let am = app_machine(true, &app);
    let lock_path = am.m.h.home().join(".xshell/desktop.lock");
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .unwrap();
    lock.try_lock().unwrap();
    am.refused_with(xshell_hostlink::handle::MARK_DESKTOP_BUSY);
    drop(lock);
}

/// The app is larger than the machine takes.
#[test]
fn machine_refusing_an_oversized_app_reports_no_room() {
    let app = fake_appimage("next");
    let am = app_machine(true, &app);
    am.stub.set(
        &format!("/release/v{}/xshell-x86_64.AppImage", am.next),
        common::get_stub::Route::Declared(xshell_protocol::msg::STAGE_DESKTOP_MAX_BYTES + 1),
    );
    am.refused_with(xshell_hostlink::handle::MARK_DESKTOP_NO_ROOM);
}

/// D13: the registered app went away meanwhile; the stage of the app is refused.
#[test]
fn machine_without_its_app_any_more_reports_it_changed() {
    let app = fake_appimage("next");
    let am = app_machine(false, &app);
    fs::remove_file(&am.path).unwrap();
    let before = am.host.status().link_generation;
    let e = reply(|w| am.host.upgrade(w)).unwrap_err();
    assert!(
        e.message
            .starts_with(xshell_hostlink::handle::MARK_DESKTOP_CHANGED),
        "{e:?}"
    );
    let s = am.host.status();
    assert!(s.usable() && s.phase.is_none(), "{s:?}");
    assert_eq!(s.link_generation, before);
}

/// D13: the app on that machine is not older than the one sent (installed meanwhile): the
/// approved "already up to date" text, nothing sent past the refusal.
#[test]
fn machine_with_a_newer_app_meanwhile_reports_up_to_date() {
    let app = fake_appimage("next");
    let am = app_machine(false, &app);
    // The marker beside the AppImage now names the release (bound to the file's bytes).
    let installed = fs::read(&am.path).unwrap();
    let sha = {
        use sha2::Digest;
        format!("{:x}", sha2::Sha256::digest(&installed))
    };
    fs::write(
        am.path.with_file_name("xshell.AppImage.version"),
        xshell_hostlink::desktop_install::marker_text(&ver(&am.next), &sha),
    )
    .unwrap();
    let e = reply(|w| am.host.upgrade(w)).unwrap_err();
    assert_eq!(
        e.message,
        format!("{} is already up to date.", am.name),
        "{e:?}"
    );
    let s = am.host.status();
    assert!(s.usable() && s.phase.is_none(), "{s:?}");
}
