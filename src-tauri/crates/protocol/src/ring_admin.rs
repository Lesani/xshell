//! Ring administration by agents (ADR-0023, slice 6, #178): what the agent surface answers
//! for `ring-*` operations and what a Daemon asks of the computer Desktop on its local
//! socket (`desktop.ring-admin`), which carries them out.
//!
//! A Daemon cannot enroll devices or remove active ones. An agent's Ring operation is checked
//! by the Daemon (Control, limits) and then carried out by a Desktop connected to it on this
//! Host's local socket, through the same paths the Desktop's own UI uses.
//!
//! Every request to the Desktop is signed with the Daemon's Ring device key (R1) over the
//! operation id, the request, the Ring id, a fresh nonce the Desktop issued on that link for
//! that operation, and an expiry ([`signed_bytes`]). The Desktop verifies it against the
//! Daemon key of its own Computer Device in its verified Roster before it acts, and consumes
//! the nonce.
//!
//! Device Code words travel only in [`DeviceCodeWords`]: never printed by `Debug`, wiped
//! when dropped, never quoted in an error.

use serde::{Deserialize, Serialize};
use std::fmt;
use uuid::Uuid;

/// A removal request nobody answers ends `expired` this long after it was made (10 min).
pub const REMOVAL_TTL_MS: u64 = 10 * 60 * 1000;
/// `ring-removal` without `timeoutS` waits this long.
pub const REMOVAL_WAIT_DEFAULT_S: u64 = 30;
/// The longest a `ring-removal` waits.
pub const REMOVAL_WAIT_MAX_S: u64 = 600;
/// `ring-approve` per 10 minutes of one calling Terminal.
pub const APPROVES_PER_10_MIN: u32 = 5;
/// Refused codes (`code_refused`) of one Terminal in 10 minutes before it is
/// `rate_limited` for 10 minutes.
pub const APPROVE_FAILURES_PER_TERMINAL: u32 = 2;
/// Refused codes of the whole Daemon in a rolling minute before every `ring-approve` is
/// `rate_limited` until that minute is over.
pub const APPROVE_FAILURES_PER_DAEMON_MINUTE: u32 = 2;
/// `ring-update` per hour of one calling Terminal.
pub const UPDATES_PER_HOUR: u32 = 6;
/// How long a nonce the Desktop issued for one operation is good for.
pub const NONCE_TTL_MS: u64 = 30_000;
/// The longest a signed request is good for after it was signed.
pub const REQUEST_TTL_MS: u64 = 60_000;
/// The longest `reason` of a removal, in characters.
pub const REMOVAL_REASON_MAX_CHARS: usize = 500;

/// Device Code words as typed by the user: never shown by `Debug`, wiped when dropped,
/// serialized only where they must travel (the local socket).
#[derive(Clone, PartialEq, Eq, Default)]
pub struct DeviceCodeWords(String);

impl DeviceCodeWords {
    pub fn new(words: String) -> Self {
        DeviceCodeWords(words)
    }

    /// The words, for the one parse that needs them.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.trim().is_empty()
    }
}

impl fmt::Debug for DeviceCodeWords {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DeviceCodeWords(..)")
    }
}

/// Overwrite `bytes` so the compiler keeps the writes.
pub fn wipe(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: a valid, aligned, exclusive reference to one byte.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// Wipe a `String`'s bytes (all of its capacity in use).
pub fn wipe_string(s: &mut String) {
    // SAFETY: zero bytes are valid UTF-8.
    wipe(unsafe { s.as_bytes_mut() });
    s.clear();
}

impl Drop for DeviceCodeWords {
    fn drop(&mut self) {
        wipe_string(&mut self.0);
    }
}

impl Serialize for DeviceCodeWords {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for DeviceCodeWords {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d).map(DeviceCodeWords)
    }
}

/// Which kind of new device a `ring-approve` expects (R4: never one that would replace or
/// remove an existing enrollment, whatever is expected).
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum PairExpect {
    /// A headless Daemon (`xshelld pair`).
    Daemon,
    /// A computer with the xshell app (its Desktop and its Daemon).
    Computer,
}

// ── What the agent surface answers ──────────────────────────────────────

