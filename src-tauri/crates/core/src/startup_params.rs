//! Startup Parameters per agent (Lesani/xshell#141): how an entry splits into argv words and
//! which words xshell refuses because it sets them itself, because they move the session, or
//! because they carry a credential. The limits, the agent-free entry checks and the refusal
//! type are `xshell-protocol`'s ([`xshell_protocol::startup_params`]).
//!
//! An entry splits by POSIX shell quoting and nothing else ([`split_words`]): quotes and
//! backslashes, no expansion of any kind. The first word must be an option. Every word, also
//! a value, is matched against the agent's managed options: without arity tables a value
//! that looks like a managed option is refused too, which errs on the safe side.

use crate::launch::LaunchSpec;
pub use xshell_protocol::startup_params::{
    check_entries, normalize, Refusal, RefusalCode, STARTUP_PARAMETERS_MAX,
    STARTUP_PARAMETER_MAX_BYTES, STARTUP_PARAMETER_REFUSED,
};

/// Split `entry` into argv words by POSIX shell quoting rules: words separated by spaces,
/// `\x` outside quotes is `x`, `'…'` is literal, inside `"…"` a backslash escapes only `$`,
/// `` ` ``, `"` and `\`. No expansion, no substitution, no comments, no operators. The error
/// is the English reason.
pub fn split_words(entry: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    // A word has started (also an empty quoted one).
    let mut started = false;
    let mut it = entry.chars();
    while let Some(c) = it.next() {
        match c {
            ' ' => {
                if started {
                    words.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            '\\' => {
                let n = it.next().ok_or("ends with a backslash")?;
                cur.push(n);
                started = true;
            }
            '\'' => {
                started = true;
                loop {
                    match it.next() {
                        Some('\'') => break,
                        Some(c) => cur.push(c),
                        None => return Err("has a quote that is not closed".into()),
                    }
                }
            }
            '"' => {
                started = true;
                loop {
                    match it.next() {
                        Some('"') => break,
                        Some('\\') => match it.next() {
                            Some(n @ ('$' | '`' | '"' | '\\')) => cur.push(n),
                            Some(n) => {
                                cur.push('\\');
                                cur.push(n);
                            }
                            None => return Err("has a quote that is not closed".into()),
                        },
                        Some(c) => cur.push(c),
                        None => return Err("has a quote that is not closed".into()),
                    }
                }
            }
            c => {
                cur.push(c);
                started = true;
            }
        }
    }
    if started {
        words.push(cur);
    }
    Ok(words)
}

/// What one agent CLI's options look like to xshell.
struct Rules {
    /// Long option names (without `--`) xshell refuses, with why.
    long: &'static [(&'static str, RefusalCode)],
    /// Single-dash short letters xshell refuses (clustered CLIs), with why.
    short: &'static [(char, RefusalCode)],
    /// Short letters that take a value: the rest of the word is the value.
    short_value: &'static [char],
    /// Whether short options cluster (`-pc`); else short words match exactly (Pi).
    clusters: bool,
    /// Exact words xshell refuses (CLIs whose short options do not cluster), with why.
    exact: &'static [(&'static str, RefusalCode)],
    /// Long option names whose value is a credential.
    secret_long: &'static [&'static str],
}

use RefusalCode::{Managed, MovesSession, SkipPermissions};

const CLAUDE: Rules = Rules {
    long: &[
        ("session-id", Managed),
        ("resume", Managed),
        ("continue", Managed),
        ("fork-session", Managed),
        ("from-pr", Managed),
        ("teleport", Managed),
        ("cloud", Managed),
        ("environment", Managed),
        ("settings", Managed),
        ("bare", Managed),
        ("safe-mode", Managed),
        ("bg", Managed),
        ("background", Managed),
        ("desktop", Managed),
        ("dangerously-skip-permissions", SkipPermissions),
        ("allow-dangerously-skip-permissions", SkipPermissions),
        ("worktree", MovesSession),
    ],
    short: &[('r', Managed), ('c', Managed), ('w', MovesSession)],
    short_value: &['d', 'n', 'r', 'w'],
    clusters: true,
    exact: &[],
    secret_long: &[],
};

const CODEX: Rules = Rules {
    long: &[
        ("dangerously-bypass-approvals-and-sandbox", SkipPermissions),
        ("yolo", SkipPermissions),
        ("last", Managed),
        ("cd", MovesSession),
        ("worktree", MovesSession),
        ("remote", MovesSession),
    ],
    short: &[('C', MovesSession)],
    short_value: &['c', 'i', 'm', 'p', 's', 'C', 'a'],
    clusters: true,
    exact: &[],
    secret_long: &[],
};

