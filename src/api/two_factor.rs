//! Two-step sign-in. After the password, a six-digit code goes to the
//! person's recovery address (or sign-in address without one), and either
//! that code or one of ten single-use backup codes finishes signing in. It
//! protects dashboard sign-in only: mail apps keep using the password.
use super::{
    accounts,
    admin::Admin,
    people::{self, Me},
    *,
};
use axum::{Extension, http::HeaderMap, response::AppendHeaders};
use rand::Rng;

pub(super) const WRONG_CODE: Error = Error(StatusCode::FORBIDDEN, "wrong_code");
const CODE_EXPIRED: Error = Error(StatusCode::GONE, "code_expired");
const OFF: Error = Error(StatusCode::CONFLICT, "two_factor_off");
const PREFIX: &str = "fc_";
/// No 0/o, 1/l/i: easy to read back from paper.
const ALPHABET: &[u8] = b"23456789abcdefghjkmnpqrstuvwxyz";
const BACKUP_CODES: usize = 10;

/// Whether two-step sign-in is on, where codes go and how many backup codes
/// are left.
pub(super) struct Status {
    pub(super) enabled: bool,
    pub(super) send_to: String,
    pub(super) codes_left: i32,
}

pub(super) async fn status(pool: &PgPool, identity: Uuid) -> Result<Status, Error> {
    let (enabled, send_to, codes_left): (bool, String, i32) =
        sqlx::query_as("SELECT enabled,send_to,codes_left FROM fay_two_factor($1)")
            .bind(identity)
            .fetch_one(pool)
            .await?;
    Ok(Status {
        enabled,
        send_to,
        codes_left,
    })
}

fn challenge_digest(token: &str) -> Result<Vec<u8>, Error> {
    let secret = token.strip_prefix(PREFIX).ok_or(INVALID)?;
    if secret.len() != 64 || !secret.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(INVALID);
    }
    Ok(Sha256::digest(token.as_bytes()).to_vec())
}

/// Bound to the challenge, so a stored digest is no help without the token.
fn code_digest(token: &str, code: &str) -> Vec<u8> {
    Sha256::digest(format!("{token}:{code}").as_bytes()).to_vec()
}

fn backup_digest(code: &str) -> Vec<u8> {
    Sha256::digest(code.as_bytes()).to_vec()
}

/// What was typed: a six-digit code or a backup code, ignoring case, spaces
/// and dashes.
enum Entered {
    Code(String),
    Backup(String),
}

fn entered(raw: &str) -> Option<Entered> {
    let s: String = raw
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match s.len() {
        6 if s.bytes().all(|b| b.is_ascii_digit()) => Some(Entered::Code(s)),
        10 if s.bytes().all(|b| ALPHABET.contains(&b)) => Some(Entered::Backup(s)),
        _ => None,
    }
}

/// Ten new backup codes, shown as `abcde-fghjk`, and their digests.
fn backup_codes() -> (Vec<String>, Vec<Vec<u8>>) {
    let mut rng = rand::thread_rng();
    (0..BACKUP_CODES)
        .map(|_| {
            let code: String = (0..10)
                .map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char)
                .collect();
            let digest = backup_digest(&code);
            (format!("{}-{}", &code[..5], &code[5..]), digest)
        })
        .unzip()
}

/// Enough of the address to recognise it.
fn mask(address: &str) -> String {
    match address.split_once('@') {
        Some((local, domain)) => {
            let first: String = local.chars().take(1).collect();
            format!("{first}•••@{domain}")
        }
        None => "•••".into(),
    }
}

/// Starts a challenge and emails its code. The answer carries the challenge
/// token, and where the code went, or why none was sent: backup codes still
/// work then.
pub(super) async fn send_code(
    app: &App,
    identity: Uuid,
    purpose: &str,
    email: &str,
    to: &str,
) -> Result<Value, Error> {
    let token = format!("{PREFIX}{}", hex::encode(rand::random::<[u8; 32]>()));
    let digest = Sha256::digest(token.as_bytes()).to_vec();
    let code = format!("{:06}", rand::thread_rng().gen_range(0..1_000_000));
    let status: String = sqlx::query_scalar("SELECT fay_code_start($1,$2,$3,$4)")
        .bind(identity)
        .bind(purpose)
        .bind(&digest)
        .bind(code_digest(&token, &code))
        .fetch_one(&app.pool)
        .await?;
    let reason = if status == "throttled" {
        Some("too_many_codes")
    } else if app.site.system_key.is_none() {
        Some("mail_unavailable")
    } else {
        let name = &app.site.name;
        let (subject, text) = if purpose == "enable" {
            (
                format!("{code} is your {name} confirmation code"),
                format!(
                    "Enter {code} to turn on two-step sign-in for {email} on {name}. It works for 10 minutes.\n\n\
                    If you did not ask for this, someone knows your password: change it."
                ),
            )
        } else {
            (
                format!("{code} is your {name} sign-in code"),
                format!(
                    "Enter {code} to finish signing in to {name} as {email}. It works for 10 minutes.\n\n\
                    If you did not just sign in, someone knows your password: change it in Your account."
                ),
            )
        };
        let key = format!("faymail-code-{}", hex::encode(&digest[..16]));
        match send::system_urgent(app, to, &subject, &text, key).await {
            Ok(()) => None,
            Err(Error(code, e)) => {
                eprintln!("Sign-in code not queued: {code} {e}");
                Some("mail_unavailable")
            }
        }
    };
    Ok(json!({
        "challenge": token,
        "sent_to": reason.is_none().then(|| mask(to)),
        "reason": reason,
    }))
}

