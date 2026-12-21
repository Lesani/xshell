//! Command line: `xshelld serve | connect [--home DIR] [--socket PATH]`, `xshelld service …`,
//! `xshelld serve [--gui-bound --parent-pid PID] [--interactive-env]`, `xshelld --version`,
//! `xshelld event …`, the agent hook client, and (Windows) `xshelld job-exec`, the launcher
//! of each Terminal, and `xshelld console-mode`, the reply gate's helper. `--home`, `--socket` and `--idle-timeout-ms` fall back to an
//! environment variable. Hand-parsed: five commands, seven flags.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Serve(Opts),
    /// Private, bounded registration-only child of the elected Desktop.
    CompanionRegistration(Opts),
    Connect(Opts),
    /// `pair [--relay URL] [--name NAME] [--force]`: add this computer to a Ring.
    Pair(Opts),
    /// `event <terminal|-> <status> [payload] [--socket PATH] [-v]`: report an agent hook
    /// (see `xshell_core::agent_status::event_main`), parsed there.
    Event(Vec<OsString>),
    /// `open-url [--socket PATH] [--] <url>`: the `BROWSER` helper of a Terminal (#129, see
    /// `xshell_core::open_url::open_url_main`), parsed there.
    OpenUrl(Vec<OsString>),
    /// `ctl [--socket PATH] [--json] <operation> …`: act on the Terminals of this computer
    /// as an agent or the user (ADR-0023), parsed in `crate::ctl`.
    Ctl(Vec<OsString>),
    /// `mcp [--terminal-only] [--socket PATH]`: the same operations as an MCP server on stdin/stdout.
    Mcp(Vec<OsString>),
    /// `job-exec <job> -- <program> [args…]`: join the Job Object `job`, then run `program`
    /// and exit with its code (Windows; how the Daemon starts each Terminal).
    JobExec {
        job: String,
        program: OsString,
        args: Vec<OsString>,
    },
    /// `console-mode <pid> [<reader pid>]`: print the input mode of the console `pid` runs
    /// on, and whether process `<reader pid>` is attached to it (Windows; the Daemon's reply
    /// gate, see `console_mode`).
    ConsoleMode {
        pid: u32,
        reader: Option<u32>,
    },
    StageBuild {
        dir: String,
        sha256: String,
        length: u64,
        /// The build's `.sig` (base64 text, as `tauri signer sign` writes it): verified and
        /// kept beside the staged build (amendment 14). Older Desktops send none.
        signature: Option<String>,
    },
    Maintenance(crate::maintenance::Cleanup),
    /// Hidden `upgrade-watch …`: the watchdog of an update trial (`crate::upgrade`).
    UpgradeWatch(Vec<OsString>),
    /// `self-install [--select [--signature FILE]] [--switch] [--home DIR]`: what `install.sh` runs with the
    /// verified download (`crate::upgrade::self_install_main`).
    SelfInstall(Vec<OsString>),
    /// `service install|uninstall|status|run|ensure [--home DIR] [--json] [--mechanism M]`:
    /// keep this machine's Daemon running (ADR-0017; Linux and macOS).
    Service {
        action: ServiceAction,
        opts: ServiceOpts,
    },
    Version,
    TerminalLicenses,
    Help,
}

/// What `xshelld service` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceAction {
    Install,
    Uninstall,
    Status,
    /// Hidden: what the unit, the crontab and `ensure` run (waits, then becomes `serve`).
    Run,
    /// Hidden: what the shell profile runs (starts `run` unless a Daemon is alive).
    Ensure,
}

/// How the Daemon is kept running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mechanism {
    Systemd,
    Cron,
    Profile,
    None,
}

