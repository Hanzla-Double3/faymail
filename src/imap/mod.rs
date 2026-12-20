//! IMAP access to one mailbox per login, for mail clients. It reads the same
//! messages as the API: the cursor ID is the UID, and the stored bytes are
//! served unchanged. A login is the mailbox address and a `mail:imap` key.
mod mime;
mod proto;
mod session;

use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashMap,
    env,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};
use tokio::{net::TcpListener, sync::broadcast};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig,
        crypto::ring,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
        server::{ClientHello, ResolvesServerCert},
        sign::CertifiedKey,
    },
};
use uuid::Uuid;

/// Whether this installation offers IMAP, from `FAY_ACCESS`.
pub fn enabled() -> Result<bool> {
    let value = env::var("FAY_ACCESS")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "api".into());
    let modes: Vec<&str> = value.split(',').map(str::trim).collect();
    ensure!(
        modes.contains(&"api") && modes.iter().all(|m| matches!(*m, "api" | "imap")),
        "FAY_ACCESS must be api or api,imap"
    );
    Ok(modes.contains(&"imap"))
}

/// The host and port mail clients use, shown in the dashboard.
pub fn public() -> Result<Option<(String, u16, bool)>> {
    if !enabled()? {
        return Ok(None);
    }
    let set = |name| env::var(name).ok().filter(|v: &String| !v.is_empty());
    let host = set("FAY_IMAP_HOST")
        .or_else(|| set("FAY_HOSTNAME"))
        .unwrap_or_else(|| "localhost".into());
    let port = match set("FAY_IMAP_PUBLIC_PORT") {
        Some(p) => p.parse()?,
        None => listen_address()?.port(),
    };
    // The API runs apart from the IMAP service, so it may be told about TLS.
    let tls = match set("FAY_IMAP_PUBLIC_TLS").as_deref() {
        Some("true") => true,
        Some("false") => false,
        Some(_) => bail!("FAY_IMAP_PUBLIC_TLS must be true or false"),
        None => set("FAY_IMAP_TLS_CERT").is_some(),
    };
    Ok(Some((host, port, tls)))
}

fn listen_address() -> Result<SocketAddr> {
    Ok(env::var("FAY_IMAP_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:1143".into())
        .parse()?)
}

/// Reloads the certificate when Caddy renews it.
#[derive(Debug)]
struct Certificate {
    cert: PathBuf,
    key: PathBuf,
    loaded: Mutex<(Instant, Option<SystemTime>, Option<Arc<CertifiedKey>>)>,
}

/// ring keeps the build free of a C toolchain dependency. Its provider lacks
/// post-quantum key exchange, which mail clients rarely offer yet.
#[allow(deprecated)]
fn provider() -> tokio_rustls::rustls::crypto::CryptoProvider {
    ring::default_provider()
}

impl Certificate {
    fn load(&self) -> Result<Arc<CertifiedKey>> {
        let chain = CertificateDer::pem_file_iter(&self.cert)
            .context("certificate")?
            .collect::<Result<Vec<_>, _>>()?;
        let key = PrivateKeyDer::from_pem_file(&self.key).context("private key")?;
        Ok(Arc::new(CertifiedKey::from_der(chain, key, &provider())?))
    }
    fn modified(&self) -> Option<SystemTime> {
        let a = std::fs::metadata(&self.cert)
            .and_then(|m| m.modified())
            .ok()?;
        let b = std::fs::metadata(&self.key)
            .and_then(|m| m.modified())
            .ok()?;
        Some(a.max(b))
    }
}

impl ResolvesServerCert for Certificate {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let mut loaded = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
        if loaded.2.is_none() || loaded.0.elapsed() > Duration::from_secs(60) {
            loaded.0 = Instant::now();
            let modified = self.modified();
            if loaded.2.is_none() || modified != loaded.1 {
                match self.load() {
                    Ok(key) => *loaded = (Instant::now(), modified, Some(key)),
                    Err(e) => eprintln!("IMAP certificate not loaded: {e:#}"),
                }
            }
        }
        loaded.2.clone()
    }
}

fn tls() -> Result<Option<TlsAcceptor>> {
    let (Some(cert), Some(key)) = (
        env::var_os("FAY_IMAP_TLS_CERT"),
        env::var_os("FAY_IMAP_TLS_KEY"),
    ) else {
        return Ok(None);
    };
    let resolver = Certificate {
        cert: cert.into(),
        key: key.into(),
        loaded: Mutex::new((Instant::now(), None, None)),
    };
    // A missing certificate is reported now. Caddy may still be obtaining it,
    // so keep running and load it on the first connection.
    if let Err(e) = resolver.load() {
        eprintln!("IMAP certificate not loaded yet: {e:#}");
    }
    let config = ServerConfig::builder_with_provider(Arc::new(provider()))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(resolver));
    Ok(Some(TlsAcceptor::from(Arc::new(config))))
}

/// Connection and failed-login counts per client address.
#[derive(Default)]
pub struct Limits {
    open: HashMap<IpAddr, u32>,
    total: u32,
    failures: HashMap<IpAddr, (Instant, u32)>,
}

const PER_ADDRESS: u32 = 20;
const FAILURES: u32 = 10;
const FAILURE_WINDOW: Duration = Duration::from_secs(900);

