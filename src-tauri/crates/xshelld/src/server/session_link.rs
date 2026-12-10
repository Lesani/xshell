//! The Daemon's own link of an agent Terminal to the session its agent is in. The agent's
//! hook names the session, `term.event` carries it here, and the last-line worker checks it
//! off the connection threads and links the Terminal through the same path as a
//! `term.update`.
//!
//! Codex starts without a session id; its `notify` hook names the session (`thread-id`) at
//! the end of every turn. Claude Code starts on the Terminal's session, and `/new`, `/clear`,
//! `/resume` and `/branch` move it to another one; every hook's input names the session it
//! is in (`session_id`), and its `SessionStart` hook names the new one at once (link-only).
//! Pi's extension names the session it is in with every report, with the reason it entered
//! it (`startup`, `reload`, `new`, `resume`, `fork`) and a sequence number that only grows
//! within one Pi process: an older report than one accepted is dropped (`Terminal::
//! request_link`). Without the link, a Relaunch or a restore would resume the session the
//! Terminal was started with.
//!
//! The check, Codex: a valid id of at most 200 characters, a Codex Terminal, a rollout for
//! the id that is a regular file inside `~/.codex/sessions`, whose first line is the
//! `session_meta` of that id, in the Terminal's working directory and not a subagent's
//! thread. Claude: a valid id, a Claude Terminal, and a session file for the id that is a
//! regular file in the Claude Project directory of the Terminal's working directory (Claude
//! Code writes it with the session's first message; until then the report waits or is
//! dropped, and a later hook reports it again). Pi: a valid id, a Pi Terminal, and a session
//! file of that id in Pi's session directory of the Terminal's working directory, found the
//! way `pi --session-id` finds it (`xshell_core::pi::lookup_session`; two files naming it,
//! or a lookup that cannot tell, refuse it), that no other Terminal on the Host runs
//! (checked under the registry lock when linking). A move to another session needs the
//! report's Pi incarnation and sequence number. Pi writes the file of a `/new` session only
//! with its first message; until then a report with reason `new` whose id Pi's storage
//! confirms absent (in this Project and every other) is linked once the retry is over:
//! `pi --session-id` then starts that empty chat, which is what was on screen. Every other
//! missing session fails closed. The session the Terminal runs already needs no file (any
//! agent). Claude's `SessionStart` names its working directory, which must be the
//! Terminal's.
//!
//! Pi incarnations are ordered by arrival: the supported shape is one Pi process per
//! Terminal run (a launch wrapper that runs two Pi processes in one Terminal is not), so a
//! new incarnation retires the earlier ones of the run. A user who resumes, inside Pi, a
//! transcript another Terminal runs gets no link (refused here), and Pi may still append its
//! `xshell.leaf` to that transcript: two writers on one file, the last one decides which
//! branch both load next (the documented behaviour, `pi_status.js`).
//!
//! Trust boundary: any process of the user may send a `term.event`. The check makes sure
//! the session is one the agent keeps (or, for Pi's `new`, one nobody keeps), in this
//! Terminal's directory, never that this Terminal's agent reported it.
//!
//! When a switch counts: once the record naming the new session is saved. `apply_record`
//! stages one save and installs and publishes the record only after it took (A20): a save
//! that fails before it is put in place changes nothing and the link is not the agent's; one
//! put in place but not confirmed durable is installed (it matches the state file) and the
//! link counts. None is made while the Daemon is frozen (an update or a stop has saved its
//! last state). The Terminal keeps its settings (skip-permissions, Startup Parameters) and
//! they are stored for the new session in the same save (P-7). A report still waiting is
//! resolved before a start reads the session, and from then on new reports are refused
//! (not acknowledged): a Relaunch closes the Terminal's reports and resolves the waiting one
//! once the old process has ended ([`finish_for_relaunch`]); a graceful stop or update closes
//! all reports and resolves every Terminal's ([`settle_all`]) before its last save. Closing
//! is counted: overlapping stops and updates keep reports closed until the last one ends. A
//! report refused while closed is kept per Terminal (the newest) and taken when reports
//! open again (a failed update or Relaunch), so an idle agent does not stay on the old
//! session. Both are bounded ([`FINAL_TIME`], and a budget of entries and bytes for the Pi
//! and Codex lookups, checked at every entry); out of it a report is dropped and the start
//! goes on with the record. A single filesystem call that never returns is not bounded. A
//! crash may lose a report still waiting.
//!
//! The agent's own report wins: once linked, a `term.update` naming another session is
//! refused (`conn.rs`).

