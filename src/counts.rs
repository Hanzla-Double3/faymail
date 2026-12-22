//! Numbers for the operator's overview that no other row keeps: failed
//! sign-ins per day and the daily peak of the send queue.
use anyhow::Result;
use sqlx::PgPool;
use std::{
    sync::atomic::{AtomicI64, Ordering},
    time::Duration,
};

#[derive(Clone, Copy)]
pub enum Service {
    Web,
    Imap,
    Smtp,
}

impl Service {
    pub fn name(self) -> &'static str {
        ["web", "imap", "smtp"][self as usize]
    }
}

static WAITING: [AtomicI64; 3] = [const { AtomicI64::new(0) }; 3];

/// Counts a failed sign-in. Failures within a second share one write, so a
/// password-guessing burst does not become a burst of database writes.
pub fn failed_signin(pool: &PgPool, service: Service) {
    let waiting = &WAITING[service as usize];
    if waiting.fetch_add(1, Ordering::Relaxed) > 0 {
        return;
    }
    let pool = pool.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let n = waiting.swap(0, Ordering::Relaxed);
        if let Err(e) = sqlx::query("SELECT fay_count_signins($1,$2)")
            .bind(service.name())
            .bind(n)
            .execute(&pool)
            .await
        {
            eprintln!("Counting failed sign-ins failed: {e}");
        }
    });
}

/// Raises today's queue peaks to the current state. Uses the owner connection.
pub async fn sample_queue(pool: &PgPool) -> Result<()> {
    sqlx::query(
        "INSERT INTO daily_counts AS c (day,name,n)
        SELECT (clock_timestamp() AT TIME ZONE 'UTC')::date,v.name,v.n FROM fay_queue() q,
            LATERAL (VALUES ('queue.depth',q.due),
                ('queue.age',coalesce(greatest(extract(epoch FROM clock_timestamp()-q.oldest),0),0)::bigint)) v(name,n)
        ON CONFLICT (day,name) DO UPDATE SET n=greatest(c.n,excluded.n)",
    )
    .execute(pool)
    .await?;
    Ok(())
}
