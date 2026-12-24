//! Each envelope recipient is committed independently. A staging record tracks
//! the object across the non-transactional filesystem/S3 write.
use crate::{
    db::{self, Tx, begin},
    storage::{Object, Store},
};
use anyhow::{Result, ensure};
use mail_parser::{Message, MessageParser};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::{env, sync::Arc};
use uuid::Uuid;

pub struct Receiver {
    pool: PgPool,
    store: Store,
    recovery_bytes: i64,
    runtime: tokio::runtime::Handle,
}

pub async fn receive() -> Result<()> {
    let recovery_bytes = env::var("FAY_RECOVERY_BYTES")
        .unwrap_or_else(|_| "67108864".into())
        .parse()?;
    ensure!(recovery_bytes >= 0, "negative recovery capacity");
    let receiver = Receiver {
        pool: db::runtime().await?,
        store: Store::configured()?,
        recovery_bytes,
        runtime: tokio::runtime::Handle::current(),
    };
    // Dedicated std threads run blocking socket sessions. Tokio drives DB and object I/O.
    crate::transport::listen(Some(Arc::new(receiver)))
}

pub fn parse(raw: &[u8]) -> Option<Message<'_>> {
    MessageParser::new()
        .max_depth(24)
        .max_parts(512)
        .max_encoded_nesting(2)
        .parse(raw)
}

fn field(value: Option<&str>) -> Option<String> {
    value.map(|s| s.chars().filter(|c| !c.is_control()).take(512).collect())
}

fn metadata(raw: &[u8]) -> Value {
    let Some(msg) = parse(raw) else {
        return json!({"from":null,"subject":null,"parse_warning":true,"attachments":[]});
    };
    let attachments:Vec<_>=msg.attachments().enumerate().map(|(i,part)| {
        let mime=part.content_type().map(|c|format!("{}/{}",c.ctype(),c.subtype().unwrap_or("octet-stream")));
        json!({"part":i,"name":field(part.attachment_name()),"content_type":field(mime.as_deref()),"size_bytes":part.decoded_len()})
    }).collect();
    let damaged = msg.parts().any(|p| {
        let multipart = p
            .content_type()
            .is_some_and(|t| t.ctype().eq_ignore_ascii_case("multipart"));
        p.has_problems()
            || (multipart && p.children().next().is_none())
            || (!p.is_multipart() && !p.decoded_checked().1.is_empty())
    });
    json!({"from":field(msg.from().and_then(|a|a.first()).and_then(|m|m.address())),
        "to":field(msg.to().and_then(|a|a.first()).and_then(|m|m.address())),
        "reply_to":field(msg.reply_to().and_then(|a|a.first()).and_then(|m|m.address())),
        "subject":field(msg.subject()),"message_id":field(msg.message_id()),
        "parse_warning":damaged,"attachments":attachments})
}

/// The Message-ID as stored for finding copies: lowercase, without brackets.
pub fn message_id(meta: &Value) -> Option<String> {
    let id = meta["message_id"]
        .as_str()?
        .trim()
        .trim_matches(|c| c == '<' || c == '>');
    (!id.is_empty() && id.len() <= 998).then(|| id.to_lowercase())
}

async fn duplicate(tx: &mut Tx, obj: &Object, sender: &str, hash: &[u8]) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM mail
        WHERE tenant_id=$1 AND mailbox_id=$2 AND checksum=$3 AND envelope_from=$4
        AND state IN ('ready','held','removing','removed') AND received_at>clock_timestamp()-interval '48 hours')",
    )
    .bind(obj.tenant)
    .bind(obj.mailbox)
    .bind(hash)
    .bind(sender)
    .fetch_one(&mut **tx)
    .await?)
}

