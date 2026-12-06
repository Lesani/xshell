//! Startup Parameters (Lesani/xshell#141): what the Host and every client must agree on.
//!
//! A Startup Parameter is the text as the user typed it, trimmed: one entry such as
//! `--model opus`. A session has at most [`STARTUP_PARAMETERS_MAX`] of them, each at most
//! [`STARTUP_PARAMETER_MAX_BYTES`] bytes, without control characters and without
//! duplicates. This module holds those limits, the check that needs no agent knowledge
//! ([`check_entries`]) and the refusal ([`Refusal`]) with its wire format. The rules per agent
//! (which words xshell manages, how an entry splits into argv words) live in `xshell-core`.
//!
//! A refusal travels as an error string:
//! `startup parameter refused: <entry as a JSON string>: <code>: <English reason>`.
//! Clients show their own text per code and fall back to the English reason.

use std::fmt;

/// The longest Startup Parameter, in bytes of UTF-8 (after trimming).
pub const STARTUP_PARAMETER_MAX_BYTES: usize = 200;
/// The most Startup Parameters one session has.
pub const STARTUP_PARAMETERS_MAX: usize = 16;
/// Start of a refusal that names one Startup Parameter (see [`Refusal`]).
pub const STARTUP_PARAMETER_REFUSED: &str = "startup parameter refused";

/// Why a Startup Parameter is refused. The wire name is the camelCase code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RefusalCode {
    /// A word is or sets an argument xshell sets itself (session, resume, hooks).
    Managed,
    /// A word is the skip-permissions setting under another name.
    SkipPermissions,
    /// A word is `--`.
    BareSeparator,
    /// The entry does not split into words (an open quote, a trailing backslash).
    CannotSplit,
    /// The first word is not an option.
    NotOption,
    /// A word moves the session out of the Terminal's directory or storage.
    MovesSession,
    /// A word takes a credential. The refusal's entry is the option name only.
    Secret,
    /// The launch runs through a wrapping shell (or, on Windows, a launch prefix).
    Wrapped,
    /// Longer than [`STARTUP_PARAMETER_MAX_BYTES`].
    TooLong,
    /// Holds a control character.
    Control,
    /// One more than [`STARTUP_PARAMETERS_MAX`].
    TooMany,
    /// Listed twice.
    Duplicate,
    /// Empty after trimming.
    Empty,
    /// A raw shell has no Startup Parameters.
    Shell,
    /// Inline structured configuration (a TOML or JSON table) instead of a file path.
    InlineConfig,
    /// A configuration value the agent runs through a shell.
    ShellValue,
}

impl RefusalCode {
    pub const ALL: [RefusalCode; 16] = [
        RefusalCode::Managed,
        RefusalCode::SkipPermissions,
        RefusalCode::BareSeparator,
        RefusalCode::CannotSplit,
        RefusalCode::NotOption,
        RefusalCode::MovesSession,
        RefusalCode::Secret,
        RefusalCode::Wrapped,
        RefusalCode::TooLong,
        RefusalCode::Control,
        RefusalCode::TooMany,
        RefusalCode::Duplicate,
        RefusalCode::Empty,
        RefusalCode::Shell,
        RefusalCode::InlineConfig,
        RefusalCode::ShellValue,
    ];

    /// The code as it travels.
    pub fn as_str(self) -> &'static str {
        match self {
            RefusalCode::Managed => "managed",
            RefusalCode::SkipPermissions => "skipPermissions",
            RefusalCode::BareSeparator => "bareSeparator",
            RefusalCode::CannotSplit => "cannotSplit",
            RefusalCode::NotOption => "notOption",
            RefusalCode::MovesSession => "movesSession",
            RefusalCode::Secret => "secret",
            RefusalCode::Wrapped => "wrapped",
            RefusalCode::TooLong => "tooLong",
            RefusalCode::Control => "control",
            RefusalCode::TooMany => "tooMany",
            RefusalCode::Duplicate => "duplicate",
            RefusalCode::Empty => "empty",
            RefusalCode::Shell => "shell",
            RefusalCode::InlineConfig => "inlineConfig",
            RefusalCode::ShellValue => "shellValue",
        }
    }

    pub fn parse(s: &str) -> Option<RefusalCode> {
        Self::ALL.into_iter().find(|c| c.as_str() == s)
    }
}

