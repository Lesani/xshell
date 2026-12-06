#![cfg(unix)]
//! The Startup Parameter rules against the real agent CLIs' parsers (Lesani/xshell#141, A17):
//! abbreviations, joined short options, an option split from its value, and quoted
//! dash-leading words. Each case splits entries with `startup_params::words` as the planner
//! does and hands the words to the installed CLI in a way that starts nothing: an empty
//! home, no terminal, no input, offline. A case is skipped when the CLI is not installed
//! (set `XSHELL_REQUIRE_REAL_CLIS=1` to fail instead).
//!
//! What "accepted" looks like per CLI, after parsing succeeded: Claude Code falls into print
//! mode without a prompt ("Input must be provided"), or names the session it could not
//! find; Codex fails on its missing home; Pi finds no models. A parse error is Claude's
//! `unknown option`/`argument missing`, Codex's `unexpected argument`, Pi's `Unknown option`.

use std::process::{Command, Stdio};
use xshell_core::startup_params::{words, RefusalCode};

#[derive(Debug, PartialEq)]
enum Parse {
    Accepted,
    Rejected,
}

fn installed(bin: &str) -> bool {
    let found = Command::new("sh")
        .args(["-c", &format!("command -v {bin}")])
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !found {
        assert!(
            std::env::var_os("XSHELL_REQUIRE_REAL_CLIS").is_none(),
            "{bin} is not installed"
        );
        eprintln!("skipped: {bin} is not installed");
    }
    found
}

/// Run `bin` with `args` where it starts nothing, and classify its parse.
fn parse(bin: &str, args: &[String]) -> Parse {
    let home = tempfile::tempdir().unwrap();
    // GNU `timeout` where there is one; macOS has none, so perl's alarm bounds the run.
    let has_timeout = Command::new("sh")
        .args(["-c", "command -v timeout"])
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let mut bounded = if has_timeout {
        let mut c = Command::new("timeout");
        c.arg("20");
        c
    } else {
        let mut c = Command::new("perl");
        c.args(["-e", "alarm shift; exec @ARGV or die", "20"]);
        c
    };
    let out = bounded
        .arg(bin)
        .args(args)
        .env("HOME", home.path())
        .env("CODEX_HOME", home.path().join("absent"))
        .env("PI_CODING_AGENT_DIR", home.path().join("pi-agent"))
        .env("PI_OFFLINE", "1")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let (ok, bad): (&[&str], &[&str]) = match bin {
        "claude" => (
            &[
                "Input must be provided",
                "--resume requires a valid session",
            ],
            &[
                "unknown option",
                "argument missing",
                "error: too many arguments",
            ],
        ),
        "codex" => (
            &["Error finding codex home"],
            &["unexpected argument", "error: "],
        ),
        "pi" => (&["No models available"], &["Unknown option", "Error:"]),
        _ => unreachable!(),
    };
    if bad.iter().any(|b| text.contains(b)) {
        Parse::Rejected
    } else if ok.iter().any(|o| text.contains(o)) {
        Parse::Accepted
    } else {
        panic!("{bin} {args:?}: cannot tell: {text}");
    }
}

fn argv(agent: &str, entries: &[&str]) -> Vec<String> {
    let list: Vec<String> = entries.iter().map(|s| s.to_string()).collect();
    words(agent, &list).unwrap_or_else(|r| panic!("{entries:?} refused: {r}"))
}

fn raw(words: &[&str]) -> Vec<String> {
    words.iter().map(|s| s.to_string()).collect()
}

fn refused(agent: &str, entry: &str) -> RefusalCode {
    words(agent, &[entry.to_string()])
        .map(|w| panic!("{entry} accepted as {w:?}"))
        .unwrap_err()
        .code
}

