//! Mail that a mail app submits over SMTP, turned into an ordinary send. The
//! same limits, suppressions and outbound worker apply as for the API.
use super::send::{
    File, MAX_FILES, Message, enqueue, file_name, media_type, message_id, message_ids, plain,
};

pub const MAX_RECIPIENTS: usize = super::send::MAX_RECIPIENTS;

/// An address the send pipeline accepts, with its domain in lowercase.
pub fn recipient(address: &str) -> Option<String> {
    super::send::recipient(address)
}
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use mail_parser::{AddressList, PartKind};
use std::borrow::Cow;

/// A mail-app password that may send, checked at login.
#[derive(Clone, Debug)]
pub struct AppLogin {
    pub tenant: Uuid,
    pub key: Uuid,
    pub mailbox: Uuid,
    pub address: String,
}

/// Why a login failed, in words a mail app can show.
pub enum LoginError {
    Invalid,
    Refused(&'static str),
}

/// An SMTP reply: code, enhanced status and text.
#[derive(Debug, PartialEq)]
pub struct Refusal(pub u16, pub &'static str, pub &'static str);

const UNREADABLE: Refusal = Refusal(554, "5.6.0", "The message could not be read");
const TEMPORARY: Refusal = Refusal(451, "4.3.0", "Temporary problem. Try again shortly");

fn token_tenant(token: &str) -> Option<Uuid> {
    let (id, secret) = token.strip_prefix("fm_")?.split_once('_')?;
    (secret.len() == 64 && secret.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| Uuid::parse_str(id).ok())
        .flatten()
}

/// The checks that decide whether a mail-app password may send now.
const ALLOWED: &str = "k.revoked_at IS NULL AND (k.expires_at IS NULL OR k.expires_at>now())
    AND k.scope='mail:imap' AND m.tenant_id=k.tenant_id AND m.mailbox_id=k.mailbox_id
    AND t.tenant_id=k.tenant_id";

const PAUSED_TEXT: &str = "This account is paused. Sign in to the dashboard to upgrade";

pub async fn login(pool: &PgPool, user: &str, password: &str) -> Result<AppLogin, LoginError> {
    let user = user.trim().to_ascii_lowercase();
    let token = password.trim();
    let failed = |_| LoginError::Refused("Temporary problem. Try again shortly");
    // A mail-app key, or a mailbox user's own password.
    let (tenant, person) = match token_tenant(token) {
        Some(tenant) => (tenant, None),
        None => match super::accounts::app_password(pool, &user, password)
            .await
            .map_err(failed)?
        {
            super::AppPassword::Found(tenant, key) => (tenant, Some(key)),
            _ => return Err(LoginError::Invalid),
        },
    };
    let mut tx = db::begin(pool, tenant).await.map_err(failed)?;
    let row: Option<(Uuid, Uuid, String, bool, bool, bool, bool)> = sqlx::query_as(&format!(
        "UPDATE api_keys k SET last_used_at=now() FROM mailboxes m, tenants t
        WHERE k.tenant_id=$1 AND CASE WHEN $3::uuid IS NULL THEN k.digest=$2 ELSE k.key_id=$3 END AND {ALLOWED}
        RETURNING k.key_id,m.mailbox_id,m.address,m.active AND m.imap,t.suspended_at IS NOT NULL,k.can_send,
            t.paused_at IS NOT NULL"
    ))
    .bind(tenant)
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .bind(person)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| LoginError::Refused("Temporary problem. Try again shortly"))?;
    let Some((key, mailbox, address, open, suspended, can_send, paused)) = row else {
        return Err(LoginError::Invalid);
    };
    if address != user {
        return Err(LoginError::Invalid);
    }
    if suspended {
        return Err(LoginError::Refused("This account is suspended"));
    }
    if paused {
        return Err(LoginError::Refused(PAUSED_TEXT));
    }
    if !open {
        return Err(LoginError::Refused("Mail apps are off for this mailbox"));
    }
    if !can_send {
        return Err(LoginError::Refused(
            "This password can only read mail. Create a new one that can send",
        ));
    }
    tx.commit()
        .await
        .map_err(|_| LoginError::Refused("Temporary problem. Try again shortly"))?;
    Ok(AppLogin {
        tenant,
        key,
        mailbox,
        address,
    })
}

/// Lowercase addresses of a header, groups included.
fn addresses(list: Option<AddressList<'_>>) -> Vec<String> {
    list.map(|l| {
        l.mailboxes()
            .filter_map(|m| m.address().map(|a| a.trim().to_ascii_lowercase()))
            .collect()
    })
    .unwrap_or_default()
}

