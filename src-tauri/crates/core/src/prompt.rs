//! Permission Prompts read from an agent Terminal's screen (capability `agent.prompt`).
//!
//! Hooks and OSC 9 only say that an agent needs you; the options exist only on its screen.
//! [`ScreenModel`] is a headless terminal fed with the Terminal's output, and [`extract`]
//! reads the prompt off its visible rows. Pure: no I/O, no clock.
//!
//! Extraction is generic for Claude Code and Codex and deliberately strict, so a screen it
//! does not understand gives no buttons (a text-only prompt instead, see [`screen_tail`])
//! rather than wrong ones:
//!
//! 1. From the bottom, past blank rows, the dialog's frame and at most [`FOOTER_MAX`] of its
//!    whole key-hint rows (nothing else may follow the options), a block of
//!    numbered option rows (`1. Yes`), each optionally led by a focus marker; a label that
//!    wraps continues on rows indented past its number.
//! 2. The block is accepted only if it is numbered `1..n` with `2 <= n <= 9`, exactly one row
//!    carries the agent's focus marker, and no label carries a checkbox (a multi-select
//!    cannot be answered with one key).
//! 3. The agent's own dialog must be recognised too: Claude Code's question (`Do you want …?`)
//!    directly above the block, inside the dialog (its frame above, or `Esc to cancel`
//!    below); Codex's approval question (`Would you like to …?`) above the block and its
//!    key-hint footer (`… to confirm …`) below; or Codex 0.175's approval of an MCP tool
//!    call in its recorded layout only (`codex_mcp_approval`).
//!
//! The answer key of option `n` is its index digit, as shown.
//!
//! [`composer`] recognises the agent's chat input (capability `term.submit`): a reply is
//! typed only into a screen that ends with it, with the same strictness. See its
//! documentation.

use crate::agent_status::HookAgent;
use xshell_protocol::msg::{PROMPT_OPTIONS_MAX, PROMPT_OPTION_MAX_CHARS, PROMPT_TEXT_MAX_CHARS};

/// Key-hint rows below the option block that may belong to the dialog.
pub const FOOTER_MAX: usize = 3;
/// Rows above the option block read for the prompt's text (the dialog's frame is looked for
/// further up).
pub const TEXT_ROWS_MAX: usize = 15;
/// Non-blank bottom rows a text-only prompt shows.
pub const TAIL_ROWS: usize = 12;

/// A headless screen fed with a Terminal's output: the visible grid only (no scrollback).
pub struct ScreenModel {
    parser: vt100::Parser,
    /// The start of a UTF-8 character the last read ended inside of, held until the rest
    /// arrives ([`ScreenModel::feed`]).
    held: Vec<u8>,
}

impl ScreenModel {
    pub fn new(cols: u16, rows: u16) -> Self {
        Self {
            parser: vt100::Parser::new(rows.max(1), cols.max(1), 0),
            held: Vec::new(),
        }
    }

    /// Takes output as it was read. A read that ends inside a UTF-8 character keeps that
    /// character's start back until the next read: the parser (vte 0.15) completes a
    /// character split across two calls with up to three bytes of the next call and drops
    /// whatever of them was not that character (`ab ·` / ` ← for` drew `ab ·← for`, a
    /// footer then misread: `claude-2.1.339-composer-statusline-60x40` fed in pieces).
    ///
    /// At most 3 bytes are held, only a valid start of a character (anything else goes to
    /// the parser at once). While they are held the screen is behind the output
    /// ([`ScreenModel::pending`]). At the end of the output (EOF) they are never drawn: the
    /// model is dropped with them; a Relaunch starts a new model.
    pub fn feed(&mut self, bytes: &[u8]) {
        let mut data = std::mem::take(&mut self.held);
        data.extend_from_slice(bytes);
        let keep = incomplete_utf8_tail(&data);
        self.held = data.split_off(data.len() - keep);
        self.parser.process(&data);
    }

    /// Whether output is held back that the screen does not show yet (a character's start,
    /// [`ScreenModel::feed`]): until the next read the screen is not current.
    pub fn pending(&self) -> bool {
        !self.held.is_empty()
    }

    /// Follow the PTY's size (the screen reflows nothing; the TUI redraws on SIGWINCH).
    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.parser.screen_mut().set_size(rows.max(1), cols.max(1));
    }

    /// `(cols, rows)`.
    pub fn size(&self) -> (u16, u16) {
        let (rows, cols) = self.parser.screen().size();
        (cols, rows)
    }

    /// Whether the program turned bracketed paste on (`CSI ? 2004 h`, off again with
    /// `CSI ? 2004 l` or a reset `ESC c`).
    pub fn bracketed_paste(&self) -> bool {
        self.parser.screen().bracketed_paste()
    }

    /// The visible rows, top first, trailing spaces trimmed.
    pub fn rows(&self) -> Vec<String> {
        let (_, cols) = self.parser.screen().size();
        self.parser
            .screen()
            .rows(0, cols)
            .map(|r| r.trim_end().to_string())
            .collect()
    }

    /// Per row, the cell its content ends at: one past its last cell that shows something
    /// (a wide glyph counts both its cells); 0 for a blank row. With [`ScreenModel::size`]
    /// what a narrow screen's wrap or cut is told by (`composer_on`).
    pub fn row_ends(&self) -> Vec<usize> {
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        (0..rows)
            .map(|r| {
                (0..cols)
                    .rev()
                    .find_map(|c| {
                        let cell = screen.cell(r, c)?;
                        let shows = cell.has_contents() && cell.contents() != " "
                            || cell.is_wide_continuation();
                        shows.then_some(c as usize + 1)
                    })
                    .unwrap_or(0)
            })
            .collect()
    }

    /// Where the visible caret is (row, column); `None` while it is hidden.
    pub fn caret(&self) -> Option<(usize, usize)> {
        let screen = self.parser.screen();
        if screen.hide_cursor() {
            return None;
        }
        let (row, col) = screen.cursor_position();
        Some((usize::from(row), usize::from(col)))
    }

    fn grid<'a>(&self, ends: &'a [usize]) -> Grid<'a> {
        Grid {
            caret: self.caret_past_blank(),
            cursor: self.caret(),
            cols: usize::from(self.parser.screen().size().1),
            ends,
        }
    }

    /// The row of the visible caret when it sits one blank cell past the end of what that
    /// row shows (`look at @read ▏`): the cell left of it blank, the one before that the
    /// row's last character (one cell wide), nothing from the caret on. What
    /// [`ScreenModel::rows`] trims away there was typed. Any other position (on another row,
    /// further out, after a wide glyph, hidden) is `None`. For [`composer_at`].
    pub fn caret_past_blank(&self) -> Option<usize> {
        let screen = self.parser.screen();
        if screen.hide_cursor() {
            return None;
        }
        let (row, col) = screen.cursor_position();
        let (_, cols) = screen.size();
        let cell = |c: u16| screen.cell(row, c);
        let filled = |c: u16| cell(c).is_some_and(|x| x.has_contents() && x.contents() != " ");
        if col < 2 || filled(col - 1) || (col..cols).any(filled) {
            return None;
        }
        let last = cell(col - 2)?;
        let narrow = !last.is_wide() && !last.is_wide_continuation();
        (filled(col - 2) && narrow).then_some(row.into())
    }

    /// [`ScreenModel::rows`] with every faint (dim) cell blank: an agent draws its empty
    /// composer's placeholder text faint (Codex's `Ask Codex to do anything`), never what
    /// was typed. For [`composer_text`].
    pub fn rows_plain(&self) -> Vec<String> {
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        (0..rows)
            .map(|r| {
                let mut s = String::new();
                for c in 0..cols {
                    let Some(cell) = screen.cell(r, c) else {
                        break;
                    };
                    if cell.is_wide_continuation() {
                        continue;
                    }
                    if cell.dim() || !cell.has_contents() {
                        s.push(' ');
                    } else {
                        s.push_str(cell.contents());
                    }
                }
                s.trim_end().to_string()
            })
            .collect()
    }
}

/// How many bytes at the end of `b` are the start of a UTF-8 character still missing bytes:
/// 1 to 3, only when they are a valid prefix of one (`E2 86` of `←`, never `E0 80` or `C0`,
/// which no character starts with: the parser takes those at once and draws `�`, as
/// before); 0 when `b` ends on a whole character or on bytes that are no such prefix.
fn incomplete_utf8_tail(b: &[u8]) -> usize {
    let n = b.len();
    for back in 1..=3.min(n) {
        let lead = b[n - back];
        if lead & 0xC0 == 0x80 {
            continue;
        }
        let need = match lead {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => return 0,
        };
        if back >= need {
            return 0;
        }
        // The second byte's range depends on the lead (no overlong, surrogate or
        // out-of-range form); the rest are any continuation byte.
        let second_ok = |c: u8| match lead {
            0xE0 => (0xA0..=0xBF).contains(&c),
            0xED => (0x80..=0x9F).contains(&c),
            0xF0 => (0x90..=0xBF).contains(&c),
            0xF4 => (0x80..=0x8F).contains(&c),
            _ => (0x80..=0xBF).contains(&c),
        };
        if back >= 2 && !second_ok(b[n - back + 1]) {
            return 0;
        }
        return back;
    }
    0
}

/// One answer of a [`Found`] prompt: its label (capped, key hint removed) and the bytes that
/// select it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundOption {
    pub label: String,
    pub keys: Vec<u8>,
}

/// A prompt read off the screen. `text` and the labels are capped for the wire;
/// `fingerprint` identifies the prompt by its full, uncapped text and labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub text: String,
    pub options: Vec<FoundOption>,
    pub fingerprint: u64,
}

/// Focus markers a selection list draws before the focused option.
fn is_marker(agent: HookAgent, c: char) -> bool {
    match agent {
        HookAgent::Claude => matches!(c, '❯' | '>'),
        HookAgent::Codex => matches!(c, '›' | '>'),
        HookAgent::Pi => false,
    }
}

fn any_marker(c: char) -> bool {
    matches!(c, '❯' | '›' | '>')
}

/// Box-drawing characters dialogs frame themselves with.
fn is_box(c: char) -> bool {
    ('\u{2500}'..='\u{257F}').contains(&c)
}

/// Checkboxes and radio marks: a list carrying them is a multi-select or a form.
const CHECKBOXES: &[&str] = &[
    "[ ]", "[x]", "[X]", "[✓]", "[✔]", "[•]", "☐", "☑", "☒", "◯", "◉", "○", "●", "◻", "◼", "✓ ",
];

/// Key hints a TUI appends to an option label; meaningless on a phone.
fn strip_key_hint(label: &str) -> &str {
    let t = label.trim_end();
    let Some(body) = t.strip_suffix(')') else {
        return t;
    };
    let Some(open) = body.rfind('(') else {
        return t;
    };
    let hint = &body[open + 1..];
    let key = |k: &str| {
        matches!(
            k,
            "esc" | "enter" | "tab" | "shift+tab" | "space" | "return" | "backspace"
        ) || (k.len() == 1 && k.chars().all(|c| c.is_ascii_alphanumeric()))
            || k.strip_prefix("ctrl+")
                .or_else(|| k.strip_prefix("alt+"))
                .is_some_and(|r| r.len() == 1 && r.chars().all(|c| c.is_ascii_alphanumeric()))
    };
    if !hint.is_empty() && key(&hint.to_ascii_lowercase()) {
        body[..open].trim_end()
    } else {
        t
    }
}

/// Control characters (C0, DEL, C1) become spaces, runs of whitespace one space, and the
/// ends are trimmed.
fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut space = false;
    for c in s.chars() {
        if c.is_whitespace() || c.is_control() {
            space = true;
        } else {
            if space && !out.is_empty() {
                out.push(' ');
            }
            space = false;
            out.push(c);
        }
    }
    out
}

