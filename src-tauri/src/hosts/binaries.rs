//! Where the Desktop gets `xshelld` binaries for a saved SSH route: the signed release build
//! of this Desktop's version from the release server (ADR-0022 amendments 8 and 14), its
//! signature uploaded beside it; in debug builds first the binaries next to the executable
//! and the cargo target dir (unsigned: installable, but a running Daemon does not switch to
//! them from outside). The Daemon embedded in this Desktop is for the Local Host only and is
//! trusted as part of the Desktop, the signed file.
//!
//! Also the release builds a Ring Host that cannot reach the release server gets through
//! this Desktop (D13): [`GetReleaseSource`].

use sha2::{Digest, Sha256};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;
use tokio::sync::Notify;
use xshell_hostlink::{BinarySource, CancelToken, ChainSource, DirSource, Fetched, Origin, Wanted};
use xshell_protocol::build::{install_dir_name, scan_stamp};

// The asset checks run in build.rs; here only their tests.
#[cfg(test)]
#[path = "../../daemon_asset.rs"]
mod daemon_asset;
#[cfg(test)]
#[path = "../../windows_asset.rs"]
mod windows_asset;
include!(concat!(env!("OUT_DIR"), "/own-daemon.rs"));

/// The `xshelld` of this Desktop's own target, embedded at build time (ADR-0017;
/// `XSHELL_DAEMON_ASSET`). `None` in debug and test builds that embed nothing.
pub fn embedded_own() -> Option<&'static [u8]> {
    EMBEDDED_OWN_DAEMON.map(|(bytes, _)| bytes)
}

/// The builds for saved SSH routes: Windows ones too come from the signed release, never
/// from bytes embedded in this Desktop (amendment 14).
pub struct DesktopBinarySource {
    other: ChainSource,
}
impl BinarySource for DesktopBinarySource {
    fn fetch(&self, want: &Wanted, cancel: &CancelToken) -> Result<Fetched, String> {
        self.other.fetch(want, cancel)
    }
}

const MAX_BINARY: u64 = 64 * 1024 * 1024;

/// Where builds are published (D8: pre-releases on `Lesani/xshell` for now).
pub fn release_repo() -> &'static str {
    option_env!("XSHELL_RELEASE_REPO").unwrap_or("Lesani/xshell")
}

/// The command shown for a machine that cannot be updated over the Ring: the latest
/// release's installer from the release server, which verifies the download before it runs
/// anything (design-update-from-get D6).
pub const GET_INSTALL_COMMAND: &str = "curl -fsSL https://get.xshell.sh | sh";

/// The same for a Windows machine (rjw.9 D5): the release's `install.ps1` in PowerShell,
/// which installs or updates the xshell app there. Never the `curl | sh` command.
pub const GET_INSTALL_COMMAND_WINDOWS: &str = "irm https://get.xshell.sh/install.ps1 | iex";

/// A release asset on the release server (`<get>/release/v<V>/<asset>`, `.exe` for a
/// Windows target): the get Worker maps releases and dev builds alike.
pub fn asset_url(base: &str, version: &str, triple: &str) -> String {
    format!(
        "{}/release/v{version}/{}",
        base.trim_end_matches('/'),
        xshell_release::asset_name(triple)
    )
}

pub fn sha256_url(base: &str, version: &str, triple: &str) -> String {
    format!("{}.sha256", asset_url(base, version, triple))
}

pub fn sig_url(base: &str, version: &str, triple: &str) -> String {
    format!("{}.sig", asset_url(base, version, triple))
}

