//! Deterministic authenticated encryption of one output. The key comes from a
//! per-task secret that only Nodepool, the task owner and the executing Workers
//! know, so a Worker that merely stores a shard learns nothing. The nonce is a
//! keyed digest of the plaintext, so identical plaintext seals to identical
//! bytes (replicas agree) and a nonce is never reused for different plaintext.

use anyhow::{ensure, Result};
use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    ChaCha20Poly1305, Nonce,
};
use hmac::{Hmac, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

const NONCE_BYTES: usize = 12;
const TAG_BYTES: usize = 16;
pub const SECRET_BYTES: usize = 32;

fn hmac(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

fn output_key(secret: &[u8], task_id: &str, name: &str) -> Result<[u8; 32]> {
    ensure!(secret.len() == SECRET_BYTES, "task secret must be 32 bytes");
    Ok(hmac(
        secret,
        &[b"hivemind-output-key-v1\0", task_id.as_bytes(), b"\0", name.as_bytes()],
    ))
}

fn associated_data(task_id: &str, name: &str) -> Vec<u8> {
    [task_id.as_bytes(), b"\0", name.as_bytes()].concat()
}

/// Returns `nonce || ciphertext || tag`.
pub fn seal(secret: &[u8], task_id: &str, name: &str, plaintext: &[u8]) -> Result<Vec<u8>> {
    let key = output_key(secret, task_id, name)?;
    let nonce_full = hmac(&key, &[b"nonce\0", plaintext]);
    let nonce = &nonce_full[..NONCE_BYTES];
    let aad = associated_data(task_id, name);
    let cipher = ChaCha20Poly1305::new((&key).into());
    let body = cipher
        .encrypt(Nonce::from_slice(nonce), Payload { msg: plaintext, aad: &aad })
        .map_err(|_| anyhow::anyhow!("sealing failed"))?;
    let mut out = Vec::with_capacity(NONCE_BYTES + body.len());
    out.extend_from_slice(nonce);
    out.extend_from_slice(&body);
    Ok(out)
}

/// Verifies and decrypts `sealed`. Any change to the bytes, the task id or the
/// output name is refused.
pub fn open(secret: &[u8], task_id: &str, name: &str, sealed: &[u8]) -> Result<Vec<u8>> {
    ensure!(sealed.len() >= NONCE_BYTES + TAG_BYTES, "sealed output is too short");
    let key = output_key(secret, task_id, name)?;
    let (nonce, body) = sealed.split_at(NONCE_BYTES);
    let aad = associated_data(task_id, name);
    ChaCha20Poly1305::new((&key).into())
        .decrypt(Nonce::from_slice(nonce), Payload { msg: body, aad: &aad })
        .map_err(|_| anyhow::anyhow!("sealed output failed verification"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: [u8; 32] = [7; 32];

    #[test]
    fn sealing_round_trips_and_hides_the_plaintext() {
        let plain = b"tensor bytes 0123456789".to_vec();
        let sealed = seal(&SECRET, "task-1", "out", &plain).unwrap();
        assert_ne!(&sealed[12..12 + plain.len()], &plain[..]);
        assert_eq!(open(&SECRET, "task-1", "out", &sealed).unwrap(), plain);
    }

    #[test]
    fn identical_plaintext_seals_identically_and_different_plaintext_differs() {
        let a = seal(&SECRET, "t", "n", b"same").unwrap();
        assert_eq!(a, seal(&SECRET, "t", "n", b"same").unwrap());
        assert_ne!(a[..12], seal(&SECRET, "t", "n", b"other").unwrap()[..12]);
    }

    #[test]
    fn tampering_and_wrong_context_are_refused() {
        let sealed = seal(&SECRET, "t", "n", b"payload").unwrap();
        let mut flipped = sealed.clone();
        *flipped.last_mut().unwrap() ^= 1;
        assert!(open(&SECRET, "t", "n", &flipped).is_err());
        assert!(open(&SECRET, "other", "n", &sealed).is_err());
        assert!(open(&SECRET, "t", "other", &sealed).is_err());
        assert!(open(&[8; 32], "t", "n", &sealed).is_err());
        assert!(open(&SECRET, "t", "n", &sealed[..20]).is_err());
        assert!(seal(&[1; 5], "t", "n", b"x").is_err());
    }

    #[test]
    fn sealed_output_survives_sharding() {
        let plain: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let sealed = seal(&SECRET, "t", "n", &plain).unwrap();
        let shards = crate::erasure::encode(&sealed, crate::DATA_SHARDS, crate::TOTAL_SHARDS).unwrap();
        let pick = vec![shards[4].clone(), shards[0].clone(), shards[2].clone()];
        let rebuilt = crate::erasure::decode(&pick, crate::DATA_SHARDS, crate::TOTAL_SHARDS, sealed.len()).unwrap();
        assert_eq!(open(&SECRET, "t", "n", &rebuilt).unwrap(), plain);
    }
}
