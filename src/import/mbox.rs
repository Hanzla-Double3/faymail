//! Reads uploaded export files as a stream: one mbox, a gzip of one, a tar.gz
//! of several (Thunderbird, Apple Mail), or a zip (Google Takeout). Nothing is
//! unpacked to disk, and archives are refused when they unpack to more than
//! three times their size or an entry is compressed more than 100 times.
use std::cell::Cell;
use std::io::{self, BufRead, BufReader, Read, Seek};
use std::rc::Rc;

/// The kinds of file FayMail reads, told apart by their first bytes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Format {
    Mbox,
    Zip,
    Gz,
}

impl Format {
    pub fn detect(first: &[u8]) -> Option<Format> {
        if first.starts_with(b"PK\x03\x04") {
            Some(Format::Zip)
        } else if first.starts_with(&[0x1f, 0x8b]) {
            Some(Format::Gz)
        } else if first.starts_with(b"From ") {
            Some(Format::Mbox)
        } else {
            None
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Format::Mbox => "mbox",
            Format::Zip => "zip",
            Format::Gz => "gz",
        }
    }
}

pub struct Limits {
    /// How much of a too-large message is kept, so it can be downloaded.
    pub keep: u64,
    /// All entries together may unpack to at most this.
    pub unpacked: u64,
}

impl Limits {
    pub fn for_upload(size: u64, max_message: u64) -> Limits {
        Limits {
            keep: max_message.saturating_mul(2),
            unpacked: size.saturating_mul(3).max(1 << 20),
        }
    }
}

/// The largest compression ratio FayMail accepts for one entry.
pub const RATIO: u64 = 100;
/// Entries smaller than this are not checked for their ratio.
const RATIO_FLOOR: u64 = 1 << 20;
const MAX_ENTRIES: usize = 100_000;

/// One message from the file.
pub struct Message {
    /// The archive entry, counted from 0 in the order the file lists them.
    pub entry: u32,
    /// Where the message's From_ line starts in the unpacked entry.
    pub offset: u64,
    /// The entry's path inside the archive, or the file's name.
    pub path: String,
    /// The message with CRLF line ends, at most `Limits::keep` bytes.
    pub raw: Vec<u8>,
    /// Its whole size with CRLF line ends.
    pub size: u64,
    /// The date from the From_ line, as Unix seconds.
    pub date: Option<i64>,
}

impl Message {
    pub fn complete(&self) -> bool {
        self.raw.len() as u64 == self.size
    }
}

pub enum Flow {
    Next,
    Stop,
}

#[derive(Debug)]
pub enum ReadError {
    /// Not a file FayMail knows.
    NotMail,
    /// Unpacks to more than allowed.
    Bomb(String),
    /// Damaged, or a piece could not be read.
    Damaged(String),
    /// The caller asked to stop.
    Stopped,
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::NotMail => f.write_str("not an mbox, zip or tar.gz file"),
            ReadError::Bomb(s) | ReadError::Damaged(s) => f.write_str(s),
            ReadError::Stopped => f.write_str("stopped"),
        }
    }
}

impl From<io::Error> for ReadError {
    fn from(e: io::Error) -> Self {
        match e.get_ref().and_then(|i| i.downcast_ref::<Limit>()) {
            Some(Limit(why)) => ReadError::Bomb(why.clone()),
            None => ReadError::Damaged(e.to_string()),
        }
    }
}

#[derive(Debug)]
struct Limit(String);
impl std::fmt::Display for Limit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Limit {}

fn limit(why: impl Into<String>) -> io::Error {
    io::Error::other(Limit(why.into()))
}

#[derive(Default, Debug)]
pub struct Summary {
    pub messages: u64,
    pub unpacked: u64,
    pub skipped_entries: u32,
}

/// Counts what passes through, and stops at the unpacked limit or, given the
/// compressed bytes read so far, at more than 100 times compression.
struct Meter<R> {
    inner: R,
    /// Shared by every entry, for the unpacked limit.
    total: Rc<Cell<u64>>,
    max: u64,
    /// What passed through this meter alone, for the ratio.
    own: u64,
    compressed: Option<Rc<Cell<u64>>>,
}

impl<R: Read> Read for Meter<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        let total = self.total.get() + n as u64;
        self.total.set(total);
        self.own += n as u64;
        if total > self.max {
            return Err(limit(
                "This file unpacks to more than three times its size.",
            ));
        }
        if let Some(c) = &self.compressed
            && self.own > RATIO_FLOOR
            && self.own > c.get().max(1).saturating_mul(RATIO)
        {
            return Err(limit("This file is compressed more than 100 times."));
        }
        Ok(n)
    }
}

