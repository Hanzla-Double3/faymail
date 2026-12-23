//! Auto-forward: which addresses a mailbox's mail also goes to, the links by
//! which an outside address confirms or stops it, and the queue. The rules
//! for messages are in `crate::forward`.
use super::{admin::Admin, pages::escape, send, *};
use crate::{
    forward,
    inbox::{self, Stored},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use std::time::Duration;

const MAX_TARGETS: i64 = 5;
/// Confirmation mails an account may send in 24 hours.
const MAX_ASKS: i64 = 10;
const OUTSIDE_OFF: Error = Error(StatusCode::FORBIDDEN, "outside_forwarding_off");
const UNAVAILABLE: Error = Error(StatusCode::CONFLICT, "forwarding_unavailable");
const LOOP: Error = Error(StatusCode::CONFLICT, "forwarding_loop");

/// Forwards one mailbox may send to outside addresses in 24 hours.
fn daily() -> i64 {
    std::env::var("FAY_FORWARD_DAILY")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n| *n >= 0)
        .unwrap_or(500)
}

fn mac(master: &crate::secrets::Master, target: Uuid) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(master).expect("any key length");
    mac.update(b"faymail forward\0");
    mac.update(target.as_bytes());
    mac
}

fn token(master: &crate::secrets::Master, target: Uuid) -> String {
    let mut raw = target.as_bytes().to_vec();
    raw.extend_from_slice(&mac(master, target).finalize().into_bytes()[..16]);
    URL_SAFE_NO_PAD.encode(raw)
}

fn target_of(master: &crate::secrets::Master, token: &str) -> Option<Uuid> {
    let raw = URL_SAFE_NO_PAD.decode(token).ok()?;
    if raw.len() != 32 {
        return None;
    }
    let target = Uuid::from_slice(&raw[..16]).ok()?;
    mac(master, target).verify_truncated_left(&raw[16..]).ok()?;
    Some(target)
}

fn url(app: &App, target: Uuid) -> Option<String> {
    let base = app.site.public_url.as_deref()?;
    Some(format!("{base}/f/{}", token(&app.master, target)))
}

/// Why this account cannot forward to outside addresses, or None when it can.
async fn outside(app: &App, tx: &mut Tx, tenant: Uuid) -> Result<Option<&'static str>, Error> {
    let allowed: Option<bool> =
        sqlx::query_scalar("SELECT forward_outside FROM tenants WHERE tenant_id=$1")
            .bind(tenant)
            .fetch_one(&mut **tx)
            .await?;
    Ok(if !allowed.unwrap_or(!app.site.saas) {
        Some("operator")
    } else if app.site.public_url.is_none() {
        Some("public_url")
    } else if app.site.edge.is_none() {
        Some("edge_hostname")
    } else {
        None
    })
}

async fn view(app: &App, g: &mut Grant, mailbox: Uuid) -> Result<Value, Error> {
    let mut value: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object('mailbox_id',m.mailbox_id,'keep',m.forward_keep,
            'targets',(SELECT coalesce(jsonb_agg(t ORDER BY t.created_at),'[]') FROM
                (SELECT f.target_id,f.address,f.to_mailbox IS NOT NULL AS inside,f.state,f.reason,f.created_at,f.asked_at,f.confirmed_at,
                    f.state='asked' AND f.asked_at<=clock_timestamp()-interval '7 days' AS expired
                FROM forward_targets f WHERE f.tenant_id=$1 AND f.mailbox_id=$2) t),
            'sent_today',(SELECT count(*) FROM sends s WHERE s.tenant_id=$1 AND s.mailbox_id=$2 AND s.forward_target IS NOT NULL
                AND s.created_at>clock_timestamp()-interval '24 hours'),
            'waiting',(SELECT count(*) FROM forward_jobs j WHERE j.tenant_id=$1 AND j.mailbox_id=$2 AND j.state='waiting'),
            'not_forwarded',(SELECT coalesce(jsonb_object_agg(reason,n),'{}') FROM
                (SELECT coalesce(reason,'failed') AS reason,count(*) AS n FROM forward_jobs WHERE tenant_id=$1 AND mailbox_id=$2
                AND state='kept' AND created_at>clock_timestamp()-interval '7 days' GROUP BY 1) k))
        FROM mailboxes m WHERE m.tenant_id=$1 AND m.mailbox_id=$2",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .fetch_one(&mut *g.tx)
    .await?;
    let why = outside(app, &mut g.tx, g.tenant).await?;
    value["outside"] = json!({"available":why.is_none(),"reason":why});
    value["daily_limit"] = json!(daily());
    value["max_targets"] = json!(MAX_TARGETS);
    Ok(value)
}

