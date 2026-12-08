//! The latest xshell releases, as the release server says (D3 of the update-from-get
//! design, D16-D18 of ADR-0022): read at start, every 3 hours and whenever the Release
//! Channel changes, on a thread of its own, never holding up startup. `<get>/latest` is the
//! stable pointer; `<get>/dev/latest` is asked as well while this Desktop follows dev. Ring
//! Hosts that update themselves (`daemon.update-latest`) are offered the followed channel's
//! newest version when it is newer than theirs. An unknown answer (offline, an error) keeps
//! the last value this run knew; with none known, nothing is offered to them.
//!
//! The base is `https://get.xshell.sh`, overridden by `XSHELL_GET_URL` (tests and end-to-end
//! runs point it at a local stub). The default base is followed over https only; an override
//! never goes through a proxy.
use std::ffi::OsString;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use xshell_hostlink::{Channel, Manager};

/// The release server.
pub const GET_BASE_DEFAULT: &str = "https://get.xshell.sh";
/// How often the latest release is asked for again.
const EVERY: Duration = Duration::from_secs(3 * 60 * 60);
/// The longest `/latest` answer: one version line.
const LATEST_MAX: usize = 64;

/// The release server's base and whether it is followed over https only (the default base).
/// An empty `XSHELL_GET_URL` counts as unset.
pub fn get_base(env: &dyn Fn(&str) -> Option<OsString>) -> (String, bool) {
    match env("XSHELL_GET_URL")
        .and_then(|v| v.into_string().ok())
        .filter(|v| !v.is_empty())
    {
        Some(v) => (v, false),
        None => (GET_BASE_DEFAULT.to_string(), true),
    }
}

/// A client for the release server: connect 10 s, whole request 30 s, at most 5 redirects.
pub(crate) fn client(https_only: bool) -> Result<reqwest::Client, String> {
    client_with(https_only, Duration::from_secs(30))
}

/// [`client`] with another whole-request timeout (a build download).
pub(crate) fn client_with(https_only: bool, timeout: Duration) -> Result<reqwest::Client, String> {
    crate::install_tls_provider();
    let mut b = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::limited(5))
        .https_only(https_only)
        .user_agent(concat!("xshell/", env!("CARGO_PKG_VERSION")));
    if !https_only {
        b = b.no_proxy();
    }
    b.build().map_err(|e| e.to_string())
}

/// `<base><path>` (`/latest`, `/dev/latest`): a version line of at most 64 bytes.
async fn fetch_pointer(
    client: &reqwest::Client,
    base: &str,
    path: &str,
) -> Result<semver::Version, String> {
    let url = format!("{}{path}", base.trim_end_matches('/'));
    let mut res = client
        .get(&url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("{url}: {e}"))?;
    let mut body = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|e| format!("{url}: {e}"))? {
        body.extend_from_slice(&chunk);
        if body.len() > LATEST_MAX {
            return Err(format!("{url}: the answer is too long"));
        }
    }
    let text = String::from_utf8_lossy(&body);
    semver::Version::parse(text.trim()).map_err(|e| format!("{url}: not a version: {e}"))
}

/// The Linux xshell app (slice 4) and the Windows installer (slice 5) one manifest
/// announces; `None` each when it lists none.
type Announced = (
    Option<xshell_release::LatestDesktop>,
    Option<xshell_release::LatestDesktop>,
);

/// `<base><path>` (`/latest.json`, `/dev/latest.json`): the Linux xshell app and the Windows
/// installer it announces. `Ok((None, None))`: there is none (404: a release server before
/// the xshell app updated itself); `Err`: not known now.
async fn fetch_desktop(
    client: &reqwest::Client,
    base: &str,
    path: &str,
) -> Result<Announced, String> {
    let url = format!("{}{path}", base.trim_end_matches('/'));
    let res = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("{url}: {e}"))?;
    if res.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok((None, None));
    }
    let mut res = res.error_for_status().map_err(|e| format!("{url}: {e}"))?;
    let mut body = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|e| format!("{url}: {e}"))? {
        body.extend_from_slice(&chunk);
        if body.len() as u64 > xshell_release::LATEST_JSON_MAX {
            return Err(format!("{url}: the answer is too long"));
        }
    }
    let text = String::from_utf8_lossy(&body);
    let parse = |keys: &[&str]| match xshell_release::parse_latest_json(&text, keys) {
        Ok(d) => Ok(Some(d)),
        Err(xshell_release::LatestJsonError::NoPlatform) => Ok(None),
        Err(e) => Err(format!("{url}: {e}")),
    };
    Ok((
        parse(&xshell_release::DESKTOP_PLATFORM_KEYS)?,
        parse(&xshell_release::WINDOWS_PLATFORM_KEYS)?,
    ))
}

