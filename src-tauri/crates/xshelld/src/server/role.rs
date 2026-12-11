//! Connection roles: what a connection may do, set by the transport that carried it and never
//! by a message. A Desktop may do anything. A Mobile is a remote control for agents, not a
//! remote shell (ADR-0004): it may open, attach to, type into, resize, close and Relaunch
//! agent Terminals and read session data, but never open a shell Terminal, pass a shell
//! command or launch prefix, use the file, git or host-probe methods of `call`, edit a
//! Terminal's record (beyond setting or clearing the custom name of an agent Terminal it
//! sees: `term.update` with `customTitle` alone, capability `term.custom-title.mobile`) or
//! upgrade the Daemon.
//!
//! Message-level rules run in [`check`], before anything is looked up or locked. Rules about a
//! Terminal run in [`listed`], on the exact instance the handler then acts on, under the same
//! registry lock as its lookup.
//!
//! A Mobile is never told about a Terminal it may not act on: `terminals` lists and
//! `term.exit` leave them out ([`sees`]).
//!
//! A Mobile may change rights (ADR-0023, capability `term.rights.mobile`): `term.rights`
//! with every change a Desktop may send, on the Terminals it sees. Its holder and targets
//! are judged in `super::rights_mobile`, where a Terminal it does not see is refused like a
//! missing one, and what it is shown of rights is projected the same way. The fresh
//! biometric confirmation of an enabling change is the app's; the Daemon cannot observe it.
//! The agent surface (`agent.op`) stays this Host's own.

use super::registry::Registry;
use super::terminal::Terminal;
use serde_json::Value;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;
use xshell_core::claude::encode_project_name;
use xshell_core::launch::LaunchSpec;
use xshell_core::paths::stays_inside;
use xshell_core::sessions::valid_session_id;
use xshell_core::sessions::CodexProjectInfo;
use xshell_core::{antigravity, claude, codex, cursor, opencode, HostCtx};
use xshell_protocol::msg::{ClientMsg, MOBILE_DROP_EXTENSIONS, MOBILE_DROP_MAX_BYTES};

/// Who is on the other end of a connection. The local socket and `xshelld connect` (SSH)
/// carry Desktops; the Relay will carry Mobiles (and Desktops), mapped from the Roster role.
///
/// [`Role::Peer`] (ADR-0023 "Daemons meet as Peers"): another Daemon of the Ring, over a
/// Relay session it opened to this one. It starts with nothing: it is sent no `terminals`
/// list and no broadcast ([`sees`] is false for every Terminal) and every protocol message
/// is refused ([`check`]); its own three requests (`peer.op`, `peer.forget`, `peer.links`)
/// are served apart, by `peer_serve`, never through the shared dispatcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Desktop,
    Mobile,
    Peer,
}

/// The start of every refusal's `err`.
pub(crate) const FORBIDDEN: &str = "forbidden for mobile";
/// The start of every refusal a Peer connection gets from [`check`].
pub(crate) const FORBIDDEN_PEER: &str = "forbidden for peer";

pub(crate) fn forbidden(what: impl std::fmt::Display) -> String {
    format!("{FORBIDDEN}: {what}")
}

/// The wire name of `msg` (its `t`). No `_` arm: a new message must be named.
pub(crate) fn msg_name(msg: &ClientMsg) -> &'static str {
    match msg {
        ClientMsg::Hello(_) => "hello",
        ClientMsg::Call { .. } => "call",
        ClientMsg::TermOpen { .. } => "term.open",
        ClientMsg::TermAttach { .. } => "term.attach",
        ClientMsg::TermDetach { .. } => "term.detach",
        ClientMsg::TermInput { .. } => "term.input",
        ClientMsg::TermInputHandled { .. } => "term.input-handled",
        ClientMsg::TermReply { .. } => "term.reply",
        ClientMsg::TermAttended { .. } => "term.attended",
        ClientMsg::TermResize { .. } => "term.resize",
        ClientMsg::TermClose { .. } => "term.close",
        ClientMsg::TermUpdate { .. } => "term.update",
        ClientMsg::TermRelaunch { .. } => "term.relaunch",
        ClientMsg::DaemonUpgrade => "daemon.upgrade",
        ClientMsg::DaemonUpgradeSelected { .. } => "daemon.upgrade-selected",
        ClientMsg::DaemonUpdateInfo => "daemon.update-info",
        ClientMsg::DaemonUpdateCommit { .. } => "daemon.update-commit",
        ClientMsg::DesktopUpdateResult { .. } => "desktop.update-result",
        ClientMsg::DesktopUpdateAck { .. } => "desktop.update-ack",
        ClientMsg::DaemonStageBegin { .. } => "daemon.stage-begin",
        ClientMsg::DaemonStageChunk { .. } => "daemon.stage-chunk",
        ClientMsg::DaemonStageCommit { .. } => "daemon.stage-commit",
        ClientMsg::DaemonStageAbort { .. } => "daemon.stage-abort",
        ClientMsg::DaemonUpdateLatest { .. } => "daemon.update-latest",
        ClientMsg::DaemonDesktopRegister { .. } => "daemon.desktop-register",
        ClientMsg::DaemonDesktopApply { .. } => "daemon.desktop-apply",
        ClientMsg::TermEvent { .. } => "term.event",
        ClientMsg::TermOpenUrl { .. } => "term.open-url",
        ClientMsg::RingIdentity => "ring.identity",
        ClientMsg::RingCompanion { .. } => "ring.companion-pending",
        ClientMsg::RingJoin { .. } => "ring.join",
        ClientMsg::PushRegister { .. } => "push.register",
        ClientMsg::PushUnregister => "push.unregister",
        ClientMsg::SessionSubscribe { .. } => "session.subscribe",
        ClientMsg::SessionPage { .. } => "session.page",
        ClientMsg::SessionUnsubscribe { .. } => "session.unsubscribe",
        ClientMsg::TermAnswer { .. } => "term.answer",
        ClientMsg::TermSubmit { .. } => "term.submit",
        ClientMsg::TermSubmitStatus { .. } => "term.submit-status",
        ClientMsg::TermSubmitCancel { .. } => "term.submit-cancel",
        ClientMsg::AgentOp { .. } => "agent.op",
        ClientMsg::TermRights { .. } => "term.rights",
        ClientMsg::TermRightsRead { .. } => "term.rights.read",
        ClientMsg::TermControlRemoved { .. } => "term.control.removed",
        ClientMsg::TermControlSent { .. } => "term.control.sent",
        ClientMsg::PeerOp { .. } => "peer.op",
        ClientMsg::PeerForget { .. } => "peer.forget",
        ClientMsg::PeerLinks { .. } => "peer.links",
        ClientMsg::RingControl { .. } => "ring.control",
        ClientMsg::DesktopOrigin { .. } => "desktop.origin",
        ClientMsg::DesktopRingAdminResult { .. } => "desktop.ring-admin-result",
        ClientMsg::DesktopRingAdminCheck { .. } => "desktop.ring-admin-check",
    }
}

/// The `call` methods a Mobile may use: session reads and usage stats, plus pasting a file
/// into the Daemon's drop directory. Each also has its parameters checked in [`check_call`].
pub(crate) const MOBILE_CALLS: &[&str] = &[
    "list_claude_projects",
    "get_sessions",
    "get_all_recent_sessions",
    "get_session_messages",
    "list_project_session_ids",
    "detect_session_branch",
    "list_codex_projects",
    "list_cursor_projects",
    "list_opencode_projects",
    "list_antigravity_projects",
    "probe_statusline_setup",
    "get_global_rate_limits",
    "get_claude_cost_summary",
    "get_codex_usage",
    "save_dropped_file",
    "get_project_sessions",
];

/// Every core method a Mobile may not call: files (including transfers), git, files read at a
/// client-chosen path (skills, memories, agent contexts) and host probes.
#[cfg(test)]
pub(crate) const MOBILE_REFUSED_CALLS: &[&str] = &[
    "list_pi_projects",
    "get_pi_context",
    "read_text_file",
    "list_dir",
    "search_dir",
    "get_git_status",
    "get_git_log",
    "git_diff",
    "git_stage",
    "git_unstage",
    "git_discard",
    "list_git_branches",
    "git_checkout",
    "get_project_skills",
    "get_project_memories",
    "get_codex_context",
    "get_cursor_context",
    "get_opencode_context",
    "get_antigravity_context",
    "get_username",
    "get_home_dir",
    "detect_agent_binary",
    "file_stat",
    "file_read",
    "make_dir",
    "upload_begin",
    "upload_chunk",
    "upload_commit",
    "upload_abort",
];