use super::registry::{Daemon, Registry, SaveError};
use super::terminal::{PendingLink, Report, Terminal};
use super::TestPoint;
use std::sync::Arc;
use std::time::{Duration, Instant};
use xshell_core::agent_status::{hook_agent, HookAgent};
use xshell_core::chat::SESSION_ID_MAX;
use xshell_core::codex::{rollout_for_until, session_meta_in, sessions_root};
use xshell_core::launch::LaunchSpec;
use xshell_core::pi::{LookupBudget, PiLookup};
use xshell_core::sessions::valid_session_id;

/// The most directory entries one look for a rollout visits.
const WALK_MAX: usize = 100_000;

/// Why a reported session is not linked.
#[derive(Debug)]
enum Refused {
    /// No session file for it yet: the agent may not have written it. Looked for again until
    /// the retry. With why, when it is more than "no file".
    Missing(Option<String>),
    /// Pi's `new` session, which has no file before its first message, confirmed absent:
    /// linked once the retry is over.
    NewEmpty,
    /// Anything else, with the reason.
    Invalid(String),
}

/// How long a final resolve may take in all (a Relaunch, a stop or an update), and what its
/// Pi lookups may read together. Out of it, a report is dropped and the start goes on with
/// the record.
pub(crate) const FINAL_TIME: Duration = Duration::from_secs(3);
const FINAL_ENTRIES: usize = 50_000;
const FINAL_BYTES: u64 = 16 << 20;

fn final_budget() -> LookupBudget {
    LookupBudget::new(FINAL_TIME, FINAL_ENTRIES, FINAL_BYTES)
}

/// Check `t`'s waiting session report and link it, or keep it for the retry, or drop it.
/// Called by the last-line worker before it reads the line, with no lock held.
pub(crate) fn resolve(d: &Daemon, t: &Arc<Terminal>) {
    resolve_with(d, t, false, &mut LookupBudget::default());
}

/// A Relaunch replaces `t`'s run: refuse its reports from now on, resolve the one waiting
/// (bounded by [`FINAL_TIME`]), and drop under the lock whatever is still waiting. Call
/// with no lock held, once the old process has ended. A failed Relaunch reopens the
/// Terminal (`Terminal::abort_relaunch`).
pub(crate) fn finish_for_relaunch(d: &Daemon, t: &Arc<Terminal>) {
    t.close_links();
    d.test_point(t.id, TestPoint::LinksClosed);
    resolve_with(d, t, true, &mut final_budget());
    let _reg = d.reg.lock().unwrap();
    if let Some(p) = t.take_pending() {
        crate::log!(
            "WARN",
            "terminal {}: session report {:?} not resolved before the relaunch",
            t.id,
            shown(&p.sid)
        );
    }
}

/// While it lives, session reports are refused (a stop or an update is under way). It
/// counts: reports open again only when the last one is dropped (an update that failed
/// goes on serving) and the registry is not frozen; then each Terminal's newest refused
/// report is taken.
pub(crate) struct Settled<'a>(&'a Daemon);

impl Drop for Settled<'_> {
    fn drop(&mut self) {
        let mut reg = self.0.reg.lock().unwrap();
        reg.links_closed = reg.links_closed.saturating_sub(1);
        readmit(self.0, &reg);
    }
}

