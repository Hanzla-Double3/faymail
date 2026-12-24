//! Hosted mode: sign-up by email link, then a password. Links carry a random
//! token in the URL fragment, so it never reaches server logs. The database
//! keeps only its digest, for one hour and one use.
use super::{accounts, *};
use crate::limit;
use axum::{Extension, response::AppendHeaders};
use std::{
    collections::HashMap,
    net::IpAddr,
    sync::Mutex,
    time::{Duration, Instant},
};

const LINKS_PER_ADDRESS_HOUR: u32 = 10;
static REQUESTS: Mutex<Option<(Instant, HashMap<IpAddr, u32>)>> = Mutex::new(None);

/// Ten link requests per client address and hour, on top of the database's
/// three per email address.
pub(super) fn throttle(client: limit::Client) -> Result<(), Error> {
    let Some(ip) = client.0 else {
        return Ok(());
    };
    let mut guard = REQUESTS.lock().unwrap_or_else(|e| e.into_inner());
    let (started, seen) = guard.get_or_insert_with(|| (Instant::now(), HashMap::new()));
    if started.elapsed() > Duration::from_secs(3600) || seen.len() > 100_000 {
        *started = Instant::now();
        seen.clear();
    }
    let count = seen.entry(ip).or_default();
    *count += 1;
    if *count > LINKS_PER_ADDRESS_HOUR {
        return Err(Error(StatusCode::TOO_MANY_REQUESTS, "too_many_links"));
    }
    Ok(())
}

