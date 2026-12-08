#![cfg(windows)]
//! Chat View replies (`term.submit`) through a real ConPTY (Lesani/xshell#40): the probes
//! that measure what a Windows Host gives the Daemon, before it offers replies.
//!
//! The facts they measure, logged as `FACT <tag> build=<n> …` lines (and appended to
//! `$XSHELL_PROBE_FACTS`):
//! - P1: whether the agent's `CSI ? 2004 h` reaches the Daemon's output, for a reader of VT
//!   input, a reader of console records and a Node raw-mode reader;
//! - P2: what bytes a VT reader gets for a reply, and where its reads split them;
//! - P3: whether `CSI ? 2004 l` propagates;
//! - P4: whether a reply of `SUBMIT_MAX_BYTES` arrives whole;
//! - P5: the `PIPE_NOWAIT` semantics (the xshelld unit test `pipe_nowait_write_semantics`).
//!
//! The Daemons here take replies through a debug-build test hook (`XSHELLD_TEST_SUBMIT=1`)
//! that does not offer `term.submit`: a Windows Host does not offer it yet.
//!
//! The fake agent is this test binary run as [`helper_console_agent`] (`claude.cmd` and
//! `codex.cmd` on the Daemon's PATH): it opens the console itself, sets its input mode as a
//! real agent's runtime would, draws the `xshell-core` prompt fixtures, and logs what it
//! reads to its working directory.

mod win;

use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// What [`try_outcome`] gives a reply that is still queued after the wait, and was taken
/// back: nothing was typed (before Lesani/xshell#106 the Daemon refused such a reply as not
/// ready).
const STILL_QUEUED: &str = "still queued; cancelled";
use win::*;
use xshell_core::agent_status::HookAgent;
use xshell_core::launch::LaunchSpec;
use xshell_core::prompt::{
    composer, composer_images_on, composer_on, composer_text_on, extract, ScreenModel,
};
use xshell_protocol::msg::{
    AgentStatus, ClientMsg, ReplyState, ReplyStatusEntry, ReturnReason, ServerMsg, SubmitAccepted,
    SUBMIT_MAX_BYTES, SUBMIT_NEEDS_YOU, SUBMIT_NO_VT_INPUT, SUBMIT_STUCK, SUBMIT_UNCONFIRMED,
    SUBMIT_UNSUPPORTED,
};

/// A reply sent (`term.submit`), its admission answer not read yet.
struct SentReply {
    req: u64,
    terminal: Uuid,
    reply: Uuid,
    admitted: Option<Result<ReplyState, String>>,
}

fn send_reply(c: &mut Client, msg: ClientMsg) -> SentReply {
    let ClientMsg::TermSubmit {
        terminal, reply, ..
    } = &msg
    else {
        panic!("not a reply")
    };
    let (terminal, reply) = (*terminal, *reply);
    SentReply {
        req: c.send_req(&msg),
        terminal,
        reply,
        admitted: None,
    }
}

/// A final state as `term.submit` answered before replies were queued (#106).
fn legacy(s: ReplyState) -> Result<Value, String> {
    match s {
        ReplyState::Sent => Ok(Value::Null),
        ReplyState::Unconfirmed => Err(SUBMIT_UNCONFIRMED.into()),
        ReplyState::Returned { reason } => Err(match reason {
            ReturnReason::NeedsYou => SUBMIT_NEEDS_YOU.into(),
            ReturnReason::Ended => "terminal has exited".into(),
            ReturnReason::Stuck => SUBMIT_STUCK.into(),
            ReturnReason::NoVtInput => SUBMIT_NO_VT_INPUT.into(),
            r => format!("returned {r:?}"),
        }),
        s => panic!("not final: {s:?}"),
    }
}

/// The reply's outcome if it has one within `within` (as [`legacy`]): its admission's
/// refusal, or its final state (`term.submit-status`, polled). `None` while it waits.
fn try_outcome(
    c: &mut Client,
    r: &mut SentReply,
    within: Duration,
) -> Option<Result<Value, String>> {
    let deadline = Instant::now() + within;
    if r.admitted.is_none() {
        let a = c.try_res(r.req, within)?;
        r.admitted = Some(a.map(|v| serde_json::from_value::<SubmitAccepted>(v).unwrap().state));
    }
    if let Some(Err(e)) = &r.admitted {
        return Some(Err(e.clone()));
    }
    loop {
        let v = c
            .request(&ClientMsg::TermSubmitStatus {
                terminal: r.terminal,
                replies: vec![r.reply],
            })
            .unwrap();
        let mut list: Vec<ReplyStatusEntry> = serde_json::from_value(v).unwrap();
        let s = list.remove(0).state;
        if s.is_final() {
            return Some(legacy(s));
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(ms(20));
    }
}

/// [`try_outcome`] within `within`; a reply still waiting then is taken back
/// ([`STILL_QUEUED`]) unless it is being typed, whose outcome is then awaited.
fn outcome_or_cancel(c: &mut Client, mut r: SentReply, within: Duration) -> Result<Value, String> {
    if let Some(o) = try_outcome(c, &mut r, within) {
        return o;
    }
    let deadline = Instant::now() + T;
    loop {
        let v = c
            .request(&ClientMsg::TermSubmitCancel {
                terminal: r.terminal,
                reply: r.reply,
            })
            .unwrap();
        match serde_json::from_value::<SubmitAccepted>(v).unwrap().state {
            ReplyState::Returned {
                reason: ReturnReason::Cancelled,
            } => return Err(STILL_QUEUED.into()),
            s if s.is_final() => return legacy(s),
            _ => {}
        }
        assert!(Instant::now() < deadline, "never cancelled");
        std::thread::sleep(ms(20));
    }
}

const START: &[u8] = b"\x1b[200~";
const END: &[u8] = b"\x1b[201~";

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// The `xshell-core` prompt fixtures.
fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../core/tests/fixtures/prompts")
}

fn fixture(name: &str) -> PathBuf {
    let p = fixtures().join(format!("{name}.raw"));
    assert!(p.exists(), "{}", p.display());
    p
}

fn fixture_meta(name: &str) -> Value {
    serde_json::from_slice(&fs::read(fixtures().join(format!("{name}.json"))).unwrap()).unwrap()
}

/// The bytes a reply of `text` is typed as.
fn typed(text: &str) -> Vec<u8> {
    [START, text.as_bytes(), END, b"\r"].concat()
}

// ── The console fake agent ────────────────────────────────────────────────

/// Not a test unless `XSHELLD_WIN_FAKE` is set (`vt`, `vtw`, `vtw-records` or `records`):
/// then it is a fake agent on its console (see [`console`]).
#[test]
fn helper_console_agent() {
    let Ok(mode) = std::env::var("XSHELLD_WIN_FAKE") else {
        return;
    };
    console::run(&mode);
}

/// The input stream as an agent with bracketed paste reads it: pastes, typed keys, and an
/// Enter outside a paste submits what was typed.
#[derive(Default)]
struct Parse {
    buf: Vec<u8>,
    pos: usize,
    in_paste: bool,
    draft: Vec<u8>,
    submits: Vec<String>,
    starts: usize,
    ends: usize,
}

impl Parse {
    fn feed(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
        loop {
            let rest = &self.buf[self.pos..];
            if rest.is_empty() {
                return;
            }
            if rest.starts_with(START) {
                (self.in_paste, self.pos, self.starts) = (true, self.pos + 6, self.starts + 1);
                continue;
            }
            if rest.starts_with(END) {
                (self.in_paste, self.pos, self.ends) = (false, self.pos + 6, self.ends + 1);
                continue;
            }
            if START.starts_with(rest) || END.starts_with(rest) {
                return; // the rest of a marker is still to come
            }
            self.pos += 1;
            match rest[0] {
                b'\r' if !self.in_paste => {
                    let s = String::from_utf8_lossy(&std::mem::take(&mut self.draft)).into_owned();
                    self.submits.push(s);
                }
                b => self.draft.push(b),
            }
        }
    }
}

/// The fake agent. In its working directory it writes `modes.json` (the console modes it
/// set, then `started`), `terminal.id`, and what it reads: `input.bin` and `reads.log` (one
/// line per read, its length) for a VT reader, `records.jsonl` (key events) and
/// `events.jsonl` (other records) for a records reader, `submits.jsonl` (each Enter outside
/// a paste: what it submits) and `sizes.log` (each change of its window). It runs the control
/// files `ctl.<n>` in order and acknowledges each with `ack.<n>`:
/// - `show <path>`: clear the screen and draw the fixture at `<path>`;
/// - `paste h|l`: bracketed paste on or off (`CSI ? 2004 h|l`);
/// - `stall <ms>`: the next read is followed by a pause of `<ms>`;
/// - `on-end <path>`: draw `<path>` as soon as the end of a paste is read;
/// - `on-end-mode vt|records`: set the input mode as soon as the end of a paste is read;
/// - `mode vt|records`: set the input mode now (`ENABLE_VIRTUAL_TERMINAL_INPUT` on or off);
/// - `flood <ms>`: set the window title, two long ones in turn, for `<ms>`; `flood.state`
///   says how long the write in progress has been blocked and the longest one was
///   (`<blocked ms> <longest ms> <writes>`, every 20 ms);
/// - `ctrl-break`: Ctrl+Break to every process on the console (the fake ignores it);
/// - `echo on|hold|off`: after each submit, draw the fixture last shown with what it
///   submitted in its composer, then (300 ms later) the composer empty again, as an agent
///   takes a reply. The Daemon types the next reply only after that evidence (#106). `hold`
///   draws the empty composer only once the file `release.echo` exists (and removes it);
///   `echo.log` has a line `full` and `empty` for each draw;
/// - `hold-read`: after its next read the reader waits until the file `release.read`
///   exists; `latch.log` says `held` and `released`;
/// - `echo-paste on|hold|off`: at the end of each paste, draw the fixture last shown with the
///   pasted text in its composer (`echo.log`: `paste`), as both agents show a paste before
///   Enter: the echo the Daemon's settle waits for. `hold` latches that echo: `echo.log`
///   says `paste-held`, and the echo is drawn only once the file `release.paste` exists
///   (which it removes).
///
/// Readers: `vt` (`ReadFile`), `vtw` (`ReadConsoleW`) and `vtw-records` (`ReadConsoleW`,
/// but without VT input until `mode vt`) take VT input; `records` reads key events.
mod console {
    use super::Parse;
    use serde_json::json;
    use std::fs;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ReadFile, WriteFile, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::*;

    /// A console handle, shared by the fake's threads.
    #[derive(Clone, Copy)]
    struct H(usize);

    impl H {
        fn raw(self) -> HANDLE {
            self.0 as HANDLE
        }
    }

    fn open(name: &str) -> H {
        let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let h = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        assert!(!h.is_null() && h as isize != -1, "open {name}");
        H(h as usize)
    }

    fn mode(h: H) -> u32 {
        let mut m = 0;
        unsafe { GetConsoleMode(h.raw(), &mut m) };
        m
    }

    fn out(h: H, bytes: &[u8]) {
        let mut done = 0;
        while done < bytes.len() {
            let mut n = 0u32;
            let ok = unsafe {
                WriteFile(
                    h.raw(),
                    bytes[done..].as_ptr(),
                    (bytes.len() - done) as u32,
                    &mut n,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                std::process::exit(0);
            }
            done += n as usize;
        }
    }

    fn append(dir: &Path, name: &str, bytes: &[u8]) {
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(name))
            .unwrap();
        f.write_all(bytes).unwrap();
    }

    fn show(h: H, path: &Path) {
        let mut frame = b"\x1b[H\x1b[2J".to_vec();
        frame.extend_from_slice(&fs::read(path).unwrap());
        out(h, &frame);
    }

    struct Shared {
        dir: PathBuf,
        conin: H,
        conout: H,
        stall: AtomicU64,
        on_end: Mutex<Option<PathBuf>>,
        on_end_mode: Mutex<Option<bool>>,
        /// The fixture last drawn by `show`, and whether submits are echoed (`echo`).
        shown: Mutex<Option<PathBuf>>,
        /// 0 off, 1 on, 2 hold.
        echo: std::sync::atomic::AtomicU8,
        hold_read: std::sync::atomic::AtomicBool,
        /// `echo-paste`: each paste's end draws the fixture last shown with the pasted text
        /// in its composer, as a real agent shows a paste before Enter. 0 off, 1 on, 2 hold.
        echo_paste: std::sync::atomic::AtomicU8,
    }