/// Whether `t` takes report `l` of its run `run` now, under the registry lock: an agent
/// Terminal's current run, not older than one its Pi process sent (refused for good), and
/// reports open (else refused and kept as the Terminal's newest refused report, taken again
/// when they open: [`readmit`]).
pub(crate) fn admit(reg: &Registry, t: &Terminal, run: u64, l: &Report) -> Result<(), String> {
    t.check_agent_report(run)?;
    t.admit_report(l.incarnation.as_deref(), l.seq)?;
    if reg.links_closed > 0 || reg.frozen || t.links_closed() {
        t.keep_refused(l.clone());
        return Err("xshelld is stopping, updating or relaunching: session report refused".into());
    }
    Ok(())
}

/// Reports are open again (an update failed, the registry thawed): take each Terminal's
/// newest refused report. Nothing while still closed or frozen. Under the registry lock.
pub(crate) fn readmit(d: &Daemon, reg: &Registry) {
    if reg.links_closed > 0 || reg.frozen {
        return;
    }
    for t in reg.terminals.values() {
        if let Some(r) = t.take_refused() {
            readmit_one(d, t, r);
        }
    }
}

/// Take `r`, a report `t` refused while reports were closed, if it is still in order.
pub(crate) fn readmit_one(d: &Daemon, t: &Terminal, r: Report) {
    if t.admit_report(r.incarnation.as_deref(), r.seq).is_ok() {
        crate::log!(
            "INFO",
            "terminal {}: taking a session report refused while closed",
            t.id
        );
        t.request_link(r);
        d.last_lines.request(t.id);
    }
}

/// Close session reports, then resolve every listed Terminal's waiting report (one budget
/// of [`FINAL_TIME`] for all), and drop under the lock whatever is still waiting: before a
/// graceful stop or update saves its last state. Call with no lock held; keep the result
/// until the registry is frozen.
#[must_use]
pub(crate) fn settle_all(d: &Daemon) -> Settled<'_> {
    let waiting: Vec<Arc<Terminal>> = {
        let mut reg = d.reg.lock().unwrap();
        reg.links_closed += 1;
        reg.terminals
            .values()
            .filter(|t| t.pending_link().is_some())
            .cloned()
            .collect()
    };
    d.test_point(uuid::Uuid::nil(), TestPoint::LinksClosed);
    let mut budget = final_budget();
    for t in &waiting {
        resolve_with(d, t, true, &mut budget);
    }
    let reg = d.reg.lock().unwrap();
    for t in reg.terminals.values() {
        if let Some(p) = t.take_pending() {
            crate::log!(
                "WARN",
                "terminal {}: session report {:?} not resolved before the stop",
                t.id,
                shown(&p.sid)
            );
        }
    }
    drop(reg);
    Settled(d)
}

fn resolve_with(d: &Daemon, t: &Arc<Terminal>, last: bool, budget: &mut LookupBudget) {
    // (a) The report to check, for the listed Terminal of an agent that reports sessions.
    let (p, spec, agent) = {
        let reg = d.reg.lock().unwrap();
        if !d.is_current(&reg, t) {
            return;
        }
        let Some(p) = t.pending_link() else {
            return;
        };
        let spec = t.spec();
        let Some(agent) = linking_agent(&spec) else {
            t.drop_link(p.gen);
            return;
        };
        (p, spec, agent)
    };
    // (b) The check, without a lock: it reads the session storage.
    let checked = if budget.expired() {
        Err(Refused::Missing(Some("no time left to look".into())))
    } else {
        match agent {
            HookAgent::Claude => check_claude(d, &p, &spec),
            HookAgent::Pi => check_pi(d, &p, &spec, budget),
            HookAgent::Codex => check(d, &p.sid, &spec, budget),
        }
    };
    d.test_point(t.id, TestPoint::LinkChecked);
    decide(d, t, &p, &spec, agent, checked, last);
    d.test_point(t.id, TestPoint::LinkDone);
}

/// The agent of `spec`, when its hooks name the session it is in: every hook agent.
fn linking_agent(spec: &LaunchSpec) -> Option<HookAgent> {
    hook_agent(spec)
}

