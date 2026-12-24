//! Dashboard sign-in with an email address and password. An identity opens
//! the keys bound to it: an admin key per tenant it runs and a platform key
//! if it runs the server. Those keys have no usable token, so they only ever
//! back the same sessions a pasted key would get, and row-level security
//! works as before. API keys stay for programs.
use super::{two_factor, *};
use crate::limit;
use argon2::{
    Algorithm, Argon2, Block, Params, Version,
    password_hash::{Output, ParamsString, PasswordHash, SaltString},
};
use axum::{
    Extension,
    http::{HeaderName, HeaderValue},
    response::AppendHeaders,
};
use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

const WRONG: Error = Error(StatusCode::UNAUTHORIZED, "wrong_password");
const LOCKED: Error = Error(StatusCode::TOO_MANY_REQUESTS, "account_locked");
pub(super) const NO_ACCESS: Error = Error(StatusCode::FORBIDDEN, "no_access");
const EXPIRED: Error = Error(StatusCode::GONE, "link_expired");
const ATTEMPTS_PER_ADDRESS_HOUR: u32 = 60;
static ATTEMPTS: Mutex<Option<(Instant, HashMap<IpAddr, u32>)>> = Mutex::new(None);
/// How long a link from `faymail invite` lasts. Reset links last an hour.
const INVITE_DAYS: i32 = 7;

/// OWASP's argon2id baseline: 19 MiB, two passes, one lane.
const MEMORY_KIB: u32 = 19 * 1024;

fn params() -> Params {
    Params::new(MEMORY_KIB, 2, 1, None).expect("valid argon2 parameters")
}

/// Each hash needs 19 MiB. Freed, the allocator keeps it per thread, so
/// failed logins from many addresses at once grew the IMAP process past a
/// gigabyte. Instead at most two hashes run at a time, each in one of at most
/// two buffers that are kept and reused: 38 MiB at most, however busy.
const HASHERS: usize = 2;
static HASHING: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(HASHERS);
static BLOCKS: Mutex<Vec<Vec<Block>>> = Mutex::new(Vec::new());

/// Runs `work` with a pooled buffer of `count` blocks. A stored hash with
/// other parameters gets a buffer of its own, which is then dropped.
fn with_blocks<T>(count: usize, work: impl FnOnce(&mut [Block]) -> T) -> T {
    let pooled = BLOCKS.lock().unwrap_or_else(|e| e.into_inner()).pop();
    let mut blocks = match pooled {
        Some(b) if b.len() == count => b,
        _ => vec![Block::default(); count],
    };
    let out = work(&mut blocks);
    if count == params().block_count() {
        let mut pool = BLOCKS.lock().unwrap_or_else(|e| e.into_inner());
        if pool.len() < HASHERS {
            pool.push(blocks);
        }
    }
    out
}

/// A PHC string, the same as argon2's own `hash_password` makes.
pub(crate) fn hash(password: &str) -> String {
    let salt = SaltString::encode_b64(&rand::random::<[u8; 16]>()).expect("16-byte salt");
    let mut raw = [0u8; 16];
    let bytes = salt.as_salt().decode_b64(&mut raw).expect("encoded above");
    let params = params();
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params.clone());
    let mut out = [0u8; Params::DEFAULT_OUTPUT_LEN];
    with_blocks(params.block_count(), |blocks| {
        argon
            .hash_password_into_with_memory(password.as_bytes(), bytes, &mut out, blocks)
            .expect("argon2 hashes any input")
    });
    PasswordHash {
        algorithm: Algorithm::Argon2id.ident(),
        version: Some(Version::V0x13.into()),
        params: ParamsString::try_from(&params).expect("valid parameters"),
        salt: Some(salt.as_salt()),
        hash: Some(Output::new(&out).expect("32-byte output")),
    }
    .to_string()
}

fn verify(password: &str, stored: &str) -> bool {
    let check = || -> Option<bool> {
        let parsed = PasswordHash::new(stored).ok()?;
        let algorithm = Algorithm::try_from(parsed.algorithm).ok()?;
        let version = Version::try_from(parsed.version.unwrap_or(0x13)).ok()?;
        let params = Params::try_from(&parsed).ok()?;
        let expected = parsed.hash?;
        let mut raw = [0u8; 64];
        let salt = parsed.salt?.decode_b64(&mut raw).ok()?;
        let mut out = vec![0u8; expected.len()];
        let argon = Argon2::new(algorithm, version, params.clone());
        with_blocks(params.block_count(), |blocks| {
            argon.hash_password_into_with_memory(password.as_bytes(), salt, &mut out, blocks)
        })
        .ok()?;
        // Output compares in constant time.
        Some(Output::new(&out).ok()? == expected)
    };
    check().unwrap_or(false)
}

