//! People who sign in to a tenant: admins, and mailbox users who sign in as
//! their mailbox's address and use the same password in mail apps. Admins add
//! and remove them; each person changes their own password and recovery
//! address.
use super::{accounts, admin::Admin, two_factor, *};
use axum::{extract::Query, http::HeaderMap, response::AppendHeaders};

/// How long a set-password link from an admin lasts.
const LINK_HOURS: i32 = 7 * 24;
const NO_PERSON: Error = Error(StatusCode::NOT_FOUND, "not_found");

/// The tenant's people, one entry each.
pub(super) async fn members(g: &mut Grant) -> Result<Value, Error> {
    Ok(sqlx::query_scalar("SELECT fay_tenant_members($1)")
        .bind(g.tenant)
        .fetch_one(&mut *g.tx)
        .await?)
}

/// Creates a set-password link and emails it to the person's recovery
/// address, or their own address without one. Returns the link instead when
/// this server cannot send mail and `may_show` allows it.
async fn link(app: &App, email: &str, may_show: bool) -> Result<Value, Error> {
    let url = app.site.public_url.as_deref();
    let (token, digest) = signup::new_token();
    let row: (String, Option<String>) =
        sqlx::query_as("SELECT status,send_to FROM fay_password_reset($1,$2,$3)")
            .bind(email)
            .bind(&digest)
            .bind(LINK_HOURS)
            .fetch_one(&app.pool)
            .await?;
    let (status, Some(to)) = row else {
        return Err(match row.0.as_str() {
            "throttled" => Error(StatusCode::TOO_MANY_REQUESTS, "too_many_links"),
            _ => NO_PERSON,
        });
    };
    debug_assert_eq!(status, "sent");
    let path = format!("/app#/password/{token}");
    if let (Some(url), Some(_)) = (url, &app.site.system_key) {
        let name = &app.site.name;
        let text = format!(
            "An admin set up {email} to sign in to {name}. Open this link to choose its password:\n\n{url}{path}\n\n\
            The link works once, within 7 days. For mailboxes, the same password also signs in mail apps. \
            If you did not expect it, ignore this message."
        );
        let key = format!("faymail-person-{}", hex::encode(&digest[..16]));
        send::system(app, &to, &format!("Set your {name} password"), &text, key).await?;
        return Ok(json!({"emailed_to": to}));
    }
    if !may_show {
        return Err(send::SYSTEM_UNAVAILABLE);
    }
    Ok(json!({"link": format!("{}{path}", url.unwrap_or_default())}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Person {
    /// An admin's sign-in address.
    email: Option<String>,
    /// Or a mailbox, whose address becomes the sign-in.
    mailbox_id: Option<Uuid>,
    recovery_email: Option<String>,
}

/// Adds an admin by email, or lets someone sign in as a mailbox. New people
/// get a set-password link. A person who already signs in somewhere simply
/// gains this access, with no link.
pub(super) async fn add(
    Admin(mut g): Admin,
    State(app): State<App>,
    Json(req): Json<Person>,
) -> Reply {
    let recovery = match req.recovery_email.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(v) => Some(signup::email(v).ok_or(INVALID)?),
    };
    let (email, mailbox, receives) = match (req.email.as_deref(), req.mailbox_id) {
        (Some(email), None) => (signup::email(email).ok_or(INVALID)?, None, false),
        (None, Some(id)) => {
            let (address, receives): (String, bool) = sqlx::query_as(
                "SELECT address,receives FROM mailboxes WHERE tenant_id=$1 AND mailbox_id=$2 AND active",
            )
            .bind(g.tenant)
            .bind(id)
            .fetch_optional(&mut *g.tx)
            .await?
            .ok_or(MISSING)?;
            (address, Some(id), receives)
        }
        _ => return Err(INVALID),
    };
    // A mailbox's recovery address must be somewhere else.
    if recovery.as_deref() == Some(email.as_str()) {
        return Err(Error(StatusCode::BAD_REQUEST, "recovery_is_sign_in"));
    }
    let (identity, created): (Uuid, bool) =
        sqlx::query_as("SELECT identity_id,created FROM fay_identity_ensure($1,$2)")
            .bind(&email)
            .bind(&recovery)
            .fetch_one(&mut *g.tx)
            .await?;
    let scopes: &[&str] = match (mailbox, receives) {
        (None, _) => &["admin"],
        (Some(_), true) => &["mail:read", "mail:send", "mail:imap"],
        (Some(_), false) => &["mail:send"],
    };
    let mut made = 0;
    for scope in scopes {
        made += sqlx::query(
            "INSERT INTO api_keys(tenant_id,mailbox_id,scope,push_register,can_send,prefix,digest,identity_id)
            SELECT $1,$2,$3,$3='mail:read',$3='mail:imap','sign-in',$4,$5
            WHERE NOT EXISTS(SELECT 1 FROM api_keys WHERE tenant_id=$1 AND identity_id=$5 AND scope=$3
                AND mailbox_id IS NOT DISTINCT FROM $2 AND revoked_at IS NULL)",
        )
        .bind(g.tenant)
        .bind(mailbox)
        .bind(scope)
        .bind(Sha256::digest(rand::random::<[u8; 32]>()).to_vec())
        .bind(identity)
        .execute(&mut *g.tx)
        .await?
        .rows_affected();
    }
    if made == 0 {
        return Err(Error(StatusCode::CONFLICT, "already_exists"));
    }
    let has_password: bool = sqlx::query_scalar(
        "SELECT password_hash IS NOT NULL FROM fay_key_identity($1,(SELECT key_id FROM api_keys
            WHERE tenant_id=$1 AND identity_id=$2 AND revoked_at IS NULL LIMIT 1))",
    )
    .bind(g.tenant)
    .bind(identity)
    .fetch_one(&mut *g.tx)
    .await?;
    admin::audit(&mut g.tx, g.tenant, Some(g.key), "person.added", &email).await?;
    let mut value = json!({"identity_id":identity,"email":email,"created":created});
    g.tx.commit().await?;
    if !has_password {
        // Showing the link is safe only for someone who signs in nowhere else.
        value["password_link"] = link(&app, &email, created).await?;
    }
    Ok(Json(value))
}

