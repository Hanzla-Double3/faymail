//! Web Push message encryption (RFC 8291) and VAPID authorization (RFC 8292).
use crate::secrets::Master;
use aes_gcm::{Aes128Gcm, KeyInit, aead::Aead};
use anyhow::{Result, anyhow, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use hkdf::Hkdf;
use p256::{
    PublicKey, SecretKey,
    ecdsa::{Signature, SigningKey, signature::Signer},
    elliptic_curve::sec1::ToEncodedPoint,
};
use serde_json::json;
use sha2::Sha256;
use std::{
    env,
    time::{SystemTime, UNIX_EPOCH},
};

fn point(key: &PublicKey) -> Vec<u8> {
    key.to_encoded_point(false).as_bytes().to_vec()
}

pub fn valid_key(bytes: &[u8]) -> bool {
    bytes.len() == 65 && PublicKey::from_sec1_bytes(bytes).is_ok()
}

/// The installation's identity towards push services. Browsers bind each
/// subscription to this public key.
pub struct Vapid {
    key: SecretKey,
    subject: String,
}

impl Vapid {
    /// Derived from the master key, so there is no second secret to back up.
    /// None when the operator has not set a contact for push services.
    pub fn configured(master: &Master) -> Result<Option<Self>> {
        let subject = env::var("FAY_VAPID_SUBJECT").unwrap_or_default();
        if subject.is_empty() {
            return Ok(None);
        }
        ensure!(
            subject.starts_with("mailto:") || subject.starts_with("https://"),
            "FAY_VAPID_SUBJECT must be a mailto: or https: contact"
        );
        let mut bytes = [0; 32];
        Hkdf::<Sha256>::new(None, master)
            .expand(b"faymail vapid v1", &mut bytes)
            .map_err(|_| anyhow!("key derivation failed"))?;
        Ok(Some(Self {
            key: SecretKey::from_slice(&bytes)?,
            subject,
        }))
    }

    pub fn public_key(&self) -> String {
        B64.encode(point(&self.key.public_key()))
    }

    pub fn authorization(&self, endpoint: &url::Url) -> Result<String> {
        let expiry = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 12 * 3600;
        let claims =
            json!({"aud":endpoint.origin().ascii_serialization(),"exp":expiry,"sub":self.subject});
        let token = format!(
            "{}.{}",
            B64.encode(r#"{"typ":"JWT","alg":"ES256"}"#),
            B64.encode(claims.to_string())
        );
        let signature: Signature = SigningKey::from(&self.key).sign(token.as_bytes());
        let signature = B64.encode(signature.to_bytes());
        Ok(format!(
            "vapid t={token}.{signature}, k={}",
            self.public_key()
        ))
    }
}

pub fn encrypt(p256dh: &[u8], auth: &[u8], message: &[u8]) -> Result<Vec<u8>> {
    let key = SecretKey::random(&mut rand::rngs::OsRng);
    seal(&key, &rand::random(), p256dh, auth, message)
}

fn seal(
    key: &SecretKey,
    salt: &[u8; 16],
    p256dh: &[u8],
    auth: &[u8],
    message: &[u8],
) -> Result<Vec<u8>> {
    let client = PublicKey::from_sec1_bytes(p256dh)?;
    let sender = point(&key.public_key());
    let shared = p256::ecdh::diffie_hellman(key.to_nonzero_scalar(), client.as_affine());
    let expand = |salt: &[u8], secret: &[u8], info: &[u8], out: &mut [u8]| {
        Hkdf::<Sha256>::new(Some(salt), secret)
            .expand(info, out)
            .map_err(|_| anyhow!("key derivation failed"))
    };
    let (mut secret, mut content_key, mut nonce) = ([0; 32], [0; 16], [0; 12]);
    let info = [b"WebPush: info\0", p256dh, &sender].concat();
    expand(auth, shared.raw_secret_bytes(), &info, &mut secret)?;
    expand(
        salt,
        &secret,
        b"Content-Encoding: aes128gcm\0",
        &mut content_key,
    )?;
    expand(salt, &secret, b"Content-Encoding: nonce\0", &mut nonce)?;
    // One final record, marked by the delimiter 2.
    let sealed = Aes128Gcm::new(&content_key.into())
        .encrypt(&nonce.into(), [message, &[2]].concat().as_slice())
        .map_err(|_| anyhow!("encryption failed"))?;
    Ok([&salt[..], &4096u32.to_be_bytes(), &[65], &sender, &sealed].concat())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rfc_8291_example() {
        let d = |s| B64.decode(s).unwrap();
        let key = SecretKey::from_slice(&d("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw")).unwrap();
        let client = d(
            "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
        );
        let salt = d("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap();
        let body = seal(
            &key,
            &salt,
            &client,
            &d("BTBZMqHH6r4Tts7J_aSIgg"),
            b"When I grow up, I want to be a watermelon",
        )
        .unwrap();
        assert_eq!(
            B64.encode(body),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
        );
    }
}
