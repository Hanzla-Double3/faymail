//! SMTP submission, so mail apps can send: port 465 with TLS from the start
//! and port 587 with STARTTLS. A login is the mailbox address and a mail-app
//! password that may send. Accepted mail joins the same queue as the API.
use super::{Shared, admit};
use crate::api::submission::{self, AppLogin, LoginError, Refusal};
use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{net::IpAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_rustls::TlsAcceptor;

/// Raw size. Base64 makes the 10 MiB of files the API allows about 13.7 MiB.
pub const MAX_MESSAGE: usize = 15 * 1024 * 1024;
const MAX_LINE: u64 = 4096;
const MAX_ERRORS: u32 = 10;
const BEFORE_LOGIN: Duration = Duration::from_secs(120);
const COMMAND: Duration = Duration::from_secs(300);
const DATA: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    /// Port 465: TLS before the first byte.
    Implicit,
    /// Port 587: plain until STARTTLS.
    StartTls,
}

struct State {
    shared: Arc<Shared>,
    ip: IpAddr,
    host: Arc<str>,
    secure: bool,
    /// STARTTLS is offered on this connection.
    upgrade: bool,
    /// Login without TLS, for loopback without a certificate.
    plain_login: bool,
    greeted: bool,
    login: Option<AppLogin>,
    from: Option<String>,
    rcpts: Vec<String>,
    errors: u32,
}

enum Next {
    Quit,
    StartTls,
}

async fn reply<S: AsyncWrite + Unpin>(io: &mut S, text: &str) -> Result<()> {
    io.write_all(text.as_bytes()).await?;
    io.write_all(b"\r\n").await?;
    io.flush().await?;
    Ok(())
}

/// One line without its line ending. None when the client went away.
async fn line<S: AsyncRead + Unpin>(
    reader: &mut BufReader<S>,
    wait: Duration,
) -> Result<Option<Vec<u8>>> {
    let mut buf = Vec::new();
    let read = timeout(
        wait,
        (&mut *reader).take(MAX_LINE).read_until(b'\n', &mut buf),
    )
    .await;
    match read {
        Err(_) => anyhow::bail!("timeout"),
        Ok(Err(e)) => Err(e.into()),
        Ok(Ok(0)) => Ok(None),
        Ok(Ok(_)) if !buf.ends_with(b"\n") => anyhow::bail!("line too long"),
        Ok(Ok(_)) => {
            while buf.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
                buf.pop();
            }
            Ok(Some(buf))
        }
    }
}

/// The address in `FROM:<a@b>` or `TO:<a@b>`, and what follows it.
fn path<'a>(args: &'a str, prefix: &str) -> Option<(&'a str, &'a str)> {
    let rest = args.get(..prefix.len())?;
    if !rest.eq_ignore_ascii_case(prefix) {
        return None;
    }
    let rest = args[prefix.len()..].trim_start();
    let rest = rest.strip_prefix('<')?;
    let (address, params) = rest.split_once('>')?;
    Some((address.trim(), params.trim()))
}

fn refused(r: Refusal) -> String {
    format!("{} {} {}", r.0, r.1, r.2)
}

impl State {
    fn reset(&mut self) {
        self.from = None;
        self.rcpts.clear();
    }

    fn may_login(&self) -> bool {
        self.secure || self.plain_login
    }

    fn ehlo(&self) -> String {
        let mut lines = vec![
            self.host.to_string(),
            format!("SIZE {MAX_MESSAGE}"),
            "8BITMIME".into(),
            "ENHANCEDSTATUSCODES".into(),
        ];
        if self.upgrade && !self.secure {
            lines.push("STARTTLS".into());
        }
        if self.may_login() {
            lines.push("AUTH PLAIN LOGIN".into());
        }
        let last = lines.len() - 1;
        lines
            .iter()
            .enumerate()
            .map(|(n, l)| format!("250{}{l}", if n == last { ' ' } else { '-' }))
            .collect::<Vec<_>>()
            .join("\r\n")
    }

