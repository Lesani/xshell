//! Rights and the Mobile (ADR-0023, xshell-mobile#4).
//!
//! A Mobile is shown direct agent Terminals only (ADR-0004, [`role::sees`]). Everything it
//! is sent about rights and about who typed a message goes through one projection,
//! [`Shown`], taken under the registry lock: the `terminals` snapshot and its broadcasts,
//! the answer to its own `term.rights`, chat entries, the last line and `term.submit-state`.
//! A Terminal it is not shown never appears there as a holder, a target, an inbound holder,
//! a request's target, a grantor or a sender: a Link to or from one is left out, a request
//! naming one reads as a request that names no Terminal ("pick one"), a grantor or a sender
//! reads `{"kind":"other-agent"}`, and a sender line naming one reads
//! [`SENDER_LINE_OTHER`](xshell_protocol::agent_control::SENDER_LINE_OTHER).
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
use std::collections::HashSet;
use uuid::Uuid;
use xshell_protocol::agent_control::{
    hide_sender_lines, AgentError, AnsweredRequest, ChatSender, ErrorCode, Grantor, RequestedRight,
    RightsChange, TerminalRef, TerminalRights,
};
use xshell_protocol::msg::{ChatEntry, ChatItem, LastLine, TerminalInfo};

/// What a Mobile is shown, read under the registry lock.
pub(crate) struct Shown {
    ids: HashSet<Uuid>,
    /// The first 8 hex digits of each, for the sender lines in text.
    id8: HashSet<String>,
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
        let id8 = ids
            .iter()
            .map(|id| id.simple().to_string()[..8].to_string())
            .collect();
        Shown { ids, id8 }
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

    /// `text` with every sender line naming a Terminal it is not shown replaced.
    pub fn text(&self, text: &mut String) {
        if let Some(t) = hide_sender_lines(text, |id8| self.id8.contains(id8)) {
            *text = t;
        }
    }

    fn right(&self, r: &RequestedRight) -> RequestedRight {
        match r {
            RequestedRight::Link {
                target: Some(t),
                target_hint,
                answer_prompts,
            } if !self.terminal(t) => RequestedRight::Link {
                target: None,
                target_hint: target_hint.clone(),
                answer_prompts: *answer_prompts,
            },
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
            requests: r
                .requests
                .iter()
                .map(|q| {
                    let mut q = q.clone();
                    q.right = self.right(&q.right);
                    q
                })
                .collect(),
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
        self.text(&mut l.text);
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

    /// Chat entries as a Mobile is shown them.
    pub fn entries(&self, items: &mut [ChatEntry]) {
        for e in items {
            if let ChatItem::User { text, from, .. } = &mut e.item {
                self.text(text);
                if let Some(f) = from.as_mut() {
                    *f = self.sender(f);
                }
            }
        }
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
    let reg = d.reg.lock().unwrap();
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
    match &change {
        RightsChange::LinkAdd { target, .. }
        | RightsChange::LinkSetAnswer { target, .. }
        | RightsChange::LinkRemove { target } => shown_target(&shown, target)?,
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
    }
    // A limit counts records the Mobile may not see (hidden Links, their bytes): it is
    // enforced, but said without counts.
    let r = rights::change(d, &reg, &Grantor::Mobile, &t, change).map_err(|e| {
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

    /// A sender on another Host, or a local one not shown, is another agent; its sender line
    /// in text is replaced; a shown one and the user stay as they are.
    #[test]
    fn remote_and_hidden_senders_read_as_another_agent() {
        let shown_id = Uuid::new_v4();
        let hidden_id = Uuid::new_v4();
        let shown = Shown {
            ids: [shown_id].into(),
            id8: [shown_id.simple().to_string()[..8].to_string()].into(),
        };
        let term = |r: TerminalRef| ChatSender::Terminal {
            terminal: r,
            name: "n".into(),
            agent: "claude".into(),
            host_name: "other".into(),
        };
        let remote = TerminalRef {
            host: Some("another-host-sign-key".into()),
            ..TerminalRef::local(shown_id)
        };
        assert_eq!(shown.sender(&term(remote.clone())), ChatSender::OtherAgent);
        assert_eq!(
            shown.sender(&term(TerminalRef::local(hidden_id))),
            ChatSender::OtherAgent
        );
        let local = term(TerminalRef::local(shown_id));
        assert_eq!(shown.sender(&local), local);
        let user = ChatSender::User {
            host_name: "h".into(),
        };
        assert_eq!(shown.sender(&user), user);
        // A remote sender's line: its id8 is not one shown here unless it collides; a hidden
        // local one's line is replaced in an entry, and its sender projected.
        let mut items = vec![ChatEntry {
            id: "1:0".into(),
            at_ms: None,
            item: ChatItem::User {
                text: format!("{}\nhi", term(TerminalRef::local(hidden_id)).line()),
                truncated: false,
                from: Some(term(TerminalRef::local(hidden_id))),
            },
        }];
        shown.entries(&mut items);
        assert_eq!(
            items[0].item,
            ChatItem::User {
                text: "From another xshell agent:\nhi".into(),
                truncated: false,
                from: Some(ChatSender::OtherAgent),
            }
        );
    }
}
