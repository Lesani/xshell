//! Sending a signed release build to a Daemon over its link (`daemon.stage-*`, capability
//! `daemon.stage`; ADR-0019, D13 of ADR-0022): no SSH, so it works for a Ring Host reached
//! through the Relay. The Daemon checks everything again, the signature first; this side
//! only keeps the pieces in order.

use crate::errors::HostError;
use crate::link::Link;
use crate::release::{SignedBuild, SignedDesktop};
use base64::Engine;
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;
use xshell_protocol::build::install_dir_name;
use xshell_protocol::build::BuildId;
use xshell_protocol::msg::{
    ClientMsg, StageArtefact, StageBegun, StageCommitted, StageReceived, UpdateInfo,
    STAGE_DESKTOP_MAX_BYTES, STAGE_MAX_BYTES,
};

/// Bytes per `daemon.stage-chunk`.
pub const CHUNK: usize = 256 * 1024;
/// Chunks sent before their answers come back.
pub const IN_FLIGHT: usize = 4;
/// One answer may take this long (a slow disk, the Relay).
const STEP_TIMEOUT: Duration = Duration::from_secs(60);
/// Commit runs the build once (`--version`, at most 10 s on the Daemon).
const COMMIT_TIMEOUT: Duration = Duration::from_secs(90);

/// Send `msg` and wait for its answer.
fn ask(link: &Link, msg: ClientMsg, timeout: Duration) -> Result<Value, HostError> {
    let (tx, rx) = mpsc::channel();
    link.request(
        msg,
        timeout,
        Box::new(move |r| {
            let _ = tx.send(r);
        }),
    )?;
    rx.recv_timeout(timeout + Duration::from_secs(5))
        .unwrap_or_else(|_| Err(HostError::offline("the Host did not answer in time")))
}

fn parse<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, HostError> {
    serde_json::from_value(v)
        .map_err(|e| HostError::offline(format!("unexpected answer from the Host: {e}")))
}

/// `daemon.update-info`.
pub fn update_info(link: &Link) -> Result<UpdateInfo, HostError> {
    parse(ask(link, ClientMsg::DaemonUpdateInfo, STEP_TIMEOUT)?)
}

/// Why sending a build did not work, for the status line.
#[derive(Debug)]
pub enum StageError {
    /// The build cannot be sent to this Host (too large for it).
    NoBuild {
        target: String,
        detail: String,
    },
    Failed(HostError),
}

impl From<HostError> for StageError {
    fn from(e: HostError) -> Self {
        StageError::Failed(e)
    }
}

/// Send `build` with its signature to the Daemon behind `link` (whose `daemon.update-info`
/// answer is `info`) and install it there (not selected). `between` runs before every step
/// and stops the send when it fails (a cancelled update, a changed link). Returns the
/// install directory.
pub fn stage_over_link(
    link: &Arc<Link>,
    info: &UpdateInfo,
    build: &SignedBuild,
    between: &dyn Fn() -> Result<(), HostError>,
) -> Result<String, StageError> {
    let piece = Piece {
        version: &build.version,
        build: Some(&build.build),
        bytes: &build.bytes,
        sha256: &build.sha256,
        signature: &build.signature,
    };
    stage_piece(link, info, piece, None, None, between).map(|c| c.dir)
}

/// Send the xshell app build `desktop` to the Daemon behind `link` (artefact `desktop`,
/// capability `daemon.update-machine`, slice 4): it prepares it beside the registered
/// AppImage, replaced only by a later `daemon.upgrade-selected` or `daemon.desktop-apply`.
/// Returns what the commit names (the version).
pub fn stage_desktop_over_link(
    link: &Arc<Link>,
    info: &UpdateInfo,
    desktop: &SignedDesktop,
    between: &dyn Fn() -> Result<(), HostError>,
) -> Result<String, StageError> {
    let piece = Piece {
        version: &desktop.version,
        build: None,
        bytes: &desktop.bytes,
        sha256: &desktop.sha256,
        signature: &desktop.signature,
    };
    stage_piece(
        link,
        info,
        piece,
        Some(StageArtefact::Desktop),
        None,
        between,
    )
    .map(|c| c.dir)
}

/// Send the Windows installer `installer` to a Daemon its owning Desktop runs (artefact
/// `windows-installer`, slice 5): the Daemon verifies it and hands it to that Desktop, which
/// verifies it again and holds it. `channel` is the Release Channel that Desktop adopts once
/// the installer has installed. Returns the owner operation a `daemon.update-commit` names.
pub fn stage_installer_over_link(
    link: &Arc<Link>,
    info: &UpdateInfo,
    installer: &SignedDesktop,
    channel: Option<String>,
    between: &dyn Fn() -> Result<(), HostError>,
) -> Result<Uuid, StageError> {
    let piece = Piece {
        version: &installer.version,
        build: None,
        bytes: &installer.bytes,
        sha256: &installer.sha256,
        signature: &installer.signature,
    };
    let c = stage_piece(
        link,
        info,
        piece,
        Some(StageArtefact::WindowsInstaller),
        channel,
        between,
    )?;
    match (c.owner, c.op) {
        (true, Some(op)) => Ok(op),
        _ => {
            Err(HostError::offline("the Host did not hand the installer to its xshell app").into())
        }
    }
}

