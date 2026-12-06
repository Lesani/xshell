//! Releases as this Desktop sees them (ADR-0022, slice 2): the newest stable and dev
//! versions it learned ([`LatestReleases`]), which machine types a dev build has a build for
//! ([`BuildTargets`]), and the signed release builds it downloads for a Ring Host that cannot
//! reach the release server itself (D13, [`ReleaseSource`], [`verify_download`]).

use crate::cancel::CancelToken;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use xshell_protocol::build::{scan_stamp, BuildId};
pub use xshell_release::Channel;

/// What the release server last said, and the Release Channel this Desktop follows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LatestReleases {
    pub channel: Channel,
    /// `<get>/latest`.
    pub stable: Option<semver::Version>,
    /// `<get>/dev/latest` (asked only while following dev).
    pub dev: Option<semver::Version>,
    /// The Linux xshell app `<get>/latest.json` announces (slice 4); `None` when unknown or
    /// it lists no AppImage.
    pub desktop_stable: Option<xshell_release::LatestDesktop>,
    /// The same from `<get>/dev/latest.json` (asked only while following dev).
    pub desktop_dev: Option<xshell_release::LatestDesktop>,
    /// The Windows installer `<get>/latest.json` announces (slice 5,
    /// [`xshell_release::WINDOWS_PLATFORM_KEYS`]); `None` when unknown or not listed.
    pub windows_stable: Option<xshell_release::LatestDesktop>,
    /// The same from `<get>/dev/latest.json`.
    pub windows_dev: Option<xshell_release::LatestDesktop>,
}

impl LatestReleases {
    /// The newest version of the followed channel: on dev the greater of the two pointers
    /// (semver precedence), on stable the stable one.
    pub fn followed(&self) -> Option<semver::Version> {
        match self.channel {
            Channel::Stable => self.stable.clone(),
            Channel::Dev => match (&self.stable, &self.dev) {
                (Some(s), Some(d)) if d.cmp_precedence(s).is_gt() => Some(d.clone()),
                (Some(s), _) => Some(s.clone()),
                (None, d) => d.clone(),
            },
        }
    }
}

impl LatestReleases {
    /// The xshell app a request naming `channel` installs (the manifest the Daemon reads
    /// for that channel).
    pub fn desktop(&self, channel: Channel) -> Option<&xshell_release::LatestDesktop> {
        match channel {
            Channel::Stable => self.desktop_stable.as_ref(),
            Channel::Dev => self.desktop_dev.as_ref(),
        }
    }
}

impl LatestReleases {
    /// The Windows installer a machine following `channel` is updated to (slice 5): on
    /// stable the stable manifest's; on dev the newer of the two, and the stable one when
    /// the dev manifest lists no Windows installer (amendment 13: the Windows Desktop's own
    /// check falls back the same way).
    pub fn windows(&self, channel: Channel) -> Option<&xshell_release::LatestDesktop> {
        match channel {
            Channel::Stable => self.windows_stable.as_ref(),
            Channel::Dev => match (&self.windows_stable, &self.windows_dev) {
                (Some(s), Some(d)) if s.version.cmp_precedence(&d.version).is_gt() => Some(s),
                (_, Some(d)) => Some(d),
                (s, None) => s.as_ref(),
            },
        }
    }
}

/// An ELF file is not what a Windows machine installs: a Windows installer is a PE file
/// (`MZ`).
pub fn is_windows_program(bytes: &[u8]) -> bool {
    bytes.starts_with(b"MZ")
}

/// Check a download of the Windows installer `release` announced (slice 5, D13): the
/// signature (with `key`), then that its trusted comment names exactly that version, then
/// the PE format. The Daemon and its owning Desktop check everything again.
pub fn verify_installer(
    key: &str,
    release: &xshell_release::LatestDesktop,
    d: DesktopDownload,
) -> Result<SignedDesktop, String> {
    use sha2::{Digest, Sha256};
    let comment =
        xshell_release::verify_comment(key, &d.bytes, &d.signature).map_err(|e| e.to_string())?;
    let named = xshell_release::desktop_version_of(&comment)
        .and_then(|v| semver::Version::parse(v).ok())
        .ok_or("the signature names no version")?;
    if named != release.version {
        return Err(format!(
            "the signature names version {named}, not {}",
            release.version
        ));
    }
    if !is_windows_program(&d.bytes) {
        return Err("not a Windows program".into());
    }
    Ok(SignedDesktop {
        version: release.version.to_string(),
        sha256: format!("{:x}", Sha256::digest(&d.bytes)),
        bytes: d.bytes,
        signature: d.signature,
    })
}