impl Receiver {
    pub fn deliver(&self, recipient: &str, sender: &str, raw: &[u8]) -> &'static str {
        match self.runtime.block_on(self.ingest(recipient, sender, raw)) {
            Ok(status) => status,
            Err(e) => {
                // Do not put mail content, addresses or provider URLs in protocol replies.
                eprintln!(
                    "LMTP delivery deferred: {}",
                    if e.is::<sqlx::Error>() {
                        "database error"
                    } else {
                        "storage error"
                    }
                );
                "451 4.3.0 delivery temporarily unavailable"
            }
        }
    }

    async fn ingest(&self, recipient: &str, sender: &str, raw: &[u8]) -> Result<&'static str> {
        // Mail that only the catch-all takes is marked: it is never forwarded.
        let Some((tenant, mailbox)) =
            sqlx::query_as::<_, (Uuid, Uuid)>("SELECT * FROM fay_route($1)")
                .bind(recipient)
                .fetch_optional(&self.pool)
                .await?
        else {
            return Ok("451 4.1.1 no verified recipient mapping");
        };
        // A paused account past its grace period takes no new mail. Senders
        // retry and eventually get a bounce. Nothing is deleted.
        let mut tx = begin(&self.pool, tenant).await?;
        let (closed, caught): (bool, bool) = sqlx::query_as(
            "SELECT coalesce(paused_until<=now(),false),
            NOT EXISTS(SELECT 1 FROM mailboxes m WHERE m.tenant_id=$1 AND m.address=$2)
            AND NOT EXISTS(SELECT 1 FROM aliases a WHERE a.tenant_id=$1 AND a.address=$2)
            FROM tenants WHERE tenant_id=$1",
        )
        .bind(tenant)
        .bind(recipient)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        if closed {
            return Ok("451 4.2.1 mailbox temporarily unavailable");
        }
        keep(
            &self.pool,
            &self.store,
            self.recovery_bytes,
            tenant,
            mailbox,
            sender,
            raw,
            Some(caught),
        )
        .await
    }
}

/// Store a message in one mailbox, or hold it when the mailbox cannot take it.
/// Returns the LMTP reply. Storing the same message again within 48 hours does
/// nothing. `caught` is set for delivered mail, which may be forwarded, and true
/// when only the domain's catch-all took it.
#[allow(clippy::too_many_arguments)]
pub async fn keep(
    pool: &PgPool,
    store: &Store,
    recovery_bytes: i64,
    tenant: Uuid,
    mailbox: Uuid,
    sender: &str,
    raw: &[u8],
    caught: Option<bool>,
) -> Result<&'static str> {
    const OK: &str = "250 2.0.0 stored";
    {
        let obj = Object {
            tenant,
            mailbox,
            id: Uuid::new_v4(),
        };
        let size = raw.len() as i64;
        let hash = Sha256::digest(raw).to_vec();
        let mut tx = begin(pool, tenant).await?;
        if duplicate(&mut tx, &obj, sender, &hash).await? {
            return Ok(OK);
        }
        let meta = metadata(raw);
        sqlx::query("INSERT INTO mail(tenant_id,mailbox_id,object_id,backend,size_bytes,checksum,envelope_from,metadata,message_id,caught)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
            .bind(tenant).bind(mailbox).bind(obj.id).bind(store.name()).bind(size)
            .bind(&hash).bind(sender).bind(&meta).bind(message_id(&meta)).bind(caught).execute(&mut *tx).await?;
        tx.commit().await?;

        store.put(&obj, raw.to_vec()).await?;
        let mut tx = begin(pool, tenant).await?;
        sqlx::query("SELECT 1 FROM tenants WHERE tenant_id=$1 FOR UPDATE")
            .bind(tenant)
            .fetch_one(&mut *tx)
            .await?;
        // A concurrent retry might have committed while this object was uploading.
        let (state, status) = if duplicate(&mut tx, &obj, sender, &hash).await? {
            ("discard", OK)
        } else if promote(&mut tx, tenant, mailbox, obj.id).await? {
            tx.commit().await?;
            return Ok(OK);
        } else {
            let held:i64=sqlx::query_scalar("SELECT coalesce(sum(size_bytes),0)::bigint FROM mail WHERE tenant_id=$1 AND state='held'")
                .bind(tenant).fetch_one(&mut *tx).await?;
            if size > recovery_bytes - held {
                eprintln!("Recovery full for tenant {tenant}");
                ("discard", "452 4.2.2 recovery full")
            } else {
                eprintln!("Message held for tenant {tenant}, mailbox {mailbox}");
                ("held", "250 2.0.0 held for recovery")
            }
        };
        sqlx::query("UPDATE mail SET state=$4 WHERE tenant_id=$1 AND mailbox_id=$2 AND object_id=$3 AND state='uploading' RETURNING object_id")
            .bind(tenant).bind(mailbox).bind(obj.id).bind(state).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        // Never delete on an ambiguous commit. The cleanup command resolves stale attempts.
        if state == "discard" && store.delete(&obj).await.is_ok() {
            let mut tx = begin(pool, tenant).await?;
            forget(&mut tx, &obj).await?;
            tx.commit().await?;
        }
        Ok(status)
    }
}

/// A delivered message as it is now, wherever it was moved.
pub struct Stored {
    pub raw: Vec<u8>,
    pub subject: Option<String>,
    pub object: Uuid,
    pub folder: Option<Uuid>,
    pub flags: u8,
    pub date: i64,
}

