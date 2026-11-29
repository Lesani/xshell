//! The Push Gateway registration a Mobile signs (ADR-0020). The vectors are shared with the
//! gateway: `xshell-relay/push/test/vectors/gateway-register-v2.json` is the same file.

use serde_json::Value;
use xshell_protocol::ring::gateway::{
    register_message, request_json, sign_register, ApnsEnv, Platform, RegisterError, RegisterProof,
    RegisterRequest, REGISTER_CONTEXT,
};
use xshell_protocol::ring::{
    b64, verify, DeviceKeys, Member, RingId, Role, RosterChain, Signature, SignedRoster, Signer,
};

const T0: u64 = 1_767_225_600;
const RELAY: &str = "wss://relay.example.com";

fn keys(n: u8) -> DeviceKeys {
    DeviceKeys::from_seeds(&[n; 32], &[n.wrapping_add(100); 32])
}

fn member(k: &DeviceKeys, name: &str, role: Role) -> Member {
    Member {
        name: name.into(),
        role,
        sign_key: k.sign_key(),
        noise_key: k.noise_key(),
        added_at: T0,
        extra: Default::default(),
    }
}

fn hex(s: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap();
    }
    out
}

/// The vector's request as the typed value a Mobile would build.
fn typed(v: &Value) -> RegisterRequest {
    let p = &v["proof"];
    let s = |x: &Value| x.as_str().unwrap().to_string();
    RegisterRequest {
        platform: if v["platform"] == "ios" {
            Platform::Ios
        } else {
            Platform::Android
        },
        device_token: v.get("deviceToken").map(s),
        apns_env: v.get("apnsEnv").map(|e| {
            if e == "production" {
                ApnsEnv::Production
            } else {
                ApnsEnv::Development
            }
        }),
        at: v["at"].as_u64().unwrap(),
        proof: match p["type"].as_str().unwrap() {
            "appstore" => RegisterProof::AppStore {
                signed_transaction: s(&p["signedTransaction"]),
            },
            "play" => RegisterProof::Play {
                purchase_token: s(&p["purchaseToken"]),
            },
            "grant" => RegisterProof::Grant,
            "hosted" => RegisterProof::Hosted {
                token: s(&p["token"]),
            },
            other => panic!("unknown proof {other}"),
        },
    }
}

#[test]
fn the_shared_vectors_hold() {
    let file: Value =
        serde_json::from_str(include_str!("../testdata/ring/gateway-register-v2.json")).unwrap();
    assert_eq!(file["context"], REGISTER_CONTEXT);
    let cases = file["cases"].as_array().unwrap();
    assert!(cases.len() >= 4);
    for c in cases {
        let name = c["name"].as_str().unwrap();
        let k = DeviceKeys::from_seeds(&hex(c["seed"].as_str().unwrap()), &[9; 32]);
        assert_eq!(k.sign_key().to_string(), c["signKey"], "{name}");
        let json = c["requestJson"].as_str().unwrap();
        let wire: Value = serde_json::from_str(json).unwrap();
        let ring = RingId::parse(wire["ringId"].as_str().unwrap()).unwrap();
        // The builder writes the same bytes, field for field.
        assert_eq!(request_json(&ring, &typed(&wire)), json, "{name}");
        let request = b64::encode(json.as_bytes());
        assert_eq!(request, c["request"], "{name}");
        let msg = register_message(&request);
        assert_eq!(b64::encode(&msg), c["message"], "{name}");
        let sig = k.sign(&msg).unwrap();
        assert_eq!(b64::encode(&sig), c["sig"], "{name}");
    }
}

fn ring() -> (DeviceKeys, DeviceKeys, RosterChain) {
    let (a, m) = (keys(1), keys(4));
    let v1 = SignedRoster::genesis(&a, a.noise_key(), "laptop", RELAY, T0).unwrap();
    let v2 = v1
        .next(&a, T0 + 1, |r| r.add(member(&m, "phone", Role::Mobile)))
        .unwrap();
    (a, m, RosterChain::from_chain(vec![v1, v2]).unwrap())
}

fn grant(at: u64) -> RegisterRequest {
    RegisterRequest {
        platform: Platform::Ios,
        device_token: None,
        apns_env: None,
        at,
        proof: RegisterProof::Grant,
    }
}

#[test]
fn a_mobile_signs_for_its_own_ring_with_the_whole_chain() {
    let (_, m, chain) = ring();
    let r = sign_register(&chain, &m, &grant(T0 + 5)).unwrap();
    assert_eq!(r.sign_key, m.sign_key().to_string());
    assert_eq!(r.rosters.len(), 2);
    assert_eq!(r.rosters[1], chain.head().token());
    let wire: Value = serde_json::from_slice(&b64::decode(&r.request).unwrap()).unwrap();
    assert_eq!(wire["ringId"], chain.ring_id().to_string());
    assert_eq!(wire["v"], 2);
    let sig = Signature::parse(&r.sig).unwrap();
    assert!(verify(&m.sign_key(), &register_message(&r.request), &sig));
    // Another context does not verify: the signature is of no use elsewhere.
    assert!(!verify(&m.sign_key(), r.request.as_bytes(), &sig));
    let body = serde_json::to_value(&r).unwrap();
    assert!(body.get("signKey").is_some() && body.get("rosters").is_some());
}

#[test]
fn only_a_mobile_of_the_newest_roster_signs() {
    let (a, _, chain) = ring();
    assert!(matches!(
        sign_register(&chain, &a, &grant(T0)),
        Err(RegisterError::NotAMobile)
    ));
    assert!(matches!(
        sign_register(&chain, &keys(7), &grant(T0)),
        Err(RegisterError::NotAMobile)
    ));
}
