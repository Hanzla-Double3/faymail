//! Messages sent from a mail app that fail come back the way they would from
//! any mail server: as a short notice in the sender's own inbox. The database
//! queues one row per address in the same transaction that records the failure.
use super::Shared;
use crate::db::begin;
use anyhow::Result;
use mail_builder::{MessageBuilder, headers::text::Text};
use std::{env, sync::Arc, time::Duration};
use uuid::Uuid;

struct Notice {
    mailbox: Uuid,
    address: String,
    message_id: Option<String>,
    sent: String,
    created: i64,
    error: Option<String>,
    lines: Vec<(String, String)>,
}

/// The notice for one send. The same failures always give the same bytes, so
/// storing it twice keeps one copy.
fn compose(host: &str, send: Uuid, n: &Notice) -> Vec<u8> {
    let mut body = format!(
        "Your message sent on {} was not delivered to:\r\n\r\n",
        n.sent
    );
    for (recipient, kind) in &n.lines {
        let why = match kind.as_str() {
            "bounced" => "the receiving server refused it.".to_string(),
            _ => match n.error.as_deref() {
                Some(code) => format!("it could not be sent ({code})."),
                None => "it could not be sent.".to_string(),
            },
        };
        body.push_str(&format!("    {recipient}: {why}\r\n"));
    }
    body.push_str(
        "\r\nCheck the address and send the message again. Other recipients are not affected.\r\n",
    );
    let daemon = format!("mailer-daemon@{host}");
    let mut msg = MessageBuilder::new()
        .from(("Mail Delivery", daemon.as_str()))
        .to(n.address.as_str())
        .subject("Not delivered")
        .message_id(format!("{send}.{}.notice@{host}", n.created))
        .date(n.created)
        .header("Auto-Submitted", Text::new("auto-replied"))
        .text_body(body);
    if let Some(id) = n
        .message_id
        .as_deref()
        .map(|m| m.trim_start_matches('<').trim_end_matches('>'))
    {
        msg = msg.in_reply_to(id.to_string()).references(id.to_string());
    }
    msg.write_to_vec().unwrap_or_default()
}

async fn deliver(
    shared: &Shared,
    host: &str,
    recovery: i64,
    tenant: Uuid,
    send: Uuid,
) -> Result<()> {
    // No transaction stays open while the notice is stored. Two workers may
    // store the same notice, and the inbox keeps one copy.
    let mut tx = begin(&shared.pool, tenant).await?;
    let lines: Vec<(String, String)> = sqlx::query_as(
        "SELECT recipient,kind FROM send_notices WHERE tenant_id=$1 AND send_id=$2 ORDER BY recipient",
    )
    .bind(tenant)
    .bind(send)
    .fetch_all(&mut *tx)
    .await?;
    if lines.is_empty() {
        return Ok(());
    }
    let (mailbox, address, message_id, sent, created, error): (
        Uuid,
        String,
        Option<String>,
        String,
        i64,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT s.mailbox_id,m.address,
                -- The app's own Message-ID threads the notice under its copy in Sent.
                CASE WHEN s.idempotency_key LIKE 'smtp:%' AND s.idempotency_key NOT LIKE 'smtp:sha256:%'
                    THEN '<'||substr(s.idempotency_key,6)||'>' ELSE s.message_id END,
                to_char(s.created_at AT TIME ZONE 'UTC','DD Mon YYYY \"at\" HH24:MI \"UTC\"'),
                floor(extract(epoch FROM max(n.created_at)))::bigint,s.error
            FROM sends s JOIN mailboxes m USING (tenant_id,mailbox_id)
                JOIN send_notices n USING (tenant_id,send_id)
            WHERE s.tenant_id=$1 AND s.send_id=$2
            GROUP BY s.mailbox_id,m.address,s.idempotency_key,s.message_id,s.created_at,s.error",
    )
    .bind(tenant)
    .bind(send)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    let notice = Notice {
        mailbox,
        address,
        message_id,
        sent,
        created,
        error,
        lines,
    };
    let raw = compose(host, send, &notice);
    let reply = crate::inbox::keep(
        &shared.pool,
        &shared.store,
        recovery,
        tenant,
        notice.mailbox,
        "",
        &raw,
        None,
    )
    .await?;
    if !reply.starts_with('2') {
        eprintln!("Notice for send {send} deferred");
        return Ok(());
    }
    let recipients: Vec<&str> = notice.lines.iter().map(|(r, _)| r.as_str()).collect();
    // A row added after the read waits for its own notice.
    let mut tx = begin(&shared.pool, tenant).await?;
    sqlx::query(
        "DELETE FROM send_notices WHERE tenant_id=$1 AND send_id=$2 AND recipient=ANY($3)
        AND floor(extract(epoch FROM created_at))::bigint<=$4",
    )
    .bind(tenant)
    .bind(send)
    .bind(&recipients)
    .bind(notice.created)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn run(shared: Arc<Shared>, host: Arc<str>) {
    let recovery = env::var("FAY_RECOVERY_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|v: &i64| *v >= 0)
        .unwrap_or(67_108_864);
    loop {
        let pending: Result<Vec<(Uuid, Uuid)>, _> =
            sqlx::query_as("SELECT * FROM fay_pending_notices()")
                .fetch_all(&shared.pool)
                .await;
        match pending {
            Ok(pending) => {
                for (tenant, send) in pending {
                    if let Err(e) = deliver(&shared, &host, recovery, tenant, send).await {
                        eprintln!("Notice for send {send} failed: {e}");
                    }
                }
            }
            Err(e) => eprintln!("Cannot read notices: {e}"),
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notice_reads_and_repeats() {
        let n = Notice {
            mailbox: Uuid::nil(),
            address: "ann@one.test".into(),
            message_id: Some("<abc@app.test>".into()),
            sent: "20 Dec 2026 at 10:00 UTC".into(),
            created: 1_700_000_000,
            error: Some("relay_rejected".into()),
            lines: vec![
                ("bob@two.test".into(), "bounced".into()),
                ("cat@three.test".into(), "failed".into()),
            ],
        };
        let raw = compose("mail.example.test", Uuid::nil(), &n);
        assert_eq!(raw, compose("mail.example.test", Uuid::nil(), &n));
        let msg = crate::inbox::parse(&raw).unwrap();
        assert_eq!(msg.subject(), Some("Not delivered"));
        assert_eq!(
            msg.in_reply_to().and_then(|l| l.get(0)),
            Some("abc@app.test")
        );
        let text = msg.body_text(0).unwrap();
        assert!(text.contains("bob@two.test: the receiving server refused it."));
        assert!(text.contains("cat@three.test: it could not be sent (relay_rejected)."));
    }
}