impl fmt::Display for RefusalCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One refused Startup Parameter: the entry it names, why, and the English reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// The entry as stored (trimmed). For [`RefusalCode::Secret`] only the option name and
    /// `…`, never the credential.
    pub entry: String,
    pub code: RefusalCode,
    pub reason: String,
}

impl Refusal {
    pub fn new(entry: impl Into<String>, code: RefusalCode, reason: impl Into<String>) -> Self {
        Self {
            entry: entry.into(),
            code,
            reason: reason.into(),
        }
    }

    /// Find a refusal in `error` (it may follow other text, such as `restart failed: `).
    pub fn parse(error: &str) -> Option<Refusal> {
        let at = error.find(STARTUP_PARAMETER_REFUSED)?;
        let rest = error[at + STARTUP_PARAMETER_REFUSED.len()..].strip_prefix(": ")?;
        let mut it = serde_json::Deserializer::from_str(rest).into_iter::<String>();
        let entry = it.next()?.ok()?;
        let rest = rest[it.byte_offset()..].strip_prefix(": ")?;
        let (code, reason) = rest.split_once(": ").unwrap_or((rest, ""));
        Some(Refusal {
            entry,
            code: RefusalCode::parse(code)?,
            reason: reason.to_string(),
        })
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let entry = serde_json::to_string(&self.entry).map_err(|_| fmt::Error)?;
        write!(
            f,
            "{STARTUP_PARAMETER_REFUSED}: {entry}: {}: {}",
            self.code, self.reason
        )
    }
}

impl From<Refusal> for String {
    fn from(r: Refusal) -> String {
        r.to_string()
    }
}

/// The list as it is stored: each entry trimmed; `None` for `None` and for an empty list.
/// Entries are not checked (see [`check_entries`]).
pub fn normalize(list: Option<Vec<String>>) -> Option<Vec<String>> {
    let list: Vec<String> = list?.into_iter().map(|e| e.trim().to_string()).collect();
    (!list.is_empty()).then_some(list)
}

/// The checks of one entry that need no agent knowledge, on the trimmed text: not empty, at
/// most [`STARTUP_PARAMETER_MAX_BYTES`], no control character.
pub fn check_entry(entry: &str) -> Result<(), Refusal> {
    let e = entry.trim();
    if e.is_empty() {
        return Err(Refusal::new(e, RefusalCode::Empty, "is empty"));
    }
    if e.len() > STARTUP_PARAMETER_MAX_BYTES {
        return Err(Refusal::new(
            e,
            RefusalCode::TooLong,
            format!("is longer than {STARTUP_PARAMETER_MAX_BYTES} bytes"),
        ));
    }
    if e.chars().any(char::is_control) {
        return Err(Refusal::new(
            e,
            RefusalCode::Control,
            "contains a control character",
        ));
    }
    Ok(())
}

