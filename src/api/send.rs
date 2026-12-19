use super::*;
use crate::outbound::Content;
use axum::{
    body::to_bytes,
    extract::{Query, Request},
};
use std::{collections::BTreeSet, time::Duration};

const MAX_REQUEST: usize = 3 * 1024 * 1024;
const MAX_CONTENT: usize = 1024 * 1024;
const SUPPRESSED: Error = Error(StatusCode::UNPROCESSABLE_ENTITY, "recipient_suppressed");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    to: Vec<String>,
    subject: String,
    text: Option<String>,
    html: Option<String>,
}

/// RFC 5321 dot-atom only. The local part keeps its case.
fn recipient(value: &str) -> Option<String> {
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

impl Message {
    fn validate(self) -> Result<(Vec<String>, Content), Error> {
        if !(1..=50).contains(&self.to.len()) {
            return Err(INVALID);
        }
        let to: Vec<String> = self
            .to
            .iter()
            .map(|addr| recipient(addr))
            .collect::<Option<_>>()
            .ok_or(INVALID)?;
        let distinct: BTreeSet<_> = to.iter().map(|a| a.to_ascii_lowercase()).collect();
        let bodies = [self.text.as_deref(), self.html.as_deref()];
        let size: usize = bodies.iter().flatten().map(|s| s.len()).sum();
        if distinct.len() != to.len()
            || self.subject.trim().is_empty()
            || self.subject.len() > 998
            || self.subject.chars().any(char::is_control)
            || size == 0
            || bodies.iter().flatten().any(|s| s.contains('\0'))
        {
            return Err(INVALID);
        }
        if size > MAX_CONTENT {
            return Err(Error(StatusCode::PAYLOAD_TOO_LARGE, "content_too_large"));
        }
        let content = Content {
            subject: self.subject,
            text: self.text,
            html: self.html,
        };
        Ok((to, content))
    }
}

impl Grant {
    fn outbox(&self) -> Result<Uuid, Error> {
        let id = self.mailbox.ok_or(DENIED)?;
        self.require(id, "mail:send")?;
        Ok(id)
    }
}

type Accepted = Result<(StatusCode, Json<Value>), Error>;

pub(super) async fn submit(State(app): State<App>, request: Request) -> Accepted {
    let (mut parts, body) = request.into_parts();
    // Check the key, then release it. A slow upload must not hold a transaction.
    let grant = Grant::from_request_parts(&mut parts, &app).await?;
    grant.outbox()?;
    grant.tx.commit().await?;
    let key = parts
        .headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .filter(|v| (1..=255).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or(Error(StatusCode::BAD_REQUEST, "idempotency_key_required"))?
        .to_owned();
    let bytes = tokio::time::timeout(Duration::from_secs(30), to_bytes(body, MAX_REQUEST))
        .await
        .map_err(|_| Error(StatusCode::REQUEST_TIMEOUT, "request_timeout"))?
        .map_err(|_| Error(StatusCode::PAYLOAD_TOO_LARGE, "content_too_large"))?;
    let message: Message = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
    let (to, content) = message.validate()?;
    // Struct serialization fixes field order, so formatting does not matter.
    let canonical = serde_json::to_vec(&(&to, &content)).map_err(|_| INVALID)?;
    let digest = Sha256::digest(&canonical).to_vec();

    // The key may have been revoked during the upload.
    let mut g = Grant::from_request_parts(&mut parts, &app).await?;
    let mailbox = g.outbox()?;
    let spent: i32 = sqlx::query_scalar(
        "SELECT CASE WHEN sent_on=(clock_timestamp() AT TIME ZONE 'UTC')::date THEN sent_recipients ELSE 0 END
        FROM tenants WHERE tenant_id=$1 FOR UPDATE",
    )
    .bind(g.tenant)
    .fetch_one(&mut *g.tx)
    .await?;
    let earlier: Option<(Uuid, String, Vec<u8>)> = sqlx::query_as(
        "SELECT send_id,status,request_digest FROM sends
        WHERE tenant_id=$1 AND mailbox_id=$2 AND idempotency_key=$3",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .bind(&key)
    .fetch_optional(&mut *g.tx)
    .await?;
    if let Some((id, status, original)) = earlier {
        if original != digest {
            return Err(Error(StatusCode::CONFLICT, "idempotency_key_reused"));
        }
        let result = g.finish(json!({"id":id,"status":status})).await?;
        return Ok((StatusCode::ACCEPTED, result));
    }
    let (relay, blocked, limit): (bool, bool, i32) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM relay_settings WHERE tenant_id=$1),
        EXISTS(SELECT 1 FROM suppressions WHERE tenant_id=$1
            AND address IN (SELECT lower(r) FROM unnest($2::text[]) r)),
        daily_recipients FROM tenants WHERE tenant_id=$1",
    )
    .bind(g.tenant)
    .bind(&to)
    .fetch_one(&mut *g.tx)
    .await?;
    if !relay {
        return Err(Error(StatusCode::CONFLICT, "relay_not_configured"));
    }
    if blocked {
        return Err(SUPPRESSED);
    }
    if spent as usize + to.len() > limit as usize {
        return Err(Error(
            StatusCode::TOO_MANY_REQUESTS,
            "daily_recipient_limit",
        ));
    }
    sqlx::query(
        "UPDATE tenants SET sent_on=(clock_timestamp() AT TIME ZONE 'UTC')::date,sent_recipients=$2 WHERE tenant_id=$1",
    )
    .bind(g.tenant)
    .bind(spent + to.len() as i32)
    .execute(&mut *g.tx)
    .await?;
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO sends(tenant_id,mailbox_id,key_id,idempotency_key,request_digest,recipients,content)
        VALUES($1,$2,$3,$4,$5,$6,$7) RETURNING send_id",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .bind(g.key)
    .bind(&key)
    .bind(&digest)
    .bind(&to)
    .bind(sqlx::types::Json(&content))
    .fetch_one(&mut *g.tx)
    .await?;
    let result = g.finish(json!({"id":id,"status":"queued"})).await?;
    Ok((StatusCode::ACCEPTED, result))
}

pub(super) async fn status(mut g: Grant, Path(id): Path<Uuid>) -> Reply {
    let mailbox = g.outbox()?;
    let value: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object('id',send_id,'status',status,'error',error,'smtp_code',smtp_code,
        'attempts',attempts,'created_at',created_at,'updated_at',updated_at,
        'next_attempt_at',CASE WHEN status='queued' THEN next_attempt_at END,
        'recipients',(SELECT jsonb_agg(jsonb_build_object('address',r.address,'delivery',e.kind,'updated_at',e.occurred_at) ORDER BY r.n)
            FROM unnest(s.recipients) WITH ORDINALITY r(address,n)
            LEFT JOIN LATERAL (SELECT kind,occurred_at FROM send_events v WHERE v.tenant_id=s.tenant_id
                AND v.send_id=s.send_id AND v.recipient=r.address ORDER BY occurred_at DESC LIMIT 1) e ON true))
        FROM sends s WHERE tenant_id=$1 AND mailbox_id=$2 AND send_id=$3",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .bind(id)
    .fetch_one(&mut *g.tx)
    .await?;
    g.finish(value).await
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
        "SELECT jsonb_build_object('id',send_id,'status',status,'error',error,'recipients',recipients,
        'subject',content->'subject','created_at',created_at,'updated_at',updated_at)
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
}
