//! This machine's xshell app as the Desktop registers it with its own Daemon (slice 4,
//! Lesani/xshell#136): the AppImage it runs from, its version, and the file's identity at
//! start. The Daemon replaces that file in a machine update and then tells this Desktop to
//! restart; the Desktop restarts only when the file really changed since it started (after a
//! rollback the original file is back, so a failed update never restarts it).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The AppImage this Desktop runs from, as it registers it (`daemon.desktop-register`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopInstall {
    /// `APPIMAGE`: absolute, a regular file.
    pub path: PathBuf,
    /// The version this process runs.
    pub version: String,
    /// `(dev, ino)` of `path` when this process started.
    pub file: FileId,
}

/// A file's identity: `(dev, ino)`.
pub type FileId = (u64, u64);

/// `(dev, ino)` of `path` itself (a symlink is not followed: it is no AppImage of ours).
/// `None` when it is missing, not a regular file, or on a system without inodes.
pub fn file_id(path: &Path) -> Option<FileId> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(path).ok()?;
        m.file_type().is_file().then(|| (m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

impl DesktopInstall {
    /// The AppImage this process runs from, or `None`. Only when the AppImage runtime started
    /// this very executable: `APPIMAGE` and `APPDIR` absolute and `current_exe` inside
    /// `APPDIR`. A child that merely inherited `APPIMAGE` (a Terminal of a Daemon the app
    /// started) is not the app.
    pub fn detect(
        env: &dyn Fn(&str) -> Option<OsString>,
        exe: Option<&Path>,
        version: &str,
    ) -> Option<Self> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let path = PathBuf::from(env("APPIMAGE").filter(|v| !v.is_empty())?);
        let appdir = PathBuf::from(env("APPDIR").filter(|v| !v.is_empty())?);
        if !path.is_absolute() || !appdir.is_absolute() || !exe?.starts_with(&appdir) {
            return None;
        }
        let file = file_id(&path)?;
        Some(Self {
            path,
            version: version.to_string(),
            file,
        })
    }

    /// Whether the file at `path` is another one than at start (a machine update replaced
    /// it). A missing file is no change: there is nothing to restart into.
    pub fn file_changed(&self) -> bool {
        file_id(&self.path).is_some_and(|now| now != self.file)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn detected_only_for_the_executable_the_runtime_started() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("xshell.AppImage");
        std::fs::write(&app, b"x").unwrap();
        let appdir = d.path().join("mount");
        let exe = appdir.join("usr/bin/xshell");
        let a = app.to_str().unwrap();
        let m = appdir.to_str().unwrap();
        let vars = [("APPIMAGE", a), ("APPDIR", m)];
        let got = DesktopInstall::detect(&env(&vars), Some(&exe), "1.7.0").unwrap();
        assert_eq!(got.path, app);
        assert_eq!(got.version, "1.7.0");
        assert!(!got.file_changed());
        // A child that inherited the variables (not inside APPDIR).
        assert_eq!(
            DesktopInstall::detect(&env(&vars), Some(Path::new("/usr/bin/bash")), "1"),
            None
        );
        // Relative, missing, unset.
        let rel = [("APPIMAGE", "xshell.AppImage"), ("APPDIR", m)];
        assert_eq!(DesktopInstall::detect(&env(&rel), Some(&exe), "1"), None);
        let gone = [("APPIMAGE", "/nonexistent/x.AppImage"), ("APPDIR", m)];
        assert_eq!(DesktopInstall::detect(&env(&gone), Some(&exe), "1"), None);
        assert_eq!(
            DesktopInstall::detect(&env(&[("APPIMAGE", a)]), Some(&exe), "1"),
            None
        );
        // A symlink is not an AppImage of ours.
        let link = d.path().join("link.AppImage");
        std::os::unix::fs::symlink(&app, &link).unwrap();
        let l = link.to_str().unwrap();
        let linked = [("APPIMAGE", l), ("APPDIR", m)];
        assert_eq!(DesktopInstall::detect(&env(&linked), Some(&exe), "1"), None);
    }

    /// A replaced file is a change; the same file back (a rollback renames the original
    /// inode back) is none; a missing file is none.
    #[test]
    fn file_change_is_by_inode() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("xshell.AppImage");
        std::fs::write(&app, b"old").unwrap();
        let install = DesktopInstall {
            path: app.clone(),
            version: "1.0.0".into(),
            file: file_id(&app).unwrap(),
        };
        // Rewritten in place: the same inode.
        std::fs::write(&app, b"old2").unwrap();
        assert!(!install.file_changed());
        let prev = d.path().join("xshell.AppImage.prev");
        std::fs::hard_link(&app, &prev).unwrap();
        let next = d.path().join(".xshell.AppImage.next");
        std::fs::write(&next, b"new").unwrap();
        std::fs::rename(&next, &app).unwrap();
        assert!(install.file_changed());
        // Rolled back: the original inode again.
        std::fs::rename(&prev, &app).unwrap();
        assert!(!install.file_changed());
        std::fs::remove_file(&app).unwrap();
        assert!(!install.file_changed());
    }
}
