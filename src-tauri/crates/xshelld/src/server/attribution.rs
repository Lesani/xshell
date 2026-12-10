//! Which user messages of a conversation the Daemon typed (ADR-0023, slice 7 amendment M5).
//!
//! A message an agent (or `xshelld ctl`) sends is typed into the target's input with a
//! sender line the Daemon writes first. A person can type the same text, so the text never
//! decides who wrote a message. Instead the Daemon remembers each message it typed, when its
//! Enter was written: the target's session, the time, the text's length in bytes and a keyed
//! hash of it (HMAC-SHA-256 with a secret of this Daemon, kept with the marks; no unkeyed
//! fingerprint is kept). The first user entry of that session stamped after the Enter whose
//! text has that length and hash is bound to the mark (its byte offset in the session file),
//! and from then on only that entry carries the sender ([`ChatItem::User`]'s `from`).
//!
//! - A message admitted but never typed (returned, or pasted with its Enter withheld)
//!   leaves no mark.
//! - An entry not found within [`BIND_WITHIN_MS`] of its Enter is never bound: it shows as a
//!   plain message, its sender line visible (the safe direction).
//! - A bound entry is checked again on every read (its length and hash at its offset), so a
//!   session file rewritten in place loses the attribution instead of moving it.
//! - At most [`MARKS_MAX`] marks per Terminal, oldest first out; kept across restart, restore
//!   and Relaunch (they are the Terminal's), dropped when the Terminal is closed.
//! - Saved to `attribution.json` beside the state file (0600). A crash between the Enter and
//!   the save loses that mark: the message then shows as a plain one.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use uuid::Uuid;
use xshell_protocol::agent_control::ChatSender;
use xshell_protocol::msg::{ChatEntry, ChatItem};

/// Marks kept per Terminal.
pub(crate) const MARKS_MAX: usize = 64;
/// How long after its Enter a typed message's entry is looked for. A message typed while
/// the agent works is recorded when the agent takes it, which may be much later.
pub(crate) const BIND_WITHIN_MS: u64 = 30 * 60 * 1000;
/// How much earlier than its Enter an entry may be stamped (the agent's clock rounds).
const SLACK_MS: u64 = 2_000;

