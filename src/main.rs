mod api;
mod bridge;
mod counts;
mod db;
mod domain_connect;
mod forward;
mod guard;
mod imap;
mod import;
mod inbox;
mod limit;
mod mailbox;
mod maintain;
mod notify;
mod outbound;
mod platform_resend;
mod platform_ses;
mod push;
mod relay;
mod resend;
mod secrets;
mod ses;
mod storage;
mod transport;
mod web;

use anyhow::{Result, bail, ensure};
use serde::Deserialize;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::Write,
    path::Path,
};
use tempfile::NamedTempFile;

/// Set when the process was asked to stop. Workers take no new jobs.
static STOPPING: AtomicBool = AtomicBool::new(false);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    tenant: Vec<Tenant>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tenant {
    id: String,
    relay: String,
    mailboxes: Vec<String>,
}

fn valid_address(address: &str) -> bool {
    let Some((local, domain)) = address.split_once('@') else {
        return false;
    };
    let basic = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    address.len() <= 254
        && (1..=64).contains(&local.len())
        && !local.starts_with('.')
        && !local.ends_with('.')
        && !local.contains("..")
        && local.bytes().all(|b| basic(b) || b"._+-".contains(&b))
        && domain.contains('.')
        && domain.split('.').all(|part| {
            (1..=63).contains(&part.len())
                && !part.starts_with('-')
                && !part.ends_with('-')
                && part.bytes().all(|b| basic(b) || b == b'-')
        })
}

/// Each address maps to its relay and whether it receives mail. An address
/// that does not receive is listed as closed, so a catch-all skips it.
type Routes = BTreeMap<String, (String, bool)>;

fn routes(config: Config) -> Result<Routes> {
    let mut names = BTreeSet::new();
    let mut result = BTreeMap::new();
    for tenant in config.tenant {
        ensure!(
            !tenant.id.trim().is_empty() && names.insert(tenant.id),
            "empty or duplicate tenant"
        );
        ensure!(
            matches!(tenant.relay.as_str(), "resend" | "ses"),
            "invalid relay"
        );
        ensure!(!tenant.mailboxes.is_empty(), "empty tenant");
        for address in tenant.mailboxes {
            ensure!(valid_address(&address), "invalid mailbox {address:?}");
            ensure!(
                result
                    .insert(address, (tenant.relay.clone(), true))
                    .is_none(),
                "duplicate mailbox"
            );
        }
    }
    ensure!(!result.is_empty(), "no recipients");
    Ok(result)
}

fn publish(path: &Path) -> Result<()> {
    let rows = routes(toml::from_str(&fs::read_to_string(path)?)?)?;
    write_routes(rows, BTreeSet::new())
}

fn write_routes(rows: Routes, catch_all: BTreeSet<String>) -> Result<()> {
    let dir = Path::new(".local/routes");
    fs::create_dir_all(dir)?;
    let mut changed = false;
    for table in ["resend", "ses", "recipients", "closed", "catchall"] {
        let text: String = if table == "catchall" {
            catch_all
                .iter()
                .map(|domain| format!("{domain}\n"))
                .collect()
        } else {
            rows.iter()
                .filter(|(_, (provider, receives))| match table {
                    "recipients" => *receives,
                    "closed" => !*receives,
                    _ => provider == table,
                })
                .map(|(address, _)| format!("{address}\n"))
                .collect()
        };
        // Maddy reloads a table whenever its file changes.
        if fs::read_to_string(dir.join(table)).is_ok_and(|old| old == text) {
            continue;
        }
        let mut tmp = NamedTempFile::new_in(dir)?;
        tmp.write_all(text.as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(dir.join(table))?;
        changed = true;
    }
    if changed {
        println!("Published {} mailboxes", rows.len());
    }
    Ok(())
}

/// Completes when the process is asked to stop.
async fn stopped() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("signal handler");
    tokio::select! {
        _ = term.recv() => (),
        _ = tokio::signal::ctrl_c() => (),
    }
}

