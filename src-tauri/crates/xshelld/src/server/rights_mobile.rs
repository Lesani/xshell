//! Rights and the Mobile (ADR-0023, xshell-mobile#4).
//!
//! A Mobile is shown direct agent Terminals only (ADR-0004, [`role::sees`]). Everything it
//! is sent about rights and about who typed a message goes through one projection,
//! [`Shown`], taken under the registry lock: the `terminals` snapshot and its broadcasts,
//! the answer to its own `term.rights`, chat entries, the last line and `term.submit-state`.
//! A Terminal it is not shown never appears there as a holder, a target, an inbound holder,
//! a request's target, a grantor or a sender: a Link to or from one is left out, a request
//! naming one reads as a request that names no Terminal ("pick one", its hint and reason
//! dropped too), a grantor or a sender reads `{"kind":"other-agent"}`, and a sender line
//! naming one reads [`SENDER_LINE_OTHER`](xshell_protocol::agent_control::SENDER_LINE_OTHER).
//! A sender line is judged by the full identity where the Daemon has it (the attribution
//! record); in text alone only a whole line equal to a shown Terminal's current line, whose
//! 8 hex digits no other listed Terminal shares, stays: anything else that begins like one
//! (cut, renamed, another Host's) is replaced. The same projection covers the Mobile's
//! `call` results with message or title text (applied before core clips them) and a push's
//! title.
//!
//! **Residual, by design:** the raw Terminal View stream is not projected. The sender line
//! is typed into the target Terminal for its agent to read, so it is on that Terminal's
//! screen, which a Mobile that may open the Terminal sees. The role limits what a Mobile may
//! act on; it is not a secrecy boundary for text shown in a Terminal it can open.
//!
//! A Mobile may send every `term.rights` change a Desktop may (capability
//! `term.rights.mobile`), on the Terminals it is shown; the grantor is recorded as
//! [`Grantor::Mobile`]. A holder or a target it is not shown is refused exactly like one that
//! does not exist (`unknown_terminal`), so the refusal tells it nothing. The biometric
//! confirmation of an enabling change is the app's alone: the Daemon cannot observe it.

use super::registry::{Daemon, Registry};
use super::rights;
use super::role::{self, Role};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;
use xshell_protocol::agent_control::{
    redact_sender_lines, AgentError, AnsweredRequest, ChatSender, ErrorCode, Grantor,
    RequestedRight, RightRequest, RightsChange, TerminalRef, TerminalRights, SENDER_LINE_OTHER,
};
use xshell_protocol::msg::{ChatEntry, ChatItem, LastLine, TerminalInfo};

/// What a Mobile is shown, read under the registry lock.
pub(crate) struct Shown {
    ids: HashSet<Uuid>,
    /// The sender line of each shown Terminal as it would be typed now, for those whose 8
    /// hex digits no other listed Terminal shares: only such a line in text is positively a
    /// visible sender (review 2; never the 8 digits alone).
    lines: HashSet<String>,
}

impl Shown {
    /// The Terminals listed in `reg` that a Mobile sees.
    pub fn of(reg: &Registry) -> Shown {
        let ids: HashSet<Uuid> = reg
            .terminals
            .values()
            .filter(|t| role::sees(Role::Mobile, &t.spec()))
            .map(|t| t.id)
            .collect();
        let id8 = |id: &Uuid| id.simple().to_string()[..8].to_string();
        let mut seen: HashMap<String, usize> = HashMap::new();
        for id in reg.terminals.keys() {
            *seen.entry(id8(id)).or_default() += 1;
        }
        let host = super::ring::host_name();
        let lines = reg
            .terminals
            .values()
            .filter(|t| ids.contains(&t.id) && seen.get(&id8(&t.id)) == Some(&1))
            .map(|t| super::rights_ops::terminal_sender(t, host.clone()).line())
            .collect();
        Shown { ids, lines }
    }

    /// Whether `r` names a Terminal a Mobile is shown: on this Host, listed, a direct agent.
    /// A Terminal on another Host is not (its visibility is that Host's to say).
    pub fn terminal(&self, r: &TerminalRef) -> bool {
        r.is_local() && self.ids.contains(&r.terminal)
    }

    pub fn id(&self, id: &Uuid) -> bool {
        self.ids.contains(id)
    }

    pub fn grantor(&self, g: &Grantor) -> Grantor {
        match g {
            Grantor::Terminal { terminal } if !self.terminal(terminal) => Grantor::OtherAgent,
            g => g.clone(),
        }
    }