/// `ring-status`: the Ring as the Desktop on this Host sees it.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RingStatusView {
    pub in_ring: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ring: Option<RingSummary>,
    pub desktop: DesktopSummary,
    pub this_host: ThisHost,
    #[serde(default)]
    pub members: Vec<MemberView>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RingSummary {
    pub id: String,
    pub version: u64,
    pub relay: RelaySummary,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RelaySummary {
    pub url: String,
    pub hosted: bool,
    /// `connected`, `connecting`, `offline` or `unknown`.
    pub connection: String,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct DesktopSummary {
    pub name: String,
    pub version: String,
    /// The Release Channel: `stable` or `dev`.
    pub channel: String,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ThisHost {
    /// This Host's Daemon key (empty when it has none yet).
    pub key: String,
    pub name: String,
}

/// One Roster member.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct MemberView {
    pub key: String,
    pub name: String,
    /// `desktop`, `daemon` or `mobile`.
    pub role: String,
    /// The enrollment unit: `computer` (a Desktop and its Daemon), `daemon` or `mobile`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrollment: Option<String>,
    /// For a Desktop: the Daemon of the same computer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_key: Option<String>,
    pub this_computer: bool,
    /// `online`, `closed`, `unreachable`, `never` or `unknown`.
    pub presence: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_at_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<UpdateView>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct UpdateView {
    /// `current`, `available`, `running`, `failed`, `unavailable` or `unknown`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// `ring-approve`: who joined.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Approved {
    pub names: Vec<String>,
    pub version: u64,
}

/// An update `ring-update` started.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStarted {
    pub member: String,
    pub name: String,
    /// The version selected for it.
    pub version: String,
    /// The Release Channel it was selected from.
    pub channel: String,
}

/// A machine `ring-update` did not update, and why: `this-computer`, `current`, `offline`,
/// `unsupported`, `busy`, `unknown-version`, `not-a-host` or `failed`.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSkipped {
    pub member: String,
    pub name: String,
    pub reason: String,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct Updates {
    pub started: Vec<UpdateStarted>,
    pub skipped: Vec<UpdateSkipped>,
}

/// The device a removal is about.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RemovalMember {
    pub key: String,
    pub name: String,
    pub role: String,
    pub kind: String,
}

/// Where a removal is.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum RemovalPhase {
    /// Waiting for a person.
    Pending,
    /// A person approved it; the Desktop is removing the device.
    Removing,
    Removed,
    Declined,
    Expired,
    Failed,
    /// `ring-removal` waited `timeoutS` and the removal is still pending: call it again.
    Timeout,
}

/// `ring-remove` and `ring-removal`.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RemovalState {
    pub removal: Uuid,
    pub state: RemovalPhase,
    pub member: RemovalMember,
    pub expires_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RemovalError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<RemovalResume>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct RemovalError {
    pub code: String,
    pub message: String,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct RemovalResume {
    pub removal: Uuid,
}

// ── Daemon → Desktop ────────────────────────────────────────────────────

/// What a Daemon asks of its local Desktop (`desktop.ring-admin`).
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum RingAdminRequest {
    Status,
    Approve {
        code: DeviceCodeWords,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<PairExpect>,
    },
    /// Remove the enrollment unit `enrollment` of Ring `ring` that holds `member` (a sign
    /// key), only while it still does (`member_changed` otherwise).
    Remove {
        member: String,
        enrollment: String,
        ring: String,
    },
    /// Update the Daemons of `members` (canonical Roster keys), or every one (`all`).
    Update {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        members: Vec<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        all: bool,
    },
}

impl RingAdminRequest {
    pub fn kind(&self) -> &'static str {
        match self {
            RingAdminRequest::Status => "status",
            RingAdminRequest::Approve { .. } => "approve",
            RingAdminRequest::Remove { .. } => "remove",
            RingAdminRequest::Update { .. } => "update",
        }
    }
}

/// The signature over one request (R1).
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct RingAdminAuth {
    /// The Ring id the Daemon signs for.
    pub ring: String,
    /// The nonce the Desktop issued for this operation on this link.
    pub nonce: String,
    pub expires_at_ms: u64,
    /// The Daemon's Ring device sign key (b64u) and its Ed25519 signature over
    /// [`signed_bytes`].
    pub key: String,
    pub sig: String,
}

/// The bytes a Daemon signs for request `req` of operation `op` (R1). The request is
/// serialized with this crate's types, so both sides produce the same bytes. The returned
/// buffer holds Device Code words for an approval: [`wipe`] it after use.
pub fn signed_bytes(
    op: &Uuid,
    req: &RingAdminRequest,
    ring: &str,
    nonce: &str,
    expires_at_ms: u64,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(b"xshell ring-admin v1\n");
    out.extend_from_slice(op.to_string().as_bytes());
    out.push(b'\n');
    out.extend_from_slice(ring.as_bytes());
    out.push(b'\n');
    out.extend_from_slice(nonce.as_bytes());
    out.push(b'\n');
    out.extend_from_slice(expires_at_ms.to_string().as_bytes());
    out.push(b'\n');
    let mut body = serde_json::to_vec(req).unwrap_or_default();
    out.extend_from_slice(&body);
    wipe(&mut body);
    out
}

