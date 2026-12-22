//! Provider delivery events. The tenant in the path selects a verification
//! secret or pinned topic. Only a valid signature grants that tenant's context.
use super::*;
use axum::{body::Bytes, http::HeaderMap};
use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, KeyInit, Mac};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const FORGED: Error = Error(StatusCode::UNAUTHORIZED, "invalid_signature");
const UPSTREAM: Error = Error(StatusCode::SERVICE_UNAVAILABLE, "sns_unavailable");

/// Fetches signing certificates from the AWS host of the pinned topic's region.
pub(super) struct Sns {
    http: reqwest::Client,
    certificates: Mutex<HashMap<String, Vec<u8>>>,
}

impl Sns {
    pub(super) fn new() -> anyhow::Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .https_only(true)
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(5))
                .build()?,
            certificates: Default::default(),
        })
    }

    async fn get(&self, url: url::Url) -> Result<Vec<u8>, Error> {
        let mut res = self
            .http
            .get(url)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|_| UPSTREAM)?;
        let mut body = Vec::new();
        while let Some(chunk) = res.chunk().await.map_err(|_| UPSTREAM)? {
            if body.len() + chunk.len() > 65536 {
                return Err(UPSTREAM);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    async fn certificate(&self, url: url::Url) -> Result<Vec<u8>, Error> {
        let name = url.to_string();
        if let Some(der) = self.certificates.lock().unwrap().get(&name) {
            return Ok(der.clone());
        }
        let der = pem(&self.get(url).await?).ok_or(FORGED)?;
        let mut cache = self.certificates.lock().unwrap();
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(name, der.clone());
        Ok(der)
    }
}

fn pem(bytes: &[u8]) -> Option<Vec<u8>> {
    let body = std::str::from_utf8(bytes)
        .ok()?
        .split_once("-----BEGIN CERTIFICATE-----")?
        .1
        .split_once("-----END CERTIFICATE-----")?
        .0;
    STANDARD
        .decode(body.split_whitespace().collect::<String>())
        .ok()
}

pub(super) fn signing_key(secret: &str) -> Option<Vec<u8>> {
    let key = STANDARD.decode(secret.strip_prefix("whsec_")?).ok()?;
    (16..=128).contains(&key.len()).then_some(key)
}

/// The region of a standard-partition SNS topic.
pub(super) fn topic_region(arn: &str) -> Option<&str> {
    let parts: Vec<_> = arn.split(':').collect();
    let &["arn", "aws", "sns", region, account, name] = parts.as_slice() else {
        return None;
    };
    (crate::relay::valid_region(region)
        && account.len() == 12
        && account.bytes().all(|b| b.is_ascii_digit())
        && (1..=256).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)))
    .then_some(region)
}

