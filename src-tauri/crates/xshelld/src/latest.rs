//! `daemon.update-latest`: what the release server (`get.xshell.sh`, or `XSHELL_GET_URL`)
//! says is the latest release of a Release Channel, and the downloaded, signed build for
//! this machine (ADR-0019 amendment of 2026-11-27, ADR-0022).
//!
//! Four requests, all under one deadline ([`WHOLE`]): the channel's pointer
//! (`<base>/latest` or `<base>/dev/latest`, a version line), then, when that version is
//! newer than this Daemon's, `<base>/release/v<v>/xshelld-<triple>.sha256`, its `.sig` and
//! the build itself. A dev version without a build for this machine type falls back to the
//! stable release (amendment 3); the stable pointer never names a dev version. A missing
//! `.sig` is [`UPDATE_LATEST_UNSIGNED`], never "no build". The default base is followed over
//! https only; an override (tests, end to end) may be plain http and never goes through a
//! proxy. Redirects are bounded, and no connection is reused between requests.
//! Every failure is a message that starts with one of the protocol's
//! `UPDATE_LATEST_*` prefixes, so a Desktop can tell them apart without reading the detail.
//! The signature and checksum are checked by the staging worker that installs the bytes.
use std::time::{Duration, Instant};
use xshell_protocol::msg::{
    STAGE_MAX_BYTES, UPDATE_LATEST_BAD_BUILD, UPDATE_LATEST_NO_BUILD, UPDATE_LATEST_UNREACHABLE,
    UPDATE_LATEST_UNSIGNED,
};
use xshell_release::Channel;

/// Connecting to the release server.
const CONNECT: Duration = Duration::from_secs(10);
/// All requests together, bodies included.
const WHOLE: Duration = Duration::from_secs(120);
/// Redirects followed per request.
pub(crate) const MAX_REDIRECTS: u32 = 5;
/// The longest `/latest` body: one version line.
const LATEST_MAX: u64 = 64;
/// The longest `.sha256` body: a digest and a file name.
const SHA_MAX: u64 = 1024;

pub(crate) enum Latest {
    /// The latest release is not newer than this Daemon.
    Current,
    /// The newer release's build for this machine, not yet verified.
    Download {
        version: semver::Version,
        sha256: String,
        /// The `.sig` file's contents.
        signature: String,
        bytes: Vec<u8>,
    },
}

/// The agent for `base`: https only for the default base; an override never uses a proxy.
pub(crate) fn agent(https_only: bool, overridden: bool) -> ureq::Agent {
    let mut b = ureq::Agent::config_builder()
        .https_only(https_only)
        .max_redirects(MAX_REDIRECTS)
        .timeout_connect(Some(CONNECT))
        .timeout_global(Some(WHOLE))
        // No idle connection is kept: each request opens a fresh one. A server that closes
        // after every answer (HTTP/1.0 style, without `connection: close`) otherwise races
        // the next request into a connection it is closing.
        .max_idle_connections(0)
        .max_idle_connections_per_host(0)
        .tls_config(
            // aws-lc-rs, X25519MLKEM768 first: the provider every xshell TLS client uses.
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::Rustls)
                .root_certs(ureq::tls::RootCerts::WebPki)
                .unversioned_rustls_crypto_provider(std::sync::Arc::new(
                    rustls::crypto::aws_lc_rs::default_provider(),
                ))
                .build(),
        );
    if overridden {
        b = b.proxy(None);
    }
    b.build().into()
}

/// Ask the release server at `base` for the latest release of `channel` and, when it is
/// newer than `own`, download its signed build for `triple`.
pub(crate) fn fetch(
    base: &str,
    channel: Channel,
    own: &semver::Version,
    triple: &str,
) -> Result<Latest, String> {
    let default = base == crate::GET_BASE_DEFAULT;
    let agent = agent(default, !default);
    let base = base.trim_end_matches('/');
    let until = Instant::now() + WHOLE;
    match fetch_channel(&agent, base, channel, own, triple, until)? {
        Fetched::Latest(l) => Ok(l),
        // Amendment 3: the dev build has no build for this machine type.
        Fetched::NoDevBuild => {
            match fetch_channel(&agent, base, Channel::Stable, own, triple, until)? {
                Fetched::Latest(l) => Ok(l),
                Fetched::NoDevBuild => unreachable!("stable never falls back"),
            }
        }
    }
}

