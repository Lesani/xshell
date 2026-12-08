//! The `BROWSER` helper of a Daemon's Terminals (Lesani/xshell#129): a program on the Host
//! that opens a link (`$BROWSER`, and `xdg-open` where it falls back to `$BROWSER`) makes
//! the Desktop attending that Terminal open it, instead of a browser on the Host.
//!
//! - The Daemon writes [`browser_script`] once at start (`~/.xshell/daemon/xshell-browser`,
//!   or a private directory without spaces when the home has them) and starts every Terminal with `BROWSER` naming it and [`BROWSER_ID_ENV`] naming the
//!   Terminal and its run ([`terminal_env`]).
//! - The script runs [`open_url_main`] (`xshelld open-url`), which sends one
//!   `term.open-url` over the Daemon's local socket and exits 0 only when the Daemon queued
//!   the link for an attending Desktop; otherwise it prints why on stderr and exits non-zero,
//!   so the program falls back to printing the link.
//!
//! The Terminal named in the environment is not a credential: only the Host's own user can
//! reach the local socket, and that user can already type into every Terminal there. What
//! the request cannot choose is what matters: the scheme ([`checked_url`], again on the
//! Daemon and on the Desktop) and the Desktop, which the Daemon picks from its own
//! attendance leases. A Mobile, a Relay peer or a Desktop that does not attend never gets it.

use crate::agent_status::{posix_quote, send_request};
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;
use xshell_protocol::link::checked_url;
use xshell_protocol::msg::ClientMsg;

/// `<terminal>.<run>`: the Terminal a `BROWSER` helper opens links for.
pub const BROWSER_ID_ENV: &str = "XSHELL_BROWSER_ID";
/// The file name of the helper script in the Daemon's private directory.
pub const BROWSER_SCRIPT: &str = "xshell-browser";
/// How long the helper waits for the Daemon, connecting included.
const TIMEOUT: Duration = Duration::from_secs(5);

/// Exit codes of [`open_url_main`]: the link went to a Desktop, it was refused or could
/// not be sent, or the command line was wrong.
pub const EXIT_OPENED: i32 = 0;
pub const EXIT_REFUSED: i32 = 1;
pub const EXIT_USAGE: i32 = 2;

/// The helper script `BROWSER` names: it hands its one argument to `exe open-url`.
pub fn browser_script(exe: &Path, socket: &Path) -> String {
    format!(
        "#!/bin/sh\n\
         # Written by xshelld for the BROWSER of its Terminals (Lesani/xshell#129): a link\n\
         # opened here opens on the xshell Desktop attending this Terminal. It exits non-zero\n\
         # when nothing opened, so the program can print the link instead.\n\
         exec {} open-url --socket {} -- \"$@\"\n",
        posix_quote(&exe.to_string_lossy()),
        posix_quote(&socket.to_string_lossy()),
    )
}

/// Whether `path` can be `BROWSER` as it is: `xdg-open` splits the variable at `:` and runs
/// each entry unquoted (word splitting), and substitutes `%s`.
pub fn usable_as_browser(path: &Path) -> bool {
    path.to_str().is_some_and(|p| {
        path.is_absolute()
            && !p.is_empty()
            && !p.chars().any(|c| {
                c.is_whitespace()
                    || c.is_control()
                    || matches!(
                        c,
                        ':' | '%' | '\'' | '"' | '\\' | '$' | '`' | '*' | '?' | '[' | '~'
                    )
            })
    })
}

/// Write [`browser_script`] to `path` (0700, atomically). The directory must exist. Unix
/// only: elsewhere the Daemon sets no `BROWSER`.
#[cfg(unix)]
pub fn write_browser_script(path: &Path, exe: &Path, socket: &Path) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let r = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o700)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(browser_script(exe, socket).as_bytes())?;
            f.sync_all()
        })
        .and_then(|_| std::fs::rename(&tmp, path));
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// The variables a Terminal's run gets so its programs open links on the attending
/// Desktop: `BROWSER` (the script) and [`BROWSER_ID_ENV`].
pub fn terminal_env(script: &Path, terminal: Uuid, run: u64) -> [(String, String); 2] {
    [
        ("BROWSER".into(), script.to_string_lossy().into_owned()),
        (BROWSER_ID_ENV.into(), format!("{terminal}.{run}")),
    ]
}

/// One parsed `open-url` command line.
#[derive(Debug, PartialEq, Eq)]
struct Args {
    socket: Option<PathBuf>,
    url: String,
}

