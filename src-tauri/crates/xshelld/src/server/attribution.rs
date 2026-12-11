//! Which user messages of a conversation the Daemon typed (ADR-0023, slice 7 amendment M5,
//! review 3 and 7).
//!
//! A message an agent (or `xshelld ctl`) sends is typed into the target's input with a
//! sender line the Daemon writes first. A person can type the same text, so the text alone
//! never decides who wrote a message. The Daemon remembers each message it typed:
//!
//! - **At admission** ([`Attribution::typed_as`]): the text's length in bytes and a keyed hash
//!   of it (HMAC-SHA-256 with a secret of this Daemon), the sender, and the target's session
//!   and session file.
//! - **At its Enter**, while the write locks are still held ([`Typed::at_enter`]): that file's
//!   identity (device and inode) and its end of complete lines, the **boundary**. A file not
//!   there yet (a new session's) has boundary 0 and takes the identity it first has.
//! - **Bound** to the first user entry of that file after the boundary whose text has that
//!   length and hash, in transcript order: every read resolves it by scanning the file from
//!   the boundary, whichever read comes first and whatever it shows, so a later identical
//!   message (a person's) never takes it. Several identical messages bind in the order of
//!   their Enters, each to an entry after its own boundary not taken by an earlier one.
//! - **Shown** only on that entry (same file, same place), and only while its text still has
//!   that length and hash: a file rewritten or replaced loses the attribution.
//!
//! Never attributed: a message admitted but not typed (returned, or its Enter withheld); one
//! whose target switched session between admission and Enter; one whose entry is not found
//! within [`BIND_WITHIN_MS`] of its Enter, or whose file shrank below its boundary or was
//! replaced; an entry cut to the chat cap (its hash cannot match). The safe direction is
//! always "a plain message".
//!
//! At most [`MARKS_MAX`] marks per Terminal, oldest first out; kept across restart, restore
//! and Relaunch (they are the Terminal's), dropped when the Terminal is closed or does not
//! come back. Saved to `attribution.json` beside the state file (0600, replaced whole, the
//! directory not synced: a crash may lose the newest marks, which then show as plain
//! messages). It holds the key, and per mark the session file path, its identity and
//! boundary, the time of the Enter, the length and keyed hash, the sender and the place of
//! the entry once bound; no text and no unkeyed hash. It is read bounded and checked, and
//! unbound marks past [`BIND_WITHIN_MS`] are dropped when it is read and whenever marks of
//! that Terminal change.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use uuid::Uuid;
use xshell_core::chat::{self, SessionFile};
use xshell_protocol::agent_control::ChatSender;
use xshell_protocol::msg::{ChatEntry, ChatItem};

/// Marks kept per Terminal.
pub(crate) const MARKS_MAX: usize = 64;
/// How long after its Enter a typed message's entry is looked for. A message typed while
/// the agent works is recorded when the agent takes it, which may be much later.
pub(crate) const BIND_WITHIN_MS: u64 = 30 * 60 * 1000;
/// The most bytes of a session file one resolution scans past a boundary.
const SCAN_MAX_BYTES: u64 = 8 * 1024 * 1024;
/// The largest `attribution.json` read.
const FILE_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// The most Terminals with marks read from it.
const TERMINALS_MAX: usize = 4096;
/// The longest session file path kept.
const PATH_MAX_BYTES: usize = 4096;

/// What a message is remembered by, taken when it is admitted.
#[derive(Clone, Debug)]
pub(crate) struct Typed {
    len: u32,
    mac: String,
    pub from: ChatSender,
    /// The target's session and its file at admission.
    session: Option<String>,
    file: Option<SessionFile>,
}

/// [`Typed`] with the file's identity and boundary taken at the Enter.
#[derive(Clone, Debug)]
pub(crate) struct AtEnter {
    typed: Typed,
    file: Option<(u64, u64)>,
    boundary: u64,
}