/// A safe file name from what the app sent, or a made-up one.
fn name_for(given: Option<&str>, n: usize, ext: &str) -> String {
    let cleaned: String = given
        .unwrap_or_default()
        .chars()
        .map(|c| match c {
            '/' | '\\' => '_',
            c => c,
        })
        .filter(|c| !c.is_control())
        .collect();
    let mut cleaned = cleaned.trim().to_string();
    while cleaned.len() > 255 {
        cleaned.pop();
    }
    if file_name(&cleaned) {
        cleaned
    } else {
        format!("attachment-{n}{ext}")
    }
}

/// The fields of one message, as the API would have received them.
pub(super) fn read<'a>(
    login: &AppLogin,
    rcpts: &[String],
    raw: &'a [u8],
) -> Result<Message<'a>, Refusal> {
    let msg = crate::inbox::parse(raw).ok_or(UNREADABLE)?;
    let from = msg.from().and_then(|l| l.first());
    let sender = from.and_then(|m| m.address()).map(str::to_ascii_lowercase);
    if sender.as_deref() != Some(login.address.as_str()) {
        return Err(Refusal(
            553,
            "5.7.1",
            "Send from the address you signed in with",
        ));
    }
    let from_name = from
        .and_then(|m| m.name())
        .map(str::trim)
        .filter(|n| plain(n) && n.chars().count() <= 100)
        .map(String::from);
    let envelope: Vec<String> = rcpts.iter().map(|r| r.to_ascii_lowercase()).collect();
    let mut seen = std::collections::BTreeSet::new();
    let mut header = |list: Option<AddressList<'_>>| -> Result<Vec<String>, Refusal> {
        let mut out = Vec::new();
        for address in addresses(list) {
            if !envelope.contains(&address) {
                return Err(Refusal(
                    554,
                    "5.6.0",
                    "Every To and Cc address must also be a recipient",
                ));
            }
            if seen.insert(address.clone()) {
                out.push(address);
            }
        }
        Ok(out)
    };
    let to = header(msg.to())?;
    let cc = header(msg.cc())?;
    let bcc: Vec<String> = envelope
        .iter()
        .filter(|r| !seen.contains(*r))
        .cloned()
        .collect();
    if to.len() + cc.len() + bcc.len() > MAX_RECIPIENTS {
        return Err(Refusal(452, "4.5.3", "Too many recipients"));
    }
    let subject: String = msg
        .subject()
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let join = |kind: fn(&PartKind) -> bool, parts: Vec<mail_parser::MessagePart<'_>>| {
        let texts: Vec<String> = parts
            .into_iter()
            .filter(|p| kind(&p.kind()))
            .filter_map(|p| p.text().map(Cow::into_owned))
            .collect();
        (!texts.is_empty()).then(|| texts.join("\n"))
    };
    let html = join(|k| matches!(k, PartKind::Html), msg.html_body().collect());
    // A message needs a body. Mail apps can send one with nothing in it.
    let text = join(|k| matches!(k, PartKind::Text), msg.text_body().collect())
        .or_else(|| html.is_none().then(String::new));
    let mut attachments = Vec::new();
    for (n, part) in msg.attachments().enumerate() {
        let data = part.decoded();
        if data.is_empty() {
            continue;
        }
        if attachments.len() == MAX_FILES {
            return Err(Refusal(
                552,
                "5.3.4",
                "Too many attachments. Send at most 20",
            ));
        }
        let (kind, ext) = match part.kind() {
            PartKind::Message(_) => ("application/octet-stream".to_string(), ".eml"),
            _ => {
                let kind = part
                    .content_type()
                    .map(|c| format!("{}/{}", c.ctype(), c.subtype().unwrap_or("octet-stream")))
                    .map(|k| k.to_ascii_lowercase())
                    .filter(|k| media_type(k))
                    .unwrap_or_else(|| "application/octet-stream".into());
                (kind, "")
            }
        };
        // Inline only when the HTML refers to it, as a signature logo does.
        let cid = part
            .content_id()
            .map(|c| {
                c.trim()
                    .trim_start_matches('<')
                    .trim_end_matches('>')
                    .to_string()
            })
            .filter(|c| {
                (1..=250).contains(&c.len())
                    && c.bytes()
                        .all(|b| b.is_ascii_graphic() && !b"<>\"".contains(&b))
                    && html
                        .as_deref()
                        .is_some_and(|h| h.contains(&format!("cid:{c}")))
            });
        attachments.push(File {
            name: name_for(part.attachment_name(), n + 1, ext),
            content_type: Some(kind),
            content: Cow::Owned(STANDARD.encode(&data)),
            content_id: cid,
        });
    }
    let in_reply_to = message_ids(msg.in_reply_to()).into_iter().next();
    let references = message_ids(msg.references());
    let reply_to = addresses(msg.reply_to())
        .into_iter()
        .next()
        .filter(|a| recipient(a).is_some());
    Ok(Message {
        to,
        answers: None,
        cc,
        bcc,
        reply_to,
        in_reply_to,
        references,
        subject: subject.trim().to_string(),
        text,
        html,
        attachments,
        from_name,
        message_id: msg.message_id().and_then(message_id).map(String::from),
        // FayMail does not rewrite what a mail app built.
        track_opens: Some(false),
        unsubscribe: false,
        send_at: None,
        priority: send::Priority::Normal,
    })
}

