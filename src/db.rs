use anyhow::{Result, ensure};
use rand::random;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{
    PgPool, Postgres, Transaction,
    postgres::{PgConnectOptions, PgSslMode},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
};
use uuid::Uuid;

pub type Tx = Transaction<'static, Postgres>;

fn options(key: &str) -> Result<PgConnectOptions> {
    let opts: PgConnectOptions = env::var(key)?.parse()?;
    ensure!(
        matches!(opts.get_host(), "127.0.0.1" | "localhost" | "::1")
            || matches!(opts.get_ssl_mode(), PgSslMode::VerifyFull),
        "remote PostgreSQL requires sslmode=verify-full"
    );
    Ok(opts)
}

pub async fn runtime() -> Result<PgPool> {
    let pool = PgPool::connect_with(options("DATABASE_URL")?).await?;
    let safe: bool = sqlx::query_scalar("SELECT bool_and(row_security_active(tbl)) FROM unnest(ARRAY['tenants','domains','mailboxes','api_keys','relay_settings','audit_events','mail','mail_events','sends','send_events','suppressions','callback_settings','webhook_endpoints','push_subscriptions','notification_jobs','sessions','send_notices','budget_packs','folders','imports','import_folders','import_failures','import_uploads','import_pieces','aliases','forward_targets','forward_jobs','forward_notices']) tbl")
        .fetch_one(&pool).await?;
    ensure!(
        safe,
        "DATABASE_URL must use a restricted role subject to row-level security"
    );
    // Platform tables are reached only through functions, schema_support only by the owner.
    let sealed: bool = sqlx::query_scalar("SELECT NOT bool_or(has_table_privilege(tbl,'SELECT,INSERT,UPDATE,DELETE'))
        FROM unnest(ARRAY['platform_settings','email_tokens','platform_keys','platform_sessions','schema_support','deleted_tenants','platform_relay','ses_cleanup','resend_cleanup','identities','sign_in_codes','backup_codes','daily_counts','signup_invites','forward_blocks']) tbl")
        .fetch_one(&pool).await?;
    ensure!(
        sealed,
        "DATABASE_URL must not have privileges on platform or schema tables"
    );
    let readable: bool =
        sqlx::query_scalar("SELECT has_column_privilege('imports','secret','SELECT')")
            .fetch_one(&pool)
            .await?;
    ensure!(
        !readable,
        "DATABASE_URL must not read import passwords directly"
    );
    Ok(pool)
}

/// Start a transaction limited to one tenant by row-level security.
pub async fn begin(pool: &PgPool, tenant: Uuid) -> Result<Tx, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('fay.tenant',$1,true)")
        .bind(tenant.to_string())
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

pub async fn operator() -> Result<PgPool> {
    Ok(PgPool::connect_with(options("MIGRATION_DATABASE_URL")?).await?)
}

/// Whether a newer FayMail has migrated this database. Fails if that release
/// made changes this version cannot work with.
async fn newer_schema(pool: &PgPool, known: i64) -> Result<bool> {
    let (history, support): (bool, bool) = sqlx::query_as(
        "SELECT to_regclass('_sqlx_migrations') IS NOT NULL,to_regclass('schema_support') IS NOT NULL",
    )
    .fetch_one(pool)
    .await?;
    if support {
        let oldest: i64 = sqlx::query_scalar("SELECT oldest FROM schema_support")
            .fetch_one(pool)
            .await?;
        ensure!(
            oldest <= known,
            "this database needs a newer FayMail version. Use that version, or restore the backup made before the upgrade"
        );
    }
    if !history {
        return Ok(false);
    }
    Ok(
        sqlx::query_scalar("SELECT coalesce(max(version),0)>$1 FROM _sqlx_migrations")
            .bind(known)
            .fetch_one(pool)
            .await?,
    )
}

pub async fn migrate() -> Result<()> {
    let pool = operator().await?;
    let mut migrator = sqlx::migrate!();
    let known = migrator.iter().map(|m| m.version).max().unwrap_or(0);
    let newer = newer_schema(&pool, known).await?;
    // An earlier release leaves the migrations of a later one in place.
    migrator.set_ignore_missing(true);
    migrator.run(&pool).await?;
    let app = options("DATABASE_URL")?;
    let role: String = sqlx::query_scalar("SELECT quote_ident($1)")
        .bind(app.get_username())
        .fetch_one(&pool)
        .await?;
    sqlx::raw_sql(&format!(
        "GRANT USAGE ON SCHEMA public TO {role};
        GRANT SELECT,UPDATE(quota_bytes,used_bytes,daily_recipients,sent_on,sent_recipients,sent_month,month_recipients) ON tenants TO {role};
        GRANT SELECT,INSERT,UPDATE ON domains,mailboxes,api_keys,relay_settings TO {role};
        GRANT SELECT,INSERT ON audit_events,mail_events TO {role};
        -- The operator moves a hosted tenant back to platform sending.
        GRANT DELETE ON relay_settings TO {role};
        GRANT SELECT,INSERT,DELETE,UPDATE(state,email_id,flags,modseq) ON mail TO {role};
        GRANT EXECUTE ON FUNCTION fay_route(text),fay_promote(uuid,uuid,uuid),fay_claim_send(),fay_claim_notification(),fay_pending_notices(),
            fay_platform_auth(uuid,bytea),fay_platform_session(uuid,bytea,boolean),fay_platform_settings(),
            fay_platform_configure(jsonb),fay_platform_tenants(),fay_platform_update(uuid,jsonb),
            fay_email_token(text,bytea,text),fay_signup_token(text,bytea,bytea),fay_sign_up(bytea,uuid,text),fay_sign_in(bytea),
            fay_trial_notices(),fay_trial_noticed(uuid,smallint),fay_pause_notices(),
            fay_pause_noticed(uuid,smallint,timestamptz),fay_deleted_notices(),fay_deleted_noticed(uuid),
            fay_daily_limit(uuid),fay_hold_senders(),fay_hold_notices(),fay_hold_noticed(uuid,timestamptz),
            fay_platform_relay(),fay_ses_tenants(),fay_ses_tenant_made(uuid,text,text),fay_ses_domains(),
            fay_ses_domain_seen(uuid,text,text,text[]),fay_ses_status(uuid,text,text),
            fay_ses_cleanups(),fay_ses_cleaned(bigint),fay_resend_domains(),
            fay_resend_domain_seen(uuid,text,text,text,jsonb),fay_platform_send_tenant(uuid),fay_resend_cleanups(),fay_resend_cleaned(bigint),
            fay_pack_month(uuid),fay_add_packs(uuid,text,bigint),fay_pack_recipients(uuid),fay_budget(uuid),
            fay_budget_set(uuid,smallint,text,text),fay_pack_notices(),fay_pack_noticed(uuid,text,timestamptz),
            fay_pack_rollover(),fay_platform_packs(date,uuid),fay_identity_password(text),
            fay_identity_attempt(uuid,boolean),fay_identity_keys(uuid),fay_password_token(text,bytea),
            fay_set_password(bytea,text),fay_password_link(bytea),fay_tenant_people(uuid),fay_identities(),
            fay_password_reset(text,bytea,integer),fay_identity_ensure(text,text),fay_key_identity(uuid,uuid),
            fay_account_password(uuid,text),fay_account_recovery(uuid,text),fay_tenant_members(uuid),
            fay_two_factor(uuid),fay_code_start(uuid,text,bytea,bytea),fay_code_check(bytea,text,bytea,bytea),
            fay_two_factor_on(uuid,bytea[]),fay_two_factor_off(uuid),fay_two_factor_reset(uuid,uuid),
            fay_signup_link(bytea),fay_owner_identity(text,text),fay_claim_import(),fay_import_secret(uuid),
            fay_promote_import(uuid,uuid,uuid,boolean),fay_import_notices(),fay_import_noticed(uuid,uuid,text),
            fay_imports_enabled(),fay_upload_room(bigint,bigint),fay_claim_upload(),fay_uploads_to_delete(),
            fay_send_opened(uuid), fay_unsubscribe(uuid, boolean),
            fay_count_signins(text,bigint),fay_platform_overview(date,date) TO {role};
        GRANT SELECT,INSERT,UPDATE ON sends,callback_settings TO {role};
        GRANT SELECT,INSERT ON send_events TO {role};
        GRANT SELECT ON budget_packs TO {role};
        GRANT SELECT,INSERT,UPDATE,DELETE ON folders TO {role};
        GRANT EXECUTE ON FUNCTION fay_default_folders(uuid,uuid) TO {role};
        -- The old server's password is written here but read only through fay_import_secret.
        GRANT INSERT,UPDATE,DELETE ON imports TO {role};
        GRANT SELECT(tenant_id,import_id,mailbox_id,state,reason,resume,error,detail,kind,preset,host,port,username,use_packs,
            created_by,created_at,first_pass_at,last_pass_at,finished_at,secret_deleted_at,next_run_at,backoff,
            login_failures,noticed,copied_noticed,lease_id,lease_expires_at) ON imports TO {role};
        GRANT SELECT,INSERT,UPDATE,DELETE ON import_folders,import_failures TO {role};
        GRANT SELECT,INSERT,UPDATE ON import_uploads TO {role};
        GRANT SELECT,INSERT ON import_pieces TO {role};
        GRANT SELECT,INSERT,DELETE ON aliases TO {role};
        GRANT SELECT,INSERT,UPDATE,DELETE ON forward_targets TO {role};
        GRANT SELECT,UPDATE ON forward_jobs TO {role};
        GRANT SELECT,INSERT ON forward_notices TO {role};
        GRANT EXECUTE ON FUNCTION fay_claim_send(boolean),fay_claim_forward(),fay_forward_cleared(),fay_forward_link(uuid,text),
            fay_forward_blocked(text),fay_forward_blocks(),fay_forward_unblock(text),fay_forward_allow(uuid,boolean),
            fay_forward_notices(),fay_forward_noticed(uuid,uuid),
            fay_setup_notices(),fay_setup_noticed(uuid,text),
            fay_claim_next(integer,bigint,bigint),fay_service_bounces() TO {role};
        GRANT SELECT,INSERT,DELETE ON suppressions TO {role};
        GRANT SELECT,INSERT,UPDATE,DELETE ON webhook_endpoints,push_subscriptions,sessions TO {role};
        GRANT SELECT,INSERT,UPDATE ON notification_jobs TO {role};
        GRANT SELECT,INSERT,DELETE ON send_notices TO {role};"
    ))
    .execute(&pool)
    .await?;
    runtime().await?;
    if newer {
        println!("A newer FayMail version migrated this database. This version can still use it.");
    }
    println!("Migrations applied. API role subject to row-level security.");
    Ok(())
}

pub async fn issue(
    tx: &mut Tx,
    tenant: Uuid,
    mailbox: Option<Uuid>,
    scope: &str,
    push: bool,
    ttl: Option<i32>,
) -> Result<Value, sqlx::Error> {
    let secret = hex::encode(random::<[u8; 32]>());
    let token = format!("fm_{tenant}_{secret}");
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO api_keys(tenant_id,mailbox_id,scope,push_register,prefix,digest,expires_at)
        VALUES ($1,$2,$3,$4,$5,$6,now()+$7::int * interval '1 second') RETURNING key_id",
    )
    .bind(tenant)
    .bind(mailbox)
    .bind(scope)
    .bind(push)
    .bind(&secret[..10])
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .bind(ttl)
    .fetch_one(&mut **tx)
    .await?;
    Ok(json!({"tenant_id":tenant,"key_id":id,"scope":scope,"token":token}))
}

