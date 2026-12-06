//! A signer for tests (feature `test-sign`): throwaway keys and `.sig` files in the format
//! `tauri signer sign` writes (prehashed minisign, BLAKE2b-512, with a trusted comment).
//! Never used with the release key: a [`SecretKey`] only ever comes from [`keygen`].

use base64::Engine;
use blake2::{Blake2b512, Digest};
use ed25519_dalek::{Signer, SigningKey};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
/// The first line of a secret key file written by [`SecretKey::to_file_text`].
const SECRET_HEADER: &str = "xshell throwaway test signing key";

/// A throwaway signing key.
pub struct SecretKey {
    key_id: [u8; 8],
    key: SigningKey,
}

/// A fresh random key.
pub fn keygen() -> SecretKey {
    let mut seed = [0u8; 40];
    getrandom::getrandom(&mut seed).expect("system randomness");
    let key_id: [u8; 8] = seed[..8].try_into().unwrap();
    let secret: [u8; 32] = seed[8..].try_into().unwrap();
    SecretKey {
        key_id,
        key: SigningKey::from_bytes(&secret),
    }
}

impl SecretKey {
    /// The public key as `tauri.conf.json` and `XSHELL_UPDATE_PUBKEY` take it: base64 of the
    /// minisign public key text.
    pub fn public_b64(&self) -> String {
        let mut raw = b"Ed".to_vec();
        raw.extend_from_slice(&self.key_id);
        raw.extend_from_slice(self.key.verifying_key().as_bytes());
        let text = format!(
            "untrusted comment: minisign public key: {:016X}\n{}\n",
            u64::from_le_bytes(self.key_id),
            B64.encode(raw)
        );
        B64.encode(text)
    }

    /// Sign `data` as `tauri signer sign` signs file `file_name`: the contents of its
    /// `.sig` file (base64 of the signature text, no trailing newline).
    pub fn sign(&self, data: &[u8], file_name: &str) -> String {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.sign_with_comment(data, &format!("timestamp:{ts}\tfile:{file_name}"))
    }

    /// [`SecretKey::sign`] with an explicit trusted comment.
    pub fn sign_with_comment(&self, data: &[u8], trusted: &str) -> String {
        let hash = Blake2b512::digest(data);
        let sig = self.key.sign(&hash).to_bytes();
        let mut raw = b"ED".to_vec();
        raw.extend_from_slice(&self.key_id);
        raw.extend_from_slice(&sig);
        let mut global = sig.to_vec();
        global.extend_from_slice(trusted.as_bytes());
        let global = self.key.sign(&global).to_bytes();
        let text = format!(
            "untrusted comment: signature from tauri secret key\n{}\ntrusted comment: {trusted}\n{}\n",
            B64.encode(raw),
            B64.encode(global)
        );
        B64.encode(text)
    }

    /// The secret key file the `sign` example reads (not the tauri secret key format).
    pub fn to_file_text(&self) -> String {
        let mut raw = self.key_id.to_vec();
        raw.extend_from_slice(self.key.as_bytes());
        format!("{SECRET_HEADER}\n{}\n", B64.encode(raw))
    }

    /// Read [`SecretKey::to_file_text`].
    pub fn from_file_text(text: &str) -> Result<SecretKey, String> {
        let mut lines = text.lines();
        if lines.next() != Some(SECRET_HEADER) {
            return Err("not an xshell test signing key".into());
        }
        let raw = B64
            .decode(lines.next().unwrap_or("").trim())
            .map_err(|e| e.to_string())?;
        if raw.len() != 40 {
            return Err("wrong key length".into());
        }
        Ok(SecretKey {
            key_id: raw[..8].try_into().unwrap(),
            key: SigningKey::from_bytes(&raw[8..].try_into().unwrap()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{key_id, verify, SigError};

    #[test]
    fn signs_what_verify_accepts() {
        let k = keygen();
        let pk = k.public_b64();
        let sig = k.sign(b"build", "xshelld");
        assert_eq!(verify(&pk, b"build", &sig), Ok(()));
        assert_eq!(verify(&pk, b"buile", &sig), Err(SigError::Invalid));
        assert_eq!(
            verify(&keygen().public_b64(), b"build", &sig),
            Err(SigError::WrongKey)
        );
        assert_eq!(key_id(&pk).unwrap().len(), 16);
        let again = SecretKey::from_file_text(&k.to_file_text()).unwrap();
        assert_eq!(again.public_b64(), pk);
        assert_eq!(verify(&pk, b"x", &again.sign(b"x", "x")), Ok(()));
    }
}
