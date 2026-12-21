//! `xshelld`, the Remote Host Daemon: serves one Host's Terminals and Host-side commands to
//! any number of Desktops over a per-user Unix socket, or on Windows over a per-user named
//! pipe. On Windows only xshell starts it (`serve --gui-bound`, ADR-0005); Persistent
//! `serve` is Unix only; Windows `connect` attaches to the existing GUI-bound Daemon.

pub mod agent_client;
pub mod build_id;
pub mod cli;
pub mod connect;
pub mod console_mode;
pub mod ctl;
pub mod env;
pub mod job_exec;
mod latest;
pub mod log;
pub mod maintenance;
pub mod mcp;
pub mod pair;
pub mod paths;
pub mod server;
#[cfg(unix)]
pub mod service;
pub mod stage;
pub mod upgrade;

use cli::Command;
use std::path::PathBuf;

/// The Daemon socket of this user, from the environment (`XSHELLD_HOME`, `XSHELLD_SOCKET`).
fn local_socket() -> Option<PathBuf> {
    let home = std::env::var_os("XSHELLD_HOME")
        .map(PathBuf::from)
        .or_else(dirs::home_dir);
    let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let sock = std::env::var_os("XSHELLD_SOCKET").map(PathBuf::from);
    home.map(|h| paths::resolve(&h, xdg.as_deref(), sock.as_deref()).socket)
}

/// Where `daemon.update-latest` asks for the latest release (overridden by `XSHELL_GET_URL`).
pub const GET_BASE_DEFAULT: &str = "https://get.xshell.sh";
/// The environment variable that overrides [`GET_BASE_DEFAULT`]: tests and end-to-end runs
/// point it at a local stub. Read in release builds too, since end-to-end runs use them.
pub const GET_URL_ENV: &str = "XSHELL_GET_URL";

/// Debug builds only: the environment variable whose value (a public key in the format of
/// `xshell_release::PUBLIC_KEY`) replaces the built-in update key, so tests sign with a
/// throwaway key the Daemons they start as processes accept. Release builds (every
/// published one) ignore it; `--version` reports the key in use (`updateKey`).
pub const TEST_UPDATE_KEY_ENV: &str = "XSHELL_TEST_UPDATE_PUBKEY";

/// The public key this Daemon verifies update signatures with (ADR-0022):
/// `xshell_release::PUBLIC_KEY`, or in a debug build [`TEST_UPDATE_KEY_ENV`] when set.
pub fn update_key() -> String {
    #[cfg(debug_assertions)]
    if let Some(k) = std::env::var(TEST_UPDATE_KEY_ENV)
        .ok()
        .filter(|k| !k.is_empty())
    {
        return k;
    }
    xshell_release::PUBLIC_KEY.to_string()
}

