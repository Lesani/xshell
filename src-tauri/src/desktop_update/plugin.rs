//! [`ReleaseCheck`] through the Tauri updater plugin: the channel's `latest.json` on the
//! release server, checked and downloaded by the plugin, which verifies the signature with
//! the built-in key and, with `requireSignedVersion`, that the signature was made for the
//! announced version. The plugin's own install is never used (see [`super::install`]).

use super::offer::accept;
use super::{ErrorKind, Offer, ReleaseCheck, UpdateError};
use semver::Version;
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Runtime};
use tauri_plugin_updater::UpdaterExt as _;
use xshell_release::Channel;

/// A check's whole request.
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
/// A download's whole request (an AppImage is about 85 MiB).
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);

pub struct PluginCheck<R: Runtime> {
    app: AppHandle<R>,
    /// The release server and whether it is followed over https only (the default base).
    base: String,
    https_only: bool,
    current: Version,
    /// Windows (slice 5): run before the installer starts, in place of the plugin's
    /// default cleanup (it must call `cleanup_before_exit` itself).
    before_exit: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Set once the orderly exit for the installer ran (slice 5): the Host links and the
/// GUI-bound Daemon are gone, so a failed installer start relaunches the Desktop.
pub static EXITED_FOR_INSTALLER: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The NSIS installer's arguments, as the plugin passes them in its passive install mode
/// (`plugins.updater.windows.installMode`): passive, update mode, restart xshell afterwards.
pub const INSTALLER_ARGS: [&str; 3] = ["/P", "/UPDATE", "/R"];

/// Start the installer of `offer` ourselves (amendment 19), as the plugin's Windows install
/// would, but so that its process is known: verify `bytes` against the offer (signature and
/// signed version), write them where the plugin would (`%TEMP%\<app>-<version>-updater-*\
/// <app>-<version>-installer.exe`, swept later), run `before_exit` (this Desktop's orderly
/// exit), then start the installer and answer its process. `Err` before `before_exit`
/// changed nothing; after it, the caller relaunches.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn launch_installer(
    offer: &Offer,
    bytes: &[u8],
    app_name: &str,
    before_exit: &dyn Fn(),
) -> Result<Option<xshell_core::installation::ProcessId>, UpdateError> {
    let update = offer
        .handle
        .downcast_ref::<tauri_plugin_updater::Update>()
        .ok_or_else(|| UpdateError::new(ErrorKind::Failed, "the offer has no installer"))?;
    update.verify(bytes).map_err(classify)?;
    if !bytes.starts_with(b"MZ") {
        return Err(UpdateError::new(
            ErrorKind::Failed,
            "not a Windows installer",
        ));
    }
    let v = &update.version;
    let dir = std::env::temp_dir().join(format!(
        "{app_name}-{v}-updater-{}",
        uuid::Uuid::new_v4().simple()
    ));
    let exe = dir.join(format!("{app_name}-{v}-installer.exe"));
    std::fs::create_dir(&dir)
        .and_then(|()| std::fs::write(&exe, bytes))
        .map_err(|e| {
            UpdateError::new(ErrorKind::Failed, format!("cannot save the installer: {e}"))
        })?;
    before_exit();
    let child = std::process::Command::new(&exe)
        .args(INSTALLER_ARGS)
        .spawn()
        .map_err(|e| {
            UpdateError::new(
                ErrorKind::Failed,
                format!("cannot start the installer: {e}"),
            )
        })?;
    Ok(xshell_core::installation::process_identity(child.id()))
}

/// The `latest.json` of an installer another Desktop sent (slice 5): the version, and the
/// signature under every key the plugin may look up; the URL is never used.
fn staged_manifest(version: &Version, signature: &str) -> serde_json::Value {
    let entry = serde_json::json!({"url": "https://staged.invalid/xshell", "signature": signature});
    let mut platforms = serde_json::Map::new();
    for key in [
        "windows-x86_64-nsis",
        "windows-x86_64",
        "linux-x86_64-appimage",
        "linux-x86_64",
        "linux-aarch64",
        "darwin-aarch64",
        "darwin-x86_64",
    ] {
        platforms.insert(key.into(), entry.clone());
    }
    serde_json::json!({"version": version.to_string(), "platforms": platforms})
}

impl<R: Runtime> PluginCheck<R> {
    pub fn new(app: AppHandle<R>, (base, https_only): (String, bool), current: Version) -> Self {
        Self {
            app,
            base,
            https_only,
            current,
            before_exit: None,
        }
    }

