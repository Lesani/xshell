//! What a Daemon's `hello` means for this Desktop (ADR-0003): usable, usable with an update
//! pending, or unusable until one side is updated; and which update this Desktop offers
//! (ADR-0022): versions decide everything, builds of one version are never compared (D17,
//! D21).

use crate::release::{Channel, LatestReleases};
use std::cmp::Ordering;
use xshell_protocol::build::BuildId;
use xshell_protocol::msg::{Hello, ProtocolRange};
use xshell_protocol::negotiate::{negotiate, Older};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncompatibleReason {
    /// The Daemon only speaks older protocols: upgrading it fixes this.
    Older,
    /// The Daemon only speaks newer protocols: the Desktop must be updated.
    Newer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Classified {
    Compatible {
        negotiated: u32,
        upgrade_pending: bool,
    },
    Incompatible {
        reason: IncompatibleReason,
        message: String,
    },
}

pub fn incompatible_message(ours: ProtocolRange, hello: &Hello) -> String {
    format!(
        "no common protocol version: this Desktop speaks {ours}, xshelld {} on the host speaks {}",
        hello.version, hello.protocol
    )
}

/// Whether this Desktop's build is an update for a Daemon of version `daemon` (the Local
/// Host, an SSH route): only a strictly older version (semver precedence). Versions that do
/// not parse have no order.
pub fn update_eligible(desktop: &str, daemon: &str) -> bool {
    match (
        semver::Version::parse(daemon),
        semver::Version::parse(desktop),
    ) {
        (Ok(d), Ok(us)) => d.cmp_precedence(&us) == Ordering::Less,
        _ => false,
    }
}

/// A Host that updates itself from a release (`daemon.update-latest`) is outdated when
/// `latest` is known and newer than its version (semver precedence; build metadata
/// ignored). An unknown version, or one that does not parse, is never outdated.
pub fn release_outdated(latest: Option<&semver::Version>, daemon: &str) -> bool {
    match (latest, semver::Version::parse(daemon)) {
        (Some(l), Ok(d)) => l.cmp_precedence(&d).is_gt(),
        _ => false,
    }
}

/// A release-capable Host answered "current" while this Desktop offered `current.0`, the
/// Host ran `current.1` and its installed xshell app was `current.2`: while all are still
/// so, the offer is withdrawn (the Desktop's value is ahead of what the release server gave
/// the Host).
pub fn release_withdrawn(
    current: Option<&(semver::Version, String, Option<String>)>,
    offered: Option<&semver::Version>,
    daemon: &str,
    desktop: Option<&str>,
) -> bool {
    current.is_some_and(|(l, v, d)| offered == Some(l) && v == daemon && d.as_deref() == desktop)
}

/// What a machine update of a Ring Host does (slice 4): its Daemon, its registered xshell
/// app, or both, from one channel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineTarget {
    /// The version the machine is on afterwards (the offer's `updateVersion`): the newer of
    /// the two parts.
    pub version: semver::Version,
    /// The channel the request names.
    pub channel: Channel,
    /// The release its Daemon is updated to; `None`: the Daemon is current.
    pub daemon: Option<semver::Version>,
    /// The version its xshell app is updated to; `None`: not part of this update.
    pub desktop: Option<semver::Version>,
}