/// `s` cut to at most `max` characters; a cut ends in `…`.
fn cap(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// One screen row with the dialog's side frame (`│ … │`) removed.
struct Row {
    /// The row inside the frame.
    text: String,
    /// Leading spaces of `text`.
    indent: usize,
    blank: bool,
    /// Only box-drawing characters and spaces, with at least one of them.
    border: bool,
    opt: Option<Opt>,
}

/// An option row: `[marker] n. label`.
struct Opt {
    marker: Option<char>,
    number: u32,
    /// Column of the number's first digit.
    num_col: usize,
    label: String,
}

impl Row {
    fn new(raw: &str) -> Row {
        // A side frame: `│` (or another vertical box character) at either end.
        let vertical = |c: char| matches!(c, '│' | '┃' | '║' | '▏' | '▕');
        // A frame's top or bottom: box characters, not only its sides.
        let border = raw.chars().any(|c| is_box(c) && !vertical(c))
            && raw.chars().all(|c| c == ' ' || is_box(c));
        let mut s = raw.trim_end();
        if let Some(rest) = s.strip_suffix(vertical) {
            s = rest.trim_end();
        }
        let lead = s.len() - s.trim_start().len();
        let mut text = s.to_string();
        if s.trim_start().starts_with(vertical) {
            let rest: String = s.trim_start().chars().skip(1).collect();
            text = format!("{}{}", " ".repeat(lead), rest);
        }
        let indent = text.chars().take_while(|c| *c == ' ').count();
        let blank = text.trim().is_empty();
        let opt = if border || blank {
            None
        } else {
            parse_option(&text)
        };
        Row {
            text,
            indent,
            blank,
            border,
            opt,
        }
    }
}

fn parse_option(text: &str) -> Option<Opt> {
    let chars: Vec<char> = text.chars().collect();
    let mut i = chars.iter().take_while(|c| **c == ' ').count();
    let mut marker = None;
    if i < chars.len() && any_marker(chars[i]) {
        marker = Some(chars[i]);
        i += 1;
        while i < chars.len() && chars[i] == ' ' {
            i += 1;
        }
    }
    let num_col = i;
    let digits: String = chars[i..]
        .iter()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() || digits.len() > 2 {
        return None;
    }
    i += digits.len();
    if chars.get(i) != Some(&'.') || chars.get(i + 1) != Some(&' ') {
        return None;
    }
    let label: String = chars[i + 1..].iter().collect();
    if label.trim().is_empty() {
        return None;
    }
    Some(Opt {
        marker,
        number: digits.parse().ok()?,
        num_col,
        label: label.trim().to_string(),
    })
}

/// A row that continues the label of an option numbered at `num_col`.
fn continues(r: &Row, num_col: usize) -> bool {
    !r.blank && !r.border && r.opt.is_none() && r.indent > num_col
}

/// The key hints a Claude Code dialog's footer is made of, lowercased. A footer row is one
/// or more of them joined by ` · `, and nothing else.
const CLAUDE_HINTS: &[&str] = &[
    "esc to cancel",
    "tab to amend",
    "ctrl+e to explain",
    "enter to select",
    "enter to confirm",
    "↑/↓ to navigate",
    "↑↓ to navigate",
    "tab to add additional instructions",
    // 2.1.337
    "ctrl+x r to report unwanted prompt",
];

/// The same for Codex: its key-hint lines, whole.
const CODEX_HINTS: &[&str] = &[
    "press enter to confirm or esc to cancel",
    "press enter to select or esc to cancel",
    "↑/↓ to navigate",
];

/// A whole key-hint row of `agent`'s dialog (`line` cleaned, frame removed): only known
/// hints, joined by ` · `. A hint inside other text (a command's prompt) is not one.
fn is_footer(agent: HookAgent, line: &str) -> bool {
    let hints = match agent {
        HookAgent::Claude => CLAUDE_HINTS,
        HookAgent::Codex => CODEX_HINTS,
        HookAgent::Pi => return false,
    };
    let l = line.to_lowercase();
    !l.is_empty() && l.split(" · ").all(|seg| hints.contains(&seg.trim()))
}

/// FNV-1a over the parts, each followed by a separator byte.
fn fingerprint<'a>(parts: impl IntoIterator<Item = &'a str>) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for p in parts {
        for b in p.bytes().chain(std::iter::once(0xff)) {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

/// The lines of a prompt's text capped to [`PROMPT_TEXT_MAX_CHARS`] in all: the first lines
/// that fit, and always the last one (the question).
fn cap_text(lines: &[String]) -> String {
    let Some((last, first)) = lines.split_last() else {
        return String::new();
    };
    let last = cap(last, PROMPT_TEXT_MAX_CHARS);
    let mut left = PROMPT_TEXT_MAX_CHARS - last.chars().count();
    let mut kept: Vec<String> = Vec::new();
    for l in first {
        // The line and its newline.
        let need = l.chars().count() + 1;
        if need <= left {
            kept.push(l.clone());
            left -= need;
        } else {
            if left >= 2 {
                kept.push(cap(l, left - 1));
            }
            break;
        }
    }
    kept.push(last);
    kept.join("\n")
}

/// The Permission Prompt `agent`'s TUI shows on `rows` (a [`ScreenModel`]'s visible rows),
/// if it is one this module recognises (see the module documentation).
pub fn extract(agent: HookAgent, rows: &[String]) -> Option<Found> {
    if agent == HookAgent::Pi {
        return None;
    }
    let r: Vec<Row> = rows.iter().map(|s| Row::new(s)).collect();
    // The lowest option row, past blank rows and the footer (plus the rows its own label
    // may have wrapped onto).
    let mut lowest = None;
    let mut seen = 0;
    for i in (0..r.len()).rev() {
        if r[i].blank {
            continue;
        }
        if r[i].opt.is_some() {
            lowest = Some(i);
            break;
        }
        seen += 1;
        if seen > FOOTER_MAX + 3 {
            return None;
        }
    }
    let lowest = lowest?;
    let mut end = lowest;
    let lowest_col = r[lowest].opt.as_ref()?.num_col;
    while end + 1 < r.len() && continues(&r[end + 1], lowest_col) {
        end += 1;
    }
    // Below the block only the dialog's own key hints and frame may follow: any other output
    // (a command's, an input prompt) means the dialog is not what the screen ends with.
    let mut footer: Vec<String> = Vec::new();
    for row in r[end + 1..].iter().filter(|x| !x.blank) {
        if row.border {
            continue;
        }
        let line = clean(&row.text);
        if !is_footer(agent, &line) && !(agent == HookAgent::Codex && line == CODEX_MCP_FOOTER) {
            return None;
        }
        footer.push(line);
    }
    if footer.len() > FOOTER_MAX {
        return None;
    }
    // Up to the first row that is neither an option nor a continuation; the block starts at
    // its first option row.
    let mut top = lowest;
    while top > 0 && !r[top - 1].blank && !r[top - 1].border {
        top -= 1;
    }
    while r[top].opt.is_none() {
        top += 1;
    }
    // Options, top first, with their wrapped rows joined.
    let mut opts: Vec<(Option<char>, u32, String)> = Vec::new();
    let mut col = 0;
    for row in &r[top..=end] {
        match &row.opt {
            Some(o) => {
                col = o.num_col;
                opts.push((o.marker, o.number, o.label.clone()));
            }
            None if continues(row, col) => {
                let last = opts.last_mut()?;
                last.2.push(' ');
                last.2.push_str(row.text.trim());
            }
            None => return None,
        }
    }
    let n = opts.len();
    if !(2..=PROMPT_OPTIONS_MAX.min(9)).contains(&n) {
        return None;
    }
    if opts
        .iter()
        .enumerate()
        .any(|(i, (_, num, _))| *num as usize != i + 1)
    {
        return None;
    }
    let marked: Vec<char> = opts.iter().filter_map(|o| o.0).collect();
    if marked.len() != 1 || !is_marker(agent, marked[0]) {
        return None;
    }
    if opts
        .iter()
        .any(|(_, _, l)| CHECKBOXES.iter().any(|c| l.contains(c)))
    {
        return None;
    }
    // The text: upward from the block to a border or two blank rows, the nearest
    // TEXT_ROWS_MAX rows of it. Whether a border (the dialog's frame) ends it is evidence.
    let mut text: Vec<(usize, String)> = Vec::new();
    let mut blanks = 0;
    let mut framed = false;
    let mut i = top;
    while i > 0 {
        i -= 1;
        let row = &r[i];
        if row.border {
            framed = true;
            break;
        }
        if row.blank {
            blanks += 1;
            // Codex 0.174 puts two blank rows between its command block (`$ …`) and the
            // options: only there, right above the options, two blank rows do not end it.
            let command_gap = agent == HookAgent::Codex
                && blanks == 2
                && text.is_empty()
                && i == top - 2
                && command_block_above(&r, i)
                && codex_run_question_above(&r, i)
                && codex_approval_options(&opts);
            if blanks >= 2 && !command_gap {
                break;
            }
            continue;
        }
        blanks = 0;
        let line = clean(&row.text.replace(is_box, " "));
        if !line.is_empty() && top - i <= TEXT_ROWS_MAX {
            text.push((i, line));
        }
    }
    text.reverse();
    let mcp = agent == HookAgent::Codex && codex_mcp_approval(&text, top, &footer, &opts);
    if !mcp && !evidence(agent, &text, top, framed, &footer) {
        return None;
    }
    let lines: Vec<String> = text.into_iter().map(|(_, l)| l).collect();
    let labels: Vec<String> = if mcp {
        CODEX_MCP_OPTIONS
            .iter()
            .map(|(n, _)| n.to_string())
            .collect()
    } else {
        opts.iter()
            .map(|(_, _, l)| clean(strip_key_hint(&clean(l))))
            .collect()
    };
    let fp = fingerprint(
        lines
            .iter()
            .map(String::as_str)
            .chain(std::iter::once("\u{0}options"))
            .chain(labels.iter().map(String::as_str)),
    );
    Some(Found {
        text: cap_text(&lines),
        options: labels
            .iter()
            .enumerate()
            .map(|(i, l)| FoundOption {
                label: cap(l, PROMPT_OPTION_MAX_CHARS),
                keys: vec![b'1' + i as u8],
            })
            .collect(),
        fingerprint: fp,
    })
}

/// Whether the rows right above row `i` (exclusive) are a Codex command block: non-blank
/// rows whose first one starts with `$ ` (the command, its wrapped rows below it).
fn command_block_above(r: &[Row], i: usize) -> bool {
    let mut k = i;
    while k > 0 && !r[k - 1].blank && !r[k - 1].border {
        k -= 1;
    }
    k < i && r[k].text.trim_start().starts_with("$ ")
}

/// Whether Codex's command approval question (`Would you like to run the following
/// command?`, as recorded in `codex-0.174.0-exec-100x30`) is above the command block that
/// ends right above row `i`: within [`TEXT_ROWS_MAX`] rows, single blank rows between.
fn codex_run_question_above(r: &[Row], i: usize) -> bool {
    let mut k = i;
    let mut blanks = 0;
    while k > 0 && i - k < TEXT_ROWS_MAX {
        k -= 1;
        let row = &r[k];
        if row.border {
            return false;
        }
        if row.blank {
            blanks += 1;
            if blanks >= 2 {
                return false;
            }
            continue;
        }
        blanks = 0;
        if row.text.trim() == "Would you like to run the following command?" {
            return true;
        }
    }
    false
}

/// The options of Codex's command approval, as recorded: the first answers yes, the last no.
fn codex_approval_options(opts: &[(Option<char>, u32, String)]) -> bool {
    let label = |o: Option<&(Option<char>, u32, String)>| {
        o.map(|o| o.2.trim().to_string()).unwrap_or_default()
    };
    opts.len() >= 2
        && label(opts.first()).starts_with("Yes")
        && label(opts.last()).starts_with("No")
}

/// The key-hint row under Codex 0.175's MCP tool approval (`codex-0.175.0-mcp-approval-*`),
/// whole.
const CODEX_MCP_FOOTER: &str = "enter to submit | esc to cancel";

/// The options of Codex 0.175's MCP tool approval as recorded: name, then the description
/// Codex draws in a second column (wrapped onto rows of their own on a narrow screen). A
/// digit selects its option and submits the form at once (recorded: `1`, `2`, `4`).
const CODEX_MCP_OPTIONS: &[(&str, &str)] = &[
    ("Allow", "Run the tool and continue"),
    (
        "Allow for this session",
        "Run the tool and remember this choice for this session",
    ),
    (
        "Always allow",
        "Run the tool and remember this choice for future tool calls",
    ),
    ("Cancel", "Cancel this tool call"),
];

/// Whether the block and the rows around it are Codex 0.175's approval of an MCP tool call,
/// exactly as recorded (`codex-0.175.0-mcp-approval-*`):
///
/// ```text
///   Field 1/1                                   (or `Field 1/1 (1 required unanswered)`)
///   Allow the xshell MCP server to run tool "xshell_send"?      (may wrap)
///
///   target: 9d044a85                            (the call's arguments)
///
///   › 1. Allow                   Run the tool and continue
///     2. Allow for this session  Run the tool and remember this choice for this session
///     3. Always allow            Run the tool and remember this choice for future tool calls
///     4. Cancel                  Cancel this tool call
///   enter to submit | esc to cancel
/// ```
///
/// A tool without arguments (`xshell_whoami`; `codex-0.175.0-mcp-approval-noargs-100x30`) has
/// no argument rows and no blank row: the options follow the question at once.
///
/// The form's only field (a form of several fields is not answered by one key), the
/// question right below it, then either a blank row right above the options or (no
/// arguments) the options right below the question, the four options with their names and
/// descriptions as recorded, in order, and the footer row alone. Anything else stays
/// unanswerable.
fn codex_mcp_approval(
    text: &[(usize, String)],
    top: usize,
    footer: &[String],
    opts: &[(Option<char>, u32, String)],
) -> bool {
    if footer != [CODEX_MCP_FOOTER] || opts.len() != CODEX_MCP_OPTIONS.len() {
        return false;
    }
    let options = opts
        .iter()
        .zip(CODEX_MCP_OPTIONS)
        .all(|((_, _, l), (n, d))| {
            // The name, at least two spaces, then the description (its wrapped rows joined).
            l.split_once("  ")
                .is_some_and(|(name, desc)| name == *n && clean(desc) == *d)
        });
    let Some(&(last, _)) = text.last() else {
        return false;
    };
    if !options || last >= top {
        return false;
    }
    let Some(k) = text
        .iter()
        .position(|(_, l)| l == "Field 1/1" || l == "Field 1/1 (1 required unanswered)")
    else {
        return false;
    };
    // The question: the rows right below the field's row, up to a blank row.
    let mut question = String::new();
    let mut row = text[k].0;
    for (r, l) in &text[k + 1..] {
        if *r != row + 1 {
            break;
        }
        if !question.is_empty() {
            question.push(' ');
        }
        question.push_str(l);
        row = *r;
    }
    // A blank row above the options, or the question itself right above them.
    let blank_above = last + 1 < top;
    let no_arguments = row == last && last + 1 == top;
    if !blank_above && !no_arguments {
        return false;
    }
    let tail = question
        .strip_prefix("Allow the ")
        .and_then(|q| q.split_once(" MCP server to run tool \""))
        .map(|(server, tool)| (server, tool.strip_suffix("\"?")));
    matches!(tail, Some((server, Some(tool)))
        if !server.is_empty() && !tool.is_empty() && !tool.contains('"'))
}

/// The agent's own dialog around the block (module documentation, step 3). `text` holds the
/// rows above the block (row index, cleaned line), top first.
fn evidence(
    agent: HookAgent,
    text: &[(usize, String)],
    top: usize,
    framed: bool,
    footer: &[String],
) -> bool {
    // The paragraph a line starts: it and the lines right below it.
    let paragraph_from = |k: usize| -> String {
        let mut p = text[k].1.clone();
        let mut row = text[k].0;
        for (r, l) in &text[k + 1..] {
            if *r != row + 1 {
                break;
            }
            p.push(' ');
            p.push_str(l);
            row = *r;
        }
        p
    };
    match agent {
        HookAgent::Pi => false,
        HookAgent::Claude => {
            // The question directly above the block (one blank row between at most).
            let Some((last_row, _)) = text.last() else {
                return false;
            };
            if top - last_row > 2 {
                return false;
            }
            let Some(k) = (0..text.len()).rev().find(|&k| {
                text[k].1.starts_with("Do you want ")
                    && text[k..].windows(2).all(|w| w[1].0 == w[0].0 + 1)
            }) else {
                return false;
            };
            // Inside the dialog: its frame above, or its cancel hint below.
            let hint = footer
                .iter()
                .any(|f| f.to_ascii_lowercase().contains("esc to cancel"));
            paragraph_from(k).ends_with('?') && (framed || hint)
        }
        HookAgent::Codex => {
            let asks = (0..text.len()).any(|k| {
                text[k].1.starts_with("Would you like to ") && paragraph_from(k).contains('?')
            });
            asks && footer.iter().any(|f| f.contains(" to confirm"))
        }
    }
}

/// Rows below a chat composer that may be its footer (key hints, mode, status line).
pub const COMPOSER_FOOTER_MAX: usize = 4;
/// The shortest rule (or box top) a Claude Code composer is framed by.
const COMPOSER_RULE_MIN: usize = 20;

/// The prompt mark a composer's first row starts with.
fn is_composer_mark(agent: HookAgent, c: char) -> bool {
    match agent {
        HookAgent::Claude => matches!(c, '❯' | '>'),
        HookAgent::Codex => c == '›',
        HookAgent::Pi => false,
    }
}

/// A row made only of `─`, at least [`COMPOSER_RULE_MIN`] of them (leading spaces allowed).
fn is_rule(row: &str) -> bool {
    let t = row.trim();
    t.chars().count() >= COMPOSER_RULE_MIN && t.chars().all(|c| c == '─')
}

/// A round box's top or bottom: `╭─…─╮` or `╰─…─╯`.
fn is_box_edge(row: &str, top: bool) -> bool {
    let (l, r) = if top { ('╭', '╮') } else { ('╰', '╯') };
    let t = row.trim();
    let mut c = t.chars();
    c.next() == Some(l)
        && c.next_back() == Some(r)
        && t.chars().count() >= COMPOSER_RULE_MIN
        && c.all(|c| c == '─')
}

/// The space after the prompt mark: Claude Code 2.1.3xx draws a no-break space (U+00A0)
/// there, older versions and Codex a plain one.
fn is_mark_space(c: char) -> bool {
    matches!(c, ' ' | '\u{a0}')
}

/// The composer's first row: the agent's prompt mark at most two columns in, then a space
/// (plain or no-break) or nothing (an empty input). Never an option row (`❯ 1. Yes` is a
/// dialog's focus, with either space).
fn is_composer_head(agent: HookAgent, row: &str) -> bool {
    let lead = row.chars().take_while(|c| *c == ' ').count();
    let rest: Vec<char> = row.chars().skip(lead).collect();
    lead <= 2
        && rest.first().is_some_and(|c| is_composer_mark(agent, *c))
        && rest.get(1).is_none_or(|c| is_mark_space(*c))
        && parse_option(&row.replace('\u{a0}', " ")).is_none()
}

/// Whether the row right above the input box's top edge (`r[top]`) shows that no
/// completion menu is open. Both agents draw their menus (slash commands, `@` files and
/// agents, Codex's `$` skills) right above the box, so that row is a menu's while one is
/// open. Positively clear only:
///
/// - **Codex** 0.174: blank (`codex-0.174.0-composer-*`; with a menu it is the menu's last
///   item or its key hints, `codex-0.174.0-at-menu`, `-skill-picker`).
/// - **Claude Code** 2.1.337: blank, or one of its own recorded right-aligned hints
///   (`is_claude_box_hint`), in the right half and ending at most two columns before the
///   edge (`claude-2.1.337-composer-*`); a menu's rows start at the left
///   (`claude-2.1.337-slash-menu`, `-at-popup`). Its longer hints
///   ([`CLAUDE_BOX_HINTS_FOOTED`]) end the same way but may start in the left half: they
///   count only with independent evidence of its composer, its own footer below the box
///   (`footer`). So do its notices there (2.1.339: `✔ Update installed · /restart to apply`
///   after a background update, the login notice, possibly cut with `…`) and a row of
///   several items ([`claude_box_row`]).
///
/// The box at the screen's top row leaves no row to tell (a menu may have scrolled off):
/// not clear.
fn menu_region_clear(agent: HookAgent, r: &[&str], top: usize, footer: bool) -> bool {
    if top == 0 {
        return false;
    }
    let above = r[top - 1];
    if above.trim().is_empty() {
        return true;
    }
    if agent != HookAgent::Claude {
        return false;
    }
    let width = r[top].chars().count();
    let lead = above.chars().take_while(|c| *c == ' ').count();
    let text = above.trim();
    let end = lead + text.chars().count();
    if end > width || end + 2 < width || lead == 0 {
        return false;
    }
    match claude_box_row(text) {
        Some(BoxRow::Short) => lead * 2 >= width,
        // A menu or picker drawn above a long row would be hidden by it: the row above
        // must be one it was recorded under, blank or Claude Code's spinner row
        // ([`is_claude_spinner_row`]; 2.1.341, Lesani/xshell#169).
        Some(BoxRow::Footed) => {
            footer
                && top >= 2
                && (r[top - 2].trim().is_empty() || is_claude_spinner_row(r[top - 2]))
        }
        None => false,
    }
}

/// What the row right above Claude Code's input box holds ([`claude_box_row`]).
#[derive(Clone, Copy, Debug, PartialEq)]
enum BoxRow {
    /// One short hint ([`is_claude_box_hint`]): clear when in the right half.
    Short,
    /// A long hint or notice, or several items: clear only with Claude Code's own footer.
    Footed,
}

/// Claude Code's row right above its input box: one or more items joined by ` · `, each a
/// short hint ([`is_claude_box_hint`]), a long hint ([`CLAUDE_BOX_HINTS_FOOTED`]) or a
/// notice ([`is_claude_notice`]), a notice possibly cut with `…` when the row is narrow
/// (2.1.339 at 60 columns: `Your login expires in… · ✔ Update installed · /restart …`,
/// `claude-2.1.339-update-notice-*`). Items hold ` · ` themselves, so every split is tried.
fn claude_box_row(text: &str) -> Option<BoxRow> {
    // 2.1.341's own rows stand alone, as recorded: the weekly-limit notice (whole or cut at
    // the row's end) and `command moved to the background`.
    let usage = claude_usage_notice(text) == Some(true)
        || text.strip_suffix('…').is_some_and(claude_usage_cut);
    if usage || text == CLAUDE_BACKGROUNDED {
        return Some(BoxRow::Footed);
    }
    let parts: Vec<&str> = text.split(" · ").collect();
    // items(i): the fewest items parts[i..] split into, and whether all are footed-free. A
    // cut item ends the row, except the login notice's cut before the update notice
    // (2.1.339, recorded).
    fn items(parts: &[&str], i: usize) -> Option<(usize, bool)> {
        if i == parts.len() {
            return Some((0, true));
        }
        let mut best: Option<(usize, bool)> = None;
        for j in i + 1..=parts.len() {
            let item = parts[i..j].join(" · ");
            let Some(short) = claude_box_item(&item) else {
                continue;
            };
            if item.ends_with('…')
                && j < parts.len()
                && !(item.starts_with(CLAUDE_LOGIN_EXPIRES.0.trim_end())
                    && parts[j..]
                        .join(" · ")
                        .starts_with(CLAUDE_UPDATE_INSTALLED_HEAD))
            {
                continue;
            }
            if let Some((n, s)) = items(parts, j) {
                let cand = (n + 1, s && short);
                if best.is_none_or(|b| cand.0 < b.0) {
                    best = Some(cand);
                }
            }
        }
        best
    }
    match items(&parts, 0)? {
        (1, true) => Some(BoxRow::Short),
        _ => Some(BoxRow::Footed),
    }
}

/// One item of [`claude_box_row`]: `Some(true)` a short hint, `Some(false)` a long hint or
/// a (possibly cut) notice.
fn claude_box_item(item: &str) -> Option<bool> {
    if is_claude_box_hint(item) {
        return Some(true);
    }
    if CLAUDE_BOX_HINTS_FOOTED.contains(&item) || is_claude_notice(item) {
        return Some(false);
    }
    let cut = item.strip_suffix('…')?;
    (cut.trim().chars().count() >= 8 && claude_notice_cut(cut)).then_some(false)
}

/// 2.1.341's right-aligned row after ctrl+b moved a running command to the background
/// (`claude-2.1.341-midturn-bg-*`): alone on its row ([`claude_box_row`]).
const CLAUDE_BACKGROUNDED: &str = "command moved to the background";

/// The update notice's first part, which follows the login notice's cut (2.1.339).
const CLAUDE_UPDATE_INSTALLED_HEAD: &str = "✔ Update installed";

/// `cut` (a row without its final `…`) is the weekly-limit notice cut at the row's end:
/// a proper start of it ([`claude_usage_notice`]) that keeps at least `… · resets`, the
/// shortest recorded.
fn claude_usage_cut(cut: &str) -> bool {
    claude_usage_notice(cut.trim_end()) == Some(false)
        && cut.contains(CLAUDE_USAGE_NOTICE.1.trim_end())
}

/// Claude Code's spinner row while it works, the row a notice above its box was recorded
/// under (2.1.341: `✢ Nucleating… (7s · ↓ 416 tokens)`, `* Grooving… (43s · ↓ 676 tokens ·
/// thinking)`): a one-character glyph, one word ending in `…`, then optionally its run time
/// (`7s`, `2m 5s`, `1h 3m`), tokens (`↓ <n> tokens`), `thinking` or `thought for <time>` in
/// brackets.
fn is_claude_spinner_row(row: &str) -> bool {
    let mut chars = row.chars();
    let glyph = chars.next();
    if !glyph.is_some_and(|c| !c.is_alphanumeric() && !c.is_whitespace())
        || chars.next() != Some(' ')
    {
        return false;
    }
    let rest = chars.as_str();
    let Some((word, tail)) = rest.split_once('…') else {
        return false;
    };
    if word.is_empty() || !word.chars().all(|c| c.is_alphabetic() || c == '-') {
        return false;
    }
    if tail.is_empty() {
        return true;
    }
    let Some(inner) = tail.strip_prefix(" (").and_then(|t| t.strip_suffix(')')) else {
        return false;
    };
    let digits = |d: &str, max: usize| {
        !d.is_empty() && d.len() <= max && d.bytes().all(|b| b.is_ascii_digit())
    };
    let time = |p: &str| {
        let unit = |w: &str, u: char| w.strip_suffix(u).is_some_and(|d| digits(d, 3));
        match p.split_once(' ') {
            None => unit(p, 's'),
            Some((a, b)) => (unit(a, 'm') && unit(b, 's')) || (unit(a, 'h') && unit(b, 'm')),
        }
    };
    let tokens = |p: &str| {
        p.strip_prefix("↓ ")
            .and_then(|n| n.strip_suffix(" tokens"))
            .is_some_and(|n| {
                let n = n.strip_suffix('k').unwrap_or(n);
                !n.is_empty() && n.len() <= 8 && n.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            })
    };
    inner.split(" · ").all(|p| {
        time(p) || tokens(p) || p == "thinking" || p.strip_prefix("thought for ").is_some_and(time)
    })
}

/// The fixed parts of Claude Code's weekly-limit notice right above its input box, shown for
/// about 8 s mid-turn (2.1.341, `claude-2.1.341-midturn-usage-notice-*`, recorded `You've
/// used 42% of your weekly limit · resets Jan 11, 9am (UTC) · /usage-credits to keep using …`
/// with synthetic figures; the binary's string `/usage-credits to keep using Claude Code`):
/// the text before the percentage, the text between it and the reset time, and the tail
/// after the reset time.
const CLAUDE_USAGE_NOTICE: (&str, &str, &str) = (
    "You've used ",
    "% of your weekly limit · resets ",
    " · /usage-credits to keep using Claude Code",
);

/// How far `text` matches Claude Code's weekly-limit notice ([`CLAUDE_USAGE_NOTICE`]), its
/// only variable parts the percentage (1 to 3 digits) and the reset time (`Jan 11, 9am
/// (UTC)`: a three-letter month, a day, an hour with optional minutes, `am` or `pm`, the
/// time zone in brackets): `Some(true)` the whole notice, `Some(false)` a proper start of it
/// (what is left when the row cuts it with `…`; [`claude_box_item`] also needs the cut to
/// keep at least `… · resets`, the shortest recorded), `None` anything else.
fn claude_usage_notice(text: &str) -> Option<bool> {
    enum M<'a> {
        Rest(&'a str),
        End,
    }
    fn lit<'a>(s: &'a str, l: &str) -> Option<M<'a>> {
        match s.strip_prefix(l) {
            Some(r) => Some(M::Rest(r)),
            None => l.starts_with(s).then_some(M::End),
        }
    }
    fn class<'a>(s: &'a str, ok: fn(char) -> bool, min: usize, max: usize) -> Option<M<'a>> {
        let n = s.chars().take_while(|c| ok(*c)).take(max + 1).count();
        if n > max {
            return None;
        }
        let rest = &s[s.char_indices().nth(n).map_or(s.len(), |(i, _)| i)..];
        if rest.is_empty() {
            return Some(M::End);
        }
        (n >= min).then_some(M::Rest(rest))
    }
    fn alt<'a>(s: &'a str, ls: &[&str]) -> Option<M<'a>> {
        if let Some(r) = ls.iter().find_map(|l| s.strip_prefix(l)) {
            return Some(M::Rest(r));
        }
        ls.iter().any(|l| l.starts_with(s)).then_some(M::End)
    }
    let (head, mid, tail) = CLAUDE_USAGE_NOTICE;
    let digit = |c: char| c.is_ascii_digit();
    // One part of the notice: what follows it, or `End` (the text ends inside it).
    type Step<'s> = &'s dyn Fn(&str) -> Option<M>;
    let steps: &[Step] = &[
        &|s| lit(s, head),
        &|s| class(s, digit, 1, 3),
        &|s| lit(s, mid),
        &|s| class(s, |c| c.is_ascii_alphabetic(), 3, 3),
        &|s| lit(s, " "),
        &|s| class(s, digit, 1, 2),
        &|s| lit(s, ", "),
        &|s| class(s, digit, 1, 2),
        &|s| match s.strip_prefix(':') {
            Some(r) => match class(r, digit, 2, 2)? {
                M::Rest(r) => Some(M::Rest(r)),
                M::End => Some(M::End),
            },
            None if s.is_empty() => Some(M::End),
            None => Some(M::Rest(s)),
        },
        &|s| alt(s, &["am", "pm"]),
        &|s| lit(s, " ("),
        &|s| {
            class(
                s,
                |c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '+' | '-'),
                1,
                40,
            )
        },
        &|s| lit(s, ")"),
        &|s| lit(s, tail),
    ];
    let mut rest = text;
    for step in steps {
        match step(rest)? {
            M::Rest(r) => rest = r,
            M::End => return Some(false),
        }
    }
    rest.is_empty().then_some(true)
}

