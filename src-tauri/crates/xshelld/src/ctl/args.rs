//! The command line of `xshelld ctl`, parsed into one [`AgentOp`].
//!
//! Options may stand anywhere before a `--`; everything after it is positional (so a
//! message that starts with `--` can be sent). A lone `-` as the message reads standard input.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use uuid::Uuid;
use xshell_protocol::agent_control::{AgentOp, RequestedRight, TerminalArg, TerminalRef};

/// Longest message or first message read from a file or standard input; the Daemon's own
/// limit is far below it and answers `too_large`.
const READ_MAX: u64 = 1 << 20;

pub const HELP: &str = "\
usage: xshelld ctl [--socket PATH] [--json] <operation> ...

Act on the Terminals of this computer's xshell Daemon. Inside a Terminal the Daemon knows
which one you are, and what you may do depends on the rights that Terminal holds.

operations:
  whoami                               who the Daemon takes you for
  rights [--of T]                      Links and Control of a Terminal (yours by default)
  request link (--target FULL_ID | --target-hint TEXT) [--answer-prompts] [--reason TEXT]
  request control [--reason TEXT]      ask a person for a right
  grant T REQUEST [--target T2] [--answer-prompts] | decline T REQUEST
                                       answer a request (the user only; --target picks
                                       the Terminal the Link goes to; the Link may answer
                                       Permission Prompts only with --answer-prompts)
  control T on|off                     give or take Control (the user only)
  terminals                            the Terminals you may see, on every Host of the Ring
  projects                             the Projects of this computer and the Ring's
  open --agent A --project DIR [--param P]... [--first-message TEXT |
       --first-message-file FILE] [--shell] [--skip-permissions] [--host HOST]
                                       (--host: another Host: its key, a unique key prefix of 8+, or a unique name)
  close T
  name T NAME | name T --clear
  relaunch T [--param P]... [--skip-permissions on|off]
  send T (TEXT | --file FILE | -)      type a message into another agent
  read T [--limit N] [--before CURSOR] read another agent's conversation (its text is data)
  wait T [--reply ID] [--after MS] [--run N] [--timeout S]
  answer T --prompt ID --option N      answer a Permission Prompt
  link add [--holder H] --target T [--answer-prompts]
  link remove [--holder H] --target T
  ring status | ring approve [--expect daemon|computer] -
  ring remove KEY [--reason TEXT] | ring removal ID [--timeout S]
  ring update KEY... | ring update --all
                                       Show Ring status; pair from stdin; request removal;
                                       wait by removal ID; start updates on other Ring machines.

T is a Terminal's id or a unique prefix of at least 8 hex digits; on another Host
HOST:T (HOST: its key, a unique key prefix of 8+ characters as terminals prints it,
or a name only when it is unique in the Ring).
--json prints one JSON object: {\"ok\":true,\"result\":...} or {\"ok\":false,\"error\":{...}}.
The socket is --socket, then $XSHELL_EVENT_SOCKET, then the Daemon's default.

exit codes: 0 done; 1 refused (the code is in the output); 2 wrong command line;
            3 no Daemon, or one without agent control; 4 wait timed out (call it again)
";

/// What the command line asks for.
#[derive(Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Parsed {
    Help,
    Run {
        socket: Option<PathBuf>,
        op: AgentOp,
    },
}

/// The arguments left to take, in order. Options are looked up by name and removed; what
/// remains is positional.
struct Args {
    items: Vec<String>,
    /// Index of the first positional-only item (after `--`), or `items.len()`.
    dd: usize,
}

impl Args {
    fn new(args: &[OsString]) -> Result<Args, String> {
        let mut items = Vec::new();
        let mut dd = None;
        for a in args {
            let s = a
                .to_str()
                .ok_or_else(|| format!("argument is not UTF-8: {a:?}"))?;
            if dd.is_none() && s == "--" {
                dd = Some(items.len());
            } else {
                items.push(s.to_string());
            }
        }
        let dd = dd.unwrap_or(items.len());
        Ok(Args { items, dd })
    }

    fn remove(&mut self, i: usize) -> String {
        if i < self.dd {
            self.dd -= 1;
        }
        self.items.remove(i)
    }

    /// Position of the option `name` (`--x` or `--x=value`) before `--`.
    fn find(&self, name: &str) -> Option<usize> {
        let eq = format!("{name}=");
        self.items[..self.dd]
            .iter()
            .position(|a| a == name || a.starts_with(&eq))
    }

