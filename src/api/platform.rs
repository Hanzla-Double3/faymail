//! The platform console for the operator: plans, limits, trials and sign-up
//! settings. Platform keys come from `faymail platform-key` and reach no mail.
//! The API role touches the platform tables only through SECURITY DEFINER
//! functions.
use super::*;
use axum::extract::Query;
use axum::http::HeaderMap;

pub(super) const SESSION_PREFIX: &str = "fps_";
const KEY_PREFIX: &str = "fp_";

fn digest(token: &str, prefix: &str) -> Result<Vec<u8>, Error> {
    let secret = token.strip_prefix(prefix).ok_or(UNAUTHORIZED)?;
    if secret.len() != 64 || !secret.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(UNAUTHORIZED);
    }
    Ok(Sha256::digest(token.as_bytes()).to_vec())
}

/// The platform key behind a key token (`session` None) or a session token.
pub(super) async fn check(
    pool: &PgPool,
    session: Option<Uuid>,
    token: &str,
) -> Result<Uuid, Error> {
    let prefix = if session.is_some() {
        SESSION_PREFIX
    } else {
        KEY_PREFIX
    };
    let digest = digest(token, prefix)?;
    let key: Option<Uuid> = sqlx::query_scalar("SELECT fay_platform_auth($1,$2)")
        .bind(session)
        .bind(digest)
        .fetch_one(pool)
        .await?;
    key.ok_or(UNAUTHORIZED)
}

pub(super) fn describe(key: Uuid) -> Value {
    json!({"key_id":key,"scope":"platform","tenant":"Platform","tenant_id":null,"mailbox_id":null,"address":null,"push_register":false})
}

pub(super) async fn end(pool: &PgPool, token: &str) -> Result<(), Error> {
    if let Ok(digest) = digest(token, SESSION_PREFIX) {
        sqlx::query("SELECT fay_platform_session(NULL,$1,false)")
            .bind(digest)
            .execute(pool)
            .await?;
    }
    Ok(())
}

/// A request made with a platform key, or with a session for one.
pub(super) struct Platform {
    pub(super) key: Uuid,
}

impl FromRequestParts<App> for Platform {
    type Rejection = Error;
    async fn from_request_parts(parts: &mut Parts, state: &App) -> Result<Self, Error> {
        if let Some(value) = parts.headers.get(header::AUTHORIZATION) {
            let token = value
                .to_str()
                .ok()
                .and_then(|v| v.strip_prefix("Bearer "))
                .ok_or(UNAUTHORIZED)?;
            let key = check(&state.pool, None, token).await?;
            return Ok(Self { key });
        }
        let (key, token) = session::selected(&parts.headers).ok_or(UNAUTHORIZED)?;
        Ok(Self {
            key: check(&state.pool, Some(key), token).await?,
        })
    }
}

/// Swaps a platform key for a dashboard session, like `POST /v1/session`.
pub(super) async fn open(
    State(app): State<App>,
    headers: HeaderMap,
    p: Platform,
) -> Result<impl IntoResponse, Error> {
    if !headers.contains_key(header::AUTHORIZATION) {
        return Err(UNAUTHORIZED);
    }
    if !app.site.key_signin {
        return Err(session::KEY_SIGNIN_OFF);
    }
    let token = format!(
        "{SESSION_PREFIX}{}",
        hex::encode(rand::random::<[u8; 32]>())
    );
    sqlx::query("SELECT fay_platform_session($1,$2,true)")
        .bind(p.key)
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .execute(&app.pool)
        .await?;
    Ok((
        [session::cookie(p.key, &token, 12 * 3600)],
        Json(describe(p.key)),
    ))
}