/// Claude Code 2.1.337's hints right above its input box that may be longer than half a
/// row (recorded on Windows, #40): after one Esc on a draft, and after a paste in a session
/// it takes for SSH. Neither establishes a composer: they clear the menu region only with
/// Claude Code's own footer below the box ([`menu_region_clear`]).
const CLAUDE_BOX_HINTS_FOOTED: &[&str] = &[
    "esc again to clear",
    "no image over SSH · copy the file over, paste its path",
];

/// Claude Code's native auto-updater's notice once it installed a newer version in the
/// background (2.1.339, `claude-2.1.339-update-notice-*`; the binary's strings `Update
/// installed`, ` · `, `/restart to apply`, the check mark drawn before it).
const CLAUDE_UPDATE_INSTALLED: &str = "✔ Update installed · /restart to apply";

/// The login notice's ends (2.1.339 recorded `Your login expires in 1 day · run /login to
/// renew`; the binary's strings `Your login expires in ` and ` · run /login to renew`).
const CLAUDE_LOGIN_EXPIRES: (&str, &str) = ("Your login expires in ", " · run /login to renew");

/// A notice Claude Code draws right above its input box ([`claude_box_row`]): the update
/// notice, or the login notice with `<n> day` or `<n> days` (only `1 day` is recorded).
fn is_claude_notice(item: &str) -> bool {
    item == CLAUDE_UPDATE_INSTALLED || claude_login_notices(item).iter().any(|n| n == item)
}

/// The whole login notices `item` may be (or be the start of): its day count, else 1.
fn claude_login_notices(item: &str) -> Vec<String> {
    let (head, tail) = CLAUDE_LOGIN_EXPIRES;
    let n: String = item
        .strip_prefix(head)
        .unwrap_or("")
        .chars()
        .take_while(char::is_ascii_digit)
        .take(3)
        .collect();
    let n = if n.is_empty() { "1".to_string() } else { n };
    ["day", "days"]
        .iter()
        .map(|unit| format!("{head}{n} {unit}{tail}"))
        .collect()
}

/// `cut` (an item without its final `…`, at least its first word: 8 characters) is a
/// notice's start, shorter than the notice.
fn claude_notice_cut(cut: &str) -> bool {
    let mut whole = claude_login_notices(cut);
    whole.push(CLAUDE_UPDATE_INSTALLED.to_string());
    whole.iter().any(|w| w.starts_with(cut) && w != cut)
}

/// Claude Code 2.1.337's own hints right above its input box, as recorded: the reasoning
/// effort (`◐ medium · /effort`: a one-character gauge, an effort, its command) and the
/// external editor's (`ctrl+g to edit in nano`, on Windows `ctrl+g to edit in Notepad`: one
/// ASCII word for the editor), and `ctrl+y to paste deleted text` after a draft was
/// cleared. Its longer hints: [`CLAUDE_BOX_HINTS_FOOTED`].
fn is_claude_box_hint(text: &str) -> bool {
    if text == "ctrl+y to paste deleted text" {
        return true;
    }
    const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
    if let Some(gauge) = text.strip_suffix(" · /effort") {
        let mut w = gauge.split(' ');
        return matches!((w.next(), w.next(), w.next()),
            (Some(g), Some(e), None)
                if g.chars().count() == 1
                    && !g.chars().all(char::is_alphanumeric)
                    && EFFORTS.contains(&e));
    }
    // One ASCII word: `nano`, `vim`, and on Windows `Notepad` (#40).
    text.strip_prefix("ctrl+g to edit in ")
        .is_some_and(|ed| !ed.is_empty() && ed.chars().all(|c| c.is_ascii_alphanumeric()))
}

/// Claude Code draws its `@` menu (files, agents) a frame or more after the text it
/// completes (`claude-2.1.337-at-popup`: the text 10 ms after the paste, the menu 39 ms
/// after it, once its file search answered; the Daemon presses Enter 50 ms after the
/// paste), so a menu that is not drawn yet cannot be told from none. An input whose last
/// word starts with `@` (where a paste leaves the caret) is therefore not the composer.
/// Its slash menu comes with the text (`claude-2.1.337-slash-paste`), Codex's menus too.
/// Unless the caret sits past a blank after that word (`caret`, the screen row
/// [`ScreenModel::caret_past_blank`] gives): then the word is closed and Claude Code opens
/// no menu for it (`claude-2.1.337-at-read-space`, watched for 1.5 s), so a reply ending in
/// an `@` word is typed with a space after it. `head`: the screen row of `input[0]`.
/// A last row that is one word, below another input row, may be the end of a word wrapped
/// from it: the two are read as one word then (`@re` / `ad`), so a wrapped mention is not
/// missed; the caret never lifts the refusal for it.
fn claude_mention_pending(input: &[String], head: usize, caret: Option<usize>) -> bool {
    let Some(i) = input.iter().rposition(|row| !row.trim().is_empty()) else {
        return false;
    };
    let last_word = |row: &str| {
        row.trim_end()
            .rsplit(char::is_whitespace)
            .next()
            .map(str::to_string)
    };
    let row = input[i].trim();
    let wrapped = i > 0 && !row.contains(char::is_whitespace) && !input[i - 1].trim().is_empty();
    if wrapped && last_word(&input[i - 1]).is_some_and(|w| w.starts_with('@')) {
        return true;
    }
    let ends_in_mention = last_word(&input[i]).is_some_and(|w| w.starts_with('@'));
    ends_in_mention && caret != Some(head + i)
}

/// A row continuing a multi-line or wrapped input: blank, or indented by at least two
/// columns, and not an option row. `verified`: the composer is told by its frame, its own
/// footer and a clear menu region alone, so a numbered line of a draft (`  1. Check logs`)
/// continues it too.
/// A row carrying a list's focus glyph (`❯ 2. No`, `› 2.`) never continues it.
fn is_composer_continuation(row: &str, verified: bool) -> bool {
    let opt = parse_option(&row.replace('\u{a0}', " "));
    let focused = opt.as_ref().is_some_and(|o| o.marker.is_some())
        || row.trim_start().starts_with(any_marker);
    row.trim().is_empty() || (row.starts_with("  ") && !focused && (verified || opt.is_none()))
}

