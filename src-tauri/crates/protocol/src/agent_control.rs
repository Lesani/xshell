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
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum RequestedRight {
    /// A Link to `target`, or to the Terminal `targetHint` describes to the person (at least
    /// one of them). A Terminal without rights sees no other Terminal, so it may name its
    /// target in words; the Daemon never resolves a hint, and answers a request alike whether
    /// or not its target exists (no oracle). The person who grants picks the target.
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requests: Vec<RightRequest>,
    /// Tombstones of inbound Links from other Hosts (review P1): kept, not shown as Links.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<RemovedLink>,
    /// Its recent requests that have ended, newest last (pending ones are in `requests`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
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
    /// Remove the inbound Link from `holder`, leaving its tombstone ([`RemovedLink`]).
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
}
