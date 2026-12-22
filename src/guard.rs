//! HTTP client for addresses chosen by tenants. Only public HTTPS hosts are
//! reachable unless the operator lists a private one.
use anyhow::Result;
use reqwest::{
    Client, Url,
    dns::{Addrs, Name, Resolve, Resolving},
    redirect::Policy,
};
use std::{
    collections::HashSet,
    env,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || a == 0
        || a >= 224
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 88 && c == 99)
        || (a == 198 && (18..20).contains(&b)))
}

fn public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    // Global unicast, minus ranges that tunnel to IPv4, protocol assignments
    // and documentation. Mapped and NAT64 addresses fall outside 2000::/3.
    s[0] & 0xe000 == 0x2000
        && !(s[0] == 0x2001 && s[1] < 0x200)
        && !(s[0] == 0x2001 && s[1] == 0xdb8)
        && s[0] != 0x2002
        && !(s[0] == 0x3fff && s[1] < 0x1000)
}

pub fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => public_v4(ip),
        IpAddr::V6(ip) => public_v6(ip),
    }
}

/// The connection uses exactly the addresses checked here, so a second DNS
/// answer cannot redirect it.
struct PublicOnly;
impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found: Vec<SocketAddr> =
                tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            if found.is_empty() || !found.iter().all(|a| public(a.ip())) {
                return Err("destination is not public".into());
            }
            Ok(Box::new(found.into_iter()) as Addrs)
        })
    }
}

pub struct Guard {
    public: Client,
    private: Client,
    allowed: HashSet<String>,
}

impl Guard {
    pub fn configured() -> Result<Self> {
        // A proxy would resolve names itself and bypass the address check.
        let client = || {
            Client::builder()
                .https_only(true)
                .redirect(Policy::none())
                .no_proxy()
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(15))
                .user_agent("FayMail")
        };
        Ok(Self {
            public: client().dns_resolver(Arc::new(PublicOnly)).build()?,
            private: client().build()?,
            allowed: env::var("FAY_NOTIFY_PRIVATE_HOSTS")
                .unwrap_or_default()
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
        })
    }

    fn listed(&self, url: &Url) -> bool {
        let host = url.host_str().unwrap_or_default();
        let port = url.port_or_known_default().unwrap_or_default();
        self.allowed.contains(&format!("{host}:{port}"))
    }

    pub fn parse(&self, value: &str) -> Option<Url> {
        let url = Url::parse(value).ok()?;
        let plain = value.len() <= 2048
            && url.as_str().len() <= 2048
            && url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none();
        // A literal address never reaches the resolver, so refuse it here.
        let named = matches!(url.host(), Some(url::Host::Domain(host)) if host.contains('.'));
        (plain && (self.listed(&url) || (named && url.port().is_none()))).then_some(url)
    }

    pub fn get(&self, url: Url) -> reqwest::RequestBuilder {
        if self.listed(&url) {
            self.private.get(url)
        } else {
            self.public.get(url)
        }
    }

    pub fn post(&self, url: Url) -> reqwest::RequestBuilder {
        if self.listed(&url) {
            self.private.post(url)
        } else {
            self.public.post(url)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_public_addresses() {
        for ok in [
            "1.1.1.1",
            "172.32.0.1",
            "100.128.0.1",
            "2606:4700::1111",
            "2001:4860::8888",
        ] {
            assert!(public(ok.parse().unwrap()), "{ok}");
        }
        for bad in [
            "0.0.0.0",
            "10.1.1.1",
            "127.0.0.2",
            "169.254.169.254",
            "172.31.0.1",
            "192.168.0.1",
            "100.64.0.1",
            "192.0.0.8",
            "198.19.0.1",
            "203.0.113.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "64:ff9b::7f00:1",
            "fe80::1",
            "fd00:ec2::254",
            "2001::1",
            "2001:db8::1",
            "2002:7f00:1::",
            "ff02::1",
        ] {
            assert!(!public(bad.parse().unwrap()), "{bad}");
        }
    }

    #[test]
    fn urls() {
        let mut guard = Guard::configured().unwrap();
        guard.allowed.insert("10.0.0.5:8443".into());
        for ok in ["https://hooks.example.com/a?b=c", "https://10.0.0.5:8443/x"] {
            assert!(guard.parse(ok).is_some(), "{ok}");
        }
        for bad in [
            "http://hooks.example.com/",
            "https://127.0.0.1/",
            "https://2130706433/",
            "https://0x7f.1/",
            "https://[::1]/",
            "https://localhost/",
            "https://u:p@example.com/",
            "https://example.com:8443/",
            "https://10.0.0.5/",
            "https://example.com/#x",
            "file:///etc/passwd",
            "",
        ] {
            assert!(guard.parse(bad).is_none(), "{bad}");
        }
    }

    #[tokio::test]
    async fn private_names_are_not_contacted() {
        assert!(
            PublicOnly
                .resolve("localhost".parse().unwrap())
                .await
                .is_err()
        );
    }
}
