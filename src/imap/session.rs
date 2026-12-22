//! One IMAP connection. A mailbox has the INBOX and folders. Flags and
//! deletions are stored and shared with every other session of the mailbox.
use super::{
    Shared, folders, mime,
    proto::{self, Command, Item, Key, Parser, Read, STAR, Set, StoreMode, flag_list},
};
use crate::{db, storage::Object};
use anyhow::Result;
use base64::Engine;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap},
    net::IpAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter, WriteHalf},
    sync::broadcast::{self, error::TryRecvError},
};
use uuid::Uuid;

const BEFORE_LOGIN: Duration = Duration::from_secs(60);
/// RFC 9051 asks for at least 30 minutes.
const INACTIVE: Duration = Duration::from_secs(31 * 60);
/// How often a session confirms that its key and mailbox still allow it.
const RECHECK: Duration = Duration::from_secs(60);
const PRE_CAPS: &str = "IMAP4rev1 LITERAL- SASL-IR ID ENABLE AUTH=PLAIN";
const CAPS: &str = "IMAP4rev1 LITERAL- ID ENABLE IDLE NAMESPACE UNSELECT UIDPLUS MOVE SPECIAL-USE";
const FLAGS: &str = "(\\Seen \\Answered \\Flagged \\Deleted \\Draft)";

struct Login {
    tenant: Uuid,
    mailbox: Uuid,
    key: Uuid,
    checked: Instant,
}

struct View {
    /// None: the INBOX.
    folder: Option<Uuid>,
    read_only: bool,
    uids: Vec<u32>,
    flags: Vec<u8>,
    modseq: i64,
    /// Removed by another session and not yet reported.
    gone: BTreeSet<u32>,
}

enum Reply {
    Ok(String),
    No(String),
    Bad(String),
    Logout,
}

fn ok(text: &str) -> Result<Reply> {
    Ok(Reply::Ok(text.into()))
}
fn no(text: &str) -> Result<Reply> {
    Ok(Reply::No(text.into()))
}

/// A folder found by name. `id` None is the INBOX.
struct Folder {
    id: Option<Uuid>,
    name: String,
    special: Option<String>,
    validity: i32,
    last: i64,
}

/// Messages of one folder: `$2` is the mailbox and `$3` the folder.
const IN_FOLDER: &str = "tenant_id=$1 AND mailbox_id=$2 AND folder_id IS NOT DISTINCT FROM $3";

/// A set of UIDs as IMAP writes it, for COPYUID and APPENDUID.
fn uid_list(uids: &[i64]) -> String {
    uids.iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// email_id, size, object, backend, checksum, date, epoch.
type RowRecord = (i64, i64, Uuid, String, Vec<u8>, String, i64);

/// One stored message's database record.
struct Row {
    size: i64,
    object: Uuid,
    backend: String,
    checksum: Vec<u8>,
    date: String,
    epoch: i64,
}

struct Session<S> {
    shared: Arc<Shared>,
    ip: IpAddr,
    out: BufWriter<WriteHalf<S>>,
    login: Option<Login>,
    view: Option<View>,
    changes: Option<broadcast::Receiver<Uuid>>,
}

pub async fn serve<S>(stream: S, ip: IpAddr, shared: Arc<Shared>) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let (read, write) = tokio::io::split(stream);
    let mut reader = BufReader::new(read);
    let mut s = Session {
        shared,
        ip,
        out: BufWriter::new(write),
        login: None,
        view: None,
        changes: None,
    };
    if s.shared.blocked(ip) {
        s.send(b"* BYE Too many failed logins. Try again later\r\n")
            .await?;
        return Ok(());
    }
    s.send(format!("* OK [CAPABILITY {PRE_CAPS}] FayMail IMAP ready\r\n").as_bytes())
        .await?;
    loop {
        let wait = if s.login.is_some() {
            INACTIVE
        } else {
            BEFORE_LOGIN
        };
        let buf =
            match tokio::time::timeout(wait, proto::read_command(&mut reader, &mut s.out)).await {
                Err(_) => {
                    s.send(b"* BYE Autologout after inactivity\r\n").await?;
                    return Ok(());
                }
                Ok(Err(_)) => {
                    let _ = s.send(b"* BYE Command too long\r\n").await;
                    return Ok(());
                }
                Ok(Ok(Read::Closed)) => return Ok(()),
                Ok(Ok(Read::TooBig(buf))) => {
                    let tag = Parser::new(&buf).tag().unwrap_or_else(|_| "*".into());
                    let line = format!(
                        "{tag} NO [TOOBIG] Messages over {} MiB cannot be uploaded\r\n",
                        proto::MAX_APPEND >> 20
                    );
                    s.send(line.as_bytes()).await?;
                    continue;
                }
                Ok(Ok(Read::Command(buf))) => buf,
            };
        let mut p = Parser::new(&buf);
        let Ok(tag) = p.tag() else {
            s.send(b"* BAD Missing tag\r\n").await?;
            continue;
        };
        let cmd = match p.space().and_then(|_| p.command()) {
            Ok(cmd) => cmd,
            Err(proto::Error("BADCHARSET")) => {
                let line =
                    format!("{tag} NO [BADCHARSET (UTF-8 US-ASCII)] Unsupported charset\r\n");
                s.send(line.as_bytes()).await?;
                continue;
            }
            Err(e) => {
                s.send(format!("{tag} BAD {}\r\n", e.0).as_bytes()).await?;
                continue;
            }
        };
        if !s.allowed().await? {
            s.send(b"* BYE Access to this mailbox has ended\r\n")
                .await?;
            return Ok(());
        }
        let reply = match cmd {
            Command::Idle if s.login.is_some() => match s.idle(&mut reader, &tag).await? {
                Some(reply) => Ok(reply),
                None => return Ok(()),
            },
            Command::Authenticate(mech, initial) => {
                s.authenticate(&mut reader, &mech, initial).await
            }
            cmd => s.handle(cmd).await,
        };
        let reply = reply.unwrap_or_else(|e| {
            eprintln!("IMAP command failed: {e:#}");
            Reply::No("[UNAVAILABLE] Server error. Try again".into())
        });
        let line = match reply {
            Reply::Ok(text) => format!("{tag} OK {text}\r\n"),
            Reply::No(text) => format!("{tag} NO {text}\r\n"),
            Reply::Bad(text) => format!("{tag} BAD {text}\r\n"),
            Reply::Logout => {
                s.send(format!("* BYE Logging out\r\n{tag} OK Logged out\r\n").as_bytes())
                    .await?;
                return Ok(());
            }
        };
        s.send(line.as_bytes()).await?;
    }
}

