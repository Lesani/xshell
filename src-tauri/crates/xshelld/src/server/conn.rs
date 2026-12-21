//! One connection: handshake, then a read loop that applies each message its [`Role`] allows.
//! Every handler is non-blocking (PTY writes go through input threads, calls get their own
//! thread). Losing a connection detaches it everywhere and ends nothing.

use super::agent;
use super::calls::spawn_call;
use super::outbox::{writer_loop, Outbox, PaceCfg};
use super::prompt_cell::InputCarry;
use super::registry::SaveError;
use super::registry::{frame, now_ms, Daemon, Registry};
use super::relaunch;
use super::replies;
use super::role::{self, Role};
use super::terminal::{self, SessionHold, Terminal};
use super::transport::Stream;
use super::{ConnId, ExitReason, TestPoint};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::BufReader;
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;
use xshell_protocol::frame::{read_frame, Frame, MAX_FRAME_LEN};
use xshell_protocol::msg::{
    decode_inbound, encode_res, submit_reply, ClientMsg, DecodeError, Hello, Inbound, OpenReply,
    OpenSpec, ReplyState, ReplyStatusEntry, ServerMsg, SubmitAccepted, SESSION_CLOSING,
    SESSION_OPEN, SUBMIT_STATUS_MAX, SUBMIT_STATUS_TOO_MANY, SUBMIT_UNSUPPORTED,
};
use xshell_protocol::negotiate::negotiate;
use xshell_protocol::ring::Member;
use xshell_protocol::{CAPABILITIES, OPEN_INDETERMINATE};

/// The answer to `daemon.upgrade` on a GUI-bound Daemon. A remote Desktop shows it.
use xshell_protocol::DESKTOP_OWNED_UPGRADE_REFUSED as UPGRADE_REFUSED;

pub(crate) fn reply(ob: &Outbox, id: Option<u64>, r: Result<Value, String>) {
    if let Some(id) = id {
        ob.push_control(Arc::from(encode_res(id, r)));
    }
}

/// Whether this Daemon takes an update over its link (a staged build and a restart into it):
/// an always-on Linux Daemon updates itself in place (S4); a GUI-bound Windows one is
/// restarted into the selected build by its owning Desktop, when that Desktop says it can
/// (`--supports-selected-restart`, #102; rjw.9 D2). Nowhere else.
fn updates_over_link(cfg: &super::Config) -> bool {
    (cfg!(windows) && cfg.gui_bound.is_some() && cfg.supports_selected_restart && !owner_mode(cfg))
        || (cfg!(target_os = "linux") && cfg.gui_bound.is_none())
}

/// Slice 5: this GUI-bound Daemon's owning Desktop updates the machine itself
/// (`--owner-updates`, Windows): owner updates instead of staging and selected restart.
/// Not on the CLI elsewhere; in-process tests set it on any platform.
pub(super) fn owner_mode(cfg: &super::Config) -> bool {
    cfg.owner_updates && cfg.gui_bound.is_some()
}

/// Whether `hello` offers capability `c`: not hidden by a test, and Chat View replies
/// (with files) only where this Host takes them.
pub(super) fn offered(cfg: &super::Config, c: &str) -> bool {
    let off = match c {
        "daemon.upgrade-selected" | xshell_protocol::cap::DAEMON_STAGE => !updates_over_link(cfg),
        xshell_protocol::cap::DAEMON_DESKTOP_OWNED => cfg.gui_bound.is_none(),
        // Offered exactly where staging is: hiding `daemon.stage` hides both.
        xshell_protocol::cap::DAEMON_UPDATE_LATEST => {
            !offered(cfg, xshell_protocol::cap::DAEMON_STAGE)
        }
        // Slice 5: an owner-update Daemon takes a channel too.
        xshell_protocol::cap::DAEMON_UPDATE_CHANNEL => {
            !offered(cfg, xshell_protocol::cap::DAEMON_STAGE) && !owner_mode(cfg)
        }
        // Slice 4: where staging is, on Linux only (the AppImage), and only for a target a
        // Desktop build exists for (amendment 18: x86_64 today); slice 5: a Daemon whose
        // owning Desktop updates the machine.
        xshell_protocol::cap::DAEMON_UPDATE_MACHINE => {
            (!cfg!(target_os = "linux")
                || xshell_release::desktop_platform_keys(std::env::consts::ARCH).is_empty()
                || !offered(cfg, xshell_protocol::cap::DAEMON_STAGE))
                && !owner_mode(cfg)
        }
        "term.submit" => !cfg.submit,
        "term.submit-files" => !cfg.submit || !cfg.submit_files,
        // A Mobile rename is a custom-name update: never without the base capability.
        "term.custom-title.mobile" => !offered(cfg, xshell_protocol::cap::TERM_CUSTOM_TITLE),
        // A Mobile's rights change is a rights change: never without the base capability.
        xshell_protocol::cap::TERM_RIGHTS_MOBILE => {
            !offered(cfg, xshell_protocol::cap::AGENT_CONTROL)
        }
        _ => false,
    };
    !off && !cfg.hide_capabilities.iter().any(|h| h == c)
}

pub(crate) fn push_error(ob: &Outbox, code: &str, message: String) {
    if let Some(f) = frame(&ServerMsg::Error {
        code: code.into(),
        message,
    }) {
        ob.push_control(f);
    }
}

/// Assigned by the accepting server, never decoded from a Host request. The user socket
/// is also the SSH bridge and is deliberately not evidence of GUI confirmation authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ingress {
    /// The local socket from a process of this machine that is not the SSH bridge (this
    /// machine's own Desktop).
    LocalOrSsh,
    /// The local socket from `xshelld connect` (a remote Desktop over SSH) or from a process
    /// that cannot be identified ([`super::peer`]): like a Relay peer for updates.
    Bridged,
    Relay,
    InProcess,
}

struct Conn {
    d: Arc<Daemon>,
    id: ConnId,
    /// Set by the transport; no message changes it.
    role: Role,
    /// The Ring member a Relay session came from, as the head listed it; `None` for the
    /// local socket and SSH.
    peer: Option<Member>,
    ingress: Ingress,
    ob: Arc<Outbox>,
    /// Terminals this connection attached to or sized; all are released on disconnect.
    touched: HashSet<Uuid>,
    inflight: Arc<AtomicUsize>,
    /// Per Terminal: whether this connection's last input ended inside an escape sequence.
    carry: HashMap<Uuid, InputCarry>,
    /// The peer process of a local, unbridged connection (pid, uid), read at accept.
    cred: Option<super::desktop::Cred>,
    /// The process at the other end of a local connection, direct or bridged (for an
    /// in-process one, the pid its transport reported): who [`super::rights_person`] checks.
    peer_pid: Option<u32>,
    /// A Mobile whose hello lists `push.asks-access`: its app reads that push status.
    reads_asks_access: bool,
    /// A Mobile that negotiated `term.rights.mobile` (offered here, listed in its hello):
    /// only then may it change rights.
    rights_mobile: bool,
}

pub(crate) fn handle(
    d: Arc<Daemon>,
    sock: Stream,
    id: ConnId,
    role: Role,
    peer: Option<Member>,
    ingress: Ingress,
) {
    let pid = client_pid(&sock, ingress);
    handle_from(d, sock, id, role, peer, ingress, pid)
}

/// The process at the other end of a local connection (`SO_PEERCRED`; on Windows the named
/// pipe's client process). `None` for the Relay, the SSH bridge and in-process connections.
fn client_pid(sock: &Stream, ingress: Ingress) -> Option<u32> {
    if ingress != Ingress::LocalOrSsh {
        return None;
    }
    #[cfg(windows)]
    {
        sock.client_process_id().ok()
    }
    #[cfg(unix)]
    {
        super::peer::peer_cred(sock).and_then(|(p, _)| u32::try_from(p).ok())
    }
}

/// Slice 5: whether a connection is the owning Desktop's: `--owner-updates`, a Desktop
/// whose hello lists `daemon.update-machine`, from the process that started this Daemon.
/// SSH bridges, hook clients (child processes) and other Desktop windows never match.
pub(super) fn is_owner(cfg: &super::Config, role: Role, pid: Option<u32>, machine: bool) -> bool {
    owner_mode(cfg)
        && role == Role::Desktop
        && machine
        && pid.is_some_and(|p| cfg.gui_bound.as_ref().is_some_and(|g| g.parent_pid == p))
}