pub(super) async fn close(
    State(app): State<App>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, Error> {
    let (key, token) = session::selected(&headers).ok_or(UNAUTHORIZED)?;
    end(&app.pool, token).await?;
    Ok(([session::cookie(key, "", 0)], Json(json!({"ended":true}))))
}

pub(super) async fn settings(State(app): State<App>, _: Platform) -> Reply {
    let value: Value = sqlx::query_scalar("SELECT fay_platform_settings()")
        .fetch_one(&app.pool)
        .await?;
    Ok(Json(value))
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    #[serde(skip_serializing_if = "Option::is_none")]
    signups_open: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trial_days: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trial_quota_bytes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trial_daily_recipients: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trial_mailboxes: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trial_domains: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    free_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    free_quota_bytes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    free_daily_recipients: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    free_mailboxes: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    free_domains: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    send_only_addresses: Option<i32>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    trial_monthly_recipients: Option<Option<i32>>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    free_monthly_recipients: Option<Option<i32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plans: Option<Vec<PlanCard>>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    plans_note: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    legal_links: Option<Vec<Link>>,
    /// Days a paused account can still read its mail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pause_grace_days: Option<i32>,
    /// Where the dashboard's Upgrade button leads, with ?tenant=ID added.
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    upgrade_url: Option<Option<String>>,
    /// Days after pausing that an unpaid trial account is deleted. Null keeps it.
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    delete_paused_days: Option<Option<i32>>,
    /// Hold sending when hard bounces in the last 7 days pass this percentage
    /// of recipients. Null turns the check off.
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    hold_bounce_percent: Option<Option<f64>>,
    /// The same for spam complaints.
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    hold_complaint_percent: Option<Option<f64>>,
    /// Recipients in the window before either check applies.
    #[serde(skip_serializing_if = "Option::is_none")]
    hold_min_recipients: Option<i32>,
    /// Complaints needed before the complaint check applies.
    #[serde(skip_serializing_if = "Option::is_none")]
    hold_min_complaints: Option<i32>,
    /// Days that a new account's daily limit ramps up. Null turns the ramp off.
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    ramp_days: Option<Option<i32>>,
    /// The first week's daily limit during the ramp. It doubles each week.
    #[serde(skip_serializing_if = "Option::is_none")]
    ramp_daily_recipients: Option<i32>,
    /// Where automatic holds are reported.
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    alert_email: Option<Option<String>>,
    /// Budget packs: off until the operator turns them on.
    #[serde(skip_serializing_if = "Option::is_none")]
    packs_enabled: Option<bool>,
    /// Imports from other providers: off until the operator turns them on.
    #[serde(skip_serializing_if = "Option::is_none")]
    imports_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pack_recipients: Option<i32>,
    /// A price label only. FayMail does not charge.
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pack_recipients_price: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pack_storage_bytes: Option<i64>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pack_storage_price: Option<Option<String>>,
    /// "owner" or "admin": who in an account may turn packs on.
    #[serde(skip_serializing_if = "Option::is_none")]
    packs_role: Option<String>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    packs_note: Option<Option<String>>,
}

/// A plan as the product page shows it. Display text only: FayMail does not
/// charge, and limits are set per tenant.
#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PlanCard {
    name: String,
    price: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    period: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    #[serde(default)]
    features: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    button: Option<String>,
    /// Where the button leads. Without one it leads to the sign-up form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(default)]
    highlight: bool,
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Link {
    label: String,
    url: String,
}

fn text(value: &str, max: usize) -> bool {
    let value = value.trim();
    !value.is_empty() && value.chars().count() <= max && !value.chars().any(char::is_control)
}

fn link(url: &str) -> bool {
    url.len() <= 500
        && (url.starts_with("https://") || url.starts_with('/'))
        && !url.starts_with("//")
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// One plain address, as the database check expects.
fn address(value: &str) -> bool {
    value.len() <= 320
        && !value.chars().any(|c| c.is_control() || c.is_whitespace())
        && value
            .split_once('@')
            .is_some_and(|(l, d)| !l.is_empty() && !d.is_empty() && !d.contains('@'))
}

impl Settings {
    fn valid(&self) -> bool {
        let plans = self.plans.as_deref().unwrap_or_default();
        let links = self.legal_links.as_deref().unwrap_or_default();
        plans.len() <= 4
            && plans.iter().all(|p| {
                text(&p.name, 40)
                    && text(&p.price, 20)
                    && p.period.as_deref().is_none_or(|v| text(v, 30))
                    && p.summary.as_deref().is_none_or(|v| text(v, 160))
                    && p.button.as_deref().is_none_or(|v| text(v, 30))
                    && p.url.as_deref().is_none_or(link)
                    && p.features.len() <= 10
                    && p.features.iter().all(|f| text(f, 80))
            })
            && links.len() <= 8
            && links.iter().all(|l| text(&l.label, 40) && link(&l.url))
            && self
                .plans_note
                .as_ref()
                .is_none_or(|n| n.as_deref().is_none_or(|v| text(v, 300)))
            && self.pause_grace_days.is_none_or(|d| (0..=365).contains(&d))
            && self
                .upgrade_url
                .as_ref()
                .is_none_or(|u| u.as_deref().is_none_or(link))
            && self
                .delete_paused_days
                .is_none_or(|d| d.is_none_or(|d| (31..=3650).contains(&d)))
            && self
                .hold_bounce_percent
                .is_none_or(|p| p.is_none_or(|p| (0.01..=100.0).contains(&p)))
            && self
                .hold_complaint_percent
                .is_none_or(|p| p.is_none_or(|p| (0.001..=100.0).contains(&p)))
            && self
                .hold_min_recipients
                .is_none_or(|n| (1..=1_000_000).contains(&n))
            && self
                .hold_min_complaints
                .is_none_or(|n| (1..=1000).contains(&n))
            && self
                .ramp_days
                .is_none_or(|d| d.is_none_or(|d| (1..=365).contains(&d)))
            && self
                .ramp_daily_recipients
                .is_none_or(|n| (1..=1_000_000).contains(&n))
            && self
                .alert_email
                .as_ref()
                .is_none_or(|a| a.as_deref().is_none_or(address))
            && self
                .pack_recipients
                .is_none_or(|n| (1..=10_000_000).contains(&n))
            && self
                .pack_storage_bytes
                .is_none_or(|n| (1 << 20..=1 << 40).contains(&n))
            && [&self.pack_recipients_price, &self.pack_storage_price]
                .iter()
                .all(|p| {
                    p.as_ref()
                        .is_none_or(|p| p.as_deref().is_none_or(|v| text(v, 40)))
                })
            && self
                .packs_role
                .as_deref()
                .is_none_or(|r| r == "owner" || r == "admin")
            && self
                .packs_note
                .as_ref()
                .is_none_or(|n| n.as_deref().is_none_or(|v| text(v, 300)))
    }
}

pub(super) async fn configure(
    State(app): State<App>,
    _: Platform,
    Json(req): Json<Settings>,
) -> Reply {
    if !req.valid() {
        return Err(INVALID);
    }
    // Resend counts every tenant against one account, so holds must stay on.
    if app.resend.is_some() {
        let current: Value = sqlx::query_scalar("SELECT fay_platform_settings()")
            .fetch_one(&app.pool)
            .await?;
        let after = |change: &Option<Option<f64>>, name: &str| match change {
            Some(value) => value.is_some(),
            None => !current[name].is_null(),
        };
        if !after(&req.hold_bounce_percent, "hold_bounce_percent")
            && !after(&req.hold_complaint_percent, "hold_complaint_percent")
        {
            return Err(Error(StatusCode::CONFLICT, "holds_required_with_resend"));
        }
    }
    let changes = serde_json::to_value(&req).map_err(|_| INVALID)?;
    let value: Value = sqlx::query_scalar("SELECT fay_platform_configure($1)")
        .bind(changes)
        .fetch_one(&app.pool)
        .await?;
    Ok(Json(value))
}

#[derive(Deserialize)]
pub(super) struct PacksQuery {
    /// YYYY-MM, UTC. Defaults to this month.
    month: Option<String>,
    tenant: Option<Uuid>,
}

/// Every budget pack of a month, for the operator's billing system.
pub(super) async fn packs(
    State(app): State<App>,
    _: Platform,
    Query(q): Query<PacksQuery>,
) -> Reply {
    let valid = |m: &str| {
        let b = m.as_bytes();
        b.len() == 7
            && b[4] == b'-'
            && m[..4].bytes().all(|c| c.is_ascii_digit())
            && m[5..].parse::<u8>().is_ok_and(|n| (1..=12).contains(&n))
    };
    if q.month.as_deref().is_some_and(|m| !valid(m)) {
        return Err(INVALID);
    }
    let (month, value): (String, Value) = sqlx::query_as(
        "WITH m AS (SELECT coalesce(($1||'-01')::date,
            date_trunc('month',clock_timestamp() AT TIME ZONE 'UTC')::date) d)
        SELECT to_char(d,'YYYY-MM'),fay_platform_packs(d,$2) FROM m",
    )
    .bind(q.month)
    .bind(q.tenant)
    .fetch_one(&app.pool)
    .await?;
    Ok(Json(json!({"month":month,"packs":value})))
}