/// A composer footer row's parts: split at ` · ` and at runs of two or more spaces, cleaned
/// and lowercased.
fn footer_segments(row: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in row.split(" · ") {
        let mut cur = String::new();
        let mut spaces = 0;
        for c in part.chars() {
            if c == ' ' {
                spaces += 1;
                continue;
            }
            if spaces >= 2 && !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            } else if spaces == 1 && !cur.is_empty() {
                cur.push(' ');
            }
            spaces = 0;
            cur.push(c);
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    out.iter().map(|s| clean(s).to_lowercase()).collect()
}

/// `seg` is `<n>%<rest>` with a whole number `n` up to 100.
fn percent_then(seg: &str, rest: &str) -> bool {
    seg.strip_suffix(rest)
        .and_then(|n| n.strip_suffix('%'))
        .is_some_and(|n| {
            !n.is_empty()
                && n.len() <= 3
                && n.chars().all(|c| c.is_ascii_digit())
                && n.parse::<u32>().is_ok_and(|n| n <= 100)
        })
}

/// A Claude Code footer row cut at the screen's edge (a phone's narrow screen:
/// `⏸ manual mode on · ? for shortcuts · ← for ag…`, `claude-2.1.339-composer-idle-50x40`):
/// it ends with `…` in the grid's last two cells (`end`, where its content ends, against
/// `cols`, the grid's real width; both from the screen model, unknown is 0 and never a
/// cut), its other parts are footer parts, and what its last part shows names exactly one
/// of the footer's whole parts ([`CLAUDE_FOOTER_WHOLE`]) and starts no dialog hint
/// ([`CLAUDE_DIALOG_HINTS`]): `esc to c…` may be `esc to cancel`, so it is not a footer.
/// The residual risk: a dialog hint not in that list that starts like a footer part and is
/// cut at the same cell, under a framed `❯` box.
fn is_claude_footer_cut(row: &str, end: usize, cols: usize) -> bool {
    let Some(cut) = row.strip_suffix('…') else {
        return false;
    };
    if cols == 0 || end > cols || end + 2 < cols {
        return false;
    }
    // Every recorded cut keeps whole parts before it, the permission mode first
    // (`⏵⏵ bypass permissions on`, `⏸ manual mode on`): a cut part alone (`↓…`, `/…`) may be
    // a picker's hint (Sol's review of #169).
    let head_ok = |h: &str| {
        is_composer_footer(HookAgent::Claude, h)
            && footer_segments(h)
                .first()
                .is_some_and(|s| claude_footer_mode(s))
    };
    // Cut right after a separator (2.1.341: `⏵⏵ bypass permissions on · esc to interrupt ·…`,
    // `claude-2.1.341-midturn-footer-cut-50x40`): what is before it is a whole footer.
    if let Some(head) = cut.strip_suffix(" ·") {
        return head_ok(head);
    }
    let Some((head, last)) = cut.rsplit_once(" · ") else {
        return false;
    };
    let last = clean(last).to_lowercase();
    // Cut right after a whole part (2.1.341: `… · 1 monitor · esc to interrupt…`).
    if CLAUDE_FOOTER_WHOLE.contains(&last.as_str()) && !CLAUDE_DIALOG_HINTS.contains(&last.as_str())
    {
        return head_ok(head);
    }
    let starts = |list: &[&str]| {
        list.iter()
            .filter(|w| w.starts_with(&last) && **w != last)
            .count()
    };
    !last.is_empty()
        && starts(CLAUDE_FOOTER_WHOLE) == 1
        && starts(CLAUDE_DIALOG_HINTS) == 0
        && head_ok(head)
}

/// Hints Claude Code's dialogs and pickers show (and the generic ones of TUIs), which a cut
/// footer part must not start like ([`is_claude_footer_cut`]).
const CLAUDE_DIALOG_HINTS: &[&str] = &[
    "esc to cancel",
    "esc to go back",
    "esc to close",
    "esc to exit",
    "esc to dismiss",
    "esc to reject",
    "esc to skip",
    "enter to confirm",
    "enter to select",
    "enter to submit",
    "enter to continue",
    "enter to send",
    "enter to view",
    "enter to apply",
    "tab to amend",
    "tab to switch",
    "tab to toggle",
    "space to select",
    "space to toggle",
    "ctrl+e to explain",
    "ctrl+o to expand",
    "ctrl+r to search",
    "ctrl+c to cancel",
    "↑/↓ to navigate",
    "↑↓ to navigate",
    "←/→ to switch",
    "← to go back",
    "press enter to continue",
    "press enter to confirm",
    "press esc to cancel",
    "press ctrl+c to cancel",
    "y to confirm",
    "n to cancel",
    "? for help",
    // 2.1.341's subagent panel with focus (`claude-2.1.341-midturn-subagent-focus-*`), and
    // the arrows alone.
    "↑/↓ to select",
    "enter to view",
    "x to stop",
    "↓ to navigate",
    "↓ to select",
];

/// One part of Claude Code's footer under its input (2.1.296, 2.1.337): the shortcuts
/// hint, the clear and exit hints, the permission mode, the context left, the interrupt
/// hint while it works, the agents panel hint, a collapsed paste's hint.
fn is_claude_footer_segment(seg: &str) -> bool {
    if CLAUDE_FOOTER_WHOLE.contains(&seg) {
        return true;
    }
    claude_footer_mode(seg) || claude_footer_count(seg)
}

/// 2.1.341's count of background work in its footer (`1 shell`, `1 monitor`, both as
/// `1 shell, 1 monitor`, recorded in `claude-2.1.341-midturn-bg-*`; the binary's `shells`,
/// `monitors` for more): each a number of at most 3 digits, then the noun.
fn claude_footer_count(seg: &str) -> bool {
    seg.split(", ").all(|part| {
        let Some((n, noun)) = part.split_once(' ') else {
            return false;
        };
        !n.is_empty()
            && n.len() <= 3
            && n.bytes().all(|b| b.is_ascii_digit())
            && ["shell", "shells", "monitor", "monitors"].contains(&noun)
    })
}

/// Claude Code's footer parts that are whole strings (`is_claude_footer_segment`).
const CLAUDE_FOOTER_WHOLE: &[&str] = &[
    "? for shortcuts",
    "esc to clear",
    "esc again to clear",
    "press ctrl-c again to exit",
    "press ctrl+c again to exit",
    "run /compact to compact & continue",
    "esc to interrupt",
    "← for agents",
    "paste again to expand",
    // 2.1.341 while background shells or subagents run (`claude-2.1.341-midturn-bg-*`,
    // `-subagent-*`, `-tasks-footer-*`).
    "↓ to manage",
    "/tasks to see subagents",
];

/// The rest of [`is_claude_footer_segment`]: the permission mode, the context left.
fn claude_footer_mode(seg: &str) -> bool {
    const MODES: &[&str] = &[
        "accept edits on",
        "plan mode on",
        "auto mode on",
        "bypass permissions on",
        "manual mode on",
    ];
    // `⏵⏵ accept edits on (shift+tab to cycle)`: the mode's symbol, its name, the hint.
    let mode = seg.trim_start_matches(|c: char| !c.is_ascii_alphanumeric() && c != ' ');
    let mode = mode.trim_start();
    let mode = mode.strip_suffix(" (shift+tab to cycle)").unwrap_or(mode);
    if MODES.contains(&mode) {
        return true;
    }
    if let Some(inner) = seg
        .strip_prefix("context low (")
        .and_then(|r| r.strip_suffix(" remaining)"))
    {
        return percent_then(inner, "");
    }
    percent_then(seg, " until auto-compact") || percent_then(seg, " context used")
}

/// One part of Codex's footer under its composer (0.154): `<key> <hint>` for its known
/// hints (`? for shortcuts`, `tab to queue message`, `esc again to edit previous message`,
/// `⏎ send`…), and the context left.
fn is_codex_footer_segment(seg: &str) -> bool {
    const KEYS: &[&str] = &[
        "?",
        "tab",
        "esc",
        "esc esc",
        "enter",
        "⏎",
        "/",
        "!",
        "@",
        "ctrl + c",
        "ctrl+c",
        "⌃c",
        "ctrl + j",
        "ctrl+j",
        "⌃j",
        "ctrl + t",
        "ctrl+t",
        "⌃t",
        "ctrl + g",
        "ctrl+g",
        "⌃g",
        "shift + enter",
        "shift+enter",
        "shift + tab",
        "shift+tab",
    ];
    const HINTS: &[&str] = &[
        "for shortcuts",
        "to edit previous message",
        "to queue message",
        "to queue",
        "to submit message",
        "to interrupt",
        "for commands",
        "for shell commands",
        "for newline",
        "for file paths",
        "to edit in external editor",
        "to view transcript",
        "to change mode",
        "to quit",
        "send",
        "newline",
        "transcript",
        "quit",
    ];
    // 0.174's own new parts, whole (not combined with the keys and hints above).
    const EXACT: &[&str] = &["← for agents", "f2 to view"];
    if EXACT.contains(&seg) {
        return true;
    }
    if percent_then(seg, " context left") || percent_then(seg, " context used") {
        return true;
    }
    // `⚠ 1 warning` (0.174), with `f2 to view` beside it.
    if let Some(n) = seg.strip_prefix("⚠ ").and_then(|r| {
        r.strip_suffix(" warnings")
            .or_else(|| r.strip_suffix(" warning"))
    }) {
        return !n.is_empty() && n.len() <= 4 && n.chars().all(|c| c.is_ascii_digit());
    }
    HINTS.iter().any(|h| {
        seg.strip_suffix(h)
            .and_then(|k| k.strip_suffix(' '))
            .map(|k| k.strip_suffix(" again").unwrap_or(k))
            .is_some_and(|k| KEYS.contains(&k))
    })
}

/// Codex 0.175's hint row on a phone's narrow screen, where it shortens `⚠ 1 warning · f2
/// to view` to `⚠ 1 · f2` at the row's end (`codex-0.175.0-midturn-hint-cut-50x40`:
/// `← for agents · esc to interrupt        ⚠ 1 · f2`): the row without that tail, when the
/// tail follows a gap of at least two spaces after other text. The rest must still be made
/// of Codex's own parts ([`is_composer_footer`]).
fn codex_warning_cut(row: &str) -> Option<&str> {
    let (head, n) = row.trim_end().strip_suffix(" · f2")?.rsplit_once("⚠ ")?;
    let ok = !n.is_empty() && n.len() <= 4 && n.bytes().all(|b| b.is_ascii_digit());
    let rest = head.strip_suffix("  ")?.trim_end();
    (ok && !rest.trim().is_empty()).then_some(rest)
}

/// [`codex_warning_cut`] where it was recorded: the hint row under Codex's framed composer,
/// its last row, cut at the grid's real edge (its content ends at most two cells before
/// `cols`; width unknown is never a cut), the rest made of Codex's own parts.
fn codex_warning_cut_at(row: &str, end: Option<&usize>, cols: usize) -> bool {
    let at_edge = end.is_some_and(|e| cols > 0 && *e <= cols && e + 2 >= cols);
    at_edge && codex_warning_cut(row).is_some_and(|rest| is_composer_footer(HookAgent::Codex, rest))
}

/// How many rows Codex's status row takes from `r[at]` (`None`: it does not start there).
/// One, or up to [`CODEX_STATUS_ROWS_MAX`] when Codex wrapped its thread title at a word on
/// a phone's narrow screen, as recorded (`codex-0.174.0-composer-working-60x40`:
/// `GPT-6-Luna low · /tmp/…/proj · Run busy.sh` / `and wait`; live at 60×40:
/// `… · /tmp/…/proj ·` / `Reply with ready`). What Codex wraps is only the last part, the
/// title, so a wrap is read only:
/// - after a first row that is a status row with its directory whole (`<model> <effort> ·
///   <directory>`, then ` · ` and the title's start, or a bare ` ·` when the title's first
///   word did not fit);
/// - over rows indented like it, each a real wrap in the grid's real width (`g.cols`, from
///   the screen model, and the cells the row above fills, `g.ends`: its next word did not
///   fit), plain text (not a Codex hint row, a question, an option or a key hint:
///   [`is_status_line`]) with no ` · ` (it would be another part);
/// - and only when Codex's hint row follows right below (`← for agents · …`, `tab to queue
///   message`, `⚠ 1 warning · f2 to view`), as in every recording: a heading or a picker's
///   text below a status row (`Select a workspace to continue`) is not followed by one.
///
/// Width unknown (`g.cols` 0): never a wrap. The residual risk: a title is arbitrary text,
/// so a dialog that drew one plain row right under a full status row and Codex's own hint
/// row under that would pass; Codex draws its pickers and approvals in place of the frame.
fn codex_status_rows(r: &[&str], at: usize, g: Grid) -> Option<usize> {
    let first = *r.get(at)?;
    if is_codex_status_row(first) && (g.cols == 0 || !codex_title_wraps(r, at, g)) {
        return Some(1);
    }
    let base = first.trim_end();
    let base = base.strip_suffix(" ·").unwrap_or(base);
    if !is_codex_status_row(base) || g.cols == 0 {
        return None;
    }
    let indent = first.chars().take_while(|c| *c == ' ').count();
    let mut n = 1;
    while n < CODEX_STATUS_ROWS_MAX {
        let Some(row) = r.get(at + n) else { break };
        let lead = row.chars().take_while(|c| *c == ' ').count();
        let word = row.trim().split(' ').next().unwrap_or("");
        let above = g.ends.get(at + n - 1).copied().unwrap_or(usize::MAX);
        let wrapped = !word.is_empty()
            && lead == indent
            && above.saturating_add(1 + word.chars().count()) > g.cols
            && !row.contains(" · ")
            && !is_composer_footer(HookAgent::Codex, row)
            && is_status_line(row);
        if !wrapped {
            break;
        }
        n += 1;
    }
    let hint = r.get(at + n).is_some_and(|row| {
        is_composer_footer(HookAgent::Codex, row)
            || (at + n + 1 == r.len() && codex_warning_cut_at(row, g.ends.get(at + n), g.cols))
    });
    (n > 1 && hint).then_some(n)
}

/// Whether the row under the status row at `r[at]` would continue it ([`codex_status_rows`]
/// reads it then); else a full status row stands alone.
fn codex_title_wraps(r: &[&str], at: usize, g: Grid) -> bool {
    let Some(row) = r.get(at + 1) else {
        return false;
    };
    let word = row.trim().split(' ').next().unwrap_or("");
    let above = g.ends.get(at).copied().unwrap_or(usize::MAX);
    !word.is_empty()
        && !is_composer_footer(HookAgent::Codex, row)
        && above.saturating_add(1 + word.chars().count()) > g.cols
}

/// The most rows Codex's status row is read across when it wraps.
const CODEX_STATUS_ROWS_MAX: usize = 3;

/// Codex's status row under its framed composer (0.174), as recorded:
/// `<model> <effort> · <directory>`, then optionally ` · <thread title>`. The model is one
/// word with a digit (`GPT-6-Luna`), the effort one of Codex's reasoning efforts (0.175
/// shows `default` when none is configured: `codex-0.175.0-midturn-*`), the directory
/// absolute or home-relative.
fn is_codex_status_row(row: &str) -> bool {
    const EFFORTS: &[&str] = &[
        "none", "minimal", "low", "medium", "high", "xhigh", "default",
    ];
    let parts: Vec<&str> = row.trim().split(" · ").collect();
    let Some((model, effort)) = parts[0].split_once(' ') else {
        return false;
    };
    parts.len() >= 2
        && !model.is_empty()
        && model.chars().any(|c| c.is_ascii_digit())
        && model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
        && EFFORTS.contains(&effort)
        && parts[1].trim().starts_with(['/', '~'])
        && !parts[1].contains(char::is_whitespace)
}

/// A row between Claude Code's input box and its own footer row: the user's status line
/// (`statusLine` in its settings). Nothing on the screen marks a status line as one (it is
/// whatever the user's command prints, drawn like any other text), so this only refuses
/// what a question or a dialog shows: an option row or a list's focus, a row ending in `?`,
/// a `[y/N]`-style answer, a dialog's hints, `<key> to <action>` hints (`Enter to
/// confirm`, `Esc to cancel`, `Press enter to …`). The residual risk: a dialog row with
/// none of these between the box and the footer would pass; Claude Code's own dialogs
/// replace the box (`claude-2.1.337-bash-100x30`).
fn is_status_line(row: &str) -> bool {
    let t = row.replace('\u{a0}', " ");
    let l = clean(&t).to_lowercase();
    let keyed = |seg: &str| {
        let seg = seg.strip_prefix("press ").unwrap_or(seg);
        seg.split_once(" to ").is_some_and(|(k, _)| {
            matches!(
                k,
                "enter" | "esc" | "tab" | "space" | "return" | "↑/↓" | "↑↓" | "←/→" | "y" | "n"
            ) || k.starts_with("ctrl")
                || k.starts_with("shift")
                || k.starts_with("alt")
                || k.starts_with('⌃')
                || k.chars().count() == 1
        })
    };
    // A key named in brackets (`[Enter] Confirm · [Esc] Cancel`, `(esc)`, `<tab>`).
    const KEYS: &[&str] = &[
        "enter", "esc", "escape", "tab", "space", "return", "y", "n", "yes", "no", "↵", "⏎",
    ];
    let bracketed_key = [('[', ']'), ('(', ')'), ('<', '>'), ('{', '}')]
        .iter()
        .any(|(o, c)| {
            l.split(*o).skip(1).any(|rest| {
                rest.split_once(*c).is_some_and(|(k, _)| {
                    let k = k.trim();
                    KEYS.contains(&k)
                        || ["ctrl", "shift", "alt", "⌃"]
                            .iter()
                            .any(|m| k.starts_with(m))
                })
            })
        });
    !l.is_empty()
        && parse_option(&t).is_none()
        && !t.trim_start().starts_with(any_marker)
        && !l.ends_with('?')
        && !l.ends_with(':')
        && !bracketed_key
        && !["confirm", "cancel"]
            .iter()
            .any(|w| l.split(|c: char| !c.is_alphanumeric()).any(|x| x == *w))
        && !["[y/n", "(y/n", "y/n]", "y/n)", "[yes/no", "(yes/no"]
            .iter()
            .any(|q| l.contains(q))
        && !is_footer(HookAgent::Claude, &l)
        && !is_footer(HookAgent::Codex, &l)
        && !l.split(" · ").any(keyed)
}

/// A whole row of `agent`'s composer footer: made only of its known parts. Anything else
/// below the input (a dialog's hints, a question, a list, a command's output, a custom
/// status line) means the screen is not just the composer.
fn is_composer_footer(agent: HookAgent, row: &str) -> bool {
    let segs = footer_segments(row);
    !segs.is_empty()
        && segs.iter().all(|s| match agent {
            HookAgent::Claude => is_claude_footer_segment(s),
            HookAgent::Codex => is_codex_footer_segment(s),
            HookAgent::Pi => false,
        })
}

/// Whether `agent`'s chat composer is what the screen (a [`ScreenModel`]'s rows) ends with,
/// so typed text and Enter reach the chat input and nothing else. Strict like [`extract`]:
/// any screen it does not understand is not a composer.
///
/// - **Claude Code** (2.x): the input between two equal rules of `─` (its box without
///   sides), or, as 1.x drew it, inside a round box `╭─╮ │ … │ ╰─╯`. The row right below the
///   top edge starts with the prompt mark `❯` (or `>`) and a space (2.1.3xx: a no-break
///   space), the rows down to the bottom edge continue it (blank or indented), and below
///   the bottom edge come at most [`COMPOSER_FOOTER_MAX`] footer rows: the lowest is Claude
///   Code's own (its hints and mode), the ones above it its own too or the user's status
///   line (any text but an option row or a list's focus). A dialog has its title under its
///   top edge, the bash mode shows `!` instead of the mark.
/// - **Codex** 0.174: the same frame of two equal rules, the mark `›` right below the top
///   one, then one to [`COMPOSER_FOOTER_MAX`] rows each its status row
///   (`<model> · <directory> …`) or its hints.
/// - **Codex** before it: the lowest row starting with the prompt mark `›`, with the
///   composer's blank padding row directly above it, continued by indented rows; below it
///   only blank rows and one to [`COMPOSER_FOOTER_MAX`] footer rows, after a blank row. An
///   approval or a selection list puts its focus (`› 1. …`) lowest, so it is never one.
///
/// A hints row must be made only of the agent's own footer parts (its shortcut and mode
/// hints, the context left: see `is_claude_footer_segment` and `is_codex_footer_segment`);
/// any other row below the input (a dialog's or picker's hints, a `[y/N]` question, a
/// custom status line that is lowest, a question or a dialog's hints among the status
/// rows) refuses. A completion menu open above the box (`menu_region_clear`), and for
/// Claude Code an input ending in an `@` word (its menu may come a frame late:
/// `claude_mention_pending`), is not the composer either: Enter would pick from the menu.
/// Inside a composer told by its frame, its own footer and a clear menu region alone, a
/// numbered line continues the input. Unknown is never the composer.
///
/// Neither accepts an option row anywhere in the input, or anything that is not on the
/// screen's last rows.
pub fn composer(agent: HookAgent, rows: &[String]) -> bool {
    composer_at(agent, rows, None)
}

/// [`composer`], knowing where the caret is: `caret` is [`ScreenModel::caret_past_blank`]
/// of the screen `rows` come from (see `claude_mention_pending`).
pub fn composer_at(agent: HookAgent, rows: &[String], caret: Option<usize>) -> bool {
    composer_input_on(agent, rows, Grid::caret(caret)).is_some()
}

/// What the recogniser knows of a screen beyond its rows, from its [`ScreenModel`]: the
/// caret ([`ScreenModel::caret_past_blank`]), the grid's real width and the cell each row's
/// content ends at ([`ScreenModel::row_ends`]). A phone's narrow screen is read with them
/// only (a wrapped status row, a footer cut at the edge); without them (`cols` 0) never.
#[derive(Debug, Clone, Copy, Default)]
struct Grid<'a> {
    caret: Option<usize>,
    /// The visible caret (row, column), unknown or hidden `None`.
    cursor: Option<(usize, usize)>,
    cols: usize,
    ends: &'a [usize],
}

impl Grid<'_> {
    fn caret(caret: Option<usize>) -> Self {
        Grid {
            caret,
            ..Default::default()
        }
    }
}

/// [`composer`] on the screen model itself: its caret, its width and its cells known
/// ([`Grid`]), so a phone's narrow screen is read too. What the Daemon reads.
pub fn composer_on(agent: HookAgent, m: &ScreenModel) -> bool {
    let (rows, ends) = (m.rows(), m.row_ends());
    composer_input_on(agent, &rows, m.grid(&ends)).is_some()
}

/// [`composer_text`] on the screen model itself (as [`composer_on`]).
pub fn composer_text_on(agent: HookAgent, m: &ScreenModel) -> Option<String> {
    let (rows, ends) = (m.rows(), m.row_ends());
    composer_text_grid(agent, &rows, &m.rows_plain(), m.grid(&ends))
}

/// [`composer_images`] on the screen model itself (as [`composer_on`]).
pub fn composer_images_on(agent: HookAgent, m: &ScreenModel) -> Option<usize> {
    let (rows, ends) = (m.rows(), m.row_ends());
    images_in(composer_input_on(agent, &rows, m.grid(&ends)))
}

/// Whether `agent`'s composer is recognised on `m` and holds nothing. Nothing typed (no
/// text that is not faint), and what it shows faint is told positively:
/// - nothing, or the agent's own placeholder as recorded ([`is_composer_placeholder`]);
/// - or, Claude Code only, one row of faint text with the visible caret on the input's
///   first cell: its prompt suggestion, drawn after the caret (`say only the word four`
///   after a turn, live at 60×40); a paste replaces it. A chip or a draft has the caret
///   after it.
///
/// Anything else, faint or not (a faint `[Image #1]` with the caret after it), is something
/// in it. A reply is typed only into an empty composer. The residual risk: a faint chip
/// with the caret moved before it (no agent draws chips faint as recorded).
pub fn composer_empty_on(agent: HookAgent, m: &ScreenModel) -> bool {
    let (rows, ends) = (m.rows(), m.row_ends());
    let g = m.grid(&ends);
    let typed = composer_text_grid(agent, &rows, &m.rows_plain(), g);
    let shown = composer_text_grid(agent, &rows, &rows, g);
    let (Some(""), Some(shown)) = (typed.as_deref(), shown.as_deref()) else {
        return false;
    };
    if shown.is_empty() || is_composer_placeholder(agent, shown) {
        return true;
    }
    agent == HookAgent::Claude
        && !shown.contains('\n')
        && composer_head(agent, &rows, g).is_some_and(|(row, col)| m.caret() == Some((row, col)))
}

/// The cell a recognised composer's input starts at: its head row, and the column after
/// the prompt mark and the one space after it.
fn composer_head(agent: HookAgent, rows: &[String], g: Grid) -> Option<(usize, usize)> {
    let r: Vec<&str> = rows.iter().map(|s| s.trim_end()).collect();
    let last = r.iter().rposition(|s| !s.is_empty())?;
    let span = match agent {
        HookAgent::Claude => claude_span(&r[..=last], g)?,
        HookAgent::Codex => codex_span(&r[..=last], g)?,
        HookAgent::Pi => return None,
    };
    let mark = r[span.head]
        .chars()
        .position(|c| is_composer_mark(agent, c))?;
    Some((span.head, mark + 2))
}

/// The placeholder `agent` draws, faint, in its empty composer, as recorded: Claude Code
/// one example `Try "…"` (`Try "how does <filepath> work?"`, cut with `…` on a narrow
/// screen) or, while messages are queued in it, `Press up to edit queued messages`; Codex
/// 0.174 `Ask Codex to do anything`.
fn is_composer_placeholder(agent: HookAgent, shown: &str) -> bool {
    match agent {
        HookAgent::Claude => {
            shown == "Press up to edit queued messages"
                || (!shown.contains('\n')
                    && shown.starts_with("Try \"")
                    && (shown.ends_with('"') || shown.ends_with('…'))
                    && shown.len() > "Try \"\"".len())
        }
        HookAgent::Codex => CODEX_PLACEHOLDERS.contains(&shown),
        HookAgent::Pi => false,
    }
}

/// Codex's placeholders in an empty composer (`is_composer_placeholder`).
const CODEX_PLACEHOLDERS: &[&str] = &["Ask Codex to do anything"];

/// The input rows of `agent`'s chat composer when [`composer`] recognises it (the prompt
/// mark's row first, without a box's sides), else `None`.
pub fn composer_input(agent: HookAgent, rows: &[String]) -> Option<Vec<String>> {
    composer_input_on(agent, rows, Grid::default())
}

fn composer_input_on(agent: HookAgent, rows: &[String], g: Grid) -> Option<Vec<String>> {
    if agent == HookAgent::Pi {
        return None;
    }
    let r: Vec<&str> = rows.iter().map(|s| s.trim_end()).collect();
    let last = r.iter().rposition(|s| !s.is_empty())?;
    match agent {
        HookAgent::Claude => claude_composer(&r[..=last], g),
        HookAgent::Codex => codex_composer(&r[..=last], g),
        HookAgent::Pi => None,
    }
}

/// What is typed in `agent`'s chat composer: recognised on `rows` ([`composer`]), read from
/// the same rows of `plain` ([`ScreenModel::rows_plain`], faint placeholder text blank),
/// without the prompt mark, a box's sides or the continuation rows' indent; rows joined with
/// `\n`, trailing whitespace removed. An empty composer is `Some("")`. `None` when the
/// composer is not recognised, or `plain` does not show the prompt mark where `rows` does
/// (the input cannot be told).
pub fn composer_text(agent: HookAgent, rows: &[String], plain: &[String]) -> Option<String> {
    composer_text_at(agent, rows, plain, None)
}

/// [`composer_text`], knowing where the caret is (as [`composer_at`]).
pub fn composer_text_at(
    agent: HookAgent,
    rows: &[String],
    plain: &[String],
    caret: Option<usize>,
) -> Option<String> {
    composer_text_grid(agent, rows, plain, Grid::caret(caret))
}

