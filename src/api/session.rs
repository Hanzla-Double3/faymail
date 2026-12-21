//! Dashboard sessions. A browser swaps each key for its own HttpOnly cookie,
//! so page scripts never hold a credential. Requests name the key they act for
//! in a header. Other sites cannot send that header without a CORS grant, and
//! this API never gives one.
use super::*;
use axum::{
    http::{HeaderMap, HeaderValue},
    response::AppendHeaders,
};

pub(super) const SELECT: &str = "x-faymail-key";
const MAX_COOKIES: usize = 30;

fn cookies(headers: &HeaderMap) -> impl Iterator<Item = (Uuid, &str)> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| {
            let (name, value) = pair.trim().split_once('=')?;
            let id = name.strip_prefix("fay_")?;
            Some((Uuid::parse_str(id).ok()?, value))
        })
        .take(MAX_COOKIES)
}

/// The cookie value for the key named in the request header.
pub(super) fn selected(headers: &HeaderMap) -> Option<(Uuid, &str)> {
    let key = Uuid::parse_str(headers.get(SELECT)?.to_str().ok()?).ok()?;
    cookies(headers).find(|(id, _)| *id == key)
}

pub(super) fn cookie(key: Uuid, value: &str, age: u32) -> (header::HeaderName, HeaderValue) {
    // Browsers accept Secure cookies from loopback HTTP during development.
    let text = format!(
        "fay_{}={value}; Path=/v1; Max-Age={age}; HttpOnly; Secure; SameSite=Strict",
        key.simple()
    );
    (header::SET_COOKIE, text.parse().expect("ASCII cookie"))
}

impl Grant {
    pub(super) async fn describe(&mut self) -> Result<Value, sqlx::Error> {
        let (name, address): (String, Option<String>) = sqlx::query_as(
            "SELECT t.name,m.address FROM tenants t LEFT JOIN mailboxes m
            ON m.tenant_id=t.tenant_id AND m.mailbox_id=$2 WHERE t.tenant_id=$1",
        )
        .bind(self.tenant)
        .bind(self.mailbox)
        .fetch_one(&mut *self.tx)
        .await?;
        let paused = self.pause().await?;
        let held = self.held().await?;
        Ok(
            json!({"key_id":self.key,"tenant_id":self.tenant,"tenant":name,"scope":self.scope,
            "push_register":self.push,"mailbox_id":self.mailbox,"address":address,"paused":paused,
            "sending_held":held}),
        )
    }
}

pub(super) const KEY_SIGNIN_OFF: Error = Error(StatusCode::FORBIDDEN, "key_sign_in_off");

pub(super) async fn create(
    State(app): State<App>,
    headers: HeaderMap,
    mut g: Grant,
) -> Result<impl IntoResponse, Error> {
    // Only the key itself starts a session. A session cannot extend itself.
    if !headers.contains_key(header::AUTHORIZATION) {
        return Err(UNAUTHORIZED);
    }
    if !app.site.key_signin {
        return Err(KEY_SIGNIN_OFF);
    }
    // IMAP keys are passwords for mail clients and open nothing in a browser.
    if g.scope == "mail:imap" {
        return Err(DENIED);
    }
    let cookie = start(&mut g).await?;
    let value = g.describe().await?;
    Ok(([cookie], g.finish(value).await?))
}

/// Records a session for the grant's key and returns its cookie.
pub(super) async fn start(g: &mut Grant) -> Result<(header::HeaderName, HeaderValue), Error> {
    let token = format!(
        "fs_{}_{}",
        g.tenant,
        hex::encode(rand::random::<[u8; 32]>())
    );
    sqlx::query("DELETE FROM sessions WHERE tenant_id=$1 AND expires_at<clock_timestamp()")
        .bind(g.tenant)
        .execute(&mut *g.tx)
        .await?;
    sqlx::query("INSERT INTO sessions(tenant_id,digest,key_id) VALUES($1,$2,$3)")
        .bind(g.tenant)
        .bind(Sha256::digest(token.as_bytes()).to_vec())
        .bind(g.key)
        .execute(&mut *g.tx)
        .await?;
    Ok(cookie(g.key, &token, 12 * 3600))
}

/// Every key this browser is signed in with. Cookies for ended sessions are dropped.
pub(super) async fn list(
    State(app): State<App>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, Error> {
    // No key is named here, so ask for the bare header as the cross-site check.
    if !headers.contains_key(SELECT) {
        return Err(UNAUTHORIZED);
    }
    let (mut found, mut ended) = (Vec::new(), Vec::new());
    for (key, token) in cookies(&headers) {
        if token.starts_with(platform::SESSION_PREFIX) {
            match platform::check(&app.pool, Some(key), token).await {
                Ok(_) => found.push(platform::describe(key)),
                Err(Error(StatusCode::UNAUTHORIZED, _)) => ended.push(cookie(key, "", 0)),
                Err(e) => return Err(e),
            }
            continue;
        }
        match Grant::from_session(&app.pool, key, token).await {
            Ok(mut g) => {
                found.push(g.describe().await?);
                g.tx.commit().await?;
            }
            Err(Error(StatusCode::UNAUTHORIZED, _)) => ended.push(cookie(key, "", 0)),
            Err(e) => return Err(e),
        }
    }
    Ok((AppendHeaders(ended), Json(json!({"keys":found}))))
}

pub(super) async fn end(
    State(app): State<App>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, Error> {
    // Works for ended sessions too, so the browser can always drop the cookie.
    let (key, token) = selected(&headers).ok_or(UNAUTHORIZED)?;
    if token.starts_with(platform::SESSION_PREFIX) {
        platform::end(&app.pool, token).await?;
    } else if let Ok(mut g) = Grant::from_session(&app.pool, key, token).await {
        sqlx::query("DELETE FROM sessions WHERE tenant_id=$1 AND digest=$2")
            .bind(g.tenant)
            .bind(Sha256::digest(token.as_bytes()).to_vec())
            .execute(&mut *g.tx)
            .await?;
        g.tx.commit().await?;
    }
    Ok(([cookie(key, "", 0)], Json(json!({"ended":true}))))
}