pub(super) async fn tenants(State(app): State<App>, _: Platform) -> Reply {
    let value: Value = sqlx::query_scalar("SELECT fay_platform_tenants()")
        .fetch_one(&app.pool)
        .await?;
    Ok(Json(json!({"tenants":value})))
}

/// Null clears a mailbox or domain limit. Absent keeps it.
fn double<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Change {
    #[serde(skip_serializing_if = "Option::is_none")]
    plan: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// An RFC 3339 time. The database parses it.
    trial_ends_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    quota_bytes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    daily_recipients: Option<i32>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    monthly_recipients: Option<Option<i32>>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    max_mailboxes: Option<Option<i32>>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    max_send_only: Option<Option<i32>>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    max_domains: Option<Option<i32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    suspended: Option<bool>,
    /// False ends a pause, as billing does after payment.
    #[serde(skip_serializing_if = "Option::is_none")]
    paused: Option<bool>,
    /// True holds sending; false releases a hold, automatic or not.
    #[serde(skip_serializing_if = "Option::is_none")]
    send_held: Option<bool>,
    /// True gives a new account its full daily limit at once.
    #[serde(skip_serializing_if = "Option::is_none")]
    ramp_lifted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    owner_email: Option<String>,
}

pub(super) async fn update(
    State(app): State<App>,
    _: Platform,
    Path(id): Path<Uuid>,
    Json(mut req): Json<Change>,
) -> Reply {
    if req
        .plan
        .as_deref()
        .is_some_and(|p| !matches!(p, "trial" | "free" | "custom"))
    {
        return Err(INVALID);
    }
    if req
        .owner_email
        .as_deref()
        .is_some_and(|e| e.len() > 254 || !address(e) || !e.contains('.'))
    {
        return Err(INVALID);
    }
    req.owner_email = req.owner_email.map(|e| e.to_lowercase());
    let changes = serde_json::to_value(&req).map_err(|_| INVALID)?;
    if changes.as_object().is_none_or(|o| o.is_empty()) {
        return Err(INVALID);
    }
    let value: Option<Value> = sqlx::query_scalar("SELECT fay_platform_update($1,$2)")
        .bind(id)
        .bind(changes)
        .fetch_one(&app.pool)
        .await?;
    value.map(Json).ok_or(MISSING)
}

