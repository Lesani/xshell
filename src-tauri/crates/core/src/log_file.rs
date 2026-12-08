//! The log files of xshell's own programs (`~/.xshell/log/`): `xshelld.log` of the Daemon,
//! `desktop.log` of the Desktop. Lines are `<rfc3339> <LEVEL> <message>`; a file is owner-only
//! (0600 in a 0700 directory; Windows: the user profile's inherited ACL) and is rotated once
//! it is bigger than [`ROTATE_BYTES`]: the old file becomes `<name>.1`, replacing the one
//! before.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A log is rotated once it is this big.
pub const ROTATE_BYTES: u64 = 5 * 1024 * 1024;

/// One log line, `<rfc3339> <LEVEL> <message>\n`. URLs in the message lose their user
/// info, query and fragment ([`redact_urls`]); control characters (a multi-line error from
/// another program, say) are escaped, so a line is always one entry.
pub fn line(level: &str, msg: fmt::Arguments<'_>) -> String {
    let now = crate::time::system_time_to_iso(std::time::SystemTime::now());
    let mut out = format!("{now} {level} ");
    for c in redact_urls(&msg.to_string()).chars() {
        if c.is_control() && c != '\t' {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out.push('\n');
    out
}

/// `text` with every URL (`scheme://…`) cut to `scheme://host[:port]/path`: user info
/// (`user:password@`) goes, and a query or fragment becomes `?…`. Signed download links,
/// login callbacks and credentials in a URL must not reach a log file.
pub fn redact_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let before = &rest[..at];
        let scheme_len = before
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
            .count();
        let after = &rest[at + 3..];
        let end = after
            .find(|c: char| c.is_whitespace() || "\"'<>()[]{}`".contains(c))
            .unwrap_or(after.len());
        out.push_str(before);
        out.push_str("://");
        if scheme_len == 0 {
            rest = after;
            continue;
        }
        let url = &after[..end];
        let auth_end = url.find(['/', '?', '#']).unwrap_or(url.len());
        let (auth, tail) = url.split_at(auth_end);
        out.push_str(auth.rsplit_once('@').map_or(auth, |(_, host)| host));
        match tail.find(['?', '#']) {
            Some(q) => {
                out.push_str(&tail[..q]);
                out.push_str("?…");
            }
            None => out.push_str(tail),
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// `path` with `.1` appended: where [`open_log`] moves a log that has grown too big.
pub fn rotated_path(path: &Path) -> PathBuf {
    let mut old = path.as_os_str().to_owned();
    old.push(".1");
    PathBuf::from(old)
}

/// Open the log at `path` for appending (0600, its directory private), rotating it first
/// when it is bigger than `rotate_bytes`.
pub fn open_log(path: &Path, rotate_bytes: u64) -> io::Result<File> {
    if let Some(dir) = path.parent() {
        crate::paths::ensure_private_dir(dir)?;
    }
    if fs::metadata(path).is_ok_and(|m| m.len() > rotate_bytes) {
        let _ = fs::rename(path, rotated_path(path));
    }
    crate::paths::private_file(OpenOptions::new().create(true).append(true)).open(path)
}

/// A log file that long-running processes write whole lines to from any thread, rotated as
/// it grows: before a line would take it past its limit, the file becomes `<name>.1` and a
/// new one is started. At most about twice the limit is on disk.
///
/// Several processes may share one log (two Desktops): each write first checks that the
/// path still names the file this process holds and follows it if another process rotated
/// it; the decision to rotate uses the file's real length, and the rotation itself runs
/// under a lock on `<name>.lock`, so only one process rotates a given file. A rename or
/// reopen that fails leaves writing on the current file and is tried again later. Write
/// failures are dropped: a log must never stop its program.
pub struct LogFile {
    path: PathBuf,
    limit: u64,
    /// The process's stderr points at the log too (see [`LogFile::open_as_stderr`]).
    stderr: bool,
    /// The file this process appends to.
    file: Mutex<File>,
}

impl LogFile {
    /// Open (or create) the log at `path`, see [`open_log`].
    pub fn open(path: &Path, limit: u64) -> io::Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
            limit,
            stderr: false,
            file: Mutex::new(open_log(path, limit)?),
        })
    }

    /// Like [`LogFile::open`], and point this process's stderr at the log, again after
    /// every rotation, so whatever any code prints to stderr lands in it. For a process
    /// without a usable stderr ([`stderr_usable`]). Output written to stderr directly counts
    /// towards the limit at the next [`LogFile::write_line`] or [`LogFile::maintain`].
    pub fn open_as_stderr(path: &Path, limit: u64) -> io::Result<Self> {
        let mut log = Self::open(path, limit)?;
        let file = log.file.get_mut().unwrap_or_else(|p| p.into_inner());
        not_fd2(file);
        point_stderr_at(file)?;
        log.stderr = true;
        Ok(log)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether this process's stderr is this log.
    pub fn is_stderr(&self) -> bool {
        self.stderr
    }

    /// Append `line` (one [`line`], newline included) with a single write.
    pub fn write_line(&self, line: &str) {
        let mut file = self.file.lock().unwrap_or_else(|p| p.into_inner());
        self.settle(&mut file, line.len() as u64);
        let _ = file.write_all(line.as_bytes());
    }

    /// Follow and rotate the log without writing to it: for output that reaches the file
    /// only through stderr. Call it now and then (the Desktop: every minute).
    pub fn maintain(&self) {
        let mut file = self.file.lock().unwrap_or_else(|p| p.into_inner());
        self.settle(&mut file, 0);
    }

    /// Before `adding` bytes: follow the path to the file it names now, and rotate when the
    /// file would grow past the limit.
    fn settle(&self, file: &mut File, adding: u64) {
        if !self.names(file) {
            self.reopen(file);
        }
        if !self.too_big(file, adding) {
            return;
        }
        // One process rotates a given file; the others wait here, then follow.
        let Ok(_lock) = self.rotation_lock() else {
            return;
        };
        if !self.names(file) {
            self.reopen(file);
            return;
        }
        if !self.too_big(file, adding) {
            return;
        }
        if fs::rename(&self.path, rotated_path(&self.path)).is_ok() {
            self.reopen(file);
        }
    }

    fn too_big(&self, file: &File, adding: u64) -> bool {
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        len > 0 && len + adding > self.limit
    }

    /// Whether `path` names `file`.
    fn names(&self, file: &File) -> bool {
        let at_path = File::open(&self.path)
            .ok()
            .and_then(|f| crate::last_line::file_id(&f));
        at_path.is_some() && at_path == crate::last_line::file_id(file)
    }

    /// Open the file at the path in place of `file` (stderr follows); on failure keep
    /// writing to `file`, and the next write tries again.
    fn reopen(&self, file: &mut File) {
        // No rotation on this open: `settle` decides that under the lock.
        if let Ok(mut f) = open_log(&self.path, u64::MAX) {
            if self.stderr {
                not_fd2(&mut f);
                let _ = point_stderr_at(&f);
            }
            *file = f;
        }
    }

    /// An exclusive lock on `<name>.lock` for the rotation, held until dropped.
    fn rotation_lock(&self) -> io::Result<File> {
        let mut p = self.path.as_os_str().to_owned();
        p.push(".lock");
        let f = crate::paths::private_file(OpenOptions::new().create(true).write(true)).open(p)?;
        f.lock()?;
        Ok(f)
    }
}

/// Whether this process has a stderr anyone reads. Unix: fd 2 is open and not `/dev/null`
/// (Rust's runtime opens `/dev/null` for a closed fd 2 before `main`). Windows: there is a
/// standard error handle of a known type; a GUI program started from Explorer, a shortcut
/// or a console without redirection has none.
pub fn stderr_usable() -> bool {
    #[cfg(unix)]
    {
        use std::os::fd::FromRawFd;
        use std::os::unix::fs::MetadataExt;
        // Borrowed, never closed here.
        let fd2 = std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(libc::STDERR_FILENO) });
        let Ok(err) = fd2.metadata() else {
            return false;
        };
        let null = fs::metadata("/dev/null");
        !null.is_ok_and(|n| n.dev() == err.dev() && n.ino() == err.ino())
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_UNKNOWN};
        use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE};
        let h = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
        !h.is_null() && h != INVALID_HANDLE_VALUE && unsafe { GetFileType(h) } != FILE_TYPE_UNKNOWN
    }
}

