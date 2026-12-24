//! Durable outbound jobs. Maddy relays synchronously, so each reply describes
//! what the provider said. FayMail owns every retry.
use crate::{
    db::{self, begin},
    relay,
    storage::Store,
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use mail_builder::{MessageBuilder, mime::MimePart};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::{
    env,
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{Instant, sleep, sleep_until, timeout},
};
use uuid::Uuid;

// Both stages together stay below the ten-minute lease set by fay_claim_send.
const SETUP: Duration = Duration::from_secs(240);
const RESPONSE: Duration = Duration::from_secs(300);

/// Most recipients of one message, as the API allows.
const MOST: f64 = 50.0;

/// How much is sent at once.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Pace {
    workers: usize,
    /// Sends in progress for one account.
    slots: usize,
    /// Recipients a second through the operator's provider, for all accounts.
    per_second: Option<f64>,
}

impl Pace {
    fn configured() -> Result<Self> {
        let read = |name| env::var(name).ok().filter(|v| !v.trim().is_empty());
        Self::read(
            read("FAY_SEND_WORKERS"),
            read("FAY_SEND_PER_ACCOUNT"),
            read("FAY_PLATFORM_SEND_PER_SECOND"),
        )
    }

    fn read(
        workers: Option<String>,
        slots: Option<String>,
        per_second: Option<String>,
    ) -> Result<Self> {
        let number = |v: Option<String>, or: usize| v.map_or(Ok(or), |v| v.trim().parse());
        let workers = number(workers, 4).context("invalid FAY_SEND_WORKERS")?;
        ensure!(
            (1..=64).contains(&workers),
            "FAY_SEND_WORKERS must be between 1 and 64"
        );
        let slots = number(slots, 2.min(workers)).context("invalid FAY_SEND_PER_ACCOUNT")?;
        ensure!(
            (1..=workers).contains(&slots),
            "FAY_SEND_PER_ACCOUNT must be between 1 and FAY_SEND_WORKERS ({workers})"
        );
        let per_second: Option<f64> = per_second
            .map(|v| v.trim().parse())
            .transpose()
            .context("invalid FAY_PLATFORM_SEND_PER_SECOND")?;
        // Every worker may hold a full message. Its wait and SETUP must fit in the lease.
        let least = workers as f64 * MOST / 200.0;
        ensure!(
            per_second.is_none_or(|n| n >= least && n <= 10000.0),
            "FAY_PLATFORM_SEND_PER_SECOND must be at least {least} with {workers} workers"
        );
        Ok(Self {
            workers,
            slots,
            per_second,
        })
    }
}

/// Memory for messages in progress, for all workers together. A message exists
/// several times while it is built: its files, their base64, the message, its
/// SMTP form and the Sent copy. A container with 128 MB must hold them all.
struct Memory {
    free: Arc<Semaphore>,
    /// Claims go one by one, so the room a claim was given is still there after it.
    claim: tokio::sync::Mutex<()>,
}

impl Memory {
    const KIB: usize = 72 * 1024;
    /// Memory needed for each byte of a message while it is built, and once it
    /// only waits for the provider.
    const BUILD: usize = 7;
    const WAIT: usize = 3;
    /// Messages up to this size, codes among them, never wait for room.
    const SMALL: usize = 64 * 1024;

    fn new() -> Self {
        Self {
            free: Arc::new(Semaphore::new(Self::KIB)),
            claim: tokio::sync::Mutex::new(()),
        }
    }

    /// The largest message there is room for. One alone always fits.
    fn room(&self) -> i64 {
        match self.free.available_permits() {
            Self::KIB => i64::MAX,
            free => (free * 1024 / Self::BUILD) as i64,
        }
    }

    fn cost(size: usize, copies: usize) -> usize {
        match size <= Self::SMALL {
            true => 0,
            false => (size * copies).div_ceil(1024).min(Self::KIB),
        }
    }

    fn take(&self, size: usize) -> Option<OwnedSemaphorePermit> {
        let cost = Self::cost(size, Self::BUILD) as u32;
        self.free.clone().try_acquire_many_owned(cost).ok()
    }

    /// Gives back what only building needed.
    fn built(size: usize, held: &mut OwnedSemaphorePermit) {
        let keep = Self::cost(size, Self::WAIT);
        drop(held.split(held.num_permits().saturating_sub(keep)));
    }
}

/// Spreads recipients over time, for one send worker process.
struct Limiter {
    per_second: Option<f64>,
    free: Mutex<Instant>,
}

impl Limiter {
    /// When a message for this many recipients may go. Takes its place.
    fn reserve(&self, recipients: usize, now: Instant) -> Instant {
        let Some(rate) = self.per_second else {
            return now;
        };
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        let at = (*free).max(now);
        *free = at + Duration::from_secs_f64(recipients as f64 / rate);
        at
    }
}