/// Opens a transaction as `tenant`, or 404 when it does not exist.
async fn tenant_tx(app: &App, tenant: Uuid) -> Result<crate::db::Tx, Error> {
    let mut tx = crate::db::begin(&app.pool, tenant).await?;
    sqlx::query_scalar::<_, i32>(
        "SELECT 1 FROM tenants WHERE tenant_id=$1 AND deleting_at IS NULL",
    )
    .bind(tenant)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(MISSING)?;
    Ok(tx)
}

/// Who sends a tenant's mail, and which provider callbacks it has.
pub(super) async fn sending(
    State(app): State<App>,
    _: Platform,
    Path(tenant): Path<Uuid>,
) -> Reply {
    let mut tx = tenant_tx(&app, tenant).await?;
    // Credentials never leave the database here.
    let mut value: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object(
            'relay',(SELECT jsonb_build_object('provider',provider,'region',region,
                'configuration_set',configuration_set,'updated_at',updated_at) FROM relay_settings WHERE tenant_id=$1),
            'callbacks',(SELECT coalesce(jsonb_agg(jsonb_build_object('provider',provider,'topic_arn',topic_arn,
                'updated_at',updated_at,'path','/v1/callbacks/'||provider||'/'||tenant_id) ORDER BY provider),'[]')
                FROM callback_settings WHERE tenant_id=$1),
            'forward_outside',(SELECT forward_outside FROM tenants WHERE tenant_id=$1))",
    )
    .bind(tenant)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    value["platform_sending"] = json!(app.platform.is_some() || app.resend.is_some());
    // Unset is the server's default.
    let outside = value["forward_outside"].as_bool().unwrap_or(!app.site.saas);
    value["forward_outside"] = json!(outside);
    Ok(Json(value))
}