    /// Reads a SASL response line. None when the client cancelled.
    async fn sasl<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        io: &mut BufReader<S>,
        prompt: &str,
    ) -> Result<Option<Vec<u8>>> {
        reply(io.get_mut(), &format!("334 {prompt}")).await?;
        let Some(answer) = line(io, BEFORE_LOGIN).await? else {
            anyhow::bail!("closed during login");
        };
        if answer == b"*" {
            return Ok(None);
        }
        Ok(STANDARD.decode(answer.trim_ascii()).ok())
    }

    async fn auth<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        io: &mut BufReader<S>,
        args: &str,
    ) -> Result<String> {
        if !self.may_login() {
            return Ok("538 5.7.11 Use STARTTLS before signing in".into());
        }
        if self.login.is_some() {
            return Ok("503 5.5.1 Already signed in".into());
        }
        if self.shared.blocked(self.ip) {
            return Ok("454 4.7.0 Too many failed sign-ins. Try again later".into());
        }
        let mut words = args.split_ascii_whitespace();
        let mechanism = words.next().unwrap_or_default().to_ascii_uppercase();
        let initial = words.next();
        let (user, password) = match mechanism.as_str() {
            "PLAIN" => {
                let response = match initial {
                    Some("=") => Some(Vec::new()),
                    Some(value) => STANDARD.decode(value).ok(),
                    None => match self.sasl(io, "").await? {
                        Some(value) => Some(value),
                        None => return Ok("501 5.7.0 Sign-in cancelled".into()),
                    },
                };
                let Some(response) = response else {
                    return Ok("501 5.5.2 Could not read the sign-in".into());
                };
                let mut fields = response.split(|b| *b == 0);
                let (_, user, password) = (fields.next(), fields.next(), fields.next());
                match (user, password, fields.next()) {
                    (Some(u), Some(p), None) => (u.to_vec(), p.to_vec()),
                    _ => return Ok("501 5.5.2 Could not read the sign-in".into()),
                }
            }
            "LOGIN" => {
                let user = match initial {
                    Some(value) => STANDARD.decode(value).ok(),
                    None => match self.sasl(io, "VXNlcm5hbWU6").await? {
                        Some(value) => Some(value),
                        None => return Ok("501 5.7.0 Sign-in cancelled".into()),
                    },
                };
                let Some(user) = user else {
                    return Ok("501 5.5.2 Could not read the sign-in".into());
                };
                match self.sasl(io, "UGFzc3dvcmQ6").await? {
                    Some(password) => (user, password),
                    None => return Ok("501 5.7.0 Sign-in cancelled".into()),
                }
            }
            _ => return Ok("504 5.5.4 Use AUTH PLAIN or LOGIN".into()),
        };
        let user = String::from_utf8_lossy(&user).to_string();
        let password = String::from_utf8_lossy(&password).to_string();
        match submission::login(&self.shared.pool, &user, &password).await {
            Ok(login) => {
                self.login = Some(login);
                Ok("235 2.7.0 Signed in".into())
            }
            Err(LoginError::Refused(why)) => Ok(format!("535 5.7.8 {why}")),
            Err(LoginError::Invalid) => {
                self.shared.failed(self.ip, crate::counts::Service::Smtp);
                tokio::time::sleep(Duration::from_secs(1)).await;
                Ok("535 5.7.8 Wrong address or password".into())
            }
        }
    }

    async fn data<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        io: &mut BufReader<S>,
    ) -> Result<String> {
        reply(
            io.get_mut(),
            "354 Send the message, ending with a line holding only a dot",
        )
        .await?;
        let mut raw = Vec::new();
        let mut too_large = false;
        let read = timeout(DATA, async {
            loop {
                let mut buf = Vec::new();
                // A line may be long, but the message as a whole is limited.
                let n = (&mut *io)
                    .take(MAX_MESSAGE as u64 + 4)
                    .read_until(b'\n', &mut buf)
                    .await?;
                if n == 0 {
                    anyhow::bail!("closed during DATA");
                }
                if buf == b".\r\n" || buf == b".\n" {
                    return Ok(());
                }
                let line = buf.strip_prefix(b".").unwrap_or(&buf);
                if raw.len() + line.len() > MAX_MESSAGE {
                    too_large = true;
                    raw.clear();
                } else if !too_large {
                    raw.extend_from_slice(line);
                }
            }
        })
        .await;
        match read {
            Err(_) => anyhow::bail!("timeout during DATA"),
            Ok(result) => result?,
        }
        let rcpts = std::mem::take(&mut self.rcpts);
        self.from = None;
        if too_large {
            return Ok("552 5.3.4 The message is too large".into());
        }
        let login = self.login.as_ref().expect("checked before DATA");
        Ok(
            match submission::queue(&self.shared.pool, login, &rcpts, &raw).await {
                Ok(id) => format!("250 2.0.0 Queued as {id}"),
                Err(r) => refused(r),
            },
        )
    }

    /// Runs commands until QUIT, STARTTLS or a dropped connection.
    async fn converse<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        io: &mut BufReader<S>,
    ) -> Result<Next> {
        loop {
            let wait = if self.login.is_some() {
                COMMAND
            } else {
                BEFORE_LOGIN
            };
            let Some(buf) = (match line(io, wait).await {
                Ok(read) => read,
                Err(e) => {
                    let _ = reply(io.get_mut(), "421 4.4.2 Closing the connection").await;
                    return Err(e);
                }
            }) else {
                return Ok(Next::Quit);
            };
            let text = String::from_utf8_lossy(&buf).to_string();
            let (verb, args) = text.split_once(' ').unwrap_or((&text, ""));
            let args = args.trim();
            let answer = match verb.to_ascii_uppercase().as_str() {
                "EHLO" => {
                    self.greeted = true;
                    self.reset();
                    self.ehlo()
                }
                "HELO" => {
                    self.greeted = true;
                    self.reset();
                    format!("250 {}", self.host)
                }
                "STARTTLS" if self.upgrade && !self.secure => {
                    reply(io.get_mut(), "220 2.0.0 Start TLS").await?;
                    return Ok(Next::StartTls);
                }
                "AUTH" if !self.greeted => "503 5.5.1 Say EHLO first".into(),
                "AUTH" => self.auth(io, args).await?,
                "MAIL" => match (&self.login, path(args, "FROM:")) {
                    (None, _) => "530 5.7.0 Sign in first".into(),
                    (_, _) if self.from.is_some() => {
                        "503 5.5.1 A message is already started".into()
                    }
                    (_, None) => "501 5.5.4 Use MAIL FROM:<address>".into(),
                    (Some(login), Some((address, params))) => {
                        let size = params.split_ascii_whitespace().find_map(|p| {
                            let (k, v) = p.split_once('=')?;
                            k.eq_ignore_ascii_case("SIZE")
                                .then(|| v.parse::<usize>().ok())?
                        });
                        if size.is_some_and(|n| n > MAX_MESSAGE) {
                            "552 5.3.4 The message is too large".into()
                        } else if !address.eq_ignore_ascii_case(&login.address) {
                            format!("553 5.7.1 Send from {} only", login.address)
                        } else {
                            self.from = Some(login.address.clone());
                            "250 2.1.0 OK".into()
                        }
                    }
                },
                "RCPT" => match path(args, "TO:") {
                    _ if self.from.is_none() => "503 5.5.1 Start with MAIL FROM".into(),
                    None => "501 5.5.4 Use RCPT TO:<address>".into(),
                    Some((address, _)) => match submission::recipient(address) {
                        None => "553 5.1.3 That address is not valid".into(),
                        Some(address) => {
                            let known = self.rcpts.iter().any(|r| r.eq_ignore_ascii_case(&address));
                            if known {
                                "250 2.1.5 OK".into()
                            } else if self.rcpts.len() == submission::MAX_RECIPIENTS {
                                "452 4.5.3 Too many recipients".into()
                            } else {
                                self.rcpts.push(address);
                                "250 2.1.5 OK".into()
                            }
                        }
                    },
                },
                "DATA" if self.rcpts.is_empty() => "503 5.5.1 Add a recipient first".into(),
                "DATA" => self.data(io).await?,
                "RSET" => {
                    self.reset();
                    "250 2.0.0 OK".into()
                }
                "NOOP" => "250 2.0.0 OK".into(),
                "VRFY" => "252 2.5.0 Cannot check addresses".into(),
                "QUIT" => {
                    reply(io.get_mut(), "221 2.0.0 Goodbye").await?;
                    return Ok(Next::Quit);
                }
                _ => {
                    self.errors += 1;
                    if self.errors >= MAX_ERRORS {
                        reply(io.get_mut(), "421 4.7.0 Too many errors").await?;
                        return Ok(Next::Quit);
                    }
                    "502 5.5.2 Command not recognized".into()
                }
            };
            reply(io.get_mut(), &answer).await?;
        }
    }
}

