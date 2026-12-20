//! Notification settings, Web Push subscriptions and delivery history.
use super::{admin::Admin, *};
use crate::{notify, push, secrets};
use axum::extract::Query;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

const MAX_SUBSCRIPTIONS: i64 = 20;
const UNCONFIGURED: Error = Error(StatusCode::CONFLICT, "push_not_configured");

#[derive(Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase", deny_unknown_fields)]
pub(super) enum Settings {
    Off {},
    Push {},
    Webhook {
        url: String,
        #[serde(default)]
        rotate_secret: bool,
        /// Announce changes to sends too. Omitted keeps the current choice.
        send_events: Option<bool>,
    },
}

pub(super) async fn configure(
    Admin(mut g): Admin,
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(req): Json<Settings>,
) -> Reply {
    // Serializes setting changes with each other and with incoming mail.
    sqlx::query("SELECT 1 FROM mailboxes WHERE tenant_id=$1 AND mailbox_id=$2 FOR UPDATE")
        .bind(g.tenant)
        .bind(id)
        .fetch_one(&mut *g.tx)
        .await?;
    let mut send_events = false;
    let (mode, mut secret) = (
        match req {
            Settings::Off {} => "off",
            Settings::Push {} => "push",
            Settings::Webhook { .. } => "webhook",
        },
        None,
    );
    match req {
        Settings::Push {} if app.vapid.is_none() => return Err(UNCONFIGURED),
        Settings::Webhook {
            url,
            rotate_secret,
            send_events: wanted,
        } => {
            let url = app
                .guard
                .parse(&url)
                .ok_or(Error(StatusCode::BAD_REQUEST, "webhook_url_not_allowed"))?;
            let same: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM webhook_endpoints WHERE tenant_id=$1 AND mailbox_id=$2 AND url=$3)",
            )
            .bind(g.tenant)
            .bind(id)
            .bind(url.as_str())
            .fetch_one(&mut *g.tx)
            .await?;
            // A new URL gets a new secret, so its previous owner cannot sign events.
            if !same || rotate_secret {
                let value = format!("fmwh_{}", hex::encode(rand::random::<[u8; 32]>()));
                let context = notify::context(g.tenant, id);
                let sealed =
                    secrets::seal(&app.master, &context, value.as_bytes()).map_err(|_| SEALING)?;
                sqlx::query(
                    "INSERT INTO webhook_endpoints(tenant_id,mailbox_id,url,encrypted_secret) VALUES($1,$2,$3,$4)
                    ON CONFLICT(tenant_id,mailbox_id) DO UPDATE SET url=$3,encrypted_secret=$4,
                    version=gen_random_uuid(),updated_at=clock_timestamp()",
                )
                .bind(g.tenant)
                .bind(id)
                .bind(url.as_str())
                .bind(sealed)
                .execute(&mut *g.tx)
                .await?;
                secret = Some(value);
            }
            send_events = sqlx::query_scalar(
                "UPDATE webhook_endpoints SET send_events=coalesce($3,send_events)
                WHERE tenant_id=$1 AND mailbox_id=$2 RETURNING send_events",
            )
            .bind(g.tenant)
            .bind(id)
            .bind(wanted)
            .fetch_one(&mut *g.tx)
            .await?;
        }
        _ => (),
    }
    if mode != "webhook" {
        sqlx::query("DELETE FROM webhook_endpoints WHERE tenant_id=$1 AND mailbox_id=$2")
            .bind(g.tenant)
            .bind(id)
            .execute(&mut *g.tx)
            .await?;
    }
    sqlx::query("UPDATE mailboxes SET notify_mode=$3 WHERE tenant_id=$1 AND mailbox_id=$2")
        .bind(g.tenant)
        .bind(id)
        .bind(mode)
        .execute(&mut *g.tx)
        .await?;
    sqlx::query(
        "UPDATE notification_jobs j SET status='cancelled',error='destination_revoked',updated_at=clock_timestamp()
        WHERE tenant_id=$1 AND mailbox_id=$2 AND status='queued' AND (kind<>$3 OR (kind='webhook' AND NOT EXISTS(
            SELECT 1 FROM webhook_endpoints w WHERE w.tenant_id=j.tenant_id AND w.version=j.destination
                AND (j.send_id IS NULL OR w.send_events))))",
    )
    .bind(g.tenant)
    .bind(id)
    .bind(mode)
    .execute(&mut *g.tx)
    .await?;
    let value =
        json!({"mailbox_id":id,"mode":mode,"send_events":send_events,"signing_secret":secret});
    g.change(
        &format!("mailbox.notifications.{mode}"),
        id.to_string(),
        value,
    )
    .await
}

