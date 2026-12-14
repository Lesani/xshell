//! Permission Prompt fixtures (`tests/fixtures/prompts`, see its README) fed through the
//! screen model at their size and read by the extractor.

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use xshell_core::agent_status::HookAgent;
use xshell_core::prompt::{
    composer, composer_at, composer_empty_on, composer_images, composer_images_on, composer_on,
    composer_text, composer_text_at, composer_text_on, extract, screen_tail, Found, ScreenModel,
};

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/prompts")
}

struct Fixture {
    name: String,
    agent: HookAgent,
    cols: u16,
    rows: u16,
    meta: Value,
    raw: Vec<u8>,
}

impl Fixture {
    fn load(name: &str) -> Fixture {
        let meta: Value =
            serde_json::from_slice(&fs::read(dir().join(format!("{name}.json"))).unwrap()).unwrap();
        let agent = match meta["agent"].as_str().unwrap() {
            "claude" => HookAgent::Claude,
            "codex" => HookAgent::Codex,
            a => panic!("{name}: agent {a}"),
        };
        Fixture {
            name: name.into(),
            agent,
            cols: meta["cols"].as_u64().unwrap() as u16,
            rows: meta["rows"].as_u64().unwrap() as u16,
            raw: fs::read(dir().join(format!("{name}.raw"))).unwrap(),
            meta,
        }
    }

    fn all() -> Vec<Fixture> {
        let mut names: Vec<String> = fs::read_dir(dir())
            .unwrap()
            .filter_map(|e| {
                let p = e.unwrap().path();
                (p.extension()? == "raw").then(|| p.file_stem().unwrap().to_string_lossy().into())
            })
            .collect();
        names.sort();
        assert!(names.len() >= 9, "{names:?}");
        names.iter().map(|n| Fixture::load(n)).collect()
    }

    fn model(&self) -> ScreenModel {
        let mut m = ScreenModel::new(self.cols, self.rows);
        m.feed(&self.raw);
        m
    }

    fn screen(&self) -> Vec<String> {
        self.model().rows()
    }

    /// Whether the screen ends with the composer, as the Daemon reads it (the caret, the
    /// grid's width and cells too).
    fn composer(&self, agent: HookAgent, m: &ScreenModel) -> bool {
        composer_on(agent, m)
    }

    /// Fed in small pieces, as a PTY read may split it anywhere (inside escape sequences and
    /// UTF-8 characters too).
    fn model_in_pieces(&self, n: usize) -> ScreenModel {
        let mut m = ScreenModel::new(self.cols, self.rows);
        for piece in self.raw.chunks(n) {
            m.feed(piece);
        }
        m
    }

    fn found(&self) -> Option<Found> {
        extract(self.agent, &self.screen())
    }

    fn expect(&self) -> Option<(Vec<String>, Vec<String>)> {
        let e = &self.meta["expect"];
        if e.is_null() {
            return None;
        }
        let strs = |k: &str| -> Vec<String> {
            e[k].as_array()
                .unwrap()
                .iter()
                .map(|s| s.as_str().unwrap().to_string())
                .collect()
        };
        Some((strs("textContains"), strs("options")))
    }
}

fn labels(f: &Found) -> Vec<String> {
    f.options.iter().map(|o| o.label.clone()).collect()
}

fn check_prompts(agent: HookAgent) {
    let mut checked = 0;
    for fx in Fixture::all().into_iter().filter(|f| f.agent == agent) {
        let Some((text, options)) = fx.expect() else {
            continue;
        };
        let f = fx
            .found()
            .unwrap_or_else(|| panic!("{}: no prompt on\n{}", fx.name, fx.screen().join("\n")));
        assert_eq!(labels(&f), options, "{}", fx.name);
        let keys: Vec<Vec<u8>> = f.options.iter().map(|o| o.keys.clone()).collect();
        let want: Vec<Vec<u8>> = (1..=options.len()).map(|i| vec![b'0' + i as u8]).collect();
        assert_eq!(keys, want, "{}", fx.name);
        for t in &text {
            assert!(
                f.text.contains(t.as_str()),
                "{}: {t:?} not in {:?}",
                fx.name,
                f.text
            );
        }
        // However the output was split.
        for n in [1, 7, 64] {
            assert_eq!(
                extract(fx.agent, &fx.model_in_pieces(n).rows()),
                Some(f.clone()),
                "{}",
                fx.name
            );
        }
        checked += 1;
    }
    assert!(checked >= 2, "{agent:?}: {checked} fixtures");
}

