//! `faymail import-worker`: runs imports one pass at a time. A pass signs in
//! to the old server, copies what is new in each chosen folder, retries
//! messages the person asked to retry, and lets go of the job.
use super::client::{self, Client, Fail, Part, Tok, tokens};
use super::{examine, max_message, value};
use crate::{
    db::{self, begin},
    inbox,
    secrets::{self, Master},
    storage::Store,
};
mod upload;
pub use upload::{copy_days, delete_upload, sweep_uploads};

use anyhow::{Result, anyhow, ensure};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::{env, sync::Arc, sync::atomic::Ordering, time::Duration};
use tokio::time::sleep;
use uuid::Uuid;

/// A plain sentence for the owner and the old server's own reply, if any.
type Said<'a> = Option<(&'a str, Option<&'a str>)>;

/// A message the old server would not hand over: a plain sentence, and the
/// server's reply under it. Sentences FayMail wrote itself need no detail.
fn unreadable(error: &str) -> (String, Option<String>) {
    match error {
        "The old server did not list this message" | "The old server did not send this message" => (
            "The message was gone from the old server before it could be copied. It may have been deleted there.".into(),
            None,
        ),
        raw => (
            "The old server refused to hand over this message. It may be damaged there.".into(),
            Some(client::short(raw)).filter(|s| !s.is_empty()),
        ),
    }
}

/// mailbox, state, resume, host, port, username, use_packs, expired.
type JobRow = (
    Uuid,
    String,
    Option<String>,
    String,
    i32,
    String,
    bool,
    bool,
);
/// source, target, special, uid_validity, last_uid.
type FolderRow = (String, Option<String>, Option<String>, Option<i64>, i64);

/// Most messages and bytes fetched in one request.
const BATCH: usize = 50;
const BATCH_BYTES: i64 = 25 * 1024 * 1024;
/// UIDs whose headers are read in one request.
const HEADERS: usize = 200;

pub fn context(tenant: Uuid, import: Uuid) -> String {
    format!("import:{tenant}:{import}")
}