/// The digest from a `sha256sum` line (`<hex>  name`) or a bare hex digest.
pub fn parse_sha256(text: &str) -> Result<String, String> {
    let hex = text
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(hex)
    } else {
        Err(format!("malformed sha256 sidecar: {:?}", text.trim()))
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn verify_sha256(bytes: &[u8], sidecar: &str) -> Result<(), String> {
    let want = parse_sha256(sidecar)?;
    let got = sha256_hex(bytes);
    if got == want {
        Ok(())
    } else {
        Err(format!("checksum mismatch: expected {want}, got {got}"))
    }
}

/// Run `f` until it finishes or `cancel` fires (`None`).
async fn cancellable<F: Future>(f: F, cancel: Arc<Notify>) -> Option<F::Output> {
    let mut f = pin!(f);
    let mut stop = pin!(cancel.notified());
    std::future::poll_fn(|cx| {
        if stop.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        f.as_mut().poll(cx).map(Some)
    })
    .await
}

/// Downloads the release asset with its required `.sha256` and `.sig` sidecars, caching
/// verified binaries under `cache_dir/xshelld/<source>/<version>+<build>/` (the release
/// source's digest, then the install directory name) with their signature beside them. The
/// URL names the plain version; the build the binary carries is the release's (its stamp),
/// checked by the installer. Nothing unsigned is used or cached (amendment 8).
pub struct HttpReleaseSource {
    pub cache_dir: PathBuf,
    /// The release server (`XSHELL_GET_URL`, else `https://get.xshell.sh`).
    pub base: String,
    /// Followed over https only (the default base).
    pub https_only: bool,
    pub timeout: Duration,
    /// The public key the signature must verify with.
    pub key: String,
}

impl HttpReleaseSource {
    pub fn new(cache_dir: PathBuf) -> Self {
        let (base, https_only) = super::latest::get_base(&|k| std::env::var_os(k));
        Self {
            cache_dir,
            base,
            https_only,
            timeout: Duration::from_secs(120),
            key: xshell_release::PUBLIC_KEY.to_string(),
        }
    }

    /// Keyed by the release source, the version, the expected build and the target (R5).
    fn cached(&self, want: &Wanted) -> PathBuf {
        self.cache_dir
            .join("xshelld")
            .join(&sha256_hex(self.base.as_bytes())[..12])
            .join(install_dir_name(&want.version, want.build.as_ref()))
            .join(format!("xshelld-{}", want.triple))
    }

    /// Whether `bytes` carry the build `want` expects (anything, when it expects none).
    fn stamp_matches(bytes: &[u8], want: &Wanted) -> bool {
        match &want.build {
            None => true,
            Some(b) => scan_stamp(bytes).ok().flatten().is_some_and(|f| f.same(b)),
        }
    }

    async fn download(&self, version: &str, triple: &str) -> Result<(Vec<u8>, String), String> {
        let client = super::latest::client_with(self.https_only, self.timeout)?;
        let get = |url: String| {
            let client = client.clone();
            async move {
                client
                    .get(&url)
                    .send()
                    .await
                    .and_then(|r| r.error_for_status())
                    .map_err(|e| format!("{url}: {e}"))
            }
        };
        let sidecar = get(sha256_url(&self.base, version, triple))
            .await?
            .text()
            .await
            .map_err(|e| e.to_string())?;
        let sig = get(sig_url(&self.base, version, triple))
            .await
            .map_err(|e| format!("the release is not signed: {e}"))?;
        if sig
            .content_length()
            .is_some_and(|n| n > xshell_release::SIG_MAX)
        {
            return Err("the signature file is too long".into());
        }
        let sig = sig.text().await.map_err(|e| e.to_string())?;
        let mut resp = get(asset_url(&self.base, version, triple)).await?;
        if resp.content_length().is_some_and(|n| n > MAX_BINARY) {
            return Err("the release asset is larger than 64 MiB".into());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
            bytes.extend_from_slice(&chunk);
            if bytes.len() as u64 > MAX_BINARY {
                return Err("the release asset is larger than 64 MiB".into());
            }
        }
        xshell_release::verify(&self.key, &bytes, &sig).map_err(|e| e.to_string())?;
        verify_sha256(&bytes, &sidecar)?;
        Ok((bytes, sig))
    }

    /// The cached binary, only if it matches the digest stored next to it, its stored
    /// signature verifies and it carries the expected build. Anything else (missing digest
    /// or signature, mismatch) is deleted, so the caller downloads again.
    fn read_cached(&self, path: &Path, want: &Wanted) -> Option<(Vec<u8>, String)> {
        let digest = digest_path(path);
        let sig = sig_path(path);
        let bytes = std::fs::read(path).ok();
        let sidecar = std::fs::read_to_string(&digest).ok();
        let signature = std::fs::read_to_string(&sig).ok();
        match (bytes, sidecar, signature) {
            (Some(b), Some(d), Some(g))
                if verify_sha256(&b, &d).is_ok()
                    && xshell_release::verify(&self.key, &b, &g).is_ok()
                    && Self::stamp_matches(&b, want) =>
            {
                Some((b, g))
            }
            (None, None, None) => None,
            _ => {
                let _ = std::fs::remove_file(path);
                let _ = std::fs::remove_file(&digest);
                let _ = std::fs::remove_file(&sig);
                None
            }
        }
    }

    /// Publish a verified download: each file goes through its own exclusive temp file and
    /// an atomic rename, so concurrent fetches (other triples, other windows) never mix. The
    /// binary goes last: a cache entry without digest or signature is never read as valid.
    fn store(&self, path: &Path, bytes: &[u8], signature: &str) {
        let Some(dir) = path.parent() else { return };
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
        let digest = format!("{}\n", sha256_hex(bytes));
        if publish(&digest_path(path), digest.as_bytes()).is_ok()
            && publish(&sig_path(path), signature.as_bytes()).is_ok()
        {
            let _ = publish(path, bytes);
        }
    }
}

impl BinarySource for HttpReleaseSource {
    fn fetch(&self, want: &Wanted, cancel: &CancelToken) -> Result<Fetched, String> {
        let origin = Origin::Release(asset_url(&self.base, &want.version, &want.triple));
        let path = self.cached(want);
        if let Some((bytes, sig)) = self.read_cached(&path, want) {
            return Ok(Fetched {
                bytes,
                origin,
                signature: Some(sig),
            });
        }
        let stop = Arc::new(Notify::new());
        let s = stop.clone();
        let _hook = cancel.on_cancel(move || s.notify_one());
        // The supervisor thread is not a runtime worker, so blocking here is allowed.
        let (bytes, sig) = tauri::async_runtime::block_on(cancellable(
            self.download(&want.version, &want.triple),
            stop,
        ))
        .unwrap_or_else(|| Err("cancelled".into()))?;
        // Another build than expected is never cached; the installer refuses it.
        if Self::stamp_matches(&bytes, want) {
            self.store(&path, &bytes, &sig);
        }
        Ok(Fetched {
            bytes,
            origin,
            signature: Some(sig),
        })
    }
}

fn digest_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".sha256");
    PathBuf::from(s)
}

fn sig_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".sig");
    PathBuf::from(s)
}

