use super::*;
use crate::{relay, secrets};
use axum::extract::Query;
use rand::random;
use tokio::process::Command;

pub(super) struct Admin(pub(super) Grant);
impl FromRequestParts<App> for Admin {
    type Rejection = Error;
    async fn from_request_parts(parts: &mut Parts, state: &App) -> Result<Self, Error> {
        let grant = Grant::from_request_parts(parts, state).await?;
        if grant.scope != "admin" {
            return Err(DENIED);
        }
        Ok(Self(grant))
    }
}

impl Grant {
    pub(super) async fn change(mut self, action: &str, subject: String, value: Value) -> Reply {
        sqlx::query("INSERT INTO audit_events(tenant_id,actor,action,subject) VALUES($1,$2,$3,$4)")
            .bind(self.tenant)
            .bind(self.key)
            .bind(action)
            .bind(subject)
            .execute(&mut *self.tx)
            .await?;
        self.finish(value).await
    }
}

pub(super) async fn overview(Admin(mut g): Admin, State(app): State<App>) -> Reply {
    // RLS also filters the nested aggregates. Explicitly allowlist all credential fields.
    let mut value: Value = sqlx::query_scalar(include_str!("overview.sql"))
        .bind(g.tenant)
        .fetch_one(&mut *g.tx)
        .await?;
    value["access"] = app.site.access();
    value["access"]["imports"] = json!(super::imports::on(&app, &mut g.tx).await?);
    // Hosted tenants see who sends for them but cannot change it.
    value["sending_managed"] = json!(app.site.saas);
    value["platform_sending"] = json!(app.platform.is_some() || app.resend.is_some());
    let by = records::sending_by(&app, !value["relay"].is_null());
    for domain in value["domains"].as_array_mut().into_iter().flatten() {
        let described = records::describe(app.site.mx.as_deref(), by, domain);
        for field in ["setup", "sending_by", "sending", "records", "note", "spf"] {
            domain[field] = described[field].clone();
        }
    }
    value["relay_active"] = json!(relay_active(&mut g).await?);
    value["members"] = super::people::members(&mut g).await?;
    // People who sign in with a password. Their keys are not in `keys`.
    value["people"] = sqlx::query_scalar("SELECT fay_tenant_people($1)")
        .bind(g.tenant)
        .fetch_one(&mut *g.tx)
        .await?;
    g.finish(value).await
}

/// Whether `./relay apply` has started this tenant's current relay. Saved
/// provider settings only take effect once their socket exists.
async fn relay_active(g: &mut Grant) -> Result<Option<bool>, Error> {
    let version: Option<Uuid> =
        sqlx::query_scalar("SELECT version FROM relay_settings WHERE tenant_id=$1")
            .bind(g.tenant)
            .fetch_optional(&mut *g.tx)
            .await?;
    Ok(version.map(|v| relay::socket(g.tenant, v).exists()))
}

