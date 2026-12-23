use super::*;
use crate::{inbox, storage::Object};
use axum::extract::Query;

pub(super) const UNAVAILABLE: Error =
    Error(StatusCode::SERVICE_UNAVAILABLE, "mail_storage_unavailable");

macro_rules! summary {
    () => {
        "SELECT jsonb_build_object(
        'id',email_id::text,'from',metadata->'from','to',metadata->'to','subject',metadata->'subject',
        'received_at',coalesce(internal_date,received_at),'has_attachments',jsonb_array_length(metadata->'attachments')>0,
        'size_bytes',size_bytes,'parse_warning',metadata->'parse_warning','folder_id',folder_id,
        'seen',flags&1<>0)
        FROM mail WHERE tenant_id=$1 AND mailbox_id=$2 AND state='ready'"
    };
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SyncRequest {
    last_email_id: String,
    limit: Option<u32>,
}

impl Grant {
    fn inbox(&self) -> Result<Uuid, Error> {
        let id = self.mailbox.ok_or(DENIED)?;
        self.require(id, "mail:read")?;
        Ok(id)
    }
}

pub(super) async fn sync(mut g: Grant, Json(request): Json<SyncRequest>) -> Reply {
    let mailbox = g.inbox()?;
    let limit = request.limit.unwrap_or(50).min(100) as usize;
    let cursor = request.last_email_id;
    if cursor.is_empty() || !cursor.bytes().all(|b| b.is_ascii_digit()) || limit == 0 {
        return Err(INVALID);
    }
    let after = cursor.parse::<i64>().map_err(|_| INVALID)?;
    let mut rows: Vec<Value> = sqlx::query_scalar(concat!(
        summary!(),
        " AND folder_id IS NULL AND email_id>$3 ORDER BY email_id LIMIT $4"
    ))
    .bind(g.tenant)
    .bind(mailbox)
    .bind(after)
    .bind((limit + 1) as i64)
    .fetch_all(&mut *g.tx)
    .await?;
    let more = rows.len() > limit;
    rows.truncate(limit);
    let next = rows
        .last()
        .and_then(|v| v["id"].as_str())
        .unwrap_or(&cursor);
    g.finish(json!({"emails":rows,"next_last_email_id":next,"has_more":more}))
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Page {
    before: Option<i64>,
    /// A folder from `GET /v1/mail/folders`. Without one, the INBOX.
    folder: Option<Uuid>,
}

/// Newest first, for people browsing. Clients that keep a copy use sync.
pub(super) async fn list(mut g: Grant, Query(page): Query<Page>) -> Reply {
    let mailbox = g.inbox()?;
    let mut rows: Vec<Value> = sqlx::query_scalar(concat!(
        summary!(),
        " AND folder_id IS NOT DISTINCT FROM $4 AND email_id<$3 ORDER BY email_id DESC LIMIT 51"
    ))
    .bind(g.tenant)
    .bind(mailbox)
    .bind(page.before.unwrap_or(i64::MAX))
    .bind(page.folder)
    .fetch_all(&mut *g.tx)
    .await?;
    let more = rows.len() > 50;
    rows.truncate(50);
    g.finish(json!({"emails":rows,"has_more":more})).await
}

/// Folder id (None for the INBOX), name, special use, messages, unseen.
type FolderRow = (Option<Uuid>, String, Option<String>, i64, i64);

/// The INBOX and the mailbox's folders, with their message counts. Names
/// are shown decoded; `name` is what mail apps see.
pub(super) async fn folders(mut g: Grant) -> Reply {
    let mailbox = g.inbox()?;
    let rows: Vec<FolderRow> = sqlx::query_as(
        "SELECT f.folder_id,f.name,f.special,
            (SELECT count(*) FROM mail m WHERE m.tenant_id=$1 AND m.mailbox_id=$2 AND m.state='ready'
                AND m.folder_id IS NOT DISTINCT FROM f.folder_id),
            (SELECT count(*) FROM mail m WHERE m.tenant_id=$1 AND m.mailbox_id=$2 AND m.state='ready'
                AND m.folder_id IS NOT DISTINCT FROM f.folder_id AND m.flags&1=0)
        FROM (SELECT NULL::uuid folder_id,'INBOX' name,NULL special,0 o
              UNION ALL SELECT folder_id,name,special,1 FROM folders WHERE tenant_id=$1 AND mailbox_id=$2) f
        ORDER BY f.o,lower(f.name)",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .fetch_all(&mut *g.tx)
    .await?;
    let folders: Vec<Value> = rows
        .into_iter()
        .map(|(id, name, special, messages, unseen)| {
            let display = crate::imap::folders::decode(name.as_bytes()).unwrap_or_else(|| name.clone());
            json!({"id":id,"name":name,"display_name":display,"special":special,"messages":messages,"unseen":unseen})
        })
        .collect();
    g.finish(json!({"folders":folders})).await
}

#[derive(sqlx::FromRow)]
struct Record {
    object_id: Uuid,
    backend: String,
    checksum: Vec<u8>,
    metadata: Value,
    /// Arrived with an empty return path, as bounces do. Mail that an app
    /// saved or that was moved has none either, but has a date of its own.
    bounce: bool,
}

/// A message's metadata and bytes, and whether it is a bounce.
pub(super) async fn load(
    mut g: Grant,
    app: &App,
    id: i64,
) -> Result<(Value, Vec<u8>, bool), Error> {
    let mailbox = g.inbox()?;
    let record: Record = sqlx::query_as(
        "SELECT object_id,backend,checksum,
        metadata || jsonb_build_object('id',email_id::text,'received_at',coalesce(internal_date,received_at),
        'size_bytes',size_bytes,'envelope_from',envelope_from,'folder_id',folder_id) AS metadata,
        envelope_from='' AND internal_date IS NULL AS bounce
        FROM mail WHERE tenant_id=$1 AND mailbox_id=$2 AND email_id=$3 AND state='ready'",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .bind(id)
    .fetch_one(&mut *g.tx)
    .await?;
    let obj = Object {
        tenant: g.tenant,
        mailbox,
        id: record.object_id,
    };
    g.tx.commit().await?;
    if record.backend != app.store.name() {
        return Err(UNAVAILABLE);
    }
    let bytes = app.store.get(&obj).await.map_err(|_| UNAVAILABLE)?;
    if Sha256::digest(&bytes)[..] != record.checksum {
        return Err(UNAVAILABLE);
    }
    Ok((record.metadata, bytes, record.bounce))
}

pub(super) async fn detail(g: Grant, State(app): State<App>, Path(id): Path<i64>) -> Reply {
    let (mut meta, bytes, _) = load(g, &app, id).await?;
    let edge = app.site.edge.clone();
    let ((text, html), references, authentication) = tokio::task::spawn_blocking(move || {
        let references = super::answer::references(&bytes);
        (
            bodies(&bytes),
            references,
            super::answer::authentication(&bytes, edge.as_deref()),
        )
    })
    .await
    .map_err(|_| UNAVAILABLE)?;
    meta["authentication"] = authentication;
    meta["references"] = json!(references);
    meta["text"] = json!(text);
    meta["html"] = json!(html);
    Ok(Json(meta))
}

fn download(bytes: Vec<u8>, filename: String) -> Response {
    // No sender-controlled values in response headers, including MIME types.
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
        ],
        bytes,
    )
        .into_response()
}

pub(super) async fn raw(
    g: Grant,
    State(app): State<App>,
    Path(id): Path<i64>,
) -> Result<Response, Error> {
    let (_, bytes, _) = load(g, &app, id).await?;
    Ok(download(bytes, format!("mail-{id}.eml")))
}

pub(super) async fn attachment(
    g: Grant,
    State(app): State<App>,
    Path((id, part)): Path<(i64, usize)>,
) -> Result<Response, Error> {
    let (meta, bytes, _) = load(g, &app, id).await?;
    if meta["attachments"].get(part).is_none() {
        return Err(MISSING);
    }
    let content = tokio::task::spawn_blocking(move || {
        let message = inbox::parse(&bytes)?;
        message
            .attachments()
            .nth(part)
            .map(|attachment| attachment.decoded().into_owned())
    })
    .await
    .map_err(|_| UNAVAILABLE)?
    .ok_or(MISSING)?;
    Ok(download(content, format!("attachment-{id}-{part}.bin")))
}

// HTML is a secondary view. Only formatting survives. No attributes, links,
// embedded media, CSS or remote requests. Large HTML remains available in raw MIME.
fn bodies(raw: &[u8]) -> (Option<String>, Option<String>) {
    let Some(message) = inbox::parse(raw) else {
        return (None, None);
    };
    let text = message
        .text_bodies()
        .map(|part| part.into_owned())
        .collect::<Vec<_>>();
    let text = (!text.is_empty()).then(|| text.join("\n"));
    let mut html = String::new();
    for part in message
        .html_body()
        .filter(|p| matches!(p.kind(), mail_parser::PartKind::Html))
    {
        if let Some(value) = part.text() {
            if html.len() + value.len() > 512 * 1024 {
                return (text, None);
            }
            html.push_str(&value);
        }
    }
    let html = (!html.is_empty()).then(|| {
        ammonia::Builder::default()
            .tags(
                [
                    "p",
                    "br",
                    "div",
                    "strong",
                    "b",
                    "i",
                    "em",
                    "u",
                    "s",
                    "pre",
                    "code",
                    "ul",
                    "ol",
                    "li",
                    "blockquote",
                    "h1",
                    "h2",
                    "h3",
                    "h4",
                    "table",
                    "thead",
                    "tbody",
                    "tr",
                    "td",
                    "th",
                    "hr",
                ]
                .into_iter()
                .collect(),
            )
            .tag_attributes(Default::default())
            .generic_attributes(Default::default())
            .link_rel(None)
            .clean(&html)
            .to_string()
    });
    (text, html)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn html_is_inert() {
        let raw=b"From: x@y.test\r\nContent-Type: text/html\r\n\r\n<p style='color:red' onclick='x()'>Hello <b>World</b></p><img src='https://test.invalid'><script>alert(1)</script>";
        let (text, html) = bodies(raw);
        assert!(text.unwrap().contains("Hello"));
        assert_eq!(html.unwrap(), "<p>Hello <b>World</b></p>");
    }
}

const FOLDER_GONE: Error = Error(StatusCode::NOT_FOUND, "folder_not_found");
const NOT_IN_TRASH: Error = Error(StatusCode::CONFLICT, "not_in_trash");

/// The HTTP error for a refused folder change.
fn refused(refusal: crate::mailbox::Refusal) -> Error {
    use crate::mailbox::Refusal::*;
    Error(
        StatusCode::CONFLICT,
        match refusal {
            Exists => "folder_exists",
            Invalid => "invalid_folder_name",
            Limit => "too_many_folders",
            Special => "special_folder",
            Children => "folder_has_folders",
            Itself => "folder_inside_itself",
            TooLong => "folder_name_too_long",
        },
    )
}

/// Object, backend, checksum, flags, folder and date of a stored message.
type Stored = (Uuid, String, Vec<u8>, i16, Option<Uuid>, i64);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Target {
    /// A folder from `GET /v1/mail/folders`. Null for the INBOX.
    folder: Option<Uuid>,
}

/// Moves a message to another folder. It gets a new ID there, as in IMAP.
/// A move takes the original's storage, so it works in a full mailbox.
pub(super) async fn relocate(
    mut g: Grant,
    State(app): State<App>,
    Path(id): Path<i64>,
    Json(target): Json<Target>,
) -> Reply {
    let mailbox = g.inbox()?;
    let found: Option<Stored> = sqlx::query_as(
        "SELECT object_id,backend,checksum,flags,folder_id,
            floor(extract(epoch FROM coalesce(internal_date,received_at)))::bigint
        FROM mail WHERE tenant_id=$1 AND mailbox_id=$2 AND email_id=$3 AND state='ready'",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .bind(id)
    .fetch_optional(&mut *g.tx)
    .await?;
    let (object, backend, checksum, flags, folder, date) = found.ok_or(MISSING)?;
    if let Some(to) = target.folder {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM folders WHERE tenant_id=$1 AND mailbox_id=$2 AND folder_id=$3)",
        )
        .bind(g.tenant)
        .bind(mailbox)
        .bind(to)
        .fetch_one(&mut *g.tx)
        .await?;
        if !exists {
            return Err(FOLDER_GONE);
        }
    }
    let tenant = g.tenant;
    g.tx.commit().await?;
    if folder == target.folder {
        return Ok(Json(json!({"id":id.to_string(),"folder_id":folder})));
    }
    if backend != app.store.name() {
        return Err(UNAVAILABLE);
    }
    let obj = Object {
        tenant,
        mailbox,
        id: object,
    };
    let raw = app.store.get(&obj).await.map_err(|_| UNAVAILABLE)?;
    if Sha256::digest(&raw)[..] != checksum {
        return Err(UNAVAILABLE);
    }
    let moved = inbox::file(
        &app.pool,
        &app.store,
        tenant,
        mailbox,
        target.folder,
        &raw,
        flags as u8,
        Some(date),
        Some(object),
    )
    .await
    .map_err(|_| UNAVAILABLE)?;
    // Gone meanwhile, or the folder was deleted.
    let new = moved.ok_or(MISSING)?;
    Ok(Json(
        json!({"id":new.to_string(),"folder_id":target.folder}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Seen {
    seen: bool,
}

/// Marks a message read or unread, for every mail app too.
pub(super) async fn seen(mut g: Grant, Path(id): Path<i64>, Json(req): Json<Seen>) -> Reply {
    let mailbox = g.inbox()?;
    let modseq = crate::mailbox::bump(&mut g.tx, g.tenant, mailbox)
        .await
        .map_err(|_| UNAVAILABLE)?;
    let done = sqlx::query(
        "UPDATE mail SET modseq=$5,flags=CASE WHEN $4 THEN flags|1::int2 ELSE flags&(~1)::int2 END
        WHERE tenant_id=$1 AND mailbox_id=$2 AND email_id=$3 AND state='ready'",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .bind(id)
    .bind(req.seen)
    .bind(modseq)
    .execute(&mut *g.tx)
    .await?
    .rows_affected();
    if done == 0 {
        return Err(MISSING);
    }
    g.finish(json!({"id":id.to_string(),"seen":req.seen})).await
}

/// Deletes a message for good. Only from Trash: elsewhere, move it there.
pub(super) async fn remove(mut g: Grant, State(app): State<App>, Path(id): Path<i64>) -> Reply {
    let mailbox = g.inbox()?;
    let found: Option<(Option<Uuid>, Option<String>)> = sqlx::query_as(
        "SELECT m.folder_id,f.special FROM mail m LEFT JOIN folders f USING(tenant_id,mailbox_id,folder_id)
        WHERE m.tenant_id=$1 AND m.mailbox_id=$2 AND m.email_id=$3 AND m.state='ready'",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .bind(id)
    .fetch_optional(&mut *g.tx)
    .await?;
    let (folder, special) = found.ok_or(MISSING)?;
    if special.as_deref() != Some("trash") {
        return Err(NOT_IN_TRASH);
    }
    let tenant = g.tenant;
    g.tx.commit().await?;
    let removed = crate::mailbox::remove(
        &app.pool,
        &app.store,
        tenant,
        mailbox,
        folder,
        Some(&[id]),
        true,
    )
    .await
    .map_err(|_| UNAVAILABLE)?;
    if removed.is_empty() {
        return Err(MISSING);
    }
    Ok(Json(json!({"id":id.to_string(),"deleted":true})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FolderName {
    /// As people write it. "/" separates levels.
    name: String,
}

pub(super) async fn create_folder(mut g: Grant, Json(req): Json<FolderName>) -> Reply {
    let mailbox = g.inbox()?;
    let name = crate::imap::folders::encode(req.name.trim());
    crate::mailbox::create(&mut g.tx, g.tenant, mailbox, name.as_bytes())
        .await
        .map_err(|_| UNAVAILABLE)?
        .map_err(refused)?;
    let id: Uuid = sqlx::query_scalar(
        "SELECT folder_id FROM folders WHERE tenant_id=$1 AND mailbox_id=$2 AND name=$3",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .bind(&name)
    .fetch_one(&mut *g.tx)
    .await?;
    g.finish(json!({"id":id,"name":name,"display_name":req.name.trim()}))
        .await
}

pub(super) async fn rename_folder(
    mut g: Grant,
    Path(id): Path<Uuid>,
    Json(req): Json<FolderName>,
) -> Reply {
    let mailbox = g.inbox()?;
    let found: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT name,special FROM folders WHERE tenant_id=$1 AND mailbox_id=$2 AND folder_id=$3",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .bind(id)
    .fetch_optional(&mut *g.tx)
    .await?;
    let (from, special) = found.ok_or(FOLDER_GONE)?;
    let name = crate::imap::folders::encode(req.name.trim());
    crate::mailbox::rename(
        &mut g.tx,
        g.tenant,
        mailbox,
        &from,
        special.is_some(),
        name.as_bytes(),
    )
    .await
    .map_err(|_| UNAVAILABLE)?
    .map_err(refused)?;
    g.finish(json!({"id":id,"name":name,"display_name":req.name.trim()}))
        .await
}

/// Deletes a folder and the mail in it.
pub(super) async fn delete_folder(g: Grant, State(app): State<App>, Path(id): Path<Uuid>) -> Reply {
    let mailbox = g.inbox()?;
    let tenant = g.tenant;
    g.tx.commit().await?;
    crate::mailbox::delete(&app.pool, &app.store, tenant, mailbox, id)
        .await
        .map_err(|_| UNAVAILABLE)?
        .map_err(refused)?;
    Ok(Json(json!({"id":id,"deleted":true})))
}