const PI: Rules = Rules {
    long: &[
        ("session-id", Managed),
        ("session", Managed),
        ("fork", Managed),
        ("continue", Managed),
        ("resume", Managed),
        ("no-session", Managed),
        ("session-dir", MovesSession),
        ("agent-dir", MovesSession),
    ],
    short: &[],
    short_value: &[],
    clusters: false,
    exact: &[("-c", Managed), ("-r", Managed)],
    secret_long: &["api-key"],
};

const CURSOR: Rules = Rules {
    long: &[("resume", Managed)],
    ..OTHER
};
const OPENCODE: Rules = Rules {
    long: &[("session", Managed)],
    ..OTHER
};
const ANTIGRAVITY: Rules = Rules {
    long: &[("conversation", Managed)],
    ..OTHER
};
const OTHER: Rules = Rules {
    long: &[],
    short: &[],
    short_value: &[],
    clusters: false,
    exact: &[],
    secret_long: &[],
};

fn rules(agent_bin: &str) -> &'static Rules {
    match agent_bin {
        "claude" => &CLAUDE,
        "codex" => &CODEX,
        "pi" => &PI,
        "cursor-agent" => &CURSOR,
        "opencode" => &OPENCODE,
        "agy" => &ANTIGRAVITY,
        _ => &OTHER,
    }
}

/// The `-c`/`--config` keys of Codex that xshell sets itself (`codex_overrides`).
const CODEX_MANAGED_KEYS: &[&[&str]] = &[
    &["notify"],
    &["tui", "notifications"],
    &["tui", "notification_method"],
    &["tui", "notification_condition"],
];

/// A Codex config key whose value is a credential: a segment that names a token, key,
/// secret or password, or HTTP headers (which carry `Authorization`).
fn codex_secret_key(key: &[String]) -> bool {
    key.iter().any(|seg| {
        let s = seg.to_ascii_lowercase();
        // `token` as a name of its own (`experimental_bearer_token`), not a count
        // (`model_auto_compact_token_limit`, `max_output_tokens`).
        s == "token"
            || s.ends_with("_token")
            || ["api_key", "apikey", "secret", "password"]
                .iter()
                .any(|w| s.contains(w))
            || s == "http_headers"
    })
}

/// A Codex config key whose value Codex runs through a shell (`sh -c` / `cmd.exe /C`): the
/// MCP `http_headers_helper` (Codex 0.174) and its siblings (`…_helper_env_vars`,
/// `…_helper_refresh_interval_ms`). Any segment named `…_helper` or holding `_helper_`.
fn codex_shell_key(key: &[String]) -> bool {
    key.iter().any(|seg| {
        let s = seg.to_ascii_lowercase();
        s == "helper" || s.ends_with("_helper") || s.contains("_helper_")
    })
}

/// The dotted key of a Codex `-c` value: the text before the first `=`, split on `.`, each
/// segment trimmed and stripped of one pair of surrounding `"`.
fn codex_key(value: &str) -> Vec<String> {
    let key = value.split_once('=').map_or(value, |(k, _)| k);
    key.split('.')
        .map(|seg| {
            let seg = seg.trim();
            seg.strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(seg)
                .to_string()
        })
        .collect()
}

/// Whether a configuration value is inline structured configuration: a TOML or JSON table
/// (`{…}`) or an array that holds one (`[{…}]`). A table may hide a credential or a command
/// in any of its fields; such configuration goes in a file, which the option names.
// Accepted false positive (review): a path that starts with `{` reads as inline.
fn inline_structured(value: &str) -> bool {
    let v = value.trim_start();
    v.starts_with('{') || (v.starts_with('[') && v.contains('{'))
}

/// Why a Codex `-c` value is refused, if it is.
fn codex_config(value: &str) -> Option<RefusalCode> {
    let key = codex_key(value);
    if codex_secret_key(&key) {
        return Some(RefusalCode::Secret);
    }
    if codex_shell_key(&key) {
        return Some(RefusalCode::ShellValue);
    }
    if value
        .split_once('=')
        .is_some_and(|(_, v)| inline_structured(v))
    {
        return Some(RefusalCode::InlineConfig);
    }
    CODEX_MANAGED_KEYS
        .iter()
        .any(|m| {
            let n = m.len().min(key.len());
            n > 0 && m[..n].iter().zip(&key[..n]).all(|(a, b)| *a == b)
        })
        .then_some(Managed)
}