fn parse_args(args: &[OsString]) -> Result<Args, String> {
    let mut socket = None;
    let mut urls = Vec::new();
    let mut it = args.iter();
    let mut options = true;
    while let Some(a) = it.next() {
        let s = a.to_string_lossy();
        if options && s == "--" {
            options = false;
        } else if options && s == "--socket" {
            socket = Some(PathBuf::from(it.next().ok_or("--socket needs a path")?));
        } else if let Some(p) = s.strip_prefix("--socket=").filter(|_| options) {
            socket = Some(PathBuf::from(p));
        } else {
            urls.push(a.to_str().ok_or("the link is not UTF-8")?.to_string());
        }
    }
    match urls.len() {
        1 => Ok(Args {
            socket,
            url: urls.remove(0),
        }),
        0 => Err("no link given".into()),
        _ => Err("one link at a time".into()),
    }
}

/// `xshelld open-url [--socket PATH] [--] <url>`: ask the Daemon to open `url` on the
/// Desktop attending this Terminal ([`BROWSER_ID_ENV`]). Exits [`EXIT_OPENED`] once the
/// Daemon sent it to that Desktop, else prints why on stderr and exits [`EXIT_REFUSED`]
/// (or [`EXIT_USAGE`] for a wrong command line).
pub fn open_url_main(
    args: &[OsString],
    env: &dyn Fn(&str) -> Option<OsString>,
    default_socket: Option<PathBuf>,
    send: &dyn Fn(&Path, ClientMsg) -> Result<(), String>,
    err: &mut dyn Write,
) -> i32 {
    let a = match parse_args(args) {
        Ok(a) => a,
        Err(e) => {
            let _ = writeln!(
                err,
                "xshell: {e}\nusage: xshelld open-url [--socket PATH] <url>"
            );
            return EXIT_USAGE;
        }
    };
    let r = (|| -> Result<(), String> {
        let url = checked_url(&a.url)?.to_string();
        let id = env(BROWSER_ID_ENV).ok_or(
            "this is not a Terminal of xshell, so there is no Desktop to open the link on",
        )?;
        let (terminal, run) = id
            .to_str()
            .and_then(|s| s.rsplit_once('.'))
            .and_then(|(t, r)| Some((t.parse::<Uuid>().ok()?, r.parse::<u64>().ok()?)))
            .ok_or("XSHELL_BROWSER_ID is malformed")?;
        let socket = a
            .socket
            .clone()
            .or(default_socket)
            .ok_or("no Daemon socket")?;
        send(&socket, ClientMsg::TermOpenUrl { terminal, run, url })
    })();
    match r {
        Ok(()) => EXIT_OPENED,
        Err(e) => {
            let _ = writeln!(err, "xshell: the link was not opened: {e}");
            EXIT_REFUSED
        }
    }
}

