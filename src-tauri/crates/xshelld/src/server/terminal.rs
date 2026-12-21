//! One Terminal: a PTY process plus its reader, waiter and input threads, its screen state
//! and the connections attached to it.

use super::outbox::Outbox;
use super::prompt_cell::{Outcome, PromptCell, Read as PromptRead};
use super::registry::{frame, now_ms, overflowed, Daemon, Overflow, Registry};
use super::replies::{Evidence, Expect};
use super::reply_gate::Readiness;
use super::rights_fence::WriteCheck;
use super::size::SizeArbiter;
use super::terminal_state::TerminalState;
use super::{ConnId, TestPoint};
use portable_pty::{native_pty_system, MasterPty, PtySize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_core::agent_status::{AgentStatus, HookAgent, TerminalHooks, Tracker};
use xshell_core::launch::{relaunch_spec, LaunchSpec, RelaunchChange};
use xshell_core::prompt::{
    composer_empty_on, composer_images_on, composer_on, composer_text_on, extract, screen_tail,
    ScreenModel,
};
use xshell_core::terminal::state::{Leader, PersistedTerminal, ProcIdentity};
use xshell_protocol::agent_control::TerminalRights;
use xshell_protocol::msg::{
    encode_res, CompletionAttention, LastLine, ReturnReason, ServerMsg, TerminalInfo,
    PROMPT_ANSWERED, SUBMIT_NEEDS_YOU, SUBMIT_NOT_CHAT, SUBMIT_NO_NONBLOCK, SUBMIT_NO_VT_INPUT,
    SUBMIT_STUCK, SUBMIT_UNCONFIRMED, SUBMIT_UNSUPPORTED,
};

const READ_BUF: usize = 16 * 1024;
/// A reply cannot be typed yet: the agent's chat composer is not what its settled screen
/// shows (starting up, busy, another dialog or menu open, a draft in another mode), the agent
/// has not turned bracketed paste on, or the Terminal is relaunching. Internal: a reply
/// waits in the queue for it (Lesani/xshell#106); never an answer.
pub const NOT_YET: &str = "agent does not accept pasted input yet";
/// A reply's write while the Daemon is frozen (an update or a stop): nothing is written, and
/// the reply waits for the thaw (Lesani/xshell#106 Q3). Internal; never an answer.
pub(crate) const FROZEN: &str = "xshelld is upgrading or shutting down";
/// A reply's first write found the screen, the input or the run changed since the reply
/// queue chose to start it (or output not yet read into the screen): nothing is written, and
/// the reply goes back to the head of its queue.
pub(crate) const CHANGED: &str = "the screen changed before the reply";
/// A reply's later write (a piece of the paste after the first, its end, Enter) found output
/// read but not yet on the screen: the write waits until the screen has it, for at most
/// `Submit::stall` (Enter: `Submit::settle_max`), so every write is checked against what
/// the agent last drew (fine-windows-replies A2). Internal; never an answer.
pub(crate) const UNFED: &str = "output not yet on the screen";
/// The gate's refusal of a stopped paste's completion on Windows when the reader that took
/// its start cannot be verified (fine-windows-replies B1). Never an outcome.
pub(crate) const CLOSE_UNVERIFIED: &str = "the reader of the paste cannot be verified";

/// How long the composer must stay empty and unchanged, with all output fed, before replies
/// blocked by a paste left open go on (fine-windows-replies B1, `Terminal::readiness`).
const UNBLOCK_QUIET: Duration = Duration::from_millis(500);
const INPUT_BACKLOG: usize = 1024;
/// Replay is queued in pieces so the per-connection output cap applies to it as well.
const REPLAY_CHUNK: usize = 256 * 1024;
const OVERFLOW_NUDGE_EVERY: Duration = Duration::from_secs(1);

struct Record {
    spec: LaunchSpec,
    meta: Map<String, Value>,
    created_at_ms: u64,
    /// The change a Relaunch in progress will start with (skip-permissions, Startup
    /// Parameters). Persisted in its place, so a restart during the Relaunch restores what
    /// the user asked for.
    pending: Option<RelaunchChange>,
    /// The process a Relaunch started to replace this Terminal's, persisted as this
    /// Terminal's leader from the moment it exists until it is listed in its own right or
    /// confirmed gone: a restart in between ends it instead of running a second agent.
    replacement: Option<Leader>,
    /// A `term.close` was accepted: persisted (`closing`) before the close is acknowledged,
    /// so a restart in between ends the process instead of starting it again.
    close_intent: bool,
    /// Its rights (ADR-0023). Changed only under the registry lock (`super::rights`), and
    /// handed to a Relaunch's replacement under the lock that lists it.
    rights: TerminalRights,
    /// Bumped whenever the spec names another agent session (not saved): a read cursor of
    /// an earlier session is never taken again, also after a switch back (review F9).
    session_gen: u64,
}

struct TermIo {
    /// `None` for a Terminal restored without a process (see [`unresolved`]).
    master: Option<Box<dyn MasterPty + Send>>,
    arb: SizeArbiter,
}

struct TermOutput {
    replay: TerminalState,
    subs: HashMap<ConnId, Arc<Outbox>>,
    /// The connections attached to this Terminal after its process ended (its subscribers
    /// at the exit, and attaches since): a Relaunch of the ended Terminal hands them the new
    /// process (A15). A detach removes one.
    watchers: HashMap<ConnId, Arc<Outbox>>,
    /// Set when `term.exit` is published; no output follows it.
    exit_code: Option<i32>,
}

#[derive(Default)]
struct Life {
    closing: bool,
    /// A Relaunch is ending the process to start a replacement: its exit is held back.
    relaunching: bool,
    reader_done: bool,
    exited: Option<i32>,
    /// An exit held back for a Relaunch, published only if the Relaunch fails.
    held_exit: Option<i32>,
}

/// How a listed Terminal holds the agent session its spec names (capability
/// `term.open-existing`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionHold {
    /// Running, or in the middle of a Relaunch (its exit is held back): it is the session.
    Live,
    /// `term.close` is ending it: a new agent on the session would run next to it.
    Closing,
    /// Restored without a process, leftovers of its previous run maybe still running.
    Unresolved,
    /// Its process ended: it holds nothing.
    Ended,
}

impl Life {
    /// How a Terminal in this state holds its session; `unresolved` says it was restored
    /// without a process while its previous run's leader is kept.
    fn hold(&self, unresolved: bool) -> SessionHold {
        if self.closing {
            SessionHold::Closing
        } else if self.exited.is_none() || self.relaunching {
            SessionHold::Live
        } else if unresolved {
            SessionHold::Unresolved
        } else {
            SessionHold::Ended
        }
    }

    /// Whether a Relaunch may start on a Terminal in this state, also one whose process
    /// ended by itself (A1); `unresolved` (restored without a process while its previous
    /// run's leftovers may still run) never. `Ok(true)`: the process has ended.
    fn check_restart(&self, unresolved: bool) -> Result<bool, String> {
        if self.closing {
            Err("terminal is closing".into())
        } else if self.relaunching {
            Err("terminal is already relaunching".into())
        } else if self.exited.is_some() && unresolved {
            Err("terminal is unresolved: leftovers of its previous run may still be running".into())
        } else {
            Ok(self.exited.is_some())
        }
    }

    /// Whether this run is live: not exited, not closing, not relaunching.
    fn check_relaunch(&self) -> Result<(), String> {
        if self.exited.is_some() {
            Err("terminal has exited".into())
        } else if self.closing {
            Err("terminal is closing".into())
        } else if self.relaunching {
            Err("terminal is already relaunching".into())
        } else {
            Ok(())
        }
    }
}

/// An agent Terminal's screen model, for its Permission Prompts.
struct Screen {
    model: ScreenModel,
    agent: HookAgent,
}

impl Screen {
    /// The prompt the screen shows, if any, and its rows.
    fn read(&self) -> (Option<xshell_core::prompt::Found>, Vec<String>) {
        let rows = self.model.rows();
        (extract(self.agent, &rows), rows)
    }
}

/// How far the input thread got: inputs written, and the screen revision at the last write.
/// One lock, taken last and alone, so the two are read together.
type Written = Mutex<(u64, u64)>;

/// The first moment [`stamp_of`] counts from.
fn epoch() -> Instant {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// A moment as an atomic can hold it: nanoseconds since [`epoch`], plus one (0 is never).
fn stamp_of(at: Instant) -> u64 {
    at.saturating_duration_since(epoch()).as_nanos() as u64 + 1
}

/// The moment [`stamp_of`] gave `ns`; [`epoch`] for never (0).
fn moment_of(ns: u64) -> Instant {
    epoch() + Duration::from_nanos(ns.saturating_sub(1))
}

/// What the reply queue sees of a Terminal at one look (`Terminal::look`), read holding no
/// queue lock.
#[derive(Debug, Clone)]
pub(crate) struct Look {
    pub run: u64,
    pub readiness: Readiness,
    /// Since when what the reply depends on (the composer and its input, the readiness the
    /// screen shows: `Terminal::sync_reply_key`) has not changed and its input has been
    /// quiet; `None` while input is queued that the input thread has not written yet, or
    /// output was read that the screen has not taken yet. Output elsewhere on the screen
    /// (a spinner) does not count.
    pub quiet_since: Option<Instant>,
    /// What is typed in the agent's chat composer ([`composer_text_on`]), when the screen
    /// shows it.
    pub input: Option<String>,
    /// The reply revision the composer was read at (`Terminal::reply_rev`).
    pub rev: u64,
    /// The inputs the input thread had written then.
    pub written: u64,
    /// The prompt epoch ([`Terminal::prompt_epoch`]).
    pub prompt_epoch: u64,
    /// The Agent Status's stamp: it changes with every status change.
    pub status_stamp: u64,
    /// Moves with every pause and resume (a freeze, a thaw, a Relaunch begun or undone).
    pub pause: u64,
    /// Whether the agent is known to work (`Some(true)`) or known not to (`Some(false)`).
    pub working: Option<bool>,
    pub relaunching: bool,
    /// Why the readiness is not now, as far as the Terminal can tell (diagnostics only).
    pub wait: Option<WaitReason>,
    /// Input queued that the input thread has not written yet (`quiet_since` is `None`).
    pub input_queued: bool,
    /// Output read that the screen model has not taken yet (`quiet_since` is `None`).
    pub output_unfed: bool,
}

/// Why a reply cannot be typed now, as the Terminal sees it ([`Terminal::readiness`]): the
/// reply queue logs it when it changes (Lesani/xshell#169). Diagnostics only: nothing
/// decides on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitReason {
    /// The agent needs you: a needs-you status, a Permission Prompt current or on the screen.
    Prompt,
    /// A Relaunch is in progress.
    Relaunching,
    /// The Terminal ended or is closing.
    Ended,
    /// The agent is not run directly: no screen model.
    NoScreen,
    /// The agent has bracketed paste off.
    NoBracketedPaste,
    /// The screen does not end with a composer the recogniser knows (`composer_on`).
    NoComposer,
    /// The composer is recognised and holds something (a draft, a leftover paste), or a
    /// character's start is held back.
    Draft,
    /// A stopped paste was left open (Windows, B1): waiting for an empty settled composer.
    Blocked,
    /// The platform gate (`Daemon::reply_gate`) says later.
    Gate,
}

impl WaitReason {
    /// The name the log uses.
    pub fn name(self) -> &'static str {
        match self {
            WaitReason::Prompt => "needs-you",
            WaitReason::Relaunching => "relaunching",
            WaitReason::Ended => "ended",
            WaitReason::NoScreen => "no-screen",
            WaitReason::NoBracketedPaste => "no-bracketed-paste",
            WaitReason::NoComposer => "no-composer",
            WaitReason::Draft => "composer-not-empty",
            WaitReason::Blocked => "blocked",
            WaitReason::Gate => "gate",
        }
    }
}

/// What a reply's delivery was started on, checked again at its first write (screen held):
/// the run, the reply revision and the inputs written the reply queue saw, and the prompt
/// epoch at the reply's admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Basis {
    pub run: u64,
    pub rev: u64,
    pub written: u64,
    pub epoch: u64,
}

/// One delivery attempt of a reply, shared by the reply queue and the input thread, and
/// watched by the screen (`Terminal::reply_probe`) while the reply queue keeps it.
#[derive(Debug)]
pub(crate) struct Attempt {
    pub basis: Basis,
    /// What the composer showed of the reply.
    pub evidence: Evidence,
    /// A byte of the paste was written (set right after the write, before anything else).
    pub wrote: Arc<AtomicBool>,
    /// When the last piece of the paste was written ([`stamp_of`], under the screen lock, so
    /// before any output it causes is fed); 0 before.
    pub pasted_at: AtomicU64,
    /// The reply and its attempt number, for the log.
    pub reply: Uuid,
    pub attempt: u64,
    /// When Enter was first refused for an unsettled answer to the paste ([`stamp_of`]); 0
    /// while it never was. The log names the first refusal and the Enter after it.
    pub enter_waited: AtomicU64,
}

impl Attempt {
    #[cfg(test)]
    pub fn new(basis: Basis, expect: Expect) -> Attempt {
        Attempt::of(basis, expect, Uuid::nil(), 0)
    }

    /// An attempt of `reply`, its `attempt`-th.
    pub fn of(basis: Basis, expect: Expect, reply: Uuid, attempt: u64) -> Attempt {
        Attempt {
            basis,
            evidence: Evidence::new(expect),
            wrote: Arc::default(),
            pasted_at: AtomicU64::new(0),
            reply,
            attempt,
            enter_waited: AtomicU64::new(0),
        }
    }
}

/// A hold on a Terminal's reply watch (`Terminal::reply_watch`): while any is held, every
/// screen update of the Terminal, and of a replacement a Relaunch starts, is examined for a
/// prompt (the prompt epoch) and for the reply composer, and pokes the reply worker. Each
/// reply holds one from before its admission's checks until its final state; holds are
/// counted, so none undoes another.
#[derive(Debug)]
pub(crate) struct WatchHold(Arc<AtomicUsize>);

impl WatchHold {
    pub fn new(count: &Arc<AtomicUsize>) -> WatchHold {
        count.fetch_add(1, Ordering::SeqCst);
        WatchHold(count.clone())
    }
}

impl Drop for WatchHold {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The shared side of a reply write fence (`Daemon::reply_fence`, `Terminal::write_fence`).
pub(crate) fn fence_shared<T>(f: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    f.read().unwrap_or_else(|e| e.into_inner())
}

/// The exclusive side: no reply write is between its check and its syscall while it is held.
pub(crate) fn fence_exclusive<T>(f: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    f.write().unwrap_or_else(|e| e.into_inner())
}

/// One item for a Terminal's input thread.
pub(crate) enum Input {
    /// Bytes written as they are.
    Bytes(Vec<u8>),
    /// A prompt answer of the agent surface: written only while its sender still holds the
    /// right, checked under the rights fence right before each write (review F3).
    Keys(Box<Keys>),
    /// A reply from the Chat View (`term.submit`).
    Submit(Box<Submit>),
}

/// A guarded prompt answer ([`Input::Keys`]).
pub(crate) struct Keys {
    pub data: Vec<u8>,
    /// Writes what the PTY takes now if the sender still may: the refusal ([`REVOKED`]), or
    /// the write's result.
    pub gate: KeysGate,
}

/// Makes the gate of a guarded prompt answer for its check (given by the agent surface,
/// which knows the Daemon and the Terminal).
pub(crate) type KeysGateFactory = Box<dyn FnOnce(WriteCheck) -> KeysGate + Send>;

pub(crate) type KeysGate =
    Box<dyn FnMut(&mut WriteNow<'_>) -> Result<std::io::Result<usize>, String> + Send>;

/// Which write of a reply the gate runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubmitStep {
    /// A piece of the paste, after checking the agent still accepts the reply.
    Paste,
    /// The first piece of a file's paste: as [`SubmitStep::Paste`], and the images
    /// attached in the composer are counted under the same check, as the baseline the file
    /// must add one to.
    PasteFile,
    /// Enter, after the pause, after checking again.
    Enter,
    /// The rest of a paste that was stopped: whatever completes the bracketed paste frame
    /// (`ESC [201~`), written whatever the readiness, so the agent never stays inside a
    /// paste that swallows the next key.
    Close,
}

/// One write of a reply: what the PTY takes now, without blocking.
pub(crate) type WriteNow<'a> = dyn FnMut() -> std::io::Result<usize> + 'a;
/// Runs a write of a reply with the agent's readiness held (checked, except to
/// [`SubmitStep::Close`]): the refusal, or the write's result.
type SubmitGate =
    Box<dyn FnMut(SubmitStep, &mut WriteNow<'_>) -> Result<std::io::Result<usize>, String> + Send>;
/// How a reply's delivery ended, reported once ([`Submit`]'s `done`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SubmitOutcome {
    /// Paste and Enter were written.
    Typed,
    /// Nothing was written, for this reason (a refusal, or the Terminal ended): the reply
    /// may be tried again.
    NotTyped(String),
    /// Some of the paste was written but Enter was not: never typed again.
    Unconfirmed,
    /// As [`SubmitOutcome::Unconfirmed`], because its sender lost the right to the Terminal
    /// between the paste and Enter (ADR-0023, review F8): the text stays in the agent's input
    /// box, nothing removes it, and replies of others behind it stay queued.
    Withheld,
}

pub(crate) type SubmitDone = Box<dyn FnOnce(SubmitOutcome) + Send>;
/// Reads the agent console's input mode before a reply's writes ([`SubmitStep::Paste`] for
/// the paste, [`SubmitStep::Enter`] for Enter), with nothing held: `Ok` with how long the
/// reading took when it allows them, the refusal otherwise. A reading allows writes only
/// while it is fresh (see [`MODE_STALE`]).
pub(crate) type SubmitVet = Box<dyn FnMut(SubmitStep) -> Result<Duration, String> + Send>;
/// The gate's refusal of a write whose reading of the input mode is stale (older than
/// `Config::mode_fresh`, or spent by a write the PTY did not take): the mode is read again
/// before the write is tried again. Never an outcome.
pub(crate) const MODE_STALE: &str = "input mode reading is stale";
/// The gate's refusal of Enter while the agent's answer to the paste has not settled
/// (`Terminal::unsettled`): Enter is tried again after [`SUBMIT_WAIT`], for at most
/// `Submit::settle_max`, then withheld. Never an outcome.
pub(crate) const SETTLING: &str = "the screen has not settled since the paste";
/// How long Enter waits for the screen to settle after the paste
/// (`Config::submit_settle_max`).
pub(crate) const SUBMIT_SETTLE_MAX: Duration = Duration::from_secs(1);
/// How many stale refusals in a row a reply takes before it stops.
const MODE_STALE_MAX: usize = 8;
/// Whether a reply's `n`-th file (from 1) shows attached in the agent's composer: `Ok(false)`
/// not yet, an `Err` when the reply must stop (the agent needs you, the Terminal ended).
pub(crate) type SubmitAttach = Box<dyn FnMut(usize) -> Result<bool, String> + Send>;
/// How long a reply waits for a file to show attached (`Config::submit_attach_timeout`).
pub(crate) const SUBMIT_ATTACH_TIMEOUT: Duration = Duration::from_secs(10);

/// A paste is written in pieces of at most this many bytes, each under its own check.
const SUBMIT_CHUNK: usize = 1024;
/// How long the input thread waits (holding nothing) when the PTY takes no more input.
const SUBMIT_WAIT: Duration = Duration::from_millis(10);
/// A PTY that takes nothing of a reply for this long ends it (`Config::submit_stall`).
pub(crate) const SUBMIT_STALL: Duration = Duration::from_secs(10);
/// The end of a bracketed paste.
const PASTE_END: &[u8] = b"\x1b[201~";
/// The start of a bracketed paste.
const PASTE_START: &[u8] = b"\x1b[200~";

/// A reply typed by the input thread: the paste, a pause, then Enter. Every write runs inside
/// the gate, which holds the agent's readiness while it checks it and writes, so nothing the
/// check did not see lands before the write. A paste stopped part way is completed with
/// [`PASTE_END`] (never with more of the text, never with Enter); if even that cannot be
/// written within `stall`, `stuck` is called. `done` gets the outcome exactly once: `Ok` once
/// Enter was written; the refusal when nothing was written; [`SUBMIT_UNCONFIRMED`] when (part
/// of) the paste was written but Enter was not (also when the Terminal ends with the reply
/// half typed).
pub(crate) struct Submit {
    /// Everything typed before Enter: one or more bracketed pastes (`frames`), with a space
    /// typed after each file's.
    pub paste: Vec<u8>,
    frames: Vec<Range<usize>>,
    text_spans: Vec<Range<usize>>,
    on_text: Option<Box<dyn FnOnce() + Send>>,
    /// Offsets in `paste` after which `attach` must answer `true` before more is typed.
    waits: Vec<usize>,
    /// Whether the `n`-th file (from 1) shows attached; an `Err` stops the reply. Called
    /// with nothing held, every [`SUBMIT_WAIT`], for at most `attach_timeout`.
    attach: Option<SubmitAttach>,
    pub attach_timeout: Duration,
    pub enter_after: Duration,
    /// How long Enter is tried again while the gate answers [`SETTLING`].
    pub settle_max: Duration,
    pub stall: Duration,
    pub gate: SubmitGate,
    /// Windows: reads the input mode before the paste, again before Enter, and again
    /// whenever a reading went stale. `None`: no reading (Unix).
    pub vet: Option<SubmitVet>,
    done: Option<SubmitDone>,
    stuck: Option<Box<dyn FnOnce() + Send>>,
    /// Windows (fine-windows-replies B1): a stopped paste is completed only after a fresh
    /// reading of its own, and only while the gate verifies the same reader; otherwise
    /// nothing is written and `blocked` is called.
    pub close_verified: bool,
    blocked: Option<Box<dyn FnOnce() + Send>>,
    /// Some of the paste was written.
    pasted: bool,
    /// The gate refused a write with [`REVOKED`].
    withheld: bool,
    /// Set by the gate right after a positive write of the paste, before anything else.
    pub wrote: Arc<AtomicBool>,
    /// Each bracketed paste's start and end marker is a piece of its own, and no piece ends
    /// inside a UTF-8 character (Windows: the ConPTY's input decoder is not trusted with a
    /// marker or a character split across two reads).
    pub markers_alone: bool,
    /// The most bytes one piece of the paste has ([`SUBMIT_CHUNK`]; a probe makes it less).
    pub max_piece: usize,
}

impl Submit {
    pub fn new(typing: Typing, enter_after: Duration, gate: SubmitGate, done: SubmitDone) -> Self {
        Self {
            paste: typing.bytes,
            frames: typing.frames,
            text_spans: typing.text_spans,
            on_text: None,
            waits: typing.waits,
            attach: None,
            attach_timeout: SUBMIT_ATTACH_TIMEOUT,
            enter_after,
            settle_max: SUBMIT_SETTLE_MAX,
            stall: SUBMIT_STALL,
            gate,
            vet: None,
            done: Some(done),
            stuck: None,
            close_verified: false,
            blocked: None,
            pasted: false,
            withheld: false,
            wrote: Arc::default(),
            markers_alone: false,
            max_piece: SUBMIT_CHUNK,
        }
    }

    /// Whether a file's paste starts at `off`.
    fn file_starts_at(&self, off: usize) -> bool {
        self.frames
            .iter()
            .any(|f| f.start == off && self.waits.contains(&f.end))
    }

    /// Wait at each file with `attach`.
    pub fn on_attach(mut self, attach: SubmitAttach) -> Self {
        self.attach = Some(attach);
        self
    }

    /// Call `stuck` when a stopped paste cannot be completed.
    pub fn on_stuck(mut self, stuck: Box<dyn FnOnce() + Send>) -> Self {
        self.stuck = Some(stuck);
        self
    }

    /// Complete a stopped paste only for the same verified reader (`close_verified`); call
    /// `blocked` when that cannot be verified and nothing was written.
    pub fn on_blocked(mut self, blocked: Box<dyn FnOnce() + Send>) -> Self {
        self.close_verified = true;
        self.blocked = Some(blocked);
        self
    }

    fn block(&mut self) {
        if let Some(b) = self.blocked.take() {
            b();
        }
    }

    /// Report how the reply ended: `Ok` once Enter was written; an `Err` is
    /// [`SubmitOutcome::NotTyped`] when nothing of the paste was written, else
    /// [`SubmitOutcome::Unconfirmed`] whatever it says.
    fn finish(&mut self, r: Result<(), String>) {
        let outcome = match r {
            Ok(()) => SubmitOutcome::Typed,
            Err(_) if self.withheld && (self.pasted || self.wrote.load(Ordering::SeqCst)) => {
                SubmitOutcome::Withheld
            }
            Err(_) if self.pasted || self.wrote.load(Ordering::SeqCst) => {
                SubmitOutcome::Unconfirmed
            }
            Err(e) => SubmitOutcome::NotTyped(e),
        };
        if let Some(done) = self.done.take() {
            done(outcome);
        }
    }

    /// Nothing written yet: not typed, for `e`; else the outcome is unknown.
    fn stop(&mut self, e: String) {
        self.finish(Err(e));
    }
}

impl Drop for Submit {
    /// Never written to the end: the input thread stopped (the Terminal ended).
    fn drop(&mut self) {
        self.stop("terminal has exited".into());
    }
}

impl Submit {
    /// Where the next piece of the paste after its first `off` bytes ends: at most
    /// `max_piece` on, and never across the start or end of a bracketed paste. With
    /// `markers_alone`, never across the end of a start marker or the start of an end marker
    /// either, and never inside a UTF-8 character.
    fn piece_end(&self, off: usize) -> usize {
        let alone = self.markers_alone;
        if alone {
            // A marker (or what is left of one) is a piece of its own, whatever its length.
            if let Some(f) = self.frames.iter().find(|f| f.start <= off && off < f.end) {
                let (body, tail) = (f.start + PASTE_START.len(), f.end - PASTE_END.len());
                if off < body {
                    return body;
                }
                if off >= tail {
                    return f.end;
                }
            }
        }
        let end = self
            .frames
            .iter()
            .flat_map(|f| {
                let (body, tail) = (f.start + PASTE_START.len(), f.end - PASTE_END.len());
                if alone {
                    vec![f.start, body, tail, f.end]
                } else {
                    vec![f.start, f.end]
                }
            })
            .filter(|&b| b > off)
            .fold(
                (off + self.max_piece.max(1)).min(self.paste.len()),
                usize::min,
            );
        if !alone {
            return end;
        }
        // Back to the start of a character cut at `end`; on to its end when the piece is
        // shorter than the character.
        let inside = |i: usize| self.paste.get(i).is_some_and(|b| (b & 0xC0) == 0x80);
        let mut cut = end;
        while cut > off + 1 && inside(cut) {
            cut -= 1;
        }
        if inside(cut) {
            cut = end;
            while inside(cut) {
                cut += 1;
            }
        }
        cut
    }

    /// What completes the paste once its first `off` bytes were written: the bracketed
    /// paste `off` is inside of completed ([`paste_close`]); nothing between two.
    fn close_at(&self, off: usize) -> Vec<u8> {
        self.frames
            .iter()
            .find(|f| f.start < off && off < f.end)
            .map(|f| paste_close(&self.paste[f.clone()], off - f.start))
            .unwrap_or_default()
    }
}

/// The bracketed paste `text` is typed as.
fn bracketed(text: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(text.len() + 12);
    v.extend_from_slice(PASTE_START);
    v.extend_from_slice(text.as_bytes());
    v.extend_from_slice(PASTE_END);
    v
}

/// What a reply types before Enter: `bytes`, made of the bracketed pastes at `frames` and
/// what is typed between them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Typing {
    bytes: Vec<u8>,
    frames: Vec<Range<usize>>,
    text_spans: Vec<Range<usize>>,
    /// Where a file's paste ends: nothing more is typed until the agent shows that file
    /// attached.
    waits: Vec<usize>,
    /// A message of the agent surface: checked right before each write of its paste and
    /// its Enter, under the rights fence (`super::rights_fence`).
    guard: Option<WriteCheck>,
}

/// Why a guarded reply or key was not written: its sender lost the right to the Terminal
/// (or the Terminal was relaunched since it was admitted).
pub(crate) const REVOKED: &str = "the sender's right to this terminal was taken back";

impl Typing {
    /// Each of `paths` (as [`typed_path`] gives them) as a bracketed paste of its own
    /// followed by a space, then `text` as one if there is one. Codex attaches an image
    /// only when a paste is exactly its path; Claude Code reads a pasted image path too, but
    /// asynchronously, and drops an Enter that comes while it reads: after each path's
    /// paste the reply waits until the image shows attached ([`SubmitAttach`]).
    /// Everything it types before Enter (tests).
    #[cfg(test)]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// This reply, checked by `guard` before each of its writes.
    pub fn guarded(mut self, guard: WriteCheck) -> Self {
        self.guard = Some(guard);
        self
    }

    pub fn reply(paths: &[String], text: Option<&str>) -> Self {
        let mut t = Typing {
            bytes: Vec::new(),
            frames: Vec::new(),
            text_spans: Vec::new(),
            waits: Vec::new(),
            guard: None,
        };
        let paste = |t: &mut Typing, s: &str| {
            let start = t.bytes.len();
            t.bytes.extend(bracketed(s));
            t.frames.push(start..t.bytes.len());
        };
        for p in paths {
            paste(&mut t, p);
            t.waits.push(t.bytes.len());
            t.bytes.push(b' ');
        }
        if let Some(text) = text {
            let body = t.bytes.len() + PASTE_START.len();
            t.text_spans = text
                .char_indices()
                .filter(|(_, c)| !c.is_control())
                .map(|(i, c)| body + i..body + i + c.len_utf8())
                .collect();
            paste(&mut t, &pasted_text(text));
        }
        t
    }

    /// `text` alone.
    #[cfg(test)]
    pub fn text(text: &str) -> Self {
        Self::reply(&[], Some(text))
    }
}

/// Whether `text`'s last word starts with `@` (`look at @read`). Typed as it is, the caret
/// stays in that word: Claude Code opens its file menu for it a frame or more later, Codex
/// at once (one that matches nothing too), and Enter would pick from the menu. Typed with a
/// space after it, neither agent opens a menu, Enter sends the text as typed and both drop
/// the space (`claude-2.1.337-at-read-space`, `codex-0.174.0-at-read-space`).
/// A bare `@` is not a mention: nothing is added after it.
fn ends_in_mention(text: &str) -> bool {
    text.rsplit(char::is_whitespace)
        .next()
        .is_some_and(|w| w.len() > 1 && w.starts_with('@'))
}

/// What a reply's paste carries for its text: the text, with a space after a final `@` word
/// ([`ends_in_mention`]). An agent's collapsed paste counts these characters
/// (`replies::Expect::of`).
pub(crate) fn pasted_text(text: &str) -> std::borrow::Cow<'_, str> {
    if ends_in_mention(text) {
        format!("{text} ").into()
    } else {
        text.into()
    }
}

/// How the path of a dropped file is typed: as it is when every character is one no agent
/// reads specially (letters, digits, `/._-+,@:%=~`); otherwise in double quotes with `"` and
/// `\` escaped by `\`. Claude Code strips the outer quotes and then the backslash escapes;
/// Codex reads a pasted path as one shell word. `None` for a path with a control character
/// (ESC, a newline…), which is never typed.
pub(crate) fn typed_path(path: &str) -> Option<String> {
    if path.chars().any(char::is_control) {
        return None;
    }
    let plain = |c: char| c.is_alphanumeric() || "/._-+,@:%=~".contains(c);
    if path.chars().all(plain) {
        return Some(path.to_string());
    }
    let mut q = String::with_capacity(path.len() + 2);
    q.push('"');
    for c in path.chars() {
        if c == '"' || c == '\\' {
            q.push('\\');
        }
        q.push(c);
    }
    q.push('"');
    Some(q)
}

/// What completes `paste` (a bracketed paste) once its first `off` bytes were written:
/// the rest of its start marker, the rest of a character cut in two, and its end marker.
fn paste_close(paste: &[u8], off: usize) -> Vec<u8> {
    let end_at = paste.len() - PASTE_END.len();
    if off >= end_at {
        return paste[off..].to_vec();
    }
    let mut to = off.max(PASTE_START.len());
    while to < end_at && (paste[to] & 0xC0) == 0x80 {
        to += 1;
    }
    let mut v = paste[off..to].to_vec();
    v.extend_from_slice(PASTE_END);
    v
}

/// The PTY's input end, as the input thread writes it.
pub(crate) trait PtyIn: Write {
    /// Write what the PTY takes now, without blocking: `WouldBlock` when it takes nothing,
    /// `Unsupported` when it cannot write without blocking (a reply is then never written).
    fn write_now(&mut self, data: &[u8]) -> std::io::Result<usize>;

    /// Test hook: log a line to the backpressure probe's trace, if it has one.
    fn trace(&mut self, _line: &dyn Fn() -> String) {}
}

/// A Terminal's PTY writer. Unix: with its own descriptor of the PTY master for writes that
/// must not block (`O_NONBLOCK` is set only for that one write; the reader, which shares the
/// open file, retries a read that would block meanwhile). Windows: with its own handle of the
/// ConPTY's input pipe, set to `PIPE_NOWAIT` only for that one write.
struct PtyWriter {
    w: Box<dyn Write + Send>,
    #[cfg(unix)]
    fd: Option<std::os::fd::OwnedFd>,
    #[cfg(windows)]
    pipe: Option<std::os::windows::io::OwnedHandle>,
    /// Test hook: the backpressure probe's trace (`ProbeSeams::trace`).
    #[cfg(any(test, debug_assertions))]
    trace: Option<std::path::PathBuf>,
}

impl Write for PtyWriter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.w.write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.w.flush()
    }
}

