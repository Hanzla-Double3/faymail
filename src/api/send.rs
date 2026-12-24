use super::*;
use crate::outbound::{Attachment, Content};
use axum::{
    body::to_bytes,
    extract::{Query, Request},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::de::{Deserializer, Error as _, SeqAccess, Visitor};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    marker::PhantomData,
    sync::Mutex,
    time::Duration,
};

const MAX_CONTENT: usize = 1024 * 1024;
pub(super) const MAX_RECIPIENTS: usize = 50;
pub(super) const MAX_FILES: usize = 20;
pub(super) const MAX_REFERENCES: usize = 50;
/// All files together. Base64 makes this about 13.7 MiB, which stays below the
/// 14 MiB that FayMail itself accepts for incoming mail.
pub(super) const MAX_ATTACHED: usize = 10 * 1024 * 1024;
/// A body without files fits in this, even with every character escaped.
const SMALL_REQUEST: usize = 3 * 1024 * 1024;
const MAX_REQUEST: usize = SMALL_REQUEST + 14 * 1024 * 1024;
/// Requests above the small size that one tenant can have open.
const MAX_UPLOADS: usize = 4;
/// Files of unfinished sends that one tenant can keep in the database.
const MAX_WAITING: i64 = 250 * 1024 * 1024;
const TOO_LARGE: Error = Error(StatusCode::PAYLOAD_TOO_LARGE, "content_too_large");
const SUPPRESSED: Error = Error(StatusCode::UNPROCESSABLE_ENTITY, "recipient_suppressed");
/// Too many bounces or complaints, or the operator held sending.
const HELD: Error = Error(StatusCode::FORBIDDEN, "sending_held");
/// Not a time with an offset, already past, or too far ahead.
const SEND_AT: Error = Error(StatusCode::BAD_REQUEST, "invalid_send_at");

/// Urgent sends go before the account's other waiting mail.
#[derive(Deserialize, Default, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Priority {
    #[default]
    Normal,
    Urgent,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct Message<'a> {
    /// May be left out with `answers`.
    #[serde(default, deserialize_with = "bounded::<_, _, MAX_RECIPIENTS>")]
    pub to: Vec<String>,
    /// The id of the received message this answers. Sets the thread.
    #[serde(default)]
    pub answers: Option<String>,
    #[serde(default, deserialize_with = "bounded::<_, _, MAX_RECIPIENTS>")]
    pub cc: Vec<String>,
    pub reply_to: Option<String>,
    pub in_reply_to: Option<String>,
    #[serde(default, deserialize_with = "bounded::<_, _, MAX_REFERENCES>")]
    pub references: Vec<String>,
    pub subject: String,
    pub text: Option<String>,
    pub html: Option<String>,
    #[serde(borrow, default, deserialize_with = "bounded::<_, _, MAX_FILES>")]
    pub attachments: Vec<File<'a>>,
    /// False turns open tracking off for this send. It cannot turn it on
    /// when the mailbox has it off.
    #[serde(default)]
    pub track_opens: Option<bool>,
    /// A one-click unsubscribe link for bulk mail. One recipient only, so the
    /// link names who leaves.
    #[serde(default)]
    pub unsubscribe: bool,
    /// When to send it, in RFC 3339 with an offset. Omitted sends it now.
    #[serde(default)]
    pub send_at: Option<String>,
    #[serde(default)]
    pub priority: Priority,
    /// From mail apps only. The API has no blind copies.
    #[serde(skip)]
    pub bcc: Vec<String>,
    /// From mail apps only: the sender's display name and Message-ID.
    #[serde(skip)]
    pub from_name: Option<String>,
    #[serde(skip)]
    pub message_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct File<'a> {
    pub name: String,
    pub content_type: Option<String>,
    /// Base64. Borrowed from the request, since it can be large.
    #[serde(borrow)]
    pub content: Cow<'a, str>,
    /// From mail apps only: an image the HTML shows inline.
    #[serde(skip)]
    pub content_id: Option<String>,
}

pub(super) struct Validated {
    pub recipients: Vec<String>,
    pub cc: usize,
    pub bcc: Vec<String>,
    pub content: Content,
    files: Vec<Vec<u8>>,
    /// The send did not turn open tracking off.
    pub track: bool,
    pub unsubscribe: bool,
    pub send_at: Option<String>,
    pub priority: Priority,
    /// The message answered, from a key that may only answer. Such a send has
    /// one recipient, which `answer::Original::permits` checked.
    answers: Option<i64>,
    /// A recipient's domain cannot get mail, as found by `look_up`.
    unreachable: Option<Error>,
}

impl Validated {
    /// Asks DNS about the recipients' domains. Not inside a transaction.
    pub(super) async fn look_up(&mut self) {
        self.unreachable = super::reachable::check(self.recipients.iter().chain(&self.bcc)).await;
    }
}

/// Stops at `MAX` items, before a hostile list can use much memory.
fn bounded<'de, D: Deserializer<'de>, T: Deserialize<'de>, const MAX: usize>(
    input: D,
) -> Result<Vec<T>, D::Error> {
    struct List<T, const MAX: usize>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const MAX: usize> Visitor<'de> for List<T, MAX> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            write!(f, "a list of at most {MAX} items")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
            let mut items = Vec::new();
            while let Some(item) = seq.next_element()? {
                if items.len() == MAX {
                    return Err(A::Error::custom("too many items"));
                }
                items.push(item);
            }
            Ok(items)
        }
    }
    input.deserialize_seq(List::<T, MAX>(PhantomData))
}

/// A place for one large request, returned when dropped.
struct Upload(Uuid);
static UPLOADS: Mutex<BTreeMap<Uuid, usize>> = Mutex::new(BTreeMap::new());

impl Upload {
    fn start(tenant: Uuid) -> Result<Self, Error> {
        let mut open = UPLOADS.lock().unwrap_or_else(|e| e.into_inner());
        let count = open.entry(tenant).or_default();
        if *count == MAX_UPLOADS {
            return Err(Error(StatusCode::TOO_MANY_REQUESTS, "too_many_uploads"));
        }
        *count += 1;
        Ok(Self(tenant))
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        let mut open = UPLOADS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = open.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.0);
            }
        }
    }
}