/// Whether a machine of Daemon target `triple` runs the Linux xshell app the manifests
/// announce ([`xshell_release::DESKTOP_PLATFORM_KEYS`]: x86_64 Linux).
pub fn desktop_platform(triple: &str) -> bool {
    triple.starts_with("x86_64-") && triple.contains("-linux")
}

/// An xshell app build as downloaded for a machine update (slice 4): not verified yet.
#[derive(Clone, Debug)]
pub struct DesktopDownload {
    pub bytes: Vec<u8>,
    /// The manifest's signature.
    pub signature: String,
}

/// An xshell app build that passed this Desktop's checks: its signature with the built-in
/// key, the version its trusted comment names, and the AppImage format. The Host checks
/// everything again.
#[derive(Clone, Debug)]
pub struct SignedDesktop {
    pub version: String,
    pub bytes: Vec<u8>,
    pub sha256: String,
    pub signature: String,
}

/// An ELF file with the AppImage type-2 magic.
pub fn is_appimage(bytes: &[u8]) -> bool {
    bytes.len() > 11 && bytes.starts_with(b"\x7fELF") && &bytes[8..11] == b"AI\x02"
}

/// Check a download of the xshell app `release` announced: the signature (with `key`),
/// then that its trusted comment names exactly that version, then the AppImage format.
pub fn verify_desktop(
    key: &str,
    release: &xshell_release::LatestDesktop,
    d: DesktopDownload,
) -> Result<SignedDesktop, String> {
    use sha2::{Digest, Sha256};
    let comment =
        xshell_release::verify_comment(key, &d.bytes, &d.signature).map_err(|e| e.to_string())?;
    let named = xshell_release::desktop_version_of(&comment)
        .and_then(|v| semver::Version::parse(v).ok())
        .ok_or("the signature names no version")?;
    if named != release.version {
        return Err(format!(
            "the signature names version {named}, not {}",
            release.version
        ));
    }
    if !is_appimage(&d.bytes) {
        return Err("not an AppImage".into());
    }
    Ok(SignedDesktop {
        version: release.version.to_string(),
        sha256: format!("{:x}", Sha256::digest(&d.bytes)),
        bytes: d.bytes,
        signature: d.signature,
    })
}

/// A release build as downloaded: not verified yet.
#[derive(Clone, Debug)]
pub struct ReleaseDownload {
    pub bytes: Vec<u8>,
    /// From the `.sha256` file.
    pub sha256: String,
    /// The `.sig` file's contents.
    pub signature: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReleaseFetchError {
    /// The release has no build for this machine type (404).
    NotFound(String),
    /// Anything else: unreachable, an error status, too large, cancelled.
    Failed(String),
}

impl std::fmt::Display for ReleaseFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReleaseFetchError::NotFound(e) | ReleaseFetchError::Failed(e) => f.write_str(e),
        }
    }
}

/// Where this Desktop downloads release builds (the release server in production).
pub trait ReleaseSource: Send + Sync {
    /// The Daemon build of release `version` for `triple`, with its checksum and signature.
    fn fetch(
        &self,
        version: &semver::Version,
        triple: &str,
        cancel: &CancelToken,
    ) -> Result<ReleaseDownload, ReleaseFetchError>;
    /// Whether release `version` has a build for `triple` (its `.sig` is there). `Err`: not
    /// known now (the server cannot be reached).
    fn has_build(&self, version: &semver::Version, triple: &str) -> Result<bool, String>;
    /// The xshell app build `release` announces, with its signature (slice 4).
    fn fetch_desktop(
        &self,
        _release: &xshell_release::LatestDesktop,
        _cancel: &CancelToken,
    ) -> Result<DesktopDownload, ReleaseFetchError> {
        Err(ReleaseFetchError::Failed("no release server".into()))
    }
}

/// No release server (tests, and a Desktop built without one): nothing is ever fetched.
pub struct NoReleases;

impl ReleaseSource for NoReleases {
    fn fetch(
        &self,
        _: &semver::Version,
        _: &str,
        _: &CancelToken,
    ) -> Result<ReleaseDownload, ReleaseFetchError> {
        Err(ReleaseFetchError::Failed("no release server".into()))
    }
    fn has_build(&self, _: &semver::Version, _: &str) -> Result<bool, String> {
        Err("no release server".into())
    }
}

/// A release build that passed this Desktop's checks: its signature over the bytes with the
/// built-in key, its checksum, and a build stamp.
#[derive(Clone, Debug)]
pub struct SignedBuild {
    pub version: String,
    pub build: BuildId,
    pub bytes: Vec<u8>,
    pub sha256: String,
    pub signature: String,
}