#[test]
fn claude_code_parser() {
    if !installed("claude") {
        return;
    }
    // Abbreviations are not expanded: matching exact names is enough.
    assert_eq!(parse("claude", &raw(&["--resum", "x"])), Parse::Rejected);
    assert_eq!(
        parse("claude", &raw(&["--session-i", "x"])),
        Parse::Rejected
    );
    // A joined short option takes the rest as its value: `-rx` is `--resume x`, refused.
    assert_eq!(parse("claude", &raw(&["-rx"])), Parse::Accepted);
    assert_eq!(refused("claude", "-rx"), RefusalCode::Managed);
    // `-dc` is debug with filter `c`, not `--continue`: allowed.
    assert_eq!(parse("claude", &argv("claude", &["-dc"])), Parse::Accepted);
    // An option split from its value fails on its own: a bare value entry is refused.
    assert_eq!(parse("claude", &raw(&["--model"])), Parse::Rejected);
    assert_eq!(refused("claude", "opus"), RefusalCode::NotOption);
    // Quoted words split as the shell would, dash-leading ones included.
    assert_eq!(
        parse("claude", &argv("claude", &["'--model' \"opus\""])),
        Parse::Accepted
    );
    // A value that looks like a managed option is taken as the value by the parser; xshell
    // refuses it anyway (no arity tables: the conservative false positive).
    assert_eq!(
        parse("claude", &raw(&["--append-system-prompt", "--resume"])),
        Parse::Accepted
    );
    assert_eq!(
        refused("claude", "--append-system-prompt \"--resume\""),
        RefusalCode::Managed
    );
    // The words go after xshell's own arguments and are accepted there.
    let mut args = raw(&["--session-id", "11111111-2222-3333-4444-555555555555"]);
    args.extend(argv("claude", &["--model opus", "--effort high"]));
    assert_eq!(parse("claude", &args), Parse::Accepted);
}

#[test]
fn codex_parser() {
    if !installed("codex") {
        return;
    }
    // clap refuses abbreviations.
    assert_eq!(parse("codex", &raw(&["--searc"])), Parse::Rejected);
    // `-cmodel=o3` is `-c model=o3`.
    assert_eq!(
        parse("codex", &argv("codex", &["-cmodel=o3"])),
        Parse::Accepted
    );
    assert_eq!(refused("codex", "-cnotify=x"), RefusalCode::Managed);
    // The hidden alias of the skip flag exists: refused as skip-permissions.
    assert_eq!(parse("codex", &raw(&["--yolo"])), Parse::Accepted);
    assert_eq!(refused("codex", "--yolo"), RefusalCode::SkipPermissions);
    // An option split from its value fails on its own.
    assert_eq!(parse("codex", &raw(&["-m"])), Parse::Rejected);
    // Options after `resume <id>` are taken (the resumed form).
    let mut args = raw(&["resume", "019a0000-0000-7000-8000-000000000001"]);
    args.extend(argv("codex", &["-m o3", "-c model_reasoning_effort=high"]));
    assert_eq!(parse("codex", &args), Parse::Accepted);
    // Quoted words.
    assert_eq!(
        parse("codex", &argv("codex", &["'-c' 'model=\"o3\"'"])),
        Parse::Accepted
    );
}

#[test]
fn pi_parser() {
    if !installed("pi") {
        return;
    }
    // Exact words only.
    assert_eq!(parse("pi", &raw(&["--sessio", "x"])), Parse::Rejected);
    assert_eq!(
        parse("pi", &argv("pi", &["--thinking high"])),
        Parse::Accepted
    );
    // Multi-letter short words are words of their own.
    assert_eq!(parse("pi", &argv("pi", &["-nt"])), Parse::Accepted);
    // An option split from its value fails on its own.
    assert_eq!(parse("pi", &raw(&["--thinking"])), Parse::Rejected);
    assert_eq!(refused("pi", "high"), RefusalCode::NotOption);
    // Quoted words.
    assert_eq!(
        parse("pi", &argv("pi", &["\"--thinking\" 'high'"])),
        Parse::Accepted
    );
    // After xshell's own arguments.
    let mut args = raw(&["--session-id", "01a24af8-0000-7000-8000-00000000000a"]);
    args.extend(argv("pi", &["--thinking high", "--name x"]));
    assert_eq!(parse("pi", &args), Parse::Accepted);
}
