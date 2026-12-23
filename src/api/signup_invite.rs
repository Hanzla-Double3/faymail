//! `faymail signup-invite`: lets one address create one account while
//! sign-up is closed.
use super::{Site, signup};
use crate::db;
use uuid::Uuid;

const USAGE: &str = "usage: faymail signup-invite create EMAIL | list | revoke ID";

/// Runs with the operator's database login. Only `create` shows the token,
/// once: the database keeps its digest.
pub async fn signup_invite(args: &[String]) -> anyhow::Result<()> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["create", address] => create(address).await,
        ["list"] => list().await,
        ["revoke", id] => revoke(id.parse()?).await,
        _ => anyhow::bail!(USAGE),
    }
}

async fn create(address: &str) -> anyhow::Result<()> {
    let email =
        signup::email(address).ok_or_else(|| anyhow::anyhow!("not a valid email address"))?;
    let site = Site::configured()?;
    let url = site
        .public_url
        .as_deref()
        .filter(|_| site.saas)
        .ok_or_else(|| anyhow::anyhow!("sign-up needs FAY_MODE=saas and FAY_PUBLIC_URL"))?;
    let owner = db::operator().await?;
    let mut tx = owner.begin().await?;
    let taken: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tenants WHERE owner_email=$1)")
            .bind(&email)
            .fetch_one(&mut *tx)
            .await?;
    anyhow::ensure!(!taken, "{email} already owns an account");
    // One invite for an address at a time.
    let replaced = sqlx::query(
        "UPDATE signup_invites SET revoked_at=clock_timestamp()
        WHERE email=$1 AND used_at IS NULL AND revoked_at IS NULL AND expires_at>clock_timestamp()",
    )
    .bind(&email)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let (token, digest) = signup::new_token();
    let (id, until): (Uuid, String) = sqlx::query_as(
        "INSERT INTO signup_invites(digest,email) VALUES($1,$2)
        RETURNING invite_id,to_char(expires_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI')",
    )
    .bind(digest)
    .bind(&email)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    if replaced > 0 {
        eprintln!("The earlier invite for this address no longer works.");
    }
    eprintln!(
        "Invite {id} lets {email} create one account until {until} UTC. Send them this link:"
    );
    println!("{url}/app#/invite/{token}");
    Ok(())
}

async fn list() -> anyhow::Result<()> {
    let owner = db::operator().await?;
    let rows: Vec<(Uuid, String, String, String, Option<Uuid>)> = sqlx::query_as(
        "SELECT invite_id,email,
            CASE WHEN used_at IS NOT NULL THEN 'used' WHEN revoked_at IS NOT NULL THEN 'revoked'
                WHEN expires_at<=clock_timestamp() THEN 'expired' ELSE 'waiting' END,
            to_char(coalesce(used_at,revoked_at,expires_at) AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI'),tenant_id
        FROM signup_invites ORDER BY created_at",
    )
    .fetch_all(&owner)
    .await?;
    for (id, email, state, at, tenant) in rows {
        let when = if state == "waiting" { "until" } else { "at" };
        let account = tenant.map_or(String::new(), |t| format!(" account {t}"));
        println!("{id} {email} {state} {when} {at} UTC{account}");
    }
    Ok(())
}

async fn revoke(id: Uuid) -> anyhow::Result<()> {
    let owner = db::operator().await?;
    let done = sqlx::query(
        "UPDATE signup_invites SET revoked_at=clock_timestamp()
        WHERE invite_id=$1 AND used_at IS NULL AND revoked_at IS NULL",
    )
    .bind(id)
    .execute(&owner)
    .await?
    .rows_affected();
    anyhow::ensure!(done > 0, "no unused invite {id}");
    println!("Invite {id} no longer works.");
    Ok(())
}
