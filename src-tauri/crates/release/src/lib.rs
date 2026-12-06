//! Signed xshell releases (ADR-0022, D1 and D16-D17 of the update plan).
//!
//! Every build a machine installs from the release server or receives over a link carries a
//! minisign signature in the format `tauri signer sign` writes (the format the Tauri updater
//! plugin verifies): the `.sig` file is base64 of the minisign signature text, and the public
//! key is base64 of the minisign public key text. [`verify`] makes the same call as the
//! updater (`tauri-plugin-updater`, `verify_signature`).
//!
//! The public key is built in. [`PUBLIC_KEY_DEFAULT`] is the release key (its private half
//! never leaves the publisher); a build compiled with `XSHELL_UPDATE_PUBKEY` set uses that
//! key instead ([`PUBLIC_KEY`]), so tests and end-to-end builds sign with a throwaway key.
//! The publish scripts refuse a build whose key id ([`key_id`], reported by
//! `xshelld --version`) is not the release key's.
//!
//! Also here: the Release Channels ([`Channel`]), their pointers and update manifests on the
//! release server ([`latest_path`], [`latest_json_path`]), the name of a Daemon release asset
//! ([`asset_name`]) and the dev version rule ([`is_dev_version`], [`dev_version`]).

use base64::Engine;
use std::fmt;

/// The release key's public half, as `tauri.conf.json` holds it (`plugins.updater.pubkey`).
pub const PUBLIC_KEY_DEFAULT: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDZEOTFDMDA1REQxQkYwRTIKUldUaThCdmRCY0NSYlNtVUVqZXdmTXpSUDZoNFVtVjA2eWUwM1B0Sm1UK3BSaUtnd0h3VW5WVzgK";

/// The key this build verifies with: [`PUBLIC_KEY_DEFAULT`], or the compile-time
/// `XSHELL_UPDATE_PUBKEY` (test and end-to-end builds only; never set for a release).
pub const PUBLIC_KEY: &str = match option_env!("XSHELL_UPDATE_PUBKEY") {
    Some(k) if !k.is_empty() => k,
    _ => PUBLIC_KEY_DEFAULT,
};

/// The longest `.sig` file accepted (one is about 400 bytes).
pub const SIG_MAX: u64 = 1024;

/// Why a signature was not accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SigError {
    /// The public key is not one (a broken build, never the signer's fault).
    Key(String),
    /// There is no signature.
    Missing,
    /// The signature is not one: bad base64, not UTF-8, not a minisign signature.
    Malformed(String),
    /// The signature was made with another key.
    WrongKey,
    /// The signature does not match the bytes, or its trusted comment was changed.
    Invalid,
}

impl fmt::Display for SigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SigError::Key(e) => write!(f, "the built-in update key is unusable: {e}"),
            SigError::Missing => f.write_str("the build is not signed"),
            SigError::Malformed(e) => write!(f, "the signature is malformed: {e}"),
            SigError::WrongKey => f.write_str("the build is signed with another key"),
            SigError::Invalid => f.write_str("the signature does not match the build"),
        }
    }
}

impl std::error::Error for SigError {}

fn b64_text(s: &str) -> Result<String, String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(s.trim())
        .map_err(|e| format!("not base64: {e}"))?;
    String::from_utf8(bytes).map_err(|_| "not UTF-8 text".to_string())
}

/// Check `sig_b64` (the contents of a `.sig` file) over `data` with public key `key_b64`
/// (base64 of the minisign public key text). Prehashed and legacy signatures are accepted,
/// as the Tauri updater accepts them; the trusted comment is covered.
pub fn verify(key_b64: &str, data: &[u8], sig_b64: &str) -> Result<(), SigError> {
    let key = b64_text(key_b64)
        .and_then(|t| minisign_verify::PublicKey::decode(&t).map_err(|e| e.to_string()))
        .map_err(SigError::Key)?;
    if sig_b64.trim().is_empty() {
        return Err(SigError::Missing);
    }
    let sig = b64_text(sig_b64)
        .and_then(|t| minisign_verify::Signature::decode(&t).map_err(|e| e.to_string()))
        .map_err(SigError::Malformed)?;
    match key.verify(data, &sig, true) {
        Ok(()) => Ok(()),
        Err(minisign_verify::Error::UnexpectedKeyId) => Err(SigError::WrongKey),
        Err(_) => Err(SigError::Invalid),
    }
}

