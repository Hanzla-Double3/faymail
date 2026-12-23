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
    seal_with(random(), master, context, secret)
}

fn seal_with(nonce: [u8; 24], master: &Master, context: &str, secret: &[u8]) -> Result<Vec<u8>> {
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
        .decrypt(nonce.try_into()?, payload)
        .map_err(|_| anyhow!("cannot decrypt a saved secret. Check FAY_MASTER_KEY"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_only_with_the_same_key_and_context() {
        let key = [7; 32];
        let sealed = seal(&key, "tenant:relay", b"hunter2").unwrap();
        assert_eq!(open(&key, "tenant:relay", &sealed).unwrap(), b"hunter2");
        assert!(open(&key, "other:relay", &sealed).is_err());
        assert!(open(&[8; 32], "tenant:relay", &sealed).is_err());
        assert!(open(&key, "tenant:relay", &sealed[..24]).is_err());
        let mut changed = sealed;
        *changed.last_mut().unwrap() ^= 1;
        assert!(open(&key, "tenant:relay", &changed).is_err());
    }

    /// Databases hold secrets sealed by earlier releases, and after a rollback
    /// those releases read what this one sealed: the bytes must be the same.
    #[test]
    fn opens_what_earlier_releases_sealed() {
        let sealed = "4d058a22be373d9be83e0275af6d467ac705cb901cccd2e2e2bdf0344cb6c5d442004de455882e8febc5f6eaf3e3ef2df2672e5971999945d327f62557f085f9b48c77597fdab611781ed7";
        let sealed = hex::decode(sealed).unwrap();
        let secret = open(&[7; 32], "tenant:relay", &sealed).unwrap();
        assert_eq!(secret, b"sealed with chacha20poly1305 0.10.1");
        let nonce = sealed[..24].try_into().unwrap();
        let again = seal_with(nonce, &[7; 32], "tenant:relay", &secret).unwrap();
        assert_eq!(again, sealed);
    }
}
