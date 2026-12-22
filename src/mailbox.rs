//! Changes to a mailbox's folders and messages, shared by IMAP and the API.
//! Names are as IMAP sends them: modified UTF-7, with "/" between levels.
use crate::{
    db::{self, Tx},
    imap::folders,
    storage::{Object, Store},
};
use anyhow::Result;
use sqlx::PgPool;
use uuid::Uuid;

/// Why a folder change was refused.
#[derive(Debug, PartialEq)]
pub enum Refusal {
    /// Another folder, or the INBOX, has this name.
    Exists,
    /// Not a name folders may have.
    Invalid,
    /// The mailbox has as many folders as it may.
    Limit,
    /// Sent, Drafts, Archive, Junk and Trash stay.
    Special,
    /// Delete the folders inside it first.
    Children,
    /// A folder cannot go inside itself.
    Itself,
    /// A folder inside would get a name that is too long.
    TooLong,
}

pub type Outcome = Result<Result<(), Refusal>>;

/// Creates the levels above a name that do not exist yet.
async fn parents(tx: &mut Tx, tenant: Uuid, mailbox: Uuid, name: &str) -> Result<()> {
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

/// Creates a folder and any missing levels above it. A trailing "/" only
/// says that folders may go inside.
pub async fn create(tx: &mut Tx, tenant: Uuid, mailbox: Uuid, name: &[u8]) -> Outcome {
    let name = name.strip_suffix(b"/").unwrap_or(name);
    if folders::is_inbox(name) {
        return Ok(Err(Refusal::Exists));
    }
    if !folders::valid(name) {
        return Ok(Err(Refusal::Invalid));
    }
    let name = String::from_utf8_lossy(name).into_owned();
    let (count, exists): (i64, bool) = sqlx::query_as(
        "SELECT count(*),bool_or(lower(name)=lower($3)) IS TRUE FROM folders WHERE tenant_id=$1 AND mailbox_id=$2",
    )
    .bind(tenant)
    .bind(mailbox)
    .bind(&name)
    .fetch_one(&mut **tx)
    .await?;
    if exists {
        return Ok(Err(Refusal::Exists));
    }
    if count + folders::parents(&name).len() as i64 >= folders::MAX_FOLDERS {
        return Ok(Err(Refusal::Limit));
    }
    parents(tx, tenant, mailbox, &name).await?;
    sqlx::query("INSERT INTO folders(tenant_id,mailbox_id,name) VALUES($1,$2,$3)")
        .bind(tenant)
        .bind(mailbox)
        .bind(&name)
        .execute(&mut **tx)
        .await?;
    Ok(Ok(()))
}

/// Renames a folder with the folders inside it.
pub async fn rename(
    tx: &mut Tx,
    tenant: Uuid,
    mailbox: Uuid,
    from: &str,
    special: bool,
    to: &[u8],
) -> Outcome {
    let to = to.strip_suffix(b"/").unwrap_or(to);
    if folders::is_inbox(to) {
        return Ok(Err(Refusal::Exists));
    }
    if !folders::valid(to) {
        return Ok(Err(Refusal::Invalid));
    }
    if special {
        return Ok(Err(Refusal::Special));
    }
    let to = String::from_utf8_lossy(to).into_owned();
    if folders::inside(&to, from) {
        return Ok(Err(Refusal::Itself));
    }
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM folders WHERE tenant_id=$1 AND mailbox_id=$2 FOR UPDATE",
    )
    .bind(tenant)
    .bind(mailbox)
    .fetch_all(&mut **tx)
    .await?;
    let moving: Vec<&String> = names
        .iter()
        .filter(|n| n.eq_ignore_ascii_case(from) || folders::inside(n, from))
        .collect();
    let renamed: Vec<String> = moving
        .iter()
        .map(|n| format!("{to}{}", &n[from.len()..]))
        .collect();
    let clash = names
        .iter()
        .any(|n| !moving.contains(&n) && renamed.iter().any(|r| r.eq_ignore_ascii_case(n)));
    if clash {
        return Ok(Err(Refusal::Exists));
    }
    if renamed.iter().any(|r| r.len() > 200) {
        return Ok(Err(Refusal::TooLong));
    }
    for (old, new) in moving.iter().zip(&renamed) {
        sqlx::query("UPDATE folders SET name=$4 WHERE tenant_id=$1 AND mailbox_id=$2 AND name=$3")
            .bind(tenant)
            .bind(mailbox)
            .bind(old.as_str())
            .bind(new)
            .execute(&mut **tx)
            .await?;
    }
    parents(tx, tenant, mailbox, &to).await?;
    Ok(Ok(()))
}

