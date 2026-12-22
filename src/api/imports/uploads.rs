//! Importing mail from an uploaded export file. The browser sends the file in
//! numbered pieces, each with its SHA-256; storage writes happen outside any
//! database transaction.
use super::*;
use crate::storage::{Failed, Piece};
use axum::body::Bytes;
use sha2::{Digest, Sha256};

/// An upload as a piece sees it: state, size, piece size, pieces, deleted,
/// and the checksum of this piece if it arrived before.
type PieceRow = (String, i64, i32, i32, bool, Option<Vec<u8>>);

/// The size of every piece but the last.
pub(super) const CHUNK: i64 = 8 * 1024 * 1024;
const TOO_LARGE: Error = Error(StatusCode::PAYLOAD_TOO_LARGE, "upload_too_large");
const FULL: Error = Error(StatusCode::INSUFFICIENT_STORAGE, "uploads_full");
const BAD_PIECE: Error = Error(StatusCode::UNPROCESSABLE_ENTITY, "piece_damaged");
const NOT_UPLOADING: Error = Error(StatusCode::CONFLICT, "upload_not_receiving");
const INCOMPLETE: Error = Error(StatusCode::CONFLICT, "upload_incomplete");
const NOT_READY: Error = Error(StatusCode::CONFLICT, "upload_not_ready");
const DELETED: Error = Error(StatusCode::CONFLICT, "upload_deleted");