/// What this self-hosted server runs, for the tenant admin who also runs it.
/// Hosted tenants don't see the operator's setup.
pub(super) async fn server(Admin(mut g): Admin, State(app): State<App>) -> Reply {
    if app.site.saas {
        return Err(OPERATOR);
    }
    let storage = std::env::var("FAY_STORAGE").unwrap_or_else(|_| "local".into());
    let provider: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT provider,region FROM relay_settings WHERE tenant_id=$1")
            .bind(g.tenant)
            .fetch_optional(&mut *g.tx)
            .await?;
    let active = relay_active(&mut g).await?;
    let value = json!({
        "mode": "self-hosted",
        "storage": {"backend": storage, "bucket": std::env::var("S3_BUCKET").ok().filter(|_| storage == "s3")},
        "access": app.site.access(),
        "platform_sending": (*app.platform)
            .as_ref()
            .map(|p| p.describe())
            .or_else(|| (*app.resend).as_ref().map(|r| r.describe())),
        "relay": provider.map(|(p, region)| json!({"provider": p, "region": region, "active": active == Some(true)})),
    });
    g.finish(value).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Quota {
    quota_bytes: i64,
}
/// Tenants on a hosted plan get their limits from the platform.
/// Only self-hosted tenants without a plan set their own limits. In hosted
/// mode the operator sets them from the console.
async fn self_managed(g: &mut Grant, app: &App) -> Result<(), Error> {
    if app.site.saas {
        return Err(OPERATOR);
    }
    let plan: Option<String> =
        sqlx::query_scalar("SELECT plan FROM tenants WHERE tenant_id=$1 FOR UPDATE")
            .bind(g.tenant)
            .fetch_one(&mut *g.tx)
            .await?;
    match plan {
        None => Ok(()),
        Some(_) => Err(Error(StatusCode::FORBIDDEN, "managed_by_platform")),
    }
}

/// Locks the tenant and checks a plan limit before adding a mailbox or domain.
async fn within_plan(g: &mut Grant, what: &str) -> Result<(), Error> {
    let (used, limit): (i64, Option<i32>) = sqlx::query_as(match what {
        "mailboxes" => "SELECT (SELECT count(*) FROM mailboxes m WHERE m.tenant_id=t.tenant_id AND m.receives),max_mailboxes FROM tenants t WHERE tenant_id=$1 FOR UPDATE",
        "send_only" => "SELECT (SELECT count(*) FROM mailboxes m WHERE m.tenant_id=t.tenant_id AND NOT m.receives),max_send_only FROM tenants t WHERE tenant_id=$1 FOR UPDATE",
        _ => "SELECT (SELECT count(*) FROM domains d WHERE d.tenant_id=t.tenant_id),max_domains FROM tenants t WHERE tenant_id=$1 FOR UPDATE",
    })
    .bind(g.tenant)
    .fetch_one(&mut *g.tx)
    .await?;
    match limit {
        Some(limit) if used >= limit as i64 => {
            Err(Error(StatusCode::FORBIDDEN, "plan_limit_reached"))
        }
        _ => Ok(()),
    }
}

pub(super) async fn quota(
    Admin(mut g): Admin,
    State(app): State<App>,
    Json(req): Json<Quota>,
) -> Reply {
    self_managed(&mut g, &app).await?;
    sqlx::query("UPDATE tenants SET quota_bytes=$1 WHERE tenant_id=$2")
        .bind(req.quota_bytes)
        .bind(g.tenant)
        .execute(&mut *g.tx)
        .await?;
    let tenant = g.tenant.to_string();
    g.change(
        "tenant.quota",
        tenant,
        json!({"quota_bytes":req.quota_bytes}),
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Domain {
    domain: String,
}
pub(super) async fn domain(Admin(mut g): Admin, Json(req): Json<Domain>) -> Reply {
    let name = req.domain.to_ascii_lowercase();
    if name.len() > 244 || !crate::valid_address(&format!("a@{name}")) {
        return Err(INVALID);
    }
    within_plan(&mut g, "domains").await?;
    let challenge = format!("faymail-verification={}", hex::encode(random::<[u8; 32]>()));
    sqlx::query("INSERT INTO domains(tenant_id,domain,challenge) VALUES($1,$2,$3)")
        .bind(g.tenant)
        .bind(&name)
        .bind(&challenge)
        .execute(&mut *g.tx)
        .await?;
    let result = json!({"record":format!("_faymail.{name}"),"type":"TXT","value":challenge});
    g.change("domain.claimed", name, result).await
}

/// The TXT strings at a name, without quotes. Joined when split by DNS.
pub(super) async fn txt(name: &str) -> Result<Vec<String>, Error> {
    let unavailable = || Error(StatusCode::SERVICE_UNAVAILABLE, "dns_unavailable");
    let mut cmd = Command::new("dig");
    cmd.env_clear()
        .env("PATH", env::var_os("PATH").unwrap_or_default())
        .kill_on_drop(true)
        .args(["-r", "+short", "+time=3", "+tries=1", "TXT", name]);
    let output = tokio::time::timeout(std::time::Duration::from_secs(5), cmd.output())
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())?;
    if !output.status.success() {
        return Err(unavailable());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| line.split('"').skip(1).step_by(2).collect::<String>())
        .collect())
}

async fn check_dns(name: &str, challenge: &str) -> Result<(), Error> {
    if !txt(&format!("_faymail.{name}."))
        .await?
        .iter()
        .any(|value| value == challenge)
    {
        return Err(Error(StatusCode::CONFLICT, "txt_not_found"));
    }
    Ok(())
}
pub(super) async fn verify(Admin(mut g): Admin, Path(name): Path<String>) -> Reply {
    let (challenge, before): (String, bool) = sqlx::query_as(
        "SELECT challenge,verified_at IS NOT NULL FROM domains WHERE tenant_id=$1 AND domain=$2",
    )
    .bind(g.tenant)
    .bind(&name)
    .fetch_one(&mut *g.tx)
    .await?;
    check_dns(&name, &challenge).await?;
    sqlx::query("UPDATE domains SET verified_at=now() WHERE tenant_id=$1 AND domain=$2")
        .bind(g.tenant)
        .bind(&name)
        .execute(&mut *g.tx)
        .await?;
    let reply = g
        .change("domain.verified", name, json!({"verified":true}))
        .await;
    // The person is waiting for the sending records.
    if reply.is_ok() && !before {
        records::VERIFIED.notify_one();
    }
    reply
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Mailbox {
    address: String,
    quota_bytes: Option<i64>,
    /// False makes a send-only address: no inbox, no storage, no mail apps.
    #[serde(default = "yes")]
    receives: bool,
}
fn yes() -> bool {
    true
}
pub(super) async fn mailbox(Admin(mut g): Admin, Json(req): Json<Mailbox>) -> Reply {
    let address = req.address.to_ascii_lowercase();
    if !crate::valid_address(&address) || (!req.receives && req.quota_bytes.is_some()) {
        return Err(INVALID);
    }
    let domain = address.split_once('@').unwrap().1;
    within_plan(
        &mut g,
        if req.receives {
            "mailboxes"
        } else {
            "send_only"
        },
    )
    .await?;
    let id:Uuid=sqlx::query_scalar("INSERT INTO mailboxes(tenant_id,address,domain,quota_bytes,receives)
        SELECT tenant_id,$2,domain,$4,$5 FROM domains WHERE tenant_id=$1 AND domain=$3 AND verified_at IS NOT NULL RETURNING mailbox_id")
        .bind(g.tenant).bind(&address).bind(domain).bind(req.quota_bytes).bind(req.receives).fetch_optional(&mut *g.tx).await?
        .ok_or(Error(StatusCode::CONFLICT,"domain_not_verified"))?;
    g.change(
        "mailbox.created",
        id.to_string(),
        json!({"mailbox_id":id,"address":address,"receives":req.receives}),
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Alias {
    address: String,
    mailbox_id: Uuid,
}
/// Another address for a mailbox that receives. Aliases count toward no plan
/// limit, and never share an address with a mailbox.
pub(super) async fn alias(Admin(mut g): Admin, Json(req): Json<Alias>) -> Reply {
    let address = req.address.to_ascii_lowercase();
    if !crate::valid_address(&address) {
        return Err(INVALID);
    }
    let domain = address.split_once('@').unwrap().1;
    let receives: bool =
        sqlx::query_scalar("SELECT receives FROM mailboxes WHERE tenant_id=$1 AND mailbox_id=$2")
            .bind(g.tenant)
            .bind(req.mailbox_id)
            .fetch_one(&mut *g.tx)
            .await?;
    if !receives {
        return Err(Error(StatusCode::CONFLICT, "mailbox_sends_only"));
    }
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO aliases(tenant_id,domain,address,mailbox_id)
        SELECT tenant_id,domain,$2,$4 FROM domains WHERE tenant_id=$1 AND domain=$3 AND verified_at IS NOT NULL
        RETURNING alias_id",
    )
    .bind(g.tenant)
    .bind(&address)
    .bind(domain)
    .bind(req.mailbox_id)
    .fetch_optional(&mut *g.tx)
    .await
    .map_err(|e| match e {
        sqlx::Error::Database(d) if d.is_unique_violation() => {
            Error(StatusCode::CONFLICT, "address_taken")
        }
        other => other.into(),
    })?
    .ok_or(Error(StatusCode::CONFLICT, "domain_not_verified"))?;
    g.change(
        "alias.created",
        address.clone(),
        json!({"alias_id":id,"address":address,"mailbox_id":req.mailbox_id}),
    )
    .await
}

pub(super) async fn unalias(Admin(mut g): Admin, Path(id): Path<Uuid>) -> Reply {
    let address: String = sqlx::query_scalar(
        "DELETE FROM aliases WHERE tenant_id=$1 AND alias_id=$2 RETURNING address",
    )
    .bind(g.tenant)
    .bind(id)
    .fetch_one(&mut *g.tx)
    .await?;
    g.change("alias.removed", address, json!({"removed":true}))
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CatchAll {
    /// Null turns the catch-all off.
    mailbox_id: Option<Uuid>,
}
/// Mail for any address at the domain without a mailbox or alias goes to this
/// mailbox. Off unless set: most of that mail is spam.
pub(super) async fn catch_all(
    Admin(mut g): Admin,
    Path(domain): Path<String>,
    Json(req): Json<CatchAll>,
) -> Reply {
    let domain = domain.to_ascii_lowercase();
    if let Some(mailbox) = req.mailbox_id {
        let receives: bool = sqlx::query_scalar(
            "SELECT receives FROM mailboxes WHERE tenant_id=$1 AND mailbox_id=$2",
        )
        .bind(g.tenant)
        .bind(mailbox)
        .fetch_one(&mut *g.tx)
        .await?;
        if !receives {
            return Err(Error(StatusCode::CONFLICT, "mailbox_sends_only"));
        }
    }
    let verified: Option<bool> = sqlx::query_scalar(
        "UPDATE domains SET catch_all=$3 WHERE tenant_id=$1 AND domain=$2 RETURNING verified_at IS NOT NULL",
    )
    .bind(g.tenant)
    .bind(&domain)
    .bind(req.mailbox_id)
    .fetch_one(&mut *g.tx)
    .await?;
    if req.mailbox_id.is_some() && verified != Some(true) {
        return Err(Error(StatusCode::CONFLICT, "domain_not_verified"));
    }
    g.change(
        if req.mailbox_id.is_some() {
            "domain.catch_all_on"
        } else {
            "domain.catch_all_off"
        },
        domain.clone(),
        json!({"domain":domain,"catch_all":req.mailbox_id}),
    )
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    active: bool,
    quota_bytes: Option<i64>,
    /// Omitted keeps the current value.
    imap: Option<bool>,
    /// Keep copies of API sends in the Sent folder. Omitted keeps the current
    /// value, except that turning mail apps on turns copies on.
    keep_sent: Option<bool>,
    /// Open tracking for HTML mail sent from this mailbox. Omitted keeps it.
    track_opens: Option<bool>,
}
pub(super) async fn update(
    Admin(mut g): Admin,
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(req): Json<Settings>,
) -> Reply {
    if req.imap == Some(true) && app.site.imap.is_none() {
        return Err(IMAP_OFF);
    }
    if req.track_opens == Some(true) && !super::opens::available(&app) {
        return Err(Error(StatusCode::CONFLICT, "open_tracking_unavailable"));
    }
    let before: bool = sqlx::query_scalar(
        "SELECT track_opens FROM mailboxes WHERE tenant_id=$1 AND mailbox_id=$2",
    )
    .bind(g.tenant)
    .bind(id)
    .fetch_one(&mut *g.tx)
    .await?;
    let (imap, receives, keep_sent, track_opens): (bool, bool, bool, bool) = sqlx::query_as(
        "UPDATE mailboxes SET active=$1,quota_bytes=$2,imap=coalesce($5,imap),
        keep_sent=coalesce($6,CASE WHEN $5 AND NOT imap THEN receives ELSE keep_sent END),
        track_opens=coalesce($7,track_opens)
        WHERE tenant_id=$3 AND mailbox_id=$4 RETURNING imap,receives,keep_sent,track_opens",
    )
    .bind(req.active)
    .bind(req.quota_bytes)
    .bind(g.tenant)
    .bind(id)
    .bind(req.imap)
    .bind(req.keep_sent)
    .bind(req.track_opens)
    .fetch_one(&mut *g.tx)
    .await?;
    // Turning tracking on or off is its own entry in Activity.
    if track_opens != before {
        sqlx::query("INSERT INTO audit_events(tenant_id,actor,action,subject) VALUES($1,$2,$3,$4)")
            .bind(g.tenant)
            .bind(g.key)
            .bind(if track_opens {
                "mailbox.opens.on"
            } else {
                "mailbox.opens.off"
            })
            .bind(id.to_string())
            .execute(&mut *g.tx)
            .await?;
    }
    // The transaction rolls back with the error.
    if !receives && (imap || keep_sent || req.quota_bytes.is_some()) {
        return Err(SEND_ONLY);
    }
    g.change(
        "mailbox.updated",
        id.to_string(),
        json!({"mailbox_id":id,"active":req.active,"quota_bytes":req.quota_bytes,"imap":imap,"keep_sent":keep_sent,
            "track_opens":track_opens}),
    )
    .await
}

const IMAP_OFF: Error = Error(StatusCode::CONFLICT, "imap_not_enabled");
const SEND_ONLY: Error = Error(StatusCode::CONFLICT, "send_only_mailbox");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Key {
    mailbox_id: Uuid,
    scope: String,
    #[serde(default)]
    push_register: bool,
    expires_in_seconds: Option<i32>,
    from_name: Option<String>,
    /// Only for mail:imap: whether mail apps may also send with it.
    can_send: Option<bool>,
}
pub(super) async fn issue(
    Admin(mut g): Admin,
    State(app): State<App>,
    Json(req): Json<Key>,
) -> Reply {
    if req.scope == "mail:imap" && app.site.imap.is_none() {
        return Err(IMAP_OFF);
    }
    if !matches!(
        req.scope.as_str(),
        "mail:read" | "mail:send" | super::READ_SEND | super::answer::REPLY | "mail:imap"
    ) || req.expires_in_seconds.is_some_and(|n| n < 1)
        || (req.push_register && req.scope != "mail:read")
        || (req.can_send.is_some() && req.scope != "mail:imap")
        || req.from_name.as_deref().is_some_and(|name| {
            req.scope != "mail:send" || name.chars().count() > 100 || !super::send::plain(name)
        })
    {
        return Err(INVALID);
    }
    let receives: bool = sqlx::query_scalar(
        "SELECT receives FROM mailboxes WHERE mailbox_id=$1 AND tenant_id=$2 AND active",
    )
    .bind(req.mailbox_id)
    .bind(g.tenant)
    .fetch_one(&mut *g.tx)
    .await?;
    if !receives && req.scope != "mail:send" {
        return Err(SEND_ONLY);
    }
    let mut key = db::issue(
        &mut g.tx,
        g.tenant,
        Some(req.mailbox_id),
        &req.scope,
        req.push_register,
        req.expires_in_seconds,
    )
    .await?;
    // New mail-app passwords send unless asked not to.
    if req.scope == "mail:imap" {
        let can_send = req.can_send.unwrap_or(true);
        sqlx::query("UPDATE api_keys SET can_send=$3 WHERE tenant_id=$1 AND key_id=$2::uuid")
            .bind(g.tenant)
            .bind(key["key_id"].as_str())
            .bind(can_send)
            .execute(&mut *g.tx)
            .await?;
        key["can_send"] = can_send.into();
    }
    if let Some(name) = req.from_name.as_deref().map(str::trim) {
        sqlx::query("UPDATE api_keys SET from_name=$3 WHERE tenant_id=$1 AND key_id=$2::uuid")
            .bind(g.tenant)
            .bind(key["key_id"].as_str())
            .bind(name)
            .execute(&mut *g.tx)
            .await?;
        key["from_name"] = name.into();
    }
    g.change("key.issued", key["key_id"].as_str().unwrap().into(), key)
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Confirm {
    password: String,
}

/// An admin key for programs, made by an admin signed in with a password who
/// types it again. The key is shown once. A pasted key cannot make one.
pub(super) async fn admin_key(
    State(app): State<App>,
    headers: axum::http::HeaderMap,
    Json(req): Json<Confirm>,
) -> Reply {
    if headers.contains_key(header::AUTHORIZATION) {
        return Err(DENIED);
    }
    let me = people::me(&app, &headers).await?;
    if req.password.len() > 1024 {
        return Err(Error(StatusCode::FORBIDDEN, "wrong_password"));
    }
    // The password check runs before any transaction opens.
    people::confirm(&app, &me, req.password).await?;
    let (key, token) = session::selected(&headers).ok_or(UNAUTHORIZED)?;
    if token.starts_with(platform::SESSION_PREFIX) {
        return Err(DENIED);
    }
    let mut g = Grant::from_session(&app.pool, key, token)
        .await?
        .admit(&Method::POST, "/v1/admin/keys/admin")?;
    if g.scope != "admin" {
        return Err(DENIED);
    }
    let key = db::issue(&mut g.tx, g.tenant, None, "admin", false, None).await?;
    g.change("key.issued", key["key_id"].as_str().unwrap().into(), key)
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Leaving {
    /// Also cancel the scheduled sends of the keys that stop working.
    #[serde(default)]
    pub(super) cancel_scheduled: bool,
}

/// Mail the key scheduled still goes out unless asked otherwise. The reply
/// counts it either way, and revoking again can cancel it later.
pub(super) async fn revoke(
    Admin(mut g): Admin,
    Path(id): Path<Uuid>,
    Query(req): Query<Leaving>,
) -> Reply {
    sqlx::query("UPDATE api_keys SET revoked_at=coalesce(revoked_at,now()) WHERE tenant_id=$1 AND key_id=$2 AND identity_id IS NULL RETURNING key_id")
        .bind(g.tenant).bind(id).fetch_one(&mut *g.tx).await?;
    let mut value =
        super::send::left_behind(&mut g.tx, g.tenant, &[id], req.cancel_scheduled).await?;
    value["revoked"] = json!(true);
    g.change("key.revoked", id.to_string(), value).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Relay {
    provider: String,
    region: Option<String>,
    username: Option<String>,
    password: String,
    /// SES only. Omitting it clears it, like every other field here.
    configuration_set: Option<String>,
}

// Generated Maddy configuration expands macros and quotes. Reject that syntax at
// the boundary instead of trying to escape it.
fn credentials(req: &Relay) -> Result<Value, Error> {
    let username = match (
        &*req.provider,
        req.region.as_deref(),
        req.username.as_deref(),
    ) {
        ("resend", None, None) => "resend",
        ("ses", Some(region), Some(user)) if relay::valid_region(region) => user,
        _ => return Err(INVALID),
    };
    if ![username, &req.password]
        .iter()
        .all(|s| relay::valid_credential(s))
    {
        return Err(INVALID);
    }
    let named = |s: &str| {
        (1..=64).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
    };
    if req
        .configuration_set
        .as_deref()
        .is_some_and(|s| req.provider != "ses" || !named(s))
    {
        return Err(INVALID);
    }
    Ok(json!({"username":username,"password":req.password}))
}

/// In hosted mode the operator manages sending providers and their callbacks.
pub(super) const OPERATOR: Error = Error(StatusCode::FORBIDDEN, "managed_by_operator");

pub(super) async fn relay(
    Admin(mut g): Admin,
    State(app): State<App>,
    Json(req): Json<Relay>,
) -> Reply {
    if app.site.saas {
        return Err(OPERATOR);
    }
    save_relay(&mut g.tx, &app, g.tenant, Some(g.key), &req).await?;
    g.finish(json!({"configured":true})).await
}

/// Seals and stores a tenant's own relay, with an audit row. A missing actor
/// is the operator.
pub(super) async fn save_relay(
    tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
    app: &App,
    tenant: Uuid,
    actor: Option<Uuid>,
    req: &Relay,
) -> Result<(), Error> {
    let context = relay::context(tenant, &req.provider, req.region.as_deref());
    let secret = credentials(req)?.to_string();
    let sealed = secrets::seal(&app.master, &context, secret.as_bytes()).map_err(|_| SEALING)?;
    sqlx::query("INSERT INTO relay_settings(tenant_id,provider,region,encrypted_credentials,configuration_set) VALUES($1,$2,$3,$4,$5)
        ON CONFLICT(tenant_id) DO UPDATE SET provider=$2,region=$3,encrypted_credentials=$4,configuration_set=$5,version=gen_random_uuid(),updated_at=now()")
        .bind(tenant).bind(&req.provider).bind(&req.region).bind(sealed).bind(&req.configuration_set).execute(&mut **tx).await?;
    audit(tx, tenant, actor, "relay.updated", &req.provider).await
}

pub(super) async fn audit(
    tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
    tenant: Uuid,
    actor: Option<Uuid>,
    action: &str,
    subject: &str,
) -> Result<(), Error> {
    sqlx::query("INSERT INTO audit_events(tenant_id,actor,action,subject) VALUES($1,$2,$3,$4)")
        .bind(tenant)
        .bind(actor)
        .bind(action)
        .bind(subject)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Sending {
    daily_recipients: i32,
}
pub(super) async fn sending(
    Admin(mut g): Admin,
    State(app): State<App>,
    Json(req): Json<Sending>,
) -> Reply {
    self_managed(&mut g, &app).await?;
    sqlx::query("UPDATE tenants SET daily_recipients=$1 WHERE tenant_id=$2")
        .bind(req.daily_recipients)
        .bind(g.tenant)
        .execute(&mut *g.tx)
        .await?;
    let value = json!({"daily_recipients":req.daily_recipients});
    let tenant = g.tenant.to_string();
    g.change("tenant.sending", tenant, value).await
}

#[derive(Deserialize)]
#[serde(tag = "provider", rename_all = "lowercase", deny_unknown_fields)]
pub(super) enum Callback {
    Resend { signing_secret: String },
    Ses { topic_arn: String },
}
pub(super) async fn callbacks(
    Admin(mut g): Admin,
    State(app): State<App>,
    Json(req): Json<Callback>,
) -> Reply {
    if app.site.saas {
        return Err(OPERATOR);
    }
    let path = save_callback(&mut g.tx, &app, g.tenant, Some(g.key), req).await?;
    g.finish(json!({"path":path})).await
}

/// Stores a tenant's provider callback settings and returns the URL path to
/// register with the provider.
pub(super) async fn save_callback(
    tx: &mut sqlx::Transaction<'static, sqlx::Postgres>,
    app: &App,
    tenant: Uuid,
    actor: Option<Uuid>,
    req: Callback,
) -> Result<String, Error> {
    let (provider, topic, sealed) = match req {
        Callback::Resend { signing_secret } => {
            let key = super::callbacks::signing_key(&signing_secret).ok_or(INVALID)?;
            let context = super::callbacks::context(tenant);
            let sealed = secrets::seal(&app.master, &context, &key).map_err(|_| SEALING)?;
            ("resend", None, Some(sealed))
        }
        Callback::Ses { topic_arn } => {
            super::callbacks::topic_region(&topic_arn).ok_or(INVALID)?;
            ("ses", Some(topic_arn), None)
        }
    };
    sqlx::query("INSERT INTO callback_settings(tenant_id,provider,topic_arn,encrypted_secret) VALUES($1,$2,$3,$4)
        ON CONFLICT(tenant_id,provider) DO UPDATE SET topic_arn=$3,encrypted_secret=$4,updated_at=now()")
        .bind(tenant).bind(provider).bind(topic).bind(sealed).execute(&mut **tx).await?;
    audit(tx, tenant, actor, "callback.updated", provider).await?;
    Ok(format!("/v1/callbacks/{provider}/{tenant}"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Suppression {
    address: String,
}
pub(super) async fn suppress(Admin(mut g): Admin, Json(req): Json<Suppression>) -> Reply {
    let address = req.address.to_ascii_lowercase();
    if !address.contains('@') || address.len() > 254 || address.chars().any(char::is_control) {
        return Err(INVALID);
    }
    sqlx::query("INSERT INTO suppressions(tenant_id,address,reason) VALUES($1,$2,'manual') ON CONFLICT DO NOTHING")
        .bind(g.tenant).bind(&address).execute(&mut *g.tx).await?;
    let value = json!({"address":address,"suppressed":true});
    g.change("suppression.added", address, value).await
}
pub(super) async fn unsuppress(Admin(mut g): Admin, Path(address): Path<String>) -> Reply {
    let address = address.to_ascii_lowercase();
    sqlx::query("DELETE FROM suppressions WHERE tenant_id=$1 AND address=$2 RETURNING address")
        .bind(g.tenant)
        .bind(&address)
        .fetch_one(&mut *g.tx)
        .await?;
    let value = json!({"address":address,"suppressed":false});
    g.change("suppression.removed", address, value).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Resolution {
    action: String,
}
// Only a person who checked the provider can settle an unknown outcome.
pub(super) async fn resolve(
    Admin(mut g): Admin,
    Path(id): Path<Uuid>,
    Json(req): Json<Resolution>,
) -> Reply {
    let status = match &*req.action {
        "retry" => "queued",
        "accepted" => "accepted",
        "failed" => "failed",
        _ => return Err(INVALID),
    };
    let current: String =
        sqlx::query_scalar("SELECT status FROM sends WHERE tenant_id=$1 AND send_id=$2 FOR UPDATE")
            .bind(g.tenant)
            .bind(id)
            .fetch_one(&mut *g.tx)
            .await?;
    if current != "unknown" {
        return Err(Error(StatusCode::CONFLICT, "outcome_already_known"));
    }
    sqlx::query(
        "UPDATE sends SET status=$3,error=CASE WHEN $3='failed' THEN 'resolved_by_admin' END,
        content=CASE WHEN $3='queued' THEN content END,data_at=NULL,attempts=CASE WHEN $3='queued' THEN 0 ELSE attempts END,
        next_attempt_at=clock_timestamp(),expires_at=clock_timestamp()+interval '24 hours',updated_at=clock_timestamp()
        WHERE tenant_id=$1 AND send_id=$2",
    )
    .bind(g.tenant)
    .bind(id)
    .bind(status)
    .execute(&mut *g.tx)
    .await?;
    let value = json!({"id":id,"status":status});
    let action = format!("send.resolved.{}", req.action);
    g.change(&action, id.to_string(), value).await
}

// A bounded recovery pass handles only this tenant and mailbox.
pub(super) async fn recover(Admin(mut g): Admin, Path(id): Path<Uuid>) -> Reply {
    sqlx::query("SELECT 1 FROM tenants WHERE tenant_id=$1 FOR UPDATE")
        .bind(g.tenant)
        .fetch_one(&mut *g.tx)
        .await?;
    sqlx::query(
        "SELECT 1 FROM mailboxes WHERE tenant_id=$1 AND mailbox_id=$2 AND active FOR UPDATE",
    )
    .bind(g.tenant)
    .bind(id)
    .fetch_one(&mut *g.tx)
    .await?;
    let held:Vec<Uuid>=sqlx::query_scalar("SELECT object_id FROM mail WHERE tenant_id=$1 AND mailbox_id=$2 AND state='held' ORDER BY received_at,object_id LIMIT 100")
        .bind(g.tenant).bind(id).fetch_all(&mut *g.tx).await?;
    let mut count = 0;
    for obj in held {
        if !crate::inbox::promote(&mut g.tx, g.tenant, id, obj).await? {
            break;
        }
        count += 1;
    }
    let remaining: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mail WHERE tenant_id=$1 AND mailbox_id=$2 AND state='held'",
    )
    .bind(g.tenant)
    .bind(id)
    .fetch_one(&mut *g.tx)
    .await?;
    g.change(
        "mailbox.recovered",
        id.to_string(),
        json!({"released":count,"remaining":remaining}),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn relay_secrets_require_the_right_tenant() {
        let mut req = Relay {
            provider: "resend".into(),
            username: None,
            region: None,
            password: "secret".into(),
            configuration_set: None,
        };
        let (tenant, master) = (Uuid::new_v4(), [42; 32]);
        let secret = credentials(&req).ok().unwrap().to_string();
        let context = |id| relay::context(id, "resend", None);
        let sealed = secrets::seal(&master, &context(tenant), secret.as_bytes()).unwrap();
        assert!(secrets::open(&master, &context(Uuid::new_v4()), &sealed).is_err());
        let opened = secrets::open(&master, &context(tenant), &sealed).unwrap();
        assert_eq!(opened, secret.as_bytes());
        for bad in ["{env:HOME}", "$(x)", "a\"b", "a\\", "a b", "a\nb", ""] {
            req.password = bad.into();
            assert!(credentials(&req).is_err(), "{bad}");
        }
    }
}
