//! What a Mobile sends to the Push Gateway to register (`POST /v2/register`, ADR-0020): a
//! request signed with its own member key, and the Ring's Roster chain, so the gateway can
//! check by itself that the Mobile belongs to the Ring. The gateway holds the same context
//! string; `testdata/ring/gateway-register-v2.json` is shared with it.

use super::{b64, RingId, Role, RosterChain, SignError, Signer};
use serde::Serialize;
use std::fmt;

/// Domain separation of the signature: the signed bytes are this, then the request string.
pub const REGISTER_CONTEXT: &str = "xshell-gateway-register-v2\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Ios,
    Android,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ApnsEnv {
    Production,
    Development,
}

/// What entitles the Mobile. `Hosted` only renews the Ring's routing pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum RegisterProof {
    #[serde(rename_all = "camelCase")]
    AppStore {
        signed_transaction: String,
    },
    #[serde(rename_all = "camelCase")]
    Play {
        purchase_token: String,
    },
    Grant,
    Hosted {
        token: String,
    },
}

/// One registration. The Ring is not a field: it is always the chain's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterRequest {
    pub platform: Platform,
    pub device_token: Option<String>,
    pub apns_env: Option<ApnsEnv>,
    /// Unix seconds. The gateway applies a Mobile's registrations in this order.
    pub at: u64,
    pub proof: RegisterProof,
}

/// The body of `POST /v2/register`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SignedRegister {
    /// b64u of the request JSON; the signature covers this string as it is.
    pub request: String,
    pub sign_key: String,
    pub sig: String,
    /// The whole chain, from version 1.
    pub rosters: Vec<String>,
}

#[derive(Debug)]
pub enum RegisterError {
    /// The signer is not a Mobile of the chain's newest Roster.
    NotAMobile,
    Sign(SignError),
}

impl fmt::Display for RegisterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RegisterError::NotAMobile => write!(f, "the signer is not a Mobile of this Ring"),
            RegisterError::Sign(e) => write!(f, "signing failed: {e}"),
        }
    }
}

impl std::error::Error for RegisterError {}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Wire<'a> {
    v: u8,
    ring_id: String,
    platform: Platform,
    #[serde(skip_serializing_if = "Option::is_none")]
    device_token: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    apns_env: Option<ApnsEnv>,
    at: u64,
    proof: &'a RegisterProof,
}

/// The bytes a Mobile signs: the context, then the request string exactly as sent.
pub fn register_message(request: &str) -> Vec<u8> {
    format!("{REGISTER_CONTEXT}{request}").into_bytes()
}

/// The request as JSON, before it is encoded: `v`, `ringId`, `platform`, the destination when
/// there is one, `at`, `proof`.
pub fn request_json(ring: &RingId, req: &RegisterRequest) -> String {
    let wire = Wire {
        v: 2,
        ring_id: ring.to_string(),
        platform: req.platform,
        device_token: req.device_token.as_deref(),
        apns_env: req.apns_env,
        at: req.at,
        proof: &req.proof,
    };
    serde_json::to_string(&wire).expect("plain strings and numbers always serialize")
}

/// Builds and signs a registration for the chain's Ring. Refused unless the signer is a
/// Mobile in the chain's newest Roster: the gateway would refuse it anyway.
pub fn sign_register(
    chain: &RosterChain,
    signer: &dyn Signer,
    req: &RegisterRequest,
) -> Result<SignedRegister, RegisterError> {
    let key = signer.sign_key();
    match chain.authorized_member(&key) {
        Some(m) if m.role == Role::Mobile => {}
        _ => return Err(RegisterError::NotAMobile),
    }
    let request = b64::encode(request_json(chain.ring_id(), req).as_bytes());
    let sig = signer
        .sign(&register_message(&request))
        .map_err(RegisterError::Sign)?;
    Ok(SignedRegister {
        request,
        sign_key: key.to_string(),
        sig: b64::encode(&sig),
        rosters: chain
            .versions()
            .iter()
            .map(|r| r.token().to_string())
            .collect(),
    })
}
