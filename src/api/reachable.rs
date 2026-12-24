//! Whether the domains of a message's recipients can get mail at all. A typing
//! mistake is then refused at once instead of bouncing later. Only a clear
//! answer from DNS refuses: any failure or delay lets the message pass.
use super::{
    Error,
    records::{self, Takes},
};
use axum::http::StatusCode;
use std::{
    collections::{HashMap, HashSet},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

const NO_DOMAIN: Error = Error(StatusCode::UNPROCESSABLE_ENTITY, "no_such_domain");
const NO_MAIL: Error = Error(StatusCode::UNPROCESSABLE_ENTITY, "domain_takes_no_mail");

/// The longest a message waits for its domains.
const PATIENCE: Duration = Duration::from_secs(3);
const REMEMBERED: usize = 20_000;

static ON: LazyLock<bool> = LazyLock::new(|| {
    !std::env::var("FAY_CHECK_RECIPIENT_DOMAINS").is_ok_and(|v| v.trim() == "off")
});
static LOOKUPS: Semaphore = Semaphore::const_new(16);
type Known = HashMap<String, (Instant, Option<Takes>)>;
static KNOWN: LazyLock<Mutex<Known>> = LazyLock::new(Default::default);

/// A domain that exists stays known for an hour. A missing one may be
/// registered any minute, and after a failure DNS may work again.
fn lasts(found: Option<Takes>) -> Duration {
    Duration::from_secs(match found {
        Some(Takes::Mail) => 3600,
        Some(_) => 60,
        None => 30,
    })
}

fn known(domain: &str) -> Option<Option<Takes>> {
    let known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    let (at, found) = known.get(domain)?;
    (at.elapsed() < lasts(*found)).then_some(*found)
}

fn remember(domain: String, found: Option<Takes>) {
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    if known.len() >= REMEMBERED {
        known.retain(|_, (at, found)| at.elapsed() < lasts(*found));
        if known.len() >= REMEMBERED {
            known.clear();
        }
    }
    known.insert(domain, (Instant::now(), found));
}

async fn ask(domain: String) -> Option<Takes> {
    if let Some(found) = known(&domain) {
        return found;
    }
    let _slot = LOOKUPS.acquire().await.ok()?;
    // Another message may have asked while this one waited.
    if let Some(found) = known(&domain) {
        return found;
    }
    let found = records::takes(&domain).await;
    remember(domain, found);
    found
}

/// The refusal for a message to these addresses, if one of their domains
/// surely cannot get it.
pub(super) async fn check(addresses: impl Iterator<Item = &String>) -> Option<Error> {
    if !*ON {
        return None;
    }
    let domains: HashSet<String> = addresses
        .filter_map(|a| Some(a.rsplit_once('@')?.1.to_ascii_lowercase()))
        .collect();
    let mut asked = tokio::task::JoinSet::new();
    for domain in domains {
        // Its answer is remembered even when this message no longer waits.
        let ask = tokio::spawn(ask(domain));
        asked.spawn(async move { ask.await.ok().flatten() });
    }
    let end = tokio::time::Instant::now() + PATIENCE;
    while let Ok(Some(found)) = tokio::time::timeout_at(end, asked.join_next()).await {
        match found.ok().flatten() {
            Some(Takes::Nothing) => return Some(NO_DOMAIN),
            Some(Takes::NoMail) => return Some(NO_MAIL),
            _ => {}
        }
    }
    None
}