/// Checks a typed code against a challenge. Returns whether it was a backup
/// code, or the error to show. Wrong codes count toward the sign-in lock.
async fn check(
    pool: &PgPool,
    token: &str,
    purpose: &str,
    raw: &str,
) -> Result<(Uuid, bool), Error> {
    let digest = challenge_digest(token)?;
    let (code, backup) = match entered(raw) {
        Some(Entered::Code(c)) => (Some(code_digest(token, &c)), None),
        Some(Entered::Backup(b)) if purpose == "signin" => (None, Some(backup_digest(&b))),
        _ => (None, None),
    };
    let (status, identity): (String, Option<Uuid>) =
        sqlx::query_as("SELECT status,identity_id FROM fay_code_check($1,$2,$3,$4)")
            .bind(digest)
            .bind(purpose)
            .bind(code)
            .bind(&backup)
            .fetch_one(pool)
            .await?;
    let identity = identity.ok_or(CODE_EXPIRED)?;
    if status != "ok" {
        let _: i32 = sqlx::query_scalar("SELECT fay_identity_attempt($1,false)")
            .bind(identity)
            .fetch_one(pool)
            .await?;
        return Err(WRONG_CODE);
    }
    Ok((identity, backup.is_some()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    challenge: String,
    code: String,
}

/// Finishes a sign-in with the emailed code or a backup code.
pub(super) async fn sign_in(
    State(app): State<App>,
    Extension(client): Extension<crate::limit::Client>,
    Json(req): Json<Entry>,
) -> Result<impl IntoResponse, Error> {
    accounts::throttle(&client)?;
    let (identity, backup) = match check(&app.pool, &req.challenge, "signin", &req.code).await {
        Err(e @ Error(_, "wrong_code")) => {
            accounts::failed(&app.pool, &client, 0);
            return Err(e);
        }
        other => other?,
    };
    let _: i32 = sqlx::query_scalar("SELECT fay_identity_attempt($1,true)")
        .bind(identity)
        .fetch_one(&app.pool)
        .await?;
    let (cookies, keys) = accounts::open(&app.pool, identity).await?;
    if keys.is_empty() {
        return Err(accounts::NO_ACCESS);
    }
    let mut body = json!({"keys":keys});
    if backup {
        body["backup_codes_left"] = status(&app.pool, identity).await?.codes_left.into();
    }
    Ok((AppendHeaders(cookies), Json(body)))
}

/// For the account page.
pub(super) async fn describe(app: &App, identity: Uuid) -> Result<Value, Error> {
    let s = status(&app.pool, identity).await?;
    Ok(json!({
        "enabled": s.enabled,
        "backup_codes_left": s.codes_left,
        "available": app.site.system_key.is_some(),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Password {
    password: String,
}

async fn confirmed(app: &App, headers: &HeaderMap, password: String) -> Result<Me, Error> {
    let me = people::me(app, headers).await?;
    people::confirm(app, &me, password).await?;
    Ok(me)
}

/// Sends a code to confirm the address works before turning it on.
pub(super) async fn start(
    State(app): State<App>,
    headers: HeaderMap,
    Json(req): Json<Password>,
) -> Reply {
    if app.site.system_key.is_none() {
        return Err(send::SYSTEM_UNAVAILABLE);
    }
    let me = confirmed(&app, &headers, req.password).await?;
    let s = status(&app.pool, me.identity).await?;
    Ok(Json(
        send_code(&app, me.identity, "enable", &me.email, &s.send_to).await?,
    ))
}

/// Turns it on with the confirmation code. The backup codes are shown once.
pub(super) async fn enable(
    State(app): State<App>,
    headers: HeaderMap,
    Json(req): Json<Entry>,
) -> Reply {
    let me = people::me(&app, &headers).await?;
    let (identity, _) = check(&app.pool, &req.challenge, "enable", &req.code).await?;
    if identity != me.identity {
        return Err(CODE_EXPIRED);
    }
    let (codes, digests) = backup_codes();
    sqlx::query("SELECT fay_two_factor_on($1,$2)")
        .bind(identity)
        .bind(digests)
        .execute(&app.pool)
        .await?;
    Ok(Json(json!({"backup_codes":codes})))
}

/// Replaces the backup codes. The old ones stop working.
pub(super) async fn regenerate(
    State(app): State<App>,
    headers: HeaderMap,
    Json(req): Json<Password>,
) -> Reply {
    let me = confirmed(&app, &headers, req.password).await?;
    if !status(&app.pool, me.identity).await?.enabled {
        return Err(OFF);
    }
    let (codes, digests) = backup_codes();
    sqlx::query("SELECT fay_two_factor_on($1,$2)")
        .bind(me.identity)
        .bind(digests)
        .execute(&app.pool)
        .await?;
    Ok(Json(json!({"backup_codes":codes})))
}

/// Tells the person two-step sign-in was turned off, if mail can be sent.
async fn notify_off(app: &App, identity: Uuid, email: &str, by: &str) {
    let Ok(s) = status(&app.pool, identity).await else {
        return;
    };
    let name = &app.site.name;
    let text = format!(
        "Two-step sign-in for {email} on {name} was turned off {by}. Signing in now needs only the password.\n\n\
        If you did not expect this, change your password and turn two-step sign-in on again in Your account."
    );
    let key = format!(
        "faymail-2fa-off-{}-{}",
        identity.simple(),
        rand::random::<u32>()
    );
    let subject = format!("Two-step sign-in turned off on {name}");
    match send::system(app, &s.send_to, &subject, &text, key).await {
        Err(Error(code, e)) if e != send::SYSTEM_UNAVAILABLE.1 => {
            eprintln!("Two-step notice not queued: {code} {e}");
        }
        _ => (),
    }
}

/// Turns it off for yourself.
pub(super) async fn disable(
    State(app): State<App>,
    headers: HeaderMap,
    Json(req): Json<Password>,
) -> Reply {
    let me = confirmed(&app, &headers, req.password).await?;
    sqlx::query("SELECT fay_two_factor_off($1)")
        .bind(me.identity)
        .execute(&app.pool)
        .await?;
    notify_off(&app, me.identity, &me.email, "from Your account").await;
    Ok(Json(json!({"enabled":false})))
}

/// An admin turns it off for someone who lost their codes. Only for people
/// who sign in to this tenant alone; the operator resets the rest.
pub(super) async fn reset(
    Admin(mut g): Admin,
    State(app): State<App>,
    Path(identity): Path<Uuid>,
) -> Reply {
    let result: String = sqlx::query_scalar("SELECT fay_two_factor_reset($1,$2)")
        .bind(g.tenant)
        .bind(identity)
        .fetch_one(&mut *g.tx)
        .await?;
    match result.as_str() {
        "reset" => (),
        "elsewhere" => return Err(Error(StatusCode::CONFLICT, "signs_in_elsewhere")),
        _ => return Err(MISSING),
    }
    let email: String = sqlx::query_scalar(
        "SELECT email FROM fay_key_identity($1,(SELECT key_id FROM api_keys
            WHERE tenant_id=$1 AND identity_id=$2 AND revoked_at IS NULL LIMIT 1))",
    )
    .bind(g.tenant)
    .bind(identity)
    .fetch_one(&mut *g.tx)
    .await?;
    admin::audit(
        &mut g.tx,
        g.tenant,
        Some(g.key),
        "person.two_factor_reset",
        &email,
    )
    .await?;
    g.tx.commit().await?;
    notify_off(&app, identity, &email, "by an admin").await;
    Ok(Json(json!({"two_factor":false})))
}

/// The operator turns it off for anyone, admins included.
pub(super) async fn platform_reset(
    State(app): State<App>,
    p: platform::Platform,
    Path(identity): Path<Uuid>,
) -> Reply {
    let email: Option<String> = sqlx::query_scalar(
        "SELECT i->>'email' FROM jsonb_array_elements(fay_identities()) i WHERE (i->>'identity_id')::uuid=$1",
    )
    .bind(identity)
    .fetch_optional(&app.pool)
    .await?;
    let email = email.ok_or(MISSING)?;
    sqlx::query("SELECT fay_two_factor_off($1)")
        .bind(identity)
        .execute(&app.pool)
        .await?;
    eprintln!(
        "Two-step sign-in reset by operator: key={} identity={identity}",
        p.key
    );
    notify_off(&app, identity, &email, "by the server operator").await;
    Ok(Json(json!({"two_factor":false})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_codes() {
        assert!(matches!(entered(" 012 345 "), Some(Entered::Code(c)) if c == "012345"));
        let (codes, digests) = backup_codes();
        assert_eq!(codes.len(), 10);
        let typed = codes[0].to_uppercase().replace('-', " ");
        assert!(
            matches!(entered(&typed), Some(Entered::Backup(b)) if backup_digest(&b) == digests[0])
        );
        assert!(entered("12345").is_none());
        assert!(
            entered("0123456789").is_none(),
            "0 and 1 are not in backup codes"
        );
        assert_eq!(mask("ada@example.com"), "a•••@example.com");
    }
}
