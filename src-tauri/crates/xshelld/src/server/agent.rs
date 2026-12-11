//! Agent Status: the hooks agents launch with, `term.event` reports from them, and
//! publishing a changed status in the `terminals` list.

use super::conn::reply;
use super::outbox::Outbox;
use super::registry::Daemon;
use super::terminal::{Report, Terminal};
use super::Config;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use uuid::Uuid;
use xshell_core::agent_status::{AgentHooks, AgentStatus};
use xshell_protocol::msg::ServerMsg;

/// The hooks for this Daemon's agents, with their Claude Code settings file written. `None`
/// (agents launch without hooks) without an event executable or when the file cannot be
/// written.
pub(crate) fn hooks(cfg: &Config) -> Option<AgentHooks> {
    let mut hooks = AgentHooks {
        exe: cfg.event_exe.clone()?,
        endpoint: cfg.paths.socket.to_string_lossy().into_owned(),
        claude_settings: cfg.paths.claude_hooks.clone(),
        pi_extension: None,
    };
    if let Err(e) = hooks.prepare_pi_extension() {
        crate::log!("WARN", "Pi status integration unavailable: {e}");
    }
    match hooks.write_claude_settings() {
        Ok(()) => Some(hooks),
        Err(e) => {
            crate::log!(
                "WARN",
                "agents launch without status hooks: cannot write {}: {e}",
                hooks.claude_settings.display()
            );
            None
        }
    }
}

/// The xshell MCP server every Claude Code and Codex launch gets (slice 4): this executable
/// as `xshelld mcp --terminal-only` on this Daemon's socket. The definition goes on the
/// agent's command line, except for Claude Code through `cmd.exe` or PowerShell, which gets
/// a per-Terminal file ([`mcp_config_path`], written by [`write_mcp_config`] before the
/// launch). `None` without an event executable.
pub(crate) fn surface(cfg: &Config) -> Option<xshell_core::AgentSurface> {
    Some(xshell_core::AgentSurface {
        exe: cfg.event_exe.clone()?,
        socket: cfg.paths.socket.to_string_lossy().into_owned(),
        mcp_config: None,
    })
}

/// `home/.xshell/daemon/mcp`: the per-Terminal MCP configurations (user-only, like the rest
/// of the Daemon's state).
pub(crate) fn mcp_config_dir(cfg: &Config) -> Option<PathBuf> {
    cfg.paths.claude_hooks.parent().map(|d| d.join("mcp"))
}

/// The MCP configuration file of Terminal `id`: named by its id only, so its path holds no
/// character a user chose beyond the home's.
pub(crate) fn mcp_config_path(cfg: &Config, id: Uuid) -> Option<PathBuf> {
    mcp_config_dir(cfg).map(|d| d.join(format!("{id}.json")))
}

/// Write `file` user-only (Windows: a protected DACL for the user; Unix: 0600 in a 0700
/// directory), replacing an older one (a Relaunch).
pub(crate) fn write_mcp_config(file: &xshell_core::McpConfigFile) -> std::io::Result<()> {
    use std::io::Write;
    let dir = file
        .path
        .parent()
        .ok_or_else(|| std::io::Error::other("no directory"))?;
    let tmp = file.path.with_extension("json.tmp");
    let _ = std::fs::remove_file(&tmp);
    #[cfg(windows)]
    let mut f = {
        xshell_core::private_fs::ensure_dir(dir)?;
        xshell_core::private_fs::create_new(&tmp)?
    };
    #[cfg(unix)]
    let mut f = {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?
    };
    let r = f
        .write_all(file.contents.as_bytes())
        .and_then(|_| f.sync_all());
    drop(f);
    let r = r.and_then(|_| std::fs::rename(&tmp, &file.path));
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// Remove Terminal `id`'s MCP configuration: it was closed.
pub(crate) fn forget_mcp_config(cfg: &Config, id: Uuid) {
    if let Some(p) = mcp_config_path(cfg, id) {
        match std::fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => crate::log!("WARN", "cannot remove {}: {e}", p.display()),
        }
    }
}

/// At start: no Terminal runs yet, so every MCP configuration left is stale (a Terminal
/// closed by a Daemon that ended before removing it). A restored Terminal writes its own
/// again when it starts.
pub(crate) fn sweep_mcp_configs(cfg: &Config) {
    let Some(dir) = mcp_config_dir(cfg) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if e.file_type().is_ok_and(|t| t.is_file()) {
            if let Err(err) = std::fs::remove_file(&p) {
                crate::log!("WARN", "cannot remove {}: {err}", p.display());
            }
        }
    }
}

/// Log once per reason that a launch did not get the xshell MCP server.
pub(crate) fn surface_skipped(why: xshell_core::SurfaceSkipped) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static PREFIX: AtomicBool = AtomicBool::new(false);
    static SHELL: AtomicBool = AtomicBool::new(false);
    let once = match why {
        xshell_core::SurfaceSkipped::Prefix => &PREFIX,
        xshell_core::SurfaceSkipped::WindowsShell => &SHELL,
    };
    if !once.swap(true, Ordering::Relaxed) {
        crate::log!(
            "INFO",
            "agents launch without the xshell MCP server where {} (logged once)",
            why.as_str()
        );
    }
}