/// D13: the release builds a Ring Host gets through this Desktop when it cannot reach the
/// release server itself, from the same server (`<get>/release/v<V>/<asset>` with its
/// `.sha256` and `.sig`). Not verified here: hostlink checks the signature, checksum and
/// stamp before anything is sent, and the Host checks again.
pub struct GetReleaseSource {
    pub base: String,
    pub https_only: bool,
    pub timeout: Duration,
}

impl GetReleaseSource {
    pub fn new((base, https_only): (String, bool)) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            https_only,
            timeout: Duration::from_secs(120),
        }
    }

    pub fn asset(&self, version: &semver::Version, triple: &str) -> String {
        format!(
            "{}/release/v{version}/{}",
            self.base,
            xshell_release::asset_name(triple)
        )
    }

    async fn get(
        client: &reqwest::Client,
        url: &str,
        limit: u64,
    ) -> Result<Option<Vec<u8>>, String> {
        let mut res = client
            .get(url)
            .send()
            .await
            .map_err(|e| format!("{url}: {e}"))?;
        if res.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        res = res.error_for_status().map_err(|e| format!("{url}: {e}"))?;
        if res.content_length().is_some_and(|n| n > limit) {
            return Err(format!("{url}: larger than {limit} bytes"));
        }
        let mut body = Vec::new();
        while let Some(chunk) = res.chunk().await.map_err(|e| format!("{url}: {e}"))? {
            body.extend_from_slice(&chunk);
            if body.len() as u64 > limit {
                return Err(format!("{url}: larger than {limit} bytes"));
            }
        }
        Ok(Some(body))
    }

    async fn download(
        &self,
        version: &semver::Version,
        triple: &str,
    ) -> Result<xshell_hostlink::ReleaseDownload, xshell_hostlink::ReleaseFetchError> {
        use xshell_hostlink::ReleaseFetchError::{Failed, NotFound};
        let client = super::latest::client_with(self.https_only, self.timeout).map_err(Failed)?;
        let asset = self.asset(version, triple);
        let missing = || NotFound(format!("{asset}: not found"));
        let sums = Self::get(&client, &format!("{asset}.sha256"), 1024)
            .await
            .map_err(Failed)?
            .ok_or_else(missing)?;
        // No `.sig`: an empty signature, refused by the verification that follows.
        let signature = Self::get(&client, &format!("{asset}.sig"), xshell_release::SIG_MAX)
            .await
            .map_err(Failed)?
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        let bytes = Self::get(&client, &asset, MAX_BINARY)
            .await
            .map_err(Failed)?
            .ok_or_else(missing)?;
        Ok(xshell_hostlink::ReleaseDownload {
            bytes,
            sha256: parse_sha256(&String::from_utf8_lossy(&sums)).map_err(Failed)?,
            signature,
        })
    }
}

impl xshell_hostlink::ReleaseSource for GetReleaseSource {
    fn fetch(
        &self,
        version: &semver::Version,
        triple: &str,
        cancel: &CancelToken,
    ) -> Result<xshell_hostlink::ReleaseDownload, xshell_hostlink::ReleaseFetchError> {
        let stop = Arc::new(Notify::new());
        let s = stop.clone();
        let _hook = cancel.on_cancel(move || s.notify_one());
        tauri::async_runtime::block_on(cancellable(self.download(version, triple), stop))
            .unwrap_or_else(|| {
                Err(xshell_hostlink::ReleaseFetchError::Failed(
                    "cancelled".into(),
                ))
            })
    }

    /// Slice 4: the AppImage at the manifest's url (its signature is the manifest's), at most
    /// [`xshell_protocol::msg::STAGE_DESKTOP_MAX_BYTES`], within [`DESKTOP_TIMEOUT`].
    fn fetch_desktop(
        &self,
        release: &xshell_release::LatestDesktop,
        cancel: &CancelToken,
    ) -> Result<xshell_hostlink::release::DesktopDownload, xshell_hostlink::ReleaseFetchError> {
        use xshell_hostlink::ReleaseFetchError::{Failed, NotFound};
        let stop = Arc::new(Notify::new());
        let s = stop.clone();
        let _hook = cancel.on_cancel(move || s.notify_one());
        let download = async {
            let client =
                super::latest::client_with(self.https_only, DESKTOP_TIMEOUT).map_err(Failed)?;
            let bytes = Self::get(
                &client,
                &release.url,
                xshell_protocol::msg::STAGE_DESKTOP_MAX_BYTES,
            )
            .await
            .map_err(Failed)?
            .ok_or_else(|| NotFound(format!("{}: not found", release.url)))?;
            Ok(xshell_hostlink::release::DesktopDownload {
                bytes,
                signature: release.signature.clone(),
            })
        };
        tauri::async_runtime::block_on(cancellable(download, stop))
            .unwrap_or_else(|| Err(Failed("cancelled".into())))
    }

    fn has_build(&self, version: &semver::Version, triple: &str) -> Result<bool, String> {
        let url = format!("{}.sig", self.asset(version, triple));
        tauri::async_runtime::block_on(async {
            let client = super::latest::client(self.https_only)?;
            Ok(Self::get(&client, &url, xshell_release::SIG_MAX)
                .await?
                .is_some())
        })
    }
}