#[test]
fn fixtures_are_marked_synthetic_or_recorded() {
    for fx in Fixture::all() {
        let m = &fx.meta;
        assert!(m["version"].is_string(), "{}", fx.name);
        assert!(
            m["synthetic"].is_boolean(),
            "{}: synthetic or recorded?",
            fx.name
        );
    }
}

#[test]
fn recorded_claude_prompts_extract() {
    check_prompts(HookAgent::Claude);
}

#[test]
fn recorded_codex_prompts_extract() {
    check_prompts(HookAgent::Codex);
}

#[test]
fn narrow_screen_joins_wrapped_labels() {
    for (narrow, wide) in [
        ("claude-bash-50x30", "claude-bash-100x30"),
        ("codex-exec-50x30", "codex-exec-100x30"),
    ] {
        let (n, w) = (Fixture::load(narrow), Fixture::load(wide));
        // The narrow screen really wraps a label.
        let wrapped = n.screen().iter().any(|r| {
            let t = r.trim_start();
            !t.is_empty()
                && r.len() - t.len() >= 5
                && !t.starts_with(|c: char| c.is_ascii_digit())
                && (t.contains("differently") || t.contains("proj") || t.contains("session"))
        });
        assert!(
            wrapped,
            "{narrow} wraps no label:\n{}",
            n.screen().join("\n")
        );
        assert_eq!(labels(&n.found().unwrap()), labels(&w.found().unwrap()));
    }
}

#[test]
fn unknown_screens_are_not_prompts() {
    let mut unknown = 0;
    for fx in Fixture::all().into_iter().filter(|f| f.expect().is_none()) {
        for agent in [HookAgent::Claude, HookAgent::Codex] {
            assert_eq!(extract(agent, &fx.screen()), None, "{}", fx.name);
        }
        unknown += 1;
    }
    assert!(unknown >= 2);
    // Every prompt fixture is its own agent's only.
    for fx in Fixture::all().into_iter().filter(|f| f.expect().is_some()) {
        let other = match fx.agent {
            HookAgent::Claude => HookAgent::Codex,
            HookAgent::Codex => HookAgent::Claude,
            HookAgent::Pi => panic!("Pi has no prompt fixtures"),
        };
        assert_eq!(extract(other, &fx.screen()), None, "{}", fx.name);
    }
}

/// Codex 0.175's MCP tool approval is read only in its recorded layout: any change to the
/// form's field row, the question, an option's name or description, the option count, the
/// footer, or the rows between leaves it unanswerable (a text-only prompt).
#[test]
fn codex_mcp_approval_only_as_recorded() {
    let fx = Fixture::load("codex-0.175.0-mcp-approval-100x30");
    let screen = fx.screen();
    assert!(extract(HookAgent::Codex, &screen).is_some());
    let edit = |from: &str, to: &str| -> Vec<String> {
        let n = screen.iter().filter(|r| r.contains(from)).count();
        assert_eq!(n, 1, "{from:?}");
        screen.iter().map(|r| r.replace(from, to)).collect()
    };
    let without = |pred: &dyn Fn(&str) -> bool| -> Vec<String> {
        let mut rows: Vec<String> = screen.iter().filter(|r| !pred(r)).cloned().collect();
        rows.insert(0, String::new());
        rows
    };
    let changed: Vec<(&str, Vec<String>)> = vec![
        ("two fields", edit("Field 1/1", "Field 1/2")),
        ("no field row", edit("Field 1/1", "")),
        (
            "another question",
            edit("to run tool \"xshell_send\"?", "to read resource \"x\"?"),
        ),
        (
            "an unclosed tool name",
            edit("tool \"xshell_send\"?", "tool \"xshell_send?"),
        ),
        (
            "another option name",
            edit("2. Allow for this session ", "2. Allow for this project "),
        ),
        (
            "another description",
            edit("Cancel this tool call", "Cancel this tool call and stop"),
        ),
        (
            "name and description run together",
            edit("1. Allow                   Run", "1. Allow Run"),
        ),
        (
            "another footer",
            edit(
                "enter to submit | esc to cancel",
                "enter to submit | esc to go back",
            ),
        ),
        ("three options", without(&|r: &str| r.contains("4. Cancel"))),
        ("no blank row above the options", {
            let first = screen.iter().position(|r| r.contains("1. Allow")).unwrap();
            assert!(screen[first - 1].is_empty());
            let mut rows = screen.clone();
            rows.remove(first - 1);
            rows.insert(0, String::new());
            rows
        }),
    ];
    for (what, rows) in changed {
        assert_ne!(rows, screen, "{what}");
        assert_eq!(
            extract(HookAgent::Codex, &rows),
            None,
            "{what}:\n{}",
            rows.join("\n")
        );
    }
    // A row of other output under the footer.
    let mut below = screen.clone();
    let last = below.iter().rposition(|r| !r.is_empty()).unwrap();
    below[last + 1] = "  tool output".into();
    assert_eq!(extract(HookAgent::Codex, &below), None);
    // Claude Code never reads it.
    assert_eq!(extract(HookAgent::Claude, &screen), None);
}

