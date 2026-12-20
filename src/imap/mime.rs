//! MIME structure in raw byte offsets, for BODYSTRUCTURE, ENVELOPE and
//! section fetches. The stored message is never changed. Addresses are parsed
//! by mail-parser.
use super::proto::{Section, Spec, nstring, string};
use base64::Engine;
use std::ops::Range;

const MAX_DEPTH: usize = 20;
const MAX_PARTS: usize = 1000;

pub struct Part {
    /// The header block, ending with its blank line.
    header: Range<usize>,
    body: Range<usize>,
    ctype: String,
    subtype: String,
    params: Vec<(String, String)>,
    kind: Kind,
}

enum Kind {
    Leaf,
    Multipart(Vec<Part>),
    Message(Box<Part>),
}

pub struct Mime<'a> {
    pub raw: &'a [u8],
    pub root: Part,
}

/// Header fields as (name, raw value with folding removed).
pub fn fields(block: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut out: Vec<(String, Vec<u8>)> = Vec::new();
    for line in block.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        if line[0] == b' ' || line[0] == b'\t' {
            if let Some(last) = out.last_mut() {
                last.1.push(b' ');
                last.1.extend_from_slice(trim(line));
            }
            continue;
        }
        if let Some(colon) = line.iter().position(|b| *b == b':') {
            let name = String::from_utf8_lossy(trim(&line[..colon])).into_owned();
            out.push((name, trim(&line[colon + 1..]).to_vec()));
        }
    }
    out
}

fn trim(v: &[u8]) -> &[u8] {
    let start = v
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(v.len());
    let end = v
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(start, |e| e + 1);
    &v[start..end]
}

fn field<'f>(fields: &'f [(String, Vec<u8>)], name: &str) -> Option<&'f [u8]> {
    fields
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_slice())
}

/// `value; name=value; name="quoted"`, as a lowercase value and parameters.
fn parameters(value: &[u8]) -> (String, Vec<(String, String)>) {
    let text = String::from_utf8_lossy(value);
    let mut chars = text.chars().peekable();
    let mut head = String::new();
    while let Some(c) = chars.next_if(|c| *c != ';') {
        head.push(c);
    }
    let mut params = Vec::new();
    while chars.next() == Some(';') {
        let mut name = String::new();
        while let Some(c) = chars.next_if(|c| *c != '=' && *c != ';') {
            name.push(c);
        }
        let mut value = String::new();
        if chars.next_if_eq(&'=').is_some() {
            while chars.next_if(|c| c.is_whitespace()).is_some() {}
            if chars.next_if_eq(&'"').is_some() {
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => value.extend(chars.next()),
                        c => value.push(c),
                    }
                }
                while chars.next_if(|c| *c != ';').is_some() {}
            } else {
                while let Some(c) = chars.next_if(|c| *c != ';') {
                    value.push(c);
                }
                value = value.trim().to_string();
            }
        }
        let name = name.trim().to_string();
        if !name.is_empty() && params.len() < 50 {
            params.push((name, value));
        }
    }
    (head.trim().to_ascii_lowercase(), params)
}

/// Splits at the first blank line. Without one, everything is header.
fn split(raw: &[u8], range: Range<usize>) -> (Range<usize>, Range<usize>) {
    let bytes = &raw[range.clone()];
    if bytes.starts_with(b"\r\n") {
        return (range.start..range.start + 2, range.start + 2..range.end);
    }
    if bytes.starts_with(b"\n") {
        return (range.start..range.start + 1, range.start + 1..range.end);
    }
    let mut i = 0;
    while let Some(pos) = bytes[i..].iter().position(|b| *b == b'\n') {
        let next = i + pos + 1;
        let rest = &bytes[next..];
        let blank = if rest.starts_with(b"\r\n") {
            2
        } else if rest.starts_with(b"\n") {
            1
        } else {
            0
        };
        if blank > 0 {
            let end = range.start + next + blank;
            return (range.start..end, end..range.end);
        }
        i = next;
    }
    (range.clone(), range.end..range.end)
}

