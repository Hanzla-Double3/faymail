//! Operator upkeep that spans tenants: recipient export, retention, and checks
//! after a restore. These commands use the owner connection.
use crate::{
    db, inbox, notify, relay, secrets,
    storage::{Object, Store},
};
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::{
    env,
    time::{Duration, Instant},
};
use tokio::time::sleep;
use uuid::Uuid;

const DAY: Duration = Duration::from_secs(24 * 3600);
/// Clients may hold cursors newer than the backup. New mail must land above them.
const CURSOR_GAP: i64 = 1_000_000;

fn retention_days() -> Result<i32> {
    let days = env::var("FAY_RETENTION_DAYS")
        .unwrap_or_else(|_| "90".into())
        .parse()?;
    ensure!((0..=36500).contains(&days), "invalid FAY_RETENTION_DAYS");
    Ok(days)
}

/// Remove abandoned uploads, ended sessions and old finished records. Received
/// mail, audit records and unknown sends always stay.
pub async fn cleanup() -> Result<()> {
    let days = retention_days()?;
    inbox::cleanup().await?;
    let pool = db::operator().await?;
    sqlx::query("DELETE FROM sessions WHERE expires_at<now()")
        .execute(&pool)
        .await?;
    if days == 0 {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    // The lock makes a concurrent provider callback wait, then find no send.
    let sends: Vec<Uuid> = sqlx::query_scalar(
        "SELECT send_id FROM sends WHERE status IN ('accepted','failed')
        AND updated_at<now()-$1*interval '1 day' FOR UPDATE",
    )
    .bind(days)
    .fetch_all(&mut *tx)
    .await?;
    for table in ["send_events", "sends"] {
        sqlx::query(&format!("DELETE FROM {table} WHERE send_id=ANY($1)"))
            .bind(&sends)
            .execute(&mut *tx)
            .await?;
    }
    let jobs = sqlx::query(
        "DELETE FROM notification_jobs WHERE status IN ('delivered','exhausted','cancelled')
        AND updated_at<now()-$1*interval '1 day'",
    )
    .bind(days)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    println!(
        "Removed {} sends and {jobs} notifications older than {days} days",
        sends.len()
    );
    Ok(())
}

/// Keep Maddy's recipient tables current and run the cleanup daily.
pub async fn run() -> Result<()> {
    retention_days()?;
    println!("Maintenance ready");
    let mut due = Instant::now();
    loop {
        if let Err(e) = db::export().await {
            eprintln!("Recipient export failed: {e}");
        }
        if Instant::now() >= due {
            match cleanup().await {
                Ok(()) => due = Instant::now() + DAY,
                Err(e) => {
                    eprintln!("Cleanup failed: {e}");
                    due = Instant::now() + Duration::from_secs(3600);
                }
            }
        }
        sleep(Duration::from_secs(60)).await;
    }
}

async fn check_secrets(pool: &PgPool) -> Result<usize> {
    let master = secrets::master()?;
    let relays: Vec<(Uuid, String, Option<String>, Vec<u8>)> = sqlx::query_as(
        "SELECT tenant_id,provider,region,encrypted_credentials FROM relay_settings",
    )
    .fetch_all(pool)
    .await?;
    let hooks: Vec<(Uuid, Uuid, Vec<u8>)> =
        sqlx::query_as("SELECT tenant_id,mailbox_id,encrypted_secret FROM webhook_endpoints")
            .fetch_all(pool)
            .await?;
    for (tenant, provider, region, sealed) in &relays {
        let context = relay::context(*tenant, provider, region.as_deref());
        secrets::open(&master, &context, sealed)?;
    }
    for (tenant, mailbox, sealed) in &hooks {
        secrets::open(&master, &notify::context(*tenant, *mailbox), sealed)?;
    }
    Ok(relays.len() + hooks.len())
}

/// Read every stored message and compare it with its checksum.
pub async fn verify() -> Result<()> {
    let pool = db::operator().await?;
    let store = Store::configured()?;
    let secrets = check_secrets(&pool).await?;
    let wrong: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM mailboxes m WHERE used_bytes<>(SELECT coalesce(sum(size_bytes),0)
        FROM mail x WHERE x.tenant_id=m.tenant_id AND x.mailbox_id=m.mailbox_id AND state='ready')",
    )
    .fetch_one(&pool)
    .await?;
    ensure!(wrong == 0, "{wrong} mailboxes have wrong usage counters");
    let (mut last, mut good, mut bad) = (Uuid::nil(), 0, 0);
    loop {
        let rows: Vec<(Uuid, Uuid, Uuid, String, Vec<u8>)> = sqlx::query_as(
            "SELECT tenant_id,mailbox_id,object_id,backend,checksum FROM mail
            WHERE state IN ('ready','held') AND object_id>$1 ORDER BY object_id LIMIT 500",
        )
        .bind(last)
        .fetch_all(&pool)
        .await?;
        let Some(row) = rows.last() else { break };
        last = row.2;
        for (tenant, mailbox, id, backend, checksum) in rows {
            let object = Object {
                tenant,
                mailbox,
                id,
            };
            let found = backend == store.name()
                && store
                    .get(&object)
                    .await
                    .is_ok_and(|raw| Sha256::digest(&raw)[..] == checksum[..]);
            if found {
                good += 1;
            } else {
                bad += 1;
                eprintln!("Missing or damaged message {id} in mailbox {mailbox}");
            }
        }
    }
    ensure!(bad == 0, "{bad} messages are missing or damaged");
    println!("Verified {good} messages and {secrets} saved secrets");
    Ok(())
}

/// Run once after loading a backup and before starting any service.
pub async fn after_restore() -> Result<()> {
    let pool = db::operator().await?;
    let mut tx = pool.begin().await?;
    // These may have gone out after the backup was taken. Let an admin decide.
    let sends = sqlx::query(
        "UPDATE sends SET status='unknown',error='restored_from_backup',lease_id=NULL,
        lease_expires_at=NULL,updated_at=clock_timestamp() WHERE status IN ('queued','submitting')",
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    sqlx::query("UPDATE mailboxes SET last_email_id=last_email_id+$1")
        .bind(CURSOR_GAP)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM sessions")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    println!("Marked {sends} unfinished sends as unknown and moved mailbox cursors forward");
    verify().await
}
