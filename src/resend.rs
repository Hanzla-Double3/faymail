//! A small Resend API client for platform sending: the domains FayMail adds
//! to the operator's Resend account. Sending itself goes over SMTP.
use anyhow::anyhow;
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    key: String,
    /// The API's base URL. Tests point it at a fake.
    endpoint: String,
}

/// Why a call did not do what was asked.
#[derive(Debug)]
pub enum Fail {
    /// Rate limited: wait this many seconds before calling again.
    Wait(u64),
    /// The domain is already in a Resend account.
    Exists,
    /// Resend would not add the domain, usually because the plan's domain
    /// limit is reached. Holds Resend's message.
    Refused(String),
    Other(anyhow::Error),
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::Wait(secs) => write!(f, "rate limited for {secs}s"),
            Fail::Exists => write!(f, "already registered"),
            Fail::Refused(message) => write!(f, "refused: {message}"),
            Fail::Other(e) => write!(f, "{e:#}"),
        }
    }
}

impl From<reqwest::Error> for Fail {
    fn from(e: reqwest::Error) -> Self {
        Fail::Other(e.into())
    }
}

/// A Resend domain as FayMail shows it.
#[derive(Debug, PartialEq)]
pub struct Domain {
    pub id: String,
    /// verified, pending or failed.
    pub state: &'static str,
    /// Whether Resend is not checking the records right now, so FayMail must
    /// ask it to.
    pub idle: bool,
    /// The records to publish: [{"type","name","value","priority"}], names in full.
    pub records: Value,
}

/// Seconds to wait after a 429, from Retry-After or the reset header.
pub fn wait(headers: &reqwest::header::HeaderMap) -> u64 {
    let number = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
    };
    number("retry-after")
        .or_else(|| number("ratelimit-reset"))
        .unwrap_or(1)
        .clamp(1, 3600)
}

/// Turns Resend's answer into what FayMail stores. Tracking records are left
/// out because FayMail turns tracking off.
pub fn domain(name: &str, value: &Value) -> Option<Domain> {
    let id = value["id"].as_str()?;
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    let status = value["status"].as_str().unwrap_or_default();
    let state = match status {
        "verified" => "verified",
        "failed" => "failed",
        _ => "pending",
    };
    let records = value["records"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| matches!(r["record"].as_str(), Some("DKIM" | "SPF" | "DMARC")))
        .filter_map(|r| {
            let kind = r["type"].as_str()?;
            let host = r["name"].as_str().unwrap_or_default().trim_end_matches('.');
            let full = if host.is_empty() || host == "@" || host == name {
                name.to_owned()
            } else if host.ends_with(&format!(".{name}")) {
                host.to_owned()
            } else {
                format!("{host}.{name}")
            };
            let value = r["value"].as_str()?;
            (matches!(kind, "TXT" | "MX" | "CNAME") && value.len() <= 2048).then(
                || json!({"type":kind,"name":full,"value":value,"priority":r["priority"].as_i64()}),
            )
        })
        .collect::<Vec<_>>();
    Some(Domain {
        id: id.to_owned(),
        state,
        idle: matches!(status, "not_started" | "failed" | "temporary_failure"),
        records: Value::Array(records),
    })
}

