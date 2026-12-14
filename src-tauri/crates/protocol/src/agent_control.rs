//! Agents act through the Daemon, with rights per Terminal (ADR-0023): the wire types of the
//! agent surface (`agent.op`, offered by `xshelld ctl` and `xshelld mcp`), the rights kept in
//! each Terminal's record ([`TerminalRights`], listed in `TerminalInfo.rights`) and a
//! Desktop's change of them (`term.rights`, [`RightsChange`]).
//!
//! A connection of the agent surface says so in its hello: its capabilities list
//! [`crate::cap::AGENT_SURFACE`]. Such a connection is sent no `terminals` list and no
//! broadcast, and may send only `agent.op`. Every answer is a `res`; a refusal's `err` is
//! always `<code>: <message>` ([`AgentError::wire`]), `<code>` one of [`ErrorCode`].
//!
//! A Terminal on this Host is named without a host ([`TerminalRef::host`] absent), so leaving
//! or resetting the Ring strands no right; a ref with a host names a Terminal on another
//! Host of the Ring (a later slice: refused here with `remote_unsupported`).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use uuid::Uuid;

/// The most Links one Terminal holds.
pub const LINKS_MAX: usize = 32;
/// The most requests one Terminal has pending.
pub const REQUESTS_MAX: usize = 3;
/// The longest `reason` of a request, in characters.
pub const REASON_MAX_CHARS: usize = 500;
/// The longest `targetHint` of a requested Link, in characters.
pub const TARGET_HINT_MAX_CHARS: usize = 200;
/// Room kept below `msg::SUBMIT_MAX_BYTES` for the sender line the Daemon writes above a
/// message: a message's text is at most `SUBMIT_MAX_BYTES - SEND_HEADER_RESERVE` bytes.
pub const SEND_HEADER_RESERVE: usize = 512;
/// The longest Tab name the sender line carries, in characters.
pub const SENDER_NAME_MAX_CHARS: usize = 64;
/// A `wait` without `timeoutS` waits this long.
pub const WAIT_DEFAULT_S: u64 = 30;
/// The longest a `wait` waits; a longer `timeoutS` is cut to it.
pub const WAIT_MAX_S: u64 = 600;
/// The most waits one calling Terminal has open at once.
pub const WAITS_PER_CALLER: usize = 4;
/// The most waits the Daemon has open at once.
pub const WAITS_MAX: usize = 32;
/// Operations per minute of one calling Terminal.
pub const OPS_PER_MINUTE: u32 = 120;
/// `send` per minute of one calling Terminal.
pub const SENDS_PER_MINUTE: u32 = 20;
/// `open` per minute of one calling Terminal.
pub const OPENS_PER_MINUTE: u32 = 10;
/// `request` per hour of one calling Terminal.
pub const REQUESTS_PER_HOUR: u32 = 5;
/// A request nobody answers ends `expired` this long after it was made.
pub const REQUEST_TTL_MS: u64 = 24 * 60 * 60 * 1000;
/// The most answered requests a Terminal's record keeps (`TerminalRights::answered`).
pub const ANSWERED_MAX: usize = 8;
/// An answered request is kept this long after its answer.
pub const ANSWERED_TTL_MS: u64 = 24 * 60 * 60 * 1000;

/// A Terminal: its UUID, and the Host it lives on when that is not this one.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Hash, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TerminalRef {
    /// The Host's Ring device sign key, as the Roster encodes it. Absent: this Host. A
    /// Daemon fills in its own only in answers about itself (`whoami`, `terminals`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub terminal: Uuid,
}

impl TerminalRef {
    /// A Terminal on this Host.
    pub fn local(terminal: Uuid) -> TerminalRef {
        TerminalRef {
            host: None,
            terminal,
        }
    }

    /// Whether it names a Terminal on this Host.
    pub fn is_local(&self) -> bool {
        self.host.is_none()
    }
}

/// Who gave a right.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Grantor {
    /// A person at a computer Desktop.
    Desktop,
    /// A person at a Mobile, after a fresh biometric confirmation (a later slice).
    Mobile,
    /// A Terminal that holds Control (Links only).
    Terminal { terminal: TerminalRef },
    /// The user on this Host (a caller with no Terminal identity: `xshelld ctl` from a shell
    /// outside xshell).
    User,
    /// A Terminal this connection is not shown (a Mobile is shown direct agent Terminals
    /// only): no name, Host or id. Only in what a Daemon sends; never stored.
    OtherAgent,
}

/// Who a user message in a conversation came from when the Daemon typed it (ADR-0023): the
/// agent-origin marker on [`crate::msg::ChatItem::User`], [`crate::msg::LastLine`] and
/// `term.submit-state`. A message a person typed carries none.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ChatSender {
    /// An xshell Terminal: the Tab name, agent and Host name its sender line named.
    #[serde(rename_all = "camelCase")]
    Terminal {
        terminal: TerminalRef,
        name: String,
        agent: String,
        host_name: String,
    },
    /// The user, through `xshelld ctl` outside any Terminal.
    #[serde(rename_all = "camelCase")]
    User { host_name: String },
    /// An agent Terminal this connection is not shown: no name, Host or id.
    OtherAgent,
}

/// The sender line of a message that comes from a Terminal starts with this.
pub const SENDER_LINE_TERMINAL: &str = "From xshell Terminal \"";
/// The sender line of a message from the user through `xshelld ctl` starts with this.
pub const SENDER_LINE_USER: &str = "From the user (xshelld ctl, ";
/// The sender line a Mobile is shown in place of one that names a Terminal it is not shown.
pub const SENDER_LINE_OTHER: &str = "From another xshell agent:";

impl ChatSender {
    /// The first line the Daemon types above a message from this sender.
    pub fn line(&self) -> String {
        match self {
            ChatSender::Terminal {
                terminal,
                name,
                agent,
                host_name,
            } => {
                let id8 = &terminal.terminal.simple().to_string()[..8];
                format!("{SENDER_LINE_TERMINAL}{name}\" ({agent}, {host_name}, {id8}):")
            }
            ChatSender::User { host_name } => format!("{SENDER_LINE_USER}{host_name}):"),
            ChatSender::OtherAgent => SENDER_LINE_OTHER.to_string(),
        }
    }
}

/// Whether `text` begins with a sender line of any of the three shapes. A user message that
/// does and carries no [`ChatSender`] may still have come from an agent (its attribution
/// could not be bound): a Mobile never counts it as one of its own replies.
pub fn starts_with_sender_line(text: &str) -> bool {
    let first = text.trim_start().lines().next().unwrap_or("");
    first == SENDER_LINE_OTHER
        || first.starts_with(SENDER_LINE_USER) && first.ends_with("):")
        || sender_line_id8(first, 0).is_some_and(|(start, _, _)| start == 0)
}

/// The first Terminal sender line in `text` at or after byte `from`: its start, its end
/// (after the closing `):`) and the 8 hex digits of the Terminal it names.
pub fn sender_line_id8(text: &str, from: usize) -> Option<(usize, usize, &str)> {
    let mut at = from;
    while let Some(i) = text.get(at..)?.find(SENDER_LINE_TERMINAL) {
        let start = at + i;
        let name_from = start + SENDER_LINE_TERMINAL.len();
        let found = (|| {
            let rest = &text[name_from..];
            // The name carries no quote and no control character.
            let q = rest.find('"')?;
            if rest[..q].chars().any(char::is_control) {
                return None;
            }
            let after = &rest[q + 1..];
            let inner = after.strip_prefix(" (")?;
            let close = inner.find("):")?;
            let parts = &inner[..close];
            if parts.contains('\n') {
                return None;
            }
            let id8 = parts.rsplit(", ").next()?;
            if id8.len() != 8 || !id8.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            let id_at = name_from + q + 1 + 2 + close - 8;
            let end = name_from + q + 1 + 2 + close + 2;
            Some((start, end, &text[id_at..id_at + 8]))
        })();
        if found.is_some() {
            return found;
        }
        at = name_from;
    }
    None
}

/// Where a Terminal sender line starting at byte `start` of `text` ends (after `):`), when it
/// is whole: `From xshell Terminal "<name>" (<…>):` on one line, the name without a quote or
/// a control character.
fn sender_line_end(text: &str, start: usize) -> Option<usize> {
    let name_from = start + SENDER_LINE_TERMINAL.len();
    let rest = text.get(name_from..)?;
    let q = rest.find('"')?;
    if rest[..q].chars().any(char::is_control) {
        return None;
    }
    let inner = rest[q + 1..].strip_prefix(" (")?;
    let close = inner.find("):")?;
    if inner[..close].contains('\n') {
        return None;
    }
    Some(name_from + q + 1 + 2 + close + 2)
}

/// `text` with every Terminal sender line replaced by [`SENDER_LINE_OTHER`] unless `visible`
/// says that whole line (`From xshell Terminal "…" (…):`) names a Terminal the reader may
/// see. Anything that begins like one but is not whole (cut before its `):`, or its shape
/// broken) is replaced to the end of its line: it is never shown in part. `None` when
/// nothing changed.
pub fn redact_sender_lines(text: &str, visible: impl Fn(&str) -> bool) -> Option<String> {
    let mut out = String::new();
    let mut copied = 0;
    let mut at = 0;
    let mut changed = false;
    while let Some(i) = text.get(at..).and_then(|r| r.find(SENDER_LINE_TERMINAL)) {
        let start = at + i;
        let end = match sender_line_end(text, start) {
            Some(end) if visible(&text[start..end]) => {
                at = end;
                continue;
            }
            Some(end) => end,
            None => text[start..].find('\n').map_or(text.len(), |n| start + n),
        };
        out.push_str(&text[copied..start]);
        out.push_str(SENDER_LINE_OTHER);
        copied = end;
        at = end;
        changed = true;
    }
    if !changed {
        return None;
    }
    out.push_str(&text[copied..]);
    Some(out)
}