impl PtyIn for PtyWriter {
    fn write_now(&mut self, data: &[u8]) -> std::io::Result<usize> {
        #[cfg(unix)]
        if let Some(fd) = &self.fd {
            use std::os::fd::AsRawFd;
            let r = nonblocking_write(fd.as_raw_fd(), data);
            #[cfg(any(test, debug_assertions))]
            self.trace(&|| format!("nowait len={} {} avail=-", data.len(), shown(&r)));
            return r;
        }
        #[cfg(windows)]
        if let Some(pipe) = &self.pipe {
            let r = win::nowait_write(pipe, data);
            #[cfg(any(test, debug_assertions))]
            if self.trace.is_some() {
                let avail = win::pipe_backlog(pipe).unwrap_or_else(|| "?".into());
                self.trace(&|| format!("nowait len={} {} avail={avail}", data.len(), shown(&r)));
            }
            return r;
        }
        // Never a blocking write in its place: it could block holding the agent's state.
        let _ = data;
        Err(std::io::ErrorKind::Unsupported.into())
    }

    #[cfg(any(test, debug_assertions))]
    fn trace(&mut self, line: &dyn Fn() -> String) {
        probe_trace(self.trace.as_deref(), line);
    }
}

/// A write's result as the probe's trace shows it.
#[cfg(any(test, debug_assertions))]
fn shown(r: &std::io::Result<usize>) -> String {
    match r {
        Ok(n) => format!("ok={n}"),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => "wouldblock".into(),
        Err(e) => format!("err={e}"),
    }
}

/// Test hook: append `line` (with the time since the Unix epoch, in ms) to the backpressure
/// probe's trace `path`, if there is one.
#[cfg(any(test, debug_assertions))]
pub(crate) fn probe_trace(path: Option<&Path>, line: &dyn Fn() -> String) {
    let Some(p) = path else {
        return;
    };
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(p)
    {
        let _ = writeln!(f, "{} {}", now_ms(), line());
    }
}

/// One `write(2)` to `fd` with `O_NONBLOCK` set for it.
#[cfg(unix)]
fn nonblocking_write(fd: std::os::fd::RawFd, data: &[u8]) -> std::io::Result<usize> {
    // SAFETY: `fd` is a descriptor this Terminal owns; `data` is valid for its length.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let n = libc::write(fd, data.as_ptr().cast(), data.len());
        let err = std::io::Error::last_os_error();
        libc::fcntl(fd, libc::F_SETFL, flags);
        if n < 0 {
            Err(err)
        } else {
            Ok(n as usize)
        }
    }
}

/// What one gated write of a reply came to.
enum Step {
    Wrote(usize),
    /// The PTY took nothing.
    Full,
    Refused(String),
}

fn gated(
    s: &mut Submit,
    step: SubmitStep,
    w: &mut dyn PtyIn,
    data: &[u8],
) -> std::io::Result<Step> {
    match (s.gate)(step, &mut || w.write_now(data)) {
        Err(e) => {
            if e == REVOKED {
                s.withheld = true;
            }
            Ok(Step::Refused(e))
        }
        Ok(Ok(0)) => Ok(Step::Full),
        Ok(Ok(n)) => Ok(Step::Wrote(n)),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::Unsupported => {
            Ok(Step::Refused(SUBMIT_NO_NONBLOCK.into()))
        }
        Ok(Err(e))
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
            ) =>
        {
            Ok(Step::Full)
        }
        Ok(Err(e)) => Err(e),
    }
}

/// Complete a paste stopped after its first `off` bytes ([`paste_close`]), under the gate's
/// locks but whatever the readiness, then report the unknown outcome. If the PTY takes
/// nothing of it for `stall`, the Terminal's replies are stuck.
///
/// With `close_verified` (Windows, fine-windows-replies B1) every write of it follows a
/// fresh reading of its own (VT input, the reader attached), and the gate writes it only for
/// the same live reader (`Terminal::write_if_ready`); a reading or a gate that refuses ends
/// it with nothing more written (no end marker, no rest of a split character), and
/// `blocked` stops automatic delivery to the Terminal.
fn close_paste(
    mut s: Box<Submit>,
    w: &mut dyn PtyIn,
    off: usize,
    sleep: &dyn Fn(Duration),
) -> std::io::Result<()> {
    let rest = s.close_at(off);
    let (mut done, mut waited, mut stale) = (0, Duration::ZERO, 0);
    while done < rest.len() {
        if s.close_verified && vet(&mut s, SubmitStep::Close).is_err() {
            s.block();
            break;
        }
        match gated(&mut s, SubmitStep::Close, w, &rest[done..])? {
            Step::Wrote(n) => {
                done += n;
                (waited, stale) = (Duration::ZERO, 0);
            }
            Step::Full if waited < s.stall => {
                sleep(SUBMIT_WAIT);
                waited += SUBMIT_WAIT;
            }
            Step::Refused(e) if e == MODE_STALE && stale < MODE_STALE_MAX => stale += 1,
            Step::Refused(_) if s.close_verified => {
                s.block();
                break;
            }
            Step::Full | Step::Refused(_) => {
                if let Some(stuck) = s.stuck.take() {
                    stuck();
                }
                break;
            }
        }
    }
    s.finish(Err(SUBMIT_UNCONFIRMED.into()));
    Ok(())
}

/// Wait until the reply's `n`-th file shows attached: polled holding nothing, every
/// [`SUBMIT_WAIT`], for at most `attach_timeout`. `false` when it did not, or the reply must
/// stop.
fn wait_attached(s: &mut Submit, n: usize, sleep: &dyn Fn(Duration)) -> bool {
    let timeout = s.attach_timeout;
    let Some(attach) = s.attach.as_mut() else {
        return true;
    };
    let mut waited = Duration::ZERO;
    loop {
        match attach(n) {
            Ok(true) => return true,
            Ok(false) if waited < timeout => {
                sleep(SUBMIT_WAIT);
                waited += SUBMIT_WAIT;
            }
            Ok(false) | Err(_) => return false,
        }
    }
}

/// Write one input item. A [`Submit`] is the paste, in pieces, and `enter_after` later
/// (`sleep`) a separate `\r`: Enter must not arrive in the same read as the paste (the agent
/// would take it as part of it), nor after the agent stopped accepting the reply (it would
/// answer whatever took the composer's place), nor before the agent's answer to the paste
/// settled (the gate refuses it with [`SETTLING`] until then, for at most `settle_max`:
/// a menu the paste opens is drawn after its text). Each write runs in the gate, with readiness
/// checked and held, and never blocks: when the PTY takes nothing the thread waits holding
/// nothing and checks again. A paste stopped part way is completed ([`close_paste`]). An
/// error stops the input thread.
///
/// With a vet (Windows), the agent console's input mode is read before every write of the
/// paste (each piece, each retry, and again after the gate's [`MODE_STALE`]), and once more
/// after the pause, before Enter (and before every retry of Enter): a reading allows one
/// write at most. A reading that refuses before anything was written is the outcome; one
/// that refuses later stops the reply: the paste is completed and Enter withheld.
pub(crate) fn write_item(
    w: &mut dyn PtyIn,
    item: Input,
    sleep: &dyn Fn(Duration),
) -> std::io::Result<()> {
    let mut s = match item {
        Input::Bytes(data) => {
            w.trace(&|| format!("block start {}", data.len()));
            let r = w.write_all(&data).and_then(|_| w.flush());
            w.trace(&|| match &r {
                Ok(()) => "block done".into(),
                Err(e) => format!("block err={e}"),
            });
            return r;
        }
        Input::Keys(k) => return write_keys(w, *k, sleep),
        Input::Submit(s) => s,
    };
    let (mut off, mut waited, mut stale) = (0, Duration::ZERO, 0);
    while off < s.paste.len() {
        // A reading allows one write: every piece, and every retry of one, follows a
        // reading of its own (always allowed without a vet).
        match vet(&mut s, SubmitStep::Paste) {
            // A reading taken to retry counts towards the stall.
            Ok(took) if waited > Duration::ZERO => waited += took,
            Ok(_) => {}
            Err(e) if off == 0 => {
                s.stop(e);
                return Ok(());
            }
            Err(_) => return close_paste(s, w, off, sleep),
        }
        let piece = s.paste[off..s.piece_end(off)].to_vec();
        let step = if s.file_starts_at(off) {
            SubmitStep::PasteFile
        } else {
            SubmitStep::Paste
        };
        match gated(&mut s, step, w, &piece)? {
            Step::Wrote(n) => {
                // Recorded first: nothing below may make written bytes look unwritten.
                s.pasted = true;
                // The gate has released readiness locks. Only actual user text spans count,
                // including a positive partial write; never wrappers or attachment paths.
                if s.text_spans
                    .iter()
                    .any(|r| r.start < off + n && off < r.end)
                {
                    if let Some(on_text) = s.on_text.take() {
                        on_text();
                    }
                }
                off += n;
                (waited, stale) = (Duration::ZERO, 0);
                if let Some(k) = s.waits.iter().position(|&w| w == off) {
                    if !wait_attached(&mut s, k + 1, sleep) {
                        // At the end of a paste: nothing to complete, nothing more typed.
                        return close_paste(s, w, off, sleep);
                    }
                }
                continue;
            }
            Step::Full if waited < s.stall => {
                sleep(SUBMIT_WAIT);
                waited += SUBMIT_WAIT;
                continue;
            }
            Step::Refused(e) if e == MODE_STALE && stale < MODE_STALE_MAX => {
                stale += 1;
                continue;
            }
            Step::Refused(e) if e == UNFED && waited < s.stall => {
                sleep(SUBMIT_WAIT);
                waited += SUBMIT_WAIT;
                continue;
            }
            Step::Refused(e) if e == MODE_STALE && off == 0 => s.stop(SUBMIT_NO_VT_INPUT.into()),
            Step::Refused(e) if off == 0 => s.stop(e),
            Step::Full if off == 0 => s.stop("input backlog full".into()),
            Step::Refused(_) | Step::Full => return close_paste(s, w, off, sleep),
        }
        return Ok(());
    }
    sleep(s.enter_after);
    // Enter is one write: every try of it (the first, after a pause, after a stale
    // reading, while the screen settles) follows a reading of its own, taken after the
    // whole paste was written.
    let (mut waited, mut stale, mut settling) = (Duration::ZERO, 0, Duration::ZERO);
    loop {
        match vet(&mut s, SubmitStep::Enter) {
            Ok(took) if waited > Duration::ZERO => waited += took,
            Ok(_) => {}
            Err(_) => {
                s.finish(Err(SUBMIT_UNCONFIRMED.into()));
                return Ok(());
            }
        }
        match gated(&mut s, SubmitStep::Enter, w, b"\r")? {
            Step::Wrote(_) => break,
            Step::Full if waited < s.stall => {
                sleep(SUBMIT_WAIT);
                waited += SUBMIT_WAIT;
            }
            Step::Refused(e) if e == MODE_STALE && stale < MODE_STALE_MAX => stale += 1,
            Step::Refused(e) if (e == SETTLING || e == UNFED) && settling < s.settle_max => {
                sleep(SUBMIT_WAIT);
                settling += SUBMIT_WAIT;
            }
            Step::Refused(_) | Step::Full => {
                s.finish(Err(SUBMIT_UNCONFIRMED.into()));
                return Ok(());
            }
        }
    }
    s.finish(Ok(()));
    Ok(())
}

/// Write a guarded prompt answer: each write through its gate, without blocking; a refusal
/// before the first byte drops it (nothing is written), one after it the rest (a key is not
/// left half typed). A PTY that takes nothing for [`SUBMIT_STALL`] drops what is left.
fn write_keys(w: &mut dyn PtyIn, mut k: Keys, sleep: &dyn Fn(Duration)) -> std::io::Result<()> {
    let (mut off, mut waited) = (0, Duration::ZERO);
    while off < k.data.len() {
        let rest = k.data[off..].to_vec();
        match (k.gate)(&mut || w.write_now(&rest)) {
            Err(e) if off == 0 => {
                crate::log!("INFO", "a prompt answer was not typed: {e}");
                return Ok(());
            }
            Err(_) => {
                // The rest whatever the right: a key half typed would be worse.
                return w.write_all(&rest).and_then(|_| w.flush());
            }
            Ok(Ok(n)) if n > 0 => {
                off += n;
                waited = Duration::ZERO;
            }
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::Unsupported => {
                crate::log!(
                    "INFO",
                    "a prompt answer was not typed: {SUBMIT_NO_NONBLOCK}"
                );
                return Ok(());
            }
            Ok(Err(e))
                if !matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) =>
            {
                return Err(e)
            }
            Ok(_) if waited < SUBMIT_STALL => {
                sleep(SUBMIT_WAIT);
                waited += SUBMIT_WAIT;
            }
            Ok(_) => {
                crate::log!(
                    "WARN",
                    "a prompt answer was not typed: the terminal takes no input"
                );
                return Ok(());
            }
        }
    }
    w.flush()
}

/// The reply's reading of the input mode before a write of `step`: [`Submit::vet`], or
/// none (always allowed).
fn vet(s: &mut Submit, step: SubmitStep) -> Result<Duration, String> {
    match s.vet.as_mut() {
        Some(v) => v(step),
        None => Ok(Duration::ZERO),
    }
}

/// `m` locked; when `note` and it was held by another thread, `waited` is set.
fn lock_noting_wait<'a, T>(
    m: &'a Mutex<T>,
    note: bool,
    waited: &mut bool,
    on_wait: impl FnOnce(),
) -> std::sync::MutexGuard<'a, T> {
    if note {
        match m.try_lock() {
            Ok(g) => return g,
            Err(std::sync::TryLockError::WouldBlock) => {
                *waited = true;
                on_wait();
            }
            Err(std::sync::TryLockError::Poisoned(e)) => panic!("poisoned lock: {e}"),
        }
    }
    m.lock().unwrap()
}

/// Test hook: the backpressure probe's pause of a Terminal's output reader, before its next
/// read (`ProbeSeams::drain_pause`): while the file exists, for at most 30 s (then the file
/// is removed). Nothing is held.
#[cfg(any(test, debug_assertions))]
fn drain_pause(d: &Daemon) {
    let seams = &d.cfg.submit_probe.seams;
    let Some(p) = seams.drain_pause.as_deref() else {
        return;
    };
    if !p.exists() {
        return;
    }
    probe_trace(seams.trace.as_deref(), &|| "drain paused".into());
    let until = Instant::now() + Duration::from_secs(30);
    while p.exists() {
        if Instant::now() >= until {
            let _ = std::fs::remove_file(p);
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    probe_trace(seams.trace.as_deref(), &|| "drain resumed".into());
}

/// What a reply's last reading of the input mode allows: one write of its paste, its Enter
/// or the completion of a stopped paste, while the reading is fresh. Shared by the reply's
/// vet, which sets it, and its gate, which checks it with the agent's readiness held. Locked
/// last, never across another lock.
#[derive(Default)]
struct ReplyMode(Mutex<Option<(SubmitStep, Instant)>>);

/// The kind of write a reading allows (a file's paste is a paste).
fn mode_kind(step: SubmitStep) -> SubmitStep {
    match step {
        SubmitStep::PasteFile => SubmitStep::Paste,
        s => s,
    }
}

impl ReplyMode {
    /// A reading allows one write of `step`'s kind. It is as old as `from`: a time no later
    /// than the mode was sampled (the helper's start).
    fn allow(&self, step: SubmitStep, from: Instant) {
        *self.0.lock().unwrap() = Some((mode_kind(step), from));
    }

    /// The reading allows nothing more.
    fn spend(&self) {
        *self.0.lock().unwrap() = None;
    }

    /// Whether a write of `step` is allowed: by a reading for it no older than `fresh`.
    fn allows(&self, step: SubmitStep, fresh: Duration) -> bool {
        let want = mode_kind(step);
        matches!(*self.0.lock().unwrap(), Some((k, at)) if k == want && at.elapsed() <= fresh)
    }
}

pub(crate) struct Terminal {
    pub id: Uuid,
    record: Mutex<Record>,
    io: Mutex<TermIo>,
    out: Mutex<TermOutput>,
    input: Mutex<Option<SyncSender<Input>>>,
    /// The session leader; portable-pty runs it under `setsid`, so it is also the pgid.
    pid: Option<u32>,
    /// The secret of this run in its environment (`XSHELL_TERMINAL_KEY`, ADR-0023): proves a
    /// caller of the agent surface is this run. Memory only.
    caller_key: String,
    start_time: Option<u64>,
    life: Mutex<Life>,
    life_cv: Condvar,
    nudge_pending: AtomicBool,
    last_overflow_nudge: Mutex<Option<Instant>>,
    persist_pending: AtomicBool,
    /// The most a Mobile is replayed (`Config::mobile_replay_cap`).
    mobile_replay_cap: usize,
    /// For a Terminal restored without a process: the previous run's leader, kept in the
    /// state file so a later start retries ending it.
    kept_leader: Option<Leader>,
    /// This process's run: unique per Daemon start and process, so a hook of a process a
    /// Relaunch or restart replaced never reports for its successor.
    pub run: u64,
    /// The Agent Status of this run and when it changed. Locked last, never across another
    /// lock.
    status: Mutex<StatusCell>,
    /// The newest text message of the agent's session, as the last-line worker last read
    /// it. Locked last, never across another lock.
    last_line: Mutex<Option<LastLine>>,
    /// The session the agent reported itself (Codex's notify `thread-id`): linked, and still
    /// to be checked. Locked last, never across another lock.
    link: Mutex<LinkCell>,
    /// Claude and Codex run directly: a model of the screen, fed with the output and resized
    /// with the PTY. Locked alone, or after `io`; `prompt` and `input` may be taken under it.
    screen: Mutex<Option<Screen>>,
    /// The screen's revision: bumped under `screen` by every feed and resize.
    screen_rev: Arc<AtomicU64>,
    /// The Permission Prompt. Locked after the other Terminal locks (`status` and `last_line`
    /// aside), `screen` included; only `input` and `written` may be taken under it.
    prompt: Mutex<PromptCell>,
    /// Inputs queued for the PTY (counted under `input`) and written by the input thread.
    queued: AtomicU64,
    written: Arc<Written>,
    /// The Daemon's pending SIGKILLs, which [`Terminal::kill`] adds to.
    escalations: Arc<super::orphans::Escalations>,
    /// The input thread can write a reply without blocking (`term.submit` needs it).
    reply_writes: bool,
    /// A reply's stopped paste could not be completed: replies are refused from now on.
    reply_stuck: AtomicBool,
    /// Windows (fine-windows-replies B1): a stopped paste was left open, unverified; no reply
    /// is typed until the composer reads empty at a reply revision from this one on (the
    /// revision at the stop, plus one; 0 when not blocked).
    reply_blocked: AtomicU64,
    /// The last reading of the agent console's input mode, by a reply: whether it showed VT
    /// input (`false` also when there was none), and when. A refusal refuses the next
    /// replies at once while it is recent (`Config::mode_refusal_ttl`). Locked last, never
    /// across another lock.
    input_mode: Mutex<Option<(bool, Instant)>>,
    /// The holds on this Terminal's reply watch ([`WatchHold`]), shared with every run of
    /// its UUID (`Daemon::reply_watch`): while any is held, every screen update is examined
    /// for a prompt and the reply composer, and pokes the reply worker. Without one the
    /// output costs the queue nothing.
    reply_watch: Arc<AtomicUsize>,
    /// The reply attempt whose composer the screen watches ([`Attempt::evidence`]), while
    /// the reply queue keeps it. Taken under `screen`.
    reply_probe: Mutex<std::sync::Weak<Attempt>>,
    /// What the reply readiness and the composer depend on, as last read under `screen`
    /// (a hash), its revision (bumped when it changes, never by output elsewhere on the
    /// screen) and when it last changed ([`stamp_of`]).
    reply_key: AtomicU64,
    reply_rev: AtomicU64,
    reply_changed_at: AtomicU64,
    /// Bumped when this run's replies pause or resume (a Relaunch begins or is undone):
    /// the reply queue's idle clock restarts.
    pause_epoch: AtomicU64,
    /// When output last fed the screen ([`stamp_of`]).
    fed_at: AtomicU64,
    /// When the input thread last finished an input ([`stamp_of`]).
    wrote_at: Arc<AtomicU64>,
    /// The reply write fence of this Terminal: a reply's write holds it shared from its
    /// checks through its syscall; Close and Relaunch take it exclusive before they change
    /// the lifecycle. Taken after `screen`, `prompt`, `status` and `Daemon::reply_fence`;
    /// only `life` and `written` are taken under it.
    write_fence: RwLock<()>,
    /// Bumped whenever this Terminal is seen needing you (a needs-you status, a Permission
    /// Prompt current or on its screen); carried over to a Relaunch's replacement. A reply
    /// admitted before a bump is returned (`needs-you`).
    prompt_epoch: AtomicU64,
    /// Output read from the PTY that the screen has not taken yet.
    unfed: AtomicU64,
    /// The screen model holds back the start of a character the last read ended inside of
    /// (`ScreenModel::pending`): the screen is not current until the next read, counted as
    /// unfed ([`LiveTerminal::all_fed`]). At EOF it stays so: the Terminal has ended.
    held: AtomicBool,
    /// Windows: the kill-on-close Job Object the process runs in, with everything it
    /// starts. Closing it (the Terminal and its escalation dropped) ends them all.
    #[cfg(windows)]
    job: Option<Arc<xshell_core::job::Job>>,
}

/// The session an agent reported for its Terminal, and a report the last-line worker has
/// still to check (see `session_link`).
#[derive(Default)]
struct LinkCell {
    /// The session the agent reported and the Daemon checked and linked: a `term.update`
    /// naming another one is refused. Not persisted (the spec keeps the link).
    agent_session: Option<String>,
    /// The newest report not yet checked.
    pending: Option<PendingLink>,
    /// The last generation drawn: every report gets a new one.
    gen: u64,
    /// The Pi process reporting in this run (its incarnation) and the highest sequence
    /// number it reported: an older report of it is refused.
    watermark: Option<(String, u64)>,
    /// Earlier Pi processes of this run (a wrapper started Pi again): their reports are
    /// refused. At most [`PAST_INCARNATIONS`].
    past: VecDeque<String>,
    /// Reports are refused from now on: a Relaunch is replacing this run.
    closed: bool,
    /// The newest report refused only because reports were closed (a stop, an update, a
    /// Relaunch): taken again when they open and the run goes on.
    refused: Option<Report>,
}

/// How many earlier Pi incarnations of one run are remembered.
const PAST_INCARNATIONS: usize = 8;

/// A session report waiting to be checked: only the newest one (its generation still
/// current) may be linked, kept for a retry or dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingLink {
    pub gen: u64,
    pub sid: String,
    /// When it was first reported: a missing session file is looked for again until a
    /// retry later. A newer report of the same session keeps it.
    pub at: Instant,
    /// Why the agent entered the session (Pi's `session_start` reason).
    pub reason: Option<String>,
    /// The Pi process and its sequence number.
    pub incarnation: Option<String>,
    pub seq: Option<u64>,
    /// The working directory a link-only report named (Claude Code's `SessionStart`).
    pub cwd: Option<String>,
}

/// One session report as `term.event` carries it.
#[derive(Debug, Clone, Default)]
pub(crate) struct Report {
    pub sid: String,
    pub reason: Option<String>,
    pub incarnation: Option<String>,
    pub seq: Option<u64>,
    pub cwd: Option<String>,
}

/// A run's Agent Status and the time of its last change.
pub(crate) struct StatusCell {
    tracker: Tracker,
    /// When the status last changed (Unix ms); `None` before the first change.
    at_ms: Option<u64>,
    /// Every stamp is above this: the last stamp of the run this one replaced.
    floor: u64,
    completion_attention: Option<CompletionAttention>,
}

impl StatusCell {
    pub(crate) fn new(tracker: Tracker, floor: u64) -> Self {
        Self {
            tracker,
            at_ms: None,
            floor,
            completion_attention: None,
        }
    }

    /// Pass on a [`Tracker`] method's result; a change is stamped with `now`, or just after
    /// the previous stamp when the clock has not moved past it (equal or set back), so the
    /// stamps of one Terminal strictly increase.
    pub(crate) fn stamp(&mut self, changed: bool, now: u64) -> bool {
        if changed {
            if self.tracker.status() == Some(AgentStatus::Finished) {
                self.completion_attention = Some(CompletionAttention {
                    completion_id: Uuid::new_v4(),
                    input_handled: false,
                });
            }
            self.at_ms = Some(now.max(self.last_stamp() + 1));
        }
        changed
    }

    fn handle_completion(&mut self, observed: Uuid) -> bool {
        match self.completion_attention.as_mut() {
            Some(c) if c.completion_id == observed && !c.input_handled => {
                c.input_handled = true;
                true
            }
            _ => false,
        }
    }

    /// Continue after `floor` (the replaced run's last stamp): a stamp made before, with a
    /// clock below it, moves to just after it.
    pub(crate) fn raise_floor(&mut self, floor: u64) {
        self.floor = self.floor.max(floor);
        if self.at_ms.is_some_and(|at| at <= floor) {
            self.at_ms = Some(floor + 1);
        }
    }

    /// The latest stamp this Terminal has had, the replaced run's included.
    pub(crate) fn last_stamp(&self) -> u64 {
        self.at_ms.unwrap_or(0).max(self.floor)
    }

    /// The status and its stamp, as listed.
    pub(crate) fn listed(&self) -> (Option<AgentStatus>, Option<u64>) {
        let status = self.tracker.status();
        (status, status.and(self.at_ms))
    }
}

/// Fixed per-entry cost in a `terminals` list on top of the spec and metadata (UUID, pid,
/// exit code, timestamps, keys).
const ENTRY_OVERHEAD: usize = 256;

/// Reserved per entry for the fields the Daemon fills in after admission, at their largest
/// serialized: `agentStatus`, `statusAtMs`, `completionAttention`, a `lastLine` of [`LAST_LINE_MAX_CHARS`]
/// four-byte characters (control characters never reach it; `"` and `\` escape to two bytes)
/// and a `permissionPrompt` of [`PROMPT_TEXT_MAX_CHARS`] and [`PROMPT_OPTIONS_MAX`] labels
/// of [`PROMPT_OPTION_MAX_CHARS`] such characters (about 5.9 KB). Counted in every entry's
/// budget, so filling them never grows a list past its limit.
///
/// [`LAST_LINE_MAX_CHARS`]: xshell_protocol::msg::LAST_LINE_MAX_CHARS
/// [`PROMPT_TEXT_MAX_CHARS`]: xshell_protocol::msg::PROMPT_TEXT_MAX_CHARS
/// [`PROMPT_OPTIONS_MAX`]: xshell_protocol::msg::PROMPT_OPTIONS_MAX
/// [`PROMPT_OPTION_MAX_CHARS`]: xshell_protocol::msg::PROMPT_OPTION_MAX_CHARS
pub const OPTIONAL_FIELDS_BYTES: usize = 7168;

/// The size a Terminal with this spec and metadata adds to a serialized `terminals` list.
pub(crate) fn entry_bytes(spec: &LaunchSpec, meta: &Map<String, Value>) -> usize {
    let len = |v: serde_json::Result<Vec<u8>>| v.map_or(usize::MAX / 4, |b| b.len());
    len(serde_json::to_vec(spec))
        + len(serde_json::to_vec(meta))
        + ENTRY_OVERHEAD
        + OPTIONAL_FIELDS_BYTES
}

fn short(id: &Uuid) -> String {
    id.simple().to_string()[..8].to_string()
}

/// Why [`spawn_with`] failed.
pub(crate) struct SpawnError {
    pub message: String,
    /// Set when the process started but some of its threads did not: it is being ended, and
    /// its exit is published on this Terminal (never on a listed one).
    pub started: Option<Arc<Terminal>>,
}

impl From<String> for SpawnError {
    fn from(message: String) -> Self {
        Self {
            message,
            started: None,
        }
    }
}

/// Start a Terminal. Unlike the Desktop, a cwd that is not a directory is an error: the PTY
/// library would silently fall back to `$HOME`, and a restore must fail visibly instead.
pub(crate) fn spawn(
    d: &Arc<Daemon>,
    id: Uuid,
    spec: LaunchSpec,
    meta: Map<String, Value>,
    cols: u16,
    rows: u16,
    created_at_ms: u64,
) -> Result<Arc<Terminal>, String> {
    spawn_with(d, id, spec, meta, (cols, rows), created_at_ms, None, |_| {}).map_err(|e| e.message)
}

/// A new secret for a run: 256 random bits as hex.
fn new_caller_key() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

/// The agent surface's names of this run in its environment: `XSHELL_TERMINAL_ID`,
/// `XSHELL_TERMINAL_KEY`, the socket and (when known) the `xshelld` executable. A hook plan
/// that set one already keeps its value.
fn caller_env(env: &mut Vec<(String, String)>, d: &Daemon, id: Uuid, run: u64, key: &str) {
    use xshell_core::agent_status::{
        EVENT_EXE_ENV, EVENT_SOCKET_ENV, TERMINAL_ID_ENV, TERMINAL_KEY_ENV,
    };
    let mut add = |k: &str, v: String| {
        if !env.iter().any(|(e, _)| e == k) {
            env.push((k.to_string(), v));
        }
    };
    add(TERMINAL_ID_ENV, format!("{id}.{run}"));
    add(TERMINAL_KEY_ENV, key.to_string());
    add(
        EVENT_SOCKET_ENV,
        d.cfg.paths.socket.to_string_lossy().into_owned(),
    );
    if let Some(exe) = &d.cfg.event_exe {
        add(EVENT_EXE_ENV, exe.to_string_lossy().into_owned());
    }
}

/// [`spawn`], calling `spawned` with the new process's identity as soon as it exists, before
/// any of its threads start. `first` is a new chat's first message (`term.open` only): it
/// goes to this launch's argv and nowhere else, so a restore or Relaunch never sends it again.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_with(
    d: &Arc<Daemon>,
    id: Uuid,
    spec: LaunchSpec,
    meta: Map<String, Value>,
    (cols, rows): (u16, u16),
    created_at_ms: u64,
    first: Option<&str>,
    spawned: impl FnOnce(&Leader),
) -> Result<Arc<Terminal>, SpawnError> {
    xshell_protocol::terminal_meta::validate_custom_title_record(&meta)
        .map_err(|e| SpawnError::from(e.to_string()))?;
    if !spec.cwd.is_empty() && !Path::new(&spec.cwd).is_dir() {
        return Err(format!("working directory does not exist: {}", spec.cwd).into());
    }
    let run = d.next_run.fetch_add(1, Ordering::SeqCst);
    let hooks = d.hooks.as_ref().map(|hooks| TerminalHooks {
        hooks,
        terminal: id,
        run,
    });
    // Claude Code and Codex also get the xshell MCP server (slice 4), hooks or not; through
    // `cmd.exe` or PowerShell Claude Code reads it from this Terminal's own file.
    let surface = d.surface.as_ref().map(|s| xshell_core::AgentSurface {
        mcp_config: super::agent::mcp_config_path(&d.cfg, id),
        ..s.clone()
    });
    let (mut plan, mut skipped) =
        xshell_core::plan_command_agent(&d.ctx, &spec, hooks, surface.as_ref(), first)?;
    if let Some(file) = plan.mcp_config.take() {
        // Written before the agent starts; when it cannot be, the launch goes without the
        // server rather than naming a file that is not there.
        if let Err(e) = super::agent::write_mcp_config(&file) {
            crate::log!(
                "WARN",
                "terminal {id} launches without the xshell MCP server: cannot write {}: {e}",
                file.path.display()
            );
            (plan, skipped) = xshell_core::plan_command_agent(&d.ctx, &spec, hooks, None, first)?;
        }
    }
    if let Some(why) = skipped {
        super::agent::surface_skipped(why);
    }
    // Every Terminal, also a shell and an agent without hooks, can name itself to the agent
    // surface (ADR-0023).
    let caller_key = new_caller_key();
    caller_env(&mut plan.env, d, id, run, &caller_key);
    // Links its programs open go to the Desktop attending it (#129).
    if let Some(script) = &d.browser {
        plan.env
            .extend(xshell_core::open_url::terminal_env(script, id, run));
    }
    let tracker = Tracker::new(&spec);
    // Only an agent run directly draws its own dialogs on the whole screen; a wrapping shell
    // or launch prefix may print anything around it (and a Mobile never sees those).
    let screen_agent = tracker
        .agent()
        .filter(|a| *a != HookAgent::Pi && spec.is_direct_agent());
    let replay = TerminalState::new(cols, rows, d.cfg.replay_capacity)?;
    let pair = native_pty_system()
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("failed to open PTY: {e}"))?;
    // Windows: until the Terminal exists, a failure hands the console to a cleanup thread
    // that drains it (closing it may wait for that) and ends whatever started, so nothing
    // here blocks under the registry lock.
    #[cfg(windows)]
    let mut pair = win::SpawnGuard::new(pair, id);
    #[cfg(unix)]
    let cmd = plan.to_command_builder();
    #[cfg(windows)]
    let (job, cmd) = {
        let name = format!(
            r"Local\xshelld-term-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        );
        let job = xshell_core::job::Job::new_named(&name)
            .map_err(|e| format!("failed to create the terminal's job: {e}"))?;
        let job = Arc::new(job);
        pair.job = Some(job.clone());
        let launcher = d.cfg.job_launcher.as_deref();
        (job, win::command(&plan, launcher, &name))
    };
    // A first message or Startup Parameters run the resolved executable by its exact path:
    // only the launcher starts it that way (portable-pty would search again, PATHEXT
    // included), it must still be there, and the whole command line, the launcher's words
    // included, must fit CreateProcess's limit.
    #[cfg(windows)]
    if first.is_some() || xshell_core::launch::has_startup_parameters(&spec) {
        use xshell_core::direct_exec as de;
        if d.cfg.job_launcher.is_none() {
            return Err(de::NO_LAUNCHER.to_string().into());
        }
        if !de::runnable_file(Path::new(&plan.program)) {
            let agent = xshell_core::launch::agent_binary(spec.agent.as_deref());
            return Err(de::not_direct(agent).into());
        }
        if !de::fits_command_line(cmd.get_argv()) {
            return Err(de::TOO_LONG.to_string().into());
        }
    }
    #[cfg(unix)]
    let spawned_child = pair.slave.spawn_command(cmd);
    #[cfg(windows)]
    let spawned_child = pair.slave().spawn_command(cmd);
    let mut child = spawned_child.map_err(|e| format!("failed to start {}: {e}", plan.program))?;
    // Without the launcher (an in-process server), the job is assigned from here: a process
    // the child starts before that escapes it.
    #[cfg(windows)]
    if d.cfg.job_launcher.is_none() {
        let assigned = child
            .as_raw_handle()
            .ok_or_else(|| std::io::Error::other("no process handle"))
            .and_then(|h| job.assign(h));
        if let Err(e) = assigned {
            let _ = child.kill();
            return Err(format!("failed to put {} in its job: {e}", plan.program).into());
        }
    }
    let pid = child.process_id();
    let start_time = pid.and_then(|p| super::orphans::start_time(p as i32));
    if let Some(pid) = pid {
        spawned(&Leader {
            pid,
            start_time,
            groups: vec![ProcIdentity {
                pid: pid as i32,
                start_time,
            }],
        });
    }
    #[cfg(unix)]
    drop(pair.slave);
    #[cfg(windows)]
    pair.release_slave();
    #[cfg(unix)]
    let pty_master = &pair.master;
    #[cfg(windows)]
    let pty_master = pair.master();
    // The input pipe for replies' writes that must not block: taken before the writer, which
    // owns it afterwards.
    #[cfg(windows)]
    let pipe = if d.test_point(id, TestPoint::ReplyDescriptor) {
        None
    } else {
        win::input_pipe(pty_master)
    };
    let pty = pty_master
        .try_clone_reader()
        .map_err(|e| format!("failed to clone PTY reader: {e}"))
        .and_then(|r| {
            pty_master
                .take_writer()
                .map(|w| (r, w))
                .map_err(|e| format!("failed to take PTY writer: {e}"))
        });
    let (reader, writer) = pty?;
    let writer = PtyWriter {
        w: writer,
        // A descriptor of the master's open file, for replies' writes that must not block.
        #[cfg(unix)]
        fd: pty_master
            .as_raw_fd()
            .filter(|_| !d.test_point(id, TestPoint::ReplyDescriptor))
            .and_then(|fd| {
                // SAFETY: the master is open for as long as this borrow; the clone is owned.
                unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) }
                    .try_clone_to_owned()
                    .ok()
            }),
        #[cfg(windows)]
        pipe,
        #[cfg(any(test, debug_assertions))]
        trace: d.cfg.submit_probe.seams.trace.clone(),
    };
    #[cfg(unix)]
    let reply_writes = writer.fd.is_some();
    #[cfg(windows)]
    let reply_writes = writer.pipe.is_some();
    #[cfg(windows)]
    let master = pair.into_master();
    #[cfg(unix)]
    let master = pair.master;
    let (tx, rx) = sync_channel::<Input>(INPUT_BACKLOG);
    let t = Arc::new(Terminal {
        id,
        record: Mutex::new(Record {
            spec,
            meta,
            created_at_ms,
            pending: None,
            replacement: None,
            close_intent: false,
            rights: TerminalRights::default(),
            session_gen: 0,
        }),
        io: Mutex::new(TermIo {
            master: Some(master),
            arb: SizeArbiter::new(cols, rows),
        }),
        out: Mutex::new(TermOutput {
            replay,
            subs: HashMap::new(),
            watchers: HashMap::new(),
            exit_code: None,
        }),
        input: Mutex::new(Some(tx)),
        pid,
        caller_key,
        start_time,
        life: Mutex::new(Life::default()),
        life_cv: Condvar::new(),
        nudge_pending: AtomicBool::new(false),
        last_overflow_nudge: Mutex::new(None),
        persist_pending: AtomicBool::new(false),
        mobile_replay_cap: d.cfg.mobile_replay_cap,
        kept_leader: None,
        run,
        screen: Mutex::new(screen_agent.map(|agent| Screen {
            model: ScreenModel::new(cols, rows),
            agent,
        })),
        screen_rev: Arc::new(AtomicU64::new(0)),
        prompt: Mutex::new(PromptCell::new(0)),
        queued: AtomicU64::new(0),
        written: Arc::new(Mutex::new((0, 0))),
        status: Mutex::new(StatusCell::new(tracker, 0)),
        last_line: Mutex::new(None),
        link: Mutex::new(LinkCell::default()),
        escalations: d.escalations.clone(),
        reply_writes,
        reply_stuck: AtomicBool::new(false),
        reply_blocked: AtomicU64::new(0),
        input_mode: Mutex::new(None),
        reply_watch: d.reply_watch(id),
        reply_probe: Mutex::new(std::sync::Weak::new()),
        reply_key: AtomicU64::new(0),
        reply_rev: AtomicU64::new(0),
        reply_changed_at: AtomicU64::new(0),
        pause_epoch: AtomicU64::new(0),
        fed_at: AtomicU64::new(0),
        wrote_at: Arc::new(AtomicU64::new(0)),
        write_fence: RwLock::new(()),
        prompt_epoch: AtomicU64::new(0),
        unfed: AtomicU64::new(0),
        held: AtomicBool::new(false),
        #[cfg(windows)]
        job: Some(job),
    });
    let tag = short(&id);

    let (tr, dr) = (t.clone(), d.clone());
    let reader_thread = std::thread::Builder::new()
        .name(format!("pty-read-{tag}"))
        .spawn(move || tr.read_loop(&dr, reader));

    let (tw, dw) = (t.clone(), d.clone());
    let waiter = std::thread::Builder::new()
        .name(format!("pty-wait-{tag}"))
        .spawn(move || {
            let code = match child.wait() {
                Ok(st) => st.exit_code() as i32,
                Err(e) => {
                    crate::log!("WARN", "wait for terminal {} failed: {e}", tw.id);
                    -1
                }
            };
            // A ConPTY's output never ends while the console lives: close it now, while the
            // reader drains what is left. Whatever the process left in its job (a detached
            // descendant) ends after the grace, listed Terminal or not.
            #[cfg(windows)]
            {
                if let Some(job) = &tw.job {
                    tw.kill_after(vec![job.clone()], dw.cfg.kill_grace);
                }
                let master = tw.io.lock().unwrap().master.take();
                drop(master);
            }
            // `term.exit` follows the last output: wait for the reader to see EOF. Windows:
            // bounded, in case the closed console never ends its output.
            #[cfg(windows)]
            let drained_by = Some(Instant::now() + win::DRAIN_WAIT);
            #[cfg(not(windows))]
            let drained_by: Option<Instant> = None;
            let mut l = tw.life.lock().unwrap();
            while !l.reader_done {
                match drained_by {
                    None => l = tw.life_cv.wait(l).unwrap(),
                    Some(by) => {
                        let left = by.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            crate::log!("WARN", "output of terminal {} never ended", tw.id);
                            break;
                        }
                        l = tw.life_cv.wait_timeout(l, left).unwrap().0;
                    }
                }
            }
            drop(l);
            tw.publish_exit(&dw, code);
        });

    let input_thread = if d.test_point(id, TestPoint::StartInput) {
        Err(std::io::Error::other("refused by a test hook"))
    } else {
        std::thread::Builder::new()
            .name(format!("pty-in-{tag}"))
            .spawn({
                let (written, rev) = (t.written.clone(), t.screen_rev.clone());
                let wrote_at = t.wrote_at.clone();
                move || {
                    let mut writer = writer;
                    for item in rx {
                        if write_item(&mut writer, item, &std::thread::sleep).is_err() {
                            break;
                        }
                        // Before the count: a look that sees every input written also sees
                        // when the last one was.
                        wrote_at.store(stamp_of(Instant::now()), Ordering::SeqCst);
                        let mut w = written.lock().unwrap();
                        w.0 += 1;
                        w.1 = rev.load(Ordering::SeqCst);
                    }
                }
            })
    };
    if let Some(e) = [reader_thread.err(), waiter.err(), input_thread.err()]
        .into_iter()
        .flatten()
        .next()
    {
        t.kill(d.cfg.kill_grace);
        return Err(SpawnError {
            message: format!("failed to start terminal threads: {e}"),
            started: Some(t),
        });
    }
    Ok(t)
}