    /// Slice 5: what runs before the Windows installer starts.
    pub fn with_before_exit(mut self, f: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.before_exit = Some(f);
        self
    }

    fn updater(&self, channel: Channel) -> Result<tauri_plugin_updater::Updater, String> {
        // The plugin's reqwest has no provider of its own (`rustls-no-provider`).
        crate::install_tls_provider();
        let url = format!(
            "{}{}",
            self.base.trim_end_matches('/'),
            xshell_release::latest_json_path(channel)
        );
        let url = tauri::Url::parse(&url).map_err(|e| format!("{url}: {e}"))?;
        let https_only = self.https_only;
        let mut b = self
            .app
            .updater_builder()
            .endpoints(vec![url])
            .map_err(|e| e.to_string())?
            .version_comparator(move |current, release| {
                accept(&current, channel, &release.version).is_ok()
            })
            .timeout(CHECK_TIMEOUT)
            // Check and download alike: the default base over https only; an override (a
            // local stub) never through a proxy.
            .configure_client(move |c| c.https_only(https_only));
        if !https_only {
            b = b.no_proxy();
        }
        if let Some(f) = self.before_exit.clone() {
            b = b.on_before_exit(move || f());
        }
        b.build().map_err(|e| e.to_string())
    }
}

impl<R: Runtime> ReleaseCheck for PluginCheck<R> {
    fn check(&self, channel: Channel) -> Result<Option<Offer>, String> {
        let not_found = |e: &tauri_plugin_updater::Error| {
            matches!(
                e,
                tauri_plugin_updater::Error::TargetNotFound(_)
                    | tauri_plugin_updater::Error::TargetsNotFound(_)
            )
        };
        let updater = self.updater(channel)?;
        let update = match tauri::async_runtime::block_on(updater.check()) {
            Ok(Some(u)) => u,
            Ok(None) => return Ok(None),
            // The dev manifest has no build for this platform (a dev build published without
            // a Windows installer): follow stable's (slice 2 amendment 13, slice 5). The
            // offer stays one of the followed channel.
            Err(e) if not_found(&e) && channel == Channel::Dev => {
                match tauri::async_runtime::block_on(self.updater(Channel::Stable)?.check()) {
                    Ok(Some(u)) => u,
                    Ok(None) => return Ok(None),
                    Err(e) if not_found(&e) => return Ok(None),
                    Err(e) => return Err(e.to_string()),
                }
            }
            // No build for this platform in the manifest: nothing to offer here.
            Err(e) if not_found(&e) => return Ok(None),
            Err(e) => return Err(e.to_string()),
        };
        let version = Version::parse(&update.version).map_err(|e| e.to_string())?;
        // Asserted again after the plugin's comparator: stable never takes a dev build and
        // nothing older or equal is offered.
        if accept(&self.current, channel, &version).is_err() {
            return Ok(None);
        }
        let date = update
            .raw_json
            .get("pub_date")
            .and_then(|d| d.as_str())
            .map(str::to_string);
        Ok(Some(Offer {
            version,
            notes: update.body.clone(),
            date,
            channel,
            handle: Arc::new(update),
        }))
    }

    fn download(
        &self,
        offer: &Offer,
        progress: &mut dyn FnMut(u64, Option<u64>),
    ) -> Result<Vec<u8>, UpdateError> {
        let mut update = offer
            .handle
            .downcast_ref::<tauri_plugin_updater::Update>()
            .ok_or_else(|| UpdateError::new(ErrorKind::Failed, "the offer has no download"))?
            .clone();
        update.timeout = Some(DOWNLOAD_TIMEOUT);
        let mut done = 0u64;
        let r = tauri::async_runtime::block_on(update.download(
            |n, total| {
                done += n as u64;
                progress(done, total);
            },
            || {},
        ));
        r.map_err(classify)
    }

    fn staged(
        &self,
        channel: Channel,
        version: &Version,
        signature: &str,
        bytes: &[u8],
    ) -> Result<Offer, UpdateError> {
        let updater = self
            .updater(channel)
            .map_err(|e| UpdateError::new(ErrorKind::Failed, e))?;
        // `restore_update` forces the signed-version check; the comparator applies the offer
        // rules (newer, no dev build on stable).
        let update = updater
            .restore_update(staged_manifest(version, signature))
            .map_err(classify)?
            .ok_or_else(|| {
                UpdateError::new(
                    ErrorKind::BadSignature,
                    format!("{version} is not an update on {channel}"),
                )
            })?;
        update.verify(bytes).map_err(classify)?;
        Ok(Offer {
            version: version.clone(),
            notes: None,
            date: None,
            channel,
            handle: Arc::new(update),
        })
    }
}

