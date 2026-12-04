//! ML-KEM-768 (FIPS 203) for session profile v2 (ADR-0021, `SESSIONS.md` section 5): the
//! initiator's one-time key pair, the responder's encapsulation and the PSK that mixes the
//! shared secret into Noise. aws-lc-rs (the `pq` feature) does the KEM; without it every
//! operation fails, so v2 handshakes are refused like any envelope that does not parse.
//!
//! Wiping: the decapsulation key lives only in a [`KemKey`] (aws-lc frees it with
//! `OPENSSL_free`, which cleanses); aws-lc's shared-secret and ciphertext buffers zeroize on
//! drop; the copies made here are [`Zeroizing`]. snow copies the PSK into its handshake state,
//! which lives as long as the handshake, as its DH secrets do.

use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

/// An encapsulation key's length.
pub const EK_LEN: usize = 1184;
/// A ciphertext's length.
pub const CT_LEN: usize = 1088;
/// The shared secret's length.
pub const SS_LEN: usize = 32;
/// Domain label of the session PSK.
pub const PSK_LABEL: &[u8] = b"xshell-pq-psk-v1\n";
/// The use the session PSK is for (pairing and push will have their own).
pub const PSK_USE_SESSION: &[u8] = b"session";

/// A KEM operation failed: an encapsulation key that fails the FIPS 203 checks, an internal
/// error, or a build without the `pq` feature. Never a statement by the peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KemError;

pub type EncapsulationKey = Box<[u8; EK_LEN]>;
pub type Ciphertext = Box<[u8; CT_LEN]>;
pub type SharedSecret = Zeroizing<[u8; SS_LEN]>;

/// `SHA-256(ek)`: bound into the v2 prologue and the PSK.
pub fn ek_hash(ek: &[u8; EK_LEN]) -> [u8; 32] {
    Sha256::digest(ek).into()
}

/// `SHA-256("xshell-pq-psk-v1\n" ‖ "session" ‖ ss ‖ SHA-256(ek) ‖ ct)`.
///
/// Hashed with the bare block function over a padded input, a chaining state and an output
/// this function owns, all wiped on return (the `Digest` API keeps its own unwiped copies of
/// the state and the result). What sha2's block function leaves on its stack is its own.
pub fn session_psk(
    ss: &[u8; SS_LEN],
    ek_hash: &[u8; 32],
    ct: &[u8; CT_LEN],
) -> Zeroizing<[u8; 32]> {
    const LEN: usize = PSK_LABEL.len() + PSK_USE_SESSION.len() + SS_LEN + 32 + CT_LEN;
    const PADDED: usize = (LEN + 1 + 8).div_ceil(64) * 64;
    const H0: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut buf = Zeroizing::new([0u8; PADDED]);
    let mut at = 0;
    for part in [PSK_LABEL, PSK_USE_SESSION, &ss[..], &ek_hash[..], &ct[..]] {
        buf[at..at + part.len()].copy_from_slice(part);
        at += part.len();
    }
    buf[LEN] = 0x80;
    buf[PADDED - 8..].copy_from_slice(&((LEN as u64) * 8).to_be_bytes());
    let mut state = Zeroizing::new(H0);
    for block in buf.as_chunks::<64>().0 {
        sha2::compress256(
            &mut state,
            std::slice::from_ref(sha2::digest::generic_array::GenericArray::from_slice(block)),
        );
    }
    let mut out = Zeroizing::new([0u8; 32]);
    for (o, w) in out.as_chunks_mut::<4>().0.iter_mut().zip(state.iter()) {
        *o = w.to_be_bytes();
    }
    out
}

/// One initiator attempt's decapsulation key: made from OS entropy, held in memory for that
/// attempt only, never stored.
pub struct KemKey {
    #[cfg(feature = "pq")]
    dk: aws_lc_rs::kem::DecapsulationKey,
}

impl std::fmt::Debug for KemKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KemKey(..)")
    }
}

#[cfg(feature = "pq")]
mod imp {
    use super::*;
    use aws_lc_rs::kem::{self, DecapsulationKey, ML_KEM_768};

