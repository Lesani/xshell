//! Chat View replies are queued, not refused (Lesani/xshell#106): one reply queue per
//! Terminal UUID, and one worker thread that types each queue's head once the agent can take
//! it, as the same checked paste and Enter a reply always was
//! (`Terminal::start_delivery`).
//!
//! **Admission** (`term.submit`, which needs a request id): the Terminal's screen is
//! watched for prompts from before the checks until the reply's final state (a
//! [`WatchHold`], shared by the runs a Relaunch makes). After the Terminal is
//! authorised, a reply id the queue knows (waiting, or in the ledger of final states) is
//! answered with its state and nothing else happens. Otherwise the reply is checked (text,
//! files, the static refusals, the readiness: refused when the agent needs you or the
//! Terminal ended), its files are held, and it is queued, at most [`SUBMIT_QUEUE_MAX`] per
//! Terminal, only while the Terminal is still listed (checked under the registry lock, which
//! a Close holds while it unlists it and returns its queue). The answer (`queued`) is sent
//! before the reply can produce any event; events made meanwhile (a Close) wait for it.
//!
//! **Delivery**: strict FIFO; only the head is attempted, each reply with its own paste and
//! Enter. The worker looks at a Terminal (outside every queue lock) and starts the head only
//! when its readiness is now, what the reply depends on (the composer and the readiness the
//! screen shows; a spinner elsewhere does not count) and its input have been quiet for
//! `Config::reply_settle` (no output read but not on the screen yet), the Daemon is not
//! frozen, and the agent took the last reply typed into this run ([`Consumed`]: its
//! composer showed the reply after the paste, seen at any screen update, then empty, and is
//! empty now; a redraw is never enough). Without that evidence the replies behind it wait
//! until the idle rule or the wait bound returns them; the guard then goes with them, and a
//! later reply needs an empty settled composer. No rule waits for the agent's turn to end
//! (Lesani/xshell#169): Claude Code and Codex draw their composer while they work, and a
//! reply is typed into it at once; Enter then hands it to the agent's own queue (Claude Code
//! queues it, `Press up to edit queued messages`; Codex steers it into the running turn, or
//! queues it with Tab, `↳ <text>`). Whether the model reads it before the turn ends is the
//! agent's. The delivery is bound to that look
//! ([`Basis`]): its first write, with the agent's state held, needs the same run, reply
//! revision and inputs written, else it writes nothing and the reply goes back to the head. Settling is a filter, not a guarantee: each write checks
//! readiness again with the agent's state and the write fences held
//! (`Terminal::write_if_ready`). A residual race stays (the agent may open a prompt after
//! that check and before it reads the bytes); it is documented, not closed.
//!
//! **Exactly once**: only the worker moves a reply from queued to typing, under the queue
//! lock; a cancel succeeds only while it is queued. A delivery that wrote nothing for a
//! transient reason (not ready, a full input backlog, the run ended during a Relaunch, a
//! freeze, the screen changed) puts the reply back at the head. Once any byte was written
//! it is `sent` or `unconfirmed`, never typed again. After `unconfirmed` every reply behind
//! it is returned (`not-ready`). Once the Daemon stops nothing is put back.
//!
//! **Ends**: needs-you (the Terminal's prompt epoch: a reply admitted before the Terminal
//! was seen needing you, however briefly, is returned, at a look or at its first write), the
//! Terminal ending or closing, the wait bound (`Config::reply_wait`), the idle rule
//! (`Config::reply_idle` of known not-working status without a composer to type into or the
//! evidence for it; any status change restarts it, a freeze or a Relaunch pauses it), a
//! cancel, and the Daemon's stop. A freeze (an update) only pauses delivery; a thaw resumes
//! it. A worker that cannot start or dies refuses every admission from then on.
//!
//! **Events**: every change after admission is a `term.submit-state` to each Mobile that
//! sees the Terminal, sent by the worker alone, in order (after the worker ended, by the
//! thread that made it). A Desktop polls.
//!
//! Locks: the queue lock is taken last; nothing is locked under it, and no Terminal is looked
//! up or read while it is held. The admission lock serialises admissions (dedup and the
//! depth bound) and is taken first, then the registry lock to queue.

use super::drops::Reservation;
use super::reply_gate::Readiness;
use super::terminal::{
    Attempt, Basis, Look, SubmitDone, SubmitOutcome, Terminal, Typing, WaitReason, WatchHold,
    CHANGED, FROZEN, NOT_YET,
};
use super::{registry::Daemon, TestPoint};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_core::chat::ChatAgent;
use xshell_protocol::msg::{
    ReplyState, ReplyStatusEntry, ReturnReason, SUBMIT_NEEDS_YOU, SUBMIT_NO_NONBLOCK,
    SUBMIT_NO_VT_INPUT, SUBMIT_QUEUE_FULL, SUBMIT_QUEUE_MAX, SUBMIT_STUCK,
};

/// Final states kept per Terminal, the dedup horizon's size.
pub(crate) const LEDGER_MAX: usize = 64;
/// How long a final state is kept, the dedup horizon's age.
pub(crate) const LEDGER_AGE: Duration = Duration::from_secs(60 * 60);
/// A waiting Terminal is looked at at least this often, besides its kicks.
const LOOK_EVERY: Duration = Duration::from_millis(500);
/// A delivery refused for a full input backlog is tried again after this long.
const BACKLOG_RETRY: Duration = Duration::from_secs(1);
/// The shortest wait after a delivery that wrote nothing, so a refusal never spins.
const RETRY_MIN: Duration = Duration::from_millis(50);
/// The refusal of an admission while the Daemon stops.
pub(crate) const STOPPING: &str = "xshelld is upgrading or shutting down";
/// The refusal of an admission once the reply worker could not start or died.
pub(crate) const REPLIES_DOWN: &str = "the reply queue is not running";
/// A claimed reply's delivery never started: the worker failed before the handoff.
const CLAIM_LOST: &str = "the reply worker failed before the delivery started";

/// The queue's bounds (`Config::reply_wait`, `reply_idle`, `reply_settle`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Bounds {
    pub wait: Duration,
    pub idle: Duration,
    pub settle: Duration,
}

/// What a reply types and holds, kept for every attempt until its final state.
pub(crate) struct Payload {
    pub typing: Typing,
    pub handled: Option<Uuid>,
    /// Its files' hold (kept out of the drop sweep), released at its final state.
    pub hold: Option<Box<dyn Send>>,
    pub expect: Expect,
}

/// What the agent's composer shows when it holds a reply: its text (squashed, compared
/// whole), how many files it has, and the collapsed paste the agent shows for its text
/// instead (squashed; `None`: no agent known, or text that itself looks like one).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Expect {
    text: String,
    files: usize,
    chips: Vec<String>,
}

/// Whether `c` combines with the character before it, so a terminal cell holding that
/// character may lose it: combining marks, variation selectors, joiners and other zero-width
/// format characters, emoji modifiers and tag characters (fine-windows-replies B4: a screen
/// model keeps a cell's base character but may drop what combines with it).
fn combines(c: char) -> bool {
    matches!(c as u32,
            0x0300..=0x036F      // combining diacritical marks
            | 0x0483..=0x0489    // Cyrillic combining
            | 0x0591..=0x05BD | 0x05BF | 0x05C1..=0x05C2 | 0x05C4..=0x05C5 | 0x05C7
            | 0x0610..=0x061A | 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06DC | 0x06DF..=0x06E4
            | 0x0900..=0x0903 | 0x093A..=0x094F | 0x0951..=0x0957 | 0x0962..=0x0963
            | 0x0E31 | 0x0E34..=0x0E3A | 0x0E47..=0x0E4E
            | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF  // combining extended and supplement
            | 0x200B..=0x200F    // zero width space, non-joiner, joiner, marks
            | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F
            | 0x20D0..=0x20FF    // combining marks for symbols (keycap)
            | 0x3099..=0x309A
            | 0xFE00..=0xFE0F    // variation selectors
            | 0xFE20..=0xFE2F    // combining half marks
            | 0xFEFF
            | 0x1F3FB..=0x1F3FF  // emoji skin tone modifiers
            | 0xE0000..=0xE007F  // tags
            | 0xE0100..=0xE01EF) // variation selectors supplement
}

/// `s` without what a cell may lose: whitespace (a composer wraps and indents what was
/// typed, and drops the space typed after an `@` word), and what combines ([`combines`]) with
/// a character before it that is not whitespace: only there can a cell lose it. One standing
/// alone (at the start, after a space) is drawn in a cell of its own and is kept (Sol's
/// second review). The one normalisation for a reply's text, its collapsed paste's guard and
/// the composer's input.
fn squash(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev: Option<char> = None;
    for c in s.chars() {
        let lost = c.is_whitespace() || (combines(c) && prev.is_some_and(|p| !p.is_whitespace()));
        if !lost {
            out.push(c);
        }
        prev = Some(c);
    }
    out
}

/// How many line breaks `text` has (`\r\n`, `\r` or `\n`, each one).
fn line_breaks(text: &str) -> usize {
    text.replace("\r\n", "\n").matches(['\n', '\r']).count()
}

/// The collapsed paste `agent` shows for `text` (squashed): Claude Code's
/// `[Pasted text #<n> +<line breaks> lines]` for any paste number `n` is matched by
/// [`Expect::chip_shown`]; here its fixed part. Codex's `[Pasted Content <chars> chars]`,
/// counted with and without its line endings normalised. `text` is what the paste carries
/// (`terminal::pasted_text`: with the space typed after a final `@` word, which Codex
/// counts). Nothing for text that has a chip's start in it as the composer is compared
/// ([`squash`]ed: `[ Pasted` too): a redraw of such a text could look like one.
fn chips_of(agent: Option<ChatAgent>, text: &str) -> Vec<String> {
    if squash(text).contains("[Pasted") {
        return Vec::new();
    }
    match agent {
        // Claude Code 2.1.337: `[Pasted text #1]` for one line (recorded on Linux, S13),
        // `[Pasted text #1 +3 lines]` for three line breaks. The part after the number.
        Some(ChatAgent::Claude) => vec![match line_breaks(text) {
            0 => "#]".to_string(),
            n => format!("#+{n}lines]"),
        }],
        Some(ChatAgent::Codex) => {
            let n = text.chars().count();
            let crlf = text.matches("\r\n").count();
            let mut v = vec![format!("[PastedContent{n}chars]")];
            if crlf > 0 {
                v.push(format!("[PastedContent{}chars]", n - crlf));
            }
            v
        }
        _ => Vec::new(),
    }
}

impl Expect {
    pub fn of(text: Option<&str>, files: usize, agent: Option<ChatAgent>) -> Expect {
        let raw = text.unwrap_or_default();
        Expect {
            text: squash(raw),
            files,
            chips: if raw.is_empty() {
                Vec::new()
            } else {
                chips_of(agent, &super::terminal::pasted_text(raw))
            },
        }
    }

    /// Whether `s` (squashed) is exactly this reply's collapsed paste, in its agent's syntax
    /// with this reply's count: Claude Code's `[Pastedtext#<n>+<k>lines]` (any paste number),
    /// Codex's `[PastedContent<k>chars]`.
    fn chip_is(&self, s: &str) -> bool {
        self.chips.iter().any(|c| {
            if let Some(tail) = c.strip_prefix('#') {
                s.strip_prefix("[Pastedtext#").is_some_and(|r| {
                    let digits = r.bytes().take_while(u8::is_ascii_digit).count();
                    digits > 0 && &r[digits..] == tail
                })
            } else {
                s == c
            }
        })
    }

    /// Whether `s` (squashed) ends with this reply's collapsed paste.
    fn ends_with_chip(&self, s: &str) -> bool {
        s.rfind('[').is_some_and(|i| self.chip_is(&s[i..]))
    }

    /// Whether composer text `input` ([`Look::input`], the prompt mark and placeholder
    /// removed) is this reply. Text alone: the whole input is the reply's text, or (typed
    /// into an empty composer, `base_empty`) one collapsed paste. With files: typed into an
    /// empty composer, and the input ends with the text (or its collapsed paste). `partial`
    /// (a paste stopped part way): typed into an empty composer, anything at all. Never an
    /// empty input; never a prefix or a part of the text.
    fn shown_by(&self, input: &str, base_empty: bool, partial: bool) -> bool {
        let s = squash(input);
        if s.is_empty() {
            return false;
        }
        if partial {
            return base_empty;
        }
        if self.files == 0 {
            return s == self.text || (base_empty && self.chip_is(&s));
        }
        base_empty && (self.text.is_empty() || s.ends_with(&self.text) || self.ends_with_chip(&s))
    }
}

/// What one delivery's composer showed, gathered wherever the screen is read while the
/// delivery's guard exists: at every screen update (`Terminal::feed_screen`), right before
/// its first write and its Enter, and at each look of the queue. Each sighting carries the
/// reply screen revision it was read at (`Terminal::reply_rev`); an older one than the last
/// is ignored, so a look read before an update never undoes what the update showed.
#[derive(Debug)]
pub(crate) struct Evidence {
    expect: Expect,
    seen: Mutex<Sightings>,
}

#[derive(Debug, Default, Clone)]
struct Sightings {
    /// Whether the composer was empty right before the first write; `None` before it.
    base_empty: Option<bool>,
    last_rev: u64,
    /// The composer showed the reply ([`Expect::shown_by`]); then, at the revision given,
    /// it was empty.
    shown: bool,
    taken: Option<u64>,
    /// The same for a stopped paste: anything at all typed into an empty composer.
    shown_any: bool,
    taken_any: Option<u64>,
}

impl Evidence {
    pub fn new(expect: Expect) -> Evidence {
        Evidence {
            expect,
            seen: Mutex::default(),
        }
    }