/// Whether `cwd` is a Project the Host knows from any agent's session history. Paths compare
/// after resolving symlinks, falling back to the exact string. Codex rollouts are read through
/// core's cache of their first lines (and symlinked ones skipped), so a repeat costs `stat`s.
pub(crate) fn known_project(ctx: &HostCtx, cwd: &str) -> bool {
    if cwd.is_empty() {
        return false;
    }
    let want = fs::canonicalize(cwd).ok();
    let same = |p: &String| *p == cwd || want.is_some() && fs::canonicalize(p).ok() == want;
    let paths = |v: Vec<CodexProjectInfo>| v.into_iter().map(|p| p.path).collect::<Vec<_>>();
    // Claude first, and each agent's history only read if the ones before it missed.
    let agents: [&dyn Fn() -> Vec<String>; 5] = [
        &|| {
            claude::list_claude_projects(ctx)
                .into_iter()
                .map(|p| p.path)
                .collect()
        },
        &|| {
            codex::rollouts(ctx)
                .into_iter()
                .map(|r| r.meta.cwd)
                .collect()
        },
        &|| paths(cursor::list_cursor_projects(ctx)),
        &|| paths(opencode::list_opencode_projects(ctx)),
        &|| paths(antigravity::list_antigravity_projects(ctx)),
    ];
    agents.iter().any(|list| list().iter().any(same))
}

/// A Mobile's `term.open`: Claude or Codex, run directly, in a known Project, on a session id
/// that is safe to pass on. `skipPermissions` is allowed (ADR-0004).
pub(crate) fn check_open(ctx: &HostCtx, spec: &LaunchSpec) -> Result<(), String> {
    if !spec.is_direct_agent() {
        return Err(forbidden("term.open of a shell or a wrapped agent"));
    }
    if !matches!(spec.agent.as_deref(), Some("claude" | "codex")) {
        return Err(forbidden(format!(
            "term.open of agent {}",
            spec.agent.as_deref().unwrap_or("(none)")
        )));
    }
    check_session_id(spec)?;
    if !known_project(ctx, &spec.cwd) {
        return Err(forbidden("term.open outside a known Project"));
    }
    Ok(())
}

fn check_session_id(spec: &LaunchSpec) -> Result<(), String> {
    match spec.session_id.as_deref() {
        Some(s) if !valid_session_id(s) => Err(forbidden("session id")),
        _ => Ok(()),
    }
}

/// A Mobile's Relaunch, on the spec it would start: the Terminal's current one, which a
/// Desktop's `term.update` may have changed since it opened. A Relaunch changes
/// `skipPermissions` and Startup Parameters, never the agent, the directory, the shell or the
/// session; one that ever changes more must go through [`check_open`] instead. A Mobile may
/// change Startup Parameters like a Desktop (P-10, ADR-0004); the core rules refuse the same
/// entries for both roles, and a parameter never changes `is_direct_agent`.
pub(crate) fn check_relaunch(role: Role, spec: &LaunchSpec) -> Result<(), String> {
    match role {
        Role::Desktop => return Ok(()),
        Role::Peer => return Err(format!("{FORBIDDEN_PEER}: term.relaunch")),
        Role::Mobile => {}
    }
    if !spec.is_direct_agent() {
        return Err(forbidden("relaunch of a shell or a wrapped agent"));
    }
    check_session_id(spec)
}

/// Whether `role` is told about, and may act on, a Terminal running `spec`. A Mobile sees
/// only direct agent Terminals (ADR-0004); a Desktop sees all. Visibility must never change
/// during a listed Terminal's life (`term.update` and Relaunch keep `is_direct_agent`):
/// output subscriptions are checked only on attach.
pub(crate) fn sees(role: Role, spec: &LaunchSpec) -> bool {
    match role {
        Role::Desktop => true,
        Role::Mobile => spec.is_direct_agent(),
        // A Peer is told about no Terminal through the protocol; what it may learn goes
        // through the rights engine's own allowlist.
        Role::Peer => false,
    }
}

/// The Terminal listed under `id`, if `role` may act on it. Lookup and check are one step on
/// one registry lock, so the check always covers the instance the caller acts on: a
/// Terminal listed later under the same UUID is checked anew.
pub(crate) fn listed<'a>(
    reg: &'a Registry,
    role: Role,
    id: &Uuid,
) -> Result<&'a Arc<Terminal>, String> {
    let t = reg
        .terminals
        .get(id)
        .ok_or_else(|| format!("unknown terminal {id}"))?;
    if role == Role::Peer {
        return Err(format!("{FORBIDDEN_PEER}: a Terminal"));
    }
    if !sees(role, &t.spec()) {
        return Err(forbidden("a shell or a wrapped agent Terminal"));
    }
    Ok(t)
}

/// Whether `role` may send `msg`, judged from the message alone. Messages about an existing
/// Terminal are judged in [`listed`] instead. No `_` arm: a new message must be classified.
/// A Peer may send none of them: its own requests never reach the shared dispatcher.
pub(crate) fn check(role: Role, ctx: &HostCtx, msg: &ClientMsg) -> Result<(), String> {
    match role {
        Role::Desktop => return Ok(()),
        Role::Peer => return Err(format!("{FORBIDDEN_PEER}: {}", msg_name(msg))),
        Role::Mobile => {}
    }
    match msg {
        // Answered "already said hello"; the role stays.
        ClientMsg::Hello(_) => Ok(()),
        ClientMsg::Call { method, params } => check_call(ctx, method, params),
        ClientMsg::TermOpen { spec } => check_open(ctx, &spec.launch),
        ClientMsg::TermAttach { .. }
        | ClientMsg::TermDetach { .. }
        | ClientMsg::TermInput { .. }
        | ClientMsg::TermReply { .. }
        | ClientMsg::TermResize { .. }
        | ClientMsg::TermClose { .. }
        | ClientMsg::TermRelaunch { .. } => Ok(()),
        // Otherwise Desktop bookkeeping: a session id set here would reach a later Relaunch.
        // A Mobile may only rename or clear the name (`customTitle` alone); the Terminal is
        // judged in `listed` under the update's lock, and the name like a Desktop's.
        ClientMsg::TermUpdate {
            session_id, meta, ..
        } if xshell_protocol::terminal_meta::is_mobile_custom_title_update(
            session_id.as_deref(),
            meta.as_ref(),
        ) =>
        {
            Ok(())
        }
        ClientMsg::TermUpdate { .. } => Err(forbidden("term.update")),
        // Attending a Terminal is a Desktop's report; a Mobile has its foreground lease.
        ClientMsg::TermAttended { .. } => Err(forbidden("term.attended")),
        ClientMsg::DaemonUpgrade => Err(forbidden("daemon.upgrade")),
        ClientMsg::DaemonUpgradeSelected { .. } => Err(forbidden("daemon.upgrade-selected")),
        // Updates over the Ring are a Desktop's (C8); refused before any disk access.
        ClientMsg::DaemonUpdateInfo => Err(forbidden("daemon.update-info")),
        ClientMsg::DaemonStageBegin { .. } => Err(forbidden("daemon.stage-begin")),
        ClientMsg::DaemonStageChunk { .. } => Err(forbidden("daemon.stage-chunk")),
        ClientMsg::DaemonStageCommit { .. } => Err(forbidden("daemon.stage-commit")),
        ClientMsg::DaemonStageAbort { .. } => Err(forbidden("daemon.stage-abort")),
        ClientMsg::DaemonUpdateLatest { .. } => Err(forbidden("daemon.update-latest")),
        // The machine's own Desktop registers; machine updates are a Desktop's.
        ClientMsg::DaemonDesktopRegister { .. } => Err(forbidden("daemon.desktop-register")),
        ClientMsg::DaemonDesktopApply { .. } => Err(forbidden("daemon.desktop-apply")),
        // Owner updates (slice 5): a Desktop asks; only the owning Desktop answers.
        ClientMsg::DaemonUpdateCommit { .. } => Err(forbidden("daemon.update-commit")),
        ClientMsg::DesktopUpdateResult { .. } => Err(forbidden("desktop.update-result")),
        ClientMsg::DesktopUpdateAck { .. } => Err(forbidden("desktop.update-ack")),
        // Agent hooks report from the Host itself, over the local socket, never from a phone.
        ClientMsg::TermEvent { .. } => Err(forbidden("term.event")),
        // So does a program's link, through the Host's own `BROWSER` helper (#129).
        ClientMsg::TermOpenUrl { .. } => Err(forbidden("term.open-url")),
        // Ring membership is the Desktop's to manage.
        ClientMsg::RingIdentity => Err(forbidden("ring.identity")),
        ClientMsg::RingCompanion { .. } => Err(forbidden("ring.companion-pending")),
        ClientMsg::RingJoin { .. } => Err(forbidden("ring.join")),
        // A Mobile's own push registration; the handler refuses anyone else.
        ClientMsg::PushRegister { .. } | ClientMsg::PushUnregister => Ok(()),
        // About a Terminal: the stream worker judges them in `listed`, on the instance it
        // reads, and again before anything is sent.
        ClientMsg::SessionSubscribe { .. }
        | ClientMsg::SessionPage { .. }
        | ClientMsg::SessionUnsubscribe { .. } => Ok(()),
        // A Mobile answers the prompts of the agent Terminals it sees (`listed`), and replies
        // to their chats, asks after its replies and takes them back.
        ClientMsg::TermAnswer { .. }
        | ClientMsg::TermSubmit { .. }
        | ClientMsg::TermSubmitStatus { .. }
        | ClientMsg::TermSubmitCancel { .. }
        | ClientMsg::TermInputHandled { .. } => Ok(()),
        // The agent surface is this Host's own (ADR-0023).
        ClientMsg::AgentOp { .. } => Err(forbidden("agent.op")),
        // A person at a Mobile changes rights after the app's biometric confirmation; the
        // holder and every target are judged in `rights_mobile` under the change's lock.
        // It never grants a Ring removal (slice 6, `rights_mobile::term_rights`), and the
        // `inbound-*` changes across Hosts are a computer Desktop's (refused there).
        ClientMsg::TermRights { .. } => Ok(()),
        // A Mobile reads the rights of the Terminals it sees (`listed`, in the handler),
        // without requests.
        ClientMsg::TermRightsRead { .. } => Ok(()),
        // Delivering Control removals across Hosts is a computer Desktop's (final review,
        // finding 2): a Mobile turning Control off leaves the debt for one.
        ClientMsg::TermControlRemoved { .. } => Err(forbidden("term.control.removed")),
        ClientMsg::TermControlSent { .. } => Err(forbidden("term.control.sent")),
        // Daemons meet as Peers (slice 5): only a Peer connection carries `peer.*`, and
        // Control across Hosts is a person's at a computer Desktop.
        ClientMsg::PeerOp { .. } => Err(forbidden("peer.op")),
        ClientMsg::PeerForget { .. } => Err(forbidden("peer.forget")),
        ClientMsg::PeerLinks { .. } => Err(forbidden("peer.links")),
        ClientMsg::RingControl { .. } => Err(forbidden("ring.control")),
        // Ring administration by agents and the person-only origin check: a Desktop's.
        ClientMsg::DesktopOrigin { .. }
        | ClientMsg::DesktopRingAdminResult { .. }
        | ClientMsg::DesktopRingAdminCheck { .. } => Err(forbidden("desktop.*")),
    }
}

