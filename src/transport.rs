//! Private LMTP receiver and optional offline SMTP fixtures.
use crate::inbox::Receiver;
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        fs::FileTypeExt,
        net::{UnixListener, UnixStream},
    },
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};
use tempfile::NamedTempFile;

const MAX: usize = 14 * 1024 * 1024;
/// Each session can hold one whole message in memory.
const MAX_SESSIONS: usize = 8;

/// Frees its place when the session ends, even after a panic.
struct Slot(Arc<AtomicUsize>);
impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub fn serve() -> Result<()> {
    listen(None)
}

pub fn listen(receiver: Option<Arc<Receiver>>) -> Result<()> {
    let dir = Path::new(".local/sockets");
    fs::create_dir_all(dir)?;
    let mut listeners = vec![];
    for name in ["inbox", "ses", "resend"] {
        if receiver.is_some() && name != "inbox" {
            continue;
        }
        let path = dir.join(format!("{name}.sock"));
        if let Ok(meta) = path.symlink_metadata() {
            ensure!(
                meta.file_type().is_socket() && UnixStream::connect(&path).is_err(),
                "path in use: {}",
                path.display()
            );
            fs::remove_file(&path)?;
        }
        listeners.push((name, UnixListener::bind(path)?));
    }
    thread::scope(|scope| {
        for (name, listener) in listeners {
            let receiver = receiver.clone();
            scope.spawn(move || {
                let count = Arc::new(AtomicUsize::new(0));
                loop {
                    // Further connections wait in the socket backlog. Closing them
                    // would make Maddy hold their mail until its next retry.
                    while count.load(Ordering::Relaxed) >= MAX_SESSIONS {
                        thread::sleep(Duration::from_millis(5));
                    }
                    let Ok((stream, _)) = listener.accept() else {
                        thread::sleep(Duration::from_millis(100));
                        continue;
                    };
                    let slot = Slot(count.clone());
                    slot.0.fetch_add(1, Ordering::Relaxed);
                    let receiver = receiver.clone();
                    thread::spawn(move || {
                        let _slot = slot;
                        if let Err(err) = session(name, stream, receiver.as_deref()) {
                            eprintln!("{name}: {err}")
                        }
                    });
                }
            });
        }
    });
    Ok(())
}

fn line(reader: &mut impl BufRead) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(65537).read_until(b'\n', &mut bytes)?;
    ensure!(
        bytes.len() <= 65536 && bytes.ends_with(b"\r\n"),
        "invalid or truncated line"
    );
    Ok(bytes)
}

fn data(reader: &mut impl BufRead) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let bytes = line(reader)?;
        if bytes == b".\r\n" {
            return Ok(body);
        }
        let part = bytes.strip_prefix(b".").unwrap_or(&bytes);
        ensure!(body.len() + part.len() <= MAX, "too large");
        body.extend_from_slice(part);
    }
}

fn address<'a>(raw: &'a str, prefix: &str) -> Option<&'a str> {
    let value = raw.get(prefix.len()..)?.trim_start().strip_prefix('<')?;
    let (addr, tail) = value.split_once('>')?;
    (tail.is_empty() || tail.starts_with(' ')).then_some(addr)
}

// Record only complete transactions. Each recipient has a separate fixture directory.
fn capture(sink: &str, recipient: &str, raw: &[u8]) -> Result<()> {
    ensure!(super::valid_address(recipient), "invalid fixture recipient");
    let dir = Path::new(".local/capture").join(sink).join(recipient);
    fs::create_dir_all(&dir)?;
    let hash = format!("{:x}", Sha256::digest(raw));
    let mut file = NamedTempFile::new_in(&dir)?;
    file.write_all(raw)?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(dir.join(format!("{hash}.eml"))) {
        Ok(_) => (),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    }
    let mut attempts = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("attempts"))?;
    writeln!(attempts, "{hash}")?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn session(sink: &str, mut out: UnixStream, receiver: Option<&Receiver>) -> Result<()> {
    out.set_read_timeout(Some(Duration::from_secs(30)))?;
    out.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut input = BufReader::new(out.try_clone()?);
    let lmtp = sink == "inbox";
    let mut greeted = false;
    let mut mail = false;
    let mut sender = String::new();
    let mut recipients = Vec::<String>::new();
    out.write_all(b"220 faymail.local ready\r\n")?;
    loop {
        let bytes = line(&mut input)?;
        let raw = std::str::from_utf8(&bytes[..bytes.len() - 2])?;
        let cmd = raw.to_ascii_uppercase();
        let reply = match cmd.as_str() {
            "QUIT" => {
                out.write_all(b"221 bye\r\n")?;
                return Ok(());
            }
            "NOOP" => "250 ok",
            "RSET" => {
                mail = false;
                recipients.clear();
                "250 reset"
            }
            _ if cmd.starts_with(if lmtp { "LHLO " } else { "EHLO " }) => {
                greeted = true;
                mail = false;
                recipients.clear();
                "250-faymail.local\r\n250-8BITMIME\r\n250 PIPELINING"
            }
            _ if greeted
                && !mail
                && cmd.starts_with("MAIL FROM:")
                && address(raw, "MAIL FROM:").is_some() =>
            {
                sender = address(raw, "MAIL FROM:").unwrap().to_owned();
                if sender.len() > 320 || sender.contains('\0') {
                    out.write_all(b"501 invalid sender\r\n")?;
                    continue;
                }
                mail = true;
                "250 sender"
            }
            _ if mail && cmd.starts_with("RCPT TO:") => {
                if let Some(addr) = address(raw, "RCPT TO:")
                    .map(str::to_ascii_lowercase)
                    .filter(|s| super::valid_address(s))
                {
                    if recipients.len() >= 100 {
                        "452 too many recipients"
                    } else {
                        recipients.push(addr);
                        "250 recipient"
                    }
                } else {
                    "550 invalid recipient"
                }
            }
            "DATA" if !recipients.is_empty() => {
                out.write_all(b"354 end with dot\r\n")?;
                let body = data(&mut input)?;
                let mut status = "250 accepted";
                for rcpt in recipients.drain(..) {
                    if let Some(receiver) = receiver {
                        let code = receiver.deliver(&rcpt, &sender, &body);
                        write!(out, "{code}\r\n")?;
                        continue;
                    }
                    // Local fault injection for the integration suite.
                    let marker = Path::new(".local").join(format!("{sink}-{rcpt}"));
                    let code = if marker.with_added_extension("reject").exists() {
                        "550 rejected"
                    } else if let Err(e) = capture(sink, &rcpt, &body) {
                        eprintln!("{sink}: {e}");
                        "451 storage failure"
                    } else if marker.with_added_extension("defer").exists() {
                        "451 retry"
                    } else {
                        "250 accepted"
                    };
                    if lmtp {
                        write!(out, "{code}\r\n")?
                    } else if !code.starts_with("250") {
                        status = code
                    }
                }
                mail = false;
                if lmtp {
                    continue;
                }
                status
            }
            _ => "503 bad sequence",
        };
        write!(out, "{reply}\r\n")?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn transparent_data() {
        assert_eq!(
            data(&mut &b"..hi\r\n\xff\r\n.\r\n"[..]).unwrap(),
            b".hi\r\n\xff\r\n"
        );
        assert!(data(&mut &b"partial\r\n"[..]).is_err());
    }
}