/// Exponential from the base delay, capped at an hour, with jitter.
pub fn backoff(base: f64, attempts: i32) -> f64 {
    (base * 2f64.powi((attempts - 1).clamp(0, 12))).min(3600.0)
        * (0.75 + rand::random::<f64>() / 2.0)
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct Content {
    pub subject: String,
    pub text: Option<String>,
    pub html: Option<String>,
    // Omitted when unused, so that requests without them keep the digest they
    // had before these fields existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// Message-IDs without angle brackets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<String>,
    /// Copied from the send key. It is not part of the request digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    /// The Message-ID a mail app chose, without angle brackets. The app keeps
    /// a copy under it, so replies must find the same ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

/// Describes one file. Its bytes are in the `attachments` column.
#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Attachment {
    pub name: String,
    pub content_type: String,
    pub size_bytes: usize,
    pub sha256: String,
    /// Set for an image the HTML shows inline, such as a signature logo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_id: Option<String>,
}

#[derive(Debug, PartialEq)]
enum Outcome {
    Accepted(i32),
    Retry(&'static str, Option<i32>),
    Failed(&'static str, Option<i32>),
    /// The provider may have the message. Never resend automatically.
    Unknown(Option<i32>),
}
use Outcome::*;

struct Reply {
    code: i32,
    text: String,
}

impl Reply {
    /// Maddy invents these for its own network errors, sometimes with a 5xx
    /// code. They carry no statement from the provider.
    fn synthetic(&self) -> bool {
        [
            "Network I/O error",
            "Internal server error",
            "High load, try again later",
            "DNS error",
        ]
        .iter()
        .any(|s| self.text.contains(s))
    }

    /// A refusal for sending too fast or past a quota, which passes. Resend's
    /// SMTP has no Retry-After, so such a reply waits for the next attempt
    /// instead of failing the message, whatever its code.
    fn throttled(&self) -> bool {
        let text = self.text.to_lowercase();
        ["rate limit", "too many requests", "quota"]
            .iter()
            .any(|s| text.contains(s))
    }

    /// `sent` is true once the message body has left the worker.
    fn outcome(&self, sent: bool) -> Outcome {
        let code = Some(self.code);
        match self.code {
            _ if self.synthetic() && sent => Unknown(code),
            _ if self.synthetic() => Retry("relay_unavailable", code),
            250 if sent => Accepted(250),
            // Fixable by the tenant admin, so keep the job until it expires.
            530 | 534 | 535 | 538 if !sent => Retry("relay_authentication_failed", code),
            400..=599 if self.throttled() => Retry("provider_rate_limited", code),
            400..=499 => Retry("provider_deferred", code),
            500..=599 => Failed("provider_rejected", code),
            _ if sent => Unknown(code),
            _ => Retry("relay_unavailable", code),
        }
    }
}

struct Smtp(BufReader<UnixStream>);

impl Smtp {
    async fn reply(&mut self) -> Result<Reply> {
        let mut text = String::new();
        for _ in 0..64 {
            let mut line = String::new();
            (&mut self.0).take(4096).read_line(&mut line).await?;
            ensure!(
                line.ends_with('\n') && line.is_char_boundary(3) && line.len() > 4,
                "invalid relay reply"
            );
            text.push_str(line[4..].trim_end());
            if line.as_bytes()[3] != b'-' {
                let code = line[..3].parse()?;
                return Ok(Reply { code, text });
            }
        }
        bail!("relay reply too long")
    }

    async fn command(&mut self, line: &str) -> Result<Reply> {
        self.0
            .get_mut()
            .write_all(format!("{line}\r\n").as_bytes())
            .await?;
        self.reply().await
    }

    /// Everything up to the 354 prompt. No provider has seen the message yet.
    async fn prepare(&mut self, from: &str, to: &[String]) -> Result<Option<Outcome>> {
        let greeting = self.reply().await?;
        if greeting.code != 220 {
            return Ok(Some(greeting.outcome(false)));
        }
        let mut commands = vec!["EHLO faymail.local".into(), format!("MAIL FROM:<{from}>")];
        commands.extend(to.iter().map(|addr| format!("RCPT TO:<{addr}>")));
        for line in commands {
            let reply = self.command(&line).await?;
            if !matches!(reply.code, 250 | 251) {
                // One refused recipient stops the whole message. Dropping the
                // connection aborts the provider transaction.
                return Ok(Some(reply.outcome(false)));
            }
        }
        let reply = self.command("DATA").await?;
        Ok((reply.code != 354).then(|| reply.outcome(false)))
    }

    /// Takes the output of `stuff`.
    async fn transmit(&mut self, raw: &[u8]) -> Result<Reply> {
        self.0.get_mut().write_all(raw).await?;
        self.reply().await
    }
}

/// Escape leading dots and terminate the message.
fn stuff(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 64);
    for line in raw.split_inclusive(|b| *b == b'\n') {
        if line.starts_with(b".") {
            out.push(b'.');
        }
        out.extend_from_slice(line);
    }
    if !out.ends_with(b"\r\n") {
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b".\r\n");
    out
}

#[derive(sqlx::FromRow)]
struct Job {
    address: String,
    recipients: Vec<String>,
    cc: i32,
    bcc: Vec<String>,
    content: sqlx::types::Json<Content>,
    attachments: Option<Vec<Vec<u8>>>,
    created: i64,
    attempts: i32,
    allowed: bool,
    /// Scheduled, and the account was paused in the meantime.
    paused: bool,
    suppressed: bool,
    provider: Option<String>,
    version: Option<Uuid>,
    configuration_set: Option<String>,
    /// The platform relay's socket version, when the operator set one up.
    #[sqlx(default)]
    platform: Option<Uuid>,
    #[sqlx(default)]
    platform_set: Option<String>,
    #[sqlx(default)]
    ses_tenant: Option<String>,
    /// SES has verified the sending domain for the platform relay.
    #[sqlx(default)]
    ses_ready: bool,
    /// ses or resend: which provider the platform relay uses.
    #[sqlx(default)]
    platform_provider: Option<String>,
    /// Resend has verified the sending domain for the platform relay.
    #[sqlx(default)]
    resend_ready: bool,
    /// The mailbox keeps copies of what the API sends in its Sent folder.
    #[sqlx(default)]
    keep_sent: bool,
    /// The open-tracking image, added to the relayed copy only.
    #[sqlx(default)]
    open_image: Option<String>,
    #[sqlx(default)]
    unsubscribe: Option<String>,
    /// Sent by a key that may only answer mail, such as an assistant's.
    #[sqlx(default)]
    automatic: bool,
    /// Set for a forward: the content is then this stored message.
    #[sqlx(default)]
    forward_sum: Option<Vec<u8>>,
    #[sqlx(default)]
    forward_from: Option<Uuid>,
    #[sqlx(default)]
    forward_stop: Option<String>,
    /// The target still wants it and the operator still allows it.
    #[sqlx(default)]
    forward_ok: bool,
    #[sqlx(default)]
    forward: bool,
    #[sqlx(default)]
    expired: bool,
    /// Set when the platform relay sends it, for the SES tenant headers.
    #[sqlx(skip)]
    platform_tenant: Option<Uuid>,
}

/// The HTML with the open-tracking image just before its closing body tag,
/// or at the end when it has none.
fn with_image(html: &str, url: &str) -> String {
    let img = format!(
        r#"<img src="{url}" width="1" height="1" alt="" style="display:block;width:1px;height:1px;border:0">"#
    );
    let at = html
        .to_ascii_lowercase()
        .rfind("</body")
        .unwrap_or(html.len());
    format!("{}{img}{}", &html[..at], &html[at..])
}

/// Base64 in 76-character lines. The library would send text files as text and
/// change their line endings.
fn encode(data: &[u8]) -> Vec<u8> {
    let mut out = String::with_capacity(data.len().div_ceil(57) * 78);
    for line in data.chunks(57) {
        STANDARD.encode_string(line, &mut out);
        out.push_str("\r\n");
    }
    out.into_bytes()
}

/// The Message-ID without angle brackets: the mail app's, or our own.
fn message_id(id: Uuid, job: &Job) -> String {
    if let Some(chosen) = &job.content.0.message_id {
        return chosen.clone();
    }
    let domain = job.address.split_once('@').map_or("", |p| p.1);
    format!("{id}@{domain}")
}

/// Provider-specific correlation. The values are our own.
fn steering(id: Uuid, job: &Job) -> Vec<(&'static str, String)> {
    let mut list = vec![match (job.provider.as_deref(), job.platform_tenant) {
        (Some("resend"), _) => ("Resend-Idempotency-Key", id.to_string()),
        // Platform events arrive on one topic, so they name the tenant too.
        (_, Some(tenant)) => (
            "X-SES-MESSAGE-TAGS",
            format!("faymail={id}, faymail-tenant={tenant}"),
        ),
        _ => ("X-SES-MESSAGE-TAGS", format!("faymail={id}")),
    }];
    // SES checks that the tenant may use this identity and configuration set.
    if let (Some(_), Some(name)) = (job.platform_tenant, &job.ses_tenant) {
        list.push(("X-SES-TENANT", name.clone()));
    }
    // Restricted to letters, digits, hyphens and underscores when it was saved.
    if let Some(set) = &job.configuration_set {
        list.push(("X-SES-CONFIGURATION-SET", set.clone()));
    }
    list
}

/// The received message as it goes on to an address outside the account.
fn forwarded(id: Uuid, job: &Job, mailbox: Uuid, original: &[u8]) -> Option<Vec<u8>> {
    crate::forward::outside(
        original,
        &crate::forward::Outside {
            mailbox,
            address: &job.address,
            target: job.recipients.first()?,
            message_id: &message_id(id, job),
            stop: job.forward_stop.as_deref()?,
            extra: &steering(id, job),
        },
    )
}

/// `relay` adds the provider headers. The Sent folder's copy has none.
fn mime(id: Uuid, job: &Job, relay: bool) -> Result<Vec<u8>> {
    let content = &job.content.0;
    let files = job.attachments.as_deref().unwrap_or_default();
    ensure!(
        files.len() == content.attachments.len(),
        "attachments of {id} do not match its content"
    );
    let first_cc = job.recipients.len().saturating_sub(job.cc as usize);
    let (to, cc) = job.recipients.split_at(first_cc);
    let list = |addresses: &[String]| addresses.to_vec();
    let mut msg = MessageBuilder::new()
        .message_id(message_id(id, job))
        .date(job.created)
        .to(list(to))
        .subject(content.subject.as_str());
    msg = match &content.from_name {
        Some(name) => msg.from((name.as_str(), job.address.as_str())),
        None => msg.from(job.address.as_str()),
    };
    if let Some(parent) = &content.in_reply_to {
        msg = msg.in_reply_to(parent.as_str());
    }
    if !content.references.is_empty() {
        msg = msg.references(content.references.clone());
    }
    if !cc.is_empty() {
        msg = msg.cc(list(cc));
    }
    if let Some(address) = &content.reply_to {
        msg = msg.reply_to(address.as_str());
    }
    // RFC 3834: other programs, FayMail's own reply keys among them, do not
    // answer this, so two assistants cannot write to each other forever.
    if job.automatic {
        msg = msg.header(
            "Auto-Submitted",
            mail_builder::headers::raw::Raw::new("auto-replied"),
        );
    }
    let raw = |v: String| mail_builder::headers::raw::Raw::new(v);
    if relay {
        for (name, value) in steering(id, job) {
            msg = msg.header(name, raw(value));
        }
    }
    // RFC 8058: mail apps show an unsubscribe button that posts to the link.
    if let (true, Some(url)) = (relay, &job.unsubscribe) {
        msg = msg
            .header("List-Unsubscribe", raw(format!("<{url}>")))
            .header(
                "List-Unsubscribe-Post",
                raw("List-Unsubscribe=One-Click".into()),
            );
    }
    if let Some(text) = &content.text {
        msg = msg.text_body(text.as_str());
    }
    match (&content.html, &job.open_image) {
        (Some(html), Some(image)) if relay => msg = msg.html_body(with_image(html, image)),
        (Some(html), _) => msg = msg.html_body(html.as_str()),
        _ => {}
    }
    for (file, data) in content.attachments.iter().zip(files) {
        let part =
            MimePart::new(file.content_type.as_str(), encode(data)).transfer_encoding("base64");
        let part = match &file.content_id {
            Some(cid) => part.inline().cid(cid.as_str()),
            None => part.attachment(file.name.as_str()),
        };
        msg.attachments.get_or_insert_default().push(part);
    }
    // Images the HTML shows go beside it in multipart/related, so mail
    // clients show them in place and not as files.
    let inline = content.attachments.iter().any(|f| f.content_id.is_some());
    if inline && msg.html_body.is_some() {
        let html = msg.html_body.take().into_iter();
        let shown: Vec<MimePart> = msg.text_body.take().into_iter().chain(html).collect();
        let shown = match shown.len() {
            1 => shown.into_iter().next().unwrap(),
            _ => MimePart::new("multipart/alternative", shown),
        };
        let (mut related, files): (Vec<_>, Vec<_>) = content
            .attachments
            .iter()
            .zip(msg.attachments.take().unwrap_or_default())
            .partition(|(about, _)| about.content_id.is_some());
        let mut parts = vec![shown];
        parts.extend(related.drain(..).map(|(_, part)| part));
        let related = MimePart::new("multipart/related", parts);
        msg.body = Some(match files.is_empty() {
            true => related,
            false => {
                let mut parts = vec![related];
                parts.extend(files.into_iter().map(|(_, part)| part));
                MimePart::new("multipart/mixed", parts)
            }
        });
    }
    Ok(msg.write_to_vec()?)
}

struct Worker {
    pool: PgPool,
    store: std::sync::Arc<Store>,
    retry_seconds: f64,
    slots: i32,
    limiter: Arc<Limiter>,
    memory: Arc<Memory>,
}

impl Worker {
    /// Also returns the copy for the Sent folder, when the mailbox keeps one.
    async fn submit(
        &self,
        tenant: Uuid,
        id: Uuid,
        lease: Uuid,
        size: usize,
        room: &mut OwnedSemaphorePermit,
    ) -> Result<(Outcome, i32, Option<Vec<u8>>)> {
        let mut tx = begin(&self.pool, tenant).await?;
        let mut job: Job = sqlx::query_as(
            "SELECT m.address,s.recipients,s.cc,s.bcc,s.content,s.attachments,s.open_image,s.unsubscribe,s.answers IS NOT NULL AS automatic,s.forward_target IS NOT NULL AS forward,s.expires_at<clock_timestamp() AS expired,
            s.forward_stop,j.checksum AS forward_sum,s.mailbox_id AS forward_from,
            coalesce(f.state='active' AND coalesce(t.forward_outside,true),false) AS forward_ok,extract(epoch FROM greatest(s.created_at,s.send_at))::bigint AS created,s.attempts,
            m.active AND d.verified_at IS NOT NULL AS allowed,s.send_at IS NOT NULL AND t.paused_at IS NOT NULL AS paused,
            EXISTS(SELECT 1 FROM suppressions x WHERE x.tenant_id=s.tenant_id
                AND (x.reason<>'unsubscribed' OR s.unsubscribe IS NOT NULL) AND x.address IN (SELECT lower(r) FROM unnest(s.recipients||s.bcc) r)) AS suppressed,
            r.provider,r.version,r.configuration_set,p.version AS platform,p.configuration_set AS platform_set,
            t.ses_tenant,coalesce(d.ses_state='verified',false) AS ses_ready,
            p.provider AS platform_provider,coalesce(d.resend_state='verified',false) AS resend_ready,
            m.keep_sent AND m.receives AND s.filed_at IS NULL AS keep_sent
            FROM sends s JOIN mailboxes m USING(tenant_id,mailbox_id) JOIN domains d USING(tenant_id,domain)
            JOIN tenants t USING(tenant_id) LEFT JOIN relay_settings r USING(tenant_id)
            LEFT JOIN fay_platform_relay() p ON true
            LEFT JOIN forward_targets f ON f.tenant_id=s.tenant_id AND f.target_id=s.forward_target
            LEFT JOIN forward_jobs j ON j.tenant_id=s.tenant_id AND j.target_id=s.forward_target AND j.object_id=s.forward_object
            WHERE s.tenant_id=$1 AND s.send_id=$2 AND s.lease_id=$3",
        )
        .bind(tenant)
        .bind(id)
        .bind(lease)
        .fetch_one(&mut *tx)
        .await?;
        // A connection keeps the buffer its largest row needed, and the pool
        // has several.
        sqlx::Connection::shrink_buffers(&mut *tx);
        tx.commit().await?;
        let attempts = job.attempts;
        let done = |outcome| Ok((outcome, attempts, None));
        if !job.allowed {
            return done(Failed("mailbox_disabled", None));
        }
        // Queued before the account was paused, and due only now.
        if job.paused {
            return done(Failed("account_paused", None));
        }
        if job.suppressed {
            return done(Failed("recipient_suppressed", None));
        }
        // The person behind the address may have stopped it since it was queued,
        // or a rollback may have left it lying for days.
        if job.forward && !job.forward_ok {
            return done(Failed("forward_stopped", None));
        }
        if job.forward && job.expired {
            return done(Failed("too_late", None));
        }
        // Mail apps keep their own copy. This one carries no relay headers.
        let copy = match job.keep_sent && !job.forward && job.content.0.message_id.is_none() {
            true => Some(mime(id, &job, false)?),
            false => None,
        };
        // The tenant's own relay wins. Without one, the operator's SES sends it
        // once SES has verified the domain.
        let resend = job.platform_provider.as_deref() == Some("resend");
        let (version, platform) = match (job.version, job.platform) {
            (Some(version), _) => (version, false),
            // Resend has no tenants of its own: a verified Resend domain is enough.
            (None, Some(version)) if resend && job.resend_ready => {
                job.provider = Some("resend".into());
                job.configuration_set = None;
                (version, true)
            }
            (None, Some(_)) if resend => return done(Retry("domain_not_ready", None)),
            (None, Some(version)) if job.ses_tenant.is_some() && job.ses_ready => {
                job.provider = Some("ses".into());
                job.configuration_set = job.platform_set.clone();
                job.platform_tenant = Some(tenant);
                (version, true)
            }
            (None, Some(_)) => return done(Retry("domain_not_ready", None)),
            (None, None) => return done(Retry("relay_not_configured", None)),
        };
        let raw = match (&job.forward_sum, job.forward_from) {
            (Some(sum), Some(mailbox)) if job.forward => {
                let found =
                    crate::inbox::stored(&self.pool, &self.store, tenant, mailbox, sum).await?;
                let made = found.and_then(|m| forwarded(id, &job, mailbox, &m.raw));
                match made {
                    Some(raw) => stuff(&raw),
                    None => return done(Failed("deleted", None)),
                }
            }
            _ if job.forward => return done(Failed("deleted", None)),
            _ => stuff(&mime(id, &job, true)?),
        };
        // Free the files before waiting on the network.
        job.attachments = None;
        Memory::built(size, room);
        let path = if platform {
            relay::platform_socket(version)
        } else {
            relay::socket(tenant, version)
        };
        if platform {
            let count = job.recipients.len() + job.bcc.len();
            sleep_until(self.limiter.reserve(count, Instant::now())).await;
        }
        // A missing socket means these credentials are not deployed yet.
        let Ok(stream) = UnixStream::connect(path).await else {
            return done(Retry("relay_not_deployed", None));
        };
        let mut smtp = Smtp(BufReader::new(stream));
        match timeout(
            SETUP,
            smtp.prepare(
                &job.address,
                &[job.recipients.as_slice(), &job.bcc].concat(),
            ),
        )
        .await
        {
            Ok(Ok(None)) => (),
            Ok(Ok(Some(outcome))) => return done(outcome),
            _ => return done(Retry("relay_unavailable", None)),
        }
        // Resend keeps our header. SES writes its own, which its events report.
        let own = (job.provider.as_deref() == Some("resend"))
            .then(|| format!("<{}>", message_id(id, &job)));
        // Commit the point of no return. A worker that lost its lease, or whose
        // relay settings changed, stops here with nothing sent.
        let mut tx = begin(&self.pool, tenant).await?;
        let current = sqlx::query(
            "UPDATE sends s SET data_at=clock_timestamp(),lease_expires_at=clock_timestamp()+interval '10 minutes',message_id=$5
            WHERE tenant_id=$1 AND send_id=$2 AND lease_id=$3
            AND CASE WHEN $6 THEN NOT EXISTS(SELECT 1 FROM relay_settings r WHERE r.tenant_id=s.tenant_id)
                AND EXISTS(SELECT 1 FROM fay_platform_relay() p WHERE p.version=$4)
            ELSE EXISTS(SELECT 1 FROM relay_settings r WHERE r.tenant_id=s.tenant_id AND r.version=$4) END",
        )
        .bind(tenant)
        .bind(id)
        .bind(lease)
        .bind(version)
        .bind(own)
        .bind(platform)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        if current != 1 {
            return done(Retry("relay_changed", None));
        }
        let outcome = match timeout(RESPONSE, smtp.transmit(&raw)).await {
            Ok(Ok(reply)) => reply.outcome(true),
            _ => Unknown(None),
        };
        Ok((outcome, attempts, copy))
    }

    /// Stores the copy of an accepted send in the mailbox's Sent folder, at
    /// most once. Without room it is skipped: the message itself has left.
    async fn keep(&self, tenant: Uuid, id: Uuid, raw: &[u8]) -> Result<()> {
        let mut tx = begin(&self.pool, tenant).await?;
        let target: Option<(Uuid, Uuid)> = sqlx::query_as(
            "UPDATE sends s SET filed_at=clock_timestamp() FROM folders f
            WHERE s.tenant_id=$1 AND s.send_id=$2 AND s.status='accepted' AND s.filed_at IS NULL
            AND f.tenant_id=s.tenant_id AND f.mailbox_id=s.mailbox_id AND f.special='sent'
            RETURNING s.mailbox_id,f.folder_id",
        )
        .bind(tenant)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        if let Some((mailbox, folder)) = target {
            crate::inbox::file(
                &self.pool,
                &self.store,
                tenant,
                mailbox,
                Some(folder),
                raw,
                1,
                None,
                None,
            )
            .await?;
        }
        Ok(())
    }

    async fn finish(
        &self,
        tenant: Uuid,
        id: Uuid,
        lease: Uuid,
        outcome: &Outcome,
        attempts: i32,
    ) -> Result<(), sqlx::Error> {
        let (status, error, code) = match *outcome {
            Accepted(code) => ("accepted", None, Some(code)),
            Retry(error, code) => ("queued", Some(error), code),
            Failed(error, code) => ("failed", Some(error), code),
            Unknown(code) => ("unknown", Some("response_lost"), code),
        };
        let delay = backoff(self.retry_seconds, attempts);
        let mut tx = begin(&self.pool, tenant).await?;
        // The row lock orders this decision against a concurrent provider callback.
        sqlx::query("SELECT 1 FROM sends WHERE tenant_id=$1 AND send_id=$2 FOR UPDATE")
            .bind(tenant)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "WITH next AS (SELECT CASE
                WHEN $4='unknown' AND EXISTS(SELECT 1 FROM send_events WHERE tenant_id=$1 AND send_id=$2) THEN 'accepted'
                WHEN $4='queued' AND expires_at<clock_timestamp()+$7*interval '1 second' THEN 'failed'
                ELSE $4 END AS status FROM sends WHERE tenant_id=$1 AND send_id=$2)
            UPDATE sends s SET status=next.status,
                error=CASE WHEN next.status<>'accepted' THEN $5 END,smtp_code=$6,
                content=CASE WHEN next.status IN ('accepted','failed') THEN NULL ELSE content END,
                next_attempt_at=clock_timestamp()+$7*interval '1 second',
                lease_id=NULL,lease_expires_at=NULL,updated_at=clock_timestamp()
            FROM next WHERE tenant_id=$1 AND send_id=$2 AND lease_id=$3",
        )
        .bind(tenant)
        .bind(id)
        .bind(lease)
        .bind(status)
        .bind(error)
        .bind(code)
        .bind(delay)
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    }

    async fn step(&self) -> Result<bool> {
        let turn = self.memory.claim.lock().await;
        let claimed: Option<(Uuid, Uuid, Uuid, i64)> =
            sqlx::query_as("SELECT * FROM fay_claim_next($1,$2,$3)")
                .bind(self.slots)
                .bind(self.memory.room())
                .bind(Memory::SMALL as i64)
                .fetch_optional(&self.pool)
                .await?;
        let Some((tenant, id, lease, size)) = claimed else {
            return Ok(false);
        };
        let size = size as usize;
        // Held until the Sent copy is stored.
        let mut room = self.memory.take(size).context("no room for a message")?;
        drop(turn);
        let (outcome, attempts, copy) = self.submit(tenant, id, lease, size, &mut room).await?;
        if !matches!(outcome, Accepted(_)) {
            eprintln!("Send {id}: {outcome:?}");
        }
        // Losing this write would turn a known result into an unknown one.
        for pause in [1, 5, 20, 60] {
            if self
                .finish(tenant, id, lease, &outcome, attempts)
                .await
                .is_ok()
            {
                if let (Accepted(_), Some(raw)) = (&outcome, copy)
                    && let Err(e) = self.keep(tenant, id, &raw).await
                {
                    let database = e.is::<sqlx::Error>();
                    eprintln!(
                        "Send {id}: no Sent copy: {}",
                        if database {
                            "database error".into()
                        } else {
                            e.to_string()
                        }
                    );
                }
                return Ok(true);
            }
            sleep(Duration::from_secs(pause)).await;
        }
        bail!("could not record the result of {id}")
    }
}