/// `<base>/latest`.
#[cfg(test)]
async fn fetch_latest(client: &reqwest::Client, base: &str) -> Result<semver::Version, String> {
    fetch_pointer(client, base, xshell_release::latest_path(Channel::Stable)).await
}

/// Ask once: the stable pointer, and the dev pointer while following dev. Only a version
/// updates the Manager, so a failure keeps the last known value. `Err` names what failed.
async fn refresh(manager: &Manager, client: &reqwest::Client, base: &str) -> Result<(), String> {
    let stable = fetch_pointer(client, base, xshell_release::latest_path(Channel::Stable)).await;
    let dev = if manager.release_channel() == Channel::Dev {
        Some(fetch_pointer(client, base, xshell_release::latest_path(Channel::Dev)).await)
    } else {
        None
    };
    let mut errors = Vec::new();
    let stable = stable.map_err(|e| errors.push(e)).ok();
    let dev = dev.and_then(|d| d.map_err(|e| errors.push(e)).ok());
    manager.set_latest_releases(stable, dev);
    // The xshell app each channel announces, for machine updates of Ring Hosts (slice 4).
    let mut channels = vec![Channel::Stable];
    if manager.release_channel() == Channel::Dev {
        channels.push(Channel::Dev);
    }
    for ch in channels {
        match fetch_desktop(client, base, xshell_release::latest_json_path(ch)).await {
            Ok((d, w)) => {
                manager.set_latest_desktop(ch, d);
                // Windows machines whose owning Desktop updates them (slice 5).
                manager.set_latest_windows(ch, w);
            }
            Err(e) => errors.push(e),
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Wakes the `latest-release` thread before its next period (a channel change).
#[derive(Default)]
pub struct Wake {
    asked: Mutex<bool>,
    cv: Condvar,
}

impl Wake {
    pub fn now(&self) {
        *self.asked.lock().unwrap() = true;
        self.cv.notify_all();
    }

    /// Wait `period` or until [`Wake::now`].
    fn wait(&self, period: Duration) {
        let g = self.asked.lock().unwrap();
        let (mut g, _) = self.cv.wait_timeout_while(g, period, |a| !*a).unwrap();
        *g = false;
    }
}

/// Start asking: now, then every 3 hours or when woken, on the thread `latest-release`.
pub fn spawn(manager: Arc<Manager>, (base, https_only): (String, bool), wake: Arc<Wake>) {
    let spawned = std::thread::Builder::new()
        .name("latest-release".into())
        .spawn(move || {
            let client = match client(https_only) {
                Ok(c) => c,
                Err(e) => {
                    crate::log!("WARN", "xshell: cannot ask for the latest release: {e}");
                    return;
                }
            };
            loop {
                if let Err(e) = tauri::async_runtime::block_on(refresh(&manager, &client, &base)) {
                    crate::log!("WARN", "xshell: latest release unknown: {e}");
                }
                wake.wait(EVERY);
            }
        });
    if let Err(e) = spawned {
        crate::log!("WARN", "xshell: cannot ask for the latest release: {e}");
    }
}

/// The `settings.json` key of this Desktop's Release Channel (D18; default stable).
pub const RELEASE_CHANNEL_KEY: &str = "release_channel";

/// The stored Release Channel: stable when unset or not a known name.
pub fn read_channel(store: Option<&dyn super::local::SettingStore>) -> Channel {
    store
        .and_then(|s| s.get(RELEASE_CHANNEL_KEY))
        .and_then(|v| v.as_str().and_then(Channel::parse))
        .unwrap_or_default()
}

/// `hosts_set_release_channel`: refuse an unknown name, store the channel, then follow it
/// at once and ask the release server again.
pub fn set_channel(
    store: Option<&dyn super::local::SettingStore>,
    manager: &Manager,
    wake: &Wake,
    name: &str,
) -> Result<(), String> {
    let channel =
        Channel::parse(name).ok_or_else(|| format!("unknown release channel {name:?}"))?;
    let store = store.ok_or("the settings cannot be saved")?;
    store.set_saved(
        RELEASE_CHANNEL_KEY,
        serde_json::Value::from(channel.as_str()),
    )?;
    manager.set_release_channel(channel);
    wake.now();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;

    /// Path → (status, extra header lines, body).
    type Routes = Arc<Mutex<HashMap<String, (u16, String, Vec<u8>)>>>;

    /// A loopback stand-in for the release server: path → (status, extra header, body);
    /// it logs every path asked for.
    struct Stub {
        base: String,
        hits: Arc<Mutex<Vec<String>>>,
        routes: Routes,
    }

    impl Stub {
        fn start() -> Stub {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", l.local_addr().unwrap());
            let hits: Arc<Mutex<Vec<String>>> = Arc::default();
            let routes: Routes = Arc::default();
            let (h, r) = (hits.clone(), routes.clone());
            std::thread::spawn(move || {
                for c in l.incoming() {
                    let Ok(c) = c else { return };
                    let mut rd = BufReader::new(c.try_clone().unwrap());
                    let mut line = String::new();
                    let _ = rd.read_line(&mut line);
                    let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                    loop {
                        let mut hl = String::new();
                        if rd.read_line(&mut hl).unwrap_or(0) == 0 || hl.trim().is_empty() {
                            break;
                        }
                    }
                    h.lock().unwrap().push(path.clone());
                    let (code, header, body) = r.lock().unwrap().get(&path).cloned().unwrap_or((
                        404,
                        String::new(),
                        Vec::new(),
                    ));
                    let mut w = c;
                    let _ = w.write_all(
                        format!(
                            "HTTP/1.1 {code} X\r\n{header}content-length: {}\r\nconnection: close\r\n\r\n",
                            body.len()
                        )
                        .as_bytes(),
                    );
                    let _ = w.write_all(&body);
                }
            });
            Stub { base, hits, routes }
        }

        fn body(&self, path: &str, body: &str) {
            self.routes
                .lock()
                .unwrap()
                .insert(path.into(), (200, String::new(), body.as_bytes().to_vec()));
        }

        fn status(&self, path: &str, code: u16) {
            self.routes
                .lock()
                .unwrap()
                .insert(path.into(), (code, String::new(), Vec::new()));
        }

        fn redirect(&self, path: &str, to: &str) {
            self.routes.lock().unwrap().insert(
                path.into(),
                (302, format!("location: {to}\r\n"), Vec::new()),
            );
        }

        fn hits(&self) -> Vec<String> {
            self.hits.lock().unwrap().clone()
        }
    }

    fn fetch(base: &str) -> Result<semver::Version, String> {
        let c = client(false).unwrap();
        tauri::async_runtime::block_on(fetch_latest(&c, base))
    }

    #[test]
    fn fetch_latest_parses_version_line() {
        let s = Stub::start();
        s.body("/latest", "1.6.0-rjw.5\n");
        assert_eq!(fetch(&s.base).unwrap().to_string(), "1.6.0-rjw.5");
        // A trailing slash on the base is fine.
        assert_eq!(
            fetch(&format!("{}/", s.base)).unwrap().to_string(),
            "1.6.0-rjw.5"
        );
    }

    #[test]
    fn fetch_latest_refuses_garbage_oversize_and_errors() {
        let s = Stub::start();
        s.body("/latest", "<html>hello</html>");
        assert!(fetch(&s.base).is_err());
        s.body("/latest", &"1".repeat(65));
        assert!(fetch(&s.base).unwrap_err().contains("too long"));
        s.status("/latest", 500);
        assert!(fetch(&s.base).is_err());
        s.status("/latest", 404);
        assert!(fetch(&s.base).is_err());
        // Nothing listens.
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = format!("http://{}", l.local_addr().unwrap());
        drop(l);
        assert!(fetch(&closed).is_err());
    }

    /// A failed fetch names its URL, and the log line keeps no user info or query of it.
    #[test]
    fn logged_fetch_errors_keep_no_credentials() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = format!(
            "http://user:pw-secret@{}/?sig=sig-secret",
            l.local_addr().unwrap()
        );
        drop(l);
        let e = fetch(&closed).unwrap_err();
        assert!(e.contains("pw-secret") || e.contains("sig-secret"), "{e}");
        let line = xshell_core::log_file::line(
            "WARN",
            format_args!("xshell: latest release unknown: {e}"),
        );
        assert!(!line.contains("secret"), "{line}");
        assert!(line.contains("http://127.0.0.1:"), "{line}");
    }

    #[test]
    fn fetch_latest_redirects_at_most_five() {
        let s = Stub::start();
        s.body("/v", "1.6.0-rjw.5\n");
        let chain = |n: usize| {
            for i in 0..n {
                let from = if i == 0 {
                    "/latest".to_string()
                } else {
                    format!("/r{i}")
                };
                let to = if i + 1 == n {
                    "/v".to_string()
                } else {
                    format!("/r{}", i + 1)
                };
                s.redirect(&from, &to);
            }
        };
        chain(5);
        assert_eq!(fetch(&s.base).unwrap().to_string(), "1.6.0-rjw.5");
        chain(6);
        assert!(fetch(&s.base).is_err());
    }

    /// The default base's rule: a plain http URL is refused before any request is made.
    #[test]
    fn https_only_client_refuses_http() {
        let s = Stub::start();
        s.body("/latest", "1.6.0-rjw.5\n");
        let c = client(true).unwrap();
        assert!(tauri::async_runtime::block_on(fetch_latest(&c, &s.base)).is_err());
        assert!(s.hits().is_empty(), "{:?}", s.hits());
    }

    #[test]
    fn get_base_override() {
        let none = |_: &str| None;
        assert_eq!(get_base(&none), (GET_BASE_DEFAULT.to_string(), true));
        let empty = |_: &str| Some(OsString::new());
        assert_eq!(get_base(&empty), (GET_BASE_DEFAULT.to_string(), true));
        let set = |k: &str| (k == "XSHELL_GET_URL").then(|| OsString::from("http://127.0.0.1:9"));
        assert_eq!(get_base(&set), ("http://127.0.0.1:9".to_string(), false));
    }

    #[test]
    fn refresh_failure_keeps_last_value() {
        use xshell_hostlink::transport::{CommandSpec, LocalShellTransport, Transport};
        use xshell_hostlink::{HostConfig, HostStatus, ManagerConfig, Observer, TransportFactory};
        use xshell_protocol::msg::TerminalInfo;
        struct NoHost;
        impl Transport for NoHost {
            fn command(&self, _: &str) -> CommandSpec {
                LocalShellTransport::default().command("exit 1")
            }
            fn describe(&self) -> String {
                "none".into()
            }
        }
        impl TransportFactory for NoHost {
            fn for_host(&self, _: &HostConfig) -> Box<dyn Transport> {
                Box::new(NoHost)
            }
        }
        struct Quiet;
        impl Observer for Quiet {
            fn status(&self, _: &HostStatus) {}
            fn terminals(&self, _: &str, _: &[TerminalInfo]) {}
        }
        let t = tempfile::tempdir().unwrap();
        let m = Manager::new(ManagerConfig::new(
            "1.6.0-rjw.4",
            Arc::new(NoHost),
            Arc::new(super::super::binaries::production_source(
                None,
                t.path().into(),
            )),
            Arc::new(Quiet),
        ));
        let s = Stub::start();
        let c = client(false).unwrap();
        assert_eq!(m.latest_release(), None);
        s.body("/latest", "1.6.0-rjw.5\n");
        tauri::async_runtime::block_on(refresh(&m, &c, &s.base)).unwrap();
        assert_eq!(m.latest_release().unwrap().to_string(), "1.6.0-rjw.5");
        // Offline, an error or garbage: the last value stays.
        for bad in [Some(500), Some(404), None] {
            match bad {
                Some(code) => s.status("/latest", code),
                None => s.body("/latest", "garbage"),
            }
            assert!(tauri::async_runtime::block_on(refresh(&m, &c, &s.base)).is_err());
            assert_eq!(m.latest_release().unwrap().to_string(), "1.6.0-rjw.5");
        }
        s.body("/latest", "1.6.0-rjw.6\n");
        tauri::async_runtime::block_on(refresh(&m, &c, &s.base)).unwrap();
        assert_eq!(m.latest_release().unwrap().to_string(), "1.6.0-rjw.6");
        // Stable never asks the dev pointer; dev asks both.
        assert!(!s.hits().iter().any(|h| h == "/dev/latest"));
        s.body("/dev/latest", "1.6.0-rjw.6.dev.2612051045\n");
        m.set_release_channel(Channel::Dev);
        tauri::async_runtime::block_on(refresh(&m, &c, &s.base)).unwrap();
        let l = m.latest_releases();
        assert_eq!(l.channel, Channel::Dev);
        assert_eq!(l.stable.unwrap().to_string(), "1.6.0-rjw.6");
        assert_eq!(
            l.dev.as_ref().unwrap().to_string(),
            "1.6.0-rjw.6.dev.2612051045"
        );
        // The dev pointer failing keeps its last value too.
        s.status("/dev/latest", 503);
        assert!(tauri::async_runtime::block_on(refresh(&m, &c, &s.base)).is_err());
        assert_eq!(m.latest_releases().dev, l.dev);
        // Back on stable: the dev value is forgotten and not asked again.
        m.set_release_channel(Channel::Stable);
        let asked = s.hits().iter().filter(|h| *h == "/dev/latest").count();
        tauri::async_runtime::block_on(refresh(&m, &c, &s.base)).unwrap();
        assert_eq!(m.latest_releases().dev, None);
        assert_eq!(
            s.hits().iter().filter(|h| *h == "/dev/latest").count(),
            asked
        );
        m.shutdown();
    }

    /// Slice 4: the xshell app each channel's `latest.json` announces reaches the Manager;
    /// no AppImage or no manifest is none; a failure keeps the last value.
    #[test]
    fn refresh_reads_the_desktop_manifests() {
        struct NoHost;
        impl xshell_hostlink::TransportFactory for NoHost {
            fn for_host(
                &self,
                _: &xshell_hostlink::HostConfig,
            ) -> Box<dyn xshell_hostlink::Transport> {
                unreachable!()
            }
        }
        struct Quiet;
        impl xshell_hostlink::Observer for Quiet {
            fn status(&self, _: &xshell_hostlink::HostStatus) {}
            fn terminals(&self, _: &str, _: &[xshell_protocol::msg::TerminalInfo]) {}
        }
        let t = tempfile::tempdir().unwrap();
        let m = Manager::new(xshell_hostlink::ManagerConfig::new(
            "1.6.0-rjw.15",
            Arc::new(NoHost),
            Arc::new(super::super::binaries::production_source(
                None,
                t.path().into(),
            )),
            Arc::new(Quiet),
        ));
        let manifest = |v: &str, key: &str| {
            serde_json::json!({"version": v, "platforms": {key: {"url": format!("https://h/{v}"), "signature": "c2ln"}}})
                .to_string()
        };
        let s = Stub::start();
        let c = client(false).unwrap();
        s.body("/latest", "1.6.0-rjw.15\n");
        s.body("/latest.json", &manifest("1.6.0-rjw.15", "linux-x86_64"));
        tauri::async_runtime::block_on(refresh(&m, &c, &s.base)).unwrap();
        let l = m.latest_releases();
        let d = l.desktop_stable.unwrap();
        assert_eq!(d.version.to_string(), "1.6.0-rjw.15");
        assert_eq!(d.url, "https://h/1.6.0-rjw.15");
        assert_eq!(l.desktop_dev, None);
        assert!(!s.hits().iter().any(|h| h == "/dev/latest.json"));
        assert_eq!(l.windows_stable, None, "no Windows installer listed");
        // Slice 5: the Windows installer from the same manifest, beside the AppImage.
        s.body(
            "/latest.json",
            &serde_json::json!({"version": "1.6.0-rjw.15", "platforms": {
                "linux-x86_64": {"url": "https://h/a", "signature": "c2ln"},
                "windows-x86_64-nsis": {"url": "https://h/setup.exe", "signature": "c2ln"}}})
            .to_string(),
        );
        tauri::async_runtime::block_on(refresh(&m, &c, &s.base)).unwrap();
        let l = m.latest_releases();
        assert_eq!(l.windows_stable.unwrap().url, "https://h/setup.exe");
        assert_eq!(l.desktop_stable.unwrap().url, "https://h/a");
        // A server error keeps it.
        s.status("/latest.json", 503);
        assert!(tauri::async_runtime::block_on(refresh(&m, &c, &s.base)).is_err());
        assert!(m.latest_releases().desktop_stable.is_some());
        // No Linux AppImage listed: none.
        s.body("/latest.json", &manifest("1.6.0-rjw.15", "darwin-aarch64"));
        tauri::async_runtime::block_on(refresh(&m, &c, &s.base)).unwrap();
        assert_eq!(m.latest_releases().desktop_stable, None);
        // Dev asks the dev manifest too.
        s.body("/latest.json", &manifest("1.6.0-rjw.15", "linux-x86_64"));
        s.body("/dev/latest", "1.6.0-rjw.15.dev.2612051045\n");
        s.body(
            "/dev/latest.json",
            &manifest("1.6.0-rjw.15.dev.2612051045", "linux-x86_64-appimage"),
        );
        m.set_release_channel(Channel::Dev);
        tauri::async_runtime::block_on(refresh(&m, &c, &s.base)).unwrap();
        let l = m.latest_releases();
        assert_eq!(
            l.desktop(Channel::Dev).unwrap().version.to_string(),
            "1.6.0-rjw.15.dev.2612051045"
        );
        assert_eq!(
            l.desktop(Channel::Stable).unwrap().version.to_string(),
            "1.6.0-rjw.15"
        );
        // Back on stable: the dev manifest is forgotten.
        m.set_release_channel(Channel::Stable);
        assert_eq!(m.latest_releases().desktop_dev, None);
        m.shutdown();
    }

    #[test]
    fn stored_channel_defaults_to_stable() {
        struct Mem(Mutex<Option<serde_json::Value>>);
        impl super::super::local::SettingStore for Mem {
            fn get(&self, _: &str) -> Option<serde_json::Value> {
                self.0.lock().unwrap().clone()
            }
            fn set_saved(&self, _: &str, v: serde_json::Value) -> Result<(), String> {
                *self.0.lock().unwrap() = Some(v);
                Ok(())
            }
        }
        assert_eq!(read_channel(None), Channel::Stable);
        for (v, want) in [
            (None, Channel::Stable),
            (Some(serde_json::json!("dev")), Channel::Dev),
            (Some(serde_json::json!("stable")), Channel::Stable),
            (Some(serde_json::json!("canary")), Channel::Stable),
            (Some(serde_json::json!(true)), Channel::Stable),
        ] {
            let m = Mem(Mutex::new(v));
            assert_eq!(read_channel(Some(&m)), want);
        }
    }

    #[test]
    fn set_channel_stores_and_follows_at_once() {
        struct Mem(Mutex<Option<serde_json::Value>>);
        impl super::super::local::SettingStore for Mem {
            fn get(&self, _: &str) -> Option<serde_json::Value> {
                self.0.lock().unwrap().clone()
            }
            fn set_saved(&self, k: &str, v: serde_json::Value) -> Result<(), String> {
                assert_eq!(k, RELEASE_CHANNEL_KEY);
                *self.0.lock().unwrap() = Some(v);
                Ok(())
            }
        }
        struct NoHost;
        impl xshell_hostlink::TransportFactory for NoHost {
            fn for_host(
                &self,
                _: &xshell_hostlink::HostConfig,
            ) -> Box<dyn xshell_hostlink::Transport> {
                unreachable!()
            }
        }
        struct Quiet;
        impl xshell_hostlink::Observer for Quiet {
            fn status(&self, _: &xshell_hostlink::HostStatus) {}
            fn terminals(&self, _: &str, _: &[xshell_protocol::msg::TerminalInfo]) {}
        }
        let t = tempfile::tempdir().unwrap();
        let m = Manager::new(xshell_hostlink::ManagerConfig::new(
            "1.6.0-rjw.15",
            Arc::new(NoHost),
            Arc::new(super::super::binaries::production_source(
                None,
                t.path().into(),
            )),
            Arc::new(Quiet),
        ));
        let store = Mem(Mutex::new(None));
        let wake = Wake::default();
        assert!(set_channel(Some(&store), &m, &wake, "canary").is_err());
        assert!(set_channel(None, &m, &wake, "dev").is_err());
        assert_eq!(m.release_channel(), Channel::Stable);
        assert_eq!(*store.0.lock().unwrap(), None);
        set_channel(Some(&store), &m, &wake, "dev").unwrap();
        assert_eq!(m.release_channel(), Channel::Dev);
        assert_eq!(read_channel(Some(&store)), Channel::Dev);
        assert!(
            *wake.asked.lock().unwrap(),
            "the release server is asked again"
        );
        set_channel(Some(&store), &m, &wake, "stable").unwrap();
        assert_eq!(m.release_channel(), Channel::Stable);
        assert_eq!(*store.0.lock().unwrap(), Some(serde_json::json!("stable")));
        m.shutdown();
    }

    #[test]
    fn wake_ends_the_wait_early() {
        let w = Arc::new(Wake::default());
        let w2 = w.clone();
        let t = std::thread::spawn(move || {
            let at = std::time::Instant::now();
            w2.wait(Duration::from_secs(30));
            at.elapsed()
        });
        std::thread::sleep(Duration::from_millis(50));
        w.now();
        assert!(t.join().unwrap() < Duration::from_secs(5));
    }
}
