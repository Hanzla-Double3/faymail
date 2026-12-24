mod accounts;
mod admin;
pub(crate) mod answer;
mod budget;
mod callbacks;
mod connect;
mod forwarding;
mod holds;
mod imports;
mod mail;
mod mcp;
mod notifications;
mod opens;
mod pages;
mod people;
mod platform;
mod reachable;
mod records;
mod resend_sync;
pub(crate) mod send;
mod ses_sync;
mod session;
mod signup;
mod signup_invite;
pub mod submission;
mod two_factor;
mod unsubscribe;
use crate::db::{self, Tx};
pub use accounts::{AppPassword, app_password, invite};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequestParts, Path, State},
    http::{Method, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
    routing::{delete, get, patch, post, put},
};
pub use forwarding::command as forward_declined;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
pub use signup_invite::signup_invite;
use sqlx::PgPool;
use std::{
    env,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
};
use uuid::Uuid;

#[derive(Clone)]
struct App {
    pool: PgPool,
    store: Arc<crate::storage::Store>,
    master: Arc<crate::secrets::Master>,
    sns: Arc<callbacks::Sns>,
    guard: Arc<crate::guard::Guard>,
    vapid: Arc<Option<crate::push::Vapid>>,
    site: Arc<Site>,
    /// Platform sending through the operator's SES, when configured.
    platform: Arc<Option<crate::platform_ses::Config>>,
    /// Platform sending through the operator's Resend, when chosen instead.
    resend: Arc<Option<crate::platform_resend::Config>>,
    /// The signing key of the platform Resend webhook.
    resend_hook: Arc<Option<Vec<u8>>>,
    /// Domain Connect, when the operator has a provider id and key.
    connect: Arc<Option<crate::domain_connect::Config>>,
    /// This router itself, for the MCP tools to call REST routes.
    api: Arc<std::sync::OnceLock<Router>>,
}

/// How this installation presents itself.
struct Site {
    saas: bool,
    name: String,
    /// Base for links in email, without a trailing slash.
    public_url: Option<String>,
    /// A mailbox send key for sign-up and sign-in mail.
    system_key: Option<String>,
    /// IMAP host, port and TLS, when IMAP is offered.
    imap: Option<(String, u16, bool)>,
    /// Ports where mail apps send: TLS from the start, then STARTTLS.
    smtp: (Option<u16>, Option<u16>),
    /// The host that domains' MX records name, when known.
    mx: Option<String>,
    /// The name the mail edge writes in Authentication-Results. Without the
    /// right one, no result is shown.
    edge: Option<String>,
    /// Whether a pasted key may still start a dashboard session.
    key_signin: bool,
    public: pages::Public,
}

impl Site {
    fn configured() -> anyhow::Result<Self> {
        let saas = match env::var("FAY_MODE").as_deref() {
            Err(_) | Ok("" | "self-hosted") => false,
            Ok("saas") => true,
            Ok(other) => anyhow::bail!("FAY_MODE must be self-hosted or saas, not {other}"),
        };
        let public_url = env::var("FAY_PUBLIC_URL")
            .ok()
            .filter(|v| !v.is_empty())
            .map(|v| v.trim_end_matches('/').to_string());
        if let Some(url) = &public_url {
            anyhow::ensure!(
                url.starts_with("https://")
                    || url.starts_with("http://localhost")
                    || url.starts_with("http://127.0.0.1"),
                "FAY_PUBLIC_URL must use https"
            );
        }
        let system_key = env::var("FAY_SYSTEM_SEND_KEY")
            .ok()
            .filter(|v| !v.is_empty());
        if saas {
            anyhow::ensure!(public_url.is_some(), "FAY_MODE=saas needs FAY_PUBLIC_URL");
            if system_key.is_none() {
                eprintln!(
                    "FAY_SYSTEM_SEND_KEY is not set, so sign-up and sign-in links cannot be sent"
                );
            }
        }
        let host = |name: &str| {
            env::var(name)
                .ok()
                .map(|v| v.trim().trim_end_matches('.').to_ascii_lowercase())
                .filter(|v| crate::valid_address(&format!("mx@{v}")))
        };
        Ok(Self {
            saas,
            public: pages::Public::configured(saas)?,
            name: env::var("FAY_PRODUCT_NAME").unwrap_or_else(|_| "FayMail".into()),
            public_url,
            system_key,
            mx: host("FAY_MX_HOST"),
            edge: match env::var("FAY_EDGE_HOSTNAME").as_deref() {
                Err(_) | Ok("") => host("FAY_MX_HOST"),
                Ok(_) => host("FAY_EDGE_HOSTNAME"),
            },
            key_signin: match env::var("FAY_KEY_SIGNIN").as_deref() {
                Err(_) | Ok("" | "on") => true,
                Ok("off") => false,
                Ok(other) => anyhow::bail!("FAY_KEY_SIGNIN must be on or off, not {other}"),
            },
            imap: crate::imap::public()?,
            smtp: match crate::imap::enabled()? {
                true => crate::imap::submission_ports()?,
                false => (None, None),
            },
        })
    }

