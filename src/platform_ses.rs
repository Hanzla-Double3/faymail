//! Platform sending through the operator's own Amazon SES account. Tenants
//! without a relay of their own send through it, each as its own SES tenant.
//! Everything here comes from the operator's environment.
use crate::{relay, ses};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{env, fs, path::PathBuf};
use uuid::Uuid;

#[derive(Clone)]
pub struct Config {
    pub region: String,
    pub configuration_set: String,
    /// The SNS topic that the configuration set's events go to.
    pub topic_arn: Option<String>,
    smtp_file: Option<PathBuf>,
    keys_file: Option<PathBuf>,
    /// Replaces the SES API URL in tests.
    endpoint: Option<String>,
}

#[derive(Deserialize)]
pub struct Login {
    pub username: String,
    pub password: String,
}

fn var(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.trim().is_empty())
}

pub fn valid_set(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Config {
    /// None when FAY_PLATFORM_SES_REGION is not set.
    pub fn configured() -> Result<Option<Self>> {
        if crate::platform_resend::chosen()? != "ses" {
            return Ok(None);
        }
        let Some(region) = var("FAY_PLATFORM_SES_REGION") else {
            return Ok(None);
        };
        ensure!(
            relay::valid_region(&region),
            "invalid FAY_PLATFORM_SES_REGION"
        );
        let configuration_set = var("FAY_PLATFORM_SES_CONFIGURATION_SET").context(
            "FAY_PLATFORM_SES_CONFIGURATION_SET is required with FAY_PLATFORM_SES_REGION",
        )?;
        ensure!(
            valid_set(&configuration_set),
            "invalid FAY_PLATFORM_SES_CONFIGURATION_SET"
        );
        let topic_arn = var("FAY_PLATFORM_SES_TOPIC_ARN");
        if let Some(topic) = &topic_arn {
            ensure!(
                topic.starts_with(&format!("arn:aws:sns:{region}:")),
                "FAY_PLATFORM_SES_TOPIC_ARN must be an SNS topic in {region}"
            );
        }
        Ok(Some(Self {
            region,
            configuration_set,
            topic_arn,
            smtp_file: var("FAY_PLATFORM_SES_SMTP_FILE").map(PathBuf::from),
            keys_file: var("FAY_PLATFORM_SES_KEYS_FILE").map(PathBuf::from),
            endpoint: var("FAY_PLATFORM_SES_ENDPOINT"),
        }))
    }

    /// For the operator console: what is set, never the secrets.
    pub fn describe(&self) -> serde_json::Value {
        serde_json::json!({"provider":"ses","region":self.region,"configuration_set":self.configuration_set,
            "events":self.topic_arn.is_some(),"smtp":self.smtp_file.is_some(),"tenants":self.keys_file.is_some()})
    }

    /// The SES SMTP login, for `faymail relays`.
    pub fn login(&self) -> Result<Login> {
        let path = self
            .smtp_file
            .as_ref()
            .context("FAY_PLATFORM_SES_SMTP_FILE is required for platform sending")?;
        let login: Login = serde_json::from_slice(&fs::read(path)?)
            .context("FAY_PLATFORM_SES_SMTP_FILE must hold {\"username\":…,\"password\":…}")?;
        ensure!(
            relay::valid_credential(&login.username) && relay::valid_credential(&login.password),
            "the platform SMTP login has characters Maddy cannot take"
        );
        Ok(login)
    }

    /// The SES API client, for the API process. None without a keys file.
    pub fn client(&self) -> Result<Option<ses::Client>> {
        let Some(path) = &self.keys_file else {
            return Ok(None);
        };
        let keys: ses::Keys = serde_json::from_slice(&fs::read(path)?).context(
            "FAY_PLATFORM_SES_KEYS_FILE must hold {\"access_key_id\":…,\"secret_access_key\":…}",
        )?;
        Ok(Some(ses::Client::new(
            &self.region,
            keys,
            self.endpoint.clone(),
        )?))
    }
}

/// A stable socket version for a login, so a changed password gets a new socket.
pub fn version(region: &str, login: &Login) -> Uuid {
    let digest = Sha256::digest(format!("{region}\n{}\n{}", login.username, login.password));
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_random_bytes(bytes).into_uuid()
}

/// The SES tenant name for a FayMail tenant.
pub fn tenant_name(tenant: Uuid) -> String {
    format!("faymail-{}", tenant.simple())
}

/// The account number in an SES ARN.
pub fn account(arn: &str) -> Option<&str> {
    let account = arn.split(':').nth(4)?;
    (account.len() == 12 && account.bytes().all(|b| b.is_ascii_digit())).then_some(account)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_versions() {
        let id = Uuid::nil();
        assert_eq!(tenant_name(id), "faymail-00000000000000000000000000000000");
        assert!(tenant_name(id).len() <= 64);
        let arn = "arn:aws:ses:eu-west-1:000000000000:tenant/faymail-x/abc";
        assert_eq!(account(arn), Some("000000000000"));
        assert_eq!(account("arn:aws:ses:x:12:tenant/a"), None);
        let one = Login {
            username: "a".into(),
            password: "b".into(),
        };
        let two = Login {
            username: "a".into(),
            password: "c".into(),
        };
        assert_eq!(version("r", &one), version("r", &one));
        assert_ne!(version("r", &one), version("r", &two));
        assert!(valid_set("faymail-platform") && !valid_set("a b") && !valid_set(""));
    }
}