async fn serve(
    socket: TcpStream,
    ip: IpAddr,
    shared: Arc<Shared>,
    host: Arc<str>,
    acceptor: Option<TlsAcceptor>,
    mode: Mode,
) -> Result<()> {
    let mut state = State {
        shared,
        ip,
        host,
        secure: false,
        upgrade: mode == Mode::StartTls && acceptor.is_some(),
        plain_login: acceptor.is_none(),
        greeted: false,
        login: None,
        from: None,
        rcpts: Vec::new(),
        errors: 0,
    };
    let greeting = format!("220 {} ESMTP FayMail", state.host);
    if mode == Mode::Implicit
        && let Some(acceptor) = acceptor
    {
        let tls = match timeout(Duration::from_secs(20), acceptor.accept(socket)).await {
            Ok(Ok(tls)) => tls,
            _ => return Ok(()),
        };
        state.secure = true;
        let mut io = BufReader::new(tls);
        if state.shared.blocked(ip) {
            return reply(
                io.get_mut(),
                "421 4.7.0 Too many failed sign-ins. Try again later",
            )
            .await;
        }
        reply(io.get_mut(), &greeting).await?;
        state.converse(&mut io).await?;
        return Ok(());
    }
    let mut io = BufReader::new(socket);
    if state.shared.blocked(ip) {
        return reply(
            io.get_mut(),
            "421 4.7.0 Too many failed sign-ins. Try again later",
        )
        .await;
    }
    reply(io.get_mut(), &greeting).await?;
    if let Next::StartTls = state.converse(&mut io).await? {
        // Commands sent ahead of the handshake could be injected. Drop them.
        if !io.buffer().is_empty() {
            return Ok(());
        }
        let Some(acceptor) = acceptor else {
            return Ok(());
        };
        let tls = match timeout(Duration::from_secs(20), acceptor.accept(io.into_inner())).await {
            Ok(Ok(tls)) => tls,
            _ => return Ok(()),
        };
        state.secure = true;
        state.greeted = false;
        state.login = None;
        state.reset();
        state.converse(&mut BufReader::new(tls)).await?;
    }
    Ok(())
}