/// Visible text only. Nothing that breaks a header or reorders the text around it.
pub(super) fn plain(text: &str) -> bool {
    !text.trim().is_empty()
        && !text.chars().any(|c| {
            c.is_control()
                || matches!(c, '\u{200e}' | '\u{200f}'
                    | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

/// A plain display name without a path.
pub(super) fn file_name(name: &str) -> bool {
    plain(name) && name.len() <= 255 && !name.contains(['/', '\\'])
}

/// A Message-ID with or without angle brackets, as found in real mail. Many
/// senders ignore the RFC 5322 grammar, so only reject what breaks a header.
pub(crate) fn message_id(value: &str) -> Option<&str> {
    let value = value.trim();
    let id = match value.strip_prefix('<') {
        Some(rest) => rest.strip_suffix('>')?,
        None => value,
    };
    ((1..=900).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_graphic() && !b"<>".contains(&b)))
    .then_some(id)
}

/// The usable Message-IDs of a header, in order. A long thread keeps its latest.
pub(super) fn message_ids(list: Option<mail_parser::TextList<'_>>) -> Vec<String> {
    let Some(list) = list else {
        return vec![];
    };
    let mut ids: Vec<String> = (0..list.len())
        .filter_map(|i| list.get(i))
        .filter_map(message_id)
        .map(String::from)
        .collect();
    ids.drain(..ids.len().saturating_sub(MAX_REFERENCES));
    ids
}

/// `type/subtype` without parameters. Containers need their own structure, so
/// they cannot describe a file.
pub(super) fn media_type(value: &str) -> bool {
    let token = |s: &str| {
        (1..=127).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&b))
    };
    value.split_once('/').is_some_and(|(kind, sub)| {
        token(kind)
            && token(sub)
            && !["multipart", "message"]
                .iter()
                .any(|k| kind.eq_ignore_ascii_case(k))
    })
}

impl File<'_> {
    fn decode(self) -> Result<(Attachment, Vec<u8>), Error> {
        let kind = self
            .content_type
            .unwrap_or_else(|| "application/octet-stream".into());
        if !file_name(&self.name) || !media_type(&kind) {
            return Err(INVALID);
        }
        let data = STANDARD.decode(&*self.content).map_err(|_| INVALID)?;
        if data.is_empty() {
            return Err(INVALID);
        }
        let about = Attachment {
            name: self.name,
            content_type: kind,
            size_bytes: data.len(),
            sha256: hex::encode(Sha256::digest(&data)),
            content_id: self.content_id,
        };
        Ok((about, data))
    }
}

/// An RFC 3339 time. The offset is required, since a time without one would be
/// read in the server's zone. PostgreSQL checks the values themselves.
fn rfc3339(value: &str) -> bool {
    let shape = |s: &str, like: &str| {
        s.len() == like.len()
            && s.bytes().zip(like.bytes()).all(|(b, l)| match l {
                b'0' => b.is_ascii_digit(),
                _ => b == l,
            })
    };
    let Some((start, rest)) = value.split_at_checked(19) else {
        return false;
    };
    let zone = match rest.strip_prefix('.') {
        Some(fraction) => {
            let zone = fraction.trim_start_matches(|c: char| c.is_ascii_digit());
            if !(1..=9).contains(&(fraction.len() - zone.len())) {
                return false;
            }
            zone
        }
        None => rest,
    };
    shape(start, "0000-00-00T00:00:00")
        && (zone == "Z" || shape(zone, "+00:00") || shape(zone, "-00:00"))
}

