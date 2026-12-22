//! Copying mail from another provider over IMAP (Phase 27).
pub mod client;
pub mod mbox;
pub mod worker;

use crate::imap::folders;
use client::{Client, Fail, Tok, tokens};
use serde::Serialize;
use std::env;

/// Messages larger than this are listed as too large instead of copied.
pub fn max_message() -> i64 {
    env::var("FAY_IMPORT_MAX_MESSAGE_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(50 * 1024 * 1024)
}

#[derive(Serialize, Clone, Copy)]
pub struct Preset {
    pub id: &'static str,
    pub label: &'static str,
    pub host: &'static str,
    pub port: u16,
    /// Shown under the provider picker.
    pub note: &'static str,
    /// How to create an app password.
    pub help: &'static str,
    /// How to turn IMAP on, where the provider has a switch for it.
    pub imap_help: &'static str,
    /// False when the provider no longer accepts app passwords.
    pub available: bool,
}

pub const PRESETS: [Preset; 8] = [
    Preset {
        id: "gmail",
        label: "Gmail",
        host: "imap.gmail.com",
        port: 993,
        note: "Gmail needs an app password: turn on 2-Step Verification, then create one in your Google Account. Gmail hands over about 2.5 GB a day, so a large mailbox takes several days. The import carries on by itself.",
        help: "https://support.google.com/accounts/answer/185833",
        imap_help: "https://support.google.com/mail/answer/7126229",
        available: true,
    },
    Preset {
        id: "yahoo",
        label: "Yahoo Mail",
        host: "imap.mail.yahoo.com",
        port: 993,
        note: "Yahoo needs an app password, created under Account security.",
        help: "https://help.yahoo.com/kb/SLN15241.html",
        imap_help: "https://help.yahoo.com/kb/SLN15241.html",
        available: true,
    },
    Preset {
        id: "aol",
        label: "AOL Mail",
        host: "imap.aol.com",
        port: 993,
        note: "AOL needs an app password, created under Account security.",
        help: "https://help.aol.com/articles/Create-and-manage-app-password",
        imap_help: "https://help.aol.com/articles/Create-and-manage-app-password",
        available: true,
    },
    Preset {
        id: "icloud",
        label: "iCloud Mail",
        host: "imap.mail.me.com",
        port: 993,
        note: "iCloud needs an app-specific password, created at account.apple.com.",
        help: "https://support.apple.com/en-us/102654",
        imap_help: "https://support.apple.com/en-us/102654",
        available: true,
    },
    Preset {
        id: "fastmail",
        label: "Fastmail",
        host: "imap.fastmail.com",
        port: 993,
        note: "Fastmail needs an app password with IMAP access, created under Settings, Privacy & Security.",
        help: "https://www.fastmail.help/hc/en-us/articles/360058752854",
        imap_help: "https://www.fastmail.help/hc/en-us/articles/360058752854",
        available: true,
    },
    Preset {
        id: "zoho",
        label: "Zoho Mail",
        host: "imap.zoho.com",
        port: 993,
        note: "Turn on IMAP access in Zoho Mail's settings, then create an app-specific password. Accounts in the EU use imap.zoho.eu: choose Another server.",
        help: "https://www.zoho.com/mail/help/imap-access.html",
        imap_help: "https://www.zoho.com/mail/help/imap-access.html",
        available: true,
    },
    Preset {
        id: "outlook",
        label: "Outlook.com or Microsoft 365",
        host: "outlook.office365.com",
        port: 993,
        note: "Microsoft accounts need Sign in with Microsoft, which FayMail does not support yet. Until then, add the account to a mail app and drag the folders into FayMail.",
        help: "",
        imap_help: "",
        available: false,
    },
    Preset {
        id: "other",
        label: "Another server",
        host: "",
        port: 993,
        note: "Enter the IMAP server your provider gives for mail apps. FayMail connects with TLS only.",
        help: "",
        imap_help: "",
        available: true,
    },
];

pub fn preset(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.id == id)
}

