//! `xshelld ctl`: the command line of the agent surface (ADR-0023). It runs one operation
//! against the Daemon on this computer and prints the result: a short text, or with
//! `--json` exactly one JSON object on standard output.
//!
//! Exit codes: 0 done; 1 refused; 2 wrong command line; 3 no Daemon (or one without agent
//! control); 4 a `wait` timed out and can be called again.

mod args;
mod human;

use crate::agent_client::{call_timeout, claim_from_env, CallError, CallFn};
use serde_json::{json, Value};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use xshell_core::agent_status::EVENT_SOCKET_ENV;
use xshell_protocol::agent_control::AgentOp;

pub const EXIT_OK: i32 = 0;
pub const EXIT_REFUSED: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_UNREACHABLE: i32 = 3;
pub const EXIT_TIMEOUT: i32 = 4;

pub use args::{parse, Parsed, HELP};

fn fail(
    json: bool,
    code: &str,
    message: &str,
    exit: i32,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    if json {
        let _ = writeln!(
            out,
            "{}",
            json!({"ok": false, "error": {"code": code, "message": message}})
        );
    } else {
        let _ = writeln!(err, "xshell: {code}: {message}");
    }
    exit
}

/// Run `xshelld ctl <args>`. `send` carries the operation to the Daemon; tests inject one.
pub fn ctl_main(
    args: &[OsString],
    env: &dyn Fn(&str) -> Option<OsString>,
    default_socket: Option<PathBuf>,
    stdin: &mut dyn Read,
    send: &CallFn<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let json = args.iter().any(|a| a == "--json");
    let (socket, op) = match parse(args, stdin) {
        Ok(Parsed::Help) => {
            let _ = write!(out, "{HELP}");
            return EXIT_OK;
        }
        Ok(Parsed::Run { socket, op }) => (socket, op),
        Err(e) => {
            let code = fail(json, "usage", &e, EXIT_USAGE, out, err);
            if !json {
                let _ = writeln!(err, "try: xshelld ctl --help");
            }
            return code;
        }
    };
    let claim = match claim_from_env(env) {
        Ok(c) => c,
        Err(e) => return fail(json, "usage", &e, EXIT_USAGE, out, err),
    };
    let Some(socket) = socket
        .or_else(|| {
            env(EVENT_SOCKET_ENV)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .or(default_socket)
    else {
        return fail(
            json,
            "unreachable",
            "no Daemon socket",
            EXIT_UNREACHABLE,
            out,
            err,
        );
    };
    match send(&socket, claim.as_ref(), &op, call_timeout(&op)) {
        Ok(result) => {
            if json {
                let _ = writeln!(out, "{}", json!({"ok": true, "result": result}));
            } else {
                let _ = write!(out, "{}", human::render(op.name(), &result));
            }
            let timed_out = match op {
                AgentOp::Wait { .. } => result["done"] == Value::Bool(false),
                // No outcome yet: check again with the same removal ID (Sol F7).
                AgentOp::RingRemoval { .. } => result["state"] == "timeout",
                _ => false,
            };
            if timed_out {
                EXIT_TIMEOUT
            } else {
                EXIT_OK
            }
        }
        Err(CallError::Refused(e)) => {
            fail(json, e.code.as_str(), &e.message, EXIT_REFUSED, out, err)
        }
        Err(CallError::Unreachable(m)) => fail(json, "unreachable", &m, EXIT_UNREACHABLE, out, err),
    }
}

/// [`ctl_main`] with the process's environment, standard streams and the real socket.
pub fn ctl_cli(args: &[OsString], default_socket: Option<PathBuf>) -> i32 {
    ctl_main(
        args,
        &|k| std::env::var_os(k),
        default_socket,
        &mut std::io::stdin().lock(),
        &crate::agent_client::call,
        &mut std::io::stdout().lock(),
        &mut std::io::stderr().lock(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_client::CallError;
    use std::sync::Mutex;
    use xshell_protocol::agent_control::{AgentError, CallerClaim, ErrorCode, TerminalArg};

    fn os(s: &str) -> Vec<OsString> {
        shlex(s).into_iter().map(OsString::from).collect()
    }

    /// Words split at spaces; `'…'` keeps spaces.
    fn shlex(s: &str) -> Vec<String> {
        let (mut out, mut cur, mut q, mut any) = (vec![], String::new(), false, false);
        for c in s.chars() {
            match c {
                '\'' => {
                    q = !q;
                    any = true;
                }
                ' ' if !q => {
                    if any || !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                        any = false;
                    }
                }
                c => cur.push(c),
            }
        }
        if any || !cur.is_empty() {
            out.push(cur);
        }
        out
    }

    fn parsed(s: &str) -> AgentOp {
        match parse(&os(s), &mut std::io::empty()).unwrap() {
            Parsed::Run { op, .. } => op,
            Parsed::Help => panic!("help"),
        }
    }

    fn t(s: &str) -> TerminalArg {
        TerminalArg::new(s)
    }

    #[test]
    fn parse_every_op() {
        let a = "a41d0000";
        let req = "6f1c4b9e-0000-4000-8000-000000000001";
        let id: Uuid = req.parse().unwrap();
        use xshell_protocol::agent_control::{RequestedRight, TerminalRef};
        assert_eq!(parsed("whoami"), AgentOp::Whoami);
        assert_eq!(parsed("rights"), AgentOp::Rights { of: None });
        assert_eq!(
            parsed(&format!("rights --of {a}")),
            AgentOp::Rights { of: Some(t(a)) }
        );
        assert_eq!(
            parsed(&format!(
                "request link --target {req} --answer-prompts --reason 'because I need it'"
            )),
            AgentOp::Request {
                right: RequestedRight::Link {
                    target: Some(TerminalRef::local(id)),
                    target_hint: None,
                    answer_prompts: true
                },
                reason: Some("because I need it".into())
            }
        );
        assert_eq!(
            parsed("request control"),
            AgentOp::Request {
                right: RequestedRight::Control,
                reason: None
            }
        );
        assert_eq!(
            parsed(&format!("grant {a} {req}")),
            AgentOp::Grant {
                terminal: t(a),
                request: id,
                target: None,
                answer_prompts: false
            }
        );
        assert_eq!(
            parsed(&format!("decline {a} {req}")),
            AgentOp::Decline {
                terminal: t(a),
                request: id
            }
        );
        assert_eq!(
            parsed(&format!("control {a} on")),
            AgentOp::Control {
                terminal: t(a),
                on: true
            }
        );
        assert_eq!(
            parsed(&format!("control {a} off")),
            AgentOp::Control {
                terminal: t(a),
                on: false
            }
        );
        assert_eq!(
            parsed("request link --target-hint 'the api Terminal'"),
            AgentOp::Request {
                right: RequestedRight::Link {
                    target: None,
                    target_hint: Some("the api Terminal".into()),
                    answer_prompts: false
                },
                reason: None
            }
        );
        assert_eq!(
            parsed(&format!("grant {a} {req} --target b2000000")),
            AgentOp::Grant {
                terminal: t(a),
                request: id,
                target: Some(t("b2000000")),
                answer_prompts: false
            }
        );
        assert_eq!(
            parsed(&format!(
                "grant {a} {req} --answer-prompts --target b2000000"
            )),
            AgentOp::Grant {
                terminal: t(a),
                request: id,
                target: Some(t("b2000000")),
                answer_prompts: true
            }
        );
        assert_eq!(parsed("terminals"), AgentOp::Terminals);
        assert_eq!(parsed("projects"), AgentOp::Projects);
        assert_eq!(
            parsed("open --agent claude --project /w/app --param --model --param opus --first-message hi --shell --skip-permissions"),
            AgentOp::Open {
                agent: "claude".into(),
                project: std::path::absolute("/w/app")
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
                params: vec!["--model".into(), "opus".into()],
                first_message: Some("hi".into()),
                shell: true,
                skip_permissions: Some(true),
            }
        );
        assert_eq!(
            parsed(&format!("close {a}")),
            AgentOp::Close { terminal: t(a) }
        );
        assert_eq!(
            parsed(&format!("name {a} 'my tab'")),
            AgentOp::Name {
                terminal: t(a),
                name: Some("my tab".into())
            }
        );
        assert_eq!(
            parsed(&format!("name {a} --clear")),
            AgentOp::Name {
                terminal: t(a),
                name: None
            }
        );
        assert_eq!(
            parsed(&format!(
                "relaunch {a} --param --model --param x --skip-permissions off"
            )),
            AgentOp::Relaunch {
                terminal: t(a),
                params: Some(vec!["--model".into(), "x".into()]),
                skip_permissions: Some(false)
            }
        );
        assert_eq!(
            parsed(&format!("send {a} 'run the tests'")),
            AgentOp::Send {
                target: t(a),
                text: "run the tests".into()
            }
        );
        assert_eq!(
            parsed(&format!("read {a} --limit 3 --before CUR")),
            AgentOp::Read {
                target: t(a),
                limit: Some(3),
                before: Some("CUR".into())
            }
        );
        assert_eq!(
            parsed(&format!(
                "wait {a} --reply {req} --after 99 --run 2 --timeout 7"
            )),
            AgentOp::Wait {
                target: t(a),
                reply: Some(id),
                after: Some(99),
                run: Some(2),
                timeout_s: Some(7)
            }
        );
        assert_eq!(
            parsed(&format!("answer {a} --prompt 7 --option 1")),
            AgentOp::Answer {
                target: t(a),
                prompt: 7,
                option: 1
            }
        );
        assert_eq!(
            parsed(&format!(
                "link add --holder b2000000 --target {a} --answer-prompts"
            )),
            AgentOp::LinkAdd {
                holder: Some(t("b2000000")),
                target: t(a),
                answer_prompts: true
            }
        );
        assert_eq!(
            parsed(&format!("link remove --target {a}")),
            AgentOp::LinkRemove {
                holder: None,
                target: t(a)
            }
        );
    }

    #[test]
    fn options_stand_anywhere_and_dashes_end_them() {
        assert_eq!(
            parsed("--json send a41d0000 --socket /x/s -- '--not an option'"),
            AgentOp::Send {
                target: t("a41d0000"),
                text: "--not an option".into()
            }
        );
        match parse(&os("--socket /x/s whoami --json"), &mut std::io::empty()).unwrap() {
            Parsed::Run { socket, .. } => assert_eq!(socket, Some(PathBuf::from("/x/s"))),
            _ => panic!(),
        }
    }

    #[test]
    fn send_reads_stdin_and_files() {
        let mut stdin: &[u8] = b"from stdin\nline two";
        match parse(&os("send a41d0000 -"), &mut stdin).unwrap() {
            Parsed::Run {
                op: AgentOp::Send { text, .. },
                ..
            } => {
                assert_eq!(text, "from stdin\nline two")
            }
            _ => panic!(),
        }
        let dir = std::env::temp_dir().join(format!("ctl-args-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("m.txt");
        std::fs::write(&f, "from file").unwrap();
        let a = vec![
            OsString::from("send"),
            "a41d0000".into(),
            "--file".into(),
            f.clone().into(),
        ];
        match parse(&a, &mut std::io::empty()).unwrap() {
            Parsed::Run {
                op: AgentOp::Send { text, .. },
                ..
            } => assert_eq!(text, "from file"),
            _ => panic!(),
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn relative_project_becomes_absolute() {
        match parsed("open --agent claude --project rel/dir") {
            AgentOp::Open { project, .. } => {
                assert!(Path::new(&project).is_absolute(), "{project}");
                assert!(Path::new(&project).ends_with("rel/dir"), "{project}");
            }
            _ => panic!(),
        }
    }

    use std::path::Path;
    use uuid::Uuid;

    type Calls = Mutex<Vec<(PathBuf, Option<CallerClaim>, AgentOp)>>;

    fn run(
        args: &str,
        env: &[(&str, &str)],
        reply: Result<Value, CallError>,
    ) -> (i32, String, String, Calls) {
        let calls: Calls = Mutex::new(vec![]);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let envf = |k: &str| {
            env.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| OsString::from(v))
        };
        let send = |s: &std::path::Path, c: Option<&CallerClaim>, op: &AgentOp, _| {
            calls
                .lock()
                .unwrap()
                .push((s.to_path_buf(), c.cloned(), op.clone()));
            reply.clone()
        };
        let code = ctl_main(
            &os(args),
            &envf,
            Some(PathBuf::from("/default.sock")),
            &mut std::io::empty(),
            &send,
            &mut out,
            &mut err,
        );
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
            calls,
        )
    }

    #[test]
    fn usage_exit_2() {
        for bad in [
            "",
            "frobnicate",
            "send",
            "send a41d0000",
            "wait a41d0000 --timeout x",
            "link add",
            "open --agent claude",
            "rights --bogus",
        ] {
            let (code, out, err, calls) = run(bad, &[], Ok(json!({})));
            assert_eq!(code, EXIT_USAGE, "{bad}: {err}");
            assert!(out.is_empty() && !err.is_empty(), "{bad}");
            assert!(calls.lock().unwrap().is_empty());
        }
        // With --json the error is the one JSON object on stdout.
        let (code, out, err, _) = run("--json nonsense", &[], Ok(json!({})));
        assert_eq!(code, EXIT_USAGE);
        assert!(err.is_empty());
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["ok"], false);
        assert_eq!(v["error"]["code"], "usage");
    }

    const WORDS: &str = "abacus abdomen abide ability able abrasion abreast abroad";

    /// `ctl_main` with `stdin` as standard input.
    fn run_stdin(
        args: &str,
        stdin: &str,
        reply: Result<Value, CallError>,
    ) -> (i32, String, String, Vec<AgentOp>) {
        let calls = Mutex::new(vec![]);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let send = |_: &std::path::Path, _: Option<&CallerClaim>, op: &AgentOp, _| {
            calls.lock().unwrap().push(op.clone());
            reply.clone()
        };
        let code = ctl_main(
            &os(args),
            &|_| None,
            Some(PathBuf::from("/default.sock")),
            &mut stdin.as_bytes(),
            &send,
            &mut out,
            &mut err,
        );
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
            calls.into_inner().unwrap(),
        )
    }

    #[test]
    fn ring_ops_parse_and_take_the_code_from_stdin_only() {
        use xshell_protocol::ring_admin::{DeviceCodeWords, PairExpect};
        assert_eq!(parsed("ring status"), AgentOp::RingStatus);
        assert_eq!(
            parsed("ring remove Zk3q --reason 'sold it'"),
            AgentOp::RingRemove {
                member: "Zk3q".into(),
                reason: Some("sold it".into())
            }
        );
        assert_eq!(
            parsed("ring removal 6f1c4b9e-0000-4000-8000-000000000001 --timeout 5"),
            AgentOp::RingRemoval {
                removal: "6f1c4b9e-0000-4000-8000-000000000001".parse().unwrap(),
                timeout_s: Some(5)
            }
        );
        assert_eq!(
            parsed("ring update --all"),
            AgentOp::RingUpdate {
                members: vec![],
                all: true
            }
        );
        assert_eq!(
            parsed("ring update a b"),
            AgentOp::RingUpdate {
                members: vec!["a".into(), "b".into()],
                all: false
            }
        );
        // Words over several lines and dashes are kept as given (whitespace collapsed).
        let (code, _, _, calls) = run_stdin(
            "ring approve --expect computer -",
            &format!("  {}\n", WORDS.replace(' ', "\n")),
            Ok(json!({"names": ["box"], "version": 4})),
        );
        assert_eq!(code, 0);
        assert_eq!(
            calls,
            vec![AgentOp::RingApprove {
                code: DeviceCodeWords::new(WORDS.into()),
                expect: Some(PairExpect::Computer)
            }]
        );
        // The Debug of the operation never shows the words.
        assert!(!format!("{:?}", calls[0]).contains("abacus"));
        for bad in [
            "ring",
            "ring update",
            "ring update --all a",
            "ring approve",
            "ring frob",
        ] {
            let (code, _, _, calls) = run_stdin(bad, "", Ok(json!({})));
            assert_eq!(code, EXIT_USAGE, "{bad}");
            assert!(calls.is_empty());
        }
    }

    /// R6: on every error path the words appear in no output.
    #[test]
    fn device_code_words_never_appear_in_output() {
        // Given on the command line: refused, not echoed.
        for (json, args) in [
            ("", format!("'{WORDS}'")),
            ("--json ", format!("- {WORDS}")),
            ("", WORDS.to_string()),
        ] {
            let (code, out, err, calls) =
                run_stdin(&format!("{json}ring approve {args}"), "", Ok(json!({})));
            assert_eq!(code, EXIT_USAGE);
            assert!(calls.is_empty());
            assert!(
                !out.contains("abacus") && !err.contains("abacus"),
                "{out}{err}"
            );
        }
        // Malformed input on standard input, and every refusal from the Daemon.
        let inputs = [
            WORDS.to_string(),
            "abacus abdomen zzzz".to_string(),
            format!("{WORDS} {WORDS}"),
            "abacus\u{0}abdomen".to_string(),
            "x".repeat(5000),
        ];
        let refusals = [
            ErrorCode::BadCode,
            ErrorCode::CodeRefused,
            ErrorCode::WrongKind,
            ErrorCode::WouldReplace,
            ErrorCode::RelayBusy,
            ErrorCode::RateLimited,
            ErrorCode::Uncertain,
        ];
        for input in &inputs {
            for json in ["", "--json "] {
                for code in refusals {
                    let e = AgentError::new(code, "refused");
                    let (_, out, err, _) = run_stdin(
                        &format!("{json}ring approve -"),
                        input,
                        Err(CallError::Refused(e)),
                    );
                    for w in ["abacus", "abdomen", "zzzz", "xxxxxxxx"] {
                        assert!(!out.contains(w) && !err.contains(w), "{w}: {out}{err}");
                    }
                }
            }
        }
        // Bytes that are not UTF-8.
        let calls = Mutex::new(0);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let send = |_: &std::path::Path, _: Option<&CallerClaim>, _: &AgentOp, _| {
            *calls.lock().unwrap() += 1;
            Ok(json!({}))
        };
        let code = ctl_main(
            &os("ring approve -"),
            &|_| None,
            None,
            &mut &b"abacus \xff abdomen"[..],
            &send,
            &mut out,
            &mut err,
        );
        assert_eq!(code, EXIT_USAGE);
        assert_eq!(*calls.lock().unwrap(), 0);
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&out),
            String::from_utf8_lossy(&err)
        );
        assert!(!all.contains("abacus"), "{all}");
    }

    #[test]
    fn ring_human_output() {
        let removal = json!({"removal": "6f1c4b9e-0000-4000-8000-000000000001", "state": "pending",
            "member": {"key": "Zk3q", "name": "old laptop", "role": "computer"}, "expiresAtMs": 1});
        let (code, out, _, _) = run_stdin("ring remove Zk3q", "", Ok(removal));
        assert_eq!(code, 0);
        assert_eq!(
            out,
            "Waiting for Desktop approval. Removal ID: 6f1c4b9e-0000-4000-8000-000000000001.\n"
        );
        let (_, out, _, _) = run_stdin(
            "ring update --all",
            "",
            Ok(
                json!({"started": [{"member": "a", "name": "box", "version": "1.6.0", "channel": "dev"}],
                "skipped": [{"member": "b", "name": "nas", "reason": "offline"}]}),
            ),
        );
        assert_eq!(
            out,
            "Started updating box to 1.6.0 (dev).\nSkipped nas: offline.\n"
        );
        for (state, extra, text) in [
            ("removed", json!({"version": 7}), "Removed old laptop.\n"),
            ("declined", json!({}), "Removal declined.\n"),
            ("expired", json!({}), "Removal expired.\n"),
            (
                "timeout",
                json!({}),
                "No outcome yet. Check again with 6f1c4b9e-0000-4000-8000-000000000001.\n",
            ),
            (
                "failed",
                json!({"error": {"code": "no_right", "message": "the requester no longer holds Control"}}),
                "Removal failed: the requester no longer holds Control.\n",
            ),
            (
                "failed",
                json!({"error": {"code": "uncertain", "message": "x"}}),
                "Removal unconfirmed. Check `ring status`.\n",
            ),
        ] {
            let mut v = json!({"removal": "6f1c4b9e-0000-4000-8000-000000000001", "state": state,
                "member": {"key": "Zk3q", "name": "old laptop", "role": "computer"}, "expiresAtMs": 1});
            for (k, x) in extra.as_object().unwrap() {
                v[k] = x.clone();
            }
            let (_, out, _, _) = run_stdin(
                "ring removal 6f1c4b9e-0000-4000-8000-000000000001",
                "",
                Ok(v),
            );
            assert_eq!(out, text, "{state}");
        }
        let (_, out, _, _) = run_stdin(
            "ring approve -",
            "abacus abdomen abide ability able abrasion abreast absence",
            Ok(json!({"names": ["nas"], "version": 4})),
        );
        assert_eq!(out, "Paired nas.\n");
        let (_, out, _, _) = run_stdin("ring status", "", Ok(json!({"inRing": false})));
        assert_eq!(out, "this computer is in no Ring\n");
    }

    /// Sol F7: a removal wait that ends without an outcome exits 4, like `wait`.
    #[test]
    fn ring_removal_timeout_exits_4() {
        let id = "6f1c4b9e-0000-4000-8000-000000000001";
        let timeout = json!({"removal": id, "state": "timeout",
            "member": {"key": "Zk3q", "name": "old laptop", "role": "computer"}, "expiresAtMs": 1});
        let (code, _, _, _) = run_stdin(&format!("ring removal {id}"), "", Ok(timeout));
        assert_eq!(code, EXIT_TIMEOUT);
        let removed = json!({"removal": id, "state": "removed", "version": 7,
            "member": {"key": "Zk3q", "name": "old laptop", "role": "computer"}, "expiresAtMs": 1});
        let (code, _, _, _) = run_stdin(&format!("ring removal {id}"), "", Ok(removed));
        assert_eq!(code, EXIT_OK);
    }

    #[test]
    fn help_exits_0() {
        let (code, out, _, calls) = run("--help", &[], Ok(json!({})));
        assert_eq!(code, 0);
        assert!(out.contains("usage: xshelld ctl"));
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn json_ok_is_one_object() {
        let (code, out, err, _) = run("--json terminals", &[], Ok(json!([{"terminal": "x"}])));
        assert_eq!((code, err.as_str()), (0, ""));
        assert_eq!(out.lines().count(), 1);
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap(),
            json!({"ok": true, "result": [{"terminal": "x"}]})
        );
    }

    #[test]
    fn json_error_shape_exit_1() {
        let e = AgentError::new(ErrorCode::NoRight, "no Link to a41d0000");
        let (code, out, err, _) = run(
            "--json read a41d0000",
            &[],
            Err(CallError::Refused(e.clone())),
        );
        assert_eq!(code, EXIT_REFUSED);
        assert!(err.is_empty());
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap(),
            json!({"ok": false, "error": {"code": "no_right", "message": "no Link to a41d0000"}})
        );
        let (code, out, err, _) = run("read a41d0000", &[], Err(CallError::Refused(e)));
        assert_eq!(code, EXIT_REFUSED);
        assert!(out.is_empty());
        assert!(err.contains("no_right") && err.contains("a41d0000"));
    }

    #[test]
    fn unreachable_exit_3() {
        let (code, out, err, _) = run(
            "--json whoami",
            &[],
            Err(CallError::Unreachable("no Daemon".into())),
        );
        assert_eq!(code, EXIT_UNREACHABLE);
        assert!(err.is_empty());
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap()["error"]["code"],
            "unreachable"
        );
        let (code, ..) = run("whoami", &[], Err(CallError::Unreachable("x".into())));
        assert_eq!(code, EXIT_UNREACHABLE);
    }

    #[test]
    fn refusal_codes_of_the_review_fixes_map_to_exit_1() {
        for code in [
            ErrorCode::UnknownTerminal,
            ErrorCode::CallerUnverified,
            ErrorCode::CallerStaleRun,
        ] {
            let e = AgentError::new(code, "why");
            let (exit, out, _, _) = run("--json whoami", &[], Err(CallError::Refused(e)));
            assert_eq!(exit, EXIT_REFUSED);
            let v: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(v["error"]["code"], code.as_str());
        }
    }

    #[test]
    fn unconfirmed_text_is_said_to_wait_unsent() {
        let sent = json!({"reply": "6f1c4b9e-0000-4000-8000-000000000001", "state": "unconfirmed", "leftInInput": true, "run": 1});
        let (code, out, _, _) = run("send a41d0000 hi", &[], Ok(sent.clone()));
        assert_eq!(code, 0);
        assert!(
            out.contains("unconfirmed") && out.contains("waiting unsent in the target's input box"),
            "{out}"
        );
        assert!(out.contains("do not send keys"), "{out}");
        let (_, out, _, _) = run("--json send a41d0000 hi", &[], Ok(sent));
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap()["result"]["leftInInput"],
            true
        );
        let waited = json!({"done": true, "outcome": "unconfirmed", "leftInInput": true, "resume": {"target": {"terminal": "a"}}});
        let (code, out, _, _) = run("wait a41d0000", &[], Ok(waited));
        assert_eq!(code, 0);
        assert!(
            out.contains("waiting unsent in the target's input box"),
            "{out}"
        );
    }

    #[test]
    fn wait_timeout_exit_4() {
        let timed_out = json!({"done": false, "outcome": "timeout",
            "resume": {"target": {"terminal": "a41d0000"}, "reply": "6f1c4b9e-0000-4000-8000-000000000001", "after": 5, "run": 1}});
        let (code, out, _, _) = run("wait a41d0000 --timeout 1", &[], Ok(timed_out.clone()));
        assert_eq!(code, EXIT_TIMEOUT);
        assert!(out.contains("xshelld ctl wait a41d0000 --reply 6f1c4b9e-0000-4000-8000-000000000001 --after 5 --run 1"), "{out}");
        let (code, out, _, _) = run("--json wait a41d0000", &[], Ok(timed_out));
        assert_eq!(code, EXIT_TIMEOUT);
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["ok"], true);
        let (code, ..) = run(
            "wait a41d0000",
            &[],
            Ok(
                json!({"done": true, "outcome": "finished", "resume": {"target": {"terminal": "a"}}}),
            ),
        );
        assert_eq!(code, 0);
    }

    #[test]
    fn socket_order_and_claim() {
        let id = "6f1c4b9e-0000-4000-8000-0000000000aa";
        let env = [
            ("XSHELL_EVENT_SOCKET", "/env.sock"),
            ("XSHELL_TERMINAL_ID", &format!("{id}.3")),
            ("XSHELL_TERMINAL_KEY", "k3y"),
        ];
        let (_, _, _, calls) = run("whoami", &env, Ok(json!({})));
        let c = calls.lock().unwrap();
        assert_eq!(c[0].0, PathBuf::from("/env.sock"));
        assert_eq!(
            c[0].1,
            Some(CallerClaim {
                terminal: id.parse().unwrap(),
                run: 3,
                key: "k3y".into()
            })
        );
        drop(c);
        let (_, _, _, calls) = run("--socket /flag.sock whoami", &env, Ok(json!({})));
        assert_eq!(calls.lock().unwrap()[0].0, PathBuf::from("/flag.sock"));
        let (_, _, _, calls) = run("whoami", &[], Ok(json!({})));
        let c = calls.lock().unwrap();
        assert_eq!(c[0].0, PathBuf::from("/default.sock"));
        assert_eq!(c[0].1, None);
        drop(c);
        // One half of the claim is no claim; a malformed id is a usage error.
        let (_, _, _, calls) = run("whoami", &[("XSHELL_TERMINAL_ID", id)], Ok(json!({})));
        assert_eq!(calls.lock().unwrap()[0].1, None);
        let (code, ..) = run(
            "whoami",
            &[
                ("XSHELL_TERMINAL_ID", "nonsense"),
                ("XSHELL_TERMINAL_KEY", "k"),
            ],
            Ok(json!({})),
        );
        assert_eq!(code, EXIT_USAGE);
    }

    #[test]
    fn human_output_is_short_text() {
        let (_, out, _, _) = run(
            "terminals",
            &[],
            Ok(
                json!([{"terminal": "a41d0000-1111", "name": "tests", "agent": "claude", "project": "/w", "agentStatus": "finished", "exited": false, "shell": false, "link": {"answerPrompts": false}}]),
            ),
        );
        assert_eq!(out, "a41d0000  claude  finished  tests  /w  link\n");
        let (_, out, _, _) = run(
            "whoami",
            &[],
            Ok(json!({"kind": "user", "hostName": "box", "agentTerminal": false})),
        );
        assert_eq!(out, "you are the user on box\n");
        let (_, out, _, _) = run(
            "send a41d0000 hi",
            &[],
            Ok(
                json!({"reply": "6f1c4b9e-0000-4000-8000-000000000001", "state": "queued", "run": 1}),
            ),
        );
        assert_eq!(out, "reply 6f1c4b9e-0000-4000-8000-000000000001: queued\n");
        let (_, out, _, _) = run(
            "read a41d0000",
            &[],
            Ok(
                json!({"agentStatus": "finished", "entries": [{"id": "1:0", "kind": "agent", "text": "PONG"}], "run": 1}),
            ),
        );
        assert!(
            out.contains("[agent] PONG") && out.contains("data"),
            "{out}"
        );
    }
}
