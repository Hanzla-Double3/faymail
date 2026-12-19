mod api;
mod db;
mod guard;
mod inbox;
mod notify;
mod outbound;
mod push;
mod relay;
mod secrets;
mod storage;
mod transport;
mod web;

use anyhow::{Result, bail, ensure};
use serde::Deserialize;
use std::os::unix::fs::PermissionsExt;
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::Write,
    path::Path,
};
use tempfile::NamedTempFile;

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

fn routes(config: Config) -> Result<BTreeMap<String, String>> {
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
                result.insert(address, tenant.relay.clone()).is_none(),
                "duplicate mailbox"
            );
        }
    }
    ensure!(!result.is_empty(), "no recipients");
    Ok(result)
}

fn publish(path: &Path) -> Result<()> {
    let rows = routes(toml::from_str(&fs::read_to_string(path)?)?)?;
    write_routes(rows)
}

fn write_routes(rows: BTreeMap<String, String>) -> Result<()> {
    let dir = Path::new(".local/routes");
    fs::create_dir_all(dir)?;
    for table in ["resend", "ses", "recipients"] {
        let mut tmp = NamedTempFile::new_in(dir)?;
        for (address, provider) in &rows {
            if table == "recipients" || provider == table {
                writeln!(tmp, "{address}")?;
            }
        }
        tmp.as_file().sync_all()?;
        tmp.persist(dir.join(table))?;
    }
    println!("Published {} mailboxes", rows.len());
    Ok(())
}

fn main() -> Result<()> {
    fs::create_dir_all(".local")?;
    ensure!(
        Path::new(".local").symlink_metadata()?.is_dir(),
        "invalid lab directory"
    );
    fs::set_permissions(".local", fs::Permissions::from_mode(0o700))?;
    let args: Vec<_> = env::args().skip(1).collect();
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
                    [cmd] if cmd=="cleanup" => inbox::cleanup().await,
                    [cmd] if cmd=="api" => api::run().await,
                    [cmd] if cmd=="storage-check" => storage::check().await,
                    _ => bail!("usage: faymail routes [file.toml] | serve | migrate | tenant-create NAME BYTES | admin-key TENANT_ID | routes-db | receive | relays | send-worker | notify-worker | cleanup | api | storage-check"),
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