/// Accepts connections until the process stops.
pub async fn listen(
    listener: TcpListener,
    shared: Arc<Shared>,
    host: Arc<str>,
    acceptor: Option<TlsAcceptor>,
    mode: Mode,
) {
    loop {
        let (socket, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(e) => {
                eprintln!("SMTP accept: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let ip = peer.ip().to_canonical();
        let Some(slot) = admit(&shared, ip) else {
            drop(socket);
            continue;
        };
        let _ = socket.set_nodelay(true);
        let (shared, host, acceptor) = (shared.clone(), host.clone(), acceptor.clone());
        tokio::spawn(async move {
            let _slot = slot;
            if let Err(e) = serve(socket, ip, shared, host, acceptor, mode).await {
                let text = e.to_string().to_lowercase();
                if !text.contains("reset")
                    && !text.contains("broken pipe")
                    && !text.contains("closed")
                {
                    eprintln!("SMTP session ended: {text}");
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_paths() {
        assert_eq!(
            path("FROM:<a@b.test> SIZE=10", "FROM:"),
            Some(("a@b.test", "SIZE=10"))
        );
        assert_eq!(path("from: <A@b.test>", "FROM:"), Some(("A@b.test", "")));
        assert_eq!(path("TO:a@b.test", "TO:"), None);
        assert_eq!(path("FROM:<a@b.test>", "TO:"), None);
    }
}
