//! Public-key sealing of one output. The task owner (the Master side) holds the
//! only decryption key. Everyone else, Workers and Nodepool alike, sees only
//! ciphertext, and the Worker that computed an output needs just the owner's
//! public key to seal it.
//!
//! Sealing is deterministic so every replica of a task produces byte-identical
//! shards and the shard digests can be certified by consensus. The one-time key
//! is derived from a per-task salt, the recipient, the output name and the
//! plaintext. The salt is known to the executing Workers but never to the
//! Workers that only store shards, so a storing Worker cannot confirm a guess
//! of the plaintext.

use anyhow::{ensure, Result};
use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    ChaCha20Poly1305, Nonce,
};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};

type HmacSha256 = Hmac<Sha256>;

const KEY_BYTES: usize = 32;
const NONCE_BYTES: usize = 12;
const TAG_BYTES: usize = 16;
/// Length of the per-task salt the owner supplies with the task.
pub const SALT_BYTES: usize = 32;
/// Fixed overhead a sealed output adds to its plaintext.
pub const OVERHEAD_BYTES: usize = KEY_BYTES + TAG_BYTES;

fn hmac(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

/// The public key for an owner secret. The secret stays with the owner.
#[must_use]
pub fn public_key(owner_secret: &[u8; KEY_BYTES]) -> [u8; KEY_BYTES] {
    PublicKey::from(&StaticSecret::from(*owner_secret)).to_bytes()
}

fn associated_data(task_id: &str, name: &str) -> Vec<u8> {
    [task_id.as_bytes(), b"\0", name.as_bytes()].concat()
}

fn message_key(
    shared: &[u8; 32],
    ephemeral: &[u8; 32],
    recipient: &[u8; 32],
    aad: &[u8],
) -> [u8; 32] {
    hmac(
        shared,
        &[b"hivemind-output-key-v2\0", ephemeral, recipient, aad],
    )
}

fn nonce(key: &[u8; 32]) -> [u8; NONCE_BYTES] {
    let full = hmac(key, &[b"nonce"]);
    let mut out = [0u8; NONCE_BYTES];
    out.copy_from_slice(&full[..NONCE_BYTES]);
    out
}

/// Returns `ephemeral public key || ciphertext || tag`.
pub fn seal(
    recipient: &[u8; KEY_BYTES],
    salt: &[u8; SALT_BYTES],
    task_id: &str,
    name: &str,
    plaintext: &[u8],
) -> Result<Vec<u8>> {
    let aad = associated_data(task_id, name);
    let ephemeral_secret = StaticSecret::from(hmac(
        salt,
        &[
            b"hivemind-output-ephemeral-v2\0",
            recipient,
            &aad,
            plaintext,
        ],
    ));
    let ephemeral_public = PublicKey::from(&ephemeral_secret).to_bytes();
    let shared = ephemeral_secret.diffie_hellman(&PublicKey::from(*recipient));
    ensure!(shared.was_contributory(), "recipient key is not usable");
    let key = message_key(shared.as_bytes(), &ephemeral_public, recipient, &aad);
    let body = ChaCha20Poly1305::new((&key).into())
        .encrypt(
            Nonce::from_slice(&nonce(&key)),
            Payload {
                msg: plaintext,
                aad: &aad,
            },
        )
        .map_err(|_| anyhow::anyhow!("sealing failed"))?;
    let mut out = Vec::with_capacity(KEY_BYTES + body.len());
    out.extend_from_slice(&ephemeral_public);
    out.extend_from_slice(&body);
    Ok(out)
}

/// Verifies and decrypts `sealed` with the owner's secret. Any change to the
/// bytes, the task id or the output name is refused.
pub fn open(
    owner_secret: &[u8; KEY_BYTES],
    task_id: &str,
    name: &str,
    sealed: &[u8],
) -> Result<Vec<u8>> {
    ensure!(sealed.len() >= OVERHEAD_BYTES, "sealed output is too short");
    let (ephemeral_bytes, body) = sealed.split_at(KEY_BYTES);
    let mut ephemeral = [0u8; KEY_BYTES];
    ephemeral.copy_from_slice(ephemeral_bytes);
    let secret = StaticSecret::from(*owner_secret);
    let recipient = PublicKey::from(&secret).to_bytes();
    let shared = secret.diffie_hellman(&PublicKey::from(ephemeral));
    ensure!(
        shared.was_contributory(),
        "sealed output failed verification"
    );
    let aad = associated_data(task_id, name);
    let key = message_key(shared.as_bytes(), &ephemeral, &recipient, &aad);
    ChaCha20Poly1305::new((&key).into())
        .decrypt(
            Nonce::from_slice(&nonce(&key)),
            Payload {
                msg: body,
                aad: &aad,
            },
        )
        .map_err(|_| anyhow::anyhow!("sealed output failed verification"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: [u8; 32] = [9; 32];
    const SALT: [u8; 32] = [3; 32];

    #[test]
    fn only_the_owner_secret_opens_a_sealed_output() {
        let plain = b"tensor bytes 0123456789".to_vec();
        let sealed = seal(&public_key(&OWNER), &SALT, "task-1", "out", &plain).unwrap();
        assert_eq!(sealed.len(), plain.len() + OVERHEAD_BYTES);
        assert!(!sealed.windows(plain.len()).any(|w| w == &plain[..]));
        assert_eq!(open(&OWNER, "task-1", "out", &sealed).unwrap(), plain);
        assert!(open(&[10; 32], "task-1", "out", &sealed).is_err());
    }

    #[test]
    fn sealing_is_deterministic_and_depends_on_every_input() {
        let pk = public_key(&OWNER);
        let a = seal(&pk, &SALT, "t", "n", b"same").unwrap();
        assert_eq!(a, seal(&pk, &SALT, "t", "n", b"same").unwrap());
        assert_ne!(a, seal(&pk, &SALT, "t", "n", b"other").unwrap());
        assert_ne!(a, seal(&pk, &[4; 32], "t", "n", b"same").unwrap());
        assert_ne!(a, seal(&pk, &SALT, "t", "m", b"same").unwrap());
        assert_ne!(
            a,
            seal(&public_key(&[11; 32]), &SALT, "t", "n", b"same").unwrap()
        );
    }

    #[test]
    fn tampering_and_wrong_context_are_refused() {
        let sealed = seal(&public_key(&OWNER), &SALT, "t", "n", b"payload").unwrap();
        let mut flipped = sealed.clone();
        *flipped.last_mut().unwrap() ^= 1;
        assert!(open(&OWNER, "t", "n", &flipped).is_err());
        let mut bad_key = sealed.clone();
        bad_key[0] ^= 1;
        assert!(open(&OWNER, "t", "n", &bad_key).is_err());
        assert!(open(&OWNER, "other", "n", &sealed).is_err());
        assert!(open(&OWNER, "t", "other", &sealed).is_err());
        assert!(open(&OWNER, "t", "n", &sealed[..40]).is_err());
        // A low-order public key would make the shared secret all zeros.
        assert!(seal(&[0; 32], &SALT, "t", "n", b"x").is_err());
    }

    #[test]
    fn empty_output_round_trips() {
        let sealed = seal(&public_key(&OWNER), &SALT, "t", "n", b"").unwrap();
        assert_eq!(open(&OWNER, "t", "n", &sealed).unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn sealed_output_survives_sharding() {
        let plain: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let sealed = seal(&public_key(&OWNER), &SALT, "t", "n", &plain).unwrap();
        let shards =
            crate::erasure::encode(&sealed, crate::DATA_SHARDS, crate::TOTAL_SHARDS).unwrap();
        let pick = vec![shards[4].clone(), shards[0].clone(), shards[2].clone()];
        let rebuilt =
            crate::erasure::decode(&pick, crate::DATA_SHARDS, crate::TOTAL_SHARDS, sealed.len())
                .unwrap();
        assert_eq!(open(&OWNER, "t", "n", &rebuilt).unwrap(), plain);
    }
}