fn agent_name(agent: HookAgent) -> &'static str {
    match agent {
        HookAgent::Claude => "Claude",
        HookAgent::Codex => "Codex",
        HookAgent::Pi => "Pi",
    }
}

/// (c) Link report `p`, keep it for the retry or drop it, under the registry lock: only for
/// the same Terminal, report, agent and directory it was checked for (`spec`). `last`: no
/// retry is left. Nothing is linked while the Daemon is frozen: the report waits.
fn decide(
    d: &Daemon,
    t: &Arc<Terminal>,
    p: &PendingLink,
    spec: &LaunchSpec,
    agent: HookAgent,
    checked: Result<(), Refused>,
    last: bool,
) {
    let name = agent_name(agent);
    let reg = d.reg.lock().unwrap();
    if !d.is_current(&reg, t) || t.pending_link().as_ref() != Some(p) || reg.frozen {
        return;
    }
    let current = t.spec();
    if linking_agent(&current) != Some(agent) || current.cwd != spec.cwd {
        t.drop_link(p.gen);
        return;
    }
    let waiting = !last && Instant::now() < p.at + d.cfg.last_line_retry;
    // Under the lock: no other Terminal holds the session this one would move to (a
    // misaddressed report, or a session another agent process runs), for every agent. The
    // same check `apply_record` makes; here it is logged as such.
    let held = |sid: &str| {
        current.session_id.as_deref() != Some(sid) && {
            let name = current
                .agent
                .as_deref()
                .filter(|a| !a.is_empty())
                .unwrap_or("claude");
            d.session_owner_except(&reg, name, sid, &current.cwd, Some(t.id))
                .is_some()
        }
    };
    let why = match checked {
        // Decided (review): an agent that switched to a held session is not surfaced as a
        // conflict; the report is dropped and logged, a restart resumes the recorded session.
        Ok(()) if held(&p.sid) => "another terminal runs it".to_string(),
        Ok(()) => return link(d, &reg, t, p, name),
        Err(Refused::Missing(_) | Refused::NewEmpty) if waiting => return,
        Err(Refused::NewEmpty) if !held(&p.sid) => return link(d, &reg, t, p, name),
        Err(Refused::NewEmpty) => "another terminal runs it".to_string(),
        Err(Refused::Missing(why)) => why.unwrap_or_else(|| "no session file for it".into()),
        Err(Refused::Invalid(why)) => why,
    };
    t.drop_link(p.gen);
    crate::log!(
        "WARN",
        "terminal {}: not linking {name} session {:?}: {why}",
        t.id,
        shown(&p.sid)
    );
}

/// Link `t` to report `p`'s session and make it the agent's, once the record is saved; a
/// save that fails before it is put in place changes nothing.
fn link(d: &Daemon, reg: &Registry, t: &Arc<Terminal>, p: &PendingLink, name: &str) {
    if t.spec().session_id.as_deref() == Some(p.sid.as_str()) {
        t.commit_link(p.gen);
        return;
    }
    let (next, meta) = t.updated(Some(p.sid.clone()), None);
    let r = match d.apply_record(reg, t, next, meta) {
        // Installed: the record names the session in memory and in the state file.
        Err(SaveError::Uncertain(e)) => {
            crate::log!(
                "WARN",
                "terminal {}: the link to {name} session {} is not confirmed durable: {e}",
                t.id,
                p.sid
            );
            Ok(())
        }
        r => r.map_err(String::from),
    };
    match r {
        // Only a link that took is the agent's session.
        Ok(()) => {
            t.commit_link(p.gen);
            crate::log!(
                "INFO",
                "terminal {} linked to {name} session {}",
                t.id,
                p.sid
            );
        }
        Err(e) => {
            t.drop_link(p.gen);
            crate::log!(
                "WARN",
                "terminal {}: not linking {name} session {}: {e}",
                t.id,
                p.sid
            );
        }
    }
}