    /// Settings for mail apps, when this installation offers them.
    fn mail_apps(&self) -> Value {
        let (tls, starttls) = self.smtp;
        json!(self.imap.as_ref().map(|(host, port, imap_tls)| json!({
            "host":host,"port":port,"tls":imap_tls,
            "smtp":{"tls_port":tls,"starttls_port":starttls},
        })))
    }

    fn access(&self) -> Value {
        json!({"mode":if self.saas {"saas"} else {"self-hosted"},"imap":self.mail_apps(),"key_signin":self.key_signin,
            "name":self.name,"mx":self.mx,"public_url":self.public_url})
    }
}

struct Error(StatusCode, &'static str);
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":self.1}))).into_response()
    }
}
impl From<sqlx::Error> for Error {
    fn from(err: sqlx::Error) -> Self {
        match err {
            sqlx::Error::RowNotFound => MISSING,
            sqlx::Error::Database(e) if e.is_unique_violation() => {
                Error(StatusCode::CONFLICT, "already_exists")
            }
            sqlx::Error::Database(e) if e.is_check_violation() => INVALID,
            // Data exceptions, such as a time that does not parse.
            sqlx::Error::Database(e) if e.code().is_some_and(|c| c.starts_with("22")) => INVALID,
            other => {
                eprintln!(
                    "database error: {:?}",
                    other.as_database_error().and_then(|e| e.code())
                );
                Error(StatusCode::INTERNAL_SERVER_ERROR, "database_error")
            }
        }
    }
}
const INVALID: Error = Error(StatusCode::BAD_REQUEST, "invalid_request");
const MISSING: Error = Error(StatusCode::NOT_FOUND, "not_found");
const DENIED: Error = Error(StatusCode::FORBIDDEN, "insufficient_scope");
const SEALING: Error = Error(StatusCode::INTERNAL_SERVER_ERROR, "encryption_failed");
const UNAUTHORIZED: Error = Error(StatusCode::UNAUTHORIZED, "invalid_key");
const SUSPENDED: Error = Error(StatusCode::FORBIDDEN, "account_suspended");
const PAUSED: Error = Error(StatusCode::PAYMENT_REQUIRED, "account_paused");
type Reply = Result<Json<Value>, Error>;

/// The scope of a key that both reads and sends as its mailbox.
const READ_SEND: &str = "mail:read_send";

struct Grant {
    tx: Tx,
    tenant: Uuid,
    key: Uuid,
    mailbox: Option<Uuid>,
    scope: String,
    push: bool,
    paused: Pause,
}

/// A paused account keeps its mail. Until `paused_until` it may still read.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Pause {
    No,
    Reading,
    Closed,
}

impl Pause {
    /// What a paused account may still do: sign in, look, and read mail
    /// until its grace period ends. Sending and changes wait for an upgrade.
    fn allows(self, scope: &str, method: &Method, path: &str) -> bool {
        let always = path == "/v1/me" || path == "/v1/session" || path.ends_with("/access");
        match self {
            Pause::No => true,
            _ if always => true,
            // A key that reads and sends follows the rule for what it is doing.
            _ if scope == "mail:read"
                || (matches!(scope, READ_SEND | answer::REPLY)
                    && !path.starts_with("/v1/send")) =>
            {
                self == Pause::Reading
            }
            _ => method == Method::GET,
        }
    }
}