/// The checks of a list that need no agent knowledge, in order: each entry
/// ([`check_entry`]), at most [`STARTUP_PARAMETERS_MAX`] entries (names the first one too
/// many), no duplicate (exact trimmed text; names the second one).
pub fn check_entries(list: &[String]) -> Result<(), Refusal> {
    let mut seen: Vec<&str> = Vec::with_capacity(list.len());
    for (i, raw) in list.iter().enumerate() {
        check_entry(raw)?;
        let e = raw.trim();
        if i == STARTUP_PARAMETERS_MAX {
            return Err(Refusal::new(
                e,
                RefusalCode::TooMany,
                format!(
                    "is one more than the {STARTUP_PARAMETERS_MAX} Startup Parameters a session can have"
                ),
            ));
        }
        if seen.contains(&e) {
            return Err(Refusal::new(e, RefusalCode::Duplicate, "is listed twice"));
        }
        seen.push(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusal_format_and_parse() {
        let r = Refusal::new(
            r#"--x "a\b""#,
            RefusalCode::Managed,
            "sets --resume, which xshell sets itself for claude",
        );
        let s = r.to_string();
        assert_eq!(
            s,
            r#"startup parameter refused: "--x \"a\\b\"": managed: sets --resume, which xshell sets itself for claude"#
        );
        assert_eq!(Refusal::parse(&s), Some(r.clone()));
        // Behind other text, as a failed restart reports it.
        assert_eq!(Refusal::parse(&format!("restart failed: {s}")), Some(r));
        // A reason with ": " in it stays whole.
        let r = Refusal::new("--a", RefusalCode::Wrapped, "x: y");
        assert_eq!(Refusal::parse(&r.to_string()), Some(r));
        assert_eq!(Refusal::parse("no refusal"), None);
        assert_eq!(
            Refusal::parse(r#"startup parameter refused: "x": bogus: r"#),
            None
        );
        assert_eq!(
            Refusal::parse("startup parameter refused: x: managed: r"),
            None
        );
    }

    #[test]
    fn codes_roundtrip() {
        for c in RefusalCode::ALL {
            assert_eq!(RefusalCode::parse(c.as_str()), Some(c));
        }
        let wire: Vec<&str> = RefusalCode::ALL.iter().map(|c| c.as_str()).collect();
        for code in [
            "managed",
            "skipPermissions",
            "bareSeparator",
            "cannotSplit",
            "notOption",
            "movesSession",
            "secret",
            "wrapped",
            "tooLong",
            "control",
            "tooMany",
            "duplicate",
            "inlineConfig",
            "shellValue",
        ] {
            assert!(wire.contains(&code), "{code}");
        }
    }

    #[test]
    fn normalize_trims_and_empties() {
        assert_eq!(normalize(None), None);
        assert_eq!(normalize(Some(vec![])), None);
        assert_eq!(
            normalize(Some(vec!["  --model opus ".into()])),
            Some(vec!["--model opus".into()])
        );
    }

    #[test]
    fn entry_limits() {
        let code = |l: &[&str]| {
            let l: Vec<String> = l.iter().map(|s| s.to_string()).collect();
            check_entries(&l).map_err(|r| (r.code, r.entry))
        };
        assert_eq!(code(&["--a", " --b "]), Ok(()));
        assert_eq!(code(&["  "]), Err((RefusalCode::Empty, String::new())));
        // 200 bytes ok, 201 refused; a multi-byte character at the edge counts in bytes.
        let ok = format!("--{}", "a".repeat(198));
        assert_eq!(code(&[&ok]), Ok(()));
        let long = format!("--{}", "a".repeat(199));
        assert_eq!(code(&[&long]), Err((RefusalCode::TooLong, long.clone())));
        let edge = format!("--{}é", "a".repeat(197));
        assert_eq!(edge.len(), 201);
        assert_eq!(code(&[&edge]).unwrap_err().0, RefusalCode::TooLong);
        for c in ["--a\tb", "--a\nb", "--a\u{7f}b", "--a\u{85}b"] {
            assert_eq!(code(&[c]).unwrap_err().0, RefusalCode::Control, "{c:?}");
        }
        let sixteen: Vec<String> = (0..16).map(|i| format!("--p{i}")).collect();
        assert!(check_entries(&sixteen).is_ok());
        let mut seventeen = sixteen.clone();
        seventeen.push("--p16".into());
        let r = check_entries(&seventeen).unwrap_err();
        assert_eq!((r.code, r.entry.as_str()), (RefusalCode::TooMany, "--p16"));
        assert_eq!(
            code(&["--a", "--b", " --a"]),
            Err((RefusalCode::Duplicate, "--a".into()))
        );
    }
}