fn parse_part(
    raw: &[u8],
    range: Range<usize>,
    default: (&str, &str),
    depth: usize,
    count: &mut usize,
) -> Part {
    *count += 1;
    let (header, body) = split(raw, range);
    let fields = fields(&raw[header.clone()]);
    let (full, mut params) = field(&fields, "Content-Type")
        .map(parameters)
        .unwrap_or_default();
    let (ctype, subtype) = match full.split_once('/') {
        Some((t, s)) if !t.is_empty() && !s.is_empty() => (t.to_string(), s.to_string()),
        _ => {
            if default.0 == "text" {
                params = vec![("charset".into(), "us-ascii".into())];
            }
            (default.0.to_string(), default.1.to_string())
        }
    };
    let encoding = field(&fields, "Content-Transfer-Encoding")
        .map(|v| String::from_utf8_lossy(v).trim().to_ascii_lowercase())
        .unwrap_or_default();
    let nested = depth < MAX_DEPTH && *count < MAX_PARTS;
    let kind = if ctype == "multipart" && nested {
        let boundary = params
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("boundary"))
            .map(|(_, v)| v.clone())
            .filter(|b| !b.is_empty());
        match boundary {
            Some(boundary) => {
                let child = if subtype == "digest" {
                    ("message", "rfc822")
                } else {
                    ("text", "plain")
                };
                let parts = children(raw, body.clone(), boundary.as_bytes())
                    .into_iter()
                    .take(MAX_PARTS)
                    .map(|r| parse_part(raw, r, child, depth + 1, count))
                    .collect::<Vec<_>>();
                if parts.is_empty() {
                    Kind::Leaf
                } else {
                    Kind::Multipart(parts)
                }
            }
            None => Kind::Leaf,
        }
    } else if ctype == "message"
        && subtype == "rfc822"
        && nested
        && matches!(encoding.as_str(), "" | "7bit" | "8bit" | "binary")
    {
        Kind::Message(Box::new(parse_part(
            raw,
            body.clone(),
            ("text", "plain"),
            depth + 1,
            count,
        )))
    } else {
        Kind::Leaf
    };
    let (ctype, subtype) = match (&kind, ctype.as_str(), subtype.as_str()) {
        // An encoded message or a multipart without parts is shown as opaque data.
        (Kind::Leaf, "message", "rfc822") | (Kind::Leaf, "multipart", _) => {
            ("application".to_string(), "octet-stream".to_string())
        }
        _ => (ctype, subtype),
    };
    Part {
        header,
        body,
        ctype,
        subtype,
        params,
        kind,
    }
}

/// Byte ranges of the parts between boundary lines.
fn children(raw: &[u8], body: Range<usize>, boundary: &[u8]) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut open: Option<usize> = None;
    let mut pos = body.start;
    while pos < body.end {
        let line_end = raw[pos..body.end]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(body.end, |p| pos + p + 1);
        let line = &raw[pos..line_end];
        let content = line.strip_suffix(b"\n").unwrap_or(line);
        let content = content.strip_suffix(b"\r").unwrap_or(content);
        if let Some(rest) = content
            .strip_prefix(b"--")
            .and_then(|r| r.strip_prefix(boundary))
        {
            let rest = trim(rest);
            if rest.is_empty() || rest == b"--" {
                if let Some(start) = open {
                    // The line break before a boundary belongs to the boundary.
                    let mut end = pos;
                    if end > start && raw[end - 1] == b'\n' {
                        end -= 1;
                        if end > start && raw[end - 1] == b'\r' {
                            end -= 1;
                        }
                    }
                    out.push(start..end.max(start));
                }
                if rest == b"--" {
                    return out;
                }
                open = Some(line_end);
            }
        }
        pos = line_end;
    }
    if let Some(start) = open {
        out.push(start..body.end);
    }
    out
}

pub fn parse(raw: &[u8]) -> Mime<'_> {
    let mut count = 0;
    Mime {
        raw,
        root: parse_part(raw, 0..raw.len(), ("text", "plain"), 0, &mut count),
    }
}