    fn sightings(&self) -> MutexGuard<'_, Sightings> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The composer right before the first write (`None`: not readable).
    pub fn before(&self, input: Option<&str>) {
        self.sightings().base_empty = Some(input == Some(""));
    }

    /// The composer at reply screen revision `rev`, after a byte of the reply was written.
    pub fn see(&self, input: Option<&str>, rev: u64) {
        let mut e = self.sightings();
        if rev < e.last_rev {
            return;
        }
        e.last_rev = rev;
        let (Some(input), Some(base_empty)) = (input, e.base_empty) else {
            // Not readable (not recognised, clipped): no evidence either way.
            return;
        };
        if squash(input).is_empty() {
            if e.shown && e.taken.is_none() {
                e.taken = Some(rev);
            }
            if e.shown_any && e.taken_any.is_none() {
                e.taken_any = Some(rev);
            }
            return;
        }
        if self.expect.shown_by(input, base_empty, false) {
            e.shown = true;
            e.taken = None;
        }
        if base_empty {
            e.shown_any = true;
            e.taken_any = None;
        }
    }

    /// Whether composer text `input` (read now) shows the whole reply ([`Expect::shown_by`],
    /// against the composer as it was right before the first write): Enter's evidence
    /// (fine-windows-replies A3). Not readable, or nothing written yet: no.
    pub fn shows(&self, input: Option<&str>) -> bool {
        let base_empty = self.sightings().base_empty;
        match (input, base_empty) {
            (Some(input), Some(base_empty)) => self.expect.shown_by(input, base_empty, false),
            _ => false,
        }
    }

    /// The revision the composer went empty at after showing the reply (`partial`: after
    /// showing anything), if it did.
    fn taken(&self, partial: bool) -> Option<u64> {
        let e = self.sightings();
        if partial {
            e.taken_any
        } else {
            e.taken
        }
    }
}

/// The guard before the next reply of a run is typed.
#[derive(Debug)]
pub(crate) enum Consumed {
    /// Evidence the agent took the last reply: the composer was seen holding it after its
    /// paste, then empty (its [`Evidence`]), and a settled look of the same run reads it
    /// empty at that revision or later. *Taken* means handed to the agent's harness: after
    /// Enter the recognised composer reads empty at any screen update, its placeholder too,
    /// while the agent works and shows its queue (Claude Code's queued message and `Press up
    /// to edit queued messages`, Codex's `↳` rows; `*-midturn-queued*` fixtures). It never
    /// waits for the model to read it. A message the agent puts back into the composer (Up)
    /// shows there again, and the next reply waits. A screen revision, a redraw or a resize alone never
    /// counts; neither does a composer that cannot be read (not recognised, clipped,
    /// ambiguous). Without the evidence the next reply waits, until the idle rule or the
    /// wait bound returns it; the guard then becomes [`Consumed::Fresh`].
    Taken {
        run: u64,
        at: Arc<Attempt>,
        /// Its paste was stopped part way (`unconfirmed`).
        partial: bool,
    },
    /// The evidence never came and the replies behind it were returned (or none waited
    /// for `reply_idle` of known not-working): the next reply is typed only into a
    /// composer read empty on a settled screen (a leftover paste blocks it).
    Fresh { run: u64 },
}

impl Consumed {
    fn run(&self) -> u64 {
        match self {
            Consumed::Taken { run, .. } | Consumed::Fresh { run } => *run,
        }
    }

    /// Still waiting for the evidence of a reply typed (not yet [`Consumed::Fresh`]).
    fn pending(&self) -> bool {
        matches!(self, Consumed::Taken { .. })
    }

    /// Given up on the evidence: the next reply needs an empty composer.
    fn give_up(&mut self) {
        if self.pending() {
            *self = Consumed::Fresh { run: self.run() };
        }
    }

    /// One look at the run: whether the guard is satisfied (`settled`: the screen settled).
    fn observe(&self, look: &Look, settled: bool) -> bool {
        let empty = settled && look.input.as_deref() == Some("");
        match self {
            Consumed::Taken { at, partial, .. } => {
                at.evidence.see(look.input.as_deref(), look.rev);
                empty && at.evidence.taken(*partial).is_some_and(|r| look.rev >= r)
            }
            Consumed::Fresh { .. } => empty,
        }
    }
}

/// Why the head reply of a queue is not started at a look (Lesani/xshell#169 diagnostics:
/// logged when it changes, never per look; nothing decides on it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Why {
    /// The Terminal's readiness is later ([`WaitReason`]).
    Screen(WaitReason),
    /// Input is queued that the input thread has not written yet.
    InputQueued,
    /// Output was read that the screen model has not taken yet.
    OutputUnfed,
    /// What the reply depends on (the reply key), or the input, changed less than
    /// `reply_settle` ago.
    NotSettled,
    /// The guard ([`Consumed`]) has no evidence the agent took the last reply typed.
    GuardPending,
    /// The Daemon is frozen or the Terminal is being relaunched.
    Paused,
}

impl std::fmt::Display for Why {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Why::Screen(w) => write!(f, "screen: {}", w.name()),
            Why::InputQueued => f.write_str("input-queued"),
            Why::OutputUnfed => f.write_str("output-unfed"),
            Why::NotSettled => f.write_str("reply-key-churn"),
            Why::GuardPending => f.write_str("guard-pending"),
            Why::Paused => f.write_str("paused"),
        }
    }
}

/// The Agent Status as the log names it.
fn status_name(working: Option<bool>) -> &'static str {
    match working {
        Some(true) => "working",
        Some(false) => "not working",
        None => "unknown",
    }
}

/// What the worker last logged of a queue's head: the reply, its reason, the reply revision
/// at its first look and the reason changes so far.
#[derive(Debug, Clone)]
struct Waiting {
    reply: Uuid,
    why: Option<Why>,
    rev: u64,
    changes: u32,
}

impl Waiting {
    /// Record the head `reply`'s reason at a look (`None`: none, it is started now): the
    /// log line when the reason changed (a new head counts as a change).
    fn note(
        slot: &mut Option<Waiting>,
        terminal: Uuid,
        reply: Uuid,
        why: Option<Why>,
        look: &Look,
    ) -> Option<String> {
        let fresh = slot.as_ref().is_none_or(|w| w.reply != reply);
        if fresh {
            *slot = Some(Waiting {
                reply,
                why: None,
                rev: look.rev,
                changes: 0,
            });
        }
        let w = slot.as_mut().expect("set");
        if w.why == why && !fresh {
            return None;
        }
        w.why = why;
        let why = why?;
        w.changes += 1;
        Some(format!(
            "terminal {terminal}: reply {reply} waits: {why} (agent {})",
            status_name(look.working)
        ))
    }

    /// The log line of the head's claim (the delivery starts now), and the record cleared.
    fn claimed(
        slot: &mut Option<Waiting>,
        terminal: Uuid,
        reply: Uuid,
        attempt: u64,
        queued_for: Duration,
        look: &Look,
    ) -> String {
        let w = slot.take().filter(|w| w.reply == reply);
        let (moved, changes) = w.map_or((0, 0), |w| (look.rev.saturating_sub(w.rev), w.changes));
        format!(
            "terminal {terminal}: reply {reply} attempt {attempt} claimed after {} ms queued (agent {}; {changes} wait reasons, reply revision moved {moved} times)",
            queued_for.as_millis(),
            status_name(look.working)
        )
    }
}

/// Log lines made under the queue lock, written once it is released: declared before the
/// lock's guard, dropped after it.
#[derive(Default)]
struct Lines(Vec<String>);

impl Drop for Lines {
    fn drop(&mut self) {
        for l in self.0.drain(..) {
            crate::log!("INFO", "{l}");
        }
    }
}

/// The log line of a reply's final state (`None` for a state that is not final).
fn final_line(terminal: Uuid, reply: Uuid, state: &ReplyState) -> Option<String> {
    let what = match state {
        ReplyState::Sent => "sent".to_string(),
        ReplyState::Unconfirmed => "unconfirmed".to_string(),
        ReplyState::Returned { reason } => format!("returned ({reason:?})"),
        _ => return None,
    };
    Some(format!("terminal {terminal}: reply {reply} {what}"))
}

struct Item {
    reply: Uuid,
    payload: Payload,
    expires: Instant,
    /// Handed to the Terminal's input (`typing`); only the worker sets it.
    typing: bool,
    attempt: u64,
    /// The Terminal's prompt epoch at its admission: a later one returns it (`needs-you`).
    epoch: u64,
    /// Its hold on the Terminal's reply watch, from before its admission's checks.
    _watch: Option<WatchHold>,
}

#[derive(Default)]
struct TermQueue {
    items: VecDeque<Item>,
    /// Final states, newest last: at most [`LEDGER_MAX`], for [`LEDGER_AGE`].
    ledger: VecDeque<(Uuid, ReplyState, Instant)>,
    next_check: Option<Instant>,
    /// Since when the agent was known not working with no settled composer.
    idle_since: Option<Instant>,
    /// The Agent Status stamp last looked at: the idle clock restarts when it changes.
    status_stamp: Option<u64>,
    /// The pause epoch last looked at ([`Look::pause`]): likewise.
    pause: Option<u64>,
    consumed: Option<Consumed>,
    /// The run last looked at.
    run: Option<u64>,
    /// Mobiles see this Terminal (`role::sees`, fixed for its life).
    mobile: bool,
    /// Closed: the queue goes once its typing reply settles.
    closed: bool,
    /// Why its head waits, as last logged.
    why: Option<Waiting>,
    /// Admitted replies whose answer is not out yet, and their events meanwhile.
    unannounced: HashMap<Uuid, Vec<ReplyState>>,
}

impl TermQueue {
    fn waiting(&self) -> bool {
        self.items.iter().any(|i| !i.typing)
    }

    /// Whether the worker looks at it: a reply waits, or (nothing being typed) the guard
    /// still waits for its evidence, so it is given up after the idle rule.
    fn looked_at(&self) -> bool {
        !self.typing() && (self.waiting() || self.consumed.as_ref().is_some_and(Consumed::pending))
    }

    fn typing(&self) -> bool {
        self.items.iter().any(|i| i.typing)
    }

    fn prune(&mut self, now: Instant) {
        while self
            .ledger
            .front()
            .is_some_and(|(_, _, at)| now.saturating_duration_since(*at) > LEDGER_AGE)
        {
            self.ledger.pop_front();
        }
    }

    fn state_of(&mut self, reply: Uuid, now: Instant) -> Option<ReplyState> {
        if let Some(i) = self.items.iter().find(|i| i.reply == reply) {
            return Some(if i.typing {
                ReplyState::Typing
            } else {
                ReplyState::Queued
            });
        }
        self.prune(now);
        self.ledger
            .iter()
            .rev()
            .find(|(r, _, _)| *r == reply)
            .map(|(_, s, _)| s.clone())
    }
}

/// One `term.submit-state` to send.
type Event = (Uuid, Uuid, ReplyState, bool);

#[derive(Default)]
struct State {
    terms: HashMap<Uuid, TermQueue>,
    events: Vec<Event>,
    stop: bool,
    /// The worker could not start or died: admissions are refused.
    dead: bool,
    /// The worker is gone: events are sent by whoever makes them.
    worker_done: bool,
}

impl State {
    /// Record `reply`'s new `state` as an event, held while its answer is not out.
    fn event(&mut self, terminal: Uuid, reply: Uuid, state: ReplyState) {
        let Some(q) = self.terms.get_mut(&terminal) else {
            return;
        };
        if let Some(held) = q.unannounced.get_mut(&reply) {
            held.push(state);
        } else {
            self.events.push((terminal, reply, state, q.mobile));
        }
    }

    /// Take back `reply`'s last event if it is `state` and not sent yet.
    fn retract(&mut self, terminal: Uuid, reply: Uuid, state: &ReplyState) {
        if let Some(held) = self
            .terms
            .get_mut(&terminal)
            .and_then(|q| q.unannounced.get_mut(&reply))
        {
            if held.last() == Some(state) {
                held.pop();
            }
            return;
        }
        if let Some(n) = self
            .events
            .iter()
            .rposition(|(t, r, _, _)| *t == terminal && *r == reply)
        {
            if &self.events[n].2 == state {
                self.events.remove(n);
            }
        }
    }

    /// Give `item` its final `state`: into the ledger, an event; its hold into `drop`.
    fn finish(
        &mut self,
        terminal: Uuid,
        item: Item,
        state: ReplyState,
        now: Instant,
        drop: &mut Vec<Box<dyn Send>>,
    ) {
        if let Some(q) = self.terms.get_mut(&terminal) {
            q.ledger.push_back((item.reply, state.clone(), now));
            while q.ledger.len() > LEDGER_MAX {
                q.ledger.pop_front();
            }
        }
        if let Some(h) = item.payload.hold {
            drop.push(h);
        }
        self.event(terminal, item.reply, state);
    }

    /// Return every reply of `terminal` not being typed, with `reason`.
    fn return_waiting(
        &mut self,
        terminal: Uuid,
        reason: ReturnReason,
        now: Instant,
        drop: &mut Vec<Box<dyn Send>>,
    ) {
        let Some(q) = self.terms.get_mut(&terminal) else {
            return;
        };
        let (typing, waiting): (VecDeque<Item>, VecDeque<Item>) = std::mem::take(&mut q.items)
            .into_iter()
            .partition(|i| i.typing);
        q.items = typing;
        q.idle_since = None;
        for item in waiting {
            self.finish(terminal, item, ReplyState::Returned { reason }, now, drop);
        }
    }