/// Gives a tenant its own provider instead of platform sending.
pub(super) async fn relay(
    State(app): State<App>,
    _: Platform,
    Path(tenant): Path<Uuid>,
    Json(req): Json<admin::Relay>,
) -> Reply {
    let mut tx = tenant_tx(&app, tenant).await?;
    admin::save_relay(&mut tx, &app, tenant, None, &req).await?;
    tx.commit().await?;
    Ok(Json(json!({"configured":true})))
}

/// Moves a tenant back to platform sending.
pub(super) async fn unrelay(
    State(app): State<App>,
    _: Platform,
    Path(tenant): Path<Uuid>,
) -> Reply {
    let mut tx = tenant_tx(&app, tenant).await?;
    let removed = sqlx::query("DELETE FROM relay_settings WHERE tenant_id=$1")
        .bind(tenant)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if removed == 0 {
        return Err(MISSING);
    }
    admin::audit(&mut tx, tenant, None, "relay.removed", "operator").await?;
    tx.commit().await?;
    Ok(Json(json!({"configured":false})))
}

pub(super) async fn callbacks(
    State(app): State<App>,
    _: Platform,
    Path(tenant): Path<Uuid>,
    Json(req): Json<admin::Callback>,
) -> Reply {
    let mut tx = tenant_tx(&app, tenant).await?;
    let path = admin::save_callback(&mut tx, &app, tenant, None, req).await?;
    tx.commit().await?;
    Ok(Json(json!({"path":path})))
}

/// What the server runs on, without secrets.
pub(super) async fn server(State(app): State<App>, _: Platform) -> Reply {
    let storage = std::env::var("FAY_STORAGE").unwrap_or_else(|_| "local".into());
    let sending = (*app.platform)
        .as_ref()
        .map(|p| p.describe())
        .or_else(|| (*app.resend).as_ref().map(|r| r.describe()));
    Ok(Json(json!({
        "mode": if app.site.saas {"saas"} else {"self-hosted"},
        "storage": {"backend": storage, "bucket": std::env::var("S3_BUCKET").ok().filter(|_| storage == "s3")},
        "access": app.site.access(),
        "platform_sending": sending,
    })))
}

#[derive(Deserialize)]
pub(super) struct Days {
    /// YYYY-MM-DD, UTC. Defaults to the 30 days up to today.
    from: Option<String>,
    to: Option<String>,
}

const LONGEST_RANGE: i32 = 92;

/// Counts across every account for the operator, never addresses or content.
pub(super) async fn overview(State(app): State<App>, _: Platform, Query(q): Query<Days>) -> Reply {
    let day = |d: &str| {
        let b = d.as_bytes();
        b.len() == 10
            && b.iter().enumerate().all(|(i, c)| match i {
                4 | 7 => *c == b'-',
                _ => c.is_ascii_digit(),
            })
    };
    if [&q.from, &q.to].into_iter().flatten().any(|d| !day(d)) {
        return Err(INVALID);
    }
    // PostgreSQL checks that the days exist, as in 2026-02-30.
    let valid: bool = sqlx::query_scalar(
        "SELECT coalesce(pg_input_is_valid($1,'date'),true) AND coalesce(pg_input_is_valid($2,'date'),true)",
    )
    .bind(&q.from)
    .bind(&q.to)
    .fetch_one(&app.pool)
    .await?;
    if !valid {
        return Err(INVALID);
    }
    let value: Option<Value> = sqlx::query_scalar(
        "WITH t AS (SELECT coalesce($2::text::date,(clock_timestamp() AT TIME ZONE 'UTC')::date) AS hi),
            r AS (SELECT coalesce($1::text::date,hi-29) AS lo,hi FROM t)
        SELECT CASE WHEN hi-lo BETWEEN 0 AND $3-1 THEN fay_platform_overview(lo,hi) END FROM r",
    )
    .bind(&q.from)
    .bind(&q.to)
    .bind(LONGEST_RANGE)
    .fetch_one(&app.pool)
    .await?;
    value
        .map(Json)
        .ok_or(Error(StatusCode::BAD_REQUEST, "invalid_range"))
}
