//! What the Desktop may install and whether it can install it itself: pure rules, no I/O
//! beyond the probe of the running AppImage.

use semver::Version;
use serde::Serialize;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use xshell_release::Channel;

/// Why an announced version is not offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Not strictly newer than the running (or installed) version: nothing is downgraded and
    /// nothing is installed again (D20).
    NotNewer,
    /// A dev build announced to a Desktop that follows stable (slice 2 amendment 10).
    DevOnStable,
}

/// Whether `announced` may be offered to a Desktop running `current` on `channel`: strictly
/// newer by semver precedence, and never a dev build on stable. A Desktop that left dev for
/// stable therefore waits for the next release after its dev build.
pub fn accept(current: &Version, channel: Channel, announced: &Version) -> Result<(), Refusal> {
    if channel == Channel::Stable && xshell_release::is_dev_version(announced) {
        return Err(Refusal::DevOnStable);
    }
    if !announced.cmp_precedence(current).is_gt() {
        return Err(Refusal::NotNewer);
    }
    Ok(())
}

/// Why this Desktop cannot replace itself (Settings → About then says how to update).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Reason {
    /// Not running from an AppImage we can replace (a cargo build, a package, a symlink).
    #[serde(rename = "not-appimage")]
    NotAppImage,
    /// The AppImage's directory is not writable.
    #[serde(rename = "unwritable")]
    Unwritable,
    /// macOS does not update itself yet.
    #[serde(rename = "platform")]
    Platform,
    /// Windows (slice 5): this copy is not the registered installation (a zip install, a
    /// copied or development `xshell.exe`): only the installed one updates itself.
    #[serde(rename = "not-installed")]
    NotInstalled,
}

/// What [`can_self_update`] looks at.
pub struct Probe<'a> {
    /// Linux: the AppImage replaces itself.
    pub linux: bool,
    /// Windows (slice 5): the registered installation runs its installer.
    pub windows: Option<WindowsProbe<'a>>,
    /// The bundler marked this binary as the one inside an AppImage
    /// (`tauri::utils::platform::bundle_type()`). Without it the plugin's install would
    /// overwrite any binary named by `APPIMAGE`.
    pub appimage_bundle: bool,
    /// `APPIMAGE` as the AppImage runtime set it (`app.env().appimage`).
    pub appimage: Option<&'a OsStr>,
}

/// What the Windows check looks at (slice 5).
pub struct WindowsProbe<'a> {
    /// The bundler marked this binary as the NSIS-installed one (`bundle_type()`).
    pub nsis_bundle: bool,
    /// The running executable.
    pub exe: Option<&'a Path>,
    /// What the installer registered for this user (`None`: nothing, or unreadable).
    pub installation: Option<&'a xshell_core::installation::Installation>,
}

/// The executable this Desktop updates, or why it cannot. Linux: an AppImage bundle,
/// `APPIMAGE` an absolute path to a regular ELF file (not a symlink), and its directory
/// writable. Windows (amendment 9): the NSIS-installed binary whose folder is the
/// registered `InstallLocation`, not the bundle-type marker alone.
pub fn can_self_update(p: &Probe<'_>) -> Result<PathBuf, Reason> {
    if let Some(w) = &p.windows {
        let exe = w.exe.ok_or(Reason::NotInstalled)?;
        let registered = w
            .installation
            .is_some_and(|i| xshell_core::installation::is_registered_exe(exe, i));
        return if w.nsis_bundle && registered {
            Ok(exe.to_path_buf())
        } else {
            Err(Reason::NotInstalled)
        };
    }
    if !p.linux {
        return Err(Reason::Platform);
    }
    if !p.appimage_bundle {
        return Err(Reason::NotAppImage);
    }
    let path = Path::new(p.appimage.ok_or(Reason::NotAppImage)?);
    if !path.is_absolute() {
        return Err(Reason::NotAppImage);
    }
    let meta = std::fs::symlink_metadata(path).map_err(|_| Reason::NotAppImage)?;
    if !meta.file_type().is_file() || !is_elf(path) {
        return Err(Reason::NotAppImage);
    }
    let dir = path.parent().ok_or(Reason::NotAppImage)?;
    if !dir_writable(dir) {
        return Err(Reason::Unwritable);
    }
    Ok(path.to_path_buf())
}

fn is_elf(path: &Path) -> bool {
    use std::io::Read as _;
    let mut magic = [0u8; 4];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && magic == *b"\x7fELF"
}