    /// Return the replies of `terminal` not being typed that `which` picks, with `reason`.
    fn return_where(
        &mut self,
        terminal: Uuid,
        which: impl Fn(&Item) -> bool,
        reason: ReturnReason,
        now: Instant,
        drop: &mut Vec<Box<dyn Send>>,
    ) {
        let Some(q) = self.terms.get_mut(&terminal) else {
            return;
        };
        let (gone, kept): (VecDeque<Item>, VecDeque<Item>) = std::mem::take(&mut q.items)
            .into_iter()
            .partition(|i| !i.typing && which(i));
        q.items = kept;
        for item in gone {
            self.finish(terminal, item, ReplyState::Returned { reason }, now, drop);
        }
    }

    /// Forget a closed queue once nothing is typed any more and every event of it is out
    /// (an admission answer still to come holds its events).
    fn tidy(&mut self, terminal: Uuid) {
        if self
            .terms
            .get(&terminal)
            .is_some_and(|q| q.closed && q.items.is_empty() && q.unannounced.is_empty())
        {
            self.terms.remove(&terminal);
        }
    }
}

/// What the worker does with Terminals: looks, deliveries, events. Production:
/// [`DaemonHost`]; the unit tests' fake Terminals elsewhere.
pub(crate) trait Host: Send + Sync {
    /// The listed Terminal's state for its queue; `None` when none is listed.
    fn look(&self, terminal: Uuid) -> Option<Look>;
    /// Start typing a reply into the listed Terminal ([`Terminal::start_delivery`]), only
    /// if it is the run of `at.basis` (else [`CHANGED`]): `Err` (the reason, nothing
    /// written, `done` never called) or `done` gets the outcome.
    fn start(
        &self,
        terminal: Uuid,
        payload: (&Typing, Option<Uuid>),
        at: Arc<Attempt>,
        done: SubmitDone,
    ) -> Result<(), String>;
    /// What a delivery that read no VT input means ([`super::reply_gate::ReplyGate`]).
    fn no_vt_input(&self, terminal: Uuid) -> Readiness;
    /// Send `state` of `reply` to the Mobiles that see `terminal` (`mobile`).
    fn emit(&self, terminal: Uuid, reply: Uuid, state: &ReplyState, mobile: bool);
    /// Whether the Daemon is frozen (an update or a stop): no delivery starts.
    fn frozen(&self) -> bool;
    /// Test points.
    fn point(&self, _terminal: Uuid, _p: TestPoint) {}
    /// Whether what it serves is gone (a Daemon dropped without its stop): the worker ends.
    fn gone(&self) -> bool {
        false
    }
}

/// The longest the worker sleeps without a deadline: it then checks [`Host::gone`].
const IDLE_WAKE: Duration = Duration::from_secs(5);

struct Inner {
    bounds: Bounds,
    state: Mutex<State>,
    cv: Condvar,
    poked: AtomicBool,
    host: OnceLock<Arc<dyn Host>>,
}

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The reply queues and their worker.
pub(crate) struct Replies {
    inner: Arc<Inner>,
    worker: Mutex<Option<JoinHandle<()>>>,
    /// Admissions one at a time: the dedup lookup and the depth bound hold across them.
    admission: Mutex<()>,
}

impl Replies {
    pub fn new(bounds: Bounds) -> Replies {
        Replies {
            inner: Arc::new(Inner {
                bounds,
                state: Mutex::new(State::default()),
                cv: Condvar::new(),
                poked: AtomicBool::new(false),
                host: OnceLock::new(),
            }),
            worker: Mutex::new(None),
            admission: Mutex::new(()),
        }
    }

    /// Serves `d` from now on.
    pub fn bind(&self, d: Weak<Daemon>) {
        self.bind_host(Arc::new(DaemonHost(d)));
    }

    /// Serves `host` from now on: starts the worker. A worker that cannot start leaves
    /// every admission refused ([`REPLIES_DOWN`]).
    pub fn bind_host(&self, host: Arc<dyn Host>) {
        if self.inner.host.set(host).is_err() {
            return;
        }
        let inner = self.inner.clone();
        match std::thread::Builder::new()
            .name("replies".into())
            .spawn(move || inner.run())
        {
            Ok(h) => *self.worker.lock().unwrap_or_else(|e| e.into_inner()) = Some(h),
            Err(e) => {
                crate::log!("ERROR", "cannot start the reply worker: {e}");
                let mut st = lock(&self.inner.state);
                st.dead = true;
                st.worker_done = true;
            }
        }
    }

    /// `term.submit` for `t` (listed and visible to the sender): the answer goes to `answer`,
    /// always before any event of the reply. `check` validates the payload (text and files,
    /// holding the files) after the dedup lookup.
    pub fn submit(
        &self,
        d: &Arc<Daemon>,
        t: &Arc<Terminal>,
        reply: Uuid,
        mobile: bool,
        check: impl FnOnce() -> Result<Payload, String>,
        answer: impl FnOnce(Result<ReplyState, String>),
    ) {
        let _one = self.admission.lock().unwrap_or_else(|e| e.into_inner());
        // A known id: its state, nothing typed, nothing checked.
        if let Some(s) = self.known(t.id, reply) {
            answer(Ok(s));
            return;
        }
        // Before the checks: the Terminal seen needing you from here on returns the reply,
        // also when the checks below did not see it (it came and went, or it comes before
        // the reply is in its queue).
        // The screen is watched for a prompt from here (and in a Relaunch's replacement),
        // until the reply's final state.
        let watch = t.reply_watch_hold();
        let epoch = t.prompt_epoch();
        let r = check().and_then(|p| {
            t.admit_checks(d)?;
            match t.readiness(d) {
                Readiness::Never(ReturnReason::NeedsYou) => Err(SUBMIT_NEEDS_YOU.to_string()),
                Readiness::Never(ReturnReason::Ended) => Err("terminal has exited".to_string()),
                Readiness::Never(ReturnReason::Stuck) => Err(SUBMIT_STUCK.to_string()),
                Readiness::Never(_) => Err(SUBMIT_NO_VT_INPUT.to_string()),
                Readiness::Now | Readiness::Later(_) => Ok(p),
            }
        });
        let p = match r {
            Ok(p) => p,
            Err(e) => return answer(Err(e)),
        };
        d.test_point(t.id, TestPoint::ReplyChecked);
        // Committed against the Terminal's life: it is still listed under its UUID, under
        // the registry lock, which a Close holds while it unlists it and returns its queue.
        // A queue is never made again for a closed Terminal.
        let r = {
            let reg = d.reg.lock().unwrap();
            if reg.terminals.contains_key(&t.id) {
                self.inner
                    .insert(t.id, reply, p, mobile, epoch, Some(watch))
            } else {
                Err(Box::new(("terminal has exited".to_string(), p)))
            }
        };
        d.test_point(t.id, TestPoint::ReplyQueued);
        match r {
            Ok(()) => {
                answer(Ok(ReplyState::Queued));
                self.inner.announce(t.id, reply);
            }
            // Its files' hold is released here, outside every lock.
            Err(refused) => {
                let (e, p) = *refused;
                drop(p);
                answer(Err(e))
            }
        }
    }

    /// The state of `reply` to `terminal`, if known.
    pub fn known(&self, terminal: Uuid, reply: Uuid) -> Option<ReplyState> {
        let mut st = lock(&self.inner.state);
        st.terms
            .get_mut(&terminal)
            .and_then(|q| q.state_of(reply, Instant::now()))
    }

    /// `term.submit-status`: each reply's state, `unknown` when not known.
    pub fn status(&self, terminal: Uuid, replies: &[Uuid]) -> Vec<ReplyStatusEntry> {
        let mut st = lock(&self.inner.state);
        let now = Instant::now();
        let mut q = st.terms.get_mut(&terminal);
        replies
            .iter()
            .map(|&reply| ReplyStatusEntry {
                reply,
                state: q
                    .as_deref_mut()
                    .and_then(|q| q.state_of(reply, now))
                    .unwrap_or(ReplyState::Unknown),
            })
            .collect()
    }

    /// `term.submit-cancel`: take `reply` back if it is queued; its state after the call.
    pub fn cancel(&self, terminal: Uuid, reply: Uuid) -> ReplyState {
        self.inner.cancel(terminal, reply)
    }

    /// The Daemon's output from `terminal` changed its screen: look again soon. Cheap, no
    /// lock: called by the reader for every chunk while a reply waits.
    pub fn poke(&self) {
        if !self.inner.poked.swap(true, Ordering::SeqCst) {
            // Once per wake, under the queue lock: the worker is either before its look at
            // `poked` or asleep on the condvar, so the notification is never lost.
            drop(lock(&self.inner.state));
            self.inner.cv.notify_all();
        }
    }

    /// Something about `terminal` changed (its status, life, a Relaunch, a thaw): look again
    /// now.
    pub fn kick(&self, terminal: Uuid) {
        self.inner.kick(terminal);
    }

    /// Every queue: look again now (a thaw).
    pub fn kick_all(&self) {
        let mut st = lock(&self.inner.state);
        let now = Instant::now();
        for q in st.terms.values_mut() {
            q.next_check = Some(now);
        }
        drop(st);
        self.inner.cv.notify_all();
    }

    /// `terminal` began needing you (status needs-you, a prompt current): every reply that
    /// waits is returned, also if the prompt is gone by the next look.
    pub fn needs_you(&self, terminal: Uuid) {
        self.inner.end_waiting(terminal, ReturnReason::NeedsYou);
    }

    /// `terminal` left the list (closed): every waiting reply is returned `ended`; a reply
    /// being typed settles first; then the queue and its ledger go.
    pub fn closed(&self, terminal: Uuid) {
        let mut drop = Vec::new();
        {
            let mut st = lock(&self.inner.state);
            if let Some(q) = st.terms.get_mut(&terminal) {
                q.closed = true;
            }
            st.return_waiting(terminal, ReturnReason::Ended, Instant::now(), &mut drop);
            st.tidy(terminal);
        }
        self.inner.cv.notify_all();
    }

    /// The Daemon stops: every waiting reply is returned `stopping` (sent before this
    /// returns, best effort), and the worker ends. Admissions are refused from now on.
    pub fn stop(&self) {
        let mut drop = Vec::new();
        {
            let mut st = lock(&self.inner.state);
            st.stop = true;
            let now = Instant::now();
            let ids: Vec<Uuid> = st.terms.keys().copied().collect();
            for id in ids {
                st.return_waiting(id, ReturnReason::Stopping, now, &mut drop);
            }
        }
        self.inner.cv.notify_all();
        let worker = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = worker {
            let _ = h.join();
        }
        // A reply being typed settles without the worker (`Inner::finished`).
    }

    /// Test hook: how many replies wait for `terminal` (queued or being typed).
    pub fn waiting(&self, terminal: Uuid) -> usize {
        lock(&self.inner.state)
            .terms
            .get(&terminal)
            .map_or(0, |q| q.items.len())
    }
}

impl Inner {
    fn host(&self) -> Option<&Arc<dyn Host>> {
        self.host.get()
    }

    /// Queue `reply` (admission checked), unannounced: its events wait for
    /// [`Inner::announce`].
    fn insert(
        &self,
        terminal: Uuid,
        reply: Uuid,
        p: Payload,
        mobile: bool,
        epoch: u64,
        watch: Option<WatchHold>,
    ) -> Result<(), Box<(String, Payload)>> {
        let mut st = lock(&self.state);
        if st.stop {
            return Err(Box::new((STOPPING.into(), p)));
        }
        if st.dead {
            return Err(Box::new((REPLIES_DOWN.into(), p)));
        }
        let q = st.terms.entry(terminal).or_default();
        if q.items.len() >= SUBMIT_QUEUE_MAX {
            return Err(Box::new((SUBMIT_QUEUE_FULL.into(), p)));
        }
        let now = Instant::now();
        q.mobile = mobile;
        q.closed = false;
        q.unannounced.insert(reply, Vec::new());
        q.items.push_back(Item {
            reply,
            payload: p,
            expires: now + self.bounds.wait,
            typing: false,
            attempt: 0,
            epoch,
            _watch: watch,
        });
        Ok(())
    }

    /// The answer to `reply` is out: its events may follow, and the worker looks.
    fn announce(&self, terminal: Uuid, reply: Uuid) {
        let mut st = lock(&self.state);
        let mobile;
        let held = match st.terms.get_mut(&terminal) {
            Some(q) => {
                mobile = q.mobile;
                q.next_check = Some(Instant::now());
                q.unannounced.remove(&reply).unwrap_or_default()
            }
            None => return,
        };
        st.events
            .extend(held.into_iter().map(|s| (terminal, reply, s, mobile)));
        st.tidy(terminal);
        // No worker to send them: sent from here (a stop or a death settled the reply
        // before its answer was out).
        let events = if st.worker_done {
            std::mem::take(&mut st.events)
        } else {
            Vec::new()
        };
        drop(st);
        self.send(events);
        self.cv.notify_all();
    }

    fn kick(&self, terminal: Uuid) {
        let mut st = lock(&self.state);
        let Some(q) = st.terms.get_mut(&terminal) else {
            return;
        };
        q.next_check = Some(Instant::now());
        drop(st);
        self.cv.notify_all();
    }

    fn end_waiting(&self, terminal: Uuid, reason: ReturnReason) {
        let mut drop = Vec::new();
        {
            let mut st = lock(&self.state);
            if !st.terms.get(&terminal).is_some_and(TermQueue::waiting) {
                return;
            }
            st.return_waiting(terminal, reason, Instant::now(), &mut drop);
        }
        self.cv.notify_all();
    }

    fn cancel(&self, terminal: Uuid, reply: Uuid) -> ReplyState {
        let mut drop = Vec::new();
        let now = Instant::now();
        let s = {
            let mut st = lock(&self.state);
            let Some(q) = st.terms.get_mut(&terminal) else {
                return ReplyState::Unknown;
            };
            match q.items.iter().position(|i| i.reply == reply) {
                Some(n) if !q.items[n].typing => {
                    let item = q.items.remove(n).expect("present");
                    if q.items.is_empty() {
                        q.idle_since = None;
                    }
                    let s = ReplyState::Returned {
                        reason: ReturnReason::Cancelled,
                    };
                    st.finish(terminal, item, s.clone(), now, &mut drop);
                    s
                }
                Some(_) => ReplyState::Typing,
                None => q.state_of(reply, now).unwrap_or(ReplyState::Unknown),
            }
        };
        self.cv.notify_all();
        s
    }