/// The longest `bytesBase64` a Mobile's `save_dropped_file` may carry: the base64 of
/// [`MOBILE_DROP_MAX_BYTES`] with room for padding and line breaks some encoders add.
pub(crate) const MOBILE_DROP_MAX_BASE64: usize = MOBILE_DROP_MAX_BYTES.div_ceil(3) * 4 + 1024;

/// Whether `name` ends in one of [`MOBILE_DROP_EXTENSIONS`] (ASCII case-insensitive).
fn mobile_drop_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    MOBILE_DROP_EXTENSIONS
        .iter()
        .any(|e| n.ends_with(e) && n.len() > e.len())
}

/// A Mobile's `call`: the method must be in [`MOBILE_CALLS`], and every parameter that
/// becomes a path must stay inside the agent's session storage or name a known Project.
fn check_call(ctx: &HostCtx, method: &str, params: &Value) -> Result<(), String> {
    let refuse = || forbidden(format!("call {method}"));
    if !MOBILE_CALLS.contains(&method) {
        return Err(refuse());
    }
    let arg = |key: &str| {
        params
            .get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| forbidden(format!("call {method} without {key}")))
    };
    match method {
        "list_claude_projects"
        | "list_codex_projects"
        | "list_cursor_projects"
        | "list_opencode_projects"
        | "list_antigravity_projects"
        | "probe_statusline_setup"
        | "get_global_rate_limits"
        | "get_claude_cost_summary"
        | "get_codex_usage" => Ok(()),
        "get_all_recent_sessions" => every_project_plain(ctx, method),
        "get_sessions" => {
            let dir = in_claude_projects(ctx, method, &[arg("encodedName")?])?;
            plain_sessions(method, dir.as_deref())
        }
        "get_session_messages" => {
            let file = format!("{}.jsonl", arg("sessionId")?);
            in_claude_projects(ctx, method, &[arg("encodedName")?, &file]).map(drop)
        }
        "list_project_session_ids" | "detect_session_branch" => {
            let cwd = arg("cwd")?;
            if !known_project(ctx, cwd) {
                return Err(forbidden(format!("call {method} outside a known Project")));
            }
            let dir = in_claude_projects(ctx, method, &[&encode_project_name(cwd)])?;
            // Listing ids reads only names; branch detection reads the files.
            match method {
                "detect_session_branch" => plain_sessions(method, dir.as_deref()),
                _ => Ok(()),
            }
        }
        // Only the cheap part here, on the connection's reader: the Project is checked on the
        // call's own thread, in [`authorize_call`].
        "get_project_sessions" => match arg("cwd")? {
            "" => Err(forbidden(format!("call {method} outside a known Project"))),
            _ => Ok(()),
        },
        // Always written to the Daemon's drop directory; the name only ends the file name. A
        // Mobile sends photos: an image name and at most `MOBILE_DROP_MAX_BYTES`, bounded on
        // the base64 before anything is decoded.
        "save_dropped_file" => {
            let name = arg("name")?;
            if !name.is_empty() && !single_component(name) {
                return Err(forbidden(format!("call {method} with a path as name")));
            }
            if !mobile_drop_name(name) {
                return Err(forbidden(format!("call {method} without an image name")));
            }
            if arg("bytesBase64")?.len() > MOBILE_DROP_MAX_BASE64 {
                return Err(forbidden(format!("call {method} over the size limit")));
            }
            Ok(())
        }
        _ => Err(refuse()),
    }
}

/// The part of a `call`'s check that reads session history, run on the call's own thread before
/// dispatch so that a slow history never holds up the connection's other requests. [`check`]
/// has already passed the call.
pub(crate) fn authorize_call(
    role: Role,
    ctx: &HostCtx,
    method: &str,
    params: &Value,
) -> Result<(), String> {
    if role == Role::Desktop || method != "get_project_sessions" {
        return Ok(());
    }
    let cwd = params
        .get("cwd")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !known_project(ctx, cwd) {
        return Err(forbidden(format!("call {method} outside a known Project")));
    }
    // Core reads the Claude Project directory's regular files only; as for the other session
    // reads, a symlinked JSONL there refuses.
    let dir = in_claude_projects(ctx, method, &[&encode_project_name(cwd)])?;
    plain_sessions(method, dir.as_deref())
}

/// One plain path component: no separator, no `.` or `..`, not absolute, no NUL.
fn single_component(s: &str) -> bool {
    !s.contains(['/', '\\', '\0'])
        && matches!(
            Path::new(s).components().collect::<Vec<_>>()[..],
            [Component::Normal(_)]
        )
}

fn outside_storage(method: &str) -> String {
    forbidden(format!("call {method} outside session storage"))
}

/// `~/.claude/projects`, where Claude Code keeps one directory per Project.
fn claude_root(ctx: &HostCtx) -> Option<PathBuf> {
    ctx.home().map(|h| h.join(".claude").join("projects"))
}

// These checks look before core reads, so a symlink swapped in between is followed. Doing
// that needs write access to the agent's session storage on the Host, which already gives
// more than a Mobile could get through it.

/// `parts` joined under `~/.claude/projects`, if they are plain components and the path
/// resolves (symlinks included) inside it. `None` when there is no home: core reads nothing.
fn in_claude_projects(
    ctx: &HostCtx,
    method: &str,
    parts: &[&str],
) -> Result<Option<PathBuf>, String> {
    if !parts.iter().all(|p| single_component(p)) {
        return Err(outside_storage(method));
    }
    let Some(root) = claude_root(ctx) else {
        return Ok(None);
    };
    let path: PathBuf = parts.iter().fold(root.clone(), |p, c| p.join(c));
    if stays_inside(&root, &path) {
        Ok(Some(path))
    } else {
        Err(outside_storage(method))
    }
}