    impl KemKey {
        /// A fresh key pair and its encapsulation key.
        pub fn generate() -> Result<(KemKey, EncapsulationKey), KemError> {
            let dk = DecapsulationKey::generate(&ML_KEM_768).map_err(|_| KemError)?;
            let ek = dk
                .encapsulation_key()
                .and_then(|k| k.key_bytes())
                .map_err(|_| KemError)?;
            let ek: [u8; EK_LEN] = ek.as_ref().try_into().map_err(|_| KemError)?;
            Ok((KemKey { dk }, Box::new(ek)))
        }

        /// A decapsulation key from its FIPS 203 encoding (test vectors only).
        #[cfg(test)]
        pub(crate) fn from_raw(dk: &[u8]) -> Result<KemKey, KemError> {
            Ok(KemKey {
                dk: DecapsulationKey::new(&ML_KEM_768, dk).map_err(|_| KemError)?,
            })
        }

        /// The shared secret for `ct`. A ciphertext not made for this key gives a pseudorandom
        /// secret (implicit rejection), so success here proves nothing: the Noise message
        /// keyed with it must still authenticate.
        pub fn decapsulate(&self, ct: &[u8; CT_LEN]) -> Result<SharedSecret, KemError> {
            let ss = self
                .dk
                .decapsulate(kem::Ciphertext::from(&ct[..]))
                .map_err(|_| KemError)?;
            let mut out = Zeroizing::new([0u8; SS_LEN]);
            if ss.as_ref().len() != SS_LEN {
                return Err(KemError);
            }
            out.copy_from_slice(ss.as_ref());
            Ok(out)
        }
    }

    /// Encapsulates to `ek`. AWS-LC runs the FIPS 203 encapsulation-key (modulus) check first
    /// and fails on a key that does not pass it.
    pub fn encapsulate(ek: &[u8; EK_LEN]) -> Result<(Ciphertext, SharedSecret), KemError> {
        let key = kem::EncapsulationKey::new(&ML_KEM_768, ek).map_err(|_| KemError)?;
        let (ct, ss) = key.encapsulate().map_err(|_| KemError)?;
        let ct: [u8; CT_LEN] = ct.as_ref().try_into().map_err(|_| KemError)?;
        if ss.as_ref().len() != SS_LEN {
            return Err(KemError);
        }
        let mut out = Zeroizing::new([0u8; SS_LEN]);
        out.copy_from_slice(ss.as_ref());
        Ok((Box::new(ct), out))
    }
}

#[cfg(not(feature = "pq"))]
mod imp {
    use super::*;

    impl KemKey {
        pub fn generate() -> Result<(KemKey, EncapsulationKey), KemError> {
            Err(KemError)
        }

        pub fn decapsulate(&self, _ct: &[u8; CT_LEN]) -> Result<SharedSecret, KemError> {
            Err(KemError)
        }
    }

    pub fn encapsulate(_ek: &[u8; EK_LEN]) -> Result<(Ciphertext, SharedSecret), KemError> {
        Err(KemError)
    }
}

pub use imp::encapsulate;