    /// The worker: wait for what is due, send the events, look at the due Terminals.
    fn run(self: Arc<Self>) {
        let Some(host) = self.host().cloned() else {
            return;
        };
        // However the worker ends (its stop, its Daemon gone, a panic), what it leaves is
        // settled: [`Inner::worker_ended`].
        let _exit = WorkerExit(self.clone());
        loop {
            let (due, events, stop) = self.next();
            for (terminal, reply, state, mobile) in &events {
                if let Some(l) = final_line(*terminal, *reply, state) {
                    crate::log!("INFO", "{l}");
                }
                host.emit(*terminal, *reply, state, *mobile);
            }
            if stop || host.gone() {
                return;
            }
            for terminal in due {
                self.step(host.as_ref(), terminal);
            }
        }
    }

    /// The worker ended. From now on events are sent by whoever makes them. Unless it was
    /// stopped, it died: admissions are refused from now on, and the replies waiting are
    /// returned (`stuck`); a reply being typed settles when its delivery ends.
    fn worker_ended(&self, died: bool) {
        let mut drop = Vec::new();
        let events = {
            let mut st = lock(&self.state);
            st.worker_done = true;
            if died && !st.stop {
                st.dead = true;
                let now = Instant::now();
                let ids: Vec<Uuid> = st.terms.keys().copied().collect();
                for id in ids {
                    st.return_waiting(id, ReturnReason::Stuck, now, &mut drop);
                }
            }
            std::mem::take(&mut st.events)
        };
        if died {
            crate::log!("ERROR", "the reply worker ended; replies are refused");
        }
        self.send(events);
    }

    /// Send `events` from this thread (the worker is gone, or this is the worker).
    fn send(&self, events: Vec<Event>) {
        if let Some(h) = self.host() {
            for (terminal, reply, state, mobile) in &events {
                if let Some(l) = final_line(*terminal, *reply, state) {
                    crate::log!("INFO", "{l}");
                }
                h.emit(*terminal, *reply, state, *mobile);
            }
        }
    }

    /// Wait until a Terminal is due, an event is to be sent or the worker stops; expire the
    /// replies past the wait bound on the way.
    fn next(&self) -> (Vec<Uuid>, Vec<Event>, bool) {
        let mut st = lock(&self.state);
        loop {
            let now = Instant::now();
            if self.poked.swap(false, Ordering::SeqCst) {
                // The screen changed: a settled look is due a settle period from now.
                let soon = now + self.bounds.settle;
                for q in st.terms.values_mut().filter(|q| q.waiting()) {
                    q.next_check = Some(q.next_check.map_or(soon, |t| t.min(soon)));
                }
            }
            let mut drop = Vec::new();
            let expired: Vec<(Uuid, Uuid)> = st
                .terms
                .iter()
                .flat_map(|(t, q)| {
                    q.items
                        .iter()
                        .filter(|i| !i.typing && i.expires <= now)
                        .map(move |i| (*t, i.reply))
                })
                .collect();
            for (t, reply) in expired {
                let q = st.terms.get_mut(&t).expect("present");
                let n = q
                    .items
                    .iter()
                    .position(|i| i.reply == reply)
                    .expect("present");
                let item = q.items.remove(n).expect("present");
                if !q.waiting() {
                    // The replies behind a guard without its evidence are gone: given up.
                    if let Some(c) = q.consumed.as_mut() {
                        c.give_up();
                    }
                }
                st.finish(
                    t,
                    item,
                    ReplyState::Returned {
                        reason: ReturnReason::Expired,
                    },
                    now,
                    &mut drop,
                );
            }
            if !drop.is_empty() {
                // File holds are released outside the lock.
                std::mem::drop(st);
                std::mem::drop(drop);
                st = lock(&self.state);
                continue;
            }
            let events = std::mem::take(&mut st.events);
            if st.stop {
                return (Vec::new(), events, true);
            }
            let due: Vec<Uuid> = st
                .terms
                .iter()
                .filter(|(_, q)| q.looked_at() && q.next_check.is_none_or(|t| t <= now))
                .map(|(t, _)| *t)
                .collect();
            if !events.is_empty() || !due.is_empty() {
                return (due, events, false);
            }
            let wake = st
                .terms
                .values()
                .filter(|q| q.waiting() || q.looked_at())
                .flat_map(|q| {
                    let check = q.looked_at().then_some(q.next_check).flatten();
                    q.items
                        .iter()
                        .filter(|i| !i.typing)
                        .map(|i| i.expires)
                        .chain(check)
                })
                .min();
            let wait = wake.map_or(IDLE_WAKE, |t| {
                t.saturating_duration_since(now).min(IDLE_WAKE)
            });
            let (g, timeout) = self
                .cv
                .wait_timeout(st, wait)
                .unwrap_or_else(|e| e.into_inner());
            st = g;
            if timeout.timed_out() && wake.is_none() {
                // Nothing due: let the worker check whether its Daemon is still there.
                return (Vec::new(), Vec::new(), false);
            }
        }
    }

    /// Look at `terminal` (no lock held), then act on its queue: return, wait, or start its
    /// head.
    fn step(self: &Arc<Self>, host: &dyn Host, terminal: Uuid) {
        let look = host.look(terminal);
        let frozen = host.frozen();
        let now = Instant::now();
        let mut drop = Vec::new();
        // Written after the queue lock is released (dropped after `st`).
        let mut lines = Lines::default();
        let mut st = lock(&self.state);
        let Some(q) = st.terms.get_mut(&terminal) else {
            return;
        };
        if !q.looked_at() {
            return;
        }
        q.next_check = Some(now + LOOK_EVERY);
        let Some(look) = look else {
            q.consumed = None;
            st.return_waiting(terminal, ReturnReason::Ended, now, &mut drop);
            return;
        };
        if q.run != Some(look.run) {
            q.run = Some(look.run);
            q.idle_since = None;
        }
        // The idle clock restarts with every status change, also one that came and went
        // between two looks (a brief Working).
        if q.status_stamp != Some(look.status_stamp) {
            q.status_stamp = Some(look.status_stamp);
            q.idle_since = None;
        }
        // Likewise every pause and resume (a freeze, a thaw, a Relaunch begun or undone),
        // also both between two looks.
        if q.pause != Some(look.pause) {
            q.pause = Some(look.pause);
            q.idle_since = None;
        }
        if q.consumed.as_ref().is_some_and(|c| c.run() != look.run) {
            q.consumed = None;
        }
        // Seen needing you since their admission, however briefly (between two looks, or
        // between the admission's check and its queueing): returned.
        let epoch = look.prompt_epoch;
        if q.items.iter().any(|i| !i.typing && i.epoch < epoch) {
            st.return_where(
                terminal,
                |i| i.epoch < epoch,
                ReturnReason::NeedsYou,
                now,
                &mut drop,
            );
            if !st.terms.get(&terminal).is_some_and(TermQueue::looked_at) {
                return;
            }
        }
        let q = st.terms.get_mut(&terminal).expect("looked at");
        if let Readiness::Never(reason) = look.readiness {
            st.return_waiting(terminal, reason, now, &mut drop);
            return;
        }
        let settled = look
            .quiet_since
            .is_some_and(|quiet| now >= quiet + self.bounds.settle);
        // The evidence the last reply was taken is gathered at every look, and needed again
        // at every claim: it is kept until a byte of the next reply is written.
        let taken = q
            .consumed
            .as_mut()
            .is_none_or(|c| c.observe(&look, settled));
        if taken {
            // From here on the same as a fresh guard: an empty composer, settled.
            if let Some(c) = q.consumed.as_mut() {
                c.give_up();
            }
        }
        // The head's reason, logged when it changes (#169 diagnostics).
        let head = q.items.front().filter(|i| !i.typing).map(|i| i.reply);
        let why = if frozen || look.relaunching {
            Some(Why::Paused)
        } else {
            match look.readiness {
                Readiness::Never(_) => unreachable!("returned above"),
                Readiness::Later(_) => Some(Why::Screen(look.wait.unwrap_or(WaitReason::Gate))),
                Readiness::Now if look.quiet_since.is_none() => Some(if look.input_queued {
                    Why::InputQueued
                } else if look.output_unfed {
                    Why::OutputUnfed
                } else {
                    Why::NotSettled
                }),
                Readiness::Now if !settled => Some(Why::NotSettled),
                Readiness::Now if !taken => Some(Why::GuardPending),
                Readiness::Now => None,
            }
        };
        if let Some(reply) = head {
            if let Some(l) = Waiting::note(&mut q.why, terminal, reply, why, &look) {
                lines.0.push(l);
            }
        }
        if frozen || look.relaunching {
            // Paused: a thaw or the Relaunch's end kicks the queue; the idle clock starts
            // again after it.
            q.idle_since = None;
            return;
        }
        if !q.waiting() {
            // Only the guard: without its evidence for `reply_idle` of known not-working,
            // it is given up (the next reply then needs an empty composer).
            if look.working == Some(false) {
                let since = *q.idle_since.get_or_insert(now);
                if now >= since + self.bounds.idle {
                    q.idle_since = None;
                    if let Some(c) = q.consumed.as_mut() {
                        c.give_up();
                    }
                    return;
                }
                let at = since + self.bounds.idle;
                q.next_check = Some(q.next_check.map_or(at, |t| t.min(at)));
            } else {
                q.idle_since = None;
            }
            return;
        }
        let ready = match look.readiness {
            Readiness::Never(_) => unreachable!("returned above"),
            Readiness::Later(at) => {
                if let Some(at) = at {
                    q.next_check = Some(at.max(now + RETRY_MIN));
                }
                false
            }
            Readiness::Now if settled => taken,
            Readiness::Now => {
                let at = look.quiet_since.unwrap_or(now) + self.bounds.settle;
                q.next_check = Some(at.max(now + RETRY_MIN));
                false
            }
        };
        if !ready {
            // The idle rule: continuous, known not-working, no settled composer to type into
            // (or no evidence the last reply was taken).
            if look.working == Some(false) {
                let since = *q.idle_since.get_or_insert(now);
                if now >= since + self.bounds.idle {
                    // The guard goes with the replies it held back: a later reply is fresh.
                    if let Some(c) = q.consumed.as_mut() {
                        c.give_up();
                    }
                    st.return_waiting(terminal, ReturnReason::NotReady, now, &mut drop);
                    return;
                }
                let at = since + self.bounds.idle;
                q.next_check = Some(q.next_check.map_or(at, |t| t.min(at)));
            } else {
                q.idle_since = None;
            }
            return;
        }
        // Claim the head: only here does a reply leave `queued`.
        q.idle_since = None;
        let head = q.items.front_mut().expect("waiting");
        head.typing = true;
        head.attempt += 1;
        let (reply, attempt) = (head.reply, head.attempt);
        let typing = head.payload.typing.clone();
        let handled = head.payload.handled;
        let queued_for = now
            .saturating_duration_since(head.expires.checked_sub(self.bounds.wait).unwrap_or(now));
        // The first write needs this run, screen and input still (`Terminal::write_if_ready`).
        let at = Arc::new(Attempt::of(
            Basis {
                run: look.run,
                rev: look.rev,
                written: look.written,
                epoch: head.epoch,
            },
            head.payload.expect.clone(),
            reply,
            attempt,
        ));
        lines.0.push(Waiting::claimed(
            &mut q.why, terminal, reply, attempt, queued_for, &look,
        ));
        st.event(terminal, reply, ReplyState::Typing);
        std::mem::drop(st);
        // The claim is logged before the delivery's own lines.
        std::mem::drop(lines);
        // Until the input thread owns its completion, a panic here settles it.
        let mut claim = Claim {
            inner: self.clone(),
            terminal,
            reply,
            attempt,
            at: Some(at.clone()),
        };
        host.point(terminal, TestPoint::ReplyClaimed);
        let me = self.clone();
        let at2 = at.clone();
        let done: SubmitDone = Box::new(move |outcome| {
            me.finished(terminal, reply, attempt, &at2, outcome, false);
        });
        let started = host.start(terminal, (&typing, handled), at.clone(), done);
        claim.at = None;
        if let Err(e) = started {
            // Never handed over: as if it had not been claimed (its `typing` is taken back).
            self.finished(
                terminal,
                reply,
                attempt,
                &at,
                SubmitOutcome::NotTyped(e),
                true,
            );
        }
    }