impl FromRequestParts<App> for Grant {
    type Rejection = Error;
    async fn from_request_parts(parts: &mut Parts, state: &App) -> Result<Self, Error> {
        // An explicit key always wins over a dashboard session.
        if let Some(value) = parts.headers.get(header::AUTHORIZATION) {
            let token = value
                .to_str()
                .ok()
                .and_then(|v| v.strip_prefix("Bearer "))
                .ok_or(UNAUTHORIZED)?;
            return Self::open(&state.pool, "fm_", token, None)
                .await?
                .admit(&parts.method, parts.uri.path());
        }
        let (key, token) = session::selected(&parts.headers).ok_or(UNAUTHORIZED)?;
        Self::from_session(&state.pool, key, token)
            .await?
            .admit(&parts.method, parts.uri.path())
    }
}

impl Grant {
    /// When the account is paused: since when, until when it may read, and
    /// where to upgrade, with this tenant added to the link.
    async fn pause(&mut self) -> Result<Value, sqlx::Error> {
        if self.paused == Pause::No {
            return Ok(Value::Null);
        }
        let (since, until, upgrade, deletes): (Value, Value, Option<String>, Value) = sqlx::query_as(
            "SELECT to_jsonb(paused_at),to_jsonb(paused_until),s->>'upgrade_url',
                coalesce(to_jsonb(CASE WHEN plan='trial' AND s->'delete_paused_days'<>'null'
                    THEN coalesce(delete_after,paused_at+(s->>'delete_paused_days')::integer*interval '1 day') END),'null')
            FROM tenants,fay_platform_settings() s WHERE tenant_id=$1",
        )
        .bind(self.tenant)
        .fetch_one(&mut *self.tx)
        .await?;
        let upgrade = upgrade.map(|u| {
            let join = if u.contains('?') { '&' } else { '?' };
            format!("{u}{join}tenant={}", self.tenant)
        });
        Ok(
            json!({"since":since,"reading_until":until,"upgrade_url":upgrade,"deletes_at":deletes,
            "reading":self.paused == Pause::Reading}),
        )
    }