/// What a typed message is remembered by, taken when it is admitted.
#[derive(Clone, Debug)]
pub(crate) struct Typed {
    len: u32,
    mac: String,
    pub from: ChatSender,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Mark {
    /// The session it was typed into (`None`: not known then; any).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session: Option<String>,
    /// When its Enter was written (Unix ms).
    at_ms: u64,
    len: u32,
    mac: String,
    from: ChatSender,
    /// Once bound: the entry's place in the session file (`<offset>` or `<offset>.<n>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    entry: Option<String>,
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

impl Attribution {
    /// The marks saved at `path`, or none. An unreadable file starts over (logged).
    pub fn load(path: Option<PathBuf>) -> Attribution {
        let stored = path.as_ref().and_then(|p| match std::fs::read(p) {
            Ok(b) => match serde_json::from_slice::<Stored>(&b) {
                Ok(s) if s.v == 1 => unhex(&s.key).map(|k| (k, s.marks)),
                _ => {
                    crate::log!("WARN", "{} is unreadable; starting over", p.display());
                    None
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                crate::log!("WARN", "cannot read {}: {e}", p.display());
                None
            }
        });
        let (key, marks) = stored.unwrap_or_else(|| (new_key(), HashMap::new()));
        Attribution {
            path,
            st: Mutex::new(St { key, marks }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, St> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(&self, st: &St) {
        let Some(path) = &self.path else { return };
        let stored = Stored {
            v: 1,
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

    /// What message `text` (sender line included) from `from` is remembered by once typed.
    pub fn typed_as(&self, text: &str, from: ChatSender) -> Typed {
        let (len, mac) = Self::fingerprint(&self.lock().key, text);
        Typed { len, mac, from }
    }

    /// Message `t` was typed into Terminal `terminal` (its Enter written at `at_ms`), whose
    /// session is `session` when known.
    pub fn typed(&self, terminal: Uuid, session: Option<String>, t: Typed, at_ms: u64) {
        let mut st = self.lock();
        let marks = st.marks.entry(terminal).or_default();
        marks.retain(|m| m.entry.is_some() || at_ms.saturating_sub(m.at_ms) <= BIND_WITHIN_MS);
        while marks.len() >= MARKS_MAX {
            marks.remove(0);
        }
        marks.push(Mark {
            session,
            at_ms,
            len: t.len,
            mac: t.mac,
            from: t.from,
            entry: None,
        });
        self.save(&st);
    }

    /// Sets `from` on the user entries of Terminal `terminal`'s session `session` (oldest
    /// first, as read) that the Daemon typed, binding marks to the first entries that match.
    pub fn mark(&self, terminal: Uuid, session: Option<&str>, items: &mut [ChatEntry]) {
        let Some(session) = session else { return };
        let mut st = self.lock();
        let key = st.key;
        let Some(marks) = st.marks.get_mut(&terminal) else {
            return;
        };
        let mut bound = false;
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
            let fp = Self::fingerprint(&key, text);
            let same = |m: &Mark| (m.len, m.mac.as_str()) == (fp.0, fp.1.as_str());
            // Bound already: only that entry, and only while it still reads the same.
            if let Some(m) = marks
                .iter()
                .find(|m| m.entry.as_deref() == Some(at) && m.session.as_deref() == Some(session))
            {
                if same(m) {
                    *from = Some(m.from.clone());
                }
                continue;
            }
            let Some(stamp) = e.at_ms else { continue };
            let next = marks
                .iter_mut()
                .filter(|m| {
                    m.entry.is_none()
                        && m.session.as_deref().is_none_or(|s| s == session)
                        && stamp + SLACK_MS >= m.at_ms
                        && stamp <= m.at_ms.saturating_add(BIND_WITHIN_MS)
                        && same(m)
                })
                .min_by_key(|m| m.at_ms);
            if let Some(m) = next {
                m.entry = Some(at.to_string());
                m.session = Some(session.to_string());
                *from = Some(m.from.clone());
                bound = true;
            }
        }
        if bound {
            self.save(&st);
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
    use xshell_protocol::agent_control::TerminalRef;

    fn sender(n: u8) -> ChatSender {
        ChatSender::Terminal {
            terminal: TerminalRef::local(Uuid::from_bytes([n; 16])),
            name: format!("t{n}"),
            agent: "claude".into(),
            host_name: "h".into(),
        }
    }

    fn user(id: &str, at: Option<u64>, text: &str) -> ChatEntry {
        ChatEntry {
            id: id.into(),
            at_ms: at,
            item: ChatItem::User {
                text: text.into(),
                truncated: false,
                from: None,
            },
        }
    }

    fn from(e: &ChatEntry) -> Option<ChatSender> {
        match &e.item {
            ChatItem::User { from, .. } => from.clone(),
            _ => None,
        }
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

    #[test]
    fn the_first_matching_entry_after_the_enter_is_bound_and_no_other() {
        let a = Attribution::load(None);
        let t = Uuid::new_v4();
        let text = "From xshell Terminal \"t1\" (claude, h, 01010101):\nrun the tests";
        a.typed(t, Some("s".into()), a.typed_as(text, sender(1)), 10_000);
        let mut items = vec![
            // Before the Enter: a person typed the same text.
            user("3:100", Some(5_000), text),
            user("3:200", Some(10_500), "something else"),
            // The message (line ends as the agent stored them).
            user(
                "3:300",
                Some(11_000),
                &format!("{}\r\n", text.replace('\n', "\r\n")),
            ),
            // The same text again afterwards: a person's.
            user("3:400", Some(12_000), text),
        ];
        a.mark(t, Some("s"), &mut items);
        let got: Vec<_> = items.iter().map(from).collect();
        assert_eq!(got, vec![None, None, Some(sender(1)), None]);
        // Another generation's ids, the same places: still that entry only.
        let mut again = vec![
            user("9:300", Some(11_000), text),
            user("9:400", Some(12_000), text),
        ];
        a.mark(t, Some("s"), &mut again);
        assert_eq!(
            again.iter().map(from).collect::<Vec<_>>(),
            vec![Some(sender(1)), None]
        );
        // Another session: nothing.
        let mut other = vec![user("1:300", Some(11_000), text)];
        a.mark(t, Some("x"), &mut other);
        assert_eq!(from(&other[0]), None);
        // The file rewritten: another text at that place loses the attribution.
        let mut rewritten = vec![user("2:300", Some(11_000), "rewritten")];
        a.mark(t, Some("s"), &mut rewritten);
        assert_eq!(from(&rewritten[0]), None);
    }

    #[test]
    fn an_entry_too_late_or_without_a_time_is_not_bound() {
        let a = Attribution::load(None);
        let t = Uuid::new_v4();
        a.typed(t, None, a.typed_as("x", sender(1)), 10_000);
        let mut items = vec![
            user("1:1", None, "x"),
            user("1:2", Some(10_000 + BIND_WITHIN_MS + 1), "x"),
        ];
        a.mark(t, Some("s"), &mut items);
        assert_eq!(items.iter().map(from).collect::<Vec<_>>(), vec![None, None]);
        // A delayed one within the bound is (a message the agent took later).
        let mut items = vec![user("1:3", Some(10_000 + 20 * 60 * 1000), "x")];
        a.mark(t, Some("s"), &mut items);
        assert_eq!(from(&items[0]), Some(sender(1)));
    }

    #[test]
    fn two_identical_messages_bind_two_entries_in_order() {
        let a = Attribution::load(None);
        let t = Uuid::new_v4();
        a.typed(t, None, a.typed_as("same", sender(1)), 1_000_000);
        a.typed(t, None, a.typed_as("same", sender(2)), 1_000_100);
        let mut items = vec![
            user("1:1", Some(1_000_050), "same"),
            user("1:2", Some(1_000_200), "same"),
            user("1:3", Some(1_000_300), "same"),
        ];
        a.mark(t, Some("s"), &mut items);
        assert_eq!(
            items.iter().map(from).collect::<Vec<_>>(),
            vec![Some(sender(1)), Some(sender(2)), None]
        );
    }

    #[test]
    fn marks_are_capped_saved_keyed_and_dropped_on_close() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("attribution.json");
        let a = Attribution::load(Some(path.clone()));
        let t = Uuid::new_v4();
        for i in 0..(MARKS_MAX as u64 + 5) {
            a.typed(t, None, a.typed_as(&format!("m{i}"), sender(1)), 1_000 + i);
        }
        assert_eq!(a.count(t), MARKS_MAX);
        let raw = std::fs::read_to_string(&path).unwrap();
        // Keyed: neither the text nor its plain hash is on disk.
        assert!(!raw.contains("m70"));
        let plain = hex(&Sha256::digest(b"m70")[..16]);
        assert!(!raw.contains(&plain));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // A restart reads the same key and marks.
        let b = Attribution::load(Some(path.clone()));
        let mut items = vec![user("1:9", Some(1_000 + 68), "m68")];
        b.mark(t, Some("s"), &mut items);
        assert_eq!(from(&items[0]), Some(sender(1)));
        b.forget(t);
        assert_eq!(Attribution::load(Some(path)).count(t), 0);
    }
}