pub(crate) fn handle_from(
    d: Arc<Daemon>,
    sock: Stream,
    id: ConnId,
    role: Role,
    peer: Option<Member>,
    ingress: Ingress,
    pid: Option<u32>,
) {
    if (ingress == Ingress::Relay) != peer.is_some() {
        return;
    }
    // A Peer is another Daemon's Relay session, authenticated against the trusted head
    // (ADR-0023, E8): no other transport may claim it.
    if role == Role::Peer
        && (ingress != Ingress::Relay
            || !peer
                .as_ref()
                .is_some_and(|m| m.role == xshell_protocol::ring::Role::Daemon))
    {
        return;
    }
    let (wsock, asock) = match (sock.try_clone(), sock.try_clone()) {
        (Ok(w), Ok(a)) => (w, a),
        _ => return,
    };
    // Output that travels the Relay is paced: there every write is a message the Relay counts
    // (and Cloudflare bills). A Mobile gets it slower than a Desktop. Local and SSH: unpaced.
    let pace = if role == Role::Mobile {
        Some(PaceCfg {
            idle: d.cfg.mobile_frame_idle,
            burst: d.cfg.mobile_frame_burst,
            window: d.cfg.mobile_burst_window,
        })
    } else if ingress == Ingress::Relay {
        Some(PaceCfg {
            idle: d.cfg.relay_frame_idle,
            burst: d.cfg.relay_frame_burst,
            window: d.cfg.relay_burst_window,
        })
    } else {
        None
    };
    let ob = Outbox::with_pace(
        d.cfg.conn_output_cap,
        d.cfg.conn_total_cap,
        Some(asock),
        pace,
        role == Role::Mobile,
    );
    let (obw, stall) = (ob.clone(), d.cfg.write_stall_timeout);
    if std::thread::Builder::new()
        .name(format!("conn-{id}-w"))
        .spawn(move || writer_loop(obw, wsock, stall))
        .is_err()
    {
        return;
    }
    // Slice 5: the owning Desktop embeds this Daemon, so its version is the app's.
    let hello_desktop = if owner_mode(&d.cfg) {
        Some(env!("CARGO_PKG_VERSION").to_string())
    } else {
        super::desktop::hello_version(&d)
    };
    if let Some(f) = frame(&ServerMsg::Hello(Hello {
        protocol: d.cfg.protocol,
        version: env!("CARGO_PKG_VERSION").into(),
        capabilities: CAPABILITIES
            .iter()
            .filter(|c| offered(&d.cfg, c))
            .map(|s| s.to_string())
            .collect(),
        build: crate::build_id::BUILD.clone(),
        desktop: hello_desktop.clone(),
    })) {
        ob.push_control(f);
    }

    let mut reader = BufReader::new(&sock);
    let _ = sock.set_read_timeout(Some(d.cfg.hello_timeout));
    // A Peer's first frame is its hello, capped like the initiator's (E9; review of B1,
    // finding 7); its later frames at PEER_FRAME_MAX.
    let max = if role == Role::Peer {
        xshell_protocol::peer::PEER_HELLO_MAX as u32
    } else {
        MAX_FRAME_LEN
    };
    let theirs = match read_frame(&mut reader, max) {
        Ok(Some(Frame::Json(j))) => match decode_inbound(&j) {
            Ok(Inbound {
                msg: ClientMsg::Hello(h),
                ..
            }) => Some(h),
            _ => None,
        },
        _ => None,
    };
    let Some(theirs) = theirs else {
        push_error(
            &ob,
            "expected_hello",
            "the first message must be hello".into(),
        );
        ob.close();
        return;
    };
    if let Err(m) = negotiate(d.cfg.protocol, theirs.protocol) {
        push_error(&ob, "protocol_mismatch", m.to_string());
        ob.close();
        return;
    }
    let _ = sock.set_read_timeout(None);
    // A Peer (ADR-0023), decided by the authenticated session before any capability is
    // looked at (E8): served on its own, never registered, sent no `terminals` and no
    // broadcast. It must speak the Peer protocol.
    if role == Role::Peer {
        let Some(member) = peer else {
            ob.close();
            return;
        };
        let speaks = theirs
            .capabilities
            .iter()
            .any(|c| c == xshell_protocol::cap::AGENT_PEER);
        if !speaks || !offered(&d.cfg, xshell_protocol::cap::AGENT_PEER) {
            let why = if speaks {
                "this Host does not serve Peers"
            } else {
                "a Peer connection must list agent.peer; the calling Host needs an update"
            };
            push_error(&ob, "needs_update", format!("needs_update: {why}"));
            ob.close();
            return;
        }
        if d.reg.lock().unwrap().closed {
            push_error(&ob, "shutting_down", "xshelld is exiting".into());
            ob.close();
            return;
        }
        let poll = d.cfg.peer_idle_responder.min(Duration::from_secs(1));
        let _ = sock.set_read_timeout(Some(poll.max(Duration::from_millis(10))));
        super::peer_serve::PeerServe {
            d: d.clone(),
            ob: ob.clone(),
            conn: id,
            member,
        }
        .serve(&mut reader);
        ob.close();
        return;
    }
    // Through the SSH bridge, whatever its executable is called: the bridge says so in the
    // hello it relays (review F6).
    let through_bridge = theirs
        .capabilities
        .iter()
        .any(|c| c == xshell_protocol::cap::LINK_BRIDGED);
    let ingress = if through_bridge && ingress == Ingress::LocalOrSsh {
        Ingress::Bridged
    } else {
        ingress
    };
    // The agent surface (ADR-0023): served on its own, never registered as a client.
    if theirs
        .capabilities
        .iter()
        .any(|c| c == xshell_protocol::cap::AGENT_SURFACE)
    {
        let given = pid;
        let pid = match ingress {
            Ingress::LocalOrSsh | Ingress::Bridged => super::peer::peer_pid(&sock),
            Ingress::InProcess | Ingress::Relay => given,
        };
        let local = !through_bridge
            && match ingress {
                Ingress::LocalOrSsh | Ingress::InProcess => role == Role::Desktop,
                // `xshelld ctl`/`mcp` arrive as an `xshelld` peer: only those (by their
                // command line) are this Host's own.
                Ingress::Bridged => pid.is_some_and(super::peer::is_surface_client),
                Ingress::Relay => false,
            };
        d.agent_ops.opened(id, &ob);
        if d.reg.lock().unwrap().closed {
            ob.close();
        }
        let _ = sock.set_read_timeout(Some(d.cfg.surface_idle.min(Duration::from_secs(5))));
        super::rights_ops::Surface {
            d: d.clone(),
            ob: ob.clone(),
            conn: id,
            local,
            pid,
            embedded: ingress == Ingress::InProcess && given.is_none(),
        }
        .serve(&mut reader);
        d.agent_ops.closed(id);
        ob.close();
        return;
    }
    // A Desktop that asks for `term.size` notices gets them, while this Daemon offers them.
    if role == Role::Desktop
        && offered(&d.cfg, xshell_protocol::cap::TERM_SIZE_DESKTOP)
        && theirs
            .capabilities
            .iter()
            .any(|c| c == xshell_protocol::cap::TERM_SIZE_DESKTOP)
    {
        ob.want_sizes();
    }
    let peer_pid = match ingress {
        Ingress::LocalOrSsh | Ingress::Bridged => super::peer::peer_pid(&sock),
        Ingress::InProcess => pid,
        Ingress::Relay => None,
    };
    {
        let mut reg = d.reg.lock().unwrap();
        if reg.closed {
            drop(reg);
            push_error(&ob, "shutting_down", "xshelld is exiting".into());
            ob.close();
            return;
        }
        let machine = theirs
            .capabilities
            .iter()
            .any(|c| c == xshell_protocol::cap::DAEMON_UPDATE_MACHINE);
        let owner = is_owner(&d.cfg, role, pid, machine);
        let ring_admin = role == Role::Desktop
            && theirs
                .capabilities
                .iter()
                .any(|c| c == xshell_protocol::cap::RING_ADMIN)
            && super::ring_admin::eligible(&d, &reg, ingress, peer_pid, &sock);
        if owner {
            // The newest connection of the owning Desktop is the one told.
            for p in reg.conns.values_mut() {
                p.owner = false;
            }
            crate::log!(
                "INFO",
                "conn {id}: the owning xshell app (pid {pid:?}); owner updates go here"
            );
        }
        reg.conns.insert(
            id,
            super::registry::Peer {
                ob: ob.clone(),
                role,
                open_url: theirs
                    .capabilities
                    .iter()
                    .any(|c| c == xshell_protocol::cap::TERM_OPEN_URL),
                machine,
                desktop_path: None,
                owner,
                ring_admin,
            },
        );
        d.touch_idle(&mut reg);
        if let Some(f) = d.terminals_frame(&reg, role) {
            ob.push_terminals(f);
        }
    }

    // A registration between the hello above and this connection joining the registry
    // reached neither: say the installed app's version now (a later change is broadcast).
    if role == Role::Desktop
        && !owner_mode(&d.cfg)
        && theirs
            .capabilities
            .iter()
            .any(|c| c == xshell_protocol::cap::DAEMON_UPDATE_MACHINE)
    {
        let now = super::desktop::hello_version(&d);
        if now != hello_desktop {
            if let Some(f) = frame(&ServerMsg::DaemonDesktop { version: now }) {
                ob.push_control(f);
            }
        }
    }
    // Only an app that says it reads `asks-access` may turn it on, in its `push.register`
    // (M7); a hello alone changes no registration.
    let reads_asks_access = role == Role::Mobile
        && theirs
            .capabilities
            .iter()
            .any(|c| c == xshell_protocol::cap::PUSH_ASKS_ACCESS);
    let rights_mobile = role == Role::Mobile
        && offered(&d.cfg, xshell_protocol::cap::TERM_RIGHTS_MOBILE)
        && theirs
            .capabilities
            .iter()
            .any(|c| c == xshell_protocol::cap::TERM_RIGHTS_MOBILE);
    let mut c = Conn {
        d: d.clone(),
        id,
        role,
        peer,
        reads_asks_access,
        rights_mobile,
        ingress,
        ob: ob.clone(),
        touched: HashSet::new(),
        inflight: Arc::new(AtomicUsize::new(0)),
        carry: HashMap::new(),
        cred: if ingress == Ingress::LocalOrSsh {
            super::peer::peer_cred(&sock)
        } else {
            None
        },
        peer_pid,
    };
    // A clean EOF lets queued replies drain; a protocol error drops them.
    let mut clean = false;
    loop {
        match read_frame(&mut reader, MAX_FRAME_LEN) {
            Ok(Some(Frame::Json(j))) => match decode_inbound(&j) {
                Ok(m) => c.on_msg(m),
                Err(DecodeError::Malformed(e)) => {
                    crate::log!("INFO", "conn {id}: malformed message ({e}); closing");
                    break;
                }
                Err(
                    e @ (DecodeError::UnknownType { id, .. } | DecodeError::Invalid { id, .. }),
                ) => reply(&ob, id, Err(e.to_string())),
            },
            Ok(Some(Frame::Output { .. })) => {
                crate::log!("INFO", "conn {id}: output frame from a Desktop; closing");
                break;
            }
            Ok(Some(Frame::Unknown { kind, .. })) => {
                crate::log!("INFO", "conn {id}: skipping frame of unknown kind {kind}");
            }
            Ok(None) => {
                clean = true;
                break;
            }
            Err(e) => {
                crate::log!("INFO", "conn {id}: {e}; closing");
                break;
            }
        }
        if !ob.is_open() {
            break;
        }
    }

    // Cleanup: detach everywhere, deregister. Terminals are never touched. Under the registry
    // lock, like every attach and detach, so a Relaunch never hands this connection over.
    {
        let mut reg = d.reg.lock().unwrap();
        reg.conns.remove(&id);
        d.touch_idle(&mut reg);
        for t in c.touched.iter().filter_map(|t| reg.terminals.get(t)) {
            // The size went back to a Desktop: persist it like a resize.
            if t.detach(id) {
                t.schedule_persist(&d);
            }
        }
    }
    // After the connection left the registry: no stream result is queued for it from now on.
    d.session_streams.drop_conn(id);
    // A build it was sending is removed with its part file.
    d.staging.drop_conn(id);
    super::desktop::drop_conn(&d, id);
    super::owner_update::drop_conn(&d, id);
    // An agent's Ring operation asked of it ends without its answer.
    super::ring_admin::closed(&d, id);
    // What a person attended on it is attended no longer: pushes for it go out again.
    d.push.drop_conn(id);
    if clean {
        ob.close();
    } else {
        ob.abort();
    }
}