/// Check a download of release `version`: the signature first (with `key`), then the
/// checksum, then the build stamp. The Host checks everything again.
pub fn verify_download(
    key: &str,
    version: &semver::Version,
    d: ReleaseDownload,
) -> Result<SignedBuild, String> {
    use sha2::{Digest, Sha256};
    xshell_release::verify(key, &d.bytes, &d.signature).map_err(|e| e.to_string())?;
    let got = format!("{:x}", Sha256::digest(&d.bytes));
    let want: String = d.sha256.trim().chars().take(64).collect();
    if !got.eq_ignore_ascii_case(&want) {
        return Err(format!("checksum mismatch: expected {want}, got {got}"));
    }
    let build = scan_stamp(&d.bytes)
        .map_err(|e| format!("not an xshell build: {e}"))?
        .ok_or("the build has no build stamp")?;
    Ok(SignedBuild {
        version: version.to_string(),
        build,
        bytes: d.bytes,
        sha256: got,
        signature: d.signature,
    })
}

enum Probe {
    Pending,
    Known(bool),
}

type Republish = Box<dyn Fn() + Send + Sync>;

/// Which machine types a release (in practice a dev build: a release has every type) has a
/// build for, asked once per (version, target) on a thread of its own. While a question is
/// open the answer is unknown; when it comes, every registered Host publishes again.
#[derive(Default)]
pub struct BuildTargets {
    known: Mutex<HashMap<(semver::Version, String), Probe>>,
    hosts: Mutex<Vec<Weak<dyn Fn() + Send + Sync>>>,
}

impl BuildTargets {
    /// `Some(answer)` when known; `None` while it is asked (started now when new).
    pub(crate) fn lookup(
        self: &Arc<Self>,
        source: &Arc<dyn ReleaseSource>,
        version: &semver::Version,
        triple: &str,
    ) -> Option<bool> {
        let key = (version.clone(), triple.to_string());
        {
            let mut known = self.known.lock().unwrap();
            match known.get(&key) {
                Some(Probe::Known(b)) => return Some(*b),
                Some(Probe::Pending) => return None,
                None => {
                    known.insert(key.clone(), Probe::Pending);
                }
            }
        }
        let me = Arc::downgrade(self);
        let source = source.clone();
        let spawned = std::thread::Builder::new()
            .name("release-targets".into())
            .spawn(move || {
                // Not reachable now: treated as "no build", so the stable release is offered
                // (asked again after the next refresh of the latest releases).
                let answer = source.has_build(&key.0, &key.1).unwrap_or(false);
                let Some(me) = me.upgrade() else { return };
                me.known.lock().unwrap().insert(key, Probe::Known(answer));
                me.republish();
            });
        if spawned.is_err() {
            self.known
                .lock()
                .unwrap()
                .insert((version.clone(), triple.to_string()), Probe::Known(false));
            return Some(false);
        }
        None
    }

    /// Forget every answer (new latest releases or another channel).
    pub(crate) fn clear(&self) {
        self.known
            .lock()
            .unwrap()
            .retain(|_, p| matches!(p, Probe::Pending));
    }

    /// `republish` runs whenever an answer arrives, for as long as the returned handle lives.
    pub(crate) fn register(&self, republish: Republish) -> Arc<dyn Fn() + Send + Sync> {
        let f: Arc<dyn Fn() + Send + Sync> = Arc::from(republish);
        let mut hosts = self.hosts.lock().unwrap();
        hosts.retain(|w| w.strong_count() > 0);
        hosts.push(Arc::downgrade(&f));
        f
    }

