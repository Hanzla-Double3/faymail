//! The worker's passes for uploaded export files: read the file once to list
//! its folders, then, after the person chooses, copy it. Pieces are fetched
//! from storage as the reader needs them; nothing is unpacked to disk.
use super::*;
use crate::import::mbox::{self, Flow, Format, Limits, Message, ReadError};
use crate::import::{Folder as Listed, map, order};
use crate::storage::{Failed, Piece};
use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::time::Instant;
use tokio::runtime::Handle;

/// The folder for mail with Gmail labels that are none of them folders.
const NO_LABEL: &str = "(No label)";
/// How long an upload is kept while it is copied, at most.
const COPY_DAYS: i32 = 30;

/// The uploaded file, read piece by piece from storage.
struct Pieces {
    store: Arc<Store>,
    rt: Handle,
    tenant: Uuid,
    import: Uuid,
    chunk: u64,
    size: u64,
    sums: Vec<Vec<u8>>,
    pos: u64,
    current: Option<(usize, Vec<u8>)>,
}

impl Read for Pieces {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.size || buf.is_empty() {
            return Ok(0);
        }
        let n = (self.pos / self.chunk) as usize;
        if self.current.as_ref().is_none_or(|(i, _)| *i != n) {
            let piece = Piece {
                tenant: self.tenant,
                import: self.import,
                n: n as i32,
            };
            let data = self
                .rt
                .block_on(self.store.get(&piece))
                .map_err(|_| io::Error::other("A piece of the upload could not be read."))?;
            if self
                .sums
                .get(n)
                .is_none_or(|s| Sha256::digest(&data).as_slice() != s.as_slice())
            {
                return Err(io::Error::other("A piece of the upload is damaged."));
            }
            self.current = Some((n, data));
        }
        let (_, data) = self.current.as_ref().expect("piece loaded");
        let within = (self.pos - n as u64 * self.chunk) as usize;
        let take = buf.len().min(data.len().saturating_sub(within));
        if take == 0 {
            return Err(io::Error::other(
                "A piece of the upload is shorter than it should be.",
            ));
        }
        buf[..take].copy_from_slice(&data[within..within + take]);
        self.pos += take as u64;
        Ok(take)
    }
}

impl Seek for Pieces {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let next = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.size.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        self.pos = next.ok_or_else(|| io::Error::other("seek before the start"))?;
        Ok(self.pos)
    }
}

/// An upload claimed for a pass, as stored.
type UploadRow = (
    Uuid,
    String,
    Option<String>,
    bool,
    String,
    i64,
    i32,
    i32,
    Option<String>,
    i32,
    i64,
);
/// A folder as listed: source, target, special, selected, position.
type ChoiceRow = (String, Option<String>, Option<String>, bool, i32);

struct Upload {
    file_name: String,
    size: i64,
    chunk: i32,
    chunks: i32,
    format: Option<String>,
    entry: i32,
    offset: i64,
}

/// The folders a message belongs to, by name, with the flags `map` reads,
/// and its read, answered, flagged and draft bits.
fn sort(m: &Message) -> (Vec<(String, &'static [&'static str])>, u8, bool) {
    let headers = mbox::headers(&m.raw);
    let labels = mbox::labels(headers);
    let (bits, deleted) = mbox::flags(headers, labels.as_deref());
    let folders = match &labels {
        Some(labels) => {
            let mut found: Vec<(String, &'static [&'static str])> = labels
                .iter()
                .filter_map(|l| match mbox::label(l) {
                    mbox::Label::Folder(name, flags) => Some((name.to_string(), flags)),
                    _ => None,
                })
                .collect();
            if found.is_empty() {
                found.push((NO_LABEL.into(), &["\\Archive"]));
            }
            found
        }
        None => vec![(mbox::path_folder(&m.path), &[][..])],
    };
    (folders, bits, deleted)
}

/// How the file reads, in the owner's words, for a failed upload.
fn explain(e: &ReadError) -> (&'static str, Option<String>) {
    match e {
        ReadError::NotMail => (
            "This file is not a .zip, .tgz or .mbox export. Outlook: export as .mbox, or use an import from the old provider.",
            None,
        ),
        ReadError::Bomb(why) => (
            "This file unpacks to more than FayMail allows, so nothing was copied.",
            Some(why.clone()),
        ),
        ReadError::Damaged(why) => (
            "The file is damaged or incomplete. Export it again and upload the new file.",
            Some(why.clone()),
        ),
        ReadError::Stopped => ("The import stopped.", None),
    }
}