/// Refuse a `term.open` whose Terminal started but is not kept: it is ended, and the
/// refusal is sent once its processes are gone. If that cannot be confirmed in time (or not
/// waited for at all), the error says the outcome is open ([`OPEN_INDETERMINATE`]).
fn refuse_after_end(
    d: &Arc<Daemon>,
    ob: &Arc<Outbox>,
    id: Option<u64>,
    t: Arc<Terminal>,
    e: String,
) {
    let wait = d
        .cfg
        .refused_open_wait
        .unwrap_or(d.cfg.kill_grace + Duration::from_secs(1));
    let (grace, ob2, d2, t2) = (d.cfg.kill_grace, ob.clone(), d.clone(), t.clone());
    let r = std::thread::Builder::new()
        .name("refused-open".into())
        .spawn(move || {
            d2.test_point(t2.id, TestPoint::RefusedOpen);
            let gone = t2.end_and_wait(grace, Instant::now() + wait);
            let msg = if gone {
                e
            } else {
                format!("{OPEN_INDETERMINATE} {e}")
            };
            reply(&ob2, id, Err(msg));
        });
    if r.is_err() {
        t.kill(d.cfg.kill_grace);
        reply(
            ob,
            id,
            Err(format!(
                "{OPEN_INDETERMINATE} cannot wait for the terminal to end"
            )),
        );
    }
}

impl Conn {
    /// Who asks, for the checks at an update's effects (C8).
    fn requester(&self) -> super::staging::Requester {
        super::staging::Requester {
            conn: self.id,
            peer: self
                .peer
                .as_ref()
                .filter(|_| self.ingress == Ingress::Relay)
                .map(|p| p.sign_key),
            outside: matches!(self.ingress, Ingress::Relay | Ingress::Bridged),
        }
    }

    /// Update requests are refused while the Daemon is upgrading or exiting.
    fn refuse_frozen(&self) -> Result<(), String> {
        let reg = self.d.reg.lock().unwrap();
        if reg.frozen || self.d.exiting.load(std::sync::atomic::Ordering::SeqCst) {
            Err("xshelld is upgrading or shutting down".into())
        } else if !offered(&self.d.cfg, xshell_protocol::cap::DAEMON_STAGE) {
            Err("this xshelld cannot be updated over its link".into())
        } else {
            Ok(())
        }
    }