/// The `BROWSER` helper script of this Daemon's Terminals (#129), in the first of
/// [`browser_dirs`] whose path can be `BROWSER` as it is (no whitespace, `:` or `%`, which
/// `xdg-open` would split or substitute) and that is a private directory of this user.
/// `None` (Terminals keep the `BROWSER` they inherit) without an event executable, off
/// Unix, or when no such directory can be had.
pub(crate) fn browser(cfg: &Config) -> Option<std::path::PathBuf> {
    #[cfg(unix)]
    {
        use xshell_core::open_url::{usable_as_browser, write_browser_script, BROWSER_SCRIPT};
        let exe = cfg.event_exe.as_ref()?;
        let mut why = Vec::new();
        let shared = browser_dirs(cfg).pop();
        for dir in browser_dirs(cfg) {
            // The shared fallback can serve several Daemons of this user (different homes):
            // each names its script after its own socket, so none overwrites another's.
            let path = if Some(&dir) == shared.as_ref() {
                dir.join(format!(
                    "{BROWSER_SCRIPT}-{:016x}",
                    fnv1a(cfg.paths.socket.as_os_str().as_encoded_bytes())
                ))
            } else {
                dir.join(BROWSER_SCRIPT)
            };
            if !usable_as_browser(&path) {
                why.push(format!("{} cannot be BROWSER", path.display()));
                continue;
            }
            let r = crate::paths::ensure_private_dir(&dir)
                .and_then(|()| write_browser_script(&path, exe, &cfg.paths.socket));
            match r {
                Ok(()) => return Some(path),
                Err(e) => why.push(format!("{}: {e}", path.display())),
            }
        }
        crate::log!(
            "WARN",
            "links open on the Host, no BROWSER helper: {}",
            why.join("; ")
        );
        None
    }
    #[cfg(not(unix))]
    {
        let _ = cfg;
        None
    }
}

/// FNV-1a, 64 bit: a name that stays the same across builds (unlike `DefaultHasher`).
#[cfg(unix)]
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Where the `BROWSER` helper may go, in order: next to the Claude Code hook settings, next
/// to the socket (`$XDG_RUNTIME_DIR/xshell` when set), then `/tmp/xshell-browser-<uid>`
/// (made 0700, refused unless it is this user's own directory): a home whose path has a
/// space still gets the helper.
#[cfg(unix)]
pub(crate) fn browser_dirs(cfg: &Config) -> Vec<std::path::PathBuf> {
    let mut v = Vec::new();
    if let Some(d) = cfg.paths.claude_hooks.parent() {
        v.push(d.to_path_buf());
    }
    if let Some(d) = cfg.paths.socket.parent() {
        v.push(d.to_path_buf());
    }
    v.push(std::path::PathBuf::from(format!(
        "/tmp/xshell-browser-{}",
        unsafe { libc::getuid() }
    )));
    v
}

/// `term.open-url` from the `BROWSER` helper of `terminal`'s run `run`: `url` goes to the
/// Desktop connection attending that Terminal, the one whose lease was renewed last among
/// those whose hello lists `term.open-url`. Nothing else is tried: with no such Desktop the
/// request is refused and the helper exits non-zero, so the program prints the link.
///
/// Only the listed Terminal's live run may ask: an older run, one that exited (an ended
/// Terminal stays listed), is closing or is being relaunched is refused. That is checked
/// and the notice queued in one step under the registry lock, the lock every exit, close
/// and Relaunch publishes under.
pub(crate) fn open_url(d: &Arc<Daemon>, terminal: Uuid, run: u64, url: &str) -> Result<(), String> {
    let url = xshell_protocol::link::checked_url(url)?;
    let frame = super::registry::frame(&ServerMsg::TermOpenUrl {
        terminal,
        url: url.to_string(),
    })
    .ok_or("the link is too long")?;
    let candidates = d.push.attending_conns(&terminal);
    let reg = d.reg.lock().unwrap();
    let t = reg
        .terminals
        .get(&terminal)
        .ok_or_else(|| format!("unknown terminal {terminal}"))?;
    if t.run != run {
        return Err("stale run".into());
    }
    t.check_live()?;
    let target = candidates.iter().find_map(|c| {
        reg.conns
            .get(c)
            .filter(|p| p.role == super::Role::Desktop && p.open_url)
            .map(|p| p.ob.clone())
    });
    let Some(ob) = target else {
        return Err(NOBODY_ATTENDS.into());
    };
    if !ob.push_control(frame) {
        return Err(NOBODY_ATTENDS.into());
    }
    drop(reg);
    crate::log!("INFO", "term.open-url: sent to the attending Desktop");
    Ok(())
}

/// Why `term.open-url` opened nothing.
pub(crate) const NOBODY_ATTENDS: &str =
    "no xshell Desktop that opens links is attending this Terminal";

