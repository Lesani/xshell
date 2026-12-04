//! NIST ACVP ML-KEM-768 known answers (`testdata/ring/mlkem768-acvp.json`) for the AWS-LC
//! build the sessions' KEM runs on (aws-lc-sys 0.47.0, linked by aws-lc-rs 1.19.0).
//!
//! Key generation (`d, z -> ek, dk`) and encapsulation (`ek, m -> c, k`) need AWS-LC's seeded
//! entry points, which aws-lc-rs does not expose, so they are called here through aws-lc-sys,
//! test-only. The other groups also run through the API the sessions use (`ring::kem`'s unit
//! tests); here they run against the same EVP calls for completeness.

use serde_json::Value;
use std::ptr::null_mut;

use aws_lc_sys as sys;

// The seeded entry points are in the library but not in aws-lc-sys's default ("universal")
// bindings, which aws-lc-rs uses; declared here with the version-prefixed symbol names the
// pinned 0.47.0 build exports (`all-bindings` would change the graph's features).
extern "C" {
    #[link_name = "aws_lc_0_47_0_EVP_PKEY_keygen_deterministic"]
    fn evp_pkey_keygen_deterministic(
        ctx: *mut sys::EVP_PKEY_CTX,
        out_pkey: *mut *mut sys::EVP_PKEY,
        seed: *const u8,
        seed_len: *mut usize,
    ) -> std::os::raw::c_int;
    #[link_name = "aws_lc_0_47_0_EVP_PKEY_encapsulate_deterministic"]
    fn evp_pkey_encapsulate_deterministic(
        ctx: *mut sys::EVP_PKEY_CTX,
        ciphertext: *mut u8,
        ciphertext_len: *mut usize,
        shared_secret: *mut u8,
        shared_secret_len: *mut usize,
        seed: *const u8,
        seed_len: *mut usize,
    ) -> std::os::raw::c_int;
}

const EK_LEN: usize = 1184;
const DK_LEN: usize = 2400;
const CT_LEN: usize = 1088;
const SS_LEN: usize = 32;

fn unhex(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2));
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn group(function: &str) -> Vec<Value> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/testdata/ring/mlkem768-acvp.json"
    );
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let g = v["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["function"] == function)
        .unwrap_or_else(|| panic!("no {function} group"))
        .clone();
    let t = g["tests"].as_array().unwrap().clone();
    assert!(!t.is_empty());
    t
}

fn field(t: &Value, k: &str) -> Vec<u8> {
    unhex(t[k].as_str().unwrap_or_else(|| panic!("no {k}")))
}

/// Owns an `EVP_PKEY`.
struct Pkey(*mut sys::EVP_PKEY);
impl Drop for Pkey {
    fn drop(&mut self) {
        unsafe { sys::EVP_PKEY_free(self.0) }
    }
}

/// Owns an `EVP_PKEY_CTX`.
struct Ctx(*mut sys::EVP_PKEY_CTX);
impl Drop for Ctx {
    fn drop(&mut self) {
        unsafe { sys::EVP_PKEY_CTX_free(self.0) }
    }
}

fn raw_public(p: &Pkey) -> Vec<u8> {
    let mut out = vec![0u8; EK_LEN];
    let mut len = out.len();
    assert_eq!(
        unsafe { sys::EVP_PKEY_get_raw_public_key(p.0, out.as_mut_ptr(), &mut len) },
        1
    );
    out.truncate(len);
    out
}

fn raw_private(p: &Pkey) -> Vec<u8> {
    let mut out = vec![0u8; DK_LEN];
    let mut len = out.len();
    assert_eq!(
        unsafe { sys::EVP_PKEY_get_raw_private_key(p.0, out.as_mut_ptr(), &mut len) },
        1
    );
    out.truncate(len);
    out
}

/// ML-KEM.KeyGen_internal(d, z): AWS-LC takes the seed `d ‖ z`.
fn keygen(d: &[u8], z: &[u8]) -> Pkey {
    let mut seed = d.to_vec();
    seed.extend_from_slice(z);
    assert_eq!(seed.len(), 64);
    unsafe {
        let ctx = Ctx(sys::EVP_PKEY_CTX_new_id(sys::EVP_PKEY_KEM, null_mut()));
        assert!(!ctx.0.is_null());
        assert_eq!(
            sys::EVP_PKEY_CTX_kem_set_params(ctx.0, sys::NID_MLKEM768),
            1
        );
        assert_eq!(sys::EVP_PKEY_keygen_init(ctx.0), 1);
        let mut out = null_mut();
        let mut len = seed.len();
        assert_eq!(
            evp_pkey_keygen_deterministic(ctx.0, &mut out, seed.as_ptr(), &mut len),
            1
        );
        assert!(!out.is_null());
        Pkey(out)
    }
}