/// GET /v1/admin/mailboxes/{id}/forwarding
pub(super) async fn get(
    Admin(mut g): Admin,
    State(app): State<App>,
    Path(id): Path<Uuid>,
) -> Reply {
    let value = view(&app, &mut g, id).await?;
    g.finish(value).await
}

/// An entry in Activity, in the caller's transaction.
async fn record(g: &mut Grant, action: &str, subject: &str) -> Result<(), Error> {
    sqlx::query("INSERT INTO audit_events(tenant_id,actor,action,subject) VALUES($1,$2,$3,$4)")
        .bind(g.tenant)
        .bind(g.key)
        .bind(action)
        .bind(subject)
        .execute(&mut *g.tx)
        .await?;
    Ok(())
}

/// Tells the account's owner by email, so a stolen login cannot do it quietly.
async fn notice(
    tx: &mut Tx,
    tenant: Uuid,
    mailbox: Uuid,
    kind: &str,
    address: Option<&str>,
) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO forward_notices(tenant_id,mailbox_id,kind,address) VALUES($1,$2,$3,$4)",
    )
    .bind(tenant)
    .bind(mailbox)
    .bind(kind)
    .bind(address)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    keep: bool,
}

/// PUT /v1/admin/mailboxes/{id}/forwarding: whether forwarded mail also stays.
/// Only mail that arrives from now on follows the change.
pub(super) async fn configure(
    Admin(mut g): Admin,
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(req): Json<Settings>,
) -> Reply {
    let before: (bool, String) = sqlx::query_as(
        "SELECT forward_keep,address FROM mailboxes WHERE tenant_id=$1 AND mailbox_id=$2 FOR UPDATE",
    )
    .bind(g.tenant)
    .bind(id)
    .fetch_one(&mut *g.tx)
    .await?;
    if before.0 != req.keep {
        sqlx::query("UPDATE mailboxes SET forward_keep=$3 WHERE tenant_id=$1 AND mailbox_id=$2")
            .bind(g.tenant)
            .bind(id)
            .bind(req.keep)
            .execute(&mut *g.tx)
            .await?;
        let action = if req.keep {
            "forward.keep_on"
        } else {
            "forward.keep_off"
        };
        record(&mut g, action, &before.1).await?;
        if !req.keep {
            let tenant = g.tenant;
            notice(&mut g.tx, tenant, id, "keep_off", None).await?;
        }
    }
    let value = view(&app, &mut g, id).await?;
    g.finish(value).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Target {
    address: String,
}

/// Why a target was not started. A limit says when it ends.
pub(super) enum Refused {
    Plain(Error),
    Until(Limit),
}

pub(super) struct Limit {
    error: &'static str,
    again_at: String,
    seconds: i64,
    /// The address still has an unanswered confirmation for another mailbox.
    /// Once it agrees there, it can be asked for this one at once.
    confirm_first: bool,
}

impl<E: Into<Error>> From<E> for Refused {
    fn from(e: E) -> Self {
        Self::Plain(e.into())
    }
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        match self {
            Self::Plain(e) => e.into_response(),
            Self::Until(l) => (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, l.seconds.max(1).to_string())],
                Json(
                    json!({"error":l.error,"again_at":l.again_at,"confirm_first":l.confirm_first}),
                ),
            )
                .into_response(),
        }
    }
}

