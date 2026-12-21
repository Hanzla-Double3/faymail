//! Keeps the operator's SES account in step for platform sending: an SES
//! tenant per FayMail tenant, an identity with Easy DKIM per verified domain,
//! and SES's own pauses mirrored as sending holds.
use super::App;
use crate::{
    platform_ses::{self, Config},
    ses::{Client, Made},
};
use anyhow::{Context, Result};
use uuid::Uuid;

fn seconds(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

pub(super) async fn run(app: App, config: Config, client: Client) {
    let every = seconds("FAY_SES_SYNC_SECONDS", 60);
    // How often SES's view of a tenant is read again.
    let status_every = seconds("FAY_SES_STATUS_SECONDS", 600) as i64;
    loop {
        if let Err(e) = sync(&app, &config, &client, status_every).await {
            eprintln!("SES sync stopped early: {e:#}");
        }
        tokio::time::sleep(std::time::Duration::from_secs(every)).await;
    }
}

async fn sync(app: &App, config: &Config, client: &Client, status_every: i64) -> Result<()> {
    type Row = (
        Uuid,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
    );
    let tenants: Vec<Row> = sqlx::query_as(
        "SELECT tenant_id,ses_tenant,ses_tenant_arn,ses_status,
            extract(epoch FROM clock_timestamp()-ses_checked_at)::bigint FROM fay_ses_tenants()",
    )
    .fetch_all(&app.pool)
    .await?;
    for (tenant, _, arn, _, age) in tenants {
        let result = match arn {
            None => make_tenant(app, config, client, tenant).await,
            Some(arn) if age.is_none_or(|a| a >= status_every) => {
                status(app, client, tenant, &arn).await
            }
            Some(_) => Ok(()),
        };
        if let Err(e) = result {
            eprintln!("SES tenant for {tenant} not ready: {e:#}");
        }
    }
    type Domain = (Uuid, String, String, String, Option<String>);
    let domains: Vec<Domain> = sqlx::query_as(
        "SELECT tenant_id,domain,ses_tenant,ses_tenant_arn,ses_state FROM fay_ses_domains()",
    )
    .fetch_all(&app.pool)
    .await?;
    for (tenant, domain, name, arn, state) in domains {
        if let Err(e) = identity(app, config, client, tenant, &domain, &name, &arn, state).await {
            eprintln!("SES identity for {domain} not ready: {e:#}");
        }
    }
    let cleanups: Vec<(i64, Uuid, String, String)> =
        sqlx::query_as("SELECT cleanup_id,owner,kind,name FROM fay_ses_cleanups()")
            .fetch_all(&app.pool)
            .await?;
    for (id, owner, kind, name) in cleanups {
        if let Err(e) = clean(client, owner, &kind, &name).await {
            eprintln!("SES {kind} {name} not removed yet: {e:#}");
            continue;
        }
        sqlx::query("SELECT fay_ses_cleaned($1)")
            .bind(id)
            .execute(&app.pool)
            .await?;
    }
    Ok(())
}

/// Removes what a deleted domain or tenant left in SES. An identity goes only
/// when FayMail's tag names this tenant, so a domain someone else re-created
/// in the account stays.
async fn clean(client: &Client, owner: Uuid, kind: &str, name: &str) -> Result<()> {
    if kind == "tenant" {
        return client.delete_tenant(name).await;
    }
    match client.get_identity(name).await? {
        Some(found) if found.owner.as_deref() == Some(&owner.to_string()) => {
            client.delete_identity(name).await
        }
        _ => Ok(()),
    }
}

/// Creates the SES tenant with its own suppression list and lets it use the
/// platform's configuration set. Safe to repeat after a crash.
async fn make_tenant(app: &App, config: &Config, client: &Client, tenant: Uuid) -> Result<()> {
    let name = platform_ses::tenant_name(tenant);
    let arn = match client.create_tenant(&name).await? {
        Made::Created(arn) => arn,
        Made::Exists => client.tenant_arn(&name).await?,
    };
    let account = platform_ses::account(&arn).context("unexpected tenant ARN")?;
    let set = client.arn(account, "configuration-set", &config.configuration_set);
    client.associate(&name, &set).await?;
    sqlx::query("SELECT fay_ses_tenant_made($1,$2,$3)")
        .bind(tenant)
        .bind(&name)
        .bind(&arn)
        .execute(&app.pool)
        .await?;
    Ok(())
}

/// Mirrors SES's sending status. A pause by SES holds sending in FayMail.
async fn status(app: &App, client: &Client, tenant: Uuid, arn: &str) -> Result<()> {
    let (status, cause) = client.sending_status(arn).await?;
    let held: bool = sqlx::query_scalar("SELECT fay_ses_status($1,$2,$3)")
        .bind(tenant)
        .bind(&status)
        .bind(cause)
        .fetch_one(&app.pool)
        .await?;
    if held {
        eprintln!("Amazon SES paused sending for {tenant}; sending is held");
    }
    Ok(())
}

/// Creates or checks a domain's SES identity. A domain that is already an
/// identity for something else in the account is never taken over.
#[allow(clippy::too_many_arguments)]
async fn identity(
    app: &App,
    config: &Config,
    client: &Client,
    tenant: Uuid,
    domain: &str,
    name: &str,
    tenant_arn: &str,
    state: Option<String>,
) -> Result<()> {
    let seen = |state: &'static str, dkim: Option<Vec<String>>| {
        sqlx::query("SELECT fay_ses_domain_seen($1,$2,$3,$4)")
            .bind(tenant)
            .bind(domain)
            .bind(state)
            .bind(dkim)
            .execute(&app.pool)
    };
    let found = if state.is_none() {
        match client
            .create_identity(domain, &config.configuration_set, tenant)
            .await?
        {
            Made::Created(found) => Some(found),
            // Ours from an attempt that stopped before it was recorded, or not ours.
            Made::Exists => match client.get_identity(domain).await? {
                Some(found) if found.owner.as_deref() == Some(&tenant.to_string()) => Some(found),
                _ => {
                    seen("conflict", None).await?;
                    eprintln!("{domain} is already an SES identity outside FayMail; not used");
                    return Ok(());
                }
            },
        }
    } else {
        client.get_identity(domain).await?
    };
    let Some(found) = found else {
        // Removed in SES: start again on the next pass.
        return create_again(app, tenant, domain).await;
    };
    let account = platform_ses::account(tenant_arn).context("unexpected tenant ARN")?;
    client
        .associate(name, &client.arn(account, "identity", domain))
        .await?;
    let state = if found.verified {
        "verified"
    } else {
        "pending"
    };
    seen(state, Some(found.dkim_tokens)).await?;
    Ok(())
}

/// Forgets a domain's SES state so the next pass creates the identity again.
async fn create_again(app: &App, tenant: Uuid, domain: &str) -> Result<()> {
    sqlx::query("SELECT fay_ses_domain_seen($1,$2,NULL,NULL)")
        .bind(tenant)
        .bind(domain)
        .execute(&app.pool)
        .await?;
    Ok(())
}