    /// When sending is held: since when, why, and the numbers behind it.
    async fn held(&mut self) -> Result<Value, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT coalesce(send_hold||jsonb_build_object('since',send_held_at),'null') FROM tenants WHERE tenant_id=$1",
        )
        .bind(self.tenant)
        .fetch_one(&mut *self.tx)
        .await
    }

    fn admit(self, method: &Method, path: &str) -> Result<Self, Error> {
        if self.paused.allows(&self.scope, method, path) {
            Ok(self)
        } else {
            Err(PAUSED)
        }
    }

    async fn from_session(pool: &PgPool, key: Uuid, token: &str) -> Result<Self, Error> {
        Self::open(pool, "fs_", token, Some(key)).await
    }

    /// `session` names the expected key when the token is a session's.
    async fn open(
        pool: &PgPool,
        prefix: &str,
        token: &str,
        session: Option<Uuid>,
    ) -> Result<Self, Error> {
        let (id, secret) = token
            .strip_prefix(prefix)
            .and_then(|v| v.split_once('_'))
            .ok_or(UNAUTHORIZED)?;
        let tenant = Uuid::parse_str(id).map_err(|_| UNAUTHORIZED)?;
        if secret.len() != 64 || !secret.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(UNAUTHORIZED);
        }
        let mut tx = db::begin(pool, tenant).await?;
        let (key,mailbox,scope,push,suspended,paused)=sqlx::query_as::<_,(Uuid,Option<Uuid>,String,bool,bool,i16)>(
            "UPDATE api_keys k SET last_used_at=now() WHERE tenant_id=$1
            AND CASE WHEN $3::uuid IS NULL THEN digest=$2 ELSE key_id=$3 AND EXISTS(SELECT 1 FROM sessions s
                WHERE s.tenant_id=k.tenant_id AND s.key_id=k.key_id AND s.digest=$2 AND s.expires_at>now()) END
            AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at>now())
            AND (mailbox_id IS NULL OR EXISTS(SELECT 1 FROM mailboxes m WHERE m.tenant_id=k.tenant_id AND m.mailbox_id=k.mailbox_id AND active))
            RETURNING key_id,mailbox_id,scope,push_register,
                (SELECT suspended_at IS NOT NULL FROM tenants t WHERE t.tenant_id=k.tenant_id),
                (SELECT CASE WHEN paused_at IS NULL THEN 0 WHEN paused_until>now() THEN 1 ELSE 2 END::int2
                    FROM tenants t WHERE t.tenant_id=k.tenant_id)")
            .bind(tenant).bind(Sha256::digest(token.as_bytes()).to_vec()).bind(session).fetch_optional(&mut *tx).await?.ok_or(UNAUTHORIZED)?;
        // A suspended account keeps receiving mail but can do nothing else.
        if suspended {
            return Err(SUSPENDED);
        }
        Ok(Self {
            tx,
            tenant,
            key,
            mailbox,
            scope,
            push,
            paused: match paused {
                0 => Pause::No,
                1 => Pause::Reading,
                _ => Pause::Closed,
            },
        })
    }

    async fn finish(self, value: Value) -> Reply {
        self.tx.commit().await?;
        Ok(Json(value))
    }
    fn require(&self, mailbox: Uuid, scope: &str) -> Result<(), Error> {
        if self.mailbox != Some(mailbox) {
            return Err(MISSING);
        }
        // What a key that may only answer can send is checked when it queues.
        let both = matches!(&*self.scope, READ_SEND | answer::REPLY)
            && matches!(scope, "mail:read" | "mail:send");
        if self.scope != scope && !both && !(scope == "push:register" && self.push) {
            return Err(DENIED);
        }
        Ok(())
    }
}

/// For the process supervisor. Confirms that the database answers.
async fn healthz(State(app): State<App>) -> Reply {
    sqlx::query("SELECT 1").execute(&app.pool).await?;
    Ok(Json(json!({"status":"ok"})))
}

fn address() -> anyhow::Result<SocketAddr> {
    let set = |name| env::var(name).ok().filter(|v| !v.is_empty());
    let port = set("FAY_API_PORT").map_or(Ok(8080), |v| v.parse())?;
    Ok(SocketAddr::new(host(set("FAY_API_HOST").as_deref())?, port))
}

/// The API speaks plain HTTP, so it must never listen on a public address. That
/// rules out the wildcard address too, because it includes every public one.
fn host(value: Option<&str>) -> anyhow::Result<IpAddr> {
    let Some(value) = value else {
        return Ok(Ipv4Addr::LOCALHOST.into());
    };
    let ip: IpAddr = value
        .parse()
        .map_err(|_| anyhow::anyhow!("FAY_API_HOST must be an IP address"))?;
    let private = match ip {
        // 100.64.0.0/10 is shared address space, used by overlay networks.
        IpAddr::V4(v4) => v4.is_private() || (v4.octets()[0] == 100 && v4.octets()[1] & 0xc0 == 64),
        IpAddr::V6(v6) => v6.is_unique_local(),
    };
    anyhow::ensure!(
        ip.is_loopback() || private,
        "FAY_API_HOST must be a loopback or private address, not {ip}"
    );
    Ok(ip)
}

pub async fn health_check() -> anyhow::Result<()> {
    let url = format!("http://{}/healthz", address()?);
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(5))
        .build()?;
    client.get(url).send().await?.error_for_status()?;
    Ok(())
}