/// Hashes a new password off the async threads, within the hashing limit.
pub(crate) async fn hash_async(password: String) -> Result<String, Error> {
    let _turn = HASHING.acquire().await.map_err(|_| SEALING)?;
    tokio::task::spawn_blocking(move || hash(&password))
        .await
        .map_err(|_| SEALING)
}

/// Checks a password off the async threads, within the hashing limit.
/// Unknown addresses check against a throwaway hash, so they take as long as
/// known ones.
pub(super) async fn checks(password: String, stored: Option<String>) -> bool {
    static DECOY: OnceLock<String> = OnceLock::new();
    let Ok(_turn) = HASHING.acquire().await else {
        return false;
    };
    tokio::task::spawn_blocking(move || match stored {
        Some(stored) => verify(&password, &stored),
        None => {
            verify(&password, DECOY.get_or_init(|| hash("decoy password")));
            false
        }
    })
    .await
    .unwrap_or(false)
}

fn common() -> &'static HashSet<&'static str> {
    static LIST: OnceLock<HashSet<&'static str>> = OnceLock::new();
    LIST.get_or_init(|| {
        include_str!("../common_passwords.txt")
            .lines()
            .filter(|l| !l.starts_with('#'))
            .collect()
    })
}

/// Why a new password is refused, if it is.
pub(crate) fn weak(password: &str, email: &str) -> Option<&'static str> {
    let length = password.chars().count();
    if length < 12 {
        return Some("password_too_short");
    }
    if length > 128 || password.chars().any(char::is_control) {
        return Some("password_invalid");
    }
    let lower = password.to_lowercase();
    let local = email.split('@').next().unwrap_or_default();
    if lower.contains(email) || (local.len() >= 4 && lower.contains(local)) {
        return Some("password_has_email");
    }
    if common().contains(lower.as_str()) {
        return Some("password_too_common");
    }
    None
}

/// Sixty sign-in attempts per client address and hour, on top of the lock
/// on each identity.
pub(super) fn throttle(client: &limit::Client) -> Result<(), Error> {
    let Some(ip) = client.0 else {
        return Ok(());
    };
    let mut guard = ATTEMPTS.lock().unwrap_or_else(|e| e.into_inner());
    let (started, seen) = guard.get_or_insert_with(|| (Instant::now(), HashMap::new()));
    if started.elapsed() > Duration::from_secs(3600) || seen.len() > 100_000 {
        *started = Instant::now();
        seen.clear();
    }
    let count = seen.entry(ip).or_default();
    *count += 1;
    if *count > ATTEMPTS_PER_ADDRESS_HOUR {
        return Err(Error(StatusCode::TOO_MANY_REQUESTS, "too_many_attempts"));
    }
    Ok(())
}

/// The format fail2ban already reads from the mail-app service. No address.
pub(super) fn failed(pool: &PgPool, client: &limit::Client, failures: i32) {
    crate::counts::failed_signin(pool, crate::counts::Service::Web);
    let ip = client
        .0
        .map_or_else(|| "unknown".into(), |ip| ip.to_string());
    eprintln!("Failed sign-in: service=web ip={ip} failures={failures}");
}

impl Grant {
    /// A key bound to an identity, opened after its password was checked.
    async fn member(pool: &PgPool, tenant: Uuid, key: Uuid) -> Result<Self, Error> {
        let mut tx = db::begin(pool, tenant).await?;
        let (mailbox, scope, push, suspended, paused): (Option<Uuid>, String, bool, bool, i16) =
            sqlx::query_as(
                "SELECT mailbox_id,scope,push_register,
                (SELECT suspended_at IS NOT NULL FROM tenants t WHERE t.tenant_id=k.tenant_id),
                (SELECT CASE WHEN paused_at IS NULL THEN 0 WHEN paused_until>now() THEN 1 ELSE 2 END::int2
                    FROM tenants t WHERE t.tenant_id=k.tenant_id)
                FROM api_keys k WHERE tenant_id=$1 AND key_id=$2 AND identity_id IS NOT NULL
                AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at>now())
                AND (mailbox_id IS NULL OR EXISTS(SELECT 1 FROM mailboxes m
                    WHERE m.tenant_id=k.tenant_id AND m.mailbox_id=k.mailbox_id AND active))",
            )
            .bind(tenant)
            .bind(key)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(UNAUTHORIZED)?;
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
}