/// [`open_url_main`] over the real socket.
pub fn open_url_cli(
    args: &[OsString],
    env: &dyn Fn(&str) -> Option<OsString>,
    default_socket: Option<PathBuf>,
) -> i32 {
    open_url_main(
        args,
        env,
        default_socket,
        &|socket, msg| send_request(socket, msg, TIMEOUT).map(drop),
        &mut io::stderr(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    fn os(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    struct Run {
        code: i32,
        sent: Vec<(PathBuf, ClientMsg)>,
        err: String,
    }

    fn run(args: &[&str], env: &[(&str, &str)], answer: Result<(), &str>) -> Run {
        let env: HashMap<String, OsString> = env
            .iter()
            .map(|(k, v)| (k.to_string(), OsString::from(v)))
            .collect();
        let sent = RefCell::new(Vec::new());
        let mut err = Vec::new();
        let code = open_url_main(
            &os(args),
            &|k| env.get(k).cloned(),
            Some(PathBuf::from("/default.sock")),
            &|s, m| {
                sent.borrow_mut().push((s.to_path_buf(), m));
                answer.map_err(String::from)
            },
            &mut err,
        );
        Run {
            code,
            sent: sent.into_inner(),
            err: String::from_utf8(err).unwrap(),
        }
    }

    const T: &str = "6f1c2c4e-1b7a-4c1e-9a52-0d8f0e3b7a11";

    #[test]
    fn an_http_link_goes_to_the_daemon_for_this_terminal() {
        let id = format!("{T}.42");
        let r = run(
            &["--socket", "/d.sock", "--", "https://example.com/y"],
            &[(BROWSER_ID_ENV, &id)],
            Ok(()),
        );
        assert_eq!(r.code, EXIT_OPENED, "{}", r.err);
        assert_eq!(
            r.sent,
            vec![(
                PathBuf::from("/d.sock"),
                ClientMsg::TermOpenUrl {
                    terminal: T.parse().unwrap(),
                    run: 42,
                    url: "https://example.com/y".into(),
                }
            )]
        );
        // Without `--socket`: the default socket.
        let r = run(&["https://example.com/y"], &[(BROWSER_ID_ENV, &id)], Ok(()));
        assert_eq!(r.code, EXIT_OPENED);
        assert_eq!(r.sent[0].0, PathBuf::from("/default.sock"));
    }

    #[test]
    fn a_refusal_exits_non_zero_with_the_reason() {
        let id = format!("{T}.42");
        let r = run(
            &["https://example.com/y"],
            &[(BROWSER_ID_ENV, &id)],
            Err("no Desktop is attending this Terminal"),
        );
        assert_eq!(r.code, EXIT_REFUSED);
        assert!(r.err.contains("no Desktop is attending"), "{}", r.err);
    }

    #[test]
    fn other_schemes_are_refused_before_anything_is_sent() {
        let id = format!("{T}.42");
        for bad in ["file:///etc/passwd", "javascript:alert(1)", "example.com"] {
            let r = run(&[bad], &[(BROWSER_ID_ENV, &id)], Ok(()));
            assert_eq!(r.code, EXIT_REFUSED, "{bad}");
            assert!(r.sent.is_empty());
            assert!(r.err.contains("not opened"), "{}", r.err);
        }
    }

    #[test]
    fn outside_a_terminal_or_with_a_bad_id_nothing_is_sent() {
        let r = run(&["https://example.com"], &[], Ok(()));
        assert_eq!(r.code, EXIT_REFUSED);
        assert!(r.sent.is_empty());
        for bad in [T, "x.1", "", &format!("{T}.x")] {
            let r = run(&["https://example.com"], &[(BROWSER_ID_ENV, bad)], Ok(()));
            assert_eq!(r.code, EXIT_REFUSED, "{bad}");
            assert!(r.sent.is_empty());
        }
    }

    #[test]
    fn usage_errors() {
        let id = format!("{T}.1");
        for args in [
            &[][..],
            &["--socket"][..],
            &["https://a.example", "https://b.example"][..],
        ] {
            let r = run(args, &[(BROWSER_ID_ENV, &id)], Ok(()));
            assert_eq!(r.code, EXIT_USAGE, "{args:?}");
            assert!(r.sent.is_empty());
        }
        // After `--`, a link that looks like an option is still the link (and refused).
        let r = run(&["--", "--socket=x"], &[(BROWSER_ID_ENV, &id)], Ok(()));
        assert_eq!(r.code, EXIT_REFUSED);
    }

    #[test]
    fn script_hands_its_argument_to_the_helper() {
        let s = browser_script(
            Path::new("/h/.xshell/server/1.6.0/xshelld"),
            Path::new("/run/x's.sock"),
        );
        assert!(s.starts_with("#!/bin/sh\n"));
        assert!(s.ends_with(
            "exec '/h/.xshell/server/1.6.0/xshelld' open-url --socket '/run/x'\\''s.sock' -- \"$@\"\n"
        ));
        // `BROWSER` is Unix only (the Daemon sets none on Windows), and there `/home/…` is
        // not absolute.
        if cfg!(unix) {
            assert!(usable_as_browser(Path::new(
                "/home/u/.xshell/daemon/xshell-browser"
            )));
        }
        for bad in ["relative/x", "/a b/x", "/a:b/x", "/a%s/x", "/a'b", "/a$b"] {
            assert!(!usable_as_browser(Path::new(bad)), "{bad}");
        }
        let env = terminal_env(Path::new("/s"), T.parse().unwrap(), 7);
        assert_eq!(env[0], ("BROWSER".into(), "/s".into()));
        assert_eq!(env[1], (BROWSER_ID_ENV.into(), format!("{T}.7")));
    }

    #[cfg(unix)]
    #[test]
    fn the_script_runs_the_helper_with_the_link() {
        // A stand-in helper that records its arguments.
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("fake-xshelld");
        let log = dir.path().join("args");
        std::fs::write(
            &exe,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nexit 3\n",
                log.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let script = dir.path().join(BROWSER_SCRIPT);
        write_browser_script(&script, &exe, Path::new("/d.sock")).unwrap();
        let mode = std::fs::metadata(&script).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let st = std::process::Command::new(&script)
            .arg("https://example.com/a?b=1&c=$HOME")
            .status()
            .unwrap();
        // The helper's exit code is the script's.
        assert_eq!(st.code(), Some(3));
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "open-url\n--socket\n/d.sock\n--\nhttps://example.com/a?b=1&c=$HOME\n"
        );
    }
}