/// Whether this server runs imports at all. Hosted servers also need the
/// operator's switch, read from the database by the caller.
pub fn configured() -> bool {
    env::var("FAY_IMPORTS").as_deref() == Ok("on")
}

/// How many imports one account may run at once.
pub fn per_tenant() -> i64 {
    env::var("FAY_IMPORTS_PER_ACCOUNT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3)
}

/// One folder on the old server and where it goes.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Folder {
    /// The name exactly as the old server sends it.
    pub source: String,
    /// The name to show.
    pub name: String,
    /// The FayMail folder, as IMAP writes it. None: the INBOX.
    pub target: Option<String>,
    /// The FayMail folder's name to show.
    pub target_name: String,
    pub special: Option<&'static str>,
    pub selected: bool,
    /// Not copied as a folder (Gmail's Starred and Important).
    pub skipped: bool,
    pub position: i32,
    pub messages: i64,
    pub bytes: i64,
}

const SPECIAL_NAMES: [(&str, &[&str]); 5] = [
    (
        "sent",
        &["sent", "sent items", "sent messages", "sent mail"],
    ),
    ("drafts", &["drafts", "draft"]),
    (
        "trash",
        &["trash", "deleted items", "deleted messages", "bin"],
    ),
    (
        "junk",
        &[
            "junk",
            "spam",
            "junk e-mail",
            "junk email",
            "junk mail",
            "bulk mail",
        ],
    ),
    ("archive", &["archive", "archives"]),
];

fn special_name(kind: &str) -> &'static str {
    match kind {
        "sent" => "Sent",
        "drafts" => "Drafts",
        "trash" => "Trash",
        "junk" => "Junk",
        _ => "Archive",
    }
}

/// Maps a folder listed by the old server. `flags` are its LIST attributes.
pub fn map(source: &str, flags: &[String], delimiter: Option<char>) -> Option<Folder> {
    let has = |f: &str| flags.iter().any(|x| x.eq_ignore_ascii_case(f));
    if has("\\Noselect") || has("\\NonExistent") {
        return None;
    }
    let display = folders::decode(source.as_bytes()).unwrap_or_else(|| source.to_string());
    let mut folder = Folder {
        source: source.to_string(),
        name: display.clone(),
        target: None,
        target_name: "Inbox".into(),
        special: None,
        selected: true,
        skipped: false,
        position: 0,
        messages: 0,
        bytes: 0,
    };
    if source.eq_ignore_ascii_case("INBOX") {
        return Some(folder);
    }
    let by_flag = [
        ("\\Sent", "sent"),
        ("\\Drafts", "drafts"),
        ("\\Trash", "trash"),
        ("\\Junk", "junk"),
        ("\\Archive", "archive"),
        ("\\All", "all"),
    ]
    .into_iter()
    .find(|(f, _)| has(f))
    .map(|(_, k)| k);
    if by_flag.is_none() && (has("\\Flagged") || has("\\Important")) {
        folder.skipped = true;
        folder.selected = false;
        folder.target_name = String::new();
        folder.position = i32::MAX;
        return Some(folder);
    }
    // "INBOX.Sent" on Courier-style servers, "INBOX/Projects" on others.
    let parts: Vec<&str> = match delimiter {
        Some(d) => display.split(d).collect(),
        None => vec![display.as_str()],
    };
    let parts: Vec<&str> = if parts.len() > 1 && parts[0].eq_ignore_ascii_case("INBOX") {
        parts[1..].to_vec()
    } else {
        parts
    };
    let leaf = parts.last().copied().unwrap_or_default().to_lowercase();
    let by_name = || {
        (parts.len() == 1 || display.starts_with("[Gmail]") || display.starts_with("[Google Mail]"))
            .then(|| {
                SPECIAL_NAMES
                    .iter()
                    .find(|(_, names)| names.contains(&leaf.as_str()))
                    .map(|(k, _)| *k)
            })
            .flatten()
    };
    match by_flag.or_else(by_name) {
        Some(kind) => {
            let ours = if kind == "all" { "archive" } else { kind };
            folder.special = Some(kind);
            folder.target_name = if kind == "all" {
                "Archive, for mail in no other folder".into()
            } else {
                special_name(ours).into()
            };
            folder.target = Some(special_name(ours).into());
            folder.selected = !matches!(kind, "junk" | "trash");
            folder.position = match kind {
                "sent" => 1,
                "drafts" => 2,
                "junk" => 1_000_000,
                "trash" => 1_000_001,
                "archive" => 1_000_002,
                _ => 1_000_003,
            };
        }
        None => {
            let clean: Vec<String> = parts
                .iter()
                .map(|p| {
                    p.chars()
                        .map(|c| {
                            if c.is_control() || c == '*' || c == '%' || c == '/' {
                                '_'
                            } else {
                                c
                            }
                        })
                        .collect::<String>()
                        .trim()
                        .to_string()
                })
                .filter(|p| !p.is_empty())
                .collect();
            let mut name = clean.join("/");
            if name.is_empty()
                || name.eq_ignore_ascii_case("INBOX")
                || name.to_ascii_uppercase().starts_with("INBOX/")
            {
                name = format!("Old {name}").trim().to_string();
            }
            let mut encoded = folders::encode(&name);
            while encoded.len() > 200 {
                name.pop();
                encoded = folders::encode(name.trim_end_matches('/'));
            }
            folder.target_name = name;
            folder.target = Some(encoded);
            folder.position = 10;
        }
    }
    Some(folder)
}