/// The update a release-capable Ring Host is offered, per part (slice 4):
///
/// - its Daemon as [`release_target`] decides;
/// - with `machine_capable` (both sides take `daemon.update-machine`), also its xshell app
///   when its Daemon reports a validated one (`installed_desktop`) that is older than the
///   Desktop release of the channel the request names, and that release has an AppImage for
///   the machine's platform (`desktop_release(channel)` gives its version and whether it
///   has one). On stable never a dev version; nothing that is not newer (D20 per part).
///
/// While it is still asked whether a dev build has a Daemon build for the machine type,
/// nothing is offered (the request's channel depends on it).
pub fn machine_target(
    latest: &LatestReleases,
    channel_capable: bool,
    machine_capable: bool,
    daemon: &str,
    installed_desktop: Option<&str>,
    has_build: impl FnOnce(&semver::Version) -> Option<bool>,
    desktop_release: impl FnOnce(Channel) -> Option<(semver::Version, bool)>,
) -> Option<MachineTarget> {
    let mut asked = false;
    let daemon_part = release_target(latest, channel_capable, daemon, |v| {
        let answer = has_build(v);
        asked = answer.is_none();
        answer
    });
    if asked {
        return None;
    }
    let channel = match &daemon_part {
        Some((_, c)) => *c,
        None if channel_capable => latest.channel,
        None => Channel::Stable,
    };
    let desktop = installed_desktop
        .filter(|_| machine_capable)
        .and_then(|d| semver::Version::parse(d).ok())
        .and_then(|installed| {
            let (v, has_platform) = desktop_release(channel)?;
            let allowed = channel == Channel::Dev || !xshell_release::is_dev_version(&v);
            (has_platform && allowed && v.cmp_precedence(&installed).is_gt()).then_some(v)
        });
    let daemon = daemon_part.map(|(v, _)| v);
    let version = match (&daemon, &desktop) {
        (Some(a), Some(b)) if b.cmp_precedence(a).is_gt() => b.clone(),
        (Some(a), _) => a.clone(),
        (None, Some(b)) => b.clone(),
        (None, None) => return None,
    };
    Some(MachineTarget {
        version,
        channel,
        daemon,
        desktop,
    })
}

/// The update a Windows machine whose owning Desktop updates it (slice 5) is offered: the
/// installer of the followed channel ([`LatestReleases::windows`], with the stable fallback
/// on dev) when it is newer than `installed` (the machine's xshell, which is its Daemon's
/// version), and on stable never a dev build. Daemon and xshell app are one part there.
pub fn owner_target(latest: &LatestReleases, installed: &str) -> Option<MachineTarget> {
    let channel = latest.channel;
    let release = latest.windows(channel)?;
    let v = release.version.clone();
    let installed = semver::Version::parse(installed).ok()?;
    let allowed = channel == Channel::Dev || !xshell_release::is_dev_version(&v);
    (allowed && v.cmp_precedence(&installed).is_gt()).then(|| MachineTarget {
        version: v.clone(),
        channel,
        daemon: Some(v.clone()),
        desktop: Some(v),
    })
}

/// The release a Ring Host that updates itself (`daemon.update-latest`) is offered, and the
/// channel its request names, or `None`.
///
/// - A Host without `daemon.update-channel` (`channel_capable`) gets the stable release only.
/// - On dev, the followed version when the Host can install it: a release, or a dev build
///   that has a build for the Host's machine type (`has_build`; `None`: still being asked,
///   so nothing is offered yet). A dev build without one falls back to the stable release,
///   as the Host itself would (amendments 3 and 13).
/// - Nothing that is not newer than the Host (D20): a Host newer than the channel is
///   current.
pub fn release_target(
    latest: &LatestReleases,
    channel_capable: bool,
    daemon: &str,
    has_build: impl FnOnce(&semver::Version) -> Option<bool>,
) -> Option<(semver::Version, Channel)> {
    let stable = latest
        .stable
        .clone()
        .filter(|s| release_outdated(Some(s), daemon))
        .map(|s| (s, Channel::Stable));
    if !channel_capable || latest.channel == Channel::Stable {
        return stable;
    }
    let followed = latest.followed()?;
    if !xshell_release::is_dev_version(&followed) {
        return release_outdated(Some(&followed), daemon).then_some((followed, Channel::Stable));
    }
    if !release_outdated(Some(&followed), daemon) {
        return None;
    }
    match has_build(&followed)? {
        true => Some((followed, Channel::Dev)),
        false => stable,
    }
}