async fn me(mut g: Grant) -> Reply {
    let paused = g.pause().await?;
    let held = g.held().await?;
    let result = json!({"tenant_id":g.tenant,"key_id":g.key,"mailbox_id":g.mailbox,"scope":g.scope,
        "push_register":g.push,"paused":paused,"sending_held":held});
    g.finish(result).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Access {
    scope: String,
}

// Exercise the same scope and mailbox guard that sync and send will use.
async fn access(mut g: Grant, Path(id): Path<Uuid>, Json(req): Json<Access>) -> Reply {
    if !matches!(
        req.scope.as_str(),
        "mail:send" | "mail:read" | "push:register"
    ) {
        return Err(INVALID);
    }
    g.require(id, &req.scope)?;
    let address: String = sqlx::query_scalar(
        "SELECT address FROM mailboxes WHERE tenant_id=$1 AND mailbox_id=$2 AND active",
    )
    .bind(g.tenant)
    .bind(id)
    .fetch_one(&mut *g.tx)
    .await?;
    g.finish(json!({"address":address,"scope":req.scope})).await
}

pub async fn run() -> anyhow::Result<()> {
    let master = crate::secrets::master()?;
    let resend = crate::platform_resend::Config::configured()?;
    let state = App {
        pool: db::runtime().await?,
        store: Arc::new(crate::storage::Store::configured()?),
        vapid: Arc::new(crate::push::Vapid::configured(&master)?),
        master: Arc::new(master),
        guard: Arc::new(crate::guard::Guard::configured()?),
        sns: Arc::new(callbacks::Sns::new()?),
        site: Arc::new(Site::configured()?),
        platform: Arc::new(crate::platform_ses::Config::configured()?),
        resend: Arc::new(resend.clone()),
        resend_hook: Arc::new(match &resend {
            Some(config) => config.webhook_key()?,
            None => None,
        }),
        connect: Arc::new(crate::domain_connect::Config::configured()?),
        api: Arc::default(),
    };
    anyhow::ensure!(
        state.connect.is_none() || state.site.public_url.is_some(),
        "FAY_DOMAIN_CONNECT_ID needs FAY_PUBLIC_URL for the return link"
    );
    let api = state.api.clone();
    let saas = state.site.saas;
    if saas && state.site.system_key.is_some() {
        tokio::spawn(signup::trial_notices(state.clone()));
    }
    if crate::import::configured() {
        crate::import::client::warn_test_bypass("api");
        tokio::spawn(imports::notices(state.clone()));
    }
    tokio::spawn(forwarding::run(state.clone()));
    if state.site.system_key.is_some() && (state.platform.is_some() || state.resend.is_some()) {
        tokio::spawn(records::reminders(state.clone()));
    }
    if saas {
        tokio::spawn(holds::run(state.clone()));
        tokio::spawn(budget::run(state.clone()));
    }
    if let Some(config) = state.platform.as_ref().clone() {
        match config.client()? {
            Some(client) => {
                tokio::spawn(ses_sync::run(state.clone(), config, client));
            }
            None => eprintln!(
                "Platform SES has no FAY_PLATFORM_SES_KEYS_FILE, so new domains cannot send through it"
            ),
        }
    }
    if let Some(config) = state.resend.as_ref().clone() {
        let client = config.client()?;
        let holds: bool = sqlx::query_scalar(
            "SELECT s->>'hold_bounce_percent' IS NOT NULL OR s->>'hold_complaint_percent' IS NOT NULL FROM fay_platform_settings() s",
        )
        .fetch_one(&state.pool)
        .await?;
        if !holds {
            eprintln!(
                "Platform Resend runs without bounce or complaint holds. Set one on Platform settings: Resend counts every tenant against your account"
            );
        }
        if state.resend_hook.is_none() {
            eprintln!(
                "Platform Resend has no FAY_PLATFORM_RESEND_WEBHOOK_SECRET_FILE, so delivery reports and bounces are not recorded"
            );
        }
        tokio::spawn(resend_sync::run(state.clone(), config, client));
    }
    let router = Router::new()
        .route("/healthz", get(healthz))
        .route("/o/{token}", get(opens::load))
        .route("/u/{token}", get(unsubscribe::ask).post(unsubscribe::leave))
        .route("/f/{token}", get(forwarding::page).post(forwarding::choose))
        .route(
            "/v1/admin/mailboxes/{id}/forwarding",
            get(forwarding::get).put(forwarding::configure),
        )
        .route(
            "/v1/admin/mailboxes/{id}/forwarding/targets",
            post(forwarding::add),
        )
        .route("/v1/admin/forwarding/{id}", delete(forwarding::remove))
        .route("/v1/admin/forwarding/{id}/again", post(forwarding::again))
        .route(
            "/v1/platform/tenants/{id}/forwarding",
            put(forwarding::allow),
        )
        .route(
            "/v1/platform/forwarding/declined",
            get(forwarding::declined),
        )
        .route(
            "/v1/platform/forwarding/declined/{address}",
            delete(forwarding::undecline),
        )
        .route("/v1/domain-connect/return", get(connect::back))
        .route("/v1/admin/domains/{domain}/connect", get(connect::offer))
        .route("/v1/admin/domains/{domain}/records", get(records::show))
        .route(
            "/mcp",
            post(mcp::handle)
                .get(mcp::stream)
                .layer(DefaultBodyLimit::max(2 * 1024 * 1024)),
        )
        .route("/v1/me", get(me))
        .route(
            "/v1/session",
            post(session::create)
                .get(session::list)
                .delete(session::end),
        )
        .route("/v1/mail", get(mail::list))
        .route("/v1/mail/sync", post(mail::sync))
        .route(
            "/v1/mail/folders",
            get(mail::folders).post(mail::create_folder),
        )
        .route(
            "/v1/mail/folders/{id}",
            patch(mail::rename_folder).delete(mail::delete_folder),
        )
        .route("/v1/mail/{id}", get(mail::detail).delete(mail::remove))
        .route("/v1/mail/{id}/move", post(mail::relocate))
        .route("/v1/mail/{id}/seen", put(mail::seen))
        .route("/v1/mail/{id}/raw", get(mail::raw))
        .route("/v1/mail/{id}/attachments/{part}", get(mail::attachment))
        .route("/v1/admin/mailboxes/{id}/recover", post(admin::recover))
        .route("/v1/mailboxes/{id}/access", post(access))
        .route("/v1/admin", get(admin::overview))
        .route("/v1/admin/quota", put(admin::quota))
        .route("/v1/admin/domains", post(admin::domain))
        .route("/v1/admin/domains/{domain}/verify", post(admin::verify))
        .route(
            "/v1/admin/domains/{domain}/catch-all",
            put(admin::catch_all),
        )
        .route("/v1/admin/aliases", post(admin::alias))
        .route("/v1/admin/aliases/{id}", delete(admin::unalias))
        .route("/v1/admin/mailboxes", post(admin::mailbox))
        .route("/v1/admin/mailboxes/{id}", put(admin::update))
        .route(
            "/v1/admin/mailboxes/{id}/notifications",
            put(notifications::configure),
        )
        .route("/v1/admin/notifications", get(notifications::history))
        .route(
            "/v1/admin/notifications/{id}/replay",
            post(notifications::replay),
        )
        .route("/v1/push/key", get(notifications::push_key))
        .route("/v1/push/subscriptions", post(notifications::subscribe))
        .route(
            "/v1/push/subscriptions/{id}",
            delete(notifications::unsubscribe),
        )
        .route("/v1/admin/relay", put(admin::relay))
        .route("/v1/admin/keys", post(admin::issue))
        .route("/v1/admin/keys/admin", post(admin::admin_key))
        .route("/v1/admin/keys/{id}", delete(admin::revoke))
        .route("/v1/admin/sending", put(admin::sending))
        .route("/v1/admin/budget", get(budget::get).put(budget::set))
        .route("/v1/admin/imports/presets", get(imports::presets))
        .route(
            "/v1/admin/mailboxes/{id}/imports",
            get(imports::list).post(imports::start),
        )
        .route(
            "/v1/admin/mailboxes/{id}/imports/check",
            post(imports::check),
        )
        .route(
            "/v1/admin/imports/{id}",
            get(imports::get).delete(imports::cancel),
        )
        .route("/v1/admin/imports/{id}/failures", get(imports::failures))
        .route(
            "/v1/admin/imports/{id}/failures/{failure}/message",
            get(imports::message),
        )
        .route("/v1/admin/imports/{id}/retry", post(imports::retry))
        .route("/v1/admin/imports/{id}/resume", post(imports::resume))
        .route("/v1/admin/imports/{id}/finish", post(imports::finish))
        .route("/v1/admin/imports/{id}/password", put(imports::password))
        .route(
            "/v1/admin/mailboxes/{id}/uploads",
            post(imports::upload_create),
        )
        .route(
            "/v1/admin/imports/{id}/pieces/{n}",
            put(imports::upload_piece).layer(DefaultBodyLimit::max(9 * 1024 * 1024)),
        )
        .route(
            "/v1/admin/imports/{id}/complete",
            post(imports::upload_complete),
        )
        .route("/v1/admin/imports/{id}/start", post(imports::upload_start))
        .route("/v1/admin/sends", get(opens::sends))
        .route("/v1/admin/sends/{id}", get(opens::send))
        .route("/v1/admin/server", get(admin::server))
        .route("/v1/admin/callbacks", put(admin::callbacks))
        .route("/v1/admin/suppressions", post(admin::suppress))
        .route(
            "/v1/admin/suppressions/{address}",
            delete(admin::unsuppress),
        )
        .route("/v1/admin/sends/{id}/cancel", post(opens::cancel))
        .route("/v1/admin/sends/{id}/resolve", post(admin::resolve))
        // Reads its own larger body after checking the key.
        .route("/v1/send", post(send::submit).get(send::list))
        .route("/v1/send/batch", post(send::batch))
        .route("/v1/send/{id}", get(send::status))
        .route("/v1/send/{id}/cancel", post(send::cancel))
        .route("/v1/info", get(signup::info))
        .route("/v1/signup", post(signup::sign_up))
        .route("/v1/signup/link", post(signup::link))
        .route("/v1/signup/complete", post(signup::join))
        .route("/v1/signin", post(accounts::sign_in))
        .route("/v1/signin/code", post(two_factor::sign_in))
        .route("/v1/password", post(accounts::set_password))
        .route("/v1/password/link", post(accounts::link))
        .route("/v1/password/forgot", post(accounts::forgot))
        .route("/v1/platform/identities", get(accounts::identities))
        .route(
            "/v1/platform/identities/{id}/two-factor",
            delete(two_factor::platform_reset),
        )
        .route("/v1/account", get(people::account))
        .route("/v1/account/password", put(people::password))
        .route("/v1/account/recovery", put(people::recovery))
        .route(
            "/v1/account/two-factor",
            post(two_factor::enable).delete(two_factor::disable),
        )
        .route("/v1/account/two-factor/start", post(two_factor::start))
        .route("/v1/account/backup-codes", post(two_factor::regenerate))
        .route("/v1/admin/people", post(people::add))
        .route("/v1/admin/people/{id}", delete(people::remove))
        .route("/v1/admin/people/{id}/link", post(people::send_link))
        .route(
            "/v1/admin/people/{id}/two-factor",
            delete(two_factor::reset),
        )
        .route(
            "/v1/platform/session",
            post(platform::open).delete(platform::close),
        )
        .route(
            "/v1/platform/settings",
            get(platform::settings).put(platform::configure),
        )
        .route("/v1/platform/overview", get(platform::overview))
        .route("/v1/platform/tenants", get(platform::tenants))
        .route("/v1/platform/packs", get(platform::packs))
        .route("/v1/platform/tenants/{id}", put(platform::update))
        .route("/v1/platform/tenants/{id}/sending", get(platform::sending))
        .route(
            "/v1/platform/tenants/{id}/relay",
            put(platform::relay).delete(platform::unrelay),
        )
        .route(
            "/v1/platform/tenants/{id}/callbacks",
            put(platform::callbacks),
        )
        .route("/v1/platform/server", get(platform::server))
        .route(
            "/v1/callbacks/resend/{tenant}",
            post(callbacks::resend).layer(DefaultBodyLimit::max(524288)),
        )
        .route(
            "/v1/callbacks/ses/{tenant}",
            post(callbacks::ses).layer(DefaultBodyLimit::max(524288)),
        )
        .route(
            "/v1/callbacks/ses-platform",
            post(callbacks::ses_platform).layer(DefaultBodyLimit::max(524288)),
        )
        .route(
            "/v1/callbacks/resend-platform",
            post(callbacks::resend_platform).layer(DefaultBodyLimit::max(524288)),
        )
        .layer(DefaultBodyLimit::max(16384))
        .layer(axum::middleware::map_response(
            |mut response: Response| async move {
                crate::web::no_store(&mut response);
                response
            },
        ))
        .with_state(state.clone());
    // Internal calls skip the per-address limit; the /mcp request itself passed it.
    api.set(router.clone()).ok();
    let router = router
        .merge(crate::web::router(saas))
        .merge(pages::router(saas).with_state(state.clone()))
        .layer(axum::middleware::from_fn_with_state(state, pages::noindex))
        .layer(axum::middleware::from_fn_with_state(
            crate::limit::Limit::configured()?,
            crate::limit::enforce,
        ));
    let listener = tokio::net::TcpListener::bind(address()?).await?;
    println!("FayMail listening on {}", listener.local_addr()?);
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(crate::stopped())
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn never_listens_on_a_public_address() {
        for good in [
            "127.0.0.1",
            "::1",
            "172.18.0.1",
            "10.0.0.5",
            "192.168.1.2",
            "100.64.0.1",
            "fd00::1",
        ] {
            assert_eq!(super::host(Some(good)).unwrap().to_string(), good);
        }
        for bad in [
            "0.0.0.0",
            "::",
            "203.0.113.9",
            "100.128.0.1",
            "2001:db8::1",
            "::ffff:0.0.0.0",
            "localhost",
        ] {
            assert!(super::host(Some(bad)).is_err(), "{bad}");
        }
        assert!(super::host(None).unwrap().is_loopback());
    }

    #[test]
    fn compose_passes_every_documented_setting() {
        let compose = include_str!("../compose.prod.yaml");
        for line in include_str!("../.env.example").lines() {
            let line = line.trim_start_matches(['#', ' ']);
            let Some((name, _)) = line.split_once('=') else {
                continue;
            };
            let setting = (name.starts_with("FAY_") || name.starts_with("S3_"))
                && name
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
            // ./deploy reads the first two. In containers, mail is always stored under .local.
            if !setting || ["FAY_EDGE", "FAY_COMPOSE_OVERRIDE", "FAY_STORAGE_DIR"].contains(&name) {
                continue;
            }
            let passed = compose.lines().any(|l| {
                l.trim_start().starts_with(&format!("{name}:"))
                    || l.contains(&format!("${{{name}:"))
            });
            assert!(passed, "compose.prod.yaml does not pass {name}");
        }
    }

    #[test]
    fn openapi_lists_every_route() {
        use std::collections::BTreeSet;
        const METHODS: [&str; 4] = ["get", "post", "put", "delete"];
        let source = include_str!("api.rs");
        let source = &source[..source.find("#[cfg(test)]").unwrap()];
        let mut served = BTreeSet::new();
        for route in source.split(".route(").skip(1) {
            let path = route.split('"').nth(1).unwrap();
            for method in METHODS {
                let used = route
                    .match_indices(&format!("{method}("))
                    .any(|(i, _)| !route[..i].ends_with(|c: char| c.is_alphanumeric() || c == '_'));
                if used {
                    served.insert((path, method));
                }
            }
        }
        let (mut path, mut documented) = ("", BTreeSet::new());
        for line in include_str!("../openapi.yaml").lines() {
            if let Some(name) = line.strip_prefix("  /") {
                path = &line[2..name.len() + 2];
            } else if let Some(method) = line.strip_prefix("    ").and_then(|l| l.strip_suffix(':'))
                && METHODS.contains(&method)
            {
                documented.insert((path, method));
            }
        }
        assert!(served.len() > 30);
        assert_eq!(served, documented);
    }
}