impl Terminal {
    fn read_loop(&self, d: &Arc<Daemon>, mut reader: Box<dyn Read + Send>) {
        let mut buf = vec![0u8; READ_BUF];
        #[cfg(windows)]
        let mut startup = win::StartupQuery::default();
        loop {
            #[cfg(any(test, debug_assertions))]
            drain_pause(d);
            match reader.read(&mut buf) {
                Ok(0) => break,
                #[cfg(windows)]
                Ok(n) => {
                    let (out, answer) = startup.feed(&buf[..n]);
                    if answer {
                        if let Some(tx) = self.input.lock().unwrap().as_ref() {
                            let reply = Input::Bytes(win::CURSOR_AT_ORIGIN.to_vec());
                            if tx.try_send(reply).is_ok() {
                                self.queued.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                    }
                    if !out.is_empty() {
                        self.unfed.fetch_add(1, Ordering::SeqCst);
                        self.on_output(d, &out);
                    }
                }
                #[cfg(not(windows))]
                Ok(n) => {
                    d.test_point(self.id, TestPoint::OutputRead { len: n });
                    // Counted until the screen took it: a reply's first write waits for it.
                    self.unfed.fetch_add(1, Ordering::SeqCst);
                    self.on_output(d, &buf[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                // A reply's write set `O_NONBLOCK` on the shared open file for a moment.
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2))
                }
                // EIO once every slave fd is closed.
                Err(_) => break,
            }
        }
        self.life.lock().unwrap().reader_done = true;
        self.life_cv.notify_all();
    }

    /// The reply gate's reading of the agent console's input mode: the console's mode, how
    /// many processes it had attached, and how many of them run the reader's executable
    /// (each `None` when unknown: the test hook's fake reading).
    fn read_input_mode(&self, d: &Daemon) -> Result<(u32, Option<u32>, Option<u32>), String> {
        match &d.cfg.input_mode {
            super::InputModeGate::Off => Err("no input mode gate".into()),
            #[cfg(windows)]
            super::InputModeGate::Helper {
                exe,
                timeout,
                reader,
            } => {
                let leader = self.pid.ok_or("the terminal has no process")?;
                let job = self.job.as_ref().ok_or("the terminal has no job")?;
                #[cfg(any(test, debug_assertions))]
                let sim = d.cfg.submit_probe.seams.mode_sim.as_deref();
                #[cfg(not(any(test, debug_assertions)))]
                let sim = None;
                crate::console_mode::read(exe, leader, job, reader, *timeout, sim)
                    .map(|r| (r.mode, Some(r.procs), Some(r.reader)))
            }
            #[cfg(not(windows))]
            super::InputModeGate::Helper { .. } => {
                Err("a console input mode is Windows only".into())
            }
            #[cfg(any(test, debug_assertions))]
            super::InputModeGate::Fake(f) => (f.0)(self.pid).map(|m| (m, None, None)),
        }
    }

    fn on_output(&self, d: &Arc<Daemon>, bytes: &[u8]) {
        let chunk: Arc<[u8]> = Arc::from(bytes);
        #[cfg(not(feature = "ghostty-vt"))]
        let mut dropped = Vec::new();
        {
            let mut o = self.out.lock().unwrap();
            o.replay.push(bytes);
            for ob in o.subs.values() {
                #[cfg(feature = "ghostty-vt")]
                if !ob.try_live(self.id, chunk.clone(), o.replay.bracketed_paste()) {
                    // Still under out: the next read cannot get ahead of this cut.
                    ob.drop_output(self.id);
                    let limit = if ob.is_mobile() {
                        self.mobile_replay_cap
                    } else {
                        usize::MAX
                    };
                    let snap = o.replay.snapshot_tail(limit);
                    ob.push_snapshot(
                        self.id,
                        &snap,
                        REPLAY_CHUNK,
                        o.replay.bracketed_paste(),
                        false,
                    );
                }
                #[cfg(not(feature = "ghostty-vt"))]
                dropped.extend(overflowed(
                    ob,
                    ob.push_output(self.id, chunk.clone(), o.replay.bracketed_paste()),
                ));
            }
        }
        #[cfg(not(feature = "ghostty-vt"))]
        d.nudge_overflowed(dropped);
        self.feed_screen(d, bytes);
        let changed = {
            let mut c = self.status.lock().unwrap();
            let changed = c.tracker.on_output(bytes);
            c.stamp(changed, now_ms()).then(|| c.listed())
        };
        if let Some((status, stamp)) = changed {
            self.follow_status(d, status, stamp);
            super::agent::changed(d, self);
            // Codex's OSC 9 notification: the agent itself says it needs you.
            d.push.notify(self.id, self.run, AgentStatus::NeedsYou);
        }
    }

    /// Feed the screen model. A listed prompt the screen no longer shows becomes
    /// unanswerable at once, before anything else sees the new screen; the worker reads the
    /// screen once it settles.
    fn feed_screen(&self, d: &Daemon, bytes: &[u8]) {
        let mut g = self.screen.lock().unwrap();
        let Some(s) = g.as_mut() else {
            self.unfed.fetch_sub(1, Ordering::SeqCst);
            return;
        };
        s.model.feed(bytes);
        self.held.store(s.model.pending(), Ordering::SeqCst);
        self.screen_rev.fetch_add(1, Ordering::SeqCst);
        self.fed_at
            .store(stamp_of(Instant::now()), Ordering::SeqCst);
        self.unfed.fetch_sub(1, Ordering::SeqCst);
        d.test_point(self.id, TestPoint::ScreenFed);
        // Blocked by a paste left open (B1): its screen changes count for when replies go on.
        let watched = self.reply_watch.load(Ordering::SeqCst) > 0
            || self.reply_blocked.load(Ordering::SeqCst) != 0;
        // The delivery whose composer is watched, while the reply queue keeps it.
        let probe = {
            let mut w = self.reply_probe.lock().unwrap();
            let at = w.upgrade();
            if at.is_none() {
                *w = std::sync::Weak::new();
            }
            at
        };
        let mut p = self.prompt.lock().unwrap();
        // A reply waits: a prompt on the screen, however briefly, returns it (the prompt
        // epoch), also when it is gone before the reply worker or the prompt worker looks.
        // Its composer and readiness are read at every update (`reply_rev`), and a delivery
        // still guarded sees what its composer shows, however briefly.
        let (found, prompted) = if p.watching().is_some() || watched || probe.is_some() {
            let (found, rows) = s.read();
            if watched || probe.is_some() {
                let (rev, input) = self.sync_reply_key(s, &rows, stamp_of(Instant::now()));
                if let Some(at) = probe.as_ref().filter(|a| a.wrote.load(Ordering::SeqCst)) {
                    at.evidence.see(input.as_deref(), rev);
                }
            }
            let prompted = watched && found.is_some();
            (found.map(|f| f.fingerprint), prompted)
        } else {
            (None, false)
        };
        if p.watching().is_some() {
            p.observe(found);
        }
        if prompted {
            self.prompt_epoch.fetch_add(1, Ordering::SeqCst);
        }
        let interested = p.interested();
        drop(p);
        drop(g);
        if interested {
            d.prompts.request(self.id);
        }
        if prompted {
            d.replies.needs_you(self.id);
        }
        // A reply waits: look again once the screen has settled (no lock, coalesced).
        if watched {
            d.replies.poke();
        }
    }

    /// Read what a reply's readiness and composer depend on from `s` (its `rows`): when it
    /// changed since the last reading, the reply revision moves on, changed `at` (a
    /// [`stamp_of`]). The revision and the composer input ([`composer_text_on`]). Under
    /// `screen`.
    fn sync_reply_key(&self, s: &Screen, rows: &[String], at: u64) -> (u64, Option<String>) {
        use std::hash::{Hash, Hasher};
        let input = composer_text_on(s.agent, &s.model);
        let mut h = std::collections::hash_map::DefaultHasher::new();
        input.hash(&mut h);
        composer_on(s.agent, &s.model).hash(&mut h);
        s.model.bracketed_paste().hash(&mut h);
        extract(s.agent, rows).map(|f| f.fingerprint).hash(&mut h);
        // Never 0: the first reading always counts as a change.
        let key = h.finish() | 1;
        if self.reply_key.swap(key, Ordering::SeqCst) != key {
            self.reply_changed_at.store(at, Ordering::SeqCst);
            self.reply_rev.fetch_add(1, Ordering::SeqCst);
        }
        (self.reply_rev.load(Ordering::SeqCst), input)
    }

    /// A hold on this Terminal's reply watch, for a reply from before its admission's
    /// checks to its final state.
    pub fn reply_watch_hold(&self) -> WatchHold {
        WatchHold::new(&self.reply_watch)
    }

    /// The prompt epoch: bumped whenever this Terminal is seen needing you.
    pub fn prompt_epoch(&self) -> u64 {
        self.prompt_epoch.load(Ordering::SeqCst)
    }

    /// This Terminal was seen needing you (a Permission Prompt current, a needs-you status):
    /// the prompt epoch moves on, and the replies waiting are returned.
    pub fn saw_needs_you(&self, d: &Daemon) {
        self.prompt_epoch.fetch_add(1, Ordering::SeqCst);
        d.replies.needs_you(self.id);
    }

    /// The Agent Status changed to `status` (stamped `stamp`): a needs-you starts a prompt
    /// episode; anything else ends it and unlists the prompt, in the list that carries the
    /// new status.
    fn follow_status(&self, d: &Daemon, status: Option<AgentStatus>, stamp: Option<u64>) {
        // The replies waiting: a needs-you returns them now, also if it is gone by the next
        // look (latched); any other change may make the agent ready.
        if status == Some(AgentStatus::NeedsYou) {
            self.saw_needs_you(d);
        } else {
            d.replies.kick(self.id);
        }
        if self.screen.lock().unwrap().is_none() {
            return;
        }
        let mut p = self.prompt.lock().unwrap();
        match status {
            Some(AgentStatus::NeedsYou) => {
                let now = Instant::now();
                p.needs_you(stamp.unwrap_or(0), now);
                drop(p);
                d.prompts.request(self.id);
                d.prompts.at(self.id, now + d.cfg.prompt_grace);
            }
            Some(AgentStatus::Ended) => {
                p.end();
            }
            _ => {
                p.left_needs_you();
            }
        }
    }

    /// The prompt worker's read: snapshot the screen, extract without a lock, then commit
    /// unless the prompt changed meanwhile (an answer, typing, a status change: the result
    /// is dropped, and whatever changed it asked for its own read). The commit holds the
    /// screen: a screen that changed since the snapshot is read again, and none changes
    /// before the commit is done.
    pub fn read_prompt(&self, d: &Daemon, recheck: bool) -> Outcome {
        let gen = self.prompt.lock().unwrap().gen();
        let snap = {
            let g = self.screen.lock().unwrap();
            let Some(s) = g.as_ref() else {
                return Outcome::default();
            };
            (
                s.model.rows(),
                self.screen_rev.load(Ordering::SeqCst),
                s.agent,
            )
        };
        let (rows, rev, agent) = snap;
        let found = extract(agent, &rows);
        d.test_point(self.id, super::TestPoint::PromptRead);
        let g = self.screen.lock().unwrap();
        let Some(s) = g.as_ref() else {
            return Outcome::default();
        };
        let mut p = self.prompt.lock().unwrap();
        if p.gen() != gen {
            return Outcome {
                recheck_again: recheck,
                ..Outcome::default()
            };
        }
        let now_rev = self.screen_rev.load(Ordering::SeqCst);
        let (found, rows, rev) = if now_rev != rev {
            let (f, r) = s.read();
            (f, r, now_rev)
        } else {
            (found, rows, rev)
        };
        // The writer's progress as one snapshot, then the inputs queued so far (never fewer
        // than it has written).
        let written = *self.written.lock().unwrap();
        let queued = self.queued.load(Ordering::SeqCst);
        let tail = || screen_tail(&rows);
        p.commit(&PromptRead {
            found: found.as_ref(),
            tail: &tail,
            rev,
            recheck,
            written,
            queued,
            now: Instant::now(),
            now_ms: d.cfg.prompt_clock.as_ref().map_or_else(now_ms, |c| (c.0)()),
            grace: d.cfg.prompt_grace,
            recheck_delay: d.cfg.prompt_recheck,
        })
    }

    /// The prompt-id floor `floor` was persisted (`ok`) or could not be: list the prompt
    /// waiting for it, or drop it. `true` when the listed prompt changed.
    pub fn confirm_prompt(&self, floor: u64, ok: bool) -> bool {
        self.prompt.lock().unwrap().confirm(floor, ok)
    }

    /// Answer the listed prompt `id` with `option`: type that option's key, without taking
    /// the size. Refused with [`PROMPT_ANSWERED`] unless `id` is listed and the screen still
    /// shows it, with `PROMPT_NO_OPTION` for an option it does not have. The screen is held
    /// from that check until the key is queued and the prompt spent: no output lands in
    /// between.
    pub fn answer(&self, d: &Daemon, id: u64, option: u32) -> Result<(), String> {
        self.answer_checked(d, id, option, None)
    }

    /// [`Terminal::answer`]; with `check` (the agent surface) its key is written only while
    /// the sender still holds Answer prompts, checked under the rights fence at the write.
    pub fn answer_checked(
        &self,
        d: &Daemon,
        id: u64,
        option: u32,
        check: Option<(WriteCheck, KeysGateFactory)>,
    ) -> Result<(), String> {
        let keys = {
            let g = self.screen.lock().unwrap();
            let mut p = self.prompt.lock().unwrap();
            let (keys, fp) = p.check_answer(id, option)?;
            let shows = g.as_ref().and_then(|s| s.read().0).map(|f| f.fingerprint) == Some(fp);
            if !shows {
                p.set_gone();
                drop(p);
                drop(g);
                d.prompts.request(self.id);
                return Err(PROMPT_ANSWERED.into());
            }
            d.test_point(self.id, super::TestPoint::AnswerChecked);
            let input = self.input.lock().unwrap();
            let tx = input.as_ref().ok_or("terminal has exited")?;
            let item = match check {
                Some((check, make)) => Input::Keys(Box::new(Keys {
                    data: keys.clone(),
                    gate: make(check),
                })),
                None => Input::Bytes(keys.clone()),
            };
            match tx.try_send(item) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => return Err("input backlog full".into()),
                Err(TrySendError::Disconnected(_)) => return Err("terminal has exited".into()),
            }
            let seq = self.queued.fetch_add(1, Ordering::SeqCst) + 1;
            p.spend(seq, self.screen_rev.load(Ordering::SeqCst), Instant::now());
            keys
        };
        // A Codex answer key also says the turn goes on.
        self.note_input(d, &keys);
        self.publish_prompt(d);
        d.prompts.recheck(self.id);
        Ok(())
    }

    /// Whether a reply may be typed now: the agent does not need you (no needs-you status,
    /// no Permission Prompt current or on the screen), and its screen ends with its chat
    /// composer with bracketed paste on. The caller holds `screen`, `prompt` and `status`.
    fn reply_ready(screen: &Option<Screen>, p: &PromptCell, c: &StatusCell) -> Result<(), String> {
        match Self::reply_wait(screen, p, c) {
            None => Ok(()),
            Some(WaitReason::Prompt) => Err(SUBMIT_NEEDS_YOU.into()),
            Some(_) => Err(NOT_YET.into()),
        }
    }

    /// [`Self::reply_ready`]'s reason: `None` when ready, else the first check that failed.
    fn reply_wait(screen: &Option<Screen>, p: &PromptCell, c: &StatusCell) -> Option<WaitReason> {
        if p.is_current() || c.tracker.status() == Some(AgentStatus::NeedsYou) {
            return Some(WaitReason::Prompt);
        }
        // An agent not run directly has no screen model: its composer cannot be seen.
        let Some(s) = screen.as_ref() else {
            return Some(WaitReason::NoScreen);
        };
        let rows = s.model.rows();
        if extract(s.agent, &rows).is_some() {
            return Some(WaitReason::Prompt);
        }
        if !s.model.bracketed_paste() {
            return Some(WaitReason::NoBracketedPaste);
        }
        if !composer_on(s.agent, &s.model) {
            return Some(WaitReason::NoComposer);
        }
        None
    }

    /// Whether the process may get a reply: not ended or ending, not being relaunched.
    fn reply_life(&self) -> Result<(), String> {
        let l = self.life.lock().unwrap();
        if l.exited.is_some() || l.closing {
            Err("terminal has exited".into())
        } else if l.relaunching {
            Err(NOT_YET.into())
        } else {
            Ok(())
        }
    }

    /// Whether the agent's composer shows at least `want` attached images (a reply's file
    /// was taken), with the screen, prompt and status held. `Err` when the reply must stop:
    /// the agent needs you or shows a prompt, or the Terminal ended.
    fn images_attached(&self, base: usize) -> Result<bool, String> {
        self.reply_life()?;
        let g = self.screen.lock().unwrap();
        let p = self.prompt.lock().unwrap();
        let c = self.status.lock().unwrap();
        if p.is_current() || c.tracker.status() == Some(AgentStatus::NeedsYou) {
            return Err(SUBMIT_NEEDS_YOU.into());
        }
        let Some(s) = g.as_ref() else {
            return Ok(false);
        };
        let rows = s.model.rows();
        if extract(s.agent, &rows).is_some() {
            return Err(SUBMIT_NEEDS_YOU.into());
        }
        match composer_images_on(s.agent, &s.model) {
            // An image went away (the composer was cleared or edited): the file's chip
            // cannot be told apart any more.
            Some(n) if n < base => Err(NOT_YET.into()),
            Some(n) => Ok(n > base),
            None => Ok(false),
        }
    }

    /// [`Self::reply_ready`], after [`Self::reply_life`].
    pub fn check_reply(&self) -> Result<(), String> {
        self.reply_life()?;
        let g = self.screen.lock().unwrap();
        let p = self.prompt.lock().unwrap();
        let c = self.status.lock().unwrap();
        Self::reply_ready(&g, &p, &c)
    }

    /// One write of a reply (the input thread's [`write_item`]): check readiness and, if the
    /// agent is ready, `write`, holding `screen`, `prompt` and `status` throughout. Output,
    /// a hook's report or a prompt the check did not see therefore lands only after the
    /// write (the write never blocks). Enter, once written, starts the turn it starts for a
    /// Desktop's Enter (Codex), under the same locks: a report that comes after it is applied
    /// after it, never overwritten by it.
    ///
    /// The reply write fences (`Daemon::reply_fence`, then `Terminal::write_fence`) are held
    /// shared from the checks through the write: a freeze (an update, a stop), a Close or a
    /// Relaunch takes one exclusive before it changes anything, so it waits for a write
    /// already checked, and every write after it sees the change. No write is made while the
    /// Daemon is frozen ([`FROZEN`]), nor while the process ends, closes or is relaunched
    /// ([`Self::reply_life`]), nor once the Terminal was seen needing you after the reply's
    /// admission (the prompt epoch: `needs-you`).
    ///
    /// Until a byte of the paste was written, the write also needs the run, the reply
    /// revision (what the readiness and the composer depend on, `Self::sync_reply_key`) and
    /// the inputs written the reply queue started the reply on (`at.basis`), and no output
    /// read but not yet on the screen ([`CHANGED`] otherwise); the composer then goes to
    /// `at.evidence` as the one before the paste. Right before Enter it goes there again;
    /// every screen update in between and after does too (`Self::feed_screen`): with it, the
    /// reply queue tells whether the agent took the reply.
    ///
    /// For a file's paste ([`SubmitStep::PasteFile`]), `images` gets the count of images
    /// attached in the composer as the check saw it, right before the write.
    ///
    /// With `mode` (Windows), a write of the paste or of Enter also needs a fresh reading of
    /// the agent console's input mode that allows it ([`ReplyMode::allows`]): without one,
    /// or when any of the locks had to be waited for, it is refused with [`MODE_STALE`], and
    /// the mode is read again. Every write spends the reading.
    ///
    /// Completing a stopped paste ([`SubmitStep::Close`]) is none of this on Unix: it is
    /// written whatever the readiness, outside the fences. On Windows (`claude_only`) it is
    /// written only for the same live reader (fine-windows-replies B1): under the fences, not
    /// frozen, the process alive and of the reply's run, Claude Code's composer on the screen,
    /// its Agent Status not `Ended`, and a fresh reading for it; otherwise refused with
    /// [`CLOSE_UNVERIFIED`] (or [`MODE_STALE`]). Its bracketed paste mode on, no prompt or
    /// needs-you, none since the reply started, and no output unfed count there too.
    ///
    /// On Windows every write also needs an Agent Status other than `Ended` (B2).
    #[allow(clippy::too_many_arguments)]
    fn write_if_ready(
        &self,
        d: &Daemon,
        step: SubmitStep,
        write: &mut WriteNow<'_>,
        images: &AtomicUsize,
        mode: Option<&ReplyMode>,
        at: &Attempt,
        rights: Option<(&WriteCheck, &super::rights_fence::Resolved)>,
    ) -> Result<std::io::Result<usize>, String> {
        // A message of the agent surface: its sender's right, under the fence's read side
        // from here to the write (taken before this Terminal's locks; released before
        // anything that takes the registry, below).
        let fence = &d.agent_ops.fence;
        let rights_held = match rights {
            Some((check, resolved)) => {
                let held = fence.read();
                // A Peer's message: its session lives through the write (review of B2,
                // finding 1).
                let session = check.enter_session().map_err(|_| REVOKED.to_string())?;
                if !check.allows(fence, resolved, self).map_err(String::from)? {
                    return Err(REVOKED.into());
                }
                d.test_point(self.id, TestPoint::SubmitRightsChecked);
                Some((held, session, check))
            }
            None => None,
        };
        // Completing a stopped paste is written whatever the readiness on Unix: its end marker
        // is what keeps the next key out of the paste. On Windows only for the same reader.
        let check = step != SubmitStep::Close;
        let verify_close = !check && d.reply_gate.claude_only();
        let fenced = check || verify_close;
        if check {
            // Early and cheap; the check under the fences below is the one that counts.
            self.reply_life()?;
            d.test_point(self.id, TestPoint::SubmitLifeChecked);
        }
        // With a reading of the input mode, a wait for any of the locks makes it stale: the
        // agent ran meanwhile.
        let mut waited = false;
        let gated_write = fenced && mode.is_some();
        let g = lock_noting_wait(&self.screen, gated_write, &mut waited, || {
            #[cfg(any(test, debug_assertions))]
            d.test_point(self.id, TestPoint::SubmitScreenWait);
        });
        let mut p = lock_noting_wait(&self.prompt, gated_write, &mut waited, || {});
        let mut c = lock_noting_wait(&self.status, gated_write, &mut waited, || {});
        // Held through the write; nothing that takes the registry is done under them.
        let fences = fenced.then(|| {
            (
                fence_shared(&d.reply_fence),
                fence_shared(&self.write_fence),
            )
        });
        let first = !at.wrote.load(Ordering::SeqCst);
        // The composer and the reply revision now (a change since the last reading counts).
        let (rev, input) = match g.as_ref() {
            Some(s) => self.sync_reply_key(s, &s.model.rows(), stamp_of(Instant::now())),
            None => (self.reply_rev.load(Ordering::SeqCst), None),
        };
        let mut stale = false;
        if let Some((frozen, _)) = &fences {
            if **frozen {
                return Err(FROZEN.into());
            }
            self.reply_life()?;
            let ended = c.tracker.status() == Some(AgentStatus::Ended);
            if verify_close {
                // The same live reader, and nothing in its way: the reply's run, not ended,
                // Claude Code's composer with bracketed paste on and no prompt or needs-you
                // (`reply_ready`), no prompt since the reply started, and all output read on
                // the screen (Sol's second review). Otherwise nothing is written: the paste
                // stays open and replies are blocked (`close_paste`).
                if self.run != at.basis.run
                    || ended
                    || !Self::claude_composer(&g)
                    || Self::reply_ready(&g, &p, &c).is_err()
                    || self.prompt_epoch.load(Ordering::SeqCst) > at.basis.epoch
                    || !self.all_fed()
                {
                    return Err(CLOSE_UNVERIFIED.into());
                }
            } else {
                if step == SubmitStep::Enter {
                    if let Some(why) = self.unsettled(d, at, input.as_deref()) {
                        // Logged at the first refusal only: Enter is tried again every
                        // `SUBMIT_WAIT`.
                        let now = stamp_of(Instant::now());
                        if at
                            .enter_waited
                            .compare_exchange(0, now, Ordering::SeqCst, Ordering::SeqCst)
                            .is_ok()
                        {
                            crate::log!(
                                "INFO",
                                "terminal {}: reply {} attempt {}: Enter waits: {why}",
                                self.id,
                                at.reply,
                                at.attempt
                            );
                        }
                        return Err(SETTLING.into());
                    }
                }
                Self::reply_ready(&g, &p, &c)?;
                // Windows: Claude Code said its session ended; nobody reads the console.
                if d.reply_gate.claude_only() && ended {
                    return Err(SUBMIT_NO_VT_INPUT.into());
                }
            }
            // Windows: the composer on the screen is Claude Code's, whatever the spec says.
            if check && d.reply_gate.claude_only() && !Self::claude_composer(&g) {
                return Err(SUBMIT_NO_VT_INPUT.into());
            }
            if check && self.prompt_epoch.load(Ordering::SeqCst) > at.basis.epoch {
                return Err(SUBMIT_NEEDS_YOU.into());
            }
            stale = waited || mode.is_some_and(|m| !m.allows(step, d.cfg.mode_fresh));
            if verify_close && !stale {
                d.test_point(self.id, TestPoint::SubmitChecked);
            }
            // Every later write too is checked against a screen that has all output read.
            if check && !stale && !first && !self.all_fed() {
                return Err(UNFED.into());
            }
            if check && !stale && first && step != SubmitStep::Enter {
                if !Self::composer_empty(&g) || self.reply_blocked.load(Ordering::SeqCst) != 0 {
                    return Err(NOT_YET.into());
                }
                let b = &at.basis;
                let changed = self.run != b.run
                    || rev != b.rev
                    || !self.all_fed()
                    || self.written.lock().unwrap().0 != b.written;
                if changed {
                    return Err(CHANGED.into());
                }
            }
            if check && !stale {
                d.test_point(self.id, TestPoint::SubmitChecked);
            }
        }
        if stale {
            if let Some(m) = mode {
                m.spend();
            }
            // The trace's file is written with nothing held.
            drop(fences);
            drop((c, p, g));
            #[cfg(any(test, debug_assertions))]
            probe_trace(d.cfg.submit_probe.seams.trace.as_deref(), &|| {
                format!("stale {step:?}")
            });
            return Err(MODE_STALE.into());
        }
        if check && first && step != SubmitStep::Enter {
            at.evidence.before(input.as_deref());
        }
        if step == SubmitStep::PasteFile {
            let n = g
                .as_ref()
                .and_then(|s| composer_images_on(s.agent, &s.model))
                .unwrap_or(0);
            images.store(n, Ordering::SeqCst);
        }
        if step == SubmitStep::Enter {
            at.evidence.see(input.as_deref(), rev);
        }
        let r = write();
        if step != SubmitStep::Enter && matches!(r, Ok(n) if n > 0) {
            at.wrote.store(true, Ordering::SeqCst);
            at.pasted_at
                .store(stamp_of(Instant::now()), Ordering::SeqCst);
        }
        if check && matches!(r, Ok(n) if n > 0) {
            if first && step != SubmitStep::Enter {
                crate::log!(
                    "INFO",
                    "terminal {}: reply {} attempt {}: first write of the paste (reply revision {rev})",
                    self.id,
                    at.reply,
                    at.attempt
                );
            } else if step == SubmitStep::Enter {
                let waited = at.enter_waited.load(Ordering::SeqCst);
                let ms = if waited == 0 {
                    0
                } else {
                    stamp_of(Instant::now()).saturating_sub(waited) / 1_000_000
                };
                crate::log!(
                    "INFO",
                    "terminal {}: reply {} attempt {}: Enter written (waited {ms} ms for the paste to settle)",
                    self.id,
                    at.reply,
                    at.attempt
                );
            }
        }
        drop(fences);
        // One reading, one write: the next is read for again.
        if let Some(m) = mode {
            m.spend();
        }
        let mut changed = None;
        let mut entered_at = None;
        if step == SubmitStep::Enter && matches!(r, Ok(n) if n > 0) {
            let ch = c.tracker.on_input(b"\r");
            if c.stamp(ch, now_ms()) {
                changed = Some(c.listed().0);
            }
            // The stamp every status after this Enter is above, read under the status lock
            // it is stamped under (review F7).
            entered_at = Some(c.last_stamp());
        }
        drop(c);
        let mut typed = None;
        if let (Some((_, _, check)), Some(at)) = (&rights_held, entered_at) {
            if let Some(reply) = check.reply {
                // The session file's identity and end, taken while the write locks are
                // held: the message's entry comes after (`super::attribution`).
                typed = d
                    .agent_ops
                    .typed(reply, self.run, at)
                    .and_then(super::attribution::Typed::at_enter);
            }
        }
        // Nothing below may hold the fence: it takes the registry.
        drop(rights_held);
        // As `follow_status` does, with the prompt still held.
        match changed {
            Some(Some(AgentStatus::Ended)) => {
                p.end();
            }
            Some(Some(AgentStatus::NeedsYou)) | None => {}
            Some(_) => {
                p.left_needs_you();
            }
        }
        drop(p);
        drop(g);
        // A message typed for an agent: remembered by its session, time and keyed hash
        // (`super::attribution`), off every lock.
        if let Some(m) = typed {
            let session = xshell_core::chat::stream_session(&self.spec()).map(str::to_string);
            d.attribution
                .typed(self.id, m, session.as_deref(), now_ms());
            // Its last line is read again: the message is its newest one.
            d.last_lines.request(self.id);
        }
        if changed.is_some() {
            super::agent::changed(d, self);
        }
        Ok(r)
    }

    /// Whether the screen model has taken all output read so far: nothing unfed, no
    /// character's start held back (`held`).
    fn all_fed(&self) -> bool {
        self.unfed.load(Ordering::SeqCst) == 0 && !self.held.load(Ordering::SeqCst)
    }

    /// Whether the agent's answer to the reply's paste has settled, so the frame Enter is
    /// checked on is the one the paste led to: what the reply depends on (the composer, its
    /// input, the bracketed paste mode and any prompt: the reply key, `sync_reply_key`)
    /// changed after the last piece of the paste was written (its echo arrived), has not
    /// changed for `Config::submit_settle_quiet` since, and no output read is left unfed to
    /// the screen model. Output elsewhere on the screen (a busy agent's spinner and timer)
    /// does not count, so a working agent settles too. And the composer, `input` as just
    /// read, shows the whole reply (`Evidence::shows`: its text, whitespace aside, or its
    /// collapsed paste chip): a changed revision alone is no evidence, as a partial redraw
    /// (the first letter only) or a held echo is not (fine-windows-replies A3, all
    /// platforms). Under the screen lock, with the key just read. The test switch
    /// (`Config::submit_settle` off) skips all of this.
    ///
    /// `None` when settled, else the first part that is not (for the log).
    fn unsettled(&self, d: &Daemon, at: &Attempt, input: Option<&str>) -> Option<&'static str> {
        if !d.cfg.submit_settle {
            return None;
        }
        let pasted = at.pasted_at.load(Ordering::SeqCst);
        let changed = self.reply_changed_at.load(Ordering::SeqCst);
        let now = stamp_of(Instant::now());
        if !self.all_fed() {
            Some("output-unfed")
        } else if pasted == 0 || changed <= pasted {
            Some("no-echo-yet")
        } else if now.saturating_sub(changed) < d.cfg.submit_settle_quiet.as_nanos() as u64 {
            Some("reply-key-churn")
        } else if !at.evidence.shows(input) {
            Some(if input.is_none() {
                "composer-unreadable"
            } else {
                "composer-does-not-show-the-reply"
            })
        } else {
            None
        }
    }