/// A tool without arguments: the options follow the question at once. Only that form: a row
/// between the question and the options without a blank row is not the recorded layout.
#[test]
fn codex_mcp_approval_without_arguments() {
    let fx = Fixture::load("codex-0.175.0-mcp-approval-noargs-100x30");
    let screen = fx.screen();
    let found = extract(HookAgent::Codex, &screen).expect("the no-argument approval");
    let labels: Vec<&str> = found.options.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(
        labels,
        ["Allow", "Allow for this session", "Always allow", "Cancel"]
    );
    assert_eq!(found.options[0].keys, b"1");
    let q = screen
        .iter()
        .position(|r| r.contains("to run tool \"xshell_whoami\"?"))
        .unwrap();
    assert!(screen[q + 1].contains("1. Allow"));
    // A shifted copy: the rows above the question move up one, the freed row is set.
    let with_row_below_question = |text: &str| -> Vec<String> {
        let mut rows = screen.clone();
        rows.remove(0);
        rows.insert(q, text.to_string());
        rows
    };
    for (what, rows) in [
        (
            "an argument row and no blank row",
            with_row_below_question("  target: 9d044a85"),
        ),
        (
            "the question cut off",
            with_row_below_question("  continued"),
        ),
    ] {
        assert_ne!(rows, screen, "{what}");
        assert_eq!(
            extract(HookAgent::Codex, &rows),
            None,
            "{what}:\n{}",
            rows.join("\n")
        );
    }
    // No question at all: the field row right above the options.
    let mut rows = screen.clone();
    rows[q] = String::new();
    rows.remove(q);
    rows.insert(0, String::new());
    assert_eq!(extract(HookAgent::Codex, &rows), None);
    assert_eq!(extract(HookAgent::Claude, &screen), None);
}

#[test]
fn elicitation_gives_a_text_only_tail() {
    let fx = Fixture::load("unknown-elicitation");
    let t = screen_tail(&fx.screen());
    assert!(t.contains("Which project should the issue go to?"), "{t}");
    assert!(t.ends_with("Enter to submit · Esc to decline"), "{t}");
    assert!(!t.contains('│') && !t.contains('─'), "{t}");
}

#[test]
fn screen_model_follows_resize() {
    // The 50-column dialog drawn after the screen shrank from 100 columns reads like the
    // 50-column fixture.
    let (n, w) = (
        Fixture::load("claude-bash-50x30"),
        Fixture::load("claude-bash-100x30"),
    );
    let mut m = ScreenModel::new(w.cols, w.rows);
    m.feed(&w.raw);
    m.resize(n.cols, n.rows);
    assert_eq!(m.size(), (n.cols, n.rows));
    m.feed(b"\x1b[2J\x1b[H");
    m.feed(&n.raw);
    assert_eq!(extract(n.agent, &m.rows()), n.found());
}

fn other(agent: HookAgent) -> HookAgent {
    match agent {
        HookAgent::Claude => HookAgent::Codex,
        HookAgent::Codex => HookAgent::Claude,
        HookAgent::Pi => panic!("Pi has no prompt fixtures"),
    }
}

/// Each fixture says whether its screen ends with the agent's chat composer: idle, working
/// and with a draft it does; a Permission Prompt, a model picker, the bash mode and a form do
/// not. Another agent's composer is never this one's.
#[test]
fn composer_is_recognised_only_where_marked() {
    let mut yes = std::collections::HashMap::new();
    for fx in Fixture::all() {
        let want = fx.meta["composer"]
            .as_bool()
            .unwrap_or_else(|| panic!("{}: composer?", fx.name));
        let m = fx.model();
        assert_eq!(
            fx.composer(fx.agent, &m),
            want,
            "{}:\n{}",
            fx.name,
            m.rows().join("\n")
        );
        assert!(!fx.composer(other(fx.agent), &m), "{}", fx.name);
        for n in [1, 7, 64] {
            assert_eq!(
                fx.composer(fx.agent, &fx.model_in_pieces(n)),
                want,
                "{}",
                fx.name
            );
        }
        // A composer and a Permission Prompt never show together.
        if want {
            assert_eq!(fx.found(), None, "{}", fx.name);
            *yes.entry(format!("{:?}", fx.agent)).or_insert(0) += 1;
        }
    }
    assert!(yes.values().all(|n| *n >= 3) && yes.len() == 2, "{yes:?}");
}