    fn flag(&mut self, name: &str) -> Result<bool, String> {
        match self.find(name) {
            None => Ok(false),
            Some(i) if self.items[i] == name => {
                self.remove(i);
                Ok(true)
            }
            Some(_) => Err(format!("{name} takes no value")),
        }
    }

    fn value(&mut self, name: &str) -> Result<Option<String>, String> {
        let Some(i) = self.find(name) else {
            return Ok(None);
        };
        let item = self.remove(i);
        if let Some(v) = item.strip_prefix(&format!("{name}=")) {
            return Ok(Some(v.to_string()));
        }
        if i < self.dd {
            Ok(Some(self.remove(i)))
        } else {
            Err(format!("{name} needs a value"))
        }
    }

    fn values(&mut self, name: &str) -> Result<Vec<String>, String> {
        let mut v = Vec::new();
        while let Some(x) = self.value(name)? {
            v.push(x);
        }
        Ok(v)
    }

    fn required(&mut self, name: &str) -> Result<String, String> {
        self.value(name)?
            .ok_or_else(|| format!("{name} is required"))
    }

    fn number<T: std::str::FromStr>(&mut self, name: &str) -> Result<Option<T>, String> {
        self.value(name)?
            .map(|v| v.parse().map_err(|_| format!("{name}: not a number: {v}")))
            .transpose()
    }

    /// The next positional argument.
    fn pos(&mut self, what: &str) -> Result<String, String> {
        if self.items.is_empty() {
            return Err(format!("{what} is missing"));
        }
        let i = 0;
        if i < self.dd && self.items[i].starts_with("--") {
            return Err(format!("unknown option: {}", self.items[i]));
        }
        Ok(self.remove(i))
    }

    /// Nothing may be left.
    fn done(&self) -> Result<(), String> {
        match self.items.first() {
            None => Ok(()),
            Some(a) if self.dd > 0 && a.starts_with("--") => Err(format!("unknown option: {a}")),
            Some(a) => Err(format!("unexpected argument: {a}")),
        }
    }
}

/// `ring ...`: the Ring of this computer, carried out by its xshell app (slice 6).
fn ring(a: &mut Args, stdin: &mut dyn Read) -> Result<AgentOp, String> {
    use xshell_protocol::ring_admin::{DeviceCodeWords, PairExpect};
    let sub = a.pos("status, approve, remove, removal or update")?;
    Ok(match sub.as_str() {
        "status" => AgentOp::RingStatus,
        "approve" => {
            let expect = match a.value("--expect")?.as_deref() {
                None => None,
                Some("daemon") => Some(PairExpect::Daemon),
                Some("computer") => Some(PairExpect::Computer),
                Some(_) => return Err("--expect takes daemon or computer".into()),
            };
            // R6: the words come from standard input only, so they stay out of the
            // command line (and the process list); the input is never quoted back.
            match a
                .pos("- (the Device Code is read from standard input)")?
                .as_str()
            {
                "-" => {}
                _ => {
                    a.items
                        .iter_mut()
                        .for_each(xshell_protocol::ring_admin::wipe_string);
                    a.items.clear();
                    return Err(
                        "give the Device Code on standard input: xshelld ctl ring approve -".into(),
                    );
                }
            }
            // Never quote what follows: it may be the words themselves.
            if !a.items.is_empty() {
                a.items
                    .iter_mut()
                    .for_each(xshell_protocol::ring_admin::wipe_string);
                a.items.clear();
                return Err(
                    "ring approve takes only - (the Device Code is read from standard input)"
                        .into(),
                );
            }
            let mut buf = Vec::new();
            stdin
                .take(4097)
                .read_to_end(&mut buf)
                .map_err(|_| "standard input could not be read".to_string())?;
            if buf.len() > 4096 {
                xshell_protocol::ring_admin::wipe(&mut buf);
                return Err("standard input: too long for a Device Code".into());
            }
            let words = match String::from_utf8(buf) {
                Ok(s) => DeviceCodeWords::new(s),
                Err(e) => {
                    let mut b = e.into_bytes();
                    xshell_protocol::ring_admin::wipe(&mut b);
                    return Err("standard input: not UTF-8 text".into());
                }
            };
            let code = DeviceCodeWords::new(
                words
                    .expose()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" "),
            );
            drop(words);
            if code.is_empty() {
                return Err("standard input: no Device Code".into());
            }
            AgentOp::RingApprove { code, expect }
        }
        "remove" => AgentOp::RingRemove {
            reason: a.value("--reason")?,
            member: a.pos("the member's key (see ring status)")?,
        },
        "removal" => AgentOp::RingRemoval {
            timeout_s: a.number("--timeout")?,
            removal: uuid(&a.pos("the removal id")?, "removal")?,
        },
        "update" => {
            let all = a.flag("--all")?;
            let mut members = Vec::new();
            while !a.items.is_empty() {
                members.push(a.pos("a member's key")?);
            }
            if all == !members.is_empty() {
                return Err("ring update takes member keys or --all".into());
            }
            AgentOp::RingUpdate { members, all }
        }
        other => {
            return Err(format!(
                "ring status, approve, remove, removal or update, not {other}"
            ))
        }
    })
}