fn refusal(error: Error) -> Refusal {
    match error.1 {
        "recipient_suppressed" => Refusal(
            550,
            "5.7.1",
            "A recipient is on this account's suppression list after a bounce or complaint",
        ),
        "daily_recipient_limit" => Refusal(
            451,
            "4.7.0",
            "This account reached its daily sending limit. The app will try again later",
        ),
        // A retry would wait weeks, so the app tells the sender at once.
        "monthly_recipient_limit" => Refusal(
            554,
            "5.7.0",
            "This account reached its monthly sending limit",
        ),
        "attachment_backlog_full" => Refusal(
            452,
            "4.3.1",
            "Too many large messages are waiting. Try again shortly",
        ),
        "sending_domain_pending" => Refusal(
            451,
            "4.7.0",
            "This domain cannot send yet. Add its DKIM records, then try again",
        ),
        "relay_not_configured" => {
            Refusal(554, "5.7.0", "Sending is not set up for this account yet")
        }
        "content_too_large" => Refusal(552, "5.3.4", "The message is too large"),
        "idempotency_key_reused" => Refusal(
            554,
            "5.7.0",
            "A different message with this Message-ID was already sent",
        ),
        "invalid_request" => Refusal(554, "5.6.0", "The message could not be sent as written"),
        "account_suspended" => Refusal(554, "5.7.1", "This account is suspended"),
        "account_paused" => Refusal(554, "5.7.1", PAUSED_TEXT),
        "no_such_domain" => Refusal(
            550,
            "5.1.2",
            "A recipient's domain does not exist. Check the address",
        ),
        "domain_takes_no_mail" => Refusal(
            550,
            "5.1.10",
            "A recipient's domain does not take mail. Check the address",
        ),
        "sending_held" => Refusal(
            554,
            "5.7.1",
            "Sending is held for this account. Sign in to the dashboard to see why",
        ),
        "invalid_key" | "insufficient_scope" | "not_found" => Refusal(
            554,
            "5.7.1",
            "This password can no longer send. Sign in again",
        ),
        _ => TEMPORARY,
    }
}