/// Counts the compressed bytes a decoder takes in.
struct Taken<R> {
    inner: R,
    count: Rc<Cell<u64>>,
}
impl<R: Read> Read for Taken<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count.set(self.count.get() + n as u64);
        Ok(n)
    }
}

/// Reads every message from `start` on: earlier entries, and messages that
/// begin before `start.1` in entry `start.0`, are skipped.
pub fn read<R: Read + Seek>(
    src: R,
    format: Format,
    file_name: &str,
    start: (u32, u64),
    limits: &Limits,
    each: &mut dyn FnMut(Message) -> Flow,
) -> Result<Summary, ReadError> {
    let total = Rc::new(Cell::new(0u64));
    let mut summary = Summary::default();
    let mut walk = Walk {
        start,
        limits,
        each,
        summary: &mut summary,
    };
    match format {
        Format::Mbox => {
            let meter = Meter {
                inner: src,
                total: total.clone(),
                max: u64::MAX,
                own: 0,
                compressed: None,
            };
            walk.entry(0, file_name, BufReader::with_capacity(1 << 16, meter))?;
        }
        Format::Gz => {
            let count = Rc::new(Cell::new(0u64));
            let decoder = flate2::read::MultiGzDecoder::new(Taken {
                inner: src,
                count: count.clone(),
            });
            let meter = Meter {
                inner: decoder,
                total: total.clone(),
                max: limits.unpacked,
                own: 0,
                compressed: Some(count),
            };
            let mut buffered = BufReader::with_capacity(1 << 16, meter);
            let head = buffered.fill_buf()?;
            let tar = head.len() >= 262 && &head[257..262] == b"ustar";
            if tar {
                let mut archive = tar::Archive::new(buffered);
                for (i, entry) in archive.entries()?.enumerate() {
                    if i >= MAX_ENTRIES {
                        return Err(ReadError::Bomb("This archive holds too many files.".into()));
                    }
                    let entry = entry?;
                    if !entry.header().entry_type().is_file() {
                        continue;
                    }
                    let path = entry.path()?.to_string_lossy().into_owned();
                    if (i as u32) < start.0 {
                        continue;
                    }
                    walk.entry(i as u32, &path, BufReader::with_capacity(1 << 16, entry))?;
                }
            } else {
                let name = file_name
                    .strip_suffix(".gz")
                    .or_else(|| file_name.strip_suffix(".GZ"))
                    .unwrap_or(file_name);
                walk.entry(0, name, buffered)?;
            }
        }
        Format::Zip => {
            let mut archive =
                zip::ZipArchive::new(src).map_err(|e| ReadError::Damaged(e.to_string()))?;
            if archive.len() > MAX_ENTRIES {
                return Err(ReadError::Bomb("This archive holds too many files.".into()));
            }
            // The central directory states each entry's sizes: refuse the
            // file before reading anything when they pass the limits.
            let mut declared = 0u64;
            for i in 0..archive.len() {
                let Ok(file) = archive.by_index_raw(i) else {
                    continue;
                };
                let (size, packed) = (file.size(), file.compressed_size());
                if size > RATIO_FLOOR && size > packed.max(1).saturating_mul(RATIO) {
                    return Err(ReadError::Bomb(format!(
                        "{} is compressed more than 100 times.",
                        clean(&file.name().map(|n| n.into_owned()).unwrap_or_default())
                    )));
                }
                declared = declared.saturating_add(size);
            }
            if declared > limits.unpacked {
                return Err(ReadError::Bomb(
                    "This file unpacks to more than three times its size.".into(),
                ));
            }
            for i in 0..archive.len() {
                if (i as u32) < start.0 {
                    continue;
                }
                let file = match archive.by_index(i) {
                    Ok(f) => f,
                    // Encrypted or compressed in a way FayMail does not read.
                    Err(_) => {
                        walk.summary.skipped_entries += 1;
                        continue;
                    }
                };
                if file.is_dir() {
                    continue;
                }
                let path = file
                    .name()
                    .map(|n| n.into_owned())
                    .unwrap_or_else(|_| format!("entry {i}"));
                let packed = file.compressed_size();
                let count = Rc::new(Cell::new(packed));
                let meter = Meter {
                    inner: file,
                    total: total.clone(),
                    max: limits.unpacked,
                    own: 0,
                    compressed: Some(count),
                };
                walk.entry(i as u32, &path, BufReader::with_capacity(1 << 16, meter))?;
            }
        }
    }
    summary.unpacked = total.get();
    Ok(summary)
}