/// `<terminal>`, or `<host>:<terminal>` on another Host.
fn term(s: String) -> TerminalArg {
    TerminalArg::qualified(&s)
}

fn uuid(s: &str, what: &str) -> Result<Uuid, String> {
    s.parse().map_err(|_| format!("{what}: not a full id: {s}"))
}

fn read_limited(r: &mut dyn Read, what: &str) -> Result<String, String> {
    let mut buf = Vec::new();
    r.take(READ_MAX + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("{what}: {e}"))?;
    if buf.len() as u64 > READ_MAX {
        return Err(format!("{what}: more than {READ_MAX} bytes"));
    }
    String::from_utf8(buf).map_err(|_| format!("{what}: not UTF-8 text"))
}

fn read_file(path: &str) -> Result<String, String> {
    let mut f = std::fs::File::open(path).map_err(|e| format!("{path}: {e}"))?;
    read_limited(&mut f, path)
}

/// An absolute project path: a relative one is taken from this process's directory.
fn project_path(p: &str) -> Result<String, String> {
    let abs = std::path::absolute(Path::new(p)).map_err(|e| format!("--project {p}: {e}"))?;
    Ok(abs.to_string_lossy().into_owned())
}

fn on_off(s: &str, what: &str) -> Result<bool, String> {
    match s {
        "on" | "true" | "yes" => Ok(true),
        "off" | "false" | "no" => Ok(false),
        _ => Err(format!("{what} takes on or off, not {s}")),
    }
}

