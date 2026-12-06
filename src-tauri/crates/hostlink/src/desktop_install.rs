//! The Desktop AppImage a machine update replaces (Lesani/xshell#136, slice 4). File system
//! only: the Daemon decides when, this module does it.
//!
//! Files under `~/.xshell/server/` (0700; each written atomically, `O_NOFOLLOW`, mode 0600):
//! - `desktop.json`: the registered Desktop ([`Registration`]): its AppImage path and file
//!   identity at registration, its version, its channel, the channel to adopt, the build
//!   prepared for it.
//! - `machine-update`: the open machine update ([`MachineUpdate`]), from before the swap
//!   until it is finished or restored. While it exists the Desktop's own updater refuses to
//!   install ([`machine_update_open`]).
//!
//! Beside the AppImage `<dir>/<name>` (all handled relative to one pinned handle of `<dir>`):
//! `<name>.next` (the prepared build), `<name>.prev` (the original file, a hard link: same
//! inode) and slice 3's installed-version marker `<name>.version`. Changes to these take
//! slice 3's lock `~/.xshell/desktop.lock`.

use std::io;
use std::path::{Path, PathBuf};

/// The open machine update, in `~/.xshell/server`.
pub const RECORD: &str = "machine-update";
/// The registered Desktop, in `~/.xshell/server`.
pub const REGISTRATION: &str = "desktop.json";
/// Slice 3's lock, under the home directory.
pub const LOCK_REL: &str = ".xshell/desktop.lock";
/// The prepared build beside the AppImage.
pub const NEXT_SUFFIX: &str = ".next";
/// The original AppImage while a machine update is open.
pub const PREV_SUFFIX: &str = ".prev";
/// Slice 3's installed-version marker beside the AppImage.
pub const MARKER_SUFFIX: &str = ".version";

/// A file's identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId {
    pub dev: u64,
    pub ino: u64,
}

/// Why a Desktop operation did not happen. In every case nothing was changed.
#[derive(Debug)]
pub enum DesktopError {
    /// The Desktop holds `~/.xshell/desktop.lock` (it updates itself).
    Busy,
    /// No valid Desktop is registered (or its file changed since).
    NotRegistered,
    /// The file or its folder is not acceptable: the reason.
    Invalid(String),
    /// The version is not newer than the installed Desktop, or was not prepared.
    NotNewer,
    /// The build failed a check: the reason.
    BadBuild(String),
    /// Too large, or no space.
    NoRoom(String),
    /// A machine update is open already.
    Open,
    Io(io::Error),
}

impl std::fmt::Display for DesktopError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use xshell_protocol::msg as m;
        match self {
            DesktopError::Busy => f.write_str(m::UPDATE_DESKTOP_BUSY),
            DesktopError::NotRegistered => f.write_str(m::UPDATE_DESKTOP_NONE),
            DesktopError::Invalid(e) => write!(f, "{}: {e}", m::UPDATE_DESKTOP_NONE),
            DesktopError::NotNewer => f.write_str(m::UPDATE_DESKTOP_NOT_NEWER),
            DesktopError::BadBuild(e) => write!(f, "{}: {e}", m::UPDATE_DESKTOP_BAD_BUILD),
            DesktopError::NoRoom(e) => write!(f, "{}: {e}", m::UPDATE_DESKTOP_NO_ROOM),
            DesktopError::Open => f.write_str(m::UPDATE_ON_TRIAL),
            DesktopError::Io(e) => write!(f, "cannot update the xshell app: {e}"),
        }
    }
}

impl std::error::Error for DesktopError {}

impl From<io::Error> for DesktopError {
    fn from(e: io::Error) -> Self {
        DesktopError::Io(e)
    }
}

/// The registered Desktop (`desktop.json`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    pub path: PathBuf,
    /// The file at registration (or as installed by the last finished machine update).
    pub id: FileId,
    /// The newer of the version it claimed and slice 3's marker.
    pub version: semver::Version,
    pub channel: String,
    /// Answered to registrations until one reports it.
    pub adopt_channel: Option<String>,
    /// The file a restart was already asked for (once per installed file).
    pub restart_sent: Option<FileId>,
    /// The build prepared beside the AppImage (`.next`): its version and identity.
    pub prepared: Option<(semver::Version, FileId)>,
    /// The file the last finished machine update installed at `path`.
    pub finished: Option<FileId>,
}

/// What a registration answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterOutcome {
    /// The installed version now recorded.
    pub version: semver::Version,
    pub adopt_channel: Option<String>,
    /// The registering Desktop runs an older file than the one installed: restart.
    pub restart: bool,
}

/// The durable phases of a machine update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The record is written; nothing is swapped. Recovery: drop it.
    Written,
    /// `.prev` holds the original, the AppImage is the new build. Recovery: restore when a
    /// Daemon trial was meant to follow (`target`), else finish.
    Swapped,
    /// The Daemon trial is written. Recovery: wait while it is open; then finish when it
    /// was accepted, restore when it was rolled back.
    Trial,
    /// The trial was accepted. Recovery: finish.
    Accepted,
}

/// The open machine update (`machine-update`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineUpdate {
    pub path: PathBuf,
    /// The original AppImage (kept as `.prev`).
    pub original: FileId,
    /// The new AppImage (the prepared `.next`).
    pub installed: FileId,
    pub from: semver::Version,
    pub to: semver::Version,
    /// The channel the Desktop adopts once finished.
    pub channel: Option<String>,
    /// The Daemon install directory on trial with it; `None` for a Desktop-only update.
    pub target: Option<String>,
    pub phase: Phase,
    /// ms since the epoch.
    pub at_ms: u64,
}

/// A finished machine update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finished {
    pub version: semver::Version,
    pub channel: Option<String>,
    /// The installed file (a restart is asked for once for it).
    pub installed: FileId,
}

/// What [`reconcile`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reconciled {
    /// No machine update was open.
    Nothing,
    /// Still waiting for its Daemon trial.
    Waiting,
    /// The original Desktop was put back.
    Restored,
    /// The update was finished.
    Finished(Finished),
}

/// `~/.xshell/desktop.lock`, held exclusively. Released when dropped.
pub struct DesktopLock {
    #[allow(dead_code)]
    file: std::fs::File,
}

/// The identity of `path` (following no symlink).
pub fn file_id(path: &Path) -> io::Result<FileId> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(path)?;
        Ok(FileId {
            dev: m.dev(),
            ino: m.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(io::Error::new(io::ErrorKind::Unsupported, "Linux only"))
    }
}

/// Whether `bytes` start like a type 2 AppImage (ELF with `AI\x02` at offset 8).
pub fn is_appimage_header(bytes: &[u8]) -> bool {
    bytes.len() > 11 && bytes.starts_with(b"\x7fELF") && &bytes[8..11] == b"AI\x02"
}

/// The ELF `e_machine` a Desktop AppImage for `arch` (`std::env::consts::ARCH`) carries;
/// `None` for an architecture no Desktop build exists for.
pub fn elf_machine_for(arch: &str) -> Option<u16> {
    match arch {
        "x86_64" => Some(62),
        "aarch64" => Some(183),
        _ => None,
    }
}

/// Whether the ELF header `bytes` (at least 20 bytes) is a 64-bit little-endian executable
/// for `arch` (amendment 18): read from the header, never by running it.
pub fn elf_machine_matches(bytes: &[u8], arch: &str) -> bool {
    let Some(want) = elf_machine_for(arch) else {
        return false;
    };
    bytes.len() >= 20
        && bytes.starts_with(b"\x7fELF")
        && bytes[4] == 2
        && bytes[5] == 1
        && u16::from_le_bytes([bytes[18], bytes[19]]) == want
}

/// The installed-version marker's contents (slice 3 amendment 12, shared with the
/// Desktop's own updater): the version line, then the AppImage's SHA-256 (lower-case hex).
pub fn marker_text(version: &semver::Version, sha256: &str) -> String {
    format!("{version}\n{sha256}\n")
}

