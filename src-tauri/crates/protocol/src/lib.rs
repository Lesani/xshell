//! The Desktop ↔ Daemon protocol: framing, messages, version negotiation and request
//! correlation. Sans-IO apart from the blocking `read_frame`/`write_frame` helpers, so any
//! runtime can drive it. With the `ring` feature (on by default) also the [`ring`] module: device
//! keys, the Roster and the Relay protocol; `relay-client` adds the Relay client.

pub mod agent_control;
pub mod backoff;
pub mod build;
pub mod correlate;
pub mod diag;
pub mod frame;
pub mod launch;
pub mod link;
pub mod msg;
pub mod negotiate;
#[cfg(feature = "ring")]
pub mod pairing_access;
pub mod peer;
#[cfg(feature = "ring")]
pub mod ring;
pub mod ring_admin;
pub mod startup_params;
pub mod terminal_input;
pub mod terminal_meta;

pub use launch::LaunchSpec;
use msg::ProtocolRange;

/// Support window (PRD, Lesani/xshell#1): a Mobile release speaks every protocol version that
/// any Desktop release from the last 12 months could install. The Mobile pins this crate, so
/// raising `PROTOCOL_MIN` (or narrowing the range in any other way) drops older Daemons for the
/// Mobile too: before doing so, check the protocol ranges of the Desktop releases from the last
/// 12 months.
pub const PROTOCOL_MIN: u32 = 1;
pub const PROTOCOL_MAX: u32 = 1;
pub const PROTOCOL: ProtocolRange = ProtocolRange {
    min: PROTOCOL_MIN,
    max: PROTOCOL_MAX,
};
/// Feature gates advertised in `hello` (additive; peers ignore unknown entries). Each is
/// documented at its constant in [`cap`].
pub const CAPABILITIES: &[&str] = &[
    cap::CALL,
    cap::TERM,
    cap::TERM_CUSTOM_TITLE,
    cap::TERM_CUSTOM_TITLE_MOBILE,
    cap::TERM_COMPLETION_ATTENTION,
    cap::TERM_ATTENDED,
    cap::TERM_OPEN_URL,
    cap::TERM_SIZE_DESKTOP,
    cap::TERM_REPLY,
    cap::DAEMON_UPGRADE,
    cap::DAEMON_UPGRADE_SELECTED,
    cap::DAEMON_DESKTOP_OWNED,
    cap::DAEMON_STAGE,
    cap::DAEMON_UPDATE_LATEST,
    cap::DAEMON_UPDATE_CHANNEL,
    cap::DAEMON_UPDATE_MACHINE,
    cap::TERM_RELAUNCH,
    cap::LAUNCH_PREFIX,
    cap::AGENT_STATUS,
    cap::AGENT_LAST_LINE,
    cap::RING,
    cap::RING_CJOIN,
    cap::PUSH,
    cap::SESSION_STREAM,
    cap::TERM_MOBILE,
    cap::AGENT_PROMPT,
    cap::TERM_FIRST_MESSAGE,
    cap::PROJECT_SESSIONS,
    cap::TERM_OPEN_EXISTING,
    cap::FILE_TRANSFER,
    cap::TERM_SUBMIT,
    #[cfg(unix)]
    cap::TERM_SUBMIT_FILES,
    cap::AGENT_CONTROL,
    cap::AGENT_PEER,
    cap::TERM_RIGHTS_READ,
    cap::TERM_CONTROL_DEBT,
    cap::RING_ADMIN,
    cap::TERM_RIGHTS_MOBILE,
];