impl Grant {
    fn device(&self) -> Result<Uuid, Error> {
        let id = self.mailbox.ok_or(DENIED)?;
        self.require(id, "push:register")?;
        Ok(id)
    }
}

pub(super) async fn push_key(g: Grant, State(app): State<App>) -> Reply {
    g.device()?;
    let key = app
        .vapid
        .as_ref()
        .as_ref()
        .ok_or(UNCONFIGURED)?
        .public_key();
    g.finish(json!({"public_key":key})).await
}

// The shape of PushSubscription.toJSON() in browsers.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Subscription {
    endpoint: String,
    #[serde(rename = "expirationTime")]
    _expiration: Option<f64>,
    keys: Keys,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Keys {
    p256dh: String,
    auth: String,
}

pub(super) async fn subscribe(
    mut g: Grant,
    State(app): State<App>,
    Json(req): Json<Subscription>,
) -> Reply {
    let mailbox = g.device()?;
    if app.vapid.is_none() {
        return Err(UNCONFIGURED);
    }
    let decode = |s: &str| URL_SAFE_NO_PAD.decode(s.trim_end_matches('=')).ok();
    let endpoint = app.guard.parse(&req.endpoint).ok_or(INVALID)?;
    let p256dh = decode(&req.keys.p256dh)
        .filter(|k| push::valid_key(k))
        .ok_or(INVALID)?;
    let auth = decode(&req.keys.auth)
        .filter(|k| k.len() == 16)
        .ok_or(INVALID)?;
    let mode: String = sqlx::query_scalar(
        "SELECT notify_mode FROM mailboxes WHERE tenant_id=$1 AND mailbox_id=$2 FOR UPDATE",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .fetch_one(&mut *g.tx)
    .await?;
    // Subscriptions of dead keys never receive anything. Do not let them fill the limit.
    sqlx::query(
        "DELETE FROM push_subscriptions s USING api_keys k WHERE s.tenant_id=$1 AND s.mailbox_id=$2
        AND k.tenant_id=s.tenant_id AND k.key_id=s.key_id
        AND (k.revoked_at IS NOT NULL OR k.expires_at<=clock_timestamp())",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .execute(&mut *g.tx)
    .await?;
    let others: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM push_subscriptions WHERE tenant_id=$1 AND mailbox_id=$2 AND endpoint<>$3",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .bind(endpoint.as_str())
    .fetch_one(&mut *g.tx)
    .await?;
    if others >= MAX_SUBSCRIPTIONS {
        return Err(Error(StatusCode::CONFLICT, "subscription_limit"));
    }
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO push_subscriptions(tenant_id,mailbox_id,key_id,endpoint,p256dh,auth) VALUES($1,$2,$3,$4,$5,$6)
        ON CONFLICT(tenant_id,mailbox_id,endpoint) DO UPDATE SET key_id=$3,p256dh=$5,auth=$6,updated_at=clock_timestamp()
        RETURNING subscription_id",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .bind(g.key)
    .bind(endpoint.as_str())
    .bind(p256dh)
    .bind(auth)
    .fetch_one(&mut *g.tx)
    .await?;
    // The mode tells a client whether an admin has switched push on.
    g.finish(json!({"subscription_id":id,"mode":mode})).await
}

pub(super) async fn unsubscribe(mut g: Grant, Path(id): Path<Uuid>) -> Reply {
    let mailbox = g.device()?;
    sqlx::query(
        "DELETE FROM push_subscriptions WHERE tenant_id=$1 AND mailbox_id=$2 AND subscription_id=$3 AND key_id=$4
        RETURNING subscription_id",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .bind(id)
    .bind(g.key)
    .fetch_one(&mut *g.tx)
    .await?;
    sqlx::query(
        "UPDATE notification_jobs SET status='cancelled',error='destination_revoked',updated_at=clock_timestamp()
        WHERE tenant_id=$1 AND mailbox_id=$2 AND destination=$3 AND status='queued'",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .bind(id)
    .execute(&mut *g.tx)
    .await?;
    g.finish(json!({"revoked":true})).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct History {
    before: Option<Uuid>,
    status: Option<String>,
}

pub(super) async fn history(Admin(mut g): Admin, Query(q): Query<History>) -> Reply {
    let mut rows: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('id',job_id,'mailbox_id',mailbox_id,'email_id',email_id::text,'send_id',send_id,
        'event_id',event_id,'kind',kind,'status',status,'error',error,'http_status',http_status,
        'attempts',attempts,'created_at',created_at,'updated_at',updated_at,
        'next_attempt_at',CASE WHEN status='queued' THEN next_attempt_at END)
        FROM notification_jobs WHERE tenant_id=$1 AND ($3::text IS NULL OR status=$3)
        AND ($2::uuid IS NULL OR (created_at,job_id)<(SELECT created_at,job_id FROM notification_jobs
            WHERE tenant_id=$1 AND job_id=$2))
        ORDER BY created_at DESC,job_id DESC LIMIT 51",
    )
    .bind(g.tenant)
    .bind(q.before)
    .bind(q.status)
    .fetch_all(&mut *g.tx)
    .await?;
    let more = rows.len() > 50;
    rows.truncate(50);
    g.finish(json!({"notifications":rows,"has_more":more}))
        .await
}

/// Queue a finished job again. A webhook job goes to the endpoint saved now.
pub(super) async fn replay(Admin(mut g): Admin, Path(id): Path<Uuid>) -> Reply {
    let (kind, status, mailbox): (String, String, Uuid) = sqlx::query_as(
        "SELECT kind,status,mailbox_id FROM notification_jobs WHERE tenant_id=$1 AND job_id=$2",
    )
    .bind(g.tenant)
    .bind(id)
    .fetch_one(&mut *g.tx)
    .await?;
    if !matches!(&*status, "exhausted" | "cancelled") {
        return Err(Error(StatusCode::CONFLICT, "notification_not_replayable"));
    }
    let changed = sqlx::query(
        "UPDATE notification_jobs j SET status='queued',error=NULL,http_status=NULL,attempts=0,
        next_attempt_at=clock_timestamp(),expires_at=clock_timestamp()+interval '24 hours',updated_at=clock_timestamp(),
        destination=CASE WHEN kind='push' THEN destination ELSE
            (SELECT version FROM webhook_endpoints w WHERE w.tenant_id=$1 AND w.mailbox_id=$3) END
        WHERE tenant_id=$1 AND job_id=$2 AND status IN ('exhausted','cancelled')
        AND EXISTS(SELECT 1 FROM mailboxes m WHERE m.tenant_id=$1 AND m.mailbox_id=$3 AND m.notify_mode=$4 AND m.active)
        AND (kind='webhook' OR EXISTS(SELECT 1 FROM push_subscriptions s WHERE s.tenant_id=$1
            AND s.subscription_id=j.destination))",
    )
    .bind(g.tenant)
    .bind(id)
    .bind(mailbox)
    .bind(&kind)
    .execute(&mut *g.tx)
    .await?
    .rows_affected();
    if changed != 1 {
        return Err(Error(StatusCode::CONFLICT, "destination_revoked"));
    }
    let value = json!({"id":id,"status":"queued"});
    g.change("notification.replayed", id.to_string(), value)
        .await
}