impl Client {
    pub fn new(key: String, endpoint: Option<String>) -> anyhow::Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .user_agent(concat!("FayMail/", env!("CARGO_PKG_VERSION")))
                .build()?,
            key,
            endpoint: endpoint.unwrap_or_else(|| "https://api.resend.com".into()),
        })
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(u16, Value), Fail> {
        let url = format!("{}{path}", self.endpoint.trim_end_matches('/'));
        let mut req = self.http.request(method, url).bearer_auth(&self.key);
        if let Some(body) = body {
            req = req
                .header("content-type", "application/json")
                .body(body.to_string());
        }
        let res = req.send().await?;
        let status = res.status().as_u16();
        if status == 429 {
            return Err(Fail::Wait(wait(res.headers())));
        }
        let text = res.text().await?;
        let value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status >= 500 || status == 401 {
            return Err(Fail::Other(anyhow!(
                "Resend answered {status}: {}",
                message(&value)
            )));
        }
        Ok((status, value))
    }

    /// Adds a domain for sending only, with tracking off.
    pub async fn create_domain(&self, name: &str, region: &str) -> Result<Domain, Fail> {
        let body =
            json!({"name":name,"region":region,"open_tracking":false,"click_tracking":false});
        match self
            .call(reqwest::Method::POST, "/domains", Some(body))
            .await?
        {
            (200 | 201, value) => {
                domain(name, &value).ok_or_else(|| Fail::Other(anyhow!("unexpected domain answer")))
            }
            (_, value) if taken(&value) => Err(Fail::Exists),
            (403, value) => Err(Fail::Refused(message(&value))),
            (status, value) => Err(Fail::Other(anyhow!(
                "Resend answered {status}: {}",
                message(&value)
            ))),
        }
    }

    /// The ID of a domain in the operator's account, by name.
    pub async fn find(&self, name: &str) -> Result<Option<String>, Fail> {
        let (status, value) = self.call(reqwest::Method::GET, "/domains", None).await?;
        if status != 200 {
            return Err(Fail::Other(anyhow!(
                "Resend answered {status}: {}",
                message(&value)
            )));
        }
        Ok(value["data"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|d| d["name"].as_str() == Some(name))
            .and_then(|d| d["id"].as_str().map(Into::into)))
    }

    /// None when the domain is gone from Resend.
    pub async fn get_domain(&self, name: &str, id: &str) -> Result<Option<Domain>, Fail> {
        match self
            .call(reqwest::Method::GET, &format!("/domains/{id}"), None)
            .await?
        {
            (200, value) => Ok(domain(name, &value)),
            (404, _) => Ok(None),
            (status, value) => Err(Fail::Other(anyhow!(
                "Resend answered {status}: {}",
                message(&value)
            ))),
        }
    }

    /// Asks Resend to look for the records now.
    pub async fn verify(&self, id: &str) -> Result<(), Fail> {
        match self
            .call(
                reqwest::Method::POST,
                &format!("/domains/{id}/verify"),
                None,
            )
            .await?
        {
            (200..=202, _) => Ok(()),
            (status, value) => Err(Fail::Other(anyhow!(
                "Resend answered {status}: {}",
                message(&value)
            ))),
        }
    }

    /// Removes a domain. One that is already gone counts as removed.
    pub async fn delete_domain(&self, id: &str) -> Result<(), Fail> {
        match self
            .call(reqwest::Method::DELETE, &format!("/domains/{id}"), None)
            .await?
        {
            (200 | 202 | 204 | 404, _) => Ok(()),
            (status, value) => Err(Fail::Other(anyhow!(
                "Resend answered {status}: {}",
                message(&value)
            ))),
        }
    }
}

fn message(value: &Value) -> String {
    value["message"]
        .as_str()
        .unwrap_or("no message")
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect()
}

/// Resend's answer when a domain is already in an account.
fn taken(value: &Value) -> bool {
    let text = message(value).to_lowercase();
    text.contains("registered already")
        || text.contains("already exists")
        || text.contains("already registered")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_domains_and_waits() {
        let answer = json!({"id":"4dd369bc-aa82-4ff3-97de-514ae3000ee0","name":"example.com","status":"not_started",
            "records":[
                {"record":"DKIM","name":"resend._domainkey","type":"TXT","ttl":"Auto","status":"not_started","value":"p=MIGf"},
                {"record":"SPF","name":"send","type":"MX","ttl":"Auto","status":"not_started","value":"feedback-smtp.us-east-1.amazonses.com","priority":10},
                {"record":"SPF","name":"send","type":"TXT","ttl":"Auto","status":"not_started","value":"v=spf1 include:amazonses.com ~all"},
                {"record":"Tracking","name":"links","type":"CNAME","value":"links1.resend-dns.com"}]});
        let found = domain("example.com", &answer).unwrap();
        assert_eq!((found.state, found.idle), ("pending", true));
        assert_eq!(
            found.records,
            json!([
            {"type":"TXT","name":"resend._domainkey.example.com","value":"p=MIGf","priority":null},
            {"type":"MX","name":"send.example.com","value":"feedback-smtp.us-east-1.amazonses.com","priority":10},
            {"type":"TXT","name":"send.example.com","value":"v=spf1 include:amazonses.com ~all","priority":null}])
        );
        let verified = domain(
            "example.com",
            &json!({"id":"a-1","status":"verified","records":[]}),
        )
        .unwrap();
        assert_eq!((verified.state, verified.idle), ("verified", false));
        assert!(domain("example.com", &json!({"id":"../x","status":"verified"})).is_none());
        assert!(taken(
            &json!({"message":"The `example.com` domain has been registered already."})
        ));
        assert!(!taken(
            &json!({"message":"You have reached your domain limit."})
        ));
        let mut headers = reqwest::header::HeaderMap::new();
        assert_eq!(wait(&headers), 1);
        headers.insert("ratelimit-reset", "7".parse().unwrap());
        assert_eq!(wait(&headers), 7);
        headers.insert("retry-after", "99999".parse().unwrap());
        assert_eq!(wait(&headers), 3600);
    }
}
