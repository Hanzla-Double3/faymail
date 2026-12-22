//! A small IMAP client for reading another provider's mailbox. It only reads:
//! folders are opened with EXAMINE and bodies fetched with BODY.PEEK, so the
//! old mailbox is never changed.
use crate::guard;
use std::{
    env,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    pin::Pin,
    sync::{Arc, OnceLock},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::TcpStream,
    time::timeout,
};
use tokio_rustls::{
    TlsConnector,
    rustls::{self, ClientConfig, RootCertStore, pki_types::ServerName},
};

const CONNECT: Duration = Duration::from_secs(30);
/// Time allowed for one reply, which for a batch of messages can be large.
const REPLY: Duration = Duration::from_secs(120);
/// Longest single line outside literals.
const MAX_LINE: usize = 64 * 1024;
/// Largest reply accepted, literals included.
const MAX_REPLY: usize = 160 * 1024 * 1024;

/// Why talking to the old server failed, in the terms the dashboard shows.
#[derive(Debug, Clone, PartialEq)]
pub enum Fail {
    /// The address or app password was refused.
    Login(String),
    /// The provider has IMAP turned off for this account, or wants a web sign-in first.
    ImapOff(String),
    /// Too many connections, or too much downloaded for now.
    Limit(String),
    /// A destination FayMail will not connect to.
    Refused(&'static str),
    /// The certificate did not verify.
    Tls(String),
    /// Anything else: no answer, a dropped connection, a reply we cannot read.
    Network(String),
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fail::Login(s)
            | Fail::ImapOff(s)
            | Fail::Limit(s)
            | Fail::Tls(s)
            | Fail::Network(s) => f.write_str(s),
            Fail::Refused(s) => f.write_str(s),
        }
    }
}

pub type Result<T> = std::result::Result<T, Fail>;

fn net(e: impl std::fmt::Display) -> Fail {
    Fail::Network(short(&e.to_string()))
}

