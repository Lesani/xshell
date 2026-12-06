//! The atomic replacement of the AppImage (slice 3, amendments 5 and 6), and the lock that
//! serializes it across processes.
//!
//! Layout, beside the AppImage `<dir>/xshell.AppImage`:
//! - `xshell.AppImage.prev`: the AppImage that ran before the last update (slice 4 rolls back
//!   to it). Replaced atomically: hard link (or copy) under a unique name, then renamed.
//! - `xshell.AppImage.version`: the installed-version marker (amendment 12), two lines: the
//!   version of the AppImage it describes and that AppImage's SHA-256 (lower-case hex), e.g.
//!   `1.6.0-rjw.91\n<64 hex digits>\n`. It counts only while the hash matches the file at the
//!   path. Written atomically at every install before the AppImage is renamed into place (and
//!   by `install.sh`, in the same format).
//! - `.xshell.AppImage.new-<pid>`, `.prev-<pid>`, `.prev-old-<pid>`, `.version-<pid>`,
//!   `.version-old-<pid>`: temporary, removed on success and on failure.
//!
//! `~/.xshell/desktop.lock` (`flock`, exclusive) is held for the whole update by one process:
//! other windows, and slice 4's Daemon updating this machine, see it as busy.

use semver::Version;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

/// The lock file under the home directory.
pub const LOCK_REL: &str = ".xshell/desktop.lock";

/// The AppImage magic: `AI` and type 2, at offset 8 of the ELF header.
const APPIMAGE_MAGIC: &[u8] = b"AI\x02";

/// Whether `bytes` is a type 2 AppImage.
pub fn is_appimage(bytes: &[u8]) -> bool {
    bytes.len() > 11 && bytes.starts_with(b"\x7fELF") && &bytes[8..11] == APPIMAGE_MAGIC
}

/// `<appimage>.<suffix>` beside the AppImage.
fn beside(appimage: &Path, suffix: &str) -> PathBuf {
    let mut name = appimage.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    appimage.with_file_name(name)
}

/// `<dir>/.<name><suffix>` beside the AppImage (hidden temporary files).
fn hidden_beside(appimage: &Path, suffix: &str) -> PathBuf {
    let mut name = std::ffi::OsString::from(".");
    name.push(appimage.file_name().unwrap_or_default());
    name.push(suffix);
    appimage.with_file_name(name)
}

/// The previous AppImage: `<appimage>.prev`.
pub fn prev_path(appimage: &Path) -> PathBuf {
    beside(appimage, ".prev")
}

/// The installed-version marker: `<appimage>.version`.
pub fn marker_path(appimage: &Path) -> PathBuf {
    beside(appimage, ".version")
}

/// A file's identity (device and inode): the AppImage this process started from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileId {
    dev: u64,
    ino: u64,
}

/// The identity of the file at `path` (following links); `None` where unknown.
#[cfg(unix)]
pub fn file_id(path: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt as _;
    let m = fs::metadata(path).ok()?;
    Some(FileId {
        dev: m.dev(),
        ino: m.ino(),
    })
}

#[cfg(not(unix))]
pub fn file_id(_path: &Path) -> Option<FileId> {
    None
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// SHA-256 of `bytes`, lower-case hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    hex(&sha2::Sha256::digest(bytes))
}

/// SHA-256 of the file at `path`, lower-case hex.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    use sha2::Digest as _;
    use std::io::Read as _;
    let mut f = fs::File::open(path)?;
    let mut h = sha2::Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(hex(&h.finalize()));
        }
        h.update(&buf[..n]);
    }
}

/// The marker's contents for `version` of an AppImage whose SHA-256 is `sha256` (one format
/// with the Daemon's machine update, slice 4 amendment 11).
pub fn marker_text(version: &Version, sha256: &str) -> String {
    xshell_hostlink::desktop_install::marker_text(version, sha256)
}

/// The marker: (version, sha256), when it is well formed.
fn read_marker(appimage: &Path) -> Option<(Version, String)> {
    let text = fs::read_to_string(marker_path(appimage)).ok()?;
    xshell_hostlink::desktop_install::parse_marker(&text)
}