/// Claude Code options that take inline JSON as well as a path: inline is refused.
const CLAUDE_JSON_OPTIONS: &[&str] = &["mcp-config", "settings", "agents", "json-schema"];

/// The subcommands of each CLI (from its `--help`): a word that names one may select another
/// command than the session (`codex --search resume`), wherever it stands in an entry.
// Accepted false positive (review): matched anywhere, so a value such as `--model exec` is refused.
fn subcommands(agent_bin: &str) -> &'static [&'static str] {
    match agent_bin {
        "claude" => &[
            "accept-program",
            "agents",
            "attach",
            "auth",
            "auto-mode",
            "doctor",
            "gateway",
            "import",
            "install",
            "logs",
            "mcp",
            "plugin",
            "plugins",
            "purge",
            "respawn",
            "rm",
            "setup-token",
            "stop",
            "kill",
            "ultrareview",
            "update",
            "upgrade",
        ],
        "codex" => &[
            "agents",
            "exec",
            "e",
            "review",
            "login",
            "logout",
            "mcp",
            "plugin",
            "app-server",
            "remote-control",
            "completion",
            "update",
            "doctor",
            "sandbox",
            "debug",
            "apply",
            "a",
            "resume",
            "queue",
            "archive",
            "delete",
            "migrate-rollouts",
            "unarchive",
            "fork",
            "cloud",
            "exec-server",
            "features",
            "help",
        ],
        "pi" => &[
            "install",
            "remove",
            "uninstall",
            "update",
            "list",
            "config",
            "auth",
            "mcp",
        ],
        _ => &[],
    }
}

/// One refused word: why, the word for the reason, and for a credential or inline
/// configuration the form the entry is shown in instead of its text.
struct Hit {
    code: RefusalCode,
    word: String,
    shown: Option<String>,
}

fn hit(code: RefusalCode, word: &str) -> Hit {
    Hit {
        code,
        word: word.to_string(),
        shown: None,
    }
}

/// A hit whose entry must not be echoed: shown as `<option> …`.
fn hidden(code: RefusalCode, option: &str) -> Hit {
    Hit {
        code,
        word: option.to_string(),
        shown: Some(format!("{option} …")),
    }
}

/// Every refused word of `words` (one entry) for `agent_bin`, in word order.
fn scan_all(agent_bin: &str, words: &[String]) -> Vec<Hit> {
    let r = rules(agent_bin);
    let subs = subcommands(agent_bin);
    let next = |i: usize| words.get(i + 1).map(String::as_str);
    let mut hits = Vec::new();
    for (i, w) in words.iter().enumerate() {
        if let Some(body) = w.strip_prefix("--").filter(|b| !b.is_empty()) {
            let (name, inline) = match body.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (body, None),
            };
            let value = || inline.or(next(i));
            if r.secret_long.contains(&name) {
                hits.push(hidden(RefusalCode::Secret, &format!("--{name}")));
            }
            // The reason names the option only, never a value given with `=`.
            let opt = format!("--{name}");
            if let Some((_, code)) = r.long.iter().find(|(n, _)| *n == name) {
                hits.push(hit(*code, &opt));
            }
            if agent_bin == "claude"
                && name == "permission-mode"
                && value() == Some("bypassPermissions")
            {
                hits.push(hit(SkipPermissions, &opt));
            }
            if agent_bin == "claude" && CLAUDE_JSON_OPTIONS.contains(&name) {
                // Its value, or the words up to the next option (`--mcp-config` takes several).
                let mut values: Vec<&str> = inline.into_iter().collect();
                if inline.is_none() {
                    values.extend(
                        words[i + 1..]
                            .iter()
                            .map(String::as_str)
                            .take_while(|v| !v.starts_with('-')),
                    );
                }
                if values.iter().any(|v| inline_structured(v)) {
                    hits.push(hidden(RefusalCode::InlineConfig, &format!("--{name}")));
                }
            }
            if agent_bin == "codex" && name == "config" {
                if let Some(code) = value().and_then(codex_config) {
                    hits.push(config_hit(code, "--config", value()));
                }
            }
            continue;
        }
        if !w.starts_with('-') && subs.contains(&w.as_str()) {
            hits.push(hit(RefusalCode::NotOption, w));
        }
        if let Some((_, code)) = r.exact.iter().find(|(e, _)| e == w) {
            hits.push(hit(*code, w));
        }
        let Some(letters) = w.strip_prefix('-').filter(|l| !l.is_empty() && r.clusters) else {
            continue;
        };
        for (at, c) in letters.char_indices() {
            if let Some((_, code)) = r.short.iter().find(|(s, _)| *s == c) {
                hits.push(hit(*code, &format!("-{c}")));
                break;
            }
            if r.short_value.contains(&c) {
                if agent_bin == "codex" && c == 'c' {
                    let rest = &letters[at + c.len_utf8()..];
                    let rest = rest.strip_prefix('=').unwrap_or(rest);
                    let value = if rest.is_empty() { next(i) } else { Some(rest) };
                    if let Some(code) = value.and_then(codex_config) {
                        hits.push(config_hit(code, "-c", value));
                    }
                }
                break;
            }
        }
    }
    hits
}

