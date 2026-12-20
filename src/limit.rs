//! Request limit per client address. Only a proxy on this host or on a private
//! network can connect, so the last X-Forwarded-For entry is the address that
//! proxy saw. Without the header, requests from this host are not limited and
//! others count against the address that connected.
use axum::{
    Json,
    extract::{ConnectInfo, Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde_json::json;
use std::{
    collections::HashMap,
    env,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const WINDOW: Duration = Duration::from_secs(60);
/// Bounds memory within one window.
const MAX_CLIENTS: usize = 100_000;

#[derive(Clone)]
pub struct Limit(Arc<Mutex<Window>>, u32);

struct Window {
    started: Instant,
    seen: HashMap<IpAddr, u32>,
}

/// One IPv6 customer normally controls a whole /64.
fn network(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(ip) => Ipv6Addr::from_bits(ip.to_bits() >> 64 << 64).into(),
        ip => ip,
    }
}

/// Who sent a request, for handlers with limits of their own. None on this host.
#[derive(Clone, Copy)]
pub struct Client(pub Option<IpAddr>);

fn client(forwarded: Option<&str>, peer: IpAddr) -> Option<IpAddr> {
    forwarded
        .and_then(|list| list.rsplit(',').next()?.trim().parse().ok())
        .or((!peer.to_canonical().is_loopback()).then_some(peer))
        .map(network)
}

impl Limit {
    pub fn configured() -> anyhow::Result<Self> {
        let per_minute = env::var("FAY_RATE_LIMIT")
            .unwrap_or_else(|_| "600".into())
            .parse()?;
        Ok(Self::new(per_minute))
    }

    fn new(per_minute: u32) -> Self {
        let window = Window {
            started: Instant::now(),
            seen: HashMap::new(),
        };
        Self(Arc::new(Mutex::new(window)), per_minute)
    }

    /// Seconds to wait when this client has used up the current minute.
    fn check(&self, ip: IpAddr, now: Instant) -> Option<u64> {
        let mut window = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if now.duration_since(window.started) >= WINDOW || window.seen.len() >= MAX_CLIENTS {
            window.started = now;
            window.seen.clear();
        }
        let count = window.seen.entry(ip).or_default();
        *count = count.saturating_add(1);
        (self.1 > 0 && *count > self.1)
            .then(|| (WINDOW - now.duration_since(window.started)).as_secs() + 1)
    }
}

pub async fn enforce(
    State(limit): State<Limit>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut request: Request,
    next: Next,
) -> Response {
    let forwarded = request.headers().get_all("x-forwarded-for");
    let forwarded = forwarded.iter().next_back().and_then(|v| v.to_str().ok());
    let ip = client(forwarded, peer.ip());
    if let Some(wait) = ip.and_then(|ip| limit.check(ip, Instant::now())) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [
                (header::RETRY_AFTER, wait.to_string()),
                (header::CACHE_CONTROL, "no-store".into()),
            ],
            Json(json!({"error":"rate_limited"})),
        )
            .into_response();
    }
    request.extensions_mut().insert(Client(ip));
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_each_client_per_minute() {
        let host: IpAddr = "127.0.0.1".parse().unwrap();
        let client = |list| client(Some(list), host);
        let a = client("6.6.6.6, 203.0.113.9").unwrap();
        assert_eq!(a, "203.0.113.9".parse::<IpAddr>().unwrap());
        assert_eq!(client("2001:db8::1"), client("2001:db8::ffff:2"));
        assert_ne!(client("2001:db8::1"), client("2001:db8:0:1::1"));
        assert_eq!(client("::ffff:203.0.113.9"), Some(a));
        assert_eq!(client("unknown"), None);
        // A direct caller on a private network cannot avoid the limit.
        let other: IpAddr = "172.18.0.9".parse().unwrap();
        assert_eq!(super::client(None, host), None);
        assert_eq!(super::client(None, other), Some(other));
        assert_eq!(super::client(Some("unknown"), other), Some(other));
        assert_eq!(super::client(Some("203.0.113.9"), other), Some(a));

        let (limit, now) = (Limit::new(2), Instant::now());
        assert_eq!(limit.check(a, now), None);
        assert_eq!(limit.check(a, now), None);
        assert!(limit.check(a, now).is_some());
        assert_eq!(limit.check(client("198.51.100.1").unwrap(), now), None);
        assert_eq!(limit.check(a, now + WINDOW), None);
        assert_eq!(Limit::new(0).check(a, now), None);
    }
}