enum Fetched {
    Latest(Latest),
    /// The dev pointer names a dev version without a build for this machine type.
    NoDevBuild,
}

fn fetch_channel(
    agent: &ureq::Agent,
    base: &str,
    channel: Channel,
    own: &semver::Version,
    triple: &str,
    until: Instant,
) -> Result<Fetched, String> {
    let unreachable = |e: String| format!("{UPDATE_LATEST_UNREACHABLE}: {e}");
    let bad = |e: &str| format!("{UPDATE_LATEST_BAD_BUILD}: {e}");
    let pointer = xshell_release::latest_path(channel);
    let text = get(agent, &format!("{base}{pointer}"), LATEST_MAX, until).map_err(|e| match e {
        Fail::Http(e) => unreachable(e),
        Fail::Missing => unreachable(format!("no {pointer}")),
        Fail::TooLarge => unreachable("the version answer is too long".into()),
    })?;
    let line = String::from_utf8_lossy(&text);
    let version = semver::Version::parse(line.trim())
        .map_err(|e| unreachable(format!("not a version {:?}: {e}", line.trim())))?;
    // Amendment 10: the stable channel never installs a dev build, whatever the server says.
    let dev = xshell_release::is_dev_version(&version);
    if channel == Channel::Stable && dev {
        return Err(bad(&format!("{pointer} names the dev build {version}")));
    }
    if !version.cmp_precedence(own).is_gt() {
        return Ok(Fetched::Latest(Latest::Current));
    }

    let asset = format!(
        "{base}/release/v{version}/{}",
        xshell_release::asset_name(triple)
    );
    let no_build = || format!("{UPDATE_LATEST_NO_BUILD}: {triple} for {version}");
    let sums = match get(agent, &format!("{asset}.sha256"), SHA_MAX, until) {
        Err(Fail::Missing) if dev => return Ok(Fetched::NoDevBuild),
        r => r.map_err(|e| match e {
            Fail::Http(e) => unreachable(e),
            Fail::Missing => no_build(),
            Fail::TooLarge => bad("the checksum file is too long"),
        })?,
    };
    // As `scripts/install.sh`: the first 64 characters are the digest.
    let sha256: String = String::from_utf8_lossy(&sums).chars().take(64).collect();
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad("the checksum file holds no SHA-256"));
    }
    let sig = get(
        agent,
        &format!("{asset}.sig"),
        xshell_release::SIG_MAX,
        until,
    )
    .map_err(|e| match e {
        Fail::Http(e) => unreachable(e),
        Fail::Missing => format!("{UPDATE_LATEST_UNSIGNED}: no signature for {triple} {version}"),
        Fail::TooLarge => bad("the signature file is too long"),
    })?;
    let signature = String::from_utf8(sig).map_err(|_| bad("the signature is not text"))?;
    let bytes = get(agent, &asset, STAGE_MAX_BYTES, until).map_err(|e| match e {
        Fail::Http(e) => unreachable(e),
        Fail::Missing => no_build(),
        Fail::TooLarge => bad("the build is larger than 64 MiB"),
    })?;
    Ok(Fetched::Latest(Latest::Download {
        version,
        sha256: sha256.to_ascii_lowercase(),
        signature,
        bytes,
    }))
}

#[cfg(unix)]
/// The Desktop download's own deadline (slice 4: an AppImage is about 85 MiB).
const DESKTOP_WHOLE: Duration = Duration::from_secs(15 * 60);

