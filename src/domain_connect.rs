//! Domain Connect: a link that opens the domain's own DNS provider with the
//! records FayMail needs, so its owner adds them with one click.
//!
//! Only the synchronous flow is used. The provider gives FayMail nothing
//! back, so no DNS access is ever stored. Every link is signed with the
//! operator's key, and the templates are published under the operator's own
//! provider id. Without `FAY_DOMAIN_CONNECT_ID`, nothing here is used.
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::{
    rand::SystemRandom,
    signature::{KeyPair, RSA_PKCS1_SHA256, RsaKeyPair},
};
use rustls_pki_types::{PrivatePkcs8KeyDer, pem::PemObject};
use serde_json::{Value, json};
use std::{env, fs, os::unix::fs::PermissionsExt, path::Path};

/// One template per job, so each click does one thing.
pub const SERVICES: [&str; 5] = ["verify", "send-ses", "send-resend", "dmarc", "receive"];

pub struct Config {
    /// The operator's Domain Connect provider id, a domain they control.
    pub provider_id: String,
    /// The TXT name, under the provider id, that holds the public key.
    pub key_host: String,
    key: RsaKeyPair,
}

fn hostname(value: &str) -> bool {
    value.len() <= 253
        && value.contains('.')
        && value.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

impl Config {
    /// Reads the settings, or None when Domain Connect is not set up.
    pub fn configured() -> Result<Option<Self>> {
        let Some(provider_id) = env::var("FAY_DOMAIN_CONNECT_ID")
            .ok()
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty())
        else {
            return Ok(None);
        };
        ensure!(
            hostname(&provider_id),
            "FAY_DOMAIN_CONNECT_ID must be a domain you control, such as example.com"
        );
        let key_host = env::var("FAY_DOMAIN_CONNECT_KEY_HOST")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "_dck1".into());
        ensure!(
            !key_host.contains('.') && hostname(&format!("{key_host}.x")),
            "FAY_DOMAIN_CONNECT_KEY_HOST must be one DNS label, such as _dck1"
        );
        let path = env::var("FAY_DOMAIN_CONNECT_KEY_FILE")
            .context("FAY_DOMAIN_CONNECT_ID needs FAY_DOMAIN_CONNECT_KEY_FILE")?;
        let key = Self::read_key(Path::new(&path))?;
        Ok(Some(Self {
            provider_id,
            key_host,
            key,
        }))
    }

    fn read_key(path: &Path) -> Result<RsaKeyPair> {
        let mode = fs::metadata(path)
            .with_context(|| {
                format!(
                    "FAY_DOMAIN_CONNECT_KEY_FILE {} cannot be read",
                    path.display()
                )
            })?
            .permissions()
            .mode();
        ensure!(
            mode & 0o077 == 0,
            "FAY_DOMAIN_CONNECT_KEY_FILE must be readable only by the FayMail user: chmod 600 {}",
            path.display()
        );
        let der = PrivatePkcs8KeyDer::from_pem_file(path).context(
            "FAY_DOMAIN_CONNECT_KEY_FILE must hold an RSA key in PKCS#8 PEM (BEGIN PRIVATE KEY)",
        )?;
        let key = RsaKeyPair::from_pkcs8(der.secret_pkcs8_der()).map_err(|e| {
            anyhow::anyhow!("FAY_DOMAIN_CONNECT_KEY_FILE is not a usable RSA key: {e}")
        })?;
        ensure!(
            key.public().modulus_len() >= 256,
            "FAY_DOMAIN_CONNECT_KEY_FILE needs an RSA key of at least 2048 bits"
        );
        Ok(key)
    }

    #[cfg(test)]
    fn with_key(provider_id: &str, pkcs8: &[u8]) -> Self {
        Self {
            provider_id: provider_id.into(),
            key_host: "_dck1".into(),
            key: RsaKeyPair::from_pkcs8(pkcs8).unwrap(),
        }
    }

    /// RSA-SHA256 over the query, as the providers check it.
    fn sign(&self, query: &str) -> String {
        let mut sig = vec![0; self.key.public().modulus_len()];
        self.key
            .sign(
                &RSA_PKCS1_SHA256,
                &SystemRandom::new(),
                query.as_bytes(),
                &mut sig,
            )
            .expect("signing with a loaded key");
        STANDARD.encode(sig)
    }

    /// The link that opens the provider's page for one template, signed.
    pub fn apply_url(
        &self,
        url_sync_ux: &str,
        service: &str,
        domain: &str,
        vars: &[(&str, &str)],
        redirect_uri: &str,
        state: &str,
    ) -> String {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query.append_pair("domain", domain);
        for (name, value) in vars {
            query.append_pair(name, value);
        }
        query.append_pair("redirect_uri", redirect_uri);
        query.append_pair("state", state);
        let query = query.finish();
        let signed = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("sig", &self.sign(&query))
            .append_pair("key", &self.key_host)
            .finish();
        format!(
            "{}/v2/domainTemplates/providers/{}/services/{service}/apply?{query}&{signed}",
            url_sync_ux.trim_end_matches('/'),
            self.provider_id
        )
    }

    /// The public key as SubjectPublicKeyInfo, base64, for the TXT record.
    fn public_key(&self) -> String {
        // ring gives the PKCS#1 key; wrap it in an rsaEncryption SPKI.
        let pkcs1 = self.key.public_key().as_ref();
        let mut bits = vec![0];
        bits.extend_from_slice(pkcs1);
        let algorithm = [
            0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05,
            0x00,
        ];
        let mut body = algorithm.to_vec();
        body.extend(der(0x03, &bits));
        STANDARD.encode(der(0x30, &body))
    }

    /// The TXT records to publish at `{key_host}.{provider_id}`, in order.
    /// Providers join them by their `p=` part numbers.
    pub fn key_records(&self) -> Vec<String> {
        let key = self.public_key();
        let parts: Vec<&str> = key
            .as_bytes()
            .chunks(200)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect();
        parts
            .iter()
            .enumerate()
            .map(|(i, part)| format!("p={},a=RS256,d={part}", i + 1))
            .collect()
    }

    /// The templates, for the operator to submit under their own id.
    pub fn templates(&self, name: &str, redirect_host: &str) -> Vec<Value> {
        let base = |service: &str, title: &str, description: &str, records: Value| {
            json!({
                "providerId": self.provider_id,
                "providerName": name,
                "serviceId": service,
                "serviceName": title,
                "version": 1,
                "description": description,
                "syncBlock": false,
                "sharedProviderName": false,
                "syncPubKeyDomain": self.provider_id,
                "syncRedirectDomain": redirect_host,
                "warnPhishing": true,
                "hostRequired": false,
                "records": records,
            })
        };
        vec![
            base(
                "verify",
                "Verify domain",
                "Proves you own the domain, so you can create addresses on it.",
                json!([{"type": "TXT", "host": "_faymail", "data": "%challenge%", "ttl": 3600,
                    "txtConflictMatchingMode": "All"}]),
            ),
            base(
                "send-ses",
                "Send mail (DKIM)",
                "Lets the service sign mail it sends from the domain.",
                json!(
                    (1..=3)
                        .map(
                            |n| json!({"type": "CNAME", "host": format!("%dkim{n}%._domainkey"),
                    "pointsTo": format!("%dkim{n}%.dkim.amazonses.com"), "ttl": 3600})
                        )
                        .collect::<Vec<_>>()
                ),
            ),
            base(
                "send-resend",
                "Send mail (DKIM and SPF)",
                "Lets the service sign mail it sends from the domain and handle bounces.",
                json!([
                    {"type": "TXT", "host": "%dkimhost%", "data": "%dkim%", "ttl": 3600,
                        "txtConflictMatchingMode": "All"},
                    {"type": "MX", "host": "%sendhost%", "pointsTo": "%feedback%", "priority": 10, "ttl": 3600},
                    {"type": "SPFM", "host": "%sendhost%", "spfRules": "include:amazonses.com"},
                ]),
            ),
            base(
                "dmarc",
                "Protect your name (DMARC)",
                "Tells inboxes that you look after the domain. It does not block any mail.",
                json!([{"type": "TXT", "host": "_dmarc", "data": "v=DMARC1; p=none", "ttl": 3600,
                    "txtConflictMatchingMode": "Prefix", "txtConflictMatchingPrefix": "v=DMARC1",
                    "essential": "OnApply"}]),
            ),
            base(
                "receive",
                "Receive mail",
                "Delivers mail for the domain to the service. Mail stops arriving at your old provider.",
                json!([{"type": "MX", "host": "@", "pointsTo": "%mx%", "priority": 10, "ttl": 3600}]),
            ),
        ]
    }
}

