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

fn trash_days() -> Result<i32> {
    let days = env::var("FAY_TRASH_DAYS")
        .unwrap_or_else(|_| "30".into())
        .parse()?;
    ensure!((0..=36500).contains(&days), "invalid FAY_TRASH_DAYS");
    Ok(days)
}

/// Deletes mail that has been in Trash longer than `days`, counted from when
/// it was moved there, and returns its storage.
async fn empty_trash(pool: &sqlx::PgPool, days: i32) -> Result<usize> {
    let store = crate::storage::Store::configured()?;
    let due: Vec<(Uuid, Uuid, Uuid, Vec<i64>)> = sqlx::query_as(
        "SELECT m.tenant_id,m.mailbox_id,m.folder_id,array_agg(m.email_id)
        FROM mail m JOIN folders f USING(tenant_id,mailbox_id,folder_id)
        WHERE f.special='trash' AND m.state='ready' AND m.received_at<now()-$1*interval '1 day'
        GROUP BY 1,2,3",
    )
    .bind(days)
    .fetch_all(pool)
    .await?;
    let mut count = 0;
    for (tenant, mailbox, folder, ids) in due {
        count += crate::mailbox::remove(
            pool,
            &store,
            tenant,
            mailbox,
            Some(folder),
            Some(&ids),
            true,
        )
        .await?
        .len();
    }
    Ok(count)
}

