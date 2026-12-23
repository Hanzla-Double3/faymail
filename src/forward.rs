//! Auto-forward: whether a received message may go on to another address, and
//! what it looks like there. Only headers change. The body is the original's,
//! byte for byte, so attachments and signed mail stay as they were.
use crate::api::answer::authentication;
use mail_builder::headers::{Header, address::Address, message_id::MessageId, raw::Raw};
use uuid::Uuid;

/// One line for each mailbox that forwarded the message, newest first.
const HOP: &str = "X-FayMail-Forwarded";
const MAX_HOPS: usize = 3;
/// Mail that has passed this many servers is going round in circles.
const MAX_RECEIVED: usize = 50;

/// Never copied: our own replace them, or they no longer hold. X-SES- and
/// Resend- headers steer the provider, so a sender must not be able to set them.
fn dropped(name: &str) -> bool {
    matches!(
        name,
        "from"
            | "sender"
            | "reply-to"
            | "return-path"
            | "message-id"
            | "references"
            | "bcc"
            | "dkim-signature"
            | "domainkey-signature"
            | "authentication-results"
            | "received-spf"
            | "list-unsubscribe"
            | "list-unsubscribe-post"
            | "disposition-notification-to"
            | "return-receipt-to"
            | "x-forwarded-to"
            | "x-original-from"
    ) || ["arc-", "x-ses-", "resend-", "x-resend-"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// A sender may repeat these, but providers refuse mail that does.
fn single(name: &str) -> bool {
    matches!(
        name,
        "to" | "cc"
            | "subject"
            | "date"
            | "in-reply-to"
            | "mime-version"
            | "content-type"
            | "content-transfer-encoding"
    )
}

/// The header fields as they stand, each with its lowercase name and its
/// folded lines, and the body.
fn split(raw: &[u8]) -> (Vec<(String, &[u8])>, &[u8]) {
    let mut fields: Vec<(String, usize, usize)> = vec![];
    let mut at = 0;
    while at < raw.len() {
        let end = raw[at..]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(raw.len(), |n| at + n + 1);
        let line = &raw[at..end];
        if matches!(line, b"\r\n" | b"\n") {
            at = end;
            break;
        }
        if matches!(line[0], b' ' | b'\t') {
            if let Some(last) = fields.last_mut() {
                last.2 = end;
            }
        } else if let Some(colon) = line.iter().position(|b| *b == b':') {
            let name = String::from_utf8_lossy(&line[..colon]);
            fields.push((name.trim().to_ascii_lowercase(), at, end));
        }
        at = end;
    }
    let fields = fields
        .into_iter()
        .map(|(name, from, to)| (name, &raw[from..to]))
        .collect();
    (fields, &raw[at..])
}

fn value(field: &[u8]) -> String {
    let text = String::from_utf8_lossy(field);
    let text = text.split_once(':').map_or("", |p| p.1);
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Why a message stays where it is, or None when it may go on.
///
/// `caught` is set when only the domain's catch-all took it, `sender` is the
/// envelope sender and `edge` the name our mail edge signs its results with.
pub fn refusal(
    raw: &[u8],
    mailbox: Uuid,
    address: &str,
    sender: &str,
    caught: bool,
    edge: Option<&str>,
) -> Option<&'static str> {
    if caught {
        return Some("catch_all");
    }
    let (fields, _) = split(raw);
    let all = |wanted: &str| {
        let wanted = wanted.to_ascii_lowercase();
        fields
            .iter()
            .filter(move |(name, _)| *name == wanted)
            .map(|(_, field)| value(field))
            .collect::<Vec<_>>()
    };
    // A bounce of a forward must not be forwarded: that would never end.
    let report = all("content-type")
        .iter()
        .any(|v| v.to_ascii_lowercase().starts_with("multipart/report"));
    if sender.is_empty() || report || all("return-path").iter().any(|v| v == "<>") {
        return Some("bounce");
    }
    let hops = all(HOP);
    let here = mailbox.to_string();
    if hops.len() >= MAX_HOPS || hops.contains(&here) || all("received").len() > MAX_RECEIVED {
        return Some("loop");
    }
    // Our forwards are from this address, so one that comes back has it too,
    // even when a server on the way removed our header.
    let Some(message) = crate::inbox::parse(raw) else {
        return Some("unreadable");
    };
    let own = message.from().is_some_and(|list| {
        list.mailboxes().any(|a| {
            a.address()
                .is_some_and(|a| a.trim().eq_ignore_ascii_case(address))
        })
    });
    if own || sender.eq_ignore_ascii_case(address) {
        return Some("loop");
    }
    // A spam filter in front of FayMail writes its verdict above the first
    // Received line. Below it, the sender may have written anything.
    let spam = fields
        .iter()
        .take_while(|(name, _)| name != "received")
        .any(|(name, field)| {
            let said = value(field).to_ascii_lowercase();
            matches!(name.as_str(), "x-spam-flag" | "x-spam-status" | "x-spam")
                && said.starts_with("yes")
        });
    if spam {
        return Some("spam");
    }
    let results = authentication(raw, edge);
    if results.is_null() {
        return Some("unchecked");
    }
    let pass = |method: &str| results[method] == "pass";
    let none = results["dmarc"].is_null() || results["dmarc"] == "none";
    if !(pass("dmarc") || (none && (pass("spf") || pass("dkim")))) {
        return Some("not_authenticated");
    }
    None
}

/// The message for a mailbox of the same account: the original, with our mark
/// on top so a chain of forwards can be followed.
pub fn direct(raw: &[u8], mailbox: Uuid) -> Vec<u8> {
    [format!("{HOP}: {mailbox}\r\n").as_bytes(), raw].concat()
}

fn put(out: &mut Vec<u8>, name: &str, header: impl Header) {
    out.extend_from_slice(format!("{name}: ").as_bytes());
    header.write_header(out, name.len() + 2);
}

pub struct Outside<'a> {
    pub mailbox: Uuid,
    /// The forwarding mailbox's address, which becomes the sender.
    pub address: &'a str,
    pub target: &'a str,
    /// Without angle brackets.
    pub message_id: &'a str,
    /// The link that stops this forward.
    pub stop: &'a str,
    /// Provider headers, such as the ones that tie events to the send.
    pub extra: &'a [(&'a str, String)],
}