/// What one stage carries.
struct Piece<'a> {
    version: &'a str,
    /// A Daemon build's stamp; `None` for the xshell app (ignored by the Daemon).
    build: Option<&'a BuildId>,
    bytes: &'a [u8],
    sha256: &'a str,
    signature: &'a str,
}

fn stage_piece(
    link: &Arc<Link>,
    info: &UpdateInfo,
    piece: Piece<'_>,
    artefact: Option<StageArtefact>,
    channel: Option<String>,
    between: &dyn Fn() -> Result<(), HostError>,
) -> Result<StageCommitted, StageError> {
    let bytes = piece.bytes;
    let max = match artefact {
        None => info.max_bytes.min(STAGE_MAX_BYTES),
        Some(StageArtefact::Desktop | StageArtefact::WindowsInstaller) => info
            .desktop_max_bytes
            .unwrap_or(0)
            .min(STAGE_DESKTOP_MAX_BYTES),
    };
    if bytes.is_empty() || bytes.len() as u64 > max {
        return Err(StageError::NoBuild {
            target: info.target.clone(),
            detail: format!(
                "the build is {} bytes; the Host takes at most {max}",
                bytes.len()
            ),
        });
    }
    between()?;
    let begun: StageBegun = parse(ask(
        link,
        ClientMsg::DaemonStageBegin {
            version: piece.version.to_string(),
            // Ignored for the xshell app; the field is required on the wire.
            build: piece.build.cloned().unwrap_or(BuildId {
                commit: "000000000000".into(),
                dirty: None,
                time: 0,
            }),
            sha256: piece.sha256.to_string(),
            length: bytes.len() as u64,
            signature: Some(piece.signature.to_string()),
            artefact,
            channel,
        },
        STEP_TIMEOUT,
    )?)?;
    // A Daemon build commits into its install directory; the xshell app names its version.
    let dir = match piece.build {
        Some(b) => install_dir_name(piece.version, Some(b)),
        None => piece.version.to_string(),
    };
    if begun.installed {
        return Ok(StageCommitted {
            dir,
            owner: false,
            op: None,
        });
    }
    // An installer's commit waits for the owning Desktop to verify and hold it.
    let commit_timeout = if artefact == Some(StageArtefact::WindowsInstaller) {
        Duration::from_secs(xshell_protocol::msg::OWNER_UPDATE_WAIT_SECS) + COMMIT_TIMEOUT
    } else {
        COMMIT_TIMEOUT
    };
    let stage = begun
        .stage
        .ok_or_else(|| HostError::offline("the Host started no update stage"))?;
    let sent = send_chunks(link, stage, bytes, info.max_chunk, between).and_then(|()| {
        between()?;
        let c: StageCommitted = parse(ask(
            link,
            ClientMsg::DaemonStageCommit { stage },
            commit_timeout,
        )?)?;
        Ok(c)
    });
    match sent {
        Ok(c) if c.dir == dir => Ok(c),
        Ok(c) => Err(HostError::offline(format!("the Host installed {}, not {dir}", c.dir)).into()),
        Err(e) => {
            // Best effort: the Daemon also drops it when the link closes or goes idle.
            let _ = link.request(
                ClientMsg::DaemonStageAbort { stage },
                STEP_TIMEOUT,
                Box::new(|_| {}),
            );
            Err(e.into())
        }
    }
}

/// The chunks in order, at most [`IN_FLIGHT`] unanswered; every answer must name the bytes
/// received so far.
fn send_chunks(
    link: &Arc<Link>,
    stage: Uuid,
    bytes: &[u8],
    max_chunk: u64,
    between: &dyn Fn() -> Result<(), HostError>,
) -> Result<(), HostError> {
    let size = CHUNK.min(max_chunk.max(1) as usize);
    let (tx, rx) = mpsc::channel::<(u64, Result<Value, HostError>)>();
    let mut waiting: VecDeque<u64> = VecDeque::new();
    let mut offset = 0usize;
    while offset < bytes.len() || !waiting.is_empty() {
        while offset < bytes.len() && waiting.len() < IN_FLIGHT {
            between()?;
            let end = (offset + size).min(bytes.len());
            let data = base64::engine::general_purpose::STANDARD.encode(&bytes[offset..end]);
            let tx = tx.clone();
            let expect = end as u64;
            link.request(
                ClientMsg::DaemonStageChunk {
                    stage,
                    offset: offset as u64,
                    data,
                },
                STEP_TIMEOUT,
                Box::new(move |r| {
                    let _ = tx.send((expect, r));
                }),
            )?;
            waiting.push_back(expect);
            offset = end;
        }
        let (got_for, r) = rx
            .recv_timeout(STEP_TIMEOUT + Duration::from_secs(5))
            .map_err(|_| HostError::offline("the Host did not answer in time"))?;
        let received: StageReceived = parse(r?)?;
        let expect = waiting
            .pop_front()
            .ok_or_else(|| HostError::offline("an unexpected answer from the Host"))?;
        if got_for != expect || received.received != expect {
            return Err(HostError::offline(format!(
                "the Host received {} bytes, expected {expect}",
                received.received
            )));
        }
    }
    Ok(())
}