/// Remove abandoned uploads, ended sessions, old finished records and mail
/// left in Trash. Other received mail, audit records and unknown sends stay.
pub async fn cleanup() -> Result<()> {
    let days = retention_days()?;
    let trash = trash_days()?;
    let pool = db::operator().await?;
    if trash > 0 {
        println!(
            "Emptied {} messages from Trash",
            empty_trash(&pool, trash).await?
        );
    }
    inbox::cleanup().await?;
    let swept = crate::import::worker::sweep(&pool).await?;
    if swept > 0 {
        println!("Deleted {swept} import passwords older than 30 days");
    }
    let store = crate::storage::Store::configured()?;
    let uploads = crate::import::worker::sweep_uploads(&pool, &store).await?;
    if uploads > 0 {
        println!("Deleted {uploads} uploaded mail files");
    }
    sqlx::query("DELETE FROM sessions WHERE expires_at<now()")
        .execute(&pool)
        .await?;
    // Longer than the overview can show, and at most five rows a day.
    sqlx::query("DELETE FROM daily_counts WHERE day<current_date-400")
        .execute(&pool)
        .await?;
    if days == 0 {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    // The lock makes a concurrent provider callback wait, then find no send.
    let sends: Vec<Uuid> = sqlx::query_scalar(
        "SELECT send_id FROM sends WHERE status IN ('accepted','failed','cancelled')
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
    // Forwards end with their send, or without one when the message stayed or
    // went to a mailbox here. One still to be moved to Trash is not finished.
    sqlx::query(
        "DELETE FROM forward_jobs WHERE (state IN ('done','kept') OR send_id=ANY($2))
        AND created_at<now()-$1*interval '1 day' AND (keep OR cleared_at IS NOT NULL OR state<>'done')",
    )
    .bind(days)
    .bind(&sends)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM forward_notices WHERE created_at<now()-$1*interval '1 day'")
        .bind(days)
        .execute(&mut *tx)
        .await?;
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

async fn sample_queue() -> Result<()> {
    crate::counts::sample_queue(&db::operator().await?).await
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
        if let Err(e) = sample_queue().await {
            eprintln!("Queue sample failed: {e}");
        }
        if let Err(e) = end_trials().await {
            eprintln!("Trial check failed: {e}");
        }
        if let Err(e) = delete_paused().await {
            eprintln!("Account deletion failed: {e}");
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

/// Moves accounts whose trial ended to the free allowance, or suspends them
/// when the platform offers none. Also drops expired platform sessions and links.
pub async fn end_trials() -> Result<()> {
    let pool = db::operator().await?;
    let mut tx = pool.begin().await?;
    let ended: Vec<(Uuid, String)> = sqlx::query_as(
        "WITH s AS (SELECT * FROM platform_settings)
        UPDATE tenants t SET
            plan=CASE WHEN s.free_enabled THEN 'free' ELSE t.plan END,
            trial_ends_at=CASE WHEN s.free_enabled THEN NULL ELSE t.trial_ends_at END,
            quota_bytes=CASE WHEN s.free_enabled THEN s.free_quota_bytes ELSE t.quota_bytes END,
            daily_recipients=CASE WHEN s.free_enabled THEN s.free_daily_recipients ELSE t.daily_recipients END,
            monthly_recipients=CASE WHEN s.free_enabled THEN s.free_monthly_recipients ELSE t.monthly_recipients END,
            max_mailboxes=CASE WHEN s.free_enabled THEN s.free_mailboxes ELSE t.max_mailboxes END,
            max_domains=CASE WHEN s.free_enabled THEN s.free_domains ELSE t.max_domains END,
            max_send_only=CASE WHEN s.free_enabled THEN s.send_only_addresses ELSE t.max_send_only END,
            -- Moving to the free allowance ends a pause, as any plan change does.
            paused_at=CASE WHEN s.free_enabled THEN NULL ELSE coalesce(t.paused_at,now()) END,
            paused_until=CASE WHEN s.free_enabled THEN NULL
                ELSE coalesce(t.paused_until,now()+s.pause_grace_days*interval '1 day') END,
            trial_notice=CASE WHEN s.free_enabled THEN 0 ELSE t.trial_notice END,
            pause_notice=CASE WHEN s.free_enabled THEN 0 ELSE t.pause_notice END,
            pause_noticed_at=CASE WHEN s.free_enabled THEN NULL ELSE t.pause_noticed_at END,
            delete_after=CASE WHEN s.free_enabled THEN NULL ELSE t.delete_after END
        FROM s WHERE t.plan='trial' AND t.trial_ends_at<now()
            AND (s.free_enabled OR t.paused_at IS NULL)
        RETURNING t.tenant_id,CASE WHEN s.free_enabled THEN 'free' ELSE 'paused' END",
    )
    .fetch_all(&mut *tx)
    .await?;
    for (tenant, outcome) in &ended {
        sqlx::query("INSERT INTO audit_events(tenant_id,action,subject) VALUES($1,'platform.trial_ended',$2)")
            .bind(tenant)
            .bind(outcome)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("DELETE FROM platform_sessions WHERE expires_at<now()")
        .execute(&mut *tx)
        .await?;
    // By expiry, not age: links from `faymail invite` last a week.
    sqlx::query("DELETE FROM email_tokens WHERE expires_at<now()-interval '1 day'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM signup_invites WHERE expires_at<now()-interval '90 days'")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    for (tenant, outcome) in ended {
        println!("Trial ended for {tenant}: {outcome}");
    }
    Ok(())
}

/// Tables holding an account's data, children before parents.
const TENANT_TABLES: [&str; 17] = [
    "notification_jobs",
    "send_notices",
    "push_subscriptions",
    "webhook_endpoints",
    "callback_settings",
    "sessions",
    "send_events",
    "sends",
    "suppressions",
    "mail_events",
    "mail",
    "audit_events",
    "api_keys",
    "mailboxes",
    "relay_settings",
    "domains",
    "tenants",
];

/// Deletes paused trial accounts once the last warning has passed, when the
/// operator turned deletion on. Stored mail goes first, then every row. The
/// owner is emailed afterwards by the API.
pub async fn delete_paused() -> Result<()> {
    let pool = db::operator().await?;
    let mut tx = pool.begin().await?;
    // Suspending stops sign-in and sending. Inactive mailboxes stop receiving.
    let marked: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE tenants t SET deleting_at=now(),suspended_at=coalesce(t.suspended_at,now())
        FROM platform_settings s WHERE fay_deletable(t,s) AND t.pause_notice=4
            AND now()>=greatest(t.delete_after,t.pause_noticed_at+interval '1 day')
        RETURNING t.tenant_id",
    )
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query("UPDATE mailboxes SET active=false WHERE tenant_id=ANY($1)")
        .bind(&marked)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    if !marked.is_empty() {
        db::export().await?;
    }
    let due: Vec<Uuid> =
        sqlx::query_scalar("SELECT tenant_id FROM tenants WHERE deleting_at IS NOT NULL")
            .fetch_all(&pool)
            .await?;
    if due.is_empty() {
        return Ok(());
    }
    let store = Store::configured()?;
    for tenant in due {
        match delete_tenant(&pool, &store, tenant).await {
            Ok(true) => println!("Deleted account {tenant}"),
            Ok(false) => (),
            Err(e) => eprintln!("Deleting account {tenant} failed: {e}"),
        }
    }
    Ok(())
}

/// Returns false when the account must wait for a later run.
async fn delete_tenant(pool: &PgPool, store: &Store, tenant: Uuid) -> Result<bool> {
    let mail: Vec<(Uuid, Uuid, String, bool)> = sqlx::query_as(
        "SELECT mailbox_id,object_id,backend,state='uploading' AND received_at>now()-interval '1 hour'
        FROM mail WHERE tenant_id=$1",
    )
    .bind(tenant)
    .fetch_all(pool)
    .await?;
    if mail.iter().any(|m| m.3) {
        // A delivery accepted before the mailboxes went inactive may still be uploading.
        return Ok(false);
    }
    if let Some(m) = mail.iter().find(|m| m.2 != store.name()) {
        eprintln!(
            "Account {tenant} has mail in {} storage. Configure that storage to delete it.",
            m.2
        );
        return Ok(false);
    }
    for (mailbox, id, _, _) in &mail {
        store
            .delete(&Object {
                tenant,
                mailbox: *mailbox,
                id: *id,
            })
            .await?;
    }
    let mut tx = pool.begin().await?;
    let (owner, name, relay): (Option<String>, String, bool) = sqlx::query_as(
        "SELECT owner_email,name,EXISTS(SELECT 1 FROM relay_settings r WHERE r.tenant_id=t.tenant_id)
        FROM tenants t WHERE tenant_id=$1 FOR UPDATE",
    )
    .bind(tenant)
    .fetch_one(&mut *tx)
    .await?;
    let ids: Vec<Uuid> = mail.iter().map(|m| m.1).collect();
    let newer: i64 =
        sqlx::query_scalar("SELECT count(*) FROM mail WHERE tenant_id=$1 AND object_id<>ALL($2)")
            .bind(tenant)
            .bind(&ids)
            .fetch_one(&mut *tx)
            .await?;
    if newer > 0 {
        return Ok(false);
    }
    for table in TENANT_TABLES {
        sqlx::query(&format!("DELETE FROM {table} WHERE tenant_id=$1"))
            .bind(tenant)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("INSERT INTO deleted_tenants(tenant_id,owner_email,name) VALUES($1,$2,$3)")
        .bind(tenant)
        .bind(owner)
        .bind(name)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    if relay {
        println!("Account {tenant} had relay settings. Run ./relay apply to drop them.");
    }
    Ok(true)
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
    let imports: Vec<(Uuid, Uuid, Vec<u8>)> =
        sqlx::query_as("SELECT tenant_id,import_id,secret FROM imports WHERE secret IS NOT NULL")
            .fetch_all(pool)
            .await?;
    for (tenant, import, sealed) in &imports {
        secrets::open(
            &master,
            &crate::import::worker::context(*tenant, *import),
            sealed,
        )?;
    }
    Ok(relays.len() + hooks.len() + imports.len())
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
    // UIDNEXT jumps too, so mail apps see that the folders changed.
    sqlx::query("UPDATE mailboxes SET last_email_id=last_email_id+$1,inbox_uid=inbox_uid+$1")
        .bind(CURSOR_GAP)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE folders SET last_uid=last_uid+$1")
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
