//! The platform console for the operator: plans, limits, trials and sign-up
//! settings. Platform keys come from `faymail platform-key` and reach no mail.
//! The API role touches the platform tables only through SECURITY DEFINER
//! functions.
use super::*;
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
    key: Uuid,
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
}

pub(super) async fn configure(
    State(app): State<App>,
    _: Platform,
    Json(req): Json<Settings>,
) -> Reply {
    let changes = serde_json::to_value(&req).map_err(|_| INVALID)?;
    let value: Value = sqlx::query_scalar("SELECT fay_platform_configure($1)")
        .bind(changes)
        .fetch_one(&app.pool)
        .await?;
    Ok(Json(value))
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
    max_mailboxes: Option<Option<i32>>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    max_domains: Option<Option<i32>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    suspended: Option<bool>,
}

pub(super) async fn update(
    State(app): State<App>,
    _: Platform,
    Path(id): Path<Uuid>,
    Json(req): Json<Change>,
) -> Reply {
    if req
        .plan
        .as_deref()
        .is_some_and(|p| !matches!(p, "trial" | "free" | "custom"))
    {
        return Err(INVALID);
    }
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
