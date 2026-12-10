//! Whether the Desktop window is the user's active window (the "foreground" of
//! `src/tabs/useDesktopForeground.ts`).
//!
//! Windows: tao answers `is_focused` with `is_active && is_focused`, where `is_focused` follows
//! `WM_SETFOCUS`/`WM_KILLFOCUS` of the top-level window only (tao 0.37
//! `platform_impl/windows/window_state.rs` `has_active_focus`). The keyboard focus of the app
//! lives in the WebView2 child window, so the top-level window can be the active one and still
//! answer false: after a start, until the window has been deactivated and activated again
//! (measured on the Windows test VM with 1.6.0-rjw.15.dev.2612082355). Windows itself knows the
//! answer: the foreground window. It is ours when it is our window or a window inside it or
//! owned by it (a dialog such as our file picker: the user is at xshell). A locked session or
//! the secure desktop (UAC) has no foreground window of ours (`GetForegroundWindow` answers
//! null or a window of another process), so the answer is false there.
//!
//! Elsewhere the answer is the one the window API gives (`isFocused` and not `isMinimized`).

/// The foreground window belongs to our window: it is our window, its root (a child of ours)
/// or its root owner (a window owned by ours). `None`: no foreground window, never ours.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn foreground_is_ours(
    foreground: Option<usize>,
    ours: usize,
    root: impl Fn(usize) -> usize,
    root_owner: impl Fn(usize) -> usize,
) -> bool {
    match foreground {
        None => false,
        Some(_) if ours == 0 => false,
        Some(fg) => fg == ours || root(fg) == ours || root_owner(fg) == ours,
    }
}

/// True when this window is the user's active window and is not minimized. Errors answer
/// false in the app (the hook is conservative).
#[tauri::command]
pub async fn window_foreground(window: tauri::Window) -> Result<bool, String> {
    #[cfg(windows)]
    {
        let hwnd = window.hwnd().map_err(|e| e.to_string())?;
        Ok(win::foreground(hwnd.0 as usize))
    }
    #[cfg(not(windows))]
    {
        let focused = window.is_focused().map_err(|e| e.to_string())?;
        let minimized = window.is_minimized().map_err(|e| e.to_string())?;
        Ok(focused && !minimized)
    }
}

#[cfg(windows)]
mod win {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetForegroundWindow, IsIconic, IsWindowVisible, GA_ROOT, GA_ROOTOWNER,
    };

    fn ancestor(h: usize, flag: u32) -> usize {
        unsafe { GetAncestor(h as HWND, flag) as usize }
    }

    pub(super) fn foreground(ours: usize) -> bool {
        if ours == 0 {
            return false;
        }
        let h = ours as HWND;
        if unsafe { IsIconic(h) } != 0 || unsafe { IsWindowVisible(h) } == 0 {
            return false;
        }
        let fg = unsafe { GetForegroundWindow() } as usize;
        super::foreground_is_ours(
            (fg != 0).then_some(fg),
            ours,
            |w| ancestor(w, GA_ROOT),
            |w| ancestor(w, GA_ROOTOWNER),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::foreground_is_ours;

    const OURS: usize = 0x10;
    const CHILD: usize = 0x11; // root: OURS
    const DIALOG: usize = 0x12; // owned by OURS
    const OTHER: usize = 0x20;
    const OTHER_DIALOG: usize = 0x21; // owned by OTHER

    fn root(h: usize) -> usize {
        if h == CHILD {
            OURS
        } else {
            h
        }
    }
    fn root_owner(h: usize) -> usize {
        match h {
            CHILD | DIALOG => OURS,
            OTHER_DIALOG => OTHER,
            h => h,
        }
    }

    #[test]
    fn our_window_its_children_and_owned_windows_are_ours() {
        for fg in [OURS, CHILD, DIALOG] {
            assert!(
                foreground_is_ours(Some(fg), OURS, root, root_owner),
                "{fg:#x}"
            );
        }
    }

    #[test]
    fn another_window_or_none_is_not_ours() {
        for fg in [Some(OTHER), Some(OTHER_DIALOG), None] {
            assert!(!foreground_is_ours(fg, OURS, root, root_owner), "{fg:?}");
        }
        // No window of ours (handle 0) is never the foreground.
        assert!(!foreground_is_ours(Some(0), 0, |_| 0, |_| 0));
    }
}