/// The confirmation mail, from the forwarding mailbox itself, so it needs no
/// operator setup. The text is fixed: nothing in it comes from the admin.
async fn ask(
    app: &App,
    mut g: Grant,
    mailbox: Uuid,
    target: Uuid,
    address: &str,
) -> Result<Grant, Refused> {
    // Whoever asked never to be asked again is not asked for any mailbox.
    let blocked: bool = sqlx::query_scalar("SELECT fay_forward_blocked($1)")
        .bind(address)
        .fetch_one(&mut *g.tx)
        .await?;
    if blocked {
        return Err(Error(StatusCode::CONFLICT, "address_declined").into());
    }
    // Queued mail holds the account's lock, so parallel requests take turns.
    sqlx::query("SELECT 1 FROM tenants WHERE tenant_id=$1 FOR UPDATE")
        .bind(g.tenant)
        .execute(&mut *g.tx)
        .await?;
    // One mail a day to an address. One that takes this account's mail already,
    // because it agreed for another mailbox, is asked once a day per mailbox.
    let limit: Option<(bool, String, i64, bool)> = sqlx::query_as(
        "WITH asks AS (SELECT mailbox_id,created_at,recipients[1]=$2 AS same FROM sends WHERE tenant_id=$1
                AND starts_with(idempotency_key,'forward-ask:') AND created_at>clock_timestamp()-interval '24 hours'),
            known AS (SELECT EXISTS(SELECT 1 FROM forward_targets WHERE tenant_id=$1 AND address=$2 AND mailbox_id<>$3
                AND to_mailbox IS NULL AND state='active' AND confirmed_at IS NOT NULL) AS yes),
            ends AS (
                SELECT true AS address,max(created_at)+interval '24 hours' AS at FROM asks,known
                    WHERE same AND (mailbox_id=$3 OR NOT known.yes)
                UNION ALL SELECT false,(array_agg(created_at ORDER BY created_at DESC))[$4]+interval '24 hours' FROM asks)
        SELECT address,to_jsonb(at)#>>'{}',ceil(extract(epoch FROM at-clock_timestamp()))::bigint,
            address AND NOT EXISTS(SELECT 1 FROM asks WHERE same AND mailbox_id=$3)
                AND EXISTS(SELECT 1 FROM forward_targets WHERE tenant_id=$1 AND address=$2 AND mailbox_id<>$3
                    AND state='asked' AND asked_at>clock_timestamp()-interval '7 days')
        FROM ends WHERE at IS NOT NULL ORDER BY at DESC LIMIT 1",
    )
    .bind(g.tenant)
    .bind(address)
    .bind(mailbox)
    .bind(MAX_ASKS as i32)
    .fetch_optional(&mut *g.tx)
    .await?;
    if let Some((same, again_at, seconds, confirm_first)) = limit {
        return Err(Refused::Until(Limit {
            error: if same {
                "asked_today"
            } else {
                "too_many_confirmations"
            },
            again_at,
            seconds,
            confirm_first,
        }));
    }
    let from: String =
        sqlx::query_scalar("SELECT address FROM mailboxes WHERE tenant_id=$1 AND mailbox_id=$2")
            .bind(g.tenant)
            .bind(mailbox)
            .fetch_one(&mut *g.tx)
            .await?;
    let link = url(app, target).ok_or(UNAVAILABLE)?;
    let text = format!(
        "Someone who manages {from} wants mail that arrives there to be forwarded to you at {address}.\n\n\
        To agree, open this link and choose Confirm. It works for 7 days:\n{link}\n\n\
        If you do not want this, do nothing: no mail is forwarded unless you confirm. On the same page you can \
        also choose never to be asked again. Keep this mail: the link also stops the forwarding later.\n"
    );
    sqlx::query(
        "UPDATE forward_targets SET state='asked',reason=NULL,asked_at=clock_timestamp(),confirmed_at=NULL,
        updated_at=clock_timestamp() WHERE tenant_id=$1 AND target_id=$2",
    )
    .bind(g.tenant)
    .bind(target)
    .execute(&mut *g.tx)
    .await?;
    let key = format!("forward-ask:{address}:{}", Uuid::new_v4());
    let subject = format!("Confirm forwarding from {from}");
    send::plain_mail(&mut g, mailbox, &key, address, &subject, &text).await?;
    Ok(g)
}