/// RFC 5321 dot-atom only. The local part keeps its case.
pub(super) fn recipient(value: &str) -> Option<String> {
    let (local, domain) = value.rsplit_once('@')?;
    let domain = domain.to_ascii_lowercase();
    let valid = value.len() <= 254
        && (1..=64).contains(&local.len())
        && local.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^_`{|}~".contains(&b))
        })
        && crate::valid_address(&format!("a@{domain}"));
    valid.then(|| format!("{local}@{domain}"))
}

impl Message<'_> {
    /// Mail apps may send without a subject or body, or to blind copies only.
    pub(super) fn validate(self, app: bool) -> Result<Validated, Error> {
        let count = self.to.len() + self.cc.len() + self.bcc.len();
        if (self.to.is_empty() && !app) || count == 0 || count > MAX_RECIPIENTS {
            return Err(INVALID);
        }
        if self.unsubscribe && count != 1 {
            return Err(Error(
                StatusCode::BAD_REQUEST,
                "unsubscribe_needs_one_recipient",
            ));
        }
        // The flag for bulk mail and the one for codes contradict each other.
        if self.unsubscribe && self.priority == Priority::Urgent {
            return Err(Error(StatusCode::BAD_REQUEST, "bulk_mail_not_urgent"));
        }
        // For codes and links, which go to one person.
        if self.priority == Priority::Urgent && count != 1 {
            return Err(Error(StatusCode::BAD_REQUEST, "urgent_needs_one_recipient"));
        }
        if self.send_at.as_deref().is_some_and(|t| !rfc3339(t)) {
            return Err(SEND_AT);
        }
        let recipients: Vec<String> = self
            .to
            .iter()
            .chain(&self.cc)
            .map(|addr| recipient(addr))
            .collect::<Option<_>>()
            .ok_or(INVALID)?;
        let bcc: Vec<String> = self
            .bcc
            .iter()
            .map(|addr| recipient(addr))
            .collect::<Option<_>>()
            .ok_or(INVALID)?;
        let reply_to = match &self.reply_to {
            Some(address) => Some(recipient(address).ok_or(INVALID)?),
            None => None,
        };
        let in_reply_to = match &self.in_reply_to {
            Some(id) => Some(message_id(id).ok_or(INVALID)?.to_owned()),
            None => None,
        };
        let mut references: Vec<String> = self
            .references
            .iter()
            .map(|id| message_id(id).map(Into::into))
            .collect::<Option<_>>()
            .ok_or(INVALID)?;
        // Mail clients build threads from References, so it must name the parent.
        if let Some(parent) = &in_reply_to
            && !references.contains(parent)
        {
            references.push(parent.clone());
        }
        let distinct: BTreeSet<_> = recipients
            .iter()
            .chain(&bcc)
            .map(|a| a.to_ascii_lowercase())
            .collect();
        let bodies = [self.text.as_deref(), self.html.as_deref()];
        let size: usize = bodies.iter().flatten().map(|s| s.len()).sum();
        if distinct.len() != recipients.len() + bcc.len()
            || (self.subject.trim().is_empty() && !app)
            || self.subject.len() > 998
            || self.subject.chars().any(char::is_control)
            || (size == 0 && !app)
            || bodies.iter().flatten().any(|s| s.contains('\0'))
        {
            return Err(INVALID);
        }
        if size > MAX_CONTENT {
            return Err(TOO_LARGE);
        }
        // Checked before decoding. Padding makes this up to two bytes too high.
        let attached: usize = self
            .attachments
            .iter()
            .map(|f| (f.content.len() / 4 * 3).saturating_sub(2))
            .sum();
        if attached > MAX_ATTACHED {
            return Err(TOO_LARGE);
        }
        let mut attachments = Vec::with_capacity(self.attachments.len());
        let mut files = Vec::with_capacity(self.attachments.len());
        for file in self.attachments {
            let (about, data) = file.decode()?;
            attachments.push(about);
            files.push(data);
        }
        if files.iter().map(Vec::len).sum::<usize>() > MAX_ATTACHED {
            return Err(TOO_LARGE);
        }
        let content = Content {
            subject: self.subject,
            text: self.text,
            html: self.html,
            reply_to,
            in_reply_to,
            references,
            from_name: self.from_name,
            attachments,
            message_id: self.message_id,
        };
        Ok(Validated {
            recipients,
            cc: self.cc.len(),
            bcc,
            content,
            files,
            track: self.track_opens != Some(false),
            unsubscribe: self.unsubscribe,
            send_at: self.send_at,
            priority: self.priority,
            answers: None,
            unreachable: None,
        })
    }
}

impl Grant {
    fn outbox(&self) -> Result<Uuid, Error> {
        let id = self.mailbox.ok_or(DENIED)?;
        self.require(id, "mail:send")?;
        Ok(id)
    }
}

pub(super) type Accepted = Result<(StatusCode, Json<Value>), Error>;

fn idempotency_key(headers: &axum::http::HeaderMap, max: usize) -> Result<String, Error> {
    headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .filter(|v| (1..=max).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_graphic()))
        .map(str::to_owned)
        .ok_or(Error(StatusCode::BAD_REQUEST, "idempotency_key_required"))
}

/// What an idempotency key is checked against. Struct serialization fixes
/// field order, so formatting does not matter. Files are covered by their
/// checksums. A request without Cc or a time keeps the digest it had before
/// those existed.
fn digest(
    recipients: &[String],
    content: &Content,
    cc: usize,
    send_at: Option<&str>,
) -> Result<Vec<u8>, Error> {
    let canonical = match (cc, send_at) {
        (_, Some(at)) => serde_json::to_vec(&(recipients, content, cc, at)),
        (0, None) => serde_json::to_vec(&(recipients, content)),
        (_, None) => serde_json::to_vec(&(recipients, content, cc)),
    }
    .map_err(|_| INVALID)?;
    Ok(Sha256::digest(&canonical).to_vec())
}

pub(super) async fn submit(State(app): State<App>, request: Request) -> Accepted {
    let (mut parts, body) = request.into_parts();
    // Check the key, then release it. A slow upload must not hold a transaction.
    let grant = Grant::from_request_parts(&mut parts, &app).await?;
    grant.outbox()?;
    let tenant = grant.tenant;
    let replies_only = grant.scope == super::answer::REPLY;
    grant.tx.commit().await?;
    let key = idempotency_key(&parts.headers, 255)?;
    // Chunked requests do not state a length, so they count as large.
    let small = parts
        .headers
        .get("content-length")
        .and_then(|v| v.to_str().ok()?.parse::<usize>().ok())
        .is_some_and(|n| n <= SMALL_REQUEST);
    let (_upload, seconds) = match small {
        true => (None, 30),
        false => (Some(Upload::start(tenant)?), 120),
    };
    let bytes = tokio::time::timeout(Duration::from_secs(seconds), to_bytes(body, MAX_REQUEST))
        .await
        .map_err(|_| Error(StatusCode::REQUEST_TIMEOUT, "request_timeout"))?
        .map_err(|_| TOO_LARGE)?;
    let mut message: Message = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
    if replies_only
        && (message.answers.is_none() || !message.cc.is_empty() || message.reply_to.is_some())
    {
        return Err(super::answer::REPLIES_ONLY);
    }
    let mut answers = None;
    if let Some(id) = &message.answers {
        let id: i64 = id.parse().map_err(|_| INVALID)?;
        if message.in_reply_to.is_some() || !message.references.is_empty() {
            return Err(INVALID);
        }
        // Storage is read outside the transaction that queues.
        let g = Grant::from_request_parts(&mut parts, &app).await?;
        let original = super::answer::Original::load(g, &app, id).await?;
        if message.to.is_empty() {
            message.to.push(original.to.clone());
        }
        if replies_only {
            original.permits(&message.to)?;
            answers = Some(id);
        }
        message.in_reply_to = Some(original.parent);
        message.references = original.references;
    }
    let Validated {
        recipients,
        cc,
        bcc,
        content,
        files,
        track,
        unsubscribe,
        send_at,
        priority,
        ..
    } = message.validate(false)?;
    drop(bytes);
    let digest = digest(&recipients, &content, cc, send_at.as_deref())?;
    let mut validated = Validated {
        recipients,
        cc,
        bcc,
        content,
        files,
        track,
        unsubscribe,
        send_at,
        priority,
        answers,
        unreachable: None,
    };
    validated.look_up().await;
    // The key may have been revoked during the upload.
    let g = Grant::from_request_parts(&mut parts, &app).await?;
    enqueue(g, key, digest, validated, "api", Some(&app)).await
}

/// Queues a short text from one of the account's mailboxes, in the caller's
/// transaction and under the usual limits.
pub(super) async fn plain_mail(
    g: &mut Grant,
    mailbox: Uuid,
    key: &str,
    to: &str,
    subject: &str,
    text: &str,
) -> Result<Value, Error> {
    let body =
        serde_json::to_vec(&json!({"to":[to],"subject":subject,"text":text,"track_opens":false}))
            .map_err(|_| INVALID)?;
    let message: Message = serde_json::from_slice(&body).map_err(|_| INVALID)?;
    let validated = message.validate(false)?;
    let digest = Sha256::digest(&body).to_vec();
    queue(g, mailbox, key, &digest, validated, "api", None).await
}

/// One received message on its way to an address outside the account.
pub(super) struct Forward<'a> {
    pub tenant: Uuid,
    pub mailbox: Uuid,
    /// The admin key that added the target.
    pub key: Uuid,
    pub target: Uuid,
    pub object: Uuid,
    pub address: &'a str,
    /// Only for the lists of sends. The worker reads the message itself.
    pub subject: String,
    pub stop: String,
}

/// Queues a forward. It counts and is limited like any other send.
pub(super) async fn forward(app: &App, f: Forward<'_>) -> Result<Uuid, Error> {
    let mut g = Grant {
        tx: db::begin(&app.pool, f.tenant).await?,
        tenant: f.tenant,
        key: f.key,
        mailbox: Some(f.mailbox),
        scope: "admin".into(),
        push: false,
        paused: super::Pause::No,
    };
    let validated = Validated {
        recipients: vec![f.address.to_owned()],
        cc: 0,
        bcc: vec![],
        content: Content {
            subject: f.subject,
            ..Default::default()
        },
        files: vec![],
        track: false,
        unsubscribe: false,
        send_at: None,
        priority: Priority::Normal,
        answers: None,
        unreachable: None,
    };
    let key = format!("forward:{}:{}", f.target, f.object);
    let digest = Sha256::digest(key.as_bytes()).to_vec();
    let made = queue(&mut g, f.mailbox, &key, &digest, validated, "api", None).await?;
    let id: Uuid = made["id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .ok_or(INVALID)?;
    sqlx::query(
        "UPDATE sends SET forward_target=$3,forward_object=$4,forward_stop=$5,
        size_bytes=coalesce((SELECT least(m.size_bytes,2147483647) FROM mail m WHERE m.tenant_id=$1 AND m.object_id=$4),0)
        WHERE tenant_id=$1 AND send_id=$2",
    )
    .bind(f.tenant)
    .bind(id)
    .bind(f.target)
    .bind(f.object)
    .bind(f.stop)
    .execute(&mut *g.tx)
    .await?;
    // Together with the send, or its first event could come before this.
    sqlx::query(
        "UPDATE forward_jobs SET state='sent',reason=NULL,send_id=$4,lease_expires_at=NULL
        WHERE tenant_id=$1 AND target_id=$2 AND object_id=$3 AND state='waiting'",
    )
    .bind(f.tenant)
    .bind(f.target)
    .bind(f.object)
    .bind(id)
    .execute(&mut *g.tx)
    .await?;
    g.tx.commit().await?;
    Ok(id)
}

/// Queues mail from FayMail itself, such as sign-up links, through the send
/// key in `FAY_SYSTEM_SEND_KEY`. The usual limits and suppressions apply.
pub(super) async fn system(
    app: &App,
    to: &str,
    subject: &str,
    text: &str,
    key: String,
) -> Result<(), Error> {
    let token = app.site.system_key.as_deref().ok_or(SYSTEM_UNAVAILABLE)?;
    system_with(&app.pool, token, to, subject, text, key).await
}

/// Like `system`, for codes and links that someone is waiting for.
pub(super) async fn system_urgent(
    app: &App,
    to: &str,
    subject: &str,
    text: &str,
    key: String,
) -> Result<(), Error> {
    let token = app.site.system_key.as_deref().ok_or(SYSTEM_UNAVAILABLE)?;
    match queue_system(&app.pool, token, to, subject, text, key, "urgent").await {
        Err(Error(_, REUSED)) => Err(SYSTEM_UNAVAILABLE),
        other => other,
    }
}

/// Like `system`, for a notice that goes out once for its key, whatever its
/// text. A key that was used before counts as sent.
pub(super) async fn system_once(
    app: &App,
    to: &str,
    subject: &str,
    text: &str,
    key: String,
) -> Result<(), Error> {
    let token = app.site.system_key.as_deref().ok_or(SYSTEM_UNAVAILABLE)?;
    match queue_system(&app.pool, token, to, subject, text, key, "normal").await {
        Err(Error(_, REUSED)) => Ok(()),
        other => other,
    }
}

/// The key already stands for another message.
const REUSED: &str = "idempotency_key_reused";

pub(super) const SYSTEM_UNAVAILABLE: Error =
    Error(StatusCode::SERVICE_UNAVAILABLE, "system_mail_unavailable");

/// Like `system`, for commands that run without the API's state.
pub(super) async fn system_with(
    pool: &PgPool,
    token: &str,
    to: &str,
    subject: &str,
    text: &str,
    key: String,
) -> Result<(), Error> {
    match queue_system(pool, token, to, subject, text, key, "normal").await {
        Err(Error(_, REUSED)) => Err(SYSTEM_UNAVAILABLE),
        other => other,
    }
}

async fn queue_system(
    pool: &PgPool,
    token: &str,
    to: &str,
    subject: &str,
    text: &str,
    key: String,
    priority: &str,
) -> Result<(), Error> {
    const UNAVAILABLE: Error = SYSTEM_UNAVAILABLE;
    let body = serde_json::to_vec(
        &json!({"to":[to],"subject":subject,"text":text,"track_opens":false,"priority":priority}),
    )
    .map_err(|_| INVALID)?;
    let message: Message = serde_json::from_slice(&body).map_err(|_| INVALID)?;
    let validated = message.validate(false)?;
    let canonical =
        serde_json::to_vec(&(&validated.recipients, &validated.content)).map_err(|_| INVALID)?;
    let digest = Sha256::digest(&canonical).to_vec();
    let g = Grant::open(pool, "fm_", token, None)
        .await
        .map_err(|_| UNAVAILABLE)?;
    match enqueue(g, key, digest, validated, "api", None).await {
        Ok(_) => Ok(()),
        Err(Error(StatusCode::UNPROCESSABLE_ENTITY, e)) => {
            Err(Error(StatusCode::UNPROCESSABLE_ENTITY, e))
        }
        Err(Error(code, REUSED)) => Err(Error(code, REUSED)),
        Err(Error(code, e)) => {
            eprintln!("System mail not queued: {code} {e}");
            Err(UNAVAILABLE)
        }
    }
}

pub(super) async fn enqueue(
    mut g: Grant,
    key: String,
    digest: Vec<u8>,
    validated: Validated,
    origin: &str,
    tracker: Option<&App>,
) -> Accepted {
    let mailbox = g.outbox()?;
    let value = queue(&mut g, mailbox, &key, &digest, validated, origin, tracker).await?;
    Ok((StatusCode::ACCEPTED, g.finish(value).await?))
}

/// Queues one message in the grant's transaction, or returns the send that
/// already has this idempotency key. Commits nothing.
async fn queue(
    g: &mut Grant,
    mailbox: Uuid,
    key: &str,
    digest: &[u8],
    validated: Validated,
    origin: &str,
    tracker: Option<&App>,
) -> Result<Value, Error> {
    let Validated {
        recipients,
        cc,
        bcc,
        mut content,
        files,
        track,
        unsubscribe,
        send_at,
        priority,
        answers,
        unreachable,
    } = validated;
    let attached: usize = files.iter().map(Vec::len).sum();
    let written = |part: &Option<String>| part.as_ref().map_or(0, String::len);
    let size = attached + written(&content.text) + written(&content.html);
    type Usage = (i32, i32, Option<i32>, bool, bool);
    let (spent, month_spent, monthly, paused, held): Usage = sqlx::query_as(
        "SELECT CASE WHEN sent_on=(clock_timestamp() AT TIME ZONE 'UTC')::date THEN sent_recipients ELSE 0 END,
        CASE WHEN sent_month=date_trunc('month',clock_timestamp() AT TIME ZONE 'UTC')::date THEN month_recipients ELSE 0 END,
        monthly_recipients,paused_at IS NOT NULL,
        send_held_at IS NOT NULL AND NOT ($2 AND send_hold ? 'urgent_allowed')
        FROM tenants WHERE tenant_id=$1 FOR UPDATE",
    )
    .bind(g.tenant)
    .bind(priority == Priority::Urgent)
    .fetch_one(&mut *g.tx)
    .await?;
    let earlier: Option<(Uuid, String, Vec<u8>, Option<String>)> = sqlx::query_as(
        "SELECT send_id,status,request_digest,message_id FROM sends
        WHERE tenant_id=$1 AND mailbox_id=$2 AND idempotency_key=$3",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .bind(key)
    .fetch_optional(&mut *g.tx)
    .await?;
    if let Some((id, status, original, message_id)) = earlier {
        if original != digest {
            return Err(Error(StatusCode::CONFLICT, REUSED));
        }
        return Ok(json!({"id":id,"status":status,"message_id":message_id}));
    }
    // Whatever way a send came, a key that may only answer needs a message to answer.
    if g.scope == super::answer::REPLY {
        let id = answers.ok_or(super::answer::REPLIES_ONLY)?;
        super::answer::limits(&mut g.tx, g.tenant, mailbox, id, &recipients[0]).await?;
    }
    // After the lookup above, so repeating a request still finds its send once
    // the time has passed. A little lateness allows for slow clocks.
    if let Some(at) = &send_at {
        let fits: Result<bool, sqlx::Error> = sqlx::query_scalar(
            "SELECT $1::text::timestamptz BETWEEN clock_timestamp()-interval '5 minutes'
            AND clock_timestamp()+$2*interval '1 day'",
        )
        .bind(at)
        .bind(MAX_AHEAD_DAYS)
        .fetch_one(&mut *g.tx)
        .await;
        match fits {
            Ok(true) => {}
            Ok(false) => return Err(SEND_AT),
            // Such as 30 February.
            Err(sqlx::Error::Database(e)) if e.code().is_some_and(|c| c.starts_with("22")) => {
                return Err(SEND_AT);
            }
            Err(e) => return Err(e.into()),
        }
    }
    // Mail apps reach this without a Grant check.
    if paused {
        return Err(super::PAUSED);
    }
    if held {
        return Err(HELD);
    }
    if let Some(e) = unreachable {
        return Err(e);
    }
    type Checks = (bool, bool, bool, bool, i32, i64, Option<String>);
    let (relay, platform, ready, blocked, limit, waiting, from_name): Checks = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM relay_settings WHERE tenant_id=$1),
        EXISTS(SELECT 1 FROM fay_platform_relay()),
        coalesce((SELECT CASE (SELECT provider FROM fay_platform_relay()) WHEN 'resend' THEN d.resend_state='verified'
            ELSE d.ses_state='verified' END FROM mailboxes m JOIN domains d USING(tenant_id,domain)
            WHERE m.tenant_id=$1 AND m.mailbox_id=$5),false),
        EXISTS(SELECT 1 FROM suppressions WHERE tenant_id=$1 AND (reason<>'unsubscribed' OR $6)
            AND address IN (SELECT lower(r) FROM unnest($2::text[]||$4::text[]) r)),
        fay_daily_limit($1),
        (SELECT coalesce(sum(attachment_bytes),0)::bigint FROM sends WHERE tenant_id=$1 AND attachment_bytes>0),
        (SELECT from_name FROM api_keys WHERE tenant_id=$1 AND key_id=$3)
        FROM tenants WHERE tenant_id=$1",
    )
    .bind(g.tenant)
    .bind(&recipients)
    .bind(g.key)
    .bind(&bcc)
    .bind(mailbox)
    .bind(unsubscribe)
    .fetch_one(&mut *g.tx)
    .await?;
    // A name set on the send key wins over one a mail app supplies.
    content.from_name = from_name.or(content.from_name);
    // Without a relay of its own, a tenant sends through the platform once SES
    // has verified the domain.
    if !relay && !platform {
        return Err(Error(StatusCode::CONFLICT, "relay_not_configured"));
    }
    if !relay && !ready {
        return Err(Error(StatusCode::CONFLICT, "sending_domain_pending"));
    }
    if blocked {
        return Err(SUPPRESSED);
    }
    let count = recipients.len() + bcc.len();
    if spent as usize + count > limit as usize {
        return Err(Error(
            StatusCode::TOO_MANY_REQUESTS,
            "daily_recipient_limit",
        ));
    }
    if attached > 0 && waiting + attached as i64 > MAX_WAITING {
        return Err(Error(
            StatusCode::TOO_MANY_REQUESTS,
            "attachment_backlog_full",
        ));
    }
    // Last, so a budget pack is only added for a send that is otherwise accepted.
    if let Some(m) = monthly {
        let over = month_spent as i64 + count as i64 - m as i64;
        if over > 0 && !packs_cover(g, over).await? {
            return Err(Error(
                StatusCode::TOO_MANY_REQUESTS,
                "monthly_recipient_limit",
            ));
        }
    }
    sqlx::query(
        "UPDATE tenants SET sent_on=(clock_timestamp() AT TIME ZONE 'UTC')::date,sent_recipients=$2,
        sent_month=date_trunc('month',clock_timestamp() AT TIME ZONE 'UTC')::date,month_recipients=$3 WHERE tenant_id=$1",
    )
    .bind(g.tenant)
    .bind(spent + count as i32)
    .bind(month_spent + count as i32)
    .execute(&mut *g.tx)
    .await?;
    // Open tracking: HTML mail from a mailbox that has it on, unless the send
    // turned it off, and only when it leaves the account.
    let id = Uuid::new_v4();
    let tracked = match tracker
        .filter(|app| track && content.html.is_some() && super::opens::available(app))
    {
        Some(app) => {
            let on: bool = sqlx::query_scalar(
                "SELECT m.track_opens AND EXISTS(SELECT 1 FROM unnest($3::text[]||$4::text[]) r
                    WHERE lower(r) NOT IN (SELECT lower(x.address) FROM mailboxes x WHERE x.tenant_id=$1))
                FROM mailboxes m WHERE m.tenant_id=$1 AND m.mailbox_id=$2",
            )
            .bind(g.tenant)
            .bind(mailbox)
            .bind(&recipients)
            .bind(&bcc)
            .fetch_one(&mut *g.tx)
            .await?;
            on.then(|| super::opens::image(app, id)).flatten()
        }
        None => None,
    };
    // Unsubscribe links point at this server, so they need its public URL.
    let leave = match unsubscribe {
        true => Some(
            tracker
                .and_then(|app| super::unsubscribe::url(app, id))
                .ok_or(Error(StatusCode::CONFLICT, "unsubscribe_unavailable"))?,
        ),
        false => None,
    };
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO sends(tenant_id,mailbox_id,key_id,idempotency_key,request_digest,recipients,content,cc,attachments,attachment_bytes,bcc,origin,
            send_id,open_image,unsubscribe,answers,urgent,size_bytes,send_at,next_attempt_at,expires_at)
        SELECT $1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$17,$18,$19,t.at,greatest(now.t,t.at),greatest(now.t,t.at)+interval '24 hours'
        FROM (SELECT $16::text::timestamptz AS at) t,(SELECT clock_timestamp() AS t) now RETURNING send_id",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .bind(g.key)
    .bind(key)
    .bind(digest)
    .bind(&recipients)
    .bind(sqlx::types::Json(&content))
    .bind(cc as i32)
    .bind((!files.is_empty()).then_some(files))
    .bind(attached as i64)
    .bind(&bcc)
    .bind(origin)
    .bind(id)
    .bind(tracked)
    .bind(leave)
    .bind(&send_at)
    .bind(answers)
    .bind(priority == Priority::Urgent)
    .bind(size as i32)
    .fetch_one(&mut *g.tx)
    .await?;
    Ok(json!({"id":id,"status":"queued","message_id":null}))
}

/// How far ahead a send can be scheduled. fay_sending_stats relies on it.
const MAX_AHEAD_DAYS: i32 = 30;

/// Cancels a send that waits in the queue: a scheduled one, or one waiting for
/// its next attempt. Once a worker holds it, it can no longer be stopped.
/// Recipients counted today or this month are given back.
pub(super) async fn withdraw(
    tx: &mut Tx,
    tenant: Uuid,
    mailbox: Option<Uuid>,
    id: Uuid,
) -> Result<Value, Error> {
    // Tenant first, the same order as queueing.
    sqlx::query("SELECT 1 FROM tenants WHERE tenant_id=$1 FOR UPDATE")
        .bind(tenant)
        .fetch_one(&mut **tx)
        .await?;
    let status: String = sqlx::query_scalar(
        "SELECT status FROM sends WHERE tenant_id=$1 AND ($2::uuid IS NULL OR mailbox_id=$2)
        AND send_id=$3 FOR UPDATE",
    )
    .bind(tenant)
    .bind(mailbox)
    .bind(id)
    .fetch_one(&mut **tx)
    .await?;
    match &*status {
        "queued" => {}
        "cancelled" => return Ok(json!({"id":id,"status":"cancelled"})),
        _ => return Err(Error(StatusCode::CONFLICT, "send_not_waiting")),
    }
    drop_queued(tx, tenant, &[id]).await?;
    Ok(json!({"id":id,"status":"cancelled"}))
}

/// Cancels queued sends the caller has locked, after the tenant.
async fn drop_queued(tx: &mut Tx, tenant: Uuid, sends: &[Uuid]) -> Result<(), Error> {
    sqlx::query(
        "WITH gone AS (UPDATE sends SET status='cancelled',error=NULL,content=NULL,updated_at=clock_timestamp()
            WHERE tenant_id=$1 AND send_id=ANY($2) AND status='queued'
            RETURNING created_at AT TIME ZONE 'UTC' AS made,cardinality(recipients)+cardinality(bcc) AS n)
        UPDATE tenants t SET
            sent_recipients=greatest(t.sent_recipients-(SELECT coalesce(sum(n),0) FROM gone WHERE made::date=t.sent_on),0),
            month_recipients=greatest(t.month_recipients
                -(SELECT coalesce(sum(n),0) FROM gone WHERE date_trunc('month',made)::date=t.sent_month),0)
        WHERE t.tenant_id=$1",
    )
    .bind(tenant)
    .bind(sends)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The scheduled sends that keys just revoked leave behind, cancelled if asked.
/// Revoke first: a request holds its key's row until it commits, so none can
/// add a send after this looked. That is also the lock order of queueing.
pub(super) async fn left_behind(
    tx: &mut Tx,
    tenant: Uuid,
    keys: &[Uuid],
    cancel: bool,
) -> Result<Value, Error> {
    sqlx::query("SELECT 1 FROM tenants WHERE tenant_id=$1 FOR UPDATE")
        .bind(tenant)
        .fetch_one(&mut **tx)
        .await?;
    let waiting: Vec<Uuid> = sqlx::query_scalar(
        "SELECT send_id FROM sends WHERE tenant_id=$1 AND key_id=ANY($2) AND status='queued'
        AND send_at IS NOT NULL ORDER BY send_id FOR UPDATE",
    )
    .bind(tenant)
    .bind(keys)
    .fetch_all(&mut **tx)
    .await?;
    if !cancel {
        return Ok(json!({"scheduled":waiting.len(),"cancelled":0}));
    }
    drop_queued(tx, tenant, &waiting).await?;
    Ok(json!({"scheduled":0,"cancelled":waiting.len()}))
}

pub(super) async fn cancel(mut g: Grant, Path(id): Path<Uuid>) -> Reply {
    let mailbox = g.outbox()?;
    // An assistant must not be talked into stopping mail that others scheduled.
    if g.scope == super::answer::REPLY {
        sqlx::query("SELECT 1 FROM sends WHERE tenant_id=$1 AND send_id=$2 AND key_id=$3")
            .bind(g.tenant)
            .bind(id)
            .bind(g.key)
            .fetch_one(&mut *g.tx)
            .await?;
    }
    let value = withdraw(&mut g.tx, g.tenant, Some(mailbox), id).await?;
    g.finish(value).await
}

/// Up to this many messages in one batch.
pub(super) const MAX_BATCH: usize = 100;

/// A batch fails as a whole. The error names the message that failed.
pub(super) async fn batch(State(app): State<App>, request: Request) -> Response {
    match queue_batch(app, request).await {
        Ok(accepted) => accepted.into_response(),
        Err((Some(index), Error(code, error))) => {
            (code, Json(json!({"error":error,"index":index}))).into_response()
        }
        Err((None, e)) => e.into_response(),
    }
}

async fn queue_batch(
    app: App,
    request: Request,
) -> Result<(StatusCode, Json<Value>), (Option<usize>, Error)> {
    let whole = |e: Error| (None, e);
    let (mut parts, body) = request.into_parts();
    let grant = Grant::from_request_parts(&mut parts, &app)
        .await
        .map_err(whole)?;
    grant.outbox().map_err(whole)?;
    grant.tx.commit().await.map_err(|e| whole(e.into()))?;
    // Each message gets the key with "/" and its position added.
    let key = idempotency_key(&parts.headers, 250).map_err(whole)?;
    let bytes = tokio::time::timeout(Duration::from_secs(30), to_bytes(body, SMALL_REQUEST))
        .await
        .map_err(|_| whole(Error(StatusCode::REQUEST_TIMEOUT, "request_timeout")))?
        .map_err(|_| whole(TOO_LARGE))?;
    let messages: Vec<Message> = serde_json::from_slice(&bytes).map_err(|_| whole(INVALID))?;
    if messages.is_empty() || messages.len() > MAX_BATCH {
        return Err(whole(INVALID));
    }
    let mut ready = Vec::with_capacity(messages.len());
    for (index, message) in messages.into_iter().enumerate() {
        let at = |e: Error| (Some(index), e);
        // Files belong in single sends, which have their own upload limits.
        // So do answers, which read the message they answer.
        if !message.attachments.is_empty() || message.answers.is_some() {
            return Err(at(INVALID));
        }
        let validated = message.validate(false).map_err(at)?;
        let digest = digest(
            &validated.recipients,
            &validated.content,
            validated.cc,
            validated.send_at.as_deref(),
        )
        .map_err(at)?;
        ready.push((validated, digest));
    }
    drop(bytes);
    // All at once: messages to the same domain share one lookup.
    let mut tasks = tokio::task::JoinSet::new();
    for (index, (mut validated, digest)) in ready.into_iter().enumerate() {
        tasks.spawn(async move {
            validated.look_up().await;
            (index, validated, digest)
        });
    }
    let mut ready = tasks.join_all().await;
    ready.sort_by_key(|(index, ..)| *index);
    // The key may have been revoked while the body arrived.
    let mut g = Grant::from_request_parts(&mut parts, &app)
        .await
        .map_err(whole)?;
    let mailbox = g.outbox().map_err(whole)?;
    let mut sent = Vec::with_capacity(ready.len());
    for (index, validated, digest) in ready {
        let item = format!("{key}/{index}");
        let value = queue(
            &mut g,
            mailbox,
            &item,
            &digest,
            validated,
            "api",
            Some(&app),
        )
        .await
        .map_err(|e| (Some(index), e))?;
        sent.push(value);
    }
    let result = g.finish(json!({"data":sent})).await.map_err(whole)?;
    Ok((StatusCode::ACCEPTED, result))
}

pub(super) async fn status(mut g: Grant, Path(id): Path<Uuid>) -> Reply {
    let mailbox = g.outbox()?;
    let value = view(&mut g.tx, g.tenant, Some(mailbox), id).await?;
    g.finish(value).await
}

/// One send with its recipients' delivery and its opens. Without a mailbox,
/// any send of the tenant, for its admins.
pub(super) async fn view(
    tx: &mut Tx,
    tenant: Uuid,
    mailbox: Option<Uuid>,
    id: Uuid,
) -> Result<Value, Error> {
    let value: Option<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('id',send_id,'status',status,'message_id',message_id,'error',error,'smtp_code',smtp_code,
        'attempts',attempts,'created_at',created_at,'updated_at',updated_at,'send_at',send_at,
        'priority',CASE WHEN urgent THEN 'urgent' ELSE 'normal' END,
        'next_attempt_at',CASE WHEN status='queued' THEN next_attempt_at END,
        'subject',content->'subject','reply_to',content->'reply_to',
        'from',(SELECT address FROM mailboxes m WHERE m.tenant_id=s.tenant_id AND m.mailbox_id=s.mailbox_id),
        'attachments',CASE WHEN content IS NOT NULL THEN (SELECT coalesce(jsonb_agg(a.about-'sha256' ORDER BY a.n),'[]')
            FROM jsonb_array_elements(content->'attachments') WITH ORDINALITY a(about,n)) END,
        'track_opens',open_image IS NOT NULL,'opened_at',opened_at,'last_opened_at',last_opened_at,'opens',opens,
        'unsubscribe',unsubscribe IS NOT NULL,
        'open_possibly_automatic',opened_at IS NOT NULL AND opened_at < coalesce((SELECT min(v.occurred_at) FROM send_events v
            WHERE v.tenant_id=s.tenant_id AND v.send_id=s.send_id AND v.kind='delivered'),data_at) + interval '30 seconds',
        'recipients',(SELECT jsonb_agg(jsonb_build_object('address',r.address,
            'type',CASE WHEN r.n>cardinality(s.recipients) THEN 'bcc' WHEN r.n>cardinality(s.recipients)-s.cc THEN 'cc' ELSE 'to' END,
            'delivery',e.kind,'updated_at',e.occurred_at,'reason',e.reason) ORDER BY r.n)
            FROM unnest(s.recipients||s.bcc) WITH ORDINALITY r(address,n)
            LEFT JOIN LATERAL (SELECT kind,occurred_at,reason FROM send_events v WHERE v.tenant_id=s.tenant_id
                AND v.send_id=s.send_id AND v.recipient=r.address ORDER BY occurred_at DESC LIMIT 1) e ON true))
        FROM sends s WHERE tenant_id=$1 AND ($2::uuid IS NULL OR mailbox_id=$2) AND send_id=$3",
    )
    .bind(tenant)
    .bind(mailbox)
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    value.ok_or(MISSING)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Page {
    before: Option<Uuid>,
}

/// Newest first. The subject is gone once the outcome is final.
pub(super) async fn list(mut g: Grant, Query(page): Query<Page>) -> Reply {
    let mailbox = g.outbox()?;
    let mut rows: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('id',send_id,'status',status,'message_id',message_id,'error',error,'recipients',recipients||bcc,
        'subject',content->'subject','created_at',created_at,'updated_at',updated_at,'send_at',send_at,
        'priority',CASE WHEN urgent THEN 'urgent' ELSE 'normal' END,
        'track_opens',open_image IS NOT NULL,'opened_at',opened_at,'opens',opens)
        FROM sends WHERE tenant_id=$1 AND mailbox_id=$2
        AND ($3::uuid IS NULL OR (created_at,send_id)<(SELECT created_at,send_id FROM sends
            WHERE tenant_id=$1 AND mailbox_id=$2 AND send_id=$3))
        ORDER BY created_at DESC,send_id DESC LIMIT 51",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .bind(page.before)
    .fetch_all(&mut *g.tx)
    .await?;
    let more = rows.len() > 50;
    rows.truncate(50);
    g.finish(json!({"sends":rows,"has_more":more})).await
}

/// Whether budget packs cover `over` recipients past the monthly limit,
/// adding packs when those already added this month fall short. Runs under
/// the tenant lock.
async fn packs_cover(g: &mut Grant, over: i64) -> Result<bool, Error> {
    let added: i32 = sqlx::query_scalar("SELECT fay_pack_recipients($1)")
        .bind(g.tenant)
        .fetch_one(&mut *g.tx)
        .await?;
    let short = over - added as i64;
    if short <= 0 {
        return Ok(true);
    }
    let more: i64 = sqlx::query_scalar("SELECT fay_add_packs($1,'recipients',$2)")
        .bind(g.tenant)
        .bind(short)
        .fetch_one(&mut *g.tx)
        .await?;
    Ok(more >= short)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recipients_cannot_inject_commands() {
        assert_eq!(recipient("O'Neil+a@X.Test").unwrap(), "O'Neil+a@x.test");
        for bad in [
            "a@b.test>\r\nRCPT TO:<c@d.test",
            "a b@c.test",
            "\"a\"@b.test",
            "a..b@c.test",
            "a@localhost",
            "Name <a@b.test>",
            "ü@b.test",
            "a@b@c.test",
        ] {
            assert!(recipient(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn times_need_an_offset() {
        for good in [
            "2026-12-24T09:00:00Z",
            "2026-12-24T09:00:00.123+05:30",
            "2026-12-24T09:00:00-08:00",
        ] {
            assert!(rfc3339(good), "{good}");
        }
        for bad in [
            "",
            "tomorrow",
            "infinity",
            "2026-12-24",
            "2026-12-24T09:00:00",
            "2026-12-24 09:00:00Z",
            "2026-12-24T09:00:00.Z",
            "2026-12-24T09:00:00+0530",
            "2026-12-24T09:00:00Z BC",
            "2026-12-24T09:00:0é",
        ] {
            assert!(!rfc3339(bad), "{bad}");
        }
    }

    #[test]
    fn files_cannot_inject_headers_or_paths() {
        for good in ["a.pdf", "Jahresabschluß 2024 (1).csv", ".env", "报告.docx"] {
            assert!(file_name(good), "{good}");
        }
        for bad in [
            "",
            " ",
            "../a",
            "c:\\a",
            "a\r\nX: y",
            "a\0",
            "a\u{202e}fdp.exe",
        ] {
            assert!(!file_name(bad), "{bad}");
        }
        assert!(!file_name(&"a".repeat(256)));
        assert!(media_type("application/vnd.ms-excel.sheet.macroEnabled.12"));
        for bad in [
            "text",
            "text/",
            "/x",
            "a/b/c",
            "text/plain; charset=x",
            "text/plain\r\nX: y",
            "Multipart/mixed",
            "message/rfc822",
        ] {
            assert!(!media_type(bad), "{bad}");
        }
    }

    #[test]
    fn message_ids_cannot_inject_headers() {
        for good in [
            "<a.b+c@x.test>",
            "a@x.test",
            " <no-at-sign> ",
            "<a@[10.0.0.1]>",
        ] {
            let id = message_id(good).unwrap();
            assert!(!id.contains(['<', '>', ' ']), "{good}");
        }
        for bad in [
            "",
            "<>",
            "<a@b",
            "a@b>",
            "<a@b> <c@d>",
            "<a@b>\r\nBcc: x@y.test",
            "a\0@b",
            "é@b",
        ] {
            assert!(message_id(bad).is_none(), "{bad}");
        }
        assert!(message_id(&"a".repeat(901)).is_none());
    }

    #[test]
    fn lists_stop_at_their_limit() {
        let parse = |n: usize| {
            let to = vec!["a"; n];
            let body = json!({"to":to,"subject":"s"}).to_string();
            serde_json::from_str::<Message>(&body).is_ok()
        };
        assert!(parse(50) && !parse(51));
    }

    #[test]
    fn uploads_are_limited_per_tenant() {
        let (one, two) = (Uuid::new_v4(), Uuid::new_v4());
        let mut open: Vec<_> = (0..MAX_UPLOADS).map(|_| Upload::start(one)).collect();
        assert!(open.iter().all(Result::is_ok));
        assert!(Upload::start(one).is_err() && Upload::start(two).is_ok());
        open.pop();
        assert!(Upload::start(one).is_ok());
    }
}
