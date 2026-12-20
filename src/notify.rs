//! Durable mail notifications. A notification is only a wake-up signal. It
//! carries identifiers, and clients fetch mail through the API.
use crate::{
    db::{self, begin},
    guard::Guard,
    outbound::backoff,
    push::{self, Vapid},
    secrets::{self, Master},
};
use anyhow::{Result, ensure};
use hmac::{Hmac, KeyInit, Mac};
use reqwest::{StatusCode, header};
use serde_json::json;
use sha2::Sha256;
use sqlx::PgPool;
use std::{
    env,
    sync::{Arc, atomic::Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::sleep;
use uuid::Uuid;

const WORKERS: usize = 8;

pub fn context(tenant: Uuid, mailbox: Uuid) -> String {
    format!("webhook:{tenant}:{mailbox}")
}

pub fn sign(secret: &[u8], timestamp: u64, body: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("any key length");
    mac.update(format!("{timestamp}.{body}").as_bytes());
    format!("v1={}", hex::encode(mac.finalize().into_bytes()))
}

#[derive(Debug, PartialEq)]
enum Outcome {
    Delivered(u16),
    /// Optional minimum delay in seconds requested by the destination.
    Retry(&'static str, Option<u16>, Option<f64>),
    Exhausted(&'static str, Option<u16>),
    Cancelled(&'static str),
    /// The push service dropped this subscription.
    Gone(u16),
}
use Outcome::*;

#[derive(sqlx::FromRow)]
struct Job {
    kind: String,
    event_id: Uuid,
    mailbox_id: Uuid,
    email_id: Option<i64>,
    send_id: Option<Uuid>,
    attempts: i32,
    destination: Uuid,
    url: Option<String>,
    encrypted_secret: Option<Vec<u8>>,
    p256dh: Option<Vec<u8>>,
    auth: Option<Vec<u8>>,
}

struct Worker {
    pool: PgPool,
    guard: Guard,
    master: Master,
    vapid: Option<Vapid>,
    retry_seconds: f64,
}

impl Worker {
    /// Join only a destination that is current now. Anything else has no URL.
    async fn load(&self, tenant: Uuid, id: Uuid, lease: Uuid) -> Result<Job, sqlx::Error> {
        let mut tx = begin(&self.pool, tenant).await?;
        let job = sqlx::query_as(
            "SELECT j.kind,j.event_id,j.mailbox_id,j.email_id,j.send_id,j.attempts,j.destination,
            coalesce(w.url,s.endpoint) AS url,w.encrypted_secret,s.p256dh,s.auth
            FROM notification_jobs j
            LEFT JOIN mailboxes m ON m.tenant_id=j.tenant_id AND m.mailbox_id=j.mailbox_id
                AND m.active AND m.notify_mode=j.kind
            LEFT JOIN webhook_endpoints w ON j.kind='webhook' AND w.tenant_id=m.tenant_id
                AND w.mailbox_id=m.mailbox_id AND w.version=j.destination
                AND (j.send_id IS NULL OR w.send_events)
            LEFT JOIN (push_subscriptions s JOIN api_keys k ON k.tenant_id=s.tenant_id AND k.key_id=s.key_id
                    AND k.revoked_at IS NULL AND (k.expires_at IS NULL OR k.expires_at>clock_timestamp()))
                ON j.kind='push' AND s.tenant_id=m.tenant_id AND s.mailbox_id=m.mailbox_id
                AND s.subscription_id=j.destination
            WHERE j.tenant_id=$1 AND j.job_id=$2 AND j.lease_id=$3",
        )
        .bind(tenant)
        .bind(id)
        .bind(lease)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(job)
    }

    async fn deliver(&self, tenant: Uuid, job: &Job) -> Result<Outcome> {
        let Some(url) = job.url.as_deref() else {
            return Ok(Cancelled("destination_revoked"));
        };
        // Configuration may have become stricter since the URL was saved.
        let Some(url) = self.guard.parse(url) else {
            return Ok(Exhausted("destination_not_allowed", None));
        };
        let body = match (job.send_id, job.email_id) {
            (Some(send), _) => json!({"event_id":job.event_id,"type":"send.status",
                "mailbox_id":job.mailbox_id,"send_id":send}),
            (None, email) => json!({"event_id":job.event_id,"type":"mail.received",
                "mailbox_id":job.mailbox_id,"email_id":email.map(|n| n.to_string())}),
        }
        .to_string();
        let request = if let Some(sealed) = &job.encrypted_secret {
            let secret = secrets::open(&self.master, &context(tenant, job.mailbox_id), sealed)?;
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
            self.guard
                .post(url)
                .header(header::CONTENT_TYPE, "application/json")
                .header("FayMail-Timestamp", now)
                .header("FayMail-Signature", sign(&secret, now, &body))
                .body(body)
        } else {
            let Some(vapid) = &self.vapid else {
                return Ok(Retry("push_not_configured", None, None));
            };
            let (Some(key), Some(auth)) = (&job.p256dh, &job.auth) else {
                return Ok(Cancelled("destination_revoked"));
            };
            let authorization = vapid.authorization(&url)?;
            self.guard
                .post(url)
                .header(header::AUTHORIZATION, authorization)
                .header(header::CONTENT_ENCODING, "aes128gcm")
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header("TTL", "86400")
                // An offline device needs only the latest signal per mailbox.
                .header("Topic", job.mailbox_id.simple().to_string())
                .body(push::encrypt(key, auth, body.as_bytes())?)
        };
        // Only the status matters. The response body is never read.
        Ok(match request.send().await {
            Ok(response) => {
                let wait = response
                    .headers()
                    .get(header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()?.parse::<u32>().ok())
                    .map(|n| f64::from(n.min(3600)));
                classify(&job.kind, response.status(), wait)
            }
            Err(e) if e.is_timeout() => Retry("timeout", None, None),
            Err(_) => Retry("connection_failed", None, None),
        })
    }

    async fn finish(
        &self,
        tenant: Uuid,
        id: Uuid,
        lease: Uuid,
        job: &Job,
        outcome: &Outcome,
    ) -> Result<(), sqlx::Error> {
        let mut delay = backoff(self.retry_seconds, job.attempts);
        let (status, error, code) = match *outcome {
            Delivered(code) => ("delivered", None, Some(code)),
            Retry(error, code, wait) => {
                delay = delay.max(wait.unwrap_or_default());
                ("queued", Some(error), code)
            }
            Exhausted(error, code) => ("exhausted", Some(error), code),
            Cancelled(error) => ("cancelled", Some(error), None),
            Gone(code) => ("cancelled", Some("subscription_expired"), Some(code)),
        };
        let mut tx = begin(&self.pool, tenant).await?;
        sqlx::query(
            "UPDATE notification_jobs SET
                status=CASE WHEN $4='queued' AND expires_at<clock_timestamp()+$7*interval '1 second'
                    THEN 'exhausted' ELSE $4 END,
                error=$5,http_status=$6,next_attempt_at=clock_timestamp()+$7*interval '1 second',
                lease_id=NULL,lease_expires_at=NULL,updated_at=clock_timestamp()
            WHERE tenant_id=$1 AND job_id=$2 AND lease_id=$3",
        )
        .bind(tenant)
        .bind(id)
        .bind(lease)
        .bind(status)
        .bind(error)
        .bind(code.map(i32::from))
        .bind(delay)
        .execute(&mut *tx)
        .await?;
        if matches!(outcome, Gone(_)) {
            // The browser may have refreshed the same endpoint meanwhile. Compare its keys.
            sqlx::query(
                "DELETE FROM push_subscriptions WHERE tenant_id=$1 AND subscription_id=$2 AND p256dh=$3 AND auth=$4",
            )
            .bind(tenant)
            .bind(job.destination)
            .bind(&job.p256dh)
            .bind(&job.auth)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await
    }

    async fn step(&self) -> Result<bool> {
        let Some((tenant, id, lease)) =
            sqlx::query_as::<_, (Uuid, Uuid, Uuid)>("SELECT * FROM fay_claim_notification()")
                .fetch_optional(&self.pool)
                .await?
        else {
            return Ok(false);
        };
        let job = self.load(tenant, id, lease).await?;
        let outcome = self.deliver(tenant, &job).await.unwrap_or_else(|e| {
            eprintln!("Notification {id}: {e}");
            Retry("internal_error", None, None)
        });
        if !matches!(outcome, Delivered(_)) {
            eprintln!("Notification {id}: {outcome:?}");
        }
        // If this write fails, the lease expires and the job runs again.
        self.finish(tenant, id, lease, &job, &outcome).await?;
        Ok(true)
    }
}

fn classify(kind: &str, status: StatusCode, wait: Option<f64>) -> Outcome {
    let code = status.as_u16();
    match code {
        200..=299 => Delivered(code),
        404 | 410 if kind == "push" => Gone(code),
        408 | 429 | 500..=599 => Retry("destination_unavailable", Some(code), wait),
        // A push service will not change its mind about the same request. A
        // webhook owner can fix their endpoint, so keep trying until expiry.
        _ if kind == "push" => Exhausted("push_rejected", Some(code)),
        _ => Retry("destination_rejected", Some(code), wait),
    }
}

pub async fn run() -> Result<()> {
    let retry_seconds: f64 = env::var("FAY_NOTIFY_RETRY_SECONDS")
        .unwrap_or_else(|_| "30".into())
        .parse()?;
    ensure!(
        (0.1..=3600.0).contains(&retry_seconds),
        "invalid FAY_NOTIFY_RETRY_SECONDS"
    );
    let master = secrets::master()?;
    let worker = Arc::new(Worker {
        pool: db::runtime().await?,
        guard: Guard::configured()?,
        vapid: Vapid::configured(&master)?,
        master,
        retry_seconds,
    });
    if worker.vapid.is_none() {
        eprintln!("FAY_VAPID_SUBJECT is not set. Push notifications will wait.");
    }
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..WORKERS {
        let worker = worker.clone();
        tasks.spawn(async move {
            while !crate::STOPPING.load(Ordering::Relaxed) {
                match worker.step().await {
                    Ok(true) => continue,
                    Ok(false) => sleep(Duration::from_secs(1)).await,
                    Err(e) => {
                        eprintln!("notification worker: {e}");
                        sleep(Duration::from_secs(5)).await;
                    }
                }
            }
        });
    }
    println!("Notification worker ready");
    crate::drain(tasks).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn responses() {
        let check = |kind, code| classify(kind, StatusCode::from_u16(code).unwrap(), Some(9.0));
        assert_eq!(check("webhook", 204), Delivered(204));
        assert_eq!(check("push", 410), Gone(410));
        assert_eq!(check("push", 403), Exhausted("push_rejected", Some(403)));
        // Redirects are not followed and count as a failure.
        for code in [302, 404, 410] {
            let expected = Retry("destination_rejected", Some(code), Some(9.0));
            assert_eq!(check("webhook", code), expected);
        }
        let expected = Retry("destination_unavailable", Some(429), Some(9.0));
        assert_eq!(check("push", 429), expected);
    }
}