/// Finds a mailbox's message by its checksum, which a move does not change.
/// None when it was deleted.
pub async fn stored(
    pool: &PgPool,
    store: &Store,
    tenant: Uuid,
    mailbox: Uuid,
    checksum: &[u8],
) -> Result<Option<Stored>> {
    type Row = (Uuid, String, Option<String>, Option<Uuid>, i16, i64);
    let mut tx = begin(pool, tenant).await?;
    let row: Option<Row> = sqlx::query_as(
        "SELECT object_id,backend,metadata->>'subject',folder_id,flags,
            floor(extract(epoch FROM coalesce(internal_date,received_at)))::bigint
        FROM mail WHERE tenant_id=$1 AND mailbox_id=$2 AND checksum=$3 AND state='ready'
        ORDER BY caught IS NULL,received_at LIMIT 1",
    )
    .bind(tenant)
    .bind(mailbox)
    .bind(checksum)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let Some((object, backend, subject, folder, flags, date)) = row else {
        return Ok(None);
    };
    ensure!(
        backend == store.name(),
        "a message is in {backend} storage, which is not in use"
    );
    let raw = store
        .get(&Object {
            tenant,
            mailbox,
            id: object,
        })
        .await?;
    ensure!(
        Sha256::digest(&raw)[..] == *checksum,
        "a stored message is damaged"
    );
    Ok(Some(Stored {
        raw,
        subject,
        object,
        folder,
        flags: flags as u8,
        date,
    }))
}

/// Stores a message in a folder (None: the INBOX) with the flags and date
/// given, for a mail app's upload, a copy or a sent copy. Returns its UID, or
/// None when the account or mailbox is full or the folder has gone.
///
/// With `replaces`, a move: the message with that stored object is removed
/// in the same transaction and its storage counts for the copy, so a move
/// needs no free space. None also when that message is already gone.
#[allow(clippy::too_many_arguments)]
pub async fn file(
    pool: &PgPool,
    store: &Store,
    tenant: Uuid,
    mailbox: Uuid,
    folder: Option<Uuid>,
    raw: &[u8],
    flags: u8,
    date: Option<i64>,
    replaces: Option<Uuid>,
) -> Result<Option<i64>> {
    store_in(
        pool, store, tenant, mailbox, folder, raw, flags, date, replaces, None,
    )
    .await
}