/// The names in [`CAPABILITIES`], so peers gate on a constant instead of a string literal.
pub mod cap {
    /// `call` requests.
    pub const CALL: &str = "call";
    /// Terminal requests (`term.*`).
    pub const TERM: &str = "term";
    /// Exact transient completion tokens, optional input metadata and `term.input-handled`.
    pub const TERM_COMPLETION_ATTENTION: &str = "term.completion-attention";
    /// `term.attended`: a Desktop reports the Terminals a person is attending on it, as a
    /// lease ([`crate::msg::ClientMsg::TermAttended`]). The Daemon sends no push for a
    /// Terminal while such a lease runs. Without the capability nothing is sent and every
    /// Agent Status change pushes as before.
    pub const TERM_ATTENDED: &str = "term.attended";
    /// `term.open-url` both ways (#129): a program in a Terminal asks, through the Daemon's
    /// `BROWSER` helper on the local socket ([`crate::msg::ClientMsg::TermOpenUrl`]), to open
    /// a link, and the Daemon sends it ([`crate::msg::ServerMsg::TermOpenUrl`]) to the one
    /// Desktop connection attending that Terminal ([`TERM_ATTENDED`]) whose hello lists this
    /// capability. That Desktop opens it with its own opener. Only links that pass
    /// [`crate::link::checked_url`] travel, and the Desktop checks again. Never sent to a
    /// Mobile; without the capability on either side nothing is sent.
    pub const TERM_OPEN_URL: &str = "term.open-url";
    /// `term.size` for Desktops (Lesani/xshell#128). A Desktop that lists it in its `hello`
    /// gets a `term.size` notice ([`crate::msg::ServerMsg::TermSize`]) whenever the PTY size
    /// of a Terminal it is attached to changes, like a Mobile ([`TERM_MOBILE`]); the attach
    /// `res` (`{exitCode, cols, rows}`) gives the size at attach. A Daemon lists it when it
    /// sends them. The Desktop then shows a Terminal sized by another connection at that
    /// size, scaled to fit, instead of reflowing it. Without it on both sides: no notices,
    /// and a Desktop treats the PTY size as unknown.
    pub const TERM_SIZE_DESKTOP: &str = "term.size.desktop";
    /// `term.reply` ([`crate::msg::ClientMsg::TermReply`]): what a terminal emulator answers
    /// by itself (a cursor-position report, device attributes) is handled like `term.input`,
    /// Permission Prompts included, but never takes the Terminal's size, so a Desktop that
    /// only shows a Terminal never takes it from the one in use. Without it a Desktop sends
    /// those bytes as `term.input`.
    pub const TERM_REPLY: &str = "term.reply";
    /// Durable custom-name updates and clears through `term.update` (computer Desktop only).
    /// See [`crate::terminal_meta`] for validation. Success confirms the native atomic-state
    /// save: synced file and atomic replacement, plus parent-directory sync on Unix.
    /// An installed but unconfirmed save returns [`crate::CUSTOM_TITLE_NOT_DURABLE`].
    pub const TERM_CUSTOM_TITLE: &str = "term.custom-title";
    /// A Mobile may rename a Terminal it sees: `term.update` with no session id and `meta`
    /// holding only `customTitle` (string or null), see
    /// [`crate::terminal_meta::is_mobile_custom_title_update`]. Validation, durable save,
    /// errors and the resulting `terminals` broadcast are those of [`TERM_CUSTOM_TITLE`]. Any
    /// other `term.update` from a Mobile, and one for a Terminal it does not see, is refused.
    pub const TERM_CUSTOM_TITLE_MOBILE: &str = "term.custom-title.mobile";
    /// `daemon.upgrade` (Desktop only).
    pub const DAEMON_UPGRADE: &str = "daemon.upgrade";
    pub const DAEMON_UPGRADE_SELECTED: &str = "daemon.upgrade-selected";
    /// Positive lifecycle ownership, not a blanket update prohibition: a Windows owner
    /// may also support `DAEMON_UPGRADE_SELECTED`. Absence leaves ownership unknown.
    pub const DAEMON_DESKTOP_OWNED: &str = "daemon.desktop-owned";
    /// Update over the link (Desktop only): `daemon.update-info`, `daemon.stage-*` and, on
    /// this Daemon, `daemon.upgrade-selected` that re-executes the Daemon into the selected
    /// build in place (same process), with a trial that rolls back to the previous build when
    /// the new one does not come up. Offered by an always-on Linux Daemon only.
    pub const DAEMON_STAGE: &str = "daemon.stage";
    /// `daemon.update-latest` (Desktop only): the Daemon downloads the latest xshell release
    /// for its own machine type from the release server, verifies it and installs it like a
    /// `daemon.stage-commit`; a `daemon.upgrade-selected` follows. Offered exactly where
    /// [`DAEMON_STAGE`] is.
    pub const DAEMON_UPDATE_LATEST: &str = "daemon.update-latest";
    /// Signed updates and Release Channels (ADR-0022): `daemon.update-latest` takes a
    /// `channel` and installs only builds whose signature verifies with the built-in key;
    /// `daemon.stage-begin` must carry the build's `signature`. A Desktop offers a Host with
    /// it the newest build of the channel the Desktop follows, a Host without it the stable
    /// release only (and sends no channel). Offered exactly where [`DAEMON_STAGE`] is.
    pub const DAEMON_UPDATE_CHANNEL: &str = "daemon.update-channel";
    /// Machine update (Lesani/xshell#136, Linux): the Daemon also replaces the Desktop
    /// AppImage installed beside it. `daemon.desktop-register` (the machine's own Desktop, over
    /// the local socket only), `daemon.update-latest` with `machine`, `daemon.stage-begin` with
    /// `artefact: "desktop"`, `daemon.upgrade-selected` with `desktop`/`channel`,
    /// `daemon.desktop-apply`, `Hello.desktop`, and the notices `daemon.desktop` and
    /// `desktop.restart`. Offered exactly where [`DAEMON_STAGE`] is; a Desktop lists it when it
    /// understands those notices.
    ///
    /// Windows (Lesani/xshell#137): a GUI-bound Daemon its owning Desktop started with
    /// `--owner-updates` offers it with `daemon.desktop-owned` and `daemon.update-channel`
    /// but without `daemon.stage`: the machine is updated by that Desktop's installer. A
    /// requester listing this capability sends `daemon.update-latest` (answered with an
    /// `owner` [`crate::msg::UpdateLatest`]), or stages artefact `windows-installer`, then
    /// `daemon.update-commit`; the Daemon hands each step to its owner (`desktop.update`,
    /// `desktop.update-commit`, answered by `desktop.update-result`). `Hello.desktop` is the
    /// installed app version (the Daemon's own there).
    pub const DAEMON_UPDATE_MACHINE: &str = "daemon.update-machine";
    /// `term.relaunch`.
    pub const TERM_RELAUNCH: &str = "term.relaunch";
    /// Launch prefixes in `term.open`.
    pub const LAUNCH_PREFIX: &str = "launch.prefix";
    /// `TerminalInfo.agentStatus`.
    pub const AGENT_STATUS: &str = "agent.status";
    /// `TerminalInfo.lastLine`: the newest text message of an agent Terminal's session.
    pub const AGENT_LAST_LINE: &str = "agent.last-line";
    /// Ring identity and join (Desktop only).
    pub const RING: &str = "ring";
    /// `ring.join` takes `expect` (a conditional join).
    pub const RING_CJOIN: &str = "ring.cjoin";
    /// `push.register` and `push.unregister` (from a Mobile).
    pub const PUSH: &str = "push";
    /// `session.subscribe`, `session.page`, `session.unsubscribe` and `session.append`: an
    /// agent Terminal's conversation for the Chat View.
    pub const SESSION_STREAM: &str = "session.stream";
    /// The Mobile's Terminal View: a Mobile's `term.resize` records its size without applying
    /// it, and its `term.input` claims it; `term.size` notices to attached Mobiles; output to a
    /// Mobile paced (at most one frame per Terminal per second, ten per second for three
    /// seconds after its input); the attach `res` carries `{exitCode, cols, rows}`; a Mobile's
    /// attach nudges only when nobody else is attached; a Mobile's replay is a shorter tail;
    /// the size goes back to the last Desktop that held it when an owning Mobile leaves.
    pub const TERM_MOBILE: &str = "term.mobile";
    /// Permission Prompt buttons: `TerminalInfo.permissionPrompt`, the prompt an agent
    /// Terminal shows, read from a screen model of its output; and `term.answer`, which answers
    /// it. The Daemon types the option's key (its index digit) into the Terminal without taking
    /// the Terminal's size. Input that may answer the prompt (anything but focus reports,
    /// cursor-position replies and cursor keys) makes it stale first: an answer to a prompt
    /// someone answered or typed at is refused with `already answered`.
    pub const AGENT_PROMPT: &str = "agent.prompt";
    /// `term.open` takes `firstMessage`: a new Claude Code or Codex chat starts with that
    /// prompt. On Windows the agent then starts without `cmd.exe` (an `.exe` or an npm package),
    /// and an open is refused when it cannot.
    pub const TERM_FIRST_MESSAGE: &str = "term.first-message";
    /// `call get_project_sessions`: one Project's Claude Code and Codex sessions, newest
    /// first, paged (`msg::PastSessionsPage`).
    pub const PROJECT_SESSIONS: &str = "project.sessions";
    /// A Host runs an agent session in at most one live Terminal. A `term.open` that resumes
    /// a session (`LaunchSpec::agent_session`) a listed Terminal runs, is relaunching or
    /// holds unresolved never starts a second agent: with `adoptExisting` it answers that
    /// Terminal (`msg::OpenReply` with `existed: true`), otherwise it is refused with
    /// `msg::SESSION_OPEN`; while that Terminal is closing it is refused with the retryable
    /// `msg::SESSION_CLOSING`. The lookup and the start are one step under the Daemon's lock.
    pub const TERM_OPEN_EXISTING: &str = "term.open-existing";
    /// `term.submit`: a reply from the Chat View, held in the Terminal's reply queue and
    /// typed into the agent's chat composer as one bracketed paste and Enter once a settled
    /// screen shows the composer, never taking the Terminal's size; refused while the agent
    /// needs you, returned when it starts to while the reply waits
    /// (`msg::ClientMsg::TermSubmit`). With it come `term.submit-status`,
    /// `term.submit-cancel` and the `term.submit-state` event (Lesani/xshell#106); there is
    /// no capability of their own: a Daemon that offers `term.submit` queues. Windows Hosts
    /// offer it from build 22631 on (`xshelld::server::SUBMIT_MIN_BUILD`) and take replies
    /// for Claude Code only: any other agent's Terminal refuses them with
    /// `msg::SUBMIT_NO_VT_INPUT` (Lesani/xshell#40).
    pub const TERM_SUBMIT: &str = "term.submit";
    /// `term.submit` takes `files`: photos a Mobile saved with `save_dropped_file` (at most
    /// `msg::MOBILE_DROP_MAX_BYTES`, an image name), typed as their paths before the reply's
    /// text, each its own bracketed paste; the text may then be blank. The drop directory is
    /// private to the Daemon's user and swept of files older than three days. Unix Hosts
    /// only (files with replies are not measured on Windows).
    #[cfg(unix)]
    pub const TERM_SUBMIT_FILES: &str = "term.submit-files";
    /// Not offered: the SSH bridge (`xshelld connect`) adds it to the hello it relays, so
    /// the Daemon knows the connection comes through the bridge whatever the bridge's file
    /// is called (ADR-0023, review F6). Such a connection is never the agent surface.
    pub const LINK_BRIDGED: &str = "link.bridged";
    /// The agent surface (ADR-0023): `agent.op` from `xshelld ctl` and `xshelld mcp` on the
    /// local socket, rights per Terminal (`TerminalInfo.rights`) and a Desktop's
    /// `term.rights`.
    pub const AGENT_CONTROL: &str = "agent.control";
    /// A Mobile may change rights with `term.rights` (ADR-0023, xshell-mobile#4): every
    /// `change` a Desktop may send, on the Terminals it is shown. The Daemon records the
    /// grantor as `{"kind":"mobile"}`; the biometric confirmation is the app's alone.
    pub const TERM_RIGHTS_MOBILE: &str = "term.rights.mobile";
    /// Listed in a Mobile's hello: the app reads the push status `asks-access`, so its
    /// `push.register` may turn on `triggers.asksAccess`. Never in a Daemon's hello.
    pub const PUSH_ASKS_ACCESS: &str = "push.asks-access";
    /// Listed in the hello of an agent-surface client (`xshelld ctl`, `xshelld mcp`), never
    /// in a Daemon's: the connection carries `agent.op` only, and is sent nothing else.
    pub const AGENT_SURFACE: &str = "agent.surface";
    /// Daemons meet as Peers (ADR-0023, slice 5): in the hello of every Daemon that serves a
    /// Peer connection (`peer.op`, `peer.forget`, `peer.links`) and takes `ring.control`,
    /// and in the hello of the Peer client a Daemon sends over a session it opened to
    /// another Daemon. A Daemon whose hello lacks it needs an update (`host_needs_update`).
    pub const AGENT_PEER: &str = "agent.peer";
    /// `term.rights.read`: one Terminal's rights as the Daemon holds them now, read under
    /// its registry lock (slice 5, for a person's client to verify its writes): a Desktop
    /// for any Terminal, a Mobile for the Terminals it sees (without requests).
    pub const TERM_RIGHTS_READ: &str = "term.rights.read";
    /// Control removals owed by the holder's Host (slice 5, final review): the
    /// `heldControl` of a Desktop's `term.rights.read`, `term.control.removed` and
    /// `term.control.sent`.
    pub const TERM_CONTROL_DEBT: &str = "term.control.debt";
    /// Ring administration by agents (slice 6, #178): a Daemon that lists it serves the
    /// `ring-*` operations of the agent surface and asks a local Desktop that lists it
    /// (`desktop.ring-admin`, [`crate::ring_admin`]); such a Desktop answers
    /// (`desktop.ring-admin-result`).
    pub const RING_ADMIN: &str = "ring.admin";
    /// The file-transfer `call` methods: `file_stat`, `file_read`, `make_dir` and
    /// `upload_begin`/`upload_chunk`/`upload_commit`/`upload_abort` (Desktop only).
    pub const FILE_TRANSFER: &str = "file.transfer";
}