#[cfg(all(test, feature = "pq"))]
mod tests {
    //! NIST ACVP ML-KEM-768 vectors (`testdata/ring/mlkem768-acvp.json`, the subset this API
    //! can run: see its `description`).
    use super::*;
    use serde_json::Value;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn groups() -> Vec<Value> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/ring/mlkem768-acvp.json"
        );
        let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        v["groups"].as_array().unwrap().clone()
    }

    fn tests_of(function: &str) -> Vec<Value> {
        let g = groups();
        let g = g.iter().find(|g| g["function"] == function).unwrap();
        let t = g["tests"].as_array().unwrap().clone();
        assert!(!t.is_empty());
        t
    }

    fn field(t: &Value, k: &str) -> Vec<u8> {
        unhex(t[k].as_str().unwrap())
    }

    fn arr<const N: usize>(v: &[u8]) -> [u8; N] {
        v.try_into().unwrap()
    }

    #[test]
    fn acvp_decapsulation_including_implicit_rejection() {
        let tests = tests_of("decapsulation");
        let (mut valid, mut rejected) = (0, 0);
        for t in &tests {
            let key = KemKey::from_raw(&field(t, "dk")).unwrap();
            let ss = key.decapsulate(&arr(&field(t, "c"))).unwrap();
            assert_eq!(&ss[..], &field(t, "k")[..], "tcId {}", t["tcId"]);
            if t["testPassed"] == true {
                valid += 1;
            } else {
                // A modified ciphertext: the implicit-rejection secret, not an error.
                assert_eq!(t["reason"], "modified ciphertext");
                rejected += 1;
            }
        }
        assert!(valid > 0 && rejected > 0);
    }

    #[test]
    fn acvp_decapsulation_key_check() {
        let ct = [0u8; CT_LEN];
        for t in &tests_of("decapsulationKeyCheck") {
            let r = KemKey::from_raw(&field(t, "dk")).and_then(|k| k.decapsulate(&ct));
            assert_eq!(r.is_ok(), t["testPassed"] == true, "tcId {}", t["tcId"]);
        }
    }

    #[test]
    fn acvp_encapsulation_key_check() {
        let tests = tests_of("encapsulationKeyCheck");
        assert!(tests.iter().any(|t| t["testPassed"] == false));
        for t in &tests {
            let ek: [u8; EK_LEN] = arr(&field(t, "ek"));
            let r = encapsulate(&ek);
            assert_eq!(r.is_ok(), t["testPassed"] == true, "tcId {}", t["tcId"]);
            if let Ok((ct, ss)) = r {
                let key = KemKey::from_raw(&field(t, "dk")).unwrap();
                assert_eq!(key.decapsulate(&ct).unwrap(), ss);
            }
        }
    }

    #[test]
    fn acvp_encapsulation_vectors_decapsulate_and_round_trip() {
        for t in &tests_of("encapsulation") {
            let key = KemKey::from_raw(&field(t, "dk")).unwrap();
            let ss = key.decapsulate(&arr(&field(t, "c"))).unwrap();
            assert_eq!(&ss[..], &field(t, "k")[..], "tcId {}", t["tcId"]);
            let (ct, ss) = encapsulate(&arr(&field(t, "ek"))).unwrap();
            assert_eq!(key.decapsulate(&ct).unwrap(), ss);
        }
    }

    #[test]
    fn generated_keys_round_trip_and_differ() {
        let (a, ek_a) = KemKey::generate().unwrap();
        let (_, ek_b) = KemKey::generate().unwrap();
        assert_ne!(ek_a, ek_b);
        let (ct, ss) = encapsulate(&ek_a).unwrap();
        assert_eq!(a.decapsulate(&ct).unwrap(), ss);
        // Another ciphertext width never reaches the KEM: the types fix it. A swapped one
        // gives another secret (implicit rejection), not an error.
        let (ct_b, ss_b) = encapsulate(&ek_b).unwrap();
        let wrong = a.decapsulate(&ct_b).unwrap();
        assert_ne!(wrong, ss_b);
        assert_ne!(wrong, ss);
    }

    #[test]
    fn psk_binds_every_input() {
        let ss = [1u8; SS_LEN];
        let eh = [2u8; 32];
        let ct = [3u8; CT_LEN];
        let base = session_psk(&ss, &eh, &ct);
        let mut ss2 = ss;
        ss2[0] ^= 1;
        let mut eh2 = eh;
        eh2[31] ^= 1;
        let mut ct2 = ct;
        ct2[CT_LEN - 1] ^= 1;
        assert_ne!(session_psk(&ss2, &eh, &ct), base);
        assert_ne!(session_psk(&ss, &eh2, &ct), base);
        assert_ne!(session_psk(&ss, &eh, &ct2), base);
        let mut h = Sha256::new();
        h.update(b"xshell-pq-psk-v1\nsession");
        h.update(ss);
        h.update(eh);
        h.update(ct);
        assert_eq!(&base[..], &h.finalize()[..]);
    }
}