/// The person's keys in this tenant, if they have any.
async fn keys_of(g: &mut Grant, identity: Uuid) -> Result<Vec<Uuid>, Error> {
    let keys: Vec<Uuid> = sqlx::query_scalar(
        "SELECT key_id FROM api_keys WHERE tenant_id=$1 AND identity_id=$2 AND revoked_at IS NULL",
    )
    .bind(g.tenant)
    .bind(identity)
    .fetch_all(&mut *g.tx)
    .await?;
    if keys.is_empty() {
        return Err(NO_PERSON);
    }
    Ok(keys)
}

/// Emails a person a new set-password link.
pub(super) async fn send_link(
    Admin(mut g): Admin,
    State(app): State<App>,
    Path(identity): Path<Uuid>,
) -> Reply {
    let keys = keys_of(&mut g, identity).await?;
    let email: String = sqlx::query_scalar("SELECT email FROM fay_key_identity($1,$2)")
        .bind(g.tenant)
        .bind(keys[0])
        .fetch_one(&mut *g.tx)
        .await?;
    admin::audit(&mut g.tx, g.tenant, Some(g.key), "person.link", &email).await?;
    g.tx.commit().await?;
    // Never shown to the admin: it would let them take over the person's
    // other accounts.
    Ok(Json(link(&app, &email, false).await?))
}

/// Takes away a person's access to this tenant. Their sign-in stays for any
/// other tenant.
pub(super) async fn remove(
    Admin(mut g): Admin,
    Path(identity): Path<Uuid>,
    Query(req): Query<admin::Leaving>,
) -> Reply {
    let keys = keys_of(&mut g, identity).await?;
    if keys.contains(&g.key) {
        return Err(Error(StatusCode::CONFLICT, "cannot_remove_self"));
    }
    let email: String = sqlx::query_scalar("SELECT email FROM fay_key_identity($1,$2)")
        .bind(g.tenant)
        .bind(keys[0])
        .fetch_one(&mut *g.tx)
        .await?;
    sqlx::query("UPDATE api_keys SET revoked_at=now() WHERE tenant_id=$1 AND identity_id=$2 AND revoked_at IS NULL")
        .bind(g.tenant)
        .bind(identity)
        .execute(&mut *g.tx)
        .await?;
    let mut value =
        super::send::left_behind(&mut g.tx, g.tenant, &keys, req.cancel_scheduled).await?;
    value["removed"] = json!(true);
    g.change("person.removed", email, value).await
}

/// The signed-in person behind the key named in X-FayMail-Key.
pub(super) struct Me {
    pub(super) identity: Uuid,
    pub(super) email: String,
    recovery: Option<String>,
    hash: Option<String>,
    set_at: Value,
}

