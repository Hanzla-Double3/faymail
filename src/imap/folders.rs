//! Folder names. IMAP sends them in modified UTF-7 (RFC 3501 5.1.3) with "/"
//! between levels; FayMail stores them as sent and decodes them for people.

/// Most folders a mailbox may have.
pub const MAX_FOLDERS: i64 = 500;

pub fn is_inbox(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b"INBOX")
}

/// A folder name FayMail can store: printable ASCII without wildcards, no
/// empty levels, at most 200 bytes, and nothing inside the INBOX.
pub fn valid(name: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && name
            .iter()
            .all(|b| (0x20..0x7f).contains(b) && *b != b'*' && *b != b'%')
        && !name.starts_with(b"/")
        && !name.ends_with(b"/")
        && !name.windows(2).any(|w| w == b"//")
        && !is_inbox(name)
        && !(name.len() > 6 && is_inbox(&name[..5]) && name[5] == b'/')
        && decode(name).is_some()
}

/// The levels above a name, outermost first: "a/b/c" gives "a", "a/b".
pub fn parents(name: &str) -> Vec<&str> {
    name.match_indices('/').map(|(i, _)| &name[..i]).collect()
}

/// Whether `child` is inside `parent`, at any depth. Case is ignored, as for
/// folder names everywhere in FayMail.
pub fn inside(child: &str, parent: &str) -> bool {
    child.len() > parent.len() + 1
        && child.as_bytes()[parent.len()] == b'/'
        && child[..parent.len()].eq_ignore_ascii_case(parent)
}

/// The LIST attribute of a special-use folder.
pub fn attribute(special: &str) -> &'static str {
    match special {
        "sent" => "\\Sent",
        "drafts" => "\\Drafts",
        "archive" => "\\Archive",
        "junk" => "\\Junk",
        _ => "\\Trash",
    }
}

/// Text as a modified UTF-7 name (RFC 3501 section 5.1.3).
pub fn encode(text: &str) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+,";
    let mut out = String::new();
    let mut units: Vec<u16> = Vec::new();
    let flush = |units: &mut Vec<u16>, out: &mut String| {
        if units.is_empty() {
            return;
        }
        out.push('&');
        let (mut bits, mut count) = (0u32, 0);
        for unit in units.drain(..) {
            bits = (bits << 16) | unit as u32;
            count += 16;
            while count >= 6 {
                count -= 6;
                out.push(ALPHABET[((bits >> count) & 63) as usize] as char);
            }
            bits &= (1 << count) - 1;
        }
        if count > 0 {
            out.push(ALPHABET[((bits << (6 - count)) & 63) as usize] as char);
        }
        out.push('-');
    };
    for c in text.chars() {
        if (' '..='~').contains(&c) {
            flush(&mut units, &mut out);
            match c {
                '&' => out.push_str("&-"),
                _ => out.push(c),
            }
        } else {
            units.extend(c.encode_utf16(&mut [0; 2]).iter());
        }
    }
    flush(&mut units, &mut out);
    out
}

/// A modified UTF-7 name as text, or None when it is not valid.
pub fn decode(name: &[u8]) -> Option<String> {
    let mut out = String::new();
    let mut i = 0;
    while i < name.len() {
        let b = name[i];
        if b != b'&' {
            out.push(b as char);
            i += 1;
            continue;
        }
        let end = i + 1 + name[i + 1..].iter().position(|c| *c == b'-')?;
        let chunk = &name[i + 1..end];
        if chunk.is_empty() {
            out.push('&');
        } else {
            let mut bits = 0u32;
            let mut count = 0;
            let mut units = Vec::new();
            for c in chunk {
                let v = match c {
                    b'A'..=b'Z' => c - b'A',
                    b'a'..=b'z' => c - b'a' + 26,
                    b'0'..=b'9' => c - b'0' + 52,
                    b'+' => 62,
                    b',' => 63,
                    _ => return None,
                } as u32;
                bits = (bits << 6) | v;
                count += 6;
                if count >= 16 {
                    count -= 16;
                    units.push((bits >> count) as u16);
                    bits &= (1 << count) - 1;
                }
            }
            out.push_str(&String::from_utf16(&units).ok()?);
        }
        i = end + 1;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_names() {
        assert!(valid(b"Work/2026"));
        assert!(valid(b"Re&AOk-sum&AOk-"));
        for bad in [
            &b""[..],
            b"/a",
            b"a/",
            b"a//b",
            b"INBOX",
            b"inbox/x",
            b"a*",
            b"b%",
            b"caf\xc3\xa9",
            b"&Jjo",
        ] {
            assert!(!valid(bad), "{bad:?}");
        }
        assert!(valid(b"INBOXES"));
        assert_eq!(parents("a/b/c"), vec!["a", "a/b"]);
        assert!(
            inside("Work/2026/Q1", "work")
                && !inside("Workshop", "Work")
                && !inside("Work", "Work")
        );
    }

    #[test]
    fn decodes_modified_utf7() {
        assert_eq!(decode(b"R&AOk-sum&AOk-").as_deref(), Some("Résumé"));
        assert_eq!(decode(b"Tom &- Jerry").as_deref(), Some("Tom & Jerry"));
        assert_eq!(decode(b"&ZeVnLIqe-").as_deref(), Some("日本語"));
        assert_eq!(decode(b"&Jjo"), None);
        for text in ["Résumé", "Tom & Jerry", "日本語", "Work/2026 – Q1", "😀 x"] {
            assert_eq!(decode(encode(text).as_bytes()).as_deref(), Some(text));
        }
        assert_eq!(encode("Résumé"), "R&AOk-sum&AOk-");
        assert_eq!(encode("日本語"), "&ZeVnLIqe-");
    }
}