/// The `xshelld` binary: returns the process exit code.
pub fn main_entry() -> i32 {
    let cmd = match cli::parse(std::env::args_os().skip(1), &|k| std::env::var_os(k)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("xshelld: {e}\n\n{}", cli::USAGE);
            return 2;
        }
    };
    let (opts, serve) = match cmd {
        Command::Maintenance(opts) => return maintenance::run(opts),
        Command::UpgradeWatch(args) => return upgrade::watch_main(args),
        Command::SelfInstall(args) => return upgrade::self_install_main(args),
        #[cfg(unix)]
        Command::Service { action, opts } => return service::main(action, &opts),
        #[cfg(not(unix))]
        Command::Service { .. } => {
            eprintln!("xshelld: service is Linux and macOS only");
            return 1;
        }
        Command::StageBuild {
            dir,
            sha256,
            length,
            signature,
        } => {
            let home = std::env::var_os("XSHELLD_HOME")
                .map(PathBuf::from)
                .or_else(dirs::home_dir);
            let r = home
                .ok_or_else(|| "cannot determine home".to_string())
                .and_then(|h| {
                    stage::stage(
                        &h,
                        &dir,
                        &sha256,
                        length,
                        signature.as_deref(),
                        &mut std::io::stdin().lock(),
                    )
                    .map_err(|e| e.to_string())
                });
            return match r {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("xshelld: {e}");
                    1
                }
            };
        }
        Command::TerminalLicenses => {
            print!(
                "{}",
                concat!(
                    "libghostty-vt 1.1.0\n",
                    include_str!("../notices/Ghostty.txt"),
                    "\nZig\n",
                    include_str!("../notices/Zig.txt"),
                    "\nHighway\n",
                    include_str!("../notices/Highway.txt"),
                    "\nsimdutf\n",
                    include_str!("../notices/simdutf.txt"),
                    "\ntranslate-c\n",
                    include_str!("../notices/translate-c.txt"),
                    "\nWuffs\n",
                    include_str!("../notices/Wuffs.txt"),
                    "\nuucode\n",
                    include_str!("../notices/uucode.txt"),
                    "\n",
                    include_str!("../notices/LICENSE_Bjoern_Hoehrmann.txt"),
                    "\n",
                    include_str!("../notices/LICENSE_unicode.txt"),
                )
            );
            return 0;
        }
        Command::Version => {
            println!("{}", cli::version_json());
            return 0;
        }
        Command::Help => {
            print!("{}", cli::USAGE);
            return 0;
        }
        Command::Event(args) => {
            // The hook client: no login environment, no logging, always exit 0.
            let home = std::env::var_os("XSHELLD_HOME")
                .map(PathBuf::from)
                .or_else(dirs::home_dir);
            let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
            let sock = std::env::var_os("XSHELLD_SOCKET").map(PathBuf::from);
            let default = home.map(|h| paths::resolve(&h, xdg.as_deref(), sock.as_deref()).socket);
            return xshell_core::agent_status::event_main(&args, &|k| std::env::var_os(k), default);
        }
        Command::OpenUrl(args) => {
            // The BROWSER helper: like the hook client, no login environment, no logging.
            let home = std::env::var_os("XSHELLD_HOME")
                .map(PathBuf::from)
                .or_else(dirs::home_dir);
            let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
            let sock = std::env::var_os("XSHELLD_SOCKET").map(PathBuf::from);
            let default = home.map(|h| paths::resolve(&h, xdg.as_deref(), sock.as_deref()).socket);
            return xshell_core::open_url::open_url_cli(&args, &|k| std::env::var_os(k), default);
        }
        Command::Ctl(args) => return ctl::ctl_cli(&args, local_socket()),
        Command::Mcp(args) => return mcp::mcp_cli(&args, local_socket()),
        Command::JobExec { job, program, args } => return job_exec::run(&job, &program, &args),
        Command::ConsoleMode { pid, reader } => return console_mode::run(pid, reader),
        Command::CompanionRegistration(o) => {
            #[cfg(unix)]
            {
                return server::registration_child(&o).map_or_else(
                    |e| {
                        eprintln!("xshelld: {e}");
                        1
                    },
                    |()| 0,
                );
            }
            #[cfg(not(unix))]
            {
                let _ = o;
                eprintln!("xshelld: protected registration adapter unavailable");
                return 1;
            }
        }
        Command::Serve(o) => (o, true),
        Command::Connect(o) => (o, false),
        Command::Pair(o) => {
            let Some(home) = o.home.clone().or_else(dirs::home_dir) else {
                eprintln!("xshelld: cannot determine the home directory; pass --home");
                return 1;
            };
            let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
            #[cfg_attr(windows, allow(unused_mut))]
            let mut paths = paths::resolve(&home, xdg.as_deref(), o.socket.as_deref());
            #[cfg(unix)]
            if o.socket.is_none() {
                paths.socket = paths::live_socket(&home, &paths.socket);
            }
            return pair::run_pair(&o, &paths);
        }
    };
    if serve {
        if let Some(code) = refuse_on_this_platform(&opts) {
            return code;
        }
        match serve_failure_for_tests() {
            Some("exit") => {
                eprintln!("xshelld: cannot start: test hook");
                return 1;
            }
            Some("stall") => loop {
                std::thread::sleep(std::time::Duration::from_secs(3600));
            },
            _ => {}
        }
        // Windows: before anything else, so every process this one starts is in the app's job.
        #[cfg(windows)]
        if let Some(job) = &opts.job {
            if let Err(e) = xshell_core::job::join_named(job) {
                eprintln!("xshelld: cannot start: {e}");
                return 1;
            }
        }
        // Before any thread exists, so only the sigwait thread ever receives them.
        server::block_exit_signals();
    }
    let Some(home) = opts.home.clone().or_else(dirs::home_dir) else {
        eprintln!("xshelld: cannot determine the home directory; pass --home");
        return 1;
    };
    let xdg = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let paths = paths::resolve(&home, xdg.as_deref(), opts.socket.as_deref());
    if !serve {
        return connect::run_connect(&opts, &paths);
    }
    // S4 P1-1: never start beside an update trial another process owns; wait it out.
    #[cfg(target_os = "linux")]
    upgrade::wait_for_foreign_trial(&home);
    // Unix: one starter at a time per home, from before the (slow) login-environment
    // preparation to exit, so a second `serve` (an `ensure`, a Desktop, a `connect`) gives up
    // at once instead of preparing in parallel. Exit 3: another `serve` will listen.
    #[cfg(unix)]
    let _start_lock = match paths::hold_exclusive(&paths::start_path(&home)) {
        Ok(Some(f)) => f,
        Ok(None) => {
            crate::log!(
                "INFO",
                "another xshelld serve is starting or running; exiting"
            );
            server::hold_loser_for_tests();
            return 3;
        }
        Err(e) => {
            eprintln!("xshelld: cannot start: {e}");
            return 1;
        }
    };
    #[cfg(unix)]
    if let Some(m) = std::env::var_os(service::SERVICE_ENV) {
        crate::log!("INFO", "started by the {} service", m.to_string_lossy());
    }
    // An update trial (S4): this process may be the build on trial, or find one nobody
    // owns any more (then it goes back to the previous build).
    #[cfg(target_os = "linux")]
    let trial = match upgrade::on_start(&home) {
        upgrade::Decision::Normal => None,
        upgrade::Decision::Busy => {
            crate::log!("INFO", "an update of this machine is running; exiting");
            return 3;
        }
        upgrade::Decision::Trial(t) => Some(t),
        upgrade::Decision::Exec(bin) => return upgrade::exec_previous(&bin),
    };
    let gui_bound = opts
        .parent_pid
        .map(|parent_pid| server::GuiBound { parent_pid });
    let stop = std::sync::Arc::new(server::StopLatch::default());
    // Windows: the stop event exists before anything slow, so the app can stop us at once.
    #[cfg(windows)]
    if let Err(e) = server::watch_exit_signals(stop.clone()) {
        eprintln!("xshelld: cannot start: {e}");
        return 1;
    }
    if let Some(g) = gui_bound {
        // Nobody reads our output: it goes to the log, as for a `serve` `connect` starts.
        if let Err(e) = log::redirect_to_log(&paths.log) {
            crate::log!("WARN", "cannot log to {}: {e}", paths.log.display());
        }
        // Armed first: the parent may die while the login shell or the restore is slow.
        let s = stop.clone();
        if parent_watch_disabled() {
            crate::log!("WARN", "parent watch disabled by a test hook");
        } else if let Err(e) = server::parent::watch(g.parent_pid, move || s.trigger()) {
            crate::log!("ERROR", "cannot start: {e}");
            return 1;
        }
    }
    #[cfg(unix)]
    if let Err(e) = server::watch_exit_signals(stop.clone()) {
        crate::log!("ERROR", "cannot start: {e}");
        return 1;
    }
    // Logoff and shutdown (Lesani/xshell#160); after the log is set up.
    #[cfg(windows)]
    server::watch_session_end(stop.clone());
    env::prepare(gui_bound.is_some() || opts.interactive_env, &|| {
        stop.is_set()
    });
    // The login shells above ran with the guard; Terminals start without it, so a shell the
    // user opens later behaves as any other login (it finds this Daemon alive).
    #[cfg(unix)]
    std::env::remove_var(service::GUARD_ENV);
    if stop.is_set() {
        crate::log!("INFO", "stopped while starting; exiting");
        return 0;
    }
    let mut cfg = server::Config::new(home, paths);
    cfg.idle_timeout = opts.idle_timeout;
    cfg.gui_bound = gui_bound;
    cfg.supports_selected_restart = cfg!(windows) && opts.supports_selected_restart;
    cfg.owner_updates = cfg!(windows) && opts.owner_updates;
    cfg.test_hook = test_hook();
    // Test hook: `XSHELLD_TEST_LAST_LINE_RETRY_MS=<ms>` sets the last-line (and session
    // report) retry delay, so an end-to-end run can stop the Daemon while a report waits.
    if let Some(ms) = std::env::var("XSHELLD_TEST_LAST_LINE_RETRY_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        cfg.last_line_retry = std::time::Duration::from_millis(ms.clamp(100, 600_000));
    }
    // Test hook (Windows): `XSHELLD_TEST_JOB_LAUNCHER=<path>` starts Terminals through that
    // launcher instead of this executable (a missing one makes every start fail).
    if cfg!(windows) {
        if let Some(p) = std::env::var_os("XSHELLD_TEST_JOB_LAUNCHER") {
            cfg.job_launcher = Some(p.into());
        }
    }
    submit_probe(&mut cfg);
    #[cfg(target_os = "linux")]
    {
        cfg.test_fail_restore = trial.is_some() && fail_restore_for_tests();
        cfg.strict_restore = trial.is_some();
        if trial.is_some() {
            upgrade::corrupt_state_for_tests(&cfg.home);
        }
    }
    let home = cfg.home.clone();
    let paths = cfg.paths.clone();
    #[cfg(target_os = "linux")]
    let in_trial = trial.is_some();
    #[cfg(target_os = "linux")]
    let after_start = {
        let home = home.clone();
        move |probe: server::DaemonProbe| {
            if let Some(t) = trial {
                std::thread::spawn(move || upgrade::report(home, t, probe));
            }
        }
    };
    #[cfg(not(target_os = "linux"))]
    let after_start = |_probe: server::DaemonProbe| {};
    let served = server::run_serve_with(cfg, stop, after_start);
    #[cfg(target_os = "linux")]
    if in_trial && served.reason == Some(server::ExitReason::Shutdown) {
        upgrade::stopped_during_trial(&home);
    }
    if served.reason == Some(server::ExitReason::Upgrade)
        && !gui_bound_upgrade(&opts)
        && upgrade::in_place()
    {
        return upgrade::reexec(&home, &paths);
    }
    exit_delay_for_tests();
    served.code
}