/// A path for messages: control characters out, at most 200 characters.
fn clean(path: &str) -> String {
    path.chars().filter(|c| !c.is_control()).take(200).collect()
}

struct Walk<'a> {
    start: (u32, u64),
    limits: &'a Limits,
    each: &'a mut dyn FnMut(Message) -> Flow,
    summary: &'a mut Summary,
}

impl Walk<'_> {
    /// Splits one entry into messages when it is an mbox.
    fn entry<R: BufRead>(&mut self, index: u32, path: &str, mut r: R) -> Result<(), ReadError> {
        let named = {
            let lower = path.to_ascii_lowercase();
            lower.ends_with(".mbox") || lower.ends_with("/mbox") || lower == "mbox"
        };
        let head = r.fill_buf()?;
        if head.is_empty() {
            return Ok(());
        }
        // Other files in an export (Takeout's HTML and JSON) are not mail.
        // An .mbox that does not start like one is counted as unreadable.
        if !head.starts_with(b"From ") {
            if named {
                self.summary.skipped_entries += 1;
            }
            return Ok(());
        }
        let skip_before = if index == self.start.0 {
            self.start.1
        } else {
            0
        };
        let path = clean(path);
        let mut offset = 0u64;
        let mut line = Vec::new();
        let mut current: Option<Message> = None;
        // An mbox message ends with an empty line before the next From_ line.
        let mut blank = true;
        let mut pending_blank = false;
        loop {
            line.clear();
            let read = bounded_line(&mut r, &mut line, 1 << 20)?;
            if read == 0 {
                break;
            }
            let at = offset;
            offset += read as u64;
            let text = trim_eol(&line);
            if blank && text.starts_with(b"From ") {
                if let Some(m) = current.take() {
                    self.emit(m)?;
                }
                pending_blank = false;
                current = (at >= skip_before).then(|| Message {
                    entry: index,
                    offset: at,
                    path: path.clone(),
                    raw: Vec::new(),
                    size: 0,
                    date: from_line_date(text),
                });
                blank = false;
                continue;
            }
            let is_blank = text.is_empty();
            if let Some(m) = current.as_mut() {
                // Hold back one empty line: it may be the separator.
                if pending_blank {
                    self.push(m, b"");
                    pending_blank = false;
                }
                if is_blank {
                    pending_blank = true;
                } else {
                    self.push(m, unescape(text));
                }
            }
            blank = is_blank;
        }
        if let Some(m) = current.take() {
            self.emit(m)?;
        }
        Ok(())
    }

    fn push(&self, m: &mut Message, text: &[u8]) {
        let len = text.len() as u64 + 2;
        if m.size + len <= self.limits.keep {
            m.raw.extend_from_slice(text);
            m.raw.extend_from_slice(b"\r\n");
        }
        m.size += len;
    }

    fn emit(&mut self, m: Message) -> Result<(), ReadError> {
        if m.size == 0 {
            return Ok(());
        }
        self.summary.messages += 1;
        match (self.each)(m) {
            Flow::Next => Ok(()),
            Flow::Stop => Err(ReadError::Stopped),
        }
    }
}

/// Reads one line, keeping at most `cap` bytes of it. Returns the bytes read.
fn bounded_line<R: BufRead>(r: &mut R, out: &mut Vec<u8>, cap: usize) -> io::Result<usize> {
    let mut read = 0;
    loop {
        let buf = r.fill_buf()?;
        if buf.is_empty() {
            return Ok(read);
        }
        let (take, done) = match buf.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (buf.len(), false),
        };
        let room = cap.saturating_sub(out.len());
        out.extend_from_slice(&buf[..take.min(room)]);
        r.consume(take);
        read += take;
        if done {
            return Ok(read);
        }
    }
}