    fn republish(&self) {
        let hosts: Vec<_> = self
            .hosts
            .lock()
            .unwrap()
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        for f in hosts {
            f();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> semver::Version {
        semver::Version::parse(s).unwrap()
    }

    #[test]
    fn followed_per_channel() {
        let mut l = LatestReleases {
            channel: Channel::Stable,
            stable: Some(v("1.6.0-rjw.15")),
            dev: Some(v("1.6.0-rjw.15.dev.2612051045")),
            ..Default::default()
        };
        assert_eq!(l.followed(), Some(v("1.6.0-rjw.15")));
        l.channel = Channel::Dev;
        assert_eq!(l.followed(), Some(v("1.6.0-rjw.15.dev.2612051045")));
        // A release newer than the dev build wins on dev too.
        l.stable = Some(v("1.6.0-rjw.16"));
        assert_eq!(l.followed(), Some(v("1.6.0-rjw.16")));
        l.stable = None;
        assert_eq!(l.followed(), Some(v("1.6.0-rjw.15.dev.2612051045")));
    }

    fn appimage(tag: &str) -> Vec<u8> {
        let mut b = b"\x7fELF\x02\x01\x01\x00AI\x02\x00\x00\x00\x00\x00".to_vec();
        b.extend_from_slice(tag.as_bytes());
        b
    }

    /// The signature, the version in its trusted comment, the AppImage format.
    #[test]
    fn verify_desktop_checks_signature_version_and_format() {
        let k = xshell_release::test_sign::keygen();
        let pk = k.public_b64();
        let release = |version: &str| xshell_release::LatestDesktop {
            version: v(version),
            url: "https://h/xshell.AppImage".into(),
            signature: String::new(),
        };
        let bytes = appimage("new");
        let signed = |bytes: &[u8], comment: &str| DesktopDownload {
            bytes: bytes.to_vec(),
            signature: k.sign_with_comment(bytes, comment),
        };
        let ok = signed(&bytes, "timestamp:1\tfile:xshell.AppImage\tversion:1.7.0");
        let s = verify_desktop(&pk, &release("1.7.0"), ok.clone()).unwrap();
        assert_eq!(s.version, "1.7.0");
        assert_eq!(s.sha256.len(), 64);
        // Another version in the signature than announced.
        assert!(verify_desktop(&pk, &release("1.7.1"), ok.clone())
            .unwrap_err()
            .contains("1.7.0"));
        // No version in the signature.
        let unnamed = signed(&bytes, "timestamp:1\tfile:xshell.AppImage");
        assert!(verify_desktop(&pk, &release("1.7.0"), unnamed).is_err());
        // Another key, tampered bytes, no signature.
        let foreign = xshell_release::test_sign::keygen().public_b64();
        assert!(verify_desktop(&foreign, &release("1.7.0"), ok.clone()).is_err());
        let mut tampered = ok.clone();
        tampered.bytes.push(b'!');
        assert!(verify_desktop(&pk, &release("1.7.0"), tampered).is_err());
        let mut unsigned = ok.clone();
        unsigned.signature = String::new();
        assert!(verify_desktop(&pk, &release("1.7.0"), unsigned).is_err());
        // Signed, but not an AppImage.
        let plain = signed(b"#!/bin/sh\n", "version:1.7.0");
        assert!(verify_desktop(&pk, &release("1.7.0"), plain)
            .unwrap_err()
            .contains("AppImage"));
    }

    #[test]
    fn desktop_platform_is_x86_64_linux() {
        assert!(desktop_platform("x86_64-unknown-linux-musl"));
        assert!(desktop_platform("x86_64-unknown-linux-gnu"));
        assert!(!desktop_platform("aarch64-unknown-linux-musl"));
        assert!(!desktop_platform("x86_64-pc-windows-msvc"));
        assert!(!desktop_platform("x86_64-apple-darwin"));
    }

    #[test]
    fn verify_download_checks_signature_checksum_stamp() {
        use sha2::{Digest, Sha256};
        let k = xshell_release::test_sign::keygen();
        let pk = k.public_b64();
        let bytes = b"x @@XSHELL-BUILD-V1:0123456789ab:7@@ y".to_vec();
        let sha = format!("{:x}", Sha256::digest(&bytes));
        let ok = ReleaseDownload {
            bytes: bytes.clone(),
            sha256: format!("{sha}  xshelld-x"),
            signature: k.sign(&bytes, "x"),
        };
        let b = verify_download(&pk, &v("1.0.0"), ok.clone()).unwrap();
        assert_eq!(b.build.commit, "0123456789ab");
        let foreign = xshell_release::test_sign::keygen().public_b64();
        assert!(verify_download(&foreign, &v("1.0.0"), ok.clone())
            .unwrap_err()
            .contains("another key"));
        let mut tampered = ok.clone();
        tampered.bytes.push(b'!');
        tampered.sha256 = format!("{:x}", Sha256::digest(&tampered.bytes));
        assert!(verify_download(&pk, &v("1.0.0"), tampered).is_err());
        let mut wrong_sum = ok.clone();
        wrong_sum.sha256 = "0".repeat(64);
        assert!(verify_download(&pk, &v("1.0.0"), wrong_sum)
            .unwrap_err()
            .contains("checksum"));
        let unstamped = b"no stamp".to_vec();
        let d = ReleaseDownload {
            sha256: format!("{:x}", Sha256::digest(&unstamped)),
            signature: k.sign(&unstamped, "x"),
            bytes: unstamped,
        };
        assert!(verify_download(&pk, &v("1.0.0"), d).is_err());
    }
}