/// Deletes a folder, then its mail, returning the storage.
pub async fn delete(
    pool: &PgPool,
    store: &Store,
    tenant: Uuid,
    mailbox: Uuid,
    folder: Uuid,
) -> Outcome {
    let mut tx = db::begin(pool, tenant).await?;
    sqlx::query("SELECT 1 FROM tenants WHERE tenant_id=$1 FOR UPDATE")
        .bind(tenant)
        .execute(&mut *tx)
        .await?;
    let Some((name, special)): Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT name,special FROM folders WHERE tenant_id=$1 AND mailbox_id=$2 AND folder_id=$3",
    )
    .bind(tenant)
    .bind(mailbox)
    .bind(folder)
    .fetch_optional(&mut *tx)
    .await?
    else {
        // Already gone.
        return Ok(Ok(()));
    };
    if special.is_some() {
        return Ok(Err(Refusal::Special));
    }
    let names: Vec<String> =
        sqlx::query_scalar("SELECT name FROM folders WHERE tenant_id=$1 AND mailbox_id=$2")
            .bind(tenant)
            .bind(mailbox)
            .fetch_all(&mut *tx)
            .await?;
    if names.iter().any(|n| folders::inside(n, &name)) {
        return Ok(Err(Refusal::Children));
    }
    // Gone first, so nothing new can be filed into it; then its mail.
    sqlx::query("DELETE FROM folders WHERE tenant_id=$1 AND mailbox_id=$2 AND folder_id=$3")
        .bind(tenant)
        .bind(mailbox)
        .bind(folder)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    remove(pool, store, tenant, mailbox, Some(folder), None, true).await?;
    Ok(Ok(()))
}

/// Removes messages of a folder (None: the INBOX): those marked deleted, or
/// all when `any`, within `only` when given. Their quota is returned at once
/// and their stored copies are deleted afterwards. Returns the UIDs removed.
pub async fn remove(
    pool: &PgPool,
    store: &Store,
    tenant: Uuid,
    mailbox: Uuid,
    folder: Option<Uuid>,
    only: Option<&[i64]>,
    any: bool,
) -> Result<Vec<i64>> {
    let mut tx = db::begin(pool, tenant).await?;
    sqlx::query("SELECT 1 FROM tenants WHERE tenant_id=$1 FOR UPDATE")
        .bind(tenant)
        .execute(&mut *tx)
        .await?;
    let modseq = bump(&mut tx, tenant, mailbox).await?;
    let removed: Vec<(i64, i64, Uuid, String)> = sqlx::query_as(
        "UPDATE mail SET state='removing',modseq=$4 WHERE tenant_id=$1 AND mailbox_id=$2
        AND folder_id IS NOT DISTINCT FROM $3 AND state='ready'
        AND ($6 OR flags&8<>0) AND ($5::bigint[] IS NULL OR email_id=ANY($5))
        RETURNING email_id,size_bytes,object_id,backend",
    )
    .bind(tenant)
    .bind(mailbox)
    .bind(folder)
    .bind(modseq)
    .bind(only)
    .bind(any)
    .fetch_all(&mut *tx)
    .await?;
    give_back(&mut tx, tenant, mailbox, removed.iter().map(|r| r.1).sum()).await?;
    tx.commit().await?;
    let objects: Vec<(Uuid, String)> = removed.iter().map(|r| (r.2, r.3.clone())).collect();
    forget(pool, store, tenant, mailbox, &objects).await?;
    Ok(removed.iter().map(|r| r.0).collect())
}

/// A new change number for the mailbox, which IMAP sessions follow.
pub async fn bump(tx: &mut Tx, tenant: Uuid, mailbox: Uuid) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "UPDATE mailboxes SET modseq=modseq+1 WHERE tenant_id=$1 AND mailbox_id=$2 RETURNING modseq",
    )
    .bind(tenant)
    .bind(mailbox)
    .fetch_one(&mut **tx)
    .await?)
}

/// Returns removed bytes to the mailbox and account. The tenant is locked.
pub async fn give_back(tx: &mut Tx, tenant: Uuid, mailbox: Uuid, bytes: i64) -> Result<()> {
    if bytes > 0 {
        sqlx::query(
            "UPDATE mailboxes SET used_bytes=used_bytes-$3 WHERE tenant_id=$1 AND mailbox_id=$2",
        )
        .bind(tenant)
        .bind(mailbox)
        .bind(bytes)
        .execute(&mut **tx)
        .await?;
        sqlx::query("UPDATE tenants SET used_bytes=used_bytes-$2 WHERE tenant_id=$1")
            .bind(tenant)
            .bind(bytes)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

/// Deletes the stored copies of removed messages. Copies this process
/// cannot delete are left to the daily cleanup.
pub async fn forget(
    pool: &PgPool,
    store: &Store,
    tenant: Uuid,
    mailbox: Uuid,
    objects: &[(Uuid, String)],
) -> Result<()> {
    let mut deleted = Vec::new();
    for (id, backend) in objects {
        let obj = Object {
            tenant,
            mailbox,
            id: *id,
        };
        if *backend == store.name() && store.delete(&obj).await.is_ok() {
            deleted.push(*id);
        }
    }
    if !deleted.is_empty() {
        let mut tx = db::begin(pool, tenant).await?;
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
    Ok(())
}