/// The largest file one upload may be.
pub(super) fn max_file() -> i64 {
    std::env::var("FAY_IMPORT_UPLOAD_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20 * 1024 * 1024 * 1024)
}

/// All uploads not yet deleted, across accounts, may hold at most this.
fn max_total() -> i64 {
    std::env::var("FAY_IMPORT_UPLOADS_TOTAL_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(50 * 1024 * 1024 * 1024)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::api) struct NewUpload {
    file_name: String,
    size_bytes: i64,
    /// The first piece's SHA-256 in hex, so choosing the same file resumes.
    first_sha256: String,
}

/// Starts an upload into a mailbox, or returns the unfinished one for the
/// same file so the browser sends only the missing pieces.
pub(in crate::api) async fn create(
    Admin(mut g): Admin,
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(req): Json<NewUpload>,
) -> Result<Response, Error> {
    if !enabled(&app, &mut g.tx).await? {
        return Err(OFF);
    }
    let name: String = req
        .file_name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    let first = hex::decode(req.first_sha256.trim())
        .ok()
        .filter(|s| s.len() == 32)
        .ok_or(INVALID)?;
    if name.trim().is_empty() || req.size_bytes <= 0 {
        return Err(INVALID);
    }
    if req.size_bytes > max_file() {
        return Err(TOO_LARGE);
    }
    room(&mut g, id).await?;
    let tenant = g.tenant;
    sqlx::query("SELECT 1 FROM tenants WHERE tenant_id=$1 FOR UPDATE")
        .bind(tenant)
        .execute(&mut *g.tx)
        .await?;
    let same: Option<Uuid> = sqlx::query_scalar(
        "SELECT i.import_id FROM imports i JOIN import_uploads u USING (tenant_id,import_id)
        WHERE i.tenant_id=$1 AND i.mailbox_id=$2 AND i.state='uploading' AND u.deleted_at IS NULL
        AND u.file_name=$3 AND u.size_bytes=$4 AND u.first_sha256=$5",
    )
    .bind(tenant)
    .bind(id)
    .bind(&name)
    .bind(req.size_bytes)
    .bind(&first)
    .fetch_optional(&mut *g.tx)
    .await?;
    if let Some(same) = same {
        let value = view(&mut g.tx, same).await?;
        return g.finish(value).await.map(IntoResponse::into_response);
    }
    let running: i64 = sqlx::query_scalar(&format!(
        "SELECT count(*) FROM imports WHERE tenant_id=$1 AND state IN {RUNNING_STATES}"
    ))
    .bind(tenant)
    .fetch_one(&mut *g.tx)
    .await?;
    if running >= import::per_tenant() {
        return Err(TOO_MANY);
    }
    let fits: bool = sqlx::query_scalar("SELECT fay_upload_room($1,$2)")
        .bind(req.size_bytes)
        .bind(max_total())
        .fetch_one(&mut *g.tx)
        .await?;
    if !fits {
        return Err(FULL);
    }
    let import_id = Uuid::new_v4();
    let chunks = (req.size_bytes + CHUNK - 1) / CHUNK;
    // The file name fills the columns an IMAP import uses for its server.
    let host: String = name.chars().take(253).collect();
    let inserted = sqlx::query(
        "INSERT INTO imports(tenant_id,import_id,mailbox_id,kind,state,preset,host,port,username,created_by)
        VALUES($1,$2,$3,'upload','uploading','upload',$4,1,'upload',$5)",
    )
    .bind(tenant)
    .bind(import_id)
    .bind(id)
    .bind(&host)
    .bind(g.key.to_string())
    .execute(&mut *g.tx)
    .await;
    match inserted {
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => return Err(RUNNING),
        other => {
            other?;
        }
    }
    sqlx::query(
        "INSERT INTO import_uploads(tenant_id,import_id,file_name,size_bytes,first_sha256,chunk_bytes,chunks,keep_until)
        VALUES($1,$2,$3,$4,$5,$6,$7,now()+interval '2 days')",
    )
    .bind(tenant)
    .bind(import_id)
    .bind(&name)
    .bind(req.size_bytes)
    .bind(&first)
    .bind(CHUNK as i32)
    .bind(chunks as i32)
    .execute(&mut *g.tx)
    .await?;
    sqlx::query("INSERT INTO audit_events(tenant_id,actor,action,subject) VALUES($1,$2,'import.upload_started',$3)")
        .bind(tenant)
        .bind(g.key)
        .bind(import_id.to_string())
        .execute(&mut *g.tx)
        .await?;
    let value = view(&mut g.tx, import_id).await?;
    g.tx.commit().await?;
    Ok((StatusCode::CREATED, Json(value)).into_response())
}

/// One piece of the file. Sending a piece again is harmless.
pub(in crate::api) async fn piece(
    Admin(mut g): Admin,
    State(app): State<App>,
    Path((id, n)): Path<(Uuid, i32)>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Reply {
    let sent = headers
        .get("x-content-sha256")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| hex::decode(v.trim()).ok())
        .filter(|s| s.len() == 32)
        .ok_or(INVALID)?;
    let (tenant, key) = (g.tenant, g.key);
    let row: Option<PieceRow> = sqlx::query_as(
        "SELECT i.state,u.size_bytes,u.chunk_bytes,u.chunks,u.deleted_at IS NOT NULL,
            (SELECT p.sha256 FROM import_pieces p WHERE p.tenant_id=u.tenant_id AND p.import_id=u.import_id AND p.n=$3)
        FROM imports i JOIN import_uploads u USING (tenant_id,import_id) WHERE i.tenant_id=$1 AND i.import_id=$2",
    )
    .bind(tenant)
    .bind(id)
    .bind(n)
    .fetch_optional(&mut *g.tx)
    .await?;
    let (state, size, chunk, chunks, deleted, have) = row.ok_or(MISSING)?;
    if state != "uploading" || deleted {
        return Err(NOT_UPLOADING);
    }
    if n < 0 || n >= chunks {
        return Err(INVALID);
    }
    let expected = if n == chunks - 1 {
        size - n as i64 * chunk as i64
    } else {
        chunk as i64
    };
    if body.len() as i64 != expected {
        return Err(INVALID);
    }
    let sum = Sha256::digest(&body).to_vec();
    if sum != sent {
        return Err(BAD_PIECE);
    }
    if have.as_deref() == Some(sum.as_slice()) {
        return g.finish(json!({"n":n,"stored":true})).await;
    }
    g.tx.commit().await?;
    app.store
        .put(
            &Piece {
                tenant,
                import: id,
                n,
            },
            body.to_vec(),
        )
        .await
        .map_err(|e| {
            eprintln!("Upload piece not stored: {e}");
            Error(StatusCode::SERVICE_UNAVAILABLE, "storage_unavailable")
        })?;
    let mut tx = db::begin(&app.pool, tenant).await?;
    let state: Option<String> = sqlx::query_scalar(
        "SELECT state FROM imports WHERE tenant_id=$1 AND import_id=$2 FOR UPDATE",
    )
    .bind(tenant)
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if state.as_deref() != Some("uploading") {
        return Err(NOT_UPLOADING);
    }
    sqlx::query(
        "INSERT INTO import_pieces(tenant_id,import_id,n,sha256,size_bytes) VALUES($1,$2,$3,$4,$5)
        ON CONFLICT (tenant_id,import_id,n) DO NOTHING",
    )
    .bind(tenant)
    .bind(id)
    .bind(n)
    .bind(&sum)
    .bind(body.len() as i32)
    .execute(&mut *tx)
    .await?;
    // An upload left alone for 2 days is deleted.
    sqlx::query(
        "UPDATE import_uploads SET last_piece_at=now(),keep_until=greatest(keep_until,now()+interval '2 days')
        WHERE tenant_id=$1 AND import_id=$2",
    )
    .bind(tenant)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    let _ = key;
    tx.commit().await?;
    Ok(Json(json!({"n":n,"stored":true})))
}

/// All pieces arrived: the worker reads the file next.
pub(in crate::api) async fn complete(Admin(mut g): Admin, Path(id): Path<Uuid>) -> Reply {
    let row: Option<(String, i32, i64)> = sqlx::query_as(
        "SELECT i.state,u.chunks,(SELECT count(*) FROM import_pieces p WHERE p.tenant_id=u.tenant_id AND p.import_id=u.import_id)
        FROM imports i JOIN import_uploads u USING (tenant_id,import_id)
        WHERE i.tenant_id=$1 AND i.import_id=$2 FOR UPDATE OF i",
    )
    .bind(g.tenant)
    .bind(id)
    .fetch_optional(&mut *g.tx)
    .await?;
    let (state, chunks, have) = row.ok_or(MISSING)?;
    if state != "uploading" {
        return Err(NOT_UPLOADING);
    }
    if have != chunks as i64 {
        return Err(INCOMPLETE);
    }
    sqlx::query(
        "UPDATE imports SET state='reading',next_run_at=now() WHERE tenant_id=$1 AND import_id=$2",
    )
    .bind(g.tenant)
    .bind(id)
    .execute(&mut *g.tx)
    .await?;
    sqlx::query(
        "UPDATE import_uploads SET uploaded_at=now(),keep_until=now()+interval '7 days' WHERE tenant_id=$1 AND import_id=$2",
    )
    .bind(g.tenant)
    .bind(id)
    .execute(&mut *g.tx)
    .await?;
    let value = view(&mut g.tx, id).await?;
    g.change("import.upload_received", id.to_string(), value)
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::api) struct Begin {
    #[serde(default)]
    folders: Vec<Choice>,
    #[serde(default)]
    use_packs: bool,
}

/// The person chose the folders: copying starts.
pub(in crate::api) async fn start(
    Admin(mut g): Admin,
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(req): Json<Begin>,
) -> Reply {
    if !enabled(&app, &mut g.tx).await? {
        return Err(OFF);
    }
    let row: Option<(String, Uuid, bool)> = sqlx::query_as(
        "SELECT i.state,i.mailbox_id,u.deleted_at IS NOT NULL FROM imports i JOIN import_uploads u USING (tenant_id,import_id)
        WHERE i.tenant_id=$1 AND i.import_id=$2 FOR UPDATE OF i",
    )
    .bind(g.tenant)
    .bind(id)
    .fetch_optional(&mut *g.tx)
    .await?;
    let (state, mailbox, deleted) = row.ok_or(MISSING)?;
    if deleted {
        return Err(DELETED);
    }
    if state != "ready" {
        return Err(NOT_READY);
    }
    let room = room(&mut g, mailbox).await?;
    let use_packs = req.use_packs && !room["packs"].is_null();
    for c in &req.folders {
        sqlx::query(
            "UPDATE import_folders SET selected=$4 WHERE tenant_id=$1 AND import_id=$2 AND source=$3",
        )
        .bind(g.tenant)
        .bind(id)
        .bind(&c.source)
        .bind(c.selected)
        .execute(&mut *g.tx)
        .await?;
    }
    sqlx::query(
        "UPDATE imports SET state='copying',use_packs=$3,next_run_at=now() WHERE tenant_id=$1 AND import_id=$2",
    )
    .bind(g.tenant)
    .bind(id)
    .bind(use_packs)
    .execute(&mut *g.tx)
    .await?;
    sqlx::query(&format!(
        "UPDATE import_uploads SET keep_until=now()+interval '{} days' WHERE tenant_id=$1 AND import_id=$2",
        worker::copy_days()
    ))
    .bind(g.tenant)
    .bind(id)
    .execute(&mut *g.tx)
    .await?;
    let value = view(&mut g.tx, id).await?;
    g.change("import.started", id.to_string(), value).await
}

/// Try again on a failed upload, while its file is still kept.
pub(super) async fn retry_file(g: &mut Grant, id: Uuid) -> Result<(), Error> {
    let row: Option<(String, Option<String>, Option<String>, bool)> = sqlx::query_as(
        "SELECT i.state,i.reason,i.resume,u.deleted_at IS NOT NULL OR u.keep_until<now()
        FROM imports i JOIN import_uploads u USING (tenant_id,import_id)
        WHERE i.tenant_id=$1 AND i.import_id=$2 FOR UPDATE OF i",
    )
    .bind(g.tenant)
    .bind(id)
    .fetch_optional(&mut *g.tx)
    .await?;
    let (state, reason, resume, gone) = row.ok_or(MISSING)?;
    if gone {
        return Err(DELETED);
    }
    if state != "failed" || reason.as_deref() != Some("file") {
        return Err(ENDED);
    }
    let updated = sqlx::query(
        "UPDATE imports SET state=coalesce($3,'reading'),reason=NULL,resume=NULL,error=NULL,detail=NULL,finished_at=NULL,
            noticed=NULL,backoff=0,next_run_at=now() WHERE tenant_id=$1 AND import_id=$2",
    )
    .bind(g.tenant)
    .bind(id)
    .bind(resume)
    .execute(&mut *g.tx)
    .await;
    match updated {
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => Err(RUNNING),
        other => other.map(|_| ()).map_err(Into::into),
    }
}

/// A message too large to import, as it was in the uploaded file.
pub(super) async fn saved_message(
    app: &App,
    tenant: Uuid,
    id: Uuid,
    failure: Uuid,
    uid: i64,
) -> Result<Response, Error> {
    let raw = app
        .store
        .get(&Failed {
            tenant,
            import: id,
            failure,
        })
        .await
        .map_err(|_| GONE)?;
    Response::builder()
        .header(header::CONTENT_TYPE, "message/rfc822")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"message-{uid}.eml\""),
        )
        .header(header::CACHE_CONTROL, "no-store")
        .header("X-FayMail-Partial", "no")
        .body(Body::from(raw))
        .map_err(|_| Error(StatusCode::INTERNAL_SERVER_ERROR, "response_failed"))
}
