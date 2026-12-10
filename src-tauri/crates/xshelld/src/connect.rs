//! `xshelld connect`: a binary stdio bridge to the Daemon; diagnostics go to stderr.
//! Unix starts the always-on Daemon when none runs (ADR-0017); a `gui-bound` mode marker
//! with nothing listening is stale (its Desktop is gone) and no longer stops it. The socket
//! is the one the Daemon of this home recorded, whatever this process's `XDG_RUNTIME_DIR`.
//! Windows attaches only to the existing GUI-bound Daemon (ADR-0013), and fully
//! disconnects on either direction ending: Windows pipes have no half-close.

use crate::cli::Opts;
use crate::paths::Paths;

mod hello_gate;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::run_connect;

#[cfg(unix)]
pub use unix::run_connect;

#[cfg(unix)]
mod unix {
    use super::*;
    use crate::paths::{check_socket_path_len, live_socket_at};
    use std::io::{self, Read, Write};
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    const SPAWN_WAIT: Duration = Duration::from_secs(10);

    pub fn run_connect(opts: &Opts, paths: &Paths) -> i32 {
        match connect_or_spawn(paths, opts) {
            Ok(sock) => bridge(sock),
            Err(Refused::Io(e)) => {
                eprintln!("xshelld: {e}");
                1
            }
        }
    }

    enum Refused {
        Io(io::Error),
    }

    impl From<io::Error> for Refused {
        fn from(e: io::Error) -> Self {
            Refused::Io(e)
        }
    }

    /// The socket to dial: the live Daemon's (A2) unless `--socket` / `XSHELLD_SOCKET` names one.
    fn target(paths: &Paths, opts: &Opts) -> std::path::PathBuf {
        if opts.socket.is_some() {
            return paths.socket.clone();
        }
        live_socket_at(&paths.endpoint, &paths.socket)
    }

    fn connect_or_spawn(paths: &Paths, opts: &Opts) -> Result<UnixStream, Refused> {
        let socket = target(paths, opts);
        check_socket_path_len(&socket)?;
        match UnixStream::connect(&socket) {
            Ok(s) => return Ok(s),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) => {}
            Err(e) => return Err(e.into()),
        }
        let mut child = Reaped(Some(spawn_detached_serve(paths, opts)?));
        let deadline = Instant::now() + SPAWN_WAIT;
        let mut delay = Duration::from_millis(10);
        let mut lost_race = false;
        loop {
            if let Ok(s) = UnixStream::connect(target(paths, opts)) {
                return Ok(s);
            }
            if !lost_race {
                if let Some(st) = child.try_wait()? {
                    child.0 = None; // reaped
                                    // 3: another `serve` won the lock; it will be listening shortly.
                    if st.code() == Some(3) {
                        lost_race = true;
                    } else {
                        return Err(io::Error::other(format!(
                            "xshelld serve exited with {st}; see {}",
                            paths.log.display()
                        ))
                        .into());
                    }
                }
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "xshelld serve did not start listening within {SPAWN_WAIT:?}; see {}",
                        paths.log.display()
                    ),
                )
                .into());
            }
            std::thread::sleep(delay);
            delay = (delay * 2).min(Duration::from_millis(200));
        }
    }

    /// A spawned `serve`, reaped whatever path we leave by: on drop an unreaped child is handed
    /// to a thread that waits for it, so a racer that lost the lock (exit 3) never lingers as a
    /// zombie for the lifetime of the bridge. The winner is waited for too, harmlessly: the
    /// thread just blocks until `connect` itself exits.
    struct Reaped(Option<Child>);

    impl Reaped {
        fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
            match &mut self.0 {
                Some(c) => c.try_wait(),
                None => Ok(None),
            }
        }
    }

    impl Drop for Reaped {
        fn drop(&mut self) {
            if let Some(mut c) = self.0.take() {
                if let Ok(None) = c.try_wait() {
                    let _ =
                        std::thread::Builder::new()
                            .name("reap-serve".into())
                            .spawn(move || {
                                let _ = c.wait();
                            });
                }
            }
        }
    }

    /// The binary `serve` starts from: the build the Host's `selected` record names, when it
    /// is a valid install and not of an older version than this one (#49); else this binary.
    fn serve_binary(paths: &Paths) -> io::Result<std::path::PathBuf> {
        match xshell_core::server::resolve_selected(&paths.server_root, env!("CARGO_PKG_VERSION")) {
            Some(p) => Ok(p),
            None => std::env::current_exe(),
        }
    }

    fn spawn_detached_serve(paths: &Paths, opts: &Opts) -> io::Result<Child> {
        let mut log = crate::log::open_log(&paths.log)?;
        let exe = serve_binary(paths)?;
        let _ = writeln!(log, "connect: starting {}", exe.display());
        let mut cmd = Command::new(exe);
        cmd.arg("serve");
        if let Some(h) = &opts.home {
            cmd.arg("--home").arg(h);
        }
        if let Some(s) = &opts.socket {
            cmd.arg("--socket").arg(s);
        }
        if let Some(t) = opts.idle_timeout {
            cmd.arg("--idle-timeout-ms").arg(t.as_millis().to_string());
        }
        cmd.stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .current_dir("/");
        // A new session: the Daemon outlives this ssh session and its hangup.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn()
    }

    /// Copy stdin → socket and socket → stdout until the Daemon side closes.
    fn bridge(sock: UnixStream) -> i32 {
        let to_daemon = match sock.try_clone() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("xshelld: {e}");
                return 1;
            }
        };
        let _ = std::thread::Builder::new()
            .name("stdin".into())
            .spawn(move || {
                let mut to_daemon = to_daemon;
                let mut stdin = io::stdin().lock();
                let mut buf = vec![0u8; 64 * 1024];
                // The remote Desktop's hello: marked as bridged, or refused (review F6).
                let mut gate = super::hello_gate::HelloGate::default();
                loop {
                    match stdin.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => match gate.feed(&buf[..n]) {
                            Ok(fwd) => {
                                if to_daemon.write_all(&fwd).is_err() {
                                    break;
                                }
                            }
                            Err(refusal) => {
                                let mut out = io::stdout().lock();
                                let _ = out.write_all(&refusal).and_then(|_| out.flush());
                                eprintln!("xshelld: the agent surface is not served over SSH");
                                std::process::exit(1);
                            }
                        },
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
                let _ = to_daemon.shutdown(Shutdown::Write);
            });
        let mut from_daemon = sock;
        // Locked per chunk, not for good: the stdin side writes a refusal here too.
        let mut stdout = io::stdout();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match from_daemon.read(&mut buf) {
                Ok(0) => break,
                // Flush every chunk: stdout is line-buffered and frames rarely end in '\n'.
                Ok(n) => {
                    if stdout
                        .write_all(&buf[..n])
                        .and_then(|_| stdout.flush())
                        .is_err()
                    {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        0
    }
}