/// Unix: give `file` a descriptor other than 2 (it got 2 if fd 2 was closed): fd 2 is
/// stderr's, replaced on every rotation, and closing our handle must not close stderr.
fn not_fd2(file: &mut File) {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        if file.as_raw_fd() == libc::STDERR_FILENO {
            // `try_clone` duplicates to a descriptor of at least 3.
            if let Ok(other) = file.try_clone() {
                *file = other;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = file;
}

/// Make `file` this process's stderr. Unix: `dup2` onto fd 2, which replaces the old one in
/// one step. Windows: a duplicate handle becomes the standard error handle, and the one this
/// function set before is closed. std's `Stderr` looks the handle up on every write under
/// its lock, which is held here, so no Rust writer still uses the old handle.
fn point_stderr_at(file: &File) -> io::Result<()> {
    let _writers = io::stderr().lock();
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        if unsafe { libc::dup2(file.as_raw_fd(), libc::STDERR_FILENO) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::IntoRawHandle;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Console::{SetStdHandle, STD_ERROR_HANDLE};
        /// The handle this function made stderr last (as `usize`).
        static SET: Mutex<Option<usize>> = Mutex::new(None);
        let mut set = SET.lock().unwrap_or_else(|p| p.into_inner());
        let new = file.try_clone()?.into_raw_handle();
        if unsafe { SetStdHandle(STD_ERROR_HANDLE, new as _) } == 0 {
            let e = io::Error::last_os_error();
            unsafe { CloseHandle(new as _) };
            return Err(e);
        }
        if let Some(old) = set.replace(new as usize) {
            unsafe { CloseHandle(old as _) };
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn read(p: &Path) -> String {
        fs::read_to_string(p).unwrap_or_default()
    }

    #[test]
    fn lines_are_timestamped_and_single() {
        let l = line("WARN", format_args!("a\nb\r{}", 1));
        assert!(l.ends_with(" WARN a\\nb\\r1\n"), "{l}");
        assert_eq!(l.matches('\n').count(), 1);
        // `2026-12-08T10:00:00Z`-like prefix.
        assert_eq!(&l[4..5], "-");
        assert_eq!(&l[10..11], "T");
    }

    #[test]
    fn urls_lose_credentials_query_and_fragment() {
        let r = redact_urls(
            "a: https://user:secret@get.example/v1/x.AppImage?sig=abc&exp=1 (for url \
             (http://127.0.0.1:9/latest#frag)) ftp://h/p, not://, :// ok",
        );
        assert_eq!(
            r,
            "a: https://get.example/v1/x.AppImage?… (for url (http://127.0.0.1:9/latest?…)) \
             ftp://h/p, not://, :// ok"
        );
        let l = line(
            "WARN",
            format_args!("open https://login.example/cb?code=1234&state=x failed"),
        );
        assert!(
            l.ends_with(" WARN open https://login.example/cb?… failed\n"),
            "{l}"
        );
        assert!(!l.contains("1234"));
        // Unchanged without a URL.
        assert_eq!(redact_urls("plain text: a@b ?q"), "plain text: a@b ?q");
    }

    #[test]
    fn rotation_keeps_the_log_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log").join("t.log");
        let log = LogFile::open(&path, 1000).unwrap();
        let entry = format!("{}\n", "x".repeat(99));
        for _ in 0..105 {
            log.write_line(&entry);
            let now = fs::metadata(&path).unwrap().len();
            assert!(now <= 1000, "{now}");
        }
        // 105 lines of 100 bytes, 10 to a file: the current file holds the last 5, `.1` the
        // 10 before; older ones are gone.
        assert_eq!(read(&path).len(), 500);
        assert_eq!(read(&rotated_path(&path)).len(), 1000);
        let mut siblings: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        siblings.sort();
        assert_eq!(siblings, ["t.log", "t.log.1", "t.log.lock"]);
    }

    #[test]
    fn a_big_log_is_rotated_when_opened() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.log");
        fs::write(&path, "y".repeat(20)).unwrap();
        let log = LogFile::open(&path, 10).unwrap();
        log.write_line("z\n");
        assert_eq!(read(&path), "z\n");
        assert_eq!(read(&rotated_path(&path)), "y".repeat(20));
    }

    #[cfg(unix)]
    #[test]
    fn the_log_and_its_dir_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let logdir = dir.path().join("a").join("log");
        let path = logdir.join("t.log");
        let log = LogFile::open(&path, 30).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&logdir), 0o700);
        assert_eq!(mode(&dir.path().join("a")), 0o700);
        // A file made after a rotation is private too.
        for _ in 0..3 {
            log.write_line(&format!("{}\n", "w".repeat(19)));
        }
        assert!(rotated_path(&path).exists());
        assert_eq!(mode(&path), 0o600);
        // A directory left open to others is tightened.
        fs::set_permissions(&logdir, fs::Permissions::from_mode(0o755)).unwrap();
        drop(LogFile::open(&path, 30).unwrap());
        assert_eq!(mode(&logdir), 0o700);
    }

    #[test]
    fn concurrent_writers_keep_whole_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.log");
        let log = Arc::new(LogFile::open(&path, 1 << 20).unwrap());
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let log = log.clone();
                std::thread::spawn(move || {
                    for i in 0..200 {
                        let msg = format!("thread {t} line {i} {}", "p".repeat(300));
                        log.write_line(&line("INFO", format_args!("{msg}")));
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let text = read(&path);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1600);
        for l in lines {
            assert!(l.contains(" INFO thread "), "{l}");
            assert!(l.ends_with(&"p".repeat(300)), "{l}");
        }
    }

    #[test]
    fn a_log_that_cannot_open_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        fs::write(&blocker, "").unwrap();
        // The log's directory would have to be inside a regular file.
        assert!(LogFile::open(&blocker.join("log").join("t.log"), 10).is_err());
    }

    // Unix: Windows cannot remove a directory with the log open in it.
    #[cfg(unix)]
    #[test]
    fn a_failed_reopen_is_tried_again_later() {
        let dir = tempfile::tempdir().unwrap();
        let logdir = dir.path().join("log");
        let path = logdir.join("t.log");
        let log = LogFile::open(&path, 10).unwrap();
        log.write_line("123456789\n");
        // The directory is replaced by a file: the log cannot be reopened for now.
        fs::remove_dir_all(&logdir).unwrap();
        fs::write(&logdir, "").unwrap();
        log.write_line("lost\n");
        assert_eq!(read(&logdir), "");
        // Once it can be, the next line lands in the log again.
        fs::remove_file(&logdir).unwrap();
        fs::create_dir(&logdir).unwrap();
        log.write_line("back\n");
        assert_eq!(read(&path), "back\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_rename_keeps_writing_and_rotates_later() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.log");
        // `.1` is a directory that is not empty: the rename fails.
        fs::create_dir(rotated_path(&path)).unwrap();
        fs::write(rotated_path(&path).join("x"), "").unwrap();
        let log = LogFile::open(&path, 10).unwrap();
        log.write_line("123456789\n");
        log.write_line("abcdefghi\n");
        assert_eq!(read(&path), "123456789\nabcdefghi\n");
        fs::remove_dir_all(rotated_path(&path)).unwrap();
        log.write_line("next\n");
        assert_eq!(read(&path), "next\n");
        assert_eq!(read(&rotated_path(&path)), "123456789\nabcdefghi\n");
    }

    #[test]
    fn output_written_past_the_log_counts_towards_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.log");
        let log = LogFile::open(&path, 100).unwrap();
        log.write_line("first\n");
        // What reaches the file another way (stderr, another process).
        let mut raw = OpenOptions::new().append(true).open(&path).unwrap();
        raw.write_all(&[b'r'; 120]).unwrap();
        log.maintain();
        assert_eq!(read(&path), "");
        assert_eq!(read(&rotated_path(&path)).len(), 6 + 120);
        log.write_line("after\n");
        assert_eq!(read(&path), "after\n");
    }

    /// Two writers of one log, as two Desktops are: each follows the other's rotations,
    /// so every line lands in the current file or the one before, in order, and none in an
    /// older one.
    #[test]
    fn two_writers_follow_each_others_rotations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.log");
        let a = LogFile::open(&path, 200).unwrap();
        let b = LogFile::open(&path, 200).unwrap();
        let n = 57;
        for i in 0..n {
            let w = if i % 3 == 0 { &b } else { &a };
            w.write_line(&format!("line {i:04} {}\n", "x".repeat(8)));
        }
        let numbers = |text: String| -> Vec<usize> {
            text.lines()
                .map(|l| l.split(' ').nth(1).unwrap().parse().unwrap())
                .collect()
        };
        let old = numbers(read(&rotated_path(&path)));
        let now = numbers(read(&path));
        let all: Vec<usize> = old.iter().chain(&now).copied().collect();
        let first = all[0];
        assert_eq!(
            all,
            (first..n).collect::<Vec<_>>(),
            "old {old:?} now {now:?}"
        );
        assert!(read(&path).len() <= 200 && read(&rotated_path(&path)).len() <= 200);
    }

    /// Run in a child process (its stderr goes nowhere there): [`stderr_test_child`].
    #[cfg(unix)]
    #[test]
    fn a_process_without_stderr_logs_its_stderr_with_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log").join("t.log");
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "log_file::tests::stderr_test_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("XSHELL_LOG_TEST_CHILD", &path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        let (now, old) = (read(&path), read(&rotated_path(&path)));
        assert!(now.contains("CHILD-DONE"), "{now}");
        assert!(!old.is_empty(), "rotated");
        for text in [&now, &old] {
            for l in text.lines() {
                assert!(
                    l.starts_with("raw ") || l.contains(" INFO ours ") || l == "CHILD-DONE",
                    "a broken line: {l:?}"
                );
            }
        }
        // Library lines after the rotation went to the new file, not the old one.
        assert!(now.lines().any(|l| l.starts_with("raw ")), "{now}");
        // Bounded: a rotation comes at the next line of ours after the limit.
        assert!(
            now.len() <= 480 && old.len() <= 480,
            "{} {}",
            now.len(),
            old.len()
        );
    }

    /// The child of the test above; does nothing when run on its own.
    #[cfg(unix)]
    #[test]
    fn stderr_test_child() {
        let Some(path) = std::env::var_os("XSHELL_LOG_TEST_CHILD") else {
            return;
        };
        let path = PathBuf::from(path);
        assert!(stderr_usable());
        // A stderr that goes to /dev/null is no stderr; neither is a closed one.
        let null = File::options().write(true).open("/dev/null").unwrap();
        use std::os::fd::AsRawFd;
        unsafe { libc::dup2(null.as_raw_fd(), libc::STDERR_FILENO) };
        assert!(!stderr_usable());
        unsafe { libc::close(libc::STDERR_FILENO) };
        assert!(!stderr_usable());
        let log = LogFile::open_as_stderr(&path, 400).unwrap();
        assert!(log.is_stderr() && stderr_usable());
        for i in 0..30 {
            log.write_line(&line("INFO", format_args!("ours {i}")));
            eprintln!("raw {i}");
        }
        eprintln!("CHILD-DONE");
    }

    /// Run in a child process (its stderr is taken away there): [`stderr_test_child_windows`].
    /// Not yet run natively: this container has no Windows target runner.
    #[cfg(windows)]
    #[test]
    fn a_windows_process_without_stderr_logs_its_stderr_with_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log").join("t.log");
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "log_file::tests::stderr_test_child_windows",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("XSHELL_LOG_TEST_CHILD", &path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        let (now, old) = (read(&path), read(&rotated_path(&path)));
        assert!(now.contains("CHILD-DONE"), "{now}");
        assert!(!old.is_empty(), "rotated");
        for l in now.lines().chain(old.lines()) {
            assert!(
                l.starts_with("raw ") || l.contains(" INFO ours ") || l == "CHILD-DONE",
                "a broken line: {l:?}"
            );
        }
    }

    /// The child of the test above; does nothing when run on its own.
    #[cfg(windows)]
    #[test]
    fn stderr_test_child_windows() {
        use windows_sys::Win32::System::Console::{SetStdHandle, STD_ERROR_HANDLE};
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
        let Some(path) = std::env::var_os("XSHELL_LOG_TEST_CHILD") else {
            return;
        };
        let path = PathBuf::from(path);
        // As a GUI program started from Explorer: no standard error handle.
        assert_ne!(
            unsafe { SetStdHandle(STD_ERROR_HANDLE, std::ptr::null_mut()) },
            0
        );
        assert!(!stderr_usable());
        let log = LogFile::open_as_stderr(&path, 400).unwrap();
        assert!(log.is_stderr() && stderr_usable());
        let handles = || {
            let mut n = 0u32;
            assert_ne!(
                unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut n) },
                0
            );
            n
        };
        let mut after_first_rotation = None;
        for i in 0..200 {
            log.write_line(&line("INFO", format_args!("ours {i}")));
            eprintln!("raw {i}");
            if i == 20 {
                after_first_rotation = Some(handles());
            }
        }
        // About 20 rotations later, no handle more than a few transient ones.
        let (before, after) = (after_first_rotation.unwrap(), handles());
        assert!(after <= before + 4, "handles {before} -> {after}");
        eprintln!("CHILD-DONE");
    }
}