    /// Wait until `dir/name` exists, then remove it.
    fn released(dir: &Path, name: &str) {
        let path = dir.join(name);
        while !path.exists() {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = fs::remove_file(path);
    }

    /// Fixture `raw` (a composer) with `input` in its composer: Claude Code's prompt line,
    /// Codex's placeholder replaced. A long or multi-line input shows as a collapsed paste,
    /// as both agents show one.
    fn with_input(raw: &str, input: &str) -> String {
        let lines = input.matches('\n').count();
        let input = if lines > 0 || input.chars().count() > 60 {
            format!("[Pasted text #1 +{lines} lines]")
        } else {
            input.to_string()
        };
        let placeholder = "\x1b[2mAsk Codex to do anything\x1b[0m";
        if raw.contains(placeholder) {
            if input.is_empty() {
                return raw.to_string();
            }
            return raw.replace(placeholder, &input);
        }
        raw.replace("\u{276f} \r\n", &format!("\u{276f} {input}\r\n"))
    }

    /// `echo`: the agent takes `submitted` (see the control).
    fn echo(sh: &Shared, submitted: &str) {
        let mode = sh.echo.load(Ordering::SeqCst);
        if mode == 0 {
            return;
        }
        let Some(path) = sh.shown.lock().unwrap().clone() else {
            return;
        };
        let raw = String::from_utf8(fs::read(&path).unwrap()).unwrap();
        let (full, empty) = (with_input(&raw, submitted), with_input(&raw, ""));
        let (conout, dir) = (sh.conout, sh.dir.clone());
        // Each frame in one write, as the real agents draw (synchronized output): a reply's
        // admission never sees the cleared screen between two writes (A1).
        let frame = |s: &str| format!("\x1b[H\x1b[2J{s}").into_bytes();
        std::thread::spawn(move || {
            out(conout, &frame(&full));
            append(&dir, "echo.log", b"full\n");
            std::thread::sleep(Duration::from_millis(300));
            if mode == 2 {
                released(&dir, "release.echo");
            }
            out(conout, &frame(&empty));
            append(&dir, "echo.log", b"empty\n");
        });
    }

    unsafe extern "system" fn ignore_ctrl(kind: u32) -> windows_sys::core::BOOL {
        (kind == CTRL_C_EVENT || kind == CTRL_BREAK_EVENT) as windows_sys::core::BOOL
    }

    /// Set (`vt`) or clear the input's VT bit; the mode it has then.
    fn set_vt(conin: H, vt: bool) -> u32 {
        let m = mode(conin);
        let want = if vt {
            m | ENABLE_VIRTUAL_TERMINAL_INPUT
        } else {
            m & !ENABLE_VIRTUAL_TERMINAL_INPUT
        };
        unsafe { SetConsoleMode(conin.raw(), want) };
        mode(conin)
    }

    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    pub fn run(mode_name: &str) -> ! {
        let dir = std::env::current_dir().unwrap();
        let (conin, conout) = (open("CONIN$"), open("CONOUT$"));
        unsafe { SetConsoleCtrlHandler(Some(ignore_ctrl), 1) };
        let vt = matches!(mode_name, "vt" | "vtw");
        unsafe {
            SetConsoleOutputCP(65001);
            SetConsoleMode(
                conout.raw(),
                mode(conout) | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING,
            );
            let raw =
                mode(conin) & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT);
            let want = if vt {
                raw | ENABLE_VIRTUAL_TERMINAL_INPUT
            } else {
                (raw & !ENABLE_VIRTUAL_TERMINAL_INPUT) | ENABLE_WINDOW_INPUT
            };
            SetConsoleMode(conin.raw(), want);
            if vt {
                SetConsoleCP(65001);
            }
        }
        let got = mode(conin);
        let modes = json!({
            "pid": std::process::id(),
            "reader": mode_name,
            "input": got,
            "output": mode(conout),
            "vtInput": got & ENABLE_VIRTUAL_TERMINAL_INPUT != 0,
            "lineInput": got & ENABLE_LINE_INPUT != 0,
            "processedInput": got & ENABLE_PROCESSED_INPUT != 0,
            "inputCodePage": unsafe { GetConsoleCP() },
            "outputCodePage": unsafe { GetConsoleOutputCP() },
        });
        fs::write(dir.join("modes.json"), modes.to_string()).unwrap();
        fs::write(
            dir.join("terminal.id"),
            std::env::var("XSHELL_TERMINAL_ID").unwrap_or_default(),
        )
        .unwrap();
        let sh = Arc::new(Shared {
            dir: dir.clone(),
            conin,
            conout,
            stall: AtomicU64::new(0),
            on_end: Mutex::new(None),
            on_end_mode: Mutex::new(None),
            shown: Mutex::new(None),
            echo: std::sync::atomic::AtomicU8::new(0),
            hold_read: std::sync::atomic::AtomicBool::new(false),
            echo_paste: std::sync::atomic::AtomicU8::new(0),
        });
        {
            let sh = sh.clone();
            match mode_name {
                "vt" => std::thread::spawn(move || read_vt(conin, &sh)),
                "vtw" | "vtw-records" => std::thread::spawn(move || read_vtw(conin, &sh)),
                _ => std::thread::spawn(move || read_records(conin, &sh)),
            };
        }
        {
            let sh = sh.clone();
            std::thread::spawn(move || watch_size(&sh));
        }
        fs::write(dir.join("started"), "").unwrap();
        let mut n = 0;
        loop {
            let ctl = dir.join(format!("ctl.{n}"));
            let Ok(line) = fs::read_to_string(&ctl) else {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            };
            let line = line.trim();
            let (cmd, arg) = line.split_once(' ').unwrap_or((line, ""));
            match cmd {
                // The agent ends (its console goes with it).
                "exit" => {
                    fs::write(dir.join(format!("ack.{n}")), "").unwrap();
                    std::process::exit(0);
                }
                "show" => {
                    show(conout, Path::new(arg));
                    *sh.shown.lock().unwrap() = Some(PathBuf::from(arg));
                }
                "echo" => sh.echo.store(
                    match arg {
                        "on" => 1,
                        "hold" => 2,
                        _ => 0,
                    },
                    Ordering::SeqCst,
                ),
                "hold-read" => sh.hold_read.store(true, Ordering::SeqCst),
                "echo-paste" => sh.echo_paste.store(
                    match arg {
                        "on" => 1,
                        "hold" => 2,
                        _ => 0,
                    },
                    Ordering::SeqCst,
                ),
                "paste" => out(conout, format!("\x1b[?2004{arg}").as_bytes()),
                "stall" => sh.stall.store(arg.parse().unwrap(), Ordering::SeqCst),
                "on-end" => *sh.on_end.lock().unwrap() = Some(PathBuf::from(arg)),
                "on-end-mode" => *sh.on_end_mode.lock().unwrap() = Some(arg == "vt"),
                "mode" => {
                    let m = set_vt(conin, arg == "vt");
                    append(&dir, "modes.log", format!("{m}\n").as_bytes());
                }
                "ctrl-break" => {
                    let ok = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, 0) };
                    append(&dir, "ctrl.log", format!("sent {ok}\n").as_bytes());
                }
                "flood" => {
                    // Output that never changes the screen: window titles, in turn.
                    let until = Instant::now() + Duration::from_millis(arg.parse().unwrap());
                    // When the write in progress started (Unix ms, 0: none), the longest
                    // write, and how many were made.
                    let since = Arc::new(AtomicU64::new(0));
                    let longest = Arc::new(AtomicU64::new(0));
                    let writes = Arc::new(AtomicU64::new(0));
                    let (s2, l2, w2) = (since.clone(), longest.clone(), writes.clone());
                    std::thread::spawn(move || {
                        let title = |c: char| format!("\x1b]0;{}\x07", c.to_string().repeat(400));
                        let (a, b) = (title('a'), title('b'));
                        while Instant::now() < until {
                            for t in [&a, &b] {
                                let t0 = now_ms();
                                s2.store(t0, Ordering::SeqCst);
                                out(conout, t.as_bytes());
                                s2.store(0, Ordering::SeqCst);
                                l2.fetch_max(now_ms() - t0, Ordering::SeqCst);
                                w2.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                    });
                    let dir = dir.clone();
                    std::thread::spawn(move || loop {
                        let t0 = since.load(Ordering::SeqCst);
                        let blocked = if t0 == 0 {
                            0
                        } else {
                            now_ms().saturating_sub(t0)
                        };
                        let line = format!(
                            "{blocked} {} {}",
                            longest.load(Ordering::SeqCst),
                            writes.load(Ordering::SeqCst)
                        );
                        let tmp = dir.join(".flood.state");
                        if fs::write(&tmp, line).is_ok() {
                            let _ = fs::rename(&tmp, dir.join("flood.state"));
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    });
                }
                _ => panic!("unknown control {line:?}"),
            }
            fs::write(dir.join(format!("ack.{n}")), "").unwrap();
            n += 1;
        }
    }

    fn after_read(sh: &Shared, parse: &mut Parse, ends_before: usize) {
        let echo_paste = sh.echo_paste.load(Ordering::SeqCst);
        if parse.ends > ends_before && echo_paste != 0 {
            let shown = sh.shown.lock().unwrap().clone();
            if let Some(path) = shown {
                let raw = String::from_utf8(fs::read(&path).unwrap()).unwrap();
                let pasted = String::from_utf8_lossy(&parse.draft).into_owned();
                let frame = format!("\x1b[H\x1b[2J{}", with_input(&raw, &pasted));
                let (conout, dir) = (sh.conout, sh.dir.clone());
                let draw = move || {
                    out(conout, frame.as_bytes());
                    append(&dir, "echo.log", b"paste\n");
                };
                if echo_paste == 2 {
                    // Latched: drawn later, the reader goes on reading meanwhile.
                    append(&sh.dir, "echo.log", b"paste-held\n");
                    let dir = sh.dir.clone();
                    std::thread::spawn(move || {
                        released(&dir, "release.paste");
                        draw();
                    });
                } else {
                    draw();
                }
            }
        }
        if parse.ends > ends_before {
            if let Some(vt) = sh.on_end_mode.lock().unwrap().take() {
                let m = set_vt(sh.conin, vt);
                append(&sh.dir, "on-end.log", format!("mode {m}\n").as_bytes());
            }
            if let Some(p) = sh.on_end.lock().unwrap().take() {
                show(sh.conout, &p);
                append(&sh.dir, "on-end.log", b"shown\n");
            }
        }
        for s in parse.submits.drain(..) {
            append(
                &sh.dir,
                "submits.jsonl",
                format!("{}\n", json!(s)).as_bytes(),
            );
            echo(sh, &s);
        }
        let stall = sh.stall.swap(0, Ordering::SeqCst);
        if stall > 0 {
            std::thread::sleep(Duration::from_millis(stall));
        }
        if sh.hold_read.swap(false, Ordering::SeqCst) {
            append(&sh.dir, "latch.log", b"held\n");
            released(&sh.dir, "release.read");
            append(&sh.dir, "latch.log", b"released\n");
        }
    }

    fn read_vt(conin: H, sh: &Shared) {
        let mut parse = Parse::default();
        let mut buf = vec![0u8; 4096];
        loop {
            let mut n = 0u32;
            let ok = unsafe {
                ReadFile(
                    conin.raw(),
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    &mut n,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                std::process::exit(0);
            }
            let got = &buf[..n as usize];
            append(&sh.dir, "input.bin", got);
            append(&sh.dir, "reads.log", format!("{n}\n").as_bytes());
            let ends = parse.ends;
            parse.feed(got);
            after_read(sh, &mut parse, ends);
        }
    }

    /// A VT reader as the W console API reads it (UTF-16, a character never cut by a code
    /// page): what it reads is logged as UTF-8.
    fn read_vtw(conin: H, sh: &Shared) {
        let mut parse = Parse::default();
        let mut buf = vec![0u16; 2048];
        let mut high: Option<u16> = None;
        loop {
            let mut n = 0u32;
            let ok = unsafe {
                ReadConsoleW(
                    conin.raw(),
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut n,
                    std::ptr::null(),
                )
            };
            if ok == 0 {
                std::process::exit(0);
            }
            let mut units: Vec<u16> = high.take().into_iter().collect();
            units.extend_from_slice(&buf[..n as usize]);
            if units.last().is_some_and(|u| (0xD800..0xDC00).contains(u)) {
                high = units.pop();
            }
            let got = String::from_utf16_lossy(&units).into_bytes();
            append(&sh.dir, "input.bin", &got);
            append(&sh.dir, "reads.log", format!("{}\n", got.len()).as_bytes());
            let ends = parse.ends;
            parse.feed(&got);
            after_read(sh, &mut parse, ends);
        }
    }

    fn read_records(conin: H, sh: &Shared) {
        let mut parse = Parse::default();
        let mut recs = vec![INPUT_RECORD::default(); 64];
        loop {
            let mut n = 0u32;
            if unsafe { ReadConsoleInputW(conin.raw(), recs.as_mut_ptr(), 64, &mut n) } == 0 {
                std::process::exit(0);
            }
            let ends = parse.ends;
            for r in &recs[..n as usize] {
                if u32::from(r.EventType) == KEY_EVENT {
                    let k = unsafe { r.Event.KeyEvent };
                    let ch = unsafe { k.uChar.UnicodeChar };
                    let line = json!({
                        "down": k.bKeyDown != 0,
                        "vk": k.wVirtualKeyCode,
                        "sc": k.wVirtualScanCode,
                        "ch": ch,
                        "state": k.dwControlKeyState,
                        "repeat": k.wRepeatCount,
                    });
                    append(&sh.dir, "records.jsonl", format!("{line}\n").as_bytes());
                    if k.bKeyDown != 0 && ch != 0 {
                        let s = String::from_utf16_lossy(&[ch]);
                        parse.feed(s.as_bytes());
                    }
                } else {
                    let line = json!({ "type": r.EventType });
                    append(&sh.dir, "events.jsonl", format!("{line}\n").as_bytes());
                }
            }
            after_read(sh, &mut parse, ends);
        }
    }

    fn watch_size(sh: &Shared) {
        let size = || {
            let mut i = CONSOLE_SCREEN_BUFFER_INFO::default();
            unsafe { GetConsoleScreenBufferInfo(sh.conout.raw(), &mut i) };
            let w = i.srWindow;
            (w.Right - w.Left + 1, w.Bottom - w.Top + 1)
        };
        let now_file = |s: (i16, i16)| {
            let tmp = sh.dir.join(".size");
            fs::write(&tmp, format!("{} {}", s.0, s.1)).unwrap();
            fs::rename(&tmp, sh.dir.join("size")).unwrap();
        };
        let mut last = size();
        now_file(last);
        loop {
            std::thread::sleep(Duration::from_millis(50));
            let now = size();
            if now != last {
                now_file(now);
                append(
                    &sh.dir,
                    "sizes.log",
                    format!("{} {}\n", now.0, now.1).as_bytes(),
                );
                last = now;
            }
        }
    }
}

// ── The harness ───────────────────────────────────────────────────────────

/// One fake agent Terminal: its working directory, where the fake logs.
struct Fake {
    t: Uuid,
    /// The Terminal's process: the launcher (`xshelld job-exec`) the fake runs under.
    pid: u32,
    dir: PathBuf,
    /// The fake's window when it started, and how long it took to reach the Terminal's size
    /// (`None`: it never did, within the wait).
    startup: (String, Option<Duration>),
}

impl Fake {
    fn file(&self, name: &str) -> Vec<u8> {
        fs::read(self.dir.join(name)).unwrap_or_default()
    }

    fn input(&self) -> Vec<u8> {
        self.file("input.bin")
    }

    /// Where the fake's reads of its input started.
    fn read_starts(&self) -> Vec<usize> {
        let mut at = 0;
        String::from_utf8(self.file("reads.log"))
            .unwrap()
            .lines()
            .map(|l| {
                let start = at;
                at += l.parse::<usize>().unwrap();
                start
            })
            .collect()
    }

    fn lines(&self, name: &str) -> Vec<Value> {
        String::from_utf8(self.file(name))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn submits(&self) -> Vec<String> {
        self.lines("submits.jsonl")
            .into_iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    }

    /// The fake's window now, `cols rows`.
    fn size(&self) -> String {
        String::from_utf8(self.file("size")).unwrap()
    }

    fn modes(&self) -> Value {
        serde_json::from_slice(&self.file("modes.json")).unwrap()
    }

    /// Run control `line` in the fake and wait until it has.
    fn run(&self, line: &str) {
        let n = (0..)
            .find(|n| !self.dir.join(format!("ctl.{n}")).exists())
            .unwrap();
        let tmp = self.dir.join(format!(".ctl.{n}"));
        fs::write(&tmp, line).unwrap();
        fs::rename(&tmp, self.dir.join(format!("ctl.{n}"))).unwrap();
        assert!(
            wait_until(T, || self.dir.join(format!("ack.{n}")).exists()),
            "{line:?} not run"
        );
    }

    /// Wait until the fake read at least `n` bytes, then a while for more.
    fn wait_input(&self, n: usize) -> Vec<u8> {
        wait_until(T, || self.input().len() >= n);
        std::thread::sleep(ms(500));
        self.input()
    }

    fn wait_submits(&self, n: usize) -> Vec<String> {
        wait_until(T, || self.submits().len() >= n);
        std::thread::sleep(ms(300));
        self.submits()
    }
}

/// A Daemon that takes replies (the test hook) with the console fake as `claude` and
/// `codex`, reading as `reader` (`vt` or `records`), and a Desktop connection to it.
struct Probe {
    h: TestHome,
    d: Daemon,
    c: Client,
    n: usize,
    /// The Daemon's trace of readings and writes (`XSHELLD_TEST_SUBMIT_TRACE`).
    trace: PathBuf,
    /// While this file exists the Daemon does not read Terminal output
    /// (`XSHELLD_TEST_DRAIN_PAUSE`).
    pause: PathBuf,
}

impl Probe {
    fn new(reader: &str, env: &[(&str, &str)]) -> Probe {
        let h = TestHome::new();
        let exe = std::env::current_exe().unwrap();
        for agent in ["claude", "codex"] {
            h.script(
                agent,
                &format!(
                    "set XSHELLD_WIN_FAKE={reader}\n\"{}\" --exact helper_console_agent --nocapture --test-threads=1 >NUL 2>&1",
                    exe.display()
                ),
            );
        }
        Self::with(h, env)
    }

    fn with(h: TestHome, env: &[(&str, &str)]) -> Probe {
        let trace = h.dir.path().join("trace.log");
        let pause = h.dir.path().join("pause");
        let (ts, ps) = (
            trace.to_string_lossy().into_owned(),
            pause.to_string_lossy().into_owned(),
        );
        // The console fake is this test executable: the reader a write needs attached (B2),
        // unless the test names another (Node, the real Claude Code).
        let fake_exe = std::env::current_exe()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut all = vec![
            ("XSHELLD_TEST_SUBMIT", "1"),
            ("XSHELLD_TEST_SUBMIT_SETTLE", "off"),
            ("XSHELLD_TEST_SUBMIT_TRACE", ts.as_str()),
            ("XSHELLD_TEST_DRAIN_PAUSE", ps.as_str()),
        ];
        if !env.iter().any(|(k, _)| *k == "XSHELLD_TEST_READER_IMAGE") {
            all.push(("XSHELLD_TEST_READER_IMAGE", fake_exe.as_str()));
        }
        all.extend_from_slice(env);
        let d = Daemon::start_with(&h, &all);
        // The probes' replies come through the test hook (`XSHELLD_TEST_SUBMIT`), whatever
        // this build offers: the offer is `windows.rs`'s to check (A5).
        let mut c = Client::connect(&h.pipe);
        c.hello();
        Probe {
            h,
            d,
            c,
            n: 0,
            trace,
            pause,
        }
    }

    /// The trace's lines, each without its time stamp.
    fn trace(&self) -> Vec<String> {
        fs::read_to_string(&self.trace)
            .unwrap_or_default()
            .lines()
            .map(|l| l.split_once(' ').map_or(l, |(_, r)| r).to_string())
            .collect()
    }

    /// The trace's readings of the input mode.
    fn readings(&self) -> Vec<Reading> {
        self.trace()
            .iter()
            .filter_map(|l| Reading::parse(l))
            .collect()
    }

    /// The Daemon's pid and pause file, for [`in_child`]'s parent.
    fn note_for_parent(&self) {
        child_note("daemon.pid", &self.d.pid().to_string());
        child_note("pause.path", &self.pause.to_string_lossy());
    }

    /// Open `agent` (direct, as the Desktop does) at `cols` x `rows` and wait for the fake.
    fn open(&mut self, agent: &str, cols: u16, rows: u16) -> Fake {
        self.open_in(agent, cols, rows, None)
    }

    /// [`Self::open`], in agent session `session` (a Relaunch resumes it).
    fn open_in(&mut self, agent: &str, cols: u16, rows: u16, session: Option<String>) -> Fake {
        self.n += 1;
        let dir = self.h.project(&format!("p{}", self.n));
        let spec = LaunchSpec {
            agent: (agent != "claude").then(|| agent.to_string()),
            session_id: session,
            ..claude_spec(&dir)
        };
        let t = Uuid::new_v4();
        let pid = self.c.open_sized(t, spec, cols, rows);
        self.c.attach(t);
        assert!(
            wait_until(T, || dir.join("started").exists()),
            "the fake agent did not start; output {:?}",
            String::from_utf8_lossy(self.c.output(t))
        );
        let mut f = Fake {
            t,
            pid,
            dir,
            startup: (String::new(), None),
        };
        // Measured: the console starts a row short (ConPTY says `CSI 8;rows-1;cols t`) and
        // gets the Terminal's size a moment later. A fixture drawn for the full size must
        // wait for it.
        f.startup.0 = f.size();
        let t0 = Instant::now();
        let want = format!("{cols} {rows}");
        f.startup.1 =
            wait_until(Duration::from_secs(10), || f.size() == want).then(|| t0.elapsed());
        // ConPTY renders the new size a frame or more after the console has it.
        self.c.settle(t, ms(500));
        f
    }

    /// Show fixture `name` (bracketed paste `h`, `l` or unchanged) and wait until the
    /// Daemon's output of it settles. The output since the show.
    fn show(&mut self, f: &Fake, name: &str, paste: Option<char>) -> Vec<u8> {
        let mark = self.c.output(f.t).len();
        f.run(&format!("show {}", fixture(name).display()));
        if let Some(m) = paste {
            f.run(&format!("paste {m}"));
        }
        self.c.settle(f.t, ms(700));
        self.c.output(f.t)[mark..].to_vec()
    }

    /// A fake showing its composer (bracketed paste on) that the Daemon takes replies for.
    fn ready(&mut self, agent: &str) -> Fake {
        let f = self.open(agent, 100, 30);
        let name = format!("{agent}-composer-idle");
        self.show(&f, &name, Some('h'));
        f
    }

    fn submit(&mut self, f: &Fake, text: &str) -> Result<Value, String> {
        self.submit_files(f, text, &[])
    }

    /// The reply's outcome; one still queued after 5 s is cancelled ([`STILL_QUEUED`]).
    fn submit_files(&mut self, f: &Fake, text: &str, files: &[&str]) -> Result<Value, String> {
        let r = send_reply(
            &mut self.c,
            ClientMsg::TermSubmit {
                reply: Uuid::new_v4(),
                handled_completion_id: None,
                terminal: f.t,
                text: text.into(),
                files: files.iter().map(|s| s.to_string()).collect(),
            },
        );
        outcome_or_cancel(&mut self.c, r, Duration::from_secs(5))
    }
}

/// One reading of the input mode in the Daemon's trace (`mode step=… leader=… raw=… vt=…
/// procs=… reader=… ms=…`, or `… error=… ms=…`).
#[derive(Debug, Clone)]
struct Reading {
    step: String,
    leader: Option<u32>,
    raw: Option<u32>,
    vt: Option<bool>,
    procs: Option<u32>,
    /// The pinned reader's process id when it was attached to the console, else 0 (B2).
    reader: Option<u32>,
    error: Option<String>,
    ms: u64,
}

impl Reading {
    fn parse(line: &str) -> Option<Reading> {
        let rest = line.strip_prefix("mode ")?;
        let field = |k: &str| {
            rest.split(' ')
                .find_map(|w| w.strip_prefix(k).and_then(|v| v.strip_prefix('=')))
        };
        let (head, ms) = rest.rsplit_once(" ms=")?;
        Some(Reading {
            step: field("step")?.to_string(),
            leader: field("leader").and_then(|v| v.parse().ok()),
            raw: field("raw")
                .and_then(|v| u32::from_str_radix(v.trim_start_matches("0x"), 16).ok()),
            vt: field("vt").map(|v| v == "1"),
            procs: field("procs").and_then(|v| v.parse().ok()),
            reader: field("reader").and_then(|v| v.parse().ok()),
            error: head.split_once(" error=").map(|(_, e)| e.to_string()),
            ms: ms.parse().ok()?,
        })
    }
}

impl Fake {
    /// The flood's state: how long the write in progress has been blocked, the longest
    /// write, and how many there were (ms, ms, count).
    fn flood(&self) -> (u64, u64, u64) {
        let s = String::from_utf8(self.file("flood.state")).unwrap_or_default();
        let v: Vec<u64> = s.split(' ').filter_map(|w| w.parse().ok()).collect();
        match v[..] {
            [a, b, c] => (a, b, c),
            _ => (0, 0, 0),
        }
    }
}

/// `p50` and `max` of `v`.
fn spread(mut v: Vec<u64>) -> (u64, u64) {
    v.sort_unstable();
    (
        v.get(v.len() / 2).copied().unwrap_or(0),
        v.last().copied().unwrap_or(0),
    )
}

/// Whether `out` turns bracketed paste on (`h`) or off (`l`).
fn shows_mode(out: &[u8], m: char) -> bool {
    find(out, format!("\x1b[?2004{m}").as_bytes()).is_some()
}

// ── W1: where the probes run ──────────────────────────────────────────────

#[test]
fn windows_build_reported() {
    let node = std::process::Command::new("node")
        .arg("--version")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    fact(
        "W1",
        &format!(
            "node={node:?} image={} imageVersion={} conpty=inbox",
            env("ImageOS"),
            env("ImageVersion")
        ),
    );
    assert!(
        windows_build() > 17763,
        "ConPTY needs Windows 10 1809 or later"
    );
}

// ── P1: does the agent's bracketed paste mode reach the Daemon? ───────────

/// P1-i, and a reply delivered (A1): a VT reader's `CSI ? 2004 h` reaches the output, and a
/// reply to it is typed and submitted.
#[test]
fn vt_reader_sees_bracketed_paste_mode() {
    let mut p = Probe::new("vt", &[]);
    let f = p.open("claude", 100, 30);
    let before = p.c.output(f.t).to_vec();
    let out = p.show(&f, "claude-composer-idle", Some('h'));
    let visible = shows_mode(&out, 'h');
    fact(
        "P1",
        &format!(
            "reader=vt visible={visible} beforeShow={} modes={}",
            shows_mode(&before, 'h'),
            f.modes()
        ),
    );
    assert_eq!(f.modes()["vtInput"], true, "{}", f.modes());
    let r = p.submit(&f, "hello from a probe");
    fact("P1", &format!("reader=vt reply={r:?}"));
    assert!(visible, "{}", esc(&out));
    assert_eq!(r, Ok(Value::Null));
    assert_eq!(f.wait_submits(1), ["hello from a probe"]);
}

/// The key events a records reader logged, down strokes only, as `vk:char`.
fn keys_down(f: &Fake) -> Vec<String> {
    f.lines("records.jsonl")
        .iter()
        .filter(|k| k["down"] == true)
        .map(|k| {
            let ch = k["ch"].as_u64().unwrap() as u32;
            let c = char::from_u32(ch).map_or(format!("U+{ch:04X}"), |c| format!("{c:?}"));
            format!("{}:{c}", k["vk"])
        })
        .collect()
}

/// P1-ii, measured against the plan's hypothesis: inbox ConPTY passes a records reader's
/// `CSI ? 2004 h` through too (builds 20348 and 26100), so bracketed paste mode does not
/// tell the Daemon that the agent reads VT input. Such an agent gets the reply as key
/// events, the paste markers dropped, and Enter. The keys of a multi-line reply are a fact
/// (how its newline arrives decides whether it submits early).
#[test]
fn records_reader_sees_bracketed_paste_mode_too() {
    // Measured without the input-mode gate, which refuses this reader (M2).
    let mut p = Probe::new("records", &[("XSHELLD_TEST_CONSOLE_MODE", "off")]);
    let f = p.open("claude", 100, 30);
    let out = p.show(&f, "claude-composer-idle", Some('h'));
    f.run("echo on");
    let visible = shows_mode(&out, 'h');
    fact(
        "P1",
        &format!("reader=records visible={visible} modes={}", f.modes()),
    );
    assert_eq!(f.modes()["vtInput"], false, "{}", f.modes());
    let r = p.submit(&f, "one line");
    wait_until(T, || keys_down(&f).len() > "one line".len());
    std::thread::sleep(ms(500));
    let one = keys_down(&f);
    fact("P1", &format!("reader=records reply={r:?} keys={one:?}"));
    let n = f.lines("records.jsonl").len();
    let r2 = p.submit(&f, "line one\nline two");
    wait_until(T, || f.lines("records.jsonl").len() > n);
    std::thread::sleep(ms(800));
    let two = keys_down(&f)[one.len()..].to_vec();
    fact(
        "P1",
        &format!(
            "reader=records multiline reply={r2:?} keys={two:?} submits={:?}",
            f.submits()
        ),
    );
    // Measured identically on builds 20348 and 26100 (CI run 38077981441).
    assert!(visible, "{}", esc(&out));
    assert_eq!(r, Ok(Value::Null));
    let key = |vk: u16, c: char| format!("{vk}:{c:?}");
    let word = |s: &str| {
        s.chars()
            .map(|c| key(c.to_ascii_uppercase() as u16, c))
            .collect::<Vec<_>>()
    };
    // The markers are dropped; the text comes as keys, then Enter.
    assert_eq!(one, [word("one line"), vec![key(13, '\r')]].concat());
    // A newline is Ctrl held with Enter (`ch` LF): not the Enter that submits.
    assert_eq!(r2, Ok(Value::Null));
    assert_eq!(
        two,
        [
            word("line one"),
            vec![key(17, '\0'), key(13, '\n')],
            word("line two"),
            vec![key(13, '\r')]
        ]
        .concat()
    );
    assert_eq!(f.submits(), ["one line", "line one\nline two"]);
}

/// P1-iii, an invariant and not a mode: a Node raw-mode reader (as Claude Code's runtime
/// reads) either never shows bracketed paste mode and gets nothing, or gets the reply
/// verbatim and submits it once.
#[test]
fn node_reader_is_safe() {
    let node = std::process::Command::new("node")
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success());
    let Some(node) = node else {
        fact("P1", "reader=node skipped=no-node");
        return;
    };
    let version = String::from_utf8_lossy(&node.stdout).trim().to_string();
    let h = TestHome::new();
    let js = h.bin_dir().join("fake_agent.js");
    fs::write(&js, include_str!("win/fake_agent.js")).unwrap();
    h.script(
        "claude",
        &format!(
            "set FAKE_FIXTURE={}\nnode \"{}\"",
            fixture("claude-composer-idle").display(),
            js.display()
        ),
    );
    // The reader here is Node (B2: the executable a write needs attached).
    let mut p = Probe::with(h, &[("XSHELLD_TEST_READER_IMAGE", "node.exe")]);
    let f = p.open("claude", 100, 30);
    p.c.settle(f.t, ms(1500));
    let visible = shows_mode(p.c.output(f.t), 'h');
    let text = "node line one\nline two é 🚀\tend";
    let r = p.submit(&f, text);
    let input = f.wait_input(if r.is_ok() { typed(text).len() } else { 1 });
    let submits = f.submits();
    let readings = p.readings();
    fact(
        "P1",
        &format!(
            "reader=node node={version} visible={visible} reply={r:?} modes={} input={} submits={submits:?} reads={:?} errors={:?}",
            String::from_utf8_lossy(&f.file("modes.json")),
            esc(&input),
            String::from_utf8_lossy(&f.file("reads.log")),
            String::from_utf8_lossy(&f.file("errors.log")),
        ),
    );
    // M7: the input mode Node's raw mode gives its console, as the gate read it.
    fact(
        "M7",
        &format!(
            "reader=node node={version} reply={r:?} modes={:?}",
            readings
                .iter()
                .map(|r| format!(
                    "{}:{:?}:{:?}",
                    r.step,
                    r.raw.map(|m| format!("{m:#06x}")),
                    r.vt
                ))
                .collect::<Vec<_>>()
        ),
    );
    // Replied exactly when the gate read VT input, before the paste and before Enter.
    let vt = |step: &str| {
        readings
            .iter()
            .filter(|x| x.step == step)
            .all(|x| x.vt == Some(true))
    };
    match r {
        Err(e) if e == SUBMIT_NO_VT_INPUT => {
            assert!(readings.iter().any(|x| x.vt != Some(true)), "{readings:?}");
            assert!(input.is_empty(), "{}", esc(&input));
        }
        Err(e) => {
            assert_eq!(e, STILL_QUEUED);
            assert!(input.is_empty(), "{}", esc(&input));
        }
        Ok(_) => {
            assert!(visible);
            assert!(
                vt("Paste") && vt("Enter") && readings.len() >= 2,
                "{readings:?}"
            );
            // Measured with Node 24.21 (libuv 1.52.1) on 20348 and 26100: raw mode gives
            // its console VT input (mode 0x0208).
            assert!(
                readings.iter().all(|r| r.raw == Some(0x0208)),
                "{readings:?}"
            );
            assert_eq!(esc(&input), esc(&typed(text)));
            assert_eq!(submits, [text]);
        }
    }
}

// ── P2, P3, P4: what a VT reader gets ─────────────────────────────────────

/// P3: an agent that turns bracketed paste off is refused again.
#[test]
fn bracketed_paste_off_propagates() {
    let mut p = Probe::new("vt", &[]);
    let f = p.ready("claude");
    let mark = p.c.output(f.t).len();
    f.run("paste l");
    p.c.settle(f.t, ms(700));
    let off = shows_mode(&p.c.output(f.t)[mark..], 'l');
    let r = p.submit(&f, "not now");
    fact("P3", &format!("reader=vt visible={off} reply={r:?}"));
    assert!(off);
    assert_eq!(r, Err(STILL_QUEUED.into()));
    std::thread::sleep(ms(500));
    assert!(f.input().is_empty(), "{}", esc(&f.input()));
}

/// P2 (#65, criterion A7): a VT reader (the W console API) reads the reply byte for byte
/// and submits it once, with the Daemon settling as for a real agent: Enter goes only after
/// the composer shows the whole paste (the fake draws it, `echo-paste on`). Whether Enter
/// had a read of its own is a FACT only: ConPTY does not guarantee it (F17).
#[test]
fn reply_reaches_vt_reader_verbatim_and_once() {
    let mut p = Probe::new("vtw", &[("XSHELLD_TEST_SUBMIT_SETTLE", "on")]);
    let f = p.ready("claude");
    f.run("echo-paste on");
    let text = "first line\nsecond é 🚀\ttab";
    let r = p.submit(&f, text);
    let want = typed(text);
    let input = f.wait_input(want.len());
    let starts = f.read_starts();
    let own = starts.contains(&(want.len() - 1));
    fact(
        "P2",
        &format!(
            "reader=vtw settle=on reply={r:?} input={} reads={starts:?} enterOwnRead={own} submits={:?}",
            esc(&input),
            f.submits()
        ),
    );
    assert_eq!(r, Ok(Value::Null));
    assert_eq!(esc(&input), esc(&want));
    // Enter came after the composer showed the paste: the fake drew it before the submit.
    assert_eq!(f.file("echo.log"), b"paste\n");
    assert_eq!(f.submits(), [text]);
}

/// P2 for a VT reader of the A console API (`ReadFile` on `CONIN$`, input code page 65001,
/// as the plan's amendment A3 reads): the markers, ASCII text and Enter arrive as written;
/// what conhost makes of other characters on that API is a fact (measured: NULs on 20348,
/// U+FFFD for a surrogate pair on 26100), not the Daemon's to fix.
#[test]
fn reply_reaches_ansi_vt_reader_framed() {
    let mut p = Probe::new("vt", &[]);
    let f = p.ready("claude");
    let text = "first line\nsecond é 🚀\ttab";
    let r = p.submit(&f, text);
    let input = f.wait_input(typed(text).len() - 6);
    fact(
        "P2",
        &format!(
            "reader=vt-ansi reply={r:?} input={} reads={:?} modes={}",
            esc(&input),
            f.read_starts(),
            f.modes()
        ),
    );
    assert_eq!(r, Ok(Value::Null));
    assert!(
        input.starts_with(b"\x1b[200~first line\nsecond "),
        "{}",
        esc(&input)
    );
    assert!(input.ends_with(b"\ttab\x1b[201~\r"), "{}", esc(&input));
    assert_eq!(f.submits().len(), 1);
}

/// Text of `bytes` bytes or a little less, two- to four-byte characters across every
/// 1024-byte border, newlines and tabs among them.
fn long_text(bytes: usize) -> String {
    let mut s = String::new();
    for c in "aé€🚀\n\tb".chars().cycle() {
        if s.len() + c.len_utf8() > bytes {
            break;
        }
        s.push(c);
    }
    s
}

/// P4: a reply of the most bytes a reply has arrives whole and is submitted once.
#[test]
fn max_length_reply_arrives_whole() {
    let mut p = Probe::new("vtw", &[]);
    let f = p.ready("claude");
    let text = long_text(SUBMIT_MAX_BYTES);
    let r = p.submit(&f, &text);
    let want = typed(&text);
    let input = f.wait_input(want.len());
    let whole = input == want;
    let first_diff = input.iter().zip(&want).position(|(a, b)| a != b);
    fact(
        "P4",
        &format!(
            "reader=vtw reply={r:?} bytes={} got={} whole={whole} firstDiff={first_diff:?} reads={} submits={}",
            want.len(),
            input.len(),
            f.read_starts().len(),
            f.submits().len()
        ),
    );
    assert_eq!(r, Ok(Value::Null));
    assert!(whole, "first difference at {first_diff:?}");
    assert_eq!(f.submits(), [text]);
}

// ── The reply rules through ConPTY ────────────────────────────────────────

/// No reply typed while the agent's screen is not its composer (a model picker), though it
/// takes bracketed paste: Claude Code's reply is admitted by its launch and waits (B3; taken
/// back here after 5 s), Codex's is refused at admission (A6). Nothing typed either way.
#[test]
fn refused_without_composer() {
    let mut p = Probe::new("vt", &[]);
    for (agent, name, want) in [
        ("claude", "claude-model-picker", STILL_QUEUED),
        ("codex", "codex-model-picker", SUBMIT_NO_VT_INPUT),
    ] {
        let f = p.open(agent, 100, 30);
        p.show(&f, name, Some('h'));
        assert_eq!(p.submit(&f, "hi"), Err(want.into()), "{name}");
        std::thread::sleep(ms(300));
        assert!(f.input().is_empty(), "{name}: {}", esc(&f.input()));
    }
}

/// No reply while a Permission Prompt shows: Enter would answer it.
#[test]
fn refused_while_prompt_shows() {
    let mut p = Probe::new("vt", &[]);
    for (agent, name, want) in [
        ("claude", "claude-bash-100x30", SUBMIT_NEEDS_YOU),
        // Codex on Windows is refused before its screen counts (A6).
        ("codex", "codex-exec-100x30", SUBMIT_NO_VT_INPUT),
    ] {
        let f = p.open(agent, 100, 30);
        p.show(&f, name, Some('h'));
        assert_eq!(p.submit(&f, "hi"), Err(want.into()), "{name}");
        std::thread::sleep(ms(300));
        assert!(f.input().is_empty(), "{name}: {}", esc(&f.input()));
    }
}

/// A1: Claude Code ends while a reply waits for it (held behind a draft): the reply is
/// returned (`ended`) and nothing is typed.
#[test]
fn reply_waiting_when_the_agent_exits_is_returned_untyped() {
    let mut p = Probe::new("vtw", &[]);
    let f = p.open("claude", 100, 30);
    p.show(&f, "claude-composer-draft", Some('h'));
    let mut r = send_reply(
        &mut p.c,
        ClientMsg::TermSubmit {
            reply: Uuid::new_v4(),
            handled_completion_id: None,
            terminal: f.t,
            text: "while it ends".into(),
            files: vec![],
        },
    );
    // Admitted (Claude Code's composer shows) and waiting (not empty).
    assert_eq!(try_outcome(&mut p.c, &mut r, ms(500)), None);
    assert_eq!(r.admitted, Some(Ok(ReplyState::Queued)));
    f.run("exit");
    let out = try_outcome(&mut p.c, &mut r, Duration::from_secs(10));
    assert_eq!(out, Some(Err("terminal has exited".to_string())));
    assert!(f.input().is_empty(), "{}", esc(&f.input()));
}

/// Writes the Daemon traced (`nowait …`): every write a reply made.
fn writes(p: &Probe) -> usize {
    p.trace().iter().filter(|l| l.starts_with("nowait")).count()
}

/// A Daemon with the console fake as `claude`, run by `cmd.exe` under a script that stays
/// (`ping`, its output nowhere) after the fake ended: a wrapper shell that outlives Claude
/// Code and keeps its console, its last frame and its input mode.
fn wrapper_probe() -> Probe {
    let h = TestHome::new();
    let exe = std::env::current_exe().unwrap();
    h.script(
        "claude",
        &format!(
            "set XSHELLD_WIN_FAKE=vtw\n\"{}\" --exact helper_console_agent --nocapture --test-threads=1 >NUL 2>&1\nping -n 120 127.0.0.1 >NUL",
            exe.display()
        ),
    );
    Probe::with(h, &[])
}

/// B2: the wrapper shell outlives Claude Code, with Claude Code's last frame (its empty
/// composer, bracketed paste on) still on the screen and the console's mode unchanged: the
/// reply is admitted (by the launch) but nothing is written, because no Claude Code process
/// is attached to the console any more; it is returned `no-vt-input`.
#[test]
fn a_wrapper_shell_that_outlives_claude_gets_nothing() {
    let mut p = wrapper_probe();
    let f = p.ready("claude");
    // The agent takes a reply (its composer shows it, then empty): the next may follow.
    f.run("echo on");
    // Alive: a reading counts the reader.
    assert_eq!(p.submit(&f, "while it lives"), Ok(Value::Null));
    assert!(
        p.readings().iter().all(|r| r.reader.is_some_and(|n| n > 0)),
        "{:?}",
        p.readings()
    );
    f.wait_submits(1);
    std::thread::sleep(ms(500));
    let (input, n) = (f.input(), writes(&p));
    let readings = p.readings().len();
    f.run("exit");
    std::thread::sleep(ms(1000));
    let r = p.submit(&f, "after it ended");
    let after: Vec<Reading> = p.readings().into_iter().skip(readings).collect();
    fact(
        "B2",
        &format!(
            "reply={r:?} readings={:?}",
            after
                .iter()
                .map(|r| format!(
                    "{}:{:?}:procs={:?}:reader={:?}",
                    r.step, r.vt, r.procs, r.reader
                ))
                .collect::<Vec<_>>()
        ),
    );
    assert_eq!(r, Err(SUBMIT_NO_VT_INPUT.into()));
    assert!(
        !after.is_empty() && after.iter().all(|r| r.reader == Some(0)),
        "{after:?}"
    );
    assert_eq!(writes(&p), n, "nothing written");
    assert_eq!(f.input(), input);
}

/// B2 (Sol's second review): the reader is pinned to the process the Terminal started (its
/// child, or its `cmd.exe`'s). A process of the reader's image further down (here started
/// by a nested `cmd.exe`, as one Claude Code started would be) is attached to the console
/// with its composer on the screen, but it is not the pinned reader: nothing is written.
#[test]
fn a_reader_the_terminal_did_not_start_gets_nothing() {
    let h = TestHome::new();
    let exe = std::env::current_exe().unwrap();
    h.script(
        "claude",
        &format!(
            "set XSHELLD_WIN_FAKE=vtw\ncmd /d /c \"\"{}\" --exact helper_console_agent --nocapture --test-threads=1 >NUL 2>&1\"",
            exe.display()
        ),
    );
    let mut p = Probe::with(h, &[]);
    let f = p.ready("claude");
    let r = p.submit(&f, "not for a grandchild");
    let readings = p.readings();
    fact("B2", &format!("nested reply={r:?} readings={readings:?}"));
    assert_eq!(r, Err(SUBMIT_NO_VT_INPUT.into()));
    assert!(
        !readings.is_empty() && readings.iter().all(|r| r.reader == Some(0)),
        "{readings:?}"
    );
    assert_eq!(writes(&p), 0, "nothing written");
    assert!(f.input().is_empty() || !String::from_utf8_lossy(&f.input()).contains("grandchild"));
}

/// B2: Claude Code's Agent Status is `Ended` (its session-end hook) while its process and
/// screen are still there: a reply is refused, nothing written.
#[test]
fn a_reply_after_claude_ended_is_refused() {
    let mut p = Probe::new("vtw", &[]);
    let f = p.ready("claude");
    let id = String::from_utf8(f.file("terminal.id")).unwrap();
    let run: u64 = id.trim().rsplit_once('.').unwrap().1.parse().unwrap();
    p.c.request(&ClientMsg::TermEvent {
        terminal: f.t,
        run,
        status: AgentStatus::Ended,
        session_id: None,
        session_reason: None,
        session_incarnation: None,
        session_seq: None,
        link_only: false,
        session_cwd: None,
    })
    .unwrap();
    p.c.terminals_where(|l| {
        l.iter()
            .any(|i| i.terminal == f.t && i.agent_status == Some(AgentStatus::Ended))
    });
    let n = writes(&p);
    let r = p.submit(&f, "after the end");
    assert!(r.is_err(), "{r:?}");
    std::thread::sleep(ms(300));
    assert_eq!(writes(&p), n, "nothing written");
    assert!(f.input().is_empty(), "{}", esc(&f.input()));
}

/// B2: a reply waiting behind a draft through a Relaunch is typed once, into the new run's
/// Claude Code, once its composer shows empty; never into the old one.
#[test]
fn a_queued_reply_crosses_a_relaunch_into_the_new_claude() {
    let mut p = Probe::new("vtw", &[]);
    // A session, so the Relaunch has one to resume (the fake ignores its arguments).
    let f = p.open_in("claude", 100, 30, Some(Uuid::new_v4().to_string()));
    p.show(&f, "claude-composer-draft", Some('h'));
    let text = "after the relaunch";
    let mut r = send_reply(
        &mut p.c,
        ClientMsg::TermSubmit {
            reply: Uuid::new_v4(),
            handled_completion_id: None,
            terminal: f.t,
            text: text.into(),
            files: vec![],
        },
    );
    assert_eq!(try_outcome(&mut p.c, &mut r, ms(800)), None);
    // The new fake starts its controls afresh in the same directory.
    for e in fs::read_dir(&f.dir).unwrap().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name == "started" || name.starts_with("ctl.") || name.starts_with("ack.") {
            fs::remove_file(e.path()).unwrap();
        }
    }
    // A changed setting: a Relaunch to the same settings is a no-op.
    let relaunched = p.c.request(&ClientMsg::TermRelaunch {
        terminal: f.t,
        skip_permissions: Some(true),
        startup_parameters: None,
    });
    let started = wait_until(T, || f.dir.join("started").exists());
    if !started {
        let files: Vec<String> = fs::read_dir(&f.dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        let out = p.c.output(f.t).to_vec();
        panic!(
            "not relaunched: {relaunched:?} files={files:?} output tail={:?}",
            String::from_utf8_lossy(&out[out.len().saturating_sub(600)..]),
        );
    }
    // Not typed into the old run, nor into the new one before its composer shows.
    std::thread::sleep(ms(1000));
    assert_eq!(try_outcome(&mut p.c, &mut r, ms(0)), None);
    assert!(f.input().is_empty(), "{}", esc(&f.input()));
    wait_until(Duration::from_secs(10), || f.size() == "100 30");
    p.c.settle(f.t, ms(500));
    p.show(&f, "claude-composer-idle", Some('h'));
    let out = try_outcome(&mut p.c, &mut r, Duration::from_secs(10));
    assert_eq!(out, Some(Ok(Value::Null)));
    let want = typed(text);
    assert_eq!(esc(&f.wait_input(want.len())), esc(&want));
    assert_eq!(f.submits(), [text]);
}

/// B3: a Claude Code reply is admitted by its launch and waits while the screen shows no
/// empty composer: its command menu, its file menu, a dialog (the model picker), or a
/// screen nothing recognises (a notice, a trust dialog). Held well beyond 500 ms, nothing
/// is written; once the empty composer comes back the reply is typed exactly once.
#[test]
fn blocking_screens_hold_a_reply_then_it_goes_once() {
    let mut p = Probe::new("vtw", &[]);
    let unknown = p.h.dir.path().join("unknown.raw");
    fs::write(
        &unknown,
        "\x1b[H\x1b[2J\x1b[1mDo you trust the files in this folder?\x1b[0m\r\n\r\n  1. Yes, proceed\r\n  2. No, exit\r\n",
    )
    .unwrap();
    let screens = [
        fixture("claude-2.1.337-slash-menu"),
        fixture("claude-2.1.337-at-popup"),
        fixture("claude-2.1.337-model-picker"),
        unknown.clone(),
    ];
    for (i, screen) in screens.iter().enumerate() {
        let f = p.open("claude", 100, 30);
        f.run(&format!("show {}", screen.display()));
        f.run("paste h");
        p.c.settle(f.t, ms(700));
        let n = writes(&p);
        // The console's own answers to the screen's queries (`ESC [?1;0c`) come as input.
        let base = f.input();
        let text = format!("held reply {i}");
        let mut r = send_reply(
            &mut p.c,
            ClientMsg::TermSubmit {
                reply: Uuid::new_v4(),
                handled_completion_id: None,
                terminal: f.t,
                text: text.clone(),
                files: vec![],
            },
        );
        assert_eq!(try_outcome(&mut p.c, &mut r, ms(1500)), None, "{screen:?}");
        assert_eq!(r.admitted, Some(Ok(ReplyState::Queued)), "{screen:?}");
        assert_eq!(writes(&p), n, "{screen:?}: written while blocked");
        assert_eq!(esc(&f.input()), esc(&base), "{screen:?}");
        p.show(&f, "claude-composer-idle", Some('h'));
        let out = try_outcome(&mut p.c, &mut r, Duration::from_secs(10));
        assert_eq!(out, Some(Ok(Value::Null)), "{screen:?}");
        let want = [base.as_slice(), &typed(&text)].concat();
        assert_eq!(esc(&f.wait_input(want.len())), esc(&want), "{screen:?}");
        // One submit: the reply (after the fake's reading of the console's answers).
        let submits = f.submits();
        assert_eq!(submits.len(), 1, "{screen:?}: {submits:?}");
        assert!(submits[0].ends_with(&text), "{screen:?}: {submits:?}");
    }
}

/// B3: a reply held by a menu is cancelled (nothing typed, also once the composer is back),
/// and one held by a menu when a Permission Prompt comes is returned `needs-you`, nothing
/// typed. A reply sent while the prompt shows is refused `needs-you`, as on Linux.
#[test]
fn a_held_reply_is_cancelled_or_returned_by_a_prompt() {
    let mut p = Probe::new("vtw", &[]);
    // Cancelled. (The console's answers to the screen's queries come as input: `base`.)
    let f = p.open("claude", 100, 30);
    p.show(&f, "claude-2.1.337-slash-menu", Some('h'));
    let base = f.input();
    let r = send_reply(
        &mut p.c,
        ClientMsg::TermSubmit {
            reply: Uuid::new_v4(),
            handled_completion_id: None,
            terminal: f.t,
            text: "cancel me".into(),
            files: vec![],
        },
    );
    std::thread::sleep(ms(800));
    assert_eq!(
        outcome_or_cancel(&mut p.c, r, ms(0)),
        Err(STILL_QUEUED.into())
    );
    p.show(&f, "claude-composer-idle", Some('h'));
    std::thread::sleep(ms(1000));
    assert_eq!(esc(&f.input()), esc(&base));
    // Held, then a prompt: returned needs-you.
    let f = p.open("claude", 100, 30);
    p.show(&f, "claude-2.1.337-slash-menu", Some('h'));
    let base = f.input();
    let mut r = send_reply(
        &mut p.c,
        ClientMsg::TermSubmit {
            reply: Uuid::new_v4(),
            handled_completion_id: None,
            terminal: f.t,
            text: "held for a prompt".into(),
            files: vec![],
        },
    );
    assert_eq!(try_outcome(&mut p.c, &mut r, ms(800)), None);
    p.show(&f, "claude-bash-100x30", Some('h'));
    let out = try_outcome(&mut p.c, &mut r, Duration::from_secs(10));
    assert_eq!(out, Some(Err(SUBMIT_NEEDS_YOU.into())));
    // Sent while the prompt shows: refused.
    assert_eq!(p.submit(&f, "while asked"), Err(SUBMIT_NEEDS_YOU.into()));
    p.show(&f, "claude-composer-idle", Some('h'));
    std::thread::sleep(ms(1000));
    assert_eq!(esc(&f.input()), esc(&base));
}

/// No reply while the agent's hook says it needs you.
#[test]
fn refused_while_needs_you_by_hook() {
    let mut p = Probe::new("vt", &[]);
    let f = p.ready("claude");
    let id = String::from_utf8(f.file("terminal.id")).unwrap();
    let run: u64 = id.trim().rsplit_once('.').unwrap().1.parse().unwrap();
    p.c.request(&ClientMsg::TermEvent {
        terminal: f.t,
        run,
        status: AgentStatus::NeedsYou,
        session_id: None,
        session_reason: None,
        session_incarnation: None,
        session_seq: None,
        link_only: false,
        session_cwd: None,
    })
    .unwrap();
    p.c.terminals_where(|l| {
        l.iter()
            .any(|i| i.terminal == f.t && i.agent_status == Some(AgentStatus::NeedsYou))
    });
    assert_eq!(p.submit(&f, "hi"), Err(SUBMIT_NEEDS_YOU.into()));
    std::thread::sleep(ms(300));
    assert!(f.input().is_empty(), "{}", esc(&f.input()));
}

/// A reply never takes the Terminal's size: the agent's window does not change.
#[test]
fn reply_never_resizes() {
    let mut p = Probe::new("vtw", &[]);
    let f = p.ready("claude");
    let (size, log) = (f.size(), f.file("sizes.log"));
    assert_eq!(p.submit(&f, "no resize"), Ok(Value::Null));
    f.wait_submits(1);
    std::thread::sleep(ms(500));
    fact(
        "W12",
        &format!(
            "startupWindow={:?} reachedAfter={:?} window={size}",
            f.startup.0, f.startup.1
        ),
    );
    assert_eq!(f.size(), size);
    assert_eq!(f.file("sizes.log"), log);
    assert_eq!(size, "100 30");
}

/// Readiness is checked again before Enter: the agent shows a Permission Prompt as soon as
/// it reads the end of the paste. Enter is then refused (no `\r`, outcome unknown) unless it
/// raced ahead of ConPTY's next frame; which one happened, and how fast, is a fact.
#[test]
fn readiness_checked_before_enter_conpty() {
    let mut p = Probe::new("vt", &[]);
    let f = p.ready("claude");
    f.run(&format!(
        "on-end {}",
        fixture("claude-bash-100x30").display()
    ));
    let t0 = Instant::now();
    let r = p.submit(&f, "then a prompt");
    let took = t0.elapsed();
    let input = f.wait_input(typed("then a prompt").len() - 1);
    let enter = input.ends_with(b"\r");
    fact(
        "W13",
        &format!(
            "reply={r:?} enterWritten={enter} answeredAfterMs={} shown={}",
            took.as_millis(),
            !f.file("on-end.log").is_empty()
        ),
    );
    match r {
        Err(e) => {
            assert_eq!(e, SUBMIT_UNCONFIRMED);
            assert!(!enter, "{}", esc(&input));
            assert!(f.submits().is_empty());
        }
        Ok(_) => assert!(enter),
    }
}

/// Files are Unix only: not offered, and a reply with one is refused before anything.
#[test]
fn files_refused_on_windows() {
    let mut p = Probe::new("vt", &[]);
    let f = p.ready("claude");
    assert_eq!(
        p.submit_files(&f, "look", &[r"C:\photo.jpg"]),
        Err(SUBMIT_UNSUPPORTED.into())
    );
    std::thread::sleep(ms(300));
    assert!(f.input().is_empty(), "{}", esc(&f.input()));
}

// ── A4: replies split at every byte ───────────────────────────────────────

/// A reply written one byte per write (markers and characters split, the test hook) reaches
/// a VT reader whole, also when the reader stops reading for a while in the middle.
#[test]
fn split_replies_reach_vt_reader_whole() {
    let mut p = Probe::new("vtw", &[("XSHELLD_TEST_SUBMIT_PIECE", "1")]);
    let f = p.ready("claude");
    f.run("echo on");
    let one = "aé🚀\nb\tc";
    assert_eq!(p.submit(&f, one), Ok(Value::Null));
    let want = typed(one);
    let input = f.wait_input(want.len());
    fact(
        "A4",
        &format!("split=1 input={} reads={:?}", esc(&input), f.read_starts()),
    );
    assert_eq!(esc(&input), esc(&want));
    // The reader pauses after its first read of the next reply.
    f.run("stall 1500");
    let two = "second ü€🦀\nend";
    assert_eq!(p.submit(&f, two), Ok(Value::Null));
    let want = [typed(one), typed(two)].concat();
    let input = f.wait_input(want.len());
    fact(
        "A4",
        &format!(
            "split=1 stalled input={} reads={:?}",
            esc(&input),
            f.read_starts()
        ),
    );
    assert_eq!(esc(&input), esc(&want));
    assert_eq!(f.wait_submits(2), [one, two]);
}

/// What completes a paste stopped after its first `off` bytes, as the Daemon writes it.
fn closed(paste: &[u8], off: usize) -> Vec<u8> {
    let end_at = paste.len() - END.len();
    if off >= end_at {
        return paste.to_vec();
    }
    let mut to = off.max(START.len());
    while to < end_at && (paste[to] & 0xC0) == 0x80 {
        to += 1;
    }
    [&paste[..to], END].concat()
}

/// A reply split at every byte and stopped inside the start marker, inside a character and
/// inside the end marker: the reader gets the paste completed (never more text, never
/// Enter), its frame closed.
#[test]
fn stopped_split_paste_is_closed_whole() {
    let text = "aé🚀b";
    let paste = [START, text.as_bytes(), END].concat();
    for off in [3, START.len() + 2, paste.len() - 3] {
        let stop = off.to_string();
        let mut p = Probe::new(
            "vtw",
            &[
                ("XSHELLD_TEST_SUBMIT_PIECE", "1"),
                ("XSHELLD_TEST_SUBMIT_STOP_AFTER", &stop),
            ],
        );
        let f = p.ready("claude");
        let r = p.submit(&f, text);
        let want = closed(&paste, off);
        let input = f.wait_input(want.len());
        let mut parse = Parse::default();
        parse.feed(&input);
        fact(
            "A4",
            &format!("stopAfter={off} reply={r:?} input={}", esc(&input)),
        );
        assert_eq!(r, Err(SUBMIT_UNCONFIRMED.into()), "{off}");
        assert_eq!(esc(&input), esc(&want), "{off}");
        assert!(!parse.in_paste && parse.starts == parse.ends, "{off}");
        assert!(f.submits().is_empty(), "{off}");
    }
}

// ── A5: a reader that stops, output that floods ───────────────────────────

/// Bounded: while the agent's reader is held and its output cannot drain (the Daemon reads
/// none of it), replies of the most bytes are each admitted (queued) at once and a new
/// Desktop is served; only then is the agent let go. The first reply is typed, the rest wait
/// in the queue until the agent took the one before (#106). Every reply then arrives whole,
/// once, in order.
#[test]
fn full_input_and_output_backpressure_are_bounded() {
    // The input-mode readings wait out the stalled output (as B1).
    let mut p = Probe::new("vtw", &[("XSHELLD_TEST_CONSOLE_MODE_TIMEOUT_MS", "30000")]);
    let f = p.ready("claude");
    f.run("echo on");
    f.run("hold-read");
    stall_output(&p, &f);
    let mut sent = Vec::new();
    let mut admitted = Vec::new();
    for i in 0..4 {
        let text = format!("{i}{}", long_text(SUBMIT_MAX_BYTES - 1));
        let t0 = Instant::now();
        let mut r = send_reply(
            &mut p.c,
            ClientMsg::TermSubmit {
                reply: Uuid::new_v4(),
                handled_completion_id: None,
                terminal: f.t,
                text: text.clone(),
                files: vec![],
            },
        );
        let a = p.c.try_res(r.req, ADMIT);
        admitted.push(format!(
            "{:?}@{}ms",
            a.as_ref().map(|a| a.is_ok()),
            t0.elapsed().as_millis()
        ));
        assert!(
            matches!(a, Some(Ok(_))),
            "not admitted under pressure: {admitted:?}"
        );
        r.admitted =
            a.map(|a| a.map(|v| serde_json::from_value::<SubmitAccepted>(v).unwrap().state));
        sent.push((r, text));
    }
    // Still responsive: a new Desktop is served and told the Terminal list.
    let t0 = Instant::now();
    let mut other = Client::connect(&p.h.pipe);
    assert!(other.hello().1.iter().any(|i| i.terminal == f.t));
    let responsive = t0.elapsed();
    assert!(responsive < ADMIT, "hello took {responsive:?}");
    // All of that happened under pressure: the output still cannot drain, the reader is held.
    let pressure = f.flood();
    assert!(pressure.0 >= 1000, "the output drained: {pressure:?}");
    assert!(
        !String::from_utf8(f.file("latch.log"))
            .unwrap()
            .contains("released"),
        "the reader was let go early"
    );
    fs::remove_file(&p.pause).unwrap();
    fs::write(f.dir.join("release.read"), b"").unwrap();
    let mut outcomes = Vec::new();
    for (r, _) in &mut sent {
        let t0 = Instant::now();
        let o = try_outcome(&mut p.c, r, Duration::from_secs(40));
        outcomes.push(format!("{o:?}@{}ms", t0.elapsed().as_millis()));
    }
    let want: Vec<String> = sent.iter().map(|(_, t)| t.clone()).collect();
    let submits = f.wait_submits(want.len());
    fact(
        "A5",
        &format!(
            "admitted={admitted:?} helloMs={} pressure={pressure:?} outcomes={outcomes:?} submitted={}",
            responsive.as_millis(),
            submits.len(),
        ),
    );
    assert!(
        outcomes.iter().all(|o| o.starts_with("Some(Ok(Null))")),
        "{outcomes:?}"
    );
    assert_eq!(submits, want);
}

/// How long a reply's admission (and a new Desktop's hello) may take while the Terminal is
/// under input and output pressure: it queues, it never waits for the agent.
const ADMIT: Duration = Duration::from_secs(5);

/// The queue on Windows (#106): a reply behind another is not typed while the agent still
/// shows the first in its composer, and is typed once the composer is empty again.
#[test]
fn queued_reply_waits_until_the_agent_took_the_one_before() {
    let mut p = Probe::new("vtw", &[]);
    let f = p.ready("claude");
    f.run("echo hold");
    let mut sent = Vec::new();
    for text in ["first reply", "second reply"] {
        let mut r = send_reply(
            &mut p.c,
            ClientMsg::TermSubmit {
                reply: Uuid::new_v4(),
                handled_completion_id: None,
                terminal: f.t,
                text: text.into(),
                files: vec![],
            },
        );
        let a = p.c.try_res(r.req, ADMIT);
        assert!(matches!(a, Some(Ok(_))), "{text}: {a:?}");
        r.admitted =
            a.map(|a| a.map(|v| serde_json::from_value::<SubmitAccepted>(v).unwrap().state));
        sent.push(r);
    }
    let pastes = |f: &Fake| count(&f.input(), START);
    // The first is typed and submitted; the agent shows it in its composer and holds it.
    assert_eq!(f.wait_submits(1), ["first reply"]);
    assert!(wait_until(T, || String::from_utf8(f.file("echo.log"))
        .unwrap()
        .contains("full")));
    // Long enough for the Daemon to look at the screen several times.
    std::thread::sleep(ms(3000));
    let held = (
        pastes(&f),
        f.submits(),
        try_outcome(&mut p.c, &mut sent[1], ms(0)),
    );
    fs::write(f.dir.join("release.echo"), b"").unwrap();
    let outcomes: Vec<_> = sent
        .iter_mut()
        .map(|r| try_outcome(&mut p.c, r, Duration::from_secs(20)))
        .collect();
    let submits = f.wait_submits(2);
    fact(
        "Q1",
        &format!(
            "held={held:?} outcomes={outcomes:?} submits={submits:?} input={}",
            esc(&f.input())
        ),
    );
    assert_eq!(
        held.0, 1,
        "the second reply was pasted while the first was in the composer"
    );
    assert_eq!(held.1, ["first reply"]);
    assert_eq!(held.2, None, "the second reply ended while it had to wait");
    assert_eq!(outcomes, [Some(Ok(Value::Null)), Some(Ok(Value::Null))]);
    assert_eq!(pastes(&f), 2);
    assert_eq!(submits, ["first reply", "second reply"]);
}

/// How often `needle` occurs in `hay`.
fn count(hay: &[u8], needle: &[u8]) -> usize {
    hay.windows(needle.len()).filter(|w| *w == needle).count()
}

// ── M: the input-mode gate (PR2a) ─────────────────────────────────────────
//
// Before a reply's paste and again before its Enter the Daemon reads the agent console's
// input mode with its `console-mode` helper (attached to the Terminal's console through its
// launcher), and replies only to a console that gives VT input.

/// M1: a VT reader is replied to; each reply reads the mode twice. FACT: how long a reading
/// takes (the helper's whole run, from the Daemon), over 10 replies.
#[test]
fn vt_reader_is_allowed() {
    let mut p = Probe::new("vtw", &[]);
    let f = p.ready("claude");
    f.run("echo on");
    let mut want = Vec::new();
    for i in 0..10 {
        let text = format!("reply {i}");
        assert_eq!(p.submit(&f, &text), Ok(Value::Null), "{i}");
        want.push(text);
    }
    assert_eq!(f.wait_submits(10), want);
    let readings = p.readings();
    let (p50, max) = spread(readings.iter().map(|r| r.ms).collect());
    fact(
        "M1",
        &format!(
            "readings={} p50Ms={p50} maxMs={max} procs={:?} raw={:?} leader={:?} terminalPid={}",
            readings.len(),
            readings.iter().map(|r| r.procs).collect::<Vec<_>>(),
            readings
                .first()
                .and_then(|r| r.raw)
                .map(|m| format!("{m:#06x}")),
            readings.first().and_then(|r| r.leader),
            f.pid
        ),
    );
    // Every reply read VT input before its paste and again before its Enter (and maybe
    // again before a retry: the pipe takes nothing while conhost has not read a piece).
    assert!(readings.len() >= 20, "{readings:?}");
    assert!(readings.iter().all(|r| r.vt == Some(true)), "{readings:?}");
    assert_eq!(readings.iter().filter(|r| r.step == "Enter").count(), 10);
    assert!(readings.iter().all(|r| r.leader == Some(f.pid)));
    // Measured on 20348 and 26100 (CI run 38083262893): p50 11 and 18 ms, at most 12 and
    // 24 ms, far under the helper's 2 s timeout. The console has four processes then: the
    // launcher, cmd.exe, the agent, and the helper itself.
    assert!(max < 1000, "a reading took {max} ms");
    assert!(readings.iter().all(|r| r.procs == Some(4)), "{readings:?}");
}

/// M2: an agent that reads key events is refused before anything is typed, and again at
/// once (no reading) while that refusal is recent.
#[test]
fn records_reader_is_refused_before_anything_is_typed() {
    let mut p = Probe::new("records", &[]);
    // A Claude Code Terminal whose reader reads key events: the reading refuses it.
    let f = p.ready("claude");
    // The console's own records before the reply (its window resized at the start).
    let events = f.file("events.jsonl");
    assert_eq!(p.submit(&f, "two\nlines"), Err(SUBMIT_NO_VT_INPUT.into()));
    let n = p.readings().len();
    let t0 = Instant::now();
    assert_eq!(p.submit(&f, "again"), Err(SUBMIT_NO_VT_INPUT.into()));
    let again = t0.elapsed();
    std::thread::sleep(ms(1000));
    let readings = p.readings();
    fact(
        "M2",
        &format!(
            "reader=records readings={readings:?} againMs={} modes={}",
            again.as_millis(),
            f.modes()
        ),
    );
    assert_eq!(n, 1, "{readings:?}");
    assert_eq!(readings.len(), 1, "read again within the refusal's TTL");
    assert_eq!(readings[0].vt, Some(false));
    assert!(again < ms(250), "{again:?}");
    assert!(
        f.file("records.jsonl").is_empty(),
        "{}",
        esc(&f.file("records.jsonl"))
    );
    assert_eq!(
        esc(&f.file("events.jsonl")),
        esc(&events),
        "the helper added records"
    );
    assert!(f.submits().is_empty());
}

/// M3: the agent stops taking VT input when it reads the end of the paste: the reading
/// before Enter sees it, and Enter is withheld.
#[test]
fn reader_switching_mode_mid_reply_gets_no_enter() {
    let mut p = Probe::new("vt", &[("XSHELLD_TEST_SUBMIT_ENTER_DELAY_MS", "500")]);
    let f = p.ready("claude");
    f.run("on-end-mode records");
    let r = p.submit(&f, "then key events");
    let input = f.wait_input(typed("then key events").len() - 1);
    let readings = p.readings();
    fact(
        "M3",
        &format!(
            "reply={r:?} input={} readings={readings:?} onEnd={}",
            esc(&input),
            String::from_utf8_lossy(&f.file("on-end.log"))
        ),
    );
    assert_eq!(r, Err(SUBMIT_UNCONFIRMED.into()));
    assert!(input.ends_with(END), "{}", esc(&input));
    assert!(!input.contains(&b'\r'), "{}", esc(&input));
    assert!(f.submits().is_empty());
    let last = readings.last().unwrap();
    assert_eq!((last.step.as_str(), last.vt), ("Enter", Some(false)));
}

/// M3b: an agent that turns VT input on is replied to once the refusal is no longer recent.
#[test]
fn records_reader_switched_to_vt_is_allowed_after_the_ttl() {
    let mut p = Probe::new("vtw-records", &[]);
    let f = p.ready("claude");
    assert_eq!(p.submit(&f, "not yet"), Err(SUBMIT_NO_VT_INPUT.into()));
    f.run("mode vt");
    // Still refused at once: the refusal is recent.
    assert_eq!(p.submit(&f, "not yet"), Err(SUBMIT_NO_VT_INPUT.into()));
    std::thread::sleep(ms(2200));
    assert_eq!(p.submit(&f, "now"), Ok(Value::Null));
    assert_eq!(f.wait_submits(1), ["now"]);
    assert!(f.input().ends_with(&typed("now")), "{}", esc(&f.input()));
}

/// M4: a helper that hangs, prints garbage, fails, or does not exist refuses the reply
/// within its timeout, and nothing is typed. One that hangs is ended.
#[test]
fn mode_helper_fails_closed() {
    for sim in ["garbage", "fail", "missing", "hang"] {
        let h = TestHome::new();
        let pidfile = h.dir.path().join("helper.pid");
        let env_sim = if sim == "hang" {
            format!("hang:{}", pidfile.display())
        } else {
            sim.to_string()
        };
        for agent in ["claude", "codex"] {
            let exe = std::env::current_exe().unwrap();
            h.script(
                agent,
                &format!(
                    "set XSHELLD_WIN_FAKE=vt\n\"{}\" --exact helper_console_agent --nocapture --test-threads=1 >NUL 2>&1",
                    exe.display()
                ),
            );
        }
        let mut p = Probe::with(h, &[("XSHELLD_TEST_CONSOLE_MODE", &env_sim)]);
        let f = p.ready("claude");
        let t0 = Instant::now();
        let r = p.submit(&f, "hi");
        let took = t0.elapsed();
        std::thread::sleep(ms(300));
        let readings = p.readings();
        fact(
            "M4",
            &format!(
                "sim={sim} reply={r:?} tookMs={} readings={readings:?}",
                took.as_millis()
            ),
        );
        assert_eq!(r, Err(SUBMIT_NO_VT_INPUT.into()), "{sim}");
        assert!(took < Duration::from_secs(3) + ms(1000), "{sim}: {took:?}");
        assert!(f.input().is_empty(), "{sim}: {}", esc(&f.input()));
        assert!(
            readings.iter().all(|r| r.error.is_some()),
            "{sim}: {readings:?}"
        );
        if sim == "hang" {
            let pid = read_pid_file(&pidfile);
            assert!(
                wait_dead(pid, Duration::from_secs(5)),
                "the hung helper {pid} lives"
            );
        }
    }
}

/// A3: the helper ignores Ctrl+Break on the console it attached to, and ends when that
/// console closes.
#[test]
fn mode_helper_ignores_ctrl_break_and_ends_with_the_console() {
    let h = TestHome::new();
    let pidfile = h.dir.path().join("helper.pid");
    let exe = std::env::current_exe().unwrap();
    h.script(
        "claude",
        &format!(
            "set XSHELLD_WIN_FAKE=vt\n\"{}\" --exact helper_console_agent --nocapture --test-threads=1 >NUL 2>&1",
            exe.display()
        ),
    );
    let sim = format!("hang:{}", pidfile.display());
    let mut p = Probe::with(
        h,
        &[
            ("XSHELLD_TEST_CONSOLE_MODE", &sim),
            ("XSHELLD_TEST_CONSOLE_MODE_TIMEOUT_MS", "60000"),
        ],
    );
    let f = p.ready("claude");
    let id = send_reply(
        &mut p.c,
        ClientMsg::TermSubmit {
            reply: Uuid::new_v4(),
            handled_completion_id: None,
            terminal: f.t,
            text: "hi".into(),
            files: vec![],
        },
    );
    let helper = read_pid_file(&pidfile);
    f.run("ctrl-break");
    std::thread::sleep(ms(1500));
    let survived = alive(helper);
    let t0 = Instant::now();
    p.c.close(f.t);
    let ended = wait_dead(helper, Duration::from_secs(15));
    // Its answer came before the Close. Once the Terminal is closed and unlisted, the
    // queue went with it: the reply is `unknown`, whatever it was (#106).
    let admitted = p.c.try_res(id.req, T);
    let deadline = Instant::now() + T;
    let r = loop {
        let v =
            p.c.request(&ClientMsg::TermSubmitStatus {
                terminal: f.t,
                replies: vec![id.reply],
            })
            .unwrap();
        let mut list: Vec<ReplyStatusEntry> = serde_json::from_value(v).unwrap();
        let s = list.remove(0).state;
        if s == ReplyState::Unknown || Instant::now() >= deadline {
            break s;
        }
        std::thread::sleep(ms(20));
    };
    fact(
        "A3",
        &format!(
            "ctrl={} helperSurvivedCtrlBreak={survived} endedWithConsole={ended} afterMs={} reply={r:?}",
            String::from_utf8_lossy(&f.file("ctrl.log")).trim(),
            t0.elapsed().as_millis()
        ),
    );
    assert!(
        f.file("ctrl.log").starts_with(b"sent 1"),
        "Ctrl+Break not sent"
    );
    assert!(survived, "Ctrl+Break ended the helper");
    assert!(ended, "the helper outlived its console");
    assert!(
        matches!(&admitted, Some(Ok(_))),
        "answered before the close: {admitted:?}"
    );
    assert_eq!(r, ReplyState::Unknown, "closed: the queue went with it");
    assert!(f.input().is_empty(), "{}", esc(&f.input()));
}

/// M5: the mode is read through the launcher and `cmd.exe`, not from the fake itself: the
/// leader read is the Terminal's process, and the VT bit is the fake's own.
#[test]
fn mode_is_read_through_the_cmd_wrapper() {
    for reader in ["vt", "records"] {
        let mut p = Probe::new(reader, &[]);
        let f = p.ready("claude");
        let r = p.submit(&f, "x");
        let modes = f.modes();
        let own: u32 = modes["pid"].as_u64().unwrap() as u32;
        let readings = p.readings();
        // The fake's own console mode, read directly by the CLI.
        let direct = console_mode_cli(own);
        fact(
            "M5",
            &format!(
                "reader={reader} reply={r:?} leader={:?} fakePid={own} fakeVt={} viaLeader={:?} direct={direct:?}",
                readings.first().and_then(|r| r.leader),
                modes["vtInput"],
                readings.first().map(|r| (r.raw, r.procs)),
            ),
        );
        let first = &readings[0];
        assert_eq!(first.leader, Some(f.pid));
        assert_ne!(f.pid, own, "the fake is the Terminal's process itself");
        assert_eq!(first.vt, modes["vtInput"].as_bool(), "{readings:?}");
        assert_eq!(direct.0, 0, "{direct:?}");
        assert_eq!(
            direct.1.split_whitespace().nth(2).map(str::to_string),
            first.raw.map(|m| format!("mode=0x{m:08x}")),
            "the leader's console and the fake's are one: {direct:?}"
        );
    }
}

/// `xshelld console-mode <pid>` run as the Daemon runs it (detached): its exit code, its
/// output and how long it took.
fn console_mode_cli(pid: u32) -> (i32, String, Duration) {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    let t0 = Instant::now();
    let out = std::process::Command::new(bin())
        .args(["console-mode", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(DETACHED_PROCESS)
        .output()
        .unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        t0.elapsed(),
    )
}

/// M6: the helper itself, 20 times against a reader of key events: it reads the mode
/// (VT off) and puts nothing in the console's input. It fails (exit 1, `error=attach:`) for
/// a process that does not exist and for one without a console.
#[test]
fn console_mode_cli_never_writes_input() {
    let mut p = Probe::new("records", &[("XSHELLD_TEST_CONSOLE_MODE", "off")]);
    let f = p.open("codex", 100, 30);
    // The console's own records (its window resized at the start).
    std::thread::sleep(ms(500));
    let events = f.file("events.jsonl");
    let mut times = Vec::new();
    let mut lines = Vec::new();
    for _ in 0..20 {
        let (code, out, took) = console_mode_cli(f.pid);
        assert_eq!(code, 0, "{out:?}");
        assert!(out.starts_with("xshelld-console-mode 3 mode=0x"), "{out:?}");
        times.push(took.as_millis() as u64);
        lines.push(out.trim().to_string());
    }
    std::thread::sleep(ms(1000));
    let (p50, max) = spread(times.clone());
    let gone = console_mode_cli(0x7fff_fff0);
    // A process with no console: a detached cmd.exe.
    use std::os::windows::process::CommandExt;
    let mut lone = std::process::Command::new("cmd.exe")
        .args(["/C", "ping -n 30 127.0.0.1 >NUL"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(0x0000_0008)
        .spawn()
        .unwrap();
    let none = console_mode_cli(lone.id());
    let _ = lone.kill();
    let _ = lone.wait();
    fact(
        "M6",
        &format!(
            "cliP50Ms={p50} cliMaxMs={max} first={:?} gone={gone:?} noConsole={none:?} records={} events={}",
            lines[0],
            f.lines("records.jsonl").len(),
            f.lines("events.jsonl").len()
        ),
    );
    for l in &lines {
        let m = u32::from_str_radix(&l["xshelld-console-mode 3 mode=0x".len()..][..8], 16).unwrap();
        assert_eq!(m & 0x0200, 0, "{l}");
    }
    assert!(
        f.file("records.jsonl").is_empty(),
        "{}",
        esc(&f.file("records.jsonl"))
    );
    assert_eq!(
        esc(&f.file("events.jsonl")),
        esc(&events),
        "the helper added records"
    );
    // Measured on 20348 and 26100: AttachConsole works on a pseudoconsole; it fails with
    // ERROR_INVALID_PARAMETER for a process that does not exist and ERROR_INVALID_HANDLE
    // for one without a console.
    assert_eq!(gone.0, 1, "{gone:?}");
    assert_eq!(gone.1, "xshelld-console-mode 3 error=attach:87\n");
    assert!(gone.2 < Duration::from_secs(1), "{gone:?}");
    assert_eq!(none.0, 1, "{none:?}");
    assert_eq!(none.1, "xshelld-console-mode 3 error=attach:6\n");
    assert!(max < 1000, "the helper took {max} ms");
}

/// M8: a reader of key events on a console someone set to VT input passes the gate (the
/// gate reads the console's mode, not the reader's API). FACT: what it gets.
#[test]
fn records_reader_on_a_vt_console_fact() {
    let mut p = Probe::new("records", &[]);
    let f = p.ready("claude");
    f.run("mode vt");
    let r = p.submit(&f, "one\ntwo");
    std::thread::sleep(ms(1500));
    fact(
        "M8",
        &format!(
            "reply={r:?} keys={:?} events={} submits={:?} readings={:?}",
            keys_down(&f),
            f.lines("events.jsonl").len(),
            f.submits(),
            p.readings()
        ),
    );
}

// ── B: output backpressure (Sol's P2) ─────────────────────────────────────
//
// The Daemon's reading of Terminal output is paused (a test hook), so conhost's output
// backs up and, the probes show, conhost stops taking input. Each probe runs in a child
// process the test ends after 90 s.

const B_DEADLINE: Duration = Duration::from_secs(90);

/// Whether the trace has `line` (exactly) after its `from`-th line.
fn traced(p: &Probe, from: usize, pred: impl Fn(&str) -> bool) -> bool {
    p.trace().iter().skip(from).any(|l| pred(l))
}

/// The `run` a Terminal's hooks report with.
fn run_of(f: &Fake) -> u64 {
    let id = String::from_utf8(f.file("terminal.id")).unwrap();
    id.trim().rsplit_once('.').unwrap().1.parse().unwrap()
}

/// Stall the Terminal's output until a write of the fake's flood has been blocked for 1 s.
fn stall_output(p: &Probe, f: &Fake) {
    f.run("flood 40000");
    fs::write(&p.pause, b"").unwrap();
    assert!(
        wait_until(Duration::from_secs(20), || f.flood().0 >= 1000),
        "the output never blocked: {:?}",
        f.flood()
    );
}

/// The protocol answers while the output is stalled: a prompt answer (which takes the
/// screen and prompt locks a reply holds while it writes) and a hook report (the status
/// lock) on this connection within 1 s each, and a new connection's hello within 2 s.
/// Their times.
fn still_answers(p: &mut Probe, f: &Fake) -> String {
    let t0 = Instant::now();
    let a = p.c.request(&ClientMsg::TermAnswer {
        terminal: f.t,
        prompt: 999_999,
        option: 0,
    });
    let answer = t0.elapsed();
    assert!(a.is_err(), "{a:?}");
    let t0 = Instant::now();
    p.c.request(&ClientMsg::TermEvent {
        terminal: f.t,
        run: run_of(f),
        status: AgentStatus::Working,
        session_id: None,
        session_reason: None,
        session_incarnation: None,
        session_seq: None,
        link_only: false,
        session_cwd: None,
    })
    .unwrap();
    let event = t0.elapsed();
    let t0 = Instant::now();
    let mut other = Client::connect(&p.h.pipe);
    assert!(other.hello().1.iter().any(|i| i.terminal == f.t));
    let hello = t0.elapsed();
    assert!(answer < ms(1000), "term.answer took {answer:?}");
    assert!(event < ms(1000), "term.event took {event:?}");
    assert!(hello < ms(2000), "hello took {hello:?}");
    format!(
        "answerMs={} eventMs={} helloMs={}",
        answer.as_millis(),
        event.as_millis(),
        hello.as_millis()
    )
}

/// B1: with the output stalled, conhost takes no input: a blocking write of 64 KiB (a
/// Desktop's keys) does not complete for over a second, and the agent reads nothing. While
/// that write is blocked the Daemon answers, takes more input and a reply; once the output
/// drains again, everything arrives in order and the reply is submitted once.
#[test]
fn reply_waits_out_output_backpressure() {
    if !in_child("reply_waits_out_output_backpressure", B_DEADLINE) {
        return;
    }
    let mut p = Probe::new("vtw", &[("XSHELLD_TEST_CONSOLE_MODE_TIMEOUT_MS", "30000")]);
    p.note_for_parent();
    let f = p.ready("claude");
    stall_output(&p, &f);
    let read_before = f.input().len();
    let mark = p.trace().len();
    let witness = "k".repeat(64 * 1024);
    p.c.input(f.t, &witness);
    assert!(
        wait_until(T, || traced(&p, mark, |l| l == "block start 65536")),
        "{:?}",
        p.trace()
    );
    let t0 = Instant::now();
    std::thread::sleep(ms(1000));
    // A2: the blocking write is still in progress after 1 s, and the agent read nothing.
    let blocked = !traced(&p, mark, |l| {
        l.starts_with("block done") || l.starts_with("block err")
    });
    let read_during = f.input().len() - read_before;
    let answers = still_answers(&mut p, &f);
    p.c.input(f.t, "x");
    let text = "after the stall\nsecond line";
    let mut id = send_reply(
        &mut p.c,
        ClientMsg::TermSubmit {
            reply: Uuid::new_v4(),
            handled_completion_id: None,
            terminal: f.t,
            text: text.into(),
            files: vec![],
        },
    );
    // Still blocked: everything above happened inside the blocked interval.
    let still = !traced(&p, mark, |l| {
        l.starts_with("block done") || l.starts_with("block err")
    });
    let interval = t0.elapsed();
    fs::remove_file(&p.pause).unwrap();
    let r = try_outcome(&mut p.c, &mut id, Duration::from_secs(40));
    let want = [witness.as_bytes(), b"x", &typed(text)].concat();
    let input = f.wait_input(read_before + want.len());
    let trace = p.trace();
    fact(
        "B1",
        &format!(
            "blockedAfter1s={blocked} stillBlockedAfterChecks={still} intervalMs={} readDuring={read_during} {answers} reply={r:?} flood={:?} readings={:?}",
            interval.as_millis(),
            f.flood(),
            p.readings()
        ),
    );
    assert!(
        blocked,
        "the input write completed while the output was stalled: {trace:?}"
    );
    assert_eq!(
        read_during, 0,
        "the agent read input while the output was stalled"
    );
    assert!(still, "the checks outlived the blocked interval: {trace:?}");
    assert_eq!(r, Some(Ok(Value::Null)));
    assert_eq!(input.len() - read_before, want.len());
    assert!(
        input[read_before..] == want[..],
        "the input is not in order"
    );
    assert_eq!(f.wait_submits(1), [format!("{witness}x{text}")]);
    assert!(trace.iter().any(|l| l == "block done"), "{trace:?}");
    assert!(!trace.iter().any(|l| l.contains("err=")), "{trace:?}");
}

/// B1b: a reply meets the stall in the middle of its paste (the output stops draining
/// before a piece) and waits it out: the pipe takes nothing (each try after a fresh
/// reading of the mode), and once the output drains the reply is delivered whole. FACT: what
/// the readings did while the console was stalled.
#[test]
fn reply_waits_out_backpressure_mid_paste() {
    if !in_child("reply_waits_out_backpressure_mid_paste", B_DEADLINE) {
        return;
    }
    let mut p = Probe::new(
        "vtw",
        &[
            ("XSHELLD_TEST_CONSOLE_MODE_TIMEOUT_MS", "30000"),
            ("XSHELLD_TEST_DRAIN_PAUSE_ON_PASTE", "1500"),
            ("XSHELLD_TEST_DRAIN_PAUSE_AFTER", "2048"),
            ("XSHELLD_TEST_SUBMIT_STALL_MS", "30000"),
        ],
    );
    p.note_for_parent();
    let f = p.ready("claude");
    f.run("flood 40000");
    let text = long_text(SUBMIT_MAX_BYTES);
    let mut id = send_reply(
        &mut p.c,
        ClientMsg::TermSubmit {
            reply: Uuid::new_v4(),
            handled_completion_id: None,
            terminal: f.t,
            text: text.clone(),
            files: vec![],
        },
    );
    assert!(wait_until(T, || traced(&p, 0, |l| l == "paused")));
    let paused_at = p.trace().len();
    assert!(
        wait_until(Duration::from_secs(20), || f.flood().0 >= 1000),
        "the output never blocked"
    );
    std::thread::sleep(ms(2000));
    let during = p.trace()[paused_at..].to_vec();
    let answers = still_answers(&mut p, &f);
    fs::remove_file(&p.pause).unwrap();
    let r = try_outcome(&mut p.c, &mut id, Duration::from_secs(60));
    let input = f.wait_input(typed(&text).len());
    fact(
        "B1b",
        &format!(
            "reply={r:?} {answers} duringPause={during:?} readings={:?}",
            p.readings()
                .iter()
                .map(|r| format!("{}:{:?}:{}ms:{:?}", r.step, r.vt, r.ms, r.error))
                .collect::<Vec<_>>()
        ),
    );
    assert_eq!(r, Some(Ok(Value::Null)));
    assert!(input == typed(&text), "not delivered whole");
    assert_eq!(f.wait_submits(1), [text]);
    // Measured on 20348 and 26100: the reading the stall made stale (taken with the helper's
    // timeout raised) waits until the output drains, then answers.
    let readings = p.readings();
    assert!(readings.iter().all(|r| r.vt == Some(true)), "{readings:?}");
    assert!(readings.iter().any(|r| r.ms >= 1000), "{readings:?}");
}

/// B2 (A4): a reply stopped by the stall in the middle of its paste, at an acknowledged
/// boundary: it gives up (unconfirmed), its paste cannot be completed while the output is
/// stalled (stuck: the next reply is refused), and a Desktop's key still arrives once the
/// output drains. The existing hazard D9 accepts, measured without the input-mode gate.
#[test]
fn reply_gives_up_under_output_backpressure_and_input_recovers() {
    if in_child(
        "reply_gives_up_under_output_backpressure_and_input_recovers",
        B_DEADLINE,
    ) {
        stopped_mid_paste(false);
    }
}

/// B2 with the gate, as a Windows Host runs it: the reading the stall makes stale cannot be
/// taken again while conhost is stalled (the helper does not answer), so the reply stops
/// there, within the helper's timeout, with the pipe still empty. Its paste is left open
/// (fine-windows-replies B1): the completion's own reading cannot verify the reader either,
/// so nothing more is written, not even the end marker, and the next reply waits until the
/// composer reads empty again (taken back here), not refused as stuck.
#[test]
fn gated_reply_stops_under_output_backpressure_and_completes_its_paste() {
    if in_child(
        "gated_reply_stops_under_output_backpressure_and_completes_its_paste",
        B_DEADLINE,
    ) {
        stopped_mid_paste(true);
    }
}

fn stopped_mid_paste(gate: bool) {
    let h = TestHome::new();
    let ack = h.dir.path().join("pause.ack");
    let exe = std::env::current_exe().unwrap();
    for agent in ["claude", "codex"] {
        h.script(
            agent,
            &format!(
                "set XSHELLD_WIN_FAKE=vtw\n\"{}\" --exact helper_console_agent --nocapture --test-threads=1 >NUL 2>&1",
                exe.display()
            ),
        );
    }
    let ack_s = ack.to_string_lossy().into_owned();
    let mut env = vec![
        ("XSHELLD_TEST_SUBMIT_STALL_MS", "2000"),
        // Long enough for the output to back up before the next piece.
        ("XSHELLD_TEST_DRAIN_PAUSE_ON_PASTE", "3000"),
        ("XSHELLD_TEST_DRAIN_PAUSE_AFTER", "2048"),
        ("XSHELLD_TEST_DRAIN_PAUSE_ACK", ack_s.as_str()),
    ];
    if !gate {
        env.push(("XSHELLD_TEST_CONSOLE_MODE", "off"));
    }
    let mut p = Probe::with(h, &env);
    p.note_for_parent();
    let f = p.ready("claude");
    f.run("flood 40000");
    let text = long_text(SUBMIT_MAX_BYTES);
    let paste = typed(&text);
    let mut id = send_reply(
        &mut p.c,
        ClientMsg::TermSubmit {
            reply: Uuid::new_v4(),
            handled_completion_id: None,
            terminal: f.t,
            text: text.clone(),
            files: vec![],
        },
    );
    // The boundary: the reply wrote `at` bytes; the agent has read exactly those.
    let mut at = None;
    assert!(wait_until(T, || {
        at = p.trace().iter().find_map(|l| {
            l.strip_prefix("pause at ")
                .and_then(|n| n.parse::<usize>().ok())
        });
        at.is_some()
    }));
    let at = at.unwrap();
    assert!(
        wait_until(T, || f.input().len() >= at),
        "the agent read {} of {at}",
        f.input().len()
    );
    assert_eq!(f.input(), paste[..at], "the prefix");
    fs::write(&ack, b"").unwrap();
    // The output backs up before the reply's next piece.
    assert!(
        wait_until(Duration::from_secs(20), || f.flood().0 >= 1000),
        "the output never blocked"
    );
    // Held through the delivery's stall deadline and the completion's.
    let t0 = Instant::now();
    let r = try_outcome(&mut p.c, &mut id, Duration::from_secs(60));
    let took = t0.elapsed();
    let next = p.submit(&f, "next");
    let mark = p.trace().len();
    let answers = still_answers(&mut p, &f);
    p.c.input(f.t, "k");
    assert!(wait_until(T, || traced(&p, mark, |l| l == "block start 1")));
    let read_stalled = f.input().len();
    fs::remove_file(&p.pause).unwrap();
    assert!(
        wait_until(T, || f.input().ends_with(b"k")),
        "the key never arrived"
    );
    std::thread::sleep(ms(500));
    let input = f.input();
    let mut other = Client::connect(&p.h.pipe);
    let listed = other.hello().1.iter().any(|i| i.terminal == f.t);
    fact(
        if gate { "B2g" } else { "B2" },
        &format!(
            "pauseAt={at} reply={r:?} afterMs={} next={next:?} {answers} readWhileStalled={read_stalled} got={} readings={:?}",
            took.as_millis(),
            input.len(),
            p.readings()
                .iter()
                .map(|r| format!("{}:{:?}:{}ms:{:?}", r.step, r.vt, r.ms, r.error))
                .collect::<Vec<_>>()
        ),
    );
    assert_eq!(r, Some(Err(SUBMIT_UNCONFIRMED.into())));
    assert_eq!(
        read_stalled, at,
        "the agent read input while the output was stalled"
    );
    assert!(!input.contains(&b'\r'));
    assert!(listed);
    assert!(p.trace().iter().any(|l| l == "block done"));
    let (typed_before, key) = input.split_at(input.len() - 1);
    assert_eq!(key, b"k");
    if gate {
        // Measured on 20348 and 26100: the helper does not answer while conhost is stalled,
        // so the reading before the next piece fails at its timeout, and so does the
        // completion's: nothing more of the text, no end marker (B1); replies wait.
        assert_eq!(next, Err(STILL_QUEUED.into()));
        let last = p.readings().last().cloned().unwrap();
        assert_eq!(
            last.error.as_deref(),
            Some("the console-mode helper did not answer in time"),
            "{last:?}"
        );
        assert!(took < Duration::from_secs(8), "{took:?}");
        assert_eq!(esc(typed_before), esc(&paste[..at]));
    } else {
        // A prefix of the paste (at least to the boundary, never its end marker).
        assert_eq!(next, Err(SUBMIT_STUCK.into()));
        assert!(typed_before.len() >= at && typed_before.len() < paste.len() - END.len() - 1);
        assert!(
            typed_before == &paste[..typed_before.len()],
            "not a prefix of the paste"
        );
    }
}

/// A `nowait` line of the trace: whether it took nothing, the unread bytes, the free bytes
/// and the quota of the pipe after it.
type Nowait = (bool, Option<u64>, Option<u64>, Option<u64>);

/// The `nowait` lines of the trace from its `from`-th line.
fn nowaits(p: &Probe, from: usize) -> Vec<Nowait> {
    p.trace()
        .iter()
        .skip(from)
        .filter(|l| l.starts_with("nowait "))
        .map(|l| {
            let field = |k: &str| {
                l.split(' ')
                    .find_map(|w| w.strip_prefix(k))
                    .and_then(|v| v.parse::<u64>().ok())
            };
            (
                l.contains(" wouldblock "),
                field("avail="),
                field("free="),
                field("quota="),
            )
        })
        .collect()
}

/// B4 (Sol's review of PR2a, item 3): the Daemon stays responsive while a reply's own
/// non-blocking writes keep retrying against a full input pipe. Without the input-mode gate
/// (its helper does not answer while conhost is stalled, B3), so the write path itself is
/// what runs: the output stops draining at an acknowledged boundary of the paste, the next
/// pieces fill the pipe (its free quota stays the same: nothing is read from it),
/// and the reply retries. During the retries a prompt answer, a hook report and a new
/// connection are answered; the retries go on after them; once the output drains the reply
/// is delivered whole.
#[test]
fn daemon_answers_while_a_reply_retries_a_full_pipe() {
    if !in_child(
        "daemon_answers_while_a_reply_retries_a_full_pipe",
        B_DEADLINE,
    ) {
        return;
    }
    let h = TestHome::new();
    let ack = h.dir.path().join("pause.ack");
    let exe = std::env::current_exe().unwrap();
    for agent in ["claude", "codex"] {
        h.script(
            agent,
            &format!(
                "set XSHELLD_WIN_FAKE=vtw\n\"{}\" --exact helper_console_agent --nocapture --test-threads=1 >NUL 2>&1",
                exe.display()
            ),
        );
    }
    let ack_s = ack.to_string_lossy().into_owned();
    let mut p = Probe::with(
        h,
        &[
            ("XSHELLD_TEST_CONSOLE_MODE", "off"),
            ("XSHELLD_TEST_SUBMIT_PIECE", "4096"),
            ("XSHELLD_TEST_SUBMIT_STALL_MS", "60000"),
            // Long enough for the output to back up before the next piece.
            ("XSHELLD_TEST_DRAIN_PAUSE_ON_PASTE", "3000"),
            ("XSHELLD_TEST_DRAIN_PAUSE_AFTER", "4096"),
            ("XSHELLD_TEST_DRAIN_PAUSE_ACK", &ack_s),
        ],
    );
    p.note_for_parent();
    let f = p.ready("claude");
    f.run("flood 40000");
    let text = format!("{}\n", "b".repeat(99)).repeat(160);
    let paste = typed(&text);
    let mut id = send_reply(
        &mut p.c,
        ClientMsg::TermSubmit {
            reply: Uuid::new_v4(),
            handled_completion_id: None,
            terminal: f.t,
            text: text.clone(),
            files: vec![],
        },
    );
    let mut at = None;
    assert!(wait_until(T, || {
        at = p.trace().iter().find_map(|l| {
            l.strip_prefix("pause at ")
                .and_then(|n| n.parse::<usize>().ok())
        });
        at.is_some()
    }));
    let at = at.unwrap();
    assert!(wait_until(T, || f.input().len() >= at));
    assert!(f.input() == paste[..at], "the prefix");
    let paused = p.trace().len();
    fs::write(&ack, b"").unwrap();
    assert!(
        wait_until(Duration::from_secs(20), || f.flood().0 >= 1000),
        "the output never blocked"
    );
    // The reply retries against a full pipe.
    // The retries against a pipe conhost no longer reads: each takes nothing, and the pipe's
    // free quota stays what it was at the first of them (nothing is read from it).
    // Measured: on 26100 the pipe is full (no free quota); on 20348 conhost's reader took
    // 256 bytes of the last piece before it blocked, and those 256 bytes stay free (a
    // non-blocking write takes nothing while the pipe holds unread data: P5).
    let stuck_free = |p: &Probe| {
        nowaits(p, paused)
            .into_iter()
            .find(|(wb, _, free, _)| *wb && free.is_some())
            .and_then(|(_, _, free, _)| free)
    };
    let full = |p: &Probe| {
        let first = stuck_free(p);
        let n = nowaits(p, paused);
        let after: Vec<_> = n.iter().skip_while(|(wb, _, _, _)| !*wb).collect();
        assert!(
            after.iter().all(|(wb, _, free, _)| *wb && *free == first),
            "the pipe was read from, or took a write: {n:?}"
        );
        after.len()
    };
    // At least 1 s of retries (each waits 10 ms first).
    assert!(
        wait_until(Duration::from_secs(20), || full(&p) >= 100),
        "no retries against a full pipe: {:?}",
        nowaits(&p, paused)
    );
    let before = full(&p);
    let read_before = f.input().len();
    let answers = still_answers(&mut p, &f);
    let pending = try_outcome(&mut p.c, &mut id, ms(0)).is_none();
    std::thread::sleep(ms(200));
    let after = full(&p);
    let read_during = f.input().len() - read_before;
    let sample: Vec<_> = nowaits(&p, paused).into_iter().rev().take(3).collect();
    fs::remove_file(&p.pause).unwrap();
    let r = try_outcome(&mut p.c, &mut id, Duration::from_secs(60));
    let input = f.wait_input(paste.len());
    fact(
        "B4",
        &format!(
            "pauseAt={at} {answers} retriesBefore={before} after={after} pending={pending} readDuring={read_during} freeQuota={:?} last={sample:?} reply={r:?} whole={}",
            stuck_free(&p),
            input == paste
        ),
    );
    assert!(pending, "the reply ended during the checks");
    assert!(after > before, "the retries stopped during the checks");
    assert_eq!(read_during, 0);
    assert_eq!(r, Some(Ok(Value::Null)));
    assert!(input == paste, "not delivered whole");
    assert_eq!(f.wait_submits(1), [text]);
}

/// M9: a reading is as old as the helper's start. A helper that samples the mode and then
/// answers only after `mode_fresh` (a debug-build simulation) allows no write: the reply is
/// refused with nothing typed.
#[test]
fn a_slow_helper_reading_allows_no_write() {
    let mut p = Probe::new("vtw", &[("XSHELLD_TEST_CONSOLE_MODE", "slow:300")]);
    let f = p.ready("claude");
    let r = p.submit(&f, "too slow");
    std::thread::sleep(ms(500));
    let readings = p.readings();
    fact(
        "M9",
        &format!(
            "reply={r:?} readings={:?}",
            readings
                .iter()
                .map(|r| format!("{}:{:?}:{}ms", r.step, r.vt, r.ms))
                .collect::<Vec<_>>()
        ),
    );
    assert_eq!(r, Err(SUBMIT_NO_VT_INPUT.into()));
    assert!(f.input().is_empty(), "{}", esc(&f.input()));
    assert!(readings.len() >= 2, "{readings:?}");
    assert!(
        readings.iter().all(|r| r.vt == Some(true) && r.ms >= 300),
        "{readings:?}"
    );
    assert!(p.trace().iter().any(|l| l == "stale Paste"));
}

/// B3: the helper while conhost is stalled. FACT: does it answer? Either way the reply is
/// safe: refused with nothing typed, or delivered once the output drains (or, read fine
/// but then not, unconfirmed without Enter), and the Daemon answers meanwhile.
#[test]
fn mode_helper_under_output_backpressure() {
    if !in_child("mode_helper_under_output_backpressure", B_DEADLINE) {
        return;
    }
    let mut p = Probe::new("vtw", &[]);
    p.note_for_parent();
    let f = p.ready("claude");
    stall_output(&p, &f);
    let mut id = send_reply(
        &mut p.c,
        ClientMsg::TermSubmit {
            reply: Uuid::new_v4(),
            handled_completion_id: None,
            terminal: f.t,
            text: "during the stall".into(),
            files: vec![],
        },
    );
    let t0 = Instant::now();
    let mut r = try_outcome(&mut p.c, &mut id, Duration::from_secs(5));
    let answered_stalled = r.is_some();
    let answers = still_answers(&mut p, &f);
    let during = p.readings();
    fs::remove_file(&p.pause).unwrap();
    if r.is_none() {
        r = try_outcome(&mut p.c, &mut id, Duration::from_secs(40));
    }
    let r = r.expect("no outcome");
    std::thread::sleep(ms(1500));
    let input = f.input();
    fact(
        "B3",
        &format!(
            "reply={r:?} answeredWhileStalled={answered_stalled} afterMs={} {answers} readingsWhileStalled={:?} input={}",
            t0.elapsed().as_millis(),
            during
                .iter()
                .map(|r| format!("{}:{:?}:{}ms:{:?}", r.step, r.vt, r.ms, r.error))
                .collect::<Vec<_>>(),
            esc(&input)
        ),
    );
    match &r {
        Ok(_) => {
            assert_eq!(f.wait_submits(1), ["during the stall"]);
            assert!(input.ends_with(&typed("during the stall")));
        }
        Err(e) if e == SUBMIT_NO_VT_INPUT => assert!(input.is_empty(), "{}", esc(&input)),
        Err(e) => {
            assert_eq!(e, SUBMIT_UNCONFIRMED);
            assert!(!input.contains(&b'\r'), "{}", esc(&input));
        }
    }
    // Measured on 20348 and 26100 (CI run 38083262893): the helper does not answer while
    // conhost's output is stalled (AttachConsole or GetConsoleMode waits for it), so the
    // reply is refused at the helper's timeout, with nothing typed.
    assert_eq!(r, Err(SUBMIT_NO_VT_INPUT.into()));
    assert!(answered_stalled);
    assert_eq!(during.len(), 1, "{during:?}");
    assert_eq!(
        during[0].error.as_deref(),
        Some("the console-mode helper did not answer in time")
    );
}

// ── W15: the composer and prompt fixtures through ConPTY ──────────────────

/// Every prompt fixture drawn by the console fake through a real ConPTY reads as its
/// source does: the same composer, images and Permission Prompt. The Daemon's output of
/// each is written to `$XSHELL_CONPTY_FIXTURE_OUT` (CI uploads it; `fixtures/prompts/conpty`
/// holds the committed ones).
#[test]
fn conpty_renders_fixtures() {
    let mut names: Vec<String> = fs::read_dir(fixtures())
        .unwrap()
        .filter_map(|e| {
            let p = e.unwrap().path();
            (p.extension()? == "raw").then(|| p.file_stem().unwrap().to_string_lossy().into())
        })
        .collect();
    names.sort();
    let out_dir = std::env::var_os("XSHELL_CONPTY_FIXTURE_OUT").map(PathBuf::from);
    if let Some(d) = &out_dir {
        fs::create_dir_all(d).unwrap();
    }
    let build = windows_build();
    let mut p = Probe::new("vt", &[]);
    let mut bad = Vec::new();
    for name in &names {
        let meta = fixture_meta(name);
        let agent = match meta["agent"].as_str().unwrap() {
            "codex" => HookAgent::Codex,
            _ => HookAgent::Claude,
        };
        let (cols, rows) = (
            meta["cols"].as_u64().unwrap() as u16,
            meta["rows"].as_u64().unwrap() as u16,
        );
        let f = p.open(meta["agent"].as_str().unwrap(), cols, rows);
        p.show(&f, name, None);
        let raw = p.c.output(f.t).to_vec();
        p.c.close(f.t);
        let mut m = ScreenModel::new(cols, rows);
        m.feed(&raw);
        let screen = m.rows();
        let found = extract(agent, &screen);
        let labels = |v: &Value| -> Vec<String> {
            v["expect"]["options"]
                .as_array()
                .map(|a| a.iter().map(|s| s.as_str().unwrap().to_string()).collect())
                .unwrap_or_default()
        };
        // As the Daemon classifies: on the model (its grid width, cells and caret), and the
        // image count as `prompt_fixtures.rs` compares it.
        let got = json!({
            "composer": composer_on(agent, &m),
            "images": composer_images_on(agent, &m),
            "options": found.as_ref().map(|f| f.options.iter().map(|o| o.label.clone()).collect::<Vec<_>>()).unwrap_or_default(),
        });
        let want = json!({
            "composer": meta["composer"],
            "images": meta["images"].as_u64(),
            "options": labels(&meta),
        });
        if got != want {
            // What ConPTY delivered against the source as a Linux PTY gives it, row by row.
            let mut linux = ScreenModel::new(cols, rows);
            linux.feed(&fs::read(fixture(name)).unwrap());
            let linux_rows = linux.rows();
            let diff: Vec<String> = (0..screen.len().max(linux_rows.len()))
                .filter_map(|i| {
                    let (c, l) = (screen.get(i), linux_rows.get(i));
                    (c != l).then(|| format!("r{i}: conpty={c:?}\n     linux ={l:?}"))
                })
                .collect();
            bad.push(format!(
                "{name}: got {got} want {want} caret conpty={:?} linux={:?} linuxComposer={}\n{}\n-- conpty rows --\n{}",
                m.caret_past_blank(),
                linux.caret_past_blank(),
                composer_on(agent, &linux),
                diff.join("\n"),
                screen.join("\n")
            ));
        }
        if let Some(d) = &out_dir {
            fs::write(d.join(format!("{name}.raw")), &raw).unwrap();
            let mut side = meta.clone();
            side["synthetic"] = json!(true);
            side["via"] = json!("conpty");
            side["windowsBuild"] = json!(build);
            side["source"] = json!(format!(
                "{name}.raw drawn by the console fake through ConPTY on Windows build {build} \
                 (crates/xshelld/tests/windows_submit.rs conpty_renders_fixtures), as the Daemon read it"
            ));
            fs::write(
                d.join(format!("{name}.json")),
                serde_json::to_string_pretty(&side).unwrap() + "\n",
            )
            .unwrap();
        }
    }
    fact(
        "W15",
        &format!("fixtures={} mismatches={}", names.len(), bad.len()),
    );
    for b in &bad {
        fact("W15", &format!("mismatch {}", b.lines().next().unwrap()));
    }
    assert!(bad.is_empty(), "{}", bad.join("\n\n"));
}

// ── W17: real agents (HITL) ───────────────────────────────────────────────

/// For a Windows machine with a logged-in agent only (HITL H4): run with
/// `AGENT=claude|codex cargo test -p xshelld --test windows_submit hitl_real_agent_probe --
/// --ignored --nocapture`. It opens the real agent through a Daemon that takes replies (the
/// test hook), waits up to 60 s for its composer, and writes to `$XSHELL_HITL_OUT` (or a
/// temp directory it prints): the output, the screen, the bracketed paste mode and the
/// build; then one two-line reply, its outcome and the screen after.
#[test]
#[ignore]
fn hitl_real_agent_probe() {
    let agent = std::env::var("AGENT").unwrap_or_else(|_| "claude".into());
    let out = std::env::var_os("XSHELL_HITL_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join(format!("xshell-hitl-{}", Uuid::new_v4())));
    fs::create_dir_all(&out).unwrap();
    let h = TestHome::new();
    let mut p = Probe::with(h, &[("XSHELLD_TEST_READER_IMAGE", "claude.exe")]);
    let dir = std::env::current_dir().unwrap();
    let spec = LaunchSpec {
        agent: (agent != "claude").then(|| agent.clone()),
        ..claude_spec(&dir)
    };
    let (cols, rows) = (100, 30);
    let t = Uuid::new_v4();
    p.c.open_sized(t, spec, cols, rows);
    p.c.attach(t);
    let who = if agent == "codex" {
        HookAgent::Codex
    } else {
        HookAgent::Claude
    };
    let screen = |raw: &[u8]| {
        let mut m = ScreenModel::new(cols, rows);
        m.feed(raw);
        (m.rows(), m.bracketed_paste())
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    while !composer(who, &screen(p.c.output(t)).0) && Instant::now() < deadline {
        p.c.settle(t, ms(500));
    }
    p.c.settle(t, ms(1500));
    let raw = p.c.output(t).to_vec();
    let (rows_before, paste) = screen(&raw);
    fs::write(out.join(format!("{agent}-composer.raw")), &raw).unwrap();
    let sent = send_reply(
        &mut p.c,
        ClientMsg::TermSubmit {
            reply: Uuid::new_v4(),
            handled_completion_id: None,
            terminal: t,
            text: "Reply with the single word ok.\nThis is the second line.".into(),
            files: vec![],
        },
    );
    let r = outcome_or_cancel(&mut p.c, sent, Duration::from_secs(5));
    p.c.settle(t, ms(3000));
    let after = p.c.output(t).to_vec();
    fs::write(out.join(format!("{agent}-after.raw")), &after).unwrap();
    let report = json!({
        "agent": agent,
        "build": windows_build(),
        "cols": cols,
        "rows": rows,
        "composer": composer(who, &rows_before),
        "bracketedPaste": paste,
        "screen": rows_before,
        "reply": format!("{r:?}"),
        "screenAfter": screen(&after).0,
    });
    fs::write(
        out.join(format!("{agent}-report.json")),
        serde_json::to_string_pretty(&report).unwrap(),
    )
    .unwrap();
    println!("HITL dumps in {}", out.display());
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    p.c.close(t);
}

// ── W1 (Lesani/xshell#40, #65): real agents and load, env-gated ──────────
//
// None of these runs in the normal native suite: the helper returns at once without its
// variable, and the rest are `#[ignore]` and also return without theirs. They measure what
// the reply gate and the settle assume, on the agents themselves:
// - `helper_mode_watch`: the input mode of a Terminal's console, sampled about every
//   millisecond for its whole run (H4: does an agent change it while its composer is up);
// - `real_agent_driver`: a Daemon that takes replies (the test hook), driven by a script
//   against a real Claude Code or Codex, logging every change of what the Daemon reads on
//   the screen, the replies' states and the input mode, with time stamps on one clock;
// - `enter_own_read_under_load`: #65, replies to the console fake under CPU load, where
//   each one's Enter must arrive in a read of its own.

/// Not a test unless `XSHELLD_WIN_MODEWATCH=<pid>` (and `XSHELLD_WIN_MODEWATCH_OUT=<file>`):
/// then it attaches to the console `<pid>` runs on and logs that console's input mode to the
/// file: `<unix ms> start mode=0x…`, a line on each change, `alive` every 5 s, and `gone`
/// when the console is. It only reads (`GetConsoleMode`); it stops when `<file>.stop`
/// exists.
#[test]
fn helper_mode_watch() {
    let Ok(pid) = std::env::var("XSHELLD_WIN_MODEWATCH") else {
        return;
    };
    let out = PathBuf::from(std::env::var_os("XSHELLD_WIN_MODEWATCH_OUT").unwrap());
    modewatch::run(pid.parse().unwrap(), &out);
}

mod modewatch {
    use std::fs;
    use std::io::Write;
    use std::path::Path;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{GetLastError, GENERIC_READ, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::*;

    unsafe extern "system" fn ignore(_: u32) -> windows_sys::core::BOOL {
        1
    }

    pub fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    fn log(out: &Path, line: &str) {
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(out) {
            let _ = writeln!(f, "{} {line}", now_ms());
        }
    }

    pub fn run(pid: u32, out: &Path) -> ! {
        unsafe { FreeConsole() };
        if unsafe { AttachConsole(pid) } == 0 {
            log(out, &format!("error attach {}", unsafe { GetLastError() }));
            std::process::exit(1);
        }
        unsafe { SetConsoleCtrlHandler(Some(ignore), 1) };
        let name: Vec<u16> = "CONIN$".encode_utf16().chain([0]).collect();
        let h = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if h.is_null() || h as isize == -1 {
            log(out, &format!("error conin {}", unsafe { GetLastError() }));
            std::process::exit(1);
        }
        let stop = out.with_extension("stop");
        let mode = |h: HANDLE| {
            let mut m = 0u32;
            (unsafe { GetConsoleMode(h, &mut m) } != 0).then_some(m)
        };
        let Some(mut last) = mode(h) else {
            log(out, &format!("error mode {}", unsafe { GetLastError() }));
            std::process::exit(1);
        };
        log(
            out,
            &format!("start mode=0x{last:08x} vt={}", last & 0x200 != 0),
        );
        let (mut samples, mut alive) = (0u64, Instant::now());
        loop {
            std::thread::sleep(Duration::from_micros(500));
            samples += 1;
            let Some(m) = mode(h) else {
                log(out, &format!("gone samples={samples}"));
                std::process::exit(0);
            };
            if m != last {
                log(
                    out,
                    &format!(
                        "mode=0x{m:08x} vt={} prev=0x{last:08x} samples={samples}",
                        m & 0x200 != 0
                    ),
                );
                last = m;
            }
            if alive.elapsed() >= Duration::from_secs(5) {
                alive = Instant::now();
                log(out, &format!("alive mode=0x{last:08x} samples={samples}"));
                if stop.exists() {
                    std::process::exit(0);
                }
            }
        }
    }
}

/// CPU load: `n` threads spinning until dropped.
struct Load {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    threads: Vec<std::thread::JoinHandle<u64>>,
}

impl Load {
    fn start(n: usize) -> Load {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let threads = (0..n)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    let mut x = 0u64;
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        for i in 0..100_000u64 {
                            x = std::hint::black_box(
                                x.wrapping_mul(6364136223846793005).wrapping_add(i),
                            );
                        }
                    }
                    x
                })
            })
            .collect();
        Load { stop, threads }
    }
}

impl Drop for Load {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// #65 (P5 as amended, A7, B6): 30 replies (`XSHELL_LOAD_REPLIES` to change it; a two-line
/// text each) to the console fake (a `ReadConsoleW` VT reader) while 3 threads
/// (`XSHELL_LOAD_THREADS`) spin, the Daemon settling as for real agents. The fake latches
/// its echo of each paste (`echo-paste hold`): while it is held no Enter may arrive (the
/// Daemon presses Enter only on the composer's evidence of the whole paste, A3); then it is
/// released. Every third reply, the readings at Enter are made stale first (a helper slower
/// than `mode_fresh` while the file `slow` exists, B6/A8): Enter waits for a fresh one. The
/// next reply goes only after the submit's echo (`echo on`). Every reply must be sent,
/// exactly once, and the console must read exactly the expected bytes. FACT `L65` per
/// reply: whether Enter had a read of its own (not guaranteed by ConPTY, F17), the reads,
/// the outcome; then a summary. Part of every native Windows run.
#[test]
fn replies_exact_once_under_load() {
    let n = std::env::var("XSHELL_LOAD_REPLIES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(30);
    let threads = std::env::var("XSHELL_LOAD_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    let settle = true;
    let h = TestHome::new();
    let slow = h.dir.path().join("slow");
    let sim = format!("slow-while:{}:300", slow.display());
    let exe = std::env::current_exe().unwrap();
    for agent in ["claude", "codex"] {
        h.script(
            agent,
            &format!(
                "set XSHELLD_WIN_FAKE=vtw\n\"{}\" --exact helper_console_agent --nocapture --test-threads=1 >NUL 2>&1",
                exe.display()
            ),
        );
    }
    let mut p = Probe::with(
        h,
        &[
            ("XSHELLD_TEST_SUBMIT_SETTLE", "on"),
            ("XSHELLD_TEST_CONSOLE_MODE", &sim),
        ],
    );
    let f = p.ready("claude");
    f.run("echo on");
    f.run("echo-paste hold");
    let start = f.input().len();
    let mut want_bytes = Vec::new();
    let load = Load::start(threads);
    let (mut shared, mut failed, mut ms_all) = (0, 0, Vec::new());
    let (mut early_enters, mut stale_enters) = (0, 0);
    let mut want_submits = Vec::new();
    let held = |f: &Fake| {
        String::from_utf8(f.file("echo.log"))
            .unwrap()
            .lines()
            .filter(|l| *l == "paste-held")
            .count()
    };
    let stale_enter = |p: &Probe| p.trace().iter().filter(|l| *l == "stale Enter").count();
    for i in 0..n {
        let before = f.input().len();
        let submits_before = f.submits().len();
        let text = format!("load {i:02}\nsecond é line");
        let t0 = Instant::now();
        let r = send_reply(
            &mut p.c,
            ClientMsg::TermSubmit {
                reply: Uuid::new_v4(),
                handled_completion_id: None,
                terminal: f.t,
                text: text.clone(),
                files: vec![],
            },
        );
        // The whole paste read, its echo latched: no Enter while it is held (past the
        // Daemon's pause before Enter).
        assert!(wait_until(T, || held(&f) > i), "{i}: the paste never came");
        std::thread::sleep(ms(250));
        let early = f.submits().len() > submits_before || f.input()[before..].contains(&b'\r');
        if early {
            early_enters += 1;
        }
        let staled = i % 3 == 2;
        let stale_before = stale_enter(&p);
        if staled {
            fs::write(&slow, "").unwrap();
        }
        fs::write(f.dir.join("release.paste"), b"").unwrap();
        if staled {
            // Enter's readings are stale until the file goes.
            let seen = wait_until(Duration::from_secs(5), || stale_enter(&p) > stale_before);
            fs::remove_file(&slow).unwrap();
            if seen {
                stale_enters += 1;
            }
        }
        let r = outcome_or_cancel(&mut p.c, r, Duration::from_secs(10));
        let took = t0.elapsed().as_millis() as u64;
        let want = typed(&text);
        want_bytes.extend_from_slice(&want);
        wait_until(T, || f.input().len() >= before + want.len());
        let input = f.input();
        let starts = f.read_starts();
        let enter_at = before + want.len() - 1;
        let own = starts.contains(&enter_at) && input.get(enter_at) == Some(&b'\r');
        let mine: Vec<usize> = starts
            .iter()
            .filter(|&&s| s >= before)
            .map(|s| s - before)
            .collect();
        if r.is_ok() {
            want_submits.push(text.clone());
            ms_all.push(took);
        } else {
            failed += 1;
        }
        if !own && r.is_ok() {
            shared += 1;
        }
        fact(
            "L65",
            &format!(
                "i={i} settle={settle} threads={threads} reply={r:?} ms={took} earlyEnter={early} staleAtEnter={staled} enterOwnRead={own} reads={mine:?} len={}",
                want.len()
            ),
        );
        // The echo's empty composer comes 300 ms after the submit.
        std::thread::sleep(ms(400));
    }
    drop(load);
    let submits = f.wait_submits(want_submits.len());
    let (p50, max) = spread(ms_all);
    fact(
        "L65",
        &format!(
            "summary n={n} settle={settle} threads={threads} sent={} failed={failed} earlyEnters={early_enters} staleAtEnter={stale_enters}/{} enterShared={shared} submits={} exact={} p50Ms={p50} maxMs={max}",
            n - failed,
            n / 3,
            submits.len(),
            submits == want_submits
        ),
    );
    assert_eq!(early_enters, 0, "no Enter before the paste's echo");
    assert_eq!(stale_enters, n / 3, "stale readings at Enter were injected");
    assert_eq!(failed, 0, "every reply is sent");
    assert_eq!(submits, want_submits);
    assert_eq!(esc(&f.input()[start..]), esc(&want_bytes));
}

/// A8: a reading of the input mode that is stale by the time of the write (a helper slower
/// than `mode_fresh`, simulated while a file exists) allows no write: the reply is not
/// typed while the readings are stale, the readings are taken again, and once they are
/// fresh the reply goes through once, byte for byte.
#[test]
fn stale_readings_then_fresh_deliver_once() {
    let h = TestHome::new();
    let slow = h.dir.path().join("slow");
    fs::write(&slow, "").unwrap();
    let sim = format!("slow-while:{}:300", slow.display());
    let exe = std::env::current_exe().unwrap();
    h.script(
        "claude",
        &format!(
            "set XSHELLD_WIN_FAKE=vtw\n\"{}\" --exact helper_console_agent --nocapture --test-threads=1 >NUL 2>&1",
            exe.display()
        ),
    );
    let mut p = Probe::with(h, &[("XSHELLD_TEST_CONSOLE_MODE", &sim)]);
    let f = p.ready("claude");
    let text = "stale then fresh";
    let r = send_reply(
        &mut p.c,
        ClientMsg::TermSubmit {
            reply: Uuid::new_v4(),
            handled_completion_id: None,
            terminal: f.t,
            text: text.into(),
            files: vec![],
        },
    );
    assert!(
        wait_until(T, || p.trace().iter().any(|l| l == "stale Paste")),
        "{:?}",
        p.trace()
    );
    // Stale so far: nothing typed.
    assert!(f.input().is_empty(), "{}", esc(&f.input()));
    fs::remove_file(&slow).unwrap();
    let out = outcome_or_cancel(&mut p.c, r, Duration::from_secs(10));
    let readings = p.readings();
    fact(
        "M10",
        &format!(
            "reply={out:?} stale={} readings={:?}",
            p.trace().iter().filter(|l| l.starts_with("stale")).count(),
            readings
                .iter()
                .map(|r| format!("{}:{:?}:{}ms", r.step, r.vt, r.ms))
                .collect::<Vec<_>>()
        ),
    );
    assert_eq!(out, Ok(Value::Null));
    let want = typed(text);
    assert_eq!(esc(&f.wait_input(want.len())), esc(&want));
    std::thread::sleep(ms(300));
    assert_eq!(esc(&f.input()), esc(&want), "typed once");
    assert_eq!(f.submits(), [text]);
}

/// `\r`, `\n`, `\t`, `\e` (ESC), `\xHH` and `\\` in a driver script's text.
fn unesc(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('r') => out.push('\r'),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('e') => out.push('\x1b'),
            Some('x') => {
                let h: String = [it.next().unwrap(), it.next().unwrap()].iter().collect();
                out.push(char::from(u8::from_str_radix(&h, 16).unwrap()));
            }
            Some(o) => out.push(o),
            None => out.push('\\'),
        }
    }
    out
}

/// What the driver reads of the screen, as the Daemon would (its own model of the output).
#[derive(Debug, Clone, PartialEq)]
struct Seen {
    composer: bool,
    empty: bool,
    paste: bool,
    text: Option<String>,
    /// A row says `esc to interrupt` (both agents, while they work).
    busy: bool,
    /// What the Daemon lists: the Agent Status and whether a Permission Prompt is current.
    status: Option<String>,
    prompt: bool,
}

struct DriverTerm {
    t: Uuid,
    agent: HookAgent,
    label: String,
    cols: u16,
    rows: u16,
    model: ScreenModel,
    fed: usize,
    watcher: Option<std::process::Child>,
    watch_log: PathBuf,
    status: Option<String>,
    prompt: bool,
    session: Option<String>,
    session_mark: Option<String>,
}

/// The test home's `.claude\projects`, a junction to the real user's: the Daemon (whose home
/// is the test home) reads the session files the real Claude Code writes (in the user's
/// profile), as an installed Daemon does. Only the projects directory, never a credential.
/// Removed (the link only) before the test home goes.
struct ProjectsLink(PathBuf);

impl ProjectsLink {
    fn new(h: &TestHome) -> Option<ProjectsLink> {
        let real = PathBuf::from(std::env::var_os("USERPROFILE")?)
            .join(".claude")
            .join("projects");
        let link = h.home().join(".claude").join("projects");
        fs::create_dir_all(link.parent()?).ok()?;
        let ok = std::process::Command::new("cmd.exe")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(&link)
            .arg(&real)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        ok.then_some(ProjectsLink(link))
    }
}

impl Drop for ProjectsLink {
    fn drop(&mut self) {
        // A junction is removed as a directory, without its target's contents.
        let _ = fs::remove_dir(&self.0);
    }
}

/// The scripted real-agent driver (see `real_agent_driver`).
struct Driver {
    /// Dropped before the test home.
    link: Option<ProjectsLink>,
    _h: TestHome,
    env: Vec<(String, String)>,
    d: Daemon,
    c: Client,
    out: PathBuf,
    trace: PathBuf,
    cwd: Option<PathBuf>,
    term: Option<DriverTerm>,
    seen: Option<Seen>,
    settled_at: Instant,
    log_at: usize,
    replies: std::collections::HashMap<String, SentReply>,
    load: Option<Load>,
    start_ms: u64,
    dumps: usize,
}

impl Driver {
    fn new(out: &Path, env: &[(String, String)]) -> Driver {
        let h = TestHome::new();
        let trace = out.join("trace.log");
        let ts = trace.to_string_lossy().into_owned();
        let mut all: Vec<(&str, &str)> = vec![
            ("XSHELLD_TEST_SUBMIT", "1"),
            ("XSHELLD_TEST_SUBMIT_TRACE", ts.as_str()),
        ];
        all.extend(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        let link = ProjectsLink::new(&h);
        let d = Daemon::start_with(&h, &all);
        let mut c = Client::connect(&h.pipe);
        c.hello();
        let dr = Driver {
            link,
            _h: h,
            env: env.to_vec(),
            d,
            c,
            out: out.to_path_buf(),
            trace,
            cwd: None,
            term: None,
            seen: None,
            settled_at: Instant::now(),
            log_at: 0,
            replies: Default::default(),
            load: None,
            start_ms: modewatch::now_ms(),
            dumps: 0,
        };
        dr.ev(&format!(
            "daemon build={} env={env:?} pid={} projectsLink={}",
            windows_build(),
            dr.d.pid(),
            dr.link.is_some()
        ));
        dr
    }

    /// Stop the Daemon as the Desktop's quit does and start it again on the same home: the
    /// open Terminal is restored (its agent resumed in its session), and re-attached.
    fn restart(&mut self) {
        let old = self.d.pid();
        self.d.stop();
        let code = self.d.wait_exit(Duration::from_secs(30));
        let trace = self.trace.to_string_lossy().into_owned();
        let mut all: Vec<(&str, &str)> = vec![
            ("XSHELLD_TEST_SUBMIT", "1"),
            ("XSHELLD_TEST_SUBMIT_TRACE", trace.as_str()),
        ];
        all.extend(self.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        self.d = Daemon::start_with(&self._h, &all);
        self.c = Client::connect(&self._h.pipe);
        let (_, list) = self.c.hello();
        self.log_at = 0;
        let pid = self.d.pid();
        if let Some(t) = self.term.as_mut() {
            let _ = fs::write(t.watch_log.with_extension("stop"), "");
            t.watcher = None;
            t.model = ScreenModel::new(t.cols, t.rows);
            t.fed = 0;
            t.status = None;
            t.prompt = false;
            let id = t.t;
            let info = list.iter().find(|i| i.terminal == id);
            let restored = info.map(|i| (i.pid, i.spec.session_id.clone()));
            t.session = restored.as_ref().and_then(|r| r.1.clone());
            self.ev(&format!(
                "restored terminal={id} (pid, session)={restored:?}"
            ));
            if info.is_some() {
                self.c.attach(id);
            }
        }
        self.seen = None;
        self.ev(&format!("restarted old={old} exit={code:?} pid={pid}"));
    }

    fn ev(&self, line: &str) {
        let l = format!("{} {line}", modewatch::now_ms());
        eprintln!("EV {l}");
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.out.join("events.log"))
        {
            use std::io::Write;
            let _ = writeln!(f, "{l}");
        }
    }

    fn term(&mut self) -> &mut DriverTerm {
        self.term.as_mut().expect("no terminal open")
    }

    /// Read what came for `within`, then look at the screen.
    fn pump(&mut self, within: Duration) {
        self.c.try_msg(within, |_| false);
        self.observe();
    }

    fn observe(&mut self) {
        let Some(t) = self.term.as_mut() else {
            return;
        };
        let id = t.t;
        let out = self.c.output(id);
        if out.len() > t.fed {
            t.model.feed(&out[t.fed..]);
            t.fed = out.len();
        }
        let mut notes = Vec::new();
        while self.log_at < self.c.log.len() {
            match &self.c.log[self.log_at] {
                ServerMsg::Terminals { list } => {
                    if let Some(i) = list.iter().find(|i| i.terminal == id) {
                        if i.spec.session_id != t.session {
                            notes.push(format!("listed session={:?}", i.spec.session_id));
                            t.session = i.spec.session_id.clone();
                        }
                        let st = i.agent_status.map(|s| format!("{s:?}"));
                        let pr = i.permission_prompt.is_some();
                        if st != t.status || pr != t.prompt {
                            notes.push(format!(
                                "listed status={st:?} prompt={pr} detail={:?}",
                                i.permission_prompt.as_ref().map(|p| format!("{p:?}")
                                    .chars()
                                    .take(300)
                                    .collect::<String>())
                            ));
                            t.status = st;
                            t.prompt = pr;
                        }
                    }
                }
                ServerMsg::TermExit { terminal, code } if *terminal == id => {
                    notes.push(format!("exit code={code}"))
                }
                ServerMsg::TermSubmitState { .. } | ServerMsg::Error { .. } => {
                    notes.push(format!("msg {:?}", self.c.log[self.log_at]))
                }
                _ => {}
            }
            self.log_at += 1;
        }
        let m = &t.model;
        let rows = m.rows();
        let seen = Seen {
            composer: composer_on(t.agent, m),
            empty: xshell_core::prompt::composer_empty_on(t.agent, m),
            paste: m.bracketed_paste(),
            text: composer_text_on(t.agent, m),
            busy: rows.iter().any(|r| r.contains("esc to interrupt")),
            status: t.status.clone(),
            prompt: t.prompt,
        };
        for n in notes {
            self.ev(&n);
        }
        if self.seen.as_ref() != Some(&seen) {
            self.settled_at = Instant::now();
            self.ev(&format!(
                "seen composer={} empty={} paste={} busy={} status={:?} prompt={} text={:?}",
                seen.composer,
                seen.empty,
                seen.paste,
                seen.busy,
                seen.status,
                seen.prompt,
                seen.text
                    .as_deref()
                    .map(|s| s.chars().take(120).collect::<String>())
            ));
            self.screens("change");
            self.seen = Some(seen);
        }
    }

    /// The screen rows as now, appended to `screens.jsonl`.
    fn screens(&self, why: &str) {
        let Some(t) = self.term.as_ref() else { return };
        let line = json!({
            "ms": modewatch::now_ms(),
            "why": why,
            "label": t.label,
            "cols": t.cols,
            "rows": t.model.rows(),
            "caret": t.model.caret(),
            "paste": t.model.bracketed_paste(),
            "composer": composer_on(t.agent, &t.model),
            "text": composer_text_on(t.agent, &t.model),
        });
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.out.join("screens.jsonl"))
        {
            use std::io::Write;
            let _ = writeln!(f, "{line}");
        }
    }

    fn cond(&self, cond: &str) -> bool {
        let Some(s) = &self.seen else { return false };
        let quiet = self.settled_at.elapsed();
        match cond {
            "composer" => s.composer,
            "empty" => s.composer && s.empty,
            "idle" => s.composer && s.empty && !s.busy && quiet >= ms(1500),
            "busy" => s.busy,
            "notcomposer" => !s.composer,
            "prompt" => s.prompt,
            "never" => false,
            // The listed Agent Status, e.g. `status:Working` (#153).
            c if c.starts_with("status:") => s.status.as_deref() == Some(&c[7..]),
            // The listed session id differs from the one at `session-mark`.
            "session-changed" => self
                .term
                .as_ref()
                .is_some_and(|t| t.session.is_some() && t.session != t.session_mark),
            c if c.starts_with("text:") => {
                let needle = &c[5..];
                self.term
                    .as_ref()
                    .is_some_and(|t| t.model.rows().iter().any(|r| r.contains(needle)))
            }
            c => panic!("unknown condition {c}"),
        }
    }

    /// Watch until `cond` holds (true) or `secs` passed (false).
    fn until(&mut self, secs: u64, cond: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            self.pump(ms(50));
            if self.cond(cond) {
                self.ev(&format!("until {cond} ok"));
                return true;
            }
            if Instant::now() >= deadline {
                self.ev(&format!("until {cond} timeout {secs}s"));
                return false;
            }
        }
    }

    fn send(&mut self, label: &str, text: &str) {
        let t = self.term().t;
        let r = send_reply(
            &mut self.c,
            ClientMsg::TermSubmit {
                reply: Uuid::new_v4(),
                handled_completion_id: None,
                terminal: t,
                text: text.into(),
                files: vec![],
            },
        );
        self.ev(&format!("send {label} reply={} text={text:?}", r.reply));
        self.replies.insert(label.to_string(), r);
    }

    /// Poll `label`'s state until it is final or `secs` passed; logs each state. The final
    /// state, if any.
    fn await_reply(&mut self, label: &str, secs: u64) -> Option<ReplyState> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        let mut r = self.replies.remove(label).expect("no such reply");
        let mut last: Option<String> = None;
        let fin = loop {
            if r.admitted.is_none() {
                if let Some(a) = self.c.try_res(r.req, ms(50)) {
                    let a = a.map(|v| serde_json::from_value::<SubmitAccepted>(v).unwrap().state);
                    self.ev(&format!("reply {label} admitted {a:?}"));
                    r.admitted = Some(a);
                }
            }
            match &r.admitted {
                Some(Err(_)) => break None,
                Some(Ok(_)) => {
                    let v = self
                        .c
                        .request(&ClientMsg::TermSubmitStatus {
                            terminal: r.terminal,
                            replies: vec![r.reply],
                        })
                        .unwrap();
                    let mut list: Vec<ReplyStatusEntry> = serde_json::from_value(v).unwrap();
                    let s = list.remove(0).state;
                    let now = format!("{s:?}");
                    if last.as_deref() != Some(now.as_str()) {
                        self.ev(&format!("reply {label} state {now}"));
                        last = Some(now);
                    }
                    if s.is_final() {
                        break Some(s);
                    }
                }
                None => {}
            }
            self.pump(ms(30));
            if Instant::now() >= deadline {
                self.ev(&format!("reply {label} not final after {secs}s"));
                self.replies.insert(label.to_string(), r);
                return None;
            }
        };
        fin
    }

    fn open(&mut self, agent: &str, cols: u16, rows: u16, params: &str) {
        self.open_session(agent, cols, rows, params, None)
    }

    /// The newest Claude Code session file's id (`~/.claude/projects/*/<id>.jsonl`).
    fn last_claude_session(&self) -> Option<String> {
        let home = PathBuf::from(std::env::var_os("USERPROFILE")?);
        let mut best: Option<(std::time::SystemTime, String)> = None;
        for d in fs::read_dir(home.join(".claude").join("projects"))
            .ok()?
            .flatten()
        {
            for f in fs::read_dir(d.path()).into_iter().flatten().flatten() {
                let p = f.path();
                if p.extension().is_some_and(|x| x == "jsonl") {
                    let m = f.metadata().and_then(|m| m.modified()).ok()?;
                    let id = p.file_stem()?.to_string_lossy().into_owned();
                    if best.as_ref().is_none_or(|(t, _)| m > *t) {
                        best = Some((m, id));
                    }
                }
            }
        }
        best.map(|(_, id)| id)
    }

    fn open_session(
        &mut self,
        agent: &str,
        cols: u16,
        rows: u16,
        params: &str,
        session: Option<String>,
    ) {
        let label = format!("{agent}{}", self.dumps);
        let cwd = self
            .cwd
            .clone()
            .unwrap_or_else(|| self._h.project(&format!("proj-{agent}")));
        fs::create_dir_all(&cwd).unwrap();
        let spec = LaunchSpec {
            agent: (agent != "claude").then(|| agent.to_string()),
            startup_parameters: (!params.is_empty()).then(|| vec![params.to_string()]),
            session_id: session.clone(),
            ..claude_spec(&cwd)
        };
        if let Some(sid) = &session {
            self.ev(&format!("open session {sid}"));
        }
        let t = Uuid::new_v4();
        let t0 = Instant::now();
        let pid = self.c.open_sized(t, spec, cols, rows);
        self.c.attach(t);
        let watch_log = self.out.join(format!("modes-{label}.log"));
        use std::os::windows::process::CommandExt;
        let watcher = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "helper_mode_watch",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("XSHELLD_WIN_MODEWATCH", pid.to_string())
            .env("XSHELLD_WIN_MODEWATCH_OUT", &watch_log)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(0x0000_0008)
            .spawn()
            .ok();
        self.ev(&format!(
            "open {agent} {cols}x{rows} params={params:?} cwd={} pid={pid} openMs={} terminal={t}",
            cwd.display(),
            t0.elapsed().as_millis()
        ));
        self.term = Some(DriverTerm {
            t,
            agent: if agent == "codex" {
                HookAgent::Codex
            } else {
                HookAgent::Claude
            },
            label,
            cols,
            rows,
            model: ScreenModel::new(cols, rows),
            fed: 0,
            watcher,
            watch_log,
            status: None,
            prompt: false,
            session: None,
            session_mark: None,
        });
        self.seen = None;
    }

    fn close(&mut self) {
        if let Some(mut t) = self.term.take() {
            let _ = fs::write(t.watch_log.with_extension("stop"), "");
            let _ = self.c.request(&ClientMsg::TermClose { terminal: t.t });
            if let Some(w) = t.watcher.as_mut() {
                if !wait_until(Duration::from_secs(8), || {
                    matches!(w.try_wait(), Ok(Some(_)))
                }) {
                    let _ = w.kill();
                }
                let _ = w.wait();
            }
            self.ev(&format!("closed {}", t.label));
        }
        self.seen = None;
    }

    fn dump(&mut self, label: &str) {
        self.pump(ms(10));
        self.dumps += 1;
        let Some(t) = self.term.as_ref() else { return };
        let raw = self.c.output(t.t).to_vec();
        fs::write(
            self.out.join(format!("{:02}-{label}.raw", self.dumps)),
            &raw,
        )
        .unwrap();
        let m = &t.model;
        let v = json!({
            "label": label,
            "agent": format!("{:?}", t.agent),
            "cols": t.cols, "rows": t.rows,
            "composer": composer_on(t.agent, m),
            "empty": xshell_core::prompt::composer_empty_on(t.agent, m),
            "text": composer_text_on(t.agent, m),
            "paste": m.bracketed_paste(),
            "caret": m.caret(),
            "screen": m.rows(),
            "rawLen": raw.len(),
        });
        fs::write(
            self.out.join(format!("{:02}-{label}.json", self.dumps)),
            serde_json::to_string_pretty(&v).unwrap(),
        )
        .unwrap();
        self.ev(&format!(
            "dump {label} composer={} empty={} paste={} text={:?}",
            v["composer"], v["empty"], v["paste"], v["text"]
        ));
    }

    /// Copy what the agents wrote since the driver started: Claude Code's and Codex's
    /// session files (the conversation, never a credential).
    fn collect(&self) {
        let home = PathBuf::from(std::env::var_os("USERPROFILE").unwrap());
        let dst = self.out.join("transcripts");
        fs::create_dir_all(&dst).unwrap();
        fn walk(dir: &Path, since: u64, found: &mut Vec<PathBuf>) {
            let Ok(rd) = fs::read_dir(dir) else { return };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, since, found);
                } else if p.extension().is_some_and(|x| x == "jsonl") {
                    let m = e
                        .metadata()
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_millis() as u64);
                    if m >= since {
                        found.push(p);
                    }
                }
            }
        }
        let mut found = Vec::new();
        walk(
            &home.join(".claude").join("projects"),
            self.start_ms,
            &mut found,
        );
        walk(
            &home.join(".codex").join("sessions"),
            self.start_ms,
            &mut found,
        );
        for p in &found {
            let name = p
                .strip_prefix(&home)
                .unwrap()
                .to_string_lossy()
                .replace(['\\', '/', ':'], "_");
            let _ = fs::copy(p, dst.join(name));
        }
        self.ev(&format!("collected {} session files", found.len()));
    }

    fn step(&mut self, line: &str) {
        self.ev(&format!("step {line}"));
        let (cmd, rest) = line.split_once(' ').unwrap_or((line, ""));
        let words: Vec<&str> = rest.split_whitespace().collect();
        match cmd {
            "cwd" => self.cwd = Some(PathBuf::from(rest)),
            "open" => {
                let mut it = rest.splitn(4, ' ');
                let agent = it.next().unwrap();
                let cols = it.next().unwrap().parse().unwrap();
                let rows = it.next().unwrap().parse().unwrap();
                self.open(agent, cols, rows, it.next().unwrap_or("").trim());
            }
            // Resume the newest Claude Code session, as a restored Terminal is started.
            "open-last" => {
                let mut it = rest.splitn(4, ' ');
                let agent = it.next().unwrap();
                let cols = it.next().unwrap().parse().unwrap();
                let rows = it.next().unwrap().parse().unwrap();
                let sid = self.last_claude_session();
                self.open_session(agent, cols, rows, it.next().unwrap_or("").trim(), sid);
            }
            "until" => {
                self.until(words[0].parse().unwrap(), &rest[words[0].len() + 1..]);
            }
            "watch" => {
                self.until(words[0].parse().unwrap(), "never");
            }
            "sleep" => self.pump(ms(words[0].parse().unwrap())),
            "dump" => self.dump(rest),
            "mark" => self.ev(&format!("mark {rest}")),
            "session-mark" => {
                let t = self.term();
                t.session_mark = t.session.clone();
                let m = t.session_mark.clone();
                self.ev(&format!("session-mark {m:?}"));
            }
            "input" => {
                let t = self.term().t;
                self.c.input(t, &unesc(rest));
            }
            "resize" => {
                let (cols, rows) = (words[0].parse().unwrap(), words[1].parse().unwrap());
                let t = self.term().t;
                self.c
                    .request(&ClientMsg::TermResize {
                        terminal: t,
                        cols,
                        rows,
                    })
                    .unwrap();
                let tm = self.term();
                tm.cols = cols;
                tm.rows = rows;
                tm.model.resize(cols, rows);
            }
            "send" => {
                let label = words[0];
                self.send(label, &unesc(&rest[label.len() + 1..]));
            }
            "await" => {
                let s = self.await_reply(words[0], words[1].parse().unwrap());
                self.ev(&format!("FACT R {} final={s:?}", words[0]));
            }
            "submit" => {
                let (label, secs) = (words[0], words[1]);
                let text = unesc(&rest[label.len() + secs.len() + 2..]);
                self.send(label, &text);
                let t0 = Instant::now();
                let s = self.await_reply(label, secs.parse().unwrap());
                self.ev(&format!(
                    "FACT R {label} final={s:?} ms={}",
                    t0.elapsed().as_millis()
                ));
            }
            "cancel" => {
                let r = self.replies.get(words[0]).expect("no such reply");
                let (terminal, reply) = (r.terminal, r.reply);
                let a = self
                    .c
                    .request(&ClientMsg::TermSubmitCancel { terminal, reply });
                self.ev(&format!("cancel {} -> {a:?}", words[0]));
            }
            "load" => {
                let n: usize = words[0].parse().unwrap();
                self.load = None;
                if n > 0 {
                    self.load = Some(Load::start(n));
                }
            }
            "loop" => {
                // loop <n> <secs> <template with {i}>
                let (n, secs): (usize, u64) =
                    (words[0].parse().unwrap(), words[1].parse().unwrap());
                let tpl = unesc(&rest[words[0].len() + words[1].len() + 2..]);
                let mut tally = std::collections::BTreeMap::<String, usize>::new();
                for i in 0..n {
                    if !self.until(secs, "idle") {
                        self.dump(&format!("loop{i:02}-not-idle"));
                    }
                    let label = format!("loop{i:02}");
                    let text = tpl.replace("{i}", &format!("{i:02}"));
                    self.send(&label, &text);
                    let t0 = Instant::now();
                    let s = self.await_reply(&label, secs);
                    let ms_ = t0.elapsed().as_millis();
                    self.ev(&format!("FACT R {label} final={s:?} ms={ms_}"));
                    *tally.entry(format!("{s:?}")).or_default() += 1;
                    // Its turn starts (busy) and ends (idle) before the next.
                    self.until(20, "busy");
                }
                self.until(secs, "idle");
                self.ev(&format!("FACT LOOP n={n} tally={tally:?}"));
            }
            "close" => self.close(),
            "restart" => self.restart(),
            "collect" => self.collect(),
            other => panic!("unknown step {other:?}"),
        }
    }

    fn finish(mut self) {
        self.load = None;
        self.close();
        self.collect();
        let log = self._h.log_text();
        fs::write(self.out.join("xshelld.log"), log).unwrap();
        self.ev(&format!("done trace={}", self.trace.display()));
    }
}