/// What the Desktop answers (`desktop.ring-admin-result`).
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum RingAdminOutcome {
    /// For a `desktop.ring-admin-nonce`: the nonce to sign the operation's request with.
    Nonce {
        nonce: String,
    },
    Status {
        status: Box<RingStatusView>,
    },
    Approved(Approved),
    Removed {
        version: u64,
    },
    Updates(Updates),
    /// Not done: one of [`REFUSED_CODES`].
    Refused {
        code: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
}

impl RingAdminOutcome {
    pub fn kind(&self) -> &'static str {
        match self {
            RingAdminOutcome::Nonce { .. } => "nonce",
            RingAdminOutcome::Status { .. } => "status",
            RingAdminOutcome::Approved(_) => "approved",
            RingAdminOutcome::Removed { .. } => "removed",
            RingAdminOutcome::Updates(_) => "updates",
            RingAdminOutcome::Refused { .. } => "refused",
        }
    }

    pub fn refused(code: &str, detail: impl Into<Option<String>>) -> Self {
        RingAdminOutcome::Refused {
            code: code.into(),
            detail: detail.into(),
        }
    }

    /// Whether this outcome answers `req` (R2: results are bound to the kind expected).
    pub fn answers(&self, req: &RingAdminRequest) -> bool {
        matches!(
            (self, req),
            (RingAdminOutcome::Refused { .. }, _)
                | (RingAdminOutcome::Status { .. }, RingAdminRequest::Status)
                | (
                    RingAdminOutcome::Approved(_),
                    RingAdminRequest::Approve { .. }
                )
                | (
                    RingAdminOutcome::Removed { .. },
                    RingAdminRequest::Remove { .. }
                )
                | (
                    RingAdminOutcome::Updates(_),
                    RingAdminRequest::Update { .. }
                )
        )
    }
}

/// The codes of [`RingAdminOutcome::Refused`].
pub const REFUSED_CODES: &[&str] = &[
    "not_owner",
    "busy",
    "not_in_ring",
    "offline",
    "uncertain",
    "conflict",
    "bad_code",
    "code_refused",
    "wrong_kind",
    "would_replace",
    "relay_busy",
    "unknown_member",
    "own_host",
    "member_changed",
    "unauthenticated",
    "unavailable",
    "failed",
];

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn words_never_show_and_round_trip() {
        let w = DeviceCodeWords::new("alpha bravo".into());
        assert_eq!(format!("{w:?}"), "DeviceCodeWords(..)");
        let r = RingAdminRequest::Approve {
            code: w.clone(),
            expect: Some(PairExpect::Daemon),
        };
        assert!(!format!("{r:?}").contains("alpha"));
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(
            v,
            json!({"kind": "approve", "code": "alpha bravo", "expect": "daemon"})
        );
        assert_eq!(serde_json::from_value::<RingAdminRequest>(v).unwrap(), r);
        let mut s = String::from("secret words");
        wipe_string(&mut s);
        assert!(s.is_empty());
    }

    #[test]
    fn outcomes_round_trip_and_bind_to_their_request() {
        for (o, j) in [
            (
                RingAdminOutcome::Nonce { nonce: "n".into() },
                json!({"kind": "nonce", "nonce": "n"}),
            ),
            (
                RingAdminOutcome::Approved(Approved {
                    names: vec!["forge".into()],
                    version: 12,
                }),
                json!({"kind": "approved", "names": ["forge"], "version": 12}),
            ),
            (
                RingAdminOutcome::Removed { version: 13 },
                json!({"kind": "removed", "version": 13}),
            ),
            (
                RingAdminOutcome::refused("busy", None),
                json!({"kind": "refused", "code": "busy"}),
            ),
        ] {
            assert_eq!(serde_json::to_value(&o).unwrap(), j);
            assert_eq!(serde_json::from_value::<RingAdminOutcome>(j).unwrap(), o);
        }
        let status = RingAdminRequest::Status;
        assert!(!RingAdminOutcome::Removed { version: 1 }.answers(&status));
        assert!(RingAdminOutcome::refused("busy", None).answers(&status));
        assert!(!RingAdminOutcome::Nonce { nonce: "n".into() }.answers(&status));
    }

    #[test]
    fn signed_bytes_bind_every_part() {
        let op = Uuid::nil();
        let a = RingAdminRequest::Remove {
            member: "k".into(),
            enrollment: "e".into(),
            ring: "r".into(),
        };
        let base = signed_bytes(&op, &a, "r", "n", 5);
        assert_ne!(base, signed_bytes(&Uuid::from_u128(1), &a, "r", "n", 5));
        assert_ne!(base, signed_bytes(&op, &a, "r2", "n", 5));
        assert_ne!(base, signed_bytes(&op, &a, "r", "n2", 5));
        assert_ne!(base, signed_bytes(&op, &a, "r", "n", 6));
        assert_ne!(
            base,
            signed_bytes(&op, &RingAdminRequest::Status, "r", "n", 5)
        );
        assert!(base.starts_with(b"xshell ring-admin v1\n"));
    }
}