fn trim_eol(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// mboxrd quotes ">From " lines with one more ">": take one away.
fn unescape(text: &[u8]) -> &[u8] {
    let quotes = text.iter().take_while(|&&b| b == b'>').count();
    if quotes > 0 && text[quotes..].starts_with(b"From ") {
        &text[1..]
    } else {
        text
    }
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

/// "From sender Wed Mar 04 10:00:00 +0000 2025", with or without the zone.
pub fn from_line_date(line: &[u8]) -> Option<i64> {
    let text = std::str::from_utf8(line).ok()?;
    let words: Vec<&str> = text.split_whitespace().collect();
    let m = words
        .iter()
        .position(|w| MONTHS.contains(&w.to_ascii_lowercase().as_str()))?;
    let month = MONTHS
        .iter()
        .position(|x| words[m].eq_ignore_ascii_case(x))? as i64
        + 1;
    let day: i64 = words.get(m + 1)?.parse().ok()?;
    let mut time = words.get(m + 2)?.split(':').map(|p| p.parse::<i64>());
    let (h, min, s) = (
        time.next()?.ok()?,
        time.next()?.ok()?,
        time.next().unwrap_or(Ok(0)).ok()?,
    );
    let mut zone = 0i64;
    let mut year = None;
    for w in words.iter().skip(m + 3).take(2) {
        if let Some(sign) = w.strip_prefix(['+', '-'])
            && sign.len() == 4
            && let Ok(z) = sign.parse::<i64>()
        {
            let secs = (z / 100) * 3600 + (z % 100) * 60;
            zone = if w.starts_with('-') { -secs } else { secs };
        } else if let Ok(y) = w.parse::<i64>() {
            year = Some(y);
        }
    }
    let year = year?;
    if !(1970..=9999).contains(&year) || !(1..=31).contains(&day) || h > 23 || min > 59 || s > 60 {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86400 + h * 3600 + min * 60 + s - zone)
}

/// Days since 1970-01-01 for a date in the proleptic Gregorian calendar.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// The headers of a message, up to the first empty line.
pub fn headers(raw: &[u8]) -> &[u8] {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map_or(raw.len(), |i| i + 2);
    &raw[..end]
}

/// Read, answered, flagged and draft, as the worker's flag bits, and whether
/// the mail app had marked the message deleted.
pub fn flags(headers: &[u8], labels: Option<&[String]>) -> (u8, bool) {
    let mut bits = 0u8;
    let mut deleted = false;
    if let Some(status) = super::header(headers, "Status")
        && status.contains('R')
    {
        bits |= 1;
    }
    if let Some(x) = super::header(headers, "X-Status") {
        if x.contains('A') {
            bits |= 2;
        }
        if x.contains('F') {
            bits |= 4;
        }
        if x.contains('T') {
            bits |= 16;
        }
        if x.contains('D') {
            deleted = true;
        }
    }
    if let Some(m) = super::header(headers, "X-Mozilla-Status")
        && let Ok(v) = u16::from_str_radix(m.trim(), 16)
    {
        if v & 0x1 != 0 {
            bits |= 1;
        }
        if v & 0x2 != 0 {
            bits |= 2;
        }
        if v & 0x4 != 0 {
            bits |= 4;
        }
        if v & 0x8 != 0 {
            deleted = true;
        }
    }
    if let Some(labels) = labels {
        let has = |l: &str| labels.iter().any(|x| x.eq_ignore_ascii_case(l));
        if !has("Unread") {
            bits |= 1;
        }
        if has("Starred") {
            bits |= 4;
        }
        if has("Drafts") || has("Draft") {
            bits |= 16;
        }
    }
    (bits, deleted)
}

/// The labels in Takeout's X-Gmail-Labels header: comma separated, with
/// quotes around labels that hold commas.
pub fn labels(headers: &[u8]) -> Option<Vec<String>> {
    let raw = super::header(headers, "X-Gmail-Labels")?;
    let raw = super::decode_words(&raw);
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for c in raw.chars() {
        match c {
            '"' => quoted = !quoted,
            ',' if !quoted => {
                out.push(std::mem::take(&mut current));
            }
            c => current.push(c),
        }
    }
    out.push(current);
    let out: Vec<String> = out
        .into_iter()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    Some(out)
}

/// What a Gmail label is. Folder labels become folders; the rest only set
/// flags or are ignored.
#[derive(Debug, PartialEq)]
pub enum Label<'a> {
    Folder(&'a str, &'static [&'static str]),
    Skipped,
    Ignored,
}

pub fn label(name: &str) -> Label<'_> {
    match name.to_ascii_lowercase().as_str() {
        "inbox" => Label::Folder("INBOX", &[]),
        "sent" => Label::Folder("Sent", &["\\Sent"]),
        "drafts" | "draft" => Label::Folder("Drafts", &["\\Drafts"]),
        "spam" => Label::Folder("Spam", &["\\Junk"]),
        "trash" => Label::Folder("Trash", &["\\Trash"]),
        "starred" | "important" => Label::Skipped,
        "opened" | "unread" | "archived" => Label::Ignored,
        l if l.starts_with("category ") || l.starts_with("category_") => Label::Ignored,
        _ => Label::Folder(name, &[]),
    }
}

/// The folder an mbox entry stands for, from its path in the archive:
/// "Takeout/Mail/x.mbox" is Takeout's own, "Projects/2025.mbox" is a folder,
/// Apple Mail's "INBOX.mbox/mbox" is the INBOX, and Thunderbird's
/// "Archives.sbd/2024" is Archives/2024.
pub fn path_folder(path: &str) -> String {
    let path = path.trim_start_matches("./");
    let path = path.strip_suffix("/mbox").unwrap_or(path);
    let parts: Vec<String> = path
        .split('/')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let p = p.strip_suffix(".mbox").unwrap_or(p);
            let p = p.strip_suffix(".sbd").unwrap_or(p);
            p.to_string()
        })
        .collect();
    // Exports often wrap everything in one folder named after the export.
    let mut parts = parts.as_slice();
    while parts.len() > 1
        && ["takeout", "mail", "mailboxes", "export", "local folders"]
            .contains(&parts[0].to_ascii_lowercase().as_str())
    {
        parts = &parts[1..];
    }
    let joined = parts.join("/");
    if joined.is_empty() {
        "INBOX".into()
    } else {
        joined
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    fn all(data: &[u8], format: Format, start: (u32, u64)) -> Result<Vec<Message>, ReadError> {
        let mut out = vec![];
        let limits = Limits::for_upload(data.len() as u64, 1 << 20);
        read(
            Cursor::new(data.to_vec()),
            format,
            "export.mbox",
            start,
            &limits,
            &mut |m| {
                out.push(m);
                Flow::Next
            },
        )?;
        Ok(out)
    }

    const MBOX: &[u8] = b"From a@example.com Wed Mar 04 10:00:00 +0000 2025\nSubject: one\nStatus: RO\n\nHello\n>From the start\n>>From quoted\n\nFrom b@example.com Tue Mar  4 11:00:00 2025\nSubject: two\nX-Status: AF\n\nSecond\n\n";

    #[test]
    fn splits_mbox() {
        let m = all(MBOX, Format::Mbox, (0, 0)).unwrap();
        assert_eq!(m.len(), 2);
        assert_eq!(
            m[0].raw,
            b"Subject: one\r\nStatus: RO\r\n\r\nHello\r\nFrom the start\r\n>From quoted\r\n"
        );
        assert_eq!(m[0].date, Some(1741082400));
        assert_eq!(m[1].date, Some(1741086000));
        assert_eq!(m[1].raw, b"Subject: two\r\nX-Status: AF\r\n\r\nSecond\r\n");
        assert!(m[0].complete());
        assert_eq!(flags(headers(&m[0].raw), None), (1, false));
        assert_eq!(flags(headers(&m[1].raw), None), (6, false));
        // Resuming at the second message skips the first.
        let again = all(MBOX, Format::Mbox, (0, m[1].offset)).unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].raw, m[1].raw);
    }

    #[test]
    fn from_inside_a_body_is_not_a_new_message() {
        let data = b"From a Wed Mar 04 10:00:00 2025\nSubject: x\n\nline\nFrom here on, text\n";
        let m = all(data, Format::Mbox, (0, 0)).unwrap();
        assert_eq!(m.len(), 1);
        assert!(m[0].raw.ends_with(b"From here on, text\r\n"));
    }

    #[test]
    fn too_large_messages_are_cut_but_measured() {
        let mut data = b"From a Wed Mar 04 10:00:00 2025\nSubject: big\n\n".to_vec();
        data.extend(
            std::iter::repeat_n(b"0123456789012345678901234567890123456789\n", 60_000).flatten(),
        );
        let mut out = vec![];
        let limits = Limits {
            keep: 1 << 20,
            unpacked: 1 << 30,
        };
        read(
            Cursor::new(data),
            Format::Mbox,
            "x.mbox",
            (0, 0),
            &limits,
            &mut |m| {
                out.push(m);
                Flow::Next
            },
        )
        .unwrap();
        assert!(!out[0].complete());
        assert!(out[0].raw.len() as u64 <= 1 << 20 && out[0].size > 2_000_000);
    }

    fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (name, data) in entries {
                z.start_file(*name, opts).unwrap();
                z.write_all(data).unwrap();
            }
            z.finish().unwrap();
        }
        buf.into_inner()
    }

    #[test]
    fn reads_zip_entries_and_skips_the_rest() {
        let data = zip_of(&[
            ("Takeout/archive_browser.html", b"<html></html>"),
            ("Takeout/Mail/All mail Including Spam and Trash.mbox", MBOX),
            (
                "Thunderbird/Inbox",
                b"From x Wed Mar 04 10:00:00 2025\nSubject: tb\n\nhi\n",
            ),
        ]);
        let m = all(&data, Format::Zip, (0, 0)).unwrap();
        assert_eq!(m.len(), 3);
        assert_eq!(
            m[0].path,
            "Takeout/Mail/All mail Including Spam and Trash.mbox"
        );
        assert_eq!(m[2].path, "Thunderbird/Inbox");
        // Resuming in the second mbox entry skips the first.
        let later = all(&data, Format::Zip, (m[2].entry, 0)).unwrap();
        assert_eq!(later.len(), 1);
    }

    #[test]
    fn refuses_zip_bombs() {
        let zeros = vec![b'a'; 30 << 20];
        let data = zip_of(&[("bomb.mbox", &zeros)]);
        assert!(matches!(
            all(&data, Format::Zip, (0, 0)),
            Err(ReadError::Bomb(_))
        ));
    }

    #[test]
    fn reads_tar_gz_and_refuses_gzip_bombs() {
        let mut tar = tar::Builder::new(Vec::new());
        for (name, data) in [("Inbox.mbox", MBOX), ("Sent.mbox", MBOX)] {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append_data(&mut h, name, data).unwrap();
        }
        let tar = tar.into_inner().unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&tar).unwrap();
        let data = gz.finish().unwrap();
        let m = all(&data, Format::Gz, (0, 0)).unwrap();
        assert_eq!(m.len(), 4);
        assert_eq!(
            (m[0].path.as_str(), m[2].path.as_str()),
            ("Inbox.mbox", "Sent.mbox")
        );

        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        let mut bomb = b"From a Wed Mar 04 10:00:00 2025\n\n".to_vec();
        bomb.resize(40 << 20, b'a');
        gz.write_all(&bomb).unwrap();
        let data = gz.finish().unwrap();
        assert!(matches!(
            all(&data, Format::Gz, (0, 0)),
            Err(ReadError::Bomb(_))
        ));
    }

    #[test]
    fn detects_formats() {
        assert_eq!(Format::detect(b"PK\x03\x04rest"), Some(Format::Zip));
        assert_eq!(Format::detect(&[0x1f, 0x8b, 8]), Some(Format::Gz));
        assert_eq!(Format::detect(b"From x"), Some(Format::Mbox));
        assert_eq!(Format::detect(b"%PDF-1.7"), None);
    }

    #[test]
    fn gmail_labels_and_paths() {
        let h = b"X-Gmail-Labels: Inbox,\"Clients, 2025\",Starred,Category Updates,Opened\r\nSubject: x\r\n\r\n";
        let l = labels(h).unwrap();
        assert_eq!(
            l,
            [
                "Inbox",
                "Clients, 2025",
                "Starred",
                "Category Updates",
                "Opened"
            ]
        );
        assert_eq!(flags(h, Some(&l)), (5, false));
        assert_eq!(label("Inbox"), Label::Folder("INBOX", &[]));
        assert_eq!(label("Spam"), Label::Folder("Spam", &["\\Junk"]));
        assert_eq!(label("Starred"), Label::Skipped);
        assert_eq!(label("Category Social"), Label::Ignored);
        assert_eq!(
            path_folder("Takeout/Mail/All mail Including Spam and Trash.mbox"),
            "All mail Including Spam and Trash"
        );
        assert_eq!(path_folder("Projects/2025.mbox"), "Projects/2025");
        assert_eq!(path_folder("Mailboxes/INBOX.mbox/mbox"), "INBOX");
        assert_eq!(
            path_folder("Local Folders/Archives.sbd/2024"),
            "Archives/2024"
        );
        let moz = b"X-Mozilla-Status: 0009\r\n\r\n";
        assert_eq!(flags(moz, None), (1, true));
    }
}