/// The key id of public key `key_b64`, as minisign prints it (16 upper-case hex digits).
pub fn key_id(key_b64: &str) -> Result<String, SigError> {
    let text = b64_text(key_b64).map_err(SigError::Key)?;
    // Validated like `verify` does, so a key id is only reported for a usable key.
    minisign_verify::PublicKey::decode(&text).map_err(|e| SigError::Key(e.to_string()))?;
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("untrusted comment:"))
        .ok_or_else(|| SigError::Key("no key line".into()))?;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(line)
        .map_err(|e| SigError::Key(e.to_string()))?;
    let id: [u8; 8] = raw
        .get(2..10)
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| SigError::Key("too short".into()))?;
    Ok(format!("{:016X}", u64::from_le_bytes(id)))
}

/// A Release Channel (D16): which pointer on the release server a Desktop follows. A name,
/// never a switch: unknown names are refused, not mapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Channel {
    #[default]
    Stable,
    Dev,
}

impl Channel {
    pub const ALL: [Channel; 2] = [Channel::Stable, Channel::Dev];

    /// `"stable"` or `"dev"`; anything else is `None`.
    pub fn parse(name: &str) -> Option<Channel> {
        match name {
            "stable" => Some(Channel::Stable),
            "dev" => Some(Channel::Dev),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Channel::Stable => "stable",
            Channel::Dev => "dev",
        }
    }
}

impl fmt::Display for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Channel {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        Channel::parse(s).ok_or_else(|| format!("unknown release channel {s:?}"))
    }
}

/// The channel's pointer on the release server: a version line.
pub fn latest_path(ch: Channel) -> &'static str {
    match ch {
        Channel::Stable => "/latest",
        Channel::Dev => "/dev/latest",
    }
}

/// The channel's update manifest on the release server, the `latest.json` the Desktop's
/// updater reads (slice 3): `version`, `notes`, `pub_date` and per-platform `url` and
/// `signature`.
pub fn latest_json_path(ch: Channel) -> &'static str {
    match ch {
        Channel::Stable => "/latest.json",
        Channel::Dev => "/dev/latest.json",
    }
}

/// The release asset of the Daemon for `triple`: `xshelld-<triple>`, with `.exe` for a
/// Windows target (as `scripts/publish-release.sh` publishes it, rjw.9 D3/D7).
pub fn asset_name(triple: &str) -> String {
    if triple.contains("-windows") {
        format!("xshelld-{triple}.exe")
    } else {
        format!("xshelld-{triple}")
    }
}

/// A dev build's version (D17): `<release>.dev.<yyMMddHHmm>`, a pre-release ending in
/// `dev.<digits>`.
pub fn is_dev_version(v: &semver::Version) -> bool {
    let ids: Vec<&str> = v.pre.as_str().split('.').collect();
    ids.len() >= 2
        && ids[ids.len() - 2] == "dev"
        && ids[ids.len() - 1].bytes().all(|b| b.is_ascii_digit())
}

/// The dev version after `release` stamped `stamp` (`yyMMddHHmm`, UTC): newer than
/// `release`, older than the next release. `release` must be a pre-release version that is
/// not itself a dev version (a release without a pre-release part has no dev version that
/// sorts after it and before the next one).
pub fn dev_version(release: &semver::Version, stamp: &str) -> Result<semver::Version, String> {
    if release.pre.is_empty() || is_dev_version(release) || !release.build.is_empty() {
        return Err(format!("{release} cannot carry a dev version"));
    }
    if stamp.len() != 10 || !stamp.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("{stamp:?} is not a yyMMddHHmm stamp"));
    }
    semver::Version::parse(&format!("{release}.dev.{stamp}")).map_err(|e| e.to_string())
}