    pub fn sender(&self, s: &ChatSender) -> ChatSender {
        match s {
            ChatSender::Terminal { terminal, .. } if !self.terminal(terminal) => {
                ChatSender::OtherAgent
            }
            s => s.clone(),
        }
    }

    /// `text` with every Terminal sender line that is not positively a shown Terminal's
    /// replaced, a partial one included (`redact_sender_lines`).
    pub fn text(&self, text: &mut String) {
        if let Some(t) = redact_sender_lines(text, |l| self.lines.contains(l)) {
            *text = t;
        }
    }

    /// The text of a message whose sender the Daemon knows (`from`, the full identity from
    /// its attribution record): the sender line it begins with is kept or replaced by that
    /// identity; the rest of the text as [`Shown::text`].
    pub fn text_from(&self, text: &mut String, from: Option<&ChatSender>) {
        let Some(from) = from else {
            return self.text(text);
        };
        let line = from.line();
        if !text.starts_with(line.as_str()) {
            return self.text(text);
        }
        let mut rest = text[line.len()..].to_string();
        self.text(&mut rest);
        let head = match self.sender(from) {
            ChatSender::OtherAgent => SENDER_LINE_OTHER.to_string(),
            _ => line,
        };
        *text = head + &rest;
    }

    /// `q` as a Mobile is shown it: a target it is not shown is removed with the hint and
    /// the reason, which may name it (review 2); the request reads as "pick one".
    fn request(&self, q: &RightRequest) -> RightRequest {
        let hidden = self.hides(&q.right);
        RightRequest {
            right: self.right(&q.right),
            reason: if hidden { None } else { q.reason.clone() },
            ..q.clone()
        }
    }

    fn hides(&self, r: &RequestedRight) -> bool {
        matches!(r, RequestedRight::Link { target: Some(t), .. } if !self.terminal(t))
    }

    fn right(&self, r: &RequestedRight) -> RequestedRight {
        match r {
            RequestedRight::Link { answer_prompts, .. } if self.hides(r) => RequestedRight::Link {
                target: None,
                target_hint: None,
                answer_prompts: *answer_prompts,
            },
            // A Ring removal (slice 6) reads as the Desktop has it: the device it is about
            // (key, name, role, kind), the Ring, the deadline. A Mobile shows it and may
            // decline it, but never grants it (`term_rights`); its outcome (`answered[]`)
            // passes unchanged.
            r => r.clone(),
        }
    }

    /// `r` as a Mobile is shown it.
    pub fn rights(&self, r: &TerminalRights) -> TerminalRights {
        TerminalRights {
            links: r
                .links
                .iter()
                .filter(|l| self.terminal(&l.target))
                .map(|l| {
                    let mut l = l.clone();
                    l.by = self.grantor(&l.by);
                    l
                })
                .collect(),
            inbound: r
                .inbound
                .iter()
                .filter(|l| self.terminal(&l.holder))
                .map(|l| {
                    let mut l = l.clone();
                    l.by = self.grantor(&l.by);
                    l
                })
                .collect(),
            control: r.control,
            // Tombstones of holders it sees (slice 5); no bookkeeping of Terminals it is not.
            removed: r
                .removed
                .iter()
                .filter(|t| self.terminal(&t.holder))
                .cloned()
                .collect(),
            requests: r.requests.iter().map(|q| self.request(q)).collect(),
            answered: r
                .answered
                .iter()
                .map(|a| AnsweredRequest {
                    right: self.right(&a.right),
                    ..a.clone()
                })
                .collect(),
        }
    }

    pub fn last_line(&self, l: &mut LastLine) {
        let from = l.sender.as_ref().map(|s| s.from.clone());
        self.text_from(&mut l.text, from.as_ref());
        if let Some(s) = l.sender.as_mut() {
            s.from = self.sender(&s.from);
            s.skip = skip_of(&l.text, &s.from);
        }
    }

    /// A `terminals` entry as a Mobile is shown it.
    pub fn info(&self, i: &mut TerminalInfo) {
        if let Some(r) = i.rights.as_ref() {
            let r = self.rights(r);
            i.rights = (!r.is_empty()).then_some(r);
        }
        if let Some(l) = i.last_line.as_mut() {
            self.last_line(l);
        }
        // An automatic title is a session's first prompt: it may begin with a sender line.
        if let Some(Value::String(t)) = i.meta.get_mut("title") {
            self.text(t);
        }
    }