/// A deliverable address in lowercase, or None.
pub(super) fn email(value: &str) -> Option<String> {
    let value = value.trim().to_ascii_lowercase();
    let (local, domain) = value.rsplit_once('@')?;
    let ok = value.len() <= 254
        && (1..=64).contains(&local.len())
        && !local.starts_with('.')
        && !local.ends_with('.')
        && !local.contains("..")
        && local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+/=?^_`{|}~.-".contains(&b))
        && crate::valid_address(&format!("a@{domain}"));
    ok.then_some(value)
}

fn hosted(app: &App) -> Result<&str, Error> {
    match (&app.site.saas, &app.site.public_url) {
        (true, Some(url)) => Ok(url),
        _ => Err(MISSING),
    }
}

pub(super) fn new_token() -> (String, Vec<u8>) {
    let token = format!("fl_{}", hex::encode(rand::random::<[u8; 32]>()));
    let digest = Sha256::digest(token.as_bytes()).to_vec();
    (token, digest)
}

pub(super) fn token_digest(token: &str) -> Result<Vec<u8>, Error> {
    let secret = token.strip_prefix("fl_").ok_or(INVALID)?;
    if secret.len() != 64 || !secret.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(INVALID);
    }
    Ok(Sha256::digest(token.as_bytes()).to_vec())
}

/// A plan card for the free allowance: it is called free or costs nothing.
/// A card for the trial costs nothing either, and stays while there are trials.
fn free_card(card: &Value, trials: bool) -> bool {
    let text = |key: &str| card[key].as_str().unwrap_or_default().to_lowercase();
    let (name, price) = (text("name"), text("price"));
    if trials && name.contains("trial") {
        return false;
    }
    let free = |text: &str| {
        text.split(|c: char| !c.is_alphanumeric())
            .any(|w| w == "free")
    };
    let mut digits = price.chars().filter(char::is_ascii_digit).peekable();
    free(&name) || free(&price) || (digits.peek().is_some() && digits.all(|d| d == '0'))
}

/// Public facts for the product page and the sign-in screen.
pub(super) async fn info(State(app): State<App>) -> Reply {
    Ok(Json(public_info(&app).await?))
}

pub(super) async fn public_info(app: &App) -> Result<Value, sqlx::Error> {
    let imap = app.site.mail_apps();
    if !app.site.saas {
        return Ok(
            json!({"mode":"self-hosted","name":app.site.name,"imap":imap,"key_signin":app.site.key_signin}),
        );
    }
    let settings: Value = sqlx::query_scalar("SELECT fay_platform_settings()")
        .fetch_one(&app.pool)
        .await?;
    let allowance = |prefix: &str| {
        json!({"quota_bytes":settings[format!("{prefix}_quota_bytes")],
            "daily_recipients":settings[format!("{prefix}_daily_recipients")],
            "mailboxes":settings[format!("{prefix}_mailboxes")],
            "domains":settings[format!("{prefix}_domains")],
            "monthly_recipients":settings[format!("{prefix}_monthly_recipients")]})
    };
    let trial_days = settings["trial_days"].as_i64().unwrap_or(0);
    let free = settings["free_enabled"] == true;
    let mut plans = settings["plans"].clone();
    if let (false, Some(cards)) = (free, plans.as_array_mut()) {
        cards.retain(|card| !free_card(card, trial_days > 0));
    }
    Ok(json!({
        "mode":"saas","name":app.site.name,"imap":imap,"key_signin":app.site.key_signin,
        "signups_open":settings["signups_open"],"trial_days":trial_days,
        "trial":(trial_days > 0).then(|| allowance("trial")),
        "free":free.then(|| allowance("free")),
        "plans":plans,"plans_note":settings["plans_note"],"legal_links":settings["legal_links"],
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Address {
    email: String,
    /// From `faymail signup-invite`: lets this address in while sign-up is closed.
    invite: Option<String>,
}

/// Sends a sign-up link. The answer does not reveal whether an account exists.
pub(super) async fn sign_up(
    State(app): State<App>,
    Extension(client): Extension<limit::Client>,
    Json(req): Json<Address>,
) -> Accepted {
    let url = hosted(&app)?.to_string();
    let address = email(&req.email).ok_or(INVALID)?;
    throttle(client)?;
    // A malformed invite is answered like a wrong one.
    let invite = req.invite.and_then(|token| token_digest(&token).ok());
    let (token, digest) = new_token();
    let status: String = sqlx::query_scalar("SELECT fay_signup_token($1,$2,$3)")
        .bind(&address)
        .bind(&digest)
        .bind(invite)
        .fetch_one(&app.pool)
        .await?;
    let name = &app.site.name;
    let (subject, text) = match status.as_str() {
        "closed" => return Err(Error(StatusCode::FORBIDDEN, "signups_closed")),
        "throttled" => return Err(Error(StatusCode::TOO_MANY_REQUESTS, "too_many_links")),
        "existing" => (
            format!("Your {name} account"),
            format!(
                "Someone asked to create a {name} account for this address, which already has one.\n\n\
                To sign in, open {url}/app and use your password. If you don't have one yet, choose \"Forgot password?\".\n\n\
                If this was not you, you can ignore this message."
            ),
        ),
        _ => (
            format!("Confirm your email for {name}"),
            format!(
                "Open this link to finish creating your {name} account:\n\n{url}/app#/join/{token}\n\n\
                The link works once, within one hour. If you did not ask for it, ignore this message."
            ),
        ),
    };
    let key = format!("faymail-signup-{}", hex::encode(&digest[..16]));
    send::system_urgent(&app, &address, &subject, &text, key).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({"sent":true}))))
}

pub(super) type Accepted = Result<(StatusCode, Json<Value>), Error>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Link {
    token: String,
}

/// The address a sign-up link confirms, and whether it already has a
/// password, so the page asks for the right one.
pub(super) async fn link(State(app): State<App>, Json(req): Json<Link>) -> Reply {
    hosted(&app)?;
    let digest = token_digest(&req.token)?;
    let row: Option<(String, bool)> =
        sqlx::query_as("SELECT email,has_password FROM fay_signup_link($1)")
            .bind(digest)
            .fetch_optional(&app.pool)
            .await?;
    let (email, has_password) = row.ok_or(Error(StatusCode::GONE, "link_expired"))?;
    Ok(Json(json!({"email":email,"has_password":has_password})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Join {
    token: String,
    name: String,
    password: String,
}

/// Uses a sign-up link: creates the tenant and signs its owner in with a
/// password. Someone who already signs in here confirms their password
/// instead of choosing one. An admin key for programs is returned once.
pub(super) async fn join(
    State(app): State<App>,
    Extension(client): Extension<limit::Client>,
    Json(req): Json<Join>,
) -> Result<impl IntoResponse, Error> {
    hosted(&app)?;
    let digest = token_digest(&req.token)?;
    let name = req.name.trim();
    if name.is_empty() || name.chars().count() > 120 || name.chars().any(char::is_control) {
        return Err(INVALID);
    }
    let row: Option<(String, bool)> =
        sqlx::query_as("SELECT email,has_password FROM fay_signup_link($1)")
            .bind(&digest)
            .fetch_optional(&app.pool)
            .await?;
    let (email, has_password) = row.ok_or(Error(StatusCode::GONE, "link_expired"))?;
    let hash = if has_password {
        accounts::throttle(&client)?;
        let stored: Option<String> =
            sqlx::query_scalar("SELECT password_hash FROM fay_identity_password($1)")
                .bind(&email)
                .fetch_optional(&app.pool)
                .await?;
        if req.password.len() > 1024 || !accounts::checks(req.password, stored).await {
            return Err(Error(StatusCode::FORBIDDEN, "wrong_password"));
        }
        None
    } else {
        if let Some(reason) = accounts::weak(&req.password, &email) {
            return Err(Error(StatusCode::BAD_REQUEST, reason));
        }
        Some(accounts::hash_async(req.password).await?)
    };
    let tenant = Uuid::new_v4();
    let mut tx = db::begin(&app.pool, tenant).await?;
    let owner: Option<String> = sqlx::query_scalar("SELECT fay_sign_up($1,$2,$3)")
        .bind(&digest)
        .bind(tenant)
        .bind(name)
        .fetch_one(&mut *tx)
        .await?;
    if owner.is_none() {
        return Err(Error(StatusCode::GONE, "link_expired"));
    }
    let identity: Uuid = sqlx::query_scalar("SELECT fay_owner_identity($1,$2)")
        .bind(&email)
        .bind(hash)
        .fetch_one(&mut *tx)
        .await?;
    let key: Uuid = sqlx::query_scalar(
        "INSERT INTO api_keys(tenant_id,scope,prefix,digest,identity_id) VALUES($1,'admin','sign-in',$2,$3) RETURNING key_id",
    )
    .bind(tenant)
    .bind(Sha256::digest(rand::random::<[u8; 32]>()).to_vec())
    .bind(identity)
    .fetch_one(&mut *tx)
    .await?;
    admin::audit(&mut tx, tenant, Some(key), "tenant.signed_up", &email).await?;
    tx.commit().await?;
    let (cookies, keys) = accounts::open(&app.pool, identity).await?;
    Ok((
        AppendHeaders(cookies),
        Json(json!({"tenant_id":tenant,"keys":keys})),
    ))
}

/// Emails owners a week and a day before a trial ends in a pause, and when
/// the account pauses. Runs in the API, which holds the system send key.
pub(super) async fn trial_notices(app: App) {
    // Tests shorten the wait.
    let every = std::env::var("FAY_TRIAL_NOTICE_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(600);
    loop {
        if let Err(Error(code, e)) = notify_trials(&app).await {
            eprintln!("Trial notices not sent: {code} {e}");
        }
        if let Err(Error(code, e)) = notify_pauses(&app).await {
            eprintln!("Pause notices not sent: {code} {e}");
        }
        tokio::time::sleep(std::time::Duration::from_secs(every)).await;
    }
}

async fn notify_trials(app: &App) -> Result<(), Error> {
    let url = hosted(app)?.to_string();
    type Due = (
        Uuid,
        String,
        String,
        Option<String>,
        Option<String>,
        i64,
        i16,
    );
    let due: Vec<Due> = sqlx::query_as(
        "SELECT tenant_id,owner_email,name,
            to_char(trial_ends_at AT TIME ZONE 'UTC','FMDD FMMonth YYYY'),
            to_char(paused_until AT TIME ZONE 'UTC','FMDD FMMonth YYYY'),
            extract(epoch FROM coalesce(paused_at,trial_ends_at))::bigint,level
            FROM fay_trial_notices()",
    )
    .fetch_all(&app.pool)
    .await?;
    let deletion: Option<i32> =
        sqlx::query_scalar("SELECT (fay_platform_settings()->>'delete_paused_days')::integer")
            .fetch_one(&app.pool)
            .await?;
    for (tenant, address, account, ends, until, stamp, level) in due {
        let (subject, text) =
            trial_text(&app.site.name, &url, &account, ends, until, deletion, level);
        let key = format!("faymail-trial-{tenant}-{level}-{stamp}");
        send::system(app, &address, &subject, &text, key).await?;
        sqlx::query("SELECT fay_trial_noticed($1,$2)")
            .bind(tenant)
            .bind(level)
            .execute(&app.pool)
            .await?;
    }
    Ok(())
}

fn trial_text(
    name: &str,
    url: &str,
    account: &str,
    ends: Option<String>,
    until: Option<String>,
    deletion: Option<i32>,
    level: i16,
) -> (String, String) {
    let ends = ends.unwrap_or_else(|| "soon".into());
    let upgrade = format!("Upgrade from your dashboard: {url}/app");
    match level {
        3 => (
            format!("Your {name} account is paused"),
            format!(
                "Your free trial for {account} has ended, so sending is paused.\n\n\
                {}Mail keeps arriving and you can read it{}. \
                Upgrade to start sending again.\n\n{upgrade}",
                deletion.map_or("Nothing is deleted. ".into(), |days| format!(
                    "Unless you upgrade, the account and all its mail will be deleted {days} days \
                    after the pause began. We will email you 30, 7 and 1 day before. "
                )),
                until.map_or(String::new(), |d| format!(" until {d}"))
            ),
        ),
        2 => (
            format!("Your {name} free trial ends within a day"),
            format!(
                "Your free trial for {account} ends on {ends} (UTC). After that, sending pauses until you upgrade. \
                Your mail and settings are kept.\n\n{upgrade}"
            ),
        ),
        _ => (
            format!("Your {name} free trial ends on {ends}"),
            format!(
                "Your free trial for {account} ends on {ends} (UTC). After that, sending pauses until you upgrade. \
                Your mail and settings are kept.\n\n{upgrade}"
            ),
        ),
    }
}

/// Emails owners before mail-app sign-in stops, 30, 7 and 1 day before a paused
/// account is deleted, and once it has been.
async fn notify_pauses(app: &App) -> Result<(), Error> {
    let url = hosted(app)?.to_string();
    type Due = (
        Uuid,
        String,
        String,
        Option<String>,
        String,
        String,
        i64,
        i16,
    );
    let due: Vec<Due> = sqlx::query_as(
        "SELECT tenant_id,owner_email,name,
            to_char(paused_until AT TIME ZONE 'UTC','FMDD FMMonth YYYY'),
            to_char(deletes_at AT TIME ZONE 'UTC','FMDD FMMonth YYYY'),deletes_at::text,
            extract(epoch FROM paused_at)::bigint,level
            FROM fay_pause_notices()",
    )
    .fetch_all(&app.pool)
    .await?;
    for (tenant, address, account, until, deletes, at, stamp, level) in due {
        let (subject, text) = pause_text(&app.site.name, &url, &account, until, &deletes, level);
        let key = format!("faymail-pause-{tenant}-{level}-{stamp}");
        send::system(app, &address, &subject, &text, key).await?;
        sqlx::query("SELECT fay_pause_noticed($1,$2,$3::timestamptz)")
            .bind(tenant)
            .bind(level)
            .bind(at)
            .execute(&app.pool)
            .await?;
    }
    let deleted: Vec<(Uuid, String, String)> =
        sqlx::query_as("SELECT tenant_id,owner_email,name FROM fay_deleted_notices()")
            .fetch_all(&app.pool)
            .await?;
    for (tenant, address, account) in deleted {
        let name = &app.site.name;
        let text = format!(
            "As we warned, your {name} account {account} was paused for too long without an upgrade, \
            so it has been deleted with all its addresses and mail. This cannot be undone.\n\n\
            You are welcome to sign up again at any time: {url}"
        );
        let key = format!("faymail-deleted-{tenant}");
        send::system(
            app,
            &address,
            &format!("Your {name} account was deleted"),
            &text,
            key,
        )
        .await?;
        sqlx::query("SELECT fay_deleted_noticed($1)")
            .bind(tenant)
            .execute(&app.pool)
            .await?;
    }
    Ok(())
}

fn pause_text(
    name: &str,
    url: &str,
    account: &str,
    until: Option<String>,
    deletes: &str,
    level: i16,
) -> (String, String) {
    let upgrade = format!("Upgrade from your dashboard: {url}/app");
    if level == 1 {
        let until = until.unwrap_or_else(|| "soon".into());
        return (
            format!("Mail apps stop signing in to {name} on {until}"),
            format!(
                "Your account {account} is paused because its free trial ended. On {until} (UTC) \
                its reading period ends: mail apps stop signing in and new mail is turned away. \
                You can still sign in to the dashboard, and upgrading restores everything.\n\n{upgrade}"
            ),
        );
    }
    let when = match level {
        2 => "in 30 days",
        3 => "in 7 days",
        _ => "tomorrow",
    };
    (
        format!("Your {name} account will be deleted {when}"),
        format!(
            "Your account {account} has been paused since its free trial ended. Unless you upgrade, \
            it will be deleted on {deletes} (UTC) with all its addresses and mail. \
            This cannot be undone.\n\n{upgrade}"
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_real_addresses_only() {
        assert_eq!(
            email(" Jane_Doe+x@Example.ORG ").as_deref(),
            Some("jane_doe+x@example.org")
        );
        for bad in [
            "a@b",
            "@x.test",
            "a b@x.test",
            "a\n@x.test",
            "a..b@x.test",
            "a@-x.test",
            "é@x.test",
        ] {
            assert_eq!(email(bad), None, "{bad}");
        }
        assert!(token_digest("fl_00").is_err());
        let (token, digest) = new_token();
        assert_eq!(token_digest(&token).ok(), Some(digest));
    }

    #[test]
    fn free_cards_are_told_from_paid_ones_and_trials() {
        let free = |name: &str, price: &str, trials| {
            free_card(&json!({"name":name,"price":price}), trials)
        };
        for (name, price) in [
            ("Free", "$0"),
            ("Starter", "€0.00"),
            ("Starter", "Free"),
            ("Free forever", ""),
        ] {
            assert!(free(name, price, true), "{name} {price}");
        }
        for (name, price) in [
            ("Business", "$3"),
            ("Team", "$10"),
            ("Tiny", "$0.50"),
            ("Custom", ""),
            ("Freelance", "$5"),
        ] {
            assert!(!free(name, price, true), "{name} {price}");
        }
        assert!(!free("Free trial", "$0", true) && free("Free trial", "$0", false));
    }
}
