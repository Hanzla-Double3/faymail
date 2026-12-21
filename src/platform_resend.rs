//! Platform sending through the operator's own Resend account, chosen with
//! FAY_PLATFORM_PROVIDER=resend. Tenants without a relay of their own send
//! through it. Unlike SES tenants, Resend does not separate them: one
//! tenant's bounces and complaints count against the whole account.
use crate::{relay, resend};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use std::{env, fs, os::unix::fs::PermissionsExt, path::Path, path::PathBuf};
use uuid::Uuid;

/// Resend's regions for new domains.
const REGIONS: [&str; 4] = ["us-east-1", "eu-west-1", "sa-east-1", "ap-northeast-1"];

#[derive(Clone)]
pub struct Config {
    /// Where Resend sends mail from for new domains.
    pub region: String,
    /// A full-access API key, for the Domains API. The API process only.
    key_file: PathBuf,
    /// A sending-only key for SMTP. Without it the full-access key is used.
    smtp_file: Option<PathBuf>,
    /// The signing secret of the platform webhook.
    webhook_file: Option<PathBuf>,
    /// Replaces the Resend API URL in tests.
    endpoint: Option<String>,
}

fn var(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// The platform provider: "ses" unless FAY_PLATFORM_PROVIDER says otherwise.
pub fn chosen() -> Result<&'static str> {
    match var("FAY_PLATFORM_PROVIDER").as_deref().map(str::trim) {
        None | Some("ses") => Ok("ses"),
        Some("resend") => Ok("resend"),
        Some(_) => bail!("FAY_PLATFORM_PROVIDER must be ses or resend"),
    }
}

/// Reads a secret file that only the FayMail user may read.
fn secret(name: &str, path: &Path) -> Result<String> {
    let mode = fs::metadata(path)
        .with_context(|| format!("{name} {} cannot be read", path.display()))?
        .permissions()
        .mode();
    ensure!(
        mode & 0o077 == 0,
        "{name} must be readable only by the FayMail user: chmod 600 {}",
        path.display()
    );
    let text = fs::read_to_string(path).with_context(|| format!("{name} cannot be read"))?;
    Ok(text.trim().to_owned())
}

fn key(name: &str, path: &Path) -> Result<String> {
    let key = secret(name, path)?;
    ensure!(
        key.starts_with("re_") && relay::valid_credential(&key),
        "{name} must hold a Resend API key (re_…)"
    );
    Ok(key)
}

impl Config {
    /// None unless FAY_PLATFORM_PROVIDER=resend.
    pub fn configured() -> Result<Option<Self>> {
        if chosen()? != "resend" {
            return Ok(None);
        }
        ensure!(
            var("FAY_PLATFORM_SES_REGION").is_none(),
            "FAY_PLATFORM_PROVIDER=resend: remove FAY_PLATFORM_SES_REGION, platform sending uses one provider"
        );
        let key_file = var("FAY_PLATFORM_RESEND_KEY_FILE").context(
            "FAY_PLATFORM_RESEND_KEY_FILE is required with FAY_PLATFORM_PROVIDER=resend",
        )?;
        let region = var("FAY_PLATFORM_RESEND_REGION").unwrap_or_else(|| "us-east-1".into());
        ensure!(
            REGIONS.contains(&region.as_str()),
            "FAY_PLATFORM_RESEND_REGION must be one of {}",
            REGIONS.join(", ")
        );
        let config = Self {
            region,
            key_file: key_file.into(),
            smtp_file: var("FAY_PLATFORM_RESEND_SMTP_FILE").map(PathBuf::from),
            webhook_file: var("FAY_PLATFORM_RESEND_WEBHOOK_SECRET_FILE").map(PathBuf::from),
            endpoint: var("FAY_PLATFORM_RESEND_ENDPOINT"),
        };
        Ok(Some(config))
    }

    /// For the operator console: what is set, never the secrets.
    pub fn describe(&self) -> serde_json::Value {
        serde_json::json!({"provider":"resend","region":self.region,"events":self.webhook_file.is_some(),
            "smtp":true,"tenants":true,"isolated":false})
    }

    /// The SMTP login, for `faymail relays`.
    pub fn login(&self) -> Result<relay::Login> {
        let password = match &self.smtp_file {
            Some(path) => key("FAY_PLATFORM_RESEND_SMTP_FILE", path)?,
            None => key("FAY_PLATFORM_RESEND_KEY_FILE", &self.key_file)?,
        };
        Ok(relay::Login {
            username: "resend".into(),
            password,
        })
    }

    /// The Domains API client, for the API process.
    pub fn client(&self) -> Result<resend::Client> {
        resend::Client::new(
            key("FAY_PLATFORM_RESEND_KEY_FILE", &self.key_file)?,
            self.endpoint.clone(),
        )
    }

    /// The webhook signing key, decoded. None without a secret file.
    pub fn webhook_key(&self) -> Result<Option<Vec<u8>>> {
        let Some(path) = &self.webhook_file else {
            return Ok(None);
        };
        let text = secret("FAY_PLATFORM_RESEND_WEBHOOK_SECRET_FILE", path)?;
        let key = STANDARD
            .decode(text.strip_prefix("whsec_").unwrap_or(&text))
            .ok()
            .filter(|k| k.len() >= 16)
            .context("FAY_PLATFORM_RESEND_WEBHOOK_SECRET_FILE must hold a Resend signing secret (whsec_…)")?;
        Ok(Some(key))
    }
}

/// A stable socket version for a key, so a changed key gets a new socket.
pub fn version(login: &relay::Login) -> Uuid {
    let digest = Sha256::digest(format!("resend\n{}", login.password));
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_random_bytes(bytes).into_uuid()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_files_must_be_private() {
        let dir = std::env::temp_dir().join(format!("fay-resend-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("key");
        fs::write(&path, "re_synthetic_key\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            key("K", &path)
                .unwrap_err()
                .to_string()
                .contains("chmod 600")
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(key("K", &path).unwrap(), "re_synthetic_key");
        fs::write(&path, "not a key").unwrap();
        assert!(key("K", &path).is_err());
        fs::remove_dir_all(&dir).unwrap();
        let one = relay::Login {
            username: "resend".into(),
            password: "re_a".into(),
        };
        let two = relay::Login {
            username: "resend".into(),
            password: "re_b".into(),
        };
        assert_ne!(version(&one), version(&two));
    }
}