/// POST /v1/admin/mailboxes/{id}/forwarding/targets
pub(super) async fn add(
    Admin(mut g): Admin,
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(req): Json<Target>,
) -> Result<Json<Value>, Refused> {
    let address = req.address.trim().to_lowercase();
    if send::recipient(&address).is_none() {
        return Err(INVALID.into());
    }
    let own: (String, bool) = sqlx::query_as(
        "SELECT address,receives FROM mailboxes WHERE tenant_id=$1 AND mailbox_id=$2 FOR UPDATE",
    )
    .bind(g.tenant)
    .bind(id)
    .fetch_one(&mut *g.tx)
    .await?;
    if !own.1 {
        return Err(Error(StatusCode::CONFLICT, "mailbox_sends_only").into());
    }
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM forward_targets WHERE tenant_id=$1 AND mailbox_id=$2",
    )
    .bind(g.tenant)
    .bind(id)
    .fetch_one(&mut *g.tx)
    .await?;
    if count >= MAX_TARGETS {
        return Err(Error(StatusCode::CONFLICT, "too_many_targets").into());
    }
    // An address at one of the account's verified domains: whose mailbox is it?
    let inside: Option<Option<Uuid>> = sqlx::query_scalar(
        "SELECT coalesce((SELECT mailbox_id FROM mailboxes WHERE tenant_id=$1 AND address=$2 AND receives),
            (SELECT a.mailbox_id FROM aliases a JOIN mailboxes m USING(tenant_id,mailbox_id)
                WHERE a.tenant_id=$1 AND a.address=$2 AND m.receives),
            CASE WHEN EXISTS(SELECT 1 FROM mailboxes WHERE tenant_id=$1 AND address=$2) THEN NULL ELSE d.catch_all END)
        FROM domains d WHERE d.tenant_id=$1 AND d.domain=split_part($2,'@',2) AND d.verified_at IS NOT NULL",
    )
    .bind(g.tenant)
    .bind(&address)
    .fetch_optional(&mut *g.tx)
    .await?;
    let to = match inside {
        Some(None) => return Err(Error(StatusCode::CONFLICT, "no_such_mailbox").into()),
        Some(to) => to,
        None => None,
    };
    if let Some(to) = to {
        // One account's rules change one at a time, or two requests could
        // close a circle together.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('fay forward '||$1::text,0))")
            .bind(g.tenant)
            .execute(&mut *g.tx)
            .await?;
        let circle: bool = sqlx::query_scalar(
            "WITH RECURSIVE reach(id) AS (SELECT $2::uuid UNION
                SELECT f.to_mailbox FROM forward_targets f JOIN reach r ON f.mailbox_id=r.id
                WHERE f.tenant_id=$1 AND f.to_mailbox IS NOT NULL)
            SELECT EXISTS(SELECT 1 FROM reach WHERE id=$3)",
        )
        .bind(g.tenant)
        .bind(to)
        .bind(id)
        .fetch_one(&mut *g.tx)
        .await?;
        if circle {
            return Err(LOOP.into());
        }
    } else {
        match outside(&app, &mut g.tx, g.tenant).await? {
            None => (),
            Some("operator") => return Err(OUTSIDE_OFF.into()),
            Some(_) => return Err(UNAVAILABLE.into()),
        }
    }
    let target: Uuid = sqlx::query_scalar(
        "INSERT INTO forward_targets(tenant_id,mailbox_id,address,to_mailbox,state,created_by,asked_at)
        VALUES($1,$2,$3,$4,CASE WHEN $4 IS NULL THEN 'asked' ELSE 'active' END,$5,
            CASE WHEN $4 IS NULL THEN clock_timestamp() END) RETURNING target_id",
    )
    .bind(g.tenant)
    .bind(id)
    .bind(&address)
    .bind(to)
    .bind(g.key)
    .fetch_one(&mut *g.tx)
    .await?;
    let tenant = g.tenant;
    notice(&mut g.tx, tenant, id, "added", Some(&address)).await?;
    record(&mut g, "forward.added", &format!("{} to {address}", own.0)).await?;
    if to.is_none() {
        g = ask(&app, g, id, target, &address).await?;
    }
    let value = view(&app, &mut g, id).await?;
    Ok(g.finish(value).await?)
}

type Row = (Uuid, String, Option<Uuid>, String, Option<String>);

async fn target(g: &mut Grant, id: Uuid) -> Result<Row, Error> {
    Ok(sqlx::query_as(
        "SELECT mailbox_id,address,to_mailbox,state,reason FROM forward_targets
        WHERE tenant_id=$1 AND target_id=$2 FOR UPDATE",
    )
    .bind(g.tenant)
    .bind(id)
    .fetch_one(&mut *g.tx)
    .await?)
}

/// DELETE /v1/admin/forwarding/{id}
pub(super) async fn remove(
    Admin(mut g): Admin,
    State(app): State<App>,
    Path(id): Path<Uuid>,
) -> Reply {
    let (mailbox, address, ..) = target(&mut g, id).await?;
    sqlx::query("DELETE FROM forward_targets WHERE tenant_id=$1 AND target_id=$2")
        .bind(g.tenant)
        .bind(id)
        .execute(&mut *g.tx)
        .await?;
    record(&mut g, "forward.removed", &address).await?;
    let value = view(&app, &mut g, mailbox).await?;
    g.finish(value).await
}