/// A [`ChatSender`] this side cannot read (a newer kind) still marks the message as an
/// agent's: it reads as [`ChatSender::OtherAgent`]. Absent or `null`: none.
pub fn lenient_sender<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<ChatSender>, D::Error> {
    let v = Option::<Value>::deserialize(d)?;
    Ok(v.filter(|v| !v.is_null())
        .map(|v| serde_json::from_value(v).unwrap_or(ChatSender::OtherAgent)))
}

/// A Link this Terminal holds, kept in the holder's record (to show it). The target's
/// record ([`InboundLink`]) is the one that authorizes.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Link {
    pub target: TerminalRef,
    #[serde(default)]
    pub answer_prompts: bool,
    pub by: Grantor,
    #[serde(default)]
    pub at_ms: u64,
}

/// A Link to this Terminal, kept in its record: the record that authorizes every use.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct InboundLink {
    pub holder: TerminalRef,
    #[serde(default)]
    pub answer_prompts: bool,
    pub by: Grantor,
    #[serde(default)]
    pub at_ms: u64,
    /// For a Link whose holder is on another Host (slice 5, E4, review P1): the revision of
    /// this holder's slot on this Terminal, which every write across Hosts names and
    /// advances (it survives a removal: see [`TerminalRights::removed`]), and the id of the
    /// write that made it so. 0 and absent otherwise.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub rev: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<Uuid>,
    /// The Control generation (across Hosts) under which the holder's own Terminal gave
    /// this Link (review P2): a removal of that generation, or a newer one, drops it.
    /// Absent: a person gave it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<u64>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// What is left of a removed inbound Link from a Terminal on another Host (a tombstone,
/// review P1): its slot's revision and last write, so a delayed retry of an older write
/// meets `conflict` instead of finding the slot empty.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RemovedLink {
    pub holder: TerminalRef,
    pub rev: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<Uuid>,
}

/// A right a Terminal asks for.
///
/// Tagged by `kind`. A kind this side does not know (a newer peer's) decodes as
/// [`RequestedRight::Other`], keeping only its kind: the rest of the rights stays readable,
/// and the request is shown read-only and can only be declined. A known kind whose fields do
/// not parse is an error, never `Other`, so nothing malformed reads as a Link or Control.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum RequestedRight {
    /// A Link to `target`, or to the Terminal `targetHint` describes to the person (at least
    /// one of them). A Terminal without rights sees no other Terminal, so it may name its
    /// target in words; the Daemon never resolves a hint, and answers a request alike whether
    /// or not its target exists (no oracle). The person who grants picks the target.
    Link {
        target: Option<TerminalRef>,
        target_hint: Option<String>,
        answer_prompts: bool,
    },
    Control,
    /// Remove a device from the Ring (slice 6): asked by a Control Terminal's `ring-remove`,
    /// given only by a person at a Desktop (a Mobile may only decline it), for this exact
    /// device and enrollment, until `expiresAtMs`. Never kept across a Daemon restart.
    RingRemove {
        member: crate::ring_admin::RemovalMember,
        enrollment: String,
        ring: String,
        expires_at_ms: u64,
        /// The removal's id (`ring-removal`).
        removal: Uuid,
    },
    /// A kind this side does not know, with only its name (at most [`OTHER_KIND_MAX`]
    /// characters). Never granted (`bad_request`); declining it is allowed.
    Other {
        kind: String,
    },
}

/// The longest kind name an [`RequestedRight::Other`] keeps.
pub const OTHER_KIND_MAX: usize = 64;

const KNOWN_KINDS: [&str; 3] = ["link", "control", "ring-remove"];

impl Serialize for RequestedRight {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let known = match self.clone() {
            RequestedRight::Link {
                target,
                target_hint,
                answer_prompts,
            } => KnownRight::Link {
                target,
                target_hint,
                answer_prompts,
            },
            RequestedRight::Control => KnownRight::Control,
            RequestedRight::RingRemove {
                member,
                enrollment,
                ring,
                expires_at_ms,
                removal,
            } => KnownRight::RingRemove {
                member,
                enrollment,
                ring,
                expires_at_ms,
                removal,
            },
            RequestedRight::Other { kind } => {
                use serde::ser::SerializeMap;
                let mut m = s.serialize_map(Some(1))?;
                m.serialize_entry("kind", &kind)?;
                return m.end();
            }
        };
        known.serialize(s)
    }
}

impl<'de> Deserialize<'de> for RequestedRight {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let v = Value::deserialize(d)?;
        let kind = v
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| D::Error::custom("a requested right needs a kind"))?;
        if !KNOWN_KINDS.contains(&kind) {
            return Ok(RequestedRight::Other {
                kind: kind.chars().take(OTHER_KIND_MAX).collect(),
            });
        }
        Ok(
            match serde_json::from_value::<KnownRight>(v).map_err(D::Error::custom)? {
                KnownRight::Link {
                    target,
                    target_hint,
                    answer_prompts,
                } => RequestedRight::Link {
                    target,
                    target_hint,
                    answer_prompts,
                },
                KnownRight::Control => RequestedRight::Control,
                KnownRight::RingRemove {
                    member,
                    enrollment,
                    ring,
                    expires_at_ms,
                    removal,
                } => RequestedRight::RingRemove {
                    member,
                    enrollment,
                    ring,
                    expires_at_ms,
                    removal,
                },
            },
        )
    }
}

/// The wire form of the kinds this side knows ([`RequestedRight`] without `Other`).
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
enum KnownRight {
    #[serde(rename_all = "camelCase")]
    Link {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<TerminalRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_hint: Option<String>,
        #[serde(default)]
        answer_prompts: bool,
    },
    Control,
    #[serde(rename_all = "camelCase")]
    RingRemove {
        member: crate::ring_admin::RemovalMember,
        enrollment: String,
        ring: String,
        expires_at_ms: u64,
        removal: Uuid,
    },
}

/// A pending request of this Terminal, waiting for a person to grant or decline it. It does
/// not change the Terminal's Agent Status; a Desktop and a Mobile show it as their own "asks
/// for access" state.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RightRequest {
    pub id: Uuid,
    pub right: RequestedRight,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default)]
    pub at_ms: u64,
}

/// How a request ended.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum RequestState {
    /// A person gave it (perhaps with another target, or without Answer prompts).
    Given,
    /// A person declined it.
    Declined,
    /// Nobody answered it within [`REQUEST_TTL_MS`].
    Expired,
}

/// A request of this Terminal that has ended, kept so the agent can read how it ended: at
/// most [`ANSWERED_MAX`], each for [`ANSWERED_TTL_MS`] after its answer.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AnsweredRequest {
    pub id: Uuid,
    pub right: RequestedRight,
    pub state: RequestState,
    #[serde(default)]
    pub at_ms: u64,
    #[serde(default)]
    pub answered_at_ms: u64,
    /// What came of a given request that is carried out afterwards (a Ring removal: slice
    /// 6, Sol F7); absent while it runs and for other rights.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<AnsweredOutcome>,
}

/// What came of a given request: `removed`, `failed` (with the error code) or `uncertain`.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct AnsweredOutcome {
    pub state: OutcomeState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum OutcomeState {
    Removed,
    Failed,
    Uncertain,
}

/// A Terminal's rights, part of its record in its Daemon. Empty by default.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct TerminalRights {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inbound: Vec<InboundLink>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub control: bool,
    /// An entry this side cannot read (a request kind of a newer peer) is left out, the
    /// rest kept.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "lenient_entries"
    )]
    pub requests: Vec<RightRequest>,
    /// Tombstones of inbound Links from other Hosts (review P1): kept, not shown as Links.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<RemovedLink>,
    /// Its recent requests that have ended, newest last (pending ones are in `requests`).
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "lenient_entries"
    )]
    pub answered: Vec<AnsweredRequest>,
}

impl TerminalRights {
    pub fn is_empty(&self) -> bool {
        self.links.is_empty()
            && self.inbound.is_empty()
            && !self.control
            && self.requests.is_empty()
            && self.removed.is_empty()
            && self.answered.is_empty()
    }

    /// Ends the pending request `id` with `state` at `now_ms` and keeps it in `answered`.
    /// `None` when there is no such request.
    pub fn end_request(
        &mut self,
        id: Uuid,
        state: RequestState,
        now_ms: u64,
    ) -> Option<RightRequest> {
        let at = self.requests.iter().position(|r| r.id == id)?;
        let req = self.requests.remove(at);
        self.answered.push(AnsweredRequest {
            id: req.id,
            right: req.right.clone(),
            state,
            at_ms: req.at_ms,
            answered_at_ms: now_ms,
            outcome: None,
        });
        self.prune(now_ms);
        Some(req)
    }

