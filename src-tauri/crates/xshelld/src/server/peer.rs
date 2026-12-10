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

/// The pid of the process at the other end of a local-socket connection, whatever it is:
/// `SO_PEERCRED` on Linux, `LOCAL_PEERPID` on macOS, the pipe's client on Windows.
pub(crate) fn peer_pid(sock: &Stream) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        peer_cred(sock).and_then(|(p, _)| u32::try_from(p).ok())
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::io::AsRawFd;
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        let r = unsafe {
            libc::getsockopt(
                sock.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                &mut pid as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        (r == 0 && pid > 0).then_some(pid as u32)
    }
    #[cfg(windows)]
    {
        sock.client_process_id().ok()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = sock;
        None
    }
}

/// Whether process `pid` is `xshelld ctl` or `xshelld mcp` (ADR-0023): an `xshelld`
/// executable whose first argument is that subcommand. Such a process reaches the socket as
/// a bridged one, but is not the SSH bridge (`xshelld connect`), which may carry a remote
/// client: only these two may use the agent surface from an `xshelld` executable.
pub(crate) fn is_surface_client(pid: u32) -> bool {
    match process_args(pid) {
        Some(args) if args.len() >= 2 => {
            is_xshelld(Path::new(&args[0])) && matches!(args[1].as_str(), "ctl" | "mcp")
        }
        _ => false,
    }
}

/// The first arguments of process `pid` (`argv[0]`, `argv[1]`): enough to tell its
/// subcommand.
#[cfg(target_os = "linux")]
fn process_args(pid: u32) -> Option<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let mut args: Vec<String> = raw
        .split(|b| *b == 0)
        .take(2)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    // The executable itself, not what it calls itself.
    *args.first_mut()? = exe.to_string_lossy().into_owned();
    Some(args)
}

#[cfg(target_os = "macos")]
fn process_args(pid: u32) -> Option<Vec<String>> {
    // KERN_PROCARGS2: argc (i32), the executable path, padding NULs, then argv.
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut size: libc::size_t = 0;
    let r = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 || size < 4 {
        return None;
    }
    let mut buf = vec![0u8; size];
    let r = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr() as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 || size < 4 {
        return None;
    }
    buf.truncate(size);
    let argc = i32::from_ne_bytes(buf[..4].try_into().ok()?);
    let rest = &buf[4..];
    let end = rest.iter().position(|b| *b == 0)?;
    let exe = String::from_utf8_lossy(&rest[..end]).into_owned();
    let mut argv = rest[end..]
        .split(|b| *b == 0)
        .filter(|a| !a.is_empty())
        .map(|a| String::from_utf8_lossy(a).into_owned());
    let mut args = vec![exe];
    if argc >= 2 {
        argv.next()?;
        args.push(argv.next()?);
    }
    Some(args)
}

#[cfg(windows)]
fn process_args(pid: u32) -> Option<Vec<String>> {
    use windows_sys::Wdk::System::Threading::{
        NtQueryInformationProcess, ProcessCommandLineInformation,
    };
    use windows_sys::Win32::Foundation::{CloseHandle, UNICODE_STRING};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut name = vec![0u16; 32768];
        let mut len = name.len() as u32;
        let named = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, name.as_mut_ptr(), &mut len);
        // A UNICODE_STRING and its characters, 8-byte aligned.
        let mut buf = vec![0u64; 8192];
        let mut got = 0u32;
        let status = NtQueryInformationProcess(
            h,
            ProcessCommandLineInformation,
            buf.as_mut_ptr() as *mut core::ffi::c_void,
            (buf.len() * 8) as u32,
            &mut got,
        );
        CloseHandle(h);
        if named == 0 || status < 0 {
            return None;
        }
        name.truncate(len as usize);
        let us = &*(buf.as_ptr() as *const UNICODE_STRING);
        if us.Buffer.is_null() {
            return None;
        }
        let line = std::slice::from_raw_parts(us.Buffer, (us.Length / 2) as usize);
        let line = String::from_utf16_lossy(line);
        let mut args = vec![String::from_utf16_lossy(&name)];
        args.extend(windows_args(&line).into_iter().skip(1).take(1));
        Some(args)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn process_args(_pid: u32) -> Option<Vec<String>> {
    None
}

/// The arguments of a Windows command line, split the way the C runtime does for the cases
/// that matter here (quotes; backslashes before a quote).
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_args(line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let (mut quoted, mut any) = (false, false);
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let mut n = 1;
                while chars.peek() == Some(&'\\') {
                    chars.next();
                    n += 1;
                }
                if chars.peek() == Some(&'"') {
                    cur.extend(std::iter::repeat_n('\\', n / 2));
                    if n % 2 == 1 {
                        cur.push('"');
                        chars.next();
                    }
                } else {
                    cur.extend(std::iter::repeat_n('\\', n));
                }
                any = true;
            }
            '"' => {
                quoted = !quoted;
                any = true;
            }
            ' ' | '\t' if !quoted => {
                if any {
                    args.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        args.push(cur);
    }
    args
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

    #[test]
    fn windows_command_lines_split_like_the_runtime() {
        assert_eq!(
            windows_args(r#""C:\Program Files\xshell\xshelld.exe" ctl send"#),
            vec![r"C:\Program Files\xshell\xshelld.exe", "ctl", "send"]
        );
        assert_eq!(windows_args(r#"a  "b c"  d"#), vec!["a", "b c", "d"]);
        assert_eq!(windows_args(r#"a \"b"#), vec!["a", "\"b"]);
        assert_eq!(windows_args(r#"a "" b"#), vec!["a", "", "b"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_test_process_is_no_surface_client() {
        assert!(!is_surface_client(std::process::id()));
        assert!(process_args(std::process::id()).is_some_and(|a| !a.is_empty()));
    }
}