/// Check `sig_b64` over `data` as [`verify`] does and return the signature's trusted comment
/// (covered by the signature), e.g. `timestamp:1700000000\tfile:xshell.AppImage\tversion:1.6.0`.
pub fn verify_comment(key_b64: &str, data: &[u8], sig_b64: &str) -> Result<String, SigError> {
    let (key, sig) = decode_pair(key_b64, sig_b64)?;
    match key.verify(data, &sig, true) {
        Ok(()) => Ok(sig.trusted_comment().to_string()),
        Err(minisign_verify::Error::UnexpectedKeyId) => Err(SigError::WrongKey),
        Err(_) => Err(SigError::Invalid),
    }
}

/// [`verify_comment`] over everything `reader` yields, without holding it in memory (a
/// Desktop AppImage is about 85 MiB). A legacy (not prehashed) signature cannot be checked
/// in a stream and is refused as [`SigError::Invalid`]; `tauri signer` never writes one.
pub fn verify_reader_comment(
    key_b64: &str,
    mut reader: impl std::io::Read,
    sig_b64: &str,
) -> Result<String, SigError> {
    let (key, sig) = decode_pair(key_b64, sig_b64)?;
    let mut v = match key.verify_stream(&sig) {
        Ok(v) => v,
        Err(minisign_verify::Error::UnexpectedKeyId) => return Err(SigError::WrongKey),
        Err(_) => return Err(SigError::Invalid),
    };
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => v.update(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(SigError::Malformed(format!("cannot read the build: {e}"))),
        }
    }
    v.finalize().map_err(|_| SigError::Invalid)?;
    Ok(sig.trusted_comment().to_string())
}

fn decode_pair(
    key_b64: &str,
    sig_b64: &str,
) -> Result<(minisign_verify::PublicKey, minisign_verify::Signature), SigError> {
    let key = b64_text(key_b64)
        .and_then(|t| minisign_verify::PublicKey::decode(&t).map_err(|e| e.to_string()))
        .map_err(SigError::Key)?;
    if sig_b64.trim().is_empty() {
        return Err(SigError::Missing);
    }
    let sig = b64_text(sig_b64)
        .and_then(|t| minisign_verify::Signature::decode(&t).map_err(|e| e.to_string()))
        .map_err(SigError::Malformed)?;
    Ok((key, sig))
}

/// The version a trusted comment names (`version:<v>`, one of its tab-separated `key:value`
/// fields, as the Tauri CLI writes it and the Tauri updater reads it). `None` without one.
pub fn desktop_version_of(comment: &str) -> Option<&str> {
    comment
        .split('\t')
        .find_map(|field| field.trim().strip_prefix("version:"))
        .filter(|v| !v.is_empty())
}

/// The `latest.json` platform keys of the Linux Desktop AppImage, in the order they are
/// looked up (slice 3).
pub const DESKTOP_PLATFORM_KEYS: [&str; 2] = ["linux-x86_64-appimage", "linux-x86_64"];

/// The `latest.json` keys of the Linux Desktop AppImage for architecture `arch`
/// (`std::env::consts::ARCH`): empty where no Desktop build is published (slice 4 amendment
/// 18: x86_64 only today).
pub fn desktop_platform_keys(arch: &str) -> &'static [&'static str] {
    match arch {
        "x86_64" => &DESKTOP_PLATFORM_KEYS,
        _ => &[],
    }
}

/// The `latest.json` platform key of the Windows Desktop installer (NSIS, slice 5): the only
/// Windows entry a manifest lists (the zip is no longer published).
pub const WINDOWS_PLATFORM_KEYS: [&str; 1] = ["windows-x86_64-nsis"];

/// The largest `latest.json` accepted.
pub const LATEST_JSON_MAX: u64 = 256 * 1024;

/// What a channel's `latest.json` announces for one platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatestDesktop {
    pub version: semver::Version,
    /// Where the build is (as published; a client may rewrite the origin).
    pub url: String,
    /// The build's `.sig` contents (base64 of the minisign signature text).
    pub signature: String,
}