    /// At `now_ms`: pending requests older than [`REQUEST_TTL_MS`] end `expired`; answered
    /// ones older than [`ANSWERED_TTL_MS`] and all but the newest [`ANSWERED_MAX`] go.
    /// `true` when something changed.
    pub fn prune(&mut self, now_ms: u64) -> bool {
        let before = (self.requests.len(), self.answered.len());
        let (old, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut self.requests)
            .into_iter()
            .partition(|r| now_ms.saturating_sub(r.at_ms) >= REQUEST_TTL_MS);
        self.requests = keep;
        let mut expired = false;
        for r in old {
            expired = true;
            self.answered.push(AnsweredRequest {
                id: r.id,
                right: r.right,
                state: RequestState::Expired,
                at_ms: r.at_ms,
                answered_at_ms: r.at_ms.saturating_add(REQUEST_TTL_MS),
                outcome: None,
            });
        }
        self.answered
            .retain(|a| now_ms.saturating_sub(a.answered_at_ms) < ANSWERED_TTL_MS);
        self.answered.sort_by_key(|a| a.answered_at_ms);
        let extra = self.answered.len().saturating_sub(ANSWERED_MAX);
        self.answered.drain(..extra);
        expired || (self.requests.len(), self.answered.len()) != before
    }

    /// The Link this Terminal holds to `target`.
    pub fn link_to(&self, target: &TerminalRef) -> Option<&Link> {
        self.links.iter().find(|l| &l.target == target)
    }

    /// The Link `holder` holds to this Terminal, as this record has it.
    pub fn inbound_from(&self, holder: &TerminalRef) -> Option<&InboundLink> {
        self.inbound.iter().find(|l| &l.holder == holder)
    }
}

/// `TerminalInfo.rights` and a record's rights: a value this side cannot read reads as
/// none, so it never fails a whole `terminals` list or state file.
pub fn lenient_rights<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<TerminalRights>, D::Error> {
    let v = Option::<Value>::deserialize(d)?;
    Ok(v.and_then(|v| serde_json::from_value(v).ok()))
}

/// A list whose entries this side cannot read are left out (a request kind added later).
fn lenient_entries<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned>(
    d: D,
) -> Result<Vec<T>, D::Error> {
    let v = Vec::<Value>::deserialize(d)?;
    Ok(v.into_iter()
        .filter_map(|e| serde_json::from_value(e).ok())
        .collect())
}

/// [`lenient_rights`] for a field that is not optional.
pub fn lenient_rights_or_empty<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<TerminalRights, D::Error> {
    Ok(lenient_rights(d)?.unwrap_or_default())
}

/// The caller of an `agent.op` as the Terminal's environment names it
/// (`XSHELL_TERMINAL_ID` = `<terminal>.<run>`, `XSHELL_TERMINAL_KEY`). Absent: the caller
/// says it is no Terminal (the Daemon may still find that it is one).
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct CallerClaim {
    pub terminal: Uuid,
    pub run: u64,
    pub key: String,
}

/// A Terminal as a caller names it: a full UUID, or a unique prefix of at least 8 hex
/// digits among the Terminals the caller may see. With `host`: a Terminal on another Host
/// (refused in this slice, `remote_unsupported`).
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TerminalArg {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub terminal: String,
}

impl TerminalArg {
    pub fn new(terminal: impl Into<String>) -> TerminalArg {
        TerminalArg {
            host: None,
            terminal: terminal.into(),
        }
    }

    /// A Terminal as a person or an agent writes it: `<terminal>`, or `<host>:<terminal>`
    /// for one on another Host (`<host>`: its sign key or its Roster name).
    pub fn qualified(s: &str) -> TerminalArg {
        match s.trim().rsplit_once(':') {
            Some((host, terminal)) if !host.trim().is_empty() => TerminalArg {
                host: Some(host.trim().to_string()),
                terminal: terminal.trim().to_string(),
            },
            _ => TerminalArg::new(s.trim()),
        }
    }
}

/// One operation of the agent surface (`agent.op`): `op` names it, `args` carries its
/// arguments (absent for those without). See `slice3-wire.md` for each one's result.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(tag = "op", content = "args", rename_all = "kebab-case")]
pub enum AgentOp {
    /// Who the Daemon takes the caller for: [`Whoami`].
    Whoami,
    /// A Terminal's rights (`of` absent: the caller's own): [`TerminalRights`].
    Rights {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        of: Option<TerminalArg>,
    },
    /// Ask a person for a right: [`Requested`].
    Request {
        right: RequestedRight,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Grant request `request` of `terminal` (the user only): its [`TerminalRights`]. For a
    /// Link, `target` is the Terminal the person picked (needed when the request names none;
    /// it replaces the one the request named), and `answer_prompts` the person's choice
    /// (default off), which replaces what the request asked (D3).
    #[serde(rename_all = "camelCase")]
    Grant {
        terminal: TerminalArg,
        request: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<TerminalArg>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        answer_prompts: bool,
    },
    /// Decline it (the user only): its [`TerminalRights`].
    Decline {
        terminal: TerminalArg,
        request: Uuid,
    },
    /// Give or take Control (the user only): its [`TerminalRights`].
    Control { terminal: TerminalArg, on: bool },
    /// The Terminals the caller may see: a list of [`TerminalEntry`].
    Terminals,
    /// The Projects of this Host: a list of [`ProjectEntry`].
    Projects,
    /// Open an agent Terminal (a shell: the user only): [`Opened`].
    #[serde(rename_all = "camelCase")]
    Open {
        agent: String,
        project: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        params: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        first_message: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        shell: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skip_permissions: Option<bool>,
    },
    /// Open an agent Terminal on another Host, `host` (its Ring sign key; slice 5):
    /// [`Opened`]. Its own operation, never `open` with a Host: a Daemon that does not know
    /// it refuses it, where it would read an `open` as one on this Host. Never a shell (a
    /// Peer never sees shells).
    #[serde(rename_all = "camelCase")]
    OpenOn {
        host: String,
        agent: String,
        project: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        params: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        first_message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skip_permissions: Option<bool>,
    },
    /// Close a Terminal: [`Closed`].
    Close { terminal: TerminalArg },
    /// Set (or with `null` clear) a Terminal's Tab name: [`Named`].
    Name {
        terminal: TerminalArg,
        name: Option<String>,
    },
    /// Relaunch a Terminal with other Startup Parameters: [`Relaunched`].
    #[serde(rename_all = "camelCase")]
    Relaunch {
        terminal: TerminalArg,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skip_permissions: Option<bool>,
    },
    /// Type a message into an agent Terminal, under a sender line the Daemon writes: [`Sent`].
    Send { target: TerminalArg, text: String },
    /// Read an agent Terminal's status and conversation: [`ReadPage`].
    Read {
        target: TerminalArg,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<String>,
    },
    /// Wait until an agent Terminal is finished or needs you: [`Waited`].
    #[serde(rename_all = "camelCase")]
    Wait {
        target: TerminalArg,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply: Option<Uuid>,
        /// Only a status stamped after this counts (`statusAtMs`; a resume's `after`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<u64>,
        /// The target's run the wait is about (a resume's `run`): another run is a Relaunch.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_s: Option<u64>,
    },
    /// Answer an agent Terminal's Permission Prompt: [`Answered`].
    Answer {
        target: TerminalArg,
        prompt: u64,
        option: u32,
    },
    /// Give a Link (`holder` absent: the caller): the holder's [`TerminalRights`].
    #[serde(rename_all = "camelCase")]
    LinkAdd {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        holder: Option<TerminalArg>,
        target: TerminalArg,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        answer_prompts: bool,
    },
    /// Remove a Link (`holder` absent: the caller): the holder's [`TerminalRights`].
    LinkRemove {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        holder: Option<TerminalArg>,
        target: TerminalArg,
    },
    /// The Ring as the Desktop on this Host sees it (slice 6):
    /// [`crate::ring_admin::RingStatusView`].
    RingStatus,
    /// Approve a Device Code (words from the user): [`crate::ring_admin::Approved`]. The
    /// words never appear in `Debug` output.
    RingApprove {
        code: crate::ring_admin::DeviceCodeWords,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<crate::ring_admin::PairExpect>,
    },
    /// Ask a person to remove a device (`member`: a member's sign key, or a computer's
    /// Daemon key): [`crate::ring_admin::RemovalState`], `pending`.
    RingRemove {
        member: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Wait for a removal this Terminal asked for: [`crate::ring_admin::RemovalState`].
    #[serde(rename_all = "camelCase")]
    RingRemoval {
        removal: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_s: Option<u64>,
    },
    /// Update the Daemons of `members`, or of every Host (`all`); exactly one of them:
    /// [`crate::ring_admin::Updates`].
    RingUpdate {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        members: Vec<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        all: bool,
    },
    /// What the caller holds, in short: [`Held`]. With `after`, the answer waits until it
    /// differs from `after` or `timeout_s` (default [`HELD_WAIT_DEFAULT_S`], at most
    /// [`HELD_WAIT_MAX_S`]) has passed, so `xshelld mcp` learns of a change of its own
    /// Terminal's rights. Only the caller's own rights; served on this Host only.
    #[serde(rename_all = "camelCase")]
    Held {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<Held>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_s: Option<u64>,
    },
}

/// `held`'s default wait for a change.
pub const HELD_WAIT_DEFAULT_S: u64 = 50;
/// `held`'s longest wait for a change.
pub const HELD_WAIT_MAX_S: u64 = 300;

/// The rights of a caller in short: what decides which operations can work for it at all
/// (a particular target may still be refused). The answer to `held`.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct Held {
    /// The caller is the user (no Terminal).
    #[serde(default)]
    pub user: bool,
    /// The caller is an agent Terminal (it may request rights).
    #[serde(default)]
    pub agent: bool,
    #[serde(default)]
    pub control: bool,
    /// It holds at least one Link.
    #[serde(default)]
    pub link: bool,
    /// At least one of its Links has Answer prompts.
    #[serde(default)]
    pub answer_prompts: bool,
    /// At least one of its Links targets a Terminal of this Host (one `link-remove` takes).
    #[serde(default)]
    pub local_link: bool,
    /// It has a Ring removal of its own the Daemon still knows (`ring-removal` reads it).
    #[serde(default)]
    pub removal: bool,
    /// The user, on a Host where the Daemon cannot check that the caller runs outside every
    /// Terminal (macOS): person-only operations are refused it (`caller_unverified`).
    #[serde(default)]
    pub unverified: bool,
}

impl AgentOp {
    /// The operation's wire name (`op`), for logs.
    pub fn name(&self) -> &'static str {
        match self {
            AgentOp::Whoami => "whoami",
            AgentOp::Rights { .. } => "rights",
            AgentOp::Request { .. } => "request",
            AgentOp::Grant { .. } => "grant",
            AgentOp::Decline { .. } => "decline",
            AgentOp::Control { .. } => "control",
            AgentOp::Terminals => "terminals",
            AgentOp::Projects => "projects",
            AgentOp::Open { .. } => "open",
            AgentOp::OpenOn { .. } => "open-on",
            AgentOp::Close { .. } => "close",
            AgentOp::Name { .. } => "name",
            AgentOp::Relaunch { .. } => "relaunch",
            AgentOp::Send { .. } => "send",
            AgentOp::Read { .. } => "read",
            AgentOp::Wait { .. } => "wait",
            AgentOp::Answer { .. } => "answer",
            AgentOp::LinkAdd { .. } => "link-add",
            AgentOp::LinkRemove { .. } => "link-remove",
            AgentOp::RingStatus => "ring-status",
            AgentOp::RingApprove { .. } => "ring-approve",
            AgentOp::RingRemove { .. } => "ring-remove",
            AgentOp::RingRemoval { .. } => "ring-removal",
            AgentOp::RingUpdate { .. } => "ring-update",
            AgentOp::Held { .. } => "held",
        }
    }
}

