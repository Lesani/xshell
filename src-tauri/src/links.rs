//! Opening links in this computer's browser: the ones a person Ctrl/Cmd+clicks in a Tab
//! (the `open_url` command) and the ones a program in a Terminal asks for through the
//! Daemon (`term.open-url`, #129). Both pass [`checked_url`] first; the opener never goes
//! through a shell (`xdg-open`/`open` with the URL as one argument, `ShellExecuteExW` on
//! Windows, where `cmd /c start` would read `&` and `^` in a URL).

use std::sync::Mutex;
use std::time::{Duration, Instant};
use xshell_protocol::link::checked_url;

/// Open `url` with this computer's default browser, if it is an http(s) link.
pub fn open_external(url: &str) -> Result<(), String> {
    let url = checked_url(url)?;
    #[cfg(target_os = "windows")]
    {
        open::that_detached(url).map_err(|e| format!("Failed to open url: {e}"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        #[cfg(target_os = "macos")]
        let mut cmd = std::process::Command::new("open");
        #[cfg(not(target_os = "macos"))]
        let mut cmd = std::process::Command::new("xdg-open");
        cmd.arg(url).stdin(std::process::Stdio::null());
        // A helper may print the link it was given, and a link can carry a login code.
        if crate::log::stderr_is_log() {
            cmd.stderr(std::process::Stdio::null());
        }
        cmd.spawn()
            .map(drop)
            .map_err(|e| format!("Failed to open url: {e}"))
    }
}

/// How many links programs may open in [`WINDOW`]: a login flow opens one, a runaway loop
/// in a Terminal must not flood the browser.
const BURST: usize = 5;
const WINDOW: Duration = Duration::from_secs(10);

/// The links programs in Terminals asked to open lately (pure: the caller passes the clock).
#[derive(Default)]
pub struct Limiter {
    recent: Vec<Instant>,
}

impl Limiter {
    /// Whether one more may open at `now`; counts it if so.
    pub fn admit(&mut self, now: Instant) -> bool {
        self.recent.retain(|t| now.duration_since(*t) < WINDOW);
        if self.recent.len() >= BURST {
            return false;
        }
        self.recent.push(now);
        true
    }
}

static HOST_LINKS: Mutex<Option<Limiter>> = Mutex::new(None);

/// `term.open-url` from Host `host`: the Daemon chose this Desktop because a person is
/// attending that Terminal here. Checked again and rate-limited before it opens.
pub fn open_from_host(host: &str, url: &str) {
    if let Err(e) = checked_url(url) {
        crate::log!("WARN", "xshell: a link from {host} was not opened: {e}");
        return;
    }
    let admitted = HOST_LINKS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get_or_insert_with(Limiter::default)
        .admit(Instant::now());
    if !admitted {
        crate::log!(
            "WARN",
            "xshell: a link from {host} was not opened: too many links at once"
        );
        return;
    }
    if let Err(e) = open_external(url) {
        crate::log!("WARN", "xshell: a link from {host} was not opened: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_http_links_reach_the_opener() {
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://example.com/a b",
            "ms-settings:",
            "https://example.com/\"&calc",
        ] {
            assert!(open_external(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_burst_of_links_is_cut() {
        let t0 = Instant::now();
        let mut l = Limiter::default();
        for _ in 0..BURST {
            assert!(l.admit(t0));
        }
        assert!(!l.admit(t0 + Duration::from_secs(1)));
        // The window moves on.
        assert!(l.admit(t0 + WINDOW));
    }
}