/// A DER element: tag, length and contents.
fn der(tag: u8, contents: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let len = contents.len();
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let bytes: Vec<u8> = len
            .to_be_bytes()
            .into_iter()
            .skip_while(|b| *b == 0)
            .collect();
        out.push(0x80 | bytes.len() as u8);
        out.extend(bytes);
    }
    out.extend_from_slice(contents);
    out
}

/// `faymail domain-connect templates|key`: what the operator submits and
/// publishes. Nothing is sent anywhere.
pub fn command(args: &[String]) -> Result<()> {
    let Some(config) = Config::configured()? else {
        bail!("set FAY_DOMAIN_CONNECT_ID and FAY_DOMAIN_CONNECT_KEY_FILE first");
    };
    match args.first().map(String::as_str) {
        Some("templates") => {
            let public = env::var("FAY_PUBLIC_URL").context("set FAY_PUBLIC_URL first")?;
            let host = url::Url::parse(&public)?
                .host_str()
                .context("FAY_PUBLIC_URL has no host")?
                .to_string();
            let name = env::var("FAY_PRODUCT_NAME").unwrap_or_else(|_| "FayMail".into());
            for template in config.templates(&name, &host) {
                println!(
                    "{}.{}.json",
                    config.provider_id,
                    template["serviceId"].as_str().unwrap()
                );
                println!("{}", serde_json::to_string_pretty(&template)?);
            }
        }
        Some("key") => {
            println!(
                "Publish these TXT records at {}.{}:",
                config.key_host, config.provider_id
            );
            for record in config.key_records() {
                println!("{record}");
            }
        }
        _ => bail!("usage: faymail domain-connect templates|key"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};

    /// A fresh 2048-bit key, so no private key sits in the repository.
    fn config() -> Config {
        let pem = std::process::Command::new("openssl")
            .args([
                "genpkey",
                "-algorithm",
                "RSA",
                "-pkeyopt",
                "rsa_keygen_bits:2048",
            ])
            .output()
            .expect("openssl")
            .stdout;
        let der = PrivatePkcs8KeyDer::from_pem_slice(&pem).unwrap();
        Config::with_key("connect.example", der.secret_pkcs8_der())
    }

    #[test]
    fn links_are_signed_over_their_query() {
        let c = config();
        let link = c.apply_url(
            "https://dns.example/ux/",
            "verify",
            "shop.test",
            &[("challenge", "faymail-verification=ab&c")],
            "https://mail.example/v1/domain-connect/return",
            "st",
        );
        let (path, query) = link.split_once('?').unwrap();
        assert_eq!(
            path,
            "https://dns.example/ux/v2/domainTemplates/providers/connect.example/services/verify/apply"
        );
        let (signed, rest) = query.split_once("&sig=").unwrap();
        assert!(signed.contains("challenge=faymail-verification%3Dab%26c"));
        let (sig, key) = rest.split_once("&key=").unwrap();
        assert_eq!(key, "_dck1");
        let sig: String = url::form_urlencoded::parse(format!("s={sig}").as_bytes())
            .next()
            .unwrap()
            .1
            .into();
        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, c.key.public_key().as_ref())
            .verify(signed.as_bytes(), &STANDARD.decode(sig).unwrap())
            .unwrap();
    }

    #[test]
    fn public_key_records_join_to_spki() {
        let c = config();
        let records = c.key_records();
        assert!(records.len() > 1 && records[0].starts_with("p=1,a=RS256,d=MIIBIjAN"));
        let joined: String = records
            .iter()
            .map(|r| r.split_once(",d=").unwrap().1)
            .collect();
        assert_eq!(joined, c.public_key());
    }

    #[test]
    fn templates_name_the_provider_and_redirect() {
        let t = config().templates("FayMail", "mail.example");
        assert_eq!(
            t.iter()
                .map(|t| t["serviceId"].as_str().unwrap())
                .collect::<Vec<_>>(),
            SERVICES
        );
        assert!(t.iter().all(|t| t["syncRedirectDomain"] == "mail.example"
            && t["syncPubKeyDomain"] == "connect.example"));
        // Only the receive template touches the apex MX.
        let apex_mx = t
            .iter()
            .filter(|t| {
                t["records"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["host"] == "@")
            })
            .count();
        assert_eq!(apex_mx, 1);
    }

    #[test]
    fn provider_ids_are_domains() {
        assert!(hostname("connect.example"));
        assert!(!hostname("localhost") && !hostname("a..b") && !hostname("-a.b"));
    }
}