impl Mechanism {
    pub fn as_str(self) -> &'static str {
        match self {
            Mechanism::Systemd => "systemd",
            Mechanism::Cron => "cron",
            Mechanism::Profile => "profile",
            Mechanism::None => "none",
        }
    }

    pub fn parse(s: &str) -> Option<Mechanism> {
        Some(match s {
            "systemd" => Mechanism::Systemd,
            "cron" => Mechanism::Cron,
            "profile" => Mechanism::Profile,
            "none" => Mechanism::None,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceOpts {
    /// `--home` / `XSHELLD_HOME`.
    pub home: Option<PathBuf>,
    /// `--json`: one line of JSON.
    pub json: bool,
    /// `--mechanism`: force one (the environment's `XSHELL_SERVICE_MECHANISM` is read by
    /// `service`, so it stays out of this parse).
    pub mechanism: Option<Mechanism>,
    /// Hidden `run --once` (what `ensure` starts): give up at once when a Daemon is alive or
    /// starting, instead of waiting behind it.
    pub once: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Opts {
    /// `--home` / `XSHELLD_HOME`: the home whose files the Daemon serves.
    pub home: Option<PathBuf>,
    /// `--socket` / `XSHELLD_SOCKET`.
    pub socket: Option<PathBuf>,
    /// `--idle-timeout-ms` / `XSHELLD_IDLE_TIMEOUT_MS`. Test-only, hidden from `--help`.
    pub idle_timeout: Option<Duration>,
    /// `serve --gui-bound`: run for the xshell app on this machine (ADR-0005) and end with it.
    pub gui_bound: bool,
    pub supports_selected_restart: bool,
    /// `--owner-updates` (Windows, slice 5): the Desktop starting this Daemon is the
    /// registered installation and updates the machine itself.
    pub owner_updates: bool,
    /// `--parent-pid`: the app's pid. Required with `--gui-bound`, refused otherwise.
    pub parent_pid: Option<u32>,
    /// `serve --interactive-env`: take the PATH of an interactive login shell, as a GUI-bound
    /// Daemon does. The app passes it when it starts a Persistent Daemon (ADR-0005), so its
    /// agents find what they found in the GUI-bound one.
    pub interactive_env: bool,
    /// `serve --gui-bound --job NAME` (Windows): join the app's Job Object first, so the
    /// Daemon and its Terminals end with the app however it ends.
    pub job: Option<String>,
    /// `pair --relay`: the Relay to meet the Desktop on (default: the Hosted Relay).
    pub relay: Option<String>,
    /// `pair --name`: this computer's name in the Roster (default: the hostname).
    pub name: Option<String>,
    /// Legacy `pair --force`; retained membership still requires an explicit Leave.
    pub force: bool,
}

pub const USAGE: &str = "\
usage: xshelld <command> [options]

commands:
  connect     bridge stdin/stdout to the Daemon
              Unix starts the Daemon when none runs; Windows attaches only, never
              starts a Daemon: the GUI-bound Daemon needs xshell open; if missing, exit 4.
  serve       run the Daemon in the foreground
  service     install|uninstall|status [--json] [--mechanism systemd|cron|profile|none]
              Linux and macOS: keep the Daemon running (systemd user unit, else crontab
              @reboot, else the shell profile); env XSHELL_SERVICE_MECHANISM forces one
  pair        print eight Device Code words to add this computer to a Ring; with xshell
              installed, keep the app open (required on Windows); without it, Unix pairs
              the standalone Host
  self-install [--select [--signature FILE]] [--switch] [--home DIR]
              Linux and macOS: install this binary as the selected build (--select) and
              move a running Daemon onto it (--switch); what install.sh runs
  maintenance cleanup-installs --home ABS [--reference-home ABS]... [--keep DIR]...
              [--delete --confirm-quiescent]
              Linux only, dry-run by default; see docs/host-daemon-updates.md
  event       report an agent's status (run by agent hooks inside Terminals)
  open-url    open a link on the xshell Desktop attending this Terminal (BROWSER inside
              Terminals); exits non-zero when nothing opened
  ctl         act on this computer's Terminals as an agent or the user (send, read, wait,
              open, rights; --json for scripts); see `xshelld ctl --help`
  mcp         the same as an MCP server on stdin/stdout, for agents without a shell
  --version   print name, version and protocol range as one line of JSON
  --terminal-licenses  show licenses for the Terminal engine

options:
  --home DIR      home directory to serve (env XSHELLD_HOME)
  --socket PATH   Daemon socket or Windows pipe name (env XSHELLD_SOCKET)

serve options:
  --gui-bound        run for the xshell app on this machine: no idle exit, and the
                     Daemon and its Terminals end when the app does
  --parent-pid PID   the app's process id (required with --gui-bound)
  --interactive-env  take PATH from an interactive login shell (rc files too);
                     implied by --gui-bound
  --job NAME         Windows: join the app's job object first (with --gui-bound)

pair options:
  --relay URL   the relay your xshell uses (default: the hosted relay)
  --name NAME   standalone Host name (default: hostname); registered names are retained
  --force       legacy option; cannot replace a retained Ring (Leave required)

pair exit codes:
  5             the words expired before another device used them
  6             approved, but not confirmed when the command ended, or an earlier
                pairing of this machine is still being finished: xshell on this
                machine finishes it by itself; do not run pair again first
  7             too many pairing attempts from this network in the last minute: wait
                about a minute, then run pair again
";

/// The `--version` line. The Desktop parses it, so keep exactly these keys. `os` and `arch`
/// use `uname -s` / `uname -m` spelling, so a Desktop that can only run `<cmd> --version`
/// (a Daemon command behind a restricted ssh) still learns the platform. `build` (last, added
/// in #49) is this binary's build identity, `null` when unknown.
pub fn version_json() -> String {
    // Written by hand to keep this exact key order (serde_json sorts object keys).
    format!(
        r#"{{"name":"xshelld","version":{},"protocol":{{"min":{},"max":{}}},"os":{},"arch":{},"build":{},"updateKey":{}}}"#,
        serde_json::Value::from(env!("CARGO_PKG_VERSION")),
        xshell_protocol::PROTOCOL_MIN,
        xshell_protocol::PROTOCOL_MAX,
        serde_json::Value::from(uname_os()),
        serde_json::Value::from(std::env::consts::ARCH),
        serde_json::to_string(&*crate::build_id::BUILD).expect("a BuildId serializes"),
        serde_json::Value::from(update_key_id()),
    )
}

/// The key id of [`crate::update_key`] (publish scripts refuse a build whose id is not the
/// release key's); `"invalid"` for an unusable key.
fn update_key_id() -> String {
    xshell_release::key_id(&crate::update_key()).unwrap_or_else(|_| "invalid".into())
}

pub(crate) fn uname_os() -> &'static str {
    match std::env::consts::OS {
        "linux" => "Linux",
        "macos" => "Darwin",
        other => other,
    }
}

fn parse_ms(v: &OsString, what: &str) -> Result<Duration, String> {
    v.to_str()
        .and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_millis)
        .ok_or_else(|| format!("{what}: expected milliseconds, got {v:?}"))
}

/// Parse the arguments after the program name. `env` looks up environment variables.
pub fn parse(
    args: impl IntoIterator<Item = OsString>,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Command, String> {
    let mut args = args.into_iter();
    let cmd = match args.next() {
        None => return Ok(Command::Help),
        Some(c) => c,
    };
    let cmd = cmd.to_str().unwrap_or("");
    match cmd {
        "--version" | "-V" | "version" => return Ok(Command::Version),
        "--terminal-licenses" => return Ok(Command::TerminalLicenses),
        "--help" | "-h" | "help" => return Ok(Command::Help),
        "stage-build" => {
            let values: Vec<_> = args.collect();
            if values.len() != 3 && values.len() != 4 {
                return Err(
                    "usage: xshelld stage-build <install-dir> <sha256> <decoded-length> [<signature>]"
                        .into(),
                );
            }
            return Ok(Command::StageBuild {
                dir: values[0].to_string_lossy().into_owned(),
                sha256: values[1].to_string_lossy().into_owned(),
                length: values[2]
                    .to_str()
                    .and_then(|s| s.parse().ok())
                    .ok_or("invalid decoded length")?,
                signature: values.get(3).map(|v| v.to_string_lossy().into_owned()),
            });
        }
        "maintenance" => return crate::maintenance::parse(args).map(Command::Maintenance),
        "upgrade-watch" => return Ok(Command::UpgradeWatch(args.collect())),
        "self-install" => return Ok(Command::SelfInstall(args.collect())),
        "event" => return Ok(Command::Event(args.collect())),
        "open-url" => return Ok(Command::OpenUrl(args.collect())),
        "ctl" => return Ok(Command::Ctl(args.collect())),
        "mcp" => return Ok(Command::Mcp(args.collect())),
        "job-exec" => return parse_job_exec(args),
        "console-mode" => return parse_console_mode(args),
        "service" => return parse_service(args, env),
        "serve" | "connect" | "pair" | "companion-registration" => {}
        other => return Err(format!("unknown command: {other}")),
    }
    let mut opts = Opts::default();
    while let Some(a) = args.next() {
        let s = a.to_string_lossy().into_owned();
        let (flag, inline) = match s.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(OsString::from(v))),
            _ => (s.clone(), None),
        };
        let mut value = || -> Result<OsString, String> {
            inline
                .clone()
                .or_else(|| args.next())
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag.as_str() {
            "--home" => opts.home = Some(value()?.into()),
            "--socket" => opts.socket = Some(value()?.into()),
            "--idle-timeout-ms" => opts.idle_timeout = Some(parse_ms(&value()?, &flag)?),
            "--gui-bound" if inline.is_none() => opts.gui_bound = true,
            "--supports-selected-restart" if inline.is_none() && cmd == "serve" => {
                opts.supports_selected_restart = true
            }
            "--owner-updates" if inline.is_none() && cmd == "serve" => opts.owner_updates = true,
            "--interactive-env" if inline.is_none() => opts.interactive_env = true,
            "--job" => {
                let v = value()?;
                let name = v
                    .to_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("--job: expected a job name, got {v:?}"))?;
                opts.job = Some(name.to_string());
            }
            "--relay" if cmd == "pair" => {
                opts.relay = Some(value()?.to_string_lossy().into_owned())
            }
            "--name" if cmd == "pair" => opts.name = Some(value()?.to_string_lossy().into_owned()),
            "--force" if cmd == "pair" && inline.is_none() => opts.force = true,
            "--parent-pid" => {
                let v = value()?;
                let pid = v
                    .to_str()
                    .and_then(|s| s.parse::<u32>().ok())
                    .filter(|&p| p > 1)
                    .ok_or_else(|| format!("--parent-pid: expected a process id, got {v:?}"))?;
                opts.parent_pid = Some(pid);
            }
            _ => return Err(format!("unknown option: {s}")),
        }
    }
    if cmd == "pair" && (opts.gui_bound || opts.parent_pid.is_some() || opts.interactive_env) {
        return Err("--gui-bound, --parent-pid and --interactive-env are options of serve".into());
    }
    if cmd == "connect" && (opts.gui_bound || opts.parent_pid.is_some()) {
        return Err("--gui-bound and --parent-pid are options of serve only".into());
    }
    if cmd == "connect" && opts.interactive_env {
        return Err("--interactive-env is an option of serve only".into());
    }
    if opts.job.is_some() && !(cmd == "serve" && opts.gui_bound) {
        return Err("--job is an option of serve --gui-bound only".into());
    }
    if opts.owner_updates && !opts.gui_bound {
        return Err("--owner-updates requires serve --gui-bound".into());
    }
    if opts.owner_updates && !cfg!(windows) {
        return Err("--owner-updates is a Windows option".into());
    }
    if opts.supports_selected_restart && !opts.gui_bound {
        return Err("--supports-selected-restart requires serve --gui-bound".into());
    }
    if opts.gui_bound != opts.parent_pid.is_some() {
        return Err("--gui-bound and --parent-pid go together".into());
    }
    if opts.home.is_none() {
        opts.home = env("XSHELLD_HOME").map(PathBuf::from);
    }
    if opts.socket.is_none() {
        opts.socket = env("XSHELLD_SOCKET").map(PathBuf::from);
    }
    if opts.idle_timeout.is_none() {
        if let Some(v) = env("XSHELLD_IDLE_TIMEOUT_MS") {
            opts.idle_timeout = Some(parse_ms(&v, "XSHELLD_IDLE_TIMEOUT_MS")?);
        }
    }
    Ok(match cmd {
        "serve" => Command::Serve(opts),
        "companion-registration" => {
            if opts.gui_bound
                || opts.parent_pid.is_some()
                || opts.interactive_env
                || opts.job.is_some()
                || opts.idle_timeout.is_some()
            {
                return Err("registration helper accepts only --home and --socket".into());
            }
            Command::CompanionRegistration(opts)
        }
        "pair" => Command::Pair(opts),
        _ => Command::Connect(opts),
    })
}