/// A Windows Host with real agents (W1): `XSHELL_REAL_SCRIPT=<file>` and
/// `XSHELL_REAL_OUT=<dir>`. The script, one step a line (`#` comments): `env K=V` (Daemon
/// environment, before anything else), `cwd <dir>`, `open <agent> <cols> <rows> [startup
/// parameters]`, `until <secs> composer|empty|idle|busy|notcomposer|prompt|status:<S>|session-changed|text:<s>`,
/// `session-mark`, `open-last <agent> <cols> <rows> [startup parameters]` (resume the newest
/// Claude Code session),
/// `watch <secs>`, `sleep <ms>`, `dump <label>`, `mark <text>`, `input <text>` (as a Desktop
/// types; `\r`, `\n`, `\e`, `\xHH`), `resize <cols> <rows>`, `send <label> <text>`,
/// `await <label> <secs>`, `submit <label> <secs> <text>`, `cancel <label>`, `load <threads>`,
/// `loop <n> <secs> <text with {i}>`, `close`, `restart` (the Daemon stopped as the Desktop
/// quits and started again: the Terminal restored), `collect`. Writes `events.log` (every change
/// of what the Daemon would read on the screen, the listed status and prompt, the replies'
/// states), `screens.jsonl`, `modes-*.log` (the console input mode, from
/// `helper_mode_watch`), dumps, `trace.log` (the Daemon's readings and writes),
/// `xshelld.log` and `transcripts/`.
#[test]
#[ignore]
fn real_agent_driver() {
    let Some(script) = std::env::var_os("XSHELL_REAL_SCRIPT") else {
        return;
    };
    let out = PathBuf::from(std::env::var_os("XSHELL_REAL_OUT").expect("XSHELL_REAL_OUT"));
    fs::create_dir_all(&out).unwrap();
    let text = fs::read_to_string(script).unwrap();
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    let env: Vec<(String, String)> = lines
        .iter()
        .filter_map(|l| l.strip_prefix("env "))
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let mut d = Driver::new(&out, &env);
    for l in lines.iter().filter(|l| !l.starts_with("env ")) {
        d.step(l);
    }
    d.finish();
}