fn public_key(ek: &[u8]) -> Option<Pkey> {
    let p =
        unsafe { sys::EVP_PKEY_kem_new_raw_public_key(sys::NID_MLKEM768, ek.as_ptr(), ek.len()) };
    (!p.is_null()).then_some(Pkey(p))
}

fn secret_key(dk: &[u8]) -> Pkey {
    let p =
        unsafe { sys::EVP_PKEY_kem_new_raw_secret_key(sys::NID_MLKEM768, dk.as_ptr(), dk.len()) };
    assert!(!p.is_null());
    Pkey(p)
}

/// ML-KEM.Encaps_internal(ek, m), or `None` if AWS-LC refuses `ek`.
fn encapsulate(ek: &[u8], m: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let p = public_key(ek)?;
    unsafe {
        let ctx = Ctx(sys::EVP_PKEY_CTX_new(p.0, null_mut()));
        assert!(!ctx.0.is_null());
        let (mut c, mut k) = (vec![0u8; CT_LEN], vec![0u8; SS_LEN]);
        let (mut cl, mut kl, mut ml) = (c.len(), k.len(), m.len());
        let ok = evp_pkey_encapsulate_deterministic(
            ctx.0,
            c.as_mut_ptr(),
            &mut cl,
            k.as_mut_ptr(),
            &mut kl,
            m.as_ptr(),
            &mut ml,
        );
        (ok == 1).then(|| {
            c.truncate(cl);
            k.truncate(kl);
            (c, k)
        })
    }
}

/// ML-KEM.Decaps(dk, c), or `None` if AWS-LC refuses (the FIPS 203 hash check on `dk`).
fn decapsulate(dk: &[u8], c: &[u8]) -> Option<Vec<u8>> {
    let p = secret_key(dk);
    unsafe {
        let ctx = Ctx(sys::EVP_PKEY_CTX_new(p.0, null_mut()));
        assert!(!ctx.0.is_null());
        let mut k = vec![0u8; SS_LEN];
        let mut kl = k.len();
        let ok = sys::EVP_PKEY_decapsulate(ctx.0, k.as_mut_ptr(), &mut kl, c.as_ptr(), c.len());
        (ok == 1).then(|| {
            k.truncate(kl);
            k
        })
    }
}

#[test]
fn acvp_key_generation() {
    for t in &group("keyGen") {
        let p = keygen(&field(t, "d"), &field(t, "z"));
        assert_eq!(raw_public(&p), field(t, "ek"), "tcId {}", t["tcId"]);
        assert_eq!(raw_private(&p), field(t, "dk"), "tcId {}", t["tcId"]);
    }
}

#[test]
fn acvp_encapsulation() {
    for t in &group("encapsulation") {
        let (c, k) = encapsulate(&field(t, "ek"), &field(t, "m")).expect("valid ek");
        assert_eq!(c, field(t, "c"), "tcId {}", t["tcId"]);
        assert_eq!(k, field(t, "k"), "tcId {}", t["tcId"]);
        assert_eq!(decapsulate(&field(t, "dk"), &c), Some(k));
    }
}

#[test]
fn acvp_decapsulation_including_implicit_rejection() {
    let tests = group("decapsulation");
    assert!(tests.iter().any(|t| t["testPassed"] == false));
    for t in &tests {
        // A modified ciphertext still decapsulates: to the implicit-rejection secret.
        let k = decapsulate(&field(t, "dk"), &field(t, "c"));
        assert_eq!(k, Some(field(t, "k")), "tcId {}", t["tcId"]);
    }
}

#[test]
fn acvp_key_checks() {
    let m = [7u8; 32];
    for t in &group("encapsulationKeyCheck") {
        let ok = encapsulate(&field(t, "ek"), &m).is_some();
        assert_eq!(ok, t["testPassed"] == true, "tcId {}", t["tcId"]);
    }
    for t in &group("decapsulationKeyCheck") {
        let ok = decapsulate(&field(t, "dk"), &[0u8; CT_LEN]).is_some();
        assert_eq!(ok, t["testPassed"] == true, "tcId {}", t["tcId"]);
    }
}