impl Typed {
    /// Takes the session file's identity and end of complete lines now (called while the
    /// Enter's write locks are held). `None`: the target has no session file to look in, so
    /// the message is never attributed.
    pub fn at_enter(self) -> Option<AtEnter> {
        let sf = self.file.as_ref()?;
        let (file, boundary) = match chat::open(sf) {
            Some(mut f) => {
                let id = chat::identity(&f)?;
                let len = f.metadata().ok()?.len();
                (Some(id), chat::complete_end(&mut f, len))
            }
            // Not there yet: the session's first message creates it.
            None => (None, 0),
        };
        Some(AtEnter {
            typed: self,
            file,
            boundary,
        })
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(rename_all = "camelCase")]
struct Mark {
    /// The session file it was typed into.
    path: String,
    /// Its identity at the Enter (`None`: not there yet; the first one seen).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file: Option<(u64, u64)>,
    /// Its end of complete lines at the Enter: the entry comes after.
    boundary: u64,
    /// How far past the boundary it was looked for without a match.
    #[serde(default)]
    scanned: u64,
    /// When its Enter was written (Unix ms).
    at_ms: u64,
    len: u32,
    mac: String,
    from: ChatSender,
    /// Once bound: the entry's place in the file (`<offset>` or `<offset>.<n>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    entry: Option<String>,
}

impl Mark {
    fn valid(&self) -> bool {
        self.path.len() <= PATH_MAX_BYTES
            && self.mac.len() == 32
            && self.mac.bytes().all(|b| b.is_ascii_hexdigit())
            && self.entry.as_ref().is_none_or(|e| e.len() <= 32)
    }