pub struct Shared {
    pub pool: sqlx::PgPool,
    pub store: crate::storage::Store,
    pub changes: broadcast::Sender<Uuid>,
    pub limits: Mutex<Limits>,
    max_connections: u32,
}

impl Shared {
    fn limits(&self) -> std::sync::MutexGuard<'_, Limits> {
        self.limits.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Too many failed logins from this address recently.
    pub fn blocked(&self, ip: IpAddr) -> bool {
        let mut limits = self.limits();
        match limits.failures.get(&ip) {
            Some((since, _)) if since.elapsed() > FAILURE_WINDOW => {
                limits.failures.remove(&ip);
                false
            }
            Some((_, n)) => *n >= FAILURES,
            None => false,
        }
    }
    pub fn failed(&self, ip: IpAddr) {
        let mut limits = self.limits();
        if limits.failures.len() > 100_000 {
            limits.failures.clear();
        }
        let entry = limits.failures.entry(ip).or_insert((Instant::now(), 0));
        entry.1 += 1;
    }
}

struct Slot(Arc<Shared>, IpAddr);
impl Drop for Slot {
    fn drop(&mut self) {
        let mut limits = self.0.limits();
        limits.total -= 1;
        if let Some(n) = limits.open.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                limits.open.remove(&self.1);
            }
        }
    }
}

fn admit(shared: &Arc<Shared>, ip: IpAddr) -> Option<Slot> {
    let mut limits = shared.limits();
    let open = limits.open.get(&ip).copied().unwrap_or(0);
    if limits.total >= shared.max_connections || open >= PER_ADDRESS {
        return None;
    }
    limits.total += 1;
    limits.open.insert(ip, open + 1);
    Some(Slot(shared.clone(), ip))
}

/// Forwards mailbox change notices from PostgreSQL to the sessions.
async fn listen(pool: sqlx::PgPool, changes: broadcast::Sender<Uuid>) {
    loop {
        let result = async {
            let mut listener = sqlx::postgres::PgListener::connect_with(&pool).await?;
            listener.listen("fay_mail").await?;
            // Sessions recheck after a reconnect, in case a notice was missed.
            let _ = changes.send(Uuid::nil());
            loop {
                let notice = listener.recv().await?;
                if let Ok(id) = notice.payload().parse() {
                    let _ = changes.send(id);
                }
            }
            #[allow(unreachable_code)]
            Ok::<(), sqlx::Error>(())
        }
        .await;
        if let Err(e) = result {
            eprintln!("IMAP change listener: {e}");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

pub async fn run() -> Result<()> {
    if !enabled()? {
        bail!("IMAP is off. Set FAY_ACCESS=api,imap to offer it");
    }
    let address = listen_address()?;
    let acceptor = tls()?;
    ensure!(
        acceptor.is_some() || address.ip().is_loopback(),
        "IMAP outside loopback requires FAY_IMAP_TLS_CERT and FAY_IMAP_TLS_KEY"
    );
    let max_connections = env::var("FAY_IMAP_MAX_CONNECTIONS")
        .unwrap_or_else(|_| "1000".into())
        .parse()?;
    let pool = crate::db::runtime().await?;
    let (changes, _) = broadcast::channel(1024);
    let shared = Arc::new(Shared {
        pool: pool.clone(),
        store: crate::storage::Store::configured()?,
        changes: changes.clone(),
        limits: Mutex::new(Limits::default()),
        max_connections,
    });
    tokio::spawn(listen(pool, changes));
    let listener = TcpListener::bind(address).await?;
    println!(
        "FayMail IMAP listening on {}{}",
        listener.local_addr()?,
        if acceptor.is_some() { " with TLS" } else { "" }
    );
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        let (socket, peer) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(pair) => pair,
                Err(e) => {
                    eprintln!("IMAP accept: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
            _ = crate::stopped() => break,
        };
        while tasks.try_join_next().is_some() {}
        let ip = peer.ip().to_canonical();
        let Some(slot) = admit(&shared, ip) else {
            drop(socket);
            continue;
        };
        let _ = socket.set_nodelay(true);
        let (shared, acceptor) = (shared.clone(), acceptor.clone());
        tasks.spawn(async move {
            let _slot = slot;
            let result = match acceptor {
                Some(acceptor) => {
                    match tokio::time::timeout(Duration::from_secs(20), acceptor.accept(socket))
                        .await
                    {
                        Ok(Ok(stream)) => session::serve(stream, ip, shared).await,
                        _ => Ok(()),
                    }
                }
                None => session::serve(socket, ip, shared).await,
            };
            if let Err(e) = result {
                let text = e.to_string();
                if !text.contains("reset") && !text.contains("broken pipe") && !text.contains("eof")
                {
                    eprintln!("IMAP session ended: {text}");
                }
            }
        });
    }
    // Sessions end with the process. Clients reconnect and resynchronize.
    tasks.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_access_mode() {
        // SAFETY: tests in this module do not run concurrently with other env readers.
        let check = |value: &str| {
            unsafe { env::set_var("FAY_ACCESS", value) };
            enabled().ok()
        };
        assert_eq!(check("api"), Some(false));
        assert_eq!(check("api,imap"), Some(true));
        assert_eq!(check(" api , imap "), Some(true));
        assert_eq!(check("imap"), None);
        assert_eq!(check("api,pop"), None);
        unsafe { env::remove_var("FAY_ACCESS") };
        assert_eq!(enabled().ok(), Some(false));
    }
}