fn composer_text_grid(
    agent: HookAgent,
    rows: &[String],
    plain: &[String],
    g: Grid,
) -> Option<String> {
    if agent == HookAgent::Pi || rows.len() != plain.len() {
        return None;
    }
    let r: Vec<&str> = rows.iter().map(|s| s.trim_end()).collect();
    let last = r.iter().rposition(|s| !s.is_empty())?;
    let span = match agent {
        HookAgent::Claude => claude_span(&r[..=last], g)?,
        HookAgent::Codex => codex_span(&r[..=last], g)?,
        HookAgent::Pi => return None,
    };
    let p: Vec<&str> = plain.iter().map(|s| s.trim_end()).collect();
    let input = span_rows(&p, span)?;
    let head = input[0].trim_start_matches(' ');
    let mut head = head.chars();
    if !head.next().is_some_and(|c| is_composer_mark(agent, c)) {
        return None;
    }
    let head = head.as_str();
    let mut lines = vec![head.strip_prefix(is_mark_space).unwrap_or(head).to_string()];
    for row in &input[1..] {
        let row = row.strip_prefix("  ").unwrap_or(row.trim_start());
        lines.push(row.to_string());
    }
    Some(lines.join("\n").trim_end().to_string())
}

/// The attachment chip both agents put in their composer for an attached image:
/// `[Image #n]`.
pub const IMAGE_CHIP: &str = "[Image #";

/// How many images are attached in `agent`'s chat composer: the [`IMAGE_CHIP`]s in its
/// input rows. `None` when the screen does not end with the composer, such as while Claude
/// Code still reads a pasted image (its footer then says `Pasting…`, no footer hint).
pub fn composer_images(agent: HookAgent, rows: &[String]) -> Option<usize> {
    images_in(composer_input(agent, rows))
}

fn images_in(input: Option<Vec<String>>) -> Option<usize> {
    input.map(|input| {
        input
            .iter()
            .map(|row| row.matches(IMAGE_CHIP).count())
            .sum()
    })
}

/// Where a recognised composer's input is: the prompt mark's row, the rows after it up to
/// `end` (exclusive), and whether a round box frames it.
#[derive(Debug, Clone, Copy)]
struct Span {
    head: usize,
    end: usize,
    boxed: bool,
}

/// The input rows at `span` of `r` (the prompt mark's row first, without a box's sides);
/// `None` when a row does not have the shape it had when the span was recognised.
fn span_rows(r: &[&str], span: Span) -> Option<Vec<String>> {
    if !span.boxed {
        return Some(
            r[span.head..span.end]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        );
    }
    let inner = |row: &str| -> Option<String> {
        let t = row.trim();
        let t = t.strip_prefix('│')?.strip_suffix('│')?;
        Some(t.trim_end().to_string())
    };
    let mut input = vec![inner(r[span.head])?.trim_start_matches(' ').to_string()];
    for row in &r[span.head + 1..span.end] {
        let s = inner(row)?;
        input.push(s.strip_prefix(' ').unwrap_or(&s).to_string());
    }
    Some(input)
}

fn claude_composer(r: &[&str], g: Grid) -> Option<Vec<String>> {
    span_rows(r, claude_span(r, g)?)
}

fn claude_span(r: &[&str], g: Grid) -> Option<Span> {
    let caret = g.caret;
    let agent = HookAgent::Claude;
    // Its subagent panel below the footer is read past; the footer must then be its own.
    let panel = claude_agent_panel(r, g);
    let r = &r[..r.len() - panel];
    // The bottom edge, past the footer: Claude Code's own row lowest (its hints and mode),
    // and above it only more of them or the user's status line (2.1.337 draws it between
    // the input box and its own row).
    let mut footer = 0;
    let mut own_rows = 0;
    let mut bottom = r.len();
    loop {
        if bottom == 0 {
            return None;
        }
        bottom -= 1;
        let row = r[bottom];
        if is_rule(row) || is_box_edge(row, false) {
            break;
        }
        if !row.is_empty() {
            footer += 1;
            let end = g.ends.get(bottom).copied().unwrap_or(usize::MAX);
            let own = is_composer_footer(agent, row) || is_claude_footer_cut(row, end, g.cols);
            own_rows += usize::from(own);
            if footer > COMPOSER_FOOTER_MAX || !(own || (footer > 1 && is_status_line(row))) {
                return None;
            }
        }
    }
    let boxed = is_box_edge(r[bottom], false);
    // The top edge, up through the input's rows.
    let mut top = bottom;
    loop {
        if top == 0 {
            return None;
        }
        top -= 1;
        let row = r[top];
        let edge = if boxed {
            is_box_edge(row, true)
        } else {
            is_rule(row)
        };
        if edge {
            break;
        }
    }
    if top + 1 >= bottom {
        return None;
    }
    if !boxed && r[top].trim() != r[bottom].trim() {
        return None;
    }
    if boxed && r[top].trim().chars().count() != r[bottom].trim().chars().count() {
        return None;
    }
    let span = Span {
        head: top + 1,
        end: bottom,
        boxed,
    };
    let input = span_rows(r, span)?;
    if !is_composer_head(agent, &input[0]) {
        return None;
    }
    if !menu_region_clear(agent, r, top, own_rows > 0) {
        return None;
    }
    let verified = !boxed && own_rows > 0;
    if !input[1..]
        .iter()
        .all(|s| is_composer_continuation(s, verified))
    {
        return None;
    }
    if claude_mention_pending(&input, span.head, caret) {
        return None;
    }
    // With the subagent panel below, the composer has the keyboard only while the caret
    // shows on its input row: with focus on the panel Claude Code hides it
    // (`claude-2.1.341-midturn-subagent-focus-*`). Unknown is never the composer.
    if panel > 0 && g.cursor.is_none_or(|(row, _)| row != span.head) {
        return None;
    }
    Some(span)
}

/// How many rows Claude Code's subagent panel takes at the screen's end (0: none), in the
/// shape 2.1.341 draws it while a subagent runs (`claude-2.1.341-midturn-subagent-*`): its
/// own footer row, one blank row, `  ● main`, then one or more rows `  ◯ <agent>  <task>
/// <time> · ↓ <n> tokens` ([`is_claude_agent_row`]). Anything else below the footer is not
/// read past.
fn claude_agent_panel(r: &[&str], g: Grid) -> usize {
    let agents = r
        .iter()
        .rev()
        .take_while(|row| is_claude_agent_row(row))
        .count();
    let main = r.len().saturating_sub(agents + 1);
    if agents == 0 || main < 2 || r[main] != "  ● main" || !r[main - 1].is_empty() {
        return 0;
    }
    let footer = r[main - 2];
    let end = g.ends.get(main - 2).copied().unwrap_or(usize::MAX);
    if is_composer_footer(HookAgent::Claude, footer) || is_claude_footer_cut(footer, end, g.cols) {
        agents + 1
    } else {
        0
    }
}

/// One subagent's row in Claude Code's panel ([`claude_agent_panel`]): `  ◯ general-purpose
/// Run busy.sh and report   11s · ↓ 24.4k tokens` (the task cut with `…` when narrow): the
/// agent's name, two spaces, its task, its run time (`11s`, `2m 5s`, `1h 3m`), and its
/// tokens.
fn is_claude_agent_row(row: &str) -> bool {
    let Some(body) = row.strip_prefix("  ◯ ") else {
        return false;
    };
    let Some((left, n)) = body
        .strip_suffix(" tokens")
        .and_then(|b| b.rsplit_once(" · ↓ "))
    else {
        return false;
    };
    let num = n.strip_suffix(['k', 'm']).unwrap_or(n);
    let num_ok = !num.is_empty()
        && num.len() <= 8
        && num.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        && num.bytes().next().is_some_and(|b| b.is_ascii_digit());
    let unit = |w: &str, units: &[char]| {
        w.strip_suffix(units)
            .is_some_and(|d| !d.is_empty() && d.len() <= 3 && d.bytes().all(|b| b.is_ascii_digit()))
    };
    let left = left.trim_end();
    let Some((mut left, time)) = left.rsplit_once(' ') else {
        return false;
    };
    if !unit(time, &['s', 'm']) {
        return false;
    }
    if let Some((l, w)) = left.trim_end().rsplit_once(' ') {
        if unit(w, &['m', 'h']) {
            left = l;
        }
    }
    let Some((name, task)) = left.split_once("  ") else {
        return false;
    };
    num_ok
        && !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'))
        && !task.trim().is_empty()
}

fn codex_composer(r: &[&str], g: Grid) -> Option<Vec<String>> {
    span_rows(r, codex_span(r, g)?)
}

fn codex_span(r: &[&str], g: Grid) -> Option<Span> {
    let agent = HookAgent::Codex;
    let head = r.iter().rposition(|row| {
        let t = row.trim_start();
        t.chars().next().is_some_and(|c| is_composer_mark(agent, c))
    })?;
    if !is_composer_head(agent, r[head]) {
        return None;
    }
    if head > 0 && is_rule(r[head - 1]) {
        return codex_framed_span(r, head, g);
    }
    // The composer's top padding.
    if head == 0 || !r[head - 1].is_empty() {
        return None;
    }
    // Its continuation rows, then a blank row and the footer.
    let mut i = head + 1;
    while i < r.len() && !r[i].is_empty() {
        if !is_composer_continuation(r[i], false) {
            return None;
        }
        i += 1;
    }
    // Codex's frame is weaker evidence than Claude Code's rules: its footer must be there.
    let footer: Vec<&&str> = r[i..].iter().filter(|row| !row.is_empty()).collect();
    let span = Span {
        head,
        end: i,
        boxed: false,
    };
    (!footer.is_empty()
        && footer.len() <= COMPOSER_FOOTER_MAX
        && footer.iter().all(|row| is_composer_footer(agent, row)))
    .then_some(span)
}

/// Codex 0.174's composer: the input between two equal rules of `─` (like Claude Code's),
/// the prompt mark's row right below the top one, a clear menu region above the box
/// ([`menu_region_clear`]), then its status row right below the box
/// ([`is_codex_status_row`]) and at most [`COMPOSER_FOOTER_MAX`] rows in all, the others
/// made of its known hints (it hides them while a draft is typed or a menu is open, so the
/// status row may stand alone).
fn codex_framed_span(r: &[&str], head: usize, g: Grid) -> Option<Span> {
    let top = head - 1;
    if !menu_region_clear(HookAgent::Codex, r, top, false) {
        return None;
    }
    let mut bottom = head + 1;
    while bottom < r.len() && !is_rule(r[bottom]) {
        bottom += 1;
    }
    if bottom == r.len() || r[bottom].trim() != r[top].trim() {
        return None;
    }
    let status = codex_status_rows(r, bottom + 1, g)?;
    let footer: Vec<usize> = (bottom + 1 + status..r.len())
        .filter(|i| !r[*i].is_empty())
        .collect();
    let last = footer.last().copied();
    let verified = footer.len() < COMPOSER_FOOTER_MAX
        && footer.iter().all(|i| {
            is_composer_footer(HookAgent::Codex, r[*i])
                || (Some(*i) == last && codex_warning_cut_at(r[*i], g.ends.get(*i), g.cols))
        });
    if !verified
        || !r[head + 1..bottom]
            .iter()
            .all(|row| is_composer_continuation(row, true))
    {
        return None;
    }
    Some(Span {
        head,
        end: bottom,
        boxed: false,
    })
}