/// A refused Codex `-c` value. A credential or inline configuration is shown as the option
/// and the key only (`-c model_providers.x=…`), never its value.
fn config_hit(code: RefusalCode, option: &str, value: Option<&str>) -> Hit {
    match code {
        RefusalCode::Secret | RefusalCode::InlineConfig | RefusalCode::ShellValue => {
            let key = value
                .and_then(|v| v.split_once('='))
                .map(|(k, _)| k.trim())
                .filter(|k| !k.is_empty() && !codex_secret_key(&codex_key(k)));
            Hit {
                code,
                word: option.to_string(),
                shown: Some(match key {
                    Some(k) => format!("{option} {k}=…"),
                    None => format!("{option} …"),
                }),
            }
        }
        _ => hit(code, option),
    }
}

/// The rough words of an entry, before it is known to split: spaces separate them, quotes
/// and backslashes are dropped. Used only to find what must not be echoed before anything
/// else may echo the entry.
fn rough_words(entry: &str) -> Vec<String> {
    entry
        .split(' ')
        .filter(|w| !w.is_empty())
        .map(|w| {
            w.chars()
                .filter(|c| !matches!(c, '\'' | '"' | '\\'))
                .collect()
        })
        .collect()
}

/// The form `entry` may be shown in: in every refusal, its reason and every log line,
/// whatever the refusal is for. Its text, unless it holds a recognized credential option
/// (`<option> …`), inline structured configuration (`--mcp-config …`, `-c <key>=…`) or a
/// value the agent runs through a shell (`-c <key>=…`). Decided apart from why the entry is
/// refused: a managed `--settings '{…}'` is shown as `--settings …` too.
pub fn shown(agent_bin: &str, entry: &str) -> String {
    let mut hits = scan_all(agent_bin, &rough_words(entry));
    if let Ok(ws) = split_words(entry.trim()) {
        hits.extend(scan_all(agent_bin, &ws));
    }
    let secret = hits
        .iter()
        .find(|h| h.code == RefusalCode::Secret && h.shown.is_some());
    secret
        .or_else(|| hits.iter().find(|h| h.shown.is_some()))
        .and_then(|h| h.shown.clone())
        .unwrap_or_else(|| entry.trim().to_string())
}

/// A credential anywhere in `list`, refused first so no other check echoes it.
pub fn check_secrets(agent_bin: &str, list: &[String]) -> Result<(), Refusal> {
    for e in list {
        let mut hits = scan_all(agent_bin, &rough_words(e));
        if let Ok(ws) = split_words(e.trim()) {
            hits.extend(scan_all(agent_bin, &ws));
        }
        if let Some(h) = hits.into_iter().find(|h| h.code == RefusalCode::Secret) {
            return Err(refusal_for(agent_bin, e, h));
        }
    }
    Ok(())
}

fn refusal_for(agent_bin: &str, entry: &str, h: Hit) -> Refusal {
    let e = h.shown.clone().unwrap_or_else(|| shown(agent_bin, entry));
    let w = &h.word;
    let reason = match h.code {
        RefusalCode::Secret => {
            format!("{w} takes a credential, which would be stored and shown on every device")
        }
        RefusalCode::SkipPermissions => {
            format!("sets {w}, which is the skip-permissions setting of {agent_bin}")
        }
        RefusalCode::MovesSession => {
            format!("sets {w}, which moves the session out of the Terminal's directory or storage")
        }
        RefusalCode::InlineConfig => {
            format!("gives {w} inline configuration: put it in a file and name the file")
        }
        RefusalCode::ShellValue => {
            format!("sets a value of {w} that {agent_bin} runs through a shell")
        }
        RefusalCode::NotOption => format!("names the {w} command of {agent_bin}"),
        _ => format!("sets {w}, which xshell sets itself for {agent_bin}"),
    };
    Refusal::new(e, h.code, reason)
}