pub(super) async fn me(app: &App, headers: &HeaderMap) -> Result<Me, Error> {
    let (key, token) = session::selected(headers).ok_or(UNAUTHORIZED)?;
    type Row = (Uuid, String, Option<String>, Option<String>, Value);
    let query = "SELECT identity_id,email,recovery_email,password_hash,to_jsonb(password_set_at) FROM fay_key_identity($1,$2)";
    let row: Option<Row> = if token.starts_with(platform::SESSION_PREFIX) {
        let key = platform::check(&app.pool, Some(key), token).await?;
        sqlx::query_as(query)
            .bind(None::<Uuid>)
            .bind(key)
            .fetch_optional(&app.pool)
            .await?
    } else {
        let mut g = Grant::from_session(&app.pool, key, token).await?;
        let row = sqlx::query_as(query)
            .bind(g.tenant)
            .bind(g.key)
            .fetch_optional(&mut *g.tx)
            .await?;
        g.tx.commit().await?;
        row
    };
    // A pasted key has no person behind it.
    let (identity, email, recovery, hash, set_at) =
        row.ok_or(Error(StatusCode::NOT_FOUND, "not_a_person"))?;
    Ok(Me {
        identity,
        email,
        recovery,
        hash,
        set_at,
    })
}

pub(super) async fn account(State(app): State<App>, headers: HeaderMap) -> Reply {
    let me = me(&app, &headers).await?;
    Ok(Json(json!({
        "email": me.email,
        "recovery_email": me.recovery,
        "password_set_at": me.set_at,
        "two_factor": two_factor::describe(&app, me.identity).await?,
    })))
}

/// Checks the current password before a change, counting failures like a
/// sign-in.
pub(super) async fn confirm(app: &App, me: &Me, password: String) -> Result<(), Error> {
    let ok = accounts::checks(password, me.hash.clone()).await;
    let _: i32 = sqlx::query_scalar("SELECT fay_identity_attempt($1,$2)")
        .bind(me.identity)
        .bind(ok)
        .fetch_one(&app.pool)
        .await?;
    if !ok {
        return Err(Error(StatusCode::FORBIDDEN, "wrong_password"));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewPassword {
    current: String,
    password: String,
}

/// Changes the password. Every session ends, then this browser signs in again.
pub(super) async fn password(
    State(app): State<App>,
    headers: HeaderMap,
    Json(req): Json<NewPassword>,
) -> Result<impl IntoResponse, Error> {
    let me = me(&app, &headers).await?;
    if req.current.len() > 1024 {
        return Err(Error(StatusCode::FORBIDDEN, "wrong_password"));
    }
    confirm(&app, &me, req.current).await?;
    if let Some(reason) = accounts::weak(&req.password, &me.email) {
        return Err(Error(StatusCode::BAD_REQUEST, reason));
    }
    let password = req.password;
    let stored = accounts::hash_async(password).await?;
    sqlx::query("SELECT fay_account_password($1,$2)")
        .bind(me.identity)
        .bind(stored)
        .execute(&app.pool)
        .await?;
    let (cookies, keys) = accounts::open(&app.pool, me.identity).await?;
    Ok((AppendHeaders(cookies), Json(json!({"keys":keys}))))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Recovery {
    password: String,
    recovery_email: Option<String>,
}

/// Changes where reset links go. The old address is told.
pub(super) async fn recovery(
    State(app): State<App>,
    headers: HeaderMap,
    Json(req): Json<Recovery>,
) -> Reply {
    let me = me(&app, &headers).await?;
    let new = match req.recovery_email.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(v) => Some(signup::email(v).ok_or(INVALID)?),
    };
    if new.as_deref() == Some(me.email.as_str()) {
        return Err(Error(StatusCode::BAD_REQUEST, "recovery_is_sign_in"));
    }
    if req.password.len() > 1024 {
        return Err(Error(StatusCode::FORBIDDEN, "wrong_password"));
    }
    confirm(&app, &me, req.password).await?;
    let old: Option<String> = sqlx::query_scalar("SELECT fay_account_recovery($1,$2)")
        .bind(me.identity)
        .bind(&new)
        .fetch_one(&app.pool)
        .await?;
    if let (Some(old), true) = (&old, old != new && app.site.system_key.is_some()) {
        let name = &app.site.name;
        let text = format!(
            "The recovery address for {} on {name} was changed{}. Password reset links no longer come here.\n\n\
            If you did not do this, ask your admin to send you a new password link.",
            me.email,
            new.as_deref()
                .map(|n| format!(" to {n}"))
                .unwrap_or_else(|| " and removed".into()),
        );
        let key = format!(
            "faymail-recovery-{}-{}",
            me.identity.simple(),
            rand::random::<u32>()
        );
        // The change stands even if the notice cannot be queued.
        if let Err(Error(code, e)) = send::system(
            &app,
            old,
            &format!("Your {name} recovery address changed"),
            &text,
            key,
        )
        .await
        {
            eprintln!("Recovery notice not queued: {code} {e}");
        }
    }
    Ok(Json(json!({"recovery_email": new})))
}
