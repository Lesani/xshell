//! The agent surface (ADR-0023): `agent.op` from `xshelld ctl` and `xshelld mcp` on this
//! Host's local socket. A connection whose hello lists `agent.surface` is served here and
//! nowhere else: it is not registered as a client, is sent no `terminals` list and no
//! broadcast, and may send `agent.op` only.
//!
//! Each operation binds its caller first (`super::rights_caller`), then checks the right it
//! needs against the records (`super::rights`), and is logged in one audit line without
//! the text, names or reasons it carries.

use super::outbox::Outbox;
use super::registry::Daemon;
use super::rights_caller::{self, Caller};
use super::ConnId;
use serde_json::Value;
use std::io::Read;
use std::sync::Arc;
use std::time::Instant;
use xshell_protocol::agent_control::{
    AgentError, AgentOp, CallerClaim, CallerKind, ErrorCode, Whoami,
};
use xshell_protocol::frame::{read_frame, Frame, MAX_FRAME_LEN};
use xshell_protocol::msg::{decode_inbound, ClientMsg, DecodeError, Inbound};

fn err(code: ErrorCode, message: impl Into<String>) -> AgentError {
    AgentError::new(code, message)
}

/// One connection of the agent surface.
pub(crate) struct Surface {
    pub d: Arc<Daemon>,
    pub ob: Arc<Outbox>,
    pub conn: ConnId,
    /// Whether it is this Host's own: a direct local connection, or `xshelld ctl`/`mcp`.
    /// The SSH bridge and the Relay are not.
    pub local: bool,
    /// The process at the other end, when known.
    pub pid: Option<u32>,
}

impl Surface {
    /// Serve the connection until it ends.
    pub fn serve(&self, reader: &mut impl Read) {
        loop {
            match read_frame(reader, MAX_FRAME_LEN) {
                Ok(Some(Frame::Json(j))) => match decode_inbound(&j) {
                    Ok(Inbound {
                        id,
                        msg: ClientMsg::AgentOp { caller, op },
                    }) => {
                        let r = self.op(caller.as_ref(), op);
                        super::conn::reply(&self.ob, id, r.map_err(|e| e.wire()));
                    }
                    Ok(Inbound { id, .. }) => super::conn::reply(
                        &self.ob,
                        id,
                        Err(err(
                            ErrorCode::Unsupported,
                            "this connection carries agent.op only",
                        )
                        .wire()),
                    ),
                    Err(DecodeError::Malformed(e)) => {
                        crate::log!(
                            "INFO",
                            "agent surface {}: malformed message ({e}); closing",
                            self.conn
                        );
                        break;
                    }
                    Err(
                        e @ (DecodeError::UnknownType { id, .. } | DecodeError::Invalid { id, .. }),
                    ) => super::conn::reply(
                        &self.ob,
                        id,
                        Err(err(ErrorCode::BadRequest, e.to_string()).wire()),
                    ),
                },
                Ok(Some(Frame::Unknown { .. })) => {}
                Ok(Some(Frame::Output { .. })) | Ok(None) | Err(_) => break,
            }
            if !self.ob.is_open() {
                break;
            }
        }
    }

    /// One operation: bound, authorized, done and logged.
    fn op(&self, claim: Option<&CallerClaim>, op: AgentOp) -> Result<Value, AgentError> {
        let t0 = Instant::now();
        let name = op.name();
        let mut who = "-".to_string();
        let mut target = "-".to_string();
        let r = self.run(claim, op, &mut who, &mut target);
        let outcome = match &r {
            Ok(_) => "ok",
            Err(e) => e.code.as_str(),
        };
        crate::log!(
            "INFO",
            "agent-op caller={who} op={name} target={target} outcome={outcome} ms={}",
            t0.elapsed().as_millis()
        );
        r
    }

    fn run(
        &self,
        claim: Option<&CallerClaim>,
        op: AgentOp,
        who: &mut String,
        _target: &mut String,
    ) -> Result<Value, AgentError> {
        if !self.local {
            return Err(err(
                ErrorCode::NotLocal,
                "the agent surface is served on this Host's own socket only",
            ));
        }
        let caller = {
            let reg = self.d.reg.lock().unwrap();
            if reg.closed {
                return Err(err(ErrorCode::ShuttingDown, "xshelld is exiting"));
            }
            rights_caller::bind(&reg, claim, self.pid)?
        };
        *who = caller.audit();
        match op {
            AgentOp::Whoami => to_value(whoami(&self.d, &caller)),
            other => Err(err(
                ErrorCode::Unsupported,
                format!("{} is not supported yet", other.name()),
            )),
        }
    }
}

fn to_value<T: serde::Serialize>(v: T) -> Result<Value, AgentError> {
    serde_json::to_value(v).map_err(|e| err(ErrorCode::Failed, e.to_string()))
}

/// The Tab name of a Terminal: its custom name, else the Desktop's title.
pub(crate) fn tab_name(meta: &serde_json::Map<String, Value>) -> Option<String> {
    xshell_protocol::terminal_meta::custom_title(meta)
        .or_else(|| meta.get("title").and_then(Value::as_str))
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty())
}

fn whoami(d: &Daemon, caller: &Caller) -> Whoami {
    let host = d.ring.sign_key_if_any();
    let host_name = super::ring::host_name();
    match caller {
        Caller::User { .. } => Whoami {
            kind: CallerKind::User,
            host,
            host_name,
            terminal: None,
            run: None,
            name: None,
            agent: None,
            project: None,
            agent_terminal: false,
        },
        Caller::Terminal { t, run } => {
            let info = t.info();
            Whoami {
                kind: CallerKind::Terminal,
                host,
                host_name,
                terminal: Some(t.id),
                run: Some(*run),
                name: tab_name(&info.meta),
                agent: info.spec.agent.clone(),
                project: Some(info.spec.cwd.clone()),
                agent_terminal: super::rights::is_agent(&info.spec),
            }
        }
    }
}
