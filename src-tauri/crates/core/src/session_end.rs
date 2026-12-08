//! Windows: the end of the user's session (logoff) or of the machine (shutdown), for the
//! Desktop and its Daemon (Lesani/xshell#160).
//!
//! Windows tells a process with a window: `WM_QUERYENDSESSION` (may the session end?), then
//! `WM_ENDSESSION` (it ends, or not). Once `WM_ENDSESSION` has been answered, the process can
//! be ended at any moment. A console process hears `CTRL_LOGOFF_EVENT` and
//! `CTRL_SHUTDOWN_EVENT` only while it has not loaded `user32.dll`; the Daemon loads it
//! (through `shell32.dll`), so its console handler never heard either and Windows ended it
//! without its stop lines. [`watch`] gives a process a hidden top-level window of its own,
//! on a thread of its own, and calls its [`Handlers`] from there. A message-only window would
//! not do: Windows sends these messages to top-level windows only.
//!
//! Nothing here delays or refuses the end: the query is always answered yes, and the
//! handlers must keep within the few seconds Windows waits before it lists the process as
//! one that prevents signing out.

/// How the session ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEnd {
    /// The user signs out (`ENDSESSION_LOGOFF`).
    Logoff,
    /// The machine shuts down or restarts.
    Shutdown,
}

impl SessionEnd {
    /// From the `lParam` of `WM_QUERYENDSESSION` / `WM_ENDSESSION`.
    pub fn from_lparam(lparam: isize) -> Self {
        /// `ENDSESSION_LOGOFF`.
        const LOGOFF: usize = 0x8000_0000;
        if lparam as usize & LOGOFF != 0 {
            SessionEnd::Logoff
        } else {
            SessionEnd::Shutdown
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SessionEnd::Logoff => "logoff",
            SessionEnd::Shutdown => "shutdown",
        }
    }
}

/// What a process does at the end of the session. Called on the window's thread.
pub struct Handlers {
    /// `WM_QUERYENDSESSION`: the session may end soon. Answered yes after this returns; keep
    /// it short.
    pub query: Box<dyn Fn(SessionEnd) + Send + Sync>,
    /// `WM_ENDSESSION` with `FALSE`: someone refused, the session goes on.
    pub cancelled: Box<dyn Fn() + Send + Sync>,
    /// `WM_ENDSESSION` with `TRUE`: the session ends. Windows may end the process once this
    /// returns, so the orderly exit happens in here, within about four seconds.
    pub ending: Box<dyn Fn(SessionEnd) + Send + Sync>,
}

#[cfg(windows)]
pub use win::watch;

#[cfg(windows)]
#[doc(hidden)]
pub use win::window_for_tests;

#[cfg(windows)]
mod win {
    use super::{Handlers, SessionEnd};
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW,
        TranslateMessage, MSG, WM_ENDSESSION, WM_QUERYENDSESSION, WNDCLASSW,
    };

    static HANDLERS: OnceLock<Handlers> = OnceLock::new();
    static WINDOW: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match (msg, HANDLERS.get()) {
            (WM_QUERYENDSESSION, Some(h)) => {
                (h.query)(SessionEnd::from_lparam(lp));
                1
            }
            (WM_ENDSESSION, Some(h)) => {
                if wp != 0 {
                    (h.ending)(SessionEnd::from_lparam(lp));
                } else {
                    (h.cancelled)();
                }
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        }
    }

    /// Start watching for the end of the session: a hidden window on a thread of its own.
    /// Returns once the window exists. Once per process.
    pub fn watch(handlers: Handlers) -> io::Result<()> {
        if HANDLERS.set(handlers).is_err() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "the session end is watched already",
            ));
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("session-end".into())
            .spawn(move || {
                let class: Vec<u16> = "xshell-session-end".encode_utf16().chain(Some(0)).collect();
                let title: [u16; 1] = [0];
                let module = unsafe { GetModuleHandleW(std::ptr::null()) };
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(proc),
                    hInstance: module,
                    lpszClassName: class.as_ptr(),
                    ..unsafe { std::mem::zeroed() }
                };
                if unsafe { RegisterClassW(&wc) } == 0 {
                    let _ = tx.send(Err(io::Error::last_os_error()));
                    return;
                }
                // Top-level (no parent), never shown.
                let hwnd = unsafe {
                    CreateWindowExW(
                        0,
                        class.as_ptr(),
                        title.as_ptr(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        module,
                        std::ptr::null(),
                    )
                };
                if hwnd.is_null() {
                    let _ = tx.send(Err(io::Error::last_os_error()));
                    return;
                }
                WINDOW.store(hwnd as usize, Ordering::SeqCst);
                let _ = tx.send(Ok(()));
                let mut msg: MSG = unsafe { std::mem::zeroed() };
                while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
                    unsafe {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            })?;
        rx.recv()
            .map_err(|_| io::Error::other("the session-end thread is gone"))?
    }

    /// The hidden window [`watch`] made (a raw `HWND`), so a test can send it the messages.
    pub fn window_for_tests() -> usize {
        WINDOW.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logoff_flag_tells_logoff_from_shutdown() {
        assert_eq!(SessionEnd::from_lparam(0), SessionEnd::Shutdown);
        assert_eq!(SessionEnd::from_lparam(0x8000_0000), SessionEnd::Logoff);
        // ENDSESSION_LOGOFF together with ENDSESSION_CRITICAL (0x40000000).
        assert_eq!(SessionEnd::from_lparam(0xC000_0000), SessionEnd::Logoff);
        assert_eq!(SessionEnd::from_lparam(1), SessionEnd::Shutdown);
        assert_eq!(SessionEnd::Logoff.as_str(), "logoff");
    }

    /// The hidden window answers the query yes and calls the handlers in order.
    #[cfg(windows)]
    #[test]
    fn the_hidden_window_hears_query_cancel_and_end() {
        use std::sync::{Arc, Mutex};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SendMessageW, WM_ENDSESSION, WM_QUERYENDSESSION,
        };
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let (a, b, c) = (seen.clone(), seen.clone(), seen.clone());
        watch(Handlers {
            query: Box::new(move |k| a.lock().unwrap().push(format!("query {}", k.as_str()))),
            cancelled: Box::new(move || b.lock().unwrap().push("cancelled".into())),
            ending: Box::new(move |k| c.lock().unwrap().push(format!("ending {}", k.as_str()))),
        })
        .unwrap();
        let hwnd = window_for_tests() as windows_sys::Win32::Foundation::HWND;
        assert!(!hwnd.is_null());
        let send = |m, w, l| unsafe { SendMessageW(hwnd, m, w, l) };
        assert_eq!(send(WM_QUERYENDSESSION, 0, 0x8000_0000), 1);
        send(WM_ENDSESSION, 0, 0x8000_0000);
        assert_eq!(send(WM_QUERYENDSESSION, 0, 0), 1);
        send(WM_ENDSESSION, 1, 0);
        assert_eq!(
            *seen.lock().unwrap(),
            [
                "query logoff",
                "cancelled",
                "query shutdown",
                "ending shutdown"
            ]
        );
        assert!(watch(Handlers {
            query: Box::new(|_| {}),
            cancelled: Box::new(|| {}),
            ending: Box::new(|_| {}),
        })
        .is_err());
    }
}