/// A reply whose last word starts with `@` is typed with a space after it
/// (`*-composer-at-space`, watched 1.5 s after the paste): neither agent opens a menu, and
/// the caret past that space tells Claude Code's composer from one whose `@` menu may come
/// a frame late (`claude-2.1.337-at-popup`, `-at-nobody`: the caret right after the word).
#[test]
fn a_space_after_a_mention_closes_it() {
    for name in [
        "claude-2.1.337-composer-at-space",
        "codex-0.174.0-composer-at-space",
    ] {
        let fx = Fixture::load(name);
        let m = fx.model();
        let rows = m.rows();
        let caret = m.caret_past_blank();
        assert!(caret.is_some(), "{name}");
        assert!(composer_at(fx.agent, &rows, caret), "{name}");
        // The rows alone do not show the space: Claude Code's guard holds then.
        assert_eq!(
            composer(fx.agent, &rows),
            fx.agent == HookAgent::Codex,
            "{name}"
        );
    }
    for name in ["claude-2.1.337-at-popup", "claude-2.1.337-at-nobody"] {
        let fx = Fixture::load(name);
        let m = fx.model();
        assert_eq!(m.caret_past_blank(), None, "{name}");
    }
}

/// The image chips counted in each composer's input (`term.submit` files wait for them),
/// and none read from a screen that is not the composer: Claude Code reading a pasted
/// image (`Pasting…`) is not.
#[test]
fn composer_images_are_counted_where_marked() {
    let mut seen = 0;
    for fx in Fixture::all() {
        let want = fx.meta["images"].as_u64().map(|n| n as usize);
        assert_eq!(
            composer_images_on(fx.agent, &fx.model()),
            want,
            "{}",
            fx.name
        );
        seen += usize::from(want.is_some_and(|n| n > 0));
    }
    assert_eq!(seen, 2);
    let pasting = Fixture::load("claude-composer-pasting");
    assert_eq!(composer_images(pasting.agent, &pasting.screen()), None);
    // A chip in the conversation above the composer is not counted.
    let idle = Fixture::load("claude-composer-idle");
    let mut m = ScreenModel::new(idle.cols, idle.rows);
    m.feed(b"> [Image #1] what is this\r\n");
    m.feed(&idle.raw);
    assert_eq!(composer_images(idle.agent, &m.rows()), Some(0));
}