/// Whether `sid` may be `spec`'s session: see the module documentation.
fn check(d: &Daemon, sid: &str, spec: &LaunchSpec, budget: &LookupBudget) -> Result<(), Refused> {
    if sid.len() > SESSION_ID_MAX || !valid_session_id(sid) {
        return Err(Refused::Invalid("not a valid session id".into()));
    }
    let root = sessions_root(&d.ctx).ok_or(Refused::Invalid("no home directory".into()))?;
    // Within the budget's deadline and entries (checked at every entry; a filesystem call
    // that itself never returns is not bounded).
    let path = rollout_for_until(&d.ctx, sid, WALK_MAX.min(budget.entries), budget.deadline)
        .map_err(|_| Refused::Missing(Some("the rollout lookup ran out of time or budget".into())))?
        .ok_or(Refused::Missing(None))?;
    let meta = session_meta_in(&root, &path).ok_or_else(|| {
        Refused::Invalid("its rollout is not a readable session file inside storage".into())
    })?;
    if meta.id != sid {
        return Err(Refused::Invalid(format!(
            "its rollout names session {:?}",
            meta.id
        )));
    }
    if !same_dir(&meta.cwd, &spec.cwd) {
        return Err(Refused::Invalid(format!(
            "it runs in {:?}, the terminal in {:?}",
            meta.cwd, spec.cwd
        )));
    }
    if meta.subagent {
        return Err(Refused::Invalid("it is a subagent's thread".into()));
    }
    Ok(())
}

/// Whether `sid` may be the Claude Terminal `spec`'s session: see the module documentation.
/// The session the Terminal is on already needs no file (a new chat has none before its
/// first message).
fn check_claude(d: &Daemon, p: &PendingLink, spec: &LaunchSpec) -> Result<(), Refused> {
    let sid = p.sid.as_str();
    if sid.len() > SESSION_ID_MAX || !valid_session_id(sid) {
        return Err(Refused::Invalid("not a valid session id".into()));
    }
    // A `SessionStart` names the directory Claude Code runs in: it must be the Terminal's.
    if let Some(cwd) = &p.cwd {
        if !same_dir(cwd, &spec.cwd) {
            return Err(Refused::Invalid(format!(
                "it runs in {:?}, the terminal in {:?}",
                shown(cwd),
                spec.cwd
            )));
        }
    }
    if spec.session_id.as_deref() == Some(sid) {
        return Ok(());
    }
    // Under the Project key of the working directory as given and of its real path (Claude
    // Code works in the real directory of a Terminal started through a symlink).
    let paths = xshell_core::launch::claude_session_files(&d.ctx, &spec.cwd, sid);
    if paths.is_empty() {
        return Err(Refused::Invalid("no home directory".into()));
    }
    let mut odd = false;
    for path in &paths {
        match std::fs::symlink_metadata(path) {
            Ok(m) if m.is_file() => return Ok(()),
            Ok(_) => odd = true,
            Err(_) => {}
        }
    }
    if odd {
        return Err(Refused::Invalid(
            "its session file is not a regular file".into(),
        ));
    }
    Err(Refused::Missing(None))
}

/// Whether `p`'s session may be the Pi Terminal `spec`'s: see the module documentation.
fn check_pi(
    d: &Daemon,
    p: &PendingLink,
    spec: &LaunchSpec,
    budget: &mut LookupBudget,
) -> Result<(), Refused> {
    let sid = p.sid.as_str();
    if sid.len() > SESSION_ID_MAX || !valid_session_id(sid) {
        return Err(Refused::Invalid("not a valid session id".into()));
    }
    // A start's own session (its `startup` report) has no file before its first message.
    if spec.session_id.as_deref() == Some(sid) {
        return Ok(());
    }
    // A move to another session needs the ordering of its Pi process.
    if p.incarnation.is_none() || p.seq.is_none() {
        return Err(Refused::Invalid(
            "a Pi session change needs the incarnation and sequence of its Pi process".into(),
        ));
    }
    // The planner starts an empty working directory in the home.
    let home;
    let cwd = if spec.cwd.is_empty() {
        home = d.ctx.home().map(|h| h.to_string_lossy().into_owned());
        home.as_deref().unwrap_or("")
    } else {
        spec.cwd.as_str()
    };
    match xshell_core::pi::lookup_session(&d.ctx, cwd, sid, budget) {
        PiLookup::Here(_) => Ok(()),
        PiLookup::Absent if p.reason.as_deref() == Some("new") => Err(Refused::NewEmpty),
        PiLookup::Absent => Err(Refused::Missing(None)),
        PiLookup::Unknown(why) => Err(Refused::Missing(Some(why))),
        PiLookup::Ambiguous => Err(Refused::Invalid(
            "two session files of the Project name it".into(),
        )),
        PiLookup::Elsewhere => Err(Refused::Invalid(
            "another Project's Pi storage keeps it".into(),
        )),
        PiLookup::Invalid(why) => Err(Refused::Invalid(why)),
    }
}