/// Queues one message. Returns the send ID; a retried message returns the
/// first send's ID, since the Message-ID names it.
pub async fn queue(
    pool: &PgPool,
    login: &AppLogin,
    rcpts: &[String],
    raw: &[u8],
) -> Result<Uuid, Refusal> {
    let mut validated = read(login, rcpts, raw)?.validate(true).map_err(refusal)?;
    validated.look_up().await;
    let key = match &validated.content.message_id {
        Some(id) if id.len() <= 250 => format!("smtp:{id}"),
        _ => format!("smtp:sha256:{}", hex::encode(Sha256::digest(raw))),
    };
    let canonical = serde_json::to_vec(&(
        &validated.recipients,
        &validated.bcc,
        &validated.content,
        validated.cc,
    ))
    .map_err(|_| TEMPORARY)?;
    let digest = Sha256::digest(&canonical).to_vec();
    let mut tx = db::begin(pool, login.tenant).await.map_err(|_| TEMPORARY)?;
    // The password may have been revoked or limited since login.
    let current: Option<(bool, bool)> = sqlx::query_as(&format!(
        "SELECT k.can_send AND m.active AND m.imap,t.suspended_at IS NOT NULL
        FROM api_keys k, mailboxes m, tenants t WHERE k.tenant_id=$1 AND k.key_id=$2 AND {ALLOWED}"
    ))
    .bind(login.tenant)
    .bind(login.key)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| TEMPORARY)?;
    match current {
        Some((_, true)) => return Err(refusal(SUSPENDED)),
        Some((true, false)) => {}
        _ => return Err(refusal(UNAUTHORIZED)),
    }
    let grant = Grant {
        tx,
        tenant: login.tenant,
        key: login.key,
        mailbox: Some(login.mailbox),
        scope: "mail:send".into(),
        push: false,
        // enqueue checks the pause itself.
        paused: super::Pause::No,
    };
    let (_, Json(value)) = enqueue(grant, key, digest, validated, "smtp", None)
        .await
        .map_err(refusal)?;
    value["id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .ok_or(TEMPORARY)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login() -> AppLogin {
        AppLogin {
            tenant: Uuid::nil(),
            key: Uuid::nil(),
            mailbox: Uuid::nil(),
            address: "anna@shop.test".into(),
        }
    }

    const RELATED: &[u8] = b"From: Anna Smith <Anna@shop.test>\r\n\
To: Bob <bob@two.test>\r\nCc: carol@three.test\r\n\
Subject: =?utf-8?q?Caf=C3=A9_order?=\r\nMessage-ID: <abc.123@shop.test>\r\n\
In-Reply-To: <parent@two.test>\r\nReferences: <root@two.test> <parent@two.test>\r\n\
MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n\
--m\r\nContent-Type: multipart/related; boundary=r\r\n\r\n\
--r\r\nContent-Type: multipart/alternative; boundary=a\r\n\r\n\
--a\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHello Bob\r\n\
--a\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Hello Bob</p><img src=\"cid:logo@shop\">\r\n\
--a--\r\n\
--r\r\nContent-Type: image/png\r\nContent-ID: <logo@shop>\r\nContent-Transfer-Encoding: base64\r\n\r\niVBORw0K\r\n\
--r--\r\n\
--m\r\nContent-Type: application/pdf; name=\"a/b.pdf\"\r\nContent-Disposition: attachment; filename=\"a/b.pdf\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\nJVBERi0xLjQK\r\n--m--\r\n";

    #[test]
    fn reads_a_mail_app_message() {
        let rcpts = ["bob@two.test", "Carol@three.test", "dan@four.test"].map(String::from);
        let msg = read(&login(), &rcpts, RELATED).unwrap();
        assert_eq!(msg.to, ["bob@two.test"]);
        assert_eq!(msg.cc, ["carol@three.test"]);
        assert_eq!(msg.bcc, ["dan@four.test"]);
        assert_eq!(msg.subject, "Café order");
        assert_eq!(msg.from_name.as_deref(), Some("Anna Smith"));
        assert_eq!(msg.message_id.as_deref(), Some("abc.123@shop.test"));
        assert_eq!(msg.in_reply_to.as_deref(), Some("parent@two.test"));
        assert_eq!(msg.references, ["root@two.test", "parent@two.test"]);
        assert_eq!(msg.text.as_deref().map(str::trim), Some("Hello Bob"));
        assert!(msg.html.as_deref().unwrap().contains("cid:logo@shop"));
        let files: Vec<_> = msg
            .attachments
            .iter()
            .map(|f| {
                (
                    f.name.as_str(),
                    f.content_type.as_deref(),
                    f.content_id.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            files,
            [
                ("attachment-1", Some("image/png"), Some("logo@shop")),
                ("a_b.pdf", Some("application/pdf"), None)
            ]
        );
        let valid = msg.validate(true).ok().unwrap();
        assert_eq!(valid.bcc, ["dan@four.test"]);
        assert_eq!(valid.cc, 1);
    }

    #[test]
    fn refuses_other_senders_and_hidden_header_recipients() {
        let rcpts = ["bob@two.test", "carol@three.test"].map(String::from);
        let other = b"From: eve@shop.test\r\nTo: bob@two.test\r\nSubject: x\r\n\r\nx\r\n";
        assert_eq!(read(&login(), &rcpts, other).err().unwrap().0, 553);
        let hidden =
            b"From: anna@shop.test\r\nTo: bob@two.test, zed@two.test\r\nSubject: x\r\n\r\nx\r\n";
        assert_eq!(read(&login(), &rcpts, hidden).err().unwrap().0, 554);
    }

    #[test]
    fn accepts_blind_copies_only_and_an_empty_message() {
        let rcpts = ["bob@two.test".to_string()];
        let raw = b"From: anna@shop.test\r\nTo: undisclosed-recipients:;\r\n\r\n";
        let msg = read(&login(), &rcpts, raw).unwrap();
        assert!(msg.to.is_empty() && msg.bcc == ["bob@two.test"]);
        let valid = msg.validate(true).ok().unwrap();
        assert!(valid.recipients.is_empty());
    }
}