/// The version of the AppImage installed now, established from evidence bound to its bytes
/// (amendment 12): the marker when its hash matches the file at the path; else `running` when
/// that file is still the one this process started from (`started_from`); else unknown
/// (`None`: refuse to install).
pub fn installed_version(
    appimage: &Path,
    running: &Version,
    started_from: Option<FileId>,
) -> Option<Version> {
    if let Some((version, sha)) = read_marker(appimage) {
        if sha256_file(appimage).is_ok_and(|now| now == sha) {
            return Some(version);
        }
    }
    let now = file_id(appimage)?;
    (started_from == Some(now)).then(|| running.clone())
}

/// Why the replacement failed. In every case the AppImage is unchanged.
#[derive(Debug)]
pub enum InstallError {
    /// The verified download is not an AppImage.
    NotAppImage,
    /// The directory is not writable.
    Unwritable(io::Error),
    /// Anything else.
    Io(io::Error),
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InstallError::NotAppImage => f.write_str("the download is not an AppImage"),
            InstallError::Unwritable(e) | InstallError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl From<io::Error> for InstallError {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::PermissionDenied {
            InstallError::Unwritable(e)
        } else {
            InstallError::Io(e)
        }
    }
}

/// The file operations of [`replace`], a seam for fault injection in tests.
pub(crate) trait Ops {
    fn write_new(&self, path: &Path, bytes: &[u8], like: &fs::Metadata) -> io::Result<()>;
    /// Write the new marker (a temporary file).
    fn write_marker(&self, path: &Path, text: &str) -> io::Result<()>;
    fn backup(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
}

pub(crate) struct RealOps;

impl Ops for RealOps {
    fn write_new(&self, path: &Path, bytes: &[u8], like: &fs::Metadata) -> io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        f.write_all(bytes)?;
        f.set_permissions(like.permissions())?;
        f.sync_all()
    }

    fn write_marker(&self, path: &Path, text: &str) -> io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()
    }

    fn backup(&self, from: &Path, to: &Path) -> io::Result<()> {
        match fs::hard_link(from, to) {
            Ok(()) => Ok(()),
            // A file system without hard links: a copy (with fsync) does.
            Err(_) => {
                fs::copy(from, to)?;
                fs::File::open(to)?.sync_all()
            }
        }
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }
}

/// Replace `appimage` with `bytes` (already verified, `version`): write the new file and its
/// marker beside it, back the current one up to `.prev`, put the marker in place, then rename
/// the new file over the AppImage. A failure at any step leaves the AppImage, `.prev` and the
/// marker as they were and no temporary file behind.
pub fn replace(appimage: &Path, bytes: &[u8], version: &Version) -> Result<(), InstallError> {
    replace_with(&RealOps, appimage, bytes, version)
}