/// A server's reply text, cut to what is safe and useful to show.
pub fn short(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(300)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Sorts a refused LOGIN, or any NO, by what the person must do about it.
pub fn classify(text: &str) -> Fail {
    let t = text.to_ascii_lowercase();
    let text = short(text);
    if t.contains("[unavailable]")
        || t.contains("[limit]")
        || t.contains("overquota")
        || t.contains("too many")
        || t.contains("bandwidth")
        || t.contains("try again later")
        || t.contains("rate limit")
    {
        Fail::Limit(text)
    } else if t.contains("[webalert")
        || (t.contains("imap")
            && (t.contains("not enabled") || t.contains("enable") || t.contains("disabled")))
    {
        Fail::ImapOff(text)
    } else {
        Fail::Login(text)
    }
}

/// Test-only: host:port pairs the test suite may reach on loopback. Production
/// never sets this; compose.prod.yaml does not pass it to any container, and
/// a process that has it set says so on start. Any port works for a listed
/// pair: TLS from the start, or STARTTLS when written host:port/starttls.
/// Returns whether the entry asks for STARTTLS.
pub const TEST_HOSTS: &str = "FAY_TEST_IMPORT_PRIVATE_HOSTS";
/// Test-only: an extra root certificate for the suite's fake servers.
pub const TEST_CA: &str = "FAY_TEST_IMPORT_CA";

/// Warns when a test-only bypass is set, so it cannot go unnoticed.
pub fn warn_test_bypass(process: &str) {
    for name in [TEST_HOSTS, TEST_CA] {
        if env::var_os(name).is_some_and(|v| !v.is_empty()) {
            eprintln!(
                "{process}: {name} is set. It is for tests only and must not be set in production."
            );
        }
    }
}

fn private_allowed(host: &str, port: u16) -> Option<bool> {
    let wanted = format!("{host}:{port}");
    env::var(TEST_HOSTS)
        .unwrap_or_default()
        .split(',')
        .find_map(|entry| {
            let entry = entry.trim();
            let (addr, starttls) = match entry.strip_suffix("/starttls") {
                Some(a) => (a, true),
                None => (entry, false),
            };
            addr.eq_ignore_ascii_case(&wanted).then_some(starttls)
        })
}

/// Whether FayMail will connect to this port, and with STARTTLS.
pub fn mode(host: &str, port: u16) -> Option<bool> {
    match port {
        993 => Some(false),
        143 => Some(true),
        _ => private_allowed(host, port),
    }
}

/// A hostname as a person may type it: letters, digits, dots and hyphens.
pub fn valid_host(host: &str) -> bool {
    host.len() <= 253
        && host.contains('.')
        && host.parse::<IpAddr>().is_err()
        && host.split('.').all(|p| {
            (1..=63).contains(&p.len())
                && !p.starts_with('-')
                && !p.ends_with('-')
                && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// Resolves once and checks every address, so the connection goes to the
/// address checked here and a second DNS answer cannot move it.
async fn resolve(host: &str, port: u16) -> Result<Vec<SocketAddr>> {
    let listed = private_allowed(host, port).is_some();
    if !listed && !valid_host(host) {
        return Err(Fail::Refused(
            "Enter the server's name, such as imap.example.com",
        ));
    }
    let found: Vec<SocketAddr> = timeout(CONNECT, tokio::net::lookup_host((host, port)))
        .await
        .map_err(|_| Fail::Network("The server's name did not resolve in time".into()))?
        .map_err(|_| Fail::Network("The server's name does not resolve".into()))?
        .collect();
    checked(found, listed)
}

/// Every address in the answer must be public, so a name that resolves to
/// both a public and a private address is refused rather than tried.
fn checked(found: Vec<SocketAddr>, listed: bool) -> Result<Vec<SocketAddr>> {
    if found.is_empty() {
        return Err(Fail::Network("The server's name does not resolve".into()));
    }
    if !listed && !found.iter().all(|a| guard::public(a.ip())) {
        return Err(Fail::Refused("That server is on a private network"));
    }
    Ok(found)
}

fn tls() -> std::result::Result<Arc<ClientConfig>, String> {
    static CONFIG: OnceLock<std::result::Result<Arc<ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = RootCertStore::empty();
            for cert in rustls_native_certs::load_native_certs().certs {
                roots.add(cert).ok();
            }
            // Tests add their own authority. Production uses the system's.
            if let Some(path) = env::var_os(TEST_CA).map(PathBuf::from) {
                use rustls::pki_types::{CertificateDer, pem::PemObject};
                let certs = CertificateDer::pem_file_iter(&path).map_err(|e| e.to_string())?;
                for cert in certs {
                    roots
                        .add(cert.map_err(|e| e.to_string())?)
                        .map_err(|e| e.to_string())?;
                }
            }
            if roots.is_empty() {
                return Err("No trusted certificate authorities are installed".into());
            }
            let config = ClientConfig::builder_with_provider(Arc::new(crate::imap::provider()))
                .with_safe_default_protocol_versions()
                .map_err(|e| e.to_string())?
                .with_root_certificates(roots)
                .with_no_client_auth();
            Ok(Arc::new(config))
        })
        .clone()
}

/// The connection, before and after TLS starts.
enum Io {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for Io {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Io::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Io::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Io {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Io::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Io::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Io::Plain(s) => Pin::new(s).poll_flush(cx),
            Io::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Io::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Io::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// One untagged reply, or the tagged status.
pub struct Reply {
    pub untagged: Vec<Vec<u8>>,
    pub text: String,
}

pub struct Client {
    io: BufReader<Io>,
    tag: u32,
    pub capabilities: Vec<String>,
}

impl Client {
    /// Connects with TLS: port 993 directly, port 143 only with STARTTLS.
    pub async fn connect(host: &str, port: u16) -> Result<Self> {
        let Some(starttls) = mode(host, port) else {
            return Err(Fail::Refused("Use port 993, or 143 with STARTTLS"));
        };
        let addresses = resolve(host, port).await?;
        let config = tls().map_err(Fail::Tls)?;
        // Each address was checked above. Try them in order, as mail apps do.
        let mut last = Fail::Network("The server did not answer".into());
        let mut connected = None;
        for address in addresses.into_iter().take(4) {
            match timeout(CONNECT, TcpStream::connect(address)).await {
                Ok(Ok(tcp)) => {
                    connected = Some(tcp);
                    break;
                }
                Ok(Err(_)) => last = Fail::Network("The server refused the connection".into()),
                Err(_) => last = Fail::Network("The server did not answer".into()),
            }
        }
        let tcp = connected.ok_or(last)?;
        let name = ServerName::try_from(host.to_string())
            .map_err(|_| Fail::Refused("Enter the server's name, such as imap.example.com"))?;
        let connector = TlsConnector::from(config);
        let handshake = |tcp: TcpStream| {
            let connector = connector.clone();
            let name = name.clone();
            async move {
                timeout(CONNECT, connector.connect(name, tcp))
                    .await
                    .map_err(|_| Fail::Network("The secure connection timed out".into()))?
                    .map_err(|e| {
                        Fail::Tls(short(&format!("The server's certificate was refused: {e}")))
                    })
            }
        };
        let stream = if !starttls {
            Io::Tls(Box::new(handshake(tcp).await?))
        } else {
            let mut plain = Client {
                io: BufReader::new(Io::Plain(tcp)),
                tag: 0,
                capabilities: vec![],
            };
            plain.greeting().await?;
            plain.refresh_capabilities().await?;
            if !plain.has("STARTTLS") {
                return Err(Fail::Refused(
                    "That server does not offer an encrypted connection",
                ));
            }
            plain.run("STARTTLS").await?;
            if !plain.io.buffer().is_empty() {
                return Err(Fail::Network(
                    "The server sent data before encryption started".into(),
                ));
            }
            let Io::Plain(tcp) = plain.io.into_inner() else {
                return Err(Fail::Network("STARTTLS failed".into()));
            };
            Io::Tls(Box::new(handshake(tcp).await?))
        };
        let mut client = Client {
            io: BufReader::new(stream),
            tag: 0,
            capabilities: vec![],
        };
        if !starttls {
            client.greeting().await?;
        }
        client.refresh_capabilities().await?;
        Ok(client)
    }

    async fn greeting(&mut self) -> Result<()> {
        let line = self.read_reply().await?;
        let text = String::from_utf8_lossy(&line);
        if text.starts_with("* OK") || text.starts_with("* PREAUTH") {
            Ok(())
        } else if text.starts_with("* BYE") {
            Err(classify(&text))
        } else {
            Err(Fail::Network("That server does not speak IMAP".into()))
        }
    }

    pub fn has(&self, cap: &str) -> bool {
        self.capabilities
            .iter()
            .any(|c| c.eq_ignore_ascii_case(cap))
    }

    async fn refresh_capabilities(&mut self) -> Result<()> {
        let reply = self.run("CAPABILITY").await?;
        self.capabilities = reply
            .untagged
            .iter()
            .filter_map(|l| {
                let text = String::from_utf8_lossy(l);
                let rest = text.trim_end().strip_prefix("* ")?;
                let (word, caps) = rest.split_once(' ')?;
                word.eq_ignore_ascii_case("CAPABILITY")
                    .then(|| caps.split(' ').map(str::to_string).collect::<Vec<_>>())
            })
            .flatten()
            .collect();
        Ok(())
    }

    pub async fn login(&mut self, user: &str, password: &str) -> Result<()> {
        if self.has("LOGINDISABLED") {
            return Err(Fail::Refused("That server does not allow password sign-in"));
        }
        let reply = self
            .send(&[
                Part::Text("LOGIN "),
                Part::Str(user),
                Part::Text(" "),
                Part::Str(password),
            ])
            .await;
        match reply {
            Ok(_) => {
                // Some servers only list everything after sign-in.
                self.refresh_capabilities().await
            }
            Err(Fail::Network(text)) if text.starts_with("NO") || text.starts_with("BAD") => {
                Err(classify(&text))
            }
            Err(e) => Err(e),
        }
    }

    pub async fn logout(mut self) {
        let _ = timeout(Duration::from_secs(5), self.run("LOGOUT")).await;
    }

    /// Runs a command made only of safe text.
    pub async fn run(&mut self, command: &str) -> Result<Reply> {
        self.send(&[Part::Text(command)]).await
    }

    /// Sends a command, writing strings as quoted strings or literals, and
    /// collects the replies up to its tagged status. A NO or BAD comes back as
    /// `Fail::Network` with the status text, unless it reads as a limit.
    pub async fn send(&mut self, parts: &[Part<'_>]) -> Result<Reply> {
        let (reply, refused) = self.exchange(parts).await?;
        match refused {
            None => Ok(reply),
            Some(status) => Err(match classify(&status) {
                Fail::Limit(t) => Fail::Limit(t),
                _ => Fail::Network(short(&status)),
            }),
        }
    }

    /// Like `send`, but a NO keeps the replies that came before it, as when a
    /// server hands over some messages of a FETCH and refuses the rest.
    pub async fn exchange(&mut self, parts: &[Part<'_>]) -> Result<(Reply, Option<String>)> {
        self.tag += 1;
        let tag = format!("f{}", self.tag);
        let mut chunk = format!("{tag} ").into_bytes();
        for part in parts {
            match part {
                Part::Text(t) => chunk.extend_from_slice(t.as_bytes()),
                Part::Str(s) => {
                    if s.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n') {
                        return Err(Fail::Login(
                            "The address or password contains a line break".into(),
                        ));
                    }
                    if s.is_ascii() {
                        chunk.push(b'"');
                        for b in s.bytes() {
                            if b == b'"' || b == b'\\' {
                                chunk.push(b'\\');
                            }
                            chunk.push(b);
                        }
                        chunk.push(b'"');
                    } else {
                        // Non-ASCII goes as a literal: wait for the server's go-ahead.
                        chunk.extend_from_slice(format!("{{{}}}\r\n", s.len()).as_bytes());
                        self.write(&chunk).await?;
                        chunk.clear();
                        let go = self.read_reply().await?;
                        if !go.starts_with(b"+") {
                            return Err(Fail::Network(short(&String::from_utf8_lossy(&go))));
                        }
                        chunk.extend_from_slice(s.as_bytes());
                    }
                }
            }
        }
        chunk.extend_from_slice(b"\r\n");
        self.write(&chunk).await?;
        let mut untagged = vec![];
        loop {
            let reply = self.read_reply().await?;
            if reply.starts_with(b"* ") {
                if reply.len() > 6 && reply[2..6].eq_ignore_ascii_case(b"BYE ") {
                    return Err(classify(&String::from_utf8_lossy(&reply)));
                }
                untagged.push(reply);
                continue;
            }
            if reply.starts_with(b"+") {
                continue;
            }
            let text = String::from_utf8_lossy(&reply).into_owned();
            let Some(status) = text.strip_prefix(&format!("{tag} ")) else {
                continue;
            };
            let status = status.trim_end().to_string();
            let upper = status.to_ascii_uppercase();
            if upper.starts_with("OK") {
                return Ok((
                    Reply {
                        untagged,
                        text: status,
                    },
                    None,
                ));
            }
            return Ok((
                Reply {
                    untagged,
                    text: String::new(),
                },
                Some(status),
            ));
        }
    }

    async fn write(&mut self, bytes: &[u8]) -> Result<()> {
        timeout(REPLY, async {
            self.io.get_mut().write_all(bytes).await?;
            self.io.get_mut().flush().await
        })
        .await
        .map_err(|_| Fail::Network("The server stopped answering".into()))?
        .map_err(net)
    }

    /// One reply: a line, with any literals it announces read in full.
    async fn read_reply(&mut self) -> Result<Vec<u8>> {
        timeout(REPLY, async {
            let mut out = Vec::new();
            loop {
                let start = out.len();
                let mut limited = (&mut self.io).take(MAX_LINE as u64);
                let n = limited.read_until(b'\n', &mut out).await.map_err(net)?;
                if n == 0 {
                    return Err(Fail::Network("The server closed the connection".into()));
                }
                if !out.ends_with(b"\n") {
                    return Err(Fail::Network(
                        "The server sent a line that is too long".into(),
                    ));
                }
                match literal(&out[start..]) {
                    Some(size) => {
                        if out.len() + size > MAX_REPLY {
                            return Err(Fail::Network(
                                "The server sent a reply that is too large".into(),
                            ));
                        }
                        let at = out.len();
                        out.resize(at + size, 0);
                        self.io.read_exact(&mut out[at..]).await.map_err(net)?;
                    }
                    None => return Ok(out),
                }
            }
        })
        .await
        .map_err(|_| Fail::Network("The server stopped answering".into()))?
    }
}

/// The size of a literal announced at the end of this line: `{12}` or `{12+}`.
fn literal(line: &[u8]) -> Option<usize> {
    let line = line
        .strip_suffix(b"\r\n")
        .or_else(|| line.strip_suffix(b"\n"))?;
    let line = line.strip_suffix(b"}")?;
    let open = line.iter().rposition(|&b| b == b'{')?;
    let digits = &line[open + 1..];
    let digits = digits.strip_suffix(b"+").unwrap_or(digits);
    if digits.is_empty() || digits.len() > 10 || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

pub enum Part<'a> {
    Text(&'a str),
    Str(&'a str),
}

/// A parsed piece of an IMAP reply.
#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    Atom(Vec<u8>),
    Str(Vec<u8>),
    List(Vec<Tok>),
    Nil,
}

impl Tok {
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Tok::Atom(b) | Tok::Str(b) => Some(b),
            _ => None,
        }
    }
    pub fn text(&self) -> Option<String> {
        self.bytes()
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }
    pub fn number(&self) -> Option<i64> {
        std::str::from_utf8(self.bytes()?).ok()?.parse().ok()
    }
    pub fn is(&self, word: &str) -> bool {
        matches!(self, Tok::Atom(a) if a.eq_ignore_ascii_case(word.as_bytes()))
    }
}

/// Parses the tokens of one untagged reply, after the leading `* `.
pub fn tokens(reply: &[u8]) -> Option<Vec<Tok>> {
    let body = reply.strip_prefix(b"* ")?;
    let mut pos = 0;
    let out = parse_seq(body, &mut pos, false)?;
    Some(out)
}

fn parse_seq(b: &[u8], pos: &mut usize, inside: bool) -> Option<Vec<Tok>> {
    let mut out = vec![];
    loop {
        while *pos < b.len() && b[*pos] == b' ' {
            *pos += 1;
        }
        if *pos >= b.len() {
            return (!inside).then_some(out);
        }
        match b[*pos] {
            b'\r' | b'\n' => {
                if inside {
                    return None;
                }
                return Some(out);
            }
            b')' => {
                *pos += 1;
                return inside.then_some(out);
            }
            b'(' => {
                *pos += 1;
                out.push(Tok::List(parse_seq(b, pos, true)?));
            }
            b'"' => {
                *pos += 1;
                let mut s = vec![];
                loop {
                    let c = *b.get(*pos)?;
                    *pos += 1;
                    match c {
                        b'\\' => {
                            s.push(*b.get(*pos)?);
                            *pos += 1;
                        }
                        b'"' => break,
                        b'\r' | b'\n' => return None,
                        c => s.push(c),
                    }
                }
                out.push(Tok::Str(s));
            }
            b'{' => {
                let close = *pos + b[*pos..].iter().position(|&c| c == b'}')?;
                let digits = &b[*pos + 1..close];
                let digits = digits.strip_suffix(b"+").unwrap_or(digits);
                let size: usize = std::str::from_utf8(digits).ok()?.parse().ok()?;
                let mut at = close + 1;
                if b.get(at) == Some(&b'\r') {
                    at += 1;
                }
                if b.get(at) != Some(&b'\n') {
                    return None;
                }
                at += 1;
                out.push(Tok::Str(b.get(at..at + size)?.to_vec()));
                *pos = at + size;
            }
            _ => {
                let start = *pos;
                let mut depth = 0;
                while *pos < b.len() {
                    let c = b[*pos];
                    if c == b'[' {
                        depth += 1;
                    } else if c == b']' && depth > 0 {
                        depth -= 1;
                    } else if depth == 0 && matches!(c, b' ' | b'(' | b')' | b'\r' | b'\n') {
                        // `BODY[...]<0>` style suffixes stay part of the atom.
                        break;
                    }
                    *pos += 1;
                }
                let atom = &b[start..*pos];
                if atom.eq_ignore_ascii_case(b"NIL") {
                    out.push(Tok::Nil);
                } else {
                    out.push(Tok::Atom(atom.to_vec()));
                }
            }
        }
    }
}

/// A response code such as `[UIDVALIDITY 123]` in a status or OK line.
pub fn code(text: &str, name: &str) -> Option<i64> {
    let upper = text.to_ascii_uppercase();
    let at = upper.find(&format!("[{name} "))? + name.len() + 2;
    let rest = &text[at..];
    let end = rest.find(']')?;
    rest[..end].trim().parse().ok()
}

/// Seconds since 1970 from an INTERNALDATE such as "17-Jul-1996 02:44:25 -0700".
pub fn internal_date(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date, rest) = text.split_once(' ')?;
    let (time, zone) = rest.trim().split_once(' ')?;
    let mut d = date.trim().split('-');
    let day: i64 = d.next()?.trim().parse().ok()?;
    let name = d.next()?;
    let month = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ]
    .iter()
    .position(|m| m.eq_ignore_ascii_case(name))? as i64
        + 1;
    let year: i64 = d.next()?.parse().ok()?;
    let mut t = time.split(':');
    let (h, m, s): (i64, i64, i64) = (
        t.next()?.parse().ok()?,
        t.next()?.parse().ok()?,
        t.next()?.parse().ok()?,
    );
    let sign = match zone.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let z: i64 = zone.get(1..5)?.parse().ok()?;
    let offset = sign * ((z / 100) * 3600 + (z % 100) * 60);
    if !(1..=31).contains(&day)
        || !(0..24).contains(&h)
        || !(0..60).contains(&m)
        || !(0..61).contains(&s)
    {
        return None;
    }
    // Days from civil, Howard Hinnant's algorithm.
    let (y, mo) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * mo + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + h * 3600 + m * 60 + s - offset)
}

/// UIDs written as an IMAP set, with runs joined: 1:3,7,9:10.
pub fn uid_set(uids: &[i64]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < uids.len() {
        let start = uids[i];
        let mut end = start;
        while i + 1 < uids.len() && uids[i + 1] == end + 1 {
            i += 1;
            end = uids[i];
        }
        if !out.is_empty() {
            out.push(',');
        }
        if start == end {
            out.push_str(&start.to_string());
        } else {
            out.push_str(&format!("{start}:{end}"));
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_private_answers() {
        let addr = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert!(checked(vec![addr("1.1.1.1:993")], false).is_ok());
        for bad in [
            vec![addr("127.0.0.1:993")],
            vec![addr("169.254.169.254:993")],
            vec![addr("10.0.0.1:993")],
            vec![addr("[::1]:993")],
            vec![addr("[fd00:ec2::254]:993")],
            vec![addr("[::ffff:127.0.0.1]:993")],
            // A rebinding answer: one public address does not excuse the other.
            vec![addr("1.1.1.1:993"), addr("127.0.0.1:993")],
            vec![],
        ] {
            assert!(checked(bad.clone(), false).is_err(), "{bad:?}");
        }
        // Names, not addresses: an IP literal or a bare name is refused before DNS.
        for host in [
            "127.0.0.1",
            "localhost",
            "169.254.169.254",
            "::1",
            "metadata",
        ] {
            assert!(!valid_host(host), "{host}");
        }
        assert!(valid_host("imap.example.com"));
    }

    #[test]
    fn bypass_is_exact_and_test_only() {
        assert_eq!(TEST_HOSTS, "FAY_TEST_IMPORT_PRIVATE_HOSTS");
        // Unset, nothing private is listed and only 993 and 143 are offered.
        if env::var_os(TEST_HOSTS).is_none() {
            assert_eq!(private_allowed("localhost", 993), None);
            assert_eq!(mode("localhost", 2525), None);
        }
    }

    #[test]
    fn parses_fetch_with_literal() {
        let reply = b"* 3 FETCH (UID 7 FLAGS (\\Seen \\Flagged) INTERNALDATE \"03-Feb-2026 10:00:00 +0000\" RFC822.SIZE 5 BODY[HEADER.FIELDS (MESSAGE-ID)] {5}\r\nab\r\nc BODY[] NIL)\r\n";
        let t = tokens(reply).unwrap();
        assert!(t[1].is("FETCH"));
        let Tok::List(items) = &t[2] else { panic!() };
        assert!(items[0].is("UID"));
        assert_eq!(items[1].number(), Some(7));
        assert_eq!(
            items[3],
            Tok::List(vec![
                Tok::Atom(b"\\Seen".to_vec()),
                Tok::Atom(b"\\Flagged".to_vec())
            ])
        );
        assert_eq!(items[8].text().unwrap(), "BODY[HEADER.FIELDS (MESSAGE-ID)]");
        assert_eq!(items[9], Tok::Str(b"ab\r\nc".to_vec()));
        assert_eq!(items[11], Tok::Nil);
    }

    #[test]
    fn parses_list() {
        let t = tokens(b"* LIST (\\HasNoChildren \\Sent) \"/\" \"[Gmail]/Sent Mail\"\r\n").unwrap();
        assert_eq!(t[2], Tok::Str(b"/".to_vec()));
        assert_eq!(t[3].text().unwrap(), "[Gmail]/Sent Mail");
        let t = tokens(b"* LIST () NIL INBOX\r\n").unwrap();
        assert_eq!(t[2], Tok::Nil);
        assert!(t[3].is("INBOX"));
    }

    #[test]
    fn literal_sizes() {
        assert_eq!(literal(b"* 1 FETCH (BODY[] {12}\r\n"), Some(12));
        assert_eq!(literal(b"* 1 FETCH (BODY[] {12+}\r\n"), Some(12));
        assert_eq!(literal(b"* OK done\r\n"), None);
        assert_eq!(literal(b"* OK {x}\r\n"), None);
    }

    #[test]
    fn dates() {
        assert_eq!(
            internal_date("03-Feb-2026 10:00:00 +0000"),
            Some(1770112800)
        );
        assert_eq!(
            internal_date(" 3-Feb-2026 11:00:00 +0100"),
            Some(1770112800)
        );
        assert_eq!(internal_date("17-Jul-1996 02:44:25 -0700"), Some(837596665));
        assert_eq!(internal_date("nonsense"), None);
    }

    #[test]
    fn sets() {
        assert_eq!(uid_set(&[1, 2, 3, 7, 9, 10]), "1:3,7,9:10");
        assert_eq!(uid_set(&[5]), "5");
    }

    #[test]
    fn classifies() {
        assert!(matches!(
            classify("NO [AUTHENTICATIONFAILED] Invalid credentials (Failure)"),
            Fail::Login(_)
        ));
        assert!(matches!(
            classify(
                "NO [ALERT] Your account is not enabled for IMAP use. Please visit your Gmail settings page and enable your account for IMAP access."
            ),
            Fail::ImapOff(_)
        ));
        assert!(matches!(
            classify("NO [WEBALERT https://x] Web login required."),
            Fail::ImapOff(_)
        ));
        assert!(matches!(
            classify("NO [UNAVAILABLE] Too many simultaneous connections"),
            Fail::Limit(_)
        ));
        assert!(matches!(
            classify("NO [OVERQUOTA] Account exceeded command or bandwidth limits"),
            Fail::Limit(_)
        ));
        assert!(matches!(classify("NO LOGIN failed."), Fail::Login(_)));
    }

    #[test]
    fn hosts() {
        assert!(valid_host("imap.example.com"));
        for bad in [
            "localhost",
            "127.0.0.1",
            "imap..x.com",
            "-a.com",
            "a b.com",
            "[::1]",
            "",
        ] {
            assert!(!valid_host(bad), "{bad}");
        }
    }

    #[test]
    fn codes() {
        assert_eq!(
            code("OK [UIDVALIDITY 3857529045] UIDs valid", "UIDVALIDITY"),
            Some(3857529045)
        );
        assert_eq!(code("OK [READ-ONLY] done", "UIDVALIDITY"), None);
    }
}