/// A session a hook names with its report (`term.event`): the id, Pi's reason, process
/// incarnation and sequence number, whether the report only names the session (no status),
/// and the working directory a link-only report named.
pub(crate) struct SessionReport {
    pub session: Option<String>,
    pub reason: Option<String>,
    pub incarnation: Option<String>,
    pub seq: Option<u64>,
    pub link_only: bool,
    pub cwd: Option<String>,
}

/// `term.event`: a hook reports `status` for `terminal`'s process `run`. Refused for an
/// unknown Terminal, an older run and a Terminal whose agent reports none. A session it
/// names is checked and linked later, by the last-line worker (`session_link`): no file is
/// read here, the hook client is waiting. A report that names a session is refused, with no
/// effect at all, while a stop or update resolves the waiting reports, while a Relaunch
/// replaces the run, and when it is older than one accepted from the same Pi process. A
/// link-only report changes no status, attention or push.
pub(crate) fn on_event(
    d: &Arc<Daemon>,
    ob: &Outbox,
    id: Option<u64>,
    terminal: Uuid,
    run: u64,
    status: AgentStatus,
    report: SessionReport,
) {
    let reg = d.reg.lock().unwrap();
    let SessionReport {
        session,
        reason,
        incarnation,
        seq,
        link_only,
        cwd,
    } = report;
    let link = session.map(|sid| Report {
        sid,
        reason,
        incarnation,
        seq,
        cwd,
    });
    let admitted = |t: &Terminal| -> Result<(), String> {
        match &link {
            Some(l) => super::session_link::admit(&reg, t, run, l),
            None => Ok(()),
        }
    };
    let r = match reg.terminals.get(&terminal) {
        None => Err(format!("unknown terminal {terminal}")),
        Some(t) => match admitted(t) {
            Err(e) => Err(e),
            Ok(()) if link_only => t.check_agent_report(run).map(|()| {
                if let Some(l) = link {
                    t.request_link(l);
                    d.last_lines.request(terminal);
                }
                Value::Null
            }),
            Ok(()) => t
                .on_agent_event(d, run, status)
                .inspect(|_| {
                    if let Some(l) = link {
                        // Before the request below: its read checks the link first.
                        t.request_link(l);
                    }
                    // Accepted: the agent's session has a new message, also when the status
                    // repeats (another turn finished).
                    d.last_lines.request(terminal);
                    d.session_streams.wake(terminal);
                })
                .map(|changed| {
                    if changed && !reg.frozen {
                        d.broadcast_terminals(&reg);
                        // The agent reported it itself: a push may go out (input never pushes).
                        d.push.notify(terminal, run, status);
                    }
                    Value::Null
                }),
        },
    };
    drop(reg);
    reply(ob, id, r);
}

/// `t`'s Agent Status changed by itself (input, output, exit): tell every connection, if
/// `t` is the Terminal listed under its UUID.
pub(crate) fn changed(d: &Daemon, t: &Terminal) {
    let reg = d.reg.lock().unwrap();
    let listed = reg
        .terminals
        .get(&t.id)
        .is_some_and(|c| std::ptr::eq(Arc::as_ptr(c), t));
    if listed && !reg.frozen {
        d.broadcast_terminals(&reg);
    }
    drop(reg);
    if listed {
        d.last_lines.request(t.id);
        d.session_streams.wake(t.id);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A home whose path has a space: the helper goes to a directory without one, and the
    /// script still hands its link to the executable, the socket path quoted.
    #[test]
    fn a_home_with_a_space_still_gets_the_browser_helper() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("First Last");
        std::fs::create_dir_all(home.join(".xshell").join("daemon")).unwrap();
        let paths = crate::paths::resolve_unix(&home, None, None);
        let mut cfg = Config::new(home.clone(), paths);
        let exe = t.path().join("fake-xshelld");
        let log = t.path().join("args");
        std::fs::write(
            &exe,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        cfg.event_exe = Some(exe);
        let script = browser(&cfg).expect("a BROWSER helper");
        assert!(
            xshell_core::open_url::usable_as_browser(&script),
            "{}",
            script.display()
        );
        assert!(!script.starts_with(&home));
        let dir = std::fs::symlink_metadata(script.parent().unwrap()).unwrap();
        assert!(dir.is_dir());
        assert_eq!(dir.permissions().mode() & 0o077, 0);
        // As xdg-open and Claude Code run it: the variable unquoted, one link.
        let st = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("$BROWSER https://example.com/a")
            .env("BROWSER", &script)
            .status()
            .unwrap();
        assert!(st.success());
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            format!(
                "open-url\n--socket\n{}\n--\nhttps://example.com/a\n",
                cfg.paths.socket.display()
            )
        );
        // The shared fallback names the script after this test's own socket: remove it.
        assert!(script
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(&format!("{}-", xshell_core::open_url::BROWSER_SCRIPT)));
        let _ = std::fs::remove_file(&script);
    }
}