/// Seconds between passes once the first copy is done.
fn sync_seconds() -> i64 {
    env::var("FAY_IMPORT_SYNC_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(600)
}

/// Seconds before a paused or failing import is tried again, at most an hour.
fn backoff_seconds(step: i16) -> i64 {
    let base: i64 = env::var("FAY_IMPORT_BACKOFF_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    (base << step.clamp(0, 6)).min(3600)
}

#[derive(Clone)]
struct Worker {
    pool: PgPool,
    store: Arc<Store>,
    master: Master,
}

pub async fn run() -> Result<()> {
    ensure!(super::configured(), "set FAY_IMPORTS=on to run imports");
    super::client::warn_test_bypass("import-worker");
    let workers: usize = env::var("FAY_IMPORT_WORKERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4);
    ensure!(
        (1..=32).contains(&workers),
        "FAY_IMPORT_WORKERS must be 1 to 32"
    );
    let worker = Worker {
        pool: db::runtime().await?,
        store: Arc::new(Store::configured()?),
        master: secrets::master()?,
    };
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..workers {
        let worker = worker.clone();
        tasks.spawn(async move {
            while !crate::STOPPING.load(Ordering::Relaxed) {
                match worker.step().await {
                    Ok(true) => continue,
                    Ok(false) => sleep(Duration::from_secs(2)).await,
                    Err(e) => {
                        let database = e.is::<sqlx::Error>();
                        eprintln!(
                            "Import worker: {}",
                            if database {
                                "database error".into()
                            } else {
                                e.to_string()
                            }
                        );
                        sleep(Duration::from_secs(5)).await
                    }
                }
            }
        });
    }
    println!("Import worker ready");
    crate::drain(tasks).await
}

#[derive(Clone)]
struct Job {
    tenant: Uuid,
    import: Uuid,
    lease: Uuid,
    mailbox: Uuid,
    /// The state this pass works in: a paused import resumes its earlier one.
    state: String,
    host: String,
    port: i32,
    username: String,
    packs: bool,
}

/// How a pass ended early.
enum Stop {
    /// The import was cancelled or the lease lost, or the worker is stopping.
    Released,
    Paused(&'static str),
    Failed(Fail),
    Database(anyhow::Error),
}

impl From<anyhow::Error> for Stop {
    fn from(e: anyhow::Error) -> Self {
        Stop::Database(e)
    }
}
impl From<sqlx::Error> for Stop {
    fn from(e: sqlx::Error) -> Self {
        Stop::Database(e.into())
    }
}
impl From<Fail> for Stop {
    fn from(e: Fail) -> Self {
        Stop::Failed(e)
    }
}

struct Folder {
    source: String,
    target: Option<String>,
    special: Option<String>,
    validity: Option<i64>,
    last_uid: i64,
}

/// What the header pass learned about one message.
struct Meta {
    uid: i64,
    flags: u8,
    deleted: bool,
    date: Option<i64>,
    size: i64,
    message_id: Option<String>,
    subject: Option<String>,
}

impl Worker {
    /// Deletes ended uploads about once a minute while the worker is idle.
    async fn sweep_now_and_then(&self) {
        use std::sync::atomic::AtomicU64;
        static LAST: AtomicU64 = AtomicU64::new(0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        if now.saturating_sub(LAST.load(Ordering::Relaxed)) < 60 {
            return;
        }
        LAST.store(now, Ordering::Relaxed);
        if let Err(e) = sweep_uploads(&self.pool, &self.store).await {
            eprintln!("Import worker: deleting old uploads failed: {e}");
        }
    }

    async fn step(&self) -> Result<bool> {
        let claimed: Option<(Uuid, Uuid, Uuid)> =
            sqlx::query_as("SELECT tenant,import,lease FROM fay_claim_import()")
                .fetch_optional(&self.pool)
                .await?;
        let Some((tenant, import, lease)) = claimed else {
            if self.upload_step().await? {
                return Ok(true);
            }
            self.sweep_now_and_then().await;
            return Ok(false);
        };
        let mut tx = begin(&self.pool, tenant).await?;
        let row: Option<JobRow> = sqlx::query_as(
            "SELECT mailbox_id,state,resume,host,port,username,use_packs,
                state='syncing' AND first_pass_at<now()-interval '14 days'
            FROM imports WHERE tenant_id=$1 AND import_id=$2 AND lease_id=$3",
        )
        .bind(tenant)
        .bind(import)
        .bind(lease)
        .fetch_optional(&mut *tx)
        .await?;
        let sealed: Option<Vec<u8>> = sqlx::query_scalar("SELECT fay_import_secret($1)")
            .bind(import)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        let (Some((mailbox, state, resume, host, port, username, packs, expired)), Some(sealed)) =
            (row, sealed)
        else {
            return Ok(true);
        };
        let state = if state == "paused" {
            resume.unwrap_or_else(|| "copying".into())
        } else {
            state
        };
        let job = Job {
            tenant,
            import,
            lease,
            mailbox,
            state,
            host,
            port,
            username,
            packs,
        };
        if expired {
            self.end(&job, "done", Some("expired")).await?;
            println!("Import {import}: password deleted after 14 days of syncing");
            return Ok(true);
        }
        let password = String::from_utf8(secrets::open(
            &self.master,
            &context(tenant, import),
            &sealed,
        )?)
        .map_err(|_| anyhow!("stored password is not text"))?;
        match self.pass(&job, &password).await {
            Ok(()) => self.passed(&job).await?,
            Err(Stop::Released) => self.release(&job).await?,
            Err(Stop::Paused(reason)) => self.pause(&job, reason, None, sync_seconds()).await?,
            Err(Stop::Failed(fail)) => self.failed(&job, fail).await?,
            Err(Stop::Database(e)) => {
                self.release(&job).await.ok();
                return Err(e);
            }
        }
        Ok(true)
    }

    async fn pass(&self, job: &Job, password: &str) -> Result<(), Stop> {
        let mut conn = Client::connect(&job.host, job.port as u16).await?;
        conn.login(&job.username, password).await?;
        // Signed in: a pause for the old server's sake is over.
        let mut tx = begin(&self.pool, job.tenant).await?;
        sqlx::query(
            "UPDATE imports SET state=$4,reason=NULL,resume=NULL,noticed=NULL,login_failures=0
            WHERE tenant_id=$1 AND import_id=$2 AND lease_id=$3 AND state='paused'",
        )
        .bind(job.tenant)
        .bind(job.import)
        .bind(job.lease)
        .bind(&job.state)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let mut tx = begin(&self.pool, job.tenant).await?;
        let folders: Vec<FolderRow> = sqlx::query_as(
            "SELECT source,target,special,uid_validity,last_uid FROM import_folders
            WHERE tenant_id=$1 AND import_id=$2 AND selected ORDER BY position",
        )
        .bind(job.tenant)
        .bind(job.import)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        for (source, target, special, validity, last_uid) in folders {
            let folder = Folder {
                source,
                target,
                special,
                validity,
                last_uid,
            };
            self.folder(&mut conn, job, folder).await?;
        }
        conn.logout().await;
        Ok(())
    }

    /// Copies what is new in one folder, then retries what the person asked for.
    async fn folder(&self, conn: &mut Client, job: &Job, folder: Folder) -> Result<(), Stop> {
        let (validity, exists) = match examine(conn, &folder.source).await {
            Ok(v) => v,
            // The folder was deleted or renamed on the old server since.
            Err(Fail::Network(_)) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let mut last = folder.last_uid;
        if folder.validity.is_some_and(|v| v != validity) {
            // The old server renumbered the folder. Copies are found and skipped.
            last = 0;
        }
        self.update_folder(
            job,
            &folder.source,
            "uid_validity=$4,last_uid=$5",
            validity,
            last,
        )
        .await?;
        let mut target = self.target(job, &folder).await?;
        if exists > 0 {
            let reply = conn.run(&format!("UID SEARCH UID {}:*", last + 1)).await?;
            let mut uids: Vec<i64> = reply
                .untagged
                .iter()
                .filter_map(|l| tokens(l))
                .filter(|t| t.first().is_some_and(|w| w.is("SEARCH")))
                .flat_map(|t| {
                    t.into_iter()
                        .skip(1)
                        .filter_map(|x| x.number())
                        .collect::<Vec<_>>()
                })
                .filter(|&u| u > last)
                .collect();
            uids.sort_unstable();
            uids.dedup();
            for chunk in uids.chunks(HEADERS) {
                self.alive(job).await?;
                let metas = headers(conn, chunk).await?;
                self.chunk(conn, job, &folder, validity, &mut target, chunk, metas)
                    .await?;
            }
        }
        self.retries(conn, job, &folder, validity, &mut target)
            .await
    }

    /// Handles one run of UIDs in order, so `last_uid` only moves forward past
    /// messages that were copied, found already here, or listed as failed.
    #[allow(clippy::too_many_arguments)]
    async fn chunk(
        &self,
        conn: &mut Client,
        job: &Job,
        folder: &Folder,
        validity: i64,
        target: &mut Option<Uuid>,
        uids: &[i64],
        metas: Vec<Meta>,
    ) -> Result<(), Stop> {
        let mut by_uid: std::collections::HashMap<i64, Meta> =
            metas.into_iter().map(|m| (m.uid, m)).collect();
        // Which messages need their bodies.
        let mut wanted: Vec<i64> = vec![];
        for &uid in uids {
            let Some(meta) = by_uid.get(&uid) else {
                continue;
            };
            if meta.deleted || meta.size > max_message() {
                continue;
            }
            if let Some(id) = &meta.message_id
                && self.known(job, id).await?
            {
                continue;
            }
            wanted.push(uid);
        }
        let mut bodies: std::collections::HashMap<i64, Vec<u8>> = Default::default();
        let mut refusals: std::collections::HashMap<i64, String> = Default::default();
        let mut start = 0;
        while start < wanted.len() {
            let mut end = start;
            let mut bytes = 0;
            while end < wanted.len() && end - start < BATCH {
                let size = by_uid.get(&wanted[end]).map_or(0, |m| m.size);
                if end > start && bytes + size > BATCH_BYTES {
                    break;
                }
                bytes += size;
                end += 1;
            }
            let set = client::uid_set(&wanted[start..end]);
            let (got, refused) = fetch_bodies(conn, &set).await?;
            for uid in &wanted[start..end] {
                if !got.contains_key(uid) {
                    refusals.insert(
                        *uid,
                        refused
                            .clone()
                            .unwrap_or_else(|| "The old server did not send this message".into()),
                    );
                }
            }
            bodies.extend(got);
            start = end;
        }
        for &uid in uids {
            let Some(meta) = by_uid.remove(&uid) else {
                self.fail(
                    job,
                    folder,
                    validity,
                    uid,
                    None,
                    "unreadable",
                    "The old server did not list this message",
                )
                .await?;
                self.advance(job, folder, uid, 0, 0, 1).await?;
                continue;
            };
            if meta.deleted {
                self.advance(job, folder, uid, 0, 0, 0).await?;
                continue;
            }
            if meta.size > max_message() {
                let error = too_large(meta.size);
                self.fail(job, folder, validity, uid, Some(&meta), "too_large", &error)
                    .await?;
                self.advance(job, folder, uid, 0, 0, 1).await?;
                continue;
            }
            let Some(raw) = bodies.remove(&uid) else {
                if let Some(error) = refusals.remove(&uid) {
                    self.fail(
                        job,
                        folder,
                        validity,
                        uid,
                        Some(&meta),
                        "unreadable",
                        &error,
                    )
                    .await?;
                    self.advance(job, folder, uid, 0, 0, 1).await?;
                } else {
                    // Already here: found by its Message-ID.
                    self.advance(job, folder, uid, 0, 1, 0).await?;
                }
                continue;
            };
            if self.store(job, target, folder, &raw, &meta).await? {
                self.advance(job, folder, uid, 1, 0, 0).await?;
            } else {
                self.advance(job, folder, uid, 0, 1, 0).await?;
            }
        }
        Ok(())
    }

    /// Stores one message. False when an identical one is already here.
    async fn store(
        &self,
        job: &Job,
        target: &mut Option<Uuid>,
        folder: &Folder,
        raw: &[u8],
        meta: &Meta,
    ) -> Result<bool, Stop> {
        if meta.message_id.is_none() {
            let mut tx = begin(&self.pool, job.tenant).await?;
            let same: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM mail WHERE tenant_id=$1 AND mailbox_id=$2 AND message_id IS NULL
                AND checksum=$3 AND size_bytes=$4 AND state NOT IN ('uploading','discard'))",
            )
            .bind(job.tenant)
            .bind(job.mailbox)
            .bind(Sha256::digest(raw).to_vec())
            .bind(raw.len() as i64)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            if same {
                return Ok(false);
            }
        }
        for _ in 0..2 {
            let stored = inbox::import(
                &self.pool,
                &self.store,
                job.tenant,
                job.mailbox,
                *target,
                raw,
                meta.flags,
                meta.date,
                job.packs,
            )
            .await?;
            if stored.is_some() {
                return Ok(true);
            }
            // Find out why: a folder deleted meanwhile is made again once.
            let mut tx = begin(&self.pool, job.tenant).await?;
            let (folder_gone, active): (bool, bool) = sqlx::query_as(
                "SELECT $3::uuid IS NOT NULL AND NOT EXISTS(SELECT 1 FROM folders WHERE tenant_id=$1 AND mailbox_id=$2 AND folder_id=$3),
                    (SELECT active FROM mailboxes WHERE tenant_id=$1 AND mailbox_id=$2)",
            )
            .bind(job.tenant)
            .bind(job.mailbox)
            .bind(*target)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            if !active {
                return Err(Stop::Paused("mailbox"));
            }
            if !folder_gone {
                return Err(Stop::Paused("quota"));
            }
            *target = self.target(job, folder).await?;
        }
        Err(Stop::Paused("quota"))
    }

    /// Whether a message with this Message-ID is already in the mailbox.
    async fn known(&self, job: &Job, id: &str) -> Result<bool, Stop> {
        let mut tx = begin(&self.pool, job.tenant).await?;
        let found: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM mail WHERE tenant_id=$1 AND mailbox_id=$2 AND message_id=$3
            AND state NOT IN ('uploading','discard'))",
        )
        .bind(job.tenant)
        .bind(job.mailbox)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(found)
    }

    /// The FayMail folder for an old folder, made if it does not exist.
    async fn target(&self, job: &Job, folder: &Folder) -> Result<Option<Uuid>, Stop> {
        let Some(name) = &folder.target else {
            return Ok(None);
        };
        let mut tx = begin(&self.pool, job.tenant).await?;
        sqlx::query("SELECT 1 FROM mailboxes WHERE tenant_id=$1 AND mailbox_id=$2 FOR UPDATE")
            .bind(job.tenant)
            .bind(job.mailbox)
            .execute(&mut *tx)
            .await?;
        let special = folder
            .special
            .as_deref()
            .map(|s| if s == "all" { "archive" } else { s });
        if let Some(id) = find_folder(&mut tx, job, special, name).await? {
            tx.commit().await?;
            return Ok(Some(id));
        }
        if special.is_some() {
            // A mailbox always has its special folders. Recreate them if needed.
            sqlx::query("SELECT fay_default_folders($1,$2)")
                .bind(job.tenant)
                .bind(job.mailbox)
                .execute(&mut *tx)
                .await?;
        } else if let Ok(Err(_)) =
            crate::mailbox::create(&mut tx, job.tenant, job.mailbox, name.as_bytes()).await
        {
            // At the folder limit: the mail goes to Archive instead.
            tx.commit().await?;
            let archive = Folder {
                source: folder.source.clone(),
                target: Some("Archive".into()),
                special: Some("archive".into()),
                validity: None,
                last_uid: 0,
            };
            return Box::pin(self.target(job, &archive)).await;
        }
        let id = find_folder(&mut tx, job, special, name).await?;
        tx.commit().await?;
        Ok(id)
    }

    /// Messages the person asked to try again.
    async fn retries(
        &self,
        conn: &mut Client,
        job: &Job,
        folder: &Folder,
        validity: i64,
        target: &mut Option<Uuid>,
    ) -> Result<(), Stop> {
        let mut tx = begin(&self.pool, job.tenant).await?;
        let due: Vec<(Uuid, i64)> = sqlx::query_as(
            "SELECT failure_id,uid FROM import_failures WHERE tenant_id=$1 AND import_id=$2 AND source=$3
            AND uid_validity=$4 AND retry ORDER BY uid",
        )
        .bind(job.tenant)
        .bind(job.import)
        .bind(&folder.source)
        .bind(validity)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        for (failure, uid) in due {
            self.alive(job).await?;
            let metas = headers(conn, &[uid]).await?;
            let outcome = match metas.into_iter().next() {
                None => Err("The message is no longer on the old server".to_string()),
                Some(meta) if meta.size > max_message() => Err(too_large(meta.size)),
                Some(meta) => {
                    if let Some(id) = &meta.message_id
                        && self.known(job, id).await?
                    {
                        Ok(false)
                    } else {
                        let (mut got, refused) = fetch_bodies(conn, &uid.to_string()).await?;
                        match got.remove(&uid) {
                            Some(raw) => Ok(self.store(job, target, folder, &raw, &meta).await?),
                            None => Err(refused.unwrap_or_else(|| {
                                "The old server did not send this message".into()
                            })),
                        }
                    }
                }
            };
            let mut tx = begin(&self.pool, job.tenant).await?;
            match outcome {
                Ok(copied) => {
                    sqlx::query("DELETE FROM import_failures WHERE tenant_id=$1 AND import_id=$2 AND failure_id=$3")
                        .bind(job.tenant)
                        .bind(job.import)
                        .bind(failure)
                        .execute(&mut *tx)
                        .await?;
                    sqlx::query(
                        "UPDATE import_folders SET failed=greatest(failed-1,0),imported=imported+$4,present=present+$5
                        WHERE tenant_id=$1 AND import_id=$2 AND source=$3",
                    )
                    .bind(job.tenant)
                    .bind(job.import)
                    .bind(&folder.source)
                    .bind(copied as i32)
                    .bind(!copied as i32)
                    .execute(&mut *tx)
                    .await?;
                }
                Err(error) => {
                    sqlx::query(
                        "UPDATE import_failures SET retry=false,error=left($4,500),detail=left($5,500)
                        WHERE tenant_id=$1 AND import_id=$2 AND failure_id=$3",
                    )
                    .bind(job.tenant)
                    .bind(job.import)
                    .bind(failure)
                    .bind(unreadable(&error).0)
                    .bind(unreadable(&error).1)
                    .execute(&mut *tx)
                    .await?;
                }
            }
            tx.commit().await?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn fail(
        &self,
        job: &Job,
        folder: &Folder,
        validity: i64,
        uid: i64,
        meta: Option<&Meta>,
        kind: &str,
        error: &str,
    ) -> Result<(), Stop> {
        let (text, detail) = if kind == "unreadable" {
            unreadable(error)
        } else {
            (client::short(error), None)
        };
        let mut tx = begin(&self.pool, job.tenant).await?;
        sqlx::query(
            "INSERT INTO import_failures(tenant_id,import_id,source,uid_validity,uid,internal_date,subject,size_bytes,kind,error,detail)
            VALUES($1,$2,$3,$4,$5,to_timestamp($6),$7,$8,$9,left($10,500),left($11,500))
            ON CONFLICT (tenant_id,import_id,source,uid_validity,uid) DO UPDATE SET error=EXCLUDED.error,detail=EXCLUDED.detail,retry=false",
        )
        .bind(job.tenant)
        .bind(job.import)
        .bind(&folder.source)
        .bind(validity)
        .bind(uid)
        .bind(meta.and_then(|m| m.date).map(|d| d as f64))
        .bind(meta.and_then(|m| m.subject.clone()))
        .bind(meta.map(|m| m.size))
        .bind(kind)
        .bind(&text)
        .bind(detail)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn advance(
        &self,
        job: &Job,
        folder: &Folder,
        uid: i64,
        imported: i32,
        present: i32,
        failed: i32,
    ) -> Result<(), Stop> {
        let mut tx = begin(&self.pool, job.tenant).await?;
        sqlx::query(
            "UPDATE import_folders SET last_uid=greatest(last_uid,$4),imported=imported+$5,present=present+$6,failed=failed+$7
            WHERE tenant_id=$1 AND import_id=$2 AND source=$3",
        )
        .bind(job.tenant)
        .bind(job.import)
        .bind(&folder.source)
        .bind(uid)
        .bind(imported)
        .bind(present)
        .bind(failed)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn update_folder(
        &self,
        job: &Job,
        source: &str,
        set: &str,
        validity: i64,
        last: i64,
    ) -> Result<(), Stop> {
        let mut tx = begin(&self.pool, job.tenant).await?;
        sqlx::query(&format!(
            "UPDATE import_folders SET {set} WHERE tenant_id=$1 AND import_id=$2 AND source=$3"
        ))
        .bind(job.tenant)
        .bind(job.import)
        .bind(source)
        .bind(validity)
        .bind(last)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Renews the lease. Stops when the import was cancelled or the worker is stopping.
    async fn alive(&self, job: &Job) -> Result<(), Stop> {
        if crate::STOPPING.load(Ordering::Relaxed) {
            return Err(Stop::Released);
        }
        let mut tx = begin(&self.pool, job.tenant).await?;
        let kept = sqlx::query(
            "UPDATE imports SET lease_expires_at=clock_timestamp()+interval '10 minutes'
            WHERE tenant_id=$1 AND import_id=$2 AND lease_id=$3 AND state IN ('copying','syncing','finishing','paused')",
        )
        .bind(job.tenant)
        .bind(job.import)
        .bind(job.lease)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        if kept == 0 {
            Err(Stop::Released)
        } else {
            Ok(())
        }
    }

    async fn passed(&self, job: &Job) -> Result<()> {
        if job.state == "finishing" {
            self.end(job, "done", None).await?;
            println!("Import {} finished", job.import);
            return Ok(());
        }
        // Finish may have been pressed during this pass. The lease is released
        // either way, and a finishing import gets its last pass at once.
        let mut tx = begin(&self.pool, job.tenant).await?;
        sqlx::query(
            "UPDATE imports SET state=CASE WHEN state='finishing' THEN 'finishing' ELSE 'syncing' END,
                first_pass_at=coalesce(first_pass_at,now()),last_pass_at=now(),
                backoff=0,login_failures=0,error=NULL,detail=NULL,
                next_run_at=CASE WHEN state='finishing' THEN now() ELSE now()+make_interval(secs=>$4) END,
                lease_id=NULL,lease_expires_at=NULL
            WHERE tenant_id=$1 AND import_id=$2 AND lease_id=$3 AND state IN ('copying','syncing','paused','finishing')",
        )
        .bind(job.tenant)
        .bind(job.import)
        .bind(job.lease)
        .bind(sync_seconds() as f64)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Ends the import and deletes the password.
    async fn end(&self, job: &Job, state: &str, reason: Option<&str>) -> Result<()> {
        let mut tx = begin(&self.pool, job.tenant).await?;
        let ended = sqlx::query(
            "UPDATE imports SET state=$4,reason=$5,secret=NULL,secret_deleted_at=now(),finished_at=now(),
                last_pass_at=CASE WHEN $4='done' AND $5::text IS NULL THEN now() ELSE last_pass_at END,
                lease_id=NULL,lease_expires_at=NULL
            WHERE tenant_id=$1 AND import_id=$2 AND lease_id=$3",
        )
        .bind(job.tenant)
        .bind(job.import)
        .bind(job.lease)
        .bind(state)
        .bind(reason)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if ended > 0 {
            sqlx::query("INSERT INTO audit_events(tenant_id,action,subject) VALUES($1,'import.finished',$2),($1,'import.secret_deleted',$2)")
                .bind(job.tenant)
                .bind(job.import.to_string())
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn pause(&self, job: &Job, reason: &str, error: Said<'_>, after: i64) -> Result<()> {
        let mut tx = begin(&self.pool, job.tenant).await?;
        sqlx::query(
            "UPDATE imports SET state='paused',reason=$4,resume=$5,error=coalesce($6,error),
                detail=CASE WHEN $6 IS NULL THEN detail ELSE $8 END,
                next_run_at=now()+make_interval(secs=>$7),lease_id=NULL,lease_expires_at=NULL
            WHERE tenant_id=$1 AND import_id=$2 AND lease_id=$3",
        )
        .bind(job.tenant)
        .bind(job.import)
        .bind(job.lease)
        .bind(reason)
        .bind(&job.state)
        .bind(error.map(|e| client::short(e.0)))
        .bind(after as f64)
        .bind(error.and_then(|e| e.1).map(client::short))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn failed(&self, job: &Job, fail: Fail) -> Result<()> {
        let mut tx = begin(&self.pool, job.tenant).await?;
        let (backoff, logins): (i16, i16) = sqlx::query_as(
            "UPDATE imports SET backoff=least(backoff+1,6),
                login_failures=login_failures+CASE WHEN $4 THEN 1 ELSE 0 END
            WHERE tenant_id=$1 AND import_id=$2 AND lease_id=$3 RETURNING backoff,login_failures",
        )
        .bind(job.tenant)
        .bind(job.import)
        .bind(job.lease)
        .bind(matches!(fail, Fail::Login(_)))
        .fetch_optional(&mut *tx)
        .await?
        .unwrap_or((0, 0));
        tx.commit().await?;
        let said = super::plain(&fail);
        let said = Some((said.0.as_str(), said.1.as_deref()));
        match fail {
            // Three refusals in a row: stop, so the provider does not lock the account.
            Fail::Login(_) if logins >= 3 => self.pause(job, "login", said, 0).await,
            Fail::ImapOff(_) => self.pause(job, "imap_off", said, 0).await,
            Fail::Limit(_) => {
                self.pause(job, "provider_limit", said, backoff_seconds(backoff))
                    .await
            }
            _ => self.retry_later(job, said, backoff_seconds(backoff)).await,
        }
    }

    /// Something went wrong that may pass: note it and try again later.
    async fn retry_later(&self, job: &Job, error: Said<'_>, after: i64) -> Result<()> {
        let (error, detail) = error.unwrap_or(("", None));
        let mut tx = begin(&self.pool, job.tenant).await?;
        sqlx::query(
            "UPDATE imports SET error=$4,detail=$6,next_run_at=now()+make_interval(secs=>$5),lease_id=NULL,lease_expires_at=NULL
            WHERE tenant_id=$1 AND import_id=$2 AND lease_id=$3",
        )
        .bind(job.tenant)
        .bind(job.import)
        .bind(job.lease)
        .bind(client::short(error))
        .bind(after as f64)
        .bind(detail.map(client::short))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn release(&self, job: &Job) -> Result<()> {
        let mut tx = begin(&self.pool, job.tenant).await?;
        sqlx::query(
            "UPDATE imports SET lease_id=NULL,lease_expires_at=NULL WHERE tenant_id=$1 AND import_id=$2 AND lease_id=$3",
        )
        .bind(job.tenant)
        .bind(job.import)
        .bind(job.lease)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

async fn find_folder(
    tx: &mut db::Tx,
    job: &Job,
    special: Option<&str>,
    name: &str,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT folder_id FROM folders WHERE tenant_id=$1 AND mailbox_id=$2
        AND CASE WHEN $3::text IS NULL THEN lower(name)=lower($4) ELSE special=$3 END",
    )
    .bind(job.tenant)
    .bind(job.mailbox)
    .bind(special)
    .bind(name)
    .fetch_optional(&mut **tx)
    .await
}

fn too_large(size: i64) -> String {
    let human = |b: i64| {
        if b >= 1_048_576 {
            format!("{:.1} MB", b as f64 / 1_048_576.0)
        } else {
            format!("{} KB", (b + 1023) / 1024)
        }
    };
    format!(
        "{}, larger than the {} FayMail accepts",
        human(size),
        human(max_message())
    )
}

/// Flags as FayMail stores them: Seen 1, Answered 2, Flagged 4, Draft 16.
fn flag_bits(flags: &[Tok]) -> (u8, bool) {
    let mut bits = 0;
    let mut deleted = false;
    for f in flags {
        let Some(name) = f.text() else { continue };
        match name.to_ascii_lowercase().as_str() {
            "\\seen" => bits |= 1,
            "\\answered" => bits |= 2,
            "\\flagged" => bits |= 4,
            "\\deleted" => deleted = true,
            "\\draft" => bits |= 16,
            _ => (),
        }
    }
    (bits, deleted)
}

/// Reads sizes, flags, dates, Message-IDs and subjects for these UIDs.
async fn headers(conn: &mut Client, uids: &[i64]) -> Result<Vec<Meta>, Stop> {
    let command = format!(
        "UID FETCH {} (UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[HEADER.FIELDS (MESSAGE-ID SUBJECT)])",
        client::uid_set(uids)
    );
    let (reply, _) = conn.exchange(&[Part::Text(&command)]).await?;
    let mut out = vec![];
    for line in &reply.untagged {
        let Some(items) = fetch_items(line) else {
            continue;
        };
        let Some(uid) = value(&items, "UID").and_then(Tok::number) else {
            continue;
        };
        if !uids.contains(&uid) {
            continue;
        }
        let (flags, deleted) = match value(&items, "FLAGS") {
            Some(Tok::List(f)) => flag_bits(f),
            _ => (0, false),
        };
        let block = value(&items, "BODY[")
            .and_then(Tok::bytes)
            .unwrap_or_default();
        out.push(Meta {
            uid,
            flags,
            deleted,
            date: value(&items, "INTERNALDATE")
                .and_then(Tok::text)
                .and_then(|d| client::internal_date(&d)),
            size: value(&items, "RFC822.SIZE")
                .and_then(Tok::number)
                .unwrap_or(0),
            message_id: super::message_id(block),
            subject: super::subject(block),
        });
    }
    Ok(out)
}

/// Fetches whole messages. Returns those received and the refusal, if any.
async fn fetch_bodies(
    conn: &mut Client,
    set: &str,
) -> Result<(std::collections::HashMap<i64, Vec<u8>>, Option<String>), Stop> {
    let command = format!("UID FETCH {set} (UID BODY.PEEK[])");
    let (reply, refused) = conn.exchange(&[Part::Text(&command)]).await?;
    if let Some(text) = &refused
        && let Fail::Limit(t) = client::classify(text)
    {
        return Err(Stop::Failed(Fail::Limit(t)));
    }
    let mut got = std::collections::HashMap::new();
    for line in &reply.untagged {
        let Some(items) = fetch_items(line) else {
            continue;
        };
        let (Some(uid), Some(Tok::Str(raw))) = (
            value(&items, "UID").and_then(Tok::number),
            value(&items, "BODY["),
        ) else {
            continue;
        };
        got.insert(uid, raw.clone());
    }
    // The status word means nothing to people: keep what the server said.
    let refused = refused.map(|r| {
        let r = client::short(&r);
        r.split_once(' ')
            .filter(|(w, _)| matches!(w.to_ascii_uppercase().as_str(), "NO" | "BAD"))
            .map_or(r.clone(), |(_, t)| t.to_string())
    });
    Ok((got, refused))
}

fn fetch_items(line: &[u8]) -> Option<Vec<Tok>> {
    let mut t = tokens(line)?;
    if t.len() < 3 || !t[1].is("FETCH") {
        return None;
    }
    match t.swap_remove(2) {
        Tok::List(items) => Some(items),
        _ => None,
    }
}

/// Deletes passwords the 14-day rule missed: any older than 30 days, whatever
/// the import is doing. Run daily by maintenance.
pub async fn sweep(pool: &PgPool) -> Result<u64> {
    let swept = sqlx::query(
        "WITH old AS (
            UPDATE imports SET secret=NULL,secret_deleted_at=now(),
                state=CASE WHEN state IN ('copying','syncing','finishing','paused') THEN 'failed' ELSE state END,
                reason=CASE WHEN state IN ('copying','syncing','finishing','paused') THEN 'expired' ELSE reason END,
                finished_at=coalesce(finished_at,now())
            WHERE secret IS NOT NULL AND created_at<now()-interval '30 days'
            RETURNING tenant_id,import_id)
        INSERT INTO audit_events(tenant_id,action,subject) SELECT tenant_id,'import.secret_deleted',import_id::text FROM old",
    )
    .execute(pool)
    .await?
    .rows_affected();
    Ok(swept)
}
