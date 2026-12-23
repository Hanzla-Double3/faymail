//! Answering received mail: the thread, whom an answer goes to, and what a
//! key that may only answer leaves alone.
use super::send::{message_id, message_ids, recipient};
use super::*;
use crate::inbox;

/// The scope of a key that reads its mailbox and may only answer what is there.
pub(super) const REPLY: &str = "mail:reply";
/// Answers to one message, and to one address, that such keys may send in 24 hours.
const PER_MESSAGE: i64 = 5;
const PER_ADDRESS: i64 = 20;

pub(super) const REPLIES_ONLY: Error = Error(StatusCode::FORBIDDEN, "replies_only");
const AUTOMATIC: Error = Error(StatusCode::UNPROCESSABLE_ENTITY, "message_is_automatic");
const NO_ID: Error = Error(StatusCode::UNPROCESSABLE_ENTITY, "message_has_no_id");
const NO_ADDRESS: Error = Error(StatusCode::UNPROCESSABLE_ENTITY, "message_has_no_address");
const LIMIT: Error = Error(StatusCode::TOO_MANY_REQUESTS, "answer_limit");

/// Header fields in order, unfolded, with lowercase names.
fn headers(raw: &[u8]) -> Vec<(String, String)> {
    let mut list: Vec<(String, String)> = vec![];
    for line in raw.split(|b| *b == b'\n') {
        let line = String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line));
        if line.is_empty() || list.len() > 1000 {
            break;
        }
        if line.starts_with([' ', '\t']) {
            if let Some((_, value)) = list.last_mut() {
                value.push(' ');
                value.push_str(line.trim());
            }
        } else if let Some((name, value)) = line.split_once(':') {
            list.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    list
}

/// What this server's mail edge found when the message arrived. A sender can
/// write such a header too, but only below the Received line of the edge. In
/// imported mail the header names the server that received it first.
pub(crate) fn authentication(raw: &[u8], host: Option<&str>) -> Value {
    let list = headers(raw);
    let ours = list
        .iter()
        .take_while(|(name, _)| name != "received")
        .find(|(name, _)| name == "authentication-results");
    let Some((_, value)) = ours else {
        return Value::Null;
    };
    // Comments may hold text from the sender.
    let mut depth = 0;
    let plain: String = value
        .chars()
        .filter(|c| {
            match c {
                '(' => depth += 1,
                ')' if depth > 0 => {
                    depth -= 1;
                    return false;
                }
                _ => (),
            }
            depth == 0
        })
        .collect();
    let by = plain
        .split(';')
        .next()
        .and_then(|s| s.split_whitespace().next());
    let by = by.map(|by| by.trim_end_matches('.'));
    if !by
        .zip(host)
        .is_some_and(|(by, host)| by.eq_ignore_ascii_case(host))
    {
        return Value::Null;
    }
    let result = |method: &str| {
        let found: Vec<&str> = plain
            .split(';')
            .skip(1)
            .filter_map(|part| part.split_whitespace().next()?.split_once('='))
            .filter(|(name, _)| name.eq_ignore_ascii_case(method))
            .map(|(_, value)| value)
            .filter(|v| v.len() <= 20 && v.bytes().all(|b| b.is_ascii_alphabetic()))
            .collect();
        // One good signature is enough, whatever else is on the message.
        found
            .iter()
            .find(|v| v.eq_ignore_ascii_case("pass"))
            .or(found.first())
            .map(|v| v.to_ascii_lowercase())
    };
    json!({"spf":result("spf"),"dkim":result("dkim"),"dmarc":result("dmarc")})
}

/// The thread before this message, oldest first. RFC 5322 falls back to
/// In-Reply-To when it names exactly one message.
pub(crate) fn references(raw: &[u8]) -> Vec<String> {
    let Some(message) = inbox::parse(raw) else {
        return vec![];
    };
    let list = message_ids(message.references());
    if !list.is_empty() {
        return list;
    }
    let parent = message_ids(message.in_reply_to());
    if parent.len() == 1 { parent } else { vec![] }
}

/// Mail that no person waits behind: automatic answers, bounces and lists.
/// Answering it could go on forever between two programs.
fn automatic(raw: &[u8], to: Option<&str>) -> bool {
    let robot = to.is_some_and(|address| {
        let local = address.rsplit_once('@').map_or(address, |a| a.0);
        let local: String = local
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect::<String>()
            .to_ascii_lowercase();
        local.contains("noreply")
            || local.contains("donotreply")
            || matches!(&*local, "mailerdaemon" | "postmaster")
    });
    robot
        || headers(raw).iter().any(|(name, value)| {
            let value = value.to_ascii_lowercase();
            match name.as_str() {
                "auto-submitted" => value.split(';').next().unwrap_or_default().trim() != "no",
                "list-id" => true,
                "return-path" => value == "<>",
                "precedence" => matches!(&*value, "bulk" | "list" | "junk" | "auto_reply"),
                "content-type" => value.starts_with("multipart/report"),
                _ => false,
            }
        })
}

/// A received message as something to answer.
pub(super) struct Original {
    pub parent: String,
    pub references: Vec<String>,
    /// Its Reply-To, or else its From.
    pub to: String,
    automatic: bool,
}