/// `sid` for the log: a report may carry anything, the log gets at most a session id's
/// length of it.
fn shown(sid: &str) -> String {
    sid.chars().take(SESSION_ID_MAX).collect()
}

/// The same directory: the same path, or the same real path.
fn same_dir(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;
    use uuid::Uuid;
    use xshell_core::terminal::state::PersistedTerminal;

    fn pi_terminal(d: &Arc<Daemon>) -> Arc<Terminal> {
        let id = Uuid::new_v4();
        let t = super::super::terminal::unresolved(
            d,
            PersistedTerminal {
                rights: Default::default(),
                terminal: id,
                spec: LaunchSpec {
                    agent: Some("pi".into()),
                    shell_mode: Some("claude".into()),
                    session_id: Some("old".into()),
                    cwd: "/".into(),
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
        d.reg.lock().unwrap().terminals.insert(id, t.clone());
        t
    }

    fn report(sid: &str, seq: u64) -> Report {
        Report {
            sid: sid.into(),
            reason: Some("resume".into()),
            incarnation: Some("inc".into()),
            seq: Some(seq),
            cwd: None,
        }
    }

    /// Two overlapping closers (an update racing a stop, two updates): reports stay closed
    /// until the last one ends; the newest refused report is taken then, in order.
    #[test]
    fn overlapping_closers_keep_reports_closed_until_the_last_one() {
        let dir = tempfile::tempdir().unwrap();
        let d = super::super::role::tests::daemon(dir.path());
        let t = pi_terminal(&d);
        let g1 = settle_all(&d);
        let g2 = settle_all(&d);
        let admit_now = |r: &Report| admit(&d.reg.lock().unwrap(), &t, t.run, r);
        assert!(admit_now(&report("first", 1)).is_err());
        assert!(admit_now(&report("newest", 2)).is_err());
        // The first closer ends (a failed update): still closed for the other.
        drop(g1);
        assert_eq!(d.reg.lock().unwrap().links_closed, 1);
        assert!(admit_now(&report("newest", 3)).is_err());
        assert_eq!(t.pending_link(), None);
        // The last one ends: the newest refused report is taken.
        drop(g2);
        assert_eq!(d.reg.lock().unwrap().links_closed, 0);
        let p = t.pending_link().expect("the refused report is taken");
        assert_eq!((p.sid.as_str(), p.seq), ("newest", Some(3)));
        // An older report than the one taken is refused for good, not kept.
        assert!(admit_now(&report("late", 1)).is_err());
        assert!(t.take_refused().is_none());
    }

    /// A frozen registry keeps reports closed; thawing it (a failed owner update) takes the
    /// refused one.
    #[test]
    fn a_thawed_registry_takes_the_refused_report() {
        let dir = tempfile::tempdir().unwrap();
        let d = super::super::role::tests::daemon(dir.path());
        let t = pi_terminal(&d);
        d.reg.lock().unwrap().frozen = true;
        assert!(admit(&d.reg.lock().unwrap(), &t, t.run, &report("s", 1)).is_err());
        let mut reg = d.reg.lock().unwrap();
        reg.frozen = false;
        readmit(&d, &reg);
        drop(reg);
        assert_eq!(t.pending_link().map(|p| p.sid), Some("s".into()));
    }
}