pub async fn bootstrap(name: Option<(&str, i64)>, tenant: Uuid) -> Result<()> {
    let mut tx = operator().await?.begin().await?;
    if let Some((name, limit)) = name {
        ensure!(
            !name.trim().is_empty() && limit > 0,
            "invalid name or limit"
        );
        sqlx::query("INSERT INTO tenants(tenant_id,name,quota_bytes) VALUES($1,$2,$3)")
            .bind(tenant)
            .bind(name.trim())
            .bind(limit)
            .execute(&mut *tx)
            .await?;
    }
    let key = issue(&mut tx, tenant, None, "admin", false, None).await?;
    sqlx::query("INSERT INTO audit_events(tenant_id,action,subject) VALUES($1,'admin.issued',$2)")
        .bind(tenant)
        .bind(key["key_id"].as_str().unwrap())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    println!("{key}");
    Ok(())
}

// Only the operator can export across tenant boundaries. These targets are offline fixtures.
pub async fn export() -> Result<()> {
    let pool = operator().await?;
    // An inactive or send-only mailbox, and an alias to one, receives nothing.
    let rows: Vec<(String, Option<String>, bool)> = sqlx::query_as(
        "SELECT address,CASE WHEN active THEN provider END,active AND receives FROM mailboxes JOIN domains USING(tenant_id,domain)
        LEFT JOIN relay_settings USING(tenant_id) WHERE verified_at IS NOT NULL
        UNION ALL
        SELECT a.address,NULL,m.active AND m.receives FROM aliases a JOIN domains d USING(tenant_id,domain)
        JOIN mailboxes m USING(tenant_id,mailbox_id) WHERE d.verified_at IS NOT NULL",
    )
    .fetch_all(&pool)
    .await?;
    let catch_all: Vec<String> = sqlx::query_scalar(
        "SELECT d.domain FROM domains d JOIN mailboxes m ON m.tenant_id=d.tenant_id AND m.mailbox_id=d.catch_all
        WHERE d.verified_at IS NOT NULL AND m.active AND m.receives",
    )
    .fetch_all(&pool)
    .await?;
    let mut table = BTreeMap::new();
    for (addr, relay, receives) in rows {
        ensure!(super::valid_address(&addr), "invalid database address");
        table.insert(addr, (relay.unwrap_or_default(), receives));
    }
    let mut domains = BTreeSet::new();
    for domain in catch_all {
        ensure!(
            super::valid_address(&format!("x@{domain}")),
            "invalid database domain"
        );
        domains.insert(domain);
    }
    super::write_routes(table, domains)
}

/// Issues a platform console key, or revokes one. Operator only.
pub async fn platform_key(revoke: Option<Uuid>) -> Result<()> {
    let pool = operator().await?;
    if let Some(id) = revoke {
        let done = sqlx::query(
            "UPDATE platform_keys SET revoked_at=coalesce(revoked_at,now()) WHERE key_id=$1",
        )
        .bind(id)
        .execute(&pool)
        .await?
        .rows_affected();
        ensure!(done == 1, "no such platform key");
        println!("Revoked platform key {id}");
        return Ok(());
    }
    let secret = hex::encode(random::<[u8; 32]>());
    let token = format!("fp_{secret}");
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO platform_keys(prefix,digest) VALUES($1,$2) RETURNING key_id",
    )
    .bind(&secret[..10])
    .bind(Sha256::digest(token.as_bytes()).to_vec())
    .fetch_one(&pool)
    .await?;
    println!("{}", json!({"key_id":id,"scope":"platform","token":token}));
    Ok(())
}