/// What a plugin error means to the person.
pub fn classify(e: tauri_plugin_updater::Error) -> UpdateError {
    use tauri_plugin_updater::Error as E;
    let kind = match &e {
        E::Minisign(_)
        | E::Base64(_)
        | E::SignatureUtf8(_)
        | E::SignedVersionMismatch { .. }
        | E::MissingSignedVersion => ErrorKind::BadSignature,
        E::Reqwest(r) if r.is_status() => ErrorKind::Failed,
        E::Reqwest(_) => ErrorKind::Offline,
        _ => ErrorKind::Failed,
    };
    UpdateError::new(kind, e.to_string())
}

/// Whether `base` names this machine (a local release-server stub).
fn is_loopback(base: &str) -> bool {
    let Ok(u) = tauri::Url::parse(base) else {
        return false;
    };
    let Some(host) = u.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => host.eq_ignore_ascii_case("localhost"),
    }
}

/// Release builds refuse a plain-http update endpoint. The local release-server stub of
/// tests and end-to-end runs is `http://127.0.0.1:…`, so when the base is overridden
/// (`XSHELL_GET_URL`) and names this machine, the plugin is configured with
/// `dangerousInsecureTransportProtocol`. Nothing else ever sets it. Returns whether it did.
pub fn allow_loopback_http(config: &mut tauri::Config, (base, https_only): (&str, bool)) -> bool {
    if https_only || !is_loopback(base) {
        return false;
    }
    match config.plugins.0.get_mut("updater") {
        Some(serde_json::Value::Object(updater)) => {
            updater.insert(
                "dangerousInsecureTransportProtocol".into(),
                serde_json::Value::Bool(true),
            );
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::TcpListener;
    use std::sync::Mutex;
    use xshell_release::test_sign::{keygen, SecretKey};

    #[test]
    fn loopback_override_only_for_an_overridden_local_base() {
        let conf = || {
            let mut c = tauri::Config::default();
            c.plugins.0.insert(
                "updater".into(),
                serde_json::json!({"pubkey": "k", "requireSignedVersion": true}),
            );
            c
        };
        let flag = |c: &tauri::Config| {
            c.plugins.0["updater"]["dangerousInsecureTransportProtocol"].clone()
        };
        for base in [
            "http://127.0.0.1:8099",
            "http://127.1.2.3",
            "http://localhost:1/",
            "http://[::1]:80",
        ] {
            let mut c = conf();
            assert!(allow_loopback_http(&mut c, (base, false)), "{base}");
            assert_eq!(flag(&c), serde_json::json!(true));
        }
        for (base, https_only) in [
            ("https://get.xshell.sh", true),
            ("http://127.0.0.1:8099", true),
            ("http://10.0.0.5:8099", false),
            ("http://get.example", false),
            ("http://localhost.example", false),
            ("not a url", false),
        ] {
            let mut c = conf();
            assert!(!allow_loopback_http(&mut c, (base, https_only)), "{base}");
            assert_eq!(flag(&c), serde_json::Value::Null);
        }
        // The shipped configuration has an updater section and never the flag itself.
        let shipped: serde_json::Value =
            serde_json::from_str(include_str!("../../tauri.conf.json")).unwrap();
        let u = &shipped["plugins"]["updater"];
        assert_eq!(u["requireSignedVersion"], serde_json::json!(true));
        assert_eq!(
            u["dangerousInsecureTransportProtocol"],
            serde_json::Value::Null
        );
        assert_eq!(
            u["endpoints"],
            serde_json::Value::Null,
            "no upstream endpoint"
        );
    }

    /// Path → body; logs paths asked for.
    type Routes = Arc<Mutex<std::collections::HashMap<String, Vec<u8>>>>;

    struct Stub {
        base: String,
        routes: Routes,
    }

    impl Stub {
        fn start() -> Stub {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", l.local_addr().unwrap());
            let routes: Routes = Arc::default();
            let r = routes.clone();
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
                    let body = r.lock().unwrap().get(&path).cloned();
                    let mut w = c;
                    let head = match &body {
                        Some(b) => format!(
                            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            b.len()
                        ),
                        None => "HTTP/1.1 404 X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                            .to_string(),
                    };
                    let _ = w.write_all(head.as_bytes());
                    let _ = w.write_all(&body.unwrap_or_default());
                }
            });
            Stub { base, routes }
        }

        fn put(&self, path: &str, body: impl Into<Vec<u8>>) {
            self.routes.lock().unwrap().insert(path.into(), body.into());
        }
    }

    fn appimage(tag: &str) -> Vec<u8> {
        let mut b = b"\x7fELF\x02\x01\x01\0AI\x02\0\0\0\0\0".to_vec();
        b.extend_from_slice(tag.as_bytes());
        b
    }

    /// A mock app whose updater verifies with `pubkey` (current version 0.1.0).
    fn app(pubkey: &str, base: &str) -> tauri::App<tauri::test::MockRuntime> {
        let mut ctx = tauri::test::mock_context(tauri::test::noop_assets());
        ctx.config_mut().plugins.0.insert(
            "updater".into(),
            serde_json::json!({"pubkey": "unused", "requireSignedVersion": true}),
        );
        assert!(allow_loopback_http(ctx.config_mut(), (base, false)));
        tauri::test::mock_builder()
            .plugin(tauri_plugin_updater::Builder::new().pubkey(pubkey).build())
            .build(ctx)
            .unwrap()
    }

    /// Publish `bytes` at `/release/<file>` and a manifest at `/dev/latest.json` announcing
    /// `announced`, signed with `key` for `signed_for` (`None`: no version in the comment).
    fn publish(
        stub: &Stub,
        key: &SecretKey,
        announced: &str,
        signed_for: Option<&str>,
        bytes: &[u8],
        served: &[u8],
    ) {
        let comment = match signed_for {
            Some(v) => format!("timestamp:1764900000\tfile:xshell-x86_64.AppImage\tversion:{v}"),
            None => "timestamp:1764900000\tfile:xshell-x86_64.AppImage".to_string(),
        };
        let sig = key.sign_with_comment(bytes, &comment);
        let url = format!("{}/release/x.AppImage", stub.base);
        let entry = serde_json::json!({"url": url, "signature": sig});
        let manifest = serde_json::json!({
            "version": announced,
            "notes": "What changed",
            "pub_date": "2026-12-05T12:00:00Z",
            "platforms": {"linux-x86_64": entry, "linux-x86_64-appimage": entry,
                          "windows-x86_64": entry, "darwin-aarch64": entry,
                          "darwin-x86_64": entry, "linux-aarch64": entry}
        });
        stub.put("/dev/latest.json", manifest.to_string());
        stub.put("/release/x.AppImage", served.to_vec());
    }

    type Checked = Result<Option<Offer>, String>;
    type Downloaded = Option<Result<Vec<u8>, UpdateError>>;

    fn fetch(key_pub: &str, stub: &Stub, channel: Channel) -> (Checked, Downloaded) {
        let app = app(key_pub, &stub.base);
        let check = PluginCheck::new(
            app.handle().clone(),
            (stub.base.clone(), false),
            Version::parse("0.1.0").unwrap(),
        );
        let offer = check.check(channel);
        let dl = match &offer {
            Ok(Some(o)) => Some(check.download(o, &mut |_, _| {})),
            _ => None,
        };
        (offer, dl)
    }

    #[test]
    fn plugin_verifies_key_bytes_and_signed_version() {
        let stub = Stub::start();
        let key = keygen();
        let pubkey = key.public_b64();
        let n1 = appimage("0.2.0");

        // A good build.
        publish(&stub, &key, "0.2.0", Some("0.2.0"), &n1, &n1);
        let (offer, dl) = fetch(&pubkey, &stub, Channel::Dev);
        let offer = offer.unwrap().expect("offered");
        assert_eq!(offer.version.to_string(), "0.2.0");
        assert_eq!(offer.notes.as_deref(), Some("What changed"));
        assert_eq!(offer.date.as_deref(), Some("2026-12-05T12:00:00Z"));
        assert_eq!(dl.unwrap().unwrap(), n1);

        // Replay: N+1's bytes and signature announced as N+2.
        publish(&stub, &key, "0.3.0", Some("0.2.0"), &n1, &n1);
        let (_, dl) = fetch(&pubkey, &stub, Channel::Dev);
        let e = dl.unwrap().unwrap_err();
        assert_eq!(e.kind, ErrorKind::BadSignature, "{}", e.detail);
        assert!(
            e.detail.contains("signed for version 0.2.0"),
            "{}",
            e.detail
        );

        // A signature without a version.
        publish(&stub, &key, "0.2.0", None, &n1, &n1);
        let (_, dl) = fetch(&pubkey, &stub, Channel::Dev);
        let e = dl.unwrap().unwrap_err();
        assert_eq!(e.kind, ErrorKind::BadSignature);
        assert!(e.detail.contains("requireSignedVersion"), "{}", e.detail);

        // A foreign key.
        let foreign = keygen();
        publish(&stub, &foreign, "0.2.0", Some("0.2.0"), &n1, &n1);
        let (_, dl) = fetch(&pubkey, &stub, Channel::Dev);
        assert_eq!(dl.unwrap().unwrap_err().kind, ErrorKind::BadSignature);

        // Tampered bytes.
        let mut bad = n1.clone();
        *bad.last_mut().unwrap() ^= 1;
        publish(&stub, &key, "0.2.0", Some("0.2.0"), &n1, &bad);
        let (_, dl) = fetch(&pubkey, &stub, Channel::Dev);
        assert_eq!(dl.unwrap().unwrap_err().kind, ErrorKind::BadSignature);
    }

    #[test]
    fn plugin_check_applies_the_offer_rules() {
        let stub = Stub::start();
        let key = keygen();
        let pubkey = key.public_b64();
        let b = appimage("x");
        // Not newer than 0.1.0.
        publish(&stub, &key, "0.1.0", Some("0.1.0"), &b, &b);
        assert!(fetch(&pubkey, &stub, Channel::Dev).0.unwrap().is_none());
        // A dev build: offered on dev, never on stable (stable reads /latest.json, served
        // the dev manifest here to show the assertion, not the URL, refuses it).
        let dev = "0.2.0-a.dev.2612051200";
        publish(&stub, &key, dev, Some(dev), &b, &b);
        assert!(fetch(&pubkey, &stub, Channel::Dev).0.unwrap().is_some());
        let manifest = stub.routes.lock().unwrap()["/dev/latest.json"].clone();
        stub.put("/latest.json", manifest);
        assert!(fetch(&pubkey, &stub, Channel::Stable).0.unwrap().is_none());
    }

    /// Slice 5: an installer another Desktop sent is verified like a download: the key, the
    /// version its signature names, the bytes; not newer or dev on stable is refused.
    #[test]
    fn staged_installer_is_verified_by_the_plugin() {
        let stub = Stub::start();
        let key = keygen();
        let app = app(&key.public_b64(), &stub.base);
        let check = PluginCheck::new(
            app.handle().clone(),
            (stub.base.clone(), false),
            Version::parse("0.1.0").unwrap(),
        );
        let bytes = b"MZ installer 0.2.0".to_vec();
        let sig = |k: &SecretKey, v: &str| {
            k.sign_with_comment(
                &bytes,
                &format!("timestamp:1\tfile:xshell-windows-x86_64-setup.exe\tversion:{v}"),
            )
        };
        let v2 = Version::parse("0.2.0").unwrap();
        let o = check
            .staged(Channel::Stable, &v2, &sig(&key, "0.2.0"), &bytes)
            .unwrap();
        assert_eq!(
            (o.version.to_string(), o.channel),
            ("0.2.0".into(), Channel::Stable)
        );
        let bad = |r: Result<Offer, UpdateError>| r.err().map(|e| e.kind);
        assert_eq!(
            bad(check.staged(Channel::Stable, &v2, &sig(&key, "0.3.0"), &bytes)),
            Some(ErrorKind::BadSignature),
            "signed for another version"
        );
        assert_eq!(
            bad(check.staged(Channel::Stable, &v2, &sig(&keygen(), "0.2.0"), &bytes)),
            Some(ErrorKind::BadSignature),
            "a foreign key"
        );
        let mut tampered = bytes.clone();
        tampered[0] ^= 1;
        assert_eq!(
            bad(check.staged(Channel::Stable, &v2, &sig(&key, "0.2.0"), &tampered)),
            Some(ErrorKind::BadSignature)
        );
        let old = Version::parse("0.1.0").unwrap();
        assert!(check
            .staged(Channel::Stable, &old, &sig(&key, "0.1.0"), &bytes)
            .is_err());
        let dev = Version::parse("0.2.0-a.dev.1").unwrap();
        assert!(check
            .staged(Channel::Stable, &dev, &sig(&key, "0.2.0-a.dev.1"), &bytes)
            .is_err());
    }

    /// Slice 5 (amendment 13): a dev manifest without a build for this platform falls back
    /// to stable's; the offer stays one of the dev channel.
    #[test]
    fn dev_without_this_platform_falls_back_to_stable() {
        let stub = Stub::start();
        let key = keygen();
        let b = appimage("0.2.0");
        publish(&stub, &key, "0.2.0", Some("0.2.0"), &b, &b);
        let stable = stub.routes.lock().unwrap()["/dev/latest.json"].clone();
        stub.put("/latest.json", stable);
        stub.put(
            "/dev/latest.json",
            serde_json::json!({"version": "0.3.0-a.dev.1", "platforms": {
                "plan9-mips": {"url": "http://x/y", "signature": "s"}}})
            .to_string(),
        );
        let (offer, dl) = fetch(&key.public_b64(), &stub, Channel::Dev);
        let offer = offer.unwrap().expect("the stable build");
        assert_eq!(offer.version.to_string(), "0.2.0");
        assert_eq!(offer.channel, Channel::Dev);
        assert_eq!(dl.unwrap().unwrap(), b);
    }

    /// Amendment 19: the installer is started by us from the verified bytes. Bytes that fail
    /// verification run nothing (not even the orderly exit); the arguments are the plugin's
    /// passive ones. (Here an "installer" cannot start: the failure comes after the exit.)
    #[test]
    fn launch_installer_verifies_first_and_uses_the_passive_arguments() {
        let stub = Stub::start();
        let key = keygen();
        let bytes = b"MZ installer 0.2.0".to_vec();
        publish(&stub, &key, "0.2.0", Some("0.2.0"), &bytes, &bytes);
        let app = app(&key.public_b64(), &stub.base);
        let check = PluginCheck::new(
            app.handle().clone(),
            (stub.base.clone(), false),
            Version::parse("0.1.0").unwrap(),
        );
        let offer = check.check(Channel::Dev).unwrap().expect("offered");
        let exits = std::sync::atomic::AtomicUsize::new(0);
        let exit = || {
            exits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        };
        let mut tampered = bytes.clone();
        tampered.push(1);
        let e = launch_installer(&offer, &tampered, "xshell-test", &exit).unwrap_err();
        assert_eq!(e.kind, ErrorKind::BadSignature);
        assert_eq!(
            exits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "nothing ran"
        );
        if cfg!(not(windows)) {
            let e = launch_installer(&offer, &bytes, "xshell-test", &exit).unwrap_err();
            assert!(
                e.detail.contains("cannot start the installer"),
                "{}",
                e.detail
            );
            assert_eq!(exits.load(std::sync::atomic::Ordering::SeqCst), 1);
            // Its folder is one the start sweeps.
            let left: Vec<_> = std::fs::read_dir(std::env::temp_dir())
                .unwrap()
                .flatten()
                .filter(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    n.starts_with("xshell-test-0.2.0-updater-")
                        && super::super::windows::is_updater_temp(&n, "xshell-test")
                })
                .collect();
            assert!(!left.is_empty());
            for d in left {
                let _ = std::fs::remove_dir_all(d.path());
            }
        }
        let shipped: serde_json::Value =
            serde_json::from_str(include_str!("../../tauri.conf.json")).unwrap();
        assert_eq!(
            shipped["plugins"]["updater"]["windows"]["installMode"],
            serde_json::json!("passive"),
            "INSTALLER_ARGS are the passive ones"
        );
        assert_eq!(INSTALLER_ARGS, ["/P", "/UPDATE", "/R"]);
    }

    #[test]
    fn plugin_check_offline_and_missing_manifest_fail() {
        // Nothing listens on a port that was just freed.
        let base = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", l.local_addr().unwrap())
        };
        let key = keygen();
        let app = app(&key.public_b64(), &base);
        let check = PluginCheck::new(
            app.handle().clone(),
            (base, false),
            Version::parse("0.1.0").unwrap(),
        );
        assert!(check.check(Channel::Stable).is_err());
        let stub = Stub::start();
        let check = PluginCheck::new(
            app.handle().clone(),
            (stub.base.clone(), false),
            Version::parse("0.1.0").unwrap(),
        );
        assert!(
            check.check(Channel::Stable).is_err(),
            "404 is a failed check"
        );
    }
}