/// Keep `path` under `keep` (a hard link) when it exists, so it can be put back.
fn keep_old(path: &Path, keep: &Path) -> io::Result<bool> {
    let _ = fs::remove_file(keep);
    match fs::hard_link(path, keep) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Put back what [`keep_old`] kept (`existed`), or remove `path` when there was nothing.
fn restore_old(path: &Path, keep: &Path, existed: bool) {
    if existed {
        let _ = fs::rename(keep, path);
    } else {
        let _ = fs::remove_file(path);
    }
}

pub(crate) fn replace_with(
    ops: &dyn Ops,
    appimage: &Path,
    bytes: &[u8],
    version: &Version,
) -> Result<(), InstallError> {
    if !is_appimage(bytes) {
        return Err(InstallError::NotAppImage);
    }
    let meta = fs::metadata(appimage)?;
    let pid = std::process::id();
    let new = hidden_beside(appimage, &format!(".new-{pid}"));
    let prev_tmp = hidden_beside(appimage, &format!(".prev-{pid}"));
    let prev_old = hidden_beside(appimage, &format!(".prev-old-{pid}"));
    let marker_tmp = hidden_beside(appimage, &format!(".version-{pid}"));
    let marker_old = hidden_beside(appimage, &format!(".version-old-{pid}"));
    let (prev, marker) = (prev_path(appimage), marker_path(appimage));
    let temps = [&new, &prev_tmp, &prev_old, &marker_tmp, &marker_old];
    // Left over by a process with this pid that crashed: never ours to keep.
    for t in temps {
        let _ = fs::remove_file(t);
    }
    let cleanup = || {
        for t in temps {
            let _ = fs::remove_file(t);
        }
    };
    let fail = |e: io::Error| {
        cleanup();
        InstallError::from(e)
    };
    ops.write_new(&new, bytes, &meta).map_err(fail)?;
    ops.write_marker(&marker_tmp, &marker_text(version, &sha256_hex(bytes)))
        .map_err(fail)?;
    ops.backup(appimage, &prev_tmp).map_err(fail)?;
    let had_prev = keep_old(&prev, &prev_old).map_err(fail)?;
    let had_marker = keep_old(&marker, &marker_old).map_err(fail)?;
    if let Err(e) = ops.rename(&prev_tmp, &prev) {
        restore_old(&prev, &prev_old, had_prev);
        return Err(fail(e));
    }
    // The marker first: a crash before the next rename leaves a marker whose hash does not
    // match the AppImage, which is ignored, never a wrong one.
    if let Err(e) = ops.rename(&marker_tmp, &marker) {
        restore_old(&prev, &prev_old, had_prev);
        return Err(fail(e));
    }
    if let Err(e) = ops.rename(&new, appimage) {
        restore_old(&marker, &marker_old, had_marker);
        restore_old(&prev, &prev_old, had_prev);
        return Err(fail(e));
    }
    cleanup();
    sync_dir(appimage.parent());
    Ok(())
}

#[cfg(unix)]
fn sync_dir(dir: Option<&Path>) {
    if let Some(d) = dir {
        let _ = fs::File::open(d).and_then(|f| f.sync_all());
    }
}

#[cfg(not(unix))]
fn sync_dir(_dir: Option<&Path>) {}

/// `~/.xshell/desktop.lock`, held exclusively while this process updates the Desktop.
/// Released when dropped (or when the process ends).
pub struct UpdateLock {
    #[allow(dead_code)] // held for its lock
    file: fs::File,
}

/// Why the lock was not taken.
#[derive(Debug)]
pub enum LockError {
    /// Another process holds it.
    Busy,
    Io(io::Error),
}

impl UpdateLock {
    /// Take the lock without waiting.
    pub fn try_acquire(path: &Path) -> Result<UpdateLock, LockError> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(LockError::Io)?;
        }
        let mut o = fs::OpenOptions::new();
        o.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let file = o.open(path).map_err(LockError::Io)?;
        lock_exclusive(&file)?;
        Ok(UpdateLock { file })
    }
}

#[cfg(unix)]
fn lock_exclusive(f: &fs::File) -> Result<(), LockError> {
    use std::os::unix::io::AsRawFd as _;
    // SAFETY: a valid open descriptor for the duration of the call.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Err(LockError::Busy)
    } else {
        Err(LockError::Io(e))
    }
}