type Cookies = Vec<(HeaderName, HeaderValue)>;

/// Opens a session for every key the identity holds. Suspended tenants are
/// left out, as their keys would be.
pub(super) async fn open(pool: &PgPool, identity: Uuid) -> Result<(Cookies, Vec<Value>), Error> {
    let keys: Vec<(Option<Uuid>, Uuid)> =
        sqlx::query_as("SELECT tenant_id,key_id FROM fay_identity_keys($1)")
            .bind(identity)
            .fetch_all(pool)
            .await?;
    let (mut cookies, mut found) = (Vec::new(), Vec::new());
    for (tenant, key) in keys {
        let Some(tenant) = tenant else {
            let token = format!(
                "{}{}",
                platform::SESSION_PREFIX,
                hex::encode(rand::random::<[u8; 32]>())
            );
            sqlx::query("SELECT fay_platform_session($1,$2,true)")
                .bind(key)
                .bind(Sha256::digest(token.as_bytes()).to_vec())
                .execute(pool)
                .await?;
            cookies.push(session::cookie(key, &token, 12 * 3600));
            found.push(platform::describe(key));
            continue;
        };
        let mut g = match Grant::member(pool, tenant, key).await {
            // Mail-app keys open mail apps only, never a browser session.
            Ok(g) if g.scope == "mail:imap" => continue,
            Ok(g) => g,
            Err(Error(StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED, _)) => continue,
            Err(e) => return Err(e),
        };
        cookies.push(session::start(&mut g).await?);
        found.push(g.describe().await?);
        g.tx.commit().await?;
    }
    Ok((cookies, found))
}

/// What a mail-app password opens, when it is a person's password rather
/// than a key.
pub enum AppPassword {
    /// The tenant and the person's mail-app key for that mailbox.
    Found(Uuid, Uuid),
    Locked,
    Invalid,
}

