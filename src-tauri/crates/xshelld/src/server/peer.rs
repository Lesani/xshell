//! Who is at the other end of a local-socket connection (amendment 14 of the slice 2 plan).
//!
//! The socket carries this machine's own Desktop and the SSH bridge `xshelld connect`, which
//! relays a remote Desktop. A bridged connection is treated like a Relay peer for updates:
//! staging and selecting a build need a kept signature that verifies, and only a strictly
//! newer version. The bridge is recognized by the process at the other end, not by anything
//! it says: a connection from an `xshelld` executable (any version, also one from before the
//! bridge was told apart) is bridged, and so is one whose process cannot be identified (the
//! safe default). Only an identified process that is not `xshelld` (the Desktop, a test) is
//! this machine's own and exempt.

use super::transport::Stream;
use std::path::Path;

/// Whether the connection `sock` comes through the SSH bridge (or from a process that
/// cannot be identified).
pub(crate) fn bridged(sock: &Stream) -> bool {
    match peer_exe(sock) {
        Some(exe) => is_xshelld(&exe),
        None => true,
    }
}

/// `xshelld`, `xshelld.exe`, an install's `xshelld` or a staged `.xshelld.stage-…`: an
/// executable whose name starts with `xshelld` (case-insensitive on Windows).
pub(crate) fn is_xshelld(exe: &Path) -> bool {
    exe.file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .is_some_and(|n| n.trim_start_matches('.').starts_with("xshelld"))
}

/// The peer process of a local-socket connection: its pid and uid (`SO_PEERCRED`).
#[cfg(target_os = "linux")]
pub(crate) fn peer_cred(sock: &Stream) -> Option<(i32, u32)> {
    use std::os::unix::io::AsRawFd;
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let r = unsafe {
        libc::getsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    (r == 0 && cred.pid > 0).then_some((cred.pid, cred.uid))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn peer_cred(_sock: &Stream) -> Option<(i32, u32)> {
    None
}

#[cfg(target_os = "linux")]
fn peer_exe(sock: &Stream) -> Option<std::path::PathBuf> {
    use std::os::unix::io::AsRawFd;
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let r = unsafe {
        libc::getsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    if r != 0 || cred.pid <= 0 {
        return None;
    }
    std::fs::read_link(format!("/proc/{}/exe", cred.pid)).ok()
}

/// Off Linux and Windows nothing stages builds over a link; the peer stays unidentified.
#[cfg(all(unix, not(target_os = "linux")))]
fn peer_exe(_sock: &Stream) -> Option<std::path::PathBuf> {
    None
}

#[cfg(windows)]
fn peer_exe(sock: &Stream) -> Option<std::path::PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    let pid = sock.client_process_id().ok()?;
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len);
        CloseHandle(h);
        if ok == 0 {
            return None;
        }
        buf.truncate(len as usize);
        Some(std::ffi::OsString::from_wide(&buf).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xshelld_names() {
        for yes in [
            "/usr/bin/xshelld",
            "/h/.xshell/server/1.6.0+abc/xshelld",
            "C:/x/XSHELLD.EXE",
            "/h/.xshell/server/d/.xshelld.stage-1.part",
        ] {
            assert!(is_xshelld(Path::new(yes)), "{yes}");
        }
        for no in [
            "/opt/xshell/xshell",
            "/x/xshell.AppImage",
            "/t/ring_update-abc",
        ] {
            assert!(!is_xshelld(Path::new(no)), "{no}");
        }
    }

    /// The peer is this test process: bridged exactly when its executable is named like
    /// an `xshelld` (this crate's unit tests run as `xshelld-<hash>`).
    #[cfg(target_os = "linux")]
    #[test]
    fn peer_is_identified_by_its_executable() {
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        let me = std::env::current_exe().unwrap();
        assert_eq!(peer_exe(&a).as_deref(), Some(me.as_path()));
        assert_eq!(bridged(&a), is_xshelld(&me));
    }
}