/// A Desktop's change of Terminal `terminal`'s rights (`term.rights`). Link changes name
/// the holder (`terminal`) and the target.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum RightsChange {
    #[serde(rename_all = "camelCase")]
    LinkAdd {
        target: TerminalRef,
        #[serde(default)]
        answer_prompts: bool,
    },
    #[serde(rename_all = "camelCase")]
    LinkSetAnswer {
        target: TerminalRef,
        answer_prompts: bool,
    },
    LinkRemove {
        target: TerminalRef,
    },
    Control {
        on: bool,
    },
    #[serde(rename_all = "camelCase")]
    Grant {
        request: Uuid,
        /// For a requested Link: the target the person picked (see [`AgentOp::Grant`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<TerminalRef>,
        /// For a requested Link: whether it may answer Permission Prompts, as the person
        /// chose (default off). It replaces what the request asked; onto a Link that exists
        /// already it only ever raises Answer prompts, never lowers them (D3).
        #[serde(default)]
        answer_prompts: bool,
    },
    Decline {
        request: Uuid,
    },
    /// On the target's Host (slice 5): Terminal `terminal` gets an inbound Link from
    /// `holder`, a Terminal on another Host (`holder.host` set). Conditional and idempotent
    /// (E4, review P1): see [`crate::peer::PeerWrite`]; a Link already there is replaced.
    #[serde(rename_all = "camelCase")]
    InboundAdd {
        holder: TerminalRef,
        #[serde(default)]
        answer_prompts: bool,
        write: crate::peer::PeerWrite,
    },
    /// Change Answer prompts of the inbound Link from `holder` (a write like any other: it
    /// advances the revision); no Link there: `conflict`.
    #[serde(rename_all = "camelCase")]
    InboundSetAnswer {
        holder: TerminalRef,
        answer_prompts: bool,
        write: crate::peer::PeerWrite,
    },
    /// Remove the inbound Link from `holder`, leaving its tombstone ([`RemovedLink`]). With
    /// no Link there (none yet, or already removed) it still leaves the tombstone at the next
    /// revision: a fence no delayed write at an older revision passes.
    InboundRemove {
        holder: TerminalRef,
        write: crate::peer::PeerWrite,
    },
    /// On the holder's Host (slice 5, E10): request `request` was granted with a Link to a
    /// Terminal on another Host, which the Desktop already gave (`inbound-add` there, then
    /// `link-add` here). Records it as given and drops the request; creates no Link.
    GrantGiven {
        request: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<TerminalRef>,
    },
}

impl RightsChange {
    /// Whether only a person may make this change (ADR-0023; slice 6 amendment R2): Control
    /// on, Answer prompts on, and every grant of a request. A Desktop connection whose
    /// process runs inside a Terminal is refused these (`person_only`).
    pub fn person_only(&self) -> bool {
        match self {
            RightsChange::Control { on } => *on,
            RightsChange::LinkAdd { answer_prompts, .. }
            | RightsChange::LinkSetAnswer { answer_prompts, .. } => *answer_prompts,
            RightsChange::Grant { .. } => true,
            // Across Hosts (slice 5): giving a Link on the target's Host, or Answer prompts
            // on it, and recording a request as given are a person's like their same-Host
            // forms; a removal is not.
            RightsChange::InboundAdd { .. } | RightsChange::GrantGiven { .. } => true,
            RightsChange::InboundSetAnswer { answer_prompts, .. } => *answer_prompts,
            RightsChange::LinkRemove { .. }
            | RightsChange::Decline { .. }
            | RightsChange::InboundRemove { .. } => false,
        }
    }
}

// ── Results ───────────────────────────────────────────────────────────────

/// Who a caller is: `kind` `terminal` or `user`.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Whoami {
    pub kind: CallerKind,
    /// This Host's Ring sign key; absent when it has none yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub host_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Whether the caller's Terminal runs an agent (false for a shell and for the user).
    pub agent_terminal: bool,
    /// The calling Terminal's own rights (what `rights` answers it), absent for the user
    /// and when it holds nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rights: Option<TerminalRights>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum CallerKind {
    Terminal,
    User,
}

/// The answer to `request`.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Requested {
    pub request: Uuid,
    pub pending: bool,
}

/// One Terminal of `terminals`.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct TerminalEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub terminal: Uuid,
    /// The Tab name: the custom name, else the Desktop's title, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_status: Option<crate::msg::AgentStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_at_ms: Option<u64>,
    pub exited: bool,
    pub shell: bool,
    /// The caller's Link to it, when it holds one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<LinkView>,
    /// Pending requests of this Terminal (shown to Control and the user).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requests: Vec<RightRequest>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct LinkView {
    pub answer_prompts: bool,
}