/// Sorts folders in the order they are copied: Inbox, Sent, Drafts, other
/// folders by name, then Junk, Trash and archives, so a message held in several
/// folders lands in the first one.
pub fn order(folders: &mut [Folder]) {
    folders.sort_by(|a, b| {
        a.position
            .cmp(&b.position)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    for (i, f) in folders.iter_mut().enumerate() {
        if !f.skipped {
            f.position = i as i32;
        }
    }
}

/// Lists the folders of a signed-in connection, mapped, with counts and sizes.
pub async fn list(conn: &mut Client) -> client::Result<Vec<Folder>> {
    let reply = conn.run("LIST \"\" \"*\"").await?;
    let mut found = vec![];
    for line in &reply.untagged {
        let Some(t) = tokens(line) else { continue };
        if t.len() < 4 || !t[0].is("LIST") {
            continue;
        }
        let Tok::List(flags) = &t[1] else { continue };
        let flags: Vec<String> = flags.iter().filter_map(Tok::text).collect();
        let delimiter = t[2].text().and_then(|d| d.chars().next());
        let Some(name) = t[3].text() else { continue };
        if let Some(folder) = map(&name, &flags, delimiter) {
            found.push(folder);
        }
    }
    if !found.iter().any(|f| f.target.is_none() && !f.skipped) {
        found.push(map("INBOX", &[], None).expect("inbox"));
    }
    for folder in found.iter_mut().filter(|f| !f.skipped) {
        let sizes = sizes(conn, &folder.source).await?;
        folder.messages = sizes.0;
        folder.bytes = sizes.1;
    }
    order(&mut found);
    Ok(found)
}

/// Opens a folder read-only. Returns its UIDVALIDITY and message count.
pub async fn examine(conn: &mut Client, source: &str) -> client::Result<(i64, i64)> {
    let reply = conn
        .send(&[client::Part::Text("EXAMINE "), client::Part::Str(source)])
        .await?;
    let mut validity = None;
    let mut exists = 0;
    for line in &reply.untagged {
        let text = String::from_utf8_lossy(line);
        if let Some(v) = client::code(&text, "UIDVALIDITY") {
            validity = Some(v);
        }
        let mut words = text.trim_end().splitn(3, ' ');
        if let (Some("*"), Some(n), Some(w)) = (words.next(), words.next(), words.next())
            && w.eq_ignore_ascii_case("EXISTS")
        {
            exists = n.parse().unwrap_or(0);
        }
    }
    let validity = validity
        .or_else(|| client::code(&reply.text, "UIDVALIDITY"))
        .unwrap_or(0);
    Ok((validity, exists))
}

async fn sizes(conn: &mut Client, source: &str) -> client::Result<(i64, i64)> {
    let (_, exists) = examine(conn, source).await?;
    if exists == 0 {
        return Ok((0, 0));
    }
    let reply = conn.run("FETCH 1:* (RFC822.SIZE)").await?;
    let mut count = 0;
    let mut bytes = 0;
    for line in &reply.untagged {
        let Some(t) = tokens(line) else { continue };
        if t.len() < 3 || !t[1].is("FETCH") {
            continue;
        }
        let Tok::List(items) = &t[2] else { continue };
        if let Some(size) = value(items, "RFC822.SIZE").and_then(Tok::number) {
            count += 1;
            bytes += size;
        }
    }
    Ok((count, bytes))
}

/// The value after `key` in a FETCH item list. Keys starting with `BODY[`
/// match any section.
pub fn value<'a>(items: &'a [Tok], key: &str) -> Option<&'a Tok> {
    items.chunks(2).find_map(|pair| match pair {
        [k, v] => {
            let name = k.text()?;
            let hit = if key.ends_with('[') {
                name.to_ascii_uppercase().starts_with(key)
            } else {
                name.eq_ignore_ascii_case(key)
            };
            hit.then_some(v)
        }
        _ => None,
    })
}