/// What is typed in each composer, the prompt mark, the frame and the faint placeholder
/// removed (a reply's evidence of being taken, #106): empty for an idle or working
/// composer (Codex's placeholder too), the draft's lines for a draft, nothing for a screen
/// that is not the composer.
#[test]
fn composer_text_is_the_input_alone() {
    let mut seen = 0;
    for fx in Fixture::all() {
        let m = fx.model();
        let got = composer_text_on(fx.agent, &m);
        // Known gap: after a turn that ended on an API error Claude Code 2.1.337 draws its
        // own caret as an inverse first letter of the faint placeholder (`O` of `Once fixed,
        // resend your message`). Nothing is typed, but the recogniser reads the `O` as input,
        // so a reply is held rather than typed (safe). Pinned until the recogniser learns it.
        if fx.name == "claude-2.1.337-composer-after-auth-error" {
            assert_eq!(fx.meta["input"], "");
            assert_eq!(got.as_deref(), Some("O"), "{}", fx.name);
            assert!(!composer_empty_on(fx.agent, &m), "{}", fx.name);
            continue;
        }
        // Without the grid's width a phone's narrow screen is never read, nor a wrapped Codex
        // status row (a long thread title wraps at 100 columns too: `codex-0.175.0-midturn-*-
        // 100x30`), nor a screen that needs the caret; else the same, never another reading.
        let narrow = fx.cols < 80;
        let rows_only =
            composer_text_at(fx.agent, &m.rows(), &m.rows_plain(), m.caret_past_blank());
        // A mid-turn screen may need the grid too: Codex's wrapped title, Claude Code's
        // subagent panel (read only with the caret known on the input row).
        let needs_grid = fx.name.contains("-midturn-");
        if !narrow && !(needs_grid && rows_only.is_none()) {
            assert_eq!(rows_only, got, "{}", fx.name);
        }
        assert!(rows_only.is_none() || rows_only == got, "{}", fx.name);
        // Empty only with nothing typed and no chip: what a reply may be typed into.
        assert_eq!(
            composer_empty_on(fx.agent, &m),
            got.as_deref() == Some("") && fx.meta["images"].as_u64().unwrap_or(0) == 0,
            "{}",
            fx.name
        );
        let want = match fx.name.as_str() {
            n if fx.meta["composer"] != true => {
                assert_eq!(got, None, "{n}");
                continue;
            }
            // A recorded composer says what was typed in it.
            _ if fx.meta["input"].is_string() => fx.meta["input"].as_str().unwrap(),
            n if n.ends_with("-draft") => "first line of a draft\nsecond line",
            n if n.ends_with("-image") => "[Image #1]",
            _ => "",
        };
        assert_eq!(got.as_deref(), Some(want), "{}", fx.name);
        seen += 1;
    }
    assert!(seen >= 9, "{seen}");
    // A one-character input that is the prompt mark itself is still input.
    let idle = Fixture::load("codex-composer-idle");
    let raw = String::from_utf8(idle.raw.clone()).unwrap();
    let mut m = ScreenModel::new(idle.cols, idle.rows);
    m.feed(
        raw.replace("\x1b[2mAsk Codex to do anything\x1b[0m", "\u{203a}")
            .as_bytes(),
    );
    assert_eq!(
        composer_text(idle.agent, &m.rows(), &m.rows_plain()).as_deref(),
        Some("\u{203a}")
    );
}

/// Every composer fixture turns bracketed paste on as the agents do; the screen model
/// tracks it.
#[test]
fn bracketed_paste_follows_the_output() {
    let fx = Fixture::load("claude-composer-idle");
    let mut m = ScreenModel::new(fx.cols, fx.rows);
    m.feed(&fx.raw);
    assert!(!m.bracketed_paste());
    m.feed(b"\x1b[?2004h");
    assert!(m.bracketed_paste());
    m.feed(&fx.raw);
    assert!(m.bracketed_paste(), "drawing keeps it");
    assert!(composer(fx.agent, &m.rows()));
}

/// The prompt fixtures as a real ConPTY renders them (`fixtures/prompts/conpty`, recorded by
/// xshelld's Windows test `conpty_renders_fixtures`, Lesani/xshell#40): each reads as its
/// source does, on every OS. They are kept out of [`Fixture::all`].
#[test]
fn conpty_renderings_read_as_their_sources() {
    let dir = dir().join("conpty");
    let mut names: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| {
            let p = e.unwrap().path();
            (p.extension()? == "raw").then(|| p.file_stem().unwrap().to_string_lossy().into())
        })
        .collect();
    names.sort();
    assert!(names.len() >= 20, "{names:?}");
    for name in &names {
        let meta: Value =
            serde_json::from_slice(&fs::read(dir.join(format!("{name}.json"))).unwrap()).unwrap();
        assert_eq!(meta["via"], "conpty", "{name}");
        assert!(meta["windowsBuild"].as_u64().is_some(), "{name}");
        let source = Fixture::load(name);
        let agent = source.agent;
        let mut m = ScreenModel::new(source.cols, source.rows);
        m.feed(&fs::read(dir.join(format!("{name}.raw"))).unwrap());
        let screen = m.rows();
        assert_eq!(
            composer(agent, &screen),
            composer(agent, &source.screen()),
            "{name}:\n{}",
            screen.join("\n")
        );
        assert_eq!(
            composer_images(agent, &screen),
            composer_images(agent, &source.screen()),
            "{name}"
        );
        assert_eq!(
            extract(agent, &screen).map(|f| labels(&f)),
            source.found().map(|f| labels(&f)),
            "{name}:\n{}",
            screen.join("\n")
        );
    }
}

#[test]
fn pi_rejects_every_claude_and_codex_fixture() {
    for fx in Fixture::all() {
        let rows = fx.screen();
        assert_eq!(extract(HookAgent::Pi, &rows), None, "{}", fx.name);
        assert!(!composer(HookAgent::Pi, &rows), "{}", fx.name);
        assert_eq!(composer_images(HookAgent::Pi, &rows), None, "{}", fx.name);
    }
}