/// Why a `latest.json` was not usable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LatestJsonError {
    /// Not JSON, no valid `version`, or a platform entry without `url`/`signature`.
    Malformed(String),
    /// None of the platform keys is listed.
    NoPlatform,
}

impl fmt::Display for LatestJsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LatestJsonError::Malformed(e) => write!(f, "the update manifest is malformed: {e}"),
            LatestJsonError::NoPlatform => {
                f.write_str("the update manifest has no build for this machine")
            }
        }
    }
}

impl std::error::Error for LatestJsonError {}

/// Read a `latest.json` (`version`, `platforms.<key>.url` and `.signature`): the entry of
/// the first of `keys` listed ([`DESKTOP_PLATFORM_KEYS`] for the Linux AppImage). A leading
/// `v` of the version is accepted, as the Tauri updater accepts it.
pub fn parse_latest_json(text: &str, keys: &[&str]) -> Result<LatestDesktop, LatestJsonError> {
    let v: serde_json::Value =
        serde_json::from_str(text).map_err(|e| LatestJsonError::Malformed(e.to_string()))?;
    let version = v["version"]
        .as_str()
        .map(|s| s.trim().trim_start_matches('v'))
        .and_then(|s| semver::Version::parse(s).ok())
        .ok_or_else(|| LatestJsonError::Malformed("no valid version".into()))?;
    let Some(entry) = keys.iter().find_map(|k| v["platforms"].get(*k)) else {
        return Err(LatestJsonError::NoPlatform);
    };
    let field = |name: &str| {
        entry[name]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| LatestJsonError::Malformed(format!("no {name}")))
    };
    Ok(LatestDesktop {
        version,
        url: field("url")?,
        signature: field("signature")?,
    })
}