/// Wait for worker loops that end once `STOPPING` is set, so that each finishes
/// the job it holds. A panic in one of them stops the process.
async fn drain(mut tasks: tokio::task::JoinSet<()>) -> Result<()> {
    tokio::spawn(async {
        stopped().await;
        STOPPING.store(true, Ordering::Relaxed);
    });
    while let Some(result) = tasks.join_next().await {
        result?;
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    // Runs on a desktop, away from a server's files.
    if let [cmd, flag, url] = args.as_slice()
        && cmd == "mcp"
        && flag == "--url"
    {
        return tokio::runtime::Runtime::new()?.block_on(bridge::run(url));
    }
    fs::create_dir_all(".local")?;
    ensure!(
        Path::new(".local").symlink_metadata()?.is_dir(),
        "invalid lab directory"
    );
    fs::set_permissions(".local", fs::Permissions::from_mode(0o700))?;
    match args.as_slice() {
        [cmd] if cmd == "routes" => publish(Path::new("config/tenants.toml")),
        [cmd, path] if cmd == "routes" => publish(Path::new(path)),
        [cmd] if cmd == "serve" => transport::serve(),
        _ => {
            dotenvy::from_filename(".env").ok();
            tokio::runtime::Runtime::new()?.block_on(async {
                match args.as_slice() {
                    [cmd] if cmd=="migrate" => db::migrate().await,
                    [cmd,name,bytes] if cmd=="tenant-create" => db::bootstrap(Some((name,bytes.parse()?)),uuid::Uuid::new_v4()).await,
                    [cmd,id] if cmd=="admin-key" => db::bootstrap(None,id.parse()?).await,
                    [cmd] if cmd=="routes-db" => db::export().await,
                    [cmd] if cmd=="receive" => inbox::receive().await,
                    [cmd] if cmd=="relays" => relay::render().await,
                    [cmd] if cmd=="send-worker" => outbound::run().await,
                    [cmd] if cmd=="notify-worker" => notify::run().await,
                    [cmd] if cmd=="import-worker" => import::worker::run().await,
                    [cmd] if cmd=="cleanup" => maintain::cleanup().await,
                    [cmd] if cmd=="maintain" => maintain::run().await,
                    [cmd] if cmd=="verify" => maintain::verify().await,
                    [cmd] if cmd=="after-restore" => maintain::after_restore().await,
                    [cmd] if cmd=="health" => api::health_check().await,
                    [cmd] if cmd=="api" => api::run().await,
                    [cmd] if cmd=="imap" => imap::run().await,
                    [cmd] if cmd=="platform-key" => db::platform_key(None).await,
                    [cmd,action,id] if cmd=="platform-key" && action=="revoke" => db::platform_key(Some(id.parse()?)).await,
                    [cmd] if cmd=="storage-check" => storage::check().await,
                    [cmd, rest @ ..] if cmd=="invite" => api::invite(rest).await,
                    [cmd, rest @ ..] if cmd=="signup-invite" => api::signup_invite(rest).await,
                    [cmd, rest @ ..] if cmd=="forward-declined" => api::forward_declined(rest).await,
                    [cmd, rest @ ..] if cmd=="domain-connect" => domain_connect::command(rest),
                    _ => bail!("usage: faymail routes [file.toml] | serve | migrate | tenant-create NAME BYTES | admin-key TENANT_ID | routes-db | receive | relays | send-worker | notify-worker | import-worker | cleanup | maintain | verify | after-restore | api | imap | health | storage-check | platform-key [revoke ID] | invite EMAIL [--operator] [--tenant ID]... [--print] | signup-invite create EMAIL|list|revoke ID | forward-declined [remove ADDRESS] | domain-connect templates|key | mcp --url URL"),
                }
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_table_injection() {
        assert!(valid_address("hello+sales@one.test"));
        for bad in [
            "@one.test",
            "a@b.test: x",
            "x@y.test\nz@a.test",
            "a@.test",
            "a..b@d.test",
            "x@b.test#",
        ] {
            assert!(!valid_address(bad));
        }
    }
    #[test]
    fn reject_shared_mailbox() {
        let tenant = |id: &str| Tenant {
            id: id.into(),
            relay: "ses".into(),
            mailboxes: vec!["same@a.test".into()],
        };
        let config = Config {
            tenant: vec![tenant("one"), tenant("two")],
        };
        assert!(routes(config).is_err());
    }
}