/// `xshelld connect`'s exit code when the Daemon on that machine is run by xshell there (it
/// is GUI-bound, ADR-0005) and xshell is closed: nothing was started.
pub const NOT_RUNNING_EXIT: i32 = 4;

/// A custom-name snapshot was installed but its durability could not be confirmed.
/// Observed memory follows the installed file; explicit equal-value retries must save again.
pub const CUSTOM_TITLE_NOT_DURABLE: &str = "custom_title_not_durable:";

/// Prefix of a `term.open` error after which the Terminal may still be running: the Daemon
/// could not save it, ended it, and could not confirm in time that its processes are gone.
/// Every other `term.open` error is a refusal (no Terminal exists).
pub const OPEN_INDETERMINATE: &str = "open-indeterminate:";
/// What `connect` prints after `xshelld: ` with [`NOT_RUNNING_EXIT`]. It avoids the phrases
/// ssh failures are recognized by ("No such file", "Connection refused").
pub const NOT_RUNNING_MESSAGE: &str =
    "xshell is not running here; terminals are reachable only while xshell is open";

/// The unchanged ordinary-upgrade refusal from a Desktop-owned Daemon, including legacy
/// peers. Exact equality permits diagnosis without interpreting arbitrary remote errors.
pub const DESKTOP_OWNED_UPGRADE_REFUSED: &str =
    "xshell on this machine runs these terminals; update xshell there instead";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_admin_cap_listed() {
        assert!(CAPABILITIES.contains(&cap::RING_ADMIN));
        assert_eq!(cap::RING_ADMIN, "ring.admin");
    }

    #[test]
    fn capabilities_include_term_open_url() {
        assert!(CAPABILITIES.contains(&cap::TERM_OPEN_URL));
        assert_eq!(cap::TERM_OPEN_URL, "term.open-url");
    }

    #[test]
    fn capabilities_include_term_custom_title() {
        assert!(CAPABILITIES.contains(&cap::TERM_CUSTOM_TITLE));
        assert!(CAPABILITIES.contains(&"term.custom-title.mobile"));
    }

    #[test]
    fn capabilities_include_daemon_stage() {
        assert!(CAPABILITIES.contains(&cap::DAEMON_STAGE));
        assert_eq!(cap::DAEMON_STAGE, "daemon.stage");
    }

    #[test]
    fn capabilities_include_daemon_update_latest() {
        assert!(CAPABILITIES.contains(&cap::DAEMON_UPDATE_LATEST));
        assert_eq!(cap::DAEMON_UPDATE_LATEST, "daemon.update-latest");
    }

    #[test]
    fn capabilities_include_daemon_update_channel() {
        assert!(CAPABILITIES.contains(&cap::DAEMON_UPDATE_CHANNEL));
        assert_eq!(cap::DAEMON_UPDATE_CHANNEL, "daemon.update-channel");
    }

    #[test]
    fn capabilities_include_daemon_update_machine() {
        assert!(CAPABILITIES.contains(&cap::DAEMON_UPDATE_MACHINE));
        assert_eq!(cap::DAEMON_UPDATE_MACHINE, "daemon.update-machine");
    }

    #[test]
    fn capabilities_include_term_relaunch() {
        assert!(CAPABILITIES.contains(&"term.relaunch"));
    }

    #[test]
    fn capabilities_include_agent_status() {
        assert!(CAPABILITIES.contains(&"agent.status"));
    }

    #[test]
    fn capabilities_include_agent_last_line() {
        assert!(CAPABILITIES.contains(&"agent.last-line"));
    }

    #[test]
    fn capabilities_include_ring() {
        assert!(CAPABILITIES.contains(&"ring"));
        assert!(CAPABILITIES.contains(&"ring.cjoin"));
    }

    #[test]
    fn capabilities_include_push() {
        assert!(CAPABILITIES.contains(&"push"));
    }

    #[test]
    fn capabilities_include_session_stream() {
        assert!(CAPABILITIES.contains(&"session.stream"));
    }

    #[test]
    fn capabilities_include_term_mobile() {
        assert!(CAPABILITIES.contains(&"term.mobile"));
    }

    #[test]
    fn capabilities_include_term_first_message() {
        assert!(CAPABILITIES.contains(&"term.first-message"));
    }

    #[test]
    fn capabilities_include_term_open_existing() {
        assert!(CAPABILITIES.contains(&"term.open-existing"));
        assert_eq!(cap::TERM_OPEN_EXISTING, "term.open-existing");
    }

    #[test]
    fn capabilities_include_project_sessions() {
        assert!(CAPABILITIES.contains(&"project.sessions"));
        assert_eq!(cap::PROJECT_SESSIONS, "project.sessions");
    }

    #[test]
    fn capabilities_include_agent_prompt() {
        assert!(CAPABILITIES.contains(&"agent.prompt"));
        assert_eq!(cap::AGENT_PROMPT, "agent.prompt");
    }

    /// Every platform lists `term.submit` (a Windows Daemon offers it by build, W1); files
    /// with replies stay Unix-only.
    #[test]
    fn capabilities_include_term_submit() {
        assert!(CAPABILITIES.contains(&"term.submit"));
        assert_eq!(cap::TERM_SUBMIT, "term.submit");
    }

    #[cfg(windows)]
    #[test]
    fn capabilities_exclude_term_submit_files_on_windows() {
        assert!(!CAPABILITIES.contains(&"term.submit-files"));
    }

    #[cfg(unix)]
    #[test]
    fn capabilities_include_term_submit_files() {
        assert!(CAPABILITIES.contains(&"term.submit-files"));
        assert_eq!(cap::TERM_SUBMIT_FILES, "term.submit-files");
    }

    #[test]
    fn capabilities_include_launch_prefix() {
        assert!(CAPABILITIES.contains(&"launch.prefix"));
    }
}