/// The argv words of `list` for `agent_bin`, in order, after every check: first a credential
/// anywhere (so no other refusal echoes it), then the agent-free entry checks
/// ([`check_entries`]), then per entry the split, the first-word rule, `--`, and the agent's
/// rules (managed, skip-permissions, session-moving, credential, shell-valued and inline
/// configuration, subcommand names). A refusal never shows a recognized credential.
pub fn words(agent_bin: &str, list: &[String]) -> Result<Vec<String>, Refusal> {
    words_inner(agent_bin, list).map_err(|mut r| {
        // Every refusal shows its entry in the displayable form, whatever its reason.
        if let Some(raw) = list.iter().find(|raw| raw.trim() == r.entry) {
            r.entry = shown(agent_bin, raw);
        }
        r
    })
}

fn words_inner(agent_bin: &str, list: &[String]) -> Result<Vec<String>, Refusal> {
    check_secrets(agent_bin, list)?;
    check_entries(list)?;
    let mut out = Vec::new();
    for raw in list {
        let e = raw.trim();
        let ws = split_words(e).map_err(|why| Refusal::new(e, RefusalCode::CannotSplit, why))?;
        let first_is_option = ws
            .first()
            .is_some_and(|w| w.starts_with('-') && w.chars().count() > 1);
        if !first_is_option {
            return Err(Refusal::new(
                e,
                RefusalCode::NotOption,
                "does not start with an option",
            ));
        }
        if ws.iter().any(|w| w == "--") {
            return Err(Refusal::new(e, RefusalCode::BareSeparator, "contains --"));
        }
        if let Some(h) = scan_all(agent_bin, &ws).into_iter().next() {
            return Err(refusal_for(agent_bin, e, h));
        }
        out.extend(ws);
    }
    Ok(out)
}