    /// The outcome of attempt `attempt` (`at`) of `reply`. `unclaim`: the input thread never
    /// got it (the handoff was refused); its `typing` event is taken back, and a transient
    /// refusal leaves it `queued` without an event. Once the Daemon stops (or the worker
    /// died), nothing is put back: a reply that wrote nothing is returned (`stopping`, or
    /// `stuck`), one that wrote some is `unconfirmed`, as ever.
    fn finished(
        &self,
        terminal: Uuid,
        reply: Uuid,
        attempt: u64,
        at: &Arc<Attempt>,
        outcome: SubmitOutcome,
        unclaim: bool,
    ) {
        // A delivery that wrote nothing (its final states are logged where they are sent).
        if let SubmitOutcome::NotTyped(e) = &outcome {
            crate::log!(
                "INFO",
                "terminal {terminal}: reply {reply} attempt {attempt} wrote nothing: {e}"
            );
        }
        // Classified before the queue lock: the gate may read the Terminal.
        let no_vt = match &outcome {
            SubmitOutcome::NotTyped(e) if e == SUBMIT_NO_VT_INPUT => self
                .host()
                .map(|h| h.no_vt_input(terminal))
                .unwrap_or(Readiness::Never(ReturnReason::NoVtInput)),
            _ => Readiness::Now,
        };
        // The run written to: the delivery started only on it (`Host::start`).
        let run = at.basis.run;
        let now = Instant::now();
        let mut drop = Vec::new();
        let events = {
            let mut st = lock(&self.state);
            let ending = if st.stop {
                Some(ReturnReason::Stopping)
            } else if st.dead {
                Some(ReturnReason::Stuck)
            } else {
                None
            };
            let Some(q) = st.terms.get_mut(&terminal) else {
                return;
            };
            let Some(n) = q
                .items
                .iter()
                .position(|i| i.reply == reply && i.typing && i.attempt == attempt)
            else {
                return;
            };
            let closed = q.closed;
            if unclaim {
                st.retract(terminal, reply, &ReplyState::Typing);
            }
            let q = st.terms.get_mut(&terminal).expect("present");
            let requeue = |q: &mut TermQueue, after: Duration| {
                q.items[n].typing = false;
                q.next_check = Some(now + after.max(RETRY_MIN));
            };
            let returned = |r| ReplyState::Returned { reason: r };
            match outcome {
                SubmitOutcome::Typed => {
                    let item = q.items.remove(n).expect("present");
                    q.consumed = Some(Consumed::Taken {
                        run,
                        at: at.clone(),
                        partial: false,
                    });
                    q.next_check = Some(now);
                    st.finish(terminal, item, ReplyState::Sent, now, &mut drop);
                }
                SubmitOutcome::Unconfirmed => {
                    let item = q.items.remove(n).expect("present");
                    q.consumed = Some(Consumed::Taken {
                        run,
                        at: at.clone(),
                        partial: true,
                    });
                    st.finish(terminal, item, ReplyState::Unconfirmed, now, &mut drop);
                    // Its text may wait in the composer: nothing behind it is typed after it.
                    st.return_waiting(terminal, ReturnReason::NotReady, now, &mut drop);
                }
                SubmitOutcome::Withheld => {
                    // ADR-0023, review F8: pasted, Enter withheld because its sender lost
                    // the right. Nothing removes the text; replies of others behind it stay
                    // queued (they are typed only into an empty composer).
                    let item = q.items.remove(n).expect("present");
                    q.consumed = Some(Consumed::Taken {
                        run,
                        at: at.clone(),
                        partial: true,
                    });
                    crate::log!(
                        "WARN",
                        "reply {reply} to terminal {terminal}: pasted, Enter withheld (its \
                         sender lost its right); the text waits in the input box"
                    );
                    st.finish(terminal, item, ReplyState::Unconfirmed, now, &mut drop);
                }
                SubmitOutcome::NotTyped(_) if closed => {
                    let item = q.items.remove(n).expect("present");
                    st.finish(
                        terminal,
                        item,
                        returned(ReturnReason::Ended),
                        now,
                        &mut drop,
                    );
                }
                SubmitOutcome::NotTyped(_) if ending.is_some() => {
                    let r = ending.expect("ending");
                    let item = q.items.remove(n).expect("present");
                    st.finish(terminal, item, returned(r), now, &mut drop);
                    st.return_waiting(terminal, r, now, &mut drop);
                }
                SubmitOutcome::NotTyped(e) => {
                    let end = match e.as_str() {
                        // Nothing written: not ready yet, an update froze the Daemon (a thaw
                        // kicks the queue), or the screen, the input or the run changed since
                        // the look it was started on.
                        _ if e == NOT_YET || e == FROZEN || e == CHANGED => None,
                        "terminal has exited" => None,
                        "input backlog full" => {
                            requeue(q, BACKLOG_RETRY);
                            if !unclaim {
                                st.event(terminal, reply, ReplyState::Queued);
                            }
                            Some(None)
                        }
                        _ if e == SUBMIT_NEEDS_YOU => Some(Some(ReturnReason::NeedsYou)),
                        _ if e == super::terminal::REVOKED => Some(Some(ReturnReason::Cancelled)),
                        _ if e == SUBMIT_STUCK || e == SUBMIT_NO_NONBLOCK => {
                            Some(Some(ReturnReason::Stuck))
                        }
                        _ if e == SUBMIT_NO_VT_INPUT => match no_vt {
                            Readiness::Never(r) => Some(Some(r)),
                            Readiness::Later(at) => {
                                let after = at.map_or(self.bounds.settle, |t| {
                                    t.saturating_duration_since(now)
                                });
                                requeue(q, after);
                                if !unclaim {
                                    st.event(terminal, reply, ReplyState::Queued);
                                }
                                Some(None)
                            }
                            Readiness::Now => None,
                        },
                        _ => {
                            crate::log!(
                                "WARN",
                                "terminal {terminal}: reply {reply} not typed: {e}; returned"
                            );
                            Some(Some(ReturnReason::Stuck))
                        }
                    };
                    match end {
                        // Transient: back at the head, looked at again after a settle. The
                        // evidence an earlier reply was taken still holds: nothing was typed.
                        None => {
                            let q = st.terms.get_mut(&terminal).expect("present");
                            requeue(q, self.bounds.settle);
                            if !unclaim {
                                st.event(terminal, reply, ReplyState::Queued);
                            }
                        }
                        Some(None) => {}
                        // The sender of this one lost its right (ADR-0023): only it ends.
                        Some(Some(ReturnReason::Cancelled)) => {
                            let q = st.terms.get_mut(&terminal).expect("present");
                            let item = q.items.remove(n).expect("present");
                            st.finish(
                                terminal,
                                item,
                                returned(ReturnReason::Cancelled),
                                now,
                                &mut drop,
                            );
                        }
                        Some(Some(ReturnReason::NeedsYou)) => {
                            let q = st.terms.get_mut(&terminal).expect("present");
                            let item = q.items.remove(n).expect("present");
                            let epoch = item.epoch;
                            st.finish(
                                terminal,
                                item,
                                returned(ReturnReason::NeedsYou),
                                now,
                                &mut drop,
                            );
                            // Every reply admitted before it was needing you too; a later
                            // one is looked at again.
                            st.return_where(
                                terminal,
                                |i| i.epoch <= epoch,
                                ReturnReason::NeedsYou,
                                now,
                                &mut drop,
                            );
                        }
                        Some(Some(r)) => {
                            let q = st.terms.get_mut(&terminal).expect("present");
                            let item = q.items.remove(n).expect("present");
                            st.finish(terminal, item, returned(r), now, &mut drop);
                            // The same cause holds every reply behind it.
                            st.return_waiting(terminal, r, now, &mut drop);
                        }
                    }
                }
            }
            st.tidy(terminal);
            if st.worker_done {
                std::mem::take(&mut st.events)
            } else {
                Vec::new()
            }
        };
        self.send(events);
        self.cv.notify_all();
    }
}

/// A claimed reply the input thread does not own yet: dropped armed (`at` kept; the worker
/// panicked between its claim and the handoff), it settles the reply as a delivery that
/// wrote nothing and cannot go on (`stuck`), releasing its files' hold.
struct Claim {
    inner: Arc<Inner>,
    terminal: Uuid,
    reply: Uuid,
    attempt: u64,
    at: Option<Arc<Attempt>>,
}

impl Drop for Claim {
    fn drop(&mut self) {
        if let Some(at) = self.at.take() {
            self.inner.finished(
                self.terminal,
                self.reply,
                self.attempt,
                &at,
                SubmitOutcome::NotTyped(CLAIM_LOST.into()),
                false,
            );
        }
    }
}

/// Runs [`Inner::worker_ended`] when the worker thread ends, also by a panic.
struct WorkerExit(Arc<Inner>);

impl Drop for WorkerExit {
    fn drop(&mut self) {
        self.0.worker_ended(std::thread::panicking());
    }
}

/// The production [`Host`]: the Daemon's listed Terminals and connections.
struct DaemonHost(Weak<Daemon>);

impl DaemonHost {
    fn listed(&self, terminal: Uuid) -> Option<(Arc<Daemon>, Arc<Terminal>)> {
        let d = self.0.upgrade()?;
        let t = d.reg.lock().unwrap().terminals.get(&terminal).cloned()?;
        Some((d, t))
    }
}

impl Host for DaemonHost {
    fn look(&self, terminal: Uuid) -> Option<Look> {
        let (d, t) = self.listed(terminal)?;
        Some(t.look(&d))
    }

    fn start(
        &self,
        terminal: Uuid,
        (typing, handled): (&Typing, Option<Uuid>),
        at: Arc<Attempt>,
        done: SubmitDone,
    ) -> Result<(), String> {
        let (d, t) = self
            .listed(terminal)
            .ok_or_else(|| "terminal has exited".to_string())?;
        t.start_delivery(&d, typing.clone(), handled, done, at)
    }

    fn no_vt_input(&self, terminal: Uuid) -> Readiness {
        match self.listed(terminal) {
            Some((d, t)) => d.reply_gate.no_vt_input(&t),
            None => Readiness::Never(ReturnReason::Ended),
        }
    }

    fn emit(&self, terminal: Uuid, reply: Uuid, state: &ReplyState, mobile: bool) {
        let Some(d) = self.0.upgrade() else {
            return;
        };
        if !mobile {
            return;
        }
        // A message the agent surface typed carries its sender, as a Mobile is shown it, and
        // says when its text waits in the input box (ADR-0023).
        let sender = d.agent_ops.sender_of(reply);
        let reg = d.reg.lock().unwrap();
        let from = sender.map(|s| super::rights_mobile::Shown::of(&reg).sender(&s));
        let left_in_input = from.is_some() && *state == ReplyState::Unconfirmed;
        let Some(f) = super::registry::frame(&xshell_protocol::msg::ServerMsg::TermSubmitState {
            terminal,
            reply,
            state: state.clone(),
            from,
            left_in_input,
        }) else {
            return;
        };
        for p in reg.conns.values() {
            if p.role == super::Role::Mobile {
                p.ob.push_control(f.clone());
            }
        }
    }

    fn frozen(&self) -> bool {
        self.0
            .upgrade()
            .is_none_or(|d| *super::terminal::fence_shared(&d.reply_fence))
    }

    fn gone(&self) -> bool {
        self.0.strong_count() == 0
    }

    fn point(&self, terminal: Uuid, p: TestPoint) {
        if let Some(d) = self.0.upgrade() {
            d.test_point(terminal, p);
        }
    }
}

