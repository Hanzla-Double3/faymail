//! IMAP4rev1 command reading and parsing, and response encoding. Only the
//! commands FayMail answers are parsed. Anything else is a syntax error.
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Largest command, literals included, except a message sent with APPEND.
pub const MAX_COMMAND: usize = 64 * 1024;
/// Largest message a mail app may upload with APPEND.
pub const MAX_APPEND: usize = 25 * 1024 * 1024;
/// RFC 7888 LITERAL-: a client may send this much without waiting.
const MAX_NONSYNC: usize = 4096;

pub enum Read {
    Command(Vec<u8>),
    /// The client asked to send a larger literal than allowed. It waits for
    /// an answer, so the command can be refused with its tag.
    TooBig(Vec<u8>),
    Closed,
}

/// Reads one command, answering synchronizing literals with a continuation.
/// The result keeps literals in wire form, which the parser understands.
pub async fn read_command<R, W>(reader: &mut R, writer: &mut W) -> std::io::Result<Read>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = Vec::new();
    loop {
        let start = buf.len();
        // An upload may carry one large message; anything else stays small.
        let cap = if is_append(&buf) {
            MAX_APPEND + MAX_COMMAND
        } else {
            MAX_COMMAND
        };
        let limit = (cap + 2).saturating_sub(start) as u64;
        let n = reader.take(limit).read_until(b'\n', &mut buf).await?;
        if n == 0 {
            return Ok(Read::Closed);
        }
        if !buf.ends_with(b"\n") {
            return Err(std::io::Error::other("command too long"));
        }
        let line = &buf[start..];
        let cap = if is_append(&buf) {
            MAX_APPEND + MAX_COMMAND
        } else {
            MAX_COMMAND
        };
        let Some((size, sync)) = literal_marker(line) else {
            // Only this line's ending: a literal may itself end in CRLF.
            buf.pop();
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            return Ok(Read::Command(buf));
        };
        if (!sync && size > MAX_NONSYNC) || buf.len() + size > cap {
            if sync {
                return Ok(Read::TooBig(buf));
            }
            return Err(std::io::Error::other("literal too long"));
        }
        if sync {
            writer.write_all(b"+ Ready\r\n").await?;
            writer.flush().await?;
        }
        let at = buf.len();
        buf.resize(at + size, 0);
        reader.read_exact(&mut buf[at..]).await?;
    }
}

/// Whether a command's first line is an APPEND: `tag APPEND ...`.
fn is_append(buf: &[u8]) -> bool {
    let mut words = buf.splitn(3, |b| *b == b' ');
    words.next();
    words
        .next()
        .is_some_and(|w| w.eq_ignore_ascii_case(b"APPEND"))
}

/// `{n}` or `{n+}` at the end of a line.
fn literal_marker(line: &[u8]) -> Option<(usize, bool)> {
    let line = line.strip_suffix(b"\n")?;
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let inner = line.strip_suffix(b"}")?;
    let open = inner.iter().rposition(|b| *b == b'{')?;
    let mut digits = &inner[open + 1..];
    let sync = match digits.strip_suffix(b"+") {
        Some(d) => {
            digits = d;
            false
        }
        None => true,
    };
    if digits.is_empty() || digits.len() > 9 || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some((std::str::from_utf8(digits).ok()?.parse().ok()?, sync))
}

pub type Set = Vec<(u32, u32)>;
/// `*` in a sequence set. Resolved against the mailbox when used.
pub const STAR: u32 = u32::MAX;