pub async fn run() -> Result<()> {
    let retry_seconds: f64 = env::var("FAY_SEND_RETRY_SECONDS")
        .unwrap_or_else(|_| "30".into())
        .parse()?;
    ensure!(
        (0.1..=3600.0).contains(&retry_seconds),
        "invalid FAY_SEND_RETRY_SECONDS"
    );
    let pace = Pace::configured()?;
    let limiter = Arc::new(Limiter {
        per_second: pace.per_second,
        free: Mutex::new(Instant::now()),
    });
    let memory = Arc::new(Memory::new());
    let pool = db::runtime().await?;
    let store = std::sync::Arc::new(Store::configured()?);
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..pace.workers {
        let worker = Worker {
            pool: pool.clone(),
            store: store.clone(),
            retry_seconds,
            slots: pace.slots as i32,
            limiter: limiter.clone(),
            memory: memory.clone(),
        };
        tasks.spawn(async move {
            while !crate::STOPPING.load(Ordering::Relaxed) {
                match worker.step().await {
                    Ok(true) => continue,
                    Ok(false) => sleep(Duration::from_secs(1)).await,
                    // The lease expires and the claim function resolves the job.
                    Err(e) => {
                        let database = e.is::<sqlx::Error>();
                        eprintln!(
                            "Send worker: {}",
                            if database {
                                "database error".into()
                            } else {
                                e.to_string()
                            }
                        );
                        sleep(Duration::from_secs(5)).await
                    }
                }
            }
        });
    }
    println!(
        "Send worker ready: {} at once, {} for one account",
        pace.workers, pace.slots
    );
    crate::drain(tasks).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pace_is_checked() {
        let read = |w: &str, s: &str, r: &str| {
            let some = |v: &str| (!v.is_empty()).then(|| v.to_string());
            Pace::read(some(w), some(s), some(r))
        };
        let pace = read("", "", "").unwrap();
        assert_eq!((pace.workers, pace.slots, pace.per_second), (4, 2, None));
        assert_eq!(read("1", "", "").unwrap().slots, 1);
        assert_eq!(read("32", "8", "12").unwrap().per_second, Some(12.0));
        for (w, s, r) in [
            ("0", "", ""),
            ("65", "", ""),
            ("4", "5", ""),
            ("4", "0", ""),
            ("x", "", ""),
            ("32", "8", "7"),
            ("4", "", "0"),
            ("4", "", "NaN"),
        ] {
            assert!(read(w, s, r).is_err(), "{w} {s} {r}");
        }
    }

    #[test]
    fn large_messages_share_the_memory() {
        let memory = Memory::new();
        assert_eq!(memory.room(), i64::MAX);
        // The largest message fits alone, and small ones still go beside it.
        let mut large = memory.take(20 << 20).unwrap();
        assert_eq!(memory.room(), 0);
        assert!(memory.take(Memory::SMALL).is_some());
        assert!(memory.take(Memory::SMALL + 1).is_none());
        drop(large);
        large = memory.take(8 << 20).unwrap();
        Memory::built(8 << 20, &mut large);
        // What it gave back is room for the next one, and a claim within the
        // room always gets it.
        let room = memory.room() as usize;
        assert!(room > 6 << 20 && room < 8 << 20);
        let next = memory.take(room).unwrap();
        drop((large, next));
        assert_eq!(memory.room(), i64::MAX);
    }

    #[test]
    fn recipients_are_spread_over_time() {
        let now = Instant::now();
        let limiter = Limiter {
            per_second: Some(10.0),
            free: Mutex::new(now),
        };
        let after = |n: usize, at: Instant| limiter.reserve(n, at).duration_since(now);
        assert_eq!(after(5, now), Duration::ZERO);
        assert_eq!(after(1, now), Duration::from_millis(500));
        assert_eq!(after(1, now), Duration::from_millis(600));
        // Quiet time is not saved up for a burst.
        let later = now + Duration::from_secs(60);
        assert_eq!(after(1, later), Duration::from_secs(60));
        assert_eq!(after(1, later), Duration::from_millis(60100));
    }

    fn reply(code: i32, text: &str) -> Reply {
        Reply {
            code,
            text: text.into(),
        }
    }

    #[test]
    fn lost_responses_are_never_rejections() {
        // Both strings come from Maddy 0.9.8, including its 554 for a plain EOF.
        for (code, text) in [
            (450, "4.4.2 Network I/O error (msg ID = x)"),
            (554, "5.0.0 Internal server error (msg ID = x)"),
        ] {
            assert_eq!(reply(code, text).outcome(true), Unknown(Some(code)));
            let before = reply(code, text).outcome(false);
            assert_eq!(before, Retry("relay_unavailable", Some(code)));
        }
        assert_eq!(reply(250, "2.0.0 OK").outcome(true), Accepted(250));
        assert!(matches!(reply(451, "busy").outcome(true), Retry(..)));
        assert!(matches!(reply(550, "no").outcome(true), Failed(..)));
        let limited = reply(
            550,
            "Too many requests. Please limit the number of requests per second.",
        );
        assert_eq!(
            limited.outcome(true),
            Retry("provider_rate_limited", Some(550))
        );
        assert!(matches!(
            reply(554, "You have exceeded your daily email sending quota").outcome(false),
            Retry(..)
        ));
        assert!(matches!(reply(535, "bad key").outcome(false), Retry(..)));
    }

    #[test]
    fn open_image_goes_in_the_relayed_copy_only() {
        assert_eq!(
            with_image("<p>Hi</p></BODY></html>", "https://x.test/o/t.gif"),
            r#"<p>Hi</p><img src="https://x.test/o/t.gif" width="1" height="1" alt="" style="display:block;width:1px;height:1px;border:0"></BODY></html>"#
        );
        assert!(with_image("<p>Hi</p>", "u").starts_with("<p>Hi</p><img src=\"u\""));
        let content = Content {
            subject: "News".into(),
            text: Some("Hi".into()),
            html: Some("<p>Hi</p>".into()),
            reply_to: None,
            in_reply_to: None,
            references: vec![],
            from_name: None,
            attachments: vec![],
            message_id: None,
        };
        let job = Job {
            address: "alice@one.test".into(),
            recipients: vec!["a@b.test".into()],
            cc: 0,
            bcc: vec![],
            attachments: None,
            content: sqlx::types::Json(content),
            created: 1_700_000_000,
            attempts: 1,
            allowed: true,
            paused: false,
            suppressed: false,
            provider: Some("resend".into()),
            version: None,
            configuration_set: None,
            platform: None,
            platform_set: None,
            ses_tenant: None,
            ses_ready: false,
            platform_provider: None,
            resend_ready: false,
            keep_sent: true,
            open_image: Some("https://x.test/o/tok.gif".into()),
            unsubscribe: Some("https://x.test/u/tok".into()),
            automatic: true,
            forward_sum: None,
            forward_from: None,
            forward_stop: None,
            forward_ok: false,
            forward: false,
            expired: false,
            platform_tenant: None,
        };
        let id = Uuid::new_v4();
        let html = |relay| {
            let raw = mime(id, &job, relay).unwrap();
            crate::inbox::parse(&raw)
                .unwrap()
                .body_html(0)
                .unwrap()
                .to_string()
        };
        assert!(html(true).contains("https://x.test/o/tok.gif"));
        assert!(!html(false).contains("/o/"));
        let head = |relay| String::from_utf8(mime(id, &job, relay).unwrap()).unwrap();
        assert!(head(true).contains("List-Unsubscribe: <https://x.test/u/tok>\r\n"));
        assert!(head(true).contains("List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n"));
        assert!(!head(false).contains("List-Unsubscribe"));
        assert!(head(true).contains("Auto-Submitted: auto-replied\r\n"));
    }

    #[test]
    fn mime_round_trip() {
        let content = Content {
            subject: "Grüße ".repeat(40),
            text: Some(format!(".dot\nsecond\n{}", "x".repeat(5000))),
            html: Some("<p>Olá</p>".into()),
            reply_to: Some("help@one.test".into()),
            in_reply_to: Some("p9@c.test".into()),
            references: (0..10).map(|n| format!("p{n}@c.test")).collect(),
            from_name: Some("Zoë \"Z\" <x@y.test>, Support".into()),
            attachments: [("Jahresabschluß \"1\".csv", "text/csv"), ("a.bin", "x/y")]
                .map(|(name, kind)| Attachment {
                    name: name.into(),
                    content_type: kind.into(),
                    size_bytes: 0,
                    sha256: String::new(),
                    content_id: None,
                })
                .into(),
            message_id: None,
        };
        let files = vec![b"a,b\n.\nc\r\n".repeat(90), (0..=255).collect()];
        let job = Job {
            address: "alice@one.test".into(),
            recipients: ["a@b.test", "O'Neil+x@c.test", "cc@d.test"]
                .map(Into::into)
                .into(),
            cc: 1,
            bcc: vec![],
            attachments: Some(files.clone()),
            content: sqlx::types::Json(content.clone()),
            created: 1_700_000_000,
            attempts: 1,
            allowed: true,
            paused: false,
            suppressed: false,
            provider: Some("resend".into()),
            version: None,
            configuration_set: None,
            platform: None,
            platform_set: None,
            ses_tenant: None,
            ses_ready: false,
            platform_provider: None,
            resend_ready: false,
            keep_sent: false,
            open_image: None,
            unsubscribe: None,
            automatic: false,
            forward_sum: None,
            forward_from: None,
            forward_stop: None,
            forward_ok: false,
            forward: false,
            expired: false,
            platform_tenant: None,
        };
        let id = Uuid::new_v4();
        let raw = mime(id, &job, true).unwrap();
        for line in raw.split_inclusive(|b| *b == b'\n') {
            assert!(line.ends_with(b"\r\n") && line.len() <= 1000 && line.is_ascii());
        }
        let parsed = crate::inbox::parse(&raw).unwrap();
        assert_eq!(parsed.subject().unwrap().trim(), content.subject.trim());
        assert_eq!(parsed.message_id().unwrap(), format!("{id}@one.test"));
        let from = parsed.from().unwrap().first().unwrap();
        assert_eq!(parsed.from().unwrap().iter().count(), 1);
        assert_eq!(from.address(), Some("alice@one.test"));
        assert_eq!(from.name(), content.from_name.as_deref());
        let ids = |list: Option<mail_parser::TextList>| {
            let list = list.unwrap();
            list.iter().map(|s| s.to_string()).collect::<Vec<_>>()
        };
        assert_eq!(ids(parsed.in_reply_to()), ["p9@c.test"]);
        assert!(!String::from_utf8_lossy(&raw).contains("Auto-Submitted"));
        assert_eq!(ids(parsed.references()), content.references);
        let text = parsed.text_bodies().next().unwrap().replace("\r\n", "\n");
        assert_eq!(text.trim_end(), content.text.unwrap());
        assert_eq!(parsed.to().unwrap().iter().count(), 2);
        for (list, address) in [
            (parsed.to(), "a@b.test"),
            (parsed.cc(), "cc@d.test"),
            (parsed.reply_to(), "help@one.test"),
        ] {
            let first = list.and_then(|l| l.first()).and_then(|m| m.address());
            assert_eq!(first, Some(address));
        }
        let parts: Vec<_> = parsed.attachments().collect();
        assert_eq!(parts.len(), 2);
        for ((part, file), data) in parts.iter().zip(&content.attachments).zip(&files) {
            assert_eq!(part.attachment_name().unwrap(), file.name);
            assert_eq!(&*part.decoded(), &data[..]);
        }
        assert_eq!(stuff(b".a\r\nb"), b"..a\r\nb\r\n.\r\n");
    }

    /// Mail from a mail app: blind copies stay out of the headers, the app's
    /// Message-ID is kept and a logo stays inline.
    #[test]
    fn mail_app_message() {
        let content = Content {
            subject: "Logo".into(),
            text: Some("Hi".into()),
            html: Some("<p>Hi</p><img src=\"cid:logo@one\">".into()),
            reply_to: None,
            in_reply_to: None,
            references: vec![],
            from_name: Some("Alice".into()),
            attachments: vec![Attachment {
                name: "logo.png".into(),
                content_type: "image/png".into(),
                size_bytes: 4,
                sha256: String::new(),
                content_id: Some("logo@one".into()),
            }],
            message_id: Some("app.1@one.test".into()),
        };
        let job = Job {
            address: "alice@one.test".into(),
            recipients: vec!["a@b.test".into()],
            cc: 0,
            bcc: vec!["hidden@c.test".into()],
            attachments: Some(vec![b"\x89PNG".to_vec()]),
            content: sqlx::types::Json(content),
            created: 1_700_000_000,
            attempts: 1,
            allowed: true,
            paused: false,
            suppressed: false,
            provider: Some("ses".into()),
            version: None,
            configuration_set: None,
            platform: None,
            platform_set: None,
            ses_tenant: None,
            ses_ready: false,
            platform_provider: None,
            resend_ready: false,
            keep_sent: false,
            open_image: None,
            unsubscribe: None,
            automatic: false,
            forward_sum: None,
            forward_from: None,
            forward_stop: None,
            forward_ok: false,
            forward: false,
            expired: false,
            platform_tenant: None,
        };
        let raw = mime(Uuid::new_v4(), &job, true).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("hidden@c.test"));
        let text = String::from_utf8_lossy(&raw);
        assert!(text.contains("multipart/related") && text.contains("multipart/alternative"));
        let parsed = crate::inbox::parse(&raw).unwrap();
        assert_eq!(parsed.message_id().unwrap(), "app.1@one.test");
        let logo = parsed.parts().find(|p| p.content_id().is_some()).unwrap();
        assert_eq!(logo.content_id(), Some("logo@one"));
        assert_eq!(&*logo.decoded(), b"\x89PNG");
        assert!(
            parsed
                .html_body()
                .any(|p| p.text().unwrap().contains("cid:logo@one"))
        );
    }

    /// The platform relay names the SES tenant, the shared configuration set and
    /// both tags; a tenant's own SES relay sends none of the tenant headers.
    #[test]
    fn platform_headers() {
        let content = Content {
            subject: "Hi".into(),
            text: Some("Hi".into()),
            html: None,
            reply_to: None,
            in_reply_to: None,
            references: vec![],
            from_name: None,
            attachments: vec![],
            message_id: None,
        };
        let tenant = Uuid::new_v4();
        let mut job = Job {
            address: "alice@one.test".into(),
            recipients: vec!["a@b.test".into()],
            cc: 0,
            bcc: vec![],
            attachments: None,
            content: sqlx::types::Json(content),
            created: 1_700_000_000,
            attempts: 1,
            allowed: true,
            paused: false,
            suppressed: false,
            provider: Some("ses".into()),
            version: None,
            configuration_set: Some("faymail-platform".into()),
            platform: None,
            platform_set: None,
            ses_tenant: Some("faymail-x".into()),
            ses_ready: true,
            platform_provider: Some("ses".into()),
            resend_ready: false,
            keep_sent: false,
            open_image: None,
            unsubscribe: None,
            automatic: false,
            forward_sum: None,
            forward_from: None,
            forward_stop: None,
            forward_ok: false,
            forward: false,
            expired: false,
            platform_tenant: Some(tenant),
        };
        let id = Uuid::new_v4();
        // Long headers are folded; receivers unfold them.
        let text = String::from_utf8(mime(id, &job, true).unwrap())
            .unwrap()
            .replace("\r\n\t", " ")
            .replace("\r\n ", " ");
        assert!(text.contains("X-SES-TENANT: faymail-x\r\n"), "{text}");
        assert!(text.contains("X-SES-CONFIGURATION-SET: faymail-platform\r\n"));
        assert!(
            text.contains(&format!(
                "X-SES-MESSAGE-TAGS: faymail={id}, faymail-tenant={tenant}\r\n"
            )),
            "{text}"
        );
        job.platform_tenant = None;
        let own = String::from_utf8(mime(id, &job, true).unwrap()).unwrap();
        assert!(
            !own.contains("X-SES-TENANT")
                && own.contains(&format!("X-SES-MESSAGE-TAGS: faymail={id}\r\n"))
        );
    }

    /// Jobs queued and idempotency keys stored by 0.1 must keep working.
    #[test]
    fn content_without_new_fields_is_unchanged() {
        let old = r#"{"subject":"s","text":"t","html":null}"#;
        let content: Content = serde_json::from_str(old).unwrap();
        assert_eq!(serde_json::to_string(&content).unwrap(), old);
    }
}
