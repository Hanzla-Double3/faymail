//! A small Amazon SES v2 client for platform sending: SES tenants, domain
//! identities and their reputation status. Requests are signed with AWS
//! Signature Version 4. Only the calls FayMail needs are here.
use anyhow::{Context, Result, bail};
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

/// Access keys for the SES API, read from a JSON file.
#[derive(Deserialize, Clone)]
pub struct Keys {
    pub access_key_id: String,
    pub secret_access_key: String,
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    region: String,
    keys: Keys,
    /// The API's base URL. Tests point it at a fake.
    endpoint: String,
}

/// What GetEmailIdentity and CreateEmailIdentity tell us about a domain.
#[derive(Debug, PartialEq)]
pub struct Identity {
    pub verified: bool,
    pub dkim_tokens: Vec<String>,
    pub dkim_status: String,
    /// The FayMail tenant tagged on the identity when FayMail created it.
    pub owner: Option<String>,
}

/// The tag that marks identities FayMail created, naming the tenant.
pub const OWNER_TAG: &str = "faymail-tenant";

/// The outcome of an SES call that may already have been made.
#[derive(Debug, PartialEq)]
pub enum Made<T> {
    Created(T),
    Exists,
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("any key length");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

fn sha(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// RFC 3986 unreserved characters stay; everything else is percent-encoded.
fn encode(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for b in segment.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// UTC date and time in the two forms SigV4 uses.
fn stamp(secs: u64) -> (String, String) {
    let days = secs / 86400;
    let (h, m, s) = (secs % 86400 / 3600, secs % 3600 / 60, secs % 60);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(mo <= 2);
    let date = format!("{y:04}{mo:02}{d:02}");
    (format!("{date}T{h:02}{m:02}{s:02}Z"), date)
}

/// The Authorization header for one request. `path` is already encoded once.
#[allow(clippy::too_many_arguments)]
fn authorization(
    keys: &Keys,
    region: &str,
    service: &str,
    method: &str,
    host: &str,
    path: &str,
    body: &[u8],
    amz_date: &str,
    date: &str,
) -> String {
    // Services other than S3 encode the path a second time when signing.
    let canonical_path: String = path.split('/').map(encode).collect::<Vec<_>>().join("/");
    let canonical = format!(
        "{method}\n{canonical_path}\n\nhost:{host}\nx-amz-date:{amz_date}\n\nhost;x-amz-date\n{}",
        sha(body)
    );
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha(canonical.as_bytes())
    );
    let key = [date, region, service, "aws4_request"].iter().fold(
        format!("AWS4{}", keys.secret_access_key).into_bytes(),
        |k, part| hmac(&k, part),
    );
    format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders=host;x-amz-date, Signature={}",
        keys.access_key_id,
        hex::encode(hmac(&key, &to_sign))
    )
}

/// The SES error name from a failed response, such as AlreadyExistsException.
fn error_type(headers: &reqwest::header::HeaderMap, body: &Value) -> String {
    let raw = headers
        .get("x-amzn-errortype")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .or_else(|| body["__type"].as_str().map(str::to_owned))
        .unwrap_or_default();
    // "AlreadyExistsException:http://..." or "com.amazon...#AlreadyExistsException".
    let raw = raw.split(':').next().unwrap_or_default();
    raw.rsplit('#').next().unwrap_or_default().to_owned()
}

impl Client {
    pub fn new(region: &str, keys: Keys, endpoint: Option<String>) -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(20))
                .build()?,
            region: region.to_owned(),
            keys,
            endpoint: endpoint.unwrap_or_else(|| format!("https://email.{region}.amazonaws.com")),
        })
    }

    /// Sends one signed request. `segments` are the path parts after /v2/email.
    async fn call(
        &self,
        method: &str,
        segments: &[&str],
        body: Option<Value>,
    ) -> Result<Result<Value, String>> {
        let path = format!(
            "/v2/email/{}",
            segments
                .iter()
                .map(|s| encode(s))
                .collect::<Vec<_>>()
                .join("/")
        );
        let url = format!("{}{path}", self.endpoint.trim_end_matches('/'));
        let host = reqwest::Url::parse(&url)?
            .host_str()
            .context("SES endpoint has no host")?
            .to_owned();
        let host = match reqwest::Url::parse(&url)?.port() {
            Some(port) => format!("{host}:{port}"),
            None => host,
        };
        let payload = body.map(|b| b.to_string().into_bytes()).unwrap_or_default();
        let secs = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let (amz_date, date) = stamp(secs);
        let auth = authorization(
            &self.keys,
            &self.region,
            "ses",
            method,
            &host,
            &path,
            &payload,
            &amz_date,
            &date,
        );
        let mut req = self
            .http
            .request(method.parse()?, &url)
            .header("x-amz-date", &amz_date)
            .header("authorization", auth);
        if !payload.is_empty() {
            req = req.header("content-type", "application/json").body(payload);
        }
        let res = req.send().await?;
        let status = res.status();
        let headers = res.headers().clone();
        let text = res.text().await?;
        let value: Value = if text.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text).unwrap_or(Value::Null)
        };
        if status.is_success() {
            return Ok(Ok(value));
        }
        let kind = error_type(&headers, &value);
        if kind.is_empty() {
            bail!("SES answered {status}");
        }
        Ok(Err(kind))
    }

    /// Creates an SES tenant with its own suppression list.
    pub async fn create_tenant(&self, name: &str) -> Result<Made<String>> {
        let body = json!({"TenantName": name,
            "SuppressionAttributes": {"SuppressionScope": "TENANT", "SuppressedReasons": ["BOUNCE", "COMPLAINT"]}});
        match self.call("POST", &["tenants"], Some(body)).await? {
            Ok(v) => Ok(Made::Created(
                v["TenantArn"].as_str().context("no TenantArn")?.to_owned(),
            )),
            Err(e) if e == "AlreadyExistsException" => Ok(Made::Exists),
            Err(e) => bail!("CreateTenant failed: {e}"),
        }
    }

    /// The ARN of an existing tenant.
    pub async fn tenant_arn(&self, name: &str) -> Result<String> {
        match self
            .call(
                "POST",
                &["tenants", "get"],
                Some(json!({"TenantName": name})),
            )
            .await?
        {
            Ok(v) => Ok(v["Tenant"]["TenantArn"]
                .as_str()
                .context("no TenantArn")?
                .to_owned()),
            Err(e) => bail!("GetTenant failed: {e}"),
        }
    }

    pub async fn delete_tenant(&self, name: &str) -> Result<()> {
        match self
            .call(
                "POST",
                &["tenants", "delete"],
                Some(json!({"TenantName": name})),
            )
            .await?
        {
            Ok(_) => Ok(()),
            Err(e) if e == "NotFoundException" => Ok(()),
            Err(e) => bail!("DeleteTenant failed: {e}"),
        }
    }

    /// Lets a tenant use an identity or configuration set. Repeating it is harmless.
    pub async fn associate(&self, tenant: &str, arn: &str) -> Result<()> {
        let body = json!({"TenantName": tenant, "ResourceArn": arn});
        match self
            .call("POST", &["tenants", "resources"], Some(body))
            .await?
        {
            Ok(_) => Ok(()),
            Err(e) if e == "AlreadyExistsException" => Ok(()),
            Err(e) => bail!("CreateTenantResourceAssociation failed: {e}"),
        }
    }

    fn identity(value: &Value) -> Identity {
        let dkim = &value["DkimAttributes"];
        Identity {
            verified: value["VerifiedForSendingStatus"].as_bool().unwrap_or(false),
            dkim_tokens: dkim["Tokens"]
                .as_array()
                .map(|t| {
                    t.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
            dkim_status: dkim["Status"].as_str().unwrap_or("PENDING").to_owned(),
            owner: value["Tags"].as_array().and_then(|tags| {
                tags.iter()
                    .find(|t| t["Key"] == OWNER_TAG)
                    .and_then(|t| t["Value"].as_str().map(str::to_owned))
            }),
        }
    }

    /// Creates a domain identity with Easy DKIM and the shared configuration set.
    pub async fn create_identity(
        &self,
        domain: &str,
        configuration_set: &str,
        owner: uuid::Uuid,
    ) -> Result<Made<Identity>> {
        let body = json!({"EmailIdentity": domain, "ConfigurationSetName": configuration_set,
            "Tags": [{"Key": OWNER_TAG, "Value": owner.to_string()}]});
        match self.call("POST", &["identities"], Some(body)).await? {
            Ok(v) => Ok(Made::Created(Self::identity(&v))),
            Err(e) if e == "AlreadyExistsException" => Ok(Made::Exists),
            Err(e) => bail!("CreateEmailIdentity failed: {e}"),
        }
    }

    /// None when the identity does not exist.
    pub async fn get_identity(&self, domain: &str) -> Result<Option<Identity>> {
        match self.call("GET", &["identities", domain], None).await? {
            Ok(v) => Ok(Some(Self::identity(&v))),
            Err(e) if e == "NotFoundException" => Ok(None),
            Err(e) => bail!("GetEmailIdentity failed: {e}"),
        }
    }

    pub async fn delete_identity(&self, domain: &str) -> Result<()> {
        match self.call("DELETE", &["identities", domain], None).await? {
            Ok(_) => Ok(()),
            Err(e) if e == "NotFoundException" => Ok(()),
            Err(e) => bail!("DeleteEmailIdentity failed: {e}"),
        }
    }

    /// The combined sending status of a tenant: ENABLED, REINSTATED or DISABLED,
    /// with the cause of a pause when SES gives one.
    pub async fn sending_status(&self, tenant_arn: &str) -> Result<(String, Option<String>)> {
        match self
            .call(
                "GET",
                &["reputation", "entities", "RESOURCE", tenant_arn],
                None,
            )
            .await?
        {
            Ok(v) => {
                let e = &v["ReputationEntity"];
                let status = e["SendingStatusAggregate"]
                    .as_str()
                    .unwrap_or("ENABLED")
                    .to_owned();
                let cause = [&e["AwsSesManagedStatus"], &e["CustomerManagedStatus"]]
                    .iter()
                    .filter(|s| s["Status"] == "DISABLED")
                    .find_map(|s| s["Cause"].as_str().map(str::to_owned));
                Ok((status, cause))
            }
            Err(e) => bail!("GetReputationEntity failed: {e}"),
        }
    }

    /// The ARN of a resource in this account and region.
    pub fn arn(&self, account: &str, kind: &str, name: &str) -> String {
        format!("arn:aws:ses:{}:{account}:{kind}/{name}", self.region)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> Keys {
        Keys {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
        }
    }

    /// The get-vanilla case from the AWS Signature Version 4 test suite.
    #[test]
    fn signs_like_the_aws_test_suite() {
        let auth = authorization(
            &example(),
            "us-east-1",
            "service",
            "GET",
            "example.amazonaws.com",
            "/",
            b"",
            "20150830T123600Z",
            "20150830",
        );
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, \
            SignedHeaders=host;x-amz-date, \
            Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
    }

    #[test]
    fn dates_and_encoding() {
        assert_eq!(
            stamp(1_440_938_160),
            ("20150830T123600Z".into(), "20150830".into())
        );
        assert_eq!(stamp(951_782_400).1, "20000229");
        assert_eq!(stamp(0).0, "19700101T000000Z");
        let arn = "arn:aws:ses:eu-west-1:1:tenant/a/b";
        assert_eq!(
            encode(arn),
            "arn%3Aaws%3Ases%3Aeu-west-1%3A1%3Atenant%2Fa%2Fb"
        );
        assert_eq!(encode("mail.example.org"), "mail.example.org");
    }

    #[test]
    fn reads_identities_and_errors() {
        let id = Client::identity(&json!({"VerifiedForSendingStatus":true,
            "DkimAttributes":{"Status":"SUCCESS","Tokens":["a","b","c"]}}));
        assert_eq!(
            id,
            Identity {
                verified: true,
                dkim_tokens: vec!["a".into(), "b".into(), "c".into()],
                dkim_status: "SUCCESS".into(),
                owner: None
            }
        );
        let tagged = Client::identity(
            &json!({"Tags":[{"Key":"other","Value":"x"},{"Key":OWNER_TAG,"Value":"t1"}]}),
        );
        assert_eq!(tagged.owner.as_deref(), Some("t1"));
        assert!(!tagged.verified);
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-amzn-errortype",
            "AlreadyExistsException:http://internal/".parse().unwrap(),
        );
        assert_eq!(error_type(&headers, &Value::Null), "AlreadyExistsException");
        let body = json!({"__type":"com.amazonaws.ses#NotFoundException"});
        assert_eq!(
            error_type(&reqwest::header::HeaderMap::new(), &body),
            "NotFoundException"
        );
    }
}