/// Where a section path leads.
enum Target<'p> {
    /// A message: the whole stored message or an attached one.
    Message(&'p Part, Range<usize>),
    Part(&'p Part),
}

impl Mime<'_> {
    fn locate(&self, path: &[u32]) -> Option<Target<'_>> {
        let mut cur = Target::Message(&self.root, 0..self.raw.len());
        for n in path {
            let n = *n as usize;
            cur = match cur {
                Target::Message(m, _) => match &m.kind {
                    Kind::Multipart(parts) => Target::Part(parts.get(n - 1)?),
                    _ if n == 1 => Target::Part(m),
                    _ => return None,
                },
                Target::Part(p) => match &p.kind {
                    Kind::Multipart(parts) => Target::Part(parts.get(n - 1)?),
                    Kind::Message(inner) => match &inner.kind {
                        Kind::Multipart(parts) => Target::Part(parts.get(n - 1)?),
                        _ if n == 1 => Target::Part(inner),
                        _ => return None,
                    },
                    Kind::Leaf if n == 1 => Target::Part(p),
                    Kind::Leaf => return None,
                },
            };
        }
        Some(cur)
    }

    /// The bytes of a section, or None when it does not exist.
    pub fn section(&self, section: &Section) -> Option<Vec<u8>> {
        let target = self.locate(&section.path)?;
        // The message a HEADER or TEXT section refers to.
        let message = match &target {
            Target::Message(m, _) => Some(*m),
            Target::Part(p) => match &p.kind {
                Kind::Message(inner) => Some(&**inner),
                _ => None,
            },
        };
        Some(match &section.spec {
            Spec::All => match target {
                Target::Message(_, whole) => self.raw[whole].to_vec(),
                Target::Part(p) => self.raw[p.body.clone()].to_vec(),
            },
            Spec::Mime => match target {
                Target::Part(p) if !section.path.is_empty() => self.raw[p.header.clone()].to_vec(),
                _ => return None,
            },
            Spec::Header => self.raw[message?.header.clone()].to_vec(),
            Spec::Text => self.raw[message?.body.clone()].to_vec(),
            Spec::Fields(names, not) => {
                select_fields(&self.raw[message?.header.clone()], names, *not)
            }
        })
    }

    pub fn body_structure(&self, out: &mut Vec<u8>, extended: bool) {
        self.structure(&self.root, out, extended);
    }

    fn structure(&self, part: &Part, out: &mut Vec<u8>, ext: bool) {
        let fields = fields(&self.raw[part.header.clone()]);
        out.push(b'(');
        if let Kind::Multipart(parts) = &part.kind {
            for child in parts {
                self.structure(child, out, ext);
            }
            out.push(b' ');
            string(out, part.subtype.to_ascii_uppercase().as_bytes());
            if ext {
                out.push(b' ');
                param_list(out, &part.params);
                extension(out, &fields);
            }
            out.push(b')');
            return;
        }
        string(out, part.ctype.to_ascii_uppercase().as_bytes());
        out.push(b' ');
        string(out, part.subtype.to_ascii_uppercase().as_bytes());
        out.push(b' ');
        param_list(out, &part.params);
        out.push(b' ');
        nstring(out, field(&fields, "Content-ID"));
        out.push(b' ');
        nstring(out, field(&fields, "Content-Description"));
        out.push(b' ');
        let encoding = field(&fields, "Content-Transfer-Encoding")
            .map(|v| v.to_ascii_uppercase())
            .unwrap_or_else(|| b"7BIT".to_vec());
        string(out, &encoding);
        let body = &self.raw[part.body.clone()];
        out.extend_from_slice(format!(" {}", body.len()).as_bytes());
        let lines = body.iter().filter(|b| **b == b'\n').count();
        if let Kind::Message(inner) = &part.kind {
            out.push(b' ');
            envelope(&self.raw[inner.header.clone()], out);
            out.push(b' ');
            self.structure(inner, out, ext);
            out.extend_from_slice(format!(" {lines}").as_bytes());
        } else if part.ctype == "text" {
            out.extend_from_slice(format!(" {lines}").as_bytes());
        }
        if ext {
            out.extend_from_slice(b" NIL");
            extension(out, &fields);
        }
        out.push(b')');
    }
}

fn param_list(out: &mut Vec<u8>, params: &[(String, String)]) {
    if params.is_empty() {
        out.extend_from_slice(b"NIL");
        return;
    }
    out.push(b'(');
    for (i, (name, value)) in params.iter().enumerate() {
        if i > 0 {
            out.push(b' ');
        }
        string(out, name.to_ascii_uppercase().as_bytes());
        out.push(b' ');
        string(out, value.as_bytes());
    }
    out.push(b')');
}

/// Disposition, language and location.
fn extension(out: &mut Vec<u8>, fields: &[(String, Vec<u8>)]) {
    out.push(b' ');
    match field(fields, "Content-Disposition").map(parameters) {
        Some((kind, params)) if !kind.is_empty() => {
            out.push(b'(');
            string(out, kind.to_ascii_uppercase().as_bytes());
            out.push(b' ');
            param_list(out, &params);
            out.push(b')');
        }
        _ => out.extend_from_slice(b"NIL"),
    }
    out.push(b' ');
    nstring(out, field(fields, "Content-Language"));
    out.push(b' ');
    nstring(out, field(fields, "Content-Location"));
}

