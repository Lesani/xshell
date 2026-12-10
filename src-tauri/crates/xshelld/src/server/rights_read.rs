//! `read` of the agent surface: pages of an agent Terminal's conversation, newest first,
//! read statelessly from its session file. The cursor is opaque to the caller and checked by
//! the Daemon (B8): it is bound to the target Terminal, its run, the file's identity and what
//! the file held when the first page was read, and signed with a secret of this Daemon. A
//! cursor for another Terminal, run, file or a rewritten file is `session_changed`.

use super::registry::Daemon;
use super::terminal::Terminal;
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use xshell_core::chat::{self, Back};
use xshell_core::launch::LaunchSpec;
use xshell_protocol::agent_control::{AgentError, ErrorCode, ReadPage};

fn err(code: ErrorCode, message: impl Into<String>) -> AgentError {
    AgentError::new(code, message)
}

fn changed() -> AgentError {
    err(
        ErrorCode::SessionChanged,
        "the conversation changed since this cursor; read again without before",
    )
}

#[derive(Serialize, Deserialize, PartialEq, Debug)]
struct Cursor {
    /// The target Terminal and its run.
    t: uuid::Uuid,
    r: u64,
    /// The file's identity.
    dev: u64,
    ino: u64,
    /// The end of the file the first page was read at, and a hash of the bytes before it.
    end: u64,
    mark: String,
    /// Where the next older page ends, and the tree state there.
    off: u64,
    back: BackWire,
}

#[derive(Serialize, Deserialize, PartialEq, Debug)]
#[serde(tag = "k")]
enum BackWire {
    Free,
    Expect { u: Option<String> },
    Skip { u: Option<String> },
}

impl From<Back> for BackWire {
    fn from(b: Back) -> Self {
        match b {
            Back::Free => BackWire::Free,
            Back::Expect(u) => BackWire::Expect { u },
            Back::Skip(u) => BackWire::Skip { u },
        }
    }
}

impl From<BackWire> for Back {
    fn from(b: BackWire) -> Self {
        match b {
            BackWire::Free => Back::Free,
            BackWire::Expect { u } => Back::Expect(u),
            BackWire::Skip { u } => Back::Skip(u),
        }
    }
}

fn tag(secret: &[u8], body: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(secret);
    h.update((body.len() as u64).to_le_bytes());
    h.update(body);
    h.update(secret);
    hex(&h.finalize()[..16])
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn encode(secret: &[u8], c: &Cursor) -> String {
    let body = serde_json::to_vec(c).unwrap_or_default();
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    format!("{}.{}", b64.encode(&body), tag(secret, &body))
}

fn decode(secret: &[u8], s: &str) -> Option<Cursor> {
    let (body, t) = s.trim().split_once('.')?;
    let body = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(body)
        .ok()?;
    let want = tag(secret, &body);
    // Compared in constant time.
    if want.len() != t.len()
        || want
            .bytes()
            .zip(t.bytes())
            .fold(0u8, |a, (x, y)| a | (x ^ y))
            != 0
    {
        return None;
    }
    serde_json::from_slice(&body).ok()
}

fn mark_of(f: &mut std::fs::File, end: u64) -> Option<String> {
    let m = chat::tail_mark(f, end)?;
    Some(hex(&Sha256::digest(&m)[..16]))
}

/// Fill `page` with the entries before `before` (absent: the newest) of `t`'s conversation.
pub(crate) fn page(
    d: &Daemon,
    t: &Terminal,
    spec: &LaunchSpec,
    limit: usize,
    before: Option<String>,
    page: &mut ReadPage,
) -> Result<(), AgentError> {
    let secret = d.agent_ops.secret();
    let cursor = match &before {
        Some(s) => {
            let c = decode(secret, s)
                .ok_or_else(|| err(ErrorCode::BadRequest, "not a cursor of this xshelld"))?;
            if c.t != t.id || c.r != t.run {
                return Err(changed());
            }
            Some(c)
        }
        None => None,
    };
    let Some(sf) = chat::session_file(&d.ctx, spec) else {
        // No conversation yet (a new chat before its first message).
        return match cursor {
            Some(_) => Err(changed()),
            None => Ok(()),
        };
    };
    let Some(mut f) = chat::open(&sf) else {
        return match cursor {
            Some(_) => Err(changed()),
            None => Ok(()),
        };
    };
    let (dev, ino) = chat::identity(&f).ok_or_else(changed)?;
    let (end, mark, upper, back) = match cursor {
        Some(c) => {
            let len = f.metadata().map(|m| m.len()).unwrap_or(0);
            if (c.dev, c.ino) != (dev, ino)
                || len < c.end
                || c.off > c.end
                || mark_of(&mut f, c.end).as_deref() != Some(c.mark.as_str())
            {
                return Err(changed());
            }
            (c.end, c.mark, c.off, Back::from(c.back))
        }
        None => {
            let len = f.metadata().map(|m| m.len()).unwrap_or(0);
            let end = chat::complete_end(&mut f, len);
            let mark = mark_of(&mut f, end).unwrap_or_default();
            (end, mark, end, Back::Free)
        }
    };
    let pg = chat::page(&mut f, sf.agent, t.run, upper, limit, back);
    page.entries = pg.items;
    page.before = pg.before.map(|off| {
        encode(
            secret,
            &Cursor {
                t: t.id,
                r: t.run,
                dev,
                ino,
                end,
                mark: mark.clone(),
                off,
                back: pg.back.into(),
            },
        )
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_is_accepted_only_as_signed() {
        let c = Cursor {
            t: uuid::Uuid::from_u128(1),
            r: 7,
            dev: 1,
            ino: 2,
            end: 100,
            mark: "ab".into(),
            off: 40,
            back: BackWire::Expect {
                u: Some("x".into()),
            },
        };
        let s = encode(b"secret", &c);
        assert_eq!(decode(b"secret", &s), Some(c));
        assert_eq!(decode(b"other", &s), None);
        let (body, t) = s.split_once('.').unwrap();
        let mut forged = body.to_string();
        forged.push('A');
        assert_eq!(decode(b"secret", &format!("{forged}.{t}")), None);
        assert_eq!(decode(b"secret", "garbage"), None);
    }
}
