//! Old AppImage extracts (slice 3, amendment 7). The Desktop runs its AppImage with
//! `APPIMAGE_EXTRACT_AND_RUN=1`: each version is extracted to `$TMPDIR/appimage_extracted_*`
//! (about 200 MB) and stays there. On start a background thread deletes the ones that are
//! ours, unused and old: owned by this user, holding `usr/bin/xshell`, not this process's own,
//! not the executable of any live process (other windows may still run an older version),
//! and not changed for 10 minutes (a launch that extracted but has not executed yet).

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The prefix of an extract directory (the AppImage runtime's).
const PREFIX: &str = "appimage_extracted_";
/// An extract younger than this is kept.
pub const MIN_AGE: Duration = Duration::from_secs(10 * 60);

/// What [`stale`] decides with.
pub struct Scan<'a> {
    /// Where the runtime extracts (`$TMPDIR` or `/tmp`).
    pub tmp: &'a Path,
    /// This user.
    pub uid: u32,
    /// This process's executable.
    pub own_exe: Option<&'a Path>,
    /// The executables of live processes (`/proc/*/exe`).
    pub in_use: &'a [PathBuf],
    pub now: SystemTime,
}

/// The extract directories that may be deleted.
#[cfg(target_os = "linux")]
pub fn stale(s: &Scan<'_>) -> Vec<PathBuf> {
    use std::os::unix::fs::MetadataExt as _;
    // Compared as canonical paths (amendment 15): `/proc/*/exe` names the real path, so a
    // symlinked TMPDIR must not hide that an extract is in use.
    let Ok(tmp) = std::fs::canonicalize(s.tmp) else {
        return Vec::new();
    };
    let own = s.own_exe.map(canonical);
    let in_use: Vec<PathBuf> = s.in_use.iter().map(|p| canonical(p)).collect();
    let Ok(rd) = std::fs::read_dir(&tmp) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name();
        if !name.to_string_lossy().starts_with(PREFIX) {
            continue;
        }
        // The canonical root joined with the entry's own name: the entry itself is never
        // followed.
        let dir = tmp.join(&name);
        // Not following links: a symlink named like an extract is not one.
        let Ok(meta) = std::fs::symlink_metadata(&dir) else {
            continue;
        };
        if !meta.is_dir() || meta.uid() != s.uid {
            continue;
        }
        if !dir.join("usr/bin/xshell").is_file() {
            continue;
        }
        let used = |exe: &Path| exe.starts_with(&dir);
        if own.as_deref().is_some_and(used) || in_use.iter().any(|p| used(p)) {
            continue;
        }
        let young = meta
            .modified()
            .ok()
            .and_then(|m| s.now.duration_since(m).ok())
            .is_none_or(|age| age < MIN_AGE);
        if young {
            continue;
        }
        out.push(dir);
    }
    out
}

/// `p` canonicalized, or as given when that fails (an executable that was deleted reads as
/// `<path> (deleted)` and still starts with its directory).
#[cfg(target_os = "linux")]
fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// The executables of the live processes this user can see.
#[cfg(target_os = "linux")]
pub fn live_exes() -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    rd.flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .bytes()
                .all(|b| b.is_ascii_digit())
        })
        .filter_map(|e| std::fs::read_link(e.path().join("exe")).ok())
        .collect()
}

/// Delete the stale extracts on the thread `appimage-extracts`, never holding up startup.
#[cfg(target_os = "linux")]
pub fn sweep_in_background() {
    let spawned = std::thread::Builder::new()
        .name("appimage-extracts".into())
        .spawn(|| {
            let tmp = std::env::temp_dir();
            let own = std::env::current_exe().ok();
            let in_use = live_exes();
            // SAFETY: getuid has no preconditions.
            let uid = unsafe { libc::getuid() };
            for dir in stale(&Scan {
                tmp: &tmp,
                uid,
                own_exe: own.as_deref(),
                in_use: &in_use,
                now: SystemTime::now(),
            }) {
                if let Err(e) = std::fs::remove_dir_all(&dir) {
                    crate::log!(
                        "WARN",
                        "xshell: cannot delete old extract {}: {e}",
                        dir.display()
                    );
                }
            }
        });
    if let Err(e) = spawned {
        crate::log!("WARN", "xshell: cannot clean up old extracts: {e}");
    }
}