fn select_fields(block: &[u8], names: &[String], not: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut keep = false;
    for line in block.split_inclusive(|b| *b == b'\n') {
        let content = trim(line);
        if content.is_empty() {
            break;
        }
        if line[0] != b' ' && line[0] != b'\t' {
            let name = line
                .split(|b| *b == b':')
                .next()
                .map(trim)
                .unwrap_or_default();
            let listed = names
                .iter()
                .any(|n| n.as_bytes().eq_ignore_ascii_case(name));
            keep = listed != not;
        }
        if keep {
            out.extend_from_slice(line);
            if !line.ends_with(b"\n") {
                out.extend_from_slice(b"\r\n");
            }
        }
    }
    out.extend_from_slice(b"\r\n");
    out
}

/// A display name, encoded as an RFC 2047 word when it is not plain ASCII.
fn display_name(name: &str) -> Vec<u8> {
    if name.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        return name.as_bytes().to_vec();
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(name.as_bytes());
    format!("=?utf-8?b?{encoded}?=").into_bytes()
}

fn addresses(out: &mut Vec<u8>, list: Option<mail_parser::AddressList<'_>>) {
    let Some(list) = list.filter(|l| !l.is_empty()) else {
        out.extend_from_slice(b"NIL");
        return;
    };
    let mailbox = |out: &mut Vec<u8>, name: Option<&str>, address: Option<&str>| {
        out.push(b'(');
        nstring(out, name.map(display_name).as_deref());
        out.extend_from_slice(b" NIL ");
        let (local, host) = match address.and_then(|a| a.rsplit_once('@')) {
            Some((l, h)) => (Some(l), Some(h)),
            None => (address, None),
        };
        nstring(out, local.map(str::as_bytes));
        out.push(b' ');
        nstring(out, host.map(str::as_bytes));
        out.push(b')');
    };
    out.push(b'(');
    for item in list.iter() {
        match item {
            mail_parser::Address::Mailbox(m) => mailbox(out, m.name(), m.address()),
            mail_parser::Address::Group(g) => {
                out.extend_from_slice(b"(NIL NIL ");
                nstring(
                    out,
                    Some(g.name().map(display_name).unwrap_or_default().as_slice()),
                );
                out.extend_from_slice(b" NIL)");
                for m in g.mailboxes() {
                    mailbox(out, m.name(), m.address());
                }
                out.extend_from_slice(b"(NIL NIL NIL NIL)");
            }
        }
    }
    out.push(b')');
}

/// The ENVELOPE structure of a header block.
pub fn envelope(block: &[u8], out: &mut Vec<u8>) {
    let fields = fields(block);
    let parsed = mail_parser::MessageParser::new().parse(block);
    let m = parsed.as_ref();
    out.push(b'(');
    nstring(out, field(&fields, "Date"));
    out.push(b' ');
    nstring(out, field(&fields, "Subject"));
    let from = m.and_then(|m| m.from());
    for value in [
        from,
        m.and_then(|m| m.sender()).or(from),
        m.and_then(|m| m.reply_to()).or(from),
        m.and_then(|m| m.to()),
        m.and_then(|m| m.cc()),
        m.and_then(|m| m.bcc()),
    ] {
        out.push(b' ');
        addresses(out, value);
    }
    out.push(b' ');
    nstring(out, field(&fields, "In-Reply-To"));
    out.push(b' ');
    nstring(out, field(&fields, "Message-ID"));
    out.push(b')');
}

/// The Date header as seconds since 1970, for SENTBEFORE and friends.
pub fn sent_at(raw: &[u8]) -> Option<i64> {
    let (header, _) = split(raw, 0..raw.len());
    let fields = fields(&raw[header]);
    let date = std::str::from_utf8(field(&fields, "Date")?).ok()?;
    Some(mail_parser::DateTime::parse_rfc822(date)?.to_timestamp())
}