/// `service <action> [--home DIR] [--json] [--mechanism M]`.
fn parse_service(
    mut args: impl Iterator<Item = OsString>,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Command, String> {
    let usage = "usage: xshelld service install|uninstall|status [--home DIR] [--json] [--mechanism systemd|cron|profile|none]";
    let action = match args.next().as_ref().and_then(|a| a.to_str()) {
        Some("install") => ServiceAction::Install,
        Some("uninstall") => ServiceAction::Uninstall,
        Some("status") => ServiceAction::Status,
        Some("run") => ServiceAction::Run,
        Some("ensure") => ServiceAction::Ensure,
        Some(other) => return Err(format!("unknown service action: {other}\n{usage}")),
        None => return Err(usage.into()),
    };
    let mut opts = ServiceOpts::default();
    while let Some(a) = args.next() {
        let s = a.to_string_lossy().into_owned();
        let (flag, inline) = match s.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(OsString::from(v))),
            _ => (s.clone(), None),
        };
        let mut value = || -> Result<OsString, String> {
            inline
                .clone()
                .or_else(|| args.next())
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag.as_str() {
            "--home" => opts.home = Some(value()?.into()),
            "--json" if inline.is_none() => opts.json = true,
            "--once" if inline.is_none() && action == ServiceAction::Run => opts.once = true,
            "--mechanism" => {
                let v = value()?;
                let m = v.to_str().and_then(Mechanism::parse).ok_or_else(|| {
                    format!("--mechanism: expected systemd, cron, profile or none, got {v:?}")
                })?;
                opts.mechanism = Some(m);
            }
            _ => return Err(format!("unknown option: {s}\n{usage}")),
        }
    }
    if opts.home.is_none() {
        opts.home = env("XSHELLD_HOME").map(PathBuf::from);
    }
    Ok(Command::Service { action, opts })
}