#[cfg(not(target_os = "linux"))]
pub fn sweep_in_background() {}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt as _;

    fn extract(tmp: &Path, name: &str) -> PathBuf {
        let d = tmp.join(name);
        std::fs::create_dir_all(d.join("usr/bin")).unwrap();
        std::fs::write(d.join("usr/bin/xshell"), b"\x7fELF").unwrap();
        d
    }

    #[test]
    fn deletes_only_foreign_unused_old_ours() {
        let t = tempfile::tempdir().unwrap();
        let tmp = t.path();
        let uid = std::fs::metadata(tmp).unwrap().uid();
        let old = extract(tmp, "appimage_extracted_old");
        let own = extract(tmp, "appimage_extracted_own");
        let used = extract(tmp, "appimage_extracted_used");
        let fresh = extract(tmp, "appimage_extracted_fresh");
        let other_app = tmp.join("appimage_extracted_other");
        std::fs::create_dir_all(other_app.join("usr/bin")).unwrap();
        std::fs::write(other_app.join("usr/bin/something"), b"").unwrap();
        let not_extract = extract(tmp, "unrelated");
        std::os::unix::fs::symlink(&old, tmp.join("appimage_extracted_link")).unwrap();
        let own_exe = own.join("usr/bin/xshell");
        let in_use = vec![PathBuf::from(format!(
            "{} (deleted)",
            used.join("usr/bin/xshell").display()
        ))];
        // Every directory was made just now: "now" is 11 minutes later, except for `fresh`,
        // which is judged 1 minute after it was made.
        let later = SystemTime::now() + Duration::from_secs(11 * 60);
        let scan = |now, uid| {
            let mut v = stale(&Scan {
                tmp,
                uid,
                own_exe: Some(&own_exe),
                in_use: &in_use,
                now,
            });
            v.sort();
            v
        };
        let got = scan(later, uid);
        assert!(got.contains(&old));
        assert!(got.contains(&fresh), "old enough at 11 minutes");
        assert_eq!(got.len(), 2, "{got:?}");
        let soon = SystemTime::now() + Duration::from_secs(60);
        assert!(scan(soon, uid).is_empty(), "a fresh unused extract is kept");
        // Another user's extracts are never ours.
        assert!(scan(later, uid.wrapping_add(1)).is_empty());
        let _ = not_extract;
    }

    /// Amendment 15: TMPDIR is a symlink; `/proc/*/exe` names the real path. The extract in
    /// use is still kept, the unused old one still found (as a canonical path).
    #[test]
    fn symlinked_tmpdir_compares_canonical_paths() {
        let t = tempfile::tempdir().unwrap();
        let real = t.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = t.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let uid = std::fs::metadata(&real).unwrap().uid();
        let used = extract(&real, "appimage_extracted_used");
        let old = extract(&real, "appimage_extracted_old");
        let real_canon = std::fs::canonicalize(&real).unwrap();
        // As /proc reports it: the real path.
        let in_use = vec![std::fs::canonicalize(used.join("usr/bin/xshell")).unwrap()];
        // This process names its own extract with the link's spelling.
        extract(&real, "appimage_extracted_own");
        let own_exe = link.join("appimage_extracted_own/usr/bin/xshell");
        let got = stale(&Scan {
            tmp: &link,
            uid,
            own_exe: Some(&own_exe),
            in_use: &in_use,
            now: SystemTime::now() + Duration::from_secs(11 * 60),
        });
        assert_eq!(got, vec![real_canon.join("appimage_extracted_old")]);
        let _ = old;
    }
}