/// The message for an address outside the account.
pub fn outside(raw: &[u8], to: &Outside) -> Option<Vec<u8>> {
    let message = crate::inbox::parse(raw)?;
    let (fields, body) = split(raw);
    let mut out = Vec::with_capacity(raw.len() + 1024);
    let first = message.from().and_then(|l| l.first());
    let author = first
        .and_then(|a| a.address())
        .unwrap_or_default()
        .trim()
        .to_owned();
    let local = to.address.split('@').next().unwrap_or_default();
    let name = first
        .and_then(|a| a.name())
        .map(|n| {
            n.chars()
                .filter(|c| !c.is_control())
                .take(100)
                .collect::<String>()
        })
        .filter(|n| !n.trim().is_empty())
        .or(Some(author.clone()).filter(|a| !a.is_empty()))
        .map_or(format!("via {local}"), |n| {
            format!("{} via {local}", n.trim())
        });
    put(
        &mut out,
        "From",
        Address::new_address(Some(name.as_str()), to.address),
    );
    // Answers go to whoever the original asked for, or else its author.
    let replies: Vec<String> = message
        .reply_to()
        .or(message.from())
        .map(|l| {
            l.mailboxes()
                .filter_map(|a| a.address())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
        .into_iter()
        .map(str::trim)
        .filter(|a| a.contains('@') && !a.contains(|c: char| c.is_control() || c.is_whitespace()))
        .take(10)
        .map(str::to_owned)
        .collect();
    if !replies.is_empty() {
        let list = replies
            .iter()
            .map(|a| Address::new_address(None::<&str>, a.as_str()));
        put(&mut out, "Reply-To", Address::new_list(list.collect()));
    }
    put(&mut out, "Message-ID", MessageId::new(to.message_id));
    // SES gives the copy another Message-ID, so the original's goes here: the
    // answer then names a message that the original sender knows.
    let mut thread = crate::api::answer::references(raw);
    if let Some(id) = message.message_id().and_then(crate::api::send::message_id) {
        thread.retain(|t| t != id);
        thread.push(id.to_owned());
    }
    if !thread.is_empty() {
        put(&mut out, "References", MessageId::from(thread.as_slice()));
    }
    put(&mut out, HOP, Raw::new(to.mailbox.to_string()));
    put(&mut out, "X-Forwarded-To", Raw::new(to.target));
    if !author.is_empty() && !author.contains(char::is_control) {
        put(&mut out, "X-Original-From", Raw::new(author.as_str()));
    }
    put(
        &mut out,
        "List-Unsubscribe",
        Raw::new(format!("<{}>", to.stop)),
    );
    put(
        &mut out,
        "List-Unsubscribe-Post",
        Raw::new("List-Unsubscribe=One-Click"),
    );
    for (name, value) in to.extra {
        put(&mut out, name, Raw::new(value.as_str()));
    }
    let mut seen: Vec<&str> = vec![];
    for (name, field) in &fields {
        if dropped(name) || (single(name) && seen.contains(&name.as_str())) {
            continue;
        }
        seen.push(name);
        out.extend_from_slice(field);
        if !field.ends_with(b"\n") {
            out.extend_from_slice(b"\r\n");
        }
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EDGE: Option<&str> = Some("mx.a.test");
    const PASS: &str = "Authentication-Results: mx.a.test; spf=pass; dkim=pass; dmarc=pass\r\n";
    const X: &str = "x@a.test";

    fn mail(top: &str, more: &str) -> Vec<u8> {
        format!(
            "{top}Received: from b.test by mx.a.test\r\n{more}From: =?utf-8?q?Ann=C3=A9?= <ann@b.test>\r\nTo: {X}\r\n\
            Subject: Hi\r\nMessage-ID: <orig@b.test>\r\nContent-Type: multipart/signed; boundary=q\r\n\r\n--q\r\n\r\n.body \t\r\n--q--\r\n"
        )
        .into_bytes()
    }

    #[test]
    fn what_stays() {
        let me = Uuid::new_v4();
        let check = |raw: &[u8]| refusal(raw, me, X, "ann@b.test", false, EDGE);
        assert_eq!(check(&mail(PASS, "")), None);
        let results = |r: &str| mail(&format!("Authentication-Results: mx.a.test; {r}\r\n"), "");
        assert_eq!(check(&results("spf=pass; dmarc=none")), None);
        for bad in [
            "spf=pass; dkim=pass; dmarc=fail",
            "spf=fail; dkim=none; dmarc=none",
        ] {
            assert_eq!(check(&results(bad)), Some("not_authenticated"));
        }
        // Results that our edge did not write, or below its Received line.
        assert_eq!(check(&mail("", PASS)), Some("unchecked"));
        assert_eq!(
            refusal(&mail(PASS, ""), me, X, "ann@b.test", true, EDGE),
            Some("catch_all")
        );
        assert_eq!(
            refusal(&mail(PASS, ""), me, X, "", false, EDGE),
            Some("bounce")
        );
        let spam = format!("X-Spam-Flag: YES\r\n{PASS}");
        assert_eq!(check(&mail(&spam, "")), Some("spam"));
        assert_eq!(check(&mail(PASS, "X-Spam-Flag: YES\r\n")), None);
        assert!(check(b"").is_some());
    }

    #[test]
    fn loops_end() {
        let me = Uuid::new_v4();
        let check = |raw: &[u8]| refusal(raw, me, X, "ann@b.test", false, EDGE);
        let hop = |id: Uuid| format!("{HOP}: {id}\r\n");
        assert_eq!(check(&mail(PASS, &hop(Uuid::new_v4()))), None);
        assert_eq!(check(&mail(PASS, &hop(me))), Some("loop"));
        assert_eq!(
            check(&mail(PASS, &hop(Uuid::new_v4()).repeat(3))),
            Some("loop")
        );
        // x to outside to x, where the server outside removed our header.
        let sent = outside(&mail(PASS, ""), &to(me)).unwrap();
        let text = String::from_utf8(sent).unwrap();
        let bare: String = text
            .split_inclusive("\r\n")
            .filter(|l| !l.starts_with(HOP))
            .collect();
        assert!(!bare.contains(HOP));
        let back = format!("{PASS}Received: from y.test by mx.a.test\r\n{bare}");
        assert_eq!(check(back.as_bytes()), Some("loop"));
    }

    fn to(mailbox: Uuid) -> Outside<'static> {
        Outside {
            mailbox,
            address: X,
            target: "y@c.test",
            message_id: "new@a.test",
            stop: "https://mail.test/f/abc",
            extra: &[],
        }
    }

    #[test]
    fn only_headers_change() {
        let steering = "X-SES-CONFIGURATION-SET: theirs\r\nx-ses-tenant: other\r\nResend-Idempotency-Key: k\r\n\
            Bcc: z@d.test\r\nDKIM-Signature: v=1;\r\n b=abc\r\nList-Unsubscribe: <https://news.test>\r\nSubject: Second\r\n\
            References: <first@b.test>\r\n";
        let raw = mail(PASS, steering);
        let out = outside(&raw, &to(Uuid::new_v4())).unwrap();
        let body = |r: &[u8]| split(r).1.to_vec();
        assert_eq!(body(&out), body(&raw));
        assert!(body(&out).starts_with(b"--q\r\n"));
        let message = crate::inbox::parse(&out).unwrap();
        let from = message.from().unwrap().first().unwrap();
        assert_eq!((from.name(), from.address()), (Some("Anné via x"), Some(X)));
        let reply = message.reply_to().unwrap().first().unwrap();
        assert_eq!(reply.address(), Some("ann@b.test"));
        let (fields, _) = split(&out);
        let count = |n: &str| fields.iter().filter(|(name, _)| name == n).count();
        for gone in [
            "x-ses-configuration-set",
            "x-ses-tenant",
            "resend-idempotency-key",
            "bcc",
            "dkim-signature",
            "authentication-results",
        ] {
            assert_eq!(count(gone), 0, "{gone}");
        }
        for one in [
            "from",
            "subject",
            "message-id",
            "references",
            "list-unsubscribe",
            "content-type",
        ] {
            assert_eq!(count(one), 1, "{one}");
        }
        let field = |n: &str| value(fields.iter().find(|(name, _)| name == n).unwrap().1);
        assert_eq!(field("references"), "<first@b.test> <orig@b.test>");
        assert_eq!(field("list-unsubscribe"), "<https://mail.test/f/abc>");
        assert_eq!(field("x-original-from"), "ann@b.test");
    }

    #[test]
    fn names_cannot_add_headers() {
        let raw = b"From: \"a\r\n Bcc: v@d.test\" <e@b.test>\r\nSubject: s\r\n\r\nb".to_vec();
        let out = outside(&raw, &to(Uuid::new_v4())).unwrap();
        let (fields, body) = split(&out);
        assert!(fields.iter().all(|(n, _)| n != "bcc"));
        assert_eq!(body, b"b");
    }

    #[test]
    fn direct_keeps_the_original() {
        let raw = mail(PASS, "");
        let out = direct(&raw, Uuid::nil());
        assert!(out.ends_with(&raw) && out.starts_with(HOP.as_bytes()));
        // The edge's results still count for the next mailbox.
        assert_eq!(
            refusal(&out, Uuid::new_v4(), "y@a.test", "ann@b.test", false, EDGE),
            None
        );
    }
}