    fn expired(&self, now: u64) -> bool {
        self.entry.is_none() && now.saturating_sub(self.at_ms) > BIND_WITHIN_MS
    }
}

#[derive(Serialize, Deserialize)]
struct Stored {
    v: u32,
    key: String,
    #[serde(default)]
    marks: HashMap<Uuid, Vec<Mark>>,
}

struct St {
    key: [u8; 32],
    marks: HashMap<Uuid, Vec<Mark>>,
}

pub(crate) struct Attribution {
    /// `None`: kept in memory only (tests of the server's parts).
    path: Option<PathBuf>,
    st: Mutex<St>,
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut k = [0u8; 32];
    for (i, b) in k.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(k)
}

fn new_key() -> [u8; 32] {
    let mut k = [0u8; 32];
    k[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    k[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    k
}

/// HMAC-SHA-256 (RFC 2104).
fn hmac(key: &[u8; 32], msg: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    block[..32].copy_from_slice(key);
    let pad = |x: u8| block.map(|b| b ^ x);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(msg)
        .finalize();
    Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

/// The text as compared: line ends as LF, the ends trimmed.
fn normalized(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim()
        .to_string()
}

/// The place of an entry in its session file: its id after the generation.
fn place(id: &str) -> Option<&str> {
    id.split_once(':').map(|(_, p)| p).filter(|p| !p.is_empty())
}

fn now_ms() -> u64 {
    super::registry::now_ms()
}

type Marks = HashMap<Uuid, Vec<Mark>>;

/// The stored marks at `path`, read bounded and checked; `None` when absent or unusable.
fn read_stored(path: &std::path::Path) -> Option<([u8; 32], Marks)> {
    let f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            crate::log!("WARN", "cannot read {}: {e}", path.display());
            return None;
        }
    };
    let mut b = Vec::new();
    if f.take(FILE_MAX_BYTES + 1).read_to_end(&mut b).is_err() || b.len() as u64 > FILE_MAX_BYTES {
        crate::log!(
            "WARN",
            "{} is unreadable or too large; starting over",
            path.display()
        );
        return None;
    }
    let s = match serde_json::from_slice::<Stored>(&b) {
        Ok(s) if s.v == 2 => s,
        _ => {
            crate::log!("WARN", "{} is unreadable; starting over", path.display());
            return None;
        }
    };
    let key = unhex(&s.key)?;
    let now = now_ms();
    let marks = s
        .marks
        .into_iter()
        .take(TERMINALS_MAX)
        .filter_map(|(t, mut v)| {
            v.retain(|m| m.valid() && !m.expired(now));
            let cut = v.len().saturating_sub(MARKS_MAX);
            v.drain(..cut);
            (!v.is_empty()).then_some((t, v))
        })
        .collect();
    Some((key, marks))
}

impl Attribution {
    /// The marks saved at `path`, or none.
    pub fn load(path: Option<PathBuf>) -> Attribution {
        let stored = path.as_deref().and_then(read_stored);
        let fresh = stored.is_none();
        let (key, marks) = stored.unwrap_or_else(|| (new_key(), HashMap::new()));
        let a = Attribution {
            path,
            st: Mutex::new(St { key, marks }),
        };
        // A new key is saved at once: the reply ids minted with it (`reply_mac`) are told
        // apart after a restart only while the key is the same.
        if fresh {
            a.save(&a.lock());
        }
        a
    }

    /// The first 8 bytes of the keyed hash of `data` under this Daemon's key (kept across
    /// restarts): what a reply id minted by this Daemon carries (`rights_ops::mint_reply`).
    pub fn reply_mac(&self, data: &[u8]) -> [u8; 8] {
        let mut m = [0u8; 8];
        let mut msg = b"xshell reply id\0".to_vec();
        msg.extend_from_slice(data);
        m.copy_from_slice(&hmac(&self.lock().key, &msg)[..8]);
        m
    }

    fn lock(&self) -> MutexGuard<'_, St> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(&self, st: &St) {
        let Some(path) = &self.path else { return };
        let stored = Stored {
            v: 2,
            key: hex(&st.key),
            marks: st.marks.clone(),
        };
        let r = serde_json::to_vec(&stored)
            .map_err(std::io::Error::other)
            .and_then(|b| super::ring::write_private(path, &b));
        if let Err(e) = r {
            crate::log!("WARN", "cannot save {}: {e}", path.display());
        }
    }

    fn fingerprint(key: &[u8; 32], text: &str) -> (u32, String) {
        let n = normalized(text);
        let len = u32::try_from(n.len()).unwrap_or(u32::MAX);
        (len, hex(&hmac(key, n.as_bytes())[..16]))
    }

    /// What message `text` (sender line included) from `from`, admitted for a target in
    /// session `session` with session file `file`, is remembered by once typed.
    pub fn typed_as(
        &self,
        text: &str,
        from: ChatSender,
        session: Option<String>,
        file: Option<SessionFile>,
    ) -> Typed {
        let (len, mac) = Self::fingerprint(&self.lock().key, text);
        Typed {
            len,
            mac,
            from,
            session,
            file,
        }
    }

    /// Message `t` was typed into Terminal `terminal` (its Enter written at `at_ms`), whose
    /// session is now `session`: remembered unless the session switched since admission.
    pub fn typed(&self, terminal: Uuid, t: AtEnter, session: Option<&str>, at_ms: u64) {
        if t.typed.session.as_deref() != session {
            return;
        }
        let Some(sf) = t.typed.file else { return };
        let mut st = self.lock();
        let marks = st.marks.entry(terminal).or_default();
        marks.retain(|m| !m.expired(at_ms));
        while marks.len() >= MARKS_MAX {
            marks.remove(0);
        }
        marks.push(Mark {
            path: sf.path.to_string_lossy().into_owned(),
            file: t.file,
            boundary: t.boundary,
            scanned: t.boundary,
            at_ms,
            len: t.typed.len,
            mac: t.typed.mac,
            from: t.typed.from,
            entry: None,
        });
        self.save(&st);
    }

    /// Sets `from` on the user entries of `items`, read from Terminal `terminal`'s session
    /// file `sf` whose identity is `file`, that the Daemon typed. Unbound marks of that file
    /// are first resolved in transcript order (a scan from each boundary).
    pub fn mark(
        &self,
        terminal: Uuid,
        sf: Option<&SessionFile>,
        file: Option<(u64, u64)>,
        items: &mut [ChatEntry],
    ) {
        let (Some(sf), Some(file)) = (sf, file) else {
            return;
        };
        let mut st = self.lock();
        let key = st.key;
        let Some(marks) = st.marks.get_mut(&terminal) else {
            return;
        };
        let path = sf.path.to_string_lossy().into_owned();
        let before = marks.clone();
        let now = now_ms();
        marks.retain(|m| !m.expired(now));
        Self::resolve(&key, sf, &path, file, marks);
        let changed = *marks != before;
        for e in items.iter_mut() {
            let ChatItem::User {
                text,
                truncated: false,
                from,
            } = &mut e.item
            else {
                continue;
            };
            let Some(at) = place(&e.id) else { continue };
            let Some(m) = marks
                .iter()
                .find(|m| m.path == path && m.file == Some(file) && m.entry.as_deref() == Some(at))
            else {
                continue;
            };
            // Still that text: a file rewritten in place loses the attribution.
            if Self::fingerprint(&key, text) == (m.len, m.mac.clone()) {
                *from = Some(m.from.clone());
            }
        }
        if changed {
            self.save(&st);
        }
    }

    /// Binds the unbound marks of file `path` (identity `file`), oldest Enter first, each to
    /// the first matching user entry after its boundary that no other mark holds.
    fn resolve(
        key: &[u8; 32],
        sf: &SessionFile,
        path: &str,
        file: (u64, u64),
        marks: &mut Vec<Mark>,
    ) {
        let mut order: Vec<usize> = (0..marks.len())
            .filter(|&i| marks[i].path == path && marks[i].entry.is_none())
            .collect();
        if order.is_empty() {
            return;
        }
        order.sort_by_key(|&i| marks[i].at_ms);
        let Some(mut f) = chat::open(sf).filter(|f| chat::identity(f) == Some(file)) else {
            return;
        };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let end = chat::complete_end(&mut f, len);
        let mut taken: HashSet<String> = marks
            .iter()
            .filter(|m| m.path == path && m.file == Some(file))
            .filter_map(|m| m.entry.clone())
            .collect();
        let mut gone = Vec::new();
        for i in order {
            let m = &mut marks[i];
            match m.file {
                // The file it was typed into was replaced: never bound.
                Some(id) if id != file => {
                    gone.push(i);
                    continue;
                }
                Some(_) => {}
                None => m.file = Some(file),
            }
            if end < m.boundary {
                // Shrunk below what was there at the Enter: rewritten, ambiguous.
                gone.push(i);
                continue;
            }
            let mut at = m.scanned.max(m.boundary);
            while at < end && at - m.boundary < SCAN_MAX_BYTES {
                let fwd = chat::read_forward(&mut f, sf.agent, 0, at, end, 256, None);
                for e in &fwd.items {
                    let ChatItem::User {
                        text,
                        truncated: false,
                        ..
                    } = &e.item
                    else {
                        continue;
                    };
                    let Some(p) = place(&e.id) else { continue };
                    if taken.contains(p) {
                        continue;
                    }
                    if Self::fingerprint(key, text) == (m.len, m.mac.clone()) {
                        m.entry = Some(p.to_string());
                        taken.insert(p.to_string());
                        break;
                    }
                }
                if m.entry.is_some() || fwd.next <= at {
                    break;
                }
                at = fwd.next;
            }
            if m.entry.is_none() {
                m.scanned = at;
            }
        }
        gone.sort_unstable();
        for i in gone.into_iter().rev() {
            marks.remove(i);
        }
    }

    /// Terminal `terminal` was closed: its marks go.
    pub fn forget(&self, terminal: Uuid) {
        let mut st = self.lock();
        if st.marks.remove(&terminal).is_some() {
            self.save(&st);
        }
    }

    /// After a restore: only the marks of Terminals that came back are kept.
    pub fn retain(&self, keep: impl Fn(&Uuid) -> bool) {
        let mut st = self.lock();
        let n = st.marks.len();
        st.marks.retain(|t, _| keep(t));
        if st.marks.len() != n {
            self.save(&st);
        }
    }

    #[cfg(test)]
    fn count(&self, terminal: Uuid) -> usize {
        self.lock().marks.get(&terminal).map_or(0, Vec::len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reply_key_survives_a_restart_from_the_first_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("attribution.json");
        let a = Attribution::load(Some(path.clone()));
        assert!(path.exists(), "a new key is saved at once");
        let b = Attribution::load(Some(path));
        assert_eq!(a.reply_mac(b"12345678"), b.reply_mac(b"12345678"));
        assert_ne!(a.reply_mac(b"12345678"), b.reply_mac(b"12345679"));
        assert_ne!(
            a.reply_mac(b"12345678"),
            Attribution::load(None).reply_mac(b"12345678")
        );
    }
    use std::io::Write;
    use xshell_core::chat::ChatAgent;
    use xshell_protocol::agent_control::TerminalRef;

    fn sender(n: u8) -> ChatSender {
        ChatSender::Terminal {
            terminal: TerminalRef::local(Uuid::from_bytes([n; 16])),
            name: format!("t{n}"),
            agent: "claude".into(),
            host_name: "h".into(),
        }
    }

    /// A Claude session file in a temporary root.
    struct Session {
        _dir: tempfile::TempDir,
        sf: SessionFile,
    }

    impl Session {
        fn new() -> Session {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("projects");
            std::fs::create_dir_all(root.join("p")).unwrap();
            let path = root.join("p").join("s.jsonl");
            std::fs::write(&path, "{}\n").unwrap();
            Session {
                _dir: dir,
                sf: SessionFile {
                    agent: ChatAgent::Claude,
                    root,
                    path,
                },
            }
        }

        fn user(&self, text: &str) {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(&self.sf.path)
                .unwrap();
            let line = serde_json::json!({"type": "user",
                "message": {"role": "user", "content": text}});
            writeln!(f, "{line}").unwrap();
        }

        /// A line as written to the session file.
        fn line(&self, line: serde_json::Value) {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&self.sf.path)
                .unwrap();
            writeln!(f, "{line}").unwrap();
        }

        fn id(&self) -> (u64, u64) {
            chat::identity(&chat::open(&self.sf).unwrap()).unwrap()
        }

        /// Every entry, as a read of generation `gen` sees it.
        fn read(&self, gen: u64) -> Vec<ChatEntry> {
            let mut f = chat::open(&self.sf).unwrap();
            let len = f.metadata().unwrap().len();
            chat::read_forward(&mut f, ChatAgent::Claude, gen, 0, len, 1000, None).items
        }

        /// Types `text` from `from` now.
        fn typed(&self, a: &Attribution, t: Uuid, text: &str, from: ChatSender) {
            let typed = a.typed_as(text, from, Some("s".into()), Some(self.sf.clone()));
            a.typed(t, typed.at_enter().unwrap(), Some("s"), now_ms());
        }
    }

    fn froms(
        a: &Attribution,
        t: Uuid,
        s: &Session,
        mut items: Vec<ChatEntry>,
    ) -> Vec<Option<ChatSender>> {
        a.mark(t, Some(&s.sf), Some(s.id()), &mut items);
        items
            .iter()
            .filter_map(|e| match &e.item {
                ChatItem::User { from, .. } => Some(from.clone()),
                _ => None,
            })
            .collect()
    }

    /// Checked against `openssl dgst -sha256 -mac HMAC -macopt hexkey:0b…0b` (32 bytes).
    #[test]
    fn hmac_matches_a_reference() {
        let key = [0x0bu8; 32];
        let mac = hmac(&key, b"Hi There");
        assert_eq!(
            hex(&mac),
            "198a607eb44bfbc69903a0f1cf2bbdc5ba0aa3f3d9ae3c1c7a3b1696a0b68cf7"
        );
    }

    /// Review 3: the first matching entry after the boundary is bound, whichever read comes
    /// first: a read that shows only a later identical message (a last line) binds nothing to
    /// it; the same text before the Enter is never a candidate.
    #[test]
    fn the_first_match_after_the_boundary_is_bound_whatever_is_read_first() {
        let a = Attribution::load(None);
        let t = Uuid::new_v4();
        let s = Session::new();
        let text = "From xshell Terminal \"t1\" (claude, h, 01010101):\nrun the tests";
        s.user(text); // a person, before the Enter
        s.typed(&a, t, text, sender(1));
        s.user(&text.replace('\n', "\r\n")); // the message, as the agent stored it
        s.user(text); // a person again, afterwards
                      // The newest entry alone is read first (a last line).
        let all = s.read(0);
        let newest = vec![all.last().unwrap().clone()];
        assert_eq!(froms(&a, t, &s, newest), vec![None]);
        // An older page, another generation: only the real one.
        assert_eq!(
            froms(&a, t, &s, s.read(7)),
            vec![None, Some(sender(1)), None]
        );
    }

    /// A message typed while Claude Code works is recorded only as a `queued_command`
    /// attachment: in the older shape with `origin.kind` `human`, in 2.1.345's with
    /// `humanTurn` and no `origin`. Each binds its sender like a `user` line; a queued
    /// command that is not the user's (a subagent's hand-back) is no entry and binds nothing.
    #[test]
    fn a_message_queued_mid_turn_is_attributed_in_both_shapes() {
        let a = Attribution::load(None);
        let t = Uuid::new_v4();
        let s = Session::new();
        let text = "From xshell Terminal \"t1\" (claude, h, 01010101):\nalso check the logs";
        let queued = |extra: serde_json::Value| {
            let mut v = serde_json::json!({"type": "attachment", "isSidechain": false,
                "attachment": {"type": "queued_command", "prompt": text,
                    "commandMode": "prompt"}});
            for (k, x) in extra.as_object().unwrap() {
                v["attachment"][k] = x.clone();
            }
            v
        };
        s.typed(&a, t, text, sender(1));
        s.line(queued(
            serde_json::json!({"origin": {"kind": "peer"}, "humanTurn": true}),
        ));
        s.line(queued(serde_json::json!({"humanTurn": true})));
        s.typed(&a, t, text, sender(2));
        s.line(queued(
            serde_json::json!({"origin": {"kind": "human"}, "humanTurn": true}),
        ));
        assert_eq!(
            froms(&a, t, &s, s.read(0)),
            vec![Some(sender(1)), Some(sender(2))]
        );
    }

    #[test]
    fn replaced_text_or_a_replaced_file_loses_the_attribution() {
        let a = Attribution::load(None);
        let t = Uuid::new_v4();
        let s = Session::new();
        s.typed(&a, t, "same", sender(1));
        s.user("same");
        assert_eq!(froms(&a, t, &s, s.read(0)), vec![Some(sender(1))]);
        // Rewritten in place, another text of the same length at the same place.
        let body = std::fs::read_to_string(&s.sf.path)
            .unwrap()
            .replace("same", "SAME");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&s.sf.path)
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();
        assert_eq!(froms(&a, t, &s, s.read(0)), vec![None]);
        // A new file at the path with the original bytes: another identity.
        let back = body.replace("SAME", "same");
        let tmp = s.sf.path.with_extension("tmp");
        std::fs::write(&tmp, back).unwrap();
        std::fs::rename(&tmp, &s.sf.path).unwrap();
        assert_eq!(froms(&a, t, &s, s.read(0)), vec![None]);
    }