#[cfg(unix)]
pub(crate) fn dir_writable(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c` is a valid NUL-terminated path for the duration of the call.
    unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

#[cfg(not(unix))]
pub(crate) fn dir_writable(_dir: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    #[test]
    fn newer_accepted_equal_or_older_refused() {
        let cur = v("1.6.0-rjw.90");
        assert_eq!(accept(&cur, Channel::Stable, &v("1.6.0-rjw.91")), Ok(()));
        assert_eq!(accept(&cur, Channel::Dev, &v("1.6.0-rjw.91")), Ok(()));
        for older in [
            "1.6.0-rjw.90",
            "1.6.0-rjw.89",
            "1.5.9",
            "1.6.0-rjw.90+other",
        ] {
            for ch in Channel::ALL {
                assert_eq!(
                    accept(&cur, ch, &v(older)),
                    Err(Refusal::NotNewer),
                    "{older} on {ch}"
                );
            }
        }
    }

    #[test]
    fn dev_only_on_dev() {
        let cur = v("1.6.0-rjw.90");
        let dev = v("1.6.0-rjw.91.dev.2612051200");
        assert_eq!(
            accept(&cur, Channel::Stable, &dev),
            Err(Refusal::DevOnStable)
        );
        assert_eq!(accept(&cur, Channel::Dev, &dev), Ok(()));
        // An older dev build is still refused on dev.
        assert_eq!(
            accept(&cur, Channel::Dev, &v("1.6.0-rjw.89.dev.2612051200")),
            Err(Refusal::NotNewer)
        );
    }

    /// A Desktop on a dev build that switched back to stable is offered nothing until the
    /// release after its dev build.
    #[test]
    fn dev_to_stable_waits_for_the_next_release() {
        let cur = v("1.6.0-rjw.91.dev.2612051200");
        assert_eq!(
            accept(&cur, Channel::Stable, &v("1.6.0-rjw.91")),
            Err(Refusal::NotNewer)
        );
        assert_eq!(accept(&cur, Channel::Stable, &v("1.6.0-rjw.92")), Ok(()));
    }

    fn elf(dir: &Path, name: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, b"\x7fELF\x02\x01\x01\0AI\x02rest").unwrap();
        p
    }

    // The Linux AppImage replacement (Unix-only file ids and permissions).
    #[cfg(unix)]
    #[test]
    fn self_update_needs_linux_an_appimage_and_a_writable_dir() {
        let d = tempfile::tempdir().unwrap();
        let app = elf(d.path(), "xshell.AppImage");
        let probe = |linux, bundle, env: Option<&OsStr>| {
            can_self_update(&Probe {
                linux,
                windows: None,
                appimage_bundle: bundle,
                appimage: env,
            })
        };
        assert_eq!(probe(true, true, Some(app.as_os_str())), Ok(app.clone()));
        assert_eq!(
            probe(false, true, Some(app.as_os_str())),
            Err(Reason::Platform)
        );
        assert_eq!(
            probe(true, false, Some(app.as_os_str())),
            Err(Reason::NotAppImage)
        );
        assert_eq!(probe(true, true, None), Err(Reason::NotAppImage));
        assert_eq!(
            probe(true, true, Some(OsStr::new("xshell.AppImage"))),
            Err(Reason::NotAppImage),
            "relative"
        );
        let missing = d.path().join("gone.AppImage");
        assert_eq!(
            probe(true, true, Some(missing.as_os_str())),
            Err(Reason::NotAppImage)
        );
        let text = d.path().join("script.AppImage");
        std::fs::write(&text, b"#!/bin/sh\n").unwrap();
        assert_eq!(
            probe(true, true, Some(text.as_os_str())),
            Err(Reason::NotAppImage),
            "not ELF"
        );
        assert_eq!(
            probe(true, true, Some(d.path().as_os_str())),
            Err(Reason::NotAppImage),
            "a directory"
        );
        #[cfg(unix)]
        {
            let link = d.path().join("link.AppImage");
            std::os::unix::fs::symlink(&app, &link).unwrap();
            assert_eq!(
                probe(true, true, Some(link.as_os_str())),
                Err(Reason::NotAppImage),
                "a symlink"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn read_only_dir_is_unwritable() {
        use std::os::unix::fs::PermissionsExt as _;
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return; // root writes anywhere
        }
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let app = elf(&bin, "xshell.AppImage");
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o555)).unwrap();
        let r = can_self_update(&Probe {
            linux: true,
            windows: None,
            appimage_bundle: true,
            appimage: Some(app.as_os_str()),
        });
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(r, Err(Reason::Unwritable));
    }

    #[test]
    fn reasons_serialize_as_the_contract_says() {
        let s = serde_json::to_value([
            Reason::NotAppImage,
            Reason::Unwritable,
            Reason::Platform,
            Reason::NotInstalled,
        ])
        .unwrap();
        assert_eq!(
            s,
            serde_json::json!(["not-appimage", "unwritable", "platform", "not-installed"])
        );
    }

    /// Slice 5, amendment 9: on Windows only the NSIS binary in the registered folder updates
    /// itself; a copy of it elsewhere (or a zip install) gets `not-installed`.
    #[test]
    fn windows_needs_the_registered_installation() {
        use xshell_core::installation::Installation;
        let d = tempfile::tempdir().unwrap();
        let installed = d.path().join("xshell");
        let exe = installed.join("xshell.exe");
        let copy = d.path().join("Downloads").join("xshell.exe");
        let reg = Installation {
            location: Some(installed.to_string_lossy().into_owned()),
            version: Some("1.7.0".into()),
        };
        let probe = |nsis, exe: Option<&Path>, inst: Option<&Installation>| {
            can_self_update(&Probe {
                linux: false,
                windows: Some(WindowsProbe {
                    nsis_bundle: nsis,
                    exe,
                    installation: inst,
                }),
                appimage_bundle: false,
                appimage: None,
            })
        };
        assert_eq!(probe(true, Some(&exe), Some(&reg)), Ok(exe.clone()));
        assert_eq!(
            probe(true, Some(&copy), Some(&reg)),
            Err(Reason::NotInstalled),
            "a copy"
        );
        assert_eq!(
            probe(false, Some(&exe), Some(&reg)),
            Err(Reason::NotInstalled),
            "no NSIS marker"
        );
        assert_eq!(
            probe(true, Some(&exe), None),
            Err(Reason::NotInstalled),
            "nothing registered"
        );
        assert_eq!(probe(true, None, Some(&reg)), Err(Reason::NotInstalled));
    }
}