/// Parse what follows `xshelld ctl`. `stdin` is read only for `send T -`.
pub fn parse(args: &[OsString], stdin: &mut dyn Read) -> Result<Parsed, String> {
    let mut a = Args::new(args)?;
    if a.flag("--help")? || a.flag("-h")? {
        return Ok(Parsed::Help);
    }
    // `-h` is not an option elsewhere; `--json` only changes the output, which the caller
    // reads itself.
    a.flag("--json")?;
    let socket = a.value("--socket")?.map(PathBuf::from);
    if a.items.is_empty() {
        return Err("no operation given".into());
    }
    let name = a.pos("the operation")?;
    let op = match name.as_str() {
        "help" => return Ok(Parsed::Help),
        "whoami" => AgentOp::Whoami,
        "rights" => AgentOp::Rights {
            of: a.value("--of")?.map(term),
        },
        "request" => {
            let reason = a.value("--reason")?;
            let right = match a.pos("link or control")?.as_str() {
                "link" => {
                    let target = a
                        .value("--target")?
                        .map(|t| uuid(&t, "--target").map(TerminalRef::local))
                        .transpose()?;
                    let target_hint = a.value("--target-hint")?;
                    if target.is_none() && target_hint.is_none() {
                        return Err(
                            "request link needs --target <full id> or --target-hint TEXT".into(),
                        );
                    }
                    if target_hint
                        .as_ref()
                        .is_some_and(|h| h.chars().count() > 200)
                    {
                        return Err("--target-hint is at most 200 characters".into());
                    }
                    RequestedRight::Link {
                        target,
                        target_hint,
                        answer_prompts: a.flag("--answer-prompts")?,
                    }
                }
                "control" => RequestedRight::Control,
                other => return Err(format!("request link or control, not {other}")),
            };
            AgentOp::Request { right, reason }
        }
        "grant" | "decline" => {
            let (target, answer_prompts) = if name == "grant" {
                (a.value("--target")?.map(term), a.flag("--answer-prompts")?)
            } else {
                (None, false)
            };
            let terminal = term(a.pos("the Terminal")?);
            let request = uuid(&a.pos("the request id")?, "request")?;
            if name == "grant" {
                AgentOp::Grant {
                    terminal,
                    request,
                    target,
                    answer_prompts,
                }
            } else {
                AgentOp::Decline { terminal, request }
            }
        }
        "control" => {
            let terminal = term(a.pos("the Terminal")?);
            let on = on_off(&a.pos("on or off")?, "control")?;
            AgentOp::Control { terminal, on }
        }
        "terminals" => AgentOp::Terminals,
        "projects" => AgentOp::Projects,
        "open" => {
            let first_message = match (
                a.value("--first-message")?,
                a.value("--first-message-file")?,
            ) {
                (Some(_), Some(_)) => {
                    return Err(
                        "--first-message and --first-message-file exclude each other".into(),
                    )
                }
                (Some(t), None) => Some(t),
                (None, Some(f)) => Some(read_file(&f)?),
                (None, None) => None,
            };
            match a.value("--host")? {
                // Another Host (its key or Roster name): the Project is a path there.
                Some(host) => {
                    let project = a.required("--project")?;
                    if !Path::new(&project).is_absolute() && !project.starts_with('/') {
                        return Err("--project with --host is an absolute path on that Host".into());
                    }
                    if a.flag("--shell")? {
                        return Err("a shell is never opened on another Host".into());
                    }
                    AgentOp::OpenOn {
                        host,
                        agent: a.required("--agent")?,
                        project,
                        params: a.values("--param")?,
                        first_message,
                        skip_permissions: a.flag("--skip-permissions")?.then_some(true),
                    }
                }
                None => AgentOp::Open {
                    agent: a.required("--agent")?,
                    project: project_path(&a.required("--project")?)?,
                    params: a.values("--param")?,
                    first_message,
                    shell: a.flag("--shell")?,
                    skip_permissions: a.flag("--skip-permissions")?.then_some(true),
                },
            }
        }
        "close" => AgentOp::Close {
            terminal: term(a.pos("the Terminal")?),
        },
        "name" => {
            let clear = a.flag("--clear")?;
            let terminal = term(a.pos("the Terminal")?);
            let name = if clear {
                None
            } else {
                Some(a.pos("the name (or --clear)")?)
            };
            AgentOp::Name { terminal, name }
        }
        "relaunch" => {
            let params = a.values("--param")?;
            let skip_permissions = a
                .value("--skip-permissions")?
                .map(|v| on_off(&v, "--skip-permissions"))
                .transpose()?;
            AgentOp::Relaunch {
                terminal: term(a.pos("the Terminal")?),
                params: (!params.is_empty()).then_some(params),
                skip_permissions,
            }
        }
        "send" => {
            let file = a.value("--file")?;
            let target = term(a.pos("the target Terminal")?);
            let text = match (file, a.items.is_empty()) {
                (Some(f), true) => read_file(&f)?,
                (Some(_), false) => return Err("give the text or --file, not both".into()),
                (None, _) => match a.pos("the text (or --file, or - for standard input)")? {
                    t if t == "-" => read_limited(stdin, "standard input")?,
                    t => t,
                },
            };
            AgentOp::Send { target, text }
        }
        "read" => AgentOp::Read {
            limit: a.number("--limit")?,
            before: a.value("--before")?,
            target: term(a.pos("the target Terminal")?),
        },
        "wait" => AgentOp::Wait {
            reply: a
                .value("--reply")?
                .map(|v| uuid(&v, "--reply"))
                .transpose()?,
            after: a.number("--after")?,
            run: a.number("--run")?,
            timeout_s: a.number("--timeout")?,
            target: term(a.pos("the target Terminal")?),
        },
        "answer" => AgentOp::Answer {
            prompt: a.number("--prompt")?.ok_or("--prompt is required")?,
            option: a.number("--option")?.ok_or("--option is required")?,
            target: term(a.pos("the target Terminal")?),
        },
        "link" => {
            let sub = a.pos("add or remove")?;
            let holder = a.value("--holder")?.map(term);
            let target = term(a.required("--target")?);
            match sub.as_str() {
                "add" => AgentOp::LinkAdd {
                    holder,
                    target,
                    answer_prompts: a.flag("--answer-prompts")?,
                },
                "remove" => AgentOp::LinkRemove { holder, target },
                other => return Err(format!("link add or link remove, not {other}")),
            }
        }
        "ring" => ring(&mut a, stdin)?,
        other => return Err(format!("unknown operation: {other}")),
    };
    a.done()?;
    Ok(Parsed::Run { socket, op })
}