/// Test hook (debug builds): `XSHELLD_TEST_EXIT_DELAY_MS=<ms>`: after serving ends, wait
/// that long before exiting, still holding the start lock (an older Daemon that is slow to
/// go).
fn exit_delay_for_tests() {
    if !cfg!(debug_assertions) {
        return;
    }
    if let Some(ms) = std::env::var("XSHELLD_TEST_EXIT_DELAY_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

/// A GUI-bound Daemon is replaced by the app that owns it, never in place.
fn gui_bound_upgrade(opts: &cli::Opts) -> bool {
    opts.parent_pid.is_some()
}

/// Test hook (debug builds): `XSHELLD_TEST_FAIL_RESTORE=<install dir>`: that build, on an
/// update trial, fails to restore the first Terminal record (S4 C1).
#[cfg(target_os = "linux")]
fn fail_restore_for_tests() -> bool {
    cfg!(debug_assertions)
        && std::env::var("XSHELLD_TEST_FAIL_RESTORE").is_ok_and(|d| d == upgrade::own_dir())
}

/// Test hooks, debug builds only (a release build ignores them): the Windows reply probes
/// (`tests/windows_submit.rs`) let this Daemon take replies without offering
/// `term.submit` (`XSHELLD_TEST_SUBMIT=1`, before the build gate allows it), and write them
/// in pieces of at most `XSHELLD_TEST_SUBMIT_PIECE` bytes, refused once
/// `XSHELLD_TEST_SUBMIT_STOP_AFTER` bytes were written.
fn submit_probe(cfg: &mut server::Config) {
    if !cfg!(debug_assertions) {
        return;
    }
    // `XSHELLD_TEST_HIDE_CAPABILITIES=a,b`: hello does not offer these (a Daemon of an
    // older build, as far as a Desktop can tell).
    // `XSHELLD_TEST_HIDE_CAPABILITIES_ONLY_IN=<install dir>`: only that build hides them (a
    // Host of an older build that an update replaces with one that offers them).
    let hide_here = std::env::var("XSHELLD_TEST_HIDE_CAPABILITIES_ONLY_IN")
        .map_or(true, |d| d == upgrade::own_dir());
    if let Some(v) = std::env::var("XSHELLD_TEST_HIDE_CAPABILITIES")
        .ok()
        .filter(|_| hide_here)
    {
        cfg.hide_capabilities = v.split(',').map(str::to_string).collect();
    }
    let num = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<usize>().ok());
    if std::env::var_os("XSHELLD_TEST_SUBMIT").as_deref() == Some("1".as_ref()) {
        cfg.submit = true;
    }
    cfg.submit_probe.max_piece = num("XSHELLD_TEST_SUBMIT_PIECE");
    cfg.submit_probe.stop_after = num("XSHELLD_TEST_SUBMIT_STOP_AFTER");
    if cfg.submit_probe.max_piece.is_some() {
        // The probe splits where it likes: markers and characters too.
        cfg.submit_markers_alone = false;
    }
    probe_seams(cfg);
}

/// The backpressure probe and the reply gate's test hooks (debug builds only):
/// - `XSHELLD_TEST_DRAIN_PAUSE=<path>`: the output readers wait while `<path>` exists;
/// - `XSHELLD_TEST_DRAIN_PAUSE_ON_PASTE=<ms>`: a reply creates that file once it wrote
///   `XSHELLD_TEST_DRAIN_PAUSE_AFTER` bytes of its paste (default 0), then waits `<ms>`
///   (first, until the file `XSHELLD_TEST_DRAIN_PAUSE_ACK` exists, if that is set);
/// - `XSHELLD_TEST_SUBMIT_TRACE=<path>`: readings and writes are logged there;
/// - `XSHELLD_TEST_SUBMIT_STALL_MS`, `XSHELLD_TEST_SUBMIT_ENTER_DELAY_MS`: the reply's stall
///   limit and its pause before Enter;
/// - `XSHELLD_TEST_CONSOLE_MODE=off|missing|garbage|fail|hang:<pidfile>|slow:<ms>|slow-while:<file>:<ms>`:
///   no gate, a helper
///   that does not exist, or one that misbehaves (`console_mode::SIM_ENV`);
/// - `XSHELLD_TEST_CONSOLE_MODE_TIMEOUT_MS`: the helper's timeout;
/// - `XSHELLD_TEST_READER_IMAGE`: the executable a reply's reader runs (the console fake's).
#[cfg(debug_assertions)]
fn probe_seams(cfg: &mut server::Config) {
    use std::time::Duration;
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let ms = |k: &str| {
        var(k)
            .and_then(|v| v.parse::<u64>().ok())
            .map(Duration::from_millis)
    };
    let seams = &mut cfg.submit_probe.seams;
    seams.drain_pause = var("XSHELLD_TEST_DRAIN_PAUSE").map(PathBuf::from);
    seams.pause_on_paste = ms("XSHELLD_TEST_DRAIN_PAUSE_ON_PASTE");
    seams.pause_after = var("XSHELLD_TEST_DRAIN_PAUSE_AFTER")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    seams.pause_ack = var("XSHELLD_TEST_DRAIN_PAUSE_ACK").map(PathBuf::from);
    seams.trace = var("XSHELLD_TEST_SUBMIT_TRACE").map(PathBuf::from);
    if let Some(d) = ms("XSHELLD_TEST_SUBMIT_STALL_MS") {
        cfg.submit_stall = d;
    }
    if let Some(d) = ms("XSHELLD_TEST_SUBMIT_ENTER_DELAY_MS") {
        cfg.submit_enter_delay = d;
    }
    // The probes' fake consoles echo nothing of a paste.
    if var("XSHELLD_TEST_SUBMIT_SETTLE").as_deref() == Some("off") {
        cfg.submit_settle = false;
    }
    let timeout = ms("XSHELLD_TEST_CONSOLE_MODE_TIMEOUT_MS");
    if let (server::InputModeGate::Helper { timeout: t, .. }, Some(d)) =
        (&mut cfg.input_mode, timeout)
    {
        *t = d;
    }
    if let (server::InputModeGate::Helper { reader, .. }, Some(r)) =
        (&mut cfg.input_mode, var("XSHELLD_TEST_READER_IMAGE"))
    {
        *reader = r;
    }
    match var("XSHELLD_TEST_CONSOLE_MODE").as_deref() {
        None => {}
        Some("off") => cfg.input_mode = server::InputModeGate::Off,
        Some("missing") => {
            if let server::InputModeGate::Helper { exe, .. } = &mut cfg.input_mode {
                *exe = exe.with_file_name("xshelld-console-mode-missing.exe");
            }
        }
        Some(sim) => cfg.submit_probe.seams.mode_sim = Some(sim.to_string()),
    }
}

#[cfg(not(debug_assertions))]
fn probe_seams(_cfg: &mut server::Config) {}

/// What this platform does not run: on Windows a Persistent `serve` (only the app starts
/// the Daemon there); elsewhere `--job`. `Some(2)`: refused, as a usage error.
fn refuse_on_this_platform(opts: &cli::Opts) -> Option<i32> {
    if cfg!(windows) && !opts.gui_bound {
        eprintln!(
            "xshelld: on Windows the Daemon runs only for xshell (serve --gui-bound); \
             Persistent mode is Linux and macOS only"
        );
        return Some(2);
    }
    if cfg!(not(windows)) && opts.job.is_some() {
        eprintln!("xshelld: --job is a Windows option");
        return Some(2);
    }
    None
}

/// Test hook (debug builds): with `XSHELLD_TEST_SERVE_FAIL_BUILD=<build>` a `serve` of that
/// build (its display, `<commit>[-dirty…]`) fails as a selected build that cannot start
/// (rjw.9 D4) in the way `XSHELLD_TEST_SERVE_FAIL_MODE` says: `exit` (the default) exits 1
/// at once, `stall` never listens, `exit-after-bind` and `stall-after-bind` bind the socket
/// and then exit 1 or hang before any connection is answered. Other builds of the same test
/// binary start normally.
pub(crate) fn serve_failure_for_tests() -> Option<&'static str> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let build = std::env::var("XSHELLD_TEST_SERVE_FAIL_BUILD").ok()?;
    if !crate::build_id::BUILD
        .as_ref()
        .is_some_and(|own| own.display() == build)
    {
        return None;
    }
    Some(
        match std::env::var("XSHELLD_TEST_SERVE_FAIL_MODE").as_deref() {
            Ok("stall") => "stall",
            Ok("exit-after-bind") => "exit-after-bind",
            Ok("stall-after-bind") => "stall-after-bind",
            _ => "exit",
        },
    )
}