/// A header's value from a block of header lines, unfolded.
pub fn header(block: &[u8], name: &str) -> Option<String> {
    let text = String::from_utf8_lossy(block);
    let mut found: Option<String> = None;
    for line in text.split('\n') {
        let line = line.trim_end_matches('\r');
        if line.starts_with([' ', '\t']) {
            if let Some(v) = found.as_mut() {
                v.push(' ');
                v.push_str(line.trim());
            }
            continue;
        }
        if found.is_some() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case(name)
        {
            found = Some(v.trim().to_string());
        }
    }
    found
}

/// The Message-ID as FayMail stores it: lowercase, no angle brackets.
pub fn message_id(block: &[u8]) -> Option<String> {
    let id = header(block, "Message-ID")?;
    let id = id
        .split_whitespace()
        .next()?
        .trim_matches(|c| c == '<' || c == '>');
    (!id.is_empty() && id.len() <= 998).then(|| id.to_lowercase())
}

/// A header value with its encoded words (=?UTF-8?Q?...?=) decoded.
pub fn decode_words(raw: &str) -> String {
    let message = format!("Subject: {raw}\r\n\r\n");
    crate::inbox::parse(message.as_bytes())
        .and_then(|m| m.subject().map(str::to_string))
        .unwrap_or_else(|| raw.to_string())
}

/// A subject for the failures list, decoded where it uses encoded words.
pub fn subject(block: &[u8]) -> Option<String> {
    let raw = header(block, "Subject")?;
    let decoded = decode_words(&raw);
    Some(
        decoded
            .chars()
            .filter(|c| !c.is_control())
            .take(300)
            .collect(),
    )
}

/// What a failed sign-in means for the person, with the provider's help page.
/// What went wrong while an import ran, in plain words, and the old server's
/// own reply for a Details toggle. Sentences FayMail wrote itself need none.
pub fn plain(fail: &Fail) -> (String, Option<String>) {
    let other = PRESETS
        .iter()
        .find(|p| p.id == "other")
        .expect("other preset");
    let (_, message, _) = advice(other, fail);
    let message = message.replacen("The server", "The old server", 1);
    match fail {
        Fail::Refused(_) => (message, None),
        _ => {
            let raw = fail.to_string();
            (message, Some(raw).filter(|r| !r.is_empty()))
        }
    }
}

