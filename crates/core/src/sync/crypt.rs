//! Passphrase encryption of the sync bundle, so the cloud provider only
//! ever holds ciphertext (the bundle carries connection passwords).
//!
//! Layout: `MAGIC | salt (16) | nonce (12) | ChaCha20-Poly1305 ciphertext`.
//! The key is Argon2id of the passphrase and salt; the header is
//! authenticated as associated data.

use argon2::Argon2;
use chacha20poly1305::{
    ChaCha20Poly1305, KeyInit,
    aead::{Aead, Payload},
};

const MAGIC: &[u8] = b"RGSYNC1\n";
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;

fn key(passphrase: &str, salt: &[u8]) -> Result<[u8; 32], String> {
    let mut key = [0u8; 32];
    Argon2::default().hash_password_into(passphrase.as_bytes(), salt, &mut key).map_err(|e| format!("Key derivation failed: {e}"))?;
    Ok(key)
}

fn random<const N: usize>() -> Result<[u8; N], String> {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf).map_err(|e| format!("No randomness available: {e}"))?;
    Ok(buf)
}

pub fn encrypt(passphrase: &str, plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let (salt, nonce) = (random::<SALT_LEN>()?, random::<NONCE_LEN>()?);
    let mut out = [MAGIC, &salt, &nonce].concat();
    let cipher = ChaCha20Poly1305::new_from_slice(&key(passphrase, &salt)?).map_err(|e| e.to_string())?;
    let sealed = cipher
        .encrypt((&nonce).into(), Payload { msg: plaintext, aad: &out })
        .map_err(|_| "Encryption failed".to_string())?;
    out.extend(sealed);
    Ok(out)
}

pub fn decrypt(passphrase: &str, blob: &[u8]) -> Result<Vec<u8>, String> {
    let header = MAGIC.len() + SALT_LEN + NONCE_LEN;
    if blob.len() < header || !blob.starts_with(MAGIC) {
        return Err("The synced data isn't in a format this version of rgrip understands".into());
    }
    let salt = &blob[MAGIC.len()..MAGIC.len() + SALT_LEN];
    let nonce: [u8; NONCE_LEN] = blob[MAGIC.len() + SALT_LEN..header].try_into().map_err(|_| "corrupt header".to_string())?;
    let cipher = ChaCha20Poly1305::new_from_slice(&key(passphrase, salt)?).map_err(|e| e.to_string())?;
    cipher
        .decrypt((&nonce).into(), Payload { msg: &blob[header..], aad: &blob[..header] })
        .map_err(|_| "Wrong passphrase (or the synced data is damaged)".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_wrong_passphrase() {
        let blob = encrypt("correct horse", "password = \"pw-secret\"".as_bytes()).unwrap();
        assert!(!String::from_utf8_lossy(&blob).contains("pw-secret"));
        assert_eq!(decrypt("correct horse", &blob).unwrap(), b"password = \"pw-secret\"");
        assert!(decrypt("wrong", &blob).unwrap_err().contains("Wrong passphrase"));
        // Same input, fresh salt and nonce each time.
        assert_ne!(blob, encrypt("correct horse", "password = \"pw-secret\"".as_bytes()).unwrap());
    }

    #[test]
    fn tampering_and_foreign_data_are_rejected() {
        let mut blob = encrypt("p", b"hello").unwrap();
        let last = blob.len() - 1;
        blob[last] ^= 1;
        assert!(decrypt("p", &blob).is_err());
        let mut blob = encrypt("p", b"hello").unwrap();
        blob[MAGIC.len()] ^= 1; // salt is authenticated and feeds the key
        assert!(decrypt("p", &blob).is_err());
        assert!(decrypt("p", b"not ours").unwrap_err().contains("format"));
    }
}