/// The text of a text-only prompt: the bottom [`TAIL_ROWS`] non-blank rows, box-drawing
/// characters removed, whitespace collapsed, capped to [`PROMPT_TEXT_MAX_CHARS`] keeping
/// the bottom.
pub fn screen_tail(rows: &[String]) -> String {
    let mut lines: Vec<String> = rows
        .iter()
        .rev()
        .map(|r| clean(&r.replace(is_box, " ")))
        .filter(|l| !l.is_empty())
        .take(TAIL_ROWS)
        .collect();
    lines.reverse();
    let mut kept: Vec<String> = Vec::new();
    let mut left = PROMPT_TEXT_MAX_CHARS;
    for l in lines.iter().rev() {
        let n = l.chars().count() + usize::from(!kept.is_empty());
        if n <= left {
            kept.push(l.clone());
            left -= n;
        } else {
            if kept.is_empty() {
                // One line longer than the cap: its end.
                let tail: String = l.chars().skip(l.chars().count() - (left - 1)).collect();
                kept.push(format!("…{tail}"));
            }
            break;
        }
    }
    kept.reverse();
    kept.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(s: &str) -> Vec<String> {
        s.lines().map(str::to_string).collect()
    }

    const CLAUDE: &str = "\
────────────────────────────────────────
 Bash command

   ls -la /tmp
   List files in /tmp

 Do you want to proceed?
 ❯ 1. Yes
   2. Yes, and don't ask again for ls commands in /home/u/proj
   3. No, and tell Claude what to do differently (esc)

 Esc to cancel";

    const CODEX: &str = "\
  Would you like to run the following command?

  $ ls -la /tmp

› 1. Yes, proceed (y)
  2. Yes, and don't ask again for this command in this session (a)
  3. No, and tell Codex what to do differently (esc)

  Press enter to confirm or esc to cancel";

    fn labels(f: &Found) -> Vec<&str> {
        f.options.iter().map(|o| o.label.as_str()).collect()
    }

    #[test]
    fn pi_never_interprets_permission_prompts_composers_or_images() {
        for text in [
            CLAUDE,
            CODEX,
            "────────────────────────\n❯ [Image #1]\n────────────────────────\n  ? for shortcuts",
            "\n› [Image #1]\n\n  ? for shortcuts",
        ] {
            let r = rows(text);
            assert_eq!(extract(HookAgent::Pi, &r), None);
            assert!(!composer(HookAgent::Pi, &r));
            assert_eq!(composer_input(HookAgent::Pi, &r), None);
            assert_eq!(composer_images(HookAgent::Pi, &r), None);
        }
    }

    #[test]
    fn claude_dialog_is_read() {
        let f = extract(HookAgent::Claude, &rows(CLAUDE)).expect("a prompt");
        assert_eq!(
            labels(&f),
            [
                "Yes",
                "Yes, and don't ask again for ls commands in /home/u/proj",
                "No, and tell Claude what to do differently"
            ]
        );
        assert_eq!(
            f.text,
            "Bash command\nls -la /tmp\nList files in /tmp\nDo you want to proceed?"
        );
        let keys: Vec<&[u8]> = f.options.iter().map(|o| o.keys.as_slice()).collect();
        assert_eq!(keys, [b"1", b"2", b"3"]);
        // Codex's markers and evidence are not Claude's.
        assert_eq!(extract(HookAgent::Codex, &rows(CLAUDE)), None);
    }

    #[test]
    fn codex_dialog_is_read() {
        let f = extract(HookAgent::Codex, &rows(CODEX)).expect("a prompt");
        assert_eq!(
            labels(&f),
            [
                "Yes, proceed",
                "Yes, and don't ask again for this command in this session",
                "No, and tell Codex what to do differently"
            ]
        );
        assert!(f
            .text
            .starts_with("Would you like to run the following command?"));
        assert!(f.text.contains("$ ls -la /tmp"));
        assert_eq!(extract(HookAgent::Claude, &rows(CODEX)), None);
        // Without its key-hint footer it is not Codex's dialog.
        let cut = CODEX.rsplit_once("\n\n").unwrap().0;
        assert_eq!(extract(HookAgent::Codex, &rows(cut)), None);
    }

    #[test]
    fn framed_dialog_and_wrapped_labels() {
        let s = "\
╭──────────────────────────────────────╮
│ Edit file                            │
│ src/main.rs                          │
│                                      │
│ Do you want to make this edit to     │
│ main.rs?                             │
│ ❯ 1. Yes                             │
│   2. Yes, and don't ask again this   │
│      session (shift+tab)             │
│   3. No, and tell Claude what to do  │
│      differently (esc)               │
╰──────────────────────────────────────╯";
        let f = extract(HookAgent::Claude, &rows(s)).expect("a prompt");
        assert_eq!(
            labels(&f),
            [
                "Yes",
                "Yes, and don't ask again this session",
                "No, and tell Claude what to do differently"
            ]
        );
        assert_eq!(
            f.text,
            "Edit file\nsrc/main.rs\nDo you want to make this edit to\nmain.rs?"
        );
    }

    #[test]
    fn labels_drop_key_hints() {
        for (raw, want) in [
            ("No (esc)", "No"),
            ("Yes, proceed (y)", "Yes, proceed"),
            ("Always (a)", "Always"),
            ("No (n)", "No"),
            ("Auto-accept (shift+tab)", "Auto-accept"),
            ("Next (tab)", "Next"),
            ("Explain (ctrl+e)", "Explain"),
            ("Run it (ESC)", "Run it"),
            ("Use (npm run build)", "Use (npm run build)"),
            ("Open (README.md)", "Open (README.md)"),
            ("Pick (1)", "Pick"),
            ("()", "()"),
            ("Yes", "Yes"),
        ] {
            assert_eq!(strip_key_hint(raw), want, "{raw}");
        }
    }

    /// Screens that must never give buttons, written without the extractor's templates: a
    /// shell, prose, lists printed by commands, forms and multi-selects.
    #[test]
    fn unknown_screens_are_not_prompts() {
        let numbered_prose = "\
⏺ Here is the plan:

  1. Read the config
  2. Fix the parser
  3. Run the tests

> ";
        let marked_prose = "\
 I can do one of these. Do you want me to continue?
 > 1. Refactor the module
   2. Leave it as it is
";
        let command_list = "\
$ cat steps.txt
Do you want to proceed?
❯ 1. build
  2. test
  3. deploy
$ ";
        let two_markers = CLAUDE.replace("   2. Yes,", " ❯ 2. Yes,");
        let gap = CLAUDE.replace("3. No,", "4. No,");
        let from_zero = CLAUDE
            .replace("1. Yes\n", "0. Yes\n")
            .replace("2. Yes,", "1. Yes,")
            .replace("3. No,", "2. No,");
        let one_option = " Do you want to proceed?\n ❯ 1. Yes\n\n Esc to cancel";
        let multi = "\
 Which checks should run?
 ❯ 1. [ ] Lint
   2. [x] Tests
   3. [ ] Build

 Enter to select · ↑/↓ to navigate · Esc to cancel";
        let radio = "\
 Do you want to enable these?
 ❯ 1. ◉ Lint
   2. ◯ Tests

 Esc to cancel";
        let elicitation = "\
╭──────────────────────────────────────────╮
│ MCP server \"tracker\" requests input      │
│                                          │
│ Project name: █                          │
│ Visibility:   ❯ public  private          │
│                                          │
│ Enter to submit · Esc to decline         │
╰──────────────────────────────────────────╯";
        let old_dialog = format!(
            "{CLAUDE}\n⏺ Bash(ls -la /tmp)\n  ⎿ total 0\n  ⎿ drwx  2 u u .\n  ⎿ drwx 20 u u ..\n> "
        );
        let shell = "$ ls\n1. notes.txt\n2. todo.txt\n$ ";
        let no_question = CLAUDE.replace("Do you want to proceed?", "Choose wisely.");
        for (name, s) in [
            ("numbered prose", numbered_prose.to_string()),
            ("marked prose", marked_prose.to_string()),
            ("command list", command_list.to_string()),
            ("two markers", two_markers),
            ("gap", gap),
            ("from zero", from_zero),
            ("one option", one_option.to_string()),
            ("multi-select", multi.to_string()),
            ("radio", radio.to_string()),
            ("elicitation", elicitation.to_string()),
            ("old dialog", old_dialog),
            ("shell", shell.to_string()),
            ("no question", no_question),
            ("idle", "> \n? for shortcuts".to_string()),
            ("empty", String::new()),
        ] {
            for agent in [HookAgent::Claude, HookAgent::Codex] {
                assert_eq!(extract(agent, &rows(&s)), None, "{name} ({agent:?})");
            }
        }
        // A Codex-looking list printed by a command, without Codex's footer.
        let printed = "\
Would you like to run the following command?
› 1. Yes
  2. No
$ ";
        assert_eq!(extract(HookAgent::Codex, &rows(printed)), None);
        // Key hints below the dialog still count; anything else after it does not.
        let footer3 = format!("{CLAUDE}\n Tab to amend\n ctrl+e to explain");
        assert!(extract(HookAgent::Claude, &rows(&footer3)).is_some());
        let joined = CLAUDE.replace(" Esc to cancel", " Esc to cancel · Tab to amend");
        assert!(extract(HookAgent::Claude, &rows(&joined)).is_some());
        // Another agent's hint line is not this one's.
        let crossed = CLAUDE.replace(" Esc to cancel", " Press enter to confirm or esc to cancel");
        assert_eq!(extract(HookAgent::Claude, &rows(&crossed)), None);
        let codex_ok = CODEX.replace("\n\n  Press", "\n  ↑/↓ to navigate\n\n  Press");
        assert!(extract(HookAgent::Codex, &rows(&codex_ok)).is_some());
        for (agent, dialog) in [(HookAgent::Claude, CLAUDE), (HookAgent::Codex, CODEX)] {
            for tail in [
                "\n$ ",
                "\n> ",
                "\nbuild finished",
                "\n⏺ Bash(ls)\n  ⎿ total 0",
                "\n\nsome output\nmore output",
            ] {
                let s = format!("{dialog}{tail}");
                assert_eq!(extract(agent, &rows(&s)), None, "{agent:?} + {tail:?}");
            }
            // Every hint fragment inside other output: a command's or a later input prompt.
            for hint in CLAUDE_HINTS.iter().chain(CODEX_HINTS) {
                for row in [
                    format!("Build finished; {hint} >"),
                    format!("> {hint}"),
                    format!("{hint} later"),
                    format!("Esc to cancel · {hint} or not"),
                ] {
                    let s = format!("{dialog}\n{row}");
                    assert_eq!(extract(agent, &rows(&s)), None, "{agent:?} + {row:?}");
                }
            }
            let s = format!("{dialog}\nBuild finished; enter a number to select a target >");
            assert_eq!(extract(agent, &rows(&s)), None);
            // A row between the options and the hints too.
            let (head, hint) = dialog.rsplit_once("\n\n").unwrap();
            let s = format!("{head}\nstray output\n\n{hint}");
            assert_eq!(extract(agent, &rows(&s)), None, "{agent:?} stray row");
        }
    }

    #[test]
    fn caps_and_no_control_chars() {
        let long = "x\u{1D11E}".repeat(400);
        let mut s = String::new();
        for i in 0..12 {
            s.push_str(&format!(" line {i} {long}\u{7}\u{9b}\n"));
        }
        s.push_str(&format!(" Do you want to proceed? {}?\n", "x".repeat(150)));
        for i in 1..=9 {
            let m = if i == 1 { "❯" } else { " " };
            s.push_str(&format!(" {m} {i}. option {i} {long}\u{1}\n"));
        }
        s.push_str("\n Esc to cancel");
        let f = extract(HookAgent::Claude, &rows(&s)).expect("a prompt");
        assert_eq!(f.options.len(), 9);
        assert!(f.text.chars().count() <= PROMPT_TEXT_MAX_CHARS);
        let question = f.text.lines().last().unwrap();
        assert!(
            question.starts_with("Do you want to proceed? x"),
            "the question is kept"
        );
        assert!(f.text.starts_with("line "), "the first lines are kept");
        for o in &f.options {
            assert!(o.label.chars().count() <= PROMPT_OPTION_MAX_CHARS);
            assert!(o.label.ends_with('…'));
        }
        let all = format!(
            "{}{}",
            f.text,
            f.options
                .iter()
                .map(|o| o.label.as_str())
                .collect::<String>()
        );
        assert!(!all.chars().any(|c| c.is_control() && c != '\n'), "{all:?}");
        // Ten options are more than one key can pick.
        let ten = s.replace("\n Esc to cancel", "   10. ten\n\n Esc to cancel");
        assert_eq!(extract(HookAgent::Claude, &rows(&ten)), None);
    }

    /// Two prompts that look alike once capped are still told apart.
    #[test]
    fn fingerprint_is_uncapped() {
        let base = "a".repeat(PROMPT_OPTION_MAX_CHARS + 20);
        let one = CLAUDE.replace("2. Yes, and", &format!("2. {base}1 Yes, and"));
        let two = CLAUDE.replace("2. Yes, and", &format!("2. {base}2 Yes, and"));
        let (a, b) = (
            extract(HookAgent::Claude, &rows(&one)).unwrap(),
            extract(HookAgent::Claude, &rows(&two)).unwrap(),
        );
        assert_eq!(a.options, b.options);
        assert_eq!(a.text, b.text);
        assert_ne!(a.fingerprint, b.fingerprint);
        // Same screen, same fingerprint; another question, another one.
        let again = extract(HookAgent::Claude, &rows(&one)).unwrap();
        assert_eq!(a.fingerprint, again.fingerprint);
        let other = extract(HookAgent::Claude, &rows(&CLAUDE.replace("/tmp", "/var"))).unwrap();
        assert_ne!(
            other.fingerprint,
            extract(HookAgent::Claude, &rows(CLAUDE))
                .unwrap()
                .fingerprint
        );
    }

    #[test]
    fn screen_tail_strips_boxes_and_caps() {
        let s = "\
╭────────────╮
│ MCP server │
│  wants  a  │
│ value: █   │
╰────────────╯";
        assert_eq!(screen_tail(&rows(s)), "MCP server\nwants a\nvalue: █");
        let many: Vec<String> = (0..30).map(|i| format!("row {i}")).collect();
        let t = screen_tail(&many);
        assert_eq!(t.lines().count(), TAIL_ROWS);
        assert!(t.ends_with("row 29") && t.starts_with("row 18"));
        let wide: Vec<String> = (0..12)
            .map(|i| format!("{i} {}", "\u{1D11E}".repeat(90)))
            .collect();
        let t = screen_tail(&wide);
        assert!(t.chars().count() <= PROMPT_TEXT_MAX_CHARS);
        assert!(t.ends_with(&"\u{1D11E}".repeat(90)));
        let one = vec!["y".repeat(2000)];
        let t = screen_tail(&one);
        assert_eq!(t.chars().count(), PROMPT_TEXT_MAX_CHARS);
        assert!(t.starts_with('…'));
        assert_eq!(screen_tail(&rows("\u{7}\n \t \n")), "");
    }

    fn rule(n: usize) -> String {
        "─".repeat(n)
    }

    #[test]
    fn claude_composer_is_recognised() {
        let r = rule(60);
        let ok = [
            format!("⏺ Done.\n\n{r}\n❯ \n{r}\n  ? for shortcuts"),
            format!("⏺ Done.\n\n{r}\n❯\n{r}"),
            format!("✻ Thinking… (esc to interrupt)\n\n{r}\n❯ \n{r}\n  ⏵⏵ accept edits on (shift+tab to cycle)\n  12% until auto-compact\n\n"),
            format!("{r}\n❯ \n{r}\n  ⏸ plan mode on · Context low (8% remaining) · Run /compact to compact & continue"),
            format!("{r}\n❯ x\n{r}\n  Esc again to clear                     30% context used"),
            format!("{r}\n❯ a draft that wraps\n  onto a second row\n\n  and a third\n{r}\n  ? for shortcuts"),
            format!("{r}\n> \n{r}"),
            // Claude Code 1.x: a round box with sides.
            format!("╭{r}╮\n│ > a draft{}│\n│   more   {}│\n╰{r}╯\n  ? for shortcuts", " ".repeat(51), " ".repeat(51)),
        ];
        for s in &ok {
            assert!(composer(HookAgent::Claude, &rows(&format!("\n{s}"))), "{s}");
            assert!(!composer(HookAgent::Codex, &rows(&format!("\n{s}"))), "{s}");
        }
        let no = [
            // The permission dialog, the model picker: a top rule only, options, key hints.
            CLAUDE.to_string(),
            format!("{r}\n Select model\n Switch models.\n\n ❯ 1. Default\n   2. Opus\n\n Enter to confirm · Esc to exit"),
            // An option list framed like the input.
            format!("{r}\n❯ 1. Yes\n  2. No\n{r}"),
            format!("{r}\n❯ Yes\n  2. No\n{r}"),
            // A dialog's title under the top edge, the bash mode, another mark.
            format!("{r}\n Do you want to proceed?\n❯ Yes\n{r}"),
            format!("{r}\n! ls\n{r}\n  ! for shell mode"),
            format!("{r}\n› \n{r}"),
            format!("{r}\n❯x\n{r}"),
            format!("{r}\n   ❯ \n{r}"),
            // Unequal or short rules, a missing edge.
            format!("{r}\n❯ \n{}", rule(59)),
            format!("{}\n❯ \n{}", rule(10), rule(10)),
            format!("❯ \n{r}"),
            format!("{r}\n❯ "),
            format!("{r}\n{r}"),
            // Too much below it, a dialog's hint below it, an option row below it.
            format!("{r}\n❯ \n{r}\n a\n b\n c\n d\n e"),
            format!("{r}\n❯ \n{r}\n Esc to cancel"),
            format!("{r}\n❯ \n{r}\n ❯ 1. build"),
            // A continuation that is not indented: other output inside the edges.
            format!("{r}\n❯ fix it\n⏺ Done.\n{r}"),
            // A boxed dialog (Claude Code 1.x Edit, the welcome banner).
            format!("╭{r}╮\n│ Edit file{}│\n╰{r}╯", " ".repeat(51)),
            format!("╭{r}╮\n│ > x{}│\n╰{}╯", " ".repeat(57), rule(61)),
            String::new(),
            "> ".to_string(),
            "$ ".to_string(),
            // Unknown rows below the input: a question, a list, a command's prompt, a
            // custom status line, another agent's or a dialog's hints, a hint inside text.
            format!("{r}\n❯ \n{r}\nContinue? [y/N] "),
            format!("{r}\n❯ \n{r}\n  ? for shortcuts\nContinue? [y/N] "),
            format!("{r}\n❯ \n{r}\n› auto\n  gpt-5"),
            format!("{r}\n❯ \n{r}\n  ❯ Opus\n    Sonnet"),
            format!("{r}\n❯ \n{r}\n> "),
            format!("{r}\n❯ \n{r}\n  main • 3 files changed"),
            format!("{r}\n❯ \n{r}\n  ? for shortcuts    tab to queue message"),
            format!("{r}\n❯ \n{r}\n  Enter to confirm · Esc to exit"),
            format!("{r}\n❯ \n{r}\n  Press ? for shortcuts now"),
            format!("{r}\n❯ \n{r}\n  ⏵⏵ accept edits on (shift+tab to cycle) and more"),
            format!("{r}\n❯ \n{r}\n  101% until auto-compact"),
            format!("{r}\n❯ \n{r}\n  x% context used"),
        ];
        for s in &no {
            assert!(
                !composer(HookAgent::Claude, &rows(&format!("\n{s}"))),
                "{s}"
            );
        }
    }

    #[test]
    fn codex_composer_is_recognised() {
        let ok = [
            "› fix the bug\n\n• Fixed it.\n\n› Ask Codex to do anything\n\n  ? for shortcuts    100% context left",
            "\n› \n\n  ? for shortcuts",
            "• Working (3s • esc to interrupt)\n\n› a draft\n  second line\n\n  tab to queue message",
            "\n›\n\n  esc again to edit previous message\n  ctrl + c again to quit\n\n",
            "\n› x\n\n  ⏎ send   ⌃J newline   ⌃T transcript   ⌃C quit",
            "\n› \n\n  ? for shortcuts · 42% context left",
        ];
        for s in ok {
            assert!(composer(HookAgent::Codex, &rows(&format!("\n{s}"))), "{s}");
            assert!(
                !composer(HookAgent::Claude, &rows(&format!("\n{s}"))),
                "{s}"
            );
        }
        let no = [
            CODEX,
            // A selection list: its focus is the lowest mark.
            "\n› Ask Codex\n\n  Select Model\n\n› 1. auto\n  2. gpt-5\n\n  Press enter to confirm or esc to go back",
            "\n› 1. auto\n  2. gpt-5",
            // No padding row above it, or something else right below it.
            "• Working\n› ",
            "› ",
            "\n› fix it\n• Fixed it.",
            // Too much below it, a dialog's hint below it, a footer without the gap.
            "\n› \n\n a\n b\n c\n d\n e",
            "\n› \n\n  Press enter to confirm or esc to cancel",
            "\n› x\n  ? for shortcuts\nmore",
            "\n› \n\n  2. No",
            "\n›x",
            "\n   › ",
            "",
            // No footer: the frame alone is not enough.
            "\n› ",
            "\n›\n\n\n",
            // An unnumbered picker with the `›` focus, its own footer or none.
            "\n  Select Model\n  Pick a quick auto mode or browse all models.\n\n› auto\n  gpt-5\n\n  Press enter to confirm or esc to go back",
            "  Select Model\n\n› auto\n  gpt-5\n  gpt-5-codex",
            "\n› auto\n  gpt-5\n\n  Press enter to select or esc to cancel",
            // A question, a command's prompt, unknown text or a status line below it.
            "\n› \n\n  Continue? [y/N]",
            "\n› \n\n  ? for shortcuts\n> ",
            "\n› \n\n  main • 3 files changed",
            "\n› \n\n  ? for shortcuts    Esc to cancel",
            "\n› \n\n  ? for shortcuts later",
            "\n› \n\n  maybe tab to queue message",
            "\n› \n\n  ? for shortcuts\n  ? for shortcuts\n  ? for shortcuts\n  ? for shortcuts\n  ? for shortcuts",
        ];
        for s in no {
            assert!(!composer(HookAgent::Codex, &rows(&format!("\n{s}"))), "{s}");
        }
    }

    /// Claude Code 2.1.337 (recorded fixtures `claude-2.1.337-*`): a no-break space after
    /// the mark, its busy and agents hints, a manual mode, the user's status line between
    /// the box and its own row, its right-aligned hints above the box, numbered lines in a
    /// draft. And what each loosening still refuses (Sol's R2 review included).
    #[test]
    fn claude_2_1_337_composer() {
        let r = rule(60);
        let effort = format!("{}◐ medium · /effort", " ".repeat(42));
        let nano = format!("{}ctrl+g to edit in nano", " ".repeat(38));
        let status = "  \u{a0}Model:\u{a0}Haiku\u{a0}\u{a0}Ctx:\u{a0}0\n  \u{a0}cwd:\u{a0}/tmp/p";
        let ok = [
            format!("\n{r}\n❯\u{a0}hello there\n{r}\n  ⏵⏵ auto mode on (shift+tab to cycle) · esc to interrupt"),
            format!("\n{r}\n❯\u{a0}x\n{r}\n  ⏸ manual mode on · ? for shortcuts · ← for agents"),
            format!("\n{r}\n❯\u{a0}[Pasted text #1 +11 lines]\n{r}\n  paste again to expand"),
            format!("\n{r}\n❯\u{a0}hello\n{r}\n{status}\n  ⏵⏵ auto mode on (shift+tab to cycle)"),
            format!("{effort}\n{r}\n❯\u{a0}hello\n{r}\n  ? for shortcuts"),
            format!("{nano}\n{r}\n❯\u{a0}a\n  b\n{r}\n  ? for shortcuts"),
            // Recorded on Windows (#40): a paste's hint in a session over SSH, one Esc. A long
            // hint or notice needs a row above it to tell (a blank one here).
            format!("\n{}no image over SSH · copy the file over, paste its path\n{r}\n❯\u{a0}hi\n{r}\n  ⏸ manual mode on", " ".repeat(4)),
            format!("\n{}esc again to clear\n{r}\n❯\u{a0}hi\n{r}\n  ⏸ manual mode on", " ".repeat(40)),
            // Claude Code 2.1.339's notices (`claude-2.1.339-update-notice-*`), alone, with
            // the effort hint or the login notice, cut at a narrow width; empty or a draft.
            format!("\n{}✔ Update installed · /restart to apply\n{r}\n❯\u{a0}\n{r}\n  ⏸ manual mode on · ? for shortcuts", " ".repeat(22)),
            format!("\n{}✔ Update installed · /restart to apply\n{r}\n❯\u{a0}Create file\n{r}\n  ⏸ manual mode on · ? for shortcuts", " ".repeat(22)),
            format!("\n ◐ medium · /effort · ✔ Update installed · /restart to apply\n{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts"),
            format!("\n  Your login expires in… · ✔ Update installed · /restart …\n{r}\n❯\u{a0}x\n{r}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)"),
            format!("\n{}Your login expires in 3 days · run /login to renew\n{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts", " ".repeat(9)),
            format!("\n{}✔ Update installed · /re…\n{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts", " ".repeat(35)),
            // No menu drawn: a path, a command with its arguments, a mention inside.
            format!("\n{r}\n❯\u{a0}/tmp/readme\n{r}\n  ? for shortcuts"),
            format!("\n{r}\n❯\u{a0}/re view diff\n{r}\n  ? for shortcuts"),
            format!("\n{r}\n❯\u{a0}ask @rea please\n{r}\n  ? for shortcuts"),
            format!("\n{r}\n❯\u{a0}mail a@b.c\n{r}\n  ? for shortcuts"),
            // A numbered draft inside a composer told by its frame and own footer.
            format!("\n{r}\n❯\u{a0}Please do this:\n    1. Check logs\n    2. Restart\n{r}\n  ? for shortcuts"),
        ];
        for s in &ok {
            assert!(composer(HookAgent::Claude, &rows(s)), "{s}");
        }
        let no = [
            // The no-break space does not make an option row a composer.
            format!("\n{r}\n❯\u{a0}1. Yes\n  2. No\n{r}\n  ? for shortcuts"),
            format!("\n{r}\n❯\u{a0}2. No\n{r}\n  ? for shortcuts"),
            // Numbered rows without Claude Code's own footer: not told apart from a list.
            format!("\n{r}\n❯\u{a0}x\n  1. Yes\n  2. No\n{r}"),
            format!("\n{r}\n❯\u{a0}x\n  1. Yes\n{r}\n{status}"),
            // A status line only above Claude Code's own row: never lowest, never alone.
            format!("\n{r}\n❯\u{a0}x\n{r}\n{status}"),
            format!("\n{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts\n{status}"),
            format!("\n{r}\n❯\u{a0}x\n{r}\n{status}\nContinue? [y/N] "),
            // Sol: a question and a dialog's hints between the box and the footer.
            format!("\n{r}\n❯\n{r}\nContinue? [y/N]\nEnter to confirm · Esc to cancel\n? for shortcuts"),
            format!("\n{r}\n❯\n{r}\n  Overwrite the file?\n  ? for shortcuts"),
            format!("\n{r}\n❯\n{r}\n  Press enter to continue\n  ? for shortcuts"),
            format!("\n{r}\n❯\n{r}\n  Delete it (y/n)\n  ? for shortcuts"),
            format!("\n{r}\n❯\n{r}\n  Esc to cancel · Tab to amend\n  ? for shortcuts"),
            // Nor an option row or a list's focus among the status rows.
            format!("\n{r}\n❯\u{a0}x\n{r}\n  1. build\n  ? for shortcuts"),
            format!("\n{r}\n❯\u{a0}x\n{r}\n  ❯ Opus\n  ? for shortcuts"),
            format!("\n{r}\n❯\u{a0}x\n{r}\n  a\n  b\n  c\n  d\n  ? for shortcuts"),
            // A menu drawn above the box (left-aligned rows), or no row to tell.
            format!("    + readme-notes.txt\n{r}\n❯\u{a0}look at @read\n{r}\n  ? for shortcuts"),
            format!("  ❯ /review\n    /security-review   Review\n{r}\n❯\u{a0}/rev\n{r}\n  ? for shortcuts"),
            format!("{}your branch (~5-15 min) · Runs in a cloud session. Se…\n{r}\n❯\u{a0}/rev\n{r}\n  ? for shortcuts", " ".repeat(6)),
            format!("{}◐ medium · and more text\n{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts", " ".repeat(36)),
            format!("{}◐ medium · /effort\n{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts", " ".repeat(10)),
            format!("{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts"),
            // An `@` word at the end: Claude Code's menu may come a frame late.
            format!("\n{r}\n❯\u{a0}Please ask @nobody\n{r}\n  ? for shortcuts"),
            format!("\n{r}\n❯\u{a0}@\n{r}\n  ? for shortcuts"),
            // Sol's R2b review: a question and bracketed key hints as status rows.
            format!("\n{r}\n❯\n{r}\nConfirm overwrite:\n[Enter] Confirm · [Esc] Cancel\n? for shortcuts"),
            format!("\n{r}\n❯\n{r}\n  Overwrite it:\n  ? for shortcuts"),
            format!("\n{r}\n❯\n{r}\n  (esc) back\n  ? for shortcuts"),
            format!("\n{r}\n❯\n{r}\n  <tab> next\n  ? for shortcuts"),
            // A popup's hint is not one of Claude Code's own.
            format!("    + readme-notes.txt\n{}ctrl+x to select\n{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts", " ".repeat(44)),
            format!("{}ctrl+x to select\n{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts", " ".repeat(44)),
            format!("{}◐ fast · /effort\n{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts", " ".repeat(44)),
            // A whole-string hint left-aligned or not ending the row, or another text.
            format!("no image over SSH · copy the file over, paste its path\n{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts"),
            format!("{}esc again to clear\n{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts", " ".repeat(20)),
            format!("{}no image over SSH · copy it\n{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts", " ".repeat(31)),
            // Sol's second review: either long hint above a composer-shaped frame without
            // Claude Code's footer is no evidence the menu region is clear.
            format!("{}no image over SSH · copy the file over, paste its path\n{r}\n❯\u{a0}x\n{r}", " ".repeat(4)),
            format!("{}esc again to clear\n{r}\n❯\u{a0}x\n{r}", " ".repeat(40)),
            // A long hint or notice on the screen's top row: no row above it to tell.
            format!("{}esc again to clear\n{r}\n❯\u{a0}hi\n{r}\n  ⏸ manual mode on", " ".repeat(40)),
            // The update notice: never without Claude Code's own footer, never left-aligned
            // or short of the edge, never another text or a cut that is not its start.
            format!("{}✔ Update installed · /restart to apply\n{r}\n❯\u{a0}x\n{r}", " ".repeat(22)),
            format!("{}✔ Update installed · /restart to apply\n{r}\n❯\u{a0}x\n{r}\n  Continue? [y/N]", " ".repeat(22)),
            format!("✔ Update installed · /restart to apply\n{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts"),
            format!("{}✔ Update installed · /restart to apply\n{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts", " ".repeat(12)),
            format!("{}✔ Update installed · /restart to apply now\n{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts", " ".repeat(18)),
            format!("{}✔ Update failed · /restart to apply\n{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts", " ".repeat(25)),
            format!("{}✔ Update installed · /restart …\n{r}\n❯\u{a0}x\n{r}", " ".repeat(28)),
            format!("{}✔ Update installed · /retry …\n{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts", " ".repeat(30)),
            format!("{}✔ U…\n{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts", " ".repeat(55)),
            format!("{}Your login expires in soon · run /login to renew\n{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts", " ".repeat(11)),
            format!("{}◐ medium · /effort · and more\n{r}\n❯\u{a0}x\n{r}\n  ? for shortcuts", " ".repeat(30)),
            // A list's focus among the input's rows.
            format!("\n{r}\n❯\u{a0}Choose one:\n    1. Yes\n  ❯ 2. No\n{r}\n  ? for shortcuts"),
            format!("\n{r}\n❯\u{a0}Choose one:\n  › 2. No\n{r}\n  ? for shortcuts"),
            // A mention wrapped onto the last row.
            format!("\n{r}\n❯\u{a0}look at @re\n  ad\n{r}\n  ? for shortcuts"),
        ];
        for s in &no {
            assert!(!composer(HookAgent::Claude, &rows(s)), "{s}");
        }
        let s = format!("\n{r}\n❯\u{a0}Please do this:\n    1. Check logs\n{r}\n  ? for shortcuts");
        assert_eq!(
            composer_text(HookAgent::Claude, &rows(&s), &rows(&s)).as_deref(),
            Some("Please do this:\n  1. Check logs")
        );
    }

    /// Claude Code's update notice is no evidence by itself: above Codex's frame, or as a
    /// dialog's text (a Permission Prompt quoting it), there is no composer.
    #[test]
    fn claude_update_notice_is_no_composer_alone() {
        let r = rule(60);
        let n = format!("{}✔ Update installed · /restart to apply", " ".repeat(22));
        let codex = [
            format!("{n}\n{r}\n› x\n{r}\n  gpt-6-luna medium · /tmp/p\n  ? for shortcuts"),
            format!("{n}\n› x\n\n  ? for shortcuts"),
        ];
        for s in &codex {
            assert!(!composer(HookAgent::Codex, &rows(s)), "{s}");
        }
        let dialogs = [
            format!("{r}\n Bash command\n\n   echo \"✔ Update installed · /restart to apply\"\n\n Do you want to proceed?\n{n}\n{r}\n ❯ 1. Yes\n   2. No\n{r}\n Esc to cancel · Tab to amend"),
            format!("{r}\n Do you want to proceed?\n{n}\n{r}\n❯\u{a0}1. Yes\n{r}\n  ? for shortcuts"),
        ];
        for s in &dialogs {
            assert!(!composer(HookAgent::Claude, &rows(s)), "{s}");
        }
    }

    /// `text`'s rows drawn on a screen `cols` wide (as many rows as it has).
    fn drawn(cols: u16, text: &str) -> ScreenModel {
        let lines: Vec<&str> = text.lines().collect();
        let mut m = ScreenModel::new(cols, lines.len() as u16);
        m.feed(lines.join("\r\n").as_bytes());
        m
    }

    /// A phone's narrow screen (`*-60x40`, `*-50x40` fixtures): Codex's status row wrapped
    /// at a word, Claude Code's footer cut at the edge, read with the grid's real width.
    /// Neither lets anything else through.
    #[test]
    fn narrow_screens_keep_the_guards() {
        let r = rule(50);
        let st = "  GPT-6-Luna low · /tmp/sprint13-dev-e2e/h1/proj ·";
        let hint = "  ← for agents · ? for shortcuts";
        let codex = |text: &str| composer_on(HookAgent::Codex, &drawn(50, text));
        let ok = [
            format!("\n{r}\n› Ask Codex to do anything\n{r}\n{st}\n  Reply with ready\n{hint}"),
            format!("\n{r}\n› x\n{r}\n  GPT-6-Luna low · /tmp/sprint13-r2/rec/proj · Run\n  busy.sh and wait\n  tab to queue message"),
            format!("\n{r}\n› x\n{r}\n  GPT-6-Luna low · /tmp/sprint13-r2/rec/proj · Run\n  busy.sh and wait\n                         ⚠ 1 warning · f2 to view"),
            // A full status row alone, the hint row below.
            format!("\n{r}\n› x\n{r}\n  GPT-6-Luna low · /tmp/sprint13-r2/rec/proj · Run\n{hint}"),
        ];
        for s in &ok {
            assert!(codex(s), "{s}");
            // Width unknown: a wrap is never read.
        }
        assert!(!composer(HookAgent::Codex, &rows(&ok[0])));
        let no = [
            // Sol's: a picker heading below a full status row, nothing (or no hint row) after.
            format!("\n{r}\n› \n{r}\n  GPT-6-Luna low · /tmp/team/project · Review\n  Select a workspace to continue"),
            format!("\n{r}\n› \n{r}\n  GPT-6-Luna low · /tmp/team/project · Review\n  Select a workspace to continue\n  1. Personal"),
            // A question, a key hint or an option below a status row.
            format!("\n{r}\n› x\n{r}\n{st}\n  Press enter to confirm or esc to cancel\n{hint}"),
            format!("\n{r}\n› x\n{r}\n{st}\n  Continue?\n{hint}"),
            format!("\n{r}\n› x\n{r}\n{st}\n  1. Yes\n{hint}"),
            // Not a wrap: its first word fits on the status row.
            format!("\n{r}\n› x\n{r}\n  GPT-6-Luna low · /tmp/p · Reply\n  ready\n{hint}"),
            // Indented otherwise; another part; the directory itself wrapped.
            format!("\n{r}\n› x\n{r}\n{st}\n    Reply with ready\n{hint}"),
            format!("\n{r}\n› x\n{r}\n{st}\n  Reply · with ready\n{hint}"),
            format!("\n{r}\n› x\n{r}\n  GPT-6-Luna low ·\n  /tmp/a-very-long-project-directory-name-here/x\n{hint}"),
            // More rows than a title wraps to.
            format!("\n{r}\n› x\n{r}\n  GPT-6-Luna low · /tmp/sprint13-dev-e2e/h1/proj · a\n  bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n  cccccccccccccccccccccccccccccccccccccccccccccccc\n  dddd\n{hint}"),
        ];
        for s in &no {
            assert!(!codex(s), "{s}");
        }
        let claude = |cols: u16, text: &str| composer_on(HookAgent::Claude, &drawn(cols, text));
        let ok = [
            format!("\n{r}\n❯\u{a0}x\n{r}\n  ⏸ manual mode on · ? for shortcuts · ← for ag…"),
            format!("\n{r}\n❯\u{a0}x\n{r}\n  ⏵⏵ auto mode on (shift+tab to cycle) · ← for …"),
            format!("\n{r}\n❯\u{a0}x\n{r}\n  ⏸ manual mode on · ← for agents · ? for short…"),
        ];
        for s in &ok {
            assert!(claude(50, s), "{s}");
        }
        assert!(!composer(HookAgent::Claude, &rows(&ok[0])), "width unknown");
        let no = [
            // Sol's: `esc to c…` may be `esc to cancel`.
            format!("\n{r}\n❯\u{a0}x\n{r}\n  ⏸ manual mode on · ? for shortcuts · esc to c…"),
            // `esc to …` names two footer parts.
            format!("\n{r}\n❯\u{a0}x\n{r}\n  ⏸ manual mode on · ? for shortcuts · esc to …"),
            format!("\n{r}\n❯\u{a0}x\n{r}\n  ⏸ manual mode on · ? for shortcuts · esc t…"),
            // Not at the edge, not a footer part's start, other parts not the footer's.
            format!("\n{r}\n❯\u{a0}x\n{r}\n  ⏸ manual mode on · ← for ag…"),
            format!("\n{r}\n❯\u{a0}x\n{r}\n  ⏸ manual mode on · ? for shortcuts · Press ent…"),
            format!("\n{r}\n❯\u{a0}x\n{r}\n  Delete everything? · ? for shortcuts · ← for ag…"),
            format!("\n{r}\n❯\u{a0}x\n{r}\n  ⏸ manual mode on · ? for shortcuts · ← for agents…"),
        ];
        for s in &no {
            assert!(!claude(50, s), "{s}");
        }
        // Sol's: the same rows on an 80-column screen (a 50-column rule): not at the edge.
        assert!(!claude(80, &ok[0]), "80 columns");
    }

    /// A reply goes only into an empty composer: nothing in it, or only the agent's own faint
    /// placeholder. A faint chip or any other faint text is something in it.
    #[test]
    fn an_empty_composer_is_told_positively() {
        let r = rule(60);
        let foot = "  ? for shortcuts";
        let dim = |t: &str| format!("\x1b[2m{t}\x1b[22m");
        let claude = |input: &str| {
            let text = format!("\n{r}\n❯\u{a0}{input}\n{r}\n{foot}");
            composer_empty_on(HookAgent::Claude, &drawn(60, &text))
        };
        assert!(claude(""));
        assert!(claude(&dim("Try \"how does <filepath> work?\"")));
        assert!(claude(&dim("Try \"create a util logging.py that…\"")));
        assert!(claude(&dim("Press up to edit queued messages")));
        assert!(!claude(&dim("[Image #1]")), "a faint chip");
        assert!(
            !claude(&dim("commit this")),
            "faint text, the caret not before it"
        );
        // Claude Code's suggestion: faint, the caret on the input's first cell (row 3, col 3).
        let at_start = |input: &str| {
            let text = format!("\n{r}\n❯\u{a0}{input}\n{r}\n{foot}\x1b[3;3H");
            composer_empty_on(HookAgent::Claude, &drawn(60, &text))
        };
        assert!(at_start(&dim("commit this")), "a suggestion");
        assert!(
            !at_start(&format!("{}\n  more", dim("commit this"))),
            "two rows"
        );
        assert!(!at_start("commit this"), "typed");
        assert!(
            !claude("Try \"how does <filepath> work?\""),
            "typed, not faint"
        );
        assert!(!claude(&format!("{} x", dim("Try \"a\""))));
        let codex = |input: &str| {
            let text =
                format!("\n{r}\n› {input}\n{r}\n  GPT-6-Luna low · /tmp/p\n  ? for shortcuts");
            composer_empty_on(HookAgent::Codex, &drawn(60, &text))
        };
        assert!(codex(&dim("Ask Codex to do anything")));
        assert!(!codex(&dim("[Image #1]")));
        assert!(!codex(&dim("Explain this codebase")));
        assert!(!codex("draft"));
    }

    /// A read ending inside a UTF-8 character loses nothing of the next read (vte 0.15 drops
    /// the bytes it borrows past a split character: `a ·← b`).
    #[test]
    fn a_character_split_across_reads_keeps_what_follows() {
        let mut m = ScreenModel::new(20, 2);
        m.feed(b"a \xc2");
        m.feed(b"\xb7 \xe2\x86\x90 b");
        assert_eq!(m.rows()[0], "a · ← b");
        let mut m = ScreenModel::new(20, 2);
        for piece in ["x \u{2190}".as_bytes(), b"\xf0\x9f", b"\x99\x82 y"] {
            m.feed(piece);
        }
        assert_eq!(m.rows()[0], "x ←🙂 y");
        assert_eq!(incomplete_utf8_tail(b"ab\xe2\x86"), 2);
        assert_eq!(incomplete_utf8_tail(b"ab\xe2\x86\x90"), 0);
        assert_eq!(incomplete_utf8_tail(b"ab\x90"), 0);
        // Only a valid start is held, at most 3 bytes: `E0 80`, `ED A0`, `F4 90`, `C0`, `F5`
        // go to the parser at once (drawn `�`), not held for ever.
        for bad in [
            &b"a\xe0\x80"[..],
            b"a\xed\xa0",
            b"a\xf4\x90",
            b"a\xc0",
            b"a\xf5",
            b"a\xf0\x80\x80",
        ] {
            assert_eq!(incomplete_utf8_tail(bad), 0, "{bad:?}");
            let mut m = ScreenModel::new(20, 2);
            m.feed(bad);
            assert!(!m.pending(), "{bad:?}");
        }
        assert_eq!(incomplete_utf8_tail(b"a\xf0\x9f\x99"), 3);
        assert_eq!(incomplete_utf8_tail(b"a\xe0\xa0"), 2);
        // While held the screen is behind (pending); the next read completes it.
        let mut m = ScreenModel::new(20, 2);
        m.feed(b"x\xe2\x86");
        assert!(m.pending());
        assert_eq!(m.rows()[0], "x");
        m.feed(b"\x90");
        assert!(!m.pending());
        assert_eq!(m.rows()[0], "x←");
    }

    /// The caret lifts Claude Code's `@` refusal only one blank cell past the mention, on the
    /// input's last row; anywhere else it does not.
    #[test]
    fn the_caret_closes_a_mention_only_right_past_it() {
        let r = rule(60);
        let screen = |input: &str, at: &str| {
            let mut m = ScreenModel::new(60, 8);
            m.feed(format!("\x1b[2J\x1b[3;1H{r}\x1b[4;1H❯\u{a0}{input}\x1b[5;1H{r}\x1b[6;1H  ? for shortcuts{at}").as_bytes());
            m
        };
        let ok = |m: &ScreenModel| composer_at(HookAgent::Claude, &m.rows(), m.caret_past_blank());
        // One cell past `@read ` (the mark, the space, 13 cells, a blank): column 16.
        assert!(ok(&screen("look at @read ", "\x1b[4;17H")));
        // Right after the word, two cells out, on another row, hidden.
        assert!(!ok(&screen("look at @read", "\x1b[4;16H")));
        assert!(!ok(&screen("look at @read", "\x1b[4;18H")));
        assert!(!ok(&screen("look at @read ", "\x1b[6;1H")));
        assert!(!ok(&screen("look at @read ", "\x1b[4;17H\x1b[?25l")));
        // Right after a wide glyph (its second cell holds nothing): not past a blank.
        assert!(!ok(&screen("look at @文", "\x1b[4;14H")));
        assert_eq!(screen("look at @文", "\x1b[4;14H").caret_past_blank(), None);
    }

    /// Codex 0.175's narrow warning tail (`⚠ 1 · f2`, `codex-0.175.0-midturn-hint-cut-50x40`)
    /// counts only where recorded (Sol's review of #169): the last row under the framed
    /// composer, reaching the grid's edge. Never in the unframed composer's footer, short of
    /// the edge, above another footer row, or after anything but Codex's own hints.
    #[test]
    fn codex_warning_tail_only_where_recorded() {
        let on = |cols: u16, text: &str| composer_on(HookAgent::Codex, &drawn(cols, text));
        let r = rule(50);
        let st = "  gpt-5.5 default · /tmp/p · Run busy.sh";
        let tail = "  ← for agents · esc to interrupt        ⚠ 1 · f2";
        assert_eq!(tail.chars().count(), 49);
        assert!(on(50, &format!("\n{r}\n› \n{r}\n{st}\n{tail}")));
        for s in [
            // The tail alone.
            format!("\n{r}\n› \n{r}\n{st}\n{}⚠ 2 · f2", " ".repeat(42)),
            // Unframed.
            format!("\n› \n\n{tail}"),
            format!("\n› \n\n{st}\n{tail}"),
            // Short of the edge.
            format!("\n{r}\n› \n{r}\n{st}\n  ← for agents · esc to interrupt  ⚠ 1 · f2"),
            // Not the last row.
            format!("\n{r}\n› \n{r}\n{st}\n{tail}\n  ← for agents"),
            // After something that is not Codex's.
            format!("\n{r}\n› \n{r}\n{st}\n  Press enter to confirm           ⚠ 1 · f2"),
        ] {
            assert!(!on(50, &s), "{s}");
        }
        // At 100 columns the same tail stops short of the edge.
        let r = rule(100);
        assert!(!on(100, &format!("\n{r}\n› \n{r}\n{st}\n{tail}")));
    }

    /// Codex 0.174 (recorded fixtures `codex-0.174.0-*`): the input between two rules, a
    /// blank row above them, its status row below (`<model> <effort> · <directory>`) and
    /// its hints (hidden while a draft is typed), a warnings part, numbered lines in a
    /// draft. And what the frame still refuses (Sol's R2 review included).
    #[test]
    fn codex_0_174_composer() {
        let r = rule(60);
        let st = "  GPT-6-Luna low · /tmp/p · Reply ready";
        let hints = "  ← for agents · ? for shortcuts            ⚠ 1 warning · f2 to view";
        let ok = [
            format!("\n{r}\n› Ask Codex to do anything\n{r}\n{st}\n{hints}"),
            format!("• Working (0s • esc to interrupt)\n\n{r}\n› \n{r}\n{st}\n  ← for agents · esc to interrupt"),
            format!("\n{r}\n› a draft\n  second line\n{r}\n{st}\n  tab to queue message · esc to interrupt"),
            format!("\n{r}\n› hello\n{r}\n{st}\n            ⚠ 2 warnings · f2 to view"),
            format!("\n{r}\n› hello\n{r}\n  gpt-5.1-codex xhigh · ~/proj"),
            // No menu drawn.
            format!("\n{r}\n› /tmp/readme\n{r}\n{st}\n{hints}"),
            format!("\n{r}\n› Please ask @nobody\n{r}\n{st}"),
            // Sol: a numbered draft.
            format!("\n{r}\n› Please do this:\n    1. Check logs\n{r}\n  gpt-6-luna low · /tmp/project"),
        ];
        for s in &ok {
            assert!(composer(HookAgent::Codex, &rows(s)), "{s}");
            assert!(!composer(HookAgent::Claude, &rows(s)), "{s}");
        }
        let no = [
            // The frame alone, unequal rules, other output inside it.
            format!("\n{r}\n› hello\n{r}"),
            format!("\n{r}\n› hello\n{}\n{st}", rule(59)),
            format!("\n{r}\n› hello\n• Done.\n{r}\n{st}"),
            format!("\n{r}\n› 1. Yes\n  2. No\n{r}\n{st}"),
            // No status row right below the box, or not one Codex draws.
            format!("\n{r}\n› \n{r}\n{hints}"),
            format!("\n{r}\n› \n{r}\n{st}\nContinue? [y/N]"),
            format!("\n{r}\n› \n{r}\n  1. auto\n{st}"),
            format!("\n{r}\n› \n{r}\n  GPT-6-Luna low · Reply ready"),
            format!("\n{r}\n› \n{r}\n  GPT-6-Luna · /tmp/p"),
            format!("\n{r}\n› \n{r}\n  GPT-6-Luna fast · /tmp/p"),
            format!("\n{r}\n› \n{r}\n  Results low · /tmp/p"),
            format!("\n{r}\n› \n{r}\n  Press enter to confirm or esc to cancel"),
            format!("\n{r}\n› \n{r}\n{st}\n{st}\n{st}\n{st}\n{st}"),
            format!("\n{r}\n› \n{r}\n{st}\n  ⚠ many warnings"),
            // Sol: a pager's filter, its results and a hint that pairs a known key with a
            // known hint.
            format!("\n{r}\n› Filter\n{r}\n  Results · /tmp\n  enter to view"),
            format!("\n{r}\n› Filter\n{r}\n{st}\n  enter to view"),
            format!("\n{r}\n› Filter\n{r}\n{st}\n  ← to view"),
            // A menu open above the box: its hints, its last item, the skill picker.
            format!("  enter/tab insert · esc close · ↑/↓ select · ←/→ filter\n{r}\n› look at @read\n{r}\n{st}"),
            format!("  /rc      manage remote control\n{r}\n› /re view diff\n{r}\n{st}"),
            format!("› Astra    [Skill] Tiered planning\n  enter insert · esc close\n{r}\n› use $ast\n{r}\n{st}"),
            format!("{r}\n› hello\n{r}\n{st}"),
        ];
        for s in &no {
            assert!(!composer(HookAgent::Codex, &rows(s)), "{s}");
        }
        let s = format!("\n{r}\n› Please do this:\n    1. Check logs\n{r}\n{st}");
        assert_eq!(
            composer_text(HookAgent::Codex, &rows(&s), &rows(&s)).as_deref(),
            Some("Please do this:\n  1. Check logs")
        );
    }

    /// Sol's R2 review: a stale approval question above a list after two blank rows is not
    /// Codex's approval (its two blank rows follow the command block only).
    #[test]
    fn codex_approval_gap_needs_the_command_block() {
        // Sol's R2b review: a command block under another question, other options.
        let other = "  Would you like to continue?\n\n  $ echo unrelated\n\n\n› 1. Red\n  2. Blue\n\n  Press enter to confirm or esc to cancel";
        assert_eq!(extract(HookAgent::Codex, &rows(other)), None);
        let colours = "  Would you like to run the following command?\n\n  $ rm -rf x\n\n\n› 1. Red\n  2. Blue\n\n  Press enter to confirm or esc to cancel";
        assert_eq!(extract(HookAgent::Codex, &rows(colours)), None);
        let stale = "Would you like to run this command?\n\n\n› 1. Red\n  2. Blue\n\nPress enter to confirm or esc to cancel";
        assert_eq!(extract(HookAgent::Codex, &rows(stale)), None);
        let real = "  Would you like to run the following command?\n\n  $ rm -rf x\n\n\n› 1. Yes, proceed (y)\n  2. No, and tell Codex what to do differently (esc)\n\n  Press enter to confirm or esc to cancel";
        let f = extract(HookAgent::Codex, &rows(real)).expect("approval");
        assert_eq!(f.options.len(), 2);
        // A command block not right above the options does not stretch the gap.
        let far = "  Would you like to run the following command?\n\n  $ rm -rf x\n\n  other\n\n\n› 1. Red\n  2. Blue\n\n  Press enter to confirm or esc to cancel";
        assert_eq!(extract(HookAgent::Codex, &rows(far)), None);
    }

    #[test]
    fn bracketed_paste_mode() {
        let mut m = ScreenModel::new(20, 5);
        assert!(!m.bracketed_paste());
        m.feed(b"\x1b[?2004h");
        assert!(m.bracketed_paste(), "on");
        m.feed(b"\x1b[?2004l");
        assert!(!m.bracketed_paste(), "off");
        // Split across reads.
        m.feed(b"\x1b[?20");
        assert!(!m.bracketed_paste());
        m.feed(b"04h");
        assert!(m.bracketed_paste(), "split");
        m.feed(b"\x1b[?2004l\x1b[?1049;2004h");
        assert!(m.bracketed_paste(), "combined parameters");
        // A reset turns it off.
        m.feed(b"\x1bc");
        assert!(!m.bracketed_paste(), "RIS");
        // Other modes, and the non-private 2004, leave it alone.
        m.feed(b"\x1b[?1049h\x1b[?25l\x1b[2004h\x1b[?2003h");
        assert!(!m.bracketed_paste(), "other modes");
        m.feed(b"\x1b[?2004h\x1b[?1049l\x1b[?25h");
        assert!(m.bracketed_paste());
        // Garbage keeps the parser's state bounded and recovers.
        let junk: Vec<u8> = (0..200_000u32).map(|i| (i * 7919 % 251) as u8).collect();
        m.feed(&junk);
        m.feed(b"\x18\x1b[?2004l");
        assert!(!m.bracketed_paste(), "recovers after garbage");
        // A resize keeps it.
        m.feed(b"\x1b[?2004h");
        m.resize(40, 10);
        assert!(m.bracketed_paste());
    }

    #[test]
    fn screen_model_follows_resize() {
        let mut m = ScreenModel::new(20, 5);
        assert_eq!(m.size(), (20, 5));
        m.feed(b"hello\r\n\x1b[1mworld\x1b[0m   ");
        assert_eq!(m.rows(), ["hello", "world", "", "", ""]);
        m.resize(10, 3);
        assert_eq!(m.size(), (10, 3));
        assert_eq!(m.rows().len(), 3);
        m.feed(b"\x1b[2J\x1b[H0123456789abc");
        assert_eq!(m.rows(), ["0123456789", "abc", ""]);
        m.resize(0, 0);
        assert_eq!(m.size(), (1, 1));
    }

    /// Claude Code 2.1.341's mid-turn rows (Lesani/xshell#169), read whole only: its
    /// weekly-limit notice by its fixed parts (the percentage and reset time the only
    /// variable parts, cut with `…` no earlier than `resets`), `command moved to the
    /// background`, the footer's counts, `↓ to manage` and `/tasks to see subagents`, its
    /// subagent panel below the footer. Never without its own footer, never with a menu or
    /// picker open.
    #[test]
    fn claude_midturn_rows_are_read_whole_only() {
        // The caret where Claude Code keeps it: on the input row, after the mark.
        let caret = |cols: u16, text: &str, cursor: &str| {
            let mut m = drawn(cols, text);
            let row = text.lines().position(|l| l.starts_with('❯')).unwrap_or(0);
            m.feed(cursor.replace("ROW", &(row + 1).to_string()).as_bytes());
            composer_on(HookAgent::Claude, &m)
        };
        let on = |cols: u16, text: &str| caret(cols, text, "\x1b[ROW;3H");
        let (r60, r50, r100) = (rule(60), rule(50), rule(100));
        let foot = "  ⏵⏵ bypass permissions on · esc to interrupt";
        let spin = "✢ Nucleating… (7s · ↓ 416 tokens)";
        let n60 = "  You've used 42% of your weekly limit · resets Jan 11, 9…";
        let n50 = "  You've used 42% of your weekly limit · resets…";
        let n100 = "  You've used 42% of your weekly limit · resets Jan 11, 9am (UTC) · /usage-credits to keep using …";
        let panel = "\n\n  ● main\n  ◯ general-purpose  Run busy.sh for… 10s · ↓ 24.4k tokens";
        let ok = [
            (60, format!("{spin}\n{n60}\n{r60}\n❯\n{r60}\n{foot}")),
            (50, format!("{spin}\n{n50}\n{r50}\n❯\n{r50}\n{foot}")),
            (100, format!("{spin}\n{n100}\n{r100}\n❯\n{r100}\n{foot}")),
            (60, format!("\n  You've used 7% of your weekly limit · resets Feb 3, 10:30…\n{r60}\n❯\n{r60}\n{foot}")),
            (60, format!("{spin}\n{}command moved to the background\n{r60}\n❯\n{r60}\n  ⏵⏵ bypass permissions on · 1 shell, 1 monitor · ↓ to ma…", " ".repeat(27))),
            (50, format!("\n{r50}\n❯\n{r50}\n  ⏵⏵ bypass permissions on · esc to interrupt ·…")),
            (60, format!("\n{r60}\n❯\n{r60}\n  ⏵⏵ bypass permissions on · 1 monitor · esc to interrupt…")),
            (100, format!("\n{r100}\n❯\n{r100}\n  ⏵⏵ bypass permissions on (shift+tab to cycle) · /tasks to see subagents")),
            (60, format!("\n{r60}\n❯\n{r60}\n  ⏵⏵ bypass permissions on (shift+tab to cycle) · ↓ to ma…{panel}")),
            (60, format!("\n{r60}\n❯\n{r60}\n  ⏵⏵ bypass permissions on{panel}\n  ◯ Explore  Find files  2m 5s · ↓ 900 tokens")),
        ];
        for (cols, s) in &ok {
            assert!(on(*cols, s), "{s}");
        }
        let no = [
            // The notice without Claude Code's footer, or not its own text.
            (60, format!("{spin}\n{n60}\n{r60}\n❯\n{r60}")),
            (60, format!("{spin}\n  You've used lots of your weekly limit · resets Jan 11, …\n{r60}\n❯\n{r60}\n{foot}")),
            (60, format!("{spin}\n  You've used 42% of your weekly limit · resets tomorrow…\n{r60}\n❯\n{r60}\n{foot}")),
            (60, format!("{spin}\n                  You've used 42% of your weekly…\n{r60}\n❯\n{r60}\n{foot}")),
            (60, format!("{spin}\n  You've used 42% of your daily limit · resets Jan 11, 9…\n{r60}\n❯\n{r60}\n{foot}")),
            (100, format!("{spin}\n  You've used 42% of your weekly limit · resets Jan 11, 9am (UTC) · /usage-credits to keep using it\n{r100}\n❯\n{r100}\n{foot}")),
            // A menu or picker open above the notice, or in its place.
            (60, format!("  ❯ /access                 View the verification programs\n    /add-dir                Add a working directory\n{n60}\n{r60}\n❯\u{a0}/\n{r60}\n{foot}")),
            (60, format!("    + README.md\n    + busy.sh\n{n60}\n{r60}\n❯\u{a0}@\n{r60}\n{foot}")),
            (60, format!("    + README.md\n    + busy.sh\n{r60}\n❯\u{a0}@\n{r60}\n  ⏵⏵ bypass permissions on · 1 shell, 1 monitor")),
            // Counts and parts that are not the recorded ones.
            (60, format!("\n{r60}\n❯\n{r60}\n  ⏵⏵ bypass permissions on · 1 task")),
            (60, format!("\n{r60}\n❯\n{r60}\n  ⏵⏵ bypass permissions on · many shells")),
            (50, format!("\n{r50}\n❯\n{r50}\n  ⏵⏵ bypass permissions on · 1 monitor · esc to…")),
            (60, format!("\n{r60}\n❯\n{r60}\n  ⏵⏵ bypass permissions on · esc to cancel…")),
            (60, format!("\n{r60}\n❯\n{r60}\n  ⏵⏵ bypass permissions on · esc to interrupt ·…")),
            // Anything else below the footer than the panel in its recorded shape.
            (60, format!("\n{r60}\n❯\n{r60}\n{foot}\n\n  ● main")),
            (60, format!("\n{r60}\n❯\n{r60}\n{foot}\n  ● main\n  ◯ general-purpose  Run  10s · ↓ 24.4k tokens")),
            (60, format!("\n{r60}\n❯\n{r60}\n{foot}\n\n  ● main\n  ◯ general-purpose  Run  10s · ↓ 24.4k tokens\n  1. Yes")),
            (60, format!("\n{r60}\n❯\n{r60}\n{foot}\n\n  ● main\n  ❯ 1. general-purpose  Run  10s · ↓ 24.4k tokens")),
            (60, format!("\n{r60}\n❯\n{r60}\n  Esc to cancel\n\n  ● main\n  ◯ general-purpose  Run  10s · ↓ 24.4k tokens")),
            (60, format!("\n{r60}\n❯\n{r60}\n{foot}\n\n  ● main\n  ◯ general-purpose  Run it now · ↓ 24.4k tokens")),
        ];
        for (cols, s) in &no {
            assert!(!on(*cols, s), "{s}");
        }
        // Sol's review of #169: a row that reaches the grid's edge (two cells short of it,
        // as Claude Code draws them).
        let edge = |cols: usize, text: &str| {
            format!(
                "{}{text}",
                " ".repeat((cols - 2).saturating_sub(text.chars().count()))
            )
        };
        let no = [
            // Finding 2: a cut part with no permission mode before it: a picker's clipped
            // hints under a still-drawn composer frame.
            (60, format!("\n{r60}\n❯\n{r60}\n{}", edge(60, "↓ to manage agents and see their st…"))),
            (60, format!("\n{r60}\n❯\n{r60}\n{}", edge(60, "↓ to ma…"))),
            (60, format!("\n{r60}\n❯\n{r60}\n{}", edge(60, "/tasks to see s…"))),
            (60, format!("  Pick an agent\n  ❯ general-purpose\n{r60}\n❯\n{r60}\n  esc to interrupt · ↓ to ma…")),
            (60, format!("\n{r60}\n❯\n{r60}\n  1 shell, 1 monitor · esc to interrupt · ↓ to m…")),
            (60, format!("\n{r60}\n❯\n{r60}\n  ↑/↓ to select · enter to view · x to stop · ↓ to…")),
            // Finding 3: a flush-left overlay row (not the spinner) above the notice.
            (60, format!("Select model\n{n60}\n{r60}\n❯\n{r60}\n{foot}")),
            (60, format!("1. Sonnet  Best for everyday tasks\n{n60}\n{r60}\n❯\n{r60}\n{foot}")),
            (60, format!("✢ Nucleating (7s)\n{n60}\n{r60}\n❯\n{r60}\n{foot}")),
            (60, format!("✢ Nucleating… (7s · ↓ 416 tokens · pick one)\n{n60}\n{r60}\n❯\n{r60}\n{foot}")),
            // Finding 3: a cut short of the edge, text after a cut, a combination not recorded.
            (60, format!("{spin}\n{n50}\n{r60}\n❯\n{r60}\n{foot}")),
            (60, format!("{spin}\n{}\n{r60}\n❯\n{r60}\n{foot}", edge(60, "You've used 42% of your weekly limit · resets… · x"))),
            (60, format!("{spin}\n{}\n{r60}\n❯\n{r60}\n{foot}", edge(60, "You've used 42% of your weekly limit · resets… x"))),
            (60, format!("{spin}\n{}\n{r60}\n❯\n{r60}\n{foot}", edge(60, "Your login expires in… · command moved to the background"))),
            (60, format!("{spin}\n{}\n{r60}\n❯\n{r60}\n{foot}", edge(60, "command moved to the background · ✔ Update installed"))),
            (100, format!("{spin}\n{}\n{r100}\n❯\n{r100}\n{foot}", edge(100, "You've used 42% of your weekly limit · resets Jan 11, 9am (UTC) · command moved to the background"))),
        ];
        for (cols, s) in &no {
            assert!(!on(*cols, s), "{s}");
        }
        assert!(is_claude_spinner_row(
            "· Sublimating… (5s · ↓ 288 tokens · thought for 1s)"
        ));
        assert!(is_claude_spinner_row("✽ Grooving…"));
        assert!(!is_claude_spinner_row("  ✽ Grooving…"));
        // The panel with the keyboard on it: Claude Code hides the caret (recorded,
        // `-subagent-focus-*`), or the caret elsewhere.
        let s = format!(
            "\n{r60}\n❯\n{r60}\n  ⏵⏵ bypass permissions on (shift+tab to cycle) · ↓ to ma…{panel}"
        );
        assert!(on(60, &s));
        assert!(!caret(60, &s, "\x1b[ROW;3H\x1b[?25l"), "{s}");
        assert!(!caret(60, &s, "\x1b[7;3H"), "{s}");
        assert!(
            !composer(HookAgent::Claude, &rows(&s)),
            "rows alone: no caret known"
        );
        assert_eq!(claude_usage_notice("You've used 42% of your weekly limit · resets Jan 11, 9am (UTC) · /usage-credits to keep using Claude Code"), Some(true));
        assert_eq!(
            claude_usage_notice("You've used 42% of your weekly limit · resets Jan 11, 9"),
            Some(false)
        );
        assert_eq!(
            claude_usage_notice("You've used 4200% of your weekly limit"),
            None
        );
    }
}