#[cfg(feature = "test-sign")]
pub mod test_sign;

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE_PUB: &str = include_str!("../tests/fixtures/fixture.key.pub");
    const FIXTURE_DATA: &[u8] = include_bytes!("../tests/fixtures/payload.txt");
    const FIXTURE_SIG: &str = include_str!("../tests/fixtures/payload.txt.sig");

    /// A signature made by `tauri signer sign` (with a throwaway key) verifies.
    #[test]
    fn tauri_signer_fixture_verifies() {
        assert_eq!(verify(FIXTURE_PUB, FIXTURE_DATA, FIXTURE_SIG), Ok(()));
        assert_eq!(key_id(FIXTURE_PUB).unwrap(), "A12A13FBDF7A9DDB");
    }

    #[test]
    fn fixture_tampered_or_foreign_refused() {
        let mut data = FIXTURE_DATA.to_vec();
        data[0] ^= 1;
        assert_eq!(
            verify(FIXTURE_PUB, &data, FIXTURE_SIG),
            Err(SigError::Invalid)
        );
        assert_eq!(
            verify(PUBLIC_KEY_DEFAULT, FIXTURE_DATA, FIXTURE_SIG),
            Err(SigError::WrongKey)
        );
        assert_eq!(
            verify(FIXTURE_PUB, FIXTURE_DATA, ""),
            Err(SigError::Missing)
        );
        assert!(matches!(
            verify(FIXTURE_PUB, FIXTURE_DATA, "%%%"),
            Err(SigError::Malformed(_))
        ));
        let not_utf8 = base64::engine::general_purpose::STANDARD.encode([0xff, 0xfe, 0x00]);
        assert!(matches!(
            verify(FIXTURE_PUB, FIXTURE_DATA, &not_utf8),
            Err(SigError::Malformed(_))
        ));
        let not_minisign = base64::engine::general_purpose::STANDARD.encode("hello\nworld\n");
        assert!(matches!(
            verify(FIXTURE_PUB, FIXTURE_DATA, &not_minisign),
            Err(SigError::Malformed(_))
        ));
        assert!(matches!(
            verify("not a key", FIXTURE_DATA, FIXTURE_SIG),
            Err(SigError::Key(_))
        ));
    }

    /// The trusted comment is signed too: changing it fails.
    #[test]
    fn fixture_trusted_comment_altered_refused() {
        let text = b64_text(FIXTURE_SIG).unwrap();
        let altered = text.replace("file:payload.txt", "file:payload.bin");
        assert_ne!(altered, text);
        let sig = base64::engine::general_purpose::STANDARD.encode(altered);
        assert_eq!(
            verify(FIXTURE_PUB, FIXTURE_DATA, &sig),
            Err(SigError::Invalid)
        );
    }

    /// The built-in key is the one the Tauri updater is configured with.
    #[test]
    fn default_key_matches_tauri_conf() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../../../tauri.conf.json")).unwrap();
        assert_eq!(
            conf["plugins"]["updater"]["pubkey"].as_str(),
            Some(PUBLIC_KEY_DEFAULT)
        );
        assert_eq!(key_id(PUBLIC_KEY_DEFAULT).unwrap(), "6D91C005DD1BF0E2");
    }

    #[test]
    fn channels_parse_and_refuse_unknown() {
        for ch in Channel::ALL {
            assert_eq!(Channel::parse(ch.as_str()), Some(ch));
            assert_eq!(ch.as_str().parse::<Channel>(), Ok(ch));
        }
        for bad in ["", "Stable", "DEV", "canary", " dev"] {
            assert_eq!(Channel::parse(bad), None, "{bad:?}");
            assert!(bad.parse::<Channel>().is_err());
        }
        assert_eq!(Channel::default(), Channel::Stable);
        assert_eq!(latest_path(Channel::Stable), "/latest");
        assert_eq!(latest_path(Channel::Dev), "/dev/latest");
        assert_eq!(latest_json_path(Channel::Stable), "/latest.json");
        assert_eq!(latest_json_path(Channel::Dev), "/dev/latest.json");
    }

    #[test]
    fn trusted_comment_and_its_version() {
        let c = verify_comment(FIXTURE_PUB, FIXTURE_DATA, FIXTURE_SIG).unwrap();
        assert!(c.contains("file:payload.txt"), "{c}");
        assert_eq!(
            verify_reader_comment(FIXTURE_PUB, FIXTURE_DATA, FIXTURE_SIG).unwrap(),
            c
        );
        let mut data = FIXTURE_DATA.to_vec();
        data[0] ^= 1;
        assert_eq!(
            verify_comment(FIXTURE_PUB, &data, FIXTURE_SIG),
            Err(SigError::Invalid)
        );
        assert_eq!(
            verify_reader_comment(FIXTURE_PUB, &data[..], FIXTURE_SIG),
            Err(SigError::Invalid)
        );
        assert_eq!(
            verify_reader_comment(PUBLIC_KEY_DEFAULT, FIXTURE_DATA, FIXTURE_SIG),
            Err(SigError::WrongKey)
        );
        assert_eq!(
            verify_comment(FIXTURE_PUB, FIXTURE_DATA, " "),
            Err(SigError::Missing)
        );
        assert_eq!(
            desktop_version_of("timestamp:1\tfile:xshell.AppImage\tversion:1.6.0-rjw.15"),
            Some("1.6.0-rjw.15")
        );
        assert_eq!(desktop_version_of("timestamp:1\tfile:x"), None);
        assert_eq!(desktop_version_of("version:"), None);
        assert_eq!(desktop_version_of(""), None);
    }

    #[test]
    fn latest_json_platforms() {
        let doc = |platforms: serde_json::Value| {
            serde_json::json!({"version":"1.7.0","notes":"n","pub_date":"x","platforms":platforms})
                .to_string()
        };
        let both = doc(serde_json::json!({
            "linux-x86_64": {"url":"https://h/b","signature":"s2"},
            "linux-x86_64-appimage": {"url":"https://h/a","signature":"s1"}
        }));
        let l = parse_latest_json(&both, &DESKTOP_PLATFORM_KEYS).unwrap();
        assert_eq!(l.version, semver::Version::parse("1.7.0").unwrap());
        assert_eq!(
            (l.url.as_str(), l.signature.as_str()),
            ("https://h/a", "s1")
        );
        let plain =
            doc(serde_json::json!({"linux-x86_64": {"url":"https://h/b","signature":"s2"}}));
        assert_eq!(
            parse_latest_json(&plain, &DESKTOP_PLATFORM_KEYS)
                .unwrap()
                .url,
            "https://h/b"
        );
        let none = doc(serde_json::json!({"darwin-aarch64": {"url":"u","signature":"s"}}));
        assert_eq!(
            parse_latest_json(&none, &DESKTOP_PLATFORM_KEYS),
            Err(LatestJsonError::NoPlatform)
        );
        assert_eq!(
            parse_latest_json(&doc(serde_json::json!({})), &DESKTOP_PLATFORM_KEYS),
            Err(LatestJsonError::NoPlatform)
        );
        let nosig = doc(serde_json::json!({"linux-x86_64": {"url":"u"}}));
        assert!(matches!(
            parse_latest_json(&nosig, &DESKTOP_PLATFORM_KEYS),
            Err(LatestJsonError::Malformed(_))
        ));
        for bad in ["", "{}", r#"{"version":"x"}"#, "[1]"] {
            assert!(matches!(
                parse_latest_json(bad, &DESKTOP_PLATFORM_KEYS),
                Err(LatestJsonError::Malformed(_))
            ));
        }
        let v = serde_json::json!({"version":"v1.7.0","platforms":{"linux-x86_64":{"url":"u","signature":"s"}}});
        assert_eq!(
            parse_latest_json(&v.to_string(), &DESKTOP_PLATFORM_KEYS)
                .unwrap()
                .version
                .to_string(),
            "1.7.0"
        );
    }

    #[test]
    fn desktop_keys_per_architecture() {
        assert_eq!(desktop_platform_keys("x86_64"), &DESKTOP_PLATFORM_KEYS);
        assert!(desktop_platform_keys("aarch64").is_empty());
        assert!(desktop_platform_keys("riscv64").is_empty());
    }

    #[test]
    fn asset_names_per_triple() {
        assert_eq!(
            asset_name("x86_64-pc-windows-msvc"),
            "xshelld-x86_64-pc-windows-msvc.exe"
        );
        assert_eq!(
            asset_name("x86_64-unknown-linux-musl"),
            "xshelld-x86_64-unknown-linux-musl"
        );
    }

    /// D17: dev builds sort after their release and before the next, by semver precedence
    /// and by `Ord` (what the Tauri updater compares with).
    #[test]
    fn dev_version_order() {
        let order = [
            "1.6.0-rjw.14",
            "1.6.0-rjw.15",
            "1.6.0-rjw.15.dev.2612051045",
            "1.6.0-rjw.15.dev.2612051100",
            "1.6.0-rjw.16",
        ];
        let v: Vec<semver::Version> = order
            .iter()
            .map(|s| semver::Version::parse(s).unwrap())
            .collect();
        for w in v.windows(2) {
            assert!(w[0].cmp_precedence(&w[1]).is_lt(), "{} < {}", w[0], w[1]);
            assert!(w[0] < w[1], "{} < {}", w[0], w[1]);
        }
        let dev: Vec<bool> = v.iter().map(is_dev_version).collect();
        assert_eq!(dev, [false, false, true, true, false]);
    }

    #[test]
    fn dev_version_formatting() {
        let r = semver::Version::parse("1.6.0-rjw.15").unwrap();
        assert_eq!(
            dev_version(&r, "2612051045").unwrap().to_string(),
            "1.6.0-rjw.15.dev.2612051045"
        );
        assert!(dev_version(&r, "26120510").is_err());
        assert!(dev_version(&r, "26120510xx").is_err());
        let plain = semver::Version::parse("1.7.0").unwrap();
        assert!(dev_version(&plain, "2612051045").is_err());
        let dev = semver::Version::parse("1.6.0-rjw.15.dev.2612051045").unwrap();
        assert!(dev_version(&dev, "2612051100").is_err());
        assert!(!is_dev_version(
            &semver::Version::parse("1.6.0-dev").unwrap()
        ));
        assert!(!is_dev_version(
            &semver::Version::parse("1.6.0-rjw.15.dev.x1").unwrap()
        ));
    }
}