/// Core reads every `*.jsonl` entry of a Claude Project directory, following symlinks:
/// none of them may be one. A missing directory has none.
fn plain_sessions(method: &str, dir: Option<&Path>) -> Result<(), String> {
    let Some(dir) = dir else {
        return Ok(());
    };
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(outside_storage(method)),
    };
    for e in entries {
        let plain = e.is_ok_and(|e| {
            e.path().extension().is_none_or(|x| x != "jsonl")
                || e.file_type().is_ok_and(|t| !t.is_symlink())
        });
        if !plain {
            return Err(outside_storage(method));
        }
    }
    Ok(())
}

/// [`plain_sessions`] for every Project directory core reads across all Projects: the real
/// directories in `~/.claude/projects` (core skips symlinked ones).
fn every_project_plain(ctx: &HostCtx, method: &str) -> Result<(), String> {
    let Some(root) = claude_root(ctx) else {
        return Ok(());
    };
    let entries = match fs::read_dir(&root) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(outside_storage(method)),
    };
    for e in entries {
        let e = e.map_err(|_| outside_storage(method))?;
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            plain_sessions(method, Some(&e.path()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::registry::Daemon;
    use super::super::terminal;
    use super::super::Config;
    use super::*;
    use serde_json::{json, Map};
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, AtomicU64};
    use std::sync::{Condvar, Mutex};
    use xshell_core::terminal::state::PersistedTerminal;

    fn agent(cwd: &str) -> LaunchSpec {
        LaunchSpec {
            agent: Some("claude".into()),
            shell_mode: Some("claude".into()),
            cwd: cwd.into(),
            ..Default::default()
        }
    }

    fn raw_shell(cwd: &str) -> LaunchSpec {
        LaunchSpec {
            shell_mode: Some("raw".into()),
            shell_command: Some("/bin/sh".into()),
            cwd: cwd.into(),
            ..Default::default()
        }
    }

    /// A temp home with Claude history in `claude_cwd` and Codex history in `codex_cwd`.
    fn history(claude_cwd: &Path, codex_cwd: &Path) -> (tempfile::TempDir, HostCtx) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = claude_cwd.to_string_lossy();
        let p = home
            .join(".claude/projects")
            .join(encode_project_name(&cwd));
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("s1.jsonl"), json!({ "cwd": cwd }).to_string() + "\n").unwrap();
        let c = home.join(".codex/sessions/2026/01/01");
        fs::create_dir_all(&c).unwrap();
        let first = json!({ "type": "session_meta", "payload": { "cwd": codex_cwd } });
        fs::write(c.join("rollout-1.jsonl"), first.to_string() + "\n").unwrap();
        let ctx = HostCtx::with_home(home, dir.path().join("tmp"));
        (dir, ctx)
    }

    #[test]
    fn sees_rules() {
        let a = agent("/w");
        let wrapped = LaunchSpec {
            shell_command: Some("/bin/sh".into()),
            shell_id: Some("bash".into()),
            ..agent("/w")
        };
        let prefixed = LaunchSpec {
            launch_prefix: Some(vec!["bash".into(), "-c".into(), "exec sh -i".into()]),
            ..agent("/w")
        };
        for s in [&a, &raw_shell("/w"), &wrapped, &prefixed] {
            assert!(sees(Role::Desktop, s));
        }
        assert!(sees(Role::Mobile, &a));
        for s in [&raw_shell("/w"), &wrapped, &prefixed] {
            assert!(!sees(Role::Mobile, s));
        }
    }

    #[test]
    fn peer_sees_nothing() {
        let wrapped = LaunchSpec {
            shell_command: Some("/bin/sh".into()),
            shell_id: Some("bash".into()),
            ..agent("/w")
        };
        for s in [&agent("/w"), &raw_shell("/w"), &wrapped] {
            assert!(!sees(Role::Peer, s));
            assert!(check_relaunch(Role::Peer, s)
                .unwrap_err()
                .starts_with(FORBIDDEN_PEER));
        }
        // Nor is a listed Terminal ever handed to it.
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let id = Uuid::new_v4();
        insert(&d, id, agent("/w"));
        let reg = d.reg.lock().unwrap();
        assert!(listed(&reg, Role::Peer, &id)
            .err()
            .unwrap()
            .starts_with(FORBIDDEN_PEER));
        assert!(listed(&reg, Role::Mobile, &id).is_ok());
        // Its `terminals` list is empty.
        let f = d.terminals_frame(&reg, Role::Peer).unwrap();
        let body = String::from_utf8_lossy(&f[5..]).into_owned();
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            json!({"t": "terminals", "list": []})
        );
    }

    /// One sample of every `ClientMsg` variant. The `match` in the test has no `_` arm, so
    /// a new variant breaks the build until it is added here.
    fn every_client_msg() -> Vec<ClientMsg> {
        use xshell_protocol::agent_control::{AgentOp, RightsChange};
        let t = Uuid::from_u128(7);
        let build = xshell_protocol::build::BuildId {
            commit: "85ee920a1b2c".into(),
            dirty: None,
            time: 7,
        };
        vec![
            ClientMsg::Hello(xshell_protocol::msg::Hello {
                protocol: xshell_protocol::PROTOCOL,
                version: "t".into(),
                capabilities: vec![],
                build: None,
                desktop: None,
            }),
            ClientMsg::Call {
                method: "list_dir".into(),
                params: json!({"path": "/"}),
            },
            ClientMsg::TermOpen {
                spec: Default::default(),
            },
            ClientMsg::TermAttach { terminal: t },
            ClientMsg::TermDetach { terminal: t },
            ClientMsg::TermInput {
                terminal: t,
                data: "ls\n".into(),
                handled_completion_id: None,
            },
            ClientMsg::TermReply {
                terminal: t,
                data: "x".into(),
            },
            ClientMsg::TermInputHandled {
                terminal: t,
                completion_id: t,
            },
            ClientMsg::TermAttended {
                terminals: vec![t],
                ttl_ms: 1,
                attendant: t,
            },
            ClientMsg::TermResize {
                terminal: t,
                cols: 80,
                rows: 24,
            },
            ClientMsg::TermClose { terminal: t },
            ClientMsg::TermUpdate {
                terminal: t,
                session_id: None,
                meta: None,
            },
            ClientMsg::TermRelaunch {
                terminal: t,
                skip_permissions: None,
                startup_parameters: None,
            },
            ClientMsg::DaemonUpgrade,
            ClientMsg::DaemonUpgradeSelected {
                version: "1.5.0".into(),
                build: build.clone(),
                desktop: None,
                channel: None,
            },
            ClientMsg::DaemonUpdateInfo,
            ClientMsg::DaemonStageBegin {
                version: "1.5.0".into(),
                build,
                sha256: "00".repeat(32),
                length: 1,
                signature: None,
                artefact: None,
                channel: None,
            },
            ClientMsg::DaemonStageChunk {
                stage: t,
                offset: 0,
                data: String::new(),
            },
            ClientMsg::DaemonStageCommit { stage: t },
            ClientMsg::DaemonStageAbort { stage: t },
            ClientMsg::DaemonUpdateLatest {
                channel: None,
                machine: false,
            },
            ClientMsg::DaemonDesktopRegister {
                path: "/a".into(),
                version: "1".into(),
                channel: "dev".into(),
            },
            ClientMsg::DaemonDesktopApply {
                version: "1".into(),
                channel: None,
            },
            ClientMsg::DaemonUpdateCommit {
                op: t,
                version: "1".into(),
            },
            ClientMsg::DesktopUpdateResult {
                op: t,
                outcome: xshell_protocol::msg::OwnerOutcome::Unreachable,
            },
            ClientMsg::DesktopUpdateAck { op: t },
            ClientMsg::TermEvent {
                terminal: t,
                run: 1,
                status: xshell_protocol::msg::AgentStatus::Working,
                session_id: None,
                session_reason: None,
                session_incarnation: None,
                session_seq: None,
                link_only: false,
                session_cwd: None,
            },
            ClientMsg::TermOpenUrl {
                terminal: t,
                run: 1,
                url: "https://example.org".into(),
            },
            ClientMsg::RingIdentity,
            ClientMsg::RingCompanion {
                request: xshell_protocol::ring::companion::CompanionAdminRequest::Pending,
            },
            ClientMsg::RingJoin {
                rosters: vec![],
                expect: None,
            },
            ClientMsg::PushRegister {
                blob: "xpb1.a.b".into(),
                seal_key: "k".into(),
                triggers: xshell_protocol::msg::PushTriggers {
                    needs_you: true,
                    finished: true,
                    asks_access: false,
                },
            },
            ClientMsg::PushUnregister,
            ClientMsg::SessionSubscribe {
                terminal: t,
                limit: None,
            },
            ClientMsg::SessionPage {
                terminal: t,
                gen: 1,
                before: 0,
                limit: None,
            },
            ClientMsg::SessionUnsubscribe { terminal: t },
            ClientMsg::TermAnswer {
                terminal: t,
                prompt: 1,
                option: 0,
            },
            ClientMsg::TermSubmit {
                terminal: t,
                reply: t,
                text: "x".into(),
                files: vec![],
                handled_completion_id: None,
            },
            ClientMsg::TermSubmitStatus {
                terminal: t,
                replies: vec![t],
            },
            ClientMsg::TermSubmitCancel {
                terminal: t,
                reply: t,
            },
            ClientMsg::AgentOp {
                caller: None,
                op: AgentOp::Whoami,
            },
            ClientMsg::TermRights {
                terminal: t,
                change: RightsChange::Control { on: true },
            },
            ClientMsg::TermRightsRead { terminal: t },
            ClientMsg::TermControlRemoved {
                terminal: t,
                host: "k".into(),
                generation: 1,
            },
            ClientMsg::TermControlSent {
                terminal: t,
                host: "k".into(),
                generation: 1,
            },
            ClientMsg::PeerOp {
                caller: None,
                write: None,
                op: AgentOp::Whoami,
            },
            ClientMsg::PeerForget {
                terminals: vec![t],
                control: true,
                links: true,
            },
            ClientMsg::PeerLinks { holders: vec![] },
            ClientMsg::RingControl {
                change: xshell_protocol::peer::ControlChange::List,
            },
            ClientMsg::DesktopOrigin { pid: 1 },
            ClientMsg::DesktopRingAdminResult {
                op: Uuid::nil(),
                outcome: xshell_protocol::ring_admin::RingAdminOutcome::Removed { version: 1 },
            },
            ClientMsg::DesktopRingAdminCheck { op: Uuid::nil() },
        ]
    }

    #[test]
    fn peer_refuses_every_client_msg() {
        let ctx = HostCtx::with_home("/nonexistent-home", "/tmp");
        let mut seen = HashSet::new();
        for m in every_client_msg() {
            // No `_` arm: a new variant must get a sample above.
            let kind = match &m {
                ClientMsg::Hello(_) => 0,
                ClientMsg::Call { .. } => 1,
                ClientMsg::TermOpen { .. } => 2,
                ClientMsg::TermAttach { .. } => 3,
                ClientMsg::TermDetach { .. } => 4,
                ClientMsg::TermInput { .. } => 5,
                ClientMsg::TermReply { .. } => 6,
                ClientMsg::TermInputHandled { .. } => 7,
                ClientMsg::TermAttended { .. } => 8,
                ClientMsg::TermResize { .. } => 9,
                ClientMsg::TermClose { .. } => 10,
                ClientMsg::TermUpdate { .. } => 11,
                ClientMsg::TermRelaunch { .. } => 12,
                ClientMsg::DaemonUpgrade => 13,
                ClientMsg::DaemonUpgradeSelected { .. } => 14,
                ClientMsg::DaemonUpdateInfo => 15,
                ClientMsg::DaemonStageBegin { .. } => 16,
                ClientMsg::DaemonStageChunk { .. } => 17,
                ClientMsg::DaemonStageCommit { .. } => 18,
                ClientMsg::DaemonStageAbort { .. } => 19,
                ClientMsg::DaemonUpdateLatest { .. } => 20,
                ClientMsg::DaemonDesktopRegister { .. } => 21,
                ClientMsg::DaemonDesktopApply { .. } => 22,
                ClientMsg::DaemonUpdateCommit { .. } => 23,
                ClientMsg::DesktopUpdateResult { .. } => 24,
                ClientMsg::DesktopUpdateAck { .. } => 25,
                ClientMsg::TermEvent { .. } => 26,
                ClientMsg::TermOpenUrl { .. } => 27,
                ClientMsg::RingIdentity => 28,
                ClientMsg::RingCompanion { .. } => 29,
                ClientMsg::RingJoin { .. } => 30,
                ClientMsg::PushRegister { .. } => 31,
                ClientMsg::PushUnregister => 32,
                ClientMsg::SessionSubscribe { .. } => 33,
                ClientMsg::SessionPage { .. } => 34,
                ClientMsg::SessionUnsubscribe { .. } => 35,
                ClientMsg::TermAnswer { .. } => 36,
                ClientMsg::TermSubmit { .. } => 37,
                ClientMsg::TermSubmitStatus { .. } => 38,
                ClientMsg::TermSubmitCancel { .. } => 39,
                ClientMsg::AgentOp { .. } => 40,
                ClientMsg::TermRights { .. } => 41,
                ClientMsg::PeerOp { .. } => 42,
                ClientMsg::PeerForget { .. } => 43,
                ClientMsg::PeerLinks { .. } => 44,
                ClientMsg::RingControl { .. } => 45,
                ClientMsg::TermRightsRead { .. } => 46,
                ClientMsg::DesktopOrigin { .. } => 47,
                ClientMsg::DesktopRingAdminResult { .. } => 48,
                ClientMsg::DesktopRingAdminCheck { .. } => 49,
                ClientMsg::TermControlRemoved { .. } => 50,
                ClientMsg::TermControlSent { .. } => 51,
            };
            assert!(seen.insert(kind), "two samples of {}", msg_name(&m));
            let e = check(Role::Peer, &ctx, &m).unwrap_err();
            assert_eq!(e, format!("{FORBIDDEN_PEER}: {}", msg_name(&m)));
            // The name is the wire name.
            let wire = serde_json::to_value(&m).unwrap();
            assert_eq!(wire["t"], msg_name(&m), "{wire}");
        }
        assert_eq!(seen.len(), 52, "a variant has no sample");
    }

    #[test]
    fn pi_methods_and_launch_are_refused_to_mobile() {
        let ctx = HostCtx::with_home("/nonexistent-home", "/tmp");
        for method in ["list_pi_projects", "get_pi_context"] {
            assert_eq!(
                check_call(&ctx, method, &json!({"projectPath":"/work"})),
                Err(format!("{FORBIDDEN}: call {method}"))
            );
        }
        let pi = LaunchSpec {
            agent: Some("pi".into()),
            ..agent("/work")
        };
        assert!(check_open(&ctx, &pi).unwrap_err().contains("agent"));
    }

    #[test]
    fn every_core_method_classified() {
        let allowed: HashSet<_> = MOBILE_CALLS.iter().collect();
        let refused: HashSet<_> = MOBILE_REFUSED_CALLS.iter().collect();
        assert!(allowed.is_disjoint(&refused));
        let all: HashSet<_> = xshell_core::METHODS.iter().collect();
        let classified: HashSet<_> = allowed.union(&refused).copied().collect();
        assert_eq!(classified, all);
        assert_eq!(MOBILE_CALLS.len() + MOBILE_REFUSED_CALLS.len(), all.len());
    }

    #[test]
    fn transfer_methods_refused_for_mobile() {
        let ctx = HostCtx::with_home("/nonexistent-home", "/tmp");
        let p = json!({ "path": "/tmp/x", "dir": "/tmp", "name": "x", "size": 1,
                        "onClash": "replace", "uploadId": "x", "offset": 0, "len": 1,
                        "bytesBase64": "" });
        for m in [
            "file_stat",
            "file_read",
            "make_dir",
            "upload_begin",
            "upload_chunk",
            "upload_commit",
            "upload_abort",
        ] {
            assert_eq!(
                check_call(&ctx, m, &p),
                Err(format!("forbidden for mobile: call {m}"))
            );
        }
    }

    #[test]
    fn every_allowed_call_has_a_parameter_rule() {
        // A method in MOBILE_CALLS without its own arm falls through to a refusal.
        let ctx = HostCtx::with_home("/nonexistent-home", "/tmp");
        let p = json!({ "encodedName": "x", "sessionId": "s", "limit": 1, "name": "a.png",
                        "bytesBase64": "",
                        "cwd": "", "currentSessionId": "s", "knownSessionIds": [] });
        for m in MOBILE_CALLS {
            let r = check_call(&ctx, m, &p);
            // The cwd methods need a known Project; everything else passes.
            if matches!(
                *m,
                "list_project_session_ids" | "detect_session_branch" | "get_project_sessions"
            ) {
                assert!(r.unwrap_err().contains("known Project"), "{m}");
            } else {
                assert_eq!(r, Ok(()), "{m}");
            }
        }
        for m in MOBILE_REFUSED_CALLS.iter().chain(&["no_such_method"]) {
            assert_eq!(
                check_call(&ctx, m, &p),
                Err(format!("{FORBIDDEN}: call {m}"))
            );
        }
    }

    #[test]
    fn open_rules_reject_prefix_shell_id_agent() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let (_h, ctx) = history(&cwd, Path::new("/nowhere"));
        let ok = agent(&cwd.to_string_lossy());
        assert_eq!(check_open(&ctx, &ok), Ok(()));
        assert_eq!(
            check_open(
                &ctx,
                &LaunchSpec {
                    agent: Some("codex".into()),
                    ..ok.clone()
                }
            ),
            Ok(())
        );
        assert_eq!(
            check_open(
                &ctx,
                &LaunchSpec {
                    skip_permissions: Some(true),
                    ..ok.clone()
                }
            ),
            Ok(())
        );
        for s in [
            LaunchSpec {
                launch_prefix: Some(vec!["env".into()]),
                ..ok.clone()
            },
            LaunchSpec {
                shell_id: Some("bash".into()),
                ..ok.clone()
            },
            LaunchSpec {
                shell_command: Some("bash".into()),
                ..ok.clone()
            },
            LaunchSpec {
                agent: Some("pi".into()),
                ..ok.clone()
            },
            LaunchSpec {
                agent: Some("cursor".into()),
                ..ok.clone()
            },
            LaunchSpec {
                agent: None,
                ..ok.clone()
            },
            LaunchSpec {
                session_id: Some("-cx".into()),
                ..ok.clone()
            },
            LaunchSpec {
                cwd: String::new(),
                ..ok.clone()
            },
            LaunchSpec {
                cwd: "/elsewhere".into(),
                ..ok.clone()
            },
            raw_shell(&cwd.to_string_lossy()),
        ] {
            let e = check_open(&ctx, &s).unwrap_err();
            assert!(e.starts_with(FORBIDDEN), "{s:?}: {e}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn known_project_canonical_match() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap();
        let (a, b) = (real.join("a"), real.join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        std::os::unix::fs::symlink(&a, real.join("link-a")).unwrap();
        let (_h, ctx) = history(&real.join("link-a"), &b);
        let s = |p: &Path| p.to_string_lossy().into_owned();
        // Claude history names the symlink; the real path matches it, and vice versa.
        assert!(known_project(&ctx, &s(&a)));
        assert!(known_project(&ctx, &s(&real.join("link-a"))));
        assert!(known_project(&ctx, &s(&b)));
        assert!(known_project(&ctx, &format!("{}/", s(&b))));
        assert!(!known_project(&ctx, &s(&real)));
        assert!(!known_project(&ctx, ""));
        // A path that no longer exists still matches its exact string.
        let gone = real.join("gone");
        let (_h2, ctx2) = history(&gone, Path::new("/nowhere"));
        assert!(known_project(&ctx2, &s(&gone)));
        assert!(!known_project(&ctx2, &format!("{}x", s(&gone))));
    }

    #[cfg(unix)]
    #[test]
    fn session_storage_containment() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let cwd = root.join("proj");
        fs::create_dir_all(&cwd).unwrap();
        let (_h, ctx) = history(&cwd, Path::new("/nowhere"));
        let enc = encode_project_name(&cwd.to_string_lossy());
        let projects = ctx.home().unwrap().join(".claude/projects");
        let outside = root.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("x.jsonl"), "{}\n").unwrap();
        std::os::unix::fs::symlink(&outside, projects.join("escape")).unwrap();
        std::os::unix::fs::symlink(outside.join("x.jsonl"), projects.join(&enc).join("y.jsonl"))
            .unwrap();

        let msgs = |e: &str, s: &str| {
            check_call(
                &ctx,
                "get_session_messages",
                &json!({ "encodedName": e, "sessionId": s, "limit": 5 }),
            )
        };
        assert_eq!(msgs(&enc, "s1"), Ok(()));
        assert_eq!(msgs(&enc, "missing"), Ok(()));
        for (e, s) in [
            (&*outside.to_string_lossy(), "x"),
            ("..", "x"),
            ("../../outside", "x"),
            (&*enc, "../../../outside/x"),
            (&*enc, "/abs"),
            ("escape", "x"),
            // An escaping parent with nothing at the leaf.
            ("escape", "missing"),
            (&*enc, "y"),
            ("", "s1"),
        ] {
            let r = msgs(e, s).unwrap_err();
            assert!(r.starts_with(FORBIDDEN), "{e} {s}: {r}");
        }
        let sessions = |e: &str| check_call(&ctx, "get_sessions", &json!({ "encodedName": e }));
        assert!(sessions("escape").is_err());
        assert!(sessions("a/b").is_err());
        assert!(check_call(&ctx, "get_sessions", &json!({})).is_err());
        let ids = |c: &Path| check_call(&ctx, "list_project_session_ids", &json!({ "cwd": c }));
        assert_eq!(ids(&cwd), Ok(()));
        assert!(ids(&outside).is_err());
        let branch = || {
            check_call(
                &ctx,
                "detect_session_branch",
                &json!({ "cwd": cwd, "currentSessionId": "s1", "knownSessionIds": [] }),
            )
        };
        let recent = || check_call(&ctx, "get_all_recent_sessions", &json!({ "limit": 5 }));
        // The symlinked y.jsonl in the Project directory: every read of the files refuses.
        assert!(sessions(&enc).is_err());
        assert!(branch().is_err());
        assert!(recent().is_err());
        fs::remove_file(projects.join(&enc).join("y.jsonl")).unwrap();
        assert_eq!(sessions(&enc), Ok(()));
        assert_eq!(branch(), Ok(()));
        assert_eq!(recent(), Ok(()));
        // A symlinked Project directory is skipped by core's bulk read, so it passes there.
        assert!(projects.join("escape").is_symlink());

        // Only "not found" counts as absent: a path through a file refuses.
        let s1 = projects.join(&enc).join("s1.jsonl");
        assert!(!stays_inside(&projects, &s1.join("x")));
        // No storage at all: nothing to escape to.
        assert!(stays_inside(&root.join("none"), &root.join("none/a/b")));
        let drop = |n: &str| {
            check_call(
                &ctx,
                "save_dropped_file",
                &json!({ "bytesBase64": "", "name": n }),
            )
        };
        assert_eq!(drop("shot.png"), Ok(()));
        for n in ["../x", "/etc/x", "a\\b", "..", "."] {
            assert!(drop(n).is_err(), "{n}");
        }
    }

    /// A Mobile saves photos only: an image name, and at most `MOBILE_DROP_MAX_BYTES`,
    /// bounded on the base64. (A Desktop's call is not checked here: `check` passes it.)
    #[test]
    fn mobile_save_dropped_file_limits() {
        let ctx = HostCtx::with_home(std::env::temp_dir(), std::env::temp_dir());
        let drop = |b64: &str, n: &str| {
            check_call(
                &ctx,
                "save_dropped_file",
                &json!({ "bytesBase64": b64, "name": n }),
            )
        };
        for n in ["photo.jpg", "photo.JPEG", "shot.png", "a b.Png"] {
            assert_eq!(drop("aGk=", n), Ok(()), "{n}");
        }
        for n in [
            "",
            "run.sh",
            "photo.jpg.sh",
            "photo",
            ".jpg",
            "x.gif",
            "x.jpg/",
        ] {
            let e = drop("aGk=", n).unwrap_err();
            assert!(e.starts_with(FORBIDDEN), "{n}: {e}");
        }
        // The largest base64 a 4 MiB file takes passes; anything longer does not.
        let max = "A".repeat(MOBILE_DROP_MAX_BASE64);
        assert_eq!(drop(&max, "photo.jpg"), Ok(()));
        assert!(MOBILE_DROP_MAX_BASE64 >= MOBILE_DROP_MAX_BYTES.div_ceil(3) * 4);
        let e = drop(&format!("{max}A"), "photo.jpg").unwrap_err();
        assert!(e.contains("size limit"), "{e}");
        assert!(drop("aGk=", "x.png").is_ok());
        assert!(check_call(&ctx, "save_dropped_file", &json!({ "name": "x.png" })).is_err());
        let desk = ClientMsg::Call {
            method: "save_dropped_file".into(),
            params: json!({ "bytesBase64": format!("{max}A"), "name": "run.sh" }),
        };
        assert_eq!(check(Role::Desktop, &ctx, &desk), Ok(()));
        assert!(check(Role::Mobile, &ctx, &desk).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn project_sessions_rule() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (cwd, codex_cwd) = (root.join("proj"), root.join("codex-only"));
        let (_h, ctx) = history(&cwd, &codex_cwd);
        let m = "get_project_sessions";
        let p = |c: &Path| json!({ "cwd": c });
        let both = |c: &Path| {
            check(Role::Mobile, &ctx, &call(m, p(c)))
                .and_then(|_| authorize_call(Role::Mobile, &ctx, m, &p(c)))
        };
        // Known from Claude history, and from Codex history only.
        assert_eq!(both(&cwd), Ok(()));
        assert_eq!(both(&codex_cwd), Ok(()));
        // Outside a known Project: the cheap check passes, the worker's refuses.
        let outside = root.join("outside");
        assert_eq!(check(Role::Mobile, &ctx, &call(m, p(&outside))), Ok(()));
        let e = authorize_call(Role::Mobile, &ctx, m, &p(&outside)).unwrap_err();
        assert!(
            e.starts_with(FORBIDDEN) && e.contains("known Project"),
            "{e}"
        );
        // No cwd, or an empty one: refused on the reader already.
        for bad in [json!({}), json!({ "cwd": "" }), json!({ "cwd": 5 })] {
            let e = check(Role::Mobile, &ctx, &call(m, bad)).unwrap_err();
            assert!(e.starts_with(FORBIDDEN), "{e}");
        }
        // A symlinked JSONL in the Claude Project directory refuses.
        let enc = encode_project_name(&cwd.to_string_lossy());
        let link = ctx
            .home()
            .unwrap()
            .join(".claude/projects")
            .join(&enc)
            .join("l.jsonl");
        fs::write(root.join("secret.jsonl"), "{}\n").unwrap();
        std::os::unix::fs::symlink(root.join("secret.jsonl"), &link).unwrap();
        assert!(authorize_call(Role::Mobile, &ctx, m, &p(&cwd))
            .unwrap_err()
            .starts_with(FORBIDDEN));
        // A Desktop, and every other call, have nothing to check on the worker.
        assert_eq!(authorize_call(Role::Desktop, &ctx, m, &p(&outside)), Ok(()));
        assert_eq!(
            authorize_call(Role::Mobile, &ctx, "list_project_session_ids", &p(&outside)),
            Ok(())
        );
        fs::remove_file(&link).unwrap();
        assert_eq!(both(&cwd), Ok(()));
    }

    #[cfg(unix)]
    fn call(method: &str, params: Value) -> ClientMsg {
        ClientMsg::Call {
            method: method.into(),
            params,
        }
    }

    #[test]
    fn mobile_term_update_only_renames_or_clears() {
        let ctx = HostCtx::with_home("/nonexistent-home", "/tmp");
        let upd = |session_id: Option<&str>, meta: Option<Value>| ClientMsg::TermUpdate {
            terminal: Uuid::new_v4(),
            session_id: session_id.map(String::from),
            meta: meta.map(|m| m.as_object().unwrap().clone()),
        };
        // Rename (the name is validated later, like a Desktop's) and clear.
        for v in [json!("Review queue"), json!("  "), Value::Null] {
            let m = upd(None, Some(json!({ "customTitle": v })));
            assert_eq!(check(Role::Mobile, &ctx, &m), Ok(()));
        }
        for m in [
            upd(None, None),
            upd(None, Some(json!({}))),
            upd(None, Some(json!({"title":"auto"}))),
            upd(None, Some(json!({"customTitle":"n", "title":"auto"}))),
            upd(None, Some(json!({"customTitle":"n", "other":null}))),
            upd(None, Some(json!({"customTitle":7}))),
            upd(None, Some(json!({"customTitle":["n"]}))),
            upd(Some("-cx"), Some(json!({"customTitle":"n"}))),
            upd(Some("-cx"), None),
        ] {
            assert_eq!(
                check(Role::Mobile, &ctx, &m),
                Err(forbidden("term.update")),
                "{m:?}"
            );
            assert_eq!(check(Role::Desktop, &ctx, &m), Ok(()));
        }
    }

    #[test]
    fn only_messages_about_a_terminal_wait_for_lookup() {
        let ctx = HostCtx::with_home("/nonexistent-home", "/tmp");
        let t = Uuid::new_v4();
        let upd = ClientMsg::TermUpdate {
            terminal: t,
            session_id: None,
            meta: None,
        };
        let join = ClientMsg::RingJoin {
            rosters: vec![],
            expect: None,
        };
        for m in [
            &upd,
            &ClientMsg::DaemonUpgrade,
            &ClientMsg::DaemonUpgradeSelected {
                version: "1.5.0".into(),
                build: xshell_protocol::build::BuildId {
                    commit: "85ee920a1b2c".into(),
                    dirty: None,
                    time: 7,
                },
                channel: None,
                desktop: None,
            },
            &ClientMsg::RingIdentity,
            &ClientMsg::RingCompanion {
                request: xshell_protocol::ring::companion::CompanionAdminRequest::Pending,
            },
            &join,
            &ClientMsg::DaemonUpdateInfo,
            &ClientMsg::DaemonStageBegin {
                version: "1.5.0".into(),
                build: xshell_protocol::build::BuildId {
                    commit: "85ee920a1b2c".into(),
                    dirty: None,
                    time: 7,
                },
                sha256: "00".repeat(32),
                length: 1,
                signature: None,
                artefact: None,
                channel: None,
            },
            &ClientMsg::DaemonStageChunk {
                stage: t,
                offset: 0,
                data: String::new(),
            },
            &ClientMsg::DaemonStageCommit { stage: t },
            &ClientMsg::DaemonStageAbort { stage: t },
            &ClientMsg::DaemonUpdateLatest {
                channel: None,
                machine: false,
            },
        ] {
            assert!(check(Role::Mobile, &ctx, m)
                .unwrap_err()
                .starts_with(FORBIDDEN));
            assert_eq!(check(Role::Desktop, &ctx, m), Ok(()));
        }
        assert_eq!(
            check(Role::Mobile, &ctx, &ClientMsg::TermClose { terminal: t }),
            Ok(())
        );
        // A Mobile's own push registration passes; the handler refuses everyone else.
        let reg = ClientMsg::PushRegister {
            blob: "xpb1.a.b".into(),
            seal_key: "k".into(),
            triggers: xshell_protocol::msg::PushTriggers {
                needs_you: true,
                finished: true,
                asks_access: false,
            },
        };
        for m in [&reg, &ClientMsg::PushUnregister] {
            assert_eq!(check(Role::Mobile, &ctx, m), Ok(()));
        }
        // Session streams are about a Terminal: judged in `listed` by the worker.
        for m in [
            ClientMsg::SessionSubscribe {
                terminal: t,
                limit: None,
            },
            ClientMsg::SessionPage {
                terminal: t,
                gen: 1,
                before: 0,
                limit: None,
            },
            ClientMsg::SessionUnsubscribe { terminal: t },
            // Answers too: a Mobile answers the agent Terminals it sees.
            ClientMsg::TermAnswer {
                terminal: t,
                prompt: 1,
                option: 0,
            },
            // Replies too, and asking after them or taking them back.
            ClientMsg::TermSubmit {
                handled_completion_id: None,
                terminal: t,
                reply: t,
                text: "fix it".into(),
                files: vec![],
            },
            ClientMsg::TermSubmitStatus {
                terminal: t,
                replies: vec![t],
            },
            ClientMsg::TermSubmitCancel {
                terminal: t,
                reply: t,
            },
            // Rights changes too (ADR-0023, xshell-mobile#4): judged in `rights_mobile`.
            ClientMsg::TermRights {
                terminal: t,
                change: xshell_protocol::agent_control::RightsChange::Control { on: true },
            },
        ] {
            assert_eq!(check(Role::Mobile, &ctx, &m), Ok(()));
        }
        // The agent surface stays this Host's own.
        let op = ClientMsg::AgentOp {
            caller: None,
            op: xshell_protocol::agent_control::AgentOp::Whoami,
        };
        assert!(check(Role::Mobile, &ctx, &op)
            .unwrap_err()
            .starts_with(FORBIDDEN));
    }

    pub(crate) fn daemon(dir: &Path) -> Arc<Daemon> {
        daemon_gated(dir, Box::new(crate::server::reply_gate::UnixGate))
    }

    /// [`daemon`] with the platform gate of replies `gate`.
    pub(crate) fn daemon_gated(
        dir: &Path,
        gate: Box<dyn crate::server::reply_gate::ReplyGate>,
    ) -> Arc<Daemon> {
        let paths = crate::paths::resolve(dir, None, None);
        let ownership =
            match crate::server::ring::ownership::StoreOwnershipLease::acquire(&paths.ring_dir)
                .unwrap()
            {
                crate::server::ring::ownership::StoreOwnership::Acquired(lease) => lease,
                crate::server::ring::ownership::StoreOwnership::Busy => {
                    panic!("test Store already owned")
                }
            };
        Arc::new(Daemon {
            agent_ops: Default::default(),
            peers: Default::default(),
            peer_budget: Default::default(),
            attribution: crate::server::attribution::Attribution::load(None),
            mobile_list: Default::default(),
            cfg: Config::new(dir.into(), paths),
            ctx: Arc::new(HostCtx::with_home(dir, dir)),
            drops: crate::server::drops::Drops::new(std::time::Duration::from_secs(600)),
            reply_gate: gate,
            replies: crate::server::replies::Replies::new(crate::server::replies::Bounds {
                wait: std::time::Duration::from_secs(60),
                idle: std::time::Duration::from_secs(20),
                settle: std::time::Duration::from_millis(150),
            }),
            reply_fence: std::sync::RwLock::new(false),
            reply_pauses: Default::default(),
            reply_watches: Default::default(),
            reg: Mutex::new(Registry::default()),
            exiting: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            exit: Mutex::new(None),
            exit_cv: Condvar::new(),
            lock_file: Mutex::new(None),
            owner_file: Mutex::new(None),
            store_admission: crate::server::ring::ownership::StoreAdmission::new(ownership),
            #[cfg(any(unix, windows))]
            companion: Mutex::new(None),
            next_conn: AtomicU64::new(1),
            hooks: None,
            browser: None,
            surface: None,
            next_run: AtomicU64::new(1),
            escalations: Default::default(),
            ring: crate::server::ring::Ring::new(
                dir.join("ring"),
                std::time::Duration::from_secs(1),
                Default::default(),
                std::time::Duration::from_secs(60),
            ),
            push: Arc::new(crate::server::push::Push::new(
                dir.join("ring"),
                crate::server::push::PushConfig {
                    window: std::time::Duration::from_secs(10),
                    timeout: std::time::Duration::from_secs(20),
                    retry: std::time::Duration::from_secs(2),
                    hooks: Default::default(),
                },
            )),
            last_lines: crate::server::last_line::LastLines::new(std::time::Duration::from_secs(1)),
            prompts: crate::server::prompts::Prompts::new(
                std::time::Duration::from_millis(150),
                std::time::Duration::from_millis(1500),
            ),
            saves: Mutex::new(super::super::registry::SaveStatus::default()),
            snap_seq: AtomicU64::new(0),
            session_streams: crate::server::session_stream::SessionStreams::new(
                std::time::Duration::from_secs(1),
                8,
                16,
                256,
            ),
            staging: Default::default(),
            restore_failures: Default::default(),
            session_settings: Mutex::new(super::super::session_settings::SessionSettings::new(
                256,
                128 * 1024,
            )),
            desktop: Default::default(),
            owner_updates: Default::default(),
        })
    }

    fn refusal(reg: &Registry, role: Role, id: &Uuid) -> String {
        listed(reg, role, id).err().expect("refused")
    }

    /// A listed Terminal without a process, carrying `spec`.
    fn insert(d: &Arc<Daemon>, id: Uuid, spec: LaunchSpec) -> Arc<Terminal> {
        let t = terminal::unresolved(
            d,
            PersistedTerminal {
                rights: Default::default(),
                terminal: id,
                spec,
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

    #[cfg(unix)]
    #[test]
    fn custom_title_frozen_registry_refuses_protocol_updates_without_mutation() {
        use std::io::Write;
        use xshell_protocol::frame::{read_frame, Frame, MAX_FRAME_LEN};
        use xshell_protocol::msg::{decode_server, encode_msg, Hello, ServerMsg};
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let id = Uuid::new_v4();
        let t = insert(&d, id, raw_shell("/"));
        let old = json!({"customTitle":"kept", "title":"automatic"})
            .as_object()
            .unwrap()
            .clone();
        t.set_record(t.spec(), old.clone());
        {
            let mut reg = d.reg.lock().unwrap();
            d.try_persist(&reg).unwrap();
            reg.frozen = true;
        }
        let bytes = std::fs::read(&d.cfg.paths.state).unwrap();
        let (mut client, server) = crate::server::transport::pair().unwrap();
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let d2 = d.clone();
        let thread = std::thread::spawn(move || {
            crate::server::conn::handle(
                d2,
                server,
                1,
                Role::Desktop,
                None,
                crate::server::conn::Ingress::InProcess,
            )
        });
        let read = |client: &mut crate::server::transport::Stream| {
            let Frame::Json(j) = read_frame(client, MAX_FRAME_LEN).unwrap().unwrap() else {
                panic!("expected JSON")
            };
            decode_server(&j).unwrap()
        };
        client
            .write_all(
                &encode_msg(
                    &ClientMsg::Hello(Hello {
                        protocol: xshell_protocol::PROTOCOL,
                        version: "test".into(),
                        capabilities: vec![],
                        build: None,
                        desktop: None,
                    }),
                    None,
                )
                .unwrap(),
            )
            .unwrap();
        assert!(matches!(read(&mut client), ServerMsg::Hello(_)));
        assert!(matches!(read(&mut client), ServerMsg::Terminals { .. }));
        for value in [json!("new"), Value::Null, json!("kept")] {
            let msg = ClientMsg::TermUpdate {
                terminal: id,
                session_id: None,
                meta: Some(json!({"customTitle":value}).as_object().unwrap().clone()),
            };
            client
                .write_all(&encode_msg(&msg, Some(1)).unwrap())
                .unwrap();
            let ServerMsg::Res(r) = read(&mut client) else {
                panic!("a refusal must not broadcast")
            };
            assert_eq!(
                r.outcome.into_result(),
                Err("xshelld is upgrading or shutting down".into())
            );
            assert_eq!(t.info().meta, old);
            assert_eq!(std::fs::read(&d.cfg.paths.state).unwrap(), bytes);
        }
        drop(client);
        thread.join().unwrap();
    }

    #[test]
    fn absent_target_then_shell_created() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let id = Uuid::new_v4();
        let e = refusal(&d.reg.lock().unwrap(), Role::Mobile, &id);
        assert_eq!(e, format!("unknown terminal {id}"));
        insert(&d, id, raw_shell("/"));
        let reg = d.reg.lock().unwrap();
        assert!(refusal(&reg, Role::Mobile, &id).starts_with(FORBIDDEN));
        assert!(listed(&reg, Role::Desktop, &id).is_ok());
    }

    #[test]
    fn uuid_reuse_is_checked_on_the_new_instance() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let id = Uuid::new_v4();
        let a = insert(&d, id, agent("/"));
        {
            let reg = d.reg.lock().unwrap();
            let got = listed(&reg, Role::Mobile, &id).unwrap();
            assert!(Arc::ptr_eq(got, &a));
        }
        // Closed and reopened (or replaced) under the same UUID as a shell.
        insert(&d, id, raw_shell("/"));
        {
            let reg = d.reg.lock().unwrap();
            assert!(refusal(&reg, Role::Mobile, &id).starts_with(FORBIDDEN));
        }
        // And the other way round: the agent that replaces it is reachable again.
        let b = insert(&d, id, agent("/"));
        let reg = d.reg.lock().unwrap();
        assert!(Arc::ptr_eq(listed(&reg, Role::Mobile, &id).unwrap(), &b));
    }

    #[test]
    fn relaunch_rechecks_the_current_spec() {
        assert_eq!(check_relaunch(Role::Mobile, &agent("/")), Ok(()));
        let bad_sid = LaunchSpec {
            session_id: Some("-cx".into()),
            ..agent("/")
        };
        assert!(check_relaunch(Role::Mobile, &bad_sid).is_err());
        assert_eq!(check_relaunch(Role::Desktop, &bad_sid), Ok(()));
        let prefixed = LaunchSpec {
            launch_prefix: Some(vec!["env".into()]),
            ..agent("/")
        };
        assert!(check_relaunch(Role::Mobile, &prefixed).is_err());
    }
}