    /// The refusals of a reply that do not depend on the screen (`term.submit` admission):
    /// this Host takes replies, the Terminal is a direct Claude Code or Codex chat, its
    /// process has not exited and is not being closed (a Relaunch in progress passes), and
    /// its input takes writes that cannot block and is not stuck.
    pub fn admit_checks(&self, d: &Daemon) -> Result<(), String> {
        if !d.cfg.submit {
            return Err(SUBMIT_UNSUPPORTED.into());
        }
        let agent = self.status.lock().unwrap().tracker.agent();
        if agent.is_none() || xshell_core::chat::chat_agent(&self.spec()).is_none() {
            return Err(SUBMIT_NOT_CHAT.into());
        }
        {
            let l = self.life.lock().unwrap();
            if l.exited.is_some() && !l.relaunching || l.closing {
                return Err("terminal has exited".into());
            }
        }
        if !self.reply_writes {
            return Err(SUBMIT_NO_NONBLOCK.into());
        }
        if self.reply_stuck.load(Ordering::SeqCst) {
            return Err(SUBMIT_STUCK.into());
        }
        d.reply_gate.admit(self)
    }

    /// Whether this Terminal runs Claude Code directly (its spec and its status tracker).
    pub(crate) fn is_claude(&self) -> bool {
        xshell_core::chat::chat_agent(&self.spec()) == Some(xshell_core::chat::ChatAgent::Claude)
            && self.status.lock().unwrap().tracker.agent() == Some(HookAgent::Claude)
    }

    /// Whether the agent's Agent Status is `Ended` (Claude Code's session-end hook): the
    /// console may outlive it in a wrapper shell, with its last frame on the screen.
    pub(crate) fn agent_ended(&self) -> bool {
        self.status.lock().unwrap().tracker.status() == Some(AgentStatus::Ended)
    }

    /// A stopped paste was left open for a reader that could not be verified (Windows,
    /// fine-windows-replies B1): no reply is typed until the composer is seen empty, with all
    /// output fed, and settled for [`UNBLOCK_QUIET`] after the stop ([`Self::readiness`]).
    /// `reply_blocked` holds when it stopped (a [`stamp_of`]).
    fn block_replies(&self) {
        self.reply_blocked
            .store(stamp_of(Instant::now()), Ordering::SeqCst);
        crate::log!(
            "WARN",
            "terminal {}: a stopped reply's paste was left open for a reader that could not be verified; replies wait until the composer reads empty again",
            self.id
        );
    }

    /// Whether the screen ends with Claude Code's composer, and not one Codex would draw.
    fn claude_composer(screen: &Option<Screen>) -> bool {
        screen.as_ref().is_some_and(|s| {
            s.agent == HookAgent::Claude
                && composer_on(HookAgent::Claude, &s.model)
                && !composer_on(HookAgent::Codex, &s.model)
        })
    }

    /// Whether a reply may be typed now, from the Terminal's lifecycle, then its screen,
    /// prompt and status (held together, [`Self::reply_ready`]), then the platform gate
    /// (`Daemon::reply_gate`, only once the screen showed the composer): exited or closing
    /// is never (`ended`); needing you (a needs-you status, a prompt current or on screen)
    /// is never (`needs-you`); relaunching, no screen model, no composer or no bracketed
    /// paste is later. A filter only: each write checks again ([`Self::write_if_ready`]).
    pub fn readiness(&self, d: &Daemon) -> Readiness {
        self.readiness_why(d).0
    }

    /// [`Self::readiness`], and why it is not now ([`WaitReason`], for the log).
    pub fn readiness_why(&self, d: &Daemon) -> (Readiness, Option<WaitReason>) {
        {
            let l = self.life.lock().unwrap();
            if l.closing || l.exited.is_some() && !l.relaunching {
                return (
                    Readiness::Never(ReturnReason::Ended),
                    Some(WaitReason::Ended),
                );
            }
            if l.relaunching {
                return (Readiness::Later(None), Some(WaitReason::Relaunching));
            }
        }
        {
            let g = self.screen.lock().unwrap();
            let p = self.prompt.lock().unwrap();
            let c = self.status.lock().unwrap();
            // While blocked (B1), every look at the screen counts for when it last changed,
            // a draft's too.
            let blocked = self.reply_blocked.load(Ordering::SeqCst);
            let now = stamp_of(Instant::now());
            if let (true, Some(s)) = (blocked != 0, g.as_ref()) {
                self.sync_reply_key(s, &s.model.rows(), now);
            }
            match Self::reply_wait(&g, &p, &c) {
                None => {}
                Some(WaitReason::Prompt) => {
                    return (
                        Readiness::Never(ReturnReason::NeedsYou),
                        Some(WaitReason::Prompt),
                    )
                }
                Some(why) => return (Readiness::Later(None), Some(why)),
            }
            if !Self::composer_empty(&g) {
                return (Readiness::Later(None), Some(WaitReason::Draft));
            }
            // Blocked by a paste left open (B1): the composer reads empty now on a screen the
            // agent drew after the stop (output fed since), with all output fed, and what a
            // reply depends on (the reply key: the composer, its input, the bracketed paste
            // mode, a prompt) has not changed for `UNBLOCK_QUIET`, counted from the stop at
            // the earliest. By time and feed, not by revision: an identical empty redraw
            // moves no revision, and a mode toggle may move it while output is still unfed
            // (Sol's second review). A screen nothing was fed to since the stop (the output
            // stalled) is the one from before it.
            if blocked != 0 {
                let since = blocked.max(self.reply_changed_at.load(Ordering::SeqCst));
                let quiet = now.saturating_sub(since) >= UNBLOCK_QUIET.as_nanos() as u64;
                let drawn = self.fed_at.load(Ordering::SeqCst) > blocked;
                if !self.all_fed() || !quiet || !drawn {
                    // Looked at again then, also with nothing on the screen changing.
                    let at = moment_of(if quiet { now } else { since }) + UNBLOCK_QUIET;
                    return (Readiness::Later(Some(at)), Some(WaitReason::Blocked));
                }
                self.reply_blocked.store(0, Ordering::SeqCst);
            }
        }
        let r = d.reply_gate.check(self);
        let why = match r {
            Readiness::Now => None,
            _ => Some(WaitReason::Gate),
        };
        (r, why)
    }

    /// Whether the composer [`Self::reply_ready`] recognised holds nothing (`composer_empty_on`:
    /// nothing, or only the agent's faint placeholder) on a current screen (no character held
    /// back): a reply is typed only into an empty one, never into a draft (the user's at the
    /// computer, a chip, what is left of an earlier paste), with which it would be sent as one
    /// message (plan decision 7, amended).
    fn composer_empty(screen: &Option<Screen>) -> bool {
        screen
            .as_ref()
            .is_some_and(|s| !s.model.pending() && composer_empty_on(s.agent, &s.model))
    }

    /// What the reply queue sees of this Terminal now ([`Look`]). Its readiness first
    /// ([`Self::readiness`]), then the screen, the input thread's progress and the status,
    /// each locked alone.
    pub fn look(&self, d: &Daemon) -> Look {
        let (readiness, wait) = self.readiness_why(d);
        let relaunching = self.life.lock().unwrap().relaunching;
        let (input, rev, changed, unfed) = {
            let g = self.screen.lock().unwrap();
            // Unwatched, the reading may be late: a change it finds is dated at the last
            // output.
            let fed = self.fed_at.load(Ordering::SeqCst);
            let (rev, input) = match g.as_ref() {
                Some(s) => self.sync_reply_key(s, &s.model.rows(), fed),
                None => (self.reply_rev.load(Ordering::SeqCst), None),
            };
            (
                input,
                rev,
                self.reply_changed_at.load(Ordering::SeqCst),
                u64::from(!self.all_fed()),
            )
        };
        // Written first: an input counted as written was stamped before it was counted.
        let written = self.written.lock().unwrap().0;
        let wrote = self.wrote_at.load(Ordering::SeqCst);
        let queued = self.queued.load(Ordering::SeqCst);
        // Quiet: what the reply depends on unchanged, no input left to write and no output
        // left to feed (a spinner elsewhere on the screen does not count).
        let quiet_since = (queued <= written && unfed == 0).then(|| moment_of(changed.max(wrote)));
        let (working, status_stamp) = {
            let c = self.status.lock().unwrap();
            let working = match c.tracker.status() {
                Some(AgentStatus::Working) => Some(true),
                Some(_) => Some(false),
                None => None,
            };
            (working, c.last_stamp())
        };
        Look {
            run: self.run,
            readiness,
            quiet_since,
            input,
            rev,
            written,
            prompt_epoch: self.prompt_epoch.load(Ordering::SeqCst),
            status_stamp,
            pause: d.reply_pauses.load(Ordering::SeqCst) + self.pause_epoch.load(Ordering::SeqCst),
            working,
            relaunching,
            wait,
            input_queued: queued > written,
            output_unfed: unfed != 0,
        }
    }

    /// Whether a Permission Prompt is current (listed, or waiting to be).
    pub fn prompt_is_current(&self) -> bool {
        self.prompt.lock().unwrap().is_current()
    }

    /// When the last reading of the agent console's input mode by a reply refused (no VT
    /// input, or no reading), if that was within `ttl`.
    pub fn last_mode_refusal(&self, ttl: Duration) -> Option<Instant> {
        match *self.input_mode.lock().unwrap() {
            Some((false, at)) if at.elapsed() <= ttl => Some(at),
            _ => None,
        }
    }