impl Original {
    /// Reads the message with the caller's key, so only mail it may read counts.
    pub(super) async fn load(g: Grant, app: &App, id: i64) -> Result<Self, Error> {
        let (_, raw, bounce) = mail::load(g, app, id).await?;
        tokio::task::spawn_blocking(move || {
            let message = inbox::parse(&raw).ok_or(NO_ID)?;
            let parent = message.message_id().and_then(message_id).ok_or(NO_ID)?;
            let first = |list: Option<mail_parser::AddressList<'_>>| {
                recipient(list?.first()?.address()?.trim())
            };
            let to = match message.reply_to() {
                Some(list) => first(Some(list)),
                None => first(message.from()),
            }
            .ok_or(NO_ADDRESS)?;
            Ok(Self {
                parent: parent.to_owned(),
                references: references(&raw),
                automatic: bounce || automatic(&raw, Some(&to)),
                to,
            })
        })
        .await
        .map_err(|_| mail::UNAVAILABLE)?
    }

    /// Whether a key that may only answer can send to these recipients.
    pub(super) fn permits(&self, to: &[String]) -> Result<(), Error> {
        if self.automatic {
            return Err(AUTOMATIC);
        }
        match to {
            [one] if one.eq_ignore_ascii_case(&self.to) => Ok(()),
            _ => Err(REPLIES_ONLY),
        }
    }
}

/// Counted under the account's lock, so parallel requests cannot pass the
/// limit together. Both kinds of limit are the mailbox's, not one key's.
pub(super) async fn limits(
    tx: &mut Tx,
    tenant: Uuid,
    mailbox: Uuid,
    answers: i64,
    to: &str,
) -> Result<(), Error> {
    let (own, message, address): (bool, i64, i64) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM mailboxes WHERE tenant_id=$1 AND mailbox_id=$2 AND lower(address)=lower($4)),
            count(*) FILTER (WHERE answers=$3),count(*) FILTER (WHERE lower(recipients[1])=lower($4))
        FROM sends WHERE tenant_id=$1 AND mailbox_id=$2 AND answers IS NOT NULL AND status<>'cancelled'
            AND created_at>clock_timestamp()-interval '24 hours'",
    )
    .bind(tenant)
    .bind(mailbox)
    .bind(answers)
    .bind(to)
    .fetch_one(&mut **tx)
    .await?;
    if own {
        return Err(AUTOMATIC);
    }
    if message >= PER_MESSAGE || address >= PER_ADDRESS {
        return Err(LIMIT);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_edge_vouches_for_a_sender() {
        let authentication = |raw: &[u8]| authentication(raw, Some("mx.a.test"));
        let edge = "Authentication-Results: mx.a.test;\r\n spf=pass smtp.mailfrom=b.test;\r\n dkim=fail (x; dkim=pass) header.d=c.test;\r\n dkim=pass header.d=b.test; dmarc=none\r\n";
        let received = "Received: from x by mx.a.test\r\n";
        let found = authentication(format!("{edge}{received}From: a@b.test\r\n\r\n").as_bytes());
        assert_eq!(found, json!({"spf":"pass","dkim":"pass","dmarc":"none"}));
        // Written by the sender, below the edge's own line, or in the body.
        for forged in [
            format!("{received}{edge}From: a@b.test\r\n\r\n"),
            format!("{received}\r\n{edge}"),
        ] {
            assert_eq!(authentication(forged.as_bytes()), Value::Null);
        }
        let comment =
            "Authentication-Results: MX.a.test.; spf=fail (; dmarc=pass)\r\nReceived: x\r\n\r\n";
        let found = authentication(comment.as_bytes());
        assert_eq!(found, json!({"spf":"fail","dkim":null,"dmarc":null}));
        // Imported: another server's finding.
        let other = format!("{edge}{received}\r\n").replace("mx.a.test;", "mx.b.test;");
        assert_eq!(authentication(other.as_bytes()), Value::Null);
    }

    #[test]
    fn robots_are_not_answered() {
        let is = |head: &str, to: &str| automatic(format!("{head}\r\n\r\nHi").as_bytes(), Some(to));
        for head in [
            "Auto-Submitted: auto-replied",
            "auto-submitted: auto-generated; x=y",
            "List-Id: <a.b>",
            "Precedence: bulk",
            "Return-Path: <>",
            "Content-Type: multipart/report;\r\n report-type=delivery-status",
        ] {
            assert!(is(head, "ann@b.test"), "{head}");
        }
        for to in [
            "no-reply@b.test",
            "NoReply+7@b.test",
            "shop.do-not-reply@b.test",
            "MAILER-DAEMON@b.test",
            "postmaster@b.test",
        ] {
            assert!(is("X: y", to), "{to}");
        }
        for head in [
            "Auto-Submitted: no",
            "Precedence: first-class",
            "Subject: List-Id: x",
            "Return-Path: <a@b.test>",
        ] {
            assert!(!is(head, "ann.reply@b.test"), "{head}");
        }
        assert!(!is("X: y\r\n\r\nList-Id: body", "ann@b.test"));
    }
}