    /// Slice 5: owner-update requests come only from a Desktop that lists
    /// `daemon.update-machine` (older ones get the Desktop-owned refusal), to a Daemon in
    /// owner mode, while it is not upgrading or exiting.
    fn refuse_owner(&self) -> Result<(), String> {
        if !owner_mode(&self.d.cfg)
            || !offered(&self.d.cfg, xshell_protocol::cap::DAEMON_UPDATE_MACHINE)
        {
            return Err("this xshelld cannot be updated over its link".into());
        }
        let reg = self.d.reg.lock().unwrap();
        if !reg.conns.get(&self.id).is_some_and(|p| p.machine) {
            return Err(UPGRADE_REFUSED.into());
        }
        if reg.frozen || self.d.exiting.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("xshelld is upgrading or shutting down".into());
        }
        Ok(())
    }

    /// Run `f` on the Terminal listed under `id`, if this connection's role may act on it,
    /// with the registry still locked. Attach, detach and resize go through here: a Relaunch
    /// moves the attached connections and the size arbiter to the replacement under the same
    /// lock, so none of them lands on the Terminal it replaced.
    fn with_listed<R>(&self, id: &Uuid, f: impl FnOnce(&Arc<Terminal>) -> R) -> Result<R, String> {
        let reg = self.d.reg.lock().unwrap();
        role::listed(&reg, self.role, id).map(f)
    }

    /// The Terminal listed under `id`, if this connection's role may act on it. The caller
    /// keeps using this instance rather than looking the UUID up again.
    fn terminal(&self, id: &Uuid) -> Result<Arc<Terminal>, String> {
        self.with_listed(id, Arc::clone)
    }

    /// Whether this connection may ask about the replies to Terminal `id`: `Ok(true)` when
    /// it sees the Terminal listed under it, `Ok(false)` when none is listed (every reply
    /// is then `unknown`, whatever the queue still remembers).
    fn reply_queue(&self, id: &Uuid) -> Result<bool, String> {
        let reg = self.d.reg.lock().unwrap();
        match role::listed(&reg, self.role, id) {
            Ok(_) => Ok(true),
            Err(_) if !reg.terminals.contains_key(id) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The answer to a `term.open` whose agent session `owner` already holds (registry
    /// locked): `owner` itself when the client asked for it and may see it, else a refusal.
    /// Nothing is started, saved or broadcast.
    fn open_existing(
        &self,
        spec: &OpenSpec,
        owner: &Arc<Terminal>,
        hold: SessionHold,
    ) -> Result<Value, String> {
        if hold == SessionHold::Closing {
            return Err(SESSION_CLOSING.into());
        }
        let visible = role::sees(self.role, &owner.spec());
        if spec.adopt_existing && visible && spec.first_message.is_none() {
            let r = OpenReply {
                pid: owner.info().pid,
                terminal: Some(owner.id),
                existed: true,
                save_uncertain: false,
            };
            return Ok(json!(r));
        }
        // A client never learns the UUID of a Terminal it may not see.
        Err(if visible {
            format!("{SESSION_OPEN}: {}", owner.id)
        } else {
            SESSION_OPEN.into()
        })
    }

    fn on_msg(&mut self, m: Inbound) {
        let id = m.id;
        let d = self.d.clone();
        // Before any lock or in-flight slot is taken; a refusal without `id` is dropped.
        if let Err(e) = role::check(self.role, &d.ctx, &m.msg) {
            reply(&self.ob, id, Err(e));
            return;
        }
        match m.msg {
            ClientMsg::Hello(_) => reply(&self.ob, id, Err("already said hello".into())),
            ClientMsg::Call { method, params } => {
                spawn_call(&d, &self.ob, &self.inflight, self.role, id, method, params)
            }
            ClientMsg::TermOpen { mut spec } => {
                // Reserved on both roles, including null, before adoption or spawning.
                if spec
                    .meta
                    .contains_key(xshell_protocol::terminal_meta::CUSTOM_TITLE_KEY)
                {
                    reply(
                        &self.ob,
                        id,
                        Err("customTitle is reserved for term.update".into()),
                    );
                    return;
                }
                // A first message is checked for every role, after the role's own checks and
                // before the registry is locked: a refusal here starts nothing.
                if let Some(msg) = spec.first_message.as_deref() {
                    if let Err(e) = xshell_core::first_message_args(&d.ctx, &spec.launch, msg) {
                        reply(&self.ob, id, Err(e));
                        return;
                    }
                }
                // The agent session this open resumes. Looking for its holder and starting the
                // Terminal are one step under one registry lock: two opens of one session at
                // once start one agent (capability `term.open-existing`).
                let session = spec
                    .launch
                    .agent_session()
                    .map(|(a, s)| (a.to_string(), s.to_string()));
                d.test_point(spec.terminal, TestPoint::OpenDecide);
                let mut reg = d.reg.lock().unwrap();
                if !reg.frozen && !reg.terminals.contains_key(&spec.terminal) {
                    if let Some((agent, sid)) = &session {
                        if let Some((owner, hold)) =
                            d.session_owner(&reg, agent, sid, &spec.launch.cwd)
                        {
                            let r = self.open_existing(&spec, &owner, hold);
                            drop(reg);
                            reply(&self.ob, id, r);
                            return;
                        }
                        d.test_point(spec.terminal, TestPoint::OpenLooked);
                        // P-8: a session that has stored settings starts with them, whatever
                        // the request carries; a new chat with what it carries. The planner
                        // checks the effective spec (A14).
                        let stored = d
                            .session_settings
                            .lock()
                            .unwrap()
                            .get(agent, sid, &spec.launch.cwd)
                            .cloned();
                        if let Some(e) = stored {
                            spec.launch.skip_permissions = e.skip_permissions.then_some(true);
                            spec.launch.startup_parameters =
                                (!e.startup_parameters.is_empty()).then_some(e.startup_parameters);
                        }
                    }
                }
                spec.launch.startup_parameters =
                    xshell_core::startup_params::normalize(spec.launch.startup_parameters);
                let r = if reg.frozen {
                    Err(("xshelld is upgrading or shutting down".to_string(), None))
                } else if reg.terminals.contains_key(&spec.terminal) {
                    Err((format!("terminal {} already exists", spec.terminal), None))
                } else if let Err(e) = d.check_budget(&reg, spec.terminal, &spec.launch, &spec.meta)
                {
                    Err((e, None))
                } else {
                    terminal::spawn_with(
                        &d,
                        spec.terminal,
                        spec.launch,
                        spec.meta,
                        (spec.cols, spec.rows),
                        now_ms(),
                        spec.first_message.as_deref(),
                        |_| {},
                    )
                    .map_err(|e| (e.message, e.started))
                };
                match r {
                    Ok(t) => {
                        let pid = t.info().pid;
                        reg.terminals.insert(t.id, t.clone());
                        // The open succeeds only once the Terminal is in the state file, so
                        // a client that got OK can rely on it surviving a Daemon restart.
                        // Otherwise it is ended unlisted (its exit is then not published).
                        // Its session's settings are saved with it (P-6).
                        let mut staged = d.stage_settings();
                        staged.remember(&t.spec());
                        // Put in place but not confirmed durable: the record may start at
                        // the next boot, so the Terminal stays listed and the reply says so
                        // (never reported as failed).
                        let save_uncertain = match d.commit_staged(&reg, None, staged) {
                            Ok(()) => false,
                            Err(SaveError::Uncertain(e)) => {
                                crate::log!(
                                    "WARN",
                                    "terminal {} opened, but its save is not confirmed durable: {e}",
                                    t.id
                                );
                                true
                            }
                            Err(e @ SaveError::NotSaved(_)) => {
                                reg.terminals.remove(&t.id);
                                drop(reg);
                                refuse_after_end(&d, &self.ob, id, t, e.into());
                                return;
                            }
                        };
                        d.touch_idle(&mut reg);
                        d.broadcast_terminals(&reg);
                        drop(reg);
                        d.last_lines.request(t.id);
                        let r = OpenReply {
                            pid,
                            terminal: Some(t.id),
                            existed: false,
                            save_uncertain,
                        };
                        reply(&self.ob, id, Ok(json!(r)));
                    }
                    // The process started but its threads did not: it is being ended.
                    Err((e, Some(t))) => {
                        drop(reg);
                        refuse_after_end(&d, &self.ob, id, t, e);
                    }
                    Err((e, None)) => {
                        drop(reg);
                        reply(&self.ob, id, Err(e));
                    }
                }
            }
            ClientMsg::TermAttach { terminal } => {
                d.test_point(terminal, TestPoint::AttachDecide);
                let r =
                    self.with_listed(&terminal, |t| (t.clone(), t.attach(self.id, &self.ob, id)));
                match r {
                    Ok((t, (dropped, alone))) => {
                        self.touched.insert(terminal);
                        d.nudge_overflowed(dropped);
                        // A Mobile's attach would reflow every other attached screen; it
                        // relies on the replay unless nobody else is watching.
                        if !cfg!(feature = "ghostty-vt") && (self.role == Role::Desktop || alone) {
                            t.nudge(d.cfg.nudge_delay);
                        }
                    }
                    Err(e) => reply(&self.ob, id, Err(e)),
                }
            }
            ClientMsg::TermDetach { terminal } => {
                let r = self.with_listed(&terminal, |t| {
                    if t.detach(self.id) {
                        t.schedule_persist(&d);
                    }
                    Value::Null
                });
                reply(&self.ob, id, r);
            }
            ClientMsg::TermInput {
                terminal,
                data,
                handled_completion_id,
            } => {
                self.touched.insert(terminal);
                // Not under the registry lock: input is the hot path. Input that reaches a
                // Terminal a Relaunch is replacing is dropped like input to an ended one.
                let may_answer = self
                    .carry
                    .entry(terminal)
                    .or_default()
                    .may_answer(data.as_bytes());
                let r = self.terminal(&terminal).and_then(|t| {
                    // A Mobile's echo comes back faster for a while.
                    self.ob.note_input();
                    // Queued (and the prompt it may answer spent) before the Agent Status
                    // follows it: a status change unlists the prompt, which must already be
                    // recorded as typed at for the recheck.
                    let mobile = self.role == Role::Mobile;
                    let observed = offered(&d.cfg, xshell_protocol::cap::TERM_COMPLETION_ATTENTION)
                        .then_some(handled_completion_id)
                        .flatten();
                    let written = t.write_input(&d, self.id, data, mobile, may_answer, observed);
                    // Typing can hand the size to this connection; persist it like a resize.
                    if written? {
                        t.schedule_persist(&d);
                    }
                    Ok(Value::Null)
                });
                reply(&self.ob, id, r);
            }
            // Exactly `term.input` (the same prompt classification and spending, in the same
            // order), except that it never takes the size: no byte check is needed for that, as
            // a sender that may type may take the size by typing anyway.
            ClientMsg::TermReply { terminal, data } => {
                let r = if !offered(&d.cfg, xshell_protocol::cap::TERM_REPLY) {
                    Err("term.reply unsupported".into())
                } else {
                    self.touched.insert(terminal);
                    let may_answer = self
                        .carry
                        .entry(terminal)
                        .or_default()
                        .may_answer(data.as_bytes());
                    self.terminal(&terminal)
                        .and_then(|t| t.write_reply(&d, data, may_answer))
                        .map(|_| Value::Null)
                };
                reply(&self.ob, id, r);
            }
            ClientMsg::TermInputHandled {
                terminal,
                completion_id,
            } => {
                let r = if !offered(&d.cfg, xshell_protocol::cap::TERM_COMPLETION_ATTENTION) {
                    Err("completion attention unsupported".into())
                } else {
                    // Listed instance/config/run and role visibility stay fenced during CAS.
                    self.with_listed(&terminal, |t| {
                        t.handle_completion(completion_id)
                            .map(|changed| (t.clone(), changed))
                    })
                    .and_then(|r| r)
                    .map(|(t, changed)| {
                        if changed {
                            agent::changed(&d, &t);
                        }
                        Value::Null
                    })
                };
                reply(&self.ob, id, r);
            }
            ClientMsg::TermAttended {
                terminals,
                ttl_ms,
                attendant,
            } => {
                let r = if !offered(&d.cfg, xshell_protocol::cap::TERM_ATTENDED) {
                    Err("term.attended unsupported".into())
                } else {
                    // Never blocks: one short lock of the push state, no I/O under it.
                    d.push
                        .attend(self.id, self.role, attendant, &terminals, ttl_ms);
                    Ok(Value::Null)
                };
                reply(&self.ob, id, r);
            }
            ClientMsg::TermResize {
                terminal,
                cols,
                rows,
            } => {
                self.touched.insert(terminal);
                // A Desktop over the Relay is paced: the redraw its resize causes comes fast.
                if self.role != Role::Mobile {
                    self.ob.note_input();
                }
                let r = self
                    .with_listed(&terminal, |t| {
                        t.resize(self.id, cols, rows, self.role == Role::Mobile)
                            .map(|changed| (t.clone(), changed))
                    })
                    .and_then(|r| r)
                    .map(|(t, changed)| {
                        if changed {
                            t.schedule_persist(&d);
                        }
                        Value::Null
                    });
                reply(&self.ob, id, r);
            }
            ClientMsg::TermClose { terminal } => {
                let mut reg = d.reg.lock().unwrap();
                // No Close is acknowledged that a restart could undo: once the registry is
                // frozen (its last state saved) every Close is refused, and an accepted
                // Close is in the state file before it is acknowledged.
                let r = match role::listed(&reg, self.role, &terminal).cloned() {
                    Err(e) => Err(e),
                    Ok(_) if reg.frozen => Err("xshelld is upgrading or shutting down".to_string()),
                    // Closed before a restart that could not confirm its process gone: it
                    // stays a cleanup record (leader kept, its session held) until a start
                    // confirms it; another Close changes nothing.
                    Ok(t) if t.is_unresolved() && t.close_intent() => Ok(Value::Null),
                    Ok(t) => close_listed(&d, &mut reg, t),
                };
                drop(reg);
                reply(&self.ob, id, r);
            }
            ClientMsg::TermUpdate {
                terminal,
                session_id,
                mut meta,
            } => {
                // `role::check` let a Mobile's rename through; a Daemon told to hide the
                // capability refuses it as before.
                debug_assert!(
                    self.role != Role::Mobile
                        || xshell_protocol::terminal_meta::is_mobile_custom_title_update(
                            session_id.as_deref(),
                            meta.as_ref(),
                        ),
                    "role::check admits only a Mobile rename"
                );
                if self.role == Role::Mobile
                    && !offered(&d.cfg, xshell_protocol::cap::TERM_CUSTOM_TITLE_MOBILE)
                {
                    reply(&self.ob, id, Err(role::forbidden("term.update")));
                    return;
                }
                let touched = match meta
                    .as_mut()
                    .map(xshell_protocol::terminal_meta::normalize_custom_title_patch)
                    .transpose()
                {
                    Ok(t) => t.unwrap_or(false),
                    Err(e) => {
                        reply(&self.ob, id, Err(e.to_string()));
                        return;
                    }
                };
                let reg = d.reg.lock().unwrap();
                // Lookup and visibility on one lock: the instance judged is the one updated.
                let r = match role::listed(&reg, self.role, &terminal) {
                    Err(e) => Err(e),
                    Ok(t) => match (session_id.as_deref(), t.agent_session()) {
                        // The agent's own report wins: an update naming another session is
                        // refused as a whole, its metadata (a wrong session's title) too.
                        (Some(s), Some(a)) if s != a => Err(format!(
                            "cannot link this chat to another session: its agent reported session {a}"
                        )),
                        _ => {
                            let (spec, meta) = t.updated(session_id, meta);
                            d.apply_record_update(&reg, t, spec, meta, touched)
                                .map(|()| Value::Null)
                                .map_err(String::from)
                        }
                    },
                };
                drop(reg);
                reply(&self.ob, id, r);
            }
            ClientMsg::TermRelaunch {
                terminal,
                skip_permissions,
                startup_parameters,
            } => {
                let ob = self.ob.clone();
                relaunch::start(
                    &d,
                    terminal,
                    xshell_core::RelaunchChange {
                        skip_permissions,
                        startup_parameters,
                    },
                    self.role,
                    None,
                    Box::new(move |r| reply(&ob, id, r)),
                )
            }
            // Not typing: no burst of output pacing, no size claim, nothing touched.
            ClientMsg::TermAnswer {
                terminal,
                prompt,
                option,
            } => {
                let r = self
                    .terminal(&terminal)
                    .and_then(|t| t.answer(&d, prompt, option))
                    .map(|()| Value::Null);
                reply(&self.ob, id, r);
            }
            // A reply from the Chat View (#106). Not typing at the Terminal View: no size
            // claim, no burst of output pacing, nothing to release on disconnect. Admitted to
            // the Terminal's reply queue (answered `queued`) or refused here; a reply id the
            // queue knows is answered with its state, and nothing else happens.
            ClientMsg::TermSubmit {
                terminal,
                reply: rid,
                text,
                files,
                handled_completion_id,
            } => {
                // Every admission is answered: without a request id nothing is queued.
                if id.is_none() {
                    crate::log!("WARN", "term.submit without a request id: ignored");
                    return;
                }
                let t = match self.terminal(&terminal) {
                    Ok(t) => t,
                    Err(e) => return reply(&self.ob, id, Err(e)),
                };
                // Checked after the dedup lookup: a known id is answered whatever it carries.
                let check = || -> Result<replies::Payload, String> {
                    let text = submit_reply(&text, files.len()).map_err(|e| e.to_string())?;
                    if !files.is_empty() && !d.cfg.submit_files {
                        return Err(SUBMIT_UNSUPPORTED.to_string());
                    }
                    // Checked and held in one step: the sweep keeps them from now until the
                    // grace after the reply's final state.
                    let (paths, held) = d.drops.reserve(&d.ctx, &files)?;
                    let typing = terminal::Typing::reply(&paths, text.as_deref());
                    let observed = offered(&d.cfg, xshell_protocol::cap::TERM_COMPLETION_ATTENTION)
                        .then_some(handled_completion_id)
                        .flatten();
                    Ok(replies::Payload {
                        typing,
                        handled: observed,
                        hold: Some(replies::hold(held)),
                        expect: replies::Expect::of(
                            text.as_deref(),
                            files.len(),
                            xshell_core::chat::chat_agent(&t.spec()),
                        ),
                    })
                };
                let mobile = role::sees(Role::Mobile, &t.spec());
                let ob = self.ob.clone();
                d.replies.submit(&d, &t, rid, mobile, check, |r| {
                    let r = r.and_then(|state| {
                        serde_json::to_value(SubmitAccepted { state }).map_err(|e| e.to_string())
                    });
                    reply(&ob, id, r);
                });
            }
            // A reply's state: `unknown` for an id the queue does not know, also once the
            // Terminal was closed (its queue went with it).
            ClientMsg::TermSubmitStatus { terminal, replies } => {
                let r = if replies.len() > SUBMIT_STATUS_MAX {
                    Err(SUBMIT_STATUS_TOO_MANY.to_string())
                } else {
                    self.reply_queue(&terminal).and_then(|listed| {
                        let states = if listed {
                            d.replies.status(terminal, &replies)
                        } else {
                            replies
                                .iter()
                                .map(|&reply| ReplyStatusEntry {
                                    reply,
                                    state: ReplyState::Unknown,
                                })
                                .collect()
                        };
                        serde_json::to_value(states).map_err(|e| e.to_string())
                    })
                };
                reply(&self.ob, id, r);
            }
            // Take a reply back while it is queued; its state after the call either way.
            ClientMsg::TermSubmitCancel {
                terminal,
                reply: rid,
            } => {
                let r = self.reply_queue(&terminal).and_then(|listed| {
                    let state = if listed {
                        d.replies.cancel(terminal, rid)
                    } else {
                        ReplyState::Unknown
                    };
                    serde_json::to_value(SubmitAccepted { state }).map_err(|e| e.to_string())
                });
                reply(&self.ob, id, r);
            }
            // From agent hooks on this Host; role::check refuses it for a Mobile (#6).
            ClientMsg::TermEvent {
                terminal,
                run,
                status,
                session_id,
                session_reason,
                session_incarnation,
                session_seq,
                link_only,
                session_cwd,
            } => agent::on_event(
                &d,
                &self.ob,
                id,
                terminal,
                run,
                status,
                agent::SessionReport {
                    session: session_id,
                    reason: session_reason,
                    incarnation: session_incarnation,
                    seq: session_seq,
                    link_only,
                    cwd: session_cwd,
                },
            ),
            // From the `BROWSER` helper of a Terminal on this Host (#129): never over the
            // Relay (role::check refuses it for a Mobile).
            ClientMsg::TermOpenUrl { terminal, run, url } => {
                let r = if !offered(&d.cfg, xshell_protocol::cap::TERM_OPEN_URL) {
                    Err("term.open-url unsupported".into())
                } else if self.ingress == Ingress::Relay {
                    Err("term.open-url comes from this Host only".into())
                } else {
                    agent::open_url(&d, terminal, run, &url).map(|()| Value::Null)
                };
                reply(&self.ob, id, r);
            }
            // xshell on this machine brings its own Daemon; one replaced from elsewhere
            // would only be started again in the old version.
            ClientMsg::DaemonUpgradeSelected {
                version,
                build,
                desktop,
                channel,
            } => {
                let result = (|| -> Result<std::sync::mpsc::Sender<()>, String> {
                    if !offered(&d.cfg, xshell_protocol::cap::DAEMON_UPGRADE_SELECTED) {
                        return Err(UPGRADE_REFUSED.into());
                    }
                    #[cfg(target_os = "linux")]
                    {
                        selected_linux(
                            &d,
                            self.requester(),
                            &version,
                            &build,
                            desktop.as_deref(),
                            channel.as_deref(),
                        )
                    }
                    #[cfg(all(not(windows), not(target_os = "linux")))]
                    {
                        let _ = (version, build, desktop, channel);
                        Err(UPGRADE_REFUSED.into())
                    }
                    #[cfg(windows)]
                    {
                        if desktop.is_some() {
                            return Err("this machine does not update its xshell app".into());
                        }
                        let _ = channel;
                        // As on Linux (C8): a Relay requester must still be a Desktop of
                        // this Ring, before the installed build runs and again at commit.
                        let who = self.requester();
                        super::staging::authorized(&d, who)?;
                        // Validate outside the registry; recheck exiting/frozen at commit.
                        let dir = xshell_protocol::build::install_dir_name(&version, Some(&build));
                        let file = xshell_core::server::windows_install(&d.cfg.home, &dir)
                            .map_err(|e| e.to_string())?;
                        // Amendment 9: over the Relay only a build whose kept signature
                        // verifies (the local socket, this machine's own Desktop, is exempt).
                        if who.outside {
                            super::staging::verify_installed(&d, &file)?;
                        }
                        let identity = xshell_core::server::native_identity(&file)
                            .map_err(|e| e.to_string())?;
                        if identity.version != version || !identity.build.same(&build) {
                            return Err("installed target identity differs".into());
                        }
                        let current = semver::Version::parse(env!("CARGO_PKG_VERSION"))
                            .map_err(|e| e.to_string())?;
                        let target = semver::Version::parse(&version).map_err(|e| e.to_string())?;
                        super::staging::check_target_version(who, &target, &current, &build)?;
                        super::staging::authorized(&d, who)?;
                        let _settled = super::session_link::settle_all(&d);
                        let mut reg = d.reg.lock().unwrap();
                        if reg.frozen || d.exiting.load(std::sync::atomic::Ordering::SeqCst) {
                            return Err("daemon update busy".into());
                        }
                        if d.test_point(uuid::Uuid::nil(), super::TestPoint::UpgradeWorker) {
                            return Err("cannot start selected-update worker".into());
                        }
                        let (tx, rx) = std::sync::mpsc::channel();
                        let worker = d.clone();
                        std::thread::Builder::new()
                            .name("selected-upgrade".into())
                            .spawn(move || {
                                if rx.recv().is_ok() {
                                    worker.test_point(
                                        uuid::Uuid::nil(),
                                        super::TestPoint::UpgradeCommitted,
                                    );
                                    worker.exit(ExitReason::Upgrade);
                                }
                            })
                            .map_err(|e| e.to_string())?;
                        d.try_persist(&reg)?;
                        xshell_core::server::write_windows_selected(&d.cfg.home, &dir)
                            .map_err(|e| e.to_string())?;
                        d.freeze(&mut reg);
                        Ok(tx)
                    }
                })();
                match result {
                    Ok(tx) => {
                        // The Desktop swapped with this trial is reported at once.
                        super::desktop::announce(&d);
                        reply(&self.ob, id, Ok(Value::Null));
                        let _ = tx.send(());
                    }
                    Err(e) => reply(&self.ob, id, Err(e)),
                }
            }
            ClientMsg::DaemonUpgrade if d.cfg.gui_bound.is_some() => {
                reply(&self.ob, id, Err(UPGRADE_REFUSED.to_string()))
            }
            ClientMsg::RingIdentity => reply(
                &self.ob,
                id,
                d.store_admission
                    .admit()
                    .and_then(|_operation| d.ring.identity()),
            ),
            ClientMsg::RingCompanion { request } => {
                #[cfg(any(unix, windows))]
                let result = if self.ingress != Ingress::Relay {
                    Err("companion administration requires an authorized Ring link".into())
                } else {
                    super::completion::admin(&d, self.peer.as_ref().map(|p| p.sign_key), request)
                };
                #[cfg(not(any(unix, windows)))]
                let result = {
                    let _ = request;
                    Err("Unix counterpart required".into())
                };
                reply(&self.ob, id, result);
            }
            ClientMsg::RingJoin { rosters, expect } => {
                // A Relay session can synchronize retained membership, not establish local
                // provenance or bootstrap an unpaired counterpart.
                let result = d.store_admission.admit().and_then(|_operation| {
                if super::ring::companion_registered(&d.cfg.paths.ring_dir) {
                    Err("protected_counterpart_required: registered Computer installation is not a Host RPC".into())
                } else if self.ingress == Ingress::Relay && d.ring.trusted_chain().is_none() {
                    Err("leave_required: Relay ingress has no retained local membership".into())
                } else {
                    d.ring.join(&rosters, expect.as_ref())
                }
                });
                reply(&self.ob, id, result)
            }
            // Only from a Mobile's session: the registration is bound to its Roster entry.
            ClientMsg::PushRegister {
                blob,
                seal_key,
                triggers,
            } => {
                let peer = self.peer.as_ref().filter(|_| self.role == Role::Mobile);
                let r = d
                    .push
                    .register(peer, &blob, &seal_key, triggers, self.reads_asks_access);
                reply(&self.ob, id, r)
            }
            // Answered by the session-stream worker.
            ClientMsg::SessionSubscribe { terminal, limit } => d
                .session_streams
                .subscribe(self.id, self.role, &self.ob, id, terminal, limit),
            ClientMsg::SessionPage {
                terminal,
                gen,
                before,
                limit,
            } => d.session_streams.page(
                self.id, self.role, &self.ob, id, terminal, gen, before, limit,
            ),
            ClientMsg::SessionUnsubscribe { terminal } => d
                .session_streams
                .unsubscribe(self.id, self.role, &self.ob, id, terminal),
            ClientMsg::PushUnregister => {
                let peer = self.peer.as_ref().filter(|_| self.role == Role::Mobile);
                reply(&self.ob, id, d.push.unregister(peer))
            }
            // Every Daemon says which target it is (a Desktop learns a Ring Host's OS from it,
            // round 6 D1), also one that cannot be updated over its link; staging itself
            // stays refused there (`refuse_frozen`).
            ClientMsg::DaemonUpdateInfo => reply(&self.ob, id, update_info(&d)),
            ClientMsg::DaemonDesktopRegister {
                path,
                version,
                channel,
            } => {
                super::desktop::register(
                    &d,
                    self.id,
                    self.ingress == Ingress::LocalOrSsh && self.role == Role::Desktop,
                    self.cred,
                    &path,
                    &version,
                    &channel,
                    |r| reply(&self.ob, id, r.map(|r| json!(r))),
                );
            }
            ClientMsg::DaemonDesktopApply { version, channel } => {
                let r = self.refuse_frozen().and_then(|()| {
                    super::desktop::apply(&d, self.requester(), &version, channel.as_deref())
                });
                reply(&self.ob, id, r.map(|()| Value::Null))
            }
            // Slice 5: an installer for the owning Windows Desktop.
            ClientMsg::DaemonStageBegin {
                version,
                sha256,
                length,
                signature,
                artefact: Some(xshell_protocol::msg::StageArtefact::WindowsInstaller),
                channel,
                ..
            } => {
                let r = self.refuse_owner().and_then(|()| {
                    d.staging.begin_installer(
                        &d,
                        self.requester(),
                        &version,
                        &sha256,
                        length,
                        signature.as_deref(),
                        channel.as_deref(),
                    )
                });
                reply(&self.ob, id, r)
            }
            ClientMsg::DaemonUpdateCommit { op, version } => {
                let r = self
                    .refuse_owner()
                    .and_then(|()| super::owner_update::commit(&d, self.requester(), op, &version));
                match r {
                    Ok(push) => {
                        reply(&self.ob, id, Ok(Value::Null));
                        push.send();
                    }
                    Err(e) => reply(&self.ob, id, Err(e)),
                }
            }
            ClientMsg::DesktopUpdateAck { op } => {
                let r = super::owner_update::ack(&d, self.id, op);
                reply(&self.ob, id, r.map(|()| Value::Null))
            }
            ClientMsg::DesktopUpdateResult { op, outcome } => {
                let r = super::owner_update::result(&d, self.id, op, outcome);
                reply(&self.ob, id, r.map(|()| Value::Null))
            }
            ClientMsg::DaemonStageBegin {
                version,
                build,
                sha256,
                length,
                signature,
                artefact,
                channel: _,
            } => {
                let r = self.refuse_frozen().and_then(|()| match artefact {
                    None => d.staging.begin(
                        &d,
                        self.requester(),
                        &version,
                        &build,
                        &sha256,
                        length,
                        signature.as_deref(),
                    ),
                    Some(xshell_protocol::msg::StageArtefact::Desktop) => d.staging.begin_desktop(
                        &d,
                        self.requester(),
                        &version,
                        &sha256,
                        length,
                        signature.as_deref(),
                    ),
                    Some(xshell_protocol::msg::StageArtefact::WindowsInstaller) => {
                        unreachable!("handled above")
                    }
                });
                reply(&self.ob, id, r)
            }
            ClientMsg::DaemonStageChunk {
                stage,
                offset,
                data,
            } => {
                let ob = self.ob.clone();
                let answer: super::staging::Reply = Box::new(move |r| reply(&ob, id, r));
                match self
                    .refuse_frozen()
                    .or_else(|e| self.refuse_owner().map_err(|_| e))
                {
                    Err(e) => {
                        d.staging.abort(self.requester(), stage, Box::new(|_| {}));
                        answer(Err(e))
                    }
                    Ok(()) => {
                        let _ = d
                            .staging
                            .chunk(self.requester(), stage, offset, &data, answer);
                    }
                }
            }
            ClientMsg::DaemonStageCommit { stage } => {
                let ob = self.ob.clone();
                let answer: super::staging::Reply = Box::new(move |r| reply(&ob, id, r));
                match self
                    .refuse_frozen()
                    .or_else(|e| self.refuse_owner().map_err(|_| e))
                {
                    Err(e) => {
                        d.staging.abort(self.requester(), stage, Box::new(|_| {}));
                        answer(Err(e))
                    }
                    Ok(()) => d.staging.commit(self.requester(), stage, answer),
                }
            }
            // Answered by a worker thread: the download never holds up this reader.
            ClientMsg::DaemonUpdateLatest { channel, machine } if owner_mode(&d.cfg) => {
                let ob = self.ob.clone();
                let answer: super::staging::Reply = Box::new(move |r| reply(&ob, id, r));
                match self.refuse_owner() {
                    Err(e) => answer(Err(e)),
                    Ok(()) => {
                        let _ = machine;
                        super::owner_update::update_latest(
                            &d,
                            self.requester(),
                            channel.as_deref(),
                            answer,
                        )
                    }
                }
            }
            ClientMsg::DaemonUpdateLatest { channel, machine } => {
                let ob = self.ob.clone();
                let answer: super::staging::Reply = Box::new(move |r| reply(&ob, id, r));
                let allowed = self.refuse_frozen().and_then(|()| {
                    if offered(&d.cfg, xshell_protocol::cap::DAEMON_UPDATE_LATEST) {
                        Ok(())
                    } else {
                        Err("this xshelld cannot update itself from the release server".into())
                    }
                });
                match allowed {
                    Err(e) => answer(Err(e)),
                    Ok(()) => d.staging.update_latest(
                        &d,
                        self.requester(),
                        channel.as_deref(),
                        machine && super::desktop::offered(&d),
                        answer,
                    ),
                }
            }
            ClientMsg::DaemonStageAbort { stage } => {
                let ob = self.ob.clone();
                d.staging.abort(
                    self.requester(),
                    stage,
                    Box::new(move |r| reply(&ob, id, r)),
                );
            }
            // Only a connection that said it is the agent surface carries it.
            ClientMsg::AgentOp { .. } => reply(
                &self.ob,
                id,
                Err(xshell_protocol::agent_control::AgentError::new(
                    xshell_protocol::agent_control::ErrorCode::Unsupported,
                    "agent.op needs a connection of the agent surface (xshelld ctl, xshelld mcp)",
                )
                .wire()),
            ),
            // A Mobile's: judged and projected on its own (`rights_mobile`), only when
            // negotiated on this connection. A Mobile is a Ring member authenticated over the
            // Relay (in process: tests), a person's device: the Terminal-origin guard of
            // `rights_person` (R2) is for local connections and does not apply to it. No
            // local connection is ever a Mobile; one would be refused here. A Mobile never
            // grants a Ring removal (`rights_mobile::term_rights`).
            ClientMsg::TermRights { terminal, change } if self.role == Role::Mobile => reply(
                &self.ob,
                id,
                if !matches!(self.ingress, Ingress::Relay | Ingress::InProcess) {
                    Err(xshell_protocol::agent_control::AgentError::new(
                        xshell_protocol::agent_control::ErrorCode::PersonOnly,
                        "a Mobile changes rights over the Relay only",
                    )
                    .wire())
                } else if self.rights_mobile {
                    super::rights_mobile::term_rights(&d, terminal, change)
                } else {
                    Err("term.rights unsupported: term.rights.mobile was not negotiated".into())
                },
            ),
            ClientMsg::TermRights { terminal, change } => {
                let mut reg = d.reg.lock().unwrap();
                // Slice 6: a person's grant of a removal is answered once it is carried out.
                if let Some(claim) = super::ring_admin::removal_grant(
                    &d,
                    &reg,
                    self.role,
                    self.ingress,
                    self.peer_pid,
                    terminal,
                    &change,
                ) {
                    drop(reg);
                    super::ring_admin::finish_grant(&d, claim, self.ob.clone(), id);
                    return;
                }
                let r = match role::listed(&reg, self.role, &terminal).cloned() {
                    // A Terminal that is gone: the code the Desktop maps (slice 4).
                    Err(_) if !reg.terminals.contains_key(&terminal) => {
                        Err(xshell_protocol::agent_control::AgentError::new(
                            xshell_protocol::agent_control::ErrorCode::UnknownTerminal,
                            format!("unknown terminal {terminal}"),
                        )
                        .wire())
                    }
                    Err(e) => Err(e),
                    // R2: a change only a person may make, from a connection a person can be at.
                    Ok(t) => super::rights_person::check_change(
                        &d,
                        &reg,
                        self.ingress,
                        self.peer_pid,
                        &change,
                    )
                    .map_err(|e| e.wire())
                    .and_then(|()| {
                        super::rights::change(
                            &d,
                            &mut reg,
                            &xshell_protocol::agent_control::Grantor::Desktop,
                            &t,
                            change,
                        )
                        .map_err(String::from)
                    })
                    .and_then(|r| serde_json::to_value(r).map_err(|e| e.to_string())),
                };
                drop(reg);
                reply(&self.ob, id, r);
            }
            // Daemons meet as Peers (ADR-0023): `peer.*` only ever on a Peer connection, which
            // never reaches this dispatcher (`peer_serve`).
            ClientMsg::PeerOp { .. }
            | ClientMsg::PeerForget { .. }
            | ClientMsg::PeerLinks { .. } => reply(
                &self.ob,
                id,
                Err(xshell_protocol::agent_control::AgentError::new(
                    xshell_protocol::agent_control::ErrorCode::Unsupported,
                    "peer requests are carried only by a Peer connection",
                )
                .wire()),
            ),
            // One Terminal's rights as held now, under the registry lock (a Mobile: only a
            // Terminal it sees, without requests).
            ClientMsg::TermRightsRead { terminal } => {
                let reg = d.reg.lock().unwrap();
                let unknown = || {
                    xshell_protocol::agent_control::AgentError::new(
                        xshell_protocol::agent_control::ErrorCode::UnknownTerminal,
                        format!("unknown terminal {terminal}"),
                    )
                    .wire()
                };
                let r = match role::listed(&reg, self.role, &terminal).cloned() {
                    Err(_) if !reg.terminals.contains_key(&terminal) => Err(unknown()),
                    // A Terminal a Mobile is not shown reads exactly like one that is gone
                    // (final review, finding 1).
                    Err(_) if self.role == Role::Mobile => Err(unknown()),
                    Err(e) => Err(e),
                    Ok(t) => {
                        let mut read = super::peer_rights::read(&reg, &t);
                        if self.role == Role::Mobile {
                            // The Mobile projection of the lists (`rights_mobile::Shown`) on
                            // every field; nothing across Hosts (a Mobile writes no rights
                            // across Hosts): no slots, no Control records, no held Control.
                            read.rights =
                                super::rights_mobile::Shown::of(&reg).rights(&read.rights);
                            read.slots.clear();
                            read.control.clear();
                            read.held_control = None;
                        }
                        serde_json::to_value(read).map_err(|e| e.to_string())
                    }
                };
                drop(reg);
                reply(&self.ob, id, r);
            }
            // Control across Hosts, a person's at a computer Desktop (`role::check` refused it
            // from a Mobile and a Peer).
            // Turning Control on is a person's (R2), like `control on` on this Host.
            ClientMsg::RingControl { change } => {
                let person = match change {
                    xshell_protocol::peer::ControlChange::Set { .. } => {
                        let reg = d.reg.lock().unwrap();
                        super::rights_person::check(&d, &reg, self.ingress, self.peer_pid)
                    }
                    _ => Ok(()),
                };
                let r = person.and_then(|()| super::peer_ops::ring_control(&d, change));
                reply(&self.ob, id, r.map_err(|e| e.wire()));
            }
            // A Desktop delivered a Control removal this Host owed another Host (final review,
            // finding 2): a person's (an agent must not clear its own debt).
            ClientMsg::TermControlRemoved {
                terminal,
                host,
                generation,
            } => {
                let person = {
                    let reg = d.reg.lock().unwrap();
                    super::rights_person::check(&d, &reg, self.ingress, self.peer_pid)
                };
                let r = person.and_then(|()| {
                    super::peer_rights::control_removed(&d, terminal, &host, generation)
                });
                reply(&self.ob, id, r.map_err(|e| e.wire()));
            }
            // A Desktop is about to send this Host's Control generation to Host `host` (last
            // review, B): a person's, checked against Control here under the registry lock.
            ClientMsg::TermControlSent {
                terminal,
                host,
                generation,
            } => {
                let person = {
                    let reg = d.reg.lock().unwrap();
                    super::rights_person::check(&d, &reg, self.ingress, self.peer_pid)
                };
                let r = person.and_then(|()| {
                    super::peer_rights::control_sent(&d, terminal, &host, generation)
                });
                reply(&self.ob, id, r.map_err(|e| e.wire()));
            }
            ClientMsg::DesktopRingAdminResult { op, outcome } => {
                let r = super::ring_admin::result(&d, self.id, op, outcome).map(|()| Value::Null);
                reply(&self.ob, id, r);
            }
            ClientMsg::DesktopRingAdminCheck { op } => {
                let r = super::ring_admin::check(&d, self.id, op)
                    .map(|lease| json!({ "leaseMs": lease }))
                    .map_err(|e| e.wire());
                reply(&self.ob, id, r);
            }
            ClientMsg::DesktopOrigin { pid } => {
                let reg = d.reg.lock().unwrap();
                let r = super::rights_person::origin(&d, &reg, self.ingress, self.peer_pid, pid)
                    .map(|inside| json!({ "inTerminal": inside }))
                    .map_err(|e| e.wire());
                drop(reg);
                reply(&self.ob, id, r);
            }
            ClientMsg::DaemonUpgrade => {
                // Before the lock: whether the Ring is connected (a trial build must be
                // again, C2).
                #[cfg(target_os = "linux")]
                let ring = super::ring_connected(&d);
                #[cfg(target_os = "linux")]
                let who = self.requester();
                let _settled = super::session_link::settle_all(&d);
                // Off Linux nothing in it can fail; the closure stays for the Linux path.
                #[cfg_attr(not(target_os = "linux"), allow(clippy::redundant_closure_call))]
                let prepared = (|| -> Result<(), String> {
                    let mut reg = d.reg.lock().unwrap();
                    if !reg.frozen {
                        // The last word on disk before the Terminals are ended.
                        d.persist(&reg);
                        // In place on Linux (S4): a `selected` naming another build gets a
                        // trial, so a broken one rolls back; a trial that cannot be prepared
                        // refuses the request and this Daemon keeps serving (P2-9). Without
                        // another build it restarts this build in place.
                        #[cfg(target_os = "linux")]
                        if crate::upgrade::in_place() {
                            match selected_other_build(&d.cfg.home) {
                                Some(target) => {
                                    // Amendment 14: from outside (the SSH bridge) another
                                    // build is started only when it is newer and its kept
                                    // signature verifies, as `daemon.upgrade-selected`.
                                    if who.outside {
                                        selected_allowed_from_outside(&d, who, &target)?;
                                    }
                                    crate::upgrade::begin(&d.cfg.home, &target, ring, None)?
                                }
                                None => crate::upgrade::restart(&d.cfg.home),
                            }
                        }
                        d.freeze(&mut reg);
                    }
                    Ok(())
                })();
                if let Err(e) = prepared {
                    reply(&self.ob, id, Err(e));
                    return;
                }
                reply(&self.ob, id, Ok(Value::Null));
                let d2 = d.clone();
                let _ = std::thread::Builder::new()
                    .name("upgrade".into())
                    .spawn(move || d2.exit(ExitReason::Upgrade));
            }
        }
    }
}

/// `daemon.update-info`: this Daemon's target and limits, and the last rollback.
fn update_info(d: &Daemon) -> Result<Value, String> {
    let target =
        xshell_protocol::build::host_triple(crate::cli::uname_os(), std::env::consts::ARCH)?;
    #[cfg(unix)]
    let last_failure = xshell_hostlink::trial::failure(&d.cfg.home, now_ms());
    #[cfg(not(unix))]
    let last_failure = {
        let _ = d;
        None
    };
    Ok(json!(xshell_protocol::msg::UpdateInfo {
        target: target.into(),
        max_bytes: xshell_protocol::msg::STAGE_MAX_BYTES,
        max_chunk: xshell_protocol::msg::STAGE_MAX_CHUNK,
        last_failure,
        desktop_max_bytes: super::desktop::offered(d)
            .then_some(xshell_protocol::msg::STAGE_DESKTOP_MAX_BYTES),
    }))
}

/// The install directory `selected` names, when it is a valid install of another build
/// than this one.
#[cfg(target_os = "linux")]
fn selected_other_build(home: &std::path::Path) -> Option<String> {
    let root = xshell_core::server::server_root(home);
    let text = std::fs::read_to_string(root.join(xshell_core::server::SELECTED)).ok()?;
    let name = text.lines().next()?.trim().to_string();
    (name != crate::upgrade::own_dir()
        && xshell_core::server::valid_install(&root, &name).is_some())
    .then_some(name)
}

/// A plain `daemon.upgrade` from outside that would start the `selected` build `dir`: that
/// build must report a newer version and keep a signature that verifies (amendment 14).
#[cfg(target_os = "linux")]
fn selected_allowed_from_outside(
    d: &Arc<Daemon>,
    who: super::staging::Requester,
    dir: &str,
) -> Result<(), String> {
    let root = xshell_core::server::server_root(&d.cfg.home);
    let file = xshell_core::server::valid_install(&root, dir)
        .ok_or_else(|| format!("{dir} is not installed"))?;
    super::staging::verify_installed(d, &file)?;
    let (v, b) = crate::stage::native_identity(&file).map_err(|e| e.to_string())?;
    let b = b.ok_or("the selected build reports no build")?;
    if xshell_protocol::build::install_dir_name(&v, Some(&b)) != dir {
        return Err("the selected build reports another version or build".into());
    }
    let current = semver::Version::parse(env!("CARGO_PKG_VERSION")).map_err(|e| e.to_string())?;
    let target = semver::Version::parse(&v).map_err(|e| e.to_string())?;
    super::staging::check_target_version(who, &target, &current, &b)
}

/// `daemon.upgrade-selected` on an always-on Linux Daemon (S4): the installed build must
/// report exactly the requested identity and be newer or another build of this version;
/// the requester is checked again (C8); then, under the registry lock, the records are
/// saved, the trial opened (`selected` written) and the Daemon frozen. The worker the
/// returned sender starts makes it exit for the in-place re-exec.
#[cfg(target_os = "linux")]
fn selected_linux(
    d: &Arc<Daemon>,
    who: super::staging::Requester,
    version: &str,
    build: &xshell_protocol::build::BuildId,
    desktop: Option<&str>,
    channel: Option<&str>,
) -> Result<std::sync::mpsc::Sender<()>, String> {
    if d.cfg.gui_bound.is_some() || !crate::upgrade::in_place() {
        return Err(UPGRADE_REFUSED.into());
    }
    // Slice 4: the Desktop build prepared for this machine goes with the trial.
    let desktop = match desktop {
        None => None,
        Some(v) => {
            if !super::desktop::offered(d) {
                return Err("this xshelld does not update the xshell app".into());
            }
            let to = semver::Version::parse(v).map_err(|e| e.to_string())?;
            // Amendment 16: both parts fit the channel (omitted: stable).
            let daemon = semver::Version::parse(version).map_err(|e| e.to_string())?;
            super::desktop::check_channel(channel, &[&daemon, &to])?;
            if xshell_hostlink::desktop_install::prepared(&d.cfg.home).as_ref() != Some(&to) {
                return Err(xshell_protocol::msg::UPDATE_DESKTOP_NOT_NEWER.into());
            }
            Some(crate::upgrade::DesktopPlan {
                to,
                channel: channel.map(str::to_string),
            })
        }
    };
    let dir = xshell_protocol::build::install_dir_name(version, Some(build));
    let root = xshell_core::server::server_root(&d.cfg.home);
    let file = xshell_core::server::valid_install(&root, &dir)
        .ok_or_else(|| format!("{dir} is not installed"))?;
    // C8: before the installed build runs at all.
    super::staging::authorized(d, who)?;
    // Amendment 9/14: from outside (the Relay, the SSH bridge) only a build whose kept
    // signature verifies; this machine's own Desktop is exempt.
    if who.outside {
        super::staging::verify_installed(d, &file)?;
    }
    // Refused at once while the previous update is on trial (`upgrade::begin` checks again
    // under the trial lock).
    if xshell_hostlink::trial::open(&d.cfg.home) {
        return Err(xshell_protocol::msg::UPDATE_ON_TRIAL.into());
    }
    let (v, b) = crate::stage::native_identity(&file).map_err(|e| e.to_string())?;
    if v != version || !b.is_some_and(|b| b.same(build)) {
        return Err("installed target identity differs".into());
    }
    let current = semver::Version::parse(env!("CARGO_PKG_VERSION")).map_err(|e| e.to_string())?;
    let target = semver::Version::parse(version).map_err(|e| e.to_string())?;
    super::staging::check_target_version(who, &target, &current, build)?;
    d.test_point(Uuid::nil(), TestPoint::UpgradeBeforeCommit);
    super::staging::authorized(d, who)?;
    let ring = super::ring_connected(d);
    let _settled = super::session_link::settle_all(d);
    let mut reg = d.reg.lock().unwrap();
    if reg.frozen || d.exiting.load(std::sync::atomic::Ordering::SeqCst) {
        return Err("daemon update busy".into());
    }
    if d.test_point(Uuid::nil(), TestPoint::UpgradeWorker) {
        return Err("cannot start selected-update worker".into());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = d.clone();
    std::thread::Builder::new()
        .name("selected-upgrade".into())
        .spawn(move || {
            if rx.recv().is_ok() {
                worker.test_point(Uuid::nil(), TestPoint::UpgradeCommitted);
                worker.exit(ExitReason::Upgrade);
            }
        })
        .map_err(|e| e.to_string())?;
    d.try_persist(&reg)?;
    crate::upgrade::begin(&d.cfg.home, &dir, ring, desktop.as_ref())?;
    d.freeze(&mut reg);
    Ok(tx)
}

/// The answer to a Close whose save was put in place: success, also when its durability
/// could not be confirmed (logged): the Close has taken effect and is in the state file.
/// Close listed Terminal `t` (registry locked, not frozen, not already closing): an exited
/// one is removed, a live one marked closing and ended. Its rights end with it, on both
/// ends of every Link, in the same save; a save that did not take changes nothing.
pub(super) fn close_listed(
    d: &Arc<Daemon>,
    reg: &mut Registry,
    t: Arc<Terminal>,
) -> Result<Value, String> {
    let terminal = t.id;
    let rights = t.rights();
    // The cleanup it owes other Hosts, durable before the close is (review of B2, finding 3).
    super::peer_rights::owe_before_close(d, reg, terminal, &rights)?;
    // The Links it ends: no write they allowed is left once this is answered.
    let fence = d.agent_ops.fence.change();
    if t.is_exited() {
        // Nothing left to signal; the pid may already be reused. A close that cannot
        // remove the record is refused (A15).
        let undo = super::rights::on_closed(reg, terminal);
        reg.terminals.remove(&terminal);
        match d.commit_staged(reg, None, d.stage_settings()) {
            Err(SaveError::NotSaved(e)) => {
                reg.terminals.insert(terminal, t);
                undo.rollback();
                drop(fence);
                super::peer_rights::unowe(d, reg, terminal);
                Err(e)
            }
            r => {
                drop(fence);
                super::peer_rights::deliver_soon(d);
                d.touch_idle(reg);
                d.broadcast_terminals(reg);
                d.replies.closed(terminal);
                d.attribution.forget(terminal);
                super::agent::forget_mcp_config(&d.cfg, terminal);
                close_saved(terminal, r)
            }
        }
    } else {
        // The intent first, in the state file: a restart before the process has ended ends
        // it and does not start it again.
        t.set_close_intent(true);
        let undo = super::rights::on_closed(reg, terminal);
        match d.commit_staged(reg, None, d.stage_settings()) {
            Err(SaveError::NotSaved(e)) => {
                t.set_close_intent(false);
                undo.rollback();
                drop(fence);
                super::peer_rights::unowe(d, reg, terminal);
                Err(e)
            }
            r => {
                drop(fence);
                super::peer_rights::deliver_soon(d);
                if !undo.is_empty() {
                    d.broadcast_terminals(reg);
                }
                t.kill(d.cfg.kill_grace);
                // Its waiting replies are returned (`ended`) at once.
                d.replies.kick(terminal);
                close_saved(terminal, r)
            }
        }
    }
}

fn close_saved(terminal: Uuid, r: Result<(), SaveError>) -> Result<Value, String> {
    if let Err(e) = r {
        crate::log!(
            "WARN",
            "terminal {terminal} closed, but its save is not confirmed durable: {}",
            String::from(e)
        );
    }
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::offered;
    use xshell_protocol::cap::{
        DAEMON_DESKTOP_OWNED, DAEMON_STAGE, DAEMON_UPDATE_CHANNEL, DAEMON_UPDATE_LATEST,
        DAEMON_UPGRADE_SELECTED,
    };

    fn cfg(gui_bound: bool, selected_restart: bool) -> super::super::Config {
        let home = std::path::PathBuf::from("/nonexistent-xshell-test-home");
        let paths = crate::paths::resolve(&home, None, Some(std::path::Path::new("/nonexistent")));
        let mut c = super::super::Config::new(home, paths);
        c.gui_bound = gui_bound.then_some(super::super::GuiBound { parent_pid: 1 });
        c.supports_selected_restart = selected_restart;
        c
    }

    /// The update capabilities per platform and mode (rjw.9 D2): an always-on Linux Daemon
    /// and a GUI-bound Windows one with selected restart take updates over the link (stage,
    /// update-latest, upgrade-selected); nothing else does. Desktop-owned follows the mode
    /// only. Hiding `daemon.stage` hides `daemon.update-latest` too.
    #[test]
    fn update_capabilities_per_platform_and_mode() {
        let linux = cfg!(target_os = "linux");
        let windows = cfg!(windows);
        // (gui-bound, selected restart) -> whether it updates over the link
        for (gui, sr, updates) in [
            (false, false, linux),
            (true, false, false),
            (true, true, windows),
        ] {
            let c = cfg(gui, sr);
            for cap in [
                DAEMON_STAGE,
                DAEMON_UPDATE_LATEST,
                DAEMON_UPDATE_CHANNEL,
                DAEMON_UPGRADE_SELECTED,
            ] {
                assert_eq!(offered(&c, cap), updates, "{cap} gui={gui} sr={sr}");
            }
            assert_eq!(offered(&c, DAEMON_DESKTOP_OWNED), gui, "gui={gui} sr={sr}");
        }
        let mut c = cfg(!linux, windows);
        c.hide_capabilities = vec![DAEMON_STAGE.into()];
        assert!(!offered(&c, DAEMON_STAGE));
        assert!(!offered(&c, DAEMON_UPDATE_LATEST));
        assert!(!offered(&c, DAEMON_UPDATE_CHANNEL));
    }

    /// Slice 5: a GUI-bound Daemon in owner mode offers machine updates and a channel, but
    /// no staging, release download or selected restart (also when selected restart was
    /// asked for); without GUI binding there is no owner mode. Hiding the machine
    /// capability hides it. Only the Desktop of the starting process listing it is the owner.
    #[test]
    fn owner_mode_capabilities_and_owner_identity() {
        use super::super::Role;
        use xshell_protocol::cap::DAEMON_UPDATE_MACHINE;
        for sr in [false, true] {
            let mut c = cfg(true, sr);
            c.owner_updates = true;
            for cap in [
                DAEMON_UPDATE_MACHINE,
                DAEMON_UPDATE_CHANNEL,
                DAEMON_DESKTOP_OWNED,
            ] {
                assert!(offered(&c, cap), "{cap} sr={sr}");
            }
            for cap in [DAEMON_STAGE, DAEMON_UPDATE_LATEST, DAEMON_UPGRADE_SELECTED] {
                assert!(!offered(&c, cap), "{cap} sr={sr}");
            }
            assert!(super::is_owner(&c, Role::Desktop, Some(1), true));
            assert!(
                !super::is_owner(&c, Role::Desktop, Some(2), true),
                "another process"
            );
            assert!(
                !super::is_owner(&c, Role::Desktop, None, true),
                "unknown process"
            );
            assert!(
                !super::is_owner(&c, Role::Desktop, Some(1), false),
                "no capability"
            );
            assert!(!super::is_owner(&c, Role::Mobile, Some(1), true));
            c.hide_capabilities = vec![DAEMON_UPDATE_MACHINE.into()];
            assert!(!offered(&c, DAEMON_UPDATE_MACHINE));
        }
        let mut c = cfg(false, false);
        c.owner_updates = true;
        assert!(!super::owner_mode(&c));
        assert!(!super::is_owner(&c, Role::Desktop, Some(1), true));
        let c = cfg(true, false);
        assert!(!offered(&c, DAEMON_UPDATE_MACHINE), "without the flag");
        assert!(!super::is_owner(&c, Role::Desktop, Some(1), true));
    }
}