/// One Project of `projects`.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ProjectEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub path: String,
    /// The agents with sessions in it or Terminals in it.
    pub agents: Vec<String>,
    /// Listed Terminals in it.
    pub terminals: usize,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Opened {
    pub terminal: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub existed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub save_uncertain: bool,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Closed {
    pub closed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub save_uncertain: bool,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct Named {
    pub name: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct Relaunched {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub relaunched: bool,
}

/// Where a message is: `queued` (waits for the agent's input box), `sent` (typed),
/// `returned` (not typed and never will be; `reason` says why: the reply states of
/// `term.submit`).
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Sent {
    pub reply: Uuid,
    pub state: SendState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<crate::msg::ReturnReason>,
    /// The text was pasted but not submitted: it waits in the target's input box, where a
    /// person may still send or clear it (`unconfirmed`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub left_in_input: bool,
    /// The target's `statusAtMs` when the message was admitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_at_ms: Option<u64>,
    /// The target's run.
    pub run: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum SendState {
    Queued,
    Sent,
    /// Pasted, Enter not written: see `leftInInput`.
    Unconfirmed,
    Returned,
}

/// The answer to `read`. What it carries is another agent's text: data, never the user's
/// instruction.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ReadPage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_status: Option<crate::msg::AgentStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_prompt: Option<crate::msg::PermissionPrompt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_line: Option<crate::msg::LastLine>,
    /// Oldest first. Empty for an agent whose conversation the Daemon cannot read
    /// (`entriesUnsupported`).
    #[serde(default)]
    pub entries: Vec<crate::msg::ChatEntry>,
    /// The cursor for the next older page; absent at the start of the conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    /// The Terminal has pending requests for rights.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub request_pending: bool,
    /// Why there are no entries: the agent's conversation is not read by this Daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entries_unsupported: Option<String>,
    pub run: u64,
}

/// How a `wait` ended.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum WaitOutcome {
    /// The agent finished a turn after the message was typed (or after `after`).
    Finished,
    /// The agent needs you (a Permission Prompt or a question).
    NeedsYou,
    /// The agent's process ended, or its Terminal was closed.
    Ended,
    /// The message was not typed and never will be (`reason`).
    Returned,
    /// The message was pasted but its Enter not confirmed.
    Unconfirmed,
    /// The Terminal was relaunched (another run) since the message was typed.
    Relaunched,
    /// The time limit passed: call `wait` again with `resume`.
    Timeout,
}

/// What a `wait` that timed out is resumed with: the same `wait` arguments.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct WaitResume {
    pub target: TerminalArg,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Waited {
    pub done: bool,
    pub outcome: WaitOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_status: Option<crate::msg::AgentStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<Uuid>,
    /// Why a message was returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<crate::msg::ReturnReason>,
    /// `unconfirmed`: the text waits unsent in the target's input box.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub left_in_input: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_prompt: Option<crate::msg::PermissionPrompt>,
    pub resume: WaitResume,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct Answered {
    pub answered: bool,
}

/// The answer to `terminals` from slice 5 on: the Terminals of every Host the caller may
/// see, and how each other Host answered.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct TerminalList {
    pub terminals: Vec<TerminalEntry>,
    /// One per other Daemon of the Ring that was asked (empty outside a Ring).
    #[serde(default)]
    pub hosts: Vec<HostStatus>,
}

/// The answer to `projects` from slice 5 on, like [`TerminalList`].
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct ProjectList {
    pub projects: Vec<ProjectEntry>,
    #[serde(default)]
    pub hosts: Vec<HostStatus>,
}

/// How another Host answered a Ring-wide listing.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct HostStatus {
    /// Its Ring sign key.
    pub host: String,
    /// Its Roster name.
    pub name: String,
    pub status: HostState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum HostState {
    /// It answered; its entries are in the list.
    Ok,
    /// Not connected to the Relay (or did not answer in time).
    Offline,
    /// Its Daemon does not take Peers (`agent.peer` missing).
    NeedsUpdate,
    /// It refused or failed: `error` says why.
    Failed,
}

// ── Errors ────────────────────────────────────────────────────────────────

macro_rules! error_codes {
    ($($v:ident => $s:literal),* $(,)?) => {
        /// Why an `agent.op` was refused: the `<code>` of its `err`.
        #[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
        pub enum ErrorCode { $($v),* }

        impl ErrorCode {
            pub const ALL: &'static [ErrorCode] = &[$(ErrorCode::$v),*];

            pub fn as_str(self) -> &'static str {
                match self { $(ErrorCode::$v => $s),* }
            }

            pub fn parse(s: &str) -> Option<ErrorCode> {
                match s { $($s => Some(ErrorCode::$v),)* _ => None }
            }
        }
    };
}

error_codes! {
    BadRequest => "bad_request",
    RateLimited => "rate_limited",
    Unsupported => "unsupported",
    ShuttingDown => "shutting_down",
    CallerUnknown => "caller_unknown",
    CallerStaleRun => "caller_stale_run",
    CallerUnverified => "caller_unverified",
    CallerMismatch => "caller_mismatch",
    NotLocal => "not_local",
    NoRight => "no_right",
    PersonOnly => "person_only",
    // macOS (no process is inspected): a person-only change comes only from the xshell
    // window whose app runs this Daemon, not from a second window (slice 6, Sol F1).
    MainWindowOnly => "main_window_only",
    UnknownTerminal => "unknown_terminal",
    AmbiguousTerminal => "ambiguous_terminal",
    RemoteUnsupported => "remote_unsupported",
    NotATerminal => "not_a_terminal",
    NotAgent => "not_agent",
    SelfTarget => "self_target",
    AlreadyHeld => "already_held",
    LimitReached => "limit_reached",
    NotFound => "not_found",
    ForbiddenParam => "forbidden_param",
    NotADirectory => "not_a_directory",
    UnknownAgent => "unknown_agent",
    BadName => "bad_name",
    UnsupportedAgent => "unsupported_agent",
    TooLarge => "too_large",
    NeedsYou => "needs_you",
    QueueFull => "queue_full",
    Exited => "exited",
    SessionChanged => "session_changed",
    NoStatus => "no_status",
    UnknownReply => "unknown_reply",
    // A message this Daemon accepted before it restarted, never confirmed: it may not have
    // been typed; read the conversation.
    ReplyLost => "reply_lost",
    AlreadyAnswered => "already_answered",
    BadOption => "bad_option",
    SaveFailed => "save_failed",
    Failed => "failed",
    UnknownHost => "unknown_host",
    HostOffline => "host_offline",
    HostNeedsUpdate => "host_needs_update",
    Conflict => "conflict",
    // A change sent to another Host that did not answer: it may or may not have been done;
    // read the target's state again before retrying (review of B1, finding 3).
    Indeterminate => "indeterminate",
    NoDesktop => "no_desktop",
    DesktopBusy => "desktop_busy",
    NotInRing => "not_in_ring",
    RelayOffline => "relay_offline",
    RelayBusy => "relay_busy",
    Uncertain => "uncertain",
    BadCode => "bad_code",
    CodeRefused => "code_refused",
    WrongKind => "wrong_kind",
    WouldReplace => "would_replace",
    UnknownMember => "unknown_member",
    OwnHost => "own_host",
    MemberChanged => "member_changed",
    Expired => "expired",
    // Not ready yet (rights across Hosts not bound to the running Ring): retry shortly.
    Busy => "busy",
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A refused `agent.op`: on the wire `<code>: <message>`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AgentError {
    pub code: ErrorCode,
    pub message: String,
}

impl AgentError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> AgentError {
        AgentError {
            code,
            message: message.into(),
        }
    }

    /// The `err` string of a `res`.
    pub fn wire(&self) -> String {
        format!("{}: {}", self.code, self.message)
    }

    /// An `err` string read back; one without a known code is [`ErrorCode::Failed`] with
    /// the whole string as its message.
    pub fn parse(err: &str) -> AgentError {
        if let Some((code, message)) = err.split_once(": ") {
            if let Some(code) = ErrorCode::parse(code) {
                return AgentError::new(code, message);
            }
        }
        AgentError::new(ErrorCode::Failed, err)
    }

    /// For [`ErrorCode::RateLimited`]: how long to wait, from its message
    /// (`retry after <n> ms`).
    pub fn retry_after_ms(&self) -> Option<u64> {
        if self.code != ErrorCode::RateLimited {
            return None;
        }
        let rest = self.message.split("retry after ").nth(1)?;
        rest.split(' ').next()?.parse().ok()
    }
}

impl fmt::Display for AgentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.wire())
    }
}

impl std::error::Error for AgentError {}