/// Whether `spec` carries Startup Parameters (a non-empty list).
pub fn has(spec: &LaunchSpec) -> bool {
    spec.startup_parameters
        .as_ref()
        .is_some_and(|l| !l.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(s: &str) -> Vec<String> {
        split_words(s).unwrap()
    }

    #[test]
    fn split_plain_words() {
        assert_eq!(split("--model opus"), ["--model", "opus"]);
        assert_eq!(split("--a   b "), ["--a", "b"]);
    }

    #[test]
    fn split_single_quotes_literal() {
        assert_eq!(split(r#"--x 'a "b" \c $d'"#), ["--x", r#"a "b" \c $d"#]);
    }

    #[test]
    fn split_double_quote_posix_escapes() {
        assert_eq!(
            split(r#"--x "a \$ \` \" \\ \n b""#),
            ["--x", r#"a $ ` " \ \n b"#]
        );
    }

    #[test]
    fn split_backslash_outside_quotes() {
        assert_eq!(split(r"--x a\ b \'c"), ["--x", "a b", "'c"]);
    }

    #[test]
    fn split_no_expansion() {
        assert_eq!(
            split("--x $HOME `x` ~/a #x a;b * a|b a&b <a >b (x)"),
            ["--x", "$HOME", "`x`", "~/a", "#x", "a;b", "*", "a|b", "a&b", "<a", ">b", "(x)"]
        );
    }

    #[test]
    fn split_adjacent_parts_join() {
        assert_eq!(split(r#"a"b c"d'e f'g"#), ["ab cde fg"]);
    }

    #[test]
    fn split_empty_quoted_word() {
        assert_eq!(split("--x '' \"\""), ["--x", "", ""]);
    }

    #[test]
    fn split_unclosed_quote_refused() {
        assert!(split_words("--x 'a").is_err());
        assert!(split_words("--x \"a").is_err());
        assert!(split_words("--x \"a\\").is_err());
    }

    #[test]
    fn split_trailing_backslash_refused() {
        assert_eq!(split_words("--x a\\").unwrap_err(), "ends with a backslash");
    }

    fn check(agent: &str, entry: &str) -> Result<Vec<String>, (RefusalCode, String)> {
        words(agent, &[entry.to_string()]).map_err(|r| (r.code, r.entry))
    }

    fn code(agent: &str, entry: &str) -> Option<RefusalCode> {
        check(agent, entry).err().map(|e| e.0)
    }

    #[test]
    fn first_word_must_be_option() {
        for e in ["update", "resume", "hello", "@f", "-", "'' --a"] {
            assert_eq!(code("claude", e), Some(RefusalCode::NotOption), "{e}");
        }
        assert_eq!(
            check("claude", "--model x"),
            Ok(vec!["--model".into(), "x".into()])
        );
        // A quoted dash-leading word is an option word too.
        assert_eq!(
            check("claude", "'--model' x"),
            Ok(vec!["--model".into(), "x".into()])
        );
    }

    #[test]
    fn separator_word_refused() {
        assert_eq!(code("claude", "--"), Some(RefusalCode::BareSeparator));
        assert_eq!(
            code("claude", "--model x -- y"),
            Some(RefusalCode::BareSeparator)
        );
        assert_eq!(
            code("pi", "--thinking '--'"),
            Some(RefusalCode::BareSeparator)
        );
    }

    #[test]
    fn refusal_names_entry_as_json() {
        let r = words("claude", &[r#"--resume "a\"b""#.to_string()]).unwrap_err();
        let s = r.to_string();
        assert!(
            s.starts_with(r#"startup parameter refused: "--resume \"a\\\"b\"": managed: "#),
            "{s}"
        );
        assert_eq!(Refusal::parse(&s), Some(r));
    }

    #[test]
    fn claude_managed_refused() {
        use RefusalCode::*;
        for (e, c) in [
            ("--resume x", Managed),
            ("--resume=x", Managed),
            ("-r x", Managed),
            ("-rx", Managed),
            ("-pr", Managed),
            ("-c", Managed),
            ("-pc", Managed),
            ("--continue", Managed),
            ("--session-id=x", Managed),
            ("--fork-session", Managed),
            ("--from-pr 3", Managed),
            ("--teleport", Managed),
            ("--cloud", Managed),
            ("--environment e", Managed),
            ("--settings f", Managed),
            ("--settings={}", Managed),
            ("--bare", Managed),
            ("--safe-mode", Managed),
            ("--bg", Managed),
            ("--background", Managed),
            ("--desktop", Managed),
            ("--worktree", MovesSession),
            ("-w", MovesSession),
            ("-w name", MovesSession),
            ("--dangerously-skip-permissions", SkipPermissions),
            ("--allow-dangerously-skip-permissions", SkipPermissions),
            ("--permission-mode bypassPermissions", SkipPermissions),
            ("--permission-mode=bypassPermissions", SkipPermissions),
            // Conservative: a value that looks like a managed option is refused too.
            ("--append-system-prompt \"--resume\"", Managed),
        ] {
            assert_eq!(code("claude", e), Some(c), "{e}");
        }
    }

    #[test]
    fn claude_allowed() {
        for e in [
            "--model opus",
            "--model=opus",
            "--effort high",
            "--permission-mode plan",
            "-dc",
            "-d api",
            "-n name",
            "--add-dir a b",
            "--append-system-prompt \"be brief\"",
            "--mcp-config ./mcp.json",
            "--mcp-config a.json b.json",
            "--agents ./agents.json",
            "--verbose",
            "--restricted",
        ] {
            assert!(check("claude", e).is_ok(), "{e}: {:?}", check("claude", e));
        }
    }

    #[test]
    fn codex_managed_refused() {
        use RefusalCode::*;
        for (e, c) in [
            (
                "--dangerously-bypass-approvals-and-sandbox",
                SkipPermissions,
            ),
            ("--yolo", SkipPermissions),
            ("-c notify=[]", Managed),
            ("-cnotify=x", Managed),
            ("-c=notify=x", Managed),
            ("--config notify=x", Managed),
            ("--config=notify=x", Managed),
            ("-c tui.notifications=[]", Managed),
            ("-c tui={}", InlineConfig),
            ("-c tui.notifications=[]", Managed),
            ("-c ' notify =x'", Managed),
            ("-c '\"notify\"=x'", Managed),
            ("-c notify.x=1", Managed),
            ("--last", Managed),
            ("-C dir", MovesSession),
            ("-Cdir", MovesSession),
            ("--cd dir", MovesSession),
            ("--worktree", MovesSession),
            ("--remote ws://x", MovesSession),
        ] {
            assert_eq!(code("codex", e), Some(c), "{e}");
        }
    }

    #[test]
    fn codex_allowed() {
        for e in [
            "-m o3",
            "-c model=\"o3\"",
            "-c model_reasoning_effort=high",
            "-c tui.theme=x",
            "--search",
            "-s workspace-write",
            "--enable x",
            "-a on-request",
            // Token counts are not credentials.
            "-c model_auto_compact_token_limit=100000",
            "-c model_max_output_tokens=4000",
        ] {
            assert!(check("codex", e).is_ok(), "{e}: {:?}", check("codex", e));
        }
    }

    #[test]
    fn pi_managed_refused() {
        use RefusalCode::*;
        for (e, c) in [
            ("--session-id x", Managed),
            ("--session-id=x", Managed),
            ("--session x", Managed),
            ("--fork x", Managed),
            ("-c", Managed),
            ("--continue", Managed),
            ("-r", Managed),
            ("--resume", Managed),
            ("--no-session", Managed),
            ("--session-dir d", MovesSession),
            ("--agent-dir d", MovesSession),
        ] {
            assert_eq!(code("pi", e), Some(c), "{e}");
        }
    }

    #[test]
    fn pi_allowed() {
        for e in [
            "--model sonnet:high",
            "--thinking high",
            "-t read,bash",
            "-nt",
            "--name x",
            // A4: a user's own extension does not replace xshell's.
            "--extension p",
            "-e p",
        ] {
            assert!(check("pi", e).is_ok(), "{e}: {:?}", check("pi", e));
        }
    }

    /// A6/A16: a credential is refused and never echoed, whatever else is wrong with it.
    #[test]
    fn secrets_refused_without_echo() {
        for (agent, e, shown) in [
            ("pi", "--api-key sk-123", "--api-key …"),
            ("pi", "--api-key=sk-123", "--api-key …"),
            ("pi", "'--api-key' 'sk-123'", "--api-key …"),
            // Also when another check would refuse it first and echo it.
            ("pi", "--api-key 'sk-123", "--api-key …"),
            ("pi", "--api-key sk-\t123", "--api-key …"),
            (
                "codex",
                "-c model_providers.x.experimental_bearer_token=sk-1",
                "-c …",
            ),
            (
                "codex",
                "--config=model_providers.x.http_headers={a=1}",
                "--config …",
            ),
            ("codex", "-c foo.api_key=sk-1", "-c …"),
        ] {
            let r = words(agent, &[e.to_string()]).unwrap_err();
            assert_eq!(r.code, RefusalCode::Secret, "{e}");
            assert_eq!(r.entry, shown, "{e}");
            assert!(!r.to_string().contains("sk-"), "{r}");
        }
        // A duplicate of a credential is refused as a credential, not echoed as a duplicate.
        let r = words(
            "pi",
            &["--api-key a1".to_string(), "--api-key a1".to_string()],
        )
        .unwrap_err();
        assert_eq!(r.code, RefusalCode::Secret);
    }

    #[test]
    fn other_agents_minimal_rules() {
        assert_eq!(
            code("cursor-agent", "--resume=x"),
            Some(RefusalCode::Managed)
        );
        assert_eq!(code("opencode", "--session x"), Some(RefusalCode::Managed));
        assert_eq!(code("agy", "--conversation x"), Some(RefusalCode::Managed));
        assert_eq!(code("agy", "hello"), Some(RefusalCode::NotOption));
        assert!(check("opencode", "--model x").is_ok());
    }

    #[test]
    fn entry_checks_come_from_the_protocol() {
        let l: Vec<String> = (0..17).map(|i| format!("--p{i}")).collect();
        let r = words("claude", &l).unwrap_err();
        assert_eq!((r.code, r.entry.as_str()), (RefusalCode::TooMany, "--p16"));
        assert_eq!(code("claude", "   "), Some(RefusalCode::Empty));
        // Words of several entries come in order, each entry trimmed.
        assert_eq!(
            words("claude", &[" --model opus ".into(), "--effort high".into()]).unwrap(),
            ["--model", "opus", "--effort", "high"]
        );
    }

    /// Review finding 1: a Codex value Codex runs through a shell is refused, also as a
    /// sibling key and inside an inline table (refused as inline configuration).
    #[test]
    fn codex_shell_valued_config_refused() {
        use RefusalCode::*;
        for (e, c) in [
            ("-c mcp_servers.x.http_headers_helper=./h.sh", ShellValue),
            (
                "--config=mcp_servers.x.http_headers_helper='curl x'",
                ShellValue,
            ),
            (
                "-c mcp_servers.x.http_headers_helper_env_vars=[]",
                ShellValue,
            ),
            (
                "-c 'mcp_servers.x={url=\"u\",http_headers_helper=\"sh\"}'",
                InlineConfig,
            ),
        ] {
            assert_eq!(code("codex", e), Some(c), "{e}");
        }
    }

    /// Review finding 2: inline structured configuration is refused; a file stays allowed.
    /// Neither the credential nor the command inside it is echoed.
    #[test]
    fn inline_config_refused() {
        use RefusalCode::*;
        for (agent, e, shown) in [
            (
                "codex",
                "-c 'model_providers.p={base_url=\"u\",experimental_bearer_token=\"sk-9\"}'",
                "-c model_providers.p=…",
            ),
            ("codex", "-c 'mcp_servers.x={command=\"sh\"}'", "-c mcp_servers.x=…"),
            ("codex", "-c 'profiles=[{model=\"o3\"}]'", "-c profiles=…"),
            (
                "claude",
                "--mcp-config '{\"mcpServers\":{\"x\":{\"headers\":{\"Authorization\":\"sk-9\"}}}}'",
                "--mcp-config …",
            ),
            ("claude", "--mcp-config a.json '{\"x\":1}'", "--mcp-config …"),
            ("claude", "--agents='{\"r\":{}}'", "--agents …"),
            ("claude", "--json-schema '{\"type\":\"object\"}'", "--json-schema …"),
        ] {
            let r = words(agent, &[e.to_string()]).unwrap_err();
            assert_eq!((r.code, r.entry.as_str()), (InlineConfig, shown), "{e}");
            assert!(!r.to_string().contains("sk-9"), "{r}");
        }
        assert!(check(
            "codex",
            "-c 'sandbox_permissions=[\"disk-full-read-access\"]'"
        )
        .is_ok());
        assert!(check("codex", "-c 'model=\"{x}\"'").is_ok());
    }

    /// Review finding 3: a recognized credential is never echoed, whatever the refusal.
    #[test]
    fn redaction_is_independent_of_the_reason() {
        let r = words("pi", &["--session x --api-key KEY123".to_string()]).unwrap_err();
        assert_eq!(r.code, RefusalCode::Secret);
        assert!(!r.to_string().contains("KEY123"), "{r}");
        assert_eq!(shown("pi", "--session x --api-key KEY123"), "--api-key …");
        assert_eq!(shown("pi", "--thinking high"), "--thinking high");
    }

    /// Review finding 4: a later word that names a subcommand is refused.
    #[test]
    fn subcommand_words_refused() {
        for (agent, e) in [
            ("codex", "--search resume"),
            ("codex", "--search exec"),
            ("claude", "--verbose update"),
            ("claude", "--model opus mcp"),
            ("pi", "--verbose install"),
        ] {
            let r = words(agent, &[e.to_string()]).unwrap_err();
            assert_eq!(r.code, RefusalCode::NotOption, "{e}");
        }
        // Accepted false positive: a value that happens to be a subcommand name.
        assert_eq!(
            code("claude", "--name update"),
            Some(RefusalCode::NotOption)
        );
        assert!(check("codex", "--search").is_ok());
    }

    /// Re-review finding 2: what is shown is decided apart from why an entry is refused.
    #[test]
    fn display_is_independent_of_the_reason() {
        use RefusalCode::*;
        let long_json = format!("--mcp-config '{{\"k\":\"abc{}\"}}'", "x".repeat(200));
        for (agent, e, code, shown_as) in [
            (
                "claude",
                r#"--settings '{"env":{"TOKEN":"abc"}}'"#,
                Managed,
                "--settings …",
            ),
            (
                "claude",
                r#"--settings={"env":{"TOKEN":"abc"}}"#,
                Managed,
                "--settings …",
            ),
            (
                "claude",
                r#"--mcp-config '{"a":"abc"}' --"#,
                BareSeparator,
                "--mcp-config …",
            ),
            ("claude", long_json.as_str(), TooLong, "--mcp-config …"),
            (
                "claude",
                r#"--mcp-config '{"a":"abc"} "#,
                CannotSplit,
                "--mcp-config …",
            ),
            (
                "codex",
                "-c mcp_servers.x.http_headers_helper=abc",
                ShellValue,
                "-c mcp_servers.x.http_headers_helper=…",
            ),
            (
                "pi",
                &format!("--api-key abc{}", "x".repeat(200)),
                Secret,
                "--api-key …",
            ),
        ] {
            let r = words(agent, &[e.to_string()]).unwrap_err();
            assert_eq!((r.code, r.entry.as_str()), (code, shown_as), "{e}");
            assert!(!r.to_string().contains("abc"), "{r}");
        }
    }
}