    /// Chat entries as a Mobile is shown them: every text, an agent's reply or a tool's
    /// output included (they may quote a sender line).
    pub fn entries(&self, items: &mut [ChatEntry]) {
        for e in items {
            match &mut e.item {
                ChatItem::User { text, from, .. } => {
                    self.text_from(text, from.as_ref());
                    if let Some(f) = from.as_mut() {
                        *f = self.sender(f);
                    }
                }
                ChatItem::Agent { text, .. } | ChatItem::ToolResult { text, .. } => self.text(text),
                ChatItem::ToolCall { summary, input, .. } => {
                    self.text(summary);
                    if let Some(i) = input.as_mut() {
                        self.text(i);
                    }
                }
            }
        }
    }

    /// Any text a Mobile is sent outside the shapes above (`call` results, a push's title).
    pub fn project(&self, text: &str) -> Option<String> {
        redact_sender_lines(text, |l| self.lines.contains(l))
    }
}

/// How many characters of a collapsed last line `text` the sender line of `from` takes with
/// the space after it; `0` when `text` does not begin with it.
pub(crate) fn skip_of(text: &str, from: &ChatSender) -> u32 {
    let line = from.line();
    let n = line.chars().count();
    match text.strip_prefix(line.as_str()) {
        Some("") => n as u32,
        Some(rest) if rest.starts_with(' ') => (n + 1) as u32,
        _ => 0,
    }
}

fn unknown(id: Uuid) -> String {
    AgentError::new(ErrorCode::UnknownTerminal, format!("unknown terminal {id}")).wire()
}

/// `target` of a Mobile's change: a Terminal on this Host it is not shown is refused like a
/// missing one. One on another Host goes on to be refused `remote_unsupported`.
fn shown_target(shown: &Shown, target: &TerminalRef) -> Result<(), String> {
    if target.is_local() && !shown.terminal(target) {
        return Err(unknown(target.terminal));
    }
    Ok(())
}