    #[test]
    fn two_identical_messages_bind_two_entries_in_order() {
        let a = Attribution::load(None);
        let t = Uuid::new_v4();
        let s = Session::new();
        s.typed(&a, t, "same", sender(1));
        s.typed(&a, t, "same", sender(2));
        for _ in 0..3 {
            s.user("same");
        }
        assert_eq!(
            froms(&a, t, &s, s.read(0)),
            vec![Some(sender(1)), Some(sender(2)), None]
        );
    }

    #[test]
    fn a_file_created_by_the_message_is_bound_and_a_switched_session_is_not() {
        let a = Attribution::load(None);
        let t = Uuid::new_v4();
        let s = Session::new();
        std::fs::remove_file(&s.sf.path).unwrap();
        let typed = a.typed_as("first", sender(1), Some("s".into()), Some(s.sf.clone()));
        a.typed(t, typed.at_enter().unwrap(), Some("s"), now_ms());
        // Switched session between admission and Enter: not remembered.
        let typed = a.typed_as("first", sender(2), Some("s".into()), Some(s.sf.clone()));
        a.typed(t, typed.at_enter().unwrap(), Some("other"), now_ms());
        s.user("first");
        s.user("first");
        assert_eq!(froms(&a, t, &s, s.read(0)), vec![Some(sender(1)), None]);
        // No session file known: never.
        let typed = a.typed_as("x", sender(1), None, None);
        assert!(typed.at_enter().is_none());
    }