#[cfg(unix)]
/// What `fetch_desktop` found: the channel's AppImage, newer than the installed Desktop,
/// downloaded (not yet verified) into the file given.
pub(crate) struct DesktopDownload {
    pub version: semver::Version,
    /// The `.sig` contents `latest.json` names.
    pub signature: String,
}

/// Slice 4: the channel's `latest.json` and, when it names an AppImage for this machine
/// newer than `installed`, that AppImage streamed into `dest` (created new, private). `None`:
/// the channel has no AppImage for this machine, or it is not newer. The stable channel never
/// takes a dev build. Failures carry the `UPDATE_LATEST_UNREACHABLE`,
/// `UPDATE_DESKTOP_BAD_BUILD` or `UPDATE_DESKTOP_NO_ROOM` prefix; a partial `dest` is
/// removed.
#[cfg(unix)]
pub(crate) fn fetch_desktop(
    base: &str,
    channel: Channel,
    installed: &semver::Version,
    dest: &std::path::Path,
) -> Result<Option<DesktopDownload>, String> {
    use xshell_protocol::msg::{
        STAGE_DESKTOP_MAX_BYTES, UPDATE_DESKTOP_BAD_BUILD, UPDATE_DESKTOP_NO_ROOM,
    };
    let default = base == crate::GET_BASE_DEFAULT;
    let agent = agent(default, !default);
    let base = base.trim_end_matches('/');
    let unreachable = |e: String| format!("{UPDATE_LATEST_UNREACHABLE}: {e}");
    let bad = |e: &str| format!("{UPDATE_DESKTOP_BAD_BUILD}: {e}");
    let path = xshell_release::latest_json_path(channel);
    let until = Instant::now() + WHOLE;
    let text = match get(
        &agent,
        &format!("{base}{path}"),
        xshell_release::LATEST_JSON_MAX,
        until,
    ) {
        Ok(t) => t,
        Err(Fail::Missing) => return Ok(None),
        Err(Fail::Http(e)) => return Err(unreachable(e)),
        Err(Fail::TooLarge) => return Err(unreachable(format!("{path} is too long"))),
    };
    let text = String::from_utf8(text).map_err(|_| unreachable(format!("{path} is not text")))?;
    let keys = xshell_release::desktop_platform_keys(std::env::consts::ARCH);
    if keys.is_empty() {
        return Ok(None);
    }
    let l = match xshell_release::parse_latest_json(&text, keys) {
        Ok(l) => l,
        Err(xshell_release::LatestJsonError::NoPlatform) => return Ok(None),
        Err(e) => return Err(unreachable(e.to_string())),
    };
    if channel == Channel::Stable && xshell_release::is_dev_version(&l.version) {
        return Err(bad(&format!("{path} names the dev build {}", l.version)));
    }
    if !l.version.cmp_precedence(installed).is_gt() {
        return Ok(None);
    }
    if l.signature.len() as u64 > xshell_release::SIG_MAX * 4 {
        return Err(bad("the signature is too long"));
    }
    if !(l.url.starts_with("https://") || (!default && l.url.starts_with("http://"))) {
        return Err(bad("the build's address is not usable"));
    }
    let r = (|| {
        let map = |e: ureq::Error| match e {
            ureq::Error::StatusCode(404) => format!("{UPDATE_LATEST_UNREACHABLE}: no {}", l.url),
            ureq::Error::BodyExceedsLimit(_) => {
                format!("{UPDATE_DESKTOP_NO_ROOM}: the build is larger than 256 MiB")
            }
            e => unreachable(format!("{}: {e}", l.url)),
        };
        let mut res = agent
            .get(&l.url)
            .config()
            .timeout_global(Some(DESKTOP_WHOLE))
            .build()
            .call()
            .map_err(map)?;
        if res
            .body()
            .content_length()
            .is_some_and(|n| n > STAGE_DESKTOP_MAX_BYTES)
        {
            return Err(format!(
                "{UPDATE_DESKTOP_NO_ROOM}: the build is larger than 256 MiB"
            ));
        }
        let mut f = create_private(dest).map_err(|e| e.to_string())?;
        let mut reader = res
            .body_mut()
            .with_config()
            .limit(STAGE_DESKTOP_MAX_BYTES)
            .reader();
        let no_room =
            |e: &std::io::Error| e.raw_os_error() == Some(28) || e.raw_os_error() == Some(122);
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            use std::io::{Read, Write};
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    let s = e.to_string();
                    return Err(if s.contains("limit") || s.contains("exceeds") {
                        format!("{UPDATE_DESKTOP_NO_ROOM}: the build is larger than 256 MiB")
                    } else {
                        unreachable(format!("{}: {s}", l.url))
                    });
                }
            };
            f.write_all(&buf[..n]).map_err(|e| {
                if no_room(&e) {
                    format!("{UPDATE_DESKTOP_NO_ROOM}: {e}")
                } else {
                    format!("cannot save the xshell app build: {e}")
                }
            })?;
        }
        f.sync_all().map_err(|e| {
            if no_room(&e) {
                format!("{UPDATE_DESKTOP_NO_ROOM}: {e}")
            } else {
                format!("cannot save the xshell app build: {e}")
            }
        })?;
        Ok(())
    })();
    if let Err(e) = r {
        let _ = std::fs::remove_file(dest);
        return Err(e);
    }
    Ok(Some(DesktopDownload {
        version: l.version,
        signature: l.signature,
    }))
}

