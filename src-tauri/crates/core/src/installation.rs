//! The Windows Desktop's registered installation (Lesani/xshell#137, slice 5): what the NSIS
//! installer wrote to `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\<product>`
//! (`InstallLocation`, `DisplayVersion`). Only the registered installation updates itself and
//! takes machine updates (amendment 9); its installed version is the one a newer update must
//! exceed (amendment 7). The decisions are plain functions, tested on every platform; only
//! [`registered`] reads the registry.

use std::path::Path;

/// What the installer registered for this user.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Installation {
    /// `InstallLocation`: the folder `xshell.exe` was installed into.
    pub location: Option<String>,
    /// `DisplayVersion`: the version installed there.
    pub version: Option<String>,
}

/// The uninstall key of `product` (the bundle's product name, `xshell`).
pub fn uninstall_key(product: &str) -> String {
    format!("Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{product}")
}

/// A Windows path in a comparable form: no surrounding quotes, no `\\?\` prefix,
/// backslashes, no trailing separator, ASCII lowercase (NTFS names are case-insensitive).
pub fn normalize(path: &str) -> String {
    let p = path.trim().trim_matches('"');
    let p = p.strip_prefix(r"\\?\").unwrap_or(p);
    let mut p = p.replace('/', "\\");
    while p.len() > 3 && p.ends_with('\\') {
        p.pop();
    }
    p.to_ascii_lowercase()
}

/// Whether the running executable `exe` is the registered installation's: its folder is
/// `InstallLocation`. A copied or zip-installed `xshell.exe` elsewhere is not.
pub fn is_registered_exe(exe: &Path, installation: &Installation) -> bool {
    let (Some(dir), Some(location)) = (exe.parent(), installation.location.as_deref()) else {
        return false;
    };
    let location = normalize(location);
    !location.is_empty() && normalize(&dir.to_string_lossy()) == location
}

/// The installed version, when the registry names a valid one.
pub fn installed_version(installation: &Installation) -> Option<semver::Version> {
    semver::Version::parse(installation.version.as_deref()?.trim()).ok()
}

/// Read what the installer registered for `product` (current user only).
#[cfg(windows)]
pub fn registered(product: &str) -> std::io::Result<Installation> {
    let key = uninstall_key(product);
    Ok(Installation {
        location: read_string(&key, "InstallLocation")?,
        version: read_string(&key, "DisplayVersion")?,
    })
}

/// A `REG_SZ` value under `HKCU\<key>`; `None` when the key or value is missing.
#[cfg(windows)]
fn read_string(key: &str, value: &str) -> std::io::Result<Option<String>> {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (k, v) = (wide(key), wide(value));
    let mut len: u32 = 0;
    // SAFETY: valid NUL-terminated strings; a null buffer asks for the size only.
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            k.as_ptr(),
            v.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut len,
        )
    };
    if r == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if r != ERROR_SUCCESS {
        return Err(std::io::Error::from_raw_os_error(r as i32));
    }
    let mut buf = vec![0u16; (len as usize).div_ceil(2) + 1];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: `buf` holds `len` bytes.
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            k.as_ptr(),
            v.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if r == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if r != ERROR_SUCCESS {
        return Err(std::io::Error::from_raw_os_error(r as i32));
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Ok(Some(String::from_utf16_lossy(&buf[..n])))
}

/// A process as an installer attempt records it (amendment 19): its id and its creation
/// time, so a later reuse of the id is not taken for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessId {
    pub pid: u32,
    /// The creation time (Windows FILETIME, 100 ns since 1601).
    pub started: u64,
}

/// The identity of running process `pid` (`None`: gone, or not ours to query).
#[cfg(windows)]
pub fn process_identity(pid: u32) -> Option<ProcessId> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: a plain query; the handle is closed below.
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        return None;
    }
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    let mut code: u32 = 0;
    // SAFETY: `h` is a valid process handle; the out pointers live for the calls.
    let ok = unsafe {
        GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user) != 0
            && GetExitCodeProcess(h, &mut code) != 0
    };
    // SAFETY: `h` was opened above.
    unsafe { CloseHandle(h) };
    (ok && code == STILL_ACTIVE as u32).then(|| ProcessId {
        pid,
        started: (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime),
    })
}

/// Elsewhere there is no installer process to look at.
#[cfg(not(windows))]
pub fn process_identity(_pid: u32) -> Option<ProcessId> {
    None
}

/// Whether the process recorded as `id` still runs: the same id with the same creation time.
pub fn process_alive(id: ProcessId) -> bool {
    process_identity(id.pid) == Some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inst(location: Option<&str>, version: Option<&str>) -> Installation {
        Installation {
            location: location.map(str::to_string),
            version: version.map(str::to_string),
        }
    }

    #[test]
    fn paths_compare_without_case_quotes_prefix_or_trailing_separator() {
        assert_eq!(
            normalize(r#""C:\Users\Me\AppData\Local\xshell\""#),
            r"c:\users\me\appdata\local\xshell"
        );
        assert_eq!(normalize(r"\\?\C:/Users/me/xshell"), r"c:\users\me\xshell");
        assert_eq!(normalize(r"C:\"), r"c:\");
    }

    #[test]
    fn only_the_registered_folder_is_the_installation() {
        let i = inst(Some(r"C:\Users\Me\AppData\Local\xshell"), Some("1.7.0"));
        // `Path` splits on `/` everywhere, `\` on Windows only: build the exe path so its
        // parent is the folder on every platform.
        let exe = |dir: &str| Path::new(dir).join("xshell.exe");
        let sep = if cfg!(windows) { r"\" } else { "/" };
        let dir = r"C:\Users\Me\AppData\Local\xshell".replace('\\', sep);
        if cfg!(windows) {
            assert!(is_registered_exe(&exe(&dir), &i));
            assert!(is_registered_exe(&exe(&dir.to_uppercase()), &i));
        }
        assert!(!is_registered_exe(
            &exe(r"C:\Users\Me\Downloads\xshell"),
            &i
        ));
        assert!(!is_registered_exe(&exe(&dir), &inst(None, Some("1.7.0"))));
        assert!(!is_registered_exe(&exe(&dir), &inst(Some("  "), None)));
        assert!(!is_registered_exe(Path::new("xshell.exe"), &i));
    }

    #[cfg(not(windows))]
    #[test]
    fn registered_folder_matches_on_unix_spelled_paths() {
        let i = inst(Some("/opt/xshell/"), None);
        assert!(is_registered_exe(Path::new("/opt/xshell/xshell.exe"), &i));
        assert!(is_registered_exe(Path::new("/OPT/xshell/xshell.exe"), &i));
        assert!(!is_registered_exe(Path::new("/opt/xshell2/xshell.exe"), &i));
    }

    #[test]
    fn installed_version_parses_display_version() {
        assert_eq!(
            installed_version(&inst(None, Some(" 1.7.0-rjw.15 "))),
            Some(semver::Version::parse("1.7.0-rjw.15").unwrap())
        );
        assert_eq!(installed_version(&inst(None, Some("1.7"))), None);
        assert_eq!(installed_version(&inst(None, None)), None);
        assert_eq!(
            uninstall_key("xshell"),
            r"Software\Microsoft\Windows\CurrentVersion\Uninstall\xshell"
        );
    }
}
