//! Keeps the operator's Resend account in step for platform sending: a Resend
//! domain per verified domain of a tenant on platform sending, removed again
//! when the domain goes. Resend's rate limit is respected: a 429 ends the pass
//! and the next one waits as long as Resend asked.
use super::{App, send};
use crate::{
    platform_resend::Config,
    resend::{Client, Domain, Fail},
};
use serde_json::Value;
use std::time::Duration;
use uuid::Uuid;

fn seconds(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

pub(super) async fn run(app: App, config: Config, client: Client) {
    let every = seconds("FAY_RESEND_SYNC_SECONDS", 60);
    loop {
        match sync(&app, &config, &client).await {
            Ok(()) => super::records::pause(every).await,
            Err(Fail::Wait(secs)) => {
                eprintln!("Resend asked FayMail to slow down; next domain check in {secs}s");
                tokio::time::sleep(Duration::from_secs(secs.max(every))).await;
            }
            Err(e) => {
                eprintln!("Resend sync stopped early: {e}");
                tokio::time::sleep(Duration::from_secs(every)).await;
            }
        }
    }
}

/// Stays under Resend's default limit of ten requests a second.
async fn pace() {
    tokio::time::sleep(Duration::from_millis(150)).await;
}

fn db(e: sqlx::Error) -> Fail {
    Fail::Other(e.into())
}

async fn sync(app: &App, config: &Config, client: &Client) -> Result<(), Fail> {
    type Row = (Uuid, String, Option<String>, Option<String>);
    let domains: Vec<Row> =
        sqlx::query_as("SELECT tenant_id,domain,resend_id,resend_state FROM fay_resend_domains()")
            .fetch_all(&app.pool)
            .await
            .map_err(db)?;
    for (tenant, domain, id, state) in domains {
        match check(app, config, client, tenant, &domain, id, state).await {
            Ok(()) => (),
            Err(Fail::Wait(secs)) => return Err(Fail::Wait(secs)),
            Err(e) => eprintln!("Resend domain {domain} not ready: {e}"),
        }
        pace().await;
    }
    type Cleanup = (i64, Uuid, String, String);
    let cleanups: Vec<Cleanup> =
        sqlx::query_as("SELECT cleanup_id,owner,domain,resend_id FROM fay_resend_cleanups()")
            .fetch_all(&app.pool)
            .await
            .map_err(db)?;
    for (cleanup, _, domain, id) in cleanups {
        match client.delete_domain(&id).await {
            Ok(()) => {
                sqlx::query("SELECT fay_resend_cleaned($1)")
                    .bind(cleanup)
                    .execute(&app.pool)
                    .await
                    .map_err(db)?;
            }
            Err(Fail::Wait(secs)) => return Err(Fail::Wait(secs)),
            Err(e) => eprintln!("Resend domain {domain} not removed yet: {e}"),
        }
        pace().await;
    }
    Ok(())
}

/// Records Resend's view of a domain.
async fn seen(
    app: &App,
    tenant: Uuid,
    domain: &str,
    state: Option<&str>,
    id: Option<&str>,
    records: Option<&Value>,
) -> Result<(), Fail> {
    sqlx::query("SELECT fay_resend_domain_seen($1,$2,$3,$4,$5)")
        .bind(tenant)
        .bind(domain)
        .bind(state)
        .bind(id)
        .bind(records)
        .execute(&app.pool)
        .await
        .map(drop)
        .map_err(db)
}

async fn found(
    app: &App,
    client: &Client,
    tenant: Uuid,
    name: &str,
    domain: Domain,
) -> Result<(), Fail> {
    if domain.idle {
        // Resend looks for the records only when asked.
        client.verify(&domain.id).await?;
    }
    seen(
        app,
        tenant,
        name,
        Some(domain.state),
        Some(&domain.id),
        Some(&domain.records),
    )
    .await?;
    Ok(())
}

/// Adds a domain to Resend or checks it. A domain already in the operator's
/// account for something else is never taken over.
async fn check(
    app: &App,
    config: &Config,
    client: &Client,
    tenant: Uuid,
    name: &str,
    id: Option<String>,
    state: Option<String>,
) -> Result<(), Fail> {
    if let (Some(id), Some("pending" | "verified" | "failed")) = (&id, state.as_deref()) {
        return match client.get_domain(name, id).await? {
            Some(domain) => found(app, client, tenant, name, domain).await,
            // Removed in Resend: start again on the next pass.
            None => seen(app, tenant, name, None, None, None).await,
        };
    }
    // Marked first, so a create that lands but is not recorded is ours next time.
    let ours = state.as_deref() == Some("creating");
    seen(app, tenant, name, Some("creating"), None, None).await?;
    match client.create_domain(name, &config.region).await {
        Ok(domain) => found(app, client, tenant, name, domain).await,
        Err(Fail::Exists) if ours => match client.find(name).await? {
            Some(id) => match client.get_domain(name, &id).await? {
                Some(domain) => found(app, client, tenant, name, domain).await,
                None => Ok(()),
            },
            None => conflict(app, tenant, name).await,
        },
        Err(Fail::Exists) => conflict(app, tenant, name).await,
        Err(Fail::Refused(message)) => {
            seen(app, tenant, name, Some("refused"), None, None).await?;
            // Told once; the hourly retries of a refused domain stay quiet.
            if state.as_deref() != Some("refused") {
                eprintln!("Resend refused {name} for {tenant}: {message}");
                alert(app, tenant, name, &message).await;
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

async fn conflict(app: &App, tenant: Uuid, name: &str) -> Result<(), Fail> {
    seen(app, tenant, name, Some("conflict"), None, None).await?;
    eprintln!("{name} is already a Resend domain outside FayMail; not used");
    Ok(())
}

/// Tells the operator once that Resend refused a domain, usually because the
/// plan's domain limit is reached.
async fn alert(app: &App, tenant: Uuid, name: &str, message: &str) {
    let to: Option<String> = sqlx::query_scalar("SELECT fay_platform_settings()->>'alert_email'")
        .fetch_one(&app.pool)
        .await
        .ok()
        .flatten();
    let Some(to) = to else {
        eprintln!(
            "Set an alert address in Platform settings to be emailed when Resend refuses a domain"
        );
        return;
    };
    let product = &app.site.name;
    let text = format!(
        "Resend would not add the domain {name} for account {tenant}, so it cannot send through platform sending yet.\n\n\
        Resend said: {message}\n\n\
        This usually means the Resend plan's domain limit is reached. Upgrade the plan or remove unused domains in Resend. \
        {product} tries again every hour and sending starts once the domain is added and verified.\n"
    );
    let key = format!("faymail-resend-refused-{tenant}-{name}");
    if let Err(e) = send::system(
        app,
        &to,
        &format!("{product}: Resend refused a sending domain"),
        &text,
        key,
    )
    .await
    {
        eprintln!("Could not email the operator about {name}: {}", e.1);
    }
}