/// The header block of the stored message.
pub fn header(raw: &[u8]) -> &[u8] {
    let (header, _) = split(raw, 0..raw.len());
    &raw[header]
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIL: &[u8] = b"From: =?utf-8?q?Jos=C3=A9?= <jose@one.test>\r\n\
To: alice@one.test, Team: bob@two.test;\r\n\
Subject: Hello\r\n\
\x20there\r\n\
Message-ID: <m1@one.test>\r\n\
Content-Type: multipart/mixed; boundary=\"b1\"\r\n\
\r\n\
preamble\r\n\
--b1\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
Hi\r\nthere\r\n\
--b1\r\n\
Content-Type: message/rfc822\r\n\
Content-Disposition: attachment; filename=\"old.eml\"\r\n\
\r\n\
Subject: Inner\r\n\
\r\n\
Inner body\r\n\
--b1--\r\n";

    fn sp(text: &str) -> Section {
        use super::super::proto::{Command, Item, parse_line};
        let Ok((_, Command::Fetch(_, _, items))) = parse_line(&format!("x FETCH 1 BODY[{text}]"))
        else {
            panic!("{text}")
        };
        let Item::Section { section, .. } = items[0].clone() else {
            panic!()
        };
        section
    }

    #[test]
    fn finds_sections() {
        let mime = parse(MAIL);
        let get = |s: &str| mime.section(&sp(s)).map(|v| String::from_utf8(v).unwrap());
        assert_eq!(get("1").unwrap(), "Hi\r\nthere");
        assert_eq!(
            get("1.MIME").unwrap(),
            "Content-Type: text/plain; charset=utf-8\r\n\r\n"
        );
        assert_eq!(get("2.HEADER").unwrap(), "Subject: Inner\r\n\r\n");
        assert_eq!(get("2.TEXT").unwrap(), "Inner body");
        assert_eq!(get("2.1").unwrap(), "Inner body");
        assert_eq!(get("2").unwrap(), "Subject: Inner\r\n\r\nInner body");
        assert_eq!(
            get("HEADER.FIELDS (SUBJECT)").unwrap(),
            "Subject: Hello\r\n there\r\n\r\n"
        );
        assert!(
            get("HEADER.FIELDS.NOT (SUBJECT)")
                .unwrap()
                .starts_with("From:")
        );
        assert!(get("TEXT").unwrap().starts_with("preamble"));
        assert_eq!(get("").unwrap().as_bytes(), MAIL);
        assert!(get("3").is_none());
        assert!(get("1.2").is_none());
    }

    #[test]
    fn describes_structure_and_envelope() {
        let mut out = Vec::new();
        parse(MAIL).body_structure(&mut out, true);
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.starts_with(
                "((\"TEXT\" \"PLAIN\" (\"CHARSET\" \"utf-8\") NIL NIL \"7BIT\" 9 1 NIL NIL NIL NIL)"
            ),
            "{text}"
        );
        assert!(
            text.contains("\"MESSAGE\" \"RFC822\" NIL NIL NIL \"7BIT\" 28 (NIL \"Inner\""),
            "{text}"
        );
        assert!(
            text.contains("(\"ATTACHMENT\" (\"FILENAME\" \"old.eml\"))"),
            "{text}"
        );
        assert!(
            text.ends_with(" \"MIXED\" (\"BOUNDARY\" \"b1\") NIL NIL NIL)"),
            "{text}"
        );
        let mut env = Vec::new();
        envelope(header(MAIL), &mut env);
        let env = String::from_utf8(env).unwrap();
        assert_eq!(
            env,
            "(NIL \"Hello there\" ((\"=?utf-8?b?Sm9zw6k=?=\" NIL \"jose\" \"one.test\")) \
((\"=?utf-8?b?Sm9zw6k=?=\" NIL \"jose\" \"one.test\")) ((\"=?utf-8?b?Sm9zw6k=?=\" NIL \"jose\" \"one.test\")) \
((NIL NIL \"alice\" \"one.test\")(NIL NIL \"Team\" NIL)(NIL NIL \"bob\" \"two.test\")(NIL NIL NIL NIL)) NIL NIL NIL \"<m1@one.test>\")"
        );
    }

    #[test]
    fn survives_damaged_mail() {
        for raw in [
            &b""[..],
            b"no header end",
            b"Content-Type: multipart/mixed\r\n\r\nx",
            b"\r\nbody only",
        ] {
            let mime = parse(raw);
            let mut out = Vec::new();
            mime.body_structure(&mut out, true);
            assert!(out.starts_with(b"("));
            envelope(header(raw), &mut out);
        }
    }
}