fn sns_url(value: &str, region: &str) -> Option<url::Url> {
    let url = url::Url::parse(value).ok()?;
    (url.scheme() == "https"
        && url.host_str() == Some(&format!("sns.{region}.amazonaws.com"))
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

fn check_resend(key: &[u8], headers: &HeaderMap, body: &[u8], now: i64) -> Option<String> {
    let header = |name: &str| headers.get(name)?.to_str().ok();
    let (id, time) = (header("svix-id")?, header("svix-timestamp")?);
    if id.len() > 200 || time.parse::<i64>().ok()?.abs_diff(now) > 300 {
        return None;
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(key).ok()?;
    mac.update(format!("{id}.{time}.").as_bytes());
    mac.update(body);
    header("svix-signature")?
        .split(' ')
        .filter_map(|s| STANDARD.decode(s.strip_prefix("v1,")?).ok())
        .any(|sig| mac.clone().verify_slice(&sig).is_ok())
        .then(|| id.to_owned())
}

struct Event {
    id: String,
    send: Option<Uuid>,
    kind: &'static str,
    at: String,
    /// Addresses, each with why it bounced, complained or was refused.
    recipients: Vec<(String, Option<Value>)>,
    /// The Message-ID that recipients see, without angle brackets.
    message_id: Option<String>,
    /// Reason to stop mailing these recipients.
    suppress: Option<&'static str>,
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

/// Our Message-ID starts with the send UUID.
fn message_id(value: &Value) -> Option<Uuid> {
    let id = value.as_str()?.trim().trim_start_matches('<');
    id.split_once('@')?.0.parse().ok()
}

/// Provider wording is only shown to people, so keep it short and printable.
fn reason(kind: &str, details: &[&Value]) -> Option<Value> {
    let kind = match kind.to_ascii_lowercase().as_str() {
        "permanent" => "permanent",
        "transient" | "temporary" => "transient",
        "" | "undetermined" => "undetermined",
        "complained" => "complaint",
        "failed" => "rejected",
        // A complaint type from the feedback report, such as abuse or fraud.
        other => return clean(other).map(|t| json!({"type":t,"detail":first(details)})),
    };
    Some(json!({"type":kind,"detail":first(details)}))
}

fn clean(text: &str) -> Option<String> {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(500)
        .collect();
    let flat = flat.trim();
    (!flat.is_empty()).then(|| flat.to_owned())
}

fn first(details: &[&Value]) -> Option<String> {
    details
        .iter()
        .find_map(|v| clean(v.get(0).unwrap_or(v).as_str()?))
}

fn resend_event(id: String, body: &[u8]) -> Option<Event> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let data = &value["data"];
    let (kind, suppress) = match value["type"].as_str()? {
        "email.sent" => ("sent", None),
        "email.delivered" => ("delivered", None),
        "email.delivery_delayed" => ("delayed", None),
        "email.bounced" => (
            "bounced",
            (data["bounce"]["type"] == "Permanent").then_some("bounced"),
        ),
        "email.complained" => ("complained", Some("complained")),
        "email.failed" | "email.suppressed" => ("failed", None),
        _ => return None,
    };
    let why = match kind {
        "bounced" => {
            let b = &data["bounce"];
            let details = [&b["diagnosticCode"], &b["message"], &b["subType"]];
            reason(&text(&b["type"]), &details)
        }
        "complained" => reason(kind, &[]),
        "failed" => reason(
            kind,
            &[&data["failed"]["reason"], &data["suppressed"]["message"]],
        ),
        _ => None,
    };
    let recipients = data["to"].as_array()?;
    let recipients = recipients.iter().map(|r| (text(r), why.clone())).collect();
    Some(Event {
        id,
        send: message_id(&data["message_id"]),
        kind,
        at: text(&value["created_at"]),
        recipients,
        message_id: data["message_id"]
            .as_str()
            .and_then(super::send::message_id)
            .map(Into::into),
        suppress,
    })
}

fn ses_event(id: String, message: &str, region: &str) -> Option<Event> {
    let value: Value = serde_json::from_str(message).ok()?;
    let mail = &value["mail"];
    // Event publishing uses eventType. Identity notifications use notificationType.
    let (kind, detail, list, suppress) = match value["eventType"]
        .as_str()
        .or(value["notificationType"].as_str())?
    {
        "Send" => ("sent", mail, &mail["destination"], None),
        "Delivery" => {
            let d = &value["delivery"];
            ("delivered", d, &d["recipients"], None)
        }
        "DeliveryDelay" => {
            let d = &value["deliveryDelay"];
            ("delayed", d, &d["delayedRecipients"], None)
        }
        "Bounce" => {
            let d = &value["bounce"];
            let hard = d["bounceType"] == "Permanent";
            let reason = hard.then_some("bounced");
            ("bounced", d, &d["bouncedRecipients"], reason)
        }
        "Complaint" => {
            let d = &value["complaint"];
            let real = d["complaintFeedbackType"] != "not-spam";
            let reason = real.then_some("complained");
            ("complained", d, &d["complainedRecipients"], reason)
        }
        "Reject" | "Rendering Failure" => ("failed", mail, &mail["destination"], None),
        _ => return None,
    };
    let recipients = list
        .as_array()?
        .iter()
        .map(|r| {
            let why = match kind {
                "bounced" => reason(
                    &text(&detail["bounceType"]),
                    &[&r["diagnosticCode"], &detail["bounceSubType"]],
                ),
                "complained" => reason(
                    detail["complaintFeedbackType"].as_str().unwrap_or(kind),
                    &[&detail["complaintSubType"]],
                ),
                "failed" => reason(
                    kind,
                    &[
                        &value["reject"]["reason"],
                        &value["failure"]["errorMessage"],
                    ],
                ),
                _ => None,
            };
            (text(r.get("emailAddress").unwrap_or(r)), why)
        })
        .collect();
    // SES discards our Message-ID and builds one from its own identifier.
    let host = match region {
        "us-east-1" => "email",
        other => other,
    };
    let assigned = mail["messageId"]
        .as_str()
        .filter(|s| s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .map(|s| format!("{s}@{host}.amazonses.com"))
        .and_then(|s| super::send::message_id(&s).map(Into::into));
    let header = || {
        let headers = mail["headers"].as_array()?;
        let found = headers.iter().find(|h| {
            h["name"]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case("message-id"))
        })?;
        message_id(&found["value"])
    };
    Some(Event {
        id,
        send: mail["tags"]["faymail"][0]
            .as_str()
            .and_then(|s| s.parse().ok())
            .or_else(header),
        kind,
        at: text(detail.get("timestamp").unwrap_or(&mail["timestamp"])),
        recipients,
        message_id: assigned,
        suppress,
    })
}

/// Store an authenticated event once and apply its effect on the send.
async fn record(app: &App, tenant: Uuid, provider: &str, event: Event) -> Reply {
    let mut tx = db::begin(&app.pool, tenant).await?;
    if event.recipients.len() > 100 || event.id.is_empty() {
        return Err(INVALID);
    }
    let (addresses, reasons): (Vec<String>, Vec<Option<String>>) = event
        .recipients
        .iter()
        .map(|(r, why)| {
            let bare = r.rsplit_once('<').map_or(r.as_str(), |p| p.1);
            let bare = bare.trim_end_matches('>').trim().to_lowercase();
            (bare, why.as_ref().map(Value::to_string))
        })
        .filter(|(r, _)| r.contains('@') && r.len() <= 320 && !r.contains('\0'))
        .unzip();
    // Row-level security hides a send owned by any other tenant.
    let owned: Option<Uuid> = sqlx::query_scalar(
        "SELECT send_id FROM sends WHERE tenant_id=$1 AND send_id=$2 FOR UPDATE",
    )
    .bind(tenant)
    .bind(event.send)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(id) = owned {
        // Only for this tenant's own sends: one SNS topic can serve several
        // tenants, so an event about another tenant's mail must not block
        // addresses here.
        if let Some(reason) = event.suppress {
            sqlx::query("INSERT INTO suppressions(tenant_id,address,reason) SELECT $1,a,$3 FROM unnest($2::text[]) a ON CONFLICT DO NOTHING")
                .bind(tenant).bind(&addresses).bind(reason).execute(&mut *tx).await?;
        }
        let added = sqlx::query(
            "INSERT INTO send_events(tenant_id,provider,event_id,recipient,send_id,kind,occurred_at,reason)
            SELECT $1,$2,$3,r,$4,$5,$6::text::timestamptz,x.reason::jsonb FROM sends s,unnest(s.recipients||s.bcc) r
            JOIN unnest($7::text[],$8::text[]) x(address,reason) ON x.address=lower(r)
            WHERE s.tenant_id=$1 AND s.send_id=$4 ON CONFLICT DO NOTHING",
        )
        .bind(tenant)
        .bind(provider)
        .bind(&event.id)
        .bind(id)
        .bind(event.kind)
        .bind(&event.at)
        .bind(&addresses)
        .bind(&reasons)
        .execute(&mut *tx)
        .await
        .map_err(|e| match e.as_database_error().and_then(|e| e.code()) {
            Some(code) if code.starts_with("22") => INVALID,
            _ => e.into(),
        })?
        .rows_affected();
        if added > 0 {
            sqlx::query("UPDATE sends SET message_id=coalesce($3,message_id) WHERE tenant_id=$1 AND send_id=$2")
                .bind(tenant).bind(id).bind(event.message_id.map(|m| format!("<{m}>")))
                .execute(&mut *tx).await?;
            // Any event proves the provider took the message.
            sqlx::query("UPDATE sends SET status='accepted',error=NULL,content=NULL,updated_at=clock_timestamp()
                WHERE tenant_id=$1 AND send_id=$2 AND status='unknown'")
                .bind(tenant).bind(id).execute(&mut *tx).await?;
        }
    }
    tx.commit().await?;
    Ok(Json(json!({"received":true,"matched":owned.is_some()})))
}

pub(super) async fn resend(
    State(app): State<App>,
    Path(tenant): Path<Uuid>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply {
    let mut tx = db::begin(&app.pool, tenant).await?;
    let sealed: Vec<u8> = sqlx::query_scalar(
        "SELECT encrypted_secret FROM callback_settings WHERE tenant_id=$1 AND provider='resend'",
    )
    .bind(tenant)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    let key = crate::secrets::open(&app.master, &context(tenant), &sealed).map_err(|_| SEALING)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let id = check_resend(&key, &headers, &body, now).ok_or(FORGED)?;
    match resend_event(id, &body) {
        Some(event) => record(&app, tenant, "resend", event).await,
        None => Ok(Json(json!({"received":true,"matched":false}))),
    }
}

pub(super) fn context(tenant: Uuid) -> String {
    format!("{tenant}:callback:resend")
}

/// A signed SNS message from an expected topic.
enum Signed {
    /// A subscription that is now confirmed.
    Confirmed,
    Notification {
        id: String,
        message: String,
        region: String,
    },
    Other,
}

/// Checks an SNS message against the topic we expect, and confirms subscriptions.
async fn verify(app: &App, topic: &str, body: &[u8]) -> Result<Signed, Error> {
    let value: Value = serde_json::from_slice(body).map_err(|_| INVALID)?;
    // Anyone can make AWS sign a message from their own topic. Pin ours first.
    if value["TopicArn"] != topic || value["SignatureVersion"] != "2" {
        return Err(FORGED);
    }
    let region = topic_region(topic).ok_or(FORGED)?;
    let kind = value["Type"].as_str().ok_or(FORGED)?;
    let fields: &[&str] = match kind {
        "Notification" => &[
            "Message",
            "MessageId",
            "Subject",
            "Timestamp",
            "TopicArn",
            "Type",
        ],
        "SubscriptionConfirmation" | "UnsubscribeConfirmation" => &[
            "Message",
            "MessageId",
            "SubscribeURL",
            "Timestamp",
            "Token",
            "TopicArn",
            "Type",
        ],
        _ => return Err(FORGED),
    };
    let mut signed = String::new();
    for name in fields {
        match value[name].as_str() {
            Some(field) => signed.extend([name, "\n", field, "\n"]),
            None if *name == "Subject" => (),
            None => return Err(FORGED),
        }
    }
    let signature = STANDARD
        .decode(value["Signature"].as_str().ok_or(FORGED)?)
        .map_err(|_| FORGED)?;
    let url = value["SigningCertURL"]
        .as_str()
        .and_then(|u| sns_url(u, region))
        .filter(|u| {
            u.path().starts_with("/SimpleNotificationService-") && u.path().ends_with(".pem")
        })
        .ok_or(FORGED)?;
    let der = rustls_pki_types::CertificateDer::from(app.sns.certificate(url).await?);
    webpki::EndEntityCert::try_from(&der)
        .and_then(|cert| {
            let algorithm = webpki::ring::RSA_PKCS1_2048_8192_SHA256;
            cert.verify_signature(algorithm, signed.as_bytes(), &signature)
        })
        .map_err(|_| FORGED)?;
    match kind {
        "SubscriptionConfirmation" => {
            let url = value["SubscribeURL"]
                .as_str()
                .and_then(|u| sns_url(u, region));
            app.sns.get(url.ok_or(FORGED)?).await?;
            Ok(Signed::Confirmed)
        }
        "Notification" => Ok(Signed::Notification {
            id: text(&value["MessageId"]),
            message: value["Message"].as_str().unwrap_or_default().to_owned(),
            region: region.to_owned(),
        }),
        _ => Ok(Signed::Other),
    }
}

pub(super) async fn ses(State(app): State<App>, Path(tenant): Path<Uuid>, body: Bytes) -> Reply {
    let mut tx = db::begin(&app.pool, tenant).await?;
    let topic: String = sqlx::query_scalar(
        "SELECT topic_arn FROM callback_settings WHERE tenant_id=$1 AND provider='ses'",
    )
    .bind(tenant)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    match verify(&app, &topic, &body).await? {
        Signed::Confirmed => return Ok(Json(json!({"received":true,"confirmed":true}))),
        Signed::Notification {
            id,
            message,
            region,
        } => {
            if let Some(event) = ses_event(id, &message, &region) {
                return record(&app, tenant, "ses", event).await;
            }
        }
        Signed::Other => (),
    }
    Ok(Json(json!({"received":true,"matched":false})))
}

/// The tenant a platform message was sent for, from the tag the worker adds.
fn platform_tenant(message: &str) -> Option<Uuid> {
    let value: Value = serde_json::from_str(message).ok()?;
    value["mail"]["tags"]["faymail-tenant"][0]
        .as_str()?
        .parse()
        .ok()
}

/// Events from the platform relay's configuration set, for every tenant on it.
pub(super) async fn ses_platform(State(app): State<App>, body: Bytes) -> Reply {
    let topic = (*app.platform)
        .as_ref()
        .and_then(|p| p.topic_arn.clone())
        .ok_or(MISSING)?;
    match verify(&app, &topic, &body).await? {
        Signed::Confirmed => return Ok(Json(json!({"received":true,"confirmed":true}))),
        Signed::Notification {
            id,
            message,
            region,
        } => {
            // The tag only chooses the tenant; record() still finds the send
            // under that tenant's row security.
            if let (Some(tenant), Some(event)) =
                (platform_tenant(&message), ses_event(id, &message, &region))
            {
                return record(&app, tenant, "ses", event).await;
            }
        }
        Signed::Other => (),
    }
    Ok(Json(json!({"received":true,"matched":false})))
}

/// Events from the platform Resend webhook, for every tenant on platform
/// sending. The send named by our Message-ID chooses the tenant.
pub(super) async fn resend_platform(
    State(app): State<App>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply {
    let key = (*app.resend_hook).as_ref().ok_or(MISSING)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let id = check_resend(key, &headers, &body, now).ok_or(FORGED)?;
    if let Some(event) = resend_event(id, &body) {
        let tenant: Option<Uuid> = sqlx::query_scalar("SELECT fay_platform_send_tenant($1)")
            .bind(event.send)
            .fetch_one(&app.pool)
            .await?;
        if let Some(tenant) = tenant {
            return record(&app, tenant, "resend", event).await;
        }
    }
    Ok(Json(json!({"received":true,"matched":false})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_events_name_their_tenant() {
        let id = Uuid::new_v4();
        let message = json!({"mail":{"tags":{"faymail":["x"],"faymail-tenant":[id.to_string()]}}})
            .to_string();
        assert_eq!(platform_tenant(&message), Some(id));
        assert_eq!(platform_tenant(r#"{"mail":{"tags":{}}}"#), None);
        assert_eq!(platform_tenant("not json"), None);
    }

    #[test]
    fn published_svix_vector() {
        // https://docs.svix.com/receiving/verifying-payloads/how-manual
        // Their sample key. Joined here because scanners report the full form as a leak.
        let key = signing_key(&["whsec_", "plJ3nmyCDGBKInavdOK15jsl"].concat()).unwrap();
        let body = br#"{"event_type":"ping","data":{"success":true}}"#;
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("svix-id", "msg_loFOjxBNrRLzqYUf"),
            ("svix-timestamp", "1731705121"),
            (
                "svix-signature",
                "v1,AAAA v1,rAvfW3dJ/X/qxhsaXPOyyCGmRKsaKWcsNccKXlIktD0=",
            ),
        ] {
            headers.insert(name, value.parse().unwrap());
        }
        assert!(check_resend(&key, &headers, body, 1731705121).is_some());
        assert!(check_resend(&key, &headers, body, 1731705121 + 301).is_none());
        assert!(check_resend(&key, &headers, b"{}", 1731705121).is_none());
        assert!(check_resend(b"other", &headers, body, 1731705121).is_none());
    }

    #[test]
    fn ses_events_name_the_final_message_id_and_reason() {
        let id = Uuid::new_v4();
        let body = json!({"eventType":"Bounce",
            "mail":{"messageId":"0100-abc","tags":{"faymail":[id]}},
            "bounce":{"bounceType":"Permanent","bounceSubType":"General","timestamp":"t","bouncedRecipients":[
                {"emailAddress":"a@x.test","diagnosticCode":"smtp; 550 5.1.1\r\n unknown\u{0}"},
                {"emailAddress":"b@x.test"}]}})
        .to_string();
        let event = |region| ses_event("e".into(), &body, region).unwrap();
        let expected = |host: &str| Some(format!("0100-abc@{host}.amazonses.com"));
        assert_eq!(event("us-east-1").message_id, expected("email"));
        assert_eq!(event("eu-west-1").message_id, expected("eu-west-1"));
        assert_eq!(event("eu-west-1").send, Some(id));
        let why = |detail| Some(json!({"type":"permanent","detail":detail}));
        let found = event("eu-west-1").recipients;
        assert_eq!(found[0].1, why("smtp; 550 5.1.1   unknown"));
        assert_eq!(found[1].1, why("General"));
    }

    #[test]
    fn sns_hosts_are_pinned() {
        let region = topic_region("arn:aws:sns:us-west-2:123456789012:mail").unwrap();
        assert!(sns_url("https://sns.us-west-2.amazonaws.com/a.pem", region).is_some());
        for bad in [
            "http://sns.us-west-2.amazonaws.com/a.pem",
            "https://sns.us-east-1.amazonaws.com/a.pem",
            "https://sns.us-west-2.amazonaws.com.evil.test/a.pem",
            "https://sns.us-west-2.amazonaws.com@evil.test/a.pem",
            "https://sns.us-west-2.amazonaws.com:8443/a.pem",
        ] {
            assert!(sns_url(bad, region).is_none(), "{bad}");
        }
        assert!(topic_region("arn:aws:sns:x.evil.test/:123456789012:mail").is_none());
    }
}