/// `console-mode <pid> [<reader pid>]`: both process ids.
fn parse_console_mode(mut args: impl Iterator<Item = OsString>) -> Result<Command, String> {
    let usage = || "usage: xshelld console-mode <pid> [<reader pid>]".to_string();
    let id = |p: OsString| {
        p.to_str()
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|&p| p > 0)
    };
    let pid = args.next().and_then(id).ok_or_else(usage)?;
    let reader = match args.next() {
        None => None,
        Some(r) => Some(id(r).ok_or_else(usage)?),
    };
    if args.next().is_some() {
        return Err(usage());
    }
    Ok(Command::ConsoleMode { pid, reader })
}

/// `job-exec <job> -- <program> [args…]`.
fn parse_job_exec(mut args: impl Iterator<Item = OsString>) -> Result<Command, String> {
    let usage = || "usage: xshelld job-exec <job> -- <program> [args...]".to_string();
    let job = args
        .next()
        .and_then(|j| j.into_string().ok())
        .filter(|j| !j.is_empty())
        .ok_or_else(usage)?;
    if args.next().as_deref() != Some("--".as_ref()) {
        return Err(usage());
    }
    let program = args.next().ok_or_else(usage)?;
    Ok(Command::JobExec {
        job,
        program,
        args: args.collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn run(args: &[&str], env: &[(&str, &str)]) -> Result<Command, String> {
        let env: HashMap<String, OsString> = env
            .iter()
            .map(|(k, v)| (k.to_string(), OsString::from(v)))
            .collect();
        parse(args.iter().map(OsString::from), &|k| env.get(k).cloned())
    }

    #[test]
    fn connect_help_describes_windows_attach_only() {
        assert!(USAGE.contains("Unix starts the Daemon when none runs"));
        assert!(USAGE.contains("Windows attaches only, never"));
        assert!(USAGE.contains("if missing, exit 4"));
        assert!(USAGE.contains("Windows pipe name"));
    }

    #[test]
    fn parses_serve_flags_and_env() {
        let env = [
            ("XSHELLD_HOME", "/env/home"),
            ("XSHELLD_SOCKET", "/env/sock"),
            ("XSHELLD_IDLE_TIMEOUT_MS", "250"),
        ];
        assert_eq!(
            run(&["serve"], &env),
            Ok(Command::Serve(Opts {
                home: Some("/env/home".into()),
                socket: Some("/env/sock".into()),
                idle_timeout: Some(Duration::from_millis(250)),
                ..Default::default()
            }))
        );
        assert_eq!(
            run(
                &[
                    "connect",
                    "--home",
                    "/h",
                    "--socket=/s",
                    "--idle-timeout-ms",
                    "5"
                ],
                &env
            ),
            Ok(Command::Connect(Opts {
                home: Some("/h".into()),
                socket: Some("/s".into()),
                idle_timeout: Some(Duration::from_millis(5)),
                ..Default::default()
            }))
        );
        assert!(run(&["serve", "--bogus"], &[]).is_err());
        assert!(run(&["serve", "--home"], &[]).is_err());
        assert!(run(&["serve"], &[("XSHELLD_IDLE_TIMEOUT_MS", "x")]).is_err());
        assert!(run(&["frobnicate"], &[]).is_err());
        assert_eq!(run(&["--version"], &[]), Ok(Command::Version));
        assert_eq!(run(&[], &[]), Ok(Command::Help));
    }

    #[test]
    fn parses_service_actions() {
        let svc = |action, opts| Ok(Command::Service { action, opts });
        assert_eq!(
            run(&["service", "install"], &[]),
            svc(ServiceAction::Install, ServiceOpts::default())
        );
        assert_eq!(
            run(
                &[
                    "service",
                    "status",
                    "--json",
                    "--home=/h",
                    "--mechanism",
                    "profile"
                ],
                &[]
            ),
            svc(
                ServiceAction::Status,
                ServiceOpts {
                    home: Some("/h".into()),
                    json: true,
                    mechanism: Some(Mechanism::Profile),
                    once: false,
                }
            )
        );
        // `--home` falls back to the environment, as for serve.
        assert_eq!(
            run(&["service", "uninstall"], &[("XSHELLD_HOME", "/e")]),
            svc(
                ServiceAction::Uninstall,
                ServiceOpts {
                    home: Some("/e".into()),
                    ..Default::default()
                }
            )
        );
        assert_eq!(
            run(&["service", "run", "--home", "/h"], &[]),
            svc(
                ServiceAction::Run,
                ServiceOpts {
                    home: Some("/h".into()),
                    ..Default::default()
                }
            )
        );
        assert!(matches!(
            run(&["service", "ensure"], &[]),
            Ok(Command::Service {
                action: ServiceAction::Ensure,
                ..
            })
        ));
        for bad in [
            &["service"][..],
            &["service", "restart"],
            &["service", "install", "--mechanism", "launchd"],
            &["service", "install", "--json=1"],
            &["service", "install", "--socket", "/s"],
            &["service", "install", "--home"],
        ] {
            assert!(run(bad, &[]).is_err(), "{bad:?}");
        }
        // `run` and `ensure` are internal: not in the help.
        assert!(USAGE.contains("service     install|uninstall|status"));
        assert!(!USAGE.contains("ensure"));
        assert_eq!(Mechanism::parse("none"), Some(Mechanism::None));
        for m in [
            Mechanism::Systemd,
            Mechanism::Cron,
            Mechanism::Profile,
            Mechanism::None,
        ] {
            assert_eq!(Mechanism::parse(m.as_str()), Some(m));
        }
    }

    /// Slice 5: `--owner-updates` belongs to `serve --gui-bound`, on Windows only.
    #[test]
    fn owner_updates_flag_rules() {
        let gui = [
            "serve",
            "--gui-bound",
            "--parent-pid",
            "9",
            "--owner-updates",
        ];
        let r = run(&gui, &[]);
        if cfg!(windows) {
            let Command::Serve(o) = r.unwrap() else {
                panic!()
            };
            assert!(o.owner_updates);
        } else {
            assert!(r.unwrap_err().contains("Windows"));
        }
        for args in [
            &["serve", "--owner-updates"][..],
            &["connect", "--owner-updates"],
            &["pair", "--owner-updates"],
            &[
                "serve",
                "--gui-bound",
                "--parent-pid",
                "9",
                "--owner-updates=1",
            ],
        ] {
            assert!(run(args, &[]).is_err(), "{args:?}");
        }
    }

    #[test]
    fn selected_restart_flag_is_explicit_serve_readiness() {
        let Command::Serve(o) = run(
            &[
                "serve",
                "--gui-bound",
                "--parent-pid",
                "9",
                "--supports-selected-restart",
            ],
            &[],
        )
        .unwrap() else {
            panic!()
        };
        assert!(o.supports_selected_restart);
        for args in [
            &["serve", "--supports-selected-restart"][..],
            &["connect", "--supports-selected-restart"],
            &["pair", "--supports-selected-restart"],
        ] {
            assert!(run(args, &[]).is_err());
        }
        assert_eq!(
            run(&["stage-build", "1.5.0+85ee920a1b2c", "hash", "12"], &[]).unwrap(),
            Command::StageBuild {
                dir: "1.5.0+85ee920a1b2c".into(),
                sha256: "hash".into(),
                length: 12,
                signature: None,
            }
        );
        assert_eq!(
            run(
                &["stage-build", "1.5.0+85ee920a1b2c", "hash", "12", "c2ln"],
                &[]
            )
            .unwrap(),
            Command::StageBuild {
                dir: "1.5.0+85ee920a1b2c".into(),
                sha256: "hash".into(),
                length: 12,
                signature: Some("c2ln".into()),
            }
        );
    }

    #[test]
    fn parses_gui_bound_flags() {
        assert_eq!(
            run(&["serve", "--gui-bound", "--parent-pid", "4242"], &[]),
            Ok(Command::Serve(Opts {
                gui_bound: true,
                parent_pid: Some(4242),
                ..Default::default()
            }))
        );
        assert_eq!(
            run(&["serve", "--parent-pid=7", "--gui-bound"], &[]),
            Ok(Command::Serve(Opts {
                gui_bound: true,
                parent_pid: Some(7),
                ..Default::default()
            }))
        );
        assert!(run(&["serve", "--gui-bound", "--parent-pid", "x"], &[]).is_err());
        assert!(run(&["serve", "--gui-bound", "--parent-pid", "1"], &[]).is_err());
        assert!(run(&["serve", "--gui-bound=yes", "--parent-pid", "9"], &[]).is_err());
        assert!(USAGE.contains("--gui-bound") && USAGE.contains("--parent-pid"));
    }

    #[test]
    fn parses_interactive_env() {
        assert_eq!(
            run(&["serve", "--interactive-env"], &[]),
            Ok(Command::Serve(Opts {
                interactive_env: true,
                ..Default::default()
            }))
        );
        assert_eq!(
            run(
                &[
                    "serve",
                    "--gui-bound",
                    "--interactive-env",
                    "--parent-pid",
                    "9"
                ],
                &[]
            ),
            Ok(Command::Serve(Opts {
                gui_bound: true,
                parent_pid: Some(9),
                interactive_env: true,
                ..Default::default()
            }))
        );
        assert!(run(&["connect", "--interactive-env"], &[]).is_err());
        assert!(run(&["serve", "--interactive-env=1"], &[]).is_err());
        assert!(USAGE.contains("--interactive-env"));
    }

    #[test]
    fn parent_pid_requires_gui_bound() {
        assert!(run(&["serve", "--parent-pid", "4242"], &[]).is_err());
        assert!(run(&["serve", "--gui-bound"], &[]).is_err());
    }

    #[test]
    fn connect_rejects_gui_bound() {
        assert!(run(&["connect", "--gui-bound", "--parent-pid", "4242"], &[]).is_err());
        assert!(run(&["connect", "--parent-pid", "4242"], &[]).is_err());
        assert!(run(&["connect", "--gui-bound"], &[]).is_err());
    }

    #[test]
    fn job_requires_gui_bound() {
        assert_eq!(
            run(
                &[
                    "serve",
                    "--gui-bound",
                    "--parent-pid",
                    "9",
                    "--job",
                    "Local\\j"
                ],
                &[]
            ),
            Ok(Command::Serve(Opts {
                gui_bound: true,
                parent_pid: Some(9),
                job: Some("Local\\j".into()),
                ..Default::default()
            }))
        );
        assert!(run(&["serve", "--job", "j"], &[]).is_err());
        assert!(run(&["connect", "--job", "j"], &[]).is_err());
        assert!(run(&["serve", "--gui-bound", "--parent-pid", "9", "--job"], &[]).is_err());
        assert!(run(
            &["serve", "--gui-bound", "--parent-pid", "9", "--job="],
            &[]
        )
        .is_err());
        assert!(USAGE.contains("--job"));
    }

    #[test]
    fn parses_console_mode() {
        assert_eq!(
            run(&["console-mode", "4242"], &[]),
            Ok(Command::ConsoleMode {
                pid: 4242,
                reader: None
            })
        );
        assert_eq!(
            run(&["console-mode", "4242", "4343"], &[]),
            Ok(Command::ConsoleMode {
                pid: 4242,
                reader: Some(4343)
            })
        );
        for bad in [
            &["console-mode"][..],
            &["console-mode", "0"],
            &["console-mode", "-1"],
            &["console-mode", "x"],
            &["console-mode", "12", "13", "14"],
            &["console-mode", "12", "claude.exe"],
            &["console-mode", "12", "0"],
            &["console-mode", "12", ""],
        ] {
            assert!(run(bad, &[]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn parses_job_exec() {
        assert_eq!(
            run(
                &["job-exec", "J", "--", "cmd.exe", "/C", "x", "--home"],
                &[]
            ),
            Ok(Command::JobExec {
                job: "J".into(),
                program: "cmd.exe".into(),
                args: ["/C", "x", "--home"].iter().map(OsString::from).collect(),
            })
        );
        assert!(run(&["job-exec"], &[]).is_err());
        assert!(run(&["job-exec", "J", "cmd.exe"], &[]).is_err());
        assert!(run(&["job-exec", "J", "--"], &[]).is_err());
        assert!(run(&["job-exec", "", "--", "x"], &[]).is_err());
    }

    #[test]
    fn parses_pair() {
        assert_eq!(
            run(
                &[
                    "pair",
                    "--relay",
                    "ws://127.0.0.1:1",
                    "--name=box",
                    "--force"
                ],
                &[]
            ),
            Ok(Command::Pair(Opts {
                relay: Some("ws://127.0.0.1:1".into()),
                name: Some("box".into()),
                force: true,
                ..Default::default()
            }))
        );
        assert_eq!(run(&["pair"], &[]), Ok(Command::Pair(Opts::default())));
        assert!(run(&["serve", "--relay", "x"], &[]).is_err());
        assert!(run(&["connect", "--force"], &[]).is_err());
        assert!(run(&["pair", "--gui-bound"], &[]).is_err());
        assert!(run(&["pair", "--force=yes"], &[]).is_err());
    }

    #[test]
    fn parses_event_command() {
        // Everything after `event` is the hook client's, flags included.
        assert_eq!(
            run(
                &[
                    "event",
                    "-",
                    "finished",
                    "--socket",
                    "/s",
                    "{\"type\":\"x\"}"
                ],
                &[]
            ),
            Ok(Command::Event(
                ["-", "finished", "--socket", "/s", "{\"type\":\"x\"}"]
                    .iter()
                    .map(OsString::from)
                    .collect()
            ))
        );
        assert_eq!(run(&["event"], &[]), Ok(Command::Event(vec![])));
        assert!(USAGE.contains("event"));
    }

    #[test]
    fn parses_ctl_and_mcp_commands() {
        assert_eq!(
            run(&["ctl", "send", "a41d0000", "--json", "hi"], &[]),
            Ok(Command::Ctl(
                ["send", "a41d0000", "--json", "hi"]
                    .map(Into::into)
                    .to_vec()
            ))
        );
        assert_eq!(run(&["ctl"], &[]), Ok(Command::Ctl(vec![])));
        assert_eq!(
            run(&["mcp", "--socket", "/x"], &[]),
            Ok(Command::Mcp(["--socket", "/x"].map(Into::into).to_vec()))
        );
        assert!(USAGE.contains("ctl ") && USAGE.contains("mcp "));
    }

    #[test]
    fn parses_open_url_command() {
        assert_eq!(
            run(&["open-url", "--socket", "/s", "--", "https://e.x/"], &[]),
            Ok(Command::OpenUrl(
                ["--socket", "/s", "--", "https://e.x/"]
                    .iter()
                    .map(OsString::from)
                    .collect()
            ))
        );
        assert!(USAGE.contains("open-url"));
    }

    #[test]
    fn version_json_shape() {
        let build = serde_json::to_string(&*crate::build_id::BUILD).unwrap();
        assert_eq!(
            version_json(),
            format!(
                r#"{{"name":"xshelld","version":"{}","protocol":{{"min":1,"max":1}},"os":"{}","arch":"{}","build":{build},"updateKey":"{}"}}"#,
                env!("CARGO_PKG_VERSION"),
                uname_os(),
                std::env::consts::ARCH,
                update_key_id()
            )
        );
        let v: serde_json::Value = serde_json::from_str(&version_json()).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"name":"xshelld","version":env!("CARGO_PKG_VERSION"),
                "protocol":{"min":1,"max":1},"os":uname_os(),"arch":std::env::consts::ARCH,
                "build":*crate::build_id::BUILD,"updateKey":update_key_id()})
        );
        // Without an override the id is the release key's (the publish scripts check it).
        if std::env::var_os(crate::TEST_UPDATE_KEY_ENV).is_none()
            && option_env!("XSHELL_UPDATE_PUBKEY").is_none()
        {
            assert_eq!(update_key_id(), "6D91C005DD1BF0E2");
        }
        // Older Desktops read only these keys; `build` must not disturb them.
        let old = xshell_hostlink::install::parse_version_json(&version_json()).unwrap();
        assert_eq!(old.version, env!("CARGO_PKG_VERSION"));
    }
}