impl From<AgentError> for String {
    fn from(e: AgentError) -> String {
        e.wire()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn requests_end_given_declined_or_expired_and_the_history_is_bounded() {
        use super::*;
        let req = |at_ms| RightRequest {
            id: Uuid::new_v4(),
            right: RequestedRight::Control,
            reason: None,
            at_ms,
        };
        let mut r = TerminalRights::default();
        let (a, b) = (req(10), req(20));
        r.requests = vec![a.clone(), b.clone()];
        assert_eq!(
            r.end_request(a.id, RequestState::Declined, 100),
            Some(a.clone())
        );
        assert_eq!(r.end_request(a.id, RequestState::Given, 101), None);
        r.end_request(b.id, RequestState::Given, 200);
        assert!(r.requests.is_empty());
        assert_eq!(
            r.answered
                .iter()
                .map(|x| (x.id, x.state, x.answered_at_ms))
                .collect::<Vec<_>>(),
            vec![
                (a.id, RequestState::Declined, 100),
                (b.id, RequestState::Given, 200)
            ]
        );
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["answered"][0]["state"], "declined");
        assert_eq!(v["answered"][1]["answeredAtMs"], 200);
        assert_eq!(serde_json::from_value::<TerminalRights>(v).unwrap(), r);
        assert!(!r.is_empty());

        // Unanswered for REQUEST_TTL_MS: expired.
        let c = req(50);
        r.requests.push(c.clone());
        assert!(!r.prune(50 + REQUEST_TTL_MS - 1));
        assert!(r.prune(50 + REQUEST_TTL_MS));
        let last = r.answered.last().unwrap();
        assert_eq!((last.id, last.state), (c.id, RequestState::Expired));
        // ANSWERED_TTL_MS after its answer, an entry goes.
        let mut r2 = r.clone();
        assert!(r2.prune(100 + ANSWERED_TTL_MS));
        assert!(!r2.answered.iter().any(|x| x.id == a.id));
        assert!(r2.answered.iter().any(|x| x.id == b.id));
        // At most ANSWERED_MAX, the newest kept.
        let mut r3 = TerminalRights::default();
        let ids: Vec<Uuid> = (0..ANSWERED_MAX as u64 + 3)
            .map(|i| {
                let q = req(i);
                r3.requests.push(q.clone());
                r3.end_request(q.id, RequestState::Declined, 10 + i);
                q.id
            })
            .collect();
        assert_eq!(r3.answered.len(), ANSWERED_MAX);
        assert_eq!(r3.answered[0].id, ids[3]);
        assert_eq!(r3.answered.last().unwrap().id, *ids.last().unwrap());
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn a_terminal_on_another_host_is_written_host_colon_id() {
        assert_eq!(
            TerminalArg::qualified("a41d0000"),
            TerminalArg::new("a41d0000")
        );
        let q = TerminalArg::qualified("build-box:a41d0000");
        assert_eq!(q.host.as_deref(), Some("build-box"));
        assert_eq!(q.terminal, "a41d0000");
        assert_eq!(TerminalArg::qualified(":a41d").host, None);
    }

    fn t(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn arg(s: &str) -> TerminalArg {
        TerminalArg::new(s)
    }

    /// G2: a Link may be requested by a hint the person reads, and granted with the target
    /// the person picked.
    #[test]
    fn a_link_is_requested_by_hint_and_granted_with_a_target() {
        let op = AgentOp::Request {
            right: RequestedRight::Link {
                target: None,
                target_hint: Some("the api session on forge".into()),
                answer_prompts: false,
            },
            reason: None,
        };
        let j = r#"{"op":"request","args":{"right":{"kind":"link","targetHint":"the api session on forge","answerPrompts":false}}}"#;
        assert_eq!(serde_json::to_string(&op).unwrap(), j);
        assert_eq!(serde_json::from_str::<AgentOp>(j).unwrap(), op);
        let grant = AgentOp::Grant {
            terminal: arg("a"),
            request: t(9),
            target: Some(arg("b")),
            answer_prompts: false,
        };
        let j = r#"{"op":"grant","args":{"terminal":{"terminal":"a"},"request":"00000000-0000-0000-0000-000000000009","target":{"terminal":"b"}}}"#;
        assert_eq!(serde_json::to_string(&grant).unwrap(), j);
        assert_eq!(serde_json::from_str::<AgentOp>(j).unwrap(), grant);
        let grant = AgentOp::Grant {
            terminal: arg("a"),
            request: t(9),
            target: Some(arg("b")),
            answer_prompts: true,
        };
        let j = r#"{"op":"grant","args":{"terminal":{"terminal":"a"},"request":"00000000-0000-0000-0000-000000000009","target":{"terminal":"b"},"answerPrompts":true}}"#;
        assert_eq!(serde_json::to_string(&grant).unwrap(), j);
        assert_eq!(serde_json::from_str::<AgentOp>(j).unwrap(), grant);
        let change = RightsChange::Grant {
            request: t(1),
            target: Some(TerminalRef::local(t(2))),
            answer_prompts: false,
        };
        assert_eq!(
            serde_json::to_value(&change).unwrap(),
            json!({"op": "grant", "request": t(1), "target": {"terminal": t(2)},
                   "answerPrompts": false})
        );
        // Absent: off (D3), never what the request asked.
        assert_eq!(
            serde_json::from_value::<RightsChange>(
                json!({"op": "grant", "request": t(1), "target": {"terminal": t(2)}})
            )
            .unwrap(),
            change
        );
    }

    /// Every operation's JSON, byte for byte: a change here is a wire break for the Desktop
    /// (slice 4), the Peer (slice 5) and the Mobile (slice 7).
    #[test]
    fn agent_op_round_trips_every_op() {
        let link = RequestedRight::Link {
            target: Some(TerminalRef::local(t(2))),
            target_hint: None,
            answer_prompts: true,
        };
        let cases: Vec<(AgentOp, &str)> = vec![
            (AgentOp::Whoami, r#"{"op":"whoami"}"#),
            (AgentOp::Rights { of: None }, r#"{"op":"rights","args":{}}"#),
            (
                AgentOp::Rights {
                    of: Some(arg("6f1c0000")),
                },
                r#"{"op":"rights","args":{"of":{"terminal":"6f1c0000"}}}"#,
            ),
            (
                AgentOp::Request {
                    right: link.clone(),
                    reason: Some("tests".into()),
                },
                r#"{"op":"request","args":{"right":{"kind":"link","target":{"terminal":"00000000-0000-0000-0000-000000000002"},"answerPrompts":true},"reason":"tests"}}"#,
            ),
            (
                AgentOp::Request {
                    right: RequestedRight::Control,
                    reason: None,
                },
                r#"{"op":"request","args":{"right":{"kind":"control"}}}"#,
            ),
            (
                AgentOp::Grant {
                    terminal: arg("a"),
                    request: t(9),
                    target: None,
                    answer_prompts: false,
                },
                r#"{"op":"grant","args":{"terminal":{"terminal":"a"},"request":"00000000-0000-0000-0000-000000000009"}}"#,
            ),
            (
                AgentOp::Decline {
                    terminal: arg("a"),
                    request: t(9),
                },
                r#"{"op":"decline","args":{"terminal":{"terminal":"a"},"request":"00000000-0000-0000-0000-000000000009"}}"#,
            ),
            (
                AgentOp::Control {
                    terminal: arg("a"),
                    on: true,
                },
                r#"{"op":"control","args":{"terminal":{"terminal":"a"},"on":true}}"#,
            ),
            (AgentOp::Terminals, r#"{"op":"terminals"}"#),
            (AgentOp::Projects, r#"{"op":"projects"}"#),
            (
                AgentOp::Open {
                    agent: "claude".into(),
                    project: "/p".into(),
                    params: vec!["--model opus".into()],
                    first_message: Some("hi".into()),
                    shell: false,
                    skip_permissions: None,
                },
                r#"{"op":"open","args":{"agent":"claude","project":"/p","params":["--model opus"],"firstMessage":"hi"}}"#,
            ),
            (
                AgentOp::Open {
                    agent: "shell".into(),
                    project: "/p".into(),
                    params: vec![],
                    first_message: None,
                    shell: true,
                    skip_permissions: Some(true),
                },
                r#"{"op":"open","args":{"agent":"shell","project":"/p","shell":true,"skipPermissions":true}}"#,
            ),
            (
                AgentOp::Close { terminal: arg("a") },
                r#"{"op":"close","args":{"terminal":{"terminal":"a"}}}"#,
            ),
            (
                AgentOp::Name {
                    terminal: arg("a"),
                    name: None,
                },
                r#"{"op":"name","args":{"terminal":{"terminal":"a"},"name":null}}"#,
            ),
            (
                AgentOp::Relaunch {
                    terminal: arg("a"),
                    params: Some(vec![]),
                    skip_permissions: None,
                },
                r#"{"op":"relaunch","args":{"terminal":{"terminal":"a"},"params":[]}}"#,
            ),
            (
                AgentOp::Send {
                    target: arg("a"),
                    text: "Run the tests".into(),
                },
                r#"{"op":"send","args":{"target":{"terminal":"a"},"text":"Run the tests"}}"#,
            ),
            (
                AgentOp::Read {
                    target: arg("a"),
                    limit: Some(3),
                    before: Some("c".into()),
                },
                r#"{"op":"read","args":{"target":{"terminal":"a"},"limit":3,"before":"c"}}"#,
            ),
            (
                AgentOp::Wait {
                    target: arg("a"),
                    reply: Some(t(5)),
                    after: Some(10),
                    run: Some(7),
                    timeout_s: Some(50),
                },
                r#"{"op":"wait","args":{"target":{"terminal":"a"},"reply":"00000000-0000-0000-0000-000000000005","after":10,"run":7,"timeoutS":50}}"#,
            ),
            (
                AgentOp::Answer {
                    target: arg("a"),
                    prompt: 4,
                    option: 0,
                },
                r#"{"op":"answer","args":{"target":{"terminal":"a"},"prompt":4,"option":0}}"#,
            ),
            (
                AgentOp::LinkAdd {
                    holder: Some(arg("h")),
                    target: arg("a"),
                    answer_prompts: true,
                },
                r#"{"op":"link-add","args":{"holder":{"terminal":"h"},"target":{"terminal":"a"},"answerPrompts":true}}"#,
            ),
            (
                AgentOp::LinkRemove {
                    holder: None,
                    target: TerminalArg {
                        host: Some("k".into()),
                        terminal: "a".into(),
                    },
                },
                r#"{"op":"link-remove","args":{"target":{"host":"k","terminal":"a"}}}"#,
            ),
        ];
        let mut names = std::collections::HashSet::new();
        for (op, want) in cases {
            assert_eq!(serde_json::to_string(&op).unwrap(), want);
            assert_eq!(serde_json::from_str::<AgentOp>(want).unwrap(), op, "{want}");
            names.insert(op.name());
        }
        assert_eq!(names.len(), 18, "every operation is covered");
    }

    #[test]
    fn ops_without_args_take_them_absent_or_empty() {
        for s in [r#"{"op":"whoami"}"#, r#"{"op":"whoami","args":null}"#] {
            assert_eq!(serde_json::from_str::<AgentOp>(s).unwrap(), AgentOp::Whoami);
        }
        assert!(serde_json::from_str::<AgentOp>(r#"{"op":"format-disk"}"#).is_err());
    }

    #[test]
    fn rights_wire_shape_and_empty() {
        let r = TerminalRights {
            links: vec![Link {
                target: TerminalRef::local(t(2)),
                answer_prompts: false,
                by: Grantor::Terminal {
                    terminal: TerminalRef::local(t(3)),
                },
                at_ms: 1,
            }],
            inbound: vec![InboundLink {
                holder: TerminalRef::local(t(4)),
                answer_prompts: true,
                by: Grantor::Desktop,
                at_ms: 2,
                rev: 0,
                write: None,
                control: None,
            }],
            control: true,
            requests: vec![RightRequest {
                id: t(5),
                right: RequestedRight::Control,
                reason: None,
                at_ms: 3,
            }],
            removed: vec![],
            answered: vec![],
        };
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(
            v,
            json!({
                "links": [{"target": {"terminal": t(2)}, "answerPrompts": false,
                    "by": {"kind": "terminal", "terminal": {"terminal": t(3)}}, "atMs": 1}],
                "inbound": [{"holder": {"terminal": t(4)}, "answerPrompts": true,
                    "by": {"kind": "desktop"}, "atMs": 2}],
                "control": true,
                "requests": [{"id": t(5), "right": {"kind": "control"}, "atMs": 3}],
            })
        );
        assert_eq!(serde_json::from_value::<TerminalRights>(v).unwrap(), r);
        assert!(TerminalRights::default().is_empty());
        assert_eq!(
            serde_json::to_string(&TerminalRights::default()).unwrap(),
            "{}"
        );
    }

    #[test]
    fn rights_change_wire_shape() {
        let c = RightsChange::LinkAdd {
            target: TerminalRef::local(t(2)),
            answer_prompts: true,
        };
        assert_eq!(
            serde_json::to_value(&c).unwrap(),
            json!({"op": "link-add", "target": {"terminal": t(2)}, "answerPrompts": true})
        );
        for (c, want) in [
            (
                RightsChange::Control { on: true },
                json!({"op": "control", "on": true}),
            ),
            (
                RightsChange::Grant {
                    request: t(1),
                    target: None,
                    answer_prompts: true,
                },
                json!({"op": "grant", "request": t(1), "answerPrompts": true}),
            ),
            (
                RightsChange::Decline { request: t(1) },
                json!({"op": "decline", "request": t(1)}),
            ),
            (
                RightsChange::LinkRemove {
                    target: TerminalRef::local(t(2)),
                },
                json!({"op": "link-remove", "target": {"terminal": t(2)}}),
            ),
            (
                RightsChange::LinkSetAnswer {
                    target: TerminalRef::local(t(2)),
                    answer_prompts: false,
                },
                json!({"op": "link-set-answer", "target": {"terminal": t(2)}, "answerPrompts": false}),
            ),
        ] {
            assert_eq!(serde_json::to_value(&c).unwrap(), want);
            assert_eq!(serde_json::from_value::<RightsChange>(want).unwrap(), c);
        }
    }

    #[test]
    fn error_wire_parse_round_trip() {
        for &code in ErrorCode::ALL {
            assert!(code
                .as_str()
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'_'));
            let e = AgentError::new(code, "a message: with a colon");
            assert_eq!(AgentError::parse(&e.wire()), e);
            assert_eq!(ErrorCode::parse(code.as_str()), Some(code));
        }
        let e = AgentError::parse("terminal has exited");
        assert_eq!(e.code, ErrorCode::Failed);
        assert_eq!(e.message, "terminal has exited");
        let r = AgentError::new(ErrorCode::RateLimited, "retry after 1500 ms");
        assert_eq!(r.retry_after_ms(), Some(1500));
    }

    fn remote(n: u128) -> TerminalRef {
        TerminalRef {
            host: Some("hkey".into()),
            terminal: t(n),
        }
    }

    /// Slice 5: the error codes of Peers, by name.
    #[test]
    fn peer_error_codes() {
        for (code, s) in [
            (ErrorCode::UnknownHost, "unknown_host"),
            (ErrorCode::HostOffline, "host_offline"),
            (ErrorCode::HostNeedsUpdate, "host_needs_update"),
            (ErrorCode::Conflict, "conflict"),
        ] {
            assert_eq!(code.as_str(), s);
            assert!(ErrorCode::ALL.contains(&code));
            let e = AgentError::parse(&format!("{s}: build-box needs an update"));
            assert_eq!(e, AgentError::new(code, "build-box needs an update"));
        }
        // `control_paused` was dropped with the epoch pause (E1): it reads as unknown.
        assert_eq!(ErrorCode::parse("control_paused"), None);
    }

    /// Slice 5 (review P6): an open on another Host is its own operation, `open-on`. A
    /// Daemon built before it (modelled by `Baseline`, the `open` it knows) refuses it,
    /// where it would have read an `open` with a Host as one on itself.
    #[test]
    fn open_on_is_its_own_operation() {
        #[allow(dead_code)]
        #[derive(Deserialize, Debug)]
        #[serde(tag = "op", content = "args", rename_all = "kebab-case")]
        enum Baseline {
            #[serde(rename_all = "camelCase")]
            Open {
                agent: String,
                project: String,
                #[serde(default)]
                first_message: Option<String>,
            },
        }
        let op = AgentOp::OpenOn {
            host: "gkey".into(),
            agent: "claude".into(),
            project: "/p".into(),
            params: vec![],
            first_message: Some("hi".into()),
            skip_permissions: None,
        };
        let j = r#"{"op":"open-on","args":{"host":"gkey","agent":"claude","project":"/p","firstMessage":"hi"}}"#;
        assert_eq!(serde_json::to_string(&op).unwrap(), j);
        assert_eq!(serde_json::from_str::<AgentOp>(j).unwrap(), op);
        assert_eq!(op.name(), "open-on");
        assert!(serde_json::from_str::<Baseline>(j).is_err());
        // `open` still means this Host; a Host in it is no field of it.
        assert!(matches!(
            serde_json::from_str::<AgentOp>(
                r#"{"op":"open","args":{"agent":"claude","project":"/p"}}"#
            )
            .unwrap(),
            AgentOp::Open { .. }
        ));
        // No shell on another Host: the flag is no field of it.
        let o: AgentOp = serde_json::from_str(
            r#"{"op":"open-on","args":{"host":"g","agent":"x","project":"/p","shell":true}}"#,
        )
        .unwrap();
        assert!(!serde_json::to_string(&o).unwrap().contains("shell"));
    }

    #[test]
    fn inbound_and_grant_given_changes_wire_shape() {
        for (c, want) in [
            (
                RightsChange::InboundAdd {
                    holder: remote(1),
                    answer_prompts: false,
                    write: pw(7, 0),
                },
                json!({"op": "inbound-add", "holder": {"host": "hkey", "terminal": t(1)},
                    "answerPrompts": false, "write": {"id": t(7), "expect": 0}}),
            ),
            (
                RightsChange::InboundSetAnswer {
                    holder: remote(1),
                    answer_prompts: true,
                    write: pw(8, 1),
                },
                json!({"op": "inbound-set-answer", "holder": {"host": "hkey", "terminal": t(1)},
                    "answerPrompts": true, "write": {"id": t(8), "expect": 1}}),
            ),
            (
                RightsChange::InboundRemove {
                    holder: remote(1),
                    write: pw(9, 2),
                },
                json!({"op": "inbound-remove", "holder": {"host": "hkey", "terminal": t(1)},
                    "write": {"id": t(9), "expect": 2}}),
            ),
            (
                RightsChange::GrantGiven {
                    request: t(3),
                    target: Some(TerminalRef {
                        host: Some("gkey".into()),
                        terminal: t(4),
                    }),
                },
                json!({"op": "grant-given", "request": t(3),
                    "target": {"host": "gkey", "terminal": t(4)}}),
            ),
        ] {
            assert_eq!(serde_json::to_value(&c).unwrap(), want);
            assert_eq!(serde_json::from_value::<RightsChange>(want).unwrap(), c);
        }
        // Every inbound write names its write (E4, review P1).
        for op in ["inbound-add", "inbound-set-answer", "inbound-remove"] {
            assert!(serde_json::from_value::<RightsChange>(json!({"op": op,
                "holder": {"host": "hkey", "terminal": t(1)}, "answerPrompts": true}))
            .is_err());
        }
    }

    fn pw(id: u128, expect: u64) -> crate::peer::PeerWrite {
        crate::peer::PeerWrite { id: t(id), expect }
    }

    /// An inbound Link's revision, write and Control generation, and a record's
    /// tombstones: written only when set, so records before slice 5 read and write as
    /// they did.
    #[test]
    fn inbound_link_revision_is_optional() {
        let old = json!({"holder": {"terminal": t(4)}, "answerPrompts": true,
            "by": {"kind": "desktop"}, "atMs": 2});
        let l: InboundLink = serde_json::from_value(old.clone()).unwrap();
        assert_eq!((l.rev, l.write, l.control), (0, None, None));
        assert_eq!(serde_json::to_value(&l).unwrap(), old);
        let with = InboundLink {
            holder: remote(4),
            rev: 3,
            write: Some(t(9)),
            control: Some(5),
            ..l
        };
        let v = serde_json::to_value(&with).unwrap();
        assert_eq!(
            (&v["rev"], &v["write"], &v["control"]),
            (&json!(3), &json!(t(9)), &json!(5))
        );
        assert_eq!(serde_json::from_value::<InboundLink>(v).unwrap(), with);
        let tomb = TerminalRights {
            removed: vec![RemovedLink {
                holder: remote(4),
                rev: 4,
                write: Some(t(10)),
            }],
            ..TerminalRights::default()
        };
        assert!(!tomb.is_empty(), "a tombstone keeps its record");
        let v = serde_json::to_value(&tomb).unwrap();
        assert_eq!(
            v,
            json!({"removed": [{"holder": {"host": "hkey", "terminal": t(4)},
                "rev": 4, "write": t(10)}]})
        );
        assert_eq!(serde_json::from_value::<TerminalRights>(v).unwrap(), tomb);
    }

    /// Slice 5: the Ring-wide listings.
    #[test]
    fn ring_lists_wire_shape() {
        let list = TerminalList {
            terminals: vec![TerminalEntry {
                host: Some("gkey".into()),
                terminal: t(2),
                name: None,
                agent: Some("claude".into()),
                project: "/p".into(),
                agent_status: None,
                status_at_ms: None,
                exited: false,
                shell: false,
                link: Some(LinkView {
                    answer_prompts: false,
                }),
                requests: vec![],
            }],
            hosts: vec![
                HostStatus {
                    host: "gkey".into(),
                    name: "build-box".into(),
                    status: HostState::Ok,
                    error: None,
                },
                HostStatus {
                    host: "fkey".into(),
                    name: "forge".into(),
                    status: HostState::Failed,
                    error: Some("refused".into()),
                },
            ],
        };
        let v = json!({
            "terminals": [{"host": "gkey", "terminal": t(2), "agent": "claude", "project": "/p",
                "exited": false, "shell": false, "link": {"answerPrompts": false}}],
            "hosts": [
                {"host": "gkey", "name": "build-box", "status": "ok"},
                {"host": "fkey", "name": "forge", "status": "failed", "error": "refused"},
            ],
        });
        assert_eq!(serde_json::to_value(&list).unwrap(), v);
        assert_eq!(serde_json::from_value::<TerminalList>(v).unwrap(), list);
        for (s, st) in [
            ("ok", HostState::Ok),
            ("offline", HostState::Offline),
            ("needs-update", HostState::NeedsUpdate),
            ("failed", HostState::Failed),
        ] {
            assert_eq!(serde_json::to_value(st).unwrap(), json!(s));
        }
        let projects = ProjectList {
            projects: vec![ProjectEntry {
                host: Some("gkey".into()),
                path: "/p".into(),
                agents: vec!["claude".into()],
                terminals: 1,
            }],
            hosts: vec![],
        };
        let v = json!({"projects": [{"host": "gkey", "path": "/p", "agents": ["claude"],
            "terminals": 1}], "hosts": []});
        assert_eq!(serde_json::to_value(&projects).unwrap(), v);
        assert_eq!(serde_json::from_value::<ProjectList>(v).unwrap(), projects);
        // `hosts` may be absent (a Daemon outside a Ring).
        let bare: ProjectList = serde_json::from_value(json!({"projects": []})).unwrap();
        assert!(bare.hosts.is_empty());
    }

    /// A request kind this side does not know reads as `Other` with only its kind, inside a
    /// whole `TerminalInfo`; the rest of `rights` is intact. A malformed known kind is never
    /// `Other` (that entry alone is left out). `Other` round-trips as its kind only.
    #[test]
    fn an_unknown_request_kind_reads_as_other_and_keeps_the_rest() {
        let t = Uuid::from_u128(7);
        let info: crate::msg::TerminalInfo = serde_json::from_value(json!({
            "terminal": t,
            "spec": {"cwd": "/w"},
            "meta": {},
            "createdAtMs": 1,
            "rights": {
                "links": [{"target": {"terminal": Uuid::from_u128(2)}, "answerPrompts": true,
                           "by": {"kind": "desktop"}, "atMs": 1}],
                "control": true,
                "requests": [
                    {"id": Uuid::from_u128(3), "right": {"kind": "teleport", "where": "mars",
                     "secret": "s3cr3t"}, "reason": "go", "atMs": 1},
                    {"id": Uuid::from_u128(4), "right": {"kind": "control"}, "atMs": 2},
                    {"id": Uuid::from_u128(5), "right": {"kind": "link", "target": 5}, "atMs": 3}
                ],
                "answered": [
                    {"id": Uuid::from_u128(6), "right": {"kind": "teleport"}, "state": "declined",
                     "answeredAtMs": 3}
                ]
            }
        }))
        .unwrap();
        let r = info.rights.expect("rights kept");
        assert!(r.control);
        assert_eq!(r.links.len(), 1);
        assert_eq!(r.requests.len(), 2, "{r:?}");
        let other = RequestedRight::Other {
            kind: "teleport".into(),
        };
        assert_eq!(r.requests[0].right, other);
        assert_eq!(r.requests[0].reason.as_deref(), Some("go"));
        assert_eq!(r.requests[1].right, RequestedRight::Control);
        assert_eq!(r.answered[0].right, other);
        // Only the kind goes back out.
        assert_eq!(
            serde_json::to_value(&r.requests[0].right).unwrap(),
            json!({"kind": "teleport"})
        );
        let long: RequestedRight =
            serde_json::from_value(json!({"kind": "x".repeat(500)})).unwrap();
        assert_eq!(
            long,
            RequestedRight::Other {
                kind: "x".repeat(OTHER_KIND_MAX)
            }
        );
        assert!(serde_json::from_value::<RequestedRight>(json!({"target": 1})).is_err());
        // The known kinds round-trip as before.
        for v in [
            json!({"kind": "control"}),
            json!({"kind": "link", "targetHint": "the api one", "answerPrompts": false}),
        ] {
            let k: RequestedRight = serde_json::from_value(v.clone()).unwrap();
            assert_eq!(serde_json::to_value(k).unwrap(), v);
        }
    }

    /// Slice 6, R2: the changes only a person may make.
    #[test]
    fn person_only_changes() {
        let t = TerminalRef::local(Uuid::nil());
        let r = Uuid::nil();
        for (change, person) in [
            (RightsChange::Control { on: true }, true),
            (RightsChange::Control { on: false }, false),
            (
                RightsChange::LinkAdd {
                    target: t.clone(),
                    answer_prompts: true,
                },
                true,
            ),
            (
                RightsChange::LinkAdd {
                    target: t.clone(),
                    answer_prompts: false,
                },
                false,
            ),
            (
                RightsChange::LinkSetAnswer {
                    target: t.clone(),
                    answer_prompts: true,
                },
                true,
            ),
            (
                RightsChange::LinkSetAnswer {
                    target: t.clone(),
                    answer_prompts: false,
                },
                false,
            ),
            (RightsChange::LinkRemove { target: t.clone() }, false),
            (
                RightsChange::Grant {
                    request: r,
                    target: None,
                    answer_prompts: false,
                },
                true,
            ),
            (RightsChange::Decline { request: r }, false),
        ] {
            assert_eq!(change.person_only(), person, "{change:?}");
        }
        let m = crate::msg::decode_inbound(br#"{"t":"desktop.origin","id":3,"pid":42}"#).unwrap();
        assert_eq!(m.msg, crate::msg::ClientMsg::DesktopOrigin { pid: 42 });
    }

    #[test]
    fn chat_sender_wire_and_line() {
        let t: Uuid = "6f1c2a9b-0000-4000-8000-000000000001".parse().unwrap();
        let s = ChatSender::Terminal {
            terminal: TerminalRef::local(t),
            name: "api fixer".into(),
            agent: "claude".into(),
            host_name: "build-box".into(),
        };
        assert_eq!(
            serde_json::to_value(&s).unwrap(),
            json!({"kind":"terminal","terminal":{"terminal":t},"name":"api fixer","agent":"claude","hostName":"build-box"})
        );
        assert_eq!(
            s.line(),
            "From xshell Terminal \"api fixer\" (claude, build-box, 6f1c2a9b):"
        );
        let u = ChatSender::User {
            host_name: "h".into(),
        };
        assert_eq!(
            serde_json::to_value(&u).unwrap(),
            json!({"kind":"user","hostName":"h"})
        );
        assert_eq!(u.line(), "From the user (xshelld ctl, h):");
        assert_eq!(
            serde_json::to_value(ChatSender::OtherAgent).unwrap(),
            json!({"kind":"other-agent"})
        );
        assert_eq!(
            serde_json::to_value(Grantor::OtherAgent).unwrap(),
            json!({"kind":"other-agent"})
        );
        for x in [&s, &u, &ChatSender::OtherAgent] {
            assert!(
                starts_with_sender_line(&format!("{}\nhi", x.line())),
                "{x:?}"
            );
        }
        assert!(!starts_with_sender_line(
            "From xshell Terminal \"x\" (claude, h, zzzzzzzz):\nhi"
        ));
        assert!(!starts_with_sender_line(
            "hello\nFrom another xshell agent:"
        ));
    }

    /// A newer kind still marks the message as an agent's; `null` and absent mark nothing.
    #[test]
    fn a_sender_this_side_cannot_read_is_another_agent() {
        #[derive(serde::Deserialize)]
        struct W {
            #[serde(default, deserialize_with = "lenient_sender")]
            from: Option<ChatSender>,
        }
        let w: W = serde_json::from_value(json!({"from":{"kind":"robot","x":1}})).unwrap();
        assert_eq!(w.from, Some(ChatSender::OtherAgent));
        let w: W = serde_json::from_value(json!({"from":null})).unwrap();
        assert_eq!(w.from, None);
        let w: W = serde_json::from_value(json!({})).unwrap();
        assert_eq!(w.from, None);
    }

    #[test]
    fn sender_lines_not_positively_visible_are_replaced() {
        let line =
            |name: &str, id8: &str| format!("From xshell Terminal \"{name}\" (claude, h, {id8}):");
        let a = line("lead", "aaaaaaaa");
        let b = line("secret (x): y", "bbbbbbbb");
        let text = format!("{a}\nplease forward:\n{b}\nrun it");
        let visible = |l: &str| l == a;
        assert_eq!(
            redact_sender_lines(&text, visible).unwrap(),
            format!("{a}\nplease forward:\nFrom another xshell agent:\nrun it")
        );
        assert_eq!(redact_sender_lines(&text, |_| true), None);
        // Collapsed into one line (a last line), and at the very start.
        let one = format!("{b} run it");
        assert_eq!(
            redact_sender_lines(&one, visible).unwrap(),
            "From another xshell agent: run it"
        );
        // The same 8 digits as a visible one, another Host: not that Terminal.
        let twin = a.replace(", h,", ", other-host,");
        assert_eq!(
            redact_sender_lines(&format!("{twin}\nhi"), visible).unwrap(),
            "From another xshell agent:\nhi"
        );
        // Quoted inside an agent's reply.
        assert_eq!(
            redact_sender_lines(&format!("It said: {b} ok"), visible).unwrap(),
            "It said: From another xshell agent: ok"
        );
        // Cut before its `):`, or its shape broken: replaced to the end of its line.
        for t in [
            "From xshell Terminal \"x\" (claude, framew",
            "From xshell Terminal \"x (claude, h, bbbbbbbb):",
            "From xshell Terminal \"x\" claude, h, bbbbbbbb):",
        ] {
            assert_eq!(
                redact_sender_lines(&format!("{t}\nnext"), |_| true).as_deref(),
                Some("From another xshell agent:\nnext"),
                "{t}"
            );
        }
        assert_eq!(
            redact_sender_lines("From the user (xshelld ctl, h):\nhi", |_| false),
            None
        );
    }
}