    #[test]
    fn marks_are_capped_saved_keyed_bounded_and_dropped_on_close() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("attribution.json");
        let a = Attribution::load(Some(path.clone()));
        let t = Uuid::new_v4();
        let s = Session::new();
        for i in 0..(MARKS_MAX + 5) {
            s.typed(&a, t, &format!("m{i}"), sender(1));
        }
        assert_eq!(a.count(t), MARKS_MAX);
        let raw = std::fs::read_to_string(&path).unwrap();
        // Keyed: neither the text nor its plain hash is on disk.
        assert!(!raw.contains("m68"));
        let plain = hex(&Sha256::digest(b"m68")[..16]);
        assert!(!raw.contains(&plain));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // A restart reads the same key and marks.
        let b = Attribution::load(Some(path.clone()));
        s.user("m68");
        assert_eq!(froms(&b, t, &s, s.read(0)), vec![Some(sender(1))]);
        b.forget(t);
        assert_eq!(Attribution::load(Some(path.clone())).count(t), 0);
        // An oversized or malformed file starts over; an expired unbound mark is dropped
        // when read.
        std::fs::write(&path, vec![b' '; FILE_MAX_BYTES as usize + 1]).unwrap();
        assert_eq!(Attribution::load(Some(path.clone())).lock().marks.len(), 0);
        let old = serde_json::json!({"v": 2, "key": hex(&[1; 32]), "marks": {
        t.to_string(): [
            {"path": "/x", "boundary": 0, "atMs": 1, "len": 1, "mac": "0".repeat(32),
             "from": {"kind": "other-agent"}},
            {"path": "/x", "boundary": 0, "atMs": now_ms(), "len": 1, "mac": "bad",
             "from": {"kind": "other-agent"}},
            {"path": "/x", "boundary": 0, "atMs": now_ms(), "len": 1, "mac": "0".repeat(32),
             "from": {"kind": "other-agent"}}
        ]}});
        std::fs::write(&path, old.to_string()).unwrap();
        assert_eq!(Attribution::load(Some(path)).count(t), 1);
    }
}