/// Windows (slice 5): `LockFileEx` through std, exclusive and without waiting; released
/// with the handle (also when the process ends, as when the installer starts).
#[cfg(not(unix))]
fn lock_exclusive(f: &fs::File) -> Result<(), LockError> {
    match f.try_lock() {
        Ok(()) => Ok(()),
        Err(fs::TryLockError::WouldBlock) => Err(LockError::Busy),
        Err(fs::TryLockError::Error(e)) => Err(LockError::Io(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn appimage(tag: &str) -> Vec<u8> {
        let mut b = b"\x7fELF\x02\x01\x01\0AI\x02\0\0\0\0\0".to_vec();
        b.extend_from_slice(tag.as_bytes());
        b
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn setup() -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("xshell.AppImage");
        fs::write(&p, appimage("v1")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&p, fs::Permissions::from_mode(0o751)).unwrap();
        }
        (d, p)
    }

    fn ver(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    const ALL: [&str; 3] = [
        "xshell.AppImage",
        "xshell.AppImage.prev",
        "xshell.AppImage.version",
    ];

    #[test]
    fn magic_is_checked() {
        assert!(is_appimage(&appimage("x")));
        assert!(!is_appimage(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0"));
        assert!(!is_appimage(b"MZ\0\0\0\0\0\0AI\x02\0\0"));
        assert!(!is_appimage(b""));
        let (d, p) = setup();
        assert!(matches!(
            replace(&p, b"#!/bin/sh\necho hi\n", &ver("2.0.0")),
            Err(InstallError::NotAppImage)
        ));
        assert_eq!(fs::read(&p).unwrap(), appimage("v1"));
        assert_eq!(files(d.path()), ["xshell.AppImage"]);
    }

    #[test]
    fn success_leaves_prev_marker_and_mode_twice_in_a_row() {
        let (d, p) = setup();
        replace(&p, &appimage("v2"), &ver("2.0.0")).unwrap();
        assert_eq!(fs::read(&p).unwrap(), appimage("v2"));
        assert_eq!(fs::read(prev_path(&p)).unwrap(), appimage("v1"));
        replace(&p, &appimage("v3"), &ver("3.0.0")).unwrap();
        assert_eq!(fs::read(&p).unwrap(), appimage("v3"));
        assert_eq!(fs::read(prev_path(&p)).unwrap(), appimage("v2"));
        assert_eq!(
            fs::read_to_string(marker_path(&p)).unwrap(),
            format!("3.0.0\n{}\n", sha256_hex(&appimage("v3")))
        );
        assert_eq!(
            installed_version(&p, &ver("1.0.0"), None),
            Some(ver("3.0.0"))
        );
        assert_eq!(files(d.path()), ALL);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode, 0o751);
        }
    }

    /// Fails the `n`th call of one operation (1-based), after doing part of the work.
    struct Failing {
        op: &'static str,
        n: usize,
        calls: Cell<usize>,
    }

    fn failing(op: &'static str, n: usize) -> Failing {
        Failing {
            op,
            n,
            calls: Cell::new(0),
        }
    }

    impl Failing {
        fn hit(&self, op: &str) -> bool {
            if op != self.op {
                return false;
            }
            self.calls.set(self.calls.get() + 1);
            self.calls.get() == self.n
        }
    }

    fn boom() -> io::Error {
        io::Error::other("injected")
    }

    impl Ops for Failing {
        fn write_new(&self, path: &Path, bytes: &[u8], like: &fs::Metadata) -> io::Result<()> {
            if self.hit("write") {
                // A partial file, as a full disk leaves it.
                fs::write(path, &bytes[..bytes.len() / 2])?;
                return Err(boom());
            }
            RealOps.write_new(path, bytes, like)
        }
        fn write_marker(&self, path: &Path, text: &str) -> io::Result<()> {
            if self.hit("marker") {
                fs::write(path, &text[..3])?;
                return Err(boom());
            }
            RealOps.write_marker(path, text)
        }
        fn backup(&self, from: &Path, to: &Path) -> io::Result<()> {
            if self.hit("backup") {
                fs::write(to, b"partial")?;
                return Err(boom());
            }
            RealOps.backup(from, to)
        }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            if self.hit("rename") {
                return Err(boom());
            }
            RealOps.rename(from, to)
        }
    }

    #[test]
    fn a_failed_write_leaves_the_original_and_no_stray_file() {
        let (d, p) = setup();
        assert!(replace_with(&failing("write", 1), &p, &appimage("v2"), &ver("2.0.0")).is_err());
        assert_eq!(fs::read(&p).unwrap(), appimage("v1"));
        assert_eq!(files(d.path()), ["xshell.AppImage"]);
    }

    /// Amendment 12: a marker that cannot be written fails the install before anything is
    /// replaced.
    #[test]
    fn a_failed_marker_write_replaces_nothing() {
        let (d, p) = setup();
        let ops = failing("marker", 2);
        replace_with(&ops, &p, &appimage("v2"), &ver("2.0.0")).unwrap();
        let marker = fs::read(marker_path(&p)).unwrap();
        assert!(replace_with(&ops, &p, &appimage("v3"), &ver("3.0.0")).is_err());
        assert_eq!(fs::read(&p).unwrap(), appimage("v2"));
        assert_eq!(fs::read(prev_path(&p)).unwrap(), appimage("v1"));
        assert_eq!(fs::read(marker_path(&p)).unwrap(), marker);
        assert_eq!(files(d.path()), ALL);
    }

    /// Amendment 6: the second update's backup fails: the AppImage is still the first
    /// update, `.prev` still the original, nothing else left.
    #[test]
    fn a_failure_during_the_second_backup_keeps_both_files() {
        let (d, p) = setup();
        let ops = failing("backup", 2);
        replace_with(&ops, &p, &appimage("v2"), &ver("2.0.0")).unwrap();
        assert!(replace_with(&ops, &p, &appimage("v3"), &ver("3.0.0")).is_err());
        assert_eq!(fs::read(&p).unwrap(), appimage("v2"));
        assert_eq!(fs::read(prev_path(&p)).unwrap(), appimage("v1"));
        assert_eq!(files(d.path()), ALL);
    }

    /// Amendment 14: after an earlier successful update, the final rename of the next one
    /// fails: the AppImage, `.prev` and the marker are exactly as before.
    #[test]
    fn a_failed_final_rename_restores_prev_and_marker() {
        let (d, p) = setup();
        // Renames per update: .prev, marker, AppImage; the 6th is the second final rename.
        let ops = failing("rename", 6);
        replace_with(&ops, &p, &appimage("v2"), &ver("2.0.0")).unwrap();
        let marker = fs::read(marker_path(&p)).unwrap();
        assert!(replace_with(&ops, &p, &appimage("v3"), &ver("3.0.0")).is_err());
        assert_eq!(fs::read(&p).unwrap(), appimage("v2"));
        assert_eq!(fs::read(prev_path(&p)).unwrap(), appimage("v1"));
        assert_eq!(fs::read(marker_path(&p)).unwrap(), marker);
        assert_eq!(files(d.path()), ALL);
        // On a first update there was no `.prev` or marker: none is left.
        let (d, p) = setup();
        assert!(replace_with(&failing("rename", 3), &p, &appimage("v2"), &ver("2.0.0")).is_err());
        assert_eq!(fs::read(&p).unwrap(), appimage("v1"));
        assert_eq!(files(d.path()), ["xshell.AppImage"]);
    }

    /// Amendment 12: the marker counts only while its hash matches the file; without one,
    /// the running version counts only while the file is the one this process started from.
    // The Linux AppImage replacement (Unix-only file ids and permissions).
    #[cfg(unix)]
    #[test]
    fn installed_version_needs_evidence_bound_to_the_bytes() {
        let (_d, p) = setup();
        let running = ver("1.6.0-rjw.90");
        let started = file_id(&p);
        // No marker: the file this process started from is the running version.
        assert_eq!(
            installed_version(&p, &running, started),
            Some(running.clone())
        );
        // Replaced by someone else, without a marker: unknown.
        let other = p.with_file_name("other");
        fs::write(&other, appimage("v9")).unwrap();
        fs::rename(&other, &p).unwrap();
        if started.is_some() {
            assert_eq!(installed_version(&p, &running, started), None);
        }
        // A matching marker counts; a stale one (another file's hash) does not.
        let v91 = ver("1.6.0-rjw.91");
        fs::write(
            marker_path(&p),
            marker_text(&v91, &sha256_hex(&appimage("v9"))),
        )
        .unwrap();
        assert_eq!(installed_version(&p, &running, started), Some(v91.clone()));
        fs::write(marker_path(&p), marker_text(&v91, &sha256_hex(b"other"))).unwrap();
        assert_eq!(
            installed_version(&p, &running, file_id(&p)),
            Some(running.clone())
        );
        assert_eq!(
            installed_version(&p, &running, started.filter(|_| false)),
            None
        );
        fs::write(marker_path(&p), "garbage").unwrap();
        assert_eq!(installed_version(&p, &running, file_id(&p)), Some(running));
        assert_eq!(sha256_file(&p).unwrap(), sha256_hex(&appimage("v9")));
    }

    #[cfg(unix)]
    #[test]
    fn lock_is_exclusive_across_open_files() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join(".xshell/desktop.lock");
        let a = UpdateLock::try_acquire(&path).unwrap();
        // flock locks belong to the open file description: a second open conflicts, as
        // another process's does.
        assert!(matches!(
            UpdateLock::try_acquire(&path),
            Err(LockError::Busy)
        ));
        drop(a);
        UpdateLock::try_acquire(&path).unwrap();
    }
}