pub fn advice(preset: &Preset, fail: &Fail) -> (&'static str, String, &'static str) {
    let label = if preset.id == "other" {
        "The server"
    } else {
        preset.label
    };
    match fail {
        Fail::Login(_) => (
            "import_login_failed",
            format!(
                "{label} did not accept the address and app password. Use an app password, not your normal password."
            ),
            preset.help,
        ),
        Fail::ImapOff(_) => (
            "import_imap_off",
            format!(
                "IMAP is turned off for this account. Turn it on in {}, then try again.",
                if preset.id == "other" {
                    "the provider's settings".to_string()
                } else {
                    format!("{}'s settings", preset.label)
                }
            ),
            preset.imap_help,
        ),
        Fail::Limit(_) => (
            "import_provider_limit",
            format!("{label} is limiting connections right now. Try again in a few minutes."),
            "",
        ),
        Fail::Refused(why) => ("import_server_refused", (*why).to_string(), ""),
        Fail::Tls(_) => (
            "import_certificate",
            "The server's certificate could not be verified, so FayMail did not send the password."
                .into(),
            "",
        ),
        Fail::Network(_) => (
            "import_unreachable",
            format!("{label} could not be reached. Check the server name and try again."),
            "",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn flags(f: &[&str]) -> Vec<String> {
        f.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn gmail_layout() {
        let mut all = vec![
            map("INBOX", &[], Some('/')).unwrap(),
            map(
                "[Gmail]/All Mail",
                &flags(&["\\All", "\\HasNoChildren"]),
                Some('/'),
            )
            .unwrap(),
            map("[Gmail]/Sent Mail", &flags(&["\\Sent"]), Some('/')).unwrap(),
            map("[Gmail]/Starred", &flags(&["\\Flagged"]), Some('/')).unwrap(),
            map("[Gmail]/Spam", &flags(&["\\Junk"]), Some('/')).unwrap(),
            map("Projects/2025", &[], Some('/')).unwrap(),
            map("Receipts", &[], Some('/')).unwrap(),
        ];
        assert!(map("[Gmail]", &flags(&["\\Noselect"]), Some('/')).is_none());
        order(&mut all);
        let names: Vec<_> = all.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "INBOX",
                "[Gmail]/Sent Mail",
                "Projects/2025",
                "Receipts",
                "[Gmail]/Spam",
                "[Gmail]/All Mail",
                "[Gmail]/Starred"
            ]
        );
        assert_eq!(all[1].target.as_deref(), Some("Sent"));
        assert_eq!(all[2].target.as_deref(), Some("Projects/2025"));
        assert!(!all[4].selected);
        assert_eq!(all[5].target.as_deref(), Some("Archive"));
        assert!(all[6].skipped);
    }

    #[test]
    fn other_layouts() {
        let sent = map("INBOX.Sent Items", &[], Some('.')).unwrap();
        assert_eq!(sent.special, Some("sent"));
        let nested = map("INBOX.Clients.Acme", &[], Some('.')).unwrap();
        assert_eq!(nested.target.as_deref(), Some("Clients/Acme"));
        let odd = map("Weird*Name", &[], Some('/')).unwrap();
        assert_eq!(odd.target.as_deref(), Some("Weird_Name"));
        let utf = map("Caf&AOk-", &[], Some('/')).unwrap();
        assert_eq!(utf.name, "Café");
        assert_eq!(utf.target.as_deref(), Some("Caf&AOk-"));
        // A nested folder called Sent is not the Sent folder.
        assert_eq!(map("Clients/Sent", &[], Some('/')).unwrap().special, None);
    }

    #[test]
    fn headers() {
        let block =
            b"Subject: =?utf-8?q?Caf=C3=A9?=\r\n report\r\nMessage-ID:\r\n <AbC@x.test>\r\n\r\n";
        assert_eq!(message_id(block).as_deref(), Some("abc@x.test"));
        assert_eq!(subject(block).as_deref(), Some("Café report"));
        assert_eq!(message_id(b"Subject: x\r\n\r\n"), None);
    }
}