/// A Mobile's `term.rights`: `holder`'s rights changed as `change` says, by
/// [`Grantor::Mobile`], under one registry lock; its rights after the change, as a Mobile is
/// shown them.
pub(crate) fn term_rights(d: &Daemon, holder: Uuid, change: RightsChange) -> Result<Value, String> {
    let mut reg = d.reg.lock().unwrap();
    let shown = Shown::of(&reg);
    // Hidden and absent read the same.
    let Some(t) = reg
        .terminals
        .get(&holder)
        .filter(|_| shown.id(&holder))
        .cloned()
    else {
        return Err(unknown(holder));
    };
    // Rights across Hosts (slice 5) are written by a computer Desktop's two-Host sequence,
    // which a Mobile does not run: never one half of it from here.
    let across = || {
        AgentError::new(
            ErrorCode::RemoteUnsupported,
            "Links between Hosts are changed in xshell on a computer",
        )
        .wire()
    };
    match &change {
        RightsChange::LinkAdd { target, .. }
        | RightsChange::LinkSetAnswer { target, .. }
        | RightsChange::LinkRemove { target }
        | RightsChange::Grant {
            target: Some(target),
            ..
        } if !target.is_local() => return Err(across()),
        _ => {}
    }
    match &change {
        RightsChange::LinkAdd { target, .. }
        | RightsChange::LinkSetAnswer { target, .. }
        | RightsChange::LinkRemove { target } => shown_target(&shown, target)?,
        // Slice 6: a Ring removal is approved only at a Desktop, which carries it out; a
        // Mobile may decline it.
        RightsChange::Grant { request, .. }
            if t.rights().requests.iter().any(|q| {
                q.id == *request && matches!(q.right, RequestedRight::RingRemove { .. })
            }) =>
        {
            return Err(AgentError::new(
                ErrorCode::PersonOnly,
                "a device removal is approved in xshell on a computer",
            )
            .wire());
        }
        RightsChange::Grant {
            target: Some(target),
            ..
        } => shown_target(&shown, target)?,
        RightsChange::Grant {
            request,
            target: None,
            ..
        } => {
            // A request naming a Terminal the Mobile is not shown reads as one naming none:
            // it is granted with the Terminal the person picks.
            let names_hidden = t.rights().requests.iter().any(|q| {
                q.id == *request
                    && matches!(&q.right, RequestedRight::Link { target: Some(n), .. }
                        if n.is_local() && !shown.terminal(n))
            });
            if names_hidden {
                return Err(AgentError::new(
                    ErrorCode::BadRequest,
                    "this request names no Terminal: pick the target to grant it with",
                )
                .wire());
            }
        }
        RightsChange::Control { .. } | RightsChange::Decline { .. } => {}
        RightsChange::InboundAdd { .. }
        | RightsChange::InboundSetAnswer { .. }
        | RightsChange::InboundRemove { .. }
        | RightsChange::GrantGiven { .. } => return Err(across()),
    }
    // A limit counts records the Mobile may not see (hidden Links, their bytes): it is
    // enforced, but said without counts.
    let r = rights::change(d, &mut reg, &Grantor::Mobile, &t, change).map_err(|e| {
        if e.code == ErrorCode::LimitReached {
            AgentError::new(
                ErrorCode::LimitReached,
                "a limit of these Terminals' rights is reached",
            )
            .wire()
        } else {
            e.wire()
        }
    })?;
    let r = Shown::of(&reg).rights(&r);
    drop(reg);
    serde_json::to_value(r).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skip_counts_the_sender_line_and_one_space() {
        let s = ChatSender::OtherAgent;
        assert_eq!(skip_of("From another xshell agent: hi", &s), 27);
        assert_eq!(skip_of("From another xshell agent:", &s), 26);
        assert_eq!(skip_of("From another xshell agent:hi", &s), 0);
        assert_eq!(skip_of("hi", &s), 0);
    }

    fn term(r: TerminalRef, name: &str, host: &str) -> ChatSender {
        ChatSender::Terminal {
            terminal: r,
            name: name.into(),
            agent: "claude".into(),
            host_name: host.into(),
        }
    }

    /// A sender on another Host, or a local one not shown, is another agent; its sender line
    /// in text is replaced, decided by the full identity, never the 8 digits alone (a remote
    /// sender sharing them with a shown Terminal included); a shown one and the user stay.
    #[test]
    fn remote_and_hidden_senders_read_as_another_agent() {
        let shown_id = Uuid::new_v4();
        let hidden_id = Uuid::new_v4();
        let visible = term(TerminalRef::local(shown_id), "lead", "here");
        let shown = Shown {
            ids: [shown_id].into(),
            lines: [visible.line()].into(),
        };
        // Another Host's Terminal with the very same uuid (so the same 8 digits).
        let remote = term(
            TerminalRef {
                host: Some("another-host-sign-key".into()),
                ..TerminalRef::local(shown_id)
            },
            "secret",
            "elsewhere",
        );
        assert_eq!(shown.sender(&remote), ChatSender::OtherAgent);
        let hidden = term(TerminalRef::local(hidden_id), "n", "here");
        assert_eq!(shown.sender(&hidden), ChatSender::OtherAgent);
        assert_eq!(shown.sender(&visible), visible);
        let user = ChatSender::User {
            host_name: "h".into(),
        };
        assert_eq!(shown.sender(&user), user);
        let entry = |from: &ChatSender, attributed: bool| ChatEntry {
            id: "1:0".into(),
            at_ms: None,
            item: ChatItem::User {
                text: format!("{}\nhi {}", from.line(), visible.line()),
                truncated: false,
                from: attributed.then(|| from.clone()),
            },
        };
        let other = format!("From another xshell agent:\nhi {}", visible.line());
        for from in [&remote, &hidden] {
            for attributed in [true, false] {
                let mut items = vec![entry(from, attributed)];
                shown.entries(&mut items);
                assert_eq!(
                    items[0].item,
                    ChatItem::User {
                        text: other.clone(),
                        truncated: false,
                        from: attributed.then_some(ChatSender::OtherAgent),
                    },
                    "{from:?} attributed {attributed}"
                );
            }
        }
        // A shown sender renamed since: by its record it is still that Terminal.
        let renamed = term(TerminalRef::local(shown_id), "old name", "here");
        let mut items = vec![entry(&renamed, true)];
        shown.entries(&mut items);
        assert!(matches!(&items[0].item, ChatItem::User { text, .. }
            if text.starts_with(&renamed.line())));
        // Without the record the old line is not positively visible.
        let mut items = vec![entry(&renamed, false)];
        shown.entries(&mut items);
        assert!(matches!(&items[0].item, ChatItem::User { text, .. }
            if text.starts_with(SENDER_LINE_OTHER)));
        // A hidden target takes its hint and reason with it.
        let q = RightRequest {
            id: Uuid::new_v4(),
            right: RequestedRight::Link {
                target: Some(TerminalRef::local(hidden_id)),
                target_hint: Some("the secret box".into()),
                answer_prompts: true,
            },
            reason: Some("to read the secret box".into()),
            at_ms: 1,
        };
        let got = shown.request(&q);
        assert_eq!(
            got.right,
            RequestedRight::Link {
                target: None,
                target_hint: None,
                answer_prompts: true
            }
        );
        assert_eq!(got.reason, None);
        // A hint alone (no structured target) stays.
        let q = RightRequest {
            right: RequestedRight::Link {
                target: None,
                target_hint: Some("the reviewer".into()),
                answer_prompts: false,
            },
            ..q
        };
        assert_eq!(shown.request(&q), q);
    }
}