/// Checks a mailbox user's password for IMAP or SMTP. Wrong passwords count
/// toward the same lock as dashboard sign-ins.
pub async fn app_password(
    pool: &PgPool,
    user: &str,
    password: &str,
) -> Result<AppPassword, sqlx::Error> {
    if password.len() > 1024 {
        return Ok(AppPassword::Invalid);
    }
    let row: Option<(Uuid, String, bool)> =
        sqlx::query_as("SELECT identity_id,password_hash,locked FROM fay_identity_password($1)")
            .bind(user)
            .fetch_optional(pool)
            .await?;
    let Some((identity, stored, locked)) = row else {
        checks(password.into(), None).await;
        return Ok(AppPassword::Invalid);
    };
    if locked {
        return Ok(AppPassword::Locked);
    }
    let ok = checks(password.into(), Some(stored)).await;
    let _: i32 = sqlx::query_scalar("SELECT fay_identity_attempt($1,$2)")
        .bind(identity)
        .bind(ok)
        .fetch_one(pool)
        .await?;
    if !ok {
        return Ok(AppPassword::Invalid);
    }
    let keys: Vec<(Option<Uuid>, Uuid)> =
        sqlx::query_as("SELECT tenant_id,key_id FROM fay_identity_keys($1)")
            .bind(identity)
            .fetch_all(pool)
            .await?;
    for (tenant, key) in keys {
        let Some(tenant) = tenant else { continue };
        let mut tx = db::begin(pool, tenant).await?;
        let found: Option<Uuid> = sqlx::query_scalar(
            "SELECT k.key_id FROM api_keys k JOIN mailboxes m USING (tenant_id,mailbox_id)
            WHERE k.tenant_id=$1 AND k.key_id=$2 AND k.scope='mail:imap' AND m.address=$3",
        )
        .bind(tenant)
        .bind(key)
        .bind(user)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        if found.is_some() {
            return Ok(AppPassword::Found(tenant, key));
        }
    }
    Ok(AppPassword::Invalid)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Credentials {
    email: String,
    password: String,
}

/// Signs in with an email address and password. The answer is the same for
/// unknown addresses and wrong passwords.
pub(super) async fn sign_in(
    State(app): State<App>,
    Extension(client): Extension<limit::Client>,
    Json(req): Json<Credentials>,
) -> Result<impl IntoResponse, Error> {
    throttle(&client)?;
    let address = signup::email(&req.email);
    let row: Option<(Uuid, String, bool)> = match &address {
        Some(address) if req.password.len() <= 1024 => {
            sqlx::query_as("SELECT identity_id,password_hash,locked FROM fay_identity_password($1)")
                .bind(address)
                .fetch_optional(&app.pool)
                .await?
        }
        _ => None,
    };
    let Some((identity, stored, locked)) = row else {
        checks(req.password, None).await;
        failed(&app.pool, &client, 0);
        return Err(WRONG);
    };
    if locked {
        failed(&app.pool, &client, 10);
        return Err(LOCKED);
    }
    let ok = checks(req.password, Some(stored)).await;
    // With two-step sign-in, success is recorded once the code is entered.
    let second = match ok {
        true => Some(two_factor::status(&app.pool, identity).await?).filter(|s| s.enabled),
        false => None,
    };
    if let Some(s) = second {
        let email = address.unwrap_or_default();
        let challenge = two_factor::send_code(&app, identity, "signin", &email, &s.send_to).await?;
        return Ok(Json(json!({"two_factor":challenge})).into_response());
    }
    let failures: i32 = sqlx::query_scalar("SELECT fay_identity_attempt($1,$2)")
        .bind(identity)
        .bind(ok)
        .fetch_one(&app.pool)
        .await?;
    if !ok {
        failed(&app.pool, &client, failures);
        return Err(WRONG);
    }
    let (cookies, keys) = open(&app.pool, identity).await?;
    if keys.is_empty() {
        return Err(NO_ACCESS);
    }
    Ok((AppendHeaders(cookies), Json(json!({"keys":keys}))).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Link {
    token: String,
}

/// The address a set-password link is for, so the page can show it.
pub(super) async fn link(State(app): State<App>, Json(req): Json<Link>) -> Reply {
    let digest = signup::token_digest(&req.token)?;
    let email: Option<String> = sqlx::query_scalar("SELECT fay_password_link($1)")
        .bind(digest)
        .fetch_one(&app.pool)
        .await?;
    Ok(Json(json!({"email":email.ok_or(EXPIRED)?})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewPassword {
    token: String,
    password: String,
}

/// Uses a set-password link, ends the identity's other sessions and signs
/// this browser in.
pub(super) async fn set_password(
    State(app): State<App>,
    Json(req): Json<NewPassword>,
) -> Result<impl IntoResponse, Error> {
    let digest = signup::token_digest(&req.token)?;
    let email: Option<String> = sqlx::query_scalar("SELECT fay_password_link($1)")
        .bind(&digest)
        .fetch_one(&app.pool)
        .await?;
    let email = email.ok_or(EXPIRED)?;
    if let Some(reason) = weak(&req.password, &email) {
        return Err(Error(StatusCode::BAD_REQUEST, reason));
    }
    let password = req.password;
    let stored = hash_async(password).await?;
    let identity: Option<Uuid> = sqlx::query_scalar("SELECT fay_set_password($1,$2)")
        .bind(&digest)
        .bind(stored)
        .fetch_one(&app.pool)
        .await?;
    let identity = identity.ok_or(EXPIRED)?;
    // A reset link alone does not pass two-step sign-in.
    if two_factor::status(&app.pool, identity).await?.enabled {
        return Ok((
            AppendHeaders(Vec::new()),
            Json(json!({"email":email,"keys":[],"two_factor":true})),
        ));
    }
    let (cookies, keys) = open(&app.pool, identity).await?;
    Ok((
        AppendHeaders(cookies),
        Json(json!({"email":email,"keys":keys})),
    ))
}

/// The link text for a set-password email.
fn letter(name: &str, link: &str, invite: bool) -> (String, String) {
    if invite {
        (
            format!("Set your {name} password"),
            format!(
                "You can now sign in to {name} with this email address. Open this link to choose your password:\n\n{link}\n\n\
                The link works once, within {INVITE_DAYS} days. If you did not expect it, ignore this message."
            ),
        )
    } else {
        (
            format!("Reset your {name} password"),
            format!(
                "Open this link to choose a new {name} password:\n\n{link}\n\n\
                The link works once, within one hour. Choosing a new password signs you out everywhere. \
                If you did not ask for it, ignore this message; your password stays the same."
            ),
        )
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Forgot {
    email: String,
}

/// Emails a reset link to a known identity. The answer does not reveal
/// whether one exists.
pub(super) async fn forgot(
    State(app): State<App>,
    Extension(client): Extension<limit::Client>,
    Json(req): Json<Forgot>,
) -> signup::Accepted {
    let url = app
        .site
        .public_url
        .clone()
        .ok_or(Error(StatusCode::SERVICE_UNAVAILABLE, "reset_unavailable"))?;
    if app.site.system_key.is_none() {
        return Err(send::SYSTEM_UNAVAILABLE);
    }
    let address = signup::email(&req.email).ok_or(INVALID)?;
    signup::throttle(client)?;
    let (token, digest) = signup::new_token();
    // Mailbox users get the link at their recovery address.
    let (status, to): (String, Option<String>) =
        sqlx::query_as("SELECT status,send_to FROM fay_password_reset($1,$2,1)")
            .bind(&address)
            .bind(&digest)
            .fetch_one(&app.pool)
            .await?;
    match (status.as_str(), to) {
        ("throttled", _) => return Err(Error(StatusCode::TOO_MANY_REQUESTS, "too_many_links")),
        ("sent", Some(to)) => {
            let (subject, text) = letter(
                &app.site.name,
                &format!("{url}/app#/password/{token}"),
                false,
            );
            let key = format!("faymail-password-{}", hex::encode(&digest[..16]));
            send::system_urgent(&app, &to, &subject, &text, key).await?;
        }
        _ => (),
    }
    Ok((StatusCode::ACCEPTED, Json(json!({"sent":true}))))
}

/// When each identity last signed in, for the operator.
pub(super) async fn identities(State(app): State<App>, _: platform::Platform) -> Reply {
    let list: Value = sqlx::query_scalar("SELECT fay_identities()")
        .fetch_one(&app.pool)
        .await?;
    Ok(Json(json!({"data":list})))
}

/// `faymail invite EMAIL [--operator] [--tenant ID]... [--print]`: lets a
/// person sign in with that address. It binds a platform key and an admin key
/// per tenant to them and emails a set-password link, or prints it.
pub async fn invite(args: &[String]) -> anyhow::Result<()> {
    let mut email = None;
    let (mut operator, mut print, mut tenants) = (false, false, Vec::new());
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--operator" => operator = true,
            "--print" => print = true,
            "--tenant" => tenants.push(
                rest.next()
                    .ok_or_else(|| anyhow::anyhow!("--tenant needs an ID"))?
                    .parse::<Uuid>()?,
            ),
            other if email.is_none() && !other.starts_with('-') => email = Some(other),
            other => anyhow::bail!("unexpected argument {other}"),
        }
    }
    let usage = "usage: faymail invite EMAIL [--operator] [--tenant ID]... [--print]";
    let email = signup::email(email.ok_or_else(|| anyhow::anyhow!(usage))?)
        .ok_or_else(|| anyhow::anyhow!("not a valid email address"))?;
    anyhow::ensure!(
        operator || !tenants.is_empty(),
        "{usage}\nName --operator, a --tenant, or both"
    );
    let owner = db::operator().await?;
    let mut tx = owner.begin().await?;
    let identity: Uuid = sqlx::query_scalar(
        "INSERT INTO identities(email) VALUES($1) ON CONFLICT(email) DO UPDATE SET email=EXCLUDED.email RETURNING identity_id",
    )
    .bind(&email)
    .fetch_one(&mut *tx)
    .await?;
    // The key's token is never shown, so it cannot be used outside a session.
    let unusable = || Sha256::digest(rand::random::<[u8; 32]>()).to_vec();
    if operator {
        sqlx::query(
            "INSERT INTO platform_keys(prefix,digest,identity_id) SELECT 'sign-in',$1,$2
            WHERE NOT EXISTS(SELECT 1 FROM platform_keys WHERE identity_id=$2 AND revoked_at IS NULL)",
        )
        .bind(unusable())
        .bind(identity)
        .execute(&mut *tx)
        .await?;
    }
    for tenant in &tenants {
        let live: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM tenants WHERE tenant_id=$1 AND deleting_at IS NULL)",
        )
        .bind(tenant)
        .fetch_one(&mut *tx)
        .await?;
        anyhow::ensure!(live, "no tenant {tenant}");
        let made = sqlx::query(
            "INSERT INTO api_keys(tenant_id,scope,prefix,digest,identity_id) SELECT $1,'admin','sign-in',$2,$3
            WHERE NOT EXISTS(SELECT 1 FROM api_keys WHERE tenant_id=$1 AND identity_id=$3 AND revoked_at IS NULL)",
        )
        .bind(tenant)
        .bind(unusable())
        .bind(identity)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if made > 0 {
            sqlx::query(
                "INSERT INTO audit_events(tenant_id,action,subject) VALUES($1,'admin.invited',$2)",
            )
            .bind(tenant)
            .bind(&email)
            .execute(&mut *tx)
            .await?;
        }
    }
    let (token, digest) = signup::new_token();
    sqlx::query(
        "INSERT INTO email_tokens(digest,email,purpose,expires_at) VALUES($1,$2,'password',clock_timestamp()+$3*interval '1 day')",
    )
    .bind(&digest)
    .bind(&email)
    .bind(INVITE_DAYS)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let site = Site::configured()?;
    let path = format!("/app#/password/{token}");
    if print {
        match &site.public_url {
            Some(url) => println!("{url}{path}"),
            None => println!("{path}  (open it on this server's address)"),
        }
        return Ok(());
    }
    let url = site
        .public_url
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("set FAY_PUBLIC_URL to email the link, or use --print"))?;
    let key = site.system_key.as_deref().ok_or_else(|| {
        anyhow::anyhow!("set FAY_SYSTEM_SEND_KEY to email the link, or use --print")
    })?;
    let (subject, text) = letter(&site.name, &format!("{url}{path}"), true);
    let pool = db::runtime().await?;
    send::system_with(
        &pool,
        key,
        &email,
        &subject,
        &text,
        format!("faymail-invite-{}", hex::encode(&digest[..16])),
    )
    .await
    .map_err(|Error(code, e)| anyhow::anyhow!("could not queue the email: {code} {e}"))?;
    println!("Emailed a set-password link to {email}. It works once, within {INVITE_DAYS} days.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_weak_passwords() {
        let email = "adam@example.org";
        assert_eq!(weak("short", email), Some("password_too_short"));
        assert_eq!(weak("q1w2e3r4t5y6", email), Some("password_too_common"));
        assert_eq!(weak("Q1W2E3R4T5Y6", email), Some("password_too_common"));
        assert_eq!(
            weak("my-adam@example.org", email),
            Some("password_has_email")
        );
        assert_eq!(
            weak("ADAM-likes-long-walks", email),
            Some("password_has_email")
        );
        assert_eq!(
            weak("line\nbreak-password", email),
            Some("password_invalid")
        );
        assert_eq!(weak(&"x".repeat(129), email), Some("password_invalid"));
        assert_eq!(weak("correct horse battery", email), None);
        // Short local parts would refuse too much.
        assert_eq!(weak("bo-likes-long-walks", "bo@example.org"), None);
        assert!(common().len() >= 10_000);
    }

    #[test]
    fn hashes_verify() {
        let stored = hash("correct horse battery");
        assert!(stored.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"));
        assert!(verify("correct horse battery", &stored));
        assert!(!verify("correct horse batterz", &stored));
        assert!(!verify("anything", "not a hash"));
    }

    #[test]
    fn matches_the_standard_hasher() {
        use argon2::password_hash::{PasswordHasher, PasswordVerifier};
        let standard = Argon2::new(Algorithm::Argon2id, Version::V0x13, params());
        let salt = SaltString::encode_b64(&[7u8; 16]).unwrap();
        // Hashes stored before the pool still verify, and new ones verify the standard way.
        let old = standard
            .hash_password(b"long enough secret", &salt)
            .unwrap()
            .to_string();
        assert!(verify("long enough secret", &old));
        assert!(!verify("long enough secreT", &old));
        let new = hash("long enough secret");
        assert!(
            standard
                .verify_password(b"long enough secret", &PasswordHash::new(&new).unwrap())
                .is_ok()
        );
        // Other parameters work too, with a buffer of their own.
        let small = Argon2::new(
            Algorithm::Argon2id,
            Version::V0x13,
            Params::new(8 * 1024, 1, 1, None).unwrap(),
        );
        let other = small
            .hash_password(b"long enough secret", &salt)
            .unwrap()
            .to_string();
        assert!(verify("long enough secret", &other));
        assert!(BLOCKS.lock().unwrap().len() <= HASHERS);
    }
}