/// Test hook (Windows): with `XSHELLD_TEST_NO_PARENT_WATCH=1` a GUI-bound Daemon does not
/// watch its parent, so a test proves the app's Job Object alone ends it.
fn parent_watch_disabled() -> bool {
    cfg!(windows)
        && std::env::var_os("XSHELLD_TEST_NO_PARENT_WATCH").as_deref() == Some("1".as_ref())
}

/// The test hooks the environment asks for (see [`crash_after_replacement_hook`] and
/// [`restore_delay_hook`]).
fn test_hook() -> Option<server::TestHook> {
    let hooks: Vec<server::TestHook> = [crash_after_replacement_hook(), restore_delay_hook()]
        .into_iter()
        .flatten()
        .collect();
    if hooks.is_empty() {
        return None;
    }
    Some(server::TestHook(std::sync::Arc::new(move |id, point| {
        // Every hook runs, whatever an earlier one returned.
        let mut any = false;
        for h in &hooks {
            any |= (h.0)(id, point);
        }
        any
    })))
}

/// Test hook: with `XSHELLD_TEST_RESTORE_DELAY_MS=<ms>`, restore waits that long before
/// each persisted Terminal, so a test can end the parent while a start is in progress.
fn restore_delay_hook() -> Option<server::TestHook> {
    let ms: u64 = std::env::var("XSHELLD_TEST_RESTORE_DELAY_MS")
        .ok()?
        .parse()
        .ok()?;
    Some(server::TestHook(std::sync::Arc::new(move |_, point| {
        if point == server::TestPoint::Restore {
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
        false
    })))
}

/// Test hook: with `XSHELLD_TEST_CRASH_AFTER_REPLACEMENT=<file>`, `serve` aborts (a crash: no
/// cleanup) as soon as a Relaunch's replacement process exists, once `<file>` names its pid on
/// a line (at most 10 s), so a test knows the replacement is past its startup.
fn crash_after_replacement_hook() -> Option<server::TestHook> {
    let file = std::env::var_os("XSHELLD_TEST_CRASH_AFTER_REPLACEMENT")?;
    Some(server::TestHook(std::sync::Arc::new(move |_, point| {
        if let server::TestPoint::ReplacementSpawned { pid } = point {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let named = || {
                std::fs::read_to_string(&file)
                    .unwrap_or_default()
                    .lines()
                    .any(|l| l.trim() == pid.to_string())
            };
            while !named() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            std::process::abort();
        }
        false
    })))
}