/// A reply's files' hold, as a [`Payload`] keeps it.
pub(crate) fn hold(r: Reservation) -> Box<dyn Send> {
    Box::new(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    const T: Uuid = Uuid::from_u128(7);

    fn look(readiness: Readiness) -> Look {
        Look {
            run: 1,
            readiness,
            quiet_since: Some(Instant::now() - Duration::from_secs(1)),
            input: Some(String::new()),
            rev: 0,
            written: 0,
            prompt_epoch: 0,
            status_stamp: 0,
            pause: 0,
            working: Some(false),
            relaunching: false,
            wait: None,
            input_queued: false,
            output_unfed: false,
        }
    }

    /// A Terminal the test drives: its look, the deliveries started (their outcome is the
    /// test's to give), the events sent.
    /// A delivery the Fake was handed: its text, its completion and its attempt.
    type Started = (Vec<u8>, SubmitDone, Arc<Attempt>);

    struct Fake {
        look: Mutex<Option<Look>>,
        started: Mutex<Vec<Started>>,
        refuse: Mutex<Option<String>>,
        no_vt: Mutex<Readiness>,
        events: Mutex<Vec<(Uuid, ReplyState)>>,
        rev: AtomicU64,
        frozen: AtomicBool,
        /// The next look panics (the worker dies).
        panic: AtomicBool,
        /// The next delivery's start panics (after the claim, before the handoff).
        panic_start: AtomicBool,
    }

    impl Fake {
        fn new(l: Look) -> Arc<Fake> {
            Arc::new(Fake {
                look: Mutex::new(Some(l)),
                started: Mutex::default(),
                refuse: Mutex::default(),
                no_vt: Mutex::new(Readiness::Never(ReturnReason::NoVtInput)),
                events: Mutex::default(),
                rev: AtomicU64::new(0),
                frozen: AtomicBool::new(false),
                panic: AtomicBool::new(false),
                panic_start: AtomicBool::new(false),
            })
        }

        fn set(&self, f: impl FnOnce(&mut Look)) {
            let mut g = self.look.lock().unwrap();
            f(g.as_mut().unwrap());
        }

        fn started(&self) -> usize {
            self.started.lock().unwrap().len()
        }

        /// The `n`th delivery's bytes and its outcome; its composer was never read.
        fn finish(&self, n: usize, o: SubmitOutcome) -> Vec<u8> {
            // The Typing state is visible before `start` hands the delivery over.
            until("the delivery to start", || self.started() > n);
            let (bytes, done) = {
                let mut g = self.started.lock().unwrap();
                let (b, d, _) = &mut g[n];
                (b.clone(), std::mem::replace(d, Box::new(|_| {})))
            };
            done(o);
            bytes
        }

        /// The same, its writes having seen an empty composer before the paste and
        /// `at_enter` right before Enter (at the current revision).
        fn finish_seen(&self, n: usize, o: SubmitOutcome, at_enter: &str) -> Vec<u8> {
            until("the delivery to start", || self.started() > n);
            {
                let g = self.started.lock().unwrap();
                let at = &g[n].2;
                at.evidence.before(Some(""));
                at.wrote.store(true, Ordering::SeqCst);
                at.evidence
                    .see(Some(at_enter), self.rev.load(Ordering::SeqCst));
            }
            self.finish(n, o)
        }

        /// The basis the `n`th delivery was started on.
        fn basis(&self, n: usize) -> Basis {
            self.started.lock().unwrap()[n].2.basis
        }

        fn events(&self) -> Vec<(Uuid, ReplyState)> {
            self.events.lock().unwrap().clone()
        }
    }

    impl Host for Fake {
        fn look(&self, _: Uuid) -> Option<Look> {
            assert!(!self.panic.load(Ordering::SeqCst), "the worker dies");
            let mut l = self.look.lock().unwrap().clone();
            if let Some(l) = &mut l {
                l.rev = self.rev.load(Ordering::SeqCst);
            }
            l
        }
        fn start(
            &self,
            _: Uuid,
            (typing, _): (&Typing, Option<Uuid>),
            at: Arc<Attempt>,
            done: SubmitDone,
        ) -> Result<(), String> {
            assert!(
                !self.panic_start.load(Ordering::SeqCst),
                "the worker dies before the handoff"
            );
            if let Some(e) = self.refuse.lock().unwrap().clone() {
                return Err(e);
            }
            self.started
                .lock()
                .unwrap()
                .push((typing.bytes().to_vec(), done, at));
            Ok(())
        }
        fn no_vt_input(&self, _: Uuid) -> Readiness {
            *self.no_vt.lock().unwrap()
        }
        fn emit(&self, _: Uuid, reply: Uuid, state: &ReplyState, _: bool) {
            self.events.lock().unwrap().push((reply, state.clone()));
        }
        fn frozen(&self) -> bool {
            self.frozen.load(Ordering::SeqCst)
        }
    }

    fn bounds() -> Bounds {
        Bounds {
            wait: Duration::from_secs(60),
            idle: Duration::from_secs(60),
            settle: Duration::from_millis(10),
        }
    }

    fn queue(b: Bounds, l: Look) -> (Replies, Arc<Fake>) {
        let r = Replies::new(b);
        let f = Fake::new(l);
        r.bind_host(f.clone());
        (r, f)
    }

    fn payload(text: &str) -> Payload {
        Payload {
            typing: Typing::reply(&[], Some(text)),
            handled: None,
            hold: None,
            expect: Expect::of(Some(text), 0, Some(ChatAgent::Claude)),
        }
    }

    fn admit(r: &Replies, reply: Uuid, text: &str) -> Result<(), String> {
        admit_at(r, reply, text, 0)
    }

    /// Admitted at prompt epoch `epoch`.
    fn admit_at(r: &Replies, reply: Uuid, text: &str, epoch: u64) -> Result<(), String> {
        r.inner
            .insert(T, reply, payload(text), true, epoch, None)
            .map_err(|r| r.0)?;
        r.inner.announce(T, reply);
        Ok(())
    }

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(0xa0 + n)
    }

    fn until(what: &str, f: impl Fn() -> bool) {
        let by = Instant::now() + Duration::from_secs(10);
        while !f() {
            assert!(Instant::now() < by, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn returned(reason: ReturnReason) -> ReplyState {
        ReplyState::Returned { reason }
    }

    fn pasted(text: &str) -> Vec<u8> {
        Typing::reply(&[], Some(text)).bytes().to_vec()
    }

    /// The composer after the agent took the reply: empty, and the screen moved on.
    fn consumed(f: &Fake) {
        f.set(|l| l.input = Some(String::new()));
        f.rev.fetch_add(1, Ordering::SeqCst);
        f.set(|l| l.quiet_since = Some(Instant::now() - Duration::from_secs(1)));
    }

    #[test]
    fn fifo_head_only() {
        let (r, f) = queue(bounds(), look(Readiness::Now));
        admit(&r, id(1), "first reply").unwrap();
        admit(&r, id(2), "second reply").unwrap();
        until("the head started", || f.started() == 1);
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(f.started(), 1, "only the head is attempted");
        // The composer showed it right before Enter, and still does.
        f.set(|l| l.input = Some("first reply".into()));
        assert_eq!(
            f.finish_seen(0, SubmitOutcome::Typed, "first reply"),
            pasted("first reply")
        );
        until("sent", || r.known(T, id(1)) == Some(ReplyState::Sent));
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(f.started(), 1, "not before the agent took the first");
        consumed(&f);
        r.kick(T);
        until("the second started", || f.started() == 2);
        assert_eq!(f.finish(1, SubmitOutcome::Typed), pasted("second reply"));
        until("both sent", || f.events().len() == 4);
        assert_eq!(
            f.events(),
            vec![
                (id(1), ReplyState::Typing),
                (id(1), ReplyState::Sent),
                (id(2), ReplyState::Typing),
                (id(2), ReplyState::Sent),
            ]
        );
    }

    #[test]
    fn sent_then_unrelated_redraw_does_not_release_the_next() {
        let (r, f) = queue(bounds(), look(Readiness::Now));
        admit(&r, id(1), "first reply").unwrap();
        admit(&r, id(2), "second reply").unwrap();
        until("the head started", || f.started() == 1);
        // Enter went before the agent drew the paste: no evidence yet.
        f.finish_seen(0, SubmitOutcome::Typed, "");
        until("sent", || r.known(T, id(1)) == Some(ReplyState::Sent));
        // A resize, a footer redraw, output elsewhere: the screen moves, the composer is
        // empty, and the reply was never seen in it.
        for _ in 0..3 {
            f.rev.fetch_add(5, Ordering::SeqCst);
            f.set(|l| l.status_stamp += 1);
            r.kick(T);
            std::thread::sleep(Duration::from_millis(40));
        }
        assert_eq!(f.started(), 1, "a revision alone is no evidence");
        // The agent draws it (collapsed, typed into an empty composer: the same reply)…
        f.set(|l| l.input = Some("[Pasted text #1]".into()));
        r.kick(T);
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(f.started(), 1);
        // …and takes it.
        consumed(&f);
        r.kick(T);
        until("the second started", || f.started() == 2);
    }

    #[test]
    fn evidence_is_the_whole_input_never_a_part() {
        let e = Expect::of(Some("  fix the\nbuild please"), 0, Some(ChatAgent::Claude));
        assert!(e.shown_by("fix the build please", false, false));
        assert!(
            e.shown_by("fix the\n  build please", false, false),
            "wrapped"
        );
        assert!(!e.shown_by("fix the build ple", true, false), "clipped");
        assert!(!e.shown_by("fix the build please and more", true, false));
        assert!(!e.shown_by("", true, false), "empty");
        // A collapsed paste only where the composer was empty before the paste, in the
        // agent's syntax with the reply's count (one line break; any paste number).
        assert!(e.shown_by("[Pasted text #1 +1 lines]", true, false));
        assert!(e.shown_by("[Pasted text #12 +1 lines]", true, false));
        assert!(!e.shown_by("[Pasted text #1 +1 lines]", false, false));
        assert!(!e.shown_by("draft [Pasted text #1 +1 lines]", true, false));
        assert!(
            !e.shown_by("[Pasted text #1 +2 lines]", true, false),
            "count"
        );
        assert!(!e.shown_by("[Pasted text # +1 lines]", true, false));
        assert!(
            !e.shown_by("[Pasted Content 21 chars]", true, false),
            "Codex's"
        );
        let codex = Expect::of(Some("ab\r\ncd"), 0, Some(ChatAgent::Codex));
        assert!(codex.shown_by("[Pasted Content 6 chars]", true, false));
        assert!(
            codex.shown_by("[Pasted Content 5 chars]", true, false),
            "CRLF as one"
        );
        assert!(!codex.shown_by("[Pasted Content 7 chars]", true, false));
        assert!(!codex.shown_by("[Pasted text #1 +1 lines]", true, false));
        // No agent known: no chip. A text with a chip's start in it: only itself.
        assert!(!Expect::of(Some("a\nb"), 0, None).shown_by(
            "[Pasted text #1 +1 lines]",
            true,
            false
        ));
        let lookalike = Expect::of(
            Some("[Pasted text #1 +0 lines] and more"),
            0,
            Some(ChatAgent::Claude),
        );
        assert!(!lookalike.shown_by("[Pasted text #1 +0 lines]", true, false));
        assert!(lookalike.shown_by("[Pasted text #1 +0 lines] and more", true, false));
        // What a cell may lose: combining marks, joiners, variation selectors, modifiers.
        let u = Expect::of(
            Some("e\u{301}\u{302} \u{1f468}\u{200d}\u{1f469} \u{2764}\u{fe0f} \u{1f44d}\u{1f3fd}"),
            0,
            Some(ChatAgent::Claude),
        );
        assert!(u.shown_by("e \u{1f468}\u{1f469} \u{2764} \u{1f44d}", false, false));
        assert!(u.shown_by(
            "e\u{301} \u{1f468}\u{200d}\u{1f469} \u{2764}\u{fe0f} \u{1f44d}\u{1f3fd}",
            false,
            false
        ));
        assert!(!u.shown_by("e \u{1f468}", false, false), "a part");
        // Sol's second review: a modifier standing alone is drawn, never lost; the composer
        // showing it bare is not a reply that has it after a base character, nor the other
        // way round.
        let alone = Expect::of(Some("tone \u{1f3fd} ok"), 0, Some(ChatAgent::Claude));
        assert!(alone.shown_by("tone \u{1f3fd} ok", false, false));
        assert!(
            !alone.shown_by("tone ok", false, false),
            "dropped where it stands alone"
        );
        assert!(
            !Expect::of(Some("tone ok"), 0, Some(ChatAgent::Claude)).shown_by(
                "tone \u{1f3fd} ok",
                false,
                false
            )
        );
        // The chip guard uses the same normalisation: a reply with a spaced chip in it gets
        // no chip, so its partial redraw (the chip alone) is not the reply.
        let spaced = Expect::of(
            Some("[ Pasted text #1 +0 lines] and much more"),
            0,
            Some(ChatAgent::Claude),
        );
        assert!(!spaced.shown_by("[ Pasted text #1 +0 lines]", true, false));
        assert!(!spaced.shown_by("[Pasted text #1 +0 lines]", true, false));
        assert!(!spaced.shown_by("[Pasted text #1]", true, false));
        assert!(spaced.shown_by("[ Pasted text #1 +0 lines] and much more", true, false));
        // Codex counts the space typed after a final `@` word in its collapsed paste.
        let long = format!("{} @readme", "x".repeat(1200));
        let at = Expect::of(Some(&long), 0, Some(ChatAgent::Codex));
        assert!(
            at.shown_by("[Pasted Content 1209 chars]", true, false),
            "with the space"
        );
        assert!(!at.shown_by("[Pasted Content 1208 chars]", true, false));
        // Claude Code shows one line collapsed without a count (recorded, S13 on Linux).
        let claude = Expect::of(Some(&long), 0, Some(ChatAgent::Claude));
        assert!(claude.shown_by("[Pasted text #1]", true, false));
        assert!(claude.shown_by("[Pasted text #3]", true, false));
        assert!(!claude.shown_by("[Pasted text #1 +0 lines]", true, false));
        assert!(!claude.shown_by("[Pasted text #]", true, false));
        assert!(!claude.shown_by("[Pasted text #1 +1 lines]", true, false));
        // A one-character reply that is the prompt mark: an empty composer (the mark
        // removed) never shows it.
        let mark = Expect::of(Some("\u{203a}"), 0, Some(ChatAgent::Claude));
        assert!(!mark.shown_by("", true, false));
        assert!(mark.shown_by("\u{203a}", true, false));
        // Two replies sharing a long prefix are told apart.
        let first = Expect::of(
            Some("please run the whole test suite now"),
            0,
            Some(ChatAgent::Claude),
        );
        assert!(!first.shown_by(
            "please run the whole test suite now and report",
            true,
            false
        ));
        // Files: typed into an empty composer, ending with the text.
        let f = Expect::of(Some("what is this"), 1, Some(ChatAgent::Claude));
        assert!(f.shown_by("[Image #1] what is this", true, false));
        assert!(!f.shown_by("[Image #1] what is this", false, false));
        assert!(!f.shown_by("[Image #1]", true, false));
        assert!(Expect::of(None, 1, Some(ChatAgent::Claude)).shown_by("[Image #1]", true, false));
        // A paste stopped part way: anything typed into an empty composer.
        assert!(first.shown_by("please run", true, true));
        assert!(!first.shown_by("please run", false, true));
    }

    #[test]
    fn a_composer_transition_is_needed() {
        let l = look(Readiness::Now);
        let at = |input: &str, rev: u64| Look {
            input: Some(input.into()),
            rev,
            ..l.clone()
        };
        let e = Expect::of(Some("go"), 0, Some(ChatAgent::Claude));
        // A delivery whose composer was `before` right before its first write.
        let guard = |before: Option<&str>| {
            let at = Arc::new(Attempt::new(
                Basis {
                    run: 1,
                    rev: 0,
                    written: 0,
                    epoch: 0,
                },
                e.clone(),
            ));
            if let Some(b) = before {
                at.evidence.before(Some(b));
            }
            Consumed::Taken {
                run: 1,
                at,
                partial: false,
            }
        };
        let evidence = |c: &Consumed| match c {
            Consumed::Taken { at, .. } => at.clone(),
            Consumed::Fresh { .. } => unreachable!(),
        };
        // Held right before Enter, then empty: taken.
        let c = guard(Some(""));
        evidence(&c).evidence.see(Some("go"), 0);
        assert!(!c.observe(&at("go", 0), true));
        assert!(c.observe(&at("", 1), true));
        // Empty right before Enter: needs to be seen held first.
        let c = guard(Some(""));
        evidence(&c).evidence.see(Some(""), 0);
        assert!(!c.observe(&at("", 0), true));
        assert!(!c.observe(&at("go", 1), true));
        assert!(!c.observe(&at("", 2), false), "not settled");
        assert!(
            !c.observe(
                &Look {
                    input: None,
                    rev: 3,
                    ..l.clone()
                },
                true
            ),
            "not recognised"
        );
        assert!(c.observe(&at("", 4), true));
        // Shown only between two looks (a screen update saw it), then empty: taken.
        let c = guard(Some(""));
        assert!(!c.observe(&at("", 0), true));
        evidence(&c).evidence.see(Some("go"), 5);
        evidence(&c).evidence.see(Some(""), 6);
        // A look read before those updates never counts, nor undoes them.
        assert!(!c.observe(&at("", 4), true), "stale look");
        assert!(c.observe(&at("", 6), true));
        // Never read before the paste: the same as never shown.
        let c = guard(None);
        evidence(&c).evidence.see(Some("go"), 1);
        assert!(!c.observe(&at("", 2), true));
        // A fresh guard: an empty composer, settled.
        let c = Consumed::Fresh { run: 1 };
        assert!(!c.observe(&at("left over", 1), true));
        assert!(!c.observe(&at("", 1), false));
        assert!(c.observe(&at("", 1), true));
    }

    #[test]
    fn a_zero_byte_retry_keeps_the_guard() {
        let (r, f) = queue(bounds(), look(Readiness::Now));
        f.set(|l| l.input = Some("one".into()));
        admit(&r, id(1), "one").unwrap();
        admit(&r, id(2), "two").unwrap();
        until("the head started", || f.started() == 1);
        f.finish_seen(0, SubmitOutcome::Typed, "one");
        consumed(&f);
        r.kick(T);
        until("the second started", || f.started() == 2);
        // Its first write found the screen changed: the agent shows the first reply again.
        f.set(|l| l.input = Some("one".into()));
        f.finish(1, SubmitOutcome::NotTyped(CHANGED.into()));
        until("queued", || r.known(T, id(2)) == Some(ReplyState::Queued));
        r.kick(T);
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(f.started(), 2, "the guard still holds");
        consumed(&f);
        r.kick(T);
        until("again", || f.started() == 3);
        assert_eq!(f.finish(2, SubmitOutcome::Typed), pasted("two"));
    }

    #[test]
    fn started_on_the_look_and_the_admission_epoch() {
        let (r, f) = queue(bounds(), look(Readiness::Later(None)));
        f.set(|l| {
            l.run = 3;
            l.written = 4;
            l.prompt_epoch = 2;
        });
        f.rev.store(7, Ordering::SeqCst);
        admit_at(&r, id(1), "a", 2).unwrap();
        f.set(|l| l.readiness = Readiness::Now);
        r.kick(T);
        until("typing", || f.started() == 1);
        assert_eq!(
            f.basis(0),
            Basis {
                run: 3,
                rev: 7,
                written: 4,
                epoch: 2
            }
        );
    }

    #[test]
    fn needing_you_since_admission_returns() {
        let (r, f) = queue(bounds(), look(Readiness::Later(None)));
        // Admitted at epoch 0 and 1; the Terminal was seen needing you (epoch 1) and is
        // not any more.
        admit_at(&r, id(1), "a", 0).unwrap();
        admit_at(&r, id(2), "b", 1).unwrap();
        f.set(|l| l.prompt_epoch = 1);
        r.kick(T);
        until("returned", || {
            r.known(T, id(1)).is_some_and(|s| s.is_final())
        });
        assert_eq!(r.known(T, id(1)), Some(returned(ReturnReason::NeedsYou)));
        assert_eq!(r.known(T, id(2)), Some(ReplyState::Queued));
        // Refused at its write for the same cause: it, and those admitted no later.
        f.set(|l| l.readiness = Readiness::Now);
        admit_at(&r, id(3), "c", 1).unwrap();
        admit_at(&r, id(4), "d", 5).unwrap();
        r.kick(T);
        until("typing", || f.started() == 1);
        f.finish(0, SubmitOutcome::NotTyped(SUBMIT_NEEDS_YOU.into()));
        until("returned", || {
            r.known(T, id(3)).is_some_and(|s| s.is_final())
        });
        assert_eq!(r.known(T, id(2)), Some(returned(ReturnReason::NeedsYou)));
        assert_eq!(r.known(T, id(3)), Some(returned(ReturnReason::NeedsYou)));
        // Admitted after it: kept (the worker may have claimed it already).
        assert!(
            matches!(
                r.known(T, id(4)),
                Some(ReplyState::Queued | ReplyState::Typing)
            ),
            "{:?}",
            r.known(T, id(4))
        );
    }

    #[test]
    fn depth_cap_refuses_ninth() {
        let (r, _f) = queue(bounds(), look(Readiness::Later(None)));
        for n in 0..SUBMIT_QUEUE_MAX as u128 {
            admit(&r, id(n), "x").unwrap();
        }
        assert_eq!(admit(&r, id(99), "x"), Err(SUBMIT_QUEUE_FULL.into()));
        assert_eq!(r.waiting(T), SUBMIT_QUEUE_MAX);
        assert_eq!(r.known(T, id(99)), None);
    }

    #[test]
    fn same_id_answers_state_types_nothing() {
        let (r, f) = queue(bounds(), look(Readiness::Later(None)));
        admit(&r, id(1), "x").unwrap();
        assert_eq!(r.known(T, id(1)), Some(ReplyState::Queued));
        f.set(|l| l.readiness = Readiness::Now);
        r.kick(T);
        until("typing", || r.known(T, id(1)) == Some(ReplyState::Typing));
        f.finish(0, SubmitOutcome::Typed);
        until("sent", || r.known(T, id(1)) == Some(ReplyState::Sent));
        assert_eq!(f.started(), 1);
        assert_eq!(
            r.status(T, &[id(1), id(2)]),
            vec![
                ReplyStatusEntry {
                    reply: id(1),
                    state: ReplyState::Sent
                },
                ReplyStatusEntry {
                    reply: id(2),
                    state: ReplyState::Unknown
                },
            ]
        );
    }

    #[test]
    fn cancel_only_while_queued() {
        let (r, f) = queue(bounds(), look(Readiness::Later(None)));
        admit(&r, id(1), "a").unwrap();
        admit(&r, id(2), "b").unwrap();
        assert_eq!(r.cancel(T, id(2)), returned(ReturnReason::Cancelled));
        assert_eq!(r.cancel(T, id(2)), returned(ReturnReason::Cancelled));
        assert_eq!(r.cancel(T, id(9)), ReplyState::Unknown);
        f.set(|l| l.readiness = Readiness::Now);
        r.kick(T);
        until("typing", || f.started() == 1);
        assert_eq!(r.cancel(T, id(1)), ReplyState::Typing);
        f.finish(0, SubmitOutcome::Typed);
        until("sent", || r.known(T, id(1)) == Some(ReplyState::Sent));
        assert_eq!(r.cancel(T, id(1)), ReplyState::Sent);
        assert_eq!(f.started(), 1, "a cancelled reply is never typed");
    }

    #[test]
    fn not_typed_transient_requeues_at_head() {
        let (r, f) = queue(bounds(), look(Readiness::Now));
        admit(&r, id(1), "a").unwrap();
        admit(&r, id(2), "b").unwrap();
        until("typing", || f.started() == 1);
        f.finish(0, SubmitOutcome::NotTyped(NOT_YET.into()));
        until("again", || f.started() == 2);
        assert_eq!(
            f.finish(1, SubmitOutcome::Typed),
            pasted("a"),
            "the head again"
        );
        // `b` may follow at once: this fake's composer never holds `a`.
        until("events", || f.events().len() >= 4);
        assert_eq!(
            f.events()[..4],
            [
                (id(1), ReplyState::Typing),
                (id(1), ReplyState::Queued),
                (id(1), ReplyState::Typing),
                (id(1), ReplyState::Sent),
            ]
        );
    }

    #[test]
    fn refused_handoff_is_silent() {
        let (r, f) = queue(bounds(), look(Readiness::Later(None)));
        *f.refuse.lock().unwrap() = Some("input backlog full".into());
        admit(&r, id(1), "a").unwrap();
        f.set(|l| l.readiness = Readiness::Now);
        r.kick(T);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(r.known(T, id(1)), Some(ReplyState::Queued));
        assert_eq!(
            f.events(),
            vec![],
            "never handed over: no typing, no queued"
        );
        *f.refuse.lock().unwrap() = None;
        until("typing", || f.started() == 1);
    }

    #[test]
    fn pasted_never_requeued() {
        let (r, f) = queue(bounds(), look(Readiness::Now));
        admit(&r, id(1), "a").unwrap();
        admit(&r, id(2), "b").unwrap();
        until("typing", || f.started() == 1);
        f.finish(0, SubmitOutcome::Unconfirmed);
        until("final", || r.known(T, id(2)).is_some_and(|s| s.is_final()));
        assert_eq!(r.known(T, id(1)), Some(ReplyState::Unconfirmed));
        assert_eq!(r.known(T, id(2)), Some(returned(ReturnReason::NotReady)));
        consumed(&f);
        r.kick(T);
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(f.started(), 1, "nothing is typed again");
    }

    #[test]
    fn needs_you_returns_waiting_not_typing() {
        let (r, f) = queue(bounds(), look(Readiness::Now));
        admit(&r, id(1), "a").unwrap();
        admit(&r, id(2), "b").unwrap();
        until("typing", || f.started() == 1);
        r.needs_you(T);
        assert_eq!(r.known(T, id(2)), Some(returned(ReturnReason::NeedsYou)));
        assert_eq!(r.known(T, id(1)), Some(ReplyState::Typing));
        f.finish(0, SubmitOutcome::NotTyped(SUBMIT_NEEDS_YOU.into()));
        until("returned", || {
            r.known(T, id(1)) == Some(returned(ReturnReason::NeedsYou))
        });
    }

    #[test]
    fn expired_and_idle_return() {
        let b = Bounds {
            wait: Duration::from_millis(100),
            ..bounds()
        };
        let (r, f) = queue(b, look(Readiness::Later(None)));
        f.set(|l| l.working = Some(true));
        admit(&r, id(1), "a").unwrap();
        until("expired", || {
            r.known(T, id(1)).is_some_and(|s| s.is_final())
        });
        assert_eq!(r.known(T, id(1)), Some(returned(ReturnReason::Expired)));

        let b = Bounds {
            idle: Duration::from_millis(150),
            ..bounds()
        };
        let (r, f) = queue(b, look(Readiness::Later(None)));
        f.set(|l| l.working = Some(true));
        admit(&r, id(1), "a").unwrap();
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(
            r.known(T, id(1)),
            Some(ReplyState::Queued),
            "working is not idle"
        );
        f.set(|l| l.relaunching = true);
        f.set(|l| l.working = Some(false));
        r.kick(T);
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(
            r.known(T, id(1)),
            Some(ReplyState::Queued),
            "relaunching is not idle"
        );
        f.set(|l| l.relaunching = false);
        r.kick(T);
        until("idle", || r.known(T, id(1)).is_some_and(|s| s.is_final()));
        assert_eq!(r.known(T, id(1)), Some(returned(ReturnReason::NotReady)));
        assert_eq!(f.started(), 0);
    }

    #[test]
    fn gate_never_returns_later_waits() {
        let (r, f) = queue(bounds(), look(Readiness::Later(Some(Instant::now()))));
        f.set(|l| l.working = None);
        admit(&r, id(1), "a").unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(r.known(T, id(1)), Some(ReplyState::Queued));
        f.set(|l| l.readiness = Readiness::Never(ReturnReason::NoVtInput));
        until("returned", || {
            r.known(T, id(1)).is_some_and(|s| s.is_final())
        });
        assert_eq!(r.known(T, id(1)), Some(returned(ReturnReason::NoVtInput)));

        // A delivery that found no VT input: the gate says whether it waits.
        let (r, f) = queue(bounds(), look(Readiness::Now));
        *f.no_vt.lock().unwrap() = Readiness::Later(Some(Instant::now()));
        admit(&r, id(1), "a").unwrap();
        until("typing", || f.started() == 1);
        f.finish(0, SubmitOutcome::NotTyped(SUBMIT_NO_VT_INPUT.into()));
        until("again", || f.started() == 2);
        *f.no_vt.lock().unwrap() = Readiness::Never(ReturnReason::NoVtInput);
        f.finish(1, SubmitOutcome::NotTyped(SUBMIT_NO_VT_INPUT.into()));
        until("returned", || {
            r.known(T, id(1)).is_some_and(|s| s.is_final())
        });
        assert_eq!(r.known(T, id(1)), Some(returned(ReturnReason::NoVtInput)));
    }

    #[test]
    fn unsettled_screen_waits() {
        let (r, f) = queue(bounds(), look(Readiness::Now));
        f.set(|l| l.quiet_since = None);
        admit(&r, id(1), "a").unwrap();
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(f.started(), 0, "input not written yet");
        f.set(|l| l.quiet_since = Some(Instant::now() + Duration::from_millis(50)));
        r.kick(T);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(f.started(), 0, "output still coming");
        until("typing", || f.started() == 1);
    }

    #[test]
    fn closed_and_stop_return_waiting() {
        let (r, f) = queue(bounds(), look(Readiness::Later(None)));
        admit(&r, id(1), "a").unwrap();
        r.closed(T);
        assert_eq!(r.known(T, id(1)), None, "the queue and its ledger went");
        until("event", || f.events().len() == 1);
        assert_eq!(f.events(), vec![(id(1), returned(ReturnReason::Ended))]);

        let (r, f) = queue(bounds(), look(Readiness::Later(None)));
        admit(&r, id(2), "a").unwrap();
        r.stop();
        assert_eq!(f.events(), vec![(id(2), returned(ReturnReason::Stopping))]);
        assert_eq!(admit(&r, id(3), "a"), Err(STOPPING.into()));
    }

    #[test]
    fn events_wait_for_the_answer() {
        let (r, f) = queue(bounds(), look(Readiness::Now));
        r.inner
            .insert(T, id(1), payload("a"), true, 0, None)
            .map_err(|r| r.0)
            .unwrap();
        until("typing", || f.started() == 1);
        f.finish(0, SubmitOutcome::Typed);
        until("sent", || r.known(T, id(1)) == Some(ReplyState::Sent));
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(f.events(), vec![], "nothing before the answer");
        r.inner.announce(T, id(1));
        until("events", || f.events().len() == 2);
        assert_eq!(
            f.events(),
            vec![(id(1), ReplyState::Typing), (id(1), ReplyState::Sent)]
        );
    }

    #[test]
    fn ledger_bounded() {
        let (r, _f) = queue(bounds(), look(Readiness::Later(None)));
        for n in 0..(LEDGER_MAX as u128 + 3) {
            admit(&r, id(n), "a").unwrap();
            r.cancel(T, id(n));
        }
        assert_eq!(r.known(T, id(0)), None);
        assert_eq!(r.known(T, id(2)), None);
        assert_eq!(r.known(T, id(3)), Some(returned(ReturnReason::Cancelled)));
    }

    /// Notes its drop.
    struct Held(Arc<AtomicBool>);

    impl Drop for Held {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn stop_settles_a_typing_reply_without_requeue() {
        for (outcome, want) in [
            (
                SubmitOutcome::NotTyped(NOT_YET.into()),
                returned(ReturnReason::Stopping),
            ),
            (SubmitOutcome::Unconfirmed, ReplyState::Unconfirmed),
        ] {
            let (r, f) = queue(bounds(), look(Readiness::Now));
            let released = Arc::new(AtomicBool::new(false));
            let mut p = payload("a");
            p.hold = Some(Box::new(Held(released.clone())));
            r.inner
                .insert(T, id(1), p, true, 0, None)
                .map_err(|r| r.0)
                .unwrap();
            r.inner.announce(T, id(1));
            until("typing", || f.started() == 1);
            r.stop();
            assert_eq!(r.known(T, id(1)), Some(ReplyState::Typing));
            f.finish(0, outcome);
            assert_eq!(r.known(T, id(1)), Some(want.clone()));
            assert_eq!(f.started(), 1, "never typed again");
            assert!(released.load(Ordering::SeqCst), "its files released");
            assert_eq!(
                f.events(),
                vec![(id(1), ReplyState::Typing), (id(1), want)],
                "sent without the worker"
            );
        }
    }

    #[test]
    fn a_dead_worker_refuses_admissions() {
        let (r, f) = queue(bounds(), look(Readiness::Later(None)));
        admit(&r, id(1), "a").unwrap();
        f.panic.store(true, Ordering::SeqCst);
        r.kick(T);
        until("returned", || {
            r.known(T, id(1)).is_some_and(|s| s.is_final())
        });
        assert_eq!(r.known(T, id(1)), Some(returned(ReturnReason::Stuck)));
        assert_eq!(admit(&r, id(2), "b"), Err(REPLIES_DOWN.into()));
        assert_eq!(f.events(), vec![(id(1), returned(ReturnReason::Stuck))]);
    }

    #[test]
    fn idle_clock_restarts_on_status_changes_and_pauses_frozen() {
        let b = Bounds {
            idle: Duration::from_millis(200),
            ..bounds()
        };
        let (r, f) = queue(b, look(Readiness::Later(None)));
        admit(&r, id(1), "a").unwrap();
        // A brief Working between two looks: only the status stamp shows it.
        for _ in 0..8 {
            std::thread::sleep(Duration::from_millis(60));
            f.set(|l| l.status_stamp += 2);
        }
        assert_eq!(r.known(T, id(1)), Some(ReplyState::Queued));
        // Frozen: paused, however long.
        f.frozen.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(r.known(T, id(1)), Some(ReplyState::Queued));
        f.frozen.store(false, Ordering::SeqCst);
        r.kick(T);
        let thawed = Instant::now();
        until("idle", || r.known(T, id(1)).is_some_and(|s| s.is_final()));
        assert!(
            thawed.elapsed() >= Duration::from_millis(190),
            "counted from the thaw"
        );
        assert_eq!(r.known(T, id(1)), Some(returned(ReturnReason::NotReady)));
    }

    #[test]
    fn close_keeps_held_events_and_status_after() {
        let (r, f) = queue(bounds(), look(Readiness::Later(None)));
        r.inner
            .insert(T, id(1), payload("a"), true, 0, None)
            .map_err(|r| r.0)
            .unwrap();
        // Closed before the answer is out: its final event waits for the answer.
        r.closed(T);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(f.events(), vec![]);
        r.inner.announce(T, id(1));
        until("event", || f.events().len() == 1);
        assert_eq!(f.events(), vec![(id(1), returned(ReturnReason::Ended))]);
        assert_eq!(r.known(T, id(1)), None, "the queue went after it");
    }

    /// A reply only ever rendered clipped: the reply behind it is returned by the idle rule,
    /// the guard with it; a reply after that is typed into an empty composer.
    #[test]
    fn an_unevidenced_guard_goes_with_the_replies_it_held_back() {
        let b = Bounds {
            idle: Duration::from_millis(150),
            ..bounds()
        };
        let (r, f) = queue(b, look(Readiness::Now));
        admit(
            &r,
            id(1),
            "a long reply the composer only ever shows clipped",
        )
        .unwrap();
        until("the head started", || f.started() == 1);
        f.finish_seen(0, SubmitOutcome::Typed, "a long reply the comp…");
        admit(&r, id(2), "second").unwrap();
        until("returned", || {
            r.known(T, id(2)) == Some(returned(ReturnReason::NotReady))
        });
        assert_eq!(f.started(), 1);
        // Fresh: an empty settled composer is enough.
        let t0 = Instant::now();
        admit(&r, id(3), "third").unwrap();
        until("the third started", || f.started() == 2);
        assert!(t0.elapsed() < Duration::from_millis(140), "no idle wait");
        f.finish(1, SubmitOutcome::Typed);
    }

    /// A paste left in the composer blocks a fresh reply (returned by the idle rule), and
    /// the next one goes once the composer is empty.
    #[test]
    fn a_leftover_paste_blocks_a_fresh_reply() {
        let b = Bounds {
            idle: Duration::from_millis(150),
            ..bounds()
        };
        let (r, f) = queue(b, look(Readiness::Now));
        admit(&r, id(1), "first").unwrap();
        until("the head started", || f.started() == 1);
        f.finish_seen(0, SubmitOutcome::Typed, "");
        admit(&r, id(2), "second").unwrap();
        until("returned", || {
            r.known(T, id(2)) == Some(returned(ReturnReason::NotReady))
        });
        f.set(|l| l.input = Some("[Pasted text #1 +3 lines]".into()));
        admit(&r, id(3), "third").unwrap();
        until("returned", || {
            r.known(T, id(3)) == Some(returned(ReturnReason::NotReady))
        });
        assert_eq!(f.started(), 1, "never into a leftover paste");
        consumed(&f);
        admit(&r, id(4), "fourth").unwrap();
        until("the fourth started", || f.started() == 2);
    }

    /// No reply waits behind an unevidenced guard: it is given up after `reply_idle` of
    /// known not-working, so a later reply does not wait for the idle rule.
    #[test]
    fn a_lone_unevidenced_guard_is_given_up_after_idle() {
        let b = Bounds {
            idle: Duration::from_millis(150),
            ..bounds()
        };
        let (r, f) = queue(b, look(Readiness::Now));
        admit(&r, id(1), "first").unwrap();
        until("the head started", || f.started() == 1);
        f.finish_seen(0, SubmitOutcome::Typed, "");
        std::thread::sleep(Duration::from_millis(300));
        let t0 = Instant::now();
        admit(&r, id(2), "second").unwrap();
        until("the second started", || f.started() == 2);
        assert!(t0.elapsed() < Duration::from_millis(140), "no idle wait");
    }

    /// The worker dies after claiming a reply, before handing it over: the reply is
    /// settled (`stuck`, nothing typed), its files released, and admissions refused.
    #[test]
    fn a_panic_after_the_claim_settles_the_reply() {
        let (r, f) = queue(bounds(), look(Readiness::Now));
        f.panic_start.store(true, Ordering::SeqCst);
        let released = Arc::new(AtomicBool::new(false));
        let mut p = payload("a");
        p.hold = Some(Box::new(Held(released.clone())));
        r.inner
            .insert(T, id(1), p, true, 0, None)
            .map_err(|r| r.0)
            .unwrap();
        r.inner.announce(T, id(1));
        until("settled", || {
            r.known(T, id(1)).is_some_and(|s| s.is_final())
        });
        assert_eq!(r.known(T, id(1)), Some(returned(ReturnReason::Stuck)));
        assert!(released.load(Ordering::SeqCst), "its files released");
        until("events", || f.events().len() == 2);
        assert_eq!(
            f.events(),
            vec![
                (id(1), ReplyState::Typing),
                (id(1), returned(ReturnReason::Stuck))
            ]
        );
        assert_eq!(admit(&r, id(2), "b"), Err(REPLIES_DOWN.into()));
    }

    /// An answer that comes out after the worker ended: its events are sent at once.
    #[test]
    fn a_late_answer_after_the_worker_ended_sends_its_events() {
        let (r, f) = queue(bounds(), look(Readiness::Later(None)));
        r.inner
            .insert(T, id(1), payload("a"), true, 0, None)
            .map_err(|r| r.0)
            .unwrap();
        r.stop();
        assert_eq!(f.events(), vec![]);
        r.inner.announce(T, id(1));
        assert_eq!(f.events(), vec![(id(1), returned(ReturnReason::Stopping))]);
    }

    /// A pause and its resume between two looks (a short freeze, an undone Relaunch)
    /// restart the idle clock.
    #[test]
    fn a_pause_between_looks_restarts_the_idle_clock() {
        let b = Bounds {
            idle: Duration::from_millis(200),
            ..bounds()
        };
        let (r, f) = queue(b, look(Readiness::Later(None)));
        admit(&r, id(1), "a").unwrap();
        for _ in 0..8 {
            std::thread::sleep(Duration::from_millis(60));
            f.set(|l| l.pause += 2);
        }
        assert_eq!(r.known(T, id(1)), Some(ReplyState::Queued));
        until("idle", || r.known(T, id(1)).is_some_and(|s| s.is_final()));
    }

    /// #169 diagnostics: one line per change of the head's reason, none per look; a new
    /// head is a change; the claim line counts the reasons and the revisions moved.
    #[test]
    fn a_wait_reason_is_logged_once_per_change() {
        let mut slot = None;
        let mut l = look(Readiness::Later(None));
        l.working = Some(true);
        let why = Some(Why::Screen(WaitReason::NoComposer));
        let line = Waiting::note(&mut slot, T, id(1), why, &l).expect("first reason");
        assert!(
            line.ends_with("waits: screen: no-composer (agent working)"),
            "{line}"
        );
        assert_eq!(Waiting::note(&mut slot, T, id(1), why, &l), None);
        l.rev = 5;
        let line = Waiting::note(&mut slot, T, id(1), Some(Why::NotSettled), &l).unwrap();
        assert!(
            line.ends_with("waits: reply-key-churn (agent working)"),
            "{line}"
        );
        // No reason (ready) is no line; the same reason again after it is one.
        assert_eq!(Waiting::note(&mut slot, T, id(1), None, &l), None);
        assert!(Waiting::note(&mut slot, T, id(1), Some(Why::NotSettled), &l).is_some());
        l.rev = 9;
        let line = Waiting::claimed(&mut slot, T, id(1), 1, Duration::from_millis(1234), &l);
        assert!(
            line.ends_with(
                "attempt 1 claimed after 1234 ms queued (agent working; 3 wait reasons, reply revision moved 9 times)"
            ),
            "{line}"
        );
        assert!(slot.is_none(), "cleared at the claim");
        // A new head starts over, with the same reason too.
        assert!(Waiting::note(&mut slot, T, id(1), why, &l).is_some());
        assert!(Waiting::note(&mut slot, T, id(2), why, &l).is_some());
        assert_eq!(
            final_line(T, id(2), &returned(ReturnReason::NotReady)).unwrap(),
            format!("terminal {T}: reply {} returned (NotReady)", id(2))
        );
        assert_eq!(final_line(T, id(2), &ReplyState::Typing), None);
    }

    /// The worker records why its head waits, from each look, until it is claimed.
    #[test]
    fn the_worker_records_why_the_head_waits() {
        let why = |r: &Replies| {
            lock(&r.inner.state)
                .terms
                .get(&T)
                .and_then(|q| q.why.as_ref().and_then(|w| w.why))
        };
        let (r, f) = queue(bounds(), look(Readiness::Later(None)));
        f.set(|l| l.wait = Some(WaitReason::NoComposer));
        admit(&r, id(1), "a").unwrap();
        until("no composer", || {
            why(&r) == Some(Why::Screen(WaitReason::NoComposer))
        });
        f.set(|l| {
            l.readiness = Readiness::Now;
            l.wait = None;
            l.quiet_since = None;
            l.input_queued = true;
        });
        r.kick(T);
        until("input queued", || why(&r) == Some(Why::InputQueued));
        f.set(|l| {
            l.input_queued = false;
            l.output_unfed = true;
        });
        r.kick(T);
        until("output unfed", || why(&r) == Some(Why::OutputUnfed));
        f.set(|l| {
            l.output_unfed = false;
            l.quiet_since = Some(Instant::now() + Duration::from_secs(60));
        });
        r.kick(T);
        until("not settled", || why(&r) == Some(Why::NotSettled));
        f.set(|l| l.quiet_since = Some(Instant::now() - Duration::from_secs(1)));
        r.kick(T);
        until("typing", || f.started() == 1);
        assert!(
            lock(&r.inner.state).terms[&T].why.is_none(),
            "the claim clears it"
        );
    }
}