impl Worker {
    /// Claims one upload that is due and runs a pass. False when none is due.
    pub(super) async fn upload_step(&self) -> Result<bool> {
        let claimed: Option<(Uuid, Uuid, Uuid)> =
            sqlx::query_as("SELECT tenant,import,lease FROM fay_claim_upload()")
                .fetch_optional(&self.pool)
                .await?;
        let Some((tenant, import, lease)) = claimed else {
            return Ok(false);
        };
        let mut tx = begin(&self.pool, tenant).await?;
        let row: Option<UploadRow> =
            sqlx::query_as(
                "SELECT i.mailbox_id,i.state,i.resume,i.use_packs,u.file_name,u.size_bytes,u.chunk_bytes,u.chunks,
                    u.format,u.resume_entry,u.resume_offset
                FROM imports i JOIN import_uploads u USING (tenant_id,import_id)
                WHERE i.tenant_id=$1 AND i.import_id=$2 AND i.lease_id=$3 AND u.deleted_at IS NULL",
            )
            .bind(tenant)
            .bind(import)
            .bind(lease)
            .fetch_optional(&mut *tx)
            .await?;
        let sums: Vec<Vec<u8>> = sqlx::query_scalar(
            "SELECT sha256 FROM import_pieces WHERE tenant_id=$1 AND import_id=$2 ORDER BY n",
        )
        .bind(tenant)
        .bind(import)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let Some((
            mailbox,
            state,
            resume,
            packs,
            file_name,
            size,
            chunk,
            chunks,
            format,
            entry,
            offset,
        )) = row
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
            host: file_name.clone(),
            port: 1,
            username: String::new(),
            packs,
        };
        let upload = Upload {
            file_name,
            size,
            chunk,
            chunks,
            format,
            entry,
            offset,
        };
        if sums.len() != upload.chunks as usize {
            self.upload_failed(
                &job,
                "Part of the upload is missing. Upload the file again.",
                None,
            )
            .await?;
            return Ok(true);
        }
        let outcome = match job.state.as_str() {
            "reading" => self.read_upload(&job, &upload, sums).await,
            _ => self.copy_upload(&job, &upload, sums).await,
        };
        match outcome {
            Ok(()) => {}
            Err(Stop::Released) => self.release(&job).await?,
            Err(Stop::Paused(reason)) => self.pause(&job, reason, None, backoff_seconds(0)).await?,
            Err(Stop::Failed(fail)) => {
                let (message, detail) = super::super::plain(&fail);
                self.upload_failed(&job, &message, detail.as_deref())
                    .await?
            }
            Err(Stop::Database(e)) => {
                self.release(&job).await.ok();
                return Err(e);
            }
        }
        Ok(true)
    }

    fn pieces(&self, job: &Job, upload: &Upload, sums: Vec<Vec<u8>>) -> Pieces {
        Pieces {
            store: self.store.clone(),
            rt: Handle::current(),
            tenant: job.tenant,
            import: job.import,
            chunk: upload.chunk as u64,
            size: upload.size as u64,
            sums,
            pos: 0,
            current: None,
        }
    }

    /// Lists what the file holds, for the person to choose from.
    async fn read_upload(
        &self,
        job: &Job,
        upload: &Upload,
        sums: Vec<Vec<u8>>,
    ) -> Result<(), Stop> {
        let mut pieces = self.pieces(job, upload, sums);
        let worker = self.clone();
        let job_copy = job.clone();
        let name = upload.file_name.clone();
        let limits = Limits::for_upload(upload.size as u64, max_message() as u64);
        type Stats = HashMap<String, (&'static [&'static str], i64, i64)>;
        let read = tokio::task::spawn_blocking(
            move || -> (Result<mbox::Summary, ReadError>, Option<Format>, Stats) {
                let mut head = [0u8; 8];
                let got = pieces.read(&mut head).unwrap_or(0);
                let Some(format) = Format::detect(&head[..got]) else {
                    return (Err(ReadError::NotMail), None, HashMap::new());
                };
                pieces.pos = 0;
                let rt = Handle::current();
                let mut stats: Stats = HashMap::new();
                let mut beat = Instant::now();
                let result = mbox::read(pieces, format, &name, (0, 0), &limits, &mut |m| {
                    if beat.elapsed() > Duration::from_secs(30) {
                        beat = Instant::now();
                        if rt.block_on(worker.alive(&job_copy)).is_err() {
                            return Flow::Stop;
                        }
                    }
                    let (folders, _, deleted) = sort(&m);
                    if !deleted {
                        for (folder, flags) in folders {
                            let entry = stats.entry(folder).or_insert((flags, 0, 0));
                            entry.1 += 1;
                            entry.2 += m.size as i64;
                        }
                    }
                    Flow::Next
                });
                (result, Some(format), stats)
            },
        )
        .await
        .map_err(|e| Stop::Database(anyhow!("reader stopped: {e}")))?;
        let (result, format, stats) = read;
        let summary = match result {
            Ok(s) => s,
            Err(ReadError::Stopped) => return Err(Stop::Released),
            Err(e) => {
                let (message, detail) = explain(&e);
                self.upload_failed(job, message, detail.as_deref()).await?;
                return Ok(());
            }
        };
        if stats.is_empty() {
            self.upload_failed(
                job,
                "FayMail found no mail in this file. Check that the export includes mail, then upload it again.",
                None,
            )
            .await?;
            return Ok(());
        }
        let mut folders: Vec<Listed> = stats
            .iter()
            .filter_map(|(name, (flags, messages, bytes))| {
                let flags: Vec<String> = flags.iter().map(|f| f.to_string()).collect();
                let mut f = map(&crate::imap::folders::encode(name), &flags, Some('/'))?;
                f.messages = *messages;
                f.bytes = *bytes;
                Some(f)
            })
            .collect();
        order(&mut folders);
        let mut tx = begin(&self.pool, job.tenant).await?;
        sqlx::query("DELETE FROM import_folders WHERE tenant_id=$1 AND import_id=$2")
            .bind(job.tenant)
            .bind(job.import)
            .execute(&mut *tx)
            .await?;
        for f in folders.iter().filter(|f| !f.skipped) {
            sqlx::query(
                "INSERT INTO import_folders(tenant_id,import_id,source,target,special,selected,position,messages,bytes)
                VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)",
            )
            .bind(job.tenant)
            .bind(job.import)
            .bind(&f.source)
            .bind(&f.target)
            .bind(f.special)
            .bind(f.selected)
            .bind(f.position)
            .bind(f.messages.min(i32::MAX as i64) as i32)
            .bind(f.bytes)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "UPDATE import_uploads SET format=$3,messages=$4,unpacked_bytes=$5,skipped_entries=$6
            WHERE tenant_id=$1 AND import_id=$2",
        )
        .bind(job.tenant)
        .bind(job.import)
        .bind(format.map(Format::name))
        .bind(summary.messages as i64)
        .bind(summary.unpacked as i64)
        .bind(summary.skipped_entries as i32)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE imports SET state='ready',reason=NULL,resume=NULL,error=NULL,detail=NULL,lease_id=NULL,lease_expires_at=NULL
            WHERE tenant_id=$1 AND import_id=$2 AND lease_id=$3",
        )
        .bind(job.tenant)
        .bind(job.import)
        .bind(job.lease)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Copies the chosen folders, from where the last pass stopped.
    async fn copy_upload(
        &self,
        job: &Job,
        upload: &Upload,
        sums: Vec<Vec<u8>>,
    ) -> Result<(), Stop> {
        let Some(format) = upload.format.as_deref().map(|f| match f {
            "mbox" => Format::Mbox,
            "zip" => Format::Zip,
            _ => Format::Gz,
        }) else {
            return Err(Stop::Failed(Fail::Refused("The file was not read yet.")));
        };
        let mut tx = begin(&self.pool, job.tenant).await?;
        sqlx::query(
            "UPDATE imports SET state='copying',reason=NULL,resume=NULL,noticed=NULL WHERE tenant_id=$1 AND import_id=$2 AND lease_id=$3",
        )
        .bind(job.tenant)
        .bind(job.import)
        .bind(job.lease)
        .execute(&mut *tx)
        .await?;
        let rows: Vec<ChoiceRow> = sqlx::query_as(
            "SELECT source,target,special,selected,position FROM import_folders WHERE tenant_id=$1 AND import_id=$2",
        )
        .bind(job.tenant)
        .bind(job.import)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        // By the name the reader gives, the folder's IMAP name and order.
        let chosen: HashMap<String, (Folder, i32)> = rows
            .into_iter()
            .filter(|r| r.3)
            .map(|(source, target, special, _, position)| {
                let name = crate::imap::folders::decode(source.as_bytes())
                    .unwrap_or_else(|| source.clone());
                (
                    name,
                    (
                        Folder {
                            source,
                            target,
                            special,
                            validity: None,
                            last_uid: 0,
                        },
                        position,
                    ),
                )
            })
            .collect();
        let pieces = self.pieces(job, upload, sums);
        let limits = Limits::for_upload(upload.size as u64, max_message() as u64);
        let name = upload.file_name.clone();
        let start = (upload.entry as u32, upload.offset as u64);
        let (send, mut receive) = tokio::sync::mpsc::channel::<Message>(2);
        let reader =
            tokio::task::spawn_blocking(move || {
                mbox::read(pieces, format, &name, start, &limits, &mut |m| match send
                    .blocking_send(m)
                {
                    Ok(()) => Flow::Next,
                    Err(_) => Flow::Stop,
                })
            });
        let mut targets: HashMap<String, Option<Uuid>> = HashMap::new();
        let mut beat = Instant::now();
        let outcome: Result<(), Stop> = async {
            while let Some(m) = receive.recv().await {
                if beat.elapsed() > Duration::from_secs(30) {
                    beat = Instant::now();
                    self.alive(job).await?;
                }
                let (folders, flags, deleted) = sort(&m);
                let folder = (!deleted)
                    .then(|| {
                        folders
                            .iter()
                            .filter_map(|(n, _)| chosen.get(n))
                            .min_by_key(|(_, position)| *position)
                    })
                    .flatten();
                let Some((folder, _)) = folder else {
                    self.moved_on(job, &m, None, (0, 0, 0)).await?;
                    continue;
                };
                if !m.complete() || m.size as i64 > max_message() {
                    self.too_large_upload(job, folder, &m).await?;
                    self.moved_on(job, &m, Some(folder), (0, 0, 1)).await?;
                    continue;
                }
                let headers = mbox::headers(&m.raw);
                let message_id = super::super::message_id(headers);
                let meta = Meta {
                    uid: m.offset as i64,
                    flags,
                    deleted: false,
                    date: m.date,
                    size: m.size as i64,
                    message_id: message_id.clone(),
                    subject: None,
                };
                if let Some(id) = &message_id
                    && self.known(job, id).await?
                {
                    self.moved_on(job, &m, Some(folder), (0, 1, 0)).await?;
                    continue;
                }
                let mut target = match targets.get(&folder.source) {
                    Some(t) => *t,
                    None => self.target(job, folder).await?,
                };
                let copied = self.store(job, &mut target, folder, &m.raw, &meta).await?;
                targets.insert(folder.source.clone(), target);
                let counts = if copied { (1, 0, 0) } else { (0, 1, 0) };
                self.moved_on(job, &m, Some(folder), counts).await?;
            }
            Ok(())
        }
        .await;
        // Closing the channel stops the reader if the copy stopped early.
        drop(receive);
        let read = reader
            .await
            .map_err(|e| Stop::Database(anyhow!("reader stopped: {e}")))?;
        outcome?;
        match read {
            Ok(_) => self.upload_done(job).await?,
            Err(ReadError::Stopped) => return Err(Stop::Released),
            Err(e) => {
                let (message, detail) = explain(&e);
                self.upload_failed(job, message, detail.as_deref()).await?;
            }
        }
        Ok(())
    }

    /// Counts a message in its folder and moves the resume point past it.
    async fn moved_on(
        &self,
        job: &Job,
        m: &Message,
        folder: Option<&Folder>,
        (imported, present, failed): (i32, i32, i32),
    ) -> Result<(), Stop> {
        let mut tx = begin(&self.pool, job.tenant).await?;
        if let Some(folder) = folder {
            sqlx::query(
                "UPDATE import_folders SET imported=imported+$4,present=present+$5,failed=failed+$6
                WHERE tenant_id=$1 AND import_id=$2 AND source=$3",
            )
            .bind(job.tenant)
            .bind(job.import)
            .bind(&folder.source)
            .bind(imported)
            .bind(present)
            .bind(failed)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "UPDATE import_uploads SET resume_entry=$3,resume_offset=$4 WHERE tenant_id=$1 AND import_id=$2",
        )
        .bind(job.tenant)
        .bind(job.import)
        .bind(m.entry as i32)
        .bind(m.offset as i64 + 1)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Lists a message too large to import, and keeps it for Download when
    /// the whole of it was read.
    async fn too_large_upload(&self, job: &Job, folder: &Folder, m: &Message) -> Result<(), Stop> {
        let failure = Uuid::new_v4();
        let saved = m.complete();
        if saved {
            let obj = Failed {
                tenant: job.tenant,
                import: job.import,
                failure,
            };
            self.store.put(&obj, m.raw.clone()).await?;
        }
        let headers = mbox::headers(&m.raw);
        let error = if saved {
            too_large(m.size as i64)
        } else {
            format!(
                "{} Too large to keep here; it stays in your export file.",
                too_large(m.size as i64)
            )
        };
        let mut tx = begin(&self.pool, job.tenant).await?;
        sqlx::query(
            "INSERT INTO import_failures(tenant_id,import_id,failure_id,source,uid_validity,uid,internal_date,subject,size_bytes,kind,error,saved)
            VALUES($1,$2,$3,$4,$5,$6,to_timestamp($7),$8,$9,'too_large',left($10,500),$11)
            ON CONFLICT (tenant_id,import_id,source,uid_validity,uid) DO NOTHING",
        )
        .bind(job.tenant)
        .bind(job.import)
        .bind(failure)
        .bind(&folder.source)
        .bind(m.entry as i64)
        .bind(m.offset as i64)
        .bind(m.date.map(|d| d as f64))
        .bind(super::super::subject(headers))
        .bind(m.size as i64)
        .bind(error)
        .bind(saved)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// The copy is done: the file goes at once, and messages too large to
    /// import stay 7 days for Download.
    async fn upload_done(&self, job: &Job) -> Result<()> {
        let mut tx = begin(&self.pool, job.tenant).await?;
        let ended = sqlx::query(
            "UPDATE imports SET state='done',reason=NULL,resume=NULL,error=NULL,detail=NULL,finished_at=now(),
                first_pass_at=coalesce(first_pass_at,now()),last_pass_at=now(),lease_id=NULL,lease_expires_at=NULL
            WHERE tenant_id=$1 AND import_id=$2 AND lease_id=$3",
        )
        .bind(job.tenant)
        .bind(job.import)
        .bind(job.lease)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if ended > 0 {
            sqlx::query("INSERT INTO audit_events(tenant_id,action,subject) VALUES($1,'import.finished',$2)")
                .bind(job.tenant)
                .bind(job.import.to_string())
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        if ended > 0 {
            finished_upload(&self.pool, &self.store, job.tenant, job.import).await?;
            println!("Import {} finished", job.import);
        }
        Ok(())
    }

    /// The file could not be read or copied. It is kept 7 days for Try again.
    async fn upload_failed(&self, job: &Job, error: &str, detail: Option<&str>) -> Result<()> {
        let mut tx = begin(&self.pool, job.tenant).await?;
        sqlx::query(
            "UPDATE imports SET state='failed',reason='file',resume=$4,error=left($5,500),detail=left($6,500),
                finished_at=now(),lease_id=NULL,lease_expires_at=NULL
            WHERE tenant_id=$1 AND import_id=$2 AND lease_id=$3",
        )
        .bind(job.tenant)
        .bind(job.import)
        .bind(job.lease)
        .bind(if job.state == "reading" { "reading" } else { "copying" })
        .bind(error)
        .bind(detail)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE import_uploads SET keep_until=now()+interval '7 days' WHERE tenant_id=$1 AND import_id=$2",
        )
        .bind(job.tenant)
        .bind(job.import)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

/// Deletes a finished upload's pieces. Without saved messages, the whole
/// upload goes now; otherwise the saved messages go after 7 days.
async fn finished_upload(pool: &PgPool, store: &Store, tenant: Uuid, import: Uuid) -> Result<()> {
    let mut tx = begin(pool, tenant).await?;
    let row: Option<(i32, bool)> = sqlx::query_as(
        "SELECT u.chunks,EXISTS (SELECT 1 FROM import_failures f WHERE f.tenant_id=u.tenant_id AND f.import_id=u.import_id AND f.saved)
        FROM import_uploads u WHERE u.tenant_id=$1 AND u.import_id=$2 AND u.deleted_at IS NULL",
    )
    .bind(tenant)
    .bind(import)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    let Some((chunks, saved)) = row else {
        return Ok(());
    };
    if !saved {
        return delete_upload(pool, store, tenant, import).await;
    }
    for n in 0..chunks {
        store.delete(&Piece { tenant, import, n }).await?;
    }
    let mut tx = begin(pool, tenant).await?;
    sqlx::query(
        "UPDATE import_uploads SET keep_until=now()+interval '7 days' WHERE tenant_id=$1 AND import_id=$2",
    )
    .bind(tenant)
    .bind(import)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Deletes an upload's pieces and the failed messages kept from it.
pub async fn delete_upload(pool: &PgPool, store: &Store, tenant: Uuid, import: Uuid) -> Result<()> {
    let mut tx = begin(pool, tenant).await?;
    let chunks: Option<i32> = sqlx::query_scalar(
        "SELECT chunks FROM import_uploads WHERE tenant_id=$1 AND import_id=$2 AND deleted_at IS NULL",
    )
    .bind(tenant)
    .bind(import)
    .fetch_optional(&mut *tx)
    .await?;
    let failed: Vec<Uuid> = sqlx::query_scalar(
        "SELECT failure_id FROM import_failures WHERE tenant_id=$1 AND import_id=$2 AND saved",
    )
    .bind(tenant)
    .bind(import)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let Some(chunks) = chunks else {
        return Ok(());
    };
    for n in 0..chunks {
        store.delete(&Piece { tenant, import, n }).await?;
    }
    for failure in &failed {
        store
            .delete(&Failed {
                tenant,
                import,
                failure: *failure,
            })
            .await?;
    }
    let mut tx = begin(pool, tenant).await?;
    sqlx::query("UPDATE import_uploads SET deleted_at=now() WHERE tenant_id=$1 AND import_id=$2")
        .bind(tenant)
        .bind(import)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE import_failures SET saved=false WHERE tenant_id=$1 AND import_id=$2")
        .bind(tenant)
        .bind(import)
        .execute(&mut *tx)
        .await?;
    // An upload never started, or still copying after 30 days, ends here.
    sqlx::query(
        "UPDATE imports SET
            state=CASE WHEN state IN ('uploading','ready') THEN 'cancelled'
                WHEN state IN ('reading','copying','paused') THEN 'failed' ELSE state END,
            reason=CASE WHEN state IN ('uploading','ready','reading','copying','paused') THEN 'expired' ELSE reason END,
            finished_at=coalesce(finished_at,now()),lease_id=NULL,lease_expires_at=NULL
        WHERE tenant_id=$1 AND import_id=$2",
    )
    .bind(tenant)
    .bind(import)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO audit_events(tenant_id,action,subject) VALUES($1,'import.upload_deleted',$2)",
    )
    .bind(tenant)
    .bind(import.to_string())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Deletes uploads that ended or passed their keep date. Returns how many.
pub async fn sweep_uploads(pool: &PgPool, store: &Store) -> Result<u64> {
    let due: Vec<(Uuid, Uuid, i32)> =
        sqlx::query_as("SELECT tenant,import,chunks FROM fay_uploads_to_delete()")
            .fetch_all(pool)
            .await?;
    for (tenant, import, _) in &due {
        delete_upload(pool, store, *tenant, *import).await?;
    }
    Ok(due.len() as u64)
}

/// How long the file is kept once copying starts.
pub fn copy_days() -> i32 {
    COPY_DAYS
}