/// Lists a set as indexes into the view, in order and without repeats.
fn resolve(view: &View, set: &Set, uid: bool) -> Vec<usize> {
    let mut out = Vec::new();
    if uid {
        let Some(max) = view.uids.last().copied() else {
            return out;
        };
        for (a, b) in set {
            let a = if *a == STAR { max } else { *a };
            let b = if *b == STAR { max } else { *b };
            let (lo, hi) = (a.min(b), a.max(b));
            let start = view.uids.partition_point(|u| *u < lo);
            let end = view.uids.partition_point(|u| *u <= hi);
            out.extend(start..end);
        }
    } else {
        let n = view.uids.len() as u32;
        for (a, b) in set {
            let a = if *a == STAR { n } else { *a };
            let b = if *b == STAR { n } else { *b };
            let (lo, hi) = (a.min(b).max(1), a.max(b).min(n));
            out.extend((lo..=hi).map(|i| i as usize - 1));
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn in_set(set: &Set, n: u32, star: u32) -> bool {
    set.iter().any(|(a, b)| {
        let a = if *a == STAR { star } else { *a };
        let b = if *b == STAR { star } else { *b };
        (a.min(b)..=a.max(b)).contains(&n)
    })
}

/// What a search needs to know about one message.
struct Candidate<'a> {
    seq: u32,
    count: u32,
    uid: u32,
    max_uid: u32,
    flags: u8,
    row: Option<&'a Row>,
    raw: Option<&'a [u8]>,
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    let needle = needle.to_lowercase();
    needle.is_empty()
        || String::from_utf8_lossy(haystack)
            .to_lowercase()
            .contains(&needle)
}

fn header_matches(raw: &[u8], name: &str, value: &str) -> bool {
    let block = mime::header(raw);
    let fields = mime::fields(block);
    let present: Vec<&[u8]> = fields
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_slice())
        .collect();
    if present.is_empty() {
        return false;
    }
    if present.iter().any(|v| contains(v, value)) {
        return true;
    }
    // Also compare decoded names and subjects.
    let Some(parsed) = mail_parser::MessageParser::new().parse(block) else {
        return false;
    };
    let list = match name {
        "FROM" => parsed.from(),
        "TO" => parsed.to(),
        "CC" => parsed.cc(),
        "BCC" => parsed.bcc(),
        "SUBJECT" => {
            return parsed
                .subject()
                .is_some_and(|s| contains(s.as_bytes(), value));
        }
        _ => return false,
    };
    list.is_some_and(|l| {
        l.mailboxes().any(|m| {
            m.name().is_some_and(|n| contains(n.as_bytes(), value))
                || m.address().is_some_and(|a| contains(a.as_bytes(), value))
        })
    })
}

fn body_matches(raw: &[u8], value: &str) -> bool {
    let Some(message) = crate::inbox::parse(raw) else {
        return contains(raw, value);
    };
    message.text_bodies().any(|t| contains(t.as_bytes(), value))
        || message.html_bodies().any(|t| contains(t.as_bytes(), value))
}

fn eval(key: &Key, m: &Candidate<'_>) -> bool {
    let day = |row: Option<&Row>| row.map(|r| r.epoch.div_euclid(86400));
    let sent = || m.raw.and_then(mime::sent_at).map(|s| s.div_euclid(86400));
    match key {
        Key::All => true,
        Key::Never => false,
        Key::Seq(set) => in_set(set, m.seq, m.count),
        Key::Uid(set) => in_set(set, m.uid, m.max_uid),
        Key::Flag(bit, set) => (m.flags & bit != 0) == *set,
        Key::Before(d) => day(m.row).is_some_and(|x| x < *d),
        Key::On(d) => day(m.row) == Some(*d),
        Key::Since(d) => day(m.row).is_some_and(|x| x >= *d),
        Key::SentBefore(d) => sent().is_some_and(|x| x < *d),
        Key::SentOn(d) => sent() == Some(*d),
        Key::SentSince(d) => sent().is_some_and(|x| x >= *d),
        Key::Larger(n) => m.row.is_some_and(|r| r.size > *n as i64),
        Key::Smaller(n) => m.row.is_some_and(|r| r.size < *n as i64),
        Key::Header(name, value) => m.raw.is_some_and(|raw| header_matches(raw, name, value)),
        Key::Body(value) => m.raw.is_some_and(|raw| body_matches(raw, value)),
        Key::Text(value) => m
            .raw
            .is_some_and(|raw| contains(mime::header(raw), value) || body_matches(raw, value)),
        Key::Not(k) => !eval(k, m),
        Key::Or(a, b) => eval(a, m) || eval(b, m),
        Key::And(keys) => keys.iter().all(|k| eval(k, m)),
    }
}

/// Which stored data a search key reads: (rows, message bytes).
fn search_needs(key: &Key) -> (bool, bool) {
    match key {
        Key::Before(_) | Key::On(_) | Key::Since(_) | Key::Larger(_) | Key::Smaller(_) => {
            (true, false)
        }
        Key::SentBefore(_)
        | Key::SentOn(_)
        | Key::SentSince(_)
        | Key::Header(..)
        | Key::Body(_)
        | Key::Text(_) => (true, true),
        Key::Not(k) => search_needs(k),
        Key::Or(a, b) => {
            let (x, y) = (search_needs(a), search_needs(b));
            (x.0 || y.0, x.1 || y.1)
        }
        Key::And(keys) => keys
            .iter()
            .map(search_needs)
            .fold((false, false), |a, b| (a.0 || b.0, a.1 || b.1)),
        _ => (false, false),
    }
}

fn parse_token(token: &str) -> Option<Uuid> {
    let (id, secret) = token.strip_prefix("fm_")?.split_once('_')?;
    (secret.len() == 64 && secret.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| Uuid::parse_str(id).ok())
        .flatten()
}

impl<S> Session<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    async fn send(&mut self, bytes: &[u8]) -> Result<()> {
        self.out.write_all(bytes).await?;
        self.out.flush().await?;
        Ok(())
    }
    async fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.out.write_all(bytes).await?;
        Ok(())
    }

    async fn tx(&self) -> Result<db::Tx> {
        let login = self.login.as_ref().expect("logged in");
        Ok(db::begin(&self.shared.pool, login.tenant).await?)
    }

    /// False once the key, mailbox or account stops allowing IMAP.
    async fn allowed(&mut self) -> Result<bool> {
        let Some(login) = &self.login else {
            return Ok(true);
        };
        if login.checked.elapsed() < RECHECK {
            return Ok(true);
        }
        let (tenant, key) = (login.tenant, login.key);
        let mut tx = self.tx().await?;
        let valid: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM api_keys k JOIN mailboxes m ON m.tenant_id=k.tenant_id AND m.mailbox_id=k.mailbox_id
            JOIN tenants t ON t.tenant_id=k.tenant_id WHERE k.tenant_id=$1 AND k.key_id=$2 AND k.revoked_at IS NULL
            AND (k.expires_at IS NULL OR k.expires_at>now()) AND m.active AND m.imap AND t.suspended_at IS NULL
            AND (t.paused_at IS NULL OR t.paused_until>now()))",
        )
        .bind(tenant)
        .bind(key)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        if let Some(login) = &mut self.login {
            login.checked = Instant::now();
        }
        Ok(valid)
    }

    async fn login(&mut self, user: &[u8], password: &[u8]) -> Result<Reply> {
        if self.login.is_some() {
            return Ok(Reply::Bad("Already logged in".into()));
        }
        if self.shared.blocked(self.ip) {
            return no("[AUTHENTICATIONFAILED] Too many failed logins. Try again later");
        }
        let user = String::from_utf8_lossy(user).trim().to_ascii_lowercase();
        let raw = String::from_utf8_lossy(password).to_string();
        let token = raw.trim().to_string();
        // A mail-app key, or a mailbox user's own password.
        let target = match parse_token(&token) {
            Some(tenant) => Some((tenant, None)),
            None => match crate::api::app_password(&self.shared.pool, &user, &raw).await? {
                crate::api::AppPassword::Found(tenant, key) => Some((tenant, Some(key))),
                _ => None,
            },
        };
        let found = match target {
            Some((tenant, person)) => {
                let mut tx = db::begin(&self.shared.pool, tenant).await?;
                let row: Option<(Uuid, Uuid, String, bool, bool, bool)> = sqlx::query_as(
                    "UPDATE api_keys k SET last_used_at=now() FROM mailboxes m, tenants t
                    WHERE k.tenant_id=$1 AND CASE WHEN $3::uuid IS NULL THEN k.digest=$2 ELSE k.key_id=$3 END
                    AND k.scope='mail:imap' AND k.revoked_at IS NULL
                    AND (k.expires_at IS NULL OR k.expires_at>now())
                    AND m.tenant_id=k.tenant_id AND m.mailbox_id=k.mailbox_id AND t.tenant_id=k.tenant_id
                    RETURNING k.key_id,m.mailbox_id,m.address,m.active AND m.imap,t.suspended_at IS NOT NULL,
                        t.paused_at IS NOT NULL AND t.paused_until<=now()",
                )
                .bind(tenant)
                .bind(Sha256::digest(token.as_bytes()).to_vec())
                .bind(person)
                .fetch_optional(&mut *tx)
                .await?;
                match row {
                    Some((key, mailbox, address, open, suspended, closed)) if address == user => {
                        if suspended {
                            Err("[AUTHORIZATIONFAILED] This account is suspended")
                        } else if closed {
                            Err(
                                "[AUTHORIZATIONFAILED] This account is paused. Sign in to the dashboard to upgrade",
                            )
                        } else if !open {
                            Err("[AUTHORIZATIONFAILED] IMAP is off for this mailbox")
                        } else {
                            tx.commit().await?;
                            Ok(Login {
                                tenant,
                                mailbox,
                                key,
                                checked: Instant::now(),
                            })
                        }
                    }
                    _ => Err("[AUTHENTICATIONFAILED] Invalid credentials"),
                }
            }
            None => Err("[AUTHENTICATIONFAILED] Invalid credentials"),
        };
        match found {
            Ok(login) => {
                self.login = Some(login);
                ok(&format!("[CAPABILITY {CAPS}] Logged in"))
            }
            Err(reason) => {
                self.shared.failed(self.ip, "imap");
                tokio::time::sleep(Duration::from_secs(1)).await;
                no(reason)
            }
        }
    }

    async fn authenticate(
        &mut self,
        reader: &mut BufReader<tokio::io::ReadHalf<S>>,
        mech: &str,
        initial: Option<Vec<u8>>,
    ) -> Result<Reply> {
        if self.login.is_some() {
            return Ok(Reply::Bad("Already logged in".into()));
        }
        if mech != "PLAIN" {
            return no("[CANNOT] Use AUTHENTICATE PLAIN or LOGIN");
        }
        let response = match initial {
            Some(value) => value,
            None => {
                self.send(b"+ \r\n").await?;
                let mut line = Vec::new();
                let mut limited = tokio::io::AsyncReadExt::take(&mut *reader, 8192);
                let read =
                    tokio::time::timeout(BEFORE_LOGIN, limited.read_until(b'\n', &mut line)).await;
                if !matches!(read, Ok(Ok(n)) if n > 0) {
                    return Ok(Reply::Bad("No response".into()));
                }
                while line.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
                    line.pop();
                }
                line
            }
        };
        if response == b"*" {
            return Ok(Reply::Bad("Authentication cancelled".into()));
        }
        let decoded = if response == b"=" {
            Vec::new()
        } else {
            match base64::engine::general_purpose::STANDARD.decode(&response) {
                Ok(d) => d,
                Err(_) => return Ok(Reply::Bad("Invalid base64".into())),
            }
        };
        let parts: Vec<&[u8]> = decoded.split(|b| *b == 0).collect();
        match parts.as_slice() {
            [authz, user, password] if authz.is_empty() || authz == user => {
                self.login(user, password).await
            }
            _ => {
                self.shared.failed(self.ip, "imap");
                no("[AUTHENTICATIONFAILED] Invalid credentials")
            }
        }
    }

    /// Drains change notices. True when this mailbox may have changed.
    fn notified(&mut self) -> bool {
        let (Some(rx), Some(login)) = (&mut self.changes, &self.login) else {
            return false;
        };
        let mut changed = false;
        loop {
            match rx.try_recv() {
                Ok(id) => changed |= id == login.mailbox || id.is_nil(),
                Err(TryRecvError::Lagged(_)) => changed = true,
                Err(_) => return changed,
            }
        }
    }

    async fn handle(&mut self, cmd: Command) -> Result<Reply> {
        let authed = self.login.is_some();
        let selected = self.view.is_some();
        let writable = self.view.as_ref().is_some_and(|v| !v.read_only);
        let reply = match cmd {
            Command::Capability => {
                let caps = if authed { CAPS } else { PRE_CAPS };
                self.write(format!("* CAPABILITY {caps}\r\n").as_bytes())
                    .await?;
                ok("Completed")
            }
            Command::Noop | Command::Check => {
                if selected {
                    self.refresh(true).await?;
                }
                ok("Completed")
            }
            Command::Logout => Ok(Reply::Logout),
            Command::Id => {
                self.write(b"* ID (\"name\" \"FayMail\")\r\n").await?;
                ok("Completed")
            }
            Command::StartTls => no("[CANNOT] Connect with TLS instead"),
            Command::Login(user, password) => self.login(&user, &password).await,
            _ if !authed => Ok(Reply::Bad("Log in first".into())),
            Command::Enable => {
                self.write(b"* ENABLED\r\n").await?;
                ok("Completed")
            }
            Command::Namespace => {
                self.write(b"* NAMESPACE ((\"\" \"/\")) NIL NIL\r\n")
                    .await?;
                ok("Completed")
            }
            Command::Select(name, read_only) => {
                self.view = None;
                self.changes = None;
                match self.find(&name).await? {
                    Some(folder) => self.select(folder, read_only).await,
                    None => no("[NONEXISTENT] No such folder"),
                }
            }
            Command::Create(name) => self.create(&name).await,
            Command::Delete(name) => self.delete(&name).await,
            Command::Rename(from, to) => self.rename(&from, &to).await,
            Command::Subscribe(name, on) => self.subscribe(&name, on).await,
            Command::List(reference, pattern, lsub) => self.list(&reference, &pattern, lsub).await,
            Command::Status(name, items) => match self.find(&name).await? {
                Some(folder) => self.status(folder, &items).await,
                None => no("[NONEXISTENT] No such folder"),
            },
            Command::Append(name, flags, date, raw) => self.append(&name, flags, date, raw).await,
            _ if !selected => Ok(Reply::Bad("Select a folder first".into())),
            Command::Close => {
                if writable {
                    self.expunge(None, false).await?;
                }
                self.view = None;
                self.changes = None;
                ok("Completed")
            }
            Command::Unselect => {
                self.view = None;
                self.changes = None;
                ok("Completed")
            }
            Command::Expunge(_) | Command::Store(..) | Command::Copy(.., true) if !writable => {
                no("[READ-ONLY] The folder was opened read-only")
            }
            Command::Expunge(set) => {
                self.expunge(set, true).await?;
                ok("Completed")
            }
            Command::Search(uid, key) => self.search(uid, &key).await,
            Command::Fetch(uid, set, items) => self.fetch(uid, &set, &items).await,
            Command::Store(uid, set, mode, silent, bits) => {
                self.store(uid, &set, mode, silent, bits).await
            }
            Command::Copy(uid, set, name, mov) => self.copy(uid, &set, &name, mov).await,
            Command::Idle | Command::Authenticate(..) => {
                Ok(Reply::Bad("Unexpected command".into()))
            }
        }?;
        // Report changes from other sessions. EXPUNGE waits for a command
        // that allows it, so sequence numbers stay stable meanwhile.
        if self.view.is_some() && self.notified() {
            self.refresh(false).await?;
        }
        Ok(reply)
    }

    fn ids(&self) -> (Uuid, Uuid) {
        let login = self.login.as_ref().expect("logged in");
        (login.tenant, login.mailbox)
    }

    /// The folder a name refers to.
    async fn find(&self, name: &[u8]) -> Result<Option<Folder>> {
        let (tenant, mailbox) = self.ids();
        let mut tx = self.tx().await?;
        let found = if folders::is_inbox(name) {
            let (validity, last): (i32, i64) = sqlx::query_as(
                "SELECT uid_validity,inbox_uid FROM mailboxes WHERE tenant_id=$1 AND mailbox_id=$2",
            )
            .bind(tenant)
            .bind(mailbox)
            .fetch_one(&mut *tx)
            .await?;
            Some(Folder {
                id: None,
                name: "INBOX".into(),
                special: None,
                validity,
                last,
            })
        } else {
            let row: Option<(Uuid, String, Option<String>, i32, i64)> = sqlx::query_as(
                "SELECT folder_id,name,special,uid_validity,last_uid FROM folders
                WHERE tenant_id=$1 AND mailbox_id=$2 AND lower(name)=lower($3)",
            )
            .bind(tenant)
            .bind(mailbox)
            .bind(String::from_utf8_lossy(name).as_ref())
            .fetch_optional(&mut *tx)
            .await?;
            row.map(|(id, name, special, validity, last)| Folder {
                id: Some(id),
                name,
                special,
                validity,
                last,
            })
        };
        tx.commit().await?;
        Ok(found)
    }

    async fn select(&mut self, folder: Folder, read_only: bool) -> Result<Reply> {
        let (tenant, mailbox) = self.ids();
        self.changes = Some(self.shared.changes.subscribe());
        let mut tx = self.tx().await?;
        let modseq: i64 =
            sqlx::query_scalar("SELECT modseq FROM mailboxes WHERE tenant_id=$1 AND mailbox_id=$2")
                .bind(tenant)
                .bind(mailbox)
                .fetch_one(&mut *tx)
                .await?;
        let rows: Vec<(i64, i16)> = sqlx::query_as(&format!(
            "SELECT email_id,flags FROM mail WHERE {IN_FOLDER} AND state='ready' ORDER BY email_id"
        ))
        .bind(tenant)
        .bind(mailbox)
        .bind(folder.id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let view = View {
            folder: folder.id,
            read_only,
            uids: rows.iter().map(|r| r.0 as u32).collect(),
            flags: rows.iter().map(|r| r.1 as u8).collect(),
            modseq,
            gone: BTreeSet::new(),
        };
        let mut text = format!(
            "* FLAGS {FLAGS}\r\n* OK [PERMANENTFLAGS {}] Flags are kept\r\n* {} EXISTS\r\n* 0 RECENT\r\n",
            if read_only { "()" } else { FLAGS },
            view.uids.len()
        );
        if let Some(i) = view.flags.iter().position(|f| f & 1 == 0) {
            text += &format!("* OK [UNSEEN {}] First unseen\r\n", i + 1);
        }
        text += &format!(
            "* OK [UIDVALIDITY {}] UIDs valid\r\n* OK [UIDNEXT {}] Predicted next UID\r\n",
            folder.validity,
            folder.last + 1
        );
        self.view = Some(view);
        self.write(text.as_bytes()).await?;
        ok(if read_only {
            "[READ-ONLY] Folder selected"
        } else {
            "[READ-WRITE] Folder selected"
        })
    }

    async fn status(&mut self, folder: Folder, items: &[String]) -> Result<Reply> {
        let (tenant, mailbox) = self.ids();
        let mut tx = self.tx().await?;
        let (messages, unseen): (i64, i64) = sqlx::query_as(&format!(
            "SELECT count(*),count(*) FILTER (WHERE flags&1=0) FROM mail WHERE {IN_FOLDER} AND state='ready'"
        ))
        .bind(tenant)
        .bind(mailbox)
        .bind(folder.id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        let mut values = Vec::new();
        for item in items {
            let value = match item.as_str() {
                "MESSAGES" => messages,
                "RECENT" => 0,
                "UIDNEXT" => folder.last + 1,
                "UIDVALIDITY" => folder.validity as i64,
                "UNSEEN" => unseen,
                _ => return Ok(Reply::Bad("Unknown status item".into())),
            };
            values.push(format!("{item} {value}"));
        }
        let mut out = b"* STATUS ".to_vec();
        proto::string(&mut out, folder.name.as_bytes());
        out.extend_from_slice(format!(" ({})\r\n", values.join(" ")).as_bytes());
        self.write(&out).await?;
        ok("Completed")
    }

    /// Brings the view up to date with the database.
    async fn refresh(&mut self, expunge: bool) -> Result<()> {
        let (tenant, mailbox) = self.ids();
        let view = self.view.as_ref().expect("selected");
        let (max, since, folder) = (
            view.uids.last().copied().unwrap_or(0),
            view.modseq,
            view.folder,
        );
        let mut tx = self.tx().await?;
        let modseq: i64 =
            sqlx::query_scalar("SELECT modseq FROM mailboxes WHERE tenant_id=$1 AND mailbox_id=$2")
                .bind(tenant)
                .bind(mailbox)
                .fetch_one(&mut *tx)
                .await?;
        let changed: Vec<(i64, i16, String)> = sqlx::query_as(&format!(
            "SELECT email_id,flags,state FROM mail WHERE {IN_FOLDER} AND modseq>$4 AND email_id<=$5"
        ))
        .bind(tenant)
        .bind(mailbox)
        .bind(folder)
        .bind(since)
        .bind(max as i64)
        .fetch_all(&mut *tx)
        .await?;
        let added: Vec<(i64, i16)> = sqlx::query_as(&format!(
            "SELECT email_id,flags FROM mail WHERE {IN_FOLDER} AND state='ready' AND email_id>$4 ORDER BY email_id"
        ))
        .bind(tenant)
        .bind(mailbox)
        .bind(folder)
        .bind(max as i64)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let view = self.view.as_mut().expect("selected");
        view.modseq = modseq.max(view.modseq);
        let mut text = String::new();
        for (uid, flags, state) in changed {
            let uid = uid as u32;
            let Ok(i) = view.uids.binary_search(&uid) else {
                continue;
            };
            if state != "ready" {
                view.gone.insert(uid);
            } else if view.flags[i] != flags as u8 {
                view.flags[i] = flags as u8;
                text += &format!(
                    "* {} FETCH (UID {uid} FLAGS {})\r\n",
                    i + 1,
                    flag_list(flags as u8)
                );
            }
        }
        if expunge {
            for uid in std::mem::take(&mut view.gone).into_iter().rev() {
                if let Ok(i) = view.uids.binary_search(&uid) {
                    view.uids.remove(i);
                    view.flags.remove(i);
                    text += &format!("* {} EXPUNGE\r\n", i + 1);
                }
            }
        }
        if !added.is_empty() {
            for (uid, flags) in added {
                view.uids.push(uid as u32);
                view.flags.push(flags as u8);
            }
            text += &format!("* {} EXISTS\r\n", view.uids.len());
        }
        self.write(text.as_bytes()).await
    }

    /// Changes flags and returns the new value of each message changed.
    async fn set_flags(
        &mut self,
        uids: &[i64],
        mode: StoreMode,
        bits: u8,
    ) -> Result<Vec<(u32, u8)>> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        let login = self.login.as_ref().expect("logged in");
        let (tenant, mailbox) = (login.tenant, login.mailbox);
        let mut tx = self.tx().await?;
        let modseq: i64 = sqlx::query_scalar(
            "UPDATE mailboxes SET modseq=modseq+1 WHERE tenant_id=$1 AND mailbox_id=$2 RETURNING modseq",
        )
        .bind(tenant)
        .bind(mailbox)
        .fetch_one(&mut *tx)
        .await?;
        let rows: Vec<(i64, i16)> = sqlx::query_as(
            "UPDATE mail SET modseq=$5,flags=CASE $3 WHEN 0 THEN $4 WHEN 1 THEN flags | $4 ELSE flags & ~$4 END
            WHERE tenant_id=$1 AND mailbox_id=$2 AND email_id=ANY($6) AND state='ready' RETURNING email_id,flags",
        )
        .bind(tenant)
        .bind(mailbox)
        .bind(mode as i32)
        .bind(bits as i16)
        .bind(modseq)
        .bind(uids)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let view = self.view.as_mut().expect("selected");
        let mut changed = Vec::new();
        for (uid, flags) in rows {
            if let Ok(i) = view.uids.binary_search(&(uid as u32)) {
                view.flags[i] = flags as u8;
                changed.push((uid as u32, flags as u8));
            }
        }
        Ok(changed)
    }

    async fn store(
        &mut self,
        uid: bool,
        set: &Set,
        mode: StoreMode,
        silent: bool,
        bits: u8,
    ) -> Result<Reply> {
        let view = self.view.as_ref().expect("selected");
        let uids: Vec<i64> = resolve(view, set, uid)
            .into_iter()
            .map(|i| view.uids[i] as i64)
            .collect();
        let changed = self.set_flags(&uids, mode, bits).await?;
        if !silent {
            let view = self.view.as_ref().expect("selected");
            let mut text = String::new();
            for (u, flags) in changed {
                if let Ok(i) = view.uids.binary_search(&u) {
                    text += &format!("* {} FETCH (UID {u} FLAGS {})\r\n", i + 1, flag_list(flags));
                }
            }
            self.write(text.as_bytes()).await?;
        }
        ok("Completed")
    }

    /// Removes messages of a folder: those marked deleted, or all when
    /// `any`, within `only` when given. Their quota is returned at once and
    /// their stored copies are deleted afterwards. Returns the UIDs removed.
    async fn discard(
        &self,
        folder: Option<Uuid>,
        only: Option<&[i64]>,
        any: bool,
    ) -> Result<Vec<i64>> {
        let (tenant, mailbox) = self.ids();
        let mut tx = self.tx().await?;
        sqlx::query("SELECT 1 FROM tenants WHERE tenant_id=$1 FOR UPDATE")
            .bind(tenant)
            .execute(&mut *tx)
            .await?;
        let modseq: i64 = sqlx::query_scalar(
            "UPDATE mailboxes SET modseq=modseq+1 WHERE tenant_id=$1 AND mailbox_id=$2 RETURNING modseq",
        )
        .bind(tenant)
        .bind(mailbox)
        .fetch_one(&mut *tx)
        .await?;
        let removed: Vec<(i64, i64, Uuid, String)> = sqlx::query_as(&format!(
            "UPDATE mail SET state='removing',modseq=$4 WHERE {IN_FOLDER} AND state='ready'
            AND ($6 OR flags&8<>0) AND ($5::bigint[] IS NULL OR email_id=ANY($5))
            RETURNING email_id,size_bytes,object_id,backend"
        ))
        .bind(tenant)
        .bind(mailbox)
        .bind(folder)
        .bind(modseq)
        .bind(only)
        .bind(any)
        .fetch_all(&mut *tx)
        .await?;
        let bytes: i64 = removed.iter().map(|r| r.1).sum();
        if bytes > 0 {
            sqlx::query("UPDATE mailboxes SET used_bytes=used_bytes-$3 WHERE tenant_id=$1 AND mailbox_id=$2")
                .bind(tenant)
                .bind(mailbox)
                .bind(bytes)
                .execute(&mut *tx)
                .await?;
            sqlx::query("UPDATE tenants SET used_bytes=used_bytes-$2 WHERE tenant_id=$1")
                .bind(tenant)
                .bind(bytes)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        let mut deleted = Vec::new();
        for (_, _, object, backend) in &removed {
            let obj = Object {
                tenant,
                mailbox,
                id: *object,
            };
            if *backend == self.shared.store.name() && self.shared.store.delete(&obj).await.is_ok()
            {
                deleted.push(*object);
            }
        }
        if !deleted.is_empty() {
            let mut tx = self.tx().await?;
            sqlx::query(
                "UPDATE mail SET state='removed' WHERE tenant_id=$1 AND mailbox_id=$2 AND object_id=ANY($3) AND state='removing'",
            )
            .bind(tenant)
            .bind(mailbox)
            .bind(&deleted)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        }
        Ok(removed.iter().map(|r| r.0).collect())
    }

    /// Removes messages marked deleted in the selected folder, within `set`
    /// when given.
    async fn expunge(&mut self, set: Option<Set>, report: bool) -> Result<()> {
        let view = self.view.as_ref().expect("selected");
        let folder = view.folder;
        let only: Option<Vec<i64>> = set.map(|s| {
            resolve(view, &s, true)
                .into_iter()
                .map(|i| view.uids[i] as i64)
                .collect()
        });
        let removed = self.discard(folder, only.as_deref(), false).await?;
        let view = self.view.as_mut().expect("selected");
        view.gone.extend(removed.iter().map(|u| *u as u32));
        if report {
            self.refresh(true).await?;
        } else {
            for uid in std::mem::take(&mut view.gone) {
                if let Ok(i) = view.uids.binary_search(&uid) {
                    view.uids.remove(i);
                    view.flags.remove(i);
                }
            }
        }
        Ok(())
    }

    /// Creates the levels above a name that do not exist yet.
    async fn ensure_parents(&self, tx: &mut db::Tx, name: &str) -> Result<()> {
        let (tenant, mailbox) = self.ids();
        for parent in folders::parents(name) {
            sqlx::query(
                "INSERT INTO folders(tenant_id,mailbox_id,name) SELECT $1,$2,$3
                WHERE NOT EXISTS (SELECT 1 FROM folders WHERE tenant_id=$1 AND mailbox_id=$2 AND lower(name)=lower($3))",
            )
            .bind(tenant)
            .bind(mailbox)
            .bind(parent)
            .execute(&mut **tx)
            .await?;
        }
        Ok(())
    }

    async fn create(&mut self, name: &[u8]) -> Result<Reply> {
        // A trailing "/" only says that folders may go inside.
        let name = name.strip_suffix(b"/").unwrap_or(name);
        if folders::is_inbox(name) {
            return no("[ALREADYEXISTS] The INBOX exists");
        }
        if !folders::valid(name) {
            return no("[CANNOT] Use a name without * or %, with nothing inside the INBOX");
        }
        let name = String::from_utf8_lossy(name).into_owned();
        let (tenant, mailbox) = self.ids();
        let mut tx = self.tx().await?;
        let (count, exists): (i64, bool) = sqlx::query_as(
            "SELECT count(*),bool_or(lower(name)=lower($3)) IS TRUE FROM folders WHERE tenant_id=$1 AND mailbox_id=$2",
        )
        .bind(tenant)
        .bind(mailbox)
        .bind(&name)
        .fetch_one(&mut *tx)
        .await?;
        if exists {
            return no("[ALREADYEXISTS] A folder with this name exists");
        }
        if count + folders::parents(&name).len() as i64 >= folders::MAX_FOLDERS {
            return no("[LIMIT] Too many folders");
        }
        self.ensure_parents(&mut tx, &name).await?;
        sqlx::query("INSERT INTO folders(tenant_id,mailbox_id,name) VALUES($1,$2,$3)")
            .bind(tenant)
            .bind(mailbox)
            .bind(&name)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        ok("Created")
    }

    async fn delete(&mut self, name: &[u8]) -> Result<Reply> {
        if folders::is_inbox(name) {
            return no("[CANNOT] The INBOX cannot be deleted");
        }
        let Some(folder) = self.find(name).await? else {
            return no("[NONEXISTENT] No such folder");
        };
        if folder.special.is_some() {
            return no("[CANNOT] Sent, Drafts, Archive, Junk and Trash cannot be deleted");
        }
        let (tenant, mailbox) = self.ids();
        let mut tx = self.tx().await?;
        sqlx::query("SELECT 1 FROM tenants WHERE tenant_id=$1 FOR UPDATE")
            .bind(tenant)
            .execute(&mut *tx)
            .await?;
        let names: Vec<String> =
            sqlx::query_scalar("SELECT name FROM folders WHERE tenant_id=$1 AND mailbox_id=$2")
                .bind(tenant)
                .bind(mailbox)
                .fetch_all(&mut *tx)
                .await?;
        if names.iter().any(|n| folders::inside(n, &folder.name)) {
            return no("[CANNOT] Delete the folders inside it first");
        }
        // Gone first, so nothing new can be filed into it; then its mail.
        sqlx::query("DELETE FROM folders WHERE tenant_id=$1 AND mailbox_id=$2 AND folder_id=$3")
            .bind(tenant)
            .bind(mailbox)
            .bind(folder.id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.discard(folder.id, None, true).await?;
        ok("Deleted")
    }

    async fn rename(&mut self, from: &[u8], to: &[u8]) -> Result<Reply> {
        if folders::is_inbox(from) {
            return no("[CANNOT] The INBOX cannot be renamed");
        }
        let to = to.strip_suffix(b"/").unwrap_or(to);
        if folders::is_inbox(to) {
            return no("[ALREADYEXISTS] The INBOX exists");
        }
        if !folders::valid(to) {
            return no("[CANNOT] Use a name without * or %, with nothing inside the INBOX");
        }
        let Some(folder) = self.find(from).await? else {
            return no("[NONEXISTENT] No such folder");
        };
        if folder.special.is_some() {
            return no("[CANNOT] Sent, Drafts, Archive, Junk and Trash cannot be renamed");
        }
        let to = String::from_utf8_lossy(to).into_owned();
        if folders::inside(&to, &folder.name) {
            return no("[CANNOT] A folder cannot go inside itself");
        }
        let (tenant, mailbox) = self.ids();
        let mut tx = self.tx().await?;
        let names: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM folders WHERE tenant_id=$1 AND mailbox_id=$2 FOR UPDATE",
        )
        .bind(tenant)
        .bind(mailbox)
        .fetch_all(&mut *tx)
        .await?;
        let moving: Vec<&String> = names
            .iter()
            .filter(|n| n.eq_ignore_ascii_case(&folder.name) || folders::inside(n, &folder.name))
            .collect();
        let renamed: Vec<String> = moving
            .iter()
            .map(|n| format!("{to}{}", &n[folder.name.len()..]))
            .collect();
        let clash = names
            .iter()
            .any(|n| !moving.contains(&n) && renamed.iter().any(|r| r.eq_ignore_ascii_case(n)));
        if clash {
            return no("[ALREADYEXISTS] A folder with this name exists");
        }
        if renamed.iter().any(|r| r.len() > 200) {
            return no("[CANNOT] The new name is too long");
        }
        for (old, new) in moving.iter().zip(&renamed) {
            sqlx::query(
                "UPDATE folders SET name=$4 WHERE tenant_id=$1 AND mailbox_id=$2 AND name=$3",
            )
            .bind(tenant)
            .bind(mailbox)
            .bind(old.as_str())
            .bind(new)
            .execute(&mut *tx)
            .await?;
        }
        self.ensure_parents(&mut tx, &to).await?;
        tx.commit().await?;
        ok("Renamed")
    }

    async fn subscribe(&mut self, name: &[u8], on: bool) -> Result<Reply> {
        if folders::is_inbox(name) {
            return ok("Completed");
        }
        let (tenant, mailbox) = self.ids();
        let mut tx = self.tx().await?;
        let done = sqlx::query(
            "UPDATE folders SET subscribed=$4 WHERE tenant_id=$1 AND mailbox_id=$2 AND lower(name)=lower($3)",
        )
        .bind(tenant)
        .bind(mailbox)
        .bind(String::from_utf8_lossy(name).as_ref())
        .bind(on)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        if done == 0 {
            return no("[NONEXISTENT] No such folder");
        }
        ok("Completed")
    }

    async fn list(&mut self, reference: &[u8], pattern: &[u8], lsub: bool) -> Result<Reply> {
        let word = if lsub { "LSUB" } else { "LIST" };
        if pattern.is_empty() && !lsub {
            self.write(b"* LIST (\\Noselect) \"/\" \"\"\r\n").await?;
            return ok("Completed");
        }
        let (tenant, mailbox) = self.ids();
        let mut tx = self.tx().await?;
        let mut all: Vec<(String, Option<String>, bool)> = sqlx::query_as(
            "SELECT name,special,subscribed FROM folders WHERE tenant_id=$1 AND mailbox_id=$2 ORDER BY lower(name)",
        )
        .bind(tenant)
        .bind(mailbox)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        all.insert(0, ("INBOX".into(), None, true));
        let full = [reference, pattern].concat();
        let mut out = Vec::new();
        for (name, special, subscribed) in &all {
            if (lsub && !subscribed) || !proto::matches(&full, name.as_bytes()) {
                continue;
            }
            let children = all.iter().any(|(n, ..)| folders::inside(n, name));
            let mut attrs = vec![if children {
                "\\HasChildren"
            } else {
                "\\HasNoChildren"
            }];
            if let Some(special) = special {
                attrs.push(folders::attribute(special));
            }
            out.extend_from_slice(format!("* {word} ({}) \"/\" ", attrs.join(" ")).as_bytes());
            proto::string(&mut out, name.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        self.write(&out).await?;
        ok("Completed")
    }

    async fn append(
        &mut self,
        name: &[u8],
        flags: u8,
        date: Option<i64>,
        raw: Vec<u8>,
    ) -> Result<Reply> {
        let Some(folder) = self.find(name).await? else {
            return no("[TRYCREATE] No such folder");
        };
        if raw.is_empty() {
            return Ok(Reply::Bad("Empty message".into()));
        }
        let (tenant, mailbox) = self.ids();
        let shared = self.shared.clone();
        let filed = crate::inbox::file(
            &shared.pool,
            &shared.store,
            tenant,
            mailbox,
            folder.id,
            &raw,
            flags,
            date,
        )
        .await?;
        match filed {
            Some(uid) => ok(&format!("[APPENDUID {} {uid}] Appended", folder.validity)),
            None => no("[OVERQUOTA] Not enough storage for this message"),
        }
    }

    /// COPY, or MOVE when `mov`: each message is stored again in the target.
    /// A copy that cannot finish removes what it made.
    async fn copy(&mut self, uid: bool, set: &Set, name: &[u8], mov: bool) -> Result<Reply> {
        let Some(target) = self.find(name).await? else {
            return no("[TRYCREATE] No such folder");
        };
        let view = self.view.as_ref().expect("selected");
        let source = view.folder;
        if mov && target.id == source {
            return no("[CANNOT] The messages are already in this folder");
        }
        let picked: Vec<(i64, u8)> = resolve(view, set, uid)
            .into_iter()
            .map(|i| (view.uids[i] as i64, view.flags[i]))
            .collect();
        if picked.is_empty() {
            return ok("No messages");
        }
        let ids: Vec<i64> = picked.iter().map(|p| p.0).collect();
        let rows = self.rows(&ids).await?;
        let (tenant, mailbox) = self.ids();
        let shared = self.shared.clone();
        let (mut from, mut made) = (Vec::new(), Vec::new());
        let mut problem = None;
        for (u, flags) in &picked {
            // Removed meanwhile: its EXPUNGE comes with a later command.
            let Some(row) = rows.get(&(*u as u32)) else {
                continue;
            };
            let Some(raw) = self.raw(row).await else {
                problem = Some("[UNAVAILABLE] Some messages could not be read. Try again later");
                break;
            };
            match crate::inbox::file(
                &shared.pool,
                &shared.store,
                tenant,
                mailbox,
                target.id,
                &raw,
                *flags,
                Some(row.epoch),
            )
            .await?
            {
                Some(new) => {
                    from.push(*u);
                    made.push(new);
                }
                None => {
                    problem = Some("[OVERQUOTA] Not enough storage to copy these messages");
                    break;
                }
            }
        }
        if let Some(problem) = problem {
            self.discard(target.id, Some(&made), true).await?;
            return no(problem);
        }
        if from.is_empty() {
            return ok("No messages");
        }
        let code = format!(
            "[COPYUID {} {} {}]",
            target.validity,
            uid_list(&from),
            uid_list(&made)
        );
        if !mov {
            return ok(&format!("{code} Copied"));
        }
        let removed = self.discard(source, Some(&from), true).await?;
        self.write(format!("* OK {code} Moved\r\n").as_bytes())
            .await?;
        let view = self.view.as_mut().expect("selected");
        view.gone.extend(removed.iter().map(|u| *u as u32));
        self.refresh(true).await?;
        ok("Done")
    }

    async fn rows(&self, uids: &[i64]) -> Result<HashMap<u32, Row>> {
        let login = self.login.as_ref().expect("logged in");
        let mut out = HashMap::new();
        for chunk in uids.chunks(5000) {
            let mut tx = self.tx().await?;
            let found: Vec<RowRecord> = sqlx::query_as(
                "SELECT email_id,size_bytes,object_id,backend,checksum,
                to_char(coalesce(internal_date,received_at) AT TIME ZONE 'UTC','DD-Mon-YYYY HH24:MI:SS'),
                floor(extract(epoch FROM coalesce(internal_date,received_at)))::bigint
                FROM mail WHERE tenant_id=$1 AND mailbox_id=$2 AND email_id=ANY($3) AND state='ready'",
            )
            .bind(login.tenant)
            .bind(login.mailbox)
            .bind(chunk)
            .fetch_all(&mut *tx)
            .await?;
            tx.commit().await?;
            for (uid, size, object, backend, checksum, date, epoch) in found {
                out.insert(
                    uid as u32,
                    Row {
                        size,
                        object,
                        backend,
                        checksum,
                        date,
                        epoch,
                    },
                );
            }
        }
        Ok(out)
    }

    /// The stored message, checked against its digest.
    async fn raw(&self, row: &Row) -> Option<Vec<u8>> {
        let login = self.login.as_ref()?;
        if row.backend != self.shared.store.name() {
            return None;
        }
        let obj = Object {
            tenant: login.tenant,
            mailbox: login.mailbox,
            id: row.object,
        };
        let bytes = self.shared.store.get(&obj).await.ok()?;
        (Sha256::digest(&bytes)[..] == row.checksum[..]).then_some(bytes)
    }

    async fn search(&mut self, uid: bool, key: &Key) -> Result<Reply> {
        let (need_rows, need_raw) = search_needs(key);
        let view = self.view.as_ref().expect("selected");
        let all: Vec<i64> = view.uids.iter().map(|u| *u as i64).collect();
        let rows = if need_rows {
            self.rows(&all).await?
        } else {
            HashMap::new()
        };
        let view = self.view.as_ref().expect("selected");
        let (count, max_uid) = (
            view.uids.len() as u32,
            view.uids.last().copied().unwrap_or(0),
        );
        let mut found = Vec::new();
        for (i, (u, flags)) in view.uids.iter().zip(&view.flags).enumerate() {
            let row = rows.get(u);
            let raw = match (need_raw, row) {
                (true, Some(row)) => self.raw(row).await,
                _ => None,
            };
            let candidate = Candidate {
                seq: i as u32 + 1,
                count,
                uid: *u,
                max_uid,
                flags: *flags,
                row,
                raw: raw.as_deref(),
            };
            if eval(key, &candidate) {
                found.push(if uid { *u } else { i as u32 + 1 });
            }
        }
        let mut text = String::from("* SEARCH");
        for n in found {
            text += &format!(" {n}");
        }
        text += "\r\n";
        self.write(text.as_bytes()).await?;
        ok("Completed")
    }

    async fn fetch(&mut self, uid: bool, set: &Set, items: &[Item]) -> Result<Reply> {
        let view = self.view.as_ref().expect("selected");
        let indexes = resolve(view, set, uid);
        let mut uids: Vec<i64> = indexes.iter().map(|i| view.uids[*i] as i64).collect();
        // Reading a body marks the message seen, unless it was opened read-only.
        let marks = !view.read_only
            && items
                .iter()
                .any(|item| matches!(item, Item::Section { peek: false, .. }));
        let mut seen = BTreeSet::new();
        if marks {
            let unseen: Vec<i64> = indexes
                .iter()
                .filter(|i| view.flags[**i] & 1 == 0)
                .map(|i| view.uids[*i] as i64)
                .collect();
            seen = self
                .set_flags(&unseen, StoreMode::Add, 1)
                .await?
                .into_iter()
                .map(|(u, _)| u)
                .collect();
        }
        let need_raw = items.iter().any(|item| {
            matches!(
                item,
                Item::Envelope | Item::Body | Item::BodyStructure | Item::Section { .. }
            )
        });
        let need_rows = need_raw
            || items
                .iter()
                .any(|i| matches!(i, Item::InternalDate | Item::Size));
        let rows = if need_rows {
            self.rows(&uids).await?
        } else {
            HashMap::new()
        };
        let mut failed = false;
        for u in uids.drain(..) {
            let u = u as u32;
            let view = self.view.as_ref().expect("selected");
            let Ok(i) = view.uids.binary_search(&u) else {
                continue;
            };
            let flags = view.flags[i];
            let row = rows.get(&u);
            if need_rows && row.is_none() {
                // Removed meanwhile. Its EXPUNGE comes with a later command.
                continue;
            }
            let raw = match (need_raw, row) {
                (true, Some(row)) => match self.raw(row).await {
                    Some(raw) => Some(raw),
                    None => {
                        failed = true;
                        continue;
                    }
                },
                _ => None,
            };
            let mime = raw.as_deref().map(mime::parse);
            let mut out = format!("* {} FETCH (", i + 1).into_bytes();
            let mut first = true;
            let mut flags_sent = false;
            for item in items {
                if !first {
                    out.push(b' ');
                }
                first = false;
                match item {
                    Item::Uid => out.extend_from_slice(format!("UID {u}").as_bytes()),
                    Item::Flags => {
                        flags_sent = true;
                        out.extend_from_slice(format!("FLAGS {}", flag_list(flags)).as_bytes());
                    }
                    Item::InternalDate => {
                        let date = &row.expect("row").date;
                        out.extend_from_slice(format!("INTERNALDATE \"{date} +0000\"").as_bytes());
                    }
                    Item::Size => out.extend_from_slice(
                        format!("RFC822.SIZE {}", row.expect("row").size).as_bytes(),
                    ),
                    Item::Envelope => {
                        out.extend_from_slice(b"ENVELOPE ");
                        mime::envelope(mime::header(raw.as_deref().expect("raw")), &mut out);
                    }
                    Item::Body => {
                        out.extend_from_slice(b"BODY ");
                        mime.as_ref().expect("raw").body_structure(&mut out, false);
                    }
                    Item::BodyStructure => {
                        out.extend_from_slice(b"BODYSTRUCTURE ");
                        mime.as_ref().expect("raw").body_structure(&mut out, true);
                    }
                    Item::Section {
                        name,
                        section,
                        partial,
                        ..
                    } => {
                        let data = mime
                            .as_ref()
                            .expect("raw")
                            .section(section)
                            .unwrap_or_default();
                        if *name == "BODY" {
                            out.extend_from_slice(format!("BODY[{}]", section.label()).as_bytes());
                        } else {
                            out.extend_from_slice(name.as_bytes());
                        }
                        let data = match partial {
                            Some((start, len)) => {
                                out.extend_from_slice(format!("<{start}>").as_bytes());
                                let start = (*start as usize).min(data.len());
                                let end = start.saturating_add(*len as usize).min(data.len());
                                &data[start..end]
                            }
                            None => &data[..],
                        };
                        out.push(b' ');
                        proto::literal(&mut out, data);
                    }
                }
            }
            if seen.contains(&u) && !flags_sent {
                out.extend_from_slice(format!(" FLAGS {}", flag_list(flags)).as_bytes());
            }
            out.extend_from_slice(b")\r\n");
            self.write(&out).await?;
        }
        if failed {
            return no("[UNAVAILABLE] Some messages could not be read. Try again later");
        }
        ok("Completed")
    }

    /// Waits for DONE while reporting changes. None ends the connection.
    async fn idle(
        &mut self,
        reader: &mut BufReader<tokio::io::ReadHalf<S>>,
        _tag: &str,
    ) -> Result<Option<Reply>> {
        self.send(b"+ Idling\r\n").await?;
        let started = Instant::now();
        let mut pending = self.view.is_some();
        loop {
            if pending && self.view.is_some() {
                self.refresh(true).await?;
            }
            self.out.flush().await?;
            pending = false;
            let notice = async {
                match &mut self.changes {
                    Some(rx) => Some(rx.recv().await),
                    None => std::future::pending().await,
                }
            };
            let mailbox = self.login.as_ref().map(|l| l.mailbox);
            tokio::select! {
                read = reader.fill_buf() => {
                    if read?.is_empty() {
                        return Ok(None);
                    }
                    break;
                }
                got = notice => {
                    pending = match got {
                        Some(Ok(id)) => Some(id) == mailbox || id.is_nil(),
                        Some(Err(broadcast::error::RecvError::Lagged(_))) => true,
                        _ => false,
                    };
                }
                _ = tokio::time::sleep(RECHECK) => {
                    if started.elapsed() > INACTIVE {
                        self.send(b"* BYE Autologout after inactivity\r\n").await?;
                        return Ok(None);
                    }
                    if !self.allowed().await? {
                        self.send(b"* BYE Access to this mailbox has ended\r\n").await?;
                        return Ok(None);
                    }
                }
            }
        }
        let mut line = Vec::new();
        let mut limited = tokio::io::AsyncReadExt::take(&mut *reader, 1024);
        let read = tokio::time::timeout(
            Duration::from_secs(30),
            limited.read_until(b'\n', &mut line),
        )
        .await;
        if !matches!(read, Ok(Ok(n)) if n > 0) {
            return Ok(None);
        }
        let line = String::from_utf8_lossy(&line);
        if line.trim().eq_ignore_ascii_case("DONE") {
            Ok(Some(Reply::Ok("IDLE terminated".into())))
        } else {
            Ok(Some(Reply::Bad("Expected DONE".into())))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(uids: &[u32]) -> View {
        View {
            folder: None,
            read_only: false,
            uids: uids.to_vec(),
            flags: vec![0; uids.len()],
            modseq: 0,
            gone: BTreeSet::new(),
        }
    }

    #[test]
    fn resolves_sets() {
        let v = view(&[3, 5, 9, 12]);
        assert_eq!(resolve(&v, &vec![(1, STAR)], false), vec![0, 1, 2, 3]);
        assert_eq!(resolve(&v, &vec![(5, 10)], true), vec![1, 2]);
        // n:* includes the last message even when n is past it.
        assert_eq!(resolve(&v, &vec![(40, STAR)], true), vec![3]);
        assert_eq!(resolve(&v, &vec![(2, 2), (1, 2)], false), vec![0, 1]);
        assert_eq!(resolve(&v, &vec![(7, 9)], false), Vec::<usize>::new());
        assert!(resolve(&view(&[]), &vec![(1, STAR)], true).is_empty());
        assert!(in_set(&vec![(4, STAR)], 12, 12));
        assert!(!in_set(&vec![(4, 6)], 7, 12));
    }

    #[test]
    fn evaluates_searches() {
        let raw = b"From: Bob <bob@two.test>\r\nSubject: =?utf-8?q?Caf=C3=A9?= menu\r\nDate: Tue, 3 Feb 2026 10:00:00 +0000\r\n\r\nLunch at noon\r\n";
        let row = Row {
            size: raw.len() as i64,
            object: Uuid::nil(),
            backend: "local".into(),
            checksum: vec![],
            date: String::new(),
            epoch: proto::days(2026, 2, 4) * 86400 + 5,
        };
        let m = Candidate {
            seq: 1,
            count: 1,
            uid: 7,
            max_uid: 7,
            flags: 1,
            row: Some(&row),
            raw: Some(raw),
        };
        let check = |line: &str| {
            let Ok((_, Command::Search(_, key))) = proto::parse_line(&format!("a SEARCH {line}"))
            else {
                panic!("{line}")
            };
            eval(&key, &m)
        };
        assert!(check("FROM bob SUBJECT \"café\" SEEN"));
        assert!(check("FROM \"Bob\" BODY noon UID 7"));
        assert!(!check("UNSEEN"));
        assert!(check("ON 4-Feb-2026 SENTON 3-Feb-2026 SINCE 1-Jan-2026"));
        assert!(check("OR TO nobody NOT TEXT dinner"));
        assert!(!check("HEADER X-Missing \"\""));
        assert!(check("LARGER 10 SMALLER 1000"));
        assert_eq!(
            parse_token(
                "fm_00000000-0000-0000-0000-000000000000_"
                    .to_string()
                    .as_str()
            ),
            None
        );
    }
}