#[cfg(unix)]
fn create_private(p: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(p)
}

enum Fail {
    /// Not reached, an error status other than 404, too many redirects, a timeout.
    Http(String),
    /// 404.
    Missing,
    /// The body is longer than allowed.
    TooLarge,
}

fn get(agent: &ureq::Agent, url: &str, limit: u64, until: Instant) -> Result<Vec<u8>, Fail> {
    let left = until.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(Fail::Http("timed out".into()));
    }
    let map = |e: ureq::Error| match e {
        ureq::Error::StatusCode(404) => Fail::Missing,
        ureq::Error::BodyExceedsLimit(_) => Fail::TooLarge,
        e => Fail::Http(format!("{url}: {e}")),
    };
    let mut res = agent
        .get(url)
        .config()
        .timeout_global(Some(left))
        .build()
        .call()
        .map_err(map)?;
    res.body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map_err(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// Amendment 17: the asking Desktop waits 22 min for a machine update
    /// (`hostlink::handle::MACHINE_UPDATE_WAIT`); everything here ends well before.
    #[cfg(unix)]
    #[test]
    fn machine_update_deadlines_end_before_the_asker_gives_up() {
        assert!(
            WHOLE + DESKTOP_WHOLE + WHOLE + Duration::from_secs(120) < Duration::from_secs(22 * 60)
        );
    }

    /// The default rule (https only) refuses a plain http URL before connecting: proven
    /// against a local listener that counts connections, never against production.
    #[test]
    fn https_only_refuses_http_target() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        l.set_nonblocking(true).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let s = stop.clone();
        let t = std::thread::spawn(move || {
            while !s.load(Ordering::SeqCst) {
                match l.accept() {
                    Ok((mut c, _)) => {
                        h.fetch_add(1, Ordering::SeqCst);
                        let mut buf = [0u8; 1024];
                        let _ = c.read(&mut buf);
                        let _ = c.write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 6\r\nconnection: close\r\n\r\n9.9.9\n",
                        );
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        });
        let url = format!("http://127.0.0.1:{port}/latest");
        let until = Instant::now() + Duration::from_secs(10);
        let r = get(&agent(true, true), &url, LATEST_MAX, until);
        assert!(
            matches!(&r, Err(Fail::Http(e)) if e.contains("https only")),
            "{:?}",
            r.as_ref().map_err(|e| match e {
                Fail::Http(e) => e.clone(),
                Fail::Missing => "missing".into(),
                Fail::TooLarge => "too large".into(),
            })
        );
        // The same listener does answer a client allowed to use http: the refusal above was
        // the rule, not a dead listener.
        let ok = get(&agent(false, true), &url, LATEST_MAX, until).ok();
        assert_eq!(ok.as_deref(), Some(&b"9.9.9\n"[..]));
        stop.store(true, Ordering::SeqCst);
        t.join().unwrap();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "only the http-allowed request"
        );
    }

    /// A release server that answers HTTP/1.0-style: no keep-alive and no `connection:
    /// close` header; it closes each connection a little after the body (as a server
    /// whose close races the client's next request). A client that pools the connection
    /// sends its next request into one about to close.
    fn http10_stub(routes: Vec<(String, Vec<u8>)>) -> (String, Arc<AtomicUsize>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let conns = Arc::new(AtomicUsize::new(0));
        let n = conns.clone();
        let routes = Arc::new(routes);
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { return };
                n.fetch_add(1, Ordering::SeqCst);
                let routes = routes.clone();
                std::thread::spawn(move || {
                    let mut req = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        match c.read(&mut buf) {
                            Ok(0) | Err(_) => return,
                            Ok(k) => req.extend_from_slice(&buf[..k]),
                        }
                    }
                    let text = String::from_utf8_lossy(&req).to_string();
                    let path = text.split_whitespace().nth(1).unwrap_or("").to_string();
                    let body = routes
                        .iter()
                        .find(|(p, _)| *p == path)
                        .map(|(_, b)| b.clone());
                    let head = match &body {
                        Some(b) => {
                            format!("HTTP/1.0 200 OK\r\ncontent-length: {}\r\n\r\n", b.len())
                        }
                        None => "HTTP/1.0 404 Not Found\r\ncontent-length: 0\r\n\r\n".into(),
                    };
                    let _ = c.write_all(head.as_bytes());
                    if let Some(b) = body {
                        let _ = c.write_all(&b);
                    }
                    let _ = c.flush();
                    std::thread::sleep(Duration::from_millis(100));
                });
            }
        });
        (base, conns)
    }

    /// Each of the four requests uses a fresh connection: a server that closes after every
    /// answer never breaks a download.
    #[test]
    fn fetch_survives_a_server_that_closes_each_connection() {
        let triple = "x86_64-unknown-linux-musl";
        let build = vec![7u8; 100_000];
        let asset = format!("/release/v9.0.0/xshelld-{triple}");
        let (base, conns) = http10_stub(vec![
            ("/latest".into(), b"9.0.0\n".to_vec()),
            (
                format!("{asset}.sha256"),
                format!("{}  xshelld-{triple}\n", "ab".repeat(32)).into_bytes(),
            ),
            (format!("{asset}.sig"), b"c2ln".to_vec()),
            (asset, build.clone()),
        ]);
        let own = semver::Version::parse("1.0.0").unwrap();
        for i in 0..20 {
            match fetch(&base, Channel::Stable, &own, triple) {
                Ok(Latest::Download {
                    version,
                    sha256,
                    signature,
                    bytes,
                }) => {
                    assert_eq!(signature, "c2ln");
                    assert_eq!(version.to_string(), "9.0.0");
                    assert_eq!(sha256, "ab".repeat(32));
                    assert_eq!(bytes, build);
                }
                Ok(Latest::Current) => panic!("round {i}: current"),
                Err(e) => panic!("round {i}: {e}"),
            }
        }
        assert_eq!(
            conns.load(Ordering::SeqCst),
            80,
            "one connection per request"
        );
    }

    fn release(v: &str, triple: &str, signed: bool) -> Vec<(String, Vec<u8>)> {
        let asset = format!("/release/v{v}/xshelld-{triple}");
        let mut r = vec![
            (
                format!("{asset}.sha256"),
                format!("{}  xshelld-{triple}\n", "cd".repeat(32)).into_bytes(),
            ),
            (asset.clone(), format!("build {v}").into_bytes()),
        ];
        if signed {
            r.push((format!("{asset}.sig"), format!("sig {v}").into_bytes()));
        }
        r
    }

    fn downloaded(r: Result<Latest, String>) -> (String, String) {
        match r {
            Ok(Latest::Download {
                version, signature, ..
            }) => (version.to_string(), signature),
            Ok(Latest::Current) => panic!("current"),
            Err(e) => panic!("{e}"),
        }
    }

    const T: &str = "x86_64-unknown-linux-musl";
    const DEV: &str = "9.0.0-rjw.1.dev.2612051045";

    /// Each channel reads its own pointer; the dev build is fetched with its signature.
    #[test]
    fn channel_pointers() {
        let mut routes = vec![
            ("/latest".to_string(), b"9.0.0-rjw.1\n".to_vec()),
            ("/dev/latest".to_string(), format!("{DEV}\n").into_bytes()),
        ];
        routes.extend(release("9.0.0-rjw.1", T, true));
        routes.extend(release(DEV, T, true));
        let (base, _) = http10_stub(routes);
        let own = semver::Version::parse("1.0.0").unwrap();
        assert_eq!(
            downloaded(fetch(&base, Channel::Stable, &own, T)),
            ("9.0.0-rjw.1".into(), "sig 9.0.0-rjw.1".into())
        );
        assert_eq!(
            downloaded(fetch(&base, Channel::Dev, &own, T)),
            (DEV.into(), format!("sig {DEV}"))
        );
        // A Daemon on the dev build is current on dev, and stable never downgrades it.
        let on_dev = semver::Version::parse(DEV).unwrap();
        for ch in Channel::ALL {
            assert!(matches!(fetch(&base, ch, &on_dev, T), Ok(Latest::Current)));
        }
    }

    /// Amendment 3: a dev build without a build for this machine type falls back to the
    /// stable release (or to "current" when that is not newer).
    #[test]
    fn dev_without_build_for_this_target_falls_back_to_stable() {
        let mut routes = vec![
            ("/latest".to_string(), b"9.0.0-rjw.1\n".to_vec()),
            ("/dev/latest".to_string(), format!("{DEV}\n").into_bytes()),
        ];
        routes.extend(release("9.0.0-rjw.1", "aarch64-unknown-linux-musl", true));
        routes.extend(release(DEV, T, true));
        let (base, _) = http10_stub(routes);
        let own = semver::Version::parse("1.0.0").unwrap();
        assert_eq!(
            downloaded(fetch(
                &base,
                Channel::Dev,
                &own,
                "aarch64-unknown-linux-musl"
            ))
            .0,
            "9.0.0-rjw.1"
        );
        let on_stable = semver::Version::parse("9.0.0-rjw.1").unwrap();
        assert!(matches!(
            fetch(
                &base,
                Channel::Dev,
                &on_stable,
                "aarch64-unknown-linux-musl"
            ),
            Ok(Latest::Current)
        ));
    }

    /// A missing `.sig` is "not signed" (a bad build), never "no build"; the stable pointer
    /// naming a dev version is refused.
    #[test]
    fn unsigned_and_dev_on_stable_refused() {
        let mut routes = vec![("/latest".to_string(), b"9.0.0\n".to_vec())];
        routes.extend(release("9.0.0", T, false));
        let (base, _) = http10_stub(routes);
        let own = semver::Version::parse("1.0.0").unwrap();
        let Err(e) = fetch(&base, Channel::Stable, &own, T) else {
            panic!("fetched")
        };
        assert!(e.starts_with(UPDATE_LATEST_UNSIGNED), "{e}");
        assert!(e.starts_with(UPDATE_LATEST_BAD_BUILD), "{e}");

        let mut routes = vec![("/latest".to_string(), format!("{DEV}\n").into_bytes())];
        routes.extend(release(DEV, T, true));
        let (base, conns) = http10_stub(routes);
        let Err(e) = fetch(&base, Channel::Stable, &own, T) else {
            panic!("fetched")
        };
        assert!(e.starts_with(UPDATE_LATEST_BAD_BUILD), "{e}");
        assert_eq!(conns.load(Ordering::SeqCst), 1, "nothing downloaded");
    }
}