/// How long downloading the xshell app for a machine update may take (about 85 MiB).
const DESKTOP_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Write `bytes` to a fresh temp file next to `path` (unique per process, call and name;
/// created exclusively), then rename it over `path`.
fn publish(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let res = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .and_then(|mut f| f.write_all(bytes).and_then(|_| f.sync_all()))
        .and_then(|_| std::fs::rename(&tmp, path));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Debug builds: a daemon built with `cargo build -p xshelld --profile release-daemon
/// [--target <triple>]` in this workspace.
pub struct CargoArtifactSource(pub PathBuf);

/// The triple whose binary a plain (no `--target`) build of this workspace produces.
pub fn own_triple() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("x86_64-unknown-linux-musl"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-musl"),
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        _ => None,
    }
}

impl CargoArtifactSource {
    /// Each path with the `--target` it was built with (`None`: a plain build).
    fn candidates(&self, triple: &str) -> Vec<(PathBuf, Option<String>)> {
        let mut v = vec![(
            self.0.join(triple).join("release-daemon").join("xshelld"),
            Some(triple.to_string()),
        )];
        if own_triple() == Some(triple) {
            v.push((self.0.join("release-daemon").join("xshelld"), None));
        }
        v
    }
}

impl BinarySource for CargoArtifactSource {
    fn fetch(&self, want: &Wanted, _c: &CancelToken) -> Result<Fetched, String> {
        let c = self.candidates(&want.triple);
        for (p, target) in &c {
            if let Ok(bytes) = std::fs::read(p) {
                return Ok(Fetched {
                    bytes,
                    origin: Origin::DevBuild {
                        path: p.clone(),
                        target: target.clone(),
                    },
                    signature: None,
                });
            }
        }
        Err(format!(
            "no dev build at {}",
            c.iter()
                .map(|(p, _)| p.display().to_string())
                .collect::<Vec<_>>()
                .join(" or ")
        ))
    }
}

/// The builds for saved SSH routes (amendment 14): the signed release download; before it,
/// in debug builds only, the binaries next to the executable and the workspace's own build
/// output. The embedded Daemons are never sent to another machine.
pub fn production_source(exe_dir: Option<PathBuf>, cache_dir: PathBuf) -> DesktopBinarySource {
    let mut v: Vec<Box<dyn BinarySource>> = Vec::new();
    if cfg!(debug_assertions) {
        if let Some(d) = &exe_dir {
            v.push(Box::new(DirSource(d.clone())));
            if let Some(target) = d.parent() {
                v.push(Box::new(CargoArtifactSource(target.to_path_buf())));
            }
        }
    }
    v.push(Box::new(HttpReleaseSource::new(cache_dir)));
    DesktopBinarySource {
        other: ChainSource(v),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use xshell_protocol::build::BuildId;

    fn stamped_elf(stamp: &str) -> &'static [u8] {
        let mut elf = vec![0u8; 64];
        elf[..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2;
        elf[5] = 1;
        elf[18..20].copy_from_slice(&62u16.to_le_bytes());
        elf.extend_from_slice(stamp.as_bytes());
        Box::leak(elf.into_boxed_slice())
    }

    /// The own-target check on a Windows Desktop is the Windows asset check: an x86_64 PE
    /// of this clean build; an ELF, another arch or a dirty build is refused.
    #[test]
    fn verify_own_windows_arm_accepts_pe_refuses_elf() {
        let build = BuildId {
            commit: "85ee920a1b2c".into(),
            dirty: None,
            time: 7,
        };
        let mut pe = vec![0u8; 128];
        pe[..2].copy_from_slice(b"MZ");
        pe[0x3c..0x40].copy_from_slice(&64u32.to_le_bytes());
        pe[64..70].copy_from_slice(b"PE\0\0\x64\x86");
        pe.extend_from_slice(b"@@XSHELL-BUILD-V1:85ee920a1b2c:7@@");
        let hash = sha256_hex(&pe);
        daemon_asset::verify_own(&pe, &hash, &build, "windows", "x86_64").unwrap();
        assert!(daemon_asset::verify_own(&pe, &hash, &build, "windows", "aarch64").is_err());
        assert!(daemon_asset::verify_own(&pe, "00", &build, "windows", "x86_64").is_err());
        let dirty = BuildId {
            dirty: Some("aaaaaaaaaaaa".into()),
            ..build.clone()
        };
        assert!(daemon_asset::verify_own(&pe, &hash, &dirty, "windows", "x86_64").is_err());
        let elf = stamped_elf("@@XSHELL-BUILD-V1:85ee920a1b2c:7@@");
        assert!(
            daemon_asset::verify_own(elf, &sha256_hex(elf), &build, "windows", "x86_64").is_err()
        );
        // And the PE is no Linux Daemon.
        assert!(daemon_asset::verify_own(&pe, &hash, &build, "linux", "x86_64").is_err());
    }

    /// Amendment 14 (and slice 5: no cross-embedded Daemons at all): no build embedded in
    /// this Desktop is sent over a saved SSH route, Windows triple included; they come from
    /// the signed release, and with nothing reachable the build is simply unavailable.
    #[test]
    fn ssh_routes_never_get_embedded_builds() {
        let source = production_source(None, PathBuf::from("unused-cache"));
        for triple in ["x86_64-pc-windows-msvc", "x86_64-unknown-linux-musl"] {
            let mut wanted = want(triple, env!("CARGO_PKG_VERSION"));
            wanted.build = crate::build_id::BUILD.clone();
            if let Ok(f) = source.fetch(&wanted, &CancelToken::new()) {
                assert!(
                    !matches!(f.origin, Origin::Bundled(ref p) if p.to_string_lossy().contains("embedded")),
                    "{triple}: {:?}",
                    f.origin
                );
            }
        }
    }

    #[test]
    fn release_asset_urls() {
        let base = "https://get.xshell.sh/";
        assert_eq!(
            asset_url(base, "1.5.0", "x86_64-unknown-linux-musl"),
            "https://get.xshell.sh/release/v1.5.0/xshelld-x86_64-unknown-linux-musl"
        );
        assert_eq!(
            sha256_url(base, "1.5.0", "x86_64-unknown-linux-musl"),
            "https://get.xshell.sh/release/v1.5.0/xshelld-x86_64-unknown-linux-musl.sha256"
        );
        assert_eq!(
            sig_url(base, "1.5.0", "x86_64-pc-windows-msvc"),
            "https://get.xshell.sh/release/v1.5.0/xshelld-x86_64-pc-windows-msvc.exe.sig"
        );
    }

    #[test]
    fn install_command_uses_release_repo() {
        assert_eq!(
            release_repo(),
            option_env!("XSHELL_RELEASE_REPO").unwrap_or("Lesani/xshell")
        );
        // What a machine that cannot be updated over the Ring is told to run: the latest
        // release's installer from the release server (D6).
        assert_eq!(
            super::super::commands::host_install_command(None),
            "curl -fsSL https://get.xshell.sh | sh"
        );
        // A machine known to be Windows gets PowerShell, never `curl | sh` (rjw.9 D5).
        assert_eq!(
            super::super::commands::host_install_command(Some("windows".into())),
            "irm https://get.xshell.sh/install.ps1 | iex"
        );
        for os in ["linux", "macos", ""] {
            assert_eq!(
                super::super::commands::host_install_command(Some(os.into())),
                "curl -fsSL https://get.xshell.sh | sh",
                "{os}"
            );
        }
    }

    #[test]
    fn sha256_sidecar_parse_verify() {
        let digest = sha256_hex(b"abc");
        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        verify_sha256(
            b"abc",
            &format!("{digest}  xshelld-x86_64-unknown-linux-musl\n"),
        )
        .unwrap();
        verify_sha256(b"abc", &digest.to_uppercase()).unwrap();
        assert!(verify_sha256(b"abd", &digest)
            .unwrap_err()
            .contains("mismatch"));
        assert!(verify_sha256(b"abc", "nothex").is_err());
    }

    #[test]
    fn cargo_artifact_source_layout() {
        let t = tempfile::tempdir().unwrap();
        let triple = "aarch64-unknown-linux-musl";
        let cross = t.path().join(triple).join("release-daemon");
        std::fs::create_dir_all(&cross).unwrap();
        std::fs::write(cross.join("xshelld"), b"CROSS").unwrap();
        let s = CargoArtifactSource(t.path().into());
        let c = CancelToken::new();
        let got = s.fetch(&want(triple, "1"), &c).unwrap();
        assert_eq!(got.bytes, b"CROSS");
        assert_eq!(
            got.origin,
            Origin::DevBuild {
                path: cross.join("xshelld"),
                target: Some(triple.into())
            }
        );
        assert!(
            s.fetch(&want("x86_64-apple-darwin", "1"), &c).is_err()
                || own_triple() == Some("x86_64-apple-darwin")
        );
        // A plain build serves only this machine's own triple.
        let native = t.path().join("release-daemon");
        std::fs::create_dir_all(&native).unwrap();
        std::fs::write(native.join("xshelld"), b"NATIVE").unwrap();
        if let Some(own) = own_triple().filter(|o| *o != triple) {
            let got = s.fetch(&want(own, "1"), &c).unwrap();
            assert_eq!(got.bytes, b"NATIVE");
            assert_eq!(
                got.origin,
                Origin::DevBuild {
                    path: native.join("xshelld"),
                    target: None
                }
            );
        }
        let other = ["x86_64-unknown-linux-musl", "x86_64-apple-darwin"]
            .into_iter()
            .find(|t| Some(*t) != own_triple())
            .unwrap();
        assert!(s.fetch(&want(other, "1"), &c).is_err());
    }

    /// This test process's throwaway signing key.
    fn key() -> &'static xshell_release::test_sign::SecretKey {
        static K: std::sync::OnceLock<xshell_release::test_sign::SecretKey> =
            std::sync::OnceLock::new();
        K.get_or_init(xshell_release::test_sign::keygen)
    }

    fn sig(bytes: &[u8]) -> String {
        key().sign(bytes, "xshelld")
    }

    /// An [`HttpReleaseSource`] that verifies with the test key.
    fn source(cache: &Path) -> HttpReleaseSource {
        let mut s = HttpReleaseSource::new(cache.into());
        s.key = key().public_b64();
        // The tests' servers are plain http on loopback.
        s.https_only = false;
        s
    }

    #[test]
    fn cache_is_verified_on_read() {
        let t = tempfile::tempdir().unwrap();
        let mut s = source(t.path());
        s.base = "http://127.0.0.1:9".into(); // nothing listens on discard
        let triple = "x86_64-unknown-linux-musl";
        let c = CancelToken::new();
        let w = want(triple, "1.5.0");
        let p = s.cached(&w);
        // A verified download is served from the cache.
        s.store(&p, b"CACHED", &sig(b"CACHED"));
        let got = s.fetch(&w, &c).unwrap();
        assert_eq!(got.bytes, b"CACHED");
        assert_eq!(
            got.origin,
            Origin::Release(asset_url(&s.base, "1.5.0", triple))
        );
        let leftovers: Vec<_> = std::fs::read_dir(p.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        // Tampered bytes, or bytes without a digest, are deleted and fetched again.
        std::fs::write(&p, b"EVIL").unwrap();
        assert!(s.fetch(&w, &c).is_err());
        assert!(!p.exists() && !digest_path(&p).exists());
        std::fs::write(&p, b"NO DIGEST").unwrap();
        assert!(s.fetch(&w, &c).is_err());
        assert!(!p.exists());
        // Amendment 8: a cached build without a verified signature is discarded.
        s.store(&p, b"CACHED", &sig(b"CACHED"));
        std::fs::remove_file(sig_path(&p)).unwrap();
        assert!(s.fetch(&w, &c).is_err());
        assert!(!p.exists() && !digest_path(&p).exists());
        let foreign = xshell_release::test_sign::keygen();
        s.store(&p, b"CACHED", &foreign.sign(b"CACHED", "x"));
        assert!(s.fetch(&w, &c).is_err());
        assert!(!p.exists() && !sig_path(&p).exists());
    }

    /// A loopback release server: path -> body; anything else is 404.
    fn serve(routes: Vec<(String, Vec<u8>)>) -> String {
        use std::io::{BufRead, BufReader, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(c) = c else { return };
                let mut r = BufReader::new(c.try_clone().unwrap());
                let mut line = String::new();
                let _ = r.read_line(&mut line);
                let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).unwrap_or(0) == 0 || h.trim().is_empty() {
                        break;
                    }
                }
                let body = routes.iter().find(|(p, _)| *p == path).map(|(_, b)| b);
                let mut w = c;
                let _ = match body {
                    Some(b) => w
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                                b.len()
                            )
                            .as_bytes(),
                        )
                        .and_then(|_| w.write_all(b)),
                    None => w.write_all(
                        b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    ),
                };
            }
        });
        base
    }

    /// Amendment 8: the saved-SSH release download needs a signature that verifies; an
    /// unsigned or foreign-signed one is refused and nothing is cached.
    #[test]
    fn release_download_requires_a_signature() {
        let triple = "x86_64-unknown-linux-musl";
        let bytes = b"RELEASE BUILD".to_vec();
        let w = want(triple, "1.5.0");
        let routes = |signature: Option<String>| {
            let mut r = vec![
                (
                    "/release/v1.5.0/xshelld-x86_64-unknown-linux-musl.sha256".to_string(),
                    format!("{}  xshelld\n", sha256_hex(&bytes)).into_bytes(),
                ),
                (
                    "/release/v1.5.0/xshelld-x86_64-unknown-linux-musl".to_string(),
                    bytes.clone(),
                ),
            ];
            if let Some(s) = signature {
                r.push((
                    "/release/v1.5.0/xshelld-x86_64-unknown-linux-musl.sig".to_string(),
                    s.into_bytes(),
                ));
            }
            r
        };
        let foreign = xshell_release::test_sign::keygen();
        for (what, signature) in [
            ("unsigned", None),
            ("foreign key", Some(foreign.sign(&bytes, "x"))),
            ("other bytes", Some(sig(b"other"))),
        ] {
            let t = tempfile::tempdir().unwrap();
            let mut s = source(t.path());
            s.base = serve(routes(signature));
            assert!(s.fetch(&w, &CancelToken::new()).is_err(), "{what}");
            assert!(!s.cached(&w).exists(), "{what}: nothing cached");
        }
        let t = tempfile::tempdir().unwrap();
        let mut s = source(t.path());
        s.base = serve(routes(Some(sig(&bytes))));
        assert_eq!(s.fetch(&w, &CancelToken::new()).unwrap().bytes, bytes);
        let p = s.cached(&w);
        assert!(p.exists() && sig_path(&p).exists());
    }

    /// D13's source asks the release server's `/release/v<V>/<asset>` paths (`.exe` for
    /// Windows), reports a missing build as not found, a missing `.sig` as an empty
    /// signature (refused by hostlink's verification), and answers which targets a version
    /// has from its `.sig`.
    #[test]
    fn get_release_source_paths() {
        use xshell_hostlink::{ReleaseFetchError, ReleaseSource};
        let v = semver::Version::parse("1.6.0-rjw.15.dev.2612051045").unwrap();
        let bytes = b"BUILD".to_vec();
        let a = "/release/v1.6.0-rjw.15.dev.2612051045/xshelld-x86_64-unknown-linux-musl";
        let base =
            serve(vec![
            (format!("{a}.sha256"), format!("{}  x\n", sha256_hex(&bytes)).into_bytes()),
            (format!("{a}.sig"), b"SIG".to_vec()),
            (a.to_string(), bytes.clone()),
            (
                "/release/v1.6.0-rjw.15.dev.2612051045/xshelld-aarch64-unknown-linux-musl.sha256"
                    .to_string(),
                format!("{}  x\n", sha256_hex(&bytes)).into_bytes(),
            ),
            (
                "/release/v1.6.0-rjw.15.dev.2612051045/xshelld-aarch64-unknown-linux-musl"
                    .to_string(),
                bytes.clone(),
            ),
        ]);
        let g = GetReleaseSource::new((format!("{base}/"), false));
        assert_eq!(
            g.asset(&v, "x86_64-pc-windows-msvc"),
            format!("{base}/release/v{v}/xshelld-x86_64-pc-windows-msvc.exe")
        );
        let c = CancelToken::new();
        let d = g.fetch(&v, "x86_64-unknown-linux-musl", &c).unwrap();
        assert_eq!(
            (d.bytes, d.sha256, d.signature),
            (bytes.clone(), sha256_hex(&bytes), "SIG".to_string())
        );
        let unsigned = g.fetch(&v, "aarch64-unknown-linux-musl", &c).unwrap();
        assert_eq!(unsigned.signature, "");
        assert!(matches!(
            g.fetch(&v, "x86_64-pc-windows-msvc", &c),
            Err(ReleaseFetchError::NotFound(_))
        ));
        assert_eq!(g.has_build(&v, "x86_64-unknown-linux-musl"), Ok(true));
        assert_eq!(g.has_build(&v, "aarch64-unknown-linux-musl"), Ok(false));
        assert_eq!(g.has_build(&v, "x86_64-pc-windows-msvc"), Ok(false));
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = format!("http://{}", l.local_addr().unwrap());
        drop(l);
        let g = GetReleaseSource::new((closed, false));
        assert!(g.has_build(&v, "x86_64-unknown-linux-musl").is_err());
        assert!(matches!(
            g.fetch(&v, "x86_64-unknown-linux-musl", &c),
            Err(ReleaseFetchError::Failed(_))
        ));
    }

    /// Slice 4: the xshell app at the manifest's url, with the manifest's signature; a
    /// missing file is not found, an unreachable server a failure.
    #[test]
    fn get_release_source_fetches_the_desktop_from_the_manifest() {
        use xshell_hostlink::{ReleaseFetchError, ReleaseSource};
        let bytes = b"APPIMAGE".to_vec();
        let base = serve(vec![(
            "/release/v1.7.0/xshell_1.7.0_amd64.AppImage".to_string(),
            bytes.clone(),
        )]);
        let release = |url: String| xshell_release::LatestDesktop {
            version: semver::Version::parse("1.7.0").unwrap(),
            url,
            signature: "SIG".into(),
        };
        let g = GetReleaseSource::new((base.clone(), false));
        let c = CancelToken::new();
        let d = g
            .fetch_desktop(
                &release(format!("{base}/release/v1.7.0/xshell_1.7.0_amd64.AppImage")),
                &c,
            )
            .unwrap();
        assert_eq!((d.bytes, d.signature.as_str()), (bytes, "SIG"));
        assert!(matches!(
            g.fetch_desktop(&release(format!("{base}/release/v1.7.0/missing")), &c),
            Err(ReleaseFetchError::NotFound(_))
        ));
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = format!("http://{}/x.AppImage", l.local_addr().unwrap());
        drop(l);
        assert!(matches!(
            g.fetch_desktop(&release(closed), &c),
            Err(ReleaseFetchError::Failed(_))
        ));
    }

    fn want(triple: &str, version: &str) -> Wanted {
        Wanted {
            triple: triple.into(),
            version: version.into(),
            build: None,
        }
    }

    fn build(commit: &str) -> BuildId {
        BuildId {
            commit: commit.into(),
            dirty: None,
            time: 1,
        }
    }

    /// The cache is keyed by (release source, version, build, triple), and a cached binary
    /// must carry the expected build.
    #[test]
    fn cache_key_and_stamp() {
        let t = tempfile::tempdir().unwrap();
        let mut s = source(t.path());
        s.base = "http://127.0.0.1:9".into();
        let ours = build("85ee920a1b2c");
        let w = Wanted {
            build: Some(ours.clone()),
            ..want("x86_64-unknown-linux-musl", "1.5.0")
        };
        let p = s.cached(&w);
        let src = sha256_hex(b"http://127.0.0.1:9")[..12].to_string();
        assert_eq!(
            p,
            t.path()
                .join("xshelld")
                .join(&src)
                .join("1.5.0+85ee920a1b2c")
                .join("xshelld-x86_64-unknown-linux-musl")
        );
        // Every part of the key changes the path.
        let other = |w2: Wanted| assert_ne!(s.cached(&w2), p);
        other(Wanted {
            build: None,
            ..w.clone()
        });
        other(Wanted {
            build: Some(build("000000000000")),
            ..w.clone()
        });
        other(Wanted {
            version: "1.5.1".into(),
            ..w.clone()
        });
        other(Wanted {
            triple: "aarch64-unknown-linux-musl".into(),
            ..w.clone()
        });
        let mut s2 = HttpReleaseSource::new(t.path().into());
        s2.base = "http://127.0.0.1:10".into();
        assert_ne!(s2.cached(&w), p);
        // A verified file of another build is not served (and is dropped).
        let stamped = |b: &BuildId| {
            format!("x @@XSHELL-BUILD-V1:{}:{}@@ y", b.display(), b.time).into_bytes()
        };
        let other = stamped(&build("000000000000"));
        s.store(&p, &other, &sig(&other));
        assert!(s.read_cached(&p, &w).is_none());
        assert!(!p.exists());
        s.store(&p, &stamped(&ours), &sig(&stamped(&ours)));
        assert_eq!(
            s.fetch(&w, &CancelToken::new()).unwrap().bytes,
            stamped(&ours)
        );
    }

    /// A stale workspace build is refused with the rebuild command, never replaced by a
    /// download (the chain does not fall through on the build).
    #[cfg(unix)]
    #[test]
    fn stale_dev_build_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let native = t.path().join("release-daemon");
        std::fs::create_dir_all(&native).unwrap();
        let Some(own) = own_triple() else { return };
        std::fs::write(
            native.join("xshelld"),
            b"@@XSHELL-BUILD-V1:000000000000:1@@",
        )
        .unwrap();
        let w = Wanted {
            build: Some(build("85ee920a1b2c")),
            ..want(own, "1.5.0")
        };
        let f = CargoArtifactSource(t.path().into())
            .fetch(&w, &CancelToken::new())
            .unwrap();
        let e = xshell_hostlink::install::check_fetched(&f, &w).unwrap_err();
        assert_eq!(
            e,
            format!(
                "the bundled xshelld at {} reports 000000000000; this Desktop expects 85ee920a1b2c; rebuild it: cargo build -p xshelld --profile release-daemon",
                native.join("xshelld").display()
            )
        );
        let r = Fetched {
            bytes: f.bytes,
            origin: Origin::Release("u".into()),
            signature: None,
        };
        assert_eq!(
            xshell_hostlink::install::check_fetched(&r, &w).unwrap_err(),
            "the v1.5.0 release’s xshelld reports 000000000000; this Desktop expects 85ee920a1b2c"
        );
    }

    #[test]
    fn concurrent_stores_never_mix() {
        let t = tempfile::tempdir().unwrap();
        let s = Arc::new(source(t.path()));
        let joins: Vec<_> = (0..8u8)
            .map(|i| {
                let s = s.clone();
                std::thread::spawn(move || {
                    let triple = if i % 2 == 0 { "a-triple" } else { "b-triple" };
                    let bytes = vec![i % 2; 256 * 1024];
                    let p = s.cached(&want(triple, "1.5.0"));
                    for _ in 0..10 {
                        s.store(&p, &bytes, &sig(&bytes));
                    }
                })
            })
            .collect();
        for j in joins {
            j.join().unwrap();
        }
        for (triple, byte) in [("a-triple", 0u8), ("b-triple", 1u8)] {
            let w = want(triple, "1.5.0");
            let b = s.read_cached(&s.cached(&w), &w).expect("verified");
            let (b, _) = b;
            assert!(b.len() == 256 * 1024 && b.iter().all(|x| *x == byte));
        }
    }

    /// A server that accepts and never answers; the receiver hears of each connection.
    fn stalled_server() -> (std::sync::mpsc::Receiver<()>, String) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for s in l.incoming() {
                held.push(s);
                if tx.send(()).is_err() {
                    return;
                }
            }
        });
        (rx, base)
    }

    #[test]
    fn stalled_download_is_cancellable() {
        let (accepted, base) = stalled_server();
        let t = tempfile::tempdir().unwrap();
        let mut s = HttpReleaseSource::new(t.path().into());
        s.https_only = false;
        s.base = base;
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        std::thread::spawn(move || {
            accepted.recv_timeout(Duration::from_secs(5)).unwrap();
            c2.cancel();
        });
        let start = Instant::now();
        let e = s
            .fetch(&want("x86_64-unknown-linux-musl", "1.5.0"), &cancel)
            .unwrap_err();
        assert_eq!(e, "cancelled");
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_during_stalled_download() {
        use xshell_hostlink::transport::{CommandSpec, LocalShellTransport, Transport};
        use xshell_hostlink::{
            HostConfig, HostStatus, Manager, ManagerConfig, Observer, Phase, TransportFactory,
        };
        use xshell_protocol::msg::TerminalInfo;

        struct NotInstalled;
        impl Transport for NotInstalled {
            fn command(&self, _: &str) -> CommandSpec {
                LocalShellTransport::default().command("echo 'Linux x86_64'; echo @@XSHELL@@")
            }
            fn describe(&self) -> String {
                "fake".into()
            }
        }
        impl TransportFactory for NotInstalled {
            fn for_host(&self, _: &HostConfig) -> Box<dyn Transport> {
                Box::new(NotInstalled)
            }
        }
        #[derive(Default)]
        struct Probing(std::sync::Mutex<bool>);
        impl Observer for Probing {
            fn status(&self, s: &HostStatus) {
                if s.phase == Some(Phase::Probing) {
                    *self.0.lock().unwrap() = true;
                }
            }
            fn terminals(&self, _: &str, _: &[TerminalInfo]) {}
        }

        let (accepted, base) = stalled_server();
        let t = tempfile::tempdir().unwrap();
        let mut src = HttpReleaseSource::new(t.path().into());
        src.base = base;
        src.https_only = false;
        let obs = Arc::new(Probing::default());
        let m = Manager::new(ManagerConfig::new(
            "1.5.0",
            Arc::new(NotInstalled),
            Arc::new(src),
            obs.clone(),
        ));
        m.configure(vec![HostConfig {
            id: "h_aaaaaaaa".into(),
            name: "a".into(),
            ssh_target: "a".into(),
            color: None,
            daemon_command: None,
            launch_prefixes: Default::default(),
        }])
        .unwrap();
        // The probe finished and the download is stuck on the silent server.
        accepted.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(*obs.0.lock().unwrap());
        let start = Instant::now();
        m.shutdown();
        assert!(
            start.elapsed() <= Duration::from_secs(3),
            "{:?}",
            start.elapsed()
        );
    }
}