#[derive(Debug, Clone, PartialEq)]
pub enum Spec {
    All,
    Header,
    Fields(Vec<String>, bool),
    Text,
    Mime,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Section {
    pub path: Vec<u32>,
    pub spec: Spec,
}

impl Section {
    /// The section as echoed in a response.
    pub fn label(&self) -> String {
        let mut out: Vec<String> = self.path.iter().map(u32::to_string).collect();
        match &self.spec {
            Spec::All => (),
            Spec::Header => out.push("HEADER".into()),
            Spec::Text => out.push("TEXT".into()),
            Spec::Mime => out.push("MIME".into()),
            Spec::Fields(names, not) => out.push(format!(
                "HEADER.FIELDS{} ({})",
                if *not { ".NOT" } else { "" },
                names.join(" ")
            )),
        }
        out.join(".")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Uid,
    Flags,
    InternalDate,
    Size,
    Envelope,
    Body,
    BodyStructure,
    Section {
        /// The name used in the response, such as `BODY` or `RFC822.HEADER`.
        name: &'static str,
        section: Section,
        partial: Option<(u32, u32)>,
        peek: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Key {
    All,
    Seq(Set),
    Uid(Set),
    /// Messages that have (or lack) a flag bit.
    Flag(u8, bool),
    Never,
    Before(i64),
    On(i64),
    Since(i64),
    SentBefore(i64),
    SentOn(i64),
    SentSince(i64),
    Larger(u32),
    Smaller(u32),
    Header(String, String),
    Body(String),
    Text(String),
    Not(Box<Key>),
    Or(Box<Key>, Box<Key>),
    And(Vec<Key>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StoreMode {
    Replace,
    Add,
    Remove,
}

#[derive(Debug, PartialEq)]
pub enum Command {
    Capability,
    Noop,
    Logout,
    Id,
    Enable,
    StartTls,
    Login(Vec<u8>, Vec<u8>),
    Authenticate(String, Option<Vec<u8>>),
    Select(Vec<u8>, bool),
    Create(Vec<u8>),
    Delete(Vec<u8>),
    Rename(Vec<u8>, Vec<u8>),
    Subscribe(Vec<u8>, bool),
    List(Vec<u8>, Vec<u8>, bool),
    Status(Vec<u8>, Vec<String>),
    /// Folder, flags, date as seconds since 1970, and the message.
    Append(Vec<u8>, u8, Option<i64>, Vec<u8>),
    Namespace,
    Idle,
    Check,
    Close,
    Unselect,
    Expunge(Option<Set>),
    Search(bool, Key),
    Fetch(bool, Set, Vec<Item>),
    Store(bool, Set, StoreMode, bool, u8),
    /// UID, the messages, the target folder, and whether to move them.
    Copy(bool, Set, Vec<u8>, bool),
}

pub struct Error(pub &'static str);
type R<T> = Result<T, Error>;
const SYNTAX: Error = Error("Syntax error");

pub struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

const MONTHS: [&str; 12] = [
    "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
];

/// Days since 1970-01-01 for a civil date.
pub fn days(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn flag_bit(name: &str) -> Option<u8> {
    Some(match name.to_ascii_uppercase().as_str() {
        "\\SEEN" => 1,
        "\\ANSWERED" => 2,
        "\\FLAGGED" => 4,
        "\\DELETED" => 8,
        "\\DRAFT" => 16,
        _ => return None,
    })
}

pub const FLAG_NAMES: [&str; 5] = ["\\Seen", "\\Answered", "\\Flagged", "\\Deleted", "\\Draft"];

pub fn flag_list(bits: u8) -> String {
    let names: Vec<&str> = FLAG_NAMES
        .iter()
        .enumerate()
        .filter(|(i, _)| bits & (1 << i) != 0)
        .map(|(_, n)| *n)
        .collect();
    format!("({})", names.join(" "))
}

impl<'a> Parser<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Self { b, i: 0 }
    }
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }
    fn eat(&mut self, c: u8) -> bool {
        if self.peek() == Some(c) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn expect(&mut self, c: u8) -> R<()> {
        if self.eat(c) { Ok(()) } else { Err(SYNTAX) }
    }
    fn sp(&mut self) -> R<()> {
        self.expect(b' ')
    }
    pub fn space(&mut self) -> R<()> {
        self.sp()
    }
    pub fn done(&self) -> bool {
        self.i >= self.b.len()
    }
    fn end(&self) -> R<()> {
        if self.done() { Ok(()) } else { Err(SYNTAX) }
    }
    /// Characters allowed in an atom, plus `]` when `bracket` is set.
    fn atom_char(c: u8, bracket: bool) -> bool {
        c > 0x20 && c < 0x7f && !b"(){%*\"\\".contains(&c) && (bracket || c != b']')
    }
    fn take(&mut self, pred: impl Fn(u8) -> bool) -> &'a [u8] {
        let start = self.i;
        while self.peek().is_some_and(&pred) {
            self.i += 1;
        }
        &self.b[start..self.i]
    }
    pub fn tag(&mut self) -> R<String> {
        let t = self.take(|c| Self::atom_char(c, true) && c != b'+');
        if t.is_empty() {
            return Err(SYNTAX);
        }
        Ok(String::from_utf8_lossy(t).into_owned())
    }
    fn atom(&mut self) -> R<String> {
        let t = self.take(|c| Self::atom_char(c, false));
        if t.is_empty() {
            return Err(SYNTAX);
        }
        Ok(String::from_utf8_lossy(t).into_owned())
    }
    fn word(&mut self) -> R<String> {
        Ok(self.atom()?.to_ascii_uppercase())
    }
    fn number(&mut self) -> R<u32> {
        let t = self.take(|c| c.is_ascii_digit());
        std::str::from_utf8(t)
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or(SYNTAX)
    }
    fn literal(&mut self) -> R<Vec<u8>> {
        self.expect(b'{')?;
        let n = self.number()? as usize;
        self.eat(b'+');
        self.expect(b'}')?;
        self.eat(b'\r');
        self.expect(b'\n')?;
        let end = self
            .i
            .checked_add(n)
            .filter(|e| *e <= self.b.len())
            .ok_or(SYNTAX)?;
        let value = self.b[self.i..end].to_vec();
        self.i = end;
        Ok(value)
    }
    fn quoted(&mut self) -> R<Vec<u8>> {
        self.expect(b'"')?;
        let mut out = Vec::new();
        loop {
            match self.peek().ok_or(SYNTAX)? {
                b'"' => {
                    self.i += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.i += 1;
                    out.push(self.peek().ok_or(SYNTAX)?);
                    self.i += 1;
                }
                b'\r' | b'\n' => return Err(SYNTAX),
                c => {
                    out.push(c);
                    self.i += 1;
                }
            }
        }
    }
    fn string(&mut self) -> R<Vec<u8>> {
        match self.peek() {
            Some(b'"') => self.quoted(),
            Some(b'{') => self.literal(),
            _ => Err(SYNTAX),
        }
    }
    fn astring(&mut self) -> R<Vec<u8>> {
        match self.peek() {
            Some(b'"' | b'{') => self.string(),
            _ => {
                let t = self.take(|c| Self::atom_char(c, true));
                if t.is_empty() {
                    return Err(SYNTAX);
                }
                Ok(t.to_vec())
            }
        }
    }
    /// A mailbox pattern for LIST, which also allows `%` and `*`.
    fn pattern(&mut self) -> R<Vec<u8>> {
        match self.peek() {
            Some(b'"' | b'{') => self.string(),
            _ => {
                let t = self.take(|c| Self::atom_char(c, true) || c == b'%' || c == b'*');
                if t.is_empty() {
                    return Err(SYNTAX);
                }
                Ok(t.to_vec())
            }
        }
    }
    fn text(&mut self) -> R<String> {
        Ok(String::from_utf8_lossy(&self.astring()?).into_owned())
    }
    fn seq_number(&mut self) -> R<u32> {
        if self.eat(b'*') {
            return Ok(STAR);
        }
        match self.number()? {
            0 => Err(SYNTAX),
            n => Ok(n),
        }
    }
    fn set(&mut self) -> R<Set> {
        let mut out = Vec::new();
        loop {
            let a = self.seq_number()?;
            let b = if self.eat(b':') {
                self.seq_number()?
            } else {
                a
            };
            out.push((a, b));
            if !self.eat(b',') {
                return Ok(out);
            }
        }
    }
    fn date(&mut self) -> R<i64> {
        let raw = if self.peek() == Some(b'"') {
            self.quoted()?
        } else {
            self.take(|c| c.is_ascii_alphanumeric() || c == b'-')
                .to_vec()
        };
        let text = String::from_utf8(raw).map_err(|_| SYNTAX)?;
        let mut parts = text.split('-');
        let day: u32 = parts.next().and_then(|d| d.parse().ok()).ok_or(SYNTAX)?;
        let month = parts.next().ok_or(SYNTAX)?.to_ascii_uppercase();
        let month = MONTHS.iter().position(|m| *m == month).ok_or(SYNTAX)? as u32 + 1;
        let year: i64 = parts.next().and_then(|y| y.parse().ok()).ok_or(SYNTAX)?;
        if parts.next().is_some() || !(1..=31).contains(&day) || !(1..=9999).contains(&year) {
            return Err(SYNTAX);
        }
        Ok(days(year, month, day))
    }
    /// `"dd-Mon-yyyy hh:mm:ss +zzzz"`, as seconds since 1970.
    fn date_time(&mut self) -> R<i64> {
        let raw = self.quoted()?;
        let text = std::str::from_utf8(&raw).map_err(|_| SYNTAX)?.trim_start();
        let (date, rest) = text.split_once(' ').ok_or(SYNTAX)?;
        let (time, zone) = rest.split_once(' ').ok_or(SYNTAX)?;
        let mut d = date.split('-');
        let day: u32 = d.next().and_then(|v| v.parse().ok()).ok_or(SYNTAX)?;
        let month = d.next().ok_or(SYNTAX)?.to_ascii_uppercase();
        let month = MONTHS.iter().position(|m| *m == month).ok_or(SYNTAX)? as u32 + 1;
        let year: i64 = d.next().and_then(|v| v.parse().ok()).ok_or(SYNTAX)?;
        let t: Vec<i64> = time
            .split(':')
            .map(|v| v.parse().map_err(|_| SYNTAX))
            .collect::<R<_>>()?;
        let zone = zone.as_bytes();
        if d.next().is_some()
            || t.len() != 3
            || !(1..=31).contains(&day)
            || !(1..=9999).contains(&year)
            || t[0] > 23
            || t[1] > 59
            || t[2] > 60
            || zone.len() != 5
            || !matches!(zone[0], b'+' | b'-')
            || !zone[1..].iter().all(u8::is_ascii_digit)
        {
            return Err(SYNTAX);
        }
        let hours = ((zone[1] - b'0') * 10 + zone[2] - b'0') as i64;
        let minutes = ((zone[3] - b'0') * 10 + zone[4] - b'0') as i64;
        let offset = (hours * 60 + minutes) * 60 * if zone[0] == b'-' { -1 } else { 1 };
        Ok(days(year, month, day) * 86400 + t[0] * 3600 + t[1] * 60 + t[2] - offset)
    }
    fn flags(&mut self) -> R<u8> {
        let mut bits = 0;
        let parens = self.eat(b'(');
        loop {
            if parens && self.eat(b')') {
                return Ok(bits);
            }
            let backslash = self.eat(b'\\');
            let name = self.atom()?;
            if backslash {
                // \Recent cannot be stored. Unknown system flags are ignored.
                bits |= flag_bit(&format!("\\{name}")).unwrap_or(0);
            }
            if !parens {
                if self.eat(b' ') {
                    continue;
                }
                return Ok(bits);
            }
            if !self.eat(b' ') {
                self.expect(b')')?;
                return Ok(bits);
            }
        }
    }

    fn section(&mut self) -> R<Section> {
        self.expect(b'[')?;
        let mut path = Vec::new();
        let mut spec = Spec::All;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            let n = self.number()?;
            if n == 0 {
                return Err(SYNTAX);
            }
            path.push(n);
            if !self.eat(b'.') {
                break;
            }
        }
        if self.peek() != Some(b']') {
            let word = self
                .take(|c| c.is_ascii_alphabetic() || c == b'.')
                .to_ascii_uppercase();
            spec = match &word[..] {
                b"HEADER" => Spec::Header,
                b"TEXT" => Spec::Text,
                b"MIME" if !path.is_empty() => Spec::Mime,
                b"HEADER.FIELDS" | b"HEADER.FIELDS.NOT" => {
                    self.sp()?;
                    self.expect(b'(')?;
                    let mut names = Vec::new();
                    loop {
                        names.push(self.text()?.to_ascii_uppercase());
                        if !self.eat(b' ') {
                            break;
                        }
                    }
                    self.expect(b')')?;
                    Spec::Fields(names, word.ends_with(b".NOT"))
                }
                _ => return Err(SYNTAX),
            };
        }
        self.expect(b']')?;
        Ok(Section { path, spec })
    }

    fn fetch_item(&mut self, out: &mut Vec<Item>) -> R<()> {
        let word = self
            .take(|c| c.is_ascii_alphanumeric() || c == b'.')
            .to_ascii_uppercase();
        let section = |spec| Section { path: vec![], spec };
        match &word[..] {
            b"ALL" | b"FAST" | b"FULL" => {
                out.extend([Item::Flags, Item::InternalDate, Item::Size]);
                if word != b"FAST" {
                    out.push(Item::Envelope);
                }
                if word == b"FULL" {
                    out.push(Item::Body);
                }
            }
            b"UID" => out.push(Item::Uid),
            b"FLAGS" => out.push(Item::Flags),
            b"INTERNALDATE" => out.push(Item::InternalDate),
            b"RFC822.SIZE" => out.push(Item::Size),
            b"ENVELOPE" => out.push(Item::Envelope),
            b"BODYSTRUCTURE" => out.push(Item::BodyStructure),
            b"RFC822" => out.push(Item::Section {
                name: "RFC822",
                section: section(Spec::All),
                partial: None,
                peek: false,
            }),
            b"RFC822.HEADER" => out.push(Item::Section {
                name: "RFC822.HEADER",
                section: section(Spec::Header),
                partial: None,
                peek: true,
            }),
            b"RFC822.TEXT" => out.push(Item::Section {
                name: "RFC822.TEXT",
                section: section(Spec::Text),
                partial: None,
                peek: false,
            }),
            b"BODY" if self.peek() != Some(b'[') => out.push(Item::Body),
            b"BODY" | b"BODY.PEEK" => {
                let section = self.section()?;
                let partial = if self.eat(b'<') {
                    let start = self.number()?;
                    self.expect(b'.')?;
                    let len = self.number()?;
                    if len == 0 {
                        return Err(SYNTAX);
                    }
                    self.expect(b'>')?;
                    Some((start, len))
                } else {
                    None
                };
                out.push(Item::Section {
                    name: "BODY",
                    section,
                    partial,
                    peek: word == b"BODY.PEEK",
                });
            }
            _ => return Err(SYNTAX),
        }
        Ok(())
    }

    fn fetch_items(&mut self) -> R<Vec<Item>> {
        let mut out = Vec::new();
        if self.eat(b'(') {
            loop {
                self.fetch_item(&mut out)?;
                if self.eat(b')') {
                    break;
                }
                self.sp()?;
            }
        } else {
            self.fetch_item(&mut out)?;
        }
        Ok(out)
    }

    fn search_key(&mut self, depth: u8) -> R<Key> {
        if depth > 16 {
            return Err(SYNTAX);
        }
        if self.eat(b'(') {
            let mut keys = Vec::new();
            loop {
                keys.push(self.search_key(depth + 1)?);
                if self.eat(b')') {
                    return Ok(Key::And(keys));
                }
                self.sp()?;
            }
        }
        if self.peek().is_some_and(|c| c.is_ascii_digit() || c == b'*') {
            return Ok(Key::Seq(self.set()?));
        }
        let word = self.word()?;
        let flag = |bit, set| Ok(Key::Flag(bit, set));
        let header = |p: &mut Self, name: &str| -> R<Key> {
            p.sp()?;
            Ok(Key::Header(name.into(), p.text()?))
        };
        macro_rules! arg {
            ($variant:ident, $parse:ident) => {{
                self.sp()?;
                Ok(Key::$variant(self.$parse()?))
            }};
        }
        match word.as_str() {
            "ALL" => Ok(Key::All),
            "SEEN" => flag(1, true),
            "UNSEEN" => flag(1, false),
            "ANSWERED" => flag(2, true),
            "UNANSWERED" => flag(2, false),
            "FLAGGED" => flag(4, true),
            "UNFLAGGED" => flag(4, false),
            "DELETED" => flag(8, true),
            "UNDELETED" => flag(8, false),
            "DRAFT" => flag(16, true),
            "UNDRAFT" => flag(16, false),
            // FayMail reports no message as recent.
            "NEW" | "RECENT" => Ok(Key::Never),
            "OLD" => Ok(Key::All),
            "KEYWORD" => {
                self.sp()?;
                self.atom()?;
                Ok(Key::Never)
            }
            "UNKEYWORD" => {
                self.sp()?;
                self.atom()?;
                Ok(Key::All)
            }
            "BEFORE" => arg!(Before, date),
            "ON" => arg!(On, date),
            "SINCE" => arg!(Since, date),
            "SENTBEFORE" => arg!(SentBefore, date),
            "SENTON" => arg!(SentOn, date),
            "SENTSINCE" => arg!(SentSince, date),
            "LARGER" => arg!(Larger, number),
            "SMALLER" => arg!(Smaller, number),
            "UID" => arg!(Uid, set),
            "BODY" => arg!(Body, text),
            "TEXT" => arg!(Text, text),
            "FROM" | "TO" | "CC" | "BCC" | "SUBJECT" => header(self, &word),
            "HEADER" => {
                self.sp()?;
                let name = self.text()?.to_ascii_uppercase();
                header(self, &name)
            }
            "NOT" => {
                self.sp()?;
                Ok(Key::Not(Box::new(self.search_key(depth + 1)?)))
            }
            "OR" => {
                self.sp()?;
                let a = self.search_key(depth + 1)?;
                self.sp()?;
                let b = self.search_key(depth + 1)?;
                Ok(Key::Or(Box::new(a), Box::new(b)))
            }
            _ => Err(SYNTAX),
        }
    }

    /// Parses everything after the tag.
    pub fn command(&mut self) -> R<Command> {
        let word = self.word()?;
        let cmd = match word.as_str() {
            "CAPABILITY" => Command::Capability,
            "NOOP" => Command::Noop,
            "LOGOUT" => Command::Logout,
            "STARTTLS" => Command::StartTls,
            "NAMESPACE" => Command::Namespace,
            "IDLE" => Command::Idle,
            "CHECK" => Command::Check,
            "CLOSE" => Command::Close,
            "UNSELECT" => Command::Unselect,
            "ID" => {
                // A parameter list or NIL. FayMail ignores it.
                self.i = self.b.len();
                Command::Id
            }
            "ENABLE" => {
                self.i = self.b.len();
                Command::Enable
            }
            "LOGIN" => {
                self.sp()?;
                let user = self.astring()?;
                self.sp()?;
                Command::Login(user, self.astring()?)
            }
            "AUTHENTICATE" => {
                self.sp()?;
                let mech = self.word()?;
                let initial = if self.eat(b' ') {
                    Some(self.take(|c| c > 0x20 && c < 0x7f).to_vec())
                } else {
                    None
                };
                Command::Authenticate(mech, initial)
            }
            "SELECT" | "EXAMINE" => {
                self.sp()?;
                Command::Select(self.astring()?, word == "EXAMINE")
            }
            "CREATE" => {
                self.sp()?;
                Command::Create(self.astring()?)
            }
            "DELETE" => {
                self.sp()?;
                Command::Delete(self.astring()?)
            }
            "RENAME" => {
                self.sp()?;
                let from = self.astring()?;
                self.sp()?;
                Command::Rename(from, self.astring()?)
            }
            "SUBSCRIBE" | "UNSUBSCRIBE" => {
                self.sp()?;
                Command::Subscribe(self.astring()?, word == "SUBSCRIBE")
            }
            "LIST" | "LSUB" => {
                self.sp()?;
                let reference = self.pattern()?;
                self.sp()?;
                Command::List(reference, self.pattern()?, word == "LSUB")
            }
            "STATUS" => {
                self.sp()?;
                let name = self.astring()?;
                self.sp()?;
                self.expect(b'(')?;
                let mut items = Vec::new();
                loop {
                    items.push(self.word()?);
                    if self.eat(b')') {
                        break;
                    }
                    self.sp()?;
                }
                Command::Status(name, items)
            }
            "APPEND" => {
                self.sp()?;
                let name = self.astring()?;
                self.sp()?;
                let flags = if self.peek() == Some(b'(') {
                    let bits = self.flags()?;
                    self.sp()?;
                    bits
                } else {
                    0
                };
                let date = if self.peek() == Some(b'"') {
                    let date = self.date_time()?;
                    self.sp()?;
                    Some(date)
                } else {
                    None
                };
                Command::Append(name, flags, date, self.literal()?)
            }
            "EXPUNGE" => Command::Expunge(None),
            "SEARCH" => self.search(false)?,
            "FETCH" => self.fetch(false)?,
            "STORE" => self.store(false)?,
            "COPY" | "MOVE" => {
                self.sp()?;
                let set = self.set()?;
                self.sp()?;
                Command::Copy(false, set, self.astring()?, word == "MOVE")
            }
            "UID" => {
                self.sp()?;
                let sub = self.word()?;
                match sub.as_str() {
                    "SEARCH" => self.search(true)?,
                    "FETCH" => self.fetch(true)?,
                    "STORE" => self.store(true)?,
                    "COPY" | "MOVE" => {
                        self.sp()?;
                        let set = self.set()?;
                        self.sp()?;
                        Command::Copy(true, set, self.astring()?, sub == "MOVE")
                    }
                    "EXPUNGE" => {
                        self.sp()?;
                        Command::Expunge(Some(self.set()?))
                    }
                    _ => return Err(SYNTAX),
                }
            }
            _ => return Err(Error("Unknown command")),
        };
        self.end()?;
        Ok(cmd)
    }

    fn search(&mut self, uid: bool) -> R<Command> {
        self.sp()?;
        let save = self.i;
        if self.word().ok().as_deref() == Some("CHARSET") {
            self.sp()?;
            let charset = self.text()?.to_ascii_uppercase();
            if !matches!(charset.as_str(), "UTF-8" | "US-ASCII") {
                return Err(Error("BADCHARSET"));
            }
            self.sp()?;
        } else {
            self.i = save;
        }
        let mut keys = vec![self.search_key(0)?];
        while self.eat(b' ') {
            keys.push(self.search_key(0)?);
        }
        Ok(Command::Search(uid, Key::And(keys)))
    }

    fn fetch(&mut self, uid: bool) -> R<Command> {
        self.sp()?;
        let set = self.set()?;
        self.sp()?;
        let mut items = self.fetch_items()?;
        if uid && !items.contains(&Item::Uid) {
            items.insert(0, Item::Uid);
        }
        Ok(Command::Fetch(uid, set, items))
    }

    fn store(&mut self, uid: bool) -> R<Command> {
        self.sp()?;
        let set = self.set()?;
        self.sp()?;
        let word = self.word()?;
        let (mode, silent) = match word.as_str() {
            "FLAGS" => (StoreMode::Replace, false),
            "FLAGS.SILENT" => (StoreMode::Replace, true),
            "+FLAGS" => (StoreMode::Add, false),
            "+FLAGS.SILENT" => (StoreMode::Add, true),
            "-FLAGS" => (StoreMode::Remove, false),
            "-FLAGS.SILENT" => (StoreMode::Remove, true),
            _ => return Err(SYNTAX),
        };
        self.sp()?;
        Ok(Command::Store(uid, set, mode, silent, self.flags()?))
    }
}

/// An IMAP string: quoted when safe, otherwise a literal.
pub fn string(out: &mut Vec<u8>, value: &[u8]) {
    let quotable =
        value.len() < 1024 && value.iter().all(|b| *b >= 0x20 && *b < 0x7f || *b == b'\t');
    if quotable {
        out.push(b'"');
        for b in value {
            if *b == b'"' || *b == b'\\' {
                out.push(b'\\');
            }
            out.push(*b);
        }
        out.push(b'"');
    } else {
        literal(out, value);
    }
}

pub fn literal(out: &mut Vec<u8>, value: &[u8]) {
    out.extend_from_slice(format!("{{{}}}\r\n", value.len()).as_bytes());
    out.extend_from_slice(value);
}

pub fn nstring(out: &mut Vec<u8>, value: Option<&[u8]>) {
    match value {
        Some(v) => string(out, v),
        None => out.extend_from_slice(b"NIL"),
    }
}

/// Matches an IMAP LIST pattern. `*` crosses hierarchy levels and `%` does not.
pub fn matches(pattern: &[u8], name: &[u8]) -> bool {
    match pattern.split_first() {
        None => name.is_empty(),
        Some((b'*', rest)) => (0..=name.len()).any(|i| matches(rest, &name[i..])),
        Some((b'%', rest)) => (0..=name.len())
            .take_while(|i| !name[..*i].contains(&b'/'))
            .any(|i| matches(rest, &name[i..])),
        Some((c, rest)) => name
            .split_first()
            .is_some_and(|(n, tail)| n.eq_ignore_ascii_case(c) && matches(rest, tail)),
    }
}

/// A tag and command from one line.
#[cfg(test)]
pub fn parse_line(line: &str) -> Result<(String, Command), &'static str> {
    let mut p = Parser::new(line.as_bytes());
    let tag = p.tag().map_err(|e| e.0)?;
    p.sp().map_err(|e| e.0)?;
    Ok((tag, p.command().map_err(|e| e.0)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use parse_line as parse;

    #[test]
    fn parses_common_client_commands() {
        let (tag, cmd) = parse("a1 LOGIN \"al\\\"ice\" {6}\r\nsecret").unwrap();
        assert_eq!(tag, "a1");
        assert_eq!(cmd, Command::Login(b"al\"ice".to_vec(), b"secret".to_vec()));
        let (_, cmd) = parse(
            "7 UID FETCH 1:* (UID RFC822.SIZE FLAGS BODY.PEEK[HEADER.FIELDS (From Subject)]<0.100>)",
        )
        .unwrap();
        let Command::Fetch(true, set, items) = cmd else {
            panic!()
        };
        assert_eq!(set, vec![(1, STAR)]);
        assert_eq!(items.len(), 4);
        let Item::Section {
            section,
            partial,
            peek,
            ..
        } = &items[3]
        else {
            panic!()
        };
        assert!(*peek);
        assert_eq!(*partial, Some((0, 100)));
        assert_eq!(section.label(), "HEADER.FIELDS (FROM SUBJECT)");
        let (_, cmd) = parse("x FETCH 2,4:6 (BODY[1.2.MIME] BODY[2.TEXT] FAST)").unwrap();
        let Command::Fetch(false, set, items) = cmd else {
            panic!()
        };
        assert_eq!(set, vec![(2, 2), (4, 6)]);
        assert_eq!(items.len(), 5);
        assert!(parse("x FETCH 1 BODY[0]").is_err());
        assert!(parse("x FETCH 0 FLAGS").is_err());
        let (_, cmd) = parse("s UID STORE 3 +FLAGS.SILENT (\\Seen \\Deleted $Junk)").unwrap();
        assert_eq!(
            cmd,
            Command::Store(true, vec![(3, 3)], StoreMode::Add, true, 9)
        );
        let (_, cmd) = parse("s STORE 1 FLAGS \\Flagged").unwrap();
        assert_eq!(
            cmd,
            Command::Store(false, vec![(1, 1)], StoreMode::Replace, false, 4)
        );
        assert_eq!(parse("t NOOP extra").err(), Some("Syntax error"));
        assert_eq!(parse("t XYZZY").err(), Some("Unknown command"));
    }

    #[test]
    fn parses_search_keys() {
        let (_, cmd) = parse(
            "s UID SEARCH CHARSET UTF-8 OR FROM \"bob\" NOT SEEN SINCE 1-Feb-2026 (LARGER 10 UID 4:*)",
        )
        .unwrap();
        let Command::Search(true, Key::And(keys)) = cmd else {
            panic!()
        };
        assert_eq!(keys.len(), 3);
        assert!(matches!(&keys[0], Key::Or(..)));
        assert_eq!(keys[1], Key::Since(days(2026, 2, 1)));
        assert_eq!(
            parse("s SEARCH CHARSET KOI8-R ALL").err(),
            Some("BADCHARSET")
        );
        assert_eq!(days(1970, 1, 1), 0);
        assert_eq!(days(2000, 3, 1), 11017);
    }

    #[test]
    fn matches_list_patterns() {
        assert!(matches(b"*", b"INBOX"));
        assert!(matches(b"in%", b"INBOX"));
        assert!(!matches(b"%", b"a/b"));
        assert!(matches(b"*", b"a/b"));
        assert!(!matches(b"Sent", b"INBOX"));
    }

    #[test]
    fn encodes_strings_safely() {
        let mut out = Vec::new();
        string(&mut out, b"a \"b\"");
        nstring(&mut out, None);
        string(&mut out, "é\r\n".as_bytes());
        assert_eq!(out, b"\"a \\\"b\\\"\"NIL{4}\r\n\xc3\xa9\r\n");
    }

    #[tokio::test]
    async fn reads_literals() {
        let input = b"a LOGIN {5}\r\nalice {3+}\r\npw!\r\nb NOOP\r\nf APPEND Sent {3}\r\nx\r\n\r\nd APPEND Sent {70000}\r\n";
        let big = [
            input.as_slice(),
            &[b'x'; 70000],
            b"\r\nc APPEND INBOX {99999999}\r\ne NOOP {70000}\r\n",
        ]
        .concat();
        let input = big.as_slice();
        let mut reader = tokio::io::BufReader::new(input);
        let mut written = Vec::new();
        let Read::Command(cmd) = read_command(&mut reader, &mut written).await.unwrap() else {
            panic!()
        };
        assert_eq!(cmd, b"a LOGIN {5}\r\nalice {3+}\r\npw!");
        assert_eq!(written, b"+ Ready\r\n");
        assert!(
            matches!(read_command(&mut reader, &mut written).await.unwrap(), Read::Command(c) if c == b"b NOOP")
        );
        // A message ending in CRLF keeps it.
        assert!(
            matches!(read_command(&mut reader, &mut written).await.unwrap(), Read::Command(c) if c == b"f APPEND Sent {3}\r\nx\r\n")
        );
        // An upload may pass the command limit, up to the message limit.
        let Read::Command(cmd) = read_command(&mut reader, &mut written).await.unwrap() else {
            panic!()
        };
        assert_eq!(cmd.len(), "d APPEND Sent {70000}\r\n".len() + 70000);
        assert!(matches!(
            read_command(&mut reader, &mut written).await.unwrap(),
            Read::TooBig(_)
        ));
        // Other commands cannot.
        assert!(matches!(
            read_command(&mut reader, &mut written).await.unwrap(),
            Read::TooBig(_)
        ));
    }

    #[test]
    fn parses_folder_commands() {
        assert!(
            matches!(parse("a LIST \"\" \"Work/%\"").map(|c| c.1), Ok(Command::List(r, p, false)) if r.is_empty() && p == b"Work/%")
        );
        assert!(
            matches!(parse("a CREATE \"Work/2026\"").unwrap().1, Command::Create(n) if n == b"Work/2026")
        );
        assert!(
            matches!(parse("a RENAME Work Jobs").unwrap().1, Command::Rename(a, b) if a == b"Work" && b == b"Jobs")
        );
        assert!(matches!(parse("a DELETE Jobs").unwrap().1, Command::Delete(n) if n == b"Jobs"));
        assert!(
            matches!(parse("a UID MOVE 1:3 Archive").unwrap().1, Command::Copy(true, s, n, true) if s == vec![(1, 3)] && n == b"Archive")
        );
        assert!(matches!(
            parse("a COPY 2 Sent").unwrap().1,
            Command::Copy(false, _, _, false)
        ));
        let Command::Append(name, flags, date, raw) =
            parse("a APPEND Sent (\\Seen \\Draft) \" 3-Feb-2026 10:00:00 +0100\" {2}\r\nhi")
                .unwrap()
                .1
        else {
            panic!()
        };
        assert_eq!(
            (name.as_slice(), flags, raw.as_slice()),
            (b"Sent".as_slice(), 17, b"hi".as_slice())
        );
        assert_eq!(date, Some(days(2026, 2, 3) * 86400 + 9 * 3600));
        assert!(matches!(
            parse("a APPEND INBOX {1}\r\nx").unwrap().1,
            Command::Append(_, 0, None, _)
        ));
        assert!(parse("a APPEND INBOX \"3-Feb-2026 25:00:00 +0000\" {1}\r\nx").is_err());
    }
}