/// The update this Desktop offers a Host it updates with its own build (not over the
/// Relay): an Update to this Desktop's version when the Host's is older.
pub fn offered_update(
    desktop: &str,
    daemon: &str,
) -> Option<(
    crate::status::UpdateAction,
    String,
    crate::status::UpdateSource,
)> {
    use crate::status::{UpdateAction, UpdateSource};
    update_eligible(desktop, daemon).then(|| {
        (
            UpdateAction::Update,
            desktop.to_string(),
            UpdateSource::Desktop,
        )
    })
}

pub fn same_build(daemon: Option<&BuildId>, ours: &BuildId) -> bool {
    daemon.is_some_and(|d| d.same(ours))
}

/// `managed == false` (a direct Daemon this Desktop may not upgrade) never reports an
/// upgrade as pending.
///
/// Versions are ordered by semver precedence (build metadata ignored). An older Daemon is
/// upgrade pending; builds of one version are never compared. Versions that do not parse
/// have no order.
pub fn classify(desktop: &str, ours: ProtocolRange, hello: &Hello, managed: bool) -> Classified {
    match negotiate(ours, hello.protocol) {
        Ok(negotiated) => Classified::Compatible {
            negotiated,
            upgrade_pending: managed && update_eligible(desktop, &hello.version),
        },
        Err(m) => Classified::Incompatible {
            reason: match m.older() {
                Older::Theirs => IncompatibleReason::Older,
                Older::Ours => IncompatibleReason::Newer,
            },
            message: incompatible_message(ours, hello),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello(v: &str, min: u32, max: u32) -> Hello {
        Hello {
            protocol: ProtocolRange { min, max },
            version: v.into(),
            capabilities: vec![],
            build: None,
            desktop: None,
        }
    }
    const R11: ProtocolRange = ProtocolRange { min: 1, max: 1 };
    const R23: ProtocolRange = ProtocolRange { min: 2, max: 3 };

    fn pending(c: Classified) -> bool {
        match c {
            Classified::Compatible {
                upgrade_pending, ..
            } => upgrade_pending,
            c => panic!("{c:?}"),
        }
    }

    /// Only a strictly older version is an update; another build of the same version never
    /// is (D21), nor is build metadata.
    #[test]
    fn update_eligibility_is_version_only() {
        for (version, eligible) in [
            ("1.4.0", true),
            ("1.5.0-beta.1", true),
            ("1.5.0", false),
            ("1.5.0+meta", false),
            ("1.6.0", false),
            ("dev", false),
        ] {
            assert_eq!(update_eligible("1.5.0", version), eligible, "{version}");
            assert_eq!(
                pending(classify("1.5.0", R11, &hello(version, 1, 1), true)),
                eligible,
                "{version}"
            );
        }
        // A Daemon this Desktop may not upgrade is never pending.
        assert!(!pending(classify(
            "1.5.0",
            R11,
            &hello("1.0.0", 1, 1),
            false
        )));
    }

    #[test]
    fn classify_no_overlap() {
        let c = classify("1.5.0", R23, &hello("1.5.0", 1, 1), true);
        let Classified::Incompatible { reason, message } = c else {
            panic!("{c:?}")
        };
        assert_eq!(reason, IncompatibleReason::Older);
        assert!(
            message.contains("1..1") && message.contains("2..3"),
            "{message}"
        );
        assert!(matches!(
            classify("1.5.0", R11, &hello("2.0.0", 2, 3), true),
            Classified::Incompatible {
                reason: IncompatibleReason::Newer,
                ..
            }
        ));
    }

    fn v(s: &str) -> semver::Version {
        semver::Version::parse(s).unwrap()
    }

    #[test]
    fn release_outdated_uses_precedence() {
        assert!(release_outdated(Some(&v("1.6.0-rjw.4")), "1.6.0-rjw.3"));
        assert!(!release_outdated(Some(&v("1.6.0-rjw.3")), "1.6.0-rjw.4"));
        assert!(!release_outdated(Some(&v("1.6.0-rjw.4")), "1.6.0-rjw.4"));
        assert!(!release_outdated(
            Some(&v("1.6.0-rjw.4+zzz")),
            "1.6.0-rjw.4+aaa"
        ));
        assert!(release_outdated(Some(&v("1.6.0")), "1.6.0-rjw.4"));
        assert!(!release_outdated(None, "1.0.0"));
        assert!(!release_outdated(Some(&v("9.0.0")), "dev"));
    }

    /// Not over the Relay: an Update to this Desktop's version for an older Host, nothing
    /// for the same version (no Replace) or a newer one.
    #[test]
    fn offered_update_is_desktop_version_for_older_hosts_only() {
        use crate::status::{UpdateAction, UpdateSource};
        assert_eq!(
            offered_update("1.5.0", "1.4.0"),
            Some((UpdateAction::Update, "1.5.0".into(), UpdateSource::Desktop))
        );
        for daemon in ["1.5.0", "1.5.0+x", "1.6.0", "dev"] {
            assert_eq!(offered_update("1.5.0", daemon), None, "{daemon}");
        }
    }

    const STABLE: &str = "1.6.0-rjw.15";
    const DEV: &str = "1.6.0-rjw.15.dev.2612051045";

    fn latest(channel: Channel) -> LatestReleases {
        LatestReleases {
            channel,
            stable: Some(v(STABLE)),
            dev: Some(v(DEV)),
            ..Default::default()
        }
    }

    fn win(version: &str) -> xshell_release::LatestDesktop {
        xshell_release::LatestDesktop {
            version: v(version),
            url: "https://get.example/setup.exe".into(),
            signature: "sig".into(),
        }
    }

    /// Slice 5: a Windows owner machine is offered its channel's installer when newer;
    /// on dev the stable one when the dev manifest lists none (amendment 13), and the newer
    /// of both; stable never offers a dev build.
    #[test]
    fn owner_target_table() {
        let mut l = latest(Channel::Stable);
        assert_eq!(owner_target(&l, "1.6.0-rjw.14"), None, "no installer known");
        l.windows_stable = Some(win(STABLE));
        let t = owner_target(&l, "1.6.0-rjw.14").unwrap();
        assert_eq!(
            (t.version.to_string(), t.channel),
            (STABLE.to_string(), Channel::Stable)
        );
        assert_eq!(t.daemon, Some(v(STABLE)));
        assert_eq!(t.desktop, Some(v(STABLE)), "the app is part of it");
        assert_eq!(owner_target(&l, STABLE), None, "current");
        assert_eq!(owner_target(&l, "9.0.0"), None, "newer than the channel");
        assert_eq!(owner_target(&l, "garbage"), None);
        // Dev without a Windows entry: the stable installer, the request names dev.
        l.channel = Channel::Dev;
        let t = owner_target(&l, "1.6.0-rjw.14").unwrap();
        assert_eq!(
            (t.version.to_string(), t.channel),
            (STABLE.to_string(), Channel::Dev)
        );
        l.windows_dev = Some(win(DEV));
        assert_eq!(owner_target(&l, "1.6.0-rjw.14").unwrap().version, v(DEV));
        // A stable release newer than the dev build wins on dev too.
        l.windows_stable = Some(win("1.6.0-rjw.16"));
        assert_eq!(owner_target(&l, DEV).unwrap().version, v("1.6.0-rjw.16"));
        // Stable never offers a dev build, even if its manifest named one.
        l.channel = Channel::Stable;
        l.windows_stable = Some(win(DEV));
        assert_eq!(owner_target(&l, "1.6.0-rjw.14"), None);
    }

    /// The offer table: channel, capability, the Host's version and whether the dev build
    /// has a build for the Host's machine type.
    #[test]
    fn release_target_table() {
        let s = Some((v(STABLE), Channel::Stable));
        let d = Some((v(DEV), Channel::Dev));
        for (what, ch, capable, daemon, has, want) in [
            (
                "stable, older",
                Channel::Stable,
                true,
                "1.6.0-rjw.14",
                Some(true),
                s.clone(),
            ),
            (
                "stable, current",
                Channel::Stable,
                true,
                STABLE,
                Some(true),
                None,
            ),
            // D20: a Host on dev is current for a stable Desktop.
            (
                "stable, Host on dev",
                Channel::Stable,
                true,
                DEV,
                Some(true),
                None,
            ),
            (
                "dev, older",
                Channel::Dev,
                true,
                "1.6.0-rjw.14",
                Some(true),
                d.clone(),
            ),
            (
                "dev, on stable",
                Channel::Dev,
                true,
                STABLE,
                Some(true),
                d.clone(),
            ),
            ("dev, current", Channel::Dev, true, DEV, Some(true), None),
            // Without the capability: stable only, and no channel is sent.
            (
                "dev, old Host",
                Channel::Dev,
                false,
                "1.6.0-rjw.14",
                Some(true),
                s.clone(),
            ),
            (
                "dev, old Host on stable",
                Channel::Dev,
                false,
                STABLE,
                Some(true),
                None,
            ),
            // No dev build for the machine type: the stable release, or nothing.
            (
                "dev, no build, older",
                Channel::Dev,
                true,
                "1.6.0-rjw.14",
                Some(false),
                s.clone(),
            ),
            (
                "dev, no build, on stable",
                Channel::Dev,
                true,
                STABLE,
                Some(false),
                None,
            ),
            // Still asking: nothing yet.
            (
                "dev, unknown",
                Channel::Dev,
                true,
                "1.6.0-rjw.14",
                None,
                None,
            ),
        ] {
            assert_eq!(
                release_target(&latest(ch), capable, daemon, |_| has),
                want,
                "{what}"
            );
        }
        // A release newer than the dev build is offered on dev, without asking for builds.
        let mut l = latest(Channel::Dev);
        l.stable = Some(v("1.6.0-rjw.16"));
        assert_eq!(
            release_target(&l, true, DEV, |_| panic!("not asked")),
            Some((v("1.6.0-rjw.16"), Channel::Stable))
        );
        // Nothing known: nothing offered.
        assert_eq!(
            release_target(&LatestReleases::default(), true, "1.0.0", |_| Some(true)),
            None
        );
    }

    #[test]
    fn release_withdrawn_only_for_the_same_offer_and_host_version() {
        let l = v("1.6.0-rjw.5");
        let current = (l.clone(), "1.6.0-rjw.4".to_string(), None);
        assert!(release_withdrawn(
            Some(&current),
            Some(&l),
            "1.6.0-rjw.4",
            None
        ));
        assert!(!release_withdrawn(
            Some(&current),
            Some(&v("1.6.0-rjw.6")),
            "1.6.0-rjw.4",
            None
        ));
        assert!(!release_withdrawn(
            Some(&current),
            Some(&l),
            "1.6.0-rjw.3",
            None
        ));
        assert!(!release_withdrawn(
            Some(&current),
            None,
            "1.6.0-rjw.4",
            None
        ));
        assert!(!release_withdrawn(None, Some(&l), "1.6.0-rjw.4", None));
        // Another installed xshell app: offered again.
        assert!(!release_withdrawn(
            Some(&current),
            Some(&l),
            "1.6.0-rjw.4",
            Some("1.6.0-rjw.3")
        ));
        let with_app = (
            l.clone(),
            "1.6.0-rjw.4".to_string(),
            Some("1.6.0-rjw.3".into()),
        );
        assert!(release_withdrawn(
            Some(&with_app),
            Some(&l),
            "1.6.0-rjw.4",
            Some("1.6.0-rjw.3")
        ));
    }

    /// The machine update table (slice 4): Desktop only, Daemon only, both, an xshell app
    /// newer than the channel, no AppImage for the platform, a Daemon without the
    /// capability, no registered app, stable never offering a dev app, still asking.
    #[test]
    fn machine_target_table() {
        const OLD: &str = "1.6.0-rjw.14";
        let mt = |daemon: Option<&str>, desktop: Option<&str>, version: &str, ch| {
            Some(MachineTarget {
                version: v(version),
                channel: ch,
                daemon: daemon.map(v),
                desktop: desktop.map(v),
            })
        };
        let stable = latest(Channel::Stable);
        let dev = latest(Channel::Dev);
        type Row<'a> = (
            &'a str,
            &'a LatestReleases,
            bool,
            &'a str,
            Option<&'a str>,
            Option<(&'a str, bool)>,
            Option<MachineTarget>,
        );
        let rows: Vec<Row> = vec![
            (
                "both",
                &stable,
                true,
                OLD,
                Some(OLD),
                Some((STABLE, true)),
                mt(Some(STABLE), Some(STABLE), STABLE, Channel::Stable),
            ),
            (
                "Daemon only: app current",
                &stable,
                true,
                OLD,
                Some(STABLE),
                Some((STABLE, true)),
                mt(Some(STABLE), None, STABLE, Channel::Stable),
            ),
            (
                "Desktop only: Daemon current",
                &stable,
                true,
                STABLE,
                Some(OLD),
                Some((STABLE, true)),
                mt(None, Some(STABLE), STABLE, Channel::Stable),
            ),
            (
                "app newer than the channel (D20)",
                &stable,
                true,
                STABLE,
                Some(DEV),
                Some((STABLE, true)),
                None,
            ),
            (
                "no AppImage for the platform",
                &stable,
                true,
                OLD,
                Some(OLD),
                Some((STABLE, false)),
                mt(Some(STABLE), None, STABLE, Channel::Stable),
            ),
            (
                "Daemon without the capability",
                &stable,
                false,
                STABLE,
                Some(OLD),
                Some((STABLE, true)),
                None,
            ),
            (
                "no registered app",
                &stable,
                true,
                STABLE,
                None,
                Some((STABLE, true)),
                None,
            ),
            (
                "stable never a dev app",
                &stable,
                true,
                STABLE,
                Some(OLD),
                Some((DEV, true)),
                None,
            ),
            (
                "dev: both",
                &dev,
                true,
                OLD,
                Some(OLD),
                Some((DEV, true)),
                mt(Some(DEV), Some(DEV), DEV, Channel::Dev),
            ),
            (
                "dev: Desktop only",
                &dev,
                true,
                DEV,
                Some(STABLE),
                Some((DEV, true)),
                mt(None, Some(DEV), DEV, Channel::Dev),
            ),
        ];
        for (what, l, capable, daemon, desktop, release, want) in rows {
            let got = machine_target(
                l,
                true,
                capable,
                daemon,
                desktop,
                |_| Some(true),
                |_| release.map(|(r, has)| (v(r), has)),
            );
            assert_eq!(got, want, "{what}");
        }
        // The request's channel picks the Desktop release: a Daemon falling back to stable
        // (no dev build for its type) gets the stable app too.
        let got = machine_target(
            &dev,
            true,
            true,
            OLD,
            Some(OLD),
            |_| Some(false),
            |c| Some((v(if c == Channel::Dev { DEV } else { STABLE }), true)),
        );
        assert_eq!(got, mt(Some(STABLE), Some(STABLE), STABLE, Channel::Stable));
        // Still asking whether the dev build has a Daemon build: nothing yet.
        let got = machine_target(
            &dev,
            true,
            true,
            OLD,
            Some(OLD),
            |_| None,
            |_| Some((v(DEV), true)),
        );
        assert_eq!(got, None);
        // Nothing known about the Desktop release: the Daemon only.
        let got = machine_target(
            &stable,
            true,
            true,
            OLD,
            Some(OLD),
            |_| Some(true),
            |_| None,
        );
        assert_eq!(got, mt(Some(STABLE), None, STABLE, Channel::Stable));
    }
}