/// Parse a marker: `(version, sha256)` when it is well formed. It counts only while the hash
/// matches the AppImage beside it.
pub fn parse_marker(text: &str) -> Option<(semver::Version, String)> {
    let mut lines = text.lines().map(str::trim);
    let version = semver::Version::parse(lines.next()?).ok()?;
    let sha = lines.next()?.to_ascii_lowercase();
    (sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then_some((version, sha))
}

/// SHA-256 of everything `r` yields, lower-case hex.
pub fn sha256_reader(mut r: impl io::Read) -> io::Result<String> {
    use sha2::Digest as _;
    let mut h = sha2::Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => h.update(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Whether a machine update is open (its record exists, or cannot be read). Slice 3's
/// installer checks this under the lock and refuses ("busy") while it is.
pub fn machine_update_open(home: &Path) -> bool {
    match std::fs::symlink_metadata(root(home).join(RECORD)) {
        Ok(_) => true,
        Err(e) => e.kind() != io::ErrorKind::NotFound,
    }
}

fn root(home: &Path) -> PathBuf {
    xshell_core::server::server_root(home)
}

#[cfg(unix)]
pub use imp::{
    apply, discard, finish, installed, mark_restart_sent, mark_trial, prepare, prepared, reconcile,
    reconcile_pre_trial, record, register, registration, restore, try_lock, validate,
};

#[cfg(unix)]
#[doc(hidden)]
pub use imp::{set_test_uid, FAIL_FINISH};

#[cfg(not(unix))]
pub use other::{
    apply, discard, finish, installed, mark_restart_sent, mark_trial, prepare, prepared, reconcile,
    reconcile_pre_trial, record, register, registration, restore, try_lock, validate,
};

/// Off Unix there is no AppImage: nothing is registered, every change is refused.
#[cfg(not(unix))]
mod other {
    use super::*;
    fn no() -> DesktopError {
        DesktopError::Io(io::Error::new(io::ErrorKind::Unsupported, "Linux only"))
    }
    pub fn try_lock(_home: &Path) -> Result<DesktopLock, DesktopError> {
        Err(no())
    }
    pub fn validate(_path: &Path) -> Result<FileId, DesktopError> {
        Err(no())
    }
    pub fn registration(_home: &Path) -> Option<Registration> {
        None
    }
    pub fn register(
        _home: &Path,
        _path: &Path,
        _claimed: &semver::Version,
        _channel: &str,
    ) -> Result<RegisterOutcome, DesktopError> {
        Err(no())
    }
    pub fn installed(_home: &Path) -> Option<semver::Version> {
        None
    }
    pub fn prepare(
        _home: &Path,
        _version: &semver::Version,
        _staged: &Path,
    ) -> Result<(), DesktopError> {
        Err(no())
    }
    pub fn prepared(_home: &Path) -> Option<semver::Version> {
        None
    }
    pub fn discard(_home: &Path) {}
    pub fn record(_home: &Path) -> io::Result<Option<MachineUpdate>> {
        Ok(None)
    }
    pub fn apply(
        _home: &Path,
        _to: &semver::Version,
        _channel: Option<&str>,
        _target: Option<&str>,
    ) -> Result<MachineUpdate, DesktopError> {
        Err(no())
    }
    pub fn mark_trial(_home: &Path) -> io::Result<()> {
        Ok(())
    }
    pub fn restore(_home: &Path) -> io::Result<bool> {
        Ok(false)
    }
    pub fn finish(_home: &Path) -> io::Result<Option<Finished>> {
        Ok(None)
    }
    pub fn reconcile(_home: &Path, _own_target: &str) -> Reconciled {
        Reconciled::Nothing
    }
    pub fn reconcile_pre_trial(_home: &Path) -> Reconciled {
        Reconciled::Nothing
    }
    pub fn mark_restart_sent(_home: &Path, _id: FileId) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(unix)]
mod imp {
    use super::*;
    use serde_json::{json, Value};
    use std::cell::Cell;
    use std::ffi::{CStr, CString};
    use std::fs;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::time::{Duration, Instant};

    thread_local! {
        static TEST_UID: Cell<Option<u32>> = const { Cell::new(None) };
    }

    /// Test seam: the uid this thread treats as its own (files of the real uid then count
    /// as foreign).
    pub fn set_test_uid(uid: Option<u32>) {
        TEST_UID.with(|c| c.set(uid));
    }

    fn my_uid() -> u32 {
        TEST_UID
            .with(|c| c.get())
            .unwrap_or_else(|| unsafe { libc::getuid() })
    }

    fn invalid(e: impl Into<String>) -> DesktopError {
        DesktopError::Invalid(e.into())
    }

    // ---- the pinned folder of the AppImage ----

    /// The AppImage's folder, opened once (`O_DIRECTORY`, the last component not a symlink),
    /// owned by this user and not group- or world-writable. Every file operation on the
    /// AppImage, `.next`, `.prev` and the marker is relative to it.
    pub(super) struct Dir {
        fd: OwnedFd,
        name: CString,
    }

    fn cstr(s: &[u8]) -> io::Result<CString> {
        CString::new(s).map_err(|_| io::Error::other("a NUL in a path"))
    }

    fn last_err<T>(r: libc::c_int, v: T) -> io::Result<T> {
        if r == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(v)
        }
    }

    fn is_not_found(e: &io::Error) -> bool {
        e.kind() == io::ErrorKind::NotFound
    }

    impl Dir {
        pub(super) fn open(appimage: &Path) -> Result<Dir, DesktopError> {
            if !appimage.is_absolute() {
                return Err(invalid("the path is not absolute"));
            }
            let parent = appimage
                .parent()
                .ok_or_else(|| invalid("the path has no folder"))?;
            let name = appimage
                .file_name()
                .ok_or_else(|| invalid("the path has no file name"))?;
            let p = cstr(parent.as_os_str().as_bytes())?;
            let fd = unsafe {
                libc::open(
                    p.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(invalid(format!(
                    "cannot open the folder {}: {}",
                    parent.display(),
                    io::Error::last_os_error()
                )));
            }
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            last_err(unsafe { libc::fstat(fd.as_raw_fd(), &mut st) }, ())?;
            if st.st_uid != my_uid() {
                return Err(invalid(format!("{} is not this user's", parent.display())));
            }
            if st.st_mode & 0o022 != 0 {
                return Err(invalid(format!(
                    "{} is writable by others",
                    parent.display()
                )));
            }
            Ok(Dir {
                fd,
                name: cstr(name.as_bytes())?,
            })
        }

        fn sib(&self, suffix: &str) -> CString {
            let mut v = self.name.as_bytes().to_vec();
            v.extend_from_slice(suffix.as_bytes());
            CString::new(v).expect("no NUL")
        }

        fn hidden(&self, suffix: &str) -> CString {
            let mut v = b".".to_vec();
            v.extend_from_slice(self.name.as_bytes());
            v.extend_from_slice(suffix.as_bytes());
            CString::new(v).expect("no NUL")
        }

        pub(super) fn app(&self) -> CString {
            self.name.clone()
        }
        pub(super) fn next(&self) -> CString {
            self.sib(NEXT_SUFFIX)
        }
        pub(super) fn prev(&self) -> CString {
            self.sib(PREV_SUFFIX)
        }
        fn marker(&self) -> CString {
            self.sib(MARKER_SUFFIX)
        }

        /// `fstatat` without following a symlink: `None` when missing.
        pub(super) fn stat(&self, name: &CStr) -> io::Result<Option<libc::stat>> {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let r = unsafe {
                libc::fstatat(
                    self.fd.as_raw_fd(),
                    name.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            match last_err(r, ()) {
                Ok(()) => Ok(Some(st)),
                Err(e) if is_not_found(&e) => Ok(None),
                Err(e) => Err(e),
            }
        }

        pub(super) fn id(&self, name: &CStr) -> io::Result<Option<FileId>> {
            Ok(self.stat(name)?.map(|st| FileId {
                // `dev_t` is u64 on Linux and i32 on macOS.
                #[allow(clippy::unnecessary_cast)]
                dev: st.st_dev as u64,
                ino: st.st_ino,
            }))
        }

        fn open_read(&self, name: &CStr) -> io::Result<fs::File> {
            let fd = unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            last_err(fd, ())?;
            Ok(unsafe { fs::File::from_raw_fd(fd) })
        }

        fn create_new(&self, name: &CStr, mode: u32) -> io::Result<fs::File> {
            let fd = unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    mode as libc::c_uint,
                )
            };
            last_err(fd, ())?;
            Ok(unsafe { fs::File::from_raw_fd(fd) })
        }

        pub(super) fn rename(&self, from: &CStr, to: &CStr) -> io::Result<()> {
            let r = unsafe {
                libc::renameat(
                    self.fd.as_raw_fd(),
                    from.as_ptr(),
                    self.fd.as_raw_fd(),
                    to.as_ptr(),
                )
            };
            last_err(r, ())
        }

        fn link(&self, from: &CStr, to: &CStr) -> io::Result<()> {
            let r = unsafe {
                libc::linkat(
                    self.fd.as_raw_fd(),
                    from.as_ptr(),
                    self.fd.as_raw_fd(),
                    to.as_ptr(),
                    0,
                )
            };
            last_err(r, ())
        }

        /// Remove `name`; a missing file is fine.
        pub(super) fn unlink(&self, name: &CStr) -> io::Result<()> {
            let r = unsafe { libc::unlinkat(self.fd.as_raw_fd(), name.as_ptr(), 0) };
            match last_err(r, ()) {
                Err(e) if !is_not_found(&e) => Err(e),
                _ => Ok(()),
            }
        }

        fn sync(&self) -> io::Result<()> {
            last_err(unsafe { libc::fsync(self.fd.as_raw_fd()) }, ())
        }

        /// The AppImage itself: a regular file of this user with the AppImage magic.
        fn check_app(&self) -> Result<FileId, DesktopError> {
            let st = self
                .stat(&self.app())?
                .ok_or_else(|| invalid("the AppImage is missing"))?;
            if st.st_mode & libc::S_IFMT != libc::S_IFREG {
                return Err(invalid("the AppImage is not a regular file"));
            }
            if st.st_uid != my_uid() {
                return Err(invalid("the AppImage is not this user's"));
            }
            let mut head = [0u8; 12];
            let mut f = self.open_read(&self.app())?;
            f.read_exact(&mut head)
                .map_err(|_| invalid("the file is not an AppImage"))?;
            if !is_appimage_header(&head) {
                return Err(invalid("the file is not an AppImage"));
            }
            Ok(FileId {
                // `dev_t` is u64 on Linux and i32 on macOS.
                #[allow(clippy::unnecessary_cast)]
                dev: st.st_dev as u64,
                ino: st.st_ino,
            })
        }

        /// The marker as written: `(version, sha256)`, whatever file it describes.
        fn marker_raw(&self) -> Option<(semver::Version, String)> {
            let mut s = String::new();
            self.open_read(&self.marker())
                .ok()?
                .take(512)
                .read_to_string(&mut s)
                .ok()?;
            parse_marker(&s)
        }

        /// Slice 3's installed-version marker (amendment 11): its version only while its
        /// hash matches the AppImage at the path now.
        fn marker_version(&self) -> Option<semver::Version> {
            let (v, sha) = self.marker_raw()?;
            (self.sha256_of(&self.app()).ok()? == sha).then_some(v)
        }

        /// SHA-256 of `name`, remembered per file identity, size and change time (a hello
        /// asks for it; an AppImage is about 85 MiB).
        fn sha256_of(&self, name: &CStr) -> io::Result<String> {
            type Key = (u64, u64, i64, i64, i64);
            static CACHE: std::sync::Mutex<Vec<(Key, String)>> = std::sync::Mutex::new(Vec::new());
            let f = self.open_read(name)?;
            let st = f.metadata()?;
            let key: Key = (
                st.dev(),
                st.ino(),
                st.size() as i64,
                st.ctime(),
                st.ctime_nsec(),
            );
            if let Some((_, h)) = CACHE.lock().unwrap().iter().find(|(k, _)| *k == key) {
                return Ok(h.clone());
            }
            let h = sha256_reader(f)?;
            let mut c = CACHE.lock().unwrap();
            c.retain(|(k, _)| k.0 != key.0 || k.1 != key.1);
            if c.len() >= 16 {
                c.remove(0);
            }
            c.push((key, h.clone()));
            Ok(h)
        }

        /// The marker of the AppImage before a machine update, kept while it is open.
        fn marker_backup(&self) -> CString {
            self.hidden(&format!("{MARKER_SUFFIX}-machine"))
        }

        /// Write `text` as the marker atomically (a temporary file, then a rename), as slice
        /// 3 does.
        fn write_marker_text(&self, text: &str) -> io::Result<()> {
            let tmp = self.hidden(&format!(".version-{}", std::process::id()));
            let _ = self.unlink(&tmp);
            let r = (|| {
                let mut f = self.create_new(&tmp, 0o644)?;
                f.write_all(text.as_bytes())?;
                f.sync_all()?;
                self.rename(&tmp, &self.marker())
            })();
            if r.is_err() {
                let _ = self.unlink(&tmp);
            }
            r
        }

        /// Keep the current marker aside (a hard link) before a machine update replaces it.
        fn backup_marker(&self) -> io::Result<()> {
            self.unlink(&self.marker_backup())?;
            match self.link(&self.marker(), &self.marker_backup()) {
                Err(e) if is_not_found(&e) => Ok(()),
                r => r,
            }
        }

        /// Put the kept marker back; without one, remove the marker a machine update to
        /// `to` wrote (none was there before).
        fn restore_marker(&self, to: &semver::Version) -> io::Result<()> {
            if self.stat(&self.marker_backup())?.is_some() {
                return self.rename(&self.marker_backup(), &self.marker());
            }
            if self.marker_raw().is_some_and(|(v, _)| v == *to) {
                self.unlink(&self.marker())?;
            }
            Ok(())
        }

        /// Copy `src` to `.next` (through a temporary name), with the AppImage's mode.
        // `mode_t` is u32 on Linux and u16 on macOS.
        #[allow(clippy::useless_conversion)]
        fn write_next(&self, src: &Path, mode: libc::mode_t) -> io::Result<FileId> {
            let tmp = self.hidden(&format!(".next-{}", std::process::id()));
            let _ = self.unlink(&tmp);
            let r = (|| {
                let mut from = fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(src)?;
                let mut to = self.create_new(&tmp, 0o600)?;
                io::copy(&mut from, &mut to)?;
                use std::os::unix::fs::PermissionsExt;
                to.set_permissions(fs::Permissions::from_mode(u32::from(mode) & 0o755))?;
                to.sync_all()?;
                drop(to);
                self.rename(&tmp, &self.next())?;
                self.sync()?;
                self.id(&self.next())?
                    .ok_or_else(|| io::Error::other(".next vanished"))
            })();
            if r.is_err() {
                let _ = self.unlink(&tmp);
            }
            r
        }
    }

    // ---- private records in ~/.xshell/server ----

    fn ensure_root(home: &Path) -> io::Result<PathBuf> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut dir = home.to_path_buf();
        for part in [".xshell", "server"] {
            dir.push(part);
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
            let m = fs::symlink_metadata(&dir)?;
            if !m.file_type().is_dir() || m.uid() != unsafe { libc::getuid() } {
                return Err(io::Error::other(format!(
                    "{} is not this user's folder",
                    dir.display()
                )));
            }
            if part == "server" && m.mode() & 0o077 != 0 {
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
            }
        }
        Ok(dir)
    }

    fn write_json(home: &Path, name: &str, v: &Value) -> io::Result<()> {
        let dir = ensure_root(home)?;
        crate::trial::durable_write(&dir.join(name), v.to_string().as_bytes())
    }

    /// A private record: `Ok(None)` when missing; an error for a symlink, a file of another
    /// user or one others may write.
    fn read_json(home: &Path, name: &str) -> io::Result<Option<Value>> {
        let path = root(home).join(name);
        let f = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(f) => f,
            Err(e) if is_not_found(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        let m = f.metadata()?;
        if !m.file_type().is_file() || m.uid() != unsafe { libc::getuid() } || m.mode() & 0o022 != 0
        {
            return Err(io::Error::other(format!(
                "{} is not private",
                path.display()
            )));
        }
        let mut s = String::new();
        f.take(64 * 1024).read_to_string(&mut s)?;
        serde_json::from_str(&s)
            .map(Some)
            .map_err(|e| io::Error::other(format!("{}: {e}", path.display())))
    }

    fn remove_record(home: &Path) -> io::Result<()> {
        let r = root(home);
        match fs::remove_file(r.join(RECORD)) {
            Ok(()) => crate::trial::sync_dir(&r),
            Err(e) if is_not_found(&e) => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn id_json(id: FileId) -> Value {
        json!({"dev": id.dev, "ino": id.ino})
    }

    fn id_of(v: &Value) -> Option<FileId> {
        Some(FileId {
            dev: v["dev"].as_u64()?,
            ino: v["ino"].as_u64()?,
        })
    }

    fn ver(v: &Value) -> Option<semver::Version> {
        semver::Version::parse(v.as_str()?).ok()
    }

    fn str_opt(v: &Value) -> Option<String> {
        v.as_str().map(str::to_string)
    }

    impl Registration {
        fn to_json(&self) -> Value {
            json!({
                "path": self.path.to_str(),
                "id": id_json(self.id),
                "version": self.version.to_string(),
                "channel": self.channel,
                "adoptChannel": self.adopt_channel,
                "restartSent": self.restart_sent.map(id_json),
                "prepared": self.prepared.as_ref().map(|(v, id)| json!({"version": v.to_string(), "id": id_json(*id)})),
                "finished": self.finished.map(id_json),
            })
        }

        fn from_json(v: &Value) -> Option<Registration> {
            let path = PathBuf::from(v["path"].as_str()?);
            if !path.is_absolute() {
                return None;
            }
            Some(Registration {
                path,
                id: id_of(&v["id"])?,
                version: ver(&v["version"])?,
                channel: v["channel"].as_str()?.to_string(),
                adopt_channel: str_opt(&v["adoptChannel"]),
                restart_sent: id_of(&v["restartSent"]),
                prepared: (|| {
                    Some((
                        ver(&v["prepared"]["version"])?,
                        id_of(&v["prepared"]["id"])?,
                    ))
                })(),
                finished: id_of(&v["finished"]),
            })
        }
    }

    impl Phase {
        fn as_str(self) -> &'static str {
            match self {
                Phase::Written => "written",
                Phase::Swapped => "swapped",
                Phase::Trial => "trial",
                Phase::Accepted => "accepted",
            }
        }
        fn parse(s: &str) -> Option<Phase> {
            Some(match s {
                "written" => Phase::Written,
                "swapped" => Phase::Swapped,
                "trial" => Phase::Trial,
                "accepted" => Phase::Accepted,
                _ => return None,
            })
        }
    }

    impl MachineUpdate {
        fn to_json(&self) -> Value {
            json!({
                "path": self.path.to_str(),
                "original": id_json(self.original),
                "installed": id_json(self.installed),
                "from": self.from.to_string(),
                "to": self.to.to_string(),
                "channel": self.channel,
                "target": self.target,
                "phase": self.phase.as_str(),
                "atMs": self.at_ms,
            })
        }

        fn from_json(v: &Value) -> Option<MachineUpdate> {
            let path = PathBuf::from(v["path"].as_str()?);
            if !path.is_absolute() {
                return None;
            }
            let target = str_opt(&v["target"]);
            if target
                .as_deref()
                .is_some_and(|t| !xshell_core::server::valid_dir_name(t))
            {
                return None;
            }
            Some(MachineUpdate {
                path,
                original: id_of(&v["original"])?,
                installed: id_of(&v["installed"])?,
                from: ver(&v["from"])?,
                to: ver(&v["to"])?,
                channel: str_opt(&v["channel"]),
                target,
                phase: Phase::parse(v["phase"].as_str()?)?,
                at_ms: v["atMs"].as_u64()?,
            })
        }
    }

    fn save_registration(home: &Path, r: &Registration) -> io::Result<()> {
        write_json(home, REGISTRATION, &r.to_json())
    }

    fn save_record(home: &Path, r: &MachineUpdate) -> io::Result<()> {
        write_json(home, RECORD, &r.to_json())
    }

    // ---- the lock ----

    fn open_lock(home: &Path) -> io::Result<fs::File> {
        let path = home.join(LOCK_REL);
        if let Some(d) = path.parent() {
            fs::create_dir_all(d)?;
        }
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(path)
    }

    pub fn try_lock(home: &Path) -> Result<DesktopLock, DesktopError> {
        let file = open_lock(home)?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(DesktopLock { file });
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
            Err(DesktopError::Busy)
        } else {
            Err(DesktopError::Io(e))
        }
    }

    /// The lock for a restore or a finish, waited for a moment (the Desktop's updater holds
    /// it only briefly while a machine update is open: it refuses). Amendment 14: without it
    /// nothing is changed; the record stays and the recovery is tried again (the Daemon's
    /// watcher, the next start).
    fn lock_for_recovery(home: &Path) -> io::Result<DesktopLock> {
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            match try_lock(home) {
                Ok(l) => return Ok(l),
                Err(DesktopError::Busy) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(50))
                }
                Err(DesktopError::Busy) => return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "the xshell app holds its update lock; the machine update is recovered later",
                )),
                Err(DesktopError::Io(e)) => return Err(e),
                Err(e) => return Err(io::Error::other(e.to_string())),
            }
        }
    }

    // ---- registration ----

    pub fn validate(path: &Path) -> Result<FileId, DesktopError> {
        Dir::open(path)?.check_app()
    }

    pub fn registration(home: &Path) -> Option<Registration> {
        read_json(home, REGISTRATION)
            .ok()
            .flatten()
            .and_then(|v| Registration::from_json(&v))
    }

    pub fn register(
        home: &Path,
        path: &Path,
        claimed: &semver::Version,
        channel: &str,
    ) -> Result<RegisterOutcome, DesktopError> {
        let dir = Dir::open(path)?;
        let id = dir.check_app()?;
        // Amendment 10: never the claimed version alone.
        let version = match dir.marker_version() {
            Some(m) if m > *claimed => m,
            _ => claimed.clone(),
        };
        let old = registration(home);
        let same = old.as_ref().filter(|o| o.path == path);
        let restart = same.is_some_and(|o| {
            o.finished == Some(id)
                && o.id == id
                && o.restart_sent != Some(id)
                && claimed.cmp_precedence(&o.version).is_lt()
        });
        let mut adopt = old.as_ref().and_then(|o| o.adopt_channel.clone());
        if adopt.as_deref() == Some(channel) {
            adopt = None;
        }
        let version = match same {
            Some(o) if o.id == id && o.version > version => o.version.clone(),
            _ => version,
        };
        // While a machine update of this path is open, the registration keeps the file
        // from before it: a rollback puts that one back, a finish records the new one.
        let (id, version) = match record(home) {
            Ok(Some(rec)) if rec.path == path && (id == rec.installed || id == rec.original) => {
                (rec.original, rec.from.clone())
            }
            _ => (id, version),
        };
        let r = Registration {
            path: path.to_path_buf(),
            id,
            version: version.clone(),
            channel: channel.to_string(),
            adopt_channel: adopt.clone(),
            restart_sent: if restart {
                Some(id)
            } else {
                same.and_then(|o| o.restart_sent)
            },
            prepared: same.and_then(|o| o.prepared.clone()),
            finished: same.and_then(|o| o.finished),
        };
        save_registration(home, &r)?;
        Ok(RegisterOutcome {
            version,
            adopt_channel: adopt,
            restart,
        })
    }

    pub fn installed(home: &Path) -> Option<semver::Version> {
        let reg = registration(home)?;
        let dir = Dir::open(&reg.path).ok()?;
        let now = dir.check_app().ok()?;
        if let Ok(Some(r)) = record(home) {
            if r.path == reg.path {
                if now == r.installed {
                    return Some(r.to);
                }
                if now == r.original {
                    return Some(r.from);
                }
                return None;
            }
        }
        if now != reg.id {
            // Replaced by something other than a registration or a machine update.
            return None;
        }
        Some(match dir.marker_version() {
            Some(m) if m > reg.version => m,
            _ => reg.version,
        })
    }

    pub fn mark_restart_sent(home: &Path, id: FileId) -> io::Result<()> {
        if let Some(mut r) = registration(home) {
            r.restart_sent = Some(id);
            save_registration(home, &r)?;
        }
        Ok(())
    }

    // ---- prepare ----

    pub fn prepare(
        home: &Path,
        version: &semver::Version,
        staged: &Path,
    ) -> Result<(), DesktopError> {
        let _lock = try_lock(home)?;
        if machine_update_open(home) {
            return Err(DesktopError::Open);
        }
        let mut reg = registration(home).ok_or(DesktopError::NotRegistered)?;
        let current = installed(home).ok_or(DesktopError::NotRegistered)?;
        if !version.cmp_precedence(&current).is_gt() {
            return Err(DesktopError::NotNewer);
        }
        let dir = Dir::open(&reg.path)?;
        let st = dir.stat(&dir.app())?.ok_or(DesktopError::NotRegistered)?;
        let id = dir.write_next(staged, st.st_mode).map_err(|e| {
            if e.raw_os_error() == Some(libc::ENOSPC) || e.raw_os_error() == Some(libc::EDQUOT) {
                DesktopError::NoRoom(e.to_string())
            } else {
                DesktopError::Io(e)
            }
        })?;
        reg.prepared = Some((version.clone(), id));
        if let Err(e) = save_registration(home, &reg) {
            let _ = dir.unlink(&dir.next());
            return Err(e.into());
        }
        Ok(())
    }

    pub fn prepared(home: &Path) -> Option<semver::Version> {
        let reg = registration(home)?;
        let (v, id) = reg.prepared?;
        let dir = Dir::open(&reg.path).ok()?;
        (dir.id(&dir.next()).ok()?? == id).then_some(v)
    }

    pub fn discard(home: &Path) {
        let Some(mut reg) = registration(home) else {
            return;
        };
        // Never while a machine update is open: its `.next` is gone, its files are the
        // record's.
        if machine_update_open(home) {
            return;
        }
        if let Ok(dir) = Dir::open(&reg.path) {
            let _ = dir.unlink(&dir.next());
            let _ = dir.sync();
        }
        if reg.prepared.take().is_some() {
            let _ = save_registration(home, &reg);
        }
    }

    // ---- the machine update ----

    pub fn record(home: &Path) -> io::Result<Option<MachineUpdate>> {
        match read_json(home, RECORD)? {
            None => Ok(None),
            Some(v) => MachineUpdate::from_json(&v)
                .map(Some)
                .ok_or_else(|| io::Error::other("malformed machine update record")),
        }
    }

    /// Test seam: per home, stop [`apply`] after this step (`"record"`, `"prev"`, `"swap"`),
    /// as a crash would.
    #[doc(hidden)]
    pub static CRASH_AFTER: std::sync::Mutex<Vec<(PathBuf, &'static str)>> =
        std::sync::Mutex::new(Vec::new());

    fn crash_point(home: &Path, step: &'static str) -> io::Result<()> {
        let hit = CRASH_AFTER
            .lock()
            .unwrap()
            .iter()
            .any(|(h, s)| h == home && *s == step);
        if hit {
            Err(io::Error::other(format!("injected crash after {step}")))
        } else {
            Ok(())
        }
    }

    pub fn apply(
        home: &Path,
        to: &semver::Version,
        channel: Option<&str>,
        target: Option<&str>,
    ) -> Result<MachineUpdate, DesktopError> {
        let _lock = try_lock(home)?;
        if machine_update_open(home) {
            return Err(DesktopError::Open);
        }
        let reg = registration(home).ok_or(DesktopError::NotRegistered)?;
        let current = installed(home).ok_or(DesktopError::NotRegistered)?;
        let (pv, pid) = reg.prepared.clone().ok_or(DesktopError::NotNewer)?;
        if pv != *to || !to.cmp_precedence(&current).is_gt() {
            return Err(DesktopError::NotNewer);
        }
        let dir = Dir::open(&reg.path)?;
        let original = dir.check_app()?;
        if original != reg.id || dir.id(&dir.next())? != Some(pid) {
            return Err(DesktopError::NotRegistered);
        }
        let mut rec = MachineUpdate {
            path: reg.path.clone(),
            original,
            installed: pid,
            from: current,
            to: to.clone(),
            channel: channel.map(str::to_string),
            target: target.map(str::to_string),
            phase: Phase::Written,
            at_ms: crate::trial::now_ms(),
        };
        save_record(home, &rec)?;
        let swapped = (|| {
            crash_point(home, "record")?;
            // `.prev` is the original inode, put in place atomically.
            let tmp = dir.hidden(&format!(".prev-{}", std::process::id()));
            let _ = dir.unlink(&tmp);
            dir.link(&dir.app(), &tmp)?;
            if let Err(e) = dir.rename(&tmp, &dir.prev()) {
                let _ = dir.unlink(&tmp);
                return Err(e);
            }
            crash_point(home, "prev")?;
            // Amendment 11: the new marker (bound to the new bytes) before the rename; the
            // old one is kept for a rollback.
            dir.backup_marker()?;
            let sha = sha256_reader(dir.open_read(&dir.next())?)?;
            dir.write_marker_text(&marker_text(to, &sha))?;
            crash_point(home, "marker")?;
            dir.rename(&dir.next(), &dir.app())?;
            dir.sync()?;
            crash_point(home, "swap")
        })();
        if let Err(e) = swapped {
            if e.to_string().starts_with("injected crash") {
                return Err(e.into());
            }
            // Nothing is half done: put back what was there.
            let _ = restore_locked(home, &dir);
            return Err(e.into());
        }
        rec.phase = Phase::Swapped;
        save_record(home, &rec)?;
        Ok(rec)
    }

    pub fn mark_trial(home: &Path) -> io::Result<()> {
        if let Some(mut r) = record(home)? {
            r.phase = Phase::Trial;
            save_record(home, &r)?;
        }
        Ok(())
    }

    pub fn restore(home: &Path) -> io::Result<bool> {
        if !machine_update_open(home) {
            return Ok(false);
        }
        let _lock = lock_for_recovery(home)?;
        let rec = match record(home) {
            Ok(Some(r)) => r,
            Ok(None) => return Ok(false),
            Err(_) => {
                // Never trusted, never acted on: dropped.
                remove_record(home)?;
                return Ok(false);
            }
        };
        let dir = match Dir::open(&rec.path) {
            Ok(d) => d,
            Err(_) => {
                remove_record(home)?;
                return Ok(false);
            }
        };
        restore_locked(home, &dir)
    }

    fn restore_locked(home: &Path, dir: &Dir) -> io::Result<bool> {
        let Some(rec) = record(home)? else {
            return Ok(false);
        };
        let now = dir.id(&dir.app())?;
        let prev = dir.id(&dir.prev())?;
        let mut restored = false;
        if now == Some(rec.installed) {
            if prev == Some(rec.original) {
                // The old marker first: until the rename it does not match (amendment 11).
                dir.restore_marker(&rec.to)?;
                dir.rename(&dir.prev(), &dir.app())?;
                dir.sync()?;
                restored = true;
            }
            // `.prev` is not the original: nothing is touched.
        } else if now == Some(rec.original) {
            dir.restore_marker(&rec.to)?;
            // Never swapped (or put back already): `.next`, if still there, goes.
            if dir.id(&dir.next())? == Some(rec.installed) {
                dir.unlink(&dir.next())?;
            }
            if prev == Some(rec.original) {
                dir.unlink(&dir.prev())?;
            }
            dir.sync()?;
        }
        if let Some(mut reg) = registration(home) {
            if reg.path == rec.path && reg.prepared.take().is_some() {
                save_registration(home, &reg)?;
            }
        }
        remove_record(home)?;
        Ok(restored)
    }

    /// Test seam (amendment 15): per home, how many [`finish`] calls fail before anything.
    #[doc(hidden)]
    pub static FAIL_FINISH: std::sync::Mutex<Vec<(PathBuf, u32)>> =
        std::sync::Mutex::new(Vec::new());

    pub fn finish(home: &Path) -> io::Result<Option<Finished>> {
        if !machine_update_open(home) {
            return Ok(None);
        }
        {
            let mut f = FAIL_FINISH.lock().unwrap();
            if let Some(e) = f.iter_mut().find(|(h, n)| h == home && *n > 0) {
                e.1 -= 1;
                return Err(io::Error::other("injected finish failure"));
            }
        }
        let _lock = lock_for_recovery(home)?;
        let Some(mut rec) = record(home)? else {
            return Ok(None);
        };
        if rec.phase != Phase::Accepted {
            rec.phase = Phase::Accepted;
            save_record(home, &rec)?;
        }
        if let Ok(dir) = Dir::open(&rec.path) {
            if dir.id(&dir.app())? == Some(rec.installed) {
                if dir.id(&dir.prev())? == Some(rec.original) {
                    dir.unlink(&dir.prev())?;
                }
                // The marker was written before the swap (amendment 11).
                dir.unlink(&dir.marker_backup())?;
                dir.sync()?;
            }
        }
        if let Some(mut reg) = registration(home) {
            if reg.path == rec.path {
                reg.id = rec.installed;
                reg.version = rec.to.clone();
                if rec.channel.is_some() {
                    reg.adopt_channel = rec.channel.clone();
                }
                reg.finished = Some(rec.installed);
                reg.prepared = None;
                save_registration(home, &reg)?;
            }
        }
        remove_record(home)?;
        Ok(Some(Finished {
            version: rec.to,
            channel: rec.channel,
            installed: rec.installed,
        }))
    }

    pub fn reconcile(home: &Path, own_target: &str) -> Reconciled {
        let rec = match record(home) {
            Ok(Some(r)) => r,
            Ok(None) => return Reconciled::Nothing,
            Err(_) => {
                let _ = remove_record(home);
                return Reconciled::Nothing;
            }
        };
        let done = |r: io::Result<bool>| match r {
            Ok(_) => Reconciled::Restored,
            Err(_) => Reconciled::Waiting,
        };
        let finished = |r: io::Result<Option<Finished>>| match r {
            Ok(Some(f)) => Reconciled::Finished(f),
            Ok(None) => Reconciled::Nothing,
            Err(_) => Reconciled::Waiting,
        };
        let trial_open = crate::trial::open(home);
        let swapped_now = Dir::open(&rec.path)
            .ok()
            .and_then(|d| d.id(&d.app()).ok().flatten())
            == Some(rec.installed);
        match (rec.phase, rec.target.as_deref()) {
            (Phase::Accepted, _) => finished(finish(home)),
            // The swap may have happened after the record was written.
            (Phase::Written, None) if swapped_now => finished(finish(home)),
            (Phase::Written | Phase::Swapped, Some(t)) => {
                // The trial may be written although its phase is not: the trial machinery
                // rolls it back (and restores through its hook) or accepts it.
                match crate::trial::read(home) {
                    Ok(Some(tr)) if tr.target == t => {
                        if trial_open && crate::trial::held(home) {
                            return Reconciled::Waiting;
                        }
                        // An unowned trial: the caller's trial reconciliation rolls it back.
                        Reconciled::Waiting
                    }
                    _ => done(restore(home)),
                }
            }
            (Phase::Written, None) => done(restore(home)),
            (Phase::Swapped, None) => finished(finish(home)),
            (Phase::Trial, t) => {
                if trial_open {
                    return Reconciled::Waiting;
                }
                let failed = crate::trial::failure(home, crate::trial::now_ms())
                    .is_some_and(|f| Some(f.target.as_str()) == t && f.at_ms >= rec.at_ms);
                if !failed && t == Some(own_target) {
                    finished(finish(home))
                } else {
                    done(restore(home))
                }
            }
        }
    }

    /// What a starting Desktop (every launch path, [`crate::local::wait_until_may_start`])
    /// does with an open machine update (amendment 12): one stopped before its Daemon trial
    /// (a crash between the swap and the trial) is put back, or finished when it had no
    /// trial to wait for. A trial, or a Daemon working on the record, is left alone.
    pub fn reconcile_pre_trial(home: &Path) -> Reconciled {
        if !machine_update_open(home) {
            return Reconciled::Nothing;
        }
        // `trial.lock` is held by a Daemon from before it swaps until its trial ends: only
        // a record nobody works on is touched.
        let Ok(Some(_trial_lock)) = crate::trial::try_lock(home) else {
            return Reconciled::Waiting;
        };
        if !matches!(crate::trial::read(home), Ok(None)) {
            return Reconciled::Waiting;
        }
        match record(home) {
            Ok(Some(r)) if !matches!(r.phase, Phase::Written | Phase::Swapped) => {
                Reconciled::Waiting
            }
            _ => reconcile(home, ""),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn v(s: &str) -> semver::Version {
        semver::Version::parse(s).unwrap()
    }

    fn appimage(tag: &str) -> Vec<u8> {
        let mut b = b"\x7fELF\x02\x01\x01\x00AI\x02\x00\x00\x00\x00\x00".to_vec();
        b.extend_from_slice(tag.as_bytes());
        b
    }

    struct World {
        _t: tempfile::TempDir,
        home: PathBuf,
        app: PathBuf,
        staged: PathBuf,
    }

    fn world() -> World {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let apps = home.join("Applications");
        fs::create_dir_all(&apps).unwrap();
        fs::set_permissions(&apps, fs::Permissions::from_mode(0o755)).unwrap();
        let app = apps.join("xshell.AppImage");
        fs::write(&app, appimage("old")).unwrap();
        fs::set_permissions(&app, fs::Permissions::from_mode(0o755)).unwrap();
        let staged = t.path().join("staged");
        fs::write(&staged, appimage("new")).unwrap();
        World {
            _t: t,
            home,
            app,
            staged,
        }
    }

    fn registered(w: &World) {
        register(&w.home, &w.app, &v("1.5.0"), "stable").unwrap();
    }

    fn prepared_world() -> World {
        let w = world();
        registered(&w);
        prepare(&w.home, &v("1.6.0"), &w.staged).unwrap();
        w
    }

    fn content(p: &Path) -> Vec<u8> {
        fs::read(p).unwrap()
    }

    fn marker_for(app: &Path, version: &str) -> String {
        marker_text(
            &v(version),
            &sha256_reader(fs::File::open(app).unwrap()).unwrap(),
        )
    }

    fn sib(w: &World, s: &str) -> PathBuf {
        PathBuf::from(format!("{}{s}", w.app.display()))
    }

    #[test]
    fn validation() {
        let w = world();
        let id = validate(&w.app).unwrap();
        assert_eq!(id, file_id(&w.app).unwrap());
        // Missing file.
        assert!(matches!(
            validate(&w.app.with_file_name("nope")),
            Err(DesktopError::Invalid(_))
        ));
        // A symlink.
        let link = w.app.with_file_name("link.AppImage");
        std::os::unix::fs::symlink(&w.app, &link).unwrap();
        assert!(validate(&link).is_err());
        // No magic.
        let elf = w.app.with_file_name("plain");
        fs::write(&elf, b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00").unwrap();
        assert!(validate(&elf).is_err());
        // A foreign owner (uid seam).
        set_test_uid(Some(unsafe { libc::getuid() } + 1));
        assert!(validate(&w.app).is_err());
        set_test_uid(None);
        // World- and group-writable folders.
        let dir = w.app.parent().unwrap();
        for mode in [0o777, 0o775] {
            fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
            assert!(validate(&w.app).is_err(), "{mode:o}");
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
        // A substituted parent (a symlink as the folder's last component).
        let other = w.home.join("Other");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("xshell.AppImage"), appimage("x")).unwrap();
        let sub = w.home.join("Sub");
        std::os::unix::fs::symlink(&other, &sub).unwrap();
        assert!(validate(&sub.join("xshell.AppImage")).is_err());
        assert!(validate(Path::new("relative/xshell.AppImage")).is_err());
    }

    #[test]
    fn registration_uses_the_newer_of_claim_and_marker_and_changed_inode_unregisters() {
        let w = world();
        // A marker whose hash does not match counts for nothing.
        fs::write(
            sib(&w, ".version"),
            marker_text(&v("1.5.2"), &"0".repeat(64)),
        )
        .unwrap();
        assert_eq!(
            register(&w.home, &w.app, &v("1.5.0"), "stable")
                .unwrap()
                .version,
            v("1.5.0")
        );
        // Nor does slice 3's old one-line form.
        fs::write(sib(&w, ".version"), "1.5.2\n").unwrap();
        assert_eq!(
            register(&w.home, &w.app, &v("1.5.0"), "stable")
                .unwrap()
                .version,
            v("1.5.0")
        );
        fs::write(sib(&w, ".version"), marker_for(&w.app, "1.5.2")).unwrap();
        let out = register(&w.home, &w.app, &v("1.5.0"), "stable").unwrap();
        assert_eq!(out.version, v("1.5.2"));
        assert!(!out.restart);
        assert_eq!(installed(&w.home), Some(v("1.5.2")));
        let rec = fs::metadata(root(&w.home).join(REGISTRATION)).unwrap();
        assert_eq!(rec.permissions().mode() & 0o777, 0o600);
        // The file replaced by someone else: unregistered until it registers again.
        fs::remove_file(&w.app).unwrap();
        fs::write(&w.app, appimage("other")).unwrap();
        assert_eq!(installed(&w.home), None);
        register(&w.home, &w.app, &v("1.5.3"), "stable").unwrap();
        assert_eq!(installed(&w.home), Some(v("1.5.3")));
    }

    #[test]
    fn prepare_refuses_not_newer_and_without_registration() {
        let w = world();
        assert!(matches!(
            prepare(&w.home, &v("1.6.0"), &w.staged),
            Err(DesktopError::NotRegistered)
        ));
        registered(&w);
        for old in ["1.5.0", "1.4.0"] {
            assert!(matches!(
                prepare(&w.home, &v(old), &w.staged),
                Err(DesktopError::NotNewer)
            ));
        }
        prepare(&w.home, &v("1.6.0"), &w.staged).unwrap();
        assert_eq!(prepared(&w.home), Some(v("1.6.0")));
        assert_eq!(content(&sib(&w, ".next")), appimage("new"));
        discard(&w.home);
        assert_eq!(prepared(&w.home), None);
        assert!(!sib(&w, ".next").exists());
    }

    #[test]
    fn apply_keeps_the_original_inode_and_restore_puts_it_back() {
        let w = prepared_world();
        let orig = file_id(&w.app).unwrap();
        let rec = apply(
            &w.home,
            &v("1.6.0"),
            Some("dev"),
            Some("1.6.0+aaaaaaaaaaaa"),
        )
        .unwrap();
        assert_eq!(rec.phase, Phase::Swapped);
        assert!(machine_update_open(&w.home));
        assert_eq!(file_id(&sib(&w, ".prev")).unwrap(), orig);
        assert_eq!(content(&w.app), appimage("new"));
        assert_eq!(
            fs::metadata(&w.app).unwrap().permissions().mode() & 0o777,
            0o755
        );
        // The version at the path now, while still open.
        assert_eq!(installed(&w.home), Some(v("1.6.0")));
        let m = fs::metadata(root(&w.home).join(RECORD)).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o600);
        assert!(restore(&w.home).unwrap());
        assert_eq!(file_id(&w.app).unwrap(), orig);
        assert!(!sib(&w, ".prev").exists());
        assert!(!machine_update_open(&w.home));
        assert_eq!(installed(&w.home), Some(v("1.5.0")));
        // Twice, and without a record: nothing.
        assert!(!restore(&w.home).unwrap());
        assert_eq!(file_id(&w.app).unwrap(), orig);
    }

    #[test]
    fn restore_leaves_a_path_changed_by_someone_else() {
        let w = prepared_world();
        apply(&w.home, &v("1.6.0"), None, Some("1.6.0+aaaaaaaaaaaa")).unwrap();
        fs::remove_file(&w.app).unwrap();
        fs::write(&w.app, appimage("mine")).unwrap();
        assert!(!restore(&w.home).unwrap());
        assert_eq!(content(&w.app), appimage("mine"));
        assert!(!machine_update_open(&w.home));
    }

    #[test]
    fn restore_never_uses_a_substituted_backup() {
        let w = prepared_world();
        apply(&w.home, &v("1.6.0"), None, Some("1.6.0+aaaaaaaaaaaa")).unwrap();
        fs::remove_file(sib(&w, ".prev")).unwrap();
        fs::write(sib(&w, ".prev"), appimage("evil")).unwrap();
        assert!(!restore(&w.home).unwrap());
        assert_eq!(content(&w.app), appimage("new"));
    }

    #[test]
    fn finish_removes_prev_writes_marker_and_channel() {
        let w = prepared_world();
        apply(
            &w.home,
            &v("1.6.0"),
            Some("dev"),
            Some("1.6.0+aaaaaaaaaaaa"),
        )
        .unwrap();
        let new = file_id(&w.app).unwrap();
        let f = finish(&w.home).unwrap().unwrap();
        assert_eq!(
            (f.version.clone(), f.channel.as_deref()),
            (v("1.6.0"), Some("dev"))
        );
        assert!(!sib(&w, ".prev").exists());
        // Amendment 11: the two-line marker, bound to the new bytes.
        assert_eq!(
            fs::read_to_string(sib(&w, ".version")).unwrap(),
            marker_for(&w.app, "1.6.0")
        );
        assert!(!w
            .app
            .with_file_name(".xshell.AppImage.version-machine")
            .exists());
        assert!(!machine_update_open(&w.home));
        let reg = registration(&w.home).unwrap();
        assert_eq!(
            (reg.id, reg.version, reg.adopt_channel.as_deref()),
            (new, v("1.6.0"), Some("dev"))
        );
        assert_eq!(installed(&w.home), Some(v("1.6.0")));
        // The old Desktop registers: restart, once; adopt until it reports dev.
        let a = register(&w.home, &w.app, &v("1.5.0"), "stable").unwrap();
        assert!(a.restart);
        assert_eq!(a.adopt_channel.as_deref(), Some("dev"));
        let b = register(&w.home, &w.app, &v("1.5.0"), "stable").unwrap();
        assert!(!b.restart);
        assert_eq!(b.adopt_channel.as_deref(), Some("dev"));
        let c = register(&w.home, &w.app, &v("1.6.0"), "dev").unwrap();
        assert_eq!((c.restart, c.adopt_channel), (false, None));
        assert_eq!(finish(&w.home).unwrap(), None);
    }

    #[test]
    fn corrupt_or_symlinked_records_are_ignored() {
        let w = prepared_world();
        let r = root(&w.home);
        fs::write(r.join(RECORD), b"{not json").unwrap();
        fs::set_permissions(r.join(RECORD), fs::Permissions::from_mode(0o600)).unwrap();
        assert!(record(&w.home).is_err());
        assert!(machine_update_open(&w.home));
        assert!(!restore(&w.home).unwrap());
        assert!(!machine_update_open(&w.home));
        assert_eq!(content(&w.app), appimage("old"));
        // A symlinked registration is never read.
        let real = r.join(REGISTRATION);
        let moved = w.home.join("elsewhere.json");
        fs::rename(&real, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &real).unwrap();
        assert_eq!(registration(&w.home), None);
        // A symlinked record: never followed.
        std::os::unix::fs::symlink(&moved, r.join(RECORD)).unwrap();
        assert!(record(&w.home).is_err());
    }

    #[test]
    fn the_lock_is_exclusive_and_apply_is_busy_under_it() {
        let w = prepared_world();
        let held = try_lock(&w.home).unwrap();
        assert!(matches!(try_lock(&w.home), Err(DesktopError::Busy)));
        assert!(matches!(
            apply(&w.home, &v("1.6.0"), None, None),
            Err(DesktopError::Busy)
        ));
        assert_eq!(content(&w.app), appimage("old"));
        assert!(!machine_update_open(&w.home));
        drop(held);
        apply(&w.home, &v("1.6.0"), None, None).unwrap();
    }

    #[test]
    fn apply_refuses_unprepared_or_other_version() {
        let w = world();
        registered(&w);
        assert!(matches!(
            apply(&w.home, &v("1.6.0"), None, None),
            Err(DesktopError::NotNewer)
        ));
        prepare(&w.home, &v("1.6.0"), &w.staged).unwrap();
        assert!(matches!(
            apply(&w.home, &v("1.7.0"), None, None),
            Err(DesktopError::NotNewer)
        ));
        // A second update while one is open.
        apply(&w.home, &v("1.6.0"), None, Some("1.6.0+aaaaaaaaaaaa")).unwrap();
        assert!(matches!(
            apply(&w.home, &v("1.6.0"), None, None),
            Err(DesktopError::Open)
        ));
    }

    /// Amendment 6: a crash at each boundary, then the next start's reconciliation.
    #[test]
    fn crash_at_each_boundary_is_reconciled() {
        let target = "1.6.0+aaaaaaaaaaaa";
        for (step, with_target, own, expect_new) in [
            ("record", true, target, false),
            ("prev", true, target, false),
            ("marker", true, target, false),
            ("swap", true, target, false),
            ("record", false, "x", false),
            ("prev", false, "x", false),
            ("marker", false, "x", false),
            ("swap", false, "x", true),
        ] {
            let w = prepared_world();
            let orig = file_id(&w.app).unwrap();
            let old_marker = marker_for(&w.app, "1.5.0");
            fs::write(sib(&w, ".version"), &old_marker).unwrap();
            imp::CRASH_AFTER
                .lock()
                .unwrap()
                .push((w.home.clone(), step));
            let t = with_target.then_some(target);
            let e = apply(&w.home, &v("1.6.0"), None, t).unwrap_err();
            assert!(e.to_string().contains("injected crash"), "{step}: {e}");
            imp::CRASH_AFTER
                .lock()
                .unwrap()
                .retain(|(h, _)| h != &w.home);
            assert!(machine_update_open(&w.home), "{step}");
            let r = reconcile(&w.home, own);
            assert!(!machine_update_open(&w.home), "{step} {r:?}");
            if expect_new {
                assert!(matches!(r, Reconciled::Finished(_)), "{step} {r:?}");
                assert_eq!(content(&w.app), appimage("new"));
            } else {
                assert_eq!(file_id(&w.app).unwrap(), orig, "{step} {with_target}");
                assert!(!sib(&w, ".prev").exists(), "{step}");
                assert!(!sib(&w, ".next").exists(), "{step}");
                // The old marker is back (amendment 11).
                assert_eq!(
                    fs::read_to_string(sib(&w, ".version")).unwrap(),
                    old_marker,
                    "{step}"
                );
            }
        }
    }

    /// The trial phase: accepted (no trial, no failure, own target) finishes; a rolled-back
    /// one (a failure naming the target) restores; an accepted phase always finishes.
    #[test]
    fn trial_phase_reconciliation() {
        let target = "1.6.0+aaaaaaaaaaaa";
        let w = prepared_world();
        apply(&w.home, &v("1.6.0"), Some("dev"), Some(target)).unwrap();
        mark_trial(&w.home).unwrap();
        assert!(matches!(
            reconcile(&w.home, target),
            Reconciled::Finished(_)
        ));
        assert_eq!(content(&w.app), appimage("new"));

        let w = prepared_world();
        let orig = file_id(&w.app).unwrap();
        apply(&w.home, &v("1.6.0"), None, Some(target)).unwrap();
        mark_trial(&w.home).unwrap();
        // Running another build without a failure record: restored too.
        assert_eq!(
            reconcile(&w.home, "1.5.0+bbbbbbbbbbbb"),
            Reconciled::Restored
        );
        assert_eq!(file_id(&w.app).unwrap(), orig);

        let w = prepared_world();
        apply(&w.home, &v("1.6.0"), None, Some(target)).unwrap();
        let mut rec = record(&w.home).unwrap().unwrap();
        rec.phase = Phase::Accepted;
        imp_save(&w.home, &rec);
        assert!(matches!(
            reconcile(&w.home, "other"),
            Reconciled::Finished(_)
        ));
    }

    fn imp_save(home: &Path, rec: &MachineUpdate) {
        // Through the public path: write the JSON as `apply` does.
        let _ = home;
        let text = format!(
            r#"{{"path":"{}","original":{{"dev":{},"ino":{}}},"installed":{{"dev":{},"ino":{}}},"from":"{}","to":"{}","channel":null,"target":{},"phase":"accepted","atMs":{}}}"#,
            rec.path.display(),
            rec.original.dev,
            rec.original.ino,
            rec.installed.dev,
            rec.installed.ino,
            rec.from,
            rec.to,
            rec.target
                .as_ref()
                .map_or("null".into(), |t| format!("\"{t}\"")),
            rec.at_ms
        );
        crate::trial::durable_write(&root(home).join(RECORD), text.as_bytes()).unwrap();
    }

    /// Amendment 7's precondition for slice 3: the record is visible while open.
    #[test]
    fn open_record_blocks_prepare_and_discard_keeps_files() {
        let w = prepared_world();
        apply(&w.home, &v("1.6.0"), None, Some("1.6.0+aaaaaaaaaaaa")).unwrap();
        assert!(matches!(
            prepare(&w.home, &v("1.7.0"), &w.staged),
            Err(DesktopError::Open)
        ));
        discard(&w.home);
        assert!(sib(&w, ".prev").exists());
    }

    /// Amendment 11: a window claiming N against a file whose valid marker says N+2 can
    /// never cause N+1 to be installed.
    #[test]
    fn an_old_window_never_downgrades_through_its_claim() {
        let w = world();
        fs::write(sib(&w, ".version"), marker_for(&w.app, "1.7.0")).unwrap();
        register(&w.home, &w.app, &v("1.5.0"), "stable").unwrap();
        assert_eq!(installed(&w.home), Some(v("1.7.0")));
        assert!(matches!(
            prepare(&w.home, &v("1.6.0"), &w.staged),
            Err(DesktopError::NotNewer)
        ));
        assert!(!sib(&w, ".next").exists());
    }

    /// Amendment 11: the swap writes the new two-line marker before the rename; a rollback
    /// puts the old one back, or removes it when there was none.
    #[test]
    fn rollback_restores_the_marker() {
        for had in [true, false] {
            let w = prepared_world();
            let old = marker_for(&w.app, "1.5.0");
            if had {
                fs::write(sib(&w, ".version"), &old).unwrap();
            }
            apply(&w.home, &v("1.6.0"), None, Some("1.6.0+aaaaaaaaaaaa")).unwrap();
            assert_eq!(
                fs::read_to_string(sib(&w, ".version")).unwrap(),
                marker_for(&w.app, "1.6.0")
            );
            assert!(restore(&w.home).unwrap());
            if had {
                assert_eq!(fs::read_to_string(sib(&w, ".version")).unwrap(), old);
            } else {
                assert!(!sib(&w, ".version").exists());
            }
            assert_eq!(installed(&w.home), Some(v("1.5.0")));
        }
    }

    /// Amendment 14: recovery never changes files without the lock; the record stays and a
    /// later try succeeds.
    #[test]
    fn recovery_waits_for_the_lock() {
        let w = prepared_world();
        let orig = file_id(&w.app).unwrap();
        apply(&w.home, &v("1.6.0"), None, Some("1.6.0+aaaaaaaaaaaa")).unwrap();
        let held = try_lock(&w.home).unwrap();
        assert!(restore(&w.home).is_err());
        assert!(finish(&w.home).is_err());
        assert_eq!(reconcile(&w.home, "x"), Reconciled::Waiting);
        assert!(machine_update_open(&w.home));
        assert_eq!(content(&w.app), appimage("new"));
        assert!(sib(&w, ".prev").exists());
        drop(held);
        assert_eq!(reconcile(&w.home, "x"), Reconciled::Restored);
        assert_eq!(file_id(&w.app).unwrap(), orig);
    }

    /// Amendment 12: a starting Desktop undoes a machine update stopped between its swap and
    /// its trial, but never one a Daemon works on (it holds `trial.lock`) or one on trial.
    #[test]
    fn a_starting_desktop_reconciles_pre_trial_phases() {
        let w = prepared_world();
        let orig = file_id(&w.app).unwrap();
        apply(&w.home, &v("1.6.0"), None, Some("1.6.0+aaaaaaaaaaaa")).unwrap();
        // A Daemon in `begin` holds trial.lock.
        let lock = crate::trial::try_lock(&w.home).unwrap().unwrap();
        assert_eq!(reconcile_pre_trial(&w.home), Reconciled::Waiting);
        assert_eq!(content(&w.app), appimage("new"));
        drop(lock);
        // The new Desktop (swapped in before the crash) starts: through the real launch
        // path, then its relaunch check (`hosts::relaunch_if_rolled_back`).
        let started = file_id(&w.app).unwrap();
        let me = crate::desktop_reg::DesktopInstall {
            path: w.app.clone(),
            version: "1.6.0".into(),
            file: (started.dev, started.ino),
        };
        assert!(!me.file_changed());
        crate::local::wait_until_may_start(&w.home);
        assert!(
            me.file_changed(),
            "it relaunches into the restored AppImage"
        );
        assert_eq!(file_id(&w.app).unwrap(), orig);
        assert!(!machine_update_open(&w.home));
        // The trial phase is the Daemon's.
        let w = prepared_world();
        apply(&w.home, &v("1.6.0"), None, Some("1.6.0+aaaaaaaaaaaa")).unwrap();
        mark_trial(&w.home).unwrap();
        assert_eq!(reconcile_pre_trial(&w.home), Reconciled::Waiting);
        assert!(machine_update_open(&w.home));
        assert_eq!(content(&w.app), appimage("new"));
    }

    #[test]
    fn elf_machine_is_read_from_the_header() {
        let mut x86 = appimage("x");
        x86.resize(64, 0);
        x86[4] = 2;
        x86[5] = 1;
        x86[18..20].copy_from_slice(&62u16.to_le_bytes());
        assert!(elf_machine_matches(&x86, "x86_64"));
        assert!(!elf_machine_matches(&x86, "aarch64"));
        assert!(!elf_machine_matches(&x86, "riscv64"));
        let mut arm = x86.clone();
        arm[18..20].copy_from_slice(&183u16.to_le_bytes());
        assert!(elf_machine_matches(&arm, "aarch64"));
        assert!(!elf_machine_matches(&arm, "x86_64"));
        assert!(!elf_machine_matches(&x86[..19], "x86_64"));
    }
}
