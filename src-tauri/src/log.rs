//! The Desktop's diagnostics (Lesani/xshell#155) go to `~/.xshell/log/desktop.log` (the home
//! `dirs::home_dir` gives, so a test's `HOME` gets its own) as `<rfc3339> <LEVEL> <message>`
//! like the Daemon's `xshelld.log`: owner-only, rotated at 5 MiB into `desktop.log.1`
//! (`xshell_core::log_file`). The shared crates' diagnostics (`xshell_protocol::diag!`) come
//! here too, as `DIAG` lines.
//!
//! With a usable stderr (a terminal, the journal, a Windows console it was started from with
//! redirected output) every line also goes there, as before. Without one (on Windows a GUI
//! program started from Explorer has none; on Unix a stderr of `/dev/null` or closed) stderr
//! itself is pointed at the log, so even what
//! other code prints raw lands in it; our lines are then written once, to the file. A log
//! that cannot be opened leaves stderr only; it never stops the Desktop.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use xshell_core::log_file::LogFile;

static FILE: OnceLock<LogFile> = OnceLock::new();

/// `home/.xshell/log/desktop.log`.
pub fn path(home: &Path) -> PathBuf {
    home.join(".xshell").join("log").join("desktop.log")
}

#[doc(hidden)]
pub fn write(level: &str, msg: std::fmt::Arguments<'_>) {
    let line = xshell_core::log_file::line(level, msg);
    match FILE.get() {
        Some(f) if f.is_stderr() => f.write_line(&line),
        Some(f) => {
            to_stderr(&line);
            f.write_line(&line);
        }
        None => to_stderr(&line),
    }
}

/// One line, written on a thread of its own: waits for it at most `within`, so a stalled
/// log write cannot hold an exit that has a deadline.
pub fn write_within(level: &'static str, msg: String, within: std::time::Duration) {
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("log-line".into())
        .spawn(move || {
            write(level, format_args!("{msg}"));
            let _ = tx.send(());
        });
    if spawned.is_ok() {
        let _ = rx.recv_timeout(within);
    }
}

/// Whether this process's stderr is the log file: then a child that may print what it was
/// given (a browser helper echoing a login link) gets no stderr of ours.
pub fn stderr_is_log() -> bool {
    FILE.get().is_some_and(LogFile::is_stderr)
}

fn to_stderr(line: &str) {
    use std::io::Write;
    let _ = std::io::stderr().lock().write_all(line.as_bytes());
}

/// `log!("WARN", "xshell: …", …)`: one diagnostic line to stderr and the Desktop log.
#[macro_export]
macro_rules! log {
    ($level:literal, $($arg:tt)*) => {
        $crate::log::write($level, format_args!($($arg)*))
    };
}

/// Open the Desktop log (as stderr too when there is no usable one), take the shared crates'
/// diagnostics, log panics, and write the start line. Called once, as the app starts (not
/// for the command-line uses of the binary).
pub fn init() {
    let as_stderr = !xshell_core::log_file::stderr_usable();
    match dirs::home_dir() {
        Some(home) => {
            let p = path(&home);
            let limit = xshell_core::log_file::ROTATE_BYTES;
            let opened = if as_stderr {
                LogFile::open_as_stderr(&p, limit)
            } else {
                LogFile::open(&p, limit)
            };
            match opened {
                Ok(f) => {
                    let as_stderr = f.is_stderr();
                    if FILE.set(f).is_ok() && as_stderr {
                        // What reaches the file through stderr only counts towards rotation
                        // here and at our next line.
                        let _ = std::thread::Builder::new()
                            .name("log-rotation".into())
                            .spawn(|| loop {
                                std::thread::sleep(std::time::Duration::from_secs(60));
                                if let Some(f) = FILE.get() {
                                    f.maintain();
                                }
                            });
                    }
                }
                Err(e) => {
                    crate::log!("WARN", "xshell: no log file {}: {e}", p.display())
                }
            }
        }
        None => crate::log!("WARN", "xshell: no log file: no home directory"),
    }
    xshell_protocol::diag::set_sink(|msg| write("DIAG", msg));
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let line = xshell_core::log_file::line("ERROR", format_args!("xshell: panic: {info}"));
        match FILE.get() {
            // stderr is the log: the default hook would write the panic a second time.
            Some(f) if f.is_stderr() => f.write_line(&line),
            // The file only: the default hook prints the panic to stderr itself.
            Some(f) => {
                f.write_line(&line);
                previous(info);
            }
            None => previous(info),
        }
    }));
    crate::log!("INFO", "{}", start_line());
}

/// `xshell <version> (build <commit>) on <os>/<arch> started, pid <pid>`.
fn start_line() -> String {
    let build = match &*crate::build_id::BUILD {
        Some(b) => b.display(),
        None => "unknown".into(),
    };
    format!(
        "xshell {} (build {build}) on {}/{} started, pid {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::process::id()
    )
}

/// The last line of every orderly exit, `why` its cause: `xshell <version> exiting (<why>),
/// pid <pid>`.
pub fn exit_line(why: &str) -> String {
    format!(
        "xshell {} exiting ({why}), pid {}",
        env!("CARGO_PKG_VERSION"),
        std::process::id()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_is_under_the_home() {
        assert_eq!(
            path(Path::new("/h")),
            Path::new("/h")
                .join(".xshell")
                .join("log")
                .join("desktop.log")
        );
    }

    #[test]
    fn the_start_line_names_version_build_and_os() {
        let l = start_line();
        assert!(l.starts_with(&format!("xshell {} (build ", env!("CARGO_PKG_VERSION"))));
        assert!(l.contains(std::env::consts::OS), "{l}");
    }

    #[test]
    fn the_exit_line_names_version_cause_and_pid() {
        assert_eq!(
            exit_line("logoff"),
            format!(
                "xshell {} exiting (logoff), pid {}",
                env!("CARGO_PKG_VERSION"),
                std::process::id()
            )
        );
    }
}