/// POST /v1/admin/forwarding/{id}/ask: starts a target again. One that was
/// paused after a bounce goes on at once; any other outside address must
/// confirm, again if it had stopped or reported the mail as spam.
pub(super) async fn again(
    Admin(mut g): Admin,
    State(app): State<App>,
    Path(id): Path<Uuid>,
) -> Result<Json<Value>, Refused> {
    let (mailbox, address, to, state, reason) = target(&mut g, id).await?;
    if to.is_some() || state == "active" {
        return Err(Error(StatusCode::CONFLICT, "already_active").into());
    }
    match outside(&app, &mut g.tx, g.tenant).await? {
        None => (),
        Some("operator") => return Err(OUTSIDE_OFF.into()),
        Some(_) => return Err(UNAVAILABLE.into()),
    }
    record(&mut g, "forward.resumed", &address).await?;
    if state == "paused" && reason.as_deref() == Some("bounced") {
        // The bounce also put the address on the account's suppression list.
        sqlx::query(
            "DELETE FROM suppressions WHERE tenant_id=$1 AND address=$2 AND reason='bounced'",
        )
        .bind(g.tenant)
        .bind(&address)
        .execute(&mut *g.tx)
        .await?;
        sqlx::query(
            "UPDATE forward_targets SET state='active',reason=NULL,updated_at=clock_timestamp()
            WHERE tenant_id=$1 AND target_id=$2",
        )
        .bind(g.tenant)
        .bind(id)
        .execute(&mut *g.tx)
        .await?;
    } else {
        g = ask(&app, g, mailbox, id, &address).await?;
    }
    let value = view(&app, &mut g, mailbox).await?;
    Ok(g.finish(value).await?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Allow {
    outside: bool,
}

/// PUT /v1/platform/tenants/{id}/forwarding: outside targets for one account.
pub(super) async fn allow(
    State(app): State<App>,
    _: platform::Platform,
    Path(tenant): Path<Uuid>,
    Json(req): Json<Allow>,
) -> Reply {
    let known: bool = sqlx::query_scalar("SELECT fay_forward_allow($1,$2)")
        .bind(tenant)
        .bind(req.outside)
        .fetch_one(&app.pool)
        .await?;
    match known {
        true => Ok(Json(json!({"outside":req.outside}))),
        false => Err(MISSING),
    }
}

/// GET /v1/platform/forwarding/declined
pub(super) async fn declined(State(app): State<App>, _: platform::Platform) -> Reply {
    let list: Value = sqlx::query_scalar("SELECT fay_forward_blocks()")
        .fetch_one(&app.pool)
        .await?;
    Ok(Json(json!({"declined":list})))
}

/// DELETE /v1/platform/forwarding/declined/{address}: it may be asked again.
pub(super) async fn undecline(
    State(app): State<App>,
    _: platform::Platform,
    Path(address): Path<String>,
) -> Reply {
    let gone: bool = sqlx::query_scalar("SELECT fay_forward_unblock($1)")
        .bind(address.to_lowercase())
        .fetch_one(&app.pool)
        .await?;
    match gone {
        true => Ok(Json(json!({"removed":true}))),
        false => Err(MISSING),
    }
}

async fn act(app: &App, target: Uuid, action: &str) -> Result<Option<Value>, sqlx::Error> {
    sqlx::query_scalar("SELECT fay_forward_link($1,$2)")
        .bind(target)
        .bind(action)
        .fetch_one(&app.pool)
        .await
}

fn gone(app: &App) -> Response {
    unsubscribe::page(
        StatusCode::NOT_FOUND,
        &app.site.name,
        "This link does not work",
        r#"<p class="text-muted">It may be incomplete, or the forwarding was removed. Then no more mail is forwarded.</p>"#,
    )
}

fn later(app: &App) -> Response {
    unsubscribe::page(
        StatusCode::SERVICE_UNAVAILABLE,
        &app.site.name,
        "Try again shortly",
        r#"<p class="text-muted">Nothing was changed. Please try again in a few minutes.</p>"#,
    )
}

fn button(action: &str, label: &str, class: &str) -> String {
    format!(
        r#"<form method="post"><input type="hidden" name="action" value="{action}"><button class="btn {class}" type="submit">{label}</button></form>"#
    )
}

fn shown(app: &App, found: &Value) -> Response {
    let text = |k: &str| escape(found[k].as_str().unwrap_or_default());
    let (from, to) = (text("mailbox"), text("address"));
    let pair = format!(
        r#"mail for <strong class="wrap-anywhere">{from}</strong> to <strong class="wrap-anywhere">{to}</strong>"#
    );
    let never = button("block", "Never ask me again", "");
    let (title, body) = match found["state"].as_str().unwrap_or_default() {
        "asked" if found["expired"] == true => (
            "This link has expired",
            format!(
                r#"<p>No {pair} is forwarded. Whoever manages {from} can ask you again.</p>{never}"#
            ),
        ),
        "asked" => (
            "Confirm forwarding",
            format!(
                r#"<p>Forward {pair}?</p><p class="text-muted">You can stop it at any time with this link.</p>{}{never}"#,
                button("confirm", "Confirm", "btn-primary")
            ),
        ),
        "stopped" => (
            "Forwarding is stopped",
            format!(r#"<p>No more {pair} is forwarded.</p>{never}"#),
        ),
        "paused" => (
            "Forwarding is paused",
            format!(
                r#"<p>At the moment no {pair} is forwarded.</p>{}"#,
                button("stop", "Stop it for good", "btn-primary")
            ),
        ),
        _ => (
            "Forwarding is on",
            format!(
                r#"<p>New {pair} is forwarded.</p>{}"#,
                button("stop", "Stop forwarding", "btn-primary")
            ),
        ),
    };
    unsubscribe::page(StatusCode::OK, &app.site.name, title, &body)
}

/// GET /f/{token}: shows how it stands. Mail scanners open links, so opening
/// one changes nothing.
pub(super) async fn page(State(app): State<App>, Path(token): Path<String>) -> Response {
    let Some(target) = target_of(&app.master, &token) else {
        return gone(&app);
    };
    match act(&app, target, "look").await {
        Ok(Some(found)) => shown(&app, &found),
        Ok(None) => gone(&app),
        Err(_) => later(&app),
    }
}

/// POST /f/{token}: a button on the page, or a mail app's unsubscribe button,
/// which sends `List-Unsubscribe=One-Click` and stops the forwarding.
pub(super) async fn choose(
    State(app): State<App>,
    Path(token): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let Some(target) = target_of(&app.master, &token) else {
        return gone(&app);
    };
    let chosen = url::form_urlencoded::parse(&body)
        .find(|(k, _)| k == "action")
        .map(|(_, v)| v.into_owned());
    let action = match chosen.as_deref() {
        Some("confirm") => "confirm",
        Some("block") => "block",
        Some("stop") | None => "stop",
        Some(_) => return gone(&app),
    };
    match act(&app, target, action).await {
        Ok(Some(_)) if action == "block" => unsubscribe::page(
            StatusCode::OK,
            &app.site.name,
            "You will not be asked again",
            r#"<p>Nobody on this server can ask to forward mail to your address.</p>"#,
        ),
        Ok(Some(found)) => shown(&app, &found),
        Ok(None) => gone(&app),
        Err(e) => {
            eprintln!("Forwarding link not recorded: {e}");
            later(&app)
        }
    }
}

/// Queues what arrived, moves mail to Trash that was not to be kept, and tells
/// owners. It runs in the API because the links need the master key.
pub(super) async fn run(app: App) {
    let mut last = std::time::Instant::now() - Duration::from_secs(60);
    loop {
        match step(&app).await {
            Ok(true) => continue,
            Ok(false) => (),
            Err(e) => {
                let database = e.is::<sqlx::Error>();
                let text = if database {
                    "database error".into()
                } else {
                    e.to_string()
                };
                eprintln!("Forwarding: {text}");
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
        if let Err(e) = clear(&app).await {
            eprintln!("Forwarded mail not moved to Trash: {e}");
        }
        if last.elapsed() >= Duration::from_secs(10) {
            last = std::time::Instant::now();
            if let Err(e) = tell(&app).await {
                eprintln!("Forwarding notices not sent: {e}");
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[derive(sqlx::FromRow)]
struct Job {
    mailbox_id: Uuid,
    checksum: Vec<u8>,
    sender: String,
    caught: bool,
    old: bool,
    address: String,
    own: String,
    to_mailbox: Option<Uuid>,
    state: String,
    created_by: Uuid,
    allowed: Option<bool>,
    usable: bool,
    today: i64,
}

/// What became of one message for one target.
enum Next {
    Done,
    /// Recorded together with the send.
    Sent,
    Kept(&'static str),
    /// Over a limit, or sending is not possible now.
    Wait(&'static str),
}

async fn step(app: &App) -> anyhow::Result<bool> {
    let Some((tenant, target, object)) =
        sqlx::query_as::<_, (Uuid, Uuid, Uuid)>("SELECT * FROM fay_claim_forward()")
            .fetch_optional(&app.pool)
            .await?
    else {
        return Ok(false);
    };
    let mut tx = db::begin(&app.pool, tenant).await?;
    let job: Option<Job> = sqlx::query_as(
        "SELECT j.mailbox_id,j.checksum,j.sender,j.caught,j.created_at<clock_timestamp()-interval '24 hours' AS old,f.address,m.address AS own,
            f.to_mailbox,f.state,f.created_by,t.forward_outside AS allowed,m.active AND m.receives AS usable,
            (SELECT count(*) FROM sends s WHERE s.tenant_id=$1 AND s.mailbox_id=j.mailbox_id AND s.forward_target IS NOT NULL
                AND s.created_at>clock_timestamp()-interval '24 hours') AS today
        FROM forward_jobs j JOIN forward_targets f USING(tenant_id,target_id) JOIN tenants t USING(tenant_id)
            JOIN mailboxes m ON m.tenant_id=j.tenant_id AND m.mailbox_id=j.mailbox_id
        WHERE j.tenant_id=$1 AND j.target_id=$2 AND j.object_id=$3",
    )
    .bind(tenant)
    .bind(target)
    .bind(object)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    // The target was removed meanwhile.
    let Some(job) = job else {
        return Ok(true);
    };
    let next = decide(app, tenant, target, object, &job).await?;
    let (state, reason) = match next {
        Next::Done => ("done", None),
        Next::Sent => return Ok(true),
        Next::Kept(why) => ("kept", Some(why)),
        Next::Wait(why) => ("waiting", Some(why)),
    };
    let mut tx = db::begin(&app.pool, tenant).await?;
    sqlx::query(
        "UPDATE forward_jobs SET state=$4,reason=$5,lease_expires_at=NULL,
        next_attempt_at=clock_timestamp()+interval '10 minutes'
        WHERE tenant_id=$1 AND target_id=$2 AND object_id=$3 AND state='waiting'",
    )
    .bind(tenant)
    .bind(target)
    .bind(object)
    .bind(state)
    .bind(reason)
    .execute(&mut *tx)
    .await?;
    // Once a day for a mailbox, however much mail is waiting.
    if let Next::Wait(_) = next {
        sqlx::query(
            "INSERT INTO forward_notices(tenant_id,mailbox_id,kind,address,reason) SELECT $1,$2,'limit',$3,$4
            WHERE NOT EXISTS(SELECT 1 FROM forward_notices WHERE tenant_id=$1 AND mailbox_id=$2 AND kind='limit'
                AND created_at>clock_timestamp()-interval '24 hours')",
        )
        .bind(tenant)
        .bind(job.mailbox_id)
        .bind(&job.address)
        .bind(reason)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(true)
}

async fn decide(
    app: &App,
    tenant: Uuid,
    target: Uuid,
    object: Uuid,
    job: &Job,
) -> anyhow::Result<Next> {
    if job.old {
        return Ok(Next::Kept("too_late"));
    }
    if job.state != "active" || !job.usable {
        return Ok(Next::Kept("switched_off"));
    }
    if job.to_mailbox.is_none() && !job.allowed.unwrap_or(!app.site.saas) {
        return Ok(Next::Kept("operator"));
    }
    let found = inbox::stored(&app.pool, &app.store, tenant, job.mailbox_id, &job.checksum).await?;
    let Some(Stored { raw, subject, .. }) = found else {
        return Ok(Next::Kept("deleted"));
    };
    let (mailbox, own, edge) = (job.mailbox_id, job.own.clone(), app.site.edge.clone());
    let (sender, caught) = (job.sender.clone(), job.caught);
    let (raw, why) = tokio::task::spawn_blocking(move || {
        let why = forward::refusal(&raw, mailbox, &own, &sender, caught, edge.as_deref());
        (raw, why)
    })
    .await?;
    if let Some(to) = job.to_mailbox {
        // It stays in the account, so results of the sender checks may be
        // missing. Mail that failed them is still not passed on.
        if let Some(why) = why.filter(|w| *w != "unchecked") {
            return Ok(Next::Kept(why));
        }
        let recovery = std::env::var("FAY_RECOVERY_BYTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(67_108_864);
        let copy = forward::direct(&raw, job.mailbox_id);
        let reply = inbox::keep(
            &app.pool,
            &app.store,
            recovery,
            tenant,
            to,
            &job.sender,
            &copy,
            Some(false),
        )
        .await?;
        return Ok(if reply.starts_with('2') {
            Next::Done
        } else {
            Next::Wait("target_full")
        });
    }
    if let Some(why) = why {
        return Ok(Next::Kept(why));
    }
    if job.today >= daily() {
        return Ok(Next::Wait("forward_limit"));
    }
    let Some(stop) = url(app, target) else {
        return Ok(Next::Wait("public_url"));
    };
    let forward = send::Forward {
        tenant,
        mailbox: job.mailbox_id,
        key: job.created_by,
        target,
        object,
        address: &job.address,
        subject: subject.unwrap_or_default(),
        stop,
    };
    match send::forward(app, forward).await {
        Ok(_) => Ok(Next::Sent),
        Err(Error(StatusCode::INTERNAL_SERVER_ERROR, e)) => anyhow::bail!("not queued: {e}"),
        Err(Error(_, "recipient_suppressed")) => Ok(Next::Kept("recipient_suppressed")),
        Err(Error(_, e)) => Ok(Next::Wait(e)),
    }
}

async fn clear(app: &App) -> anyhow::Result<()> {
    let due: Vec<(Uuid, Uuid, Uuid, Vec<u8>)> =
        sqlx::query_as("SELECT * FROM fay_forward_cleared()")
            .fetch_all(&app.pool)
            .await?;
    for (tenant, mailbox, object, checksum) in due {
        let mut tx = db::begin(&app.pool, tenant).await?;
        let trash: Option<Uuid> = sqlx::query_scalar(
            "SELECT folder_id FROM folders WHERE tenant_id=$1 AND mailbox_id=$2 AND special='trash'",
        )
        .bind(tenant)
        .bind(mailbox)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        let found = inbox::stored(&app.pool, &app.store, tenant, mailbox, &checksum).await?;
        // A person who has moved it since decides where it stays.
        if let (Some(trash), Some(m)) = (trash, found)
            && m.folder.is_none()
        {
            inbox::file(
                &app.pool,
                &app.store,
                tenant,
                mailbox,
                Some(trash),
                &m.raw,
                m.flags,
                Some(m.date),
                Some(m.object),
            )
            .await?;
        }
        let mut tx = db::begin(&app.pool, tenant).await?;
        sqlx::query(
            "UPDATE forward_jobs SET cleared_at=clock_timestamp() WHERE tenant_id=$1 AND mailbox_id=$2 AND object_id=$3",
        )
        .bind(tenant)
        .bind(mailbox)
        .bind(object)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Notice {
    tenant_id: Uuid,
    notice_id: Uuid,
    owner_email: String,
    account: String,
    mailbox: String,
    kind: String,
    address: Option<String>,
    reason: Option<String>,
}

fn words(n: &Notice) -> (String, String) {
    let (from, to) = (&n.mailbox, n.address.as_deref().unwrap_or_default());
    match n.kind.as_str() {
        "added" => (
            format!("Mail for {from} will be forwarded"),
            format!(
                "In {}, an admin added {to} as a forwarding address for {from}. An address outside the account gets \
                nothing until it confirms. If you did not expect this, remove it on the mailbox's page and change \
                your password.",
                n.account
            ),
        ),
        "keep_off" => (
            format!("{from} no longer keeps forwarded mail"),
            format!(
                "In {}, an admin switched off keeping a copy for {from}. New mail moves to Trash once every \
                forwarding address has it. If you did not expect this, switch it on again on the mailbox's page and \
                change your password.",
                n.account
            ),
        ),
        "paused" => (
            format!("Forwarding from {from} is paused"),
            format!(
                "Mail for {from} is no longer forwarded to {to}, because {}. The mail stays in {from}.",
                match n.reason.as_deref() {
                    Some("complained") => "it was reported as spam there",
                    _ => "that address does not exist or refused it",
                }
            ),
        ),
        "stopped" => (
            format!("Forwarding from {from} was stopped"),
            format!("{to} asked for no more mail forwarded from {from}. The mail stays in {from}."),
        ),
        _ => (
            format!("Forwarding from {from} is waiting"),
            format!(
                "Mail for {from} cannot be forwarded to {to} at the moment ({}). It is tried again for 24 hours. \
                After that it is not forwarded and stays in {from}.",
                match n.reason.as_deref() {
                    Some("forward_limit") => "the mailbox reached its daily limit for forwarding",
                    Some("daily_recipient_limit" | "monthly_recipient_limit") =>
                        "the account reached its sending limit",
                    Some("sending_held") => "sending is held",
                    Some("target_full") => "that mailbox is full",
                    _ => "sending is not possible",
                }
            ),
        ),
    }
}

async fn tell(app: &App) -> anyhow::Result<()> {
    if app.site.system_key.is_none() {
        return Ok(());
    }
    let due: Vec<Notice> = sqlx::query_as("SELECT * FROM fay_forward_notices()")
        .fetch_all(&app.pool)
        .await?;
    for n in due {
        let (subject, mut text) = words(&n);
        if let Some(url) = app.site.public_url.as_deref() {
            text.push_str(&format!("\n\nYour dashboard: {url}/app"));
        }
        let key = format!("faymail-forward-{}", n.notice_id);
        if let Err(Error(code, e)) = send::system(app, &n.owner_email, &subject, &text, key).await {
            eprintln!("Forwarding notice not sent: {code} {e}");
            continue;
        }
        sqlx::query("SELECT fay_forward_noticed($1,$2)")
            .bind(n.tenant_id)
            .bind(n.notice_id)
            .execute(&app.pool)
            .await?;
    }
    Ok(())
}

/// `faymail forward-declined [remove ADDRESS]`: addresses that asked never to
/// be asked again, for operators without the platform console.
pub async fn command(args: &[String]) -> anyhow::Result<()> {
    let pool = db::operator().await?;
    match args {
        [] => {
            let list: Vec<(String, String)> = sqlx::query_as(
                "SELECT address,created_at::text FROM forward_blocks ORDER BY created_at DESC",
            )
            .fetch_all(&pool)
            .await?;
            for (address, at) in &list {
                println!("{address}  since {at}");
            }
            println!("{} addresses", list.len());
        }
        [action, address] if action == "remove" => {
            let gone: bool = sqlx::query_scalar("SELECT fay_forward_unblock($1)")
                .bind(address.to_lowercase())
                .fetch_one(&pool)
                .await?;
            anyhow::ensure!(gone, "that address is not on the list");
            println!("{address} can be asked again");
        }
        _ => anyhow::bail!("usage: faymail forward-declined [remove ADDRESS]"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_name_one_target() {
        let master = [3u8; 32];
        let id = Uuid::new_v4();
        let value = token(&master, id);
        assert_eq!(target_of(&master, &value), Some(id));
        assert_eq!(target_of(&[4u8; 32], &value), None);
        // Signed for another purpose.
        assert_eq!(target_of(&master, &opens::token(&master, id)), None);
    }
}
