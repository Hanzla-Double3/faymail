//! Authenticated encryption for recoverable tenant credentials.
use anyhow::{Result, anyhow, ensure};
use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305,
    aead::{Aead, Payload},
};
use rand::random;
use std::env;

pub type Master = [u8; 32];

pub fn master() -> Result<Master> {
    hex::decode(env::var("FAY_MASTER_KEY")?)?
        .try_into()
        .map_err(|_| anyhow!("FAY_MASTER_KEY must be 32 bytes encoded as hex"))
}

/// `context` binds the ciphertext to its tenant and purpose.
pub fn seal(master: &Master, context: &str, secret: &[u8]) -> Result<Vec<u8>> {
    let nonce = random::<[u8; 24]>();
    let payload = Payload {
        msg: secret,
        aad: context.as_bytes(),
    };
    let bytes = XChaCha20Poly1305::new(master.into())
        .encrypt((&nonce).into(), payload)
        .map_err(|_| anyhow!("encryption failed"))?;
    Ok([&nonce[..], &bytes].concat())
}

pub fn open(master: &Master, context: &str, sealed: &[u8]) -> Result<Vec<u8>> {
    ensure!(sealed.len() > 24, "truncated secret");
    let (nonce, msg) = sealed.split_at(24);
    let payload = Payload {
        msg,
        aad: context.as_bytes(),
    };
    XChaCha20Poly1305::new(master.into())
        .decrypt(nonce.into(), payload)
        .map_err(|_| anyhow!("cannot decrypt a saved secret. Check FAY_MASTER_KEY"))
}