    /// Start typing `typing` (a checked text, and the checked paths of dropped files, as
    /// [`Typing::reply`] makes them) into the agent's chat: queue its bracketed pastes and,
    /// after `Config::submit_enter_delay`, Enter, as one item for the input thread. It never
    /// touches the size. Not started (`Err`, the reason; `done` never called) unless the
    /// process lives and is not relaunching, its input is not stuck, and the reply is ready
    /// ([`Self::reply_ready`], checked with the screen held until it is queued); otherwise
    /// `done` gets the outcome from the input thread, which writes each piece of the paste
    /// and Enter only with readiness checked and held ([`Self::write_if_ready`]).
    pub fn start_delivery(
        self: &Arc<Self>,
        d: &Arc<Daemon>,
        typing: Typing,
        handled_completion_id: Option<Uuid>,
        done: SubmitDone,
        at: Arc<Attempt>,
    ) -> Result<(), String> {
        self.reply_life()?;
        if *fence_shared(&d.reply_fence) {
            return Err(FROZEN.into());
        }
        if self.run != at.basis.run {
            return Err(CHANGED.into());
        }
        // From here the screen watches what its composer shows of the reply.
        *self.reply_probe.lock().unwrap() = Arc::downgrade(&at);
        if self.reply_stuck.load(Ordering::SeqCst) {
            return Err(SUBMIT_STUCK.into());
        }
        let id = self.id;
        let guard = typing.guard.clone();
        let gated_mode = !matches!(d.cfg.input_mode, super::InputModeGate::Off);
        // The images in the composer right before the current file's paste (delivery, not
        // admission: input queued ahead of this reply may change the composer).
        let images = Arc::new(AtomicUsize::new(0));
        let mode = Arc::new(ReplyMode::default());
        let (weak, dg, base, gm) = (
            Arc::downgrade(self),
            d.clone(),
            images.clone(),
            gated_mode.then(|| mode.clone()),
        );
        // A probe's refusal once this many bytes of the paste were written.
        let (stop_after, mut sent) = (d.cfg.submit_probe.stop_after, 0usize);
        let (at2, wrote) = (at.clone(), at.wrote.clone());
        #[cfg(any(test, debug_assertions))]
        let mut paused = false;
        let gate: SubmitGate = Box::new(move |step, write| {
            dg.test_point(
                id,
                match step {
                    SubmitStep::Paste | SubmitStep::PasteFile => TestPoint::SubmitPaste,
                    SubmitStep::Enter => TestPoint::SubmitEnter,
                    SubmitStep::Close => TestPoint::SubmitClose,
                },
            );
            // The backpressure probe: the output stops draining here, before this write.
            #[cfg(any(test, debug_assertions))]
            {
                let seams = &dg.cfg.submit_probe.seams;
                let paste = matches!(step, SubmitStep::Paste | SubmitStep::PasteFile);
                if let (Some(wait), Some(file), false, true) = (
                    seams.pause_on_paste,
                    seams.drain_pause.as_deref(),
                    paused,
                    paste && sent >= seams.pause_after,
                ) {
                    paused = true;
                    probe_trace(seams.trace.as_deref(), &|| format!("pause at {sent}"));
                    if let Some(ack) = seams.pause_ack.as_deref() {
                        let by = Instant::now() + Duration::from_secs(20);
                        while !ack.exists() && Instant::now() < by {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                    let _ = std::fs::write(file, b"");
                    probe_trace(seams.trace.as_deref(), &|| "paused".into());
                    std::thread::sleep(wait);
                }
            }
            if step != SubmitStep::Close && stop_after.is_some_and(|k| sent >= k) {
                return Err(NOT_YET.into());
            }
            // A message of the agent surface: its records resolved under the registry lock
            // (nothing held here), checked under the rights fence in the write itself; again
            // when a change landed in between. Never for the paste's close.
            let mut moved = 0;
            let r = loop {
                let check = guard.as_ref().filter(|_| step != SubmitStep::Close);
                let resolved = check.map(|g| {
                    let reg = dg.reg.lock().unwrap();
                    g.resolve(&dg.agent_ops.fence, &reg)
                });
                let r = weak
                    .upgrade()
                    .ok_or_else(|| "terminal has exited".to_string())?
                    .write_if_ready(
                        &dg,
                        step,
                        write,
                        &base,
                        gm.as_deref(),
                        &at2,
                        check.zip(resolved.as_ref()),
                    );
                match r {
                    Err(e) if e == super::rights_fence::FENCE_MOVED && moved < 16 => moved += 1,
                    r => break r,
                }
            };
            if let Ok(Ok(n)) = &r {
                sent += n;
                #[cfg(any(test, debug_assertions))]
                if *n > 0 && step == SubmitStep::Paste {
                    dg.test_point(id, TestPoint::SubmitPasteWritten);
                }
            }
            r
        });
        // Windows: the agent console's input mode, read before the paste and before Enter,
        // holding nothing (it starts a helper).
        let vet: Option<SubmitVet> = gated_mode.then(|| {
            let (weak, dv) = (Arc::downgrade(self), d.clone());
            // The Claude Code process the reply's first reading found attached: every later
            // reading of this reply must find the same one (B2, Sol's second review).
            let mut pinned: Option<u32> = None;
            Box::new(move |step: SubmitStep| -> Result<Duration, String> {
                let t0 = Instant::now();
                mode.spend();
                dv.test_point(id, TestPoint::SubmitMode);
                let t = weak
                    .upgrade()
                    .ok_or_else(|| "terminal has exited".to_string())?;
                t.reply_life()?;
                // The reading is as old as this: the helper samples the mode after it starts,
                // and may take any time to answer.
                let sampled_from = Instant::now();
                let reading = t.read_input_mode(&dv);
                let vt = matches!(reading, Ok((m, ..)) if m & crate::console_mode::VT_INPUT != 0);
                // Windows: the Claude Code process the Terminal started is attached to the
                // console (B2, `console_mode::launched_readers`): a wrapper shell left with
                // Claude Code's last frame and its mode reads nothing of ours, and another
                // process of that name is not it. Within one reply it stays the same process.
                // A console-reading child of Claude Code is not what the pin covers: the
                // gate's check that Claude Code's own composer is on the screen does.
                let reader = match reading {
                    Ok((_, _, r)) => r,
                    Err(_) => None,
                };
                let changed = match (pinned, reader) {
                    (Some(p), Some(r)) if r != 0 => p != r,
                    _ => false,
                };
                if let (None, Some(r)) = (pinned, reader) {
                    if r != 0 {
                        pinned = Some(r);
                    }
                }
                let no_reader = dv.reply_gate.claude_only() && (reader == Some(0) || changed);
                let vt = vt && !no_reader;
                *t.input_mode.lock().unwrap() = Some((vt, Instant::now()));
                #[cfg(any(test, debug_assertions))]
                probe_trace(dv.cfg.submit_probe.seams.trace.as_deref(), &|| {
                    let ms = t0.elapsed().as_millis();
                    let leader = t.pid.map_or("-".into(), |p| p.to_string());
                    match &reading {
                        Ok((m, procs, reader)) => format!(
                            "mode step={step:?} leader={leader} raw=0x{m:08x} vt={} procs={} reader={} ms={ms}",
                            u8::from(vt),
                            procs.map_or("-".into(), |p| p.to_string()),
                            reader.map_or("-".into(), |p| p.to_string())
                        ),
                        Err(e) => format!("mode step={step:?} leader={leader} error={e} ms={ms}"),
                    }
                });
                match &reading {
                    Ok(_) if vt => {}
                    Ok(_) if no_reader && changed => {
                        crate::log!(
                            "INFO",
                            "terminal {id}: another Claude Code process is attached to the agent's console than the reply started with; reply refused"
                        );
                        return Err(SUBMIT_NO_VT_INPUT.into());
                    }
                    Ok(_) if no_reader => {
                        crate::log!(
                            "INFO",
                            "terminal {id}: the Claude Code process the terminal started is not attached to the agent's console; reply refused"
                        );
                        return Err(SUBMIT_NO_VT_INPUT.into());
                    }
                    Ok((m, ..)) => {
                        crate::log!(
                            "INFO",
                            "terminal {id}: the agent's console does not take VT input (mode 0x{m:08x}); reply refused"
                        );
                        return Err(SUBMIT_NO_VT_INPUT.into());
                    }
                    Err(e) => {
                        crate::log!(
                            "WARN",
                            "terminal {id}: cannot read the agent console's input mode: {e}; reply refused"
                        );
                        return Err(SUBMIT_NO_VT_INPUT.into());
                    }
                }
                mode.allow(step, sampled_from);
                drop(t);
                dv.test_point(id, TestPoint::SubmitModeRead);
                Ok(t0.elapsed())
            }) as SubmitVet
        });
        let dd = d.clone();
        let done: SubmitDone = Box::new(move |o: SubmitOutcome| {
            dd.test_point(id, TestPoint::Submitted);
            done(o);
        });
        let g = self.screen.lock().unwrap();
        let p = self.prompt.lock().unwrap();
        {
            let c = self.status.lock().unwrap();
            Self::reply_ready(&g, &p, &c)?;
        }
        // Each file must add one image to the composer's count before its paste.
        let (weak, da) = (Arc::downgrade(self), d.clone());
        let attach: SubmitAttach = Box::new(move |_| {
            da.test_point(id, TestPoint::SubmitAttach);
            weak.upgrade()
                .ok_or_else(|| "terminal has exited".to_string())?
                .images_attached(images.load(Ordering::SeqCst))
        });
        let input = self.input.lock().unwrap();
        let tx = input.as_ref().ok_or("terminal has exited")?;
        // Made only now: once made, its outcome is reported.
        let weak = Arc::downgrade(self);
        let stuck = Box::new(move || {
            crate::log!(
                "WARN",
                "terminal {id}: a stopped reply's paste could not be completed; replies are refused"
            );
            if let Some(t) = weak.upgrade() {
                t.reply_stuck.store(true, Ordering::SeqCst);
            }
        });
        let mut item = Submit::new(typing, d.cfg.submit_enter_delay, gate, done)
            .on_stuck(stuck)
            .on_attach(attach);
        if d.reply_gate.claude_only() && gated_mode {
            let weak = Arc::downgrade(self);
            item = item.on_blocked(Box::new(move || {
                if let Some(t) = weak.upgrade() {
                    t.block_replies();
                }
            }));
        }
        if let Some(observed) = handled_completion_id {
            let (weak, da) = (Arc::downgrade(self), d.clone());
            item.on_text = Some(Box::new(move || {
                if let Some(t) = weak.upgrade() {
                    if t.handle_completion(observed).unwrap_or(false) {
                        super::agent::changed(&da, &t);
                    }
                }
            }));
        }
        item.stall = d.cfg.submit_stall;
        item.settle_max = d.cfg.submit_settle_max;
        item.attach_timeout = d.cfg.submit_attach_timeout;
        item.markers_alone = d.cfg.submit_markers_alone;
        item.vet = vet;
        item.wrote = wrote;
        if let Some(n) = d.cfg.submit_probe.max_piece {
            item.max_piece = n;
        }
        let refused = match tx.try_send(Input::Submit(Box::new(item))) {
            Ok(()) => None,
            Err(TrySendError::Full(i)) => Some((i, "input backlog full")),
            Err(TrySendError::Disconnected(i)) => Some((i, "terminal has exited")),
        };
        if let Some((item, e)) = refused {
            // Not queued: refused here, so its outcome is never reported.
            if let Input::Submit(mut s) = item {
                s.done = None;
            }
            return Err(e.into());
        }
        self.queued.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// Publish the list after the prompt changed, if this Terminal is the one listed.
    fn publish_prompt(&self, d: &Daemon) {
        let reg = d.reg.lock().unwrap();
        let listed = reg
            .terminals
            .get(&self.id)
            .is_some_and(|c| std::ptr::eq(Arc::as_ptr(c), self));
        if listed && !reg.frozen {
            d.broadcast_terminals(&reg);
        }
    }

    /// Continue prompt ids above `floor`, persisted by the run before a restart.
    pub fn restore_prompt_floor(&self, floor: u64) {
        self.prompt.lock().unwrap().restored(floor);
    }

    /// Test hook: the screen model's revision.
    pub fn screen_rev(&self) -> u64 {
        self.screen_rev.load(Ordering::SeqCst)
    }

    /// Start this run's Agent Status afresh, as a running process would (tests only: a
    /// Terminal restored without a process has ended).
    #[cfg(test)]
    pub(crate) fn reset_status_for_test(&self) {
        let tracker = Tracker::new(&self.spec());
        *self.status.lock().unwrap() = StatusCell::new(tracker, 0);
    }

    /// The Agent Status of this run.
    pub fn agent_status(&self) -> Option<AgentStatus> {
        self.status.lock().unwrap().tracker.status()
    }

    /// A hook's report for process `run`. A change reaches the prompt before the list that
    /// carries it is published.
    /// Whether run `run` of this Terminal may report: an agent Terminal, the current run.
    /// Nothing changes (a link-only report).
    pub fn check_agent_report(&self, run: u64) -> Result<(), String> {
        let c = self.status.lock().unwrap();
        if c.tracker.agent().is_none() {
            return Err("not an agent terminal".into());
        }
        if run != self.run {
            return Err("stale run".into());
        }
        Ok(())
    }

    pub fn on_agent_event(
        &self,
        d: &Daemon,
        run: u64,
        status: AgentStatus,
    ) -> Result<bool, String> {
        let changed = {
            let mut c = self.status.lock().unwrap();
            if c.tracker.agent().is_none() {
                return Err("not an agent terminal".into());
            }
            if run != self.run {
                return Err("stale run".into());
            }
            let changed = c.tracker.on_event(status)?;
            c.stamp(changed, now_ms()).then(|| c.listed())
        };
        if let Some((status, stamp)) = changed {
            self.follow_status(d, status, stamp);
        }
        Ok(changed.is_some())
    }

    /// Exact-token handling never changes lifecycle. Caller publishes after releasing locks.
    pub fn handle_completion(&self, observed: Uuid) -> Result<bool, String> {
        self.reply_life()?;
        let mut c = self.status.lock().unwrap();
        if c.tracker.agent().is_none() {
            return Err("not an agent terminal".into());
        }
        if c.tracker.status() == Some(AgentStatus::Ended) {
            return Err("terminal has exited".into());
        }
        Ok(c.handle_completion(observed))
    }

    /// Successfully queued input may answer a prompt or interrupt a turn.
    pub fn note_input(&self, d: &Daemon, data: &[u8]) {
        let changed = {
            let mut c = self.status.lock().unwrap();
            let changed = c.tracker.on_input(data);
            c.stamp(changed, now_ms()).then(|| c.listed())
        };
        if let Some((status, stamp)) = changed {
            self.follow_status(d, status, stamp);
            super::agent::changed(d, self);
        }
    }

    /// Runs once the process has exited and its output is drained. During a Relaunch the
    /// exit is held back: no `term.exit`, and the attached connections stay for the
    /// replacement.
    fn publish_exit(self: &Arc<Self>, d: &Arc<Daemon>, code: i32) {
        let mut reg = d.reg.lock().unwrap();
        let held = {
            let mut l = self.life.lock().unwrap();
            let hold = l.relaunching && !l.closing && !reg.frozen;
            if hold {
                l.exited = Some(code);
                l.held_exit = Some(code);
            }
            hold
        };
        if held {
            self.input.lock().unwrap().take();
            self.life_cv.notify_all();
        } else {
            self.finish_exit(d, &mut reg, code);
        }
        drop(reg);
        d.test_point(self.id, TestPoint::ExitHandled { pid: self.pid });
    }

    /// Mark the Terminal ended and tell every connection, unless the Daemon is upgrading or
    /// shutting down or this Terminal is not the one listed under its UUID.
    fn finish_exit(self: &Arc<Self>, d: &Arc<Daemon>, reg: &mut Registry, code: i32) {
        // Published by the `terminals` list below.
        {
            let mut c = self.status.lock().unwrap();
            let changed = c.tracker.on_exit();
            c.stamp(changed, now_ms());
        }
        self.prompt.lock().unwrap().end();
        {
            let mut o = self.out.lock().unwrap();
            o.exit_code = Some(code);
            let subs = std::mem::take(&mut o.subs);
            o.watchers.extend(subs);
        }
        // Ends the input thread, which drops the PTY writer.
        self.input.lock().unwrap().take();
        let closing = {
            let mut l = self.life.lock().unwrap();
            l.exited = Some(code);
            l.closing
        };
        self.life_cv.notify_all();
        if reg.frozen {
            // Upgrade/shutdown: the Terminal stays in the state file and on the Desktops.
            return;
        }
        if !d.is_current(reg, self) {
            // A Relaunch replacement whose start failed: the listed Terminal is not this one.
            return;
        }
        if let Some(f) = frame(&ServerMsg::TermExit {
            terminal: self.id,
            code,
        }) {
            d.broadcast_about(reg, self.id, &self.spec(), f);
        }
        if closing {
            // Its rights ended when the close was accepted; a Link given since is dropped
            // with it (saved below).
            let _fence = d.agent_ops.fence.change();
            drop(super::rights::on_closed(reg, self.id));
            reg.terminals.remove(&self.id);
            d.touch_idle(reg);
            d.replies.closed(self.id);
            super::agent::forget_mcp_config(&d.cfg, self.id);
            // Who typed its messages goes with it (`super::attribution`).
            d.attribution.forget(self.id);
        } else {
            d.replies.kick(self.id);
        }
        // Also when it stays listed: the state file must stop naming its process, whose pid
        // may be reused from now on.
        d.persist(reg);
        d.broadcast_terminals(reg);
    }

    /// The current launch spec.
    pub fn spec(&self) -> LaunchSpec {
        self.record.lock().unwrap().spec.clone()
    }

    /// Whether this Terminal's current spec runs `agent`'s session `sid`
    /// (`LaunchSpec::agent_session`). Only Pi additionally scopes the ID to `cwd`.
    pub fn runs_session(&self, agent: &str, sid: &str, cwd: &str) -> bool {
        let r = self.record.lock().unwrap();
        r.spec.agent_session() == Some((agent, sid))
            && (agent != "pi"
                || xshell_core::pi::project_key(&r.spec.cwd) == xshell_core::pi::project_key(cwd))
    }

    /// How this Terminal holds its session now. Locks `life` alone.
    pub fn session_hold(&self) -> SessionHold {
        let unresolved = self.pid.is_none() && self.kept_leader.is_some();
        self.life.lock().unwrap().hold(unresolved)
    }

    /// When this Terminal was first opened (kept across Relaunches and restarts).
    pub fn created_at_ms(&self) -> u64 {
        self.record.lock().unwrap().created_at_ms
    }

    /// Whether this run is live: it has not exited (nor was restored without a process),
    /// is not closing and is not being relaunched. With the reason it is not.
    pub fn check_live(&self) -> Result<(), String> {
        self.life
            .lock()
            .unwrap()
            .check_relaunch()
            .map_err(|e| e.replace("terminal is already relaunching", "terminal is relaunching"))
    }

    /// Whether a Relaunch may start now: `Ok(true)` when the process has ended (a Relaunch
    /// starts it again), `Ok(false)` when it runs.
    pub fn check_relaunch(&self) -> Result<bool, String> {
        self.life
            .lock()
            .unwrap()
            .check_restart(self.is_unresolved())
    }

    /// Restored without a process while its previous run's leftovers may still run.
    pub fn is_unresolved(&self) -> bool {
        self.pid.is_none() && self.kept_leader.is_some()
    }

    /// Reserve the Terminal for a Relaunch with `change`: from now on its exit is held back
    /// (it holds its session) and the state file names the pending spec. Refused while it
    /// is closing, already relaunching or unresolved. `Ok(true)`: its process had ended.
    pub fn begin_relaunch(&self, change: &RelaunchChange) -> Result<bool, String> {
        // No reply write is between its check and its syscall from here on.
        let _fence = fence_exclusive(&self.write_fence);
        let mut r = self.record.lock().unwrap();
        let mut l = self.life.lock().unwrap();
        let ended = l.check_restart(self.is_unresolved())?;
        l.relaunching = true;
        self.pause_epoch.fetch_add(1, Ordering::SeqCst);
        r.pending = Some(change.clone());
        Ok(ended)
    }

    /// Undo [`Terminal::begin_relaunch`] after a failed Relaunch: publish an exit held back
    /// in the meantime, exactly once, and drop the pending spec from the state file.
    pub fn abort_relaunch(
        self: &Arc<Self>,
        d: &Arc<Daemon>,
        reg: &mut Registry,
    ) -> Result<(), String> {
        self.record.lock().unwrap().pending = None;
        if let Some(r) = self.open_links() {
            super::session_link::readmit_one(d, self, r);
        }
        let held = {
            let mut l = self.life.lock().unwrap();
            l.relaunching = false;
            self.pause_epoch.fetch_add(1, Ordering::SeqCst);
            l.held_exit.take()
        };
        // The pending spec is gone from the record and from the session settings in one
        // save (the store never held it). A rollback that cannot be saved is reported.
        let saved = if reg.frozen {
            Ok(())
        } else {
            d.commit_staged(reg, None, d.stage_settings())
                .map_err(String::from)
        };
        if let Some(code) = held {
            self.finish_exit(d, reg, code);
        }
        // Its replies waited through the Relaunch: the old run goes on, or has ended.
        d.replies.kick(self.id);
        saved
    }

    /// The spec a Relaunch in progress will start, on `base` (the record's spec, or a
    /// candidate for it); `None` without one.
    pub fn pending_spec_on(&self, base: &LaunchSpec) -> Option<LaunchSpec> {
        let r = self.record.lock().unwrap();
        r.pending
            .as_ref()
            .and_then(|change| relaunch_spec(base, change).ok())
    }

    /// Whether a `term.close` of this Terminal was accepted.
    pub fn close_intent(&self) -> bool {
        self.record.lock().unwrap().close_intent
    }

    /// Record (or drop) the intent of an accepted `term.close`, for the state file.
    pub fn set_close_intent(&self, on: bool) {
        self.record.lock().unwrap().close_intent = on;
    }

    /// Name (or stop naming) the process a Relaunch started to replace this one's.
    pub fn set_replacement(&self, leader: Option<Leader>) {
        self.record.lock().unwrap().replacement = leader;
    }

    /// What a Relaunch restarts with: spec, metadata, creation time and the current size.
    pub fn relaunch_parts(&self) -> (LaunchSpec, Map<String, Value>, u64, (u16, u16)) {
        let r = self.record.lock().unwrap();
        let size = self.io.lock().unwrap().arb.current();
        (r.spec.clone(), r.meta.clone(), r.created_at_ms, size)
    }

    /// Move the attached connections and the size arbiter to `next`, which replaces this
    /// Terminal under its UUID, and send them `next`'s replay: a reset, then whatever `next`
    /// printed so far (a Mobile: its tail). A size this Terminal took after `next` started
    /// is applied to `next`. Returns the overflows to recover.
    pub fn hand_over(&self, next: &Terminal) -> Vec<Overflow> {
        let (subs, arb) = {
            let mut io = self.io.lock().unwrap();
            let mut o = self.out.lock().unwrap();
            let (cols, rows) = io.arb.current();
            // An ended Terminal's watchers get the new process too (A15).
            let mut subs = std::mem::take(&mut o.subs);
            subs.extend(std::mem::take(&mut o.watchers));
            (
                subs,
                std::mem::replace(&mut io.arb, SizeArbiter::new(cols, rows)),
            )
        };
        // The replacement resumes the same session, and its stamps continue after this run's,
        // also one it made already (its reader runs before the hand-over).
        let floor = self.status.lock().unwrap().last_stamp();
        next.status.lock().unwrap().raise_floor(floor);
        // Prompt ids too: an answer to this run's prompt never matches the next run's.
        let (ids, reserved) = {
            let p = self.prompt.lock().unwrap();
            (p.high_water(), p.reserved())
        };
        next.prompt.lock().unwrap().inherit(ids, reserved);
        // A reply admitted before this run needed you is returned from the next run too.
        next.prompt_epoch
            .fetch_add(self.prompt_epoch.load(Ordering::SeqCst), Ordering::SeqCst);
        let line = self.last_line.lock().unwrap().clone();
        *next.last_line.lock().unwrap() = line;
        // Its rights (ADR-0023): the same Terminal, the same Links, under the lock that lists
        // the replacement.
        next.set_rights(self.rights());
        // The replacement resumes the session the agent linked: a `term.update` naming
        // another one is still refused before the new run reports. A report still waiting
        // was the old run's and stays behind.
        let resumes = next.spec().session_id;
        let agent = self.agent_session().filter(|a| resumes.as_ref() == Some(a));
        next.link.lock().unwrap().agent_session = agent;
        let mut dropped = Vec::new();
        let mut io = next.io.lock().unwrap();
        let spawned = io.arb.current();
        let inherited = arb.current();
        io.arb = arb;
        io.arb.set_applied(spawned);
        let mut o = next.out.lock().unwrap();
        if inherited != spawned {
            let _ = next.apply_size(&mut io, &mut o, inherited);
        }
        // If inheriting the grid failed, viewers need the spawned grid for replay.
        let (cols, rows) = io.arb.current();
        let mut full = None;
        let mut tail = None;
        for (conn, ob) in subs {
            if inherited != spawned && ob.wants_sizes() {
                if let Some(f) = frame(&ServerMsg::TermSize {
                    terminal: self.id,
                    cols,
                    rows,
                }) {
                    ob.push_size(self.id, f);
                }
            }
            let snap = if ob.is_mobile() {
                tail.get_or_insert_with(|| o.replay.snapshot_tail(next.mobile_replay_cap))
            } else {
                full.get_or_insert_with(|| o.replay.snapshot())
            };
            dropped.extend(overflowed(
                &ob,
                ob.push_snapshot(
                    self.id,
                    snap,
                    REPLAY_CHUNK,
                    o.replay.bracketed_paste(),
                    true,
                ),
            ));
            o.subs.insert(conn, ob);
        }

        dropped
    }

    pub fn is_exited(&self) -> bool {
        self.life.lock().unwrap().exited.is_some()
    }

    pub fn wait_exited(&self, deadline: Instant) -> bool {
        let mut l = self.life.lock().unwrap();
        while l.exited.is_none() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            l = self.life_cv.wait_timeout(l, left).unwrap().0;
        }
        true
    }

    /// Subscribe `conn`: queue the reply (`{exitCode, cols, rows}`), then the replay (a
    /// Mobile's is a shorter tail), atomically with respect to new output and size changes
    /// (both happen under the size and output locks). For an exited Terminal, `term.exit`
    /// follows the replay. Returns the overflows to recover, and whether no other connection
    /// is attached.
    pub fn attach(&self, conn: ConnId, ob: &Arc<Outbox>, id: Option<u64>) -> (Vec<Overflow>, bool) {
        let mut dropped = Vec::new();
        let io = self.io.lock().unwrap();
        let mut o = self.out.lock().unwrap();
        if let Some(id) = id {
            let (cols, rows) = io.arb.current();
            let res = json!({ "exitCode": o.exit_code, "cols": cols, "rows": rows });
            ob.push_about(self.id, Arc::from(encode_res(id, Ok(res))));
        }
        let snap = if ob.is_mobile() {
            o.replay.snapshot_tail(self.mobile_replay_cap)
        } else {
            o.replay.snapshot()
        };
        dropped.extend(overflowed(
            ob,
            ob.push_snapshot(
                self.id,
                &snap,
                REPLAY_CHUNK,
                o.replay.bracketed_paste(),
                true,
            ),
        ));
        let alone = o.subs.keys().all(|c| *c == conn);
        match o.exit_code {
            Some(code) => {
                if let Some(f) = frame(&ServerMsg::TermExit {
                    terminal: self.id,
                    code,
                }) {
                    ob.push_about(self.id, f);
                }
                o.watchers.insert(conn, ob.clone());
            }
            None => {
                o.subs.insert(conn, ob.clone());
            }
        }
        (dropped, alone)
    }

    /// Unsubscribe `conn` and forget its size. A Mobile's output still queued is dropped.
    /// Returns whether the size changed (an owning Mobile left; see [`SizeArbiter::forget`]).
    pub fn detach(&self, conn: ConnId) -> bool {
        let mut io = self.io.lock().unwrap();
        let mut o = self.out.lock().unwrap();
        if let Some(ob) = o.subs.remove(&conn) {
            if ob.is_mobile() {
                ob.cancel_output(self.id);
            }
        }
        o.watchers.remove(&conn);
        match io.arb.forget(conn) {
            Some(sz) if self.apply_size(&mut io, &mut o, sz).is_ok() => {
                self.notify_size(&o, sz);
                true
            }
            _ => false,
        }
    }

    /// Tell the attached connections that want it (Mobiles, and Desktops with
    /// `term.size.desktop`) the size now applied.
    fn notify_size(&self, o: &TermOutput, (cols, rows): (u16, u16)) {
        let mut told = o.subs.values().filter(|ob| ob.wants_sizes()).peekable();
        if told.peek().is_none() {
            return;
        }
        if let Some(f) = frame(&ServerMsg::TermSize {
            terminal: self.id,
            cols,
            rows,
        }) {
            for ob in told {
                ob.push_size(self.id, f.clone());
            }
        }
    }

    /// Recover a Mobile connection's dropped output: the redraw nudge when nobody else is
    /// attached, else (a nudge would reflow everyone's screen) a fresh tail of the replay in
    /// place of what is still queued.
    pub fn recover_mobile_overflow(self: &Arc<Self>, ob: &Arc<Outbox>, delay: Duration) {
        let more = {
            let o = self.out.lock().unwrap();
            if !o.subs.values().any(|s| Arc::ptr_eq(s, ob)) {
                return;
            }
            if cfg!(feature = "ghostty-vt") {
                ob.drop_output(self.id);
                let snap = if ob.is_mobile() {
                    o.replay.snapshot_tail(self.mobile_replay_cap)
                } else {
                    o.replay.snapshot()
                };
                ob.push_snapshot(
                    self.id,
                    &snap,
                    REPLAY_CHUNK,
                    o.replay.bracketed_paste(),
                    false,
                );
                return;
            }
            if o.subs.len() > 1 {
                ob.drop_output(self.id);
                let tail = o.replay.snapshot_tail(self.mobile_replay_cap);
                let mut more = Vec::new();
                for piece in tail.chunks(REPLAY_CHUNK) {
                    more.extend(ob.push_output(
                        self.id,
                        Arc::from(piece),
                        o.replay.bracketed_paste(),
                    ));
                }
                Some(more)
            } else {
                None
            }
        };
        match more {
            None => self.overflow_nudge(delay),
            Some(more) if !more.is_empty() => {
                crate::log!("WARN", "a Mobile's send queue overflowed again on recovery")
            }
            Some(_) => {}
        }
    }

    /// Commit an arbitrated size only once the grid change succeeds.
    fn apply_size(
        &self,
        io: &mut TermIo,
        out: &mut TermOutput,
        size: (u16, u16),
    ) -> Result<(), String> {
        self.resize_grid(io, out, size)?;
        io.arb.set_applied(size);
        Ok(())
    }

    /// Resize the PTY (`io` locked), and the screen model with it.
    fn resize_grid(
        &self,
        io: &TermIo,
        out: &mut TermOutput,
        (cols, rows): (u16, u16),
    ) -> Result<(), String> {
        if let Some(master) = &io.master {
            master
                .resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|e| format!("resize failed: {e}"))?;
            // Once the PTY changed, live clients and recognition must follow it
            // even if the observer cannot allocate the new grid. In that case
            // TerminalState refuses future snapshots rather than serving stale cells.
            if let Err(e) = out.replay.resize(cols, rows) {
                crate::log!("ERROR", "terminal {}: {e}; snapshots unavailable", self.id);
            }
        }
        if let Some(s) = self.screen.lock().unwrap().as_mut() {
            s.model.resize(cols, rows);
            self.screen_rev.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    /// `conn` (a Mobile when `mobile`) resized its view; see [`SizeArbiter::on_resize`].
    /// Returns whether the PTY size changed.
    pub fn resize(&self, conn: ConnId, cols: u16, rows: u16, mobile: bool) -> Result<bool, String> {
        let mut io = self.io.lock().unwrap();
        match io.arb.on_resize(conn, cols, rows, mobile) {
            Some(sz) => {
                let mut out = self.out.lock().unwrap();
                self.apply_size(&mut io, &mut out, sz)?;
                self.notify_size(&out, sz);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// `conn` (a Mobile when `mobile`) typed: it takes over the size. Input that
    /// `may_answer` the listed prompt makes it stale, atomically with queueing it, so an
    /// answer racing it either goes first or is refused. Returns whether the PTY size changed.
    pub fn write_input(
        &self,
        d: &Daemon,
        conn: ConnId,
        data: String,
        mobile: bool,
        may_answer: bool,
        handled_completion_id: Option<Uuid>,
    ) -> Result<bool, String> {
        self.write(
            d,
            Some((conn, mobile)),
            data,
            may_answer,
            handled_completion_id,
        )
    }

    /// `term.reply`: written like input (`may_answer` spends a prompt as typing would), but
    /// it never takes the size.
    pub fn write_reply(&self, d: &Daemon, data: String, may_answer: bool) -> Result<(), String> {
        self.write(d, None, data, may_answer, None).map(|_| ())
    }

    /// `claim`: the connection (a Mobile when set) whose input this is takes the size.
    fn write(
        &self,
        d: &Daemon,
        claim: Option<(ConnId, bool)>,
        data: String,
        may_answer: bool,
        handled_completion_id: Option<Uuid>,
    ) -> Result<bool, String> {
        self.reply_life()?;
        let bytes = data.as_bytes().to_vec();
        let changed = match claim {
            None => false,
            Some((conn, mobile)) => {
                let mut io = self.io.lock().unwrap();
                let mut out = self.out.lock().unwrap();
                match io.arb.on_input(conn, mobile) {
                    Some(sz) if self.apply_size(&mut io, &mut out, sz).is_ok() => {
                        self.notify_size(&out, sz);
                        true
                    }
                    _ => false,
                }
            }
        };
        let spent = {
            let mut p = self.prompt.lock().unwrap();
            let g = self.input.lock().unwrap();
            let tx = g.as_ref().ok_or("terminal has exited")?;
            match tx.try_send(Input::Bytes(data.into_bytes())) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => return Err("input backlog full".into()),
                Err(TrySendError::Disconnected(_)) => return Err("terminal has exited".into()),
            }
            let seq = self.queued.fetch_add(1, Ordering::SeqCst) + 1;
            may_answer && p.spend(seq, self.screen_rev.load(Ordering::SeqCst), Instant::now())
        };
        if spent {
            self.publish_prompt(d);
            d.prompts.recheck(self.id);
        }
        // Queue/prompt/input locks are released before status (which is always last).
        self.note_input(d, &bytes);
        if xshell_protocol::terminal_input::is_text_frame(&bytes) {
            if let Some(observed) = handled_completion_id {
                if self.handle_completion(observed).unwrap_or(false) {
                    super::agent::changed(d, self);
                }
            }
        }
        Ok(changed)
    }

    /// Force full-screen TUIs to repaint: shrink by a row, then restore the current size.
    /// The gap keeps the two SIGWINCHs from merging into one.
    pub fn nudge(self: &Arc<Self>, delay: Duration) {
        if self.is_exited() || self.nudge_pending.swap(true, Ordering::SeqCst) {
            return;
        }
        let t = self.clone();
        let r = std::thread::Builder::new()
            .name(format!("pty-nudge-{}", short(&self.id)))
            .spawn(move || {
                {
                    let io = t.io.lock().unwrap();
                    let (cols, rows) = io.arb.current();
                    if rows > 1 {
                        let _ = t.resize_grid(&io, &mut t.out.lock().unwrap(), (cols, rows - 1));
                    }
                }
                std::thread::sleep(delay);
                {
                    // The current size, so a real resize during the gap wins.
                    let io = t.io.lock().unwrap();
                    let _ = t.resize_grid(&io, &mut t.out.lock().unwrap(), io.arb.current());
                }
                t.nudge_pending.store(false, Ordering::SeqCst);
            });
        if r.is_err() {
            self.nudge_pending.store(false, Ordering::SeqCst);
        }
    }

    pub fn overflow_nudge(self: &Arc<Self>, delay: Duration) {
        {
            let mut last = self.last_overflow_nudge.lock().unwrap();
            if last.is_some_and(|t| t.elapsed() < OVERFLOW_NUDGE_EVERY) {
                return;
            }
            *last = Some(Instant::now());
        }
        self.nudge(delay);
    }

    /// Persist the size after it settles, at most once per `delay`.
    pub fn schedule_persist(self: &Arc<Self>, d: &Arc<Daemon>) {
        if self.persist_pending.swap(true, Ordering::SeqCst) {
            return;
        }
        let (t, d) = (self.clone(), d.clone());
        let r = std::thread::Builder::new()
            .name(format!("persist-{}", short(&self.id)))
            .spawn(move || {
                std::thread::sleep(d.cfg.resize_persist_delay);
                t.persist_pending.store(false, Ordering::SeqCst);
                let reg = d.reg.lock().unwrap();
                if reg.terminals.contains_key(&t.id) {
                    d.persist(&reg);
                }
            });
        if r.is_err() {
            self.persist_pending.store(false, Ordering::SeqCst);
        }
    }

    /// End the Terminal: [`Terminal::signal_groups`], marked as closing so that its exit
    /// removes it from the list.
    pub fn kill(self: &Arc<Self>, grace: Duration) {
        self.hang_up(grace, true);
    }

    /// End the process: SIGHUP the session leader's group and the foreground job's group
    /// (job control puts an agent under `bash -i` in its own group), then SIGKILL each group
    /// that still exists after `grace`. A Terminal that already exited is never signalled.
    pub fn signal_groups(self: &Arc<Self>, grace: Duration) {
        self.hang_up(grace, false);
    }

    /// The process groups ending the Terminal signals: the session leader's and the
    /// foreground job's.
    #[cfg(unix)]
    fn groups(&self) -> Vec<i32> {
        let mut groups: Vec<i32> = self.pid.map(|p| p as i32).into_iter().collect();
        let fg = self
            .io
            .lock()
            .unwrap()
            .master
            .as_ref()
            .and_then(|m| m.process_group_leader());
        if let Some(g) = fg {
            if !groups.contains(&g) {
                groups.push(g);
            }
        }
        groups
    }

    /// What ending the Terminal kills after the grace: its process groups (Windows: its job).
    #[cfg(unix)]
    fn kill_groups(&self) -> Vec<super::orphans::Group> {
        self.groups()
    }

    #[cfg(windows)]
    fn kill_groups(&self) -> Vec<super::orphans::Group> {
        self.job.iter().cloned().collect()
    }

    /// [`Terminal::kill`], then wait until the process has exited and every group it
    /// signalled is gone, or until `deadline`. Answers whether they are gone.
    pub fn end_and_wait(self: &Arc<Self>, grace: Duration, deadline: Instant) -> bool {
        let groups = self.kill_groups();
        self.kill(grace);
        if !self.wait_exited(deadline) {
            return false;
        }
        loop {
            if !groups.iter().any(super::orphans::group_alive) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    fn hang_up(self: &Arc<Self>, grace: Duration, closing: bool) {
        let groups = self.groups();
        {
            // No reply write is between its check and its syscall from here on.
            let _fence = fence_exclusive(&self.write_fence);
            let mut l = self.life.lock().unwrap();
            if l.exited.is_some() {
                return;
            }
            l.closing |= closing;
            for &g in &groups {
                unsafe { libc::killpg(g, libc::SIGHUP) };
            }
        }
        self.kill_after(groups, grace);
    }

    /// Windows: closing the ConPTY is the hangup (every process attached to it gets
    /// `CTRL_CLOSE_EVENT`); after `grace` the Terminal's job ends whatever is left of its
    /// tree, detached processes included.
    #[cfg(windows)]
    fn hang_up(self: &Arc<Self>, grace: Duration, closing: bool) {
        {
            // No reply write is between its check and its syscall from here on.
            let _fence = fence_exclusive(&self.write_fence);
            let mut l = self.life.lock().unwrap();
            if l.exited.is_some() {
                return;
            }
            l.closing |= closing;
        }
        // Closing may wait for the console's output to drain: never under a lock.
        let master = self.io.lock().unwrap().master.take();
        if let Some(m) = master {
            win::close_console(m, &self.id);
        }
        if let Some(job) = &self.job {
            self.kill_after(vec![job.clone()], grace);
        }
    }

    /// Kill what is left of `groups` after `grace`. Recorded until the timer ran, so an exit
    /// in between, or the Daemon's own exit, still kills them.
    fn kill_after(&self, groups: Vec<super::orphans::Group>, grace: Duration) {
        let esc = self.escalations.clone();
        let entry = esc.add(groups.clone(), Instant::now() + grace);
        let r = std::thread::Builder::new()
            .name(format!("pty-kill-{}", short(&self.id)))
            .spawn(move || {
                std::thread::sleep(grace);
                super::orphans::kill_remaining(&groups);
                esc.done(entry);
            });
        if let Err(e) = r {
            crate::log!("ERROR", "cannot start kill timer for {}: {e}", self.id);
        }
    }

    /// The spec and metadata a `term.update` would produce, without applying it.
    pub fn updated(
        &self,
        session_id: Option<String>,
        meta: Option<Map<String, Value>>,
    ) -> (LaunchSpec, Map<String, Value>) {
        let r = self.record.lock().unwrap();
        let (mut spec, mut m) = (r.spec.clone(), r.meta.clone());
        if let Some(s) = session_id {
            spec.session_id = Some(s);
        }
        for (k, v) in meta.into_iter().flatten() {
            if v.is_null() {
                m.remove(&k);
            } else {
                m.insert(k, v);
            }
        }
        (spec, m)
    }

    pub fn custom_title_changed(&self, meta: &Map<String, Value>) -> bool {
        let record = self.record.lock().unwrap();
        let key = xshell_protocol::terminal_meta::CUSTOM_TITLE_KEY;
        record.meta.get(key) != meta.get(key)
    }

    pub fn set_record(&self, spec: LaunchSpec, meta: Map<String, Value>) {
        let mut r = self.record.lock().unwrap();
        if (r.spec.agent.as_deref(), r.spec.session_id.as_deref())
            != (spec.agent.as_deref(), spec.session_id.as_deref())
        {
            r.session_gen += 1;
        }
        r.spec = spec;
        r.meta = meta;
    }

    /// Whether a report of Pi process `incarnation` with sequence number `seq` may be
    /// taken: refused while a Relaunch replaces this run, for an earlier Pi process of this
    /// run, and below the highest number its process reported. Changes nothing.
    pub fn admit_report(&self, incarnation: Option<&str>, seq: Option<u64>) -> Result<(), String> {
        let l = self.link.lock().unwrap();
        if let (Some(i), Some(n)) = (incarnation, seq) {
            if l.past.iter().any(|p| p == i) {
                return Err("stale report: an earlier Pi process".into());
            }
            if matches!(&l.watermark, Some((w, high)) if w == i && n < *high) {
                return Err("stale report: older than one accepted".into());
            }
        }
        Ok(())
    }

    /// The agent reported session `r.sid` (admitted by [`Terminal::admit_report`] under the
    /// same registry lock): it waits for the last-line worker to check it. A report of the
    /// session already waiting, for the same reason and directory, leaves that one as it
    /// is (its check goes on, its retry deadline holds); any other replaces it.
    pub fn request_link(&self, r: Report) {
        let mut l = self.link.lock().unwrap();
        if let (Some(i), Some(n)) = (r.incarnation.clone(), r.seq) {
            match l.watermark.take() {
                Some((w, high)) if w == i => l.watermark = Some((w, high.max(n))),
                old => {
                    if let Some((w, _)) = old {
                        l.past.push_back(w);
                        if l.past.len() > PAST_INCARNATIONS {
                            l.past.pop_front();
                        }
                    }
                    l.watermark = Some((i, n));
                }
            }
        }
        if l.pending
            .as_ref()
            .is_some_and(|p| p.sid == r.sid && p.reason == r.reason && p.cwd == r.cwd)
        {
            return;
        }
        l.gen += 1;
        l.pending = Some(PendingLink {
            gen: l.gen,
            sid: r.sid,
            at: Instant::now(),
            reason: r.reason,
            incarnation: r.incarnation,
            seq: r.seq,
            cwd: r.cwd,
        });
    }

    /// Refuse reports from now on (a Relaunch); [`Terminal::open_links`] undoes it.
    pub fn close_links(&self) {
        self.link.lock().unwrap().closed = true;
    }

    /// Take reports again; returns the newest one refused while they were closed.
    pub fn open_links(&self) -> Option<Report> {
        let mut l = self.link.lock().unwrap();
        l.closed = false;
        l.refused.take()
    }

    /// Whether this Terminal refuses reports (a Relaunch replaces its run).
    pub fn links_closed(&self) -> bool {
        self.link.lock().unwrap().closed
    }

    /// Keep `r`, refused because reports were closed, for when they open again.
    pub fn keep_refused(&self, r: Report) {
        self.link.lock().unwrap().refused = Some(r);
    }

    /// The report refused while reports were closed, if any.
    pub fn take_refused(&self) -> Option<Report> {
        self.link.lock().unwrap().refused.take()
    }

    /// Drop whatever report is still waiting; returns it.
    pub fn take_pending(&self) -> Option<PendingLink> {
        self.link.lock().unwrap().pending.take()
    }

    /// The session report waiting to be checked.
    pub fn pending_link(&self) -> Option<PendingLink> {
        self.link.lock().unwrap().pending.clone()
    }

    /// Drop report `gen`, if it is still the one waiting; `true` when it was.
    pub fn drop_link(&self, gen: u64) -> bool {
        let mut l = self.link.lock().unwrap();
        let current = l.pending.as_ref().is_some_and(|p| p.gen == gen);
        if current {
            l.pending = None;
        }
        current
    }

    /// Report `gen` was checked and its session is linked: it becomes the agent's session.
    /// Call under the registry lock that linked it; `false` (nothing changes) when a newer
    /// report replaced it.
    pub fn commit_link(&self, gen: u64) -> bool {
        let mut l = self.link.lock().unwrap();
        match l.pending.take_if(|p| p.gen == gen) {
            Some(p) => {
                l.agent_session = Some(p.sid);
                true
            }
            None => false,
        }
    }

    /// The session the agent reported and the Daemon linked, if any.
    pub fn agent_session(&self) -> Option<String> {
        self.link.lock().unwrap().agent_session.clone()
    }

    /// Store the last line the worker read; `true` when it changed.
    pub fn set_last_line(&self, line: Option<LastLine>) -> bool {
        let mut l = self.last_line.lock().unwrap();
        if *l == line {
            return false;
        }
        *l = line;
        true
    }

    /// Connections attached to the output.
    pub fn attached(&self) -> usize {
        self.out.lock().unwrap().subs.len()
    }

    /// Connections the size arbiter still remembers.
    pub fn size_tracked(&self) -> usize {
        self.io.lock().unwrap().arb.tracked()
    }

    /// This Terminal's share of the `terminals` list budget.
    pub fn entry_bytes(&self) -> usize {
        let r = self.record.lock().unwrap();
        entry_bytes(&r.spec, &r.meta) + super::rights::rights_bytes(&r.rights)
    }

    /// [`Terminal::entry_bytes`] with `rights` in place of its own.
    pub fn entry_bytes_with_rights(&self, rights: &TerminalRights) -> usize {
        let r = self.record.lock().unwrap();
        entry_bytes(&r.spec, &r.meta) + super::rights::rights_bytes(rights)
    }

    /// Whether `key` is this run's secret (compared in constant time).
    pub fn caller_key_is(&self, key: &str) -> bool {
        let (a, b) = (self.caller_key.as_bytes(), key.as_bytes());
        a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
    }

    /// The session leader's pid, while its process runs.
    #[cfg(target_os = "linux")]
    pub fn leader_pid(&self) -> Option<u32> {
        self.pid.filter(|_| !self.is_exited())
    }

    /// The id of the session its leader started (Unix: the leader's pid), also after the
    /// leader ended: the session lives on while any of its processes runs, and the kernel
    /// does not hand out its id meanwhile (review F5).
    #[cfg(target_os = "linux")]
    pub fn session_leader(&self) -> Option<u32> {
        self.pid
    }

    /// The Windows Job of this run's processes.
    #[cfg(windows)]
    pub fn job(&self) -> Option<&Arc<xshell_core::job::Job>> {
        self.job.as_ref()
    }

    /// Which agent session of this run its spec names, as a generation (review F9).
    pub fn session_gen(&self) -> u64 {
        self.record.lock().unwrap().session_gen
    }

    /// Its rights (ADR-0023).
    pub fn rights(&self) -> TerminalRights {
        self.record.lock().unwrap().rights.clone()
    }

    /// Replace its rights. Only `super::rights` (under the registry lock), a restore and a
    /// Relaunch's replacement call it.
    pub fn set_rights(&self, rights: TerminalRights) {
        self.record.lock().unwrap().rights = rights;
    }

    pub fn info(&self) -> TerminalInfo {
        let r = self.record.lock().unwrap();
        let exit_code = self.out.lock().unwrap().exit_code;
        let (agent_status, status_at_ms, completion_attention) = {
            let c = self.status.lock().unwrap();
            let (status, at) = c.listed();
            (status, at, c.completion_attention.clone())
        };
        TerminalInfo {
            rights: (!r.rights.is_empty()).then(|| r.rights.clone()),
            completion_attention,
            terminal: self.id,
            spec: r.spec.clone(),
            meta: r.meta.clone(),
            created_at_ms: r.created_at_ms,
            pid: self.pid,
            exit_code,
            agent_status,
            status_at_ms,
            last_line: self.last_line.lock().unwrap().clone(),
            permission_prompt: self.prompt.lock().unwrap().listed(),
        }
    }

    pub fn persisted(&self) -> PersistedTerminal {
        self.persisted_record(None)
    }

    /// Candidate metadata/spec with all live persistence bookkeeping (including pending
    /// Relaunch, replacement leaders and prompt floor) taken by the same serializer.
    pub fn persisted_with_record(
        &self,
        spec: &LaunchSpec,
        meta: &Map<String, Value>,
    ) -> PersistedTerminal {
        self.persisted_record(Some((spec, meta)))
    }

    fn persisted_record(
        &self,
        candidate: Option<(&LaunchSpec, &Map<String, Value>)>,
    ) -> PersistedTerminal {
        let r = self.record.lock().unwrap();
        let io = self.io.lock().unwrap();
        let (cols, rows) = io.arb.current();
        // An exited Terminal has no process left to end; its pid may already be reused.
        let pid = self.pid.filter(|_| !self.is_exited());
        let leader = pid.map(|pid| {
            #[cfg_attr(not(unix), allow(unused_mut))]
            let mut groups = vec![ProcIdentity {
                pid: pid as i32,
                start_time: self.start_time,
            }];
            #[cfg(unix)]
            if let Some(g) = io.master.as_ref().and_then(|m| m.process_group_leader()) {
                if g != pid as i32 {
                    groups.push(super::orphans::identity(g));
                }
            }
            Leader {
                pid,
                start_time: self.start_time,
                groups,
            }
        });
        let (base_spec, meta) = candidate.unwrap_or((&r.spec, &r.meta));
        let spec = r
            .pending
            .as_ref()
            .and_then(|change| relaunch_spec(base_spec, change).ok())
            .unwrap_or_else(|| base_spec.clone());
        PersistedTerminal {
            terminal: self.id,
            spec,
            meta: meta.clone(),
            cols,
            rows,
            created_at_ms: r.created_at_ms,
            leader: leader
                .or_else(|| r.replacement.clone())
                .or_else(|| self.kept_leader.clone()),
            prompt_id_floor: self.prompt.lock().unwrap().persist_floor(),
            closing: r.close_intent,
            rights: r.rights.clone(),
        }
    }
}

/// Exit code listed for a Terminal that was not relaunched because leftovers of its previous
/// run could not be ended or confirmed gone.
pub(crate) const UNRESOLVED_EXIT: i32 = -1;

/// A restored Terminal without a process: listed as exited (`UNRESOLVED_EXIT`), its record
/// and previous leader kept in the state file until `term.close` removes it.
pub(crate) fn unresolved(d: &Arc<Daemon>, p: PersistedTerminal) -> Arc<Terminal> {
    without_process(d, p)
}

/// A restored Terminal not started because another record of its session starts (A12):
/// listed as ended (`UNRESOLVED_EXIT`) with no leader, so it holds no session; a Relaunch
/// may start it again.
pub(crate) fn ended(d: &Arc<Daemon>, mut p: PersistedTerminal) -> Arc<Terminal> {
    p.leader = None;
    without_process(d, p)
}

fn without_process(d: &Arc<Daemon>, p: PersistedTerminal) -> Arc<Terminal> {
    let mut status = StatusCell::new(Tracker::new(&p.spec), 0);
    let ended = status.tracker.on_exit();
    status.stamp(ended, now_ms());
    let t = Terminal {
        id: p.terminal,
        record: Mutex::new(Record {
            spec: p.spec,
            meta: p.meta,
            created_at_ms: p.created_at_ms,
            pending: None,
            replacement: None,
            close_intent: false,
            rights: p.rights,
            session_gen: 0,
        }),
        io: Mutex::new(TermIo {
            master: None,
            arb: SizeArbiter::new(p.cols, p.rows),
        }),
        out: Mutex::new(TermOutput {
            replay: TerminalState::default(),
            subs: HashMap::new(),
            watchers: HashMap::new(),
            exit_code: Some(UNRESOLVED_EXIT),
        }),
        input: Mutex::new(None),
        pid: None,
        caller_key: new_caller_key(),
        start_time: None,
        life: Mutex::new(Life {
            exited: Some(UNRESOLVED_EXIT),
            reader_done: true,
            ..Life::default()
        }),
        life_cv: Condvar::new(),
        nudge_pending: AtomicBool::new(false),
        last_overflow_nudge: Mutex::new(None),
        persist_pending: AtomicBool::new(false),
        mobile_replay_cap: d.cfg.mobile_replay_cap,
        kept_leader: p.leader,
        run: d.next_run.fetch_add(1, Ordering::SeqCst),
        screen: Mutex::new(None),
        screen_rev: Arc::new(AtomicU64::new(0)),
        prompt: Mutex::new(PromptCell::new(p.prompt_id_floor.unwrap_or(0))),
        queued: AtomicU64::new(0),
        written: Arc::new(Mutex::new((0, 0))),
        status: Mutex::new(status),
        last_line: Mutex::new(None),
        link: Mutex::new(LinkCell::default()),
        escalations: d.escalations.clone(),
        reply_writes: false,
        reply_stuck: AtomicBool::new(false),
        reply_blocked: AtomicU64::new(0),
        input_mode: Mutex::new(None),
        reply_watch: d.reply_watch(p.terminal),
        reply_probe: Mutex::new(std::sync::Weak::new()),
        reply_key: AtomicU64::new(0),
        reply_rev: AtomicU64::new(0),
        reply_changed_at: AtomicU64::new(0),
        pause_epoch: AtomicU64::new(0),
        fed_at: AtomicU64::new(0),
        wrote_at: Arc::new(AtomicU64::new(0)),
        write_fence: RwLock::new(()),
        prompt_epoch: AtomicU64::new(0),
        unfed: AtomicU64::new(0),
        held: AtomicBool::new(false),
        #[cfg(windows)]
        job: None,
    };
    Arc::new(t)
}

/// This Windows's build number (`RtlGetVersion`, which no compatibility shim changes).
#[cfg(windows)]
pub(crate) fn windows_build() -> Option<u32> {
    win::build()
}

#[cfg(windows)]
mod win {
    use portable_pty::{CommandBuilder, MasterPty, PtyPair, SlavePty};
    use std::io::{Read, Write};
    use std::os::windows::io::{AsRawHandle, OwnedHandle};
    use std::sync::Arc;
    use xshell_core::job::Job;

    /// See [`super::windows_build`].
    pub(super) fn build() -> Option<u32> {
        use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
        use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;
        let mut v = OSVERSIONINFOW {
            dwOSVersionInfoSize: std::mem::size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        // SAFETY: `v` is a valid OSVERSIONINFOW with its size set.
        (unsafe { RtlGetVersion(&mut v) } == 0).then_some(v.dwBuildNumber)
    }

    /// A handle of the ConPTY's input pipe of its own (`None` if it cannot have one), for
    /// [`nowait_write`]. Must be taken before the master's writer.
    pub(super) fn input_pipe(m: &(dyn MasterPty + Send)) -> Option<OwnedHandle> {
        let m: &dyn MasterPty = m;
        let con = m.downcast_ref::<portable_pty::win::conpty::ConPtyMasterPty>()?;
        match con.try_clone_input() {
            Ok(h) => Some(h),
            Err(e) => {
                crate::log!("WARN", "no handle of the console's input for replies: {e}");
                None
            }
        }
    }

    /// One `WriteFile` to the input pipe `h` with `PIPE_NOWAIT` set for it, as Unix sets
    /// `O_NONBLOCK` for one write: what the pipe takes now, `WouldBlock` when it takes
    /// nothing. The pipe is shared with the Terminal's (blocking) writer: if its mode cannot
    /// be put back, the write fails, and with it the input thread.
    pub(super) fn nowait_write(h: &OwnedHandle, data: &[u8]) -> std::io::Result<usize> {
        use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;
        use windows_sys::Win32::Storage::FileSystem::WriteFile;
        use windows_sys::Win32::System::Pipes::{SetNamedPipeHandleState, PIPE_NOWAIT, PIPE_WAIT};
        let raw = h.as_raw_handle();
        let len = u32::try_from(data.len()).unwrap_or(u32::MAX);
        // Measured (Lesani/xshell#40, P5, builds 20348 and 26100): while the pipe holds
        // unread data, setting PIPE_NOWAIT fails with ERROR_PIPE_BUSY (the mode stays
        // PIPE_WAIT), and a write larger than the pipe takes nothing. The pipe takes nothing
        // now: WouldBlock.
        let busy = |e: std::io::Error| {
            if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) {
                std::io::ErrorKind::WouldBlock.into()
            } else {
                e
            }
        };
        // SAFETY: `raw` is a pipe handle this Terminal owns; `data` is valid for `len`.
        unsafe {
            if SetNamedPipeHandleState(raw, &PIPE_NOWAIT, std::ptr::null(), std::ptr::null()) == 0 {
                return Err(busy(std::io::Error::last_os_error()));
            }
            let mut n = 0u32;
            let ok = WriteFile(raw, data.as_ptr(), len, &mut n, std::ptr::null_mut());
            let err = std::io::Error::last_os_error();
            if SetNamedPipeHandleState(raw, &PIPE_WAIT, std::ptr::null(), std::ptr::null()) == 0 {
                let e = std::io::Error::other(format!(
                    "cannot put the console's input back in blocking mode: {}",
                    std::io::Error::last_os_error()
                ));
                // Bytes the pipe took are written whatever else failed: a reply never types
                // them again.
                if ok != 0 && n > 0 {
                    crate::log!("WARN", "{e}");
                    return Ok(n as usize);
                }
                return Err(e);
            }
            if ok == 0 {
                Err(busy(err))
            } else if n == 0 && !data.is_empty() {
                Err(std::io::ErrorKind::WouldBlock.into())
            } else {
                Ok(n as usize)
            }
        }
    }

    /// Test hook: what the input pipe `h` (its write end) holds unread, and how much it
    /// takes before it is full (`NtQueryInformationFile`, `FilePipeLocalInformation`).
    #[cfg(any(test, debug_assertions))]
    pub(super) fn pipe_backlog(h: &OwnedHandle) -> Option<String> {
        use windows_sys::Wdk::Storage::FileSystem::{
            FilePipeLocalInformation, NtQueryInformationFile, FILE_PIPE_LOCAL_INFORMATION,
        };
        use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
        let mut io: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
        let mut info = FILE_PIPE_LOCAL_INFORMATION::default();
        // SAFETY: `h` is a pipe handle this Terminal owns; `info` is valid for its size.
        let st = unsafe {
            NtQueryInformationFile(
                h.as_raw_handle(),
                &mut io,
                (&mut info as *mut FILE_PIPE_LOCAL_INFORMATION).cast(),
                std::mem::size_of::<FILE_PIPE_LOCAL_INFORMATION>() as u32,
                FilePipeLocalInformation,
            )
        };
        (st >= 0).then(|| {
            format!(
                "{} free={} quota={}",
                info.ReadDataAvailable, info.WriteQuotaAvailable, info.OutboundQuota
            )
        })
    }

    /// How long a Terminal's output may go on after its process exited and its console was
    /// closed.
    pub(super) const DRAIN_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

    /// What a ConPTY created to inherit the cursor (as portable-pty creates it) prints first.
    const CURSOR_QUERY: &[u8] = b"\x1b[6n";
    /// The answer: the cursor is at the top left.
    pub(super) const CURSOR_AT_ORIGIN: &[u8] = b"\x1b[1;1R";

    /// The ConPTY's startup cursor query. It renders nothing until the query is answered, and
    /// a Terminal may have no Desktop attached (a restore), so the Daemon answers it and keeps
    /// it out of the output: a Desktop replaying the output must not answer it again.
    #[derive(Default)]
    pub(super) struct StartupQuery {
        head: Vec<u8>,
        done: bool,
    }

    impl StartupQuery {
        /// The output to pass on, and whether the query was seen (answer it now).
        pub(super) fn feed(&mut self, bytes: &[u8]) -> (Vec<u8>, bool) {
            if self.done {
                return (bytes.to_vec(), false);
            }
            self.head.extend_from_slice(bytes);
            if self.head.starts_with(CURSOR_QUERY) {
                self.done = true;
                return (self.head.split_off(CURSOR_QUERY.len()), true);
            }
            if CURSOR_QUERY.starts_with(&self.head) {
                return (Vec::new(), false);
            }
            self.done = true;
            (std::mem::take(&mut self.head), false)
        }
    }

    use std::path::Path;
    use uuid::Uuid;
    use xshell_core::CommandPlan;

    /// The Terminal's command. With a `launcher` (this `xshelld`), the process is
    /// `xshelld job-exec <job> -- <program> <args…>`: it joins the job itself before it starts
    /// the program, so nothing the program starts escapes the job.
    ///
    /// `CommandBuilder::new` reloads the registry's environment over this process's: ours is
    /// put back, PATH included (followed by registry entries it lacks, such as a tool
    /// installed since the Desktop started), then the plan's variables.
    pub(super) fn command(
        plan: &CommandPlan,
        launcher: Option<&Path>,
        job: &str,
    ) -> CommandBuilder {
        let mut cmd = match launcher {
            Some(exe) => {
                let mut c = CommandBuilder::new(exe);
                c.args(["job-exec", job, "--"]);
                c.arg(&plan.program);
                c
            }
            None => CommandBuilder::new(&plan.program),
        };
        for a in &plan.args {
            cmd.arg(a);
        }
        // Shared with the first-message search, so it finds the agent this Terminal runs.
        xshell_core::direct_exec::terminal_env(&mut cmd, std::env::vars_os());
        xshell_core::launch::clear_inherited_hooks(&mut cmd);
        for (k, v) in &plan.env {
            cmd.env(k, v);
        }
        cmd.cwd(&plan.cwd);
        cmd
    }

    /// A ConPTY and the Terminal's job while the Terminal is being started. Dropped before
    /// [`SpawnGuard::into_master`] (a failed start), it ends the job's processes and hands
    /// the console to [`abandon_console`].
    pub(super) struct SpawnGuard {
        master: Option<Box<dyn MasterPty + Send>>,
        slave: Option<Box<dyn SlavePty + Send>>,
        pub(super) job: Option<Arc<Job>>,
        id: Uuid,
    }

    impl SpawnGuard {
        pub(super) fn new(pair: PtyPair, id: Uuid) -> SpawnGuard {
            SpawnGuard {
                master: Some(pair.master),
                slave: Some(pair.slave),
                job: None,
                id,
            }
        }

        pub(super) fn master(&self) -> &(dyn MasterPty + Send) {
            self.master.as_deref().expect("held until handed on")
        }

        pub(super) fn slave(&self) -> &(dyn SlavePty + Send) {
            self.slave.as_deref().expect("held until released")
        }

        /// Drop the slave (the started process holds the console now). It shares the
        /// console with the master, so this closes nothing yet.
        pub(super) fn release_slave(&mut self) {
            self.slave.take();
        }

        /// The start succeeded: the Terminal owns the console from now on.
        pub(super) fn into_master(mut self) -> Box<dyn MasterPty + Send> {
            self.master.take().expect("held until handed on")
        }
    }

    impl Drop for SpawnGuard {
        fn drop(&mut self) {
            let Some(master) = self.master.take() else {
                return;
            };
            if let Some(job) = &self.job {
                let _ = job.terminate(1);
            }
            abandon_console(master, self.slave.take(), self.id);
        }
    }

    /// Close a console nobody reads, off this thread: its output is drained (and its startup
    /// cursor query answered) so the close can complete.
    pub(super) fn abandon_console(
        master: Box<dyn MasterPty + Send>,
        slave: Option<Box<dyn SlavePty + Send>>,
        id: Uuid,
    ) {
        let r = std::thread::Builder::new()
            .name(format!("pty-abandon-{}", &id.simple().to_string()[..8]))
            .spawn(move || {
                let reader = master.try_clone_reader().ok();
                let mut writer = master.take_writer().ok();
                if let Some(mut reader) = reader {
                    let _ = std::thread::Builder::new()
                        .name("pty-drain".into())
                        .spawn(move || {
                            let mut q = StartupQuery::default();
                            let mut buf = [0u8; 4096];
                            while let Ok(n) = reader.read(&mut buf) {
                                if n == 0 {
                                    break;
                                }
                                if q.feed(&buf[..n]).1 {
                                    if let Some(w) = writer.as_mut() {
                                        let _ = w.write_all(CURSOR_AT_ORIGIN);
                                    }
                                }
                            }
                        });
                }
                drop(slave);
                drop(master);
            });
        if let Err(e) = r {
            crate::log!("ERROR", "cannot close the console of {id} off-thread: {e}");
        }
    }

    /// Close a ConPTY on a thread of its own: `ClosePseudoConsole` may wait until the
    /// console's output is drained.
    pub(super) fn close_console(m: Box<dyn MasterPty + Send>, id: &Uuid) {
        let r = std::thread::Builder::new()
            .name(format!("pty-close-{}", &id.simple().to_string()[..8]))
            .spawn(move || drop(m));
        if let Err(e) = r {
            crate::log!("ERROR", "cannot close the console of {id} off-thread: {e}");
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn startup_query_is_answered_and_dropped() {
            let mut q = StartupQuery::default();
            assert_eq!(q.feed(b"\x1b["), (vec![], false));
            assert_eq!(q.feed(b"6nhello"), (b"hello".to_vec(), true));
            assert_eq!(q.feed(b"\x1b[6n"), (b"\x1b[6n".to_vec(), false));
            let mut q = StartupQuery::default();
            assert_eq!(q.feed(b"\x1b[2J"), (b"\x1b[2J".to_vec(), false));
            assert_eq!(q.feed(b"\x1b[6n"), (b"\x1b[6n".to_vec(), false));
        }

        /// A measured fact for the CI log (Lesani/xshell#40): printed, and appended to
        /// `$XSHELL_PROBE_FACTS` when it is set.
        fn fact(line: &str) {
            eprintln!("FACT {line}");
            if let Some(p) = std::env::var_os("XSHELL_PROBE_FACTS") {
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)
                {
                    let _ = writeln!(f, "{line}");
                }
            }
        }

        /// An anonymous pipe of `size` bytes, as ConPTY's input pipe is made.
        fn pipe(size: u32) -> (OwnedHandle, OwnedHandle) {
            use std::os::windows::io::FromRawHandle;
            use windows_sys::Win32::System::Pipes::CreatePipe;
            let (mut r, mut w) = (std::ptr::null_mut(), std::ptr::null_mut());
            // SAFETY: out-pointers to two handles, owned from here on.
            unsafe {
                assert_ne!(CreatePipe(&mut r, &mut w, std::ptr::null(), size), 0);
                (
                    OwnedHandle::from_raw_handle(r),
                    OwnedHandle::from_raw_handle(w),
                )
            }
        }

        /// The probe itself, in the child [`pipe_nowait_write_semantics`] starts: one
        /// `PROBE key=value` line per measurement on stdout.
        fn pipe_probe() {
            let say = |k: &str, v: String| println!("PROBE {k}={v}");
            let show = |r: &std::io::Result<usize>| match r {
                Ok(n) => format!("ok:{n}"),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => "wouldblock".into(),
                Err(e) => format!("err:{e}"),
            };
            // Filling a 4 KiB pipe 1000 bytes at a time: how much each write takes.
            let (r, w) = pipe(4096);
            let mut seq = Vec::new();
            for _ in 0..64 {
                let res = nowait_write(&w, &[b'x'; 1000]);
                let stop = !matches!(res, Ok(n) if n > 0);
                seq.push(show(&res));
                if stop {
                    break;
                }
            }
            say("fill_4k_by_1000", seq.join(","));
            // One write larger than the pipe, into an empty one.
            let (r2, w2) = pipe(4096);
            say(
                "big_64k_into_empty_4k",
                show(&nowait_write(&w2, &[b'y'; 65536])),
            );
            // The handle is back in blocking mode: a blocking write of 64 KiB through a
            // duplicate waits for the reader and arrives whole.
            let reader = std::thread::spawn(move || {
                use std::io::Read;
                let mut f = std::fs::File::from(r2);
                let mut got = Vec::new();
                let mut buf = [0u8; 8192];
                while got.len() < 4096 + 65536 + 65536 {
                    match f.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => got.extend_from_slice(&buf[..n]),
                    }
                }
                got.len()
            });
            let mut blocking = std::fs::File::from(w2.try_clone().unwrap());
            say(
                "blocking_after_nowait",
                match blocking.write_all(&[b'z'; 65536]) {
                    Ok(()) => "ok".into(),
                    Err(e) => format!("err:{e}"),
                },
            );
            drop(blocking);
            drop(w2);
            say("read_back", reader.join().unwrap().to_string());
            drop((r, w));
            say("done", "1".into());
        }

        /// P5: `PIPE_NOWAIT` writes to an anonymous pipe never block, a full pipe takes
        /// nothing, and the pipe is blocking again afterwards. Run in a child process killed
        /// after a deadline, so a write that blocks fails the test instead of hanging CI.
        #[test]
        fn pipe_nowait_write_semantics() {
            if std::env::var_os("XSHELLD_PIPE_PROBE").is_some() {
                pipe_probe();
                return;
            }
            use std::process::{Command, Stdio};
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "server::terminal::win::tests::pipe_nowait_write_semantics",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("XSHELLD_PIPE_PROBE", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let mut out = child.stdout.take().unwrap();
            let reader = std::thread::spawn(move || {
                let mut s = String::new();
                let _ = out.read_to_string(&mut s);
                s
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            let status = loop {
                if let Some(st) = child.try_wait().unwrap() {
                    break Some(st);
                }
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            };
            let out = reader.join().unwrap();
            let probes: std::collections::HashMap<&str, &str> = out
                .lines()
                // libtest's `test … ... ` has no newline before the test's own output.
                .filter_map(|l| l[l.find("PROBE ")? + 6..].split_once('='))
                .collect();
            for (k, v) in &probes {
                fact(&format!(
                    "P5 build={} {k}={v}",
                    build().map_or("?".into(), |b| b.to_string())
                ));
            }
            assert!(status.is_some(), "the probe blocked: {out}");
            assert!(status.unwrap().success(), "{out}");
            assert_eq!(probes.get("done"), Some(&"1"), "{out}");
            // Measured on builds 20348 and 26100: a write to a pipe that holds unread data
            // takes nothing (ERROR_PIPE_BUSY, which `nowait_write` reports as WouldBlock),
            // and one larger than the pipe takes nothing even when it is empty. Never part
            // of a write, never a blocking one.
            assert_eq!(probes["fill_4k_by_1000"], "ok:1000,wouldblock", "{out}");
            assert_eq!(probes["big_64k_into_empty_4k"], "wouldblock", "{out}");
            assert_eq!(probes["blocking_after_nowait"], "ok", "{out}");
            let back: usize = probes["read_back"].parse().unwrap();
            assert_eq!(back, 65536, "only the blocking write arrived: {out}");
        }
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;

    fn cell(floor: u64) -> StatusCell {
        StatusCell::new(
            Tracker::new(&LaunchSpec {
                agent: Some("claude".into()),
                ..Default::default()
            }),
            floor,
        )
    }

    fn event(c: &mut StatusCell, s: AgentStatus, now: u64) -> bool {
        let changed = c.tracker.on_event(s).unwrap();
        c.stamp(changed, now)
    }

    /// W1 (fine-windows-replies B3, A6, B2): the Windows gate takes Claude Code only, by
    /// launch identity: a direct Claude Code Terminal is admitted whatever its screen shows
    /// (a menu, a dialog or no screen model yet: the reply waits); another agent is
    /// `no-vt-input`. Its readiness and a no-VT delivery are never for another agent (a
    /// Relaunch may have put one in the Terminal's place), nor for a Claude Code whose
    /// session ended (`ended`), and every write wants Claude Code's composer, never Codex's.
    #[test]
    fn windows_gate_takes_claude_only() {
        use super::super::reply_gate::{NoVt, ReplyGate, WindowsGate};
        let dir = tempfile::tempdir().unwrap();
        let d = super::super::role::tests::daemon(dir.path());
        let raw = |name: &str| {
            std::fs::read(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../core/tests/fixtures/prompts")
                    .join(format!("{name}.raw")),
            )
            .unwrap()
        };
        let term = |agent: &str, screen: Option<&str>| {
            let spec = LaunchSpec {
                agent: Some(agent.into()),
                ..Default::default()
            };
            let t = unresolved(
                &d,
                PersistedTerminal {
                    rights: Default::default(),
                    terminal: Uuid::new_v4(),
                    spec: spec.clone(),
                    meta: Map::new(),
                    cols: 100,
                    rows: 30,
                    created_at_ms: 0,
                    leader: None,
                    prompt_id_floor: None,
                    closing: false,
                },
            );
            t.life.lock().unwrap().exited = None;
            t.status.lock().unwrap().tracker = Tracker::new(&spec);
            if let Some(name) = screen {
                let mut model = ScreenModel::new(100, 30);
                model.feed(&raw(name));
                model.feed(b"\x1b[?2004h");
                *t.screen.lock().unwrap() = Some(Screen {
                    model,
                    agent: if agent == "codex" {
                        HookAgent::Codex
                    } else {
                        HookAgent::Claude
                    },
                });
            }
            t
        };
        let gate = WindowsGate {
            refusal_ttl: Duration::from_secs(5),
            no_vt: NoVt::Never,
        };
        assert!(gate.claude_only());
        let no_vt = Err(SUBMIT_NO_VT_INPUT.to_string());
        for name in [
            "claude-composer-idle",
            "claude-2.1.337-win-notepad-draft",
            "claude-busy-unrecognised",
            "claude-edit-100x30",
            "claude-bash-100x30",
        ] {
            let t = term("claude", Some(name));
            assert!(t.is_claude(), "{name}");
            assert_eq!(gate.admit(&t), Ok(()), "{name}");
            assert_eq!(gate.check(&t), Readiness::Now, "{name}");
        }
        for name in [
            "claude-model-picker",
            "claude-2.1.337-model-picker",
            "claude-2.1.337-slash-menu",
        ] {
            assert_eq!(gate.admit(&term("claude", Some(name))), Ok(()), "{name}");
        }
        assert_eq!(gate.admit(&term("claude", None)), Ok(()), "no screen model");
        // Claude Code's session ended: whatever its screen shows, nobody reads it.
        let ended = term("claude", Some("claude-composer-idle"));
        ended
            .status
            .lock()
            .unwrap()
            .tracker
            .on_event(AgentStatus::Ended)
            .unwrap();
        assert!(ended.agent_ended());
        assert_eq!(gate.check(&ended), Readiness::Never(ReturnReason::Ended));
        let t = term("codex", Some("codex-composer-idle"));
        assert!(!t.is_claude());
        assert_eq!(gate.admit(&t), no_vt);
        let never = Readiness::Never(ReturnReason::NoVtInput);
        assert_eq!(gate.check(&t), never);
        assert_eq!(gate.no_vt_input(&t), never);
        // The per-write check: Claude Code's composer, not a Codex-shaped one.
        let claude = term("claude", Some("claude-composer-idle"));
        assert!(Terminal::claude_composer(&claude.screen.lock().unwrap()));
        assert!(!Terminal::claude_composer(&t.screen.lock().unwrap()));
        let shown_codex = term("claude", Some("codex-composer-idle"));
        assert!(!Terminal::claude_composer(
            &shown_codex.screen.lock().unwrap()
        ));
        assert_eq!(gate.admit(&shown_codex), Ok(()), "admitted by its launch");
        // B1: a paste left open blocks replies until the composer is seen empty, all output
        // fed, unchanged for UNBLOCK_QUIET after the stop (Sol's second review).
        let later = |r: Readiness| matches!(r, Readiness::Later(Some(_)));
        let quiet = || std::thread::sleep(UNBLOCK_QUIET + Duration::from_millis(50));
        let t = term("claude", Some("claude-composer-idle"));
        let _ = t.look(&d);
        assert_eq!(t.readiness(&d), Readiness::Now);
        t.block_replies();
        assert!(later(t.readiness(&d)), "right after the stop");
        let fed = || t.fed_at.store(stamp_of(Instant::now()), Ordering::SeqCst);
        // Nothing drawn since the stop (the output stalled): the screen is the old one.
        quiet();
        assert!(later(t.readiness(&d)), "nothing fed since the stop");
        // An identical empty redraw moves no revision: drawn and settled ends the block.
        let rev = t.reply_rev.load(Ordering::SeqCst);
        fed();
        quiet();
        assert_eq!(
            t.readiness(&d),
            Readiness::Now,
            "the same screen, redrawn, settled"
        );
        assert_eq!(t.reply_rev.load(Ordering::SeqCst), rev);
        assert_eq!(t.reply_blocked.load(Ordering::SeqCst), 0);
        let feed = |bytes: &[u8]| {
            let mut g = t.screen.lock().unwrap();
            g.as_mut().unwrap().model.feed(bytes);
            fed();
        };
        let show = |name: &str| {
            feed(b"\x1b[H\x1b[2J");
            feed(&raw(name));
        };
        // A draft keeps it blocked, however long.
        t.block_replies();
        show("claude-composer-draft");
        quiet();
        assert_eq!(t.readiness(&d), Readiness::Later(None), "a draft");
        show("claude-composer-idle");
        assert!(later(t.readiness(&d)), "empty again, not settled yet");
        quiet();
        assert_eq!(t.readiness(&d), Readiness::Now, "empty again, settled");
        // A paste-mode toggle moves the revision while output is still unfed: not enough.
        t.block_replies();
        quiet();
        feed(b"\x1b[?2004l\x1b[?2004h");
        t.unfed.store(1, Ordering::SeqCst);
        assert!(later(t.readiness(&d)), "a toggle, output unfed");
        quiet();
        assert!(later(t.readiness(&d)), "settled, output still unfed");
        t.unfed.store(0, Ordering::SeqCst);
        assert_eq!(t.readiness(&d), Readiness::Now, "all fed, settled");
    }

    /// B1 (Sol's second review): completing a stopped paste on Windows is refused, writing
    /// nothing, while output is unfed, the bracketed paste mode is off, a prompt came since
    /// the reply started, or the agent needs you; with none of these it is written.
    #[test]
    fn windows_close_needs_nothing_in_the_way() {
        use super::super::reply_gate::{NoVt, WindowsGate};
        let dir = tempfile::tempdir().unwrap();
        let d = super::super::role::tests::daemon_gated(
            dir.path(),
            Box::new(WindowsGate {
                refusal_ttl: Duration::from_secs(5),
                no_vt: NoVt::Never,
            }),
        );
        let raw = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../core/tests/fixtures/prompts/claude-composer-idle.raw"),
        )
        .unwrap();
        let spec = LaunchSpec {
            agent: Some("claude".into()),
            ..Default::default()
        };
        let t = unresolved(
            &d,
            PersistedTerminal {
                rights: Default::default(),
                terminal: Uuid::new_v4(),
                spec: spec.clone(),
                meta: Map::new(),
                cols: 100,
                rows: 30,
                created_at_ms: 0,
                leader: None,
                prompt_id_floor: None,
                closing: false,
            },
        );
        t.life.lock().unwrap().exited = None;
        t.status.lock().unwrap().tracker = Tracker::new(&spec);
        let mut model = ScreenModel::new(100, 30);
        model.feed(&raw);
        model.feed(b"\x1b[?2004h");
        *t.screen.lock().unwrap() = Some(Screen {
            model,
            agent: HookAgent::Claude,
        });
        let at = Attempt::new(
            Basis {
                run: t.run,
                rev: 0,
                written: 0,
                epoch: t.prompt_epoch.load(Ordering::SeqCst),
            },
            Expect::of(Some("x"), 0, Some(xshell_core::chat::ChatAgent::Claude)),
        );
        let close = || {
            let mut wrote = 0;
            let r = t.write_if_ready(
                &d,
                SubmitStep::Close,
                &mut || {
                    wrote += 1;
                    Ok(1)
                },
                &AtomicUsize::new(0),
                None,
                &at,
                None,
            );
            (r.map(|w| w.unwrap()), wrote)
        };
        assert_eq!(close(), (Ok(1), 1), "nothing in the way");
        let refused = (Err(CLOSE_UNVERIFIED.to_string()), 0);
        t.unfed.store(1, Ordering::SeqCst);
        assert_eq!(close(), refused, "output unfed");
        t.unfed.store(0, Ordering::SeqCst);
        let paste = |on: bool| {
            let mut g = t.screen.lock().unwrap();
            let m = &mut g.as_mut().unwrap().model;
            m.feed(if on { b"\x1b[?2004h" } else { b"\x1b[?2004l" });
        };
        paste(false);
        assert_eq!(close(), refused, "bracketed paste off");
        paste(true);
        assert_eq!(close(), (Ok(1), 1), "on again");
        t.prompt_epoch.fetch_add(1, Ordering::SeqCst);
        assert_eq!(close(), refused, "a prompt since the reply started");
        t.prompt_epoch.fetch_sub(1, Ordering::SeqCst);
        t.status
            .lock()
            .unwrap()
            .tracker
            .on_event(AgentStatus::NeedsYou)
            .unwrap();
        assert_eq!(close(), refused, "needs you");
    }

    /// Review F7: a message's Enter is recorded only when a byte of it was written, with the
    /// status stamp read under the status lock it is stamped under.
    #[test]
    fn an_enter_is_recorded_only_when_written() {
        let dir = tempfile::tempdir().unwrap();
        let mut d = super::super::role::tests::daemon(dir.path());
        // The settle after a paste is not what this is about.
        Arc::get_mut(&mut d)
            .expect("not shared yet")
            .cfg
            .submit_settle = false;
        let raw = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../core/tests/fixtures/prompts/claude-composer-idle.raw"),
        )
        .unwrap();
        let spec = LaunchSpec {
            agent: Some("claude".into()),
            ..Default::default()
        };
        let t = unresolved(
            &d,
            PersistedTerminal {
                rights: Default::default(),
                terminal: Uuid::new_v4(),
                spec: spec.clone(),
                meta: Map::new(),
                cols: 100,
                rows: 30,
                created_at_ms: 0,
                leader: None,
                prompt_id_floor: None,
                closing: false,
            },
        );
        t.life.lock().unwrap().exited = None;
        t.status.lock().unwrap().tracker = Tracker::new(&spec);
        let mut model = ScreenModel::new(100, 30);
        model.feed(&raw);
        model.feed(b"\x1b[?2004h");
        *t.screen.lock().unwrap() = Some(Screen {
            model,
            agent: HookAgent::Claude,
        });
        d.reg.lock().unwrap().terminals.insert(t.id, t.clone());
        let reply = Uuid::new_v4();
        d.agent_ops.record_send(
            reply,
            super::super::rights_ops::SendRecord {
                target: t.id,
                run: t.run,
                typed: None,
                at: Instant::now(),
                mark: None,
                from: None,
            },
        );
        let check = WriteCheck {
            target: t.id,
            target_run: t.run,
            sender: crate::server::rights_fence::Sender::User,
            answer: false,
            reply: Some(reply),
        };
        let at = Attempt::new(
            Basis {
                run: t.run,
                rev: 0,
                written: 0,
                epoch: t.prompt_epoch.load(Ordering::SeqCst),
            },
            Expect::of(Some("x"), 0, Some(xshell_core::chat::ChatAgent::Claude)),
        );
        let enter = |n: usize| {
            let resolved = check.resolve(&d.agent_ops.fence, &d.reg.lock().unwrap());
            t.write_if_ready(
                &d,
                SubmitStep::Enter,
                &mut || Ok(n),
                &AtomicUsize::new(0),
                None,
                &at,
                Some((&check, &resolved)),
            )
        };
        enter(0).unwrap().unwrap();
        assert_eq!(
            d.agent_ops.send_record(reply).unwrap().typed,
            None,
            "nothing written"
        );
        enter(1).unwrap().unwrap();
        let (run, stamp) = d
            .agent_ops
            .send_record(reply)
            .unwrap()
            .typed
            .expect("recorded");
        assert_eq!(run, t.run);
        assert_eq!(stamp, t.status.lock().unwrap().last_stamp());
    }

    /// The reply queue's readiness from the Terminal's life, then its screen, prompt and
    /// status: exited is never (`ended`), relaunching later; a needs-you status, a prompt
    /// current or a prompt on the screen never (`needs-you`); no composer or no bracketed
    /// paste later; the composer with bracketed paste on is now.
    #[test]
    fn readiness_table() {
        let dir = tempfile::tempdir().unwrap();
        let d = super::super::role::tests::daemon(dir.path());
        let raw = |name: &str| {
            std::fs::read(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../core/tests/fixtures/prompts")
                    .join(format!("{name}.raw")),
            )
            .unwrap()
        };
        let spec = LaunchSpec {
            agent: Some("claude".into()),
            ..Default::default()
        };
        let term = |screen: Option<&str>, paste: bool| {
            let t = unresolved(
                &d,
                PersistedTerminal {
                    rights: Default::default(),
                    terminal: Uuid::new_v4(),
                    spec: spec.clone(),
                    meta: Map::new(),
                    cols: 100,
                    rows: 30,
                    created_at_ms: 0,
                    leader: None,
                    prompt_id_floor: None,
                    closing: false,
                },
            );
            t.life.lock().unwrap().exited = None;
            t.status.lock().unwrap().tracker = Tracker::new(&spec);
            if let Some(name) = screen {
                let mut model = ScreenModel::new(100, 30);
                model.feed(&raw(name));
                if paste {
                    model.feed(b"\x1b[?2004h");
                }
                *t.screen.lock().unwrap() = Some(Screen {
                    model,
                    agent: HookAgent::Claude,
                });
            }
            t
        };
        let now = Readiness::Now;
        let later = Readiness::Later(None);
        let never = Readiness::Never;

        let t = term(Some("claude-composer-idle"), true);
        assert_eq!(t.readiness(&d), now, "the composer, bracketed paste on");
        t.life.lock().unwrap().relaunching = true;
        assert_eq!(t.readiness(&d), later, "relaunching");
        t.life.lock().unwrap().relaunching = false;
        t.life.lock().unwrap().exited = Some(0);
        assert_eq!(t.readiness(&d), never(ReturnReason::Ended), "exited");
        let t = term(Some("claude-composer-idle"), true);
        t.life.lock().unwrap().closing = true;
        assert_eq!(t.readiness(&d), never(ReturnReason::Ended), "closing");

        assert_eq!(
            term(Some("claude-composer-idle"), false).readiness(&d),
            later,
            "bracketed paste off"
        );
        assert_eq!(
            term(Some("claude-composer-working"), true).readiness(&d),
            now,
            "the composer while the agent works"
        );
        assert_eq!(
            term(Some("claude-model-picker"), true).readiness(&d),
            later,
            "no composer"
        );
        assert_eq!(term(None, true).readiness(&d), later, "no screen model");
        assert_eq!(
            term(Some("claude-edit-100x30"), true).readiness(&d),
            never(ReturnReason::NeedsYou),
            "a prompt on the screen"
        );

        let t = term(Some("claude-composer-idle"), true);
        {
            let mut c = t.status.lock().unwrap();
            let ch = c.tracker.on_event(AgentStatus::NeedsYou).unwrap();
            c.stamp(ch, 1);
        }
        assert_eq!(
            t.readiness(&d),
            never(ReturnReason::NeedsYou),
            "a needs-you status"
        );

        // A prompt read off the screen stays current after the screen left it, until the
        // prompt worker sees it gone.
        let t = term(Some("claude-edit-100x30"), true);
        {
            let mut c = t.status.lock().unwrap();
            let ch = c.tracker.on_event(AgentStatus::NeedsYou).unwrap();
            c.stamp(ch, 1);
        }
        t.prompt.lock().unwrap().needs_you(1, Instant::now());
        t.read_prompt(&d, false);
        assert!(t.prompt_is_current());
        {
            let mut c = t.status.lock().unwrap();
            let ch = c.tracker.on_event(AgentStatus::Finished).unwrap();
            c.stamp(ch, 2);
            let mut g = t.screen.lock().unwrap();
            let s = g.as_mut().unwrap();
            s.model.feed(b"\x1b[2J\x1b[H");
            s.model.feed(&raw("claude-composer-idle"));
        }
        assert_eq!(
            t.readiness(&d),
            never(ReturnReason::NeedsYou),
            "a prompt current"
        );
    }

    #[test]
    fn completion_attention_central_transitions_ignore_clock_order() {
        let mut c = cell(0);
        assert!(c.completion_attention.is_none());
        event(&mut c, AgentStatus::Working, 1000);
        event(&mut c, AgentStatus::Finished, 1000);
        let f = c.completion_attention.clone().unwrap();
        assert!(!f.input_handled);
        assert!(!event(&mut c, AgentStatus::Finished, 2000));
        assert_eq!(c.completion_attention, Some(f.clone()));
        assert!(c.handle_completion(f.completion_id));
        assert!(!c.handle_completion(f.completion_id));
        event(&mut c, AgentStatus::Working, 10);
        assert!(c.completion_attention.as_ref().unwrap().input_handled);
        event(&mut c, AgentStatus::NeedsYou, 9);
        assert!(c.completion_attention.as_ref().unwrap().input_handled);
        let changed = c.tracker.on_input(b"\x03");
        assert!(c.stamp(changed, 8));
        let g = c.completion_attention.clone().unwrap();
        assert_ne!(f.completion_id, g.completion_id);
        assert!(!c.handle_completion(f.completion_id));
        assert_eq!(c.completion_attention, Some(g));
        // A fresh process starts empty even with an inherited legacy stamp floor.
        let mut successor = cell(c.last_stamp());
        assert!(successor.completion_attention.is_none());
        event(&mut successor, AgentStatus::Finished, 1);
        assert!(!successor.handle_completion(f.completion_id));
        assert!(
            !successor
                .completion_attention
                .as_ref()
                .unwrap()
                .input_handled
        );
    }

    #[test]
    fn completion_attention_rejected_raw_queue_neither_notes_lifecycle_nor_handles() {
        let dir = tempfile::tempdir().unwrap();
        let d = crate::server::role::tests::daemon(dir.path());
        let t = unresolved(
            &d,
            PersistedTerminal {
                rights: Default::default(),
                terminal: Uuid::new_v4(),
                spec: LaunchSpec {
                    agent: Some("claude".into()),
                    ..Default::default()
                },
                meta: Map::new(),
                cols: 80,
                rows: 24,
                created_at_ms: 0,
                leader: None,
                prompt_id_floor: None,
                closing: false,
            },
        );
        t.reset_status_for_test();
        t.life.lock().unwrap().exited = None;
        {
            let mut c = t.status.lock().unwrap();
            event(&mut c, AgentStatus::Finished, 1);
        }
        let f = t.info().completion_attention.unwrap();
        let (tx, rx) = sync_channel(1);
        tx.try_send(Input::Bytes(vec![])).unwrap();
        *t.input.lock().unwrap() = Some(tx);
        let input =
            |data: &str| t.write_input(&d, 1, data.into(), false, false, Some(f.completion_id));
        assert_eq!(input("ö"), Err("input backlog full".into()));
        assert!(!t.info().completion_attention.unwrap().input_handled);
        // Regression for note_input after a failed queue: an interrupt cannot manufacture
        // Finished when its bytes were not admitted.
        t.on_agent_event(&d, t.run, AgentStatus::Working).unwrap();
        assert_eq!(input("\x03"), Err("input backlog full".into()));
        assert_eq!(t.agent_status(), Some(AgentStatus::Working));
        drop(rx);
        assert_eq!(input("ö"), Err("terminal has exited".into()));
        assert!(!t.info().completion_attention.unwrap().input_handled);
    }

    #[test]
    fn custom_title_candidate_preserves_pending_relaunch_prompt_and_leaders() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let d = crate::server::role::tests::daemon(dir.path());
        let kept = Leader {
            pid: 123,
            start_time: Some(456),
            groups: vec![ProcIdentity {
                pid: 123,
                start_time: Some(456),
            }],
        };
        let p = PersistedTerminal {
            rights: Default::default(),
            terminal: Uuid::new_v4(),
            spec: LaunchSpec {
                agent: Some("claude".into()),
                shell_mode: Some("claude".into()),
                session_id: Some("old".into()),
                ..Default::default()
            },
            meta: json!({"title":"automatic", "other":42})
                .as_object()
                .unwrap()
                .clone(),
            cols: 103,
            rows: 37,
            created_at_ms: 789,
            leader: Some(kept.clone()),
            prompt_id_floor: Some(999),
            closing: false,
        };
        let t = unresolved(&d, p.clone());
        t.restore_prompt_floor(999);
        t.record.lock().unwrap().pending = Some(RelaunchChange::skip(true));
        let mut spec = p.spec.clone();
        spec.session_id = Some("new".into());
        let meta = json!({"title":"latest", "customTitle":"name", "other":42})
            .as_object()
            .unwrap()
            .clone();
        let mut expected = p.clone();
        expected.spec = spec.clone();
        expected.spec.skip_permissions = Some(true);
        expected.meta = meta.clone();
        assert_eq!(t.persisted_with_record(&spec, &meta), expected);
        let replacement = Leader {
            pid: 321,
            start_time: Some(654),
            groups: vec![],
        };
        t.set_replacement(Some(replacement.clone()));
        expected.leader = Some(replacement);
        assert_eq!(t.persisted_with_record(&spec, &meta), expected);
        assert_eq!(
            t.info().meta,
            p.meta,
            "candidate must not mutate the live record"
        );
        assert_eq!(t.spec(), p.spec);
    }

    #[test]
    fn life_hold_states() {
        let running = Life::default();
        assert_eq!(running.hold(false), SessionHold::Live);
        // In the middle of a Relaunch the old process's exit is held: still the session.
        let relaunching = Life {
            relaunching: true,
            exited: Some(0),
            held_exit: Some(0),
            ..Life::default()
        };
        assert_eq!(relaunching.hold(false), SessionHold::Live);
        let closing = Life {
            closing: true,
            ..Life::default()
        };
        assert_eq!(closing.hold(false), SessionHold::Closing);
        let closed = Life {
            closing: true,
            exited: Some(0),
            ..Life::default()
        };
        assert_eq!(closed.hold(false), SessionHold::Closing);
        let exited = Life {
            exited: Some(0),
            ..Life::default()
        };
        assert_eq!(exited.hold(false), SessionHold::Ended);
        assert_eq!(exited.hold(true), SessionHold::Unresolved);
    }

    #[test]
    fn optional_fields_fit_their_reserve() {
        use xshell_protocol::msg::{
            PermissionPrompt, PromptOption, Speaker, LAST_LINE_MAX_CHARS, PROMPT_OPTIONS_MAX,
            PROMPT_OPTION_MAX_CHARS, PROMPT_TEXT_MAX_CHARS,
        };
        let bare = TerminalInfo {
            rights: None,
            completion_attention: None,
            terminal: Uuid::new_v4(),
            spec: LaunchSpec::default(),
            meta: Map::new(),
            created_at_ms: u64::MAX,
            pid: Some(u32::MAX),
            exit_code: Some(i32::MIN),
            agent_status: None,
            status_at_ms: None,
            last_line: None,
            permission_prompt: None,
        };
        let size = |i: &TerminalInfo| serde_json::to_vec(i).unwrap().len();
        // The widest character in JSON: four UTF-8 bytes, or two for an escaped `"`.
        for widest in ["\u{1D11E}", "\"", "\\"] {
            let text =
                xshell_core::last_line::normalize(&widest.repeat(LAST_LINE_MAX_CHARS * 2)).unwrap();
            let full = TerminalInfo {
                agent_status: Some(AgentStatus::NeedsYou),
                status_at_ms: Some(u64::MAX),
                completion_attention: Some(CompletionAttention {
                    completion_id: Uuid::new_v4(),
                    input_handled: false,
                }),
                last_line: Some(LastLine {
                    from: Speaker::Agent,
                    text,
                    sender: None,
                }),
                permission_prompt: Some(PermissionPrompt {
                    id: u64::MAX,
                    text: widest.repeat(PROMPT_TEXT_MAX_CHARS),
                    options: vec![
                        PromptOption {
                            label: widest.repeat(PROMPT_OPTION_MAX_CHARS),
                        };
                        PROMPT_OPTIONS_MAX
                    ],
                }),
                ..bare.clone()
            };
            let extra = size(&full) - size(&bare);
            assert!(extra <= OPTIONAL_FIELDS_BYTES, "{widest:?}: {extra}");
        }
        // The fixed fields of the bare entry fit the per-entry overhead.
        let fixed = size(&bare)
            - serde_json::to_vec(&bare.spec).unwrap().len()
            - serde_json::to_vec(&bare.meta).unwrap().len();
        assert!(fixed <= ENTRY_OVERHEAD, "{fixed}");
    }

    #[test]
    fn status_stamps_strictly_increase() {
        let mut c = cell(0);
        assert_eq!(c.listed(), (None, None));
        assert!(event(&mut c, AgentStatus::Working, 1000));
        assert_eq!(c.listed(), (Some(AgentStatus::Working), Some(1000)));
        // The same status again: no change, no new stamp.
        assert!(!event(&mut c, AgentStatus::Working, 2000));
        assert_eq!(c.listed().1, Some(1000));
        // The clock did not move: just after the previous stamp.
        assert!(event(&mut c, AgentStatus::Finished, 1000));
        assert_eq!(c.listed(), (Some(AgentStatus::Finished), Some(1001)));
        // The clock went back.
        assert!(event(&mut c, AgentStatus::Working, 10));
        assert_eq!(c.listed().1, Some(1002));
        // And forward again.
        assert!(event(&mut c, AgentStatus::NeedsYou, 5000));
        assert_eq!(c.listed().1, Some(5000));
        assert_eq!(c.last_stamp(), 5000);
    }

    #[test]
    fn hand_over_moves_an_early_replacement_stamp_after_the_previous_run() {
        let dir = tempfile::tempdir().unwrap();
        let d = super::super::role::tests::daemon(dir.path());
        let persisted = || PersistedTerminal {
            rights: Default::default(),
            terminal: Uuid::new_v4(),
            spec: LaunchSpec {
                agent: Some("codex".into()),
                ..Default::default()
            },
            meta: Map::new(),
            cols: 80,
            rows: 24,
            created_at_ms: 0,
            leader: None,
            prompt_id_floor: None,
            closing: false,
        };
        let prev = unresolved(&d, persisted());
        let next = unresolved(&d, persisted());
        // The previous run stamped at 5000; the replacement's reader stamped an OSC 9 at
        // 100 (a clock set back), before the hand-over.
        prev.status.lock().unwrap().at_ms = Some(5000);
        {
            let mut c = next.status.lock().unwrap();
            c.at_ms = None;
            c.tracker = Tracker::new(&next.spec());
            let changed = c.tracker.on_output(b"\x1b]9;Approval requested\x07");
            assert!(c.stamp(changed, 100));
            assert_eq!(c.listed().1, Some(100));
        }
        prev.hand_over(&next);
        assert_eq!(
            next.info().status_at_ms,
            Some(5001),
            "listed after the previous run's stamp"
        );
        // Later stamps continue from there, the clock still behind.
        let mut c = next.status.lock().unwrap();
        let changed = c.tracker.on_event(AgentStatus::Working).unwrap();
        assert!(c.stamp(changed, 200));
        assert_eq!(c.listed().1, Some(5002));
        drop(c);
        // A replacement stamped after the floor keeps its stamp.
        let mut c = cell(0);
        assert!(event(&mut c, AgentStatus::Working, 9000));
        c.raise_floor(5000);
        assert_eq!(c.listed().1, Some(9000));
    }

    /// A Relaunch's replacement starts at the size read before it started; a size taken on
    /// the old Terminal after that (late input) is applied to it at the hand-over, and the
    /// attached Mobiles are told. The replacement is a real process: its PTY's size is read
    /// back.
    #[cfg(unix)]
    #[test]
    fn hand_over_applies_a_size_taken_while_the_replacement_started() {
        use super::super::outbox::{Out, PaceCfg};
        let dir = tempfile::tempdir().unwrap();
        let d = super::super::role::tests::daemon(dir.path());
        let id = Uuid::new_v4();
        let persisted = || PersistedTerminal {
            rights: Default::default(),
            terminal: id,
            spec: LaunchSpec {
                agent: Some("claude".into()),
                ..Default::default()
            },
            meta: Map::new(),
            cols: 80,
            rows: 24,
            created_at_ms: 0,
            leader: None,
            prompt_id_floor: None,
            closing: false,
        };
        let prev = unresolved(&d, persisted());
        let prog = dir.path().join("quiet");
        std::fs::write(&prog, "#!/bin/sh\nexec sleep 100\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).unwrap();
        let spec = LaunchSpec {
            cwd: dir.path().to_string_lossy().into_owned(),
            shell_mode: Some("raw".into()),
            shell_command: Some(prog.to_string_lossy().into_owned()),
            ..Default::default()
        };
        // Started at the size read before the late input.
        let next = spawn(&d, id, spec, Map::new(), 80, 24, 0).unwrap();
        let pty_size = |t: &Terminal| {
            let io = t.io.lock().unwrap();
            let s = io.master.as_ref().unwrap().get_size().unwrap();
            (s.cols, s.rows)
        };
        assert_eq!(pty_size(&next), (80, 24));
        let desk = Outbox::with_pace(1 << 20, 1 << 21, None, None, false);
        let pace = PaceCfg {
            idle: Duration::from_secs(1),
            burst: Duration::from_millis(100),
            window: Duration::from_secs(3),
        };
        let mob = Outbox::with_pace(1 << 20, 1 << 21, None, Some(pace), true);
        {
            let mut o = prev.out.lock().unwrap();
            o.subs.insert(1, desk.clone());
            o.subs.insert(2, mob.clone());
        }
        // The Mobile typed after the replacement started at 80×24.
        {
            let mut io = prev.io.lock().unwrap();
            io.arb.on_resize(2, 40, 20, true);
            let size = io.arb.on_input(2, true).unwrap();
            prev.apply_size(&mut io, &mut prev.out.lock().unwrap(), size)
                .unwrap();
        }
        prev.hand_over(&next);
        assert_eq!(next.io.lock().unwrap().arb.current(), (40, 20));
        assert_eq!(
            pty_size(&next),
            (40, 20),
            "the replacement's PTY was not resized"
        );
        assert_eq!(next.attached(), 2);
        let kinds = |ob: &Outbox| -> Vec<String> {
            ob.take_all()
                .into_iter()
                .map(|o| match o {
                    Out::Output { urgent, .. } => format!("output urgent={urgent}"),
                    Out::Size { frame, .. } => String::from_utf8_lossy(&frame[5..]).into(),
                    _ => "other".into(),
                })
                .collect()
        };
        assert_eq!(kinds(&desk), vec!["output urgent=true"]);
        assert_eq!(
            kinds(&mob),
            vec![
                format!(r#"{{"t":"term.size","terminal":"{id}","cols":40,"rows":20}}"#),
                "output urgent=true".to_string()
            ]
        );
        // Unchanged size: no notice.
        let third = unresolved(&d, persisted());
        third.io.lock().unwrap().arb = SizeArbiter::new(40, 20);
        next.hand_over(&third);
        assert_eq!(kinds(&mob), vec!["output urgent=true"]);
        next.kill(Duration::from_millis(100));
        assert!(next.wait_exited(Instant::now() + Duration::from_secs(5)));
    }

    /// An overflow recovered with a fresh replay keeps the size notice still queued.
    #[test]
    fn mobile_overflow_recovery_keeps_the_size_notice() {
        use super::super::outbox::{Out, PaceCfg};
        let dir = tempfile::tempdir().unwrap();
        let d = super::super::role::tests::daemon(dir.path());
        let t = unresolved(
            &d,
            PersistedTerminal {
                rights: Default::default(),
                terminal: Uuid::new_v4(),
                spec: LaunchSpec::default(),
                meta: Map::new(),
                cols: 80,
                rows: 24,
                created_at_ms: 0,
                leader: None,
                prompt_id_floor: None,
                closing: false,
            },
        );
        let desk = Outbox::with_pace(1 << 20, 1 << 21, None, None, false);
        let pace = PaceCfg {
            idle: Duration::from_secs(1),
            burst: Duration::from_millis(100),
            window: Duration::from_secs(3),
        };
        let mob = Outbox::with_pace(1 << 20, 1 << 21, None, Some(pace), true);
        {
            let mut o = t.out.lock().unwrap();
            o.subs.insert(1, desk.clone());
            o.subs.insert(2, mob.clone());
            mob.push_output(t.id, Arc::from(&b"stale"[..]), false);
            t.notify_size(&o, (40, 20));
            mob.push_output(t.id, Arc::from(&b"more"[..]), false);
        }
        t.recover_mobile_overflow(&mob, Duration::from_millis(10));
        let got: Vec<String> = mob
            .take_all()
            .into_iter()
            .map(|o| match o {
                Out::Output { data, .. } => format!("out {}", String::from_utf8_lossy(&data)),
                Out::Size { frame, .. } => String::from_utf8_lossy(&frame[5..]).into(),
                _ => "other".into(),
            })
            .collect();
        assert_eq!(
            got,
            vec![
                format!(
                    r#"{{"t":"term.size","terminal":"{}","cols":40,"rows":20}}"#,
                    t.id
                ),
                "out \u{1b}c".to_string(),
            ]
        );
    }

    #[test]
    fn replacement_run_stamps_after_the_previous_run() {
        // A Relaunch's run starts unstamped, above the replaced run's last stamp.
        let mut c = cell(5000);
        assert_eq!(c.listed(), (None, None));
        assert_eq!(c.last_stamp(), 5000);
        assert!(event(&mut c, AgentStatus::Working, 4000));
        assert_eq!(c.listed().1, Some(5001));
        let mut c = cell(5000);
        assert!(event(&mut c, AgentStatus::Working, 9000));
        assert_eq!(c.listed().1, Some(9000));
        // Non-agent Terminals have no status and so no stamp.
        let mut shell = StatusCell::new(
            Tracker::new(&LaunchSpec {
                shell_mode: Some("raw".into()),
                ..Default::default()
            }),
            0,
        );
        let ended = shell.tracker.on_exit();
        assert!(!shell.stamp(ended, 1));
        assert_eq!(shell.listed(), (None, None));
    }

    /// A PTY that records each write, takes at most `take` bytes per write, answers
    /// `WouldBlock` `full` times first, and fails on demand.
    #[derive(Default)]
    struct Recorder {
        ops: Arc<Mutex<Vec<String>>>,
        input: Vec<u8>,
        take: Option<usize>,
        full: usize,
        fail_on: Option<&'static [u8]>,
        /// Cannot write without blocking (no descriptor).
        blocking_only: bool,
    }

    impl Write for Recorder {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            let s = String::from_utf8_lossy(b).into_owned();
            self.ops.lock().unwrap().push(format!("write {s:?}"));
            self.input.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.ops.lock().unwrap().push("flush".into());
            Ok(())
        }
    }

    impl PtyIn for Recorder {
        fn write_now(&mut self, b: &[u8]) -> std::io::Result<usize> {
            if self.fail_on == Some(b) {
                return Err(std::io::Error::other("closed"));
            }
            if self.blocking_only {
                return Err(std::io::ErrorKind::Unsupported.into());
            }
            if self.full > 0 {
                self.full -= 1;
                self.ops.lock().unwrap().push("full".into());
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            let b = &b[..b.len().min(self.take.unwrap_or(usize::MAX))];
            let s = String::from_utf8_lossy(b).into_owned();
            self.ops.lock().unwrap().push(format!("write {s:?}"));
            self.input.extend_from_slice(b);
            Ok(b.len())
        }
    }

    type Outcome = Arc<Mutex<Vec<SubmitOutcome>>>;

    /// A submit of `text` whose gate answers from `gates` (one per call, then `Ok`) and
    /// records its steps and the outcomes in `ops` and `out`. The write runs inside the gate.
    fn submit_of(
        text: &str,
        ops: &Arc<Mutex<Vec<String>>>,
        out: &Outcome,
        mut gates: Vec<Result<(), String>>,
    ) -> Input {
        let (o, r) = (ops.clone(), out.clone());
        gates.reverse();
        let gate: SubmitGate = Box::new(move |step, write| {
            o.lock().unwrap().push(format!("gate {step:?}"));
            gates.pop().unwrap_or(Ok(()))?;
            Ok(write())
        });
        let done = Box::new(move |res| r.lock().unwrap().push(res));
        Input::Submit(Box::new(Submit::new(
            Typing::text(text),
            Duration::from_millis(50),
            gate,
            done,
        )))
    }

    fn submit(
        ops: &Arc<Mutex<Vec<String>>>,
        out: &Outcome,
        gates: Vec<Result<(), String>>,
    ) -> Input {
        submit_of("fix it\nplease", ops, out, gates)
    }

    fn sleeper(ops: &Arc<Mutex<Vec<String>>>) -> impl Fn(Duration) {
        let o = ops.clone();
        move |d| o.lock().unwrap().push(format!("sleep {}ms", d.as_millis()))
    }

    #[test]
    fn submit_item_writes_paste_pause_enter() {
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        let item = submit(&ops, &out, vec![]);
        write_item(&mut w, item, &sleeper(&ops)).unwrap();
        assert_eq!(
            *ops.lock().unwrap(),
            [
                "gate Paste",
                "write \"\\u{1b}[200~fix it\\nplease\\u{1b}[201~\"",
                "sleep 50ms",
                "gate Enter",
                "write \"\\r\"",
            ]
        );
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Typed]);
        // Plain bytes are written as they are.
        ops.lock().unwrap().clear();
        write_item(&mut w, Input::Bytes(b"ab".to_vec()), &sleeper(&ops)).unwrap();
        assert_eq!(*ops.lock().unwrap(), ["write \"ab\"", "flush"]);
    }

    /// A long paste goes in pieces, a PTY that takes part of a piece gets the rest next, and
    /// one that takes nothing is waited for holding nothing: every write is inside its gate.
    #[test]
    fn submit_item_writes_in_gated_pieces() {
        let text = "x".repeat(SUBMIT_CHUNK * 2 + 10);
        let mut w = Recorder {
            take: Some(700),
            full: 2,
            ..Default::default()
        };
        let ops = w.ops.clone();
        let out = Outcome::default();
        write_item(&mut w, submit_of(&text, &ops, &out, vec![]), &sleeper(&ops)).unwrap();
        let mut want = bracketed(&text);
        want.push(b'\r');
        assert_eq!(w.input, want);
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Typed]);
        let ops = ops.lock().unwrap();
        for (i, op) in ops.iter().enumerate() {
            if op.starts_with("write") || op == "full" {
                assert!(ops[i - 1].starts_with("gate"), "{i}: {ops:?}");
            }
        }
        assert_eq!(ops.iter().filter(|o| *o == "full").count(), 2);
        assert!(ops.contains(&format!("sleep {}ms", SUBMIT_WAIT.as_millis())));
        let pieces = ops.iter().filter(|o| *o == "gate Paste").count();
        assert!(pieces >= 5, "{pieces}: {ops:?}");
    }

    /// A2: a later write that finds output not yet on the screen ([`UNFED`]) waits for it
    /// and is checked again, holding nothing: a piece of the paste and Enter each go only
    /// once a check passes, the bytes are those of one reply, and a wait that outlasts its
    /// bound stops the reply as any refusal does (the paste completed, no Enter).
    #[test]
    fn unfed_output_holds_a_later_write_until_the_screen_has_it() {
        let text = "x".repeat(SUBMIT_CHUNK + 10);
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        let unfed = || Err(UNFED.to_string());
        // The first piece passes; the second waits twice; Enter waits once.
        let item = submit_of(
            &text,
            &ops,
            &out,
            vec![Ok(()), unfed(), unfed(), Ok(()), unfed()],
        );
        write_item(&mut w, item, &sleeper(&ops)).unwrap();
        let mut want = bracketed(&text);
        want.push(b'\r');
        assert_eq!(w.input, want);
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Typed]);
        let ops = ops.lock().unwrap();
        for (i, op) in ops.iter().enumerate() {
            if op.starts_with("write") {
                assert!(ops[i - 1].starts_with("gate"), "{i}: {ops:?}");
            }
        }
        let wait = format!("sleep {}ms", SUBMIT_WAIT.as_millis());
        assert_eq!(ops.iter().filter(|o| **o == wait).count(), 3, "{ops:?}");
        drop(ops);
        // Never fed within the bound: the paste is completed, Enter withheld.
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        // Three waits fit the bound, the fourth refusal stops it; the completion passes.
        let mut gates = vec![Ok(())];
        gates.extend((0..4).map(|_| unfed()));
        let mut item = submit_of(&text, &ops, &out, gates);
        if let Input::Submit(s) = &mut item {
            s.stall = SUBMIT_WAIT * 3;
        }
        write_item(&mut w, item, &sleeper(&ops)).unwrap();
        assert!(
            w.input.ends_with(PASTE_END),
            "{:?}",
            String::from_utf8_lossy(&w.input)
        );
        assert!(!w.input.contains(&b'\r'));
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Unconfirmed]);
    }

    #[test]
    fn submit_item_stops_where_the_gate_refuses() {
        let enter = "write \"\\r\"".to_string();
        // Before the paste: nothing is written, and the refusal is the outcome.
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        let item = submit(&ops, &out, vec![Err(SUBMIT_NEEDS_YOU.into())]);
        write_item(&mut w, item, &sleeper(&ops)).unwrap();
        assert_eq!(*ops.lock().unwrap(), ["gate Paste"]);
        assert_eq!(
            *out.lock().unwrap(),
            [SubmitOutcome::NotTyped(SUBMIT_NEEDS_YOU.to_string())]
        );
        // In the middle of the paste: unknown, and no Enter.
        let mut w = Recorder {
            take: Some(5),
            ..Default::default()
        };
        let ops = w.ops.clone();
        let out = Outcome::default();
        let item = submit(&ops, &out, vec![Ok(()), Err(NOT_YET.into())]);
        write_item(&mut w, item, &sleeper(&ops)).unwrap();
        // The paste's frame is completed, nothing more of the text.
        assert_eq!(w.input, b"\x1b[200~\x1b[201~");
        assert!(!ops.lock().unwrap().contains(&enter));
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Unconfirmed]);
        // Before Enter: the paste is out, Enter is not; the outcome is unknown.
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        let item = submit(&ops, &out, vec![Ok(()), Err(SUBMIT_NEEDS_YOU.into())]);
        write_item(&mut w, item, &sleeper(&ops)).unwrap();
        let ops = ops.lock().unwrap();
        assert_eq!(ops.last().unwrap(), "gate Enter");
        assert!(!ops.contains(&enter), "{ops:?}");
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Unconfirmed]);
    }

    #[test]
    fn a_stopped_paste_is_closed() {
        let p = bracketed("aé🦀b");
        let n = p.len();
        // Inside the start marker, inside the text, inside a character, inside the end.
        assert_eq!(paste_close(&p, 3), b"00~\x1b[201~");
        assert_eq!(paste_close(&p, 6), b"\x1b[201~");
        assert_eq!(paste_close(&p, 7), b"\x1b[201~");
        assert_eq!(
            paste_close(&p, 8),
            [&p[8..9], PASTE_END].concat(),
            "é cut in two"
        );
        assert_eq!(
            paste_close(&p, 10),
            [&p[10..13], PASTE_END].concat(),
            "🦀 cut"
        );
        assert_eq!(paste_close(&p, n - 3), &p[n - 3..]);
        // Refused after the first piece of a long reply: the end marker, under the gate
        // (a Close step), then nothing; the outcome is unknown.
        let text = "y".repeat(SUBMIT_CHUNK * 2);
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        let item = submit_of(
            &text,
            &ops,
            &out,
            vec![Ok(()), Err(SUBMIT_NEEDS_YOU.into())],
        );
        write_item(&mut w, item, &sleeper(&ops)).unwrap();
        let mut want = PASTE_START.to_vec();
        want.extend(std::iter::repeat_n(b'y', SUBMIT_CHUNK - PASTE_START.len()));
        want.extend_from_slice(PASTE_END);
        assert_eq!(w.input, want);
        let ops = ops.lock().unwrap();
        assert_eq!(
            &ops[ops.len() - 2..],
            ["gate Close", "write \"\\u{1b}[201~\""]
        );
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Unconfirmed]);
    }

    /// A submit of `typing`, gated as [`submit_of`].
    fn submit_typing(
        typing: Typing,
        ops: &Arc<Mutex<Vec<String>>>,
        out: &Outcome,
        mut gates: Vec<Result<(), String>>,
    ) -> Input {
        let (o, r) = (ops.clone(), out.clone());
        gates.reverse();
        let gate: SubmitGate = Box::new(move |step, write| {
            o.lock().unwrap().push(format!("gate {step:?}"));
            gates.pop().unwrap_or(Ok(()))?;
            Ok(write())
        });
        let done = Box::new(move |res| r.lock().unwrap().push(res));
        Input::Submit(Box::new(Submit::new(
            typing,
            Duration::from_millis(50),
            gate,
            done,
        )))
    }

    #[test]
    fn completion_attention_submit_only_after_positive_user_text_not_wrappers_or_paths() {
        // The actual write loop, including partial/unknown outcomes. Pieces are single
        // bytes so the acceptance edge cannot hide behind a whole-paste write.
        for (paths, text, accepted, want) in [
            (vec![], Some("ö"), 0, false),
            (vec![], Some("ö"), PASTE_START.len(), false),
            (vec![], Some("ö"), PASTE_START.len() + 1, true),
            (vec![], Some("\nö"), PASTE_START.len() + 1, false),
            (vec!["/d/photo.jpg".into()], None, usize::MAX, false),
            (vec![], Some("done"), usize::MAX, true),
        ] {
            let mut w = Recorder {
                take: Some(1),
                ..Default::default()
            };
            let out = Outcome::default();
            let result = out.clone();
            let handled = Arc::new(AtomicUsize::new(0));
            let handled_in = handled.clone();
            let locked = Arc::new(AtomicBool::new(false));
            let gate_locked = locked.clone();
            let mut writes = 0usize;
            let gate: SubmitGate = Box::new(move |step, write| {
                assert!(!gate_locked.swap(true, Ordering::SeqCst));
                let r = if step != SubmitStep::Close && writes >= accepted {
                    Err(NOT_YET.into())
                } else {
                    let r = write();
                    if let Ok(n) = r {
                        writes += n;
                    }
                    Ok(r)
                };
                gate_locked.store(false, Ordering::SeqCst);
                r
            });
            let mut item = Submit::new(
                Typing::reply(&paths, text),
                Duration::ZERO,
                gate,
                Box::new(move |r| result.lock().unwrap().push(r)),
            );
            item.on_text = Some(Box::new(move || {
                assert!(!locked.load(Ordering::SeqCst));
                handled_in.fetch_add(1, Ordering::SeqCst);
            }));
            write_item(&mut w, Input::Submit(Box::new(item)), &|_| {}).unwrap();
            assert_eq!(
                handled.load(Ordering::SeqCst),
                usize::from(want),
                "{paths:?} {text:?} {accepted}"
            );
            let outcome = out.lock().unwrap();
            assert_eq!(outcome.len(), 1);
            if accepted == 0 {
                assert_eq!(outcome[0], SubmitOutcome::NotTyped(NOT_YET.into()));
            } else if accepted != usize::MAX {
                assert_eq!(outcome[0], SubmitOutcome::Unconfirmed);
            } else {
                assert_eq!(outcome[0], SubmitOutcome::Typed);
            }
        }
    }

    #[test]
    fn typed_paths_are_quoted_as_the_agents_read_them() {
        for (p, want) in [
            (
                "/run/user/1000/xshell/tmp/xshell-clipboard/1-ab-photo.jpg",
                Some("/run/user/1000/xshell/tmp/xshell-clipboard/1-ab-photo.jpg"),
            ),
            ("/home/é/x+y,z@h:1%=~.png", Some("/home/é/x+y,z@h:1%=~.png")),
            ("/home/a b/p.jpg", Some(r#""/home/a b/p.jpg""#)),
            (
                r#"/home/it's "x"/p.jpg"#,
                Some(r#""/home/it's \"x\"/p.jpg""#),
            ),
            (r"/home/a\b/p.jpg", Some(r#""/home/a\\b/p.jpg""#)),
            (
                "/home/$HOME/`x`;|&#*?[]<>(){}!/p.jpg",
                Some("\"/home/$HOME/`x`;|&#*?[]<>(){}!/p.jpg\""),
            ),
            ("/home/a\x1b[201~/p.jpg", None),
            ("/home/a\nb/p.jpg", None),
            ("/home/a\rb/p.jpg", None),
            ("/home/a\tb/p.jpg", None),
            ("/home/a\u{9b}b/p.jpg", None),
            ("/home/a\x7fb/p.jpg", None),
        ] {
            assert_eq!(typed_path(p).as_deref(), want, "{p:?}");
        }
        // What Claude Code does with a pasted path: outer quotes off, then `\x` → `x`
        // (`\\` → `\`). Every quoted path comes back as it was.
        let claude = |t: &str| {
            let t = t
                .strip_prefix('"')
                .and_then(|t| t.strip_suffix('"'))
                .unwrap_or(t);
            let mut out = String::new();
            let mut it = t.chars();
            while let Some(c) = it.next() {
                out.push(if c == '\\' { it.next().unwrap_or(c) } else { c });
            }
            out
        };
        for p in [
            "/a b/c.jpg",
            r#"/it's "x"/p.jpg"#,
            r"/a\b\\c/p.jpg",
            "/plain/p.png",
        ] {
            assert_eq!(claude(&typed_path(p).unwrap()), p);
        }
    }

    /// A last word starting with `@` gets a space after it, inside the paste (no agent opens
    /// its file menu then); anywhere else, or already followed by whitespace, nothing.
    #[test]
    fn a_reply_ending_in_a_mention_gets_a_space() {
        for (text, typed) in [
            ("look at @read", "look at @read "),
            ("@x", "@x "),
            ("mail me @", "mail me @"),
            ("Please ask @nobody", "Please ask @nobody "),
            ("look at @read ", "look at @read "),
            ("ask @rea please", "ask @rea please"),
            ("mail a@b", "mail a@b"),
            ("plain", "plain"),
        ] {
            let mut want = PASTE_START.to_vec();
            want.extend_from_slice(typed.as_bytes());
            want.extend_from_slice(PASTE_END);
            assert_eq!(Typing::text(text).bytes, want, "{text:?}");
        }
        let t = Typing::reply(&["/d/1.jpg".into()], Some("see @a"));
        assert!(t.bytes.ends_with(b"see @a \x1b[201~"));
    }

    #[test]
    fn a_reply_with_files_types_each_path_as_its_own_paste() {
        let typing = Typing::reply(
            &["/d/1-a.jpg".into(), r#""/d d/2.png""#.into()],
            Some("what is this"),
        );
        let mut want = b"\x1b[200~/d/1-a.jpg\x1b[201~ ".to_vec();
        want.extend_from_slice(b"\x1b[200~\"/d d/2.png\"\x1b[201~ ");
        want.extend_from_slice(b"\x1b[200~what is this\x1b[201~");
        assert_eq!(typing.bytes, want);
        assert_eq!(typing.frames.len(), 3);
        for f in &typing.frames {
            assert!(typing.bytes[f.clone()].starts_with(PASTE_START));
            assert!(typing.bytes[f.clone()].ends_with(PASTE_END));
        }
        // No caption: the paths only.
        let only = Typing::reply(&["/d/1-a.jpg".into()], None);
        assert_eq!(only.bytes, b"\x1b[200~/d/1-a.jpg\x1b[201~ ");
        // Written in one item: each paste a gated piece of its own, then Enter after the
        // pause.
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        write_item(
            &mut w,
            submit_typing(typing, &ops, &out, vec![]),
            &sleeper(&ops),
        )
        .unwrap();
        want.push(b'\r');
        assert_eq!(w.input, want);
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Typed]);
        let ops = ops.lock().unwrap();
        assert_eq!(
            &ops[..],
            [
                "gate PasteFile",
                "write \"\\u{1b}[200~/d/1-a.jpg\\u{1b}[201~\"",
                "gate Paste",
                "write \" \"",
                "gate PasteFile",
                "write \"\\u{1b}[200~\\\"/d d/2.png\\\"\\u{1b}[201~\"",
                "gate Paste",
                "write \" \"",
                "gate Paste",
                "write \"\\u{1b}[200~what is this\\u{1b}[201~\"",
                "sleep 50ms",
                "gate Enter",
                "write \"\\r\"",
            ]
        );
    }

    /// After each file's paste the reply waits, holding nothing, until the file shows
    /// attached, before its space; and stops with no more typed when it never does or the
    /// agent needs you meanwhile.
    #[test]
    fn a_reply_waits_for_each_file_to_attach() {
        let typing = || Typing::reply(&["/d/1.jpg".into(), "/d/2.jpg".into()], Some("cap"));
        assert_eq!(typing().waits, [20, 41]);
        // Attached after two checks, then at once.
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        let o = ops.clone();
        let mut answers = vec![Ok(true), Ok(true), Ok(false), Ok(false)];
        let attach: SubmitAttach = Box::new(move |n| {
            o.lock().unwrap().push(format!("attach {n}"));
            answers.pop().unwrap()
        });
        let Input::Submit(s) = submit_typing(typing(), &ops, &out, vec![]) else {
            unreachable!()
        };
        let s = s.on_attach(attach);
        write_item(&mut w, Input::Submit(Box::new(s)), &sleeper(&ops)).unwrap();
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Typed]);
        let ops = ops.lock().unwrap();
        let first = ops.iter().position(|o| o == "attach 1").unwrap();
        assert_eq!(
            &ops[first - 1..first + 9],
            [
                "write \"\\u{1b}[200~/d/1.jpg\\u{1b}[201~\"",
                "attach 1",
                "sleep 10ms",
                "attach 1",
                "sleep 10ms",
                "attach 1",
                "gate Paste",
                "write \" \"",
                "gate PasteFile",
                "write \"\\u{1b}[200~/d/2.jpg\\u{1b}[201~\"",
            ]
        );
        assert_eq!(ops[first + 9], "attach 2");
        assert_eq!(ops[first + 10], "gate Paste");
        // Never attached within the timeout: no space, no caption, no Enter.
        for answer in [Ok(false), Err(SUBMIT_NEEDS_YOU.to_string())] {
            let mut w = Recorder::default();
            let ops = w.ops.clone();
            let out = Outcome::default();
            let Input::Submit(s) = submit_typing(typing(), &ops, &out, vec![]) else {
                unreachable!()
            };
            let a = answer.clone();
            let mut s = s.on_attach(Box::new(move |_| a.clone()));
            s.attach_timeout = Duration::from_millis(30);
            write_item(&mut w, Input::Submit(Box::new(s)), &sleeper(&ops)).unwrap();
            assert_eq!(w.input, b"\x1b[200~/d/1.jpg\x1b[201~", "{answer:?}");
            assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Unconfirmed]);
            let sleeps = ops
                .lock()
                .unwrap()
                .iter()
                .filter(|o| *o == "sleep 10ms")
                .count();
            assert_eq!(sleeps, if answer.is_ok() { 3 } else { 0 });
        }
    }

    /// Stopped inside the second paste: that paste is closed, nothing else is typed (no
    /// caption, no Enter), and the outcome is unknown. Stopped between two pastes: nothing
    /// to close. Before the first: refused, nothing written.
    #[test]
    fn a_reply_with_files_stops_cleanly() {
        let typing = || Typing::reply(&["/d/1.jpg".into(), "/d/2.jpg".into()], Some("cap"));
        let first = b"\x1b[200~/d/1.jpg\x1b[201~ ".to_vec();
        // Refused at the second paste's second piece (it takes 4 bytes at a time).
        let mut w = Recorder {
            take: Some(4),
            ..Default::default()
        };
        let ops = w.ops.clone();
        let out = Outcome::default();
        // The first paste in 4-byte pieces, its space, one piece of the second.
        let pieces = (first.len() - 1).div_ceil(4) + 2;
        let mut gates = vec![Ok(()); pieces];
        gates.push(Err(SUBMIT_NEEDS_YOU.into()));
        write_item(
            &mut w,
            submit_typing(typing(), &ops, &out, gates),
            &sleeper(&ops),
        )
        .unwrap();
        let mut want = first.clone();
        want.extend_from_slice(b"\x1b[20");
        want.extend_from_slice(b"0~");
        want.extend_from_slice(PASTE_END);
        assert_eq!(
            String::from_utf8_lossy(&w.input),
            String::from_utf8_lossy(&want)
        );
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Unconfirmed]);
        assert!(!ops.lock().unwrap().iter().any(|o| o.contains("\\r")));
        // Refused right after the first path and its space: nothing to close.
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        let gates = vec![Ok(()), Ok(()), Err(NOT_YET.into())];
        write_item(
            &mut w,
            submit_typing(typing(), &ops, &out, gates),
            &sleeper(&ops),
        )
        .unwrap();
        assert_eq!(w.input, first);
        assert_eq!(ops.lock().unwrap().last().unwrap(), "gate PasteFile");
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Unconfirmed]);
        // Refused before anything: the refusal.
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        let gates = vec![Err(SUBMIT_NEEDS_YOU.into())];
        write_item(
            &mut w,
            submit_typing(typing(), &ops, &out, gates),
            &sleeper(&ops),
        )
        .unwrap();
        assert!(w.input.is_empty());
        assert_eq!(
            *out.lock().unwrap(),
            [SubmitOutcome::NotTyped(SUBMIT_NEEDS_YOU.to_string())]
        );
    }

    /// The end marker cannot be written in time: the Terminal's replies are stuck.
    #[test]
    fn an_unclosable_paste_is_stuck() {
        let mut w = Recorder {
            take: Some(10),
            ..Default::default()
        };
        let ops = w.ops.clone();
        let out = Outcome::default();
        let stuck = Arc::new(Mutex::new(0));
        let st = stuck.clone();
        let Input::Submit(s) = submit(&ops, &out, vec![Ok(())]) else {
            unreachable!()
        };
        let mut s = s.on_stuck(Box::new(move || *st.lock().unwrap() += 1));
        // The first piece goes through; then the PTY takes nothing, the end marker neither.
        let mut inner = std::mem::replace(&mut s.gate, Box::new(|_, _| Ok(Ok(0))));
        let mut gates = 0;
        s.gate = Box::new(move |step, write| {
            gates += 1;
            if gates == 1 {
                inner(step, write)
            } else {
                Ok(Err(std::io::ErrorKind::WouldBlock.into()))
            }
        });
        write_item(&mut w, Input::Submit(Box::new(s)), &sleeper(&ops)).unwrap();
        assert_eq!(*stuck.lock().unwrap(), 1);
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Unconfirmed]);
        assert_eq!(w.input.len(), 10);
    }

    /// B1 (Windows, `close_verified`): a paste stopped part way is completed only after a
    /// fresh reading for the completion and with the gate's verification of the same reader.
    /// A reading or a gate that refuses leaves it open: nothing more is written (not the end
    /// marker, not the rest of a split character), the reply is `unconfirmed`, the Terminal
    /// is blocked (never stuck). Verified, it is completed as on Unix.
    #[test]
    fn windows_closes_a_stopped_paste_only_for_the_verified_reader() {
        // (the vet's answers, the gate's answers, the close written?)
        let refuse = || Err::<(), String>(CLOSE_UNVERIFIED.into());
        type Case = (Vec<Result<Duration, String>>, Vec<Result<(), String>>, bool);
        let cases: Vec<Case> = vec![
            // Both paste vets allow, then the completion's vet refuses.
            (
                vec![
                    Ok(Duration::ZERO),
                    Ok(Duration::ZERO),
                    Err(SUBMIT_NO_VT_INPUT.into()),
                ],
                vec![Ok(()), Err(SUBMIT_NEEDS_YOU.into())],
                false,
            ),
            // The completion's vet allows, the gate cannot verify the reader.
            (
                vec![],
                vec![Ok(()), Err(SUBMIT_NEEDS_YOU.into()), refuse()],
                false,
            ),
            // A stale reading is read again; then verified.
            (
                vec![],
                vec![
                    Ok(()),
                    Err(SUBMIT_NEEDS_YOU.into()),
                    Err(MODE_STALE.into()),
                    Ok(()),
                ],
                true,
            ),
            // Verified at once.
            (vec![], vec![Ok(()), Err(SUBMIT_NEEDS_YOU.into())], true),
        ];
        for (vets, gates, closed) in cases {
            // "é" split by the 9-byte first piece: the close would carry its second byte.
            let mut w = Recorder {
                take: Some(9),
                ..Default::default()
            };
            let ops = w.ops.clone();
            let out = Outcome::default();
            let Input::Submit(s) = submit_typing(Typing::text("ab\u{e9}cd"), &ops, &out, gates)
            else {
                unreachable!()
            };
            let (blocked, stuck) = (Arc::new(Mutex::new(0)), Arc::new(Mutex::new(0)));
            let (b, st) = (blocked.clone(), stuck.clone());
            let s = s
                .on_stuck(Box::new(move || *st.lock().unwrap() += 1))
                .on_blocked(Box::new(move || *b.lock().unwrap() += 1));
            let mut item = Input::Submit(Box::new(s));
            item = vetted(item, &ops, vets);
            if let Input::Submit(s) = &mut item {
                s.markers_alone = false;
            }
            write_item(&mut w, item, &sleeper(&ops)).unwrap();
            let first = b"\x1b[200~ab\xc3".to_vec();
            let mut want = first.clone();
            if closed {
                want.extend_from_slice(b"\xa9");
                want.extend_from_slice(PASTE_END);
            }
            assert_eq!(w.input, want, "{:?}", ops.lock().unwrap());
            assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Unconfirmed]);
            assert_eq!(*blocked.lock().unwrap(), usize::from(!closed));
            assert_eq!(*stuck.lock().unwrap(), 0);
            assert!(!ops.lock().unwrap().iter().any(|o| o.contains("\\r")));
            let vets_close = ops
                .lock()
                .unwrap()
                .iter()
                .filter(|o| *o == "vet Close")
                .count();
            assert!(vets_close >= 1, "{:?}", ops.lock().unwrap());
        }
    }

    /// `item` with a vet that logs `vet <step>` to `ops` and answers from `answers` (one per
    /// call, then `Ok`).
    fn vetted(
        item: Input,
        ops: &Arc<Mutex<Vec<String>>>,
        mut answers: Vec<Result<Duration, String>>,
    ) -> Input {
        let Input::Submit(mut s) = item else {
            unreachable!()
        };
        let o = ops.clone();
        answers.reverse();
        s.vet = Some(Box::new(move |step| {
            o.lock().unwrap().push(format!("vet {step:?}"));
            answers.pop().unwrap_or(Ok(Duration::ZERO))
        }));
        Input::Submit(s)
    }

    #[test]
    fn write_item_vets_before_the_first_piece() {
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        let item = vetted(submit(&ops, &out, vec![]), &ops, vec![]);
        write_item(&mut w, item, &sleeper(&ops)).unwrap();
        assert_eq!(ops.lock().unwrap()[..2], ["vet Paste", "gate Paste"]);
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Typed]);
    }

    #[test]
    fn a_failed_first_vet_types_nothing() {
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        let item = vetted(
            submit(&ops, &out, vec![]),
            &ops,
            vec![Err(SUBMIT_NO_VT_INPUT.into())],
        );
        write_item(&mut w, item, &sleeper(&ops)).unwrap();
        assert_eq!(*ops.lock().unwrap(), ["vet Paste"]);
        assert!(w.input.is_empty());
        assert_eq!(
            *out.lock().unwrap(),
            [SubmitOutcome::NotTyped(SUBMIT_NO_VT_INPUT.to_string())]
        );
    }

    /// The mode is read again after the pause, right before Enter: after the last byte of
    /// the paste.
    #[test]
    fn write_item_vets_again_after_the_enter_pause() {
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        let item = vetted(submit(&ops, &out, vec![]), &ops, vec![]);
        write_item(&mut w, item, &sleeper(&ops)).unwrap();
        assert_eq!(
            *ops.lock().unwrap(),
            [
                "vet Paste",
                "gate Paste",
                "write \"\\u{1b}[200~fix it\\nplease\\u{1b}[201~\"",
                "sleep 50ms",
                "vet Enter",
                "gate Enter",
                "write \"\\r\"",
            ]
        );
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Typed]);
    }

    #[test]
    fn a_failed_enter_vet_sends_no_enter() {
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        let item = vetted(
            submit(&ops, &out, vec![]),
            &ops,
            vec![Ok(Duration::ZERO), Err(SUBMIT_NO_VT_INPUT.into())],
        );
        write_item(&mut w, item, &sleeper(&ops)).unwrap();
        assert_eq!(w.input, bracketed("fix it\nplease"));
        assert_eq!(ops.lock().unwrap().last().unwrap(), "vet Enter");
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Unconfirmed]);
    }

    /// Without a vet the bytes and their order are as they always were (Unix).
    #[test]
    fn no_vet_keeps_the_bytes_and_order() {
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        write_item(&mut w, submit(&ops, &out, vec![]), &sleeper(&ops)).unwrap();
        assert!(!ops.lock().unwrap().iter().any(|o| o.starts_with("vet")));
        let mut want = bracketed("fix it\nplease");
        want.push(b'\r');
        assert_eq!(w.input, want);
    }

    /// A1: a PTY that took nothing spends the reading; the mode is read again before the
    /// next try, and a reading that refuses then stops the reply there: the paste's frame is
    /// completed, no more of the text, no Enter.
    #[test]
    fn a_retry_reads_the_mode_again() {
        let text = "z".repeat(SUBMIT_CHUNK * 2);
        // Taken whole after two fulls: each try after a full follows a reading.
        let mut w = Recorder {
            full: 2,
            ..Default::default()
        };
        let ops = w.ops.clone();
        let out = Outcome::default();
        let item = vetted(submit_of(&text, &ops, &out, vec![]), &ops, vec![]);
        write_item(&mut w, item, &sleeper(&ops)).unwrap();
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Typed]);
        let ops = ops.lock().unwrap();
        for (i, op) in ops.iter().enumerate() {
            if op == "full" {
                assert_eq!(ops[i + 1], "sleep 10ms", "{ops:?}");
                assert_eq!(ops[i + 2], "vet Paste", "{ops:?}");
            }
        }
        // One reading per try: each piece, each retry.
        let tries = ops.iter().filter(|o| *o == "gate Paste").count();
        assert_eq!(ops.iter().filter(|o| *o == "vet Paste").count(), tries);
        assert_eq!(tries, 3 + 2, "{ops:?}");
        // The first piece is written, the second takes nothing; the reading before its retry
        // refuses: the frame is closed and nothing else follows.
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        let o2 = ops.clone();
        let item = vetted(
            submit_of(&text, &ops, &out, vec![]),
            &ops,
            vec![Ok(Duration::ZERO), Err(SUBMIT_NO_VT_INPUT.into())],
        );
        let Input::Submit(mut s) = item else {
            unreachable!()
        };
        let mut inner = std::mem::replace(&mut s.gate, Box::new(|_, _| Ok(Ok(0))));
        let mut n = 0;
        s.gate = Box::new(move |step, write| {
            n += 1;
            if n == 2 {
                o2.lock().unwrap().push("full".into());
                return Ok(Err(std::io::ErrorKind::WouldBlock.into()));
            }
            inner(step, write)
        });
        write_item(&mut w, Input::Submit(s), &sleeper(&ops)).unwrap();
        let mut want = PASTE_START.to_vec();
        want.extend(std::iter::repeat_n(b'z', SUBMIT_CHUNK - PASTE_START.len()));
        want.extend_from_slice(PASTE_END);
        assert_eq!(w.input, want);
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Unconfirmed]);
        let ops = ops.lock().unwrap();
        assert_eq!(
            ops.iter().filter(|o| o.starts_with("vet")).count(),
            2,
            "{ops:?}"
        );
        assert!(!ops.iter().any(|o| o.contains("\\r")), "{ops:?}");
    }

    /// A1: a reading allows one write. Every piece of a long paste follows a reading of its
    /// own, and one that refuses between two pieces that were both taken stops the reply
    /// there: the frame is closed, nothing more of the text, no Enter.
    #[test]
    fn every_piece_reads_the_mode_again() {
        let text = "q".repeat(SUBMIT_CHUNK * 3);
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        let item = vetted(submit_of(&text, &ops, &out, vec![]), &ops, vec![]);
        write_item(&mut w, item, &sleeper(&ops)).unwrap();
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Typed]);
        let ops = ops.lock().unwrap();
        for (i, op) in ops.iter().enumerate() {
            if op.starts_with("gate") {
                assert!(ops[i - 1].starts_with("vet"), "{i}: {ops:?}");
            }
        }
        assert!(ops.iter().filter(|o| *o == "vet Paste").count() >= 4);
        // The mode flips after the first piece was written: the second is never written.
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        let item = vetted(
            submit_of(&text, &ops, &out, vec![]),
            &ops,
            vec![Ok(Duration::ZERO), Err(SUBMIT_NO_VT_INPUT.into())],
        );
        write_item(&mut w, item, &sleeper(&ops)).unwrap();
        let mut want = PASTE_START.to_vec();
        want.extend(std::iter::repeat_n(b'q', SUBMIT_CHUNK - PASTE_START.len()));
        want.extend_from_slice(PASTE_END);
        assert_eq!(w.input, want);
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Unconfirmed]);
    }

    /// A1: a stale refusal (the gate found the reading too old) reads the mode again and
    /// tries the same write; a reading that then refuses stops before that write.
    #[test]
    fn a_stale_reading_is_read_again() {
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        let item = vetted(
            submit(
                &ops,
                &out,
                vec![Err(MODE_STALE.into()), Ok(()), Err(MODE_STALE.into())],
            ),
            &ops,
            vec![],
        );
        write_item(&mut w, item, &sleeper(&ops)).unwrap();
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Typed]);
        assert_eq!(
            ops.lock()
                .unwrap()
                .iter()
                .filter(|o| o.starts_with("vet") || o.starts_with("gate"))
                .cloned()
                .collect::<Vec<_>>(),
            [
                "vet Paste",
                "gate Paste",
                "vet Paste",
                "gate Paste",
                "vet Enter",
                "gate Enter",
                "vet Enter",
                "gate Enter",
            ]
        );
        // Stale, and the new reading refuses: nothing written, the refusal.
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        let item = vetted(
            submit(&ops, &out, vec![Err(MODE_STALE.into())]),
            &ops,
            vec![Ok(Duration::ZERO), Err(SUBMIT_NO_VT_INPUT.into())],
        );
        write_item(&mut w, item, &sleeper(&ops)).unwrap();
        assert!(w.input.is_empty());
        assert_eq!(
            *out.lock().unwrap(),
            [SubmitOutcome::NotTyped(SUBMIT_NO_VT_INPUT.to_string())]
        );
        // Stale at Enter, and the new reading refuses: no Enter.
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        let item = vetted(
            submit(&ops, &out, vec![Ok(()), Err(MODE_STALE.into())]),
            &ops,
            vec![
                Ok(Duration::ZERO),
                Ok(Duration::ZERO),
                Err(SUBMIT_NO_VT_INPUT.into()),
            ],
        );
        write_item(&mut w, item, &sleeper(&ops)).unwrap();
        assert_eq!(w.input, bracketed("fix it\nplease"));
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Unconfirmed]);
        // Always stale: given up after a few readings, nothing written.
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        let item = vetted(
            submit(&ops, &out, vec![Err(MODE_STALE.into()); 10]),
            &ops,
            vec![],
        );
        write_item(&mut w, item, &sleeper(&ops)).unwrap();
        assert!(w.input.is_empty());
        assert_eq!(
            *out.lock().unwrap(),
            [SubmitOutcome::NotTyped(SUBMIT_NO_VT_INPUT.to_string())]
        );
        let vets = ops
            .lock()
            .unwrap()
            .iter()
            .filter(|o| o.starts_with("vet"))
            .count();
        assert_eq!(vets, MODE_STALE_MAX + 1);
    }

    /// A1: a retry of Enter after the PTY took nothing follows a reading of its own.
    #[test]
    fn an_enter_retry_reads_the_mode_again() {
        let mut w = Recorder::default();
        let ops = w.ops.clone();
        let out = Outcome::default();
        let o2 = ops.clone();
        let Input::Submit(mut s) = vetted(submit(&ops, &out, vec![]), &ops, vec![]) else {
            unreachable!()
        };
        let mut inner = std::mem::replace(&mut s.gate, Box::new(|_, _| Ok(Ok(0))));
        let mut fulls = 1;
        s.gate = Box::new(move |step, write| {
            if step == SubmitStep::Enter && fulls > 0 {
                fulls -= 1;
                o2.lock().unwrap().push("full".into());
                return Ok(Err(std::io::ErrorKind::WouldBlock.into()));
            }
            inner(step, write)
        });
        write_item(&mut w, Input::Submit(s), &sleeper(&ops)).unwrap();
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Typed]);
        let ops = ops.lock().unwrap();
        let at = ops.iter().position(|o| o == "full").unwrap();
        assert_eq!(
            ops[at..],
            [
                "full",
                "sleep 10ms",
                "vet Enter",
                "gate Enter",
                "write \"\\r\""
            ]
        );
    }

    /// A PTY that takes every write whole and keeps each one apart.
    #[derive(Default)]
    struct Pieces(Vec<Vec<u8>>);

    impl Write for Pieces {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.push(b.to_vec());
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl PtyIn for Pieces {
        fn write_now(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.write(b)
        }
    }

    /// The writes a reply of `text` is typed in, pieces as `alone` and `max` say, with
    /// `gates` as [`submit_of`]; and its outcome.
    fn pieces_of(
        text: &str,
        alone: bool,
        max: usize,
        gates: Vec<Result<(), String>>,
    ) -> (Vec<Vec<u8>>, Vec<SubmitOutcome>) {
        let ops = Arc::new(Mutex::new(Vec::new()));
        let out = Outcome::default();
        let Input::Submit(mut s) = submit_of(text, &ops, &out, gates) else {
            unreachable!()
        };
        s.markers_alone = alone;
        s.max_piece = max;
        let mut w = Pieces::default();
        write_item(&mut w, Input::Submit(s), &|_| {}).unwrap();
        let out = out.lock().unwrap().clone();
        (w.0, out)
    }

    /// Windows' piece rule: each marker is a write of its own, and every other piece of the
    /// paste is whole characters; the bytes are the same as without the rule.
    #[test]
    fn markers_alone_pieces_never_split_a_marker_or_char() {
        // Two- to four-byte characters across every 1024-byte border.
        let text: String = "aé€🚀\n".chars().cycle().take(1400).collect();
        assert!(text.len() > 3000, "{}", text.len());
        let (plain, _) = pieces_of(&text, false, SUBMIT_CHUNK, vec![]);
        let (pieces, out) = pieces_of(&text, true, SUBMIT_CHUNK, vec![]);
        assert_eq!(out, [SubmitOutcome::Typed]);
        assert_eq!(pieces.concat(), plain.concat(), "the same bytes");
        assert_eq!(pieces.first().unwrap(), PASTE_START);
        assert_eq!(pieces[pieces.len() - 2], PASTE_END);
        assert_eq!(pieces.last().unwrap(), b"\r");
        let body = &pieces[1..pieces.len() - 2];
        assert!(body.len() >= 3, "{}", body.len());
        for p in body {
            assert!(p.len() <= SUBMIT_CHUNK);
            let s = std::str::from_utf8(p).expect("whole characters");
            assert!(!s.contains('\x1b'));
        }
        // Without the rule some piece cuts a character (the test text is worth its name).
        assert!(plain.iter().any(|p| std::str::from_utf8(p).is_err()));
        // Pieces shorter than a character still carry whole ones.
        let (tiny, _) = pieces_of("🚀é", true, 1, vec![]);
        assert_eq!(
            tiny,
            [
                PASTE_START,
                "🚀".as_bytes(),
                "é".as_bytes(),
                PASTE_END,
                b"\r".as_slice()
            ]
        );
        // A probe's one-byte pieces without the rule split everything.
        let (bytes, out) = pieces_of("é", false, 1, vec![]);
        assert_eq!(bytes.len(), bracketed("é").len() + 1);
        assert!(bytes.iter().all(|p| p.len() == 1));
        assert_eq!(out, [SubmitOutcome::Typed]);
    }

    /// A reply refused after its start marker alone: only the end marker follows.
    #[test]
    fn a_stopped_marker_alone_paste_is_closed() {
        let (pieces, out) = pieces_of(
            "fix it\nplease",
            true,
            SUBMIT_CHUNK,
            vec![Ok(()), Err(NOT_YET.into())],
        );
        assert_eq!(pieces, [PASTE_START, PASTE_END]);
        assert_eq!(out, [SubmitOutcome::Unconfirmed]);
        // Refused inside the text: the end marker, never more text, never Enter.
        let (pieces, out) = pieces_of(
            &"é".repeat(SUBMIT_CHUNK),
            true,
            SUBMIT_CHUNK,
            vec![Ok(()), Ok(()), Err(SUBMIT_NEEDS_YOU.into())],
        );
        assert_eq!(pieces.len(), 3, "{pieces:?}");
        assert_eq!(pieces[2], PASTE_END);
        assert!(std::str::from_utf8(&pieces[1]).is_ok());
        assert_eq!(out, [SubmitOutcome::Unconfirmed]);
    }

    /// No descriptor for writes that cannot block: a reply is refused, and nothing is
    /// written in its place.
    #[test]
    fn a_reply_never_blocks() {
        let mut w = Recorder {
            blocking_only: true,
            ..Default::default()
        };
        let ops = w.ops.clone();
        let out = Outcome::default();
        write_item(&mut w, submit(&ops, &out, vec![]), &sleeper(&ops)).unwrap();
        assert!(w.input.is_empty());
        assert_eq!(*ops.lock().unwrap(), ["gate Paste"]);
        assert_eq!(
            *out.lock().unwrap(),
            [SubmitOutcome::NotTyped(SUBMIT_NO_NONBLOCK.to_string())]
        );
        // The PtyWriter without one refuses too, never writing through its blocking writer.
        let rec = Recorder::default();
        let rops = rec.ops.clone();
        let mut pw = PtyWriter {
            w: Box::new(rec),
            #[cfg(unix)]
            fd: None,
            #[cfg(windows)]
            pipe: None,
            trace: None,
        };
        let e = pw.write_now(b"x").unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::Unsupported);
        assert!(rops.lock().unwrap().is_empty());
    }

    /// A PTY that takes nothing for `SUBMIT_STALL`: nothing written is a refusal, a paste
    /// without its Enter is unknown.
    #[test]
    fn submit_item_gives_up_on_a_stalled_pty() {
        let mut w = Recorder {
            full: usize::MAX,
            ..Default::default()
        };
        let ops = w.ops.clone();
        let out = Outcome::default();
        write_item(&mut w, submit(&ops, &out, vec![]), &sleeper(&ops)).unwrap();
        assert!(w.input.is_empty());
        assert_eq!(
            *out.lock().unwrap(),
            [SubmitOutcome::NotTyped("input backlog full".to_string())]
        );
        let waits = SUBMIT_STALL.as_millis() / SUBMIT_WAIT.as_millis();
        let slept = ops
            .lock()
            .unwrap()
            .iter()
            .filter(|o| o.starts_with("sleep"))
            .count();
        assert_eq!(slept as u128, waits);
    }

    #[test]
    fn submit_item_reports_once_whatever_ends_it() {
        // The PTY fails at Enter: unknown, reported once, and the thread stops.
        let mut w = Recorder {
            fail_on: Some(b"\r"),
            ..Default::default()
        };
        let ops = w.ops.clone();
        let out = Outcome::default();
        assert!(write_item(&mut w, submit(&ops, &out, vec![]), &sleeper(&ops)).is_err());
        assert_eq!(*out.lock().unwrap(), [SubmitOutcome::Unconfirmed]);
        // It fails before any of the paste: nothing was written.
        let mut w = Recorder {
            fail_on: Some(b"\x1b[200~fix it\nplease\x1b[201~"),
            ..Default::default()
        };
        let out = Outcome::default();
        assert!(write_item(&mut w, submit(&ops, &out, vec![]), &sleeper(&ops)).is_err());
        assert_eq!(
            *out.lock().unwrap(),
            [SubmitOutcome::NotTyped("terminal has exited".to_string())]
        );
        // Still queued when the input thread ends: nothing was written.
        let ops = Arc::new(Mutex::new(Vec::new()));
        let out = Outcome::default();
        drop(submit(&ops, &out, vec![]));
        assert_eq!(
            *out.lock().unwrap(),
            [SubmitOutcome::NotTyped("terminal has exited".to_string())]
        );
        assert!(ops.lock().unwrap().is_empty());
    }
}