/// Stores a message copied from another provider. It creates no webhook or
/// push events, and adds storage packs only when `packs` allows it.
#[allow(clippy::too_many_arguments)]
pub async fn import(
    pool: &PgPool,
    store: &Store,
    tenant: Uuid,
    mailbox: Uuid,
    folder: Option<Uuid>,
    raw: &[u8],
    flags: u8,
    date: Option<i64>,
    packs: bool,
) -> Result<Option<i64>> {
    store_in(
        pool,
        store,
        tenant,
        mailbox,
        folder,
        raw,
        flags,
        date,
        None,
        Some(packs),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn store_in(
    pool: &PgPool,
    store: &Store,
    tenant: Uuid,
    mailbox: Uuid,
    folder: Option<Uuid>,
    raw: &[u8],
    flags: u8,
    date: Option<i64>,
    replaces: Option<Uuid>,
    imported: Option<bool>,
) -> Result<Option<i64>> {
    let obj = Object {
        tenant,
        mailbox,
        id: Uuid::new_v4(),
    };
    // Reading a large message takes a while, so not in a transaction.
    let meta = metadata(raw);
    let sum = Sha256::digest(raw).to_vec();
    let mut tx = begin(pool, tenant).await?;
    sqlx::query("INSERT INTO mail(tenant_id,mailbox_id,object_id,backend,size_bytes,checksum,envelope_from,metadata,folder_id,flags,internal_date,message_id)
        VALUES($1,$2,$3,$4,$5,$6,'',$7,$8,$9,to_timestamp($10),$11)")
        .bind(tenant).bind(mailbox).bind(obj.id).bind(store.name()).bind(raw.len() as i64)
        .bind(sum).bind(&meta).bind(folder).bind(flags as i16 & 31)
        .bind(date.map(|d| d as f64)).bind(message_id(&meta)).execute(&mut *tx).await?;
    tx.commit().await?;
    // A failed upload leaves an 'uploading' row, which cleanup discards later.
    store.put(&obj, raw.to_vec()).await?;
    let mut tx = begin(pool, tenant).await?;
    let mut source = None;
    if let Some(old) = replaces {
        sqlx::query("SELECT 1 FROM tenants WHERE tenant_id=$1 FOR UPDATE")
            .bind(tenant)
            .execute(&mut *tx)
            .await?;
        let modseq = crate::mailbox::bump(&mut tx, tenant, mailbox).await?;
        let row: Option<(i64, String)> = sqlx::query_as(
            "UPDATE mail SET state='removing',modseq=$4 WHERE tenant_id=$1 AND mailbox_id=$2
            AND object_id=$3 AND state='ready' RETURNING size_bytes,backend",
        )
        .bind(tenant)
        .bind(mailbox)
        .bind(old)
        .bind(modseq)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((size, backend)) = row {
            crate::mailbox::give_back(&mut tx, tenant, mailbox, size).await?;
            source = Some((old, backend));
        }
    }
    let promoted = match imported {
        Some(packs) => {
            sqlx::query_scalar("SELECT fay_promote_import($1,$2,$3,$4)")
                .bind(tenant)
                .bind(mailbox)
                .bind(obj.id)
                .bind(packs)
                .fetch_one(&mut *tx)
                .await?
        }
        None => {
            (replaces.is_none() || source.is_some())
                && promote(&mut tx, tenant, mailbox, obj.id).await?
        }
    };
    if promoted {
        let uid: i64 = sqlx::query_scalar(
            "SELECT email_id FROM mail WHERE tenant_id=$1 AND mailbox_id=$2 AND object_id=$3",
        )
        .bind(tenant)
        .bind(mailbox)
        .bind(obj.id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        if let Some(old) = source {
            crate::mailbox::forget(pool, store, tenant, mailbox, &[old]).await?;
        }
        return Ok(Some(uid));
    }
    // The original, if any, stays where it was.
    tx.rollback().await?;
    let mut tx = begin(pool, tenant).await?;
    sqlx::query("UPDATE mail SET state='discard' WHERE tenant_id=$1 AND mailbox_id=$2 AND object_id=$3 AND state='uploading'")
        .bind(tenant).bind(mailbox).bind(obj.id).execute(&mut *tx).await?;
    tx.commit().await?;
    if store.delete(&obj).await.is_ok() {
        let mut tx = begin(pool, tenant).await?;
        forget(&mut tx, &obj).await?;
        tx.commit().await?;
    }
    Ok(None)
}

pub async fn promote(
    tx: &mut Tx,
    tenant: Uuid,
    mailbox: Uuid,
    obj: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT fay_promote($1,$2,$3)")
        .bind(tenant)
        .bind(mailbox)
        .bind(obj)
        .fetch_one(&mut **tx)
        .await
}

async fn forget(tx: &mut Tx, obj: &Object) -> Result<()> {
    sqlx::query("DELETE FROM mail WHERE tenant_id=$1 AND mailbox_id=$2 AND object_id=$3 AND state='discard'")
        .bind(obj.tenant).bind(obj.mailbox).bind(obj.id).execute(&mut **tx).await?;
    Ok(())
}

pub async fn cleanup() -> Result<()> {
    let pool = db::operator().await?;
    let store = Store::configured()?;
    let abandoned: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(
        "UPDATE mail SET state='discard' WHERE backend=$1 AND
        (state='discard' OR (state='uploading' AND received_at<now()-interval '24 hours'))
        RETURNING tenant_id,mailbox_id,object_id",
    )
    .bind(store.name())
    .fetch_all(&pool)
    .await?;
    let mut removed = 0;
    for (tenant, mailbox, id) in abandoned {
        let obj = Object {
            tenant,
            mailbox,
            id,
        };
        store.delete(&obj).await?;
        let mut tx = pool.begin().await?;
        forget(&mut tx, &obj).await?;
        tx.commit().await?;
        removed += 1;
    }
    // Mail removed over IMAP whose stored copy the IMAP process did not delete.
    let leftover: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(
        "SELECT tenant_id,mailbox_id,object_id FROM mail WHERE backend=$1 AND state='removing'",
    )
    .bind(store.name())
    .fetch_all(&pool)
    .await?;
    for (tenant, mailbox, id) in &leftover {
        let obj = Object {
            tenant: *tenant,
            mailbox: *mailbox,
            id: *id,
        };
        store.delete(&obj).await?;
        sqlx::query("UPDATE mail SET state='removed' WHERE tenant_id=$1 AND mailbox_id=$2 AND object_id=$3 AND state='removing'")
            .bind(tenant)
            .bind(mailbox)
            .bind(id)
            .execute(&pool)
            .await?;
    }
    println!(
        "Removed {removed} abandoned uploads and {} deleted messages",
        leftover.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn damaged_multipart() {
        let raw =
            b"From: x@y.test\r\nContent-Type: multipart/mixed; boundary=missing\r\n\r\ninvalid\r\n";
        assert_eq!(metadata(raw)["parse_warning"], true);
    }
}
