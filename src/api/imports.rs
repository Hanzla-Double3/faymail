//! Importing mail from another provider: preview, start, follow, finish.
//! The old server is contacted outside any database transaction.
use super::{admin::Admin, *};
use crate::import::{
    self, Preset,
    client::{Client, Fail, Part, Tok},
    worker,
};
use axum::{
    body::Body,
    http::header,
    response::{IntoResponse, Response},
};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

const OFF: Error = Error(StatusCode::CONFLICT, "imports_off");
const SEND_ONLY: Error = Error(StatusCode::CONFLICT, "send_only_mailbox");
const RUNNING: Error = Error(StatusCode::CONFLICT, "import_running");
const TOO_MANY: Error = Error(StatusCode::CONFLICT, "too_many_imports");
const ENDED: Error = Error(StatusCode::CONFLICT, "import_ended");
const UNAVAILABLE: Error = Error(StatusCode::CONFLICT, "import_preset_unavailable");
const BUSY: Error = Error(StatusCode::TOO_MANY_REQUESTS, "import_checks_limited");
const GONE: Error = Error(StatusCode::CONFLICT, "import_message_unavailable");
const NOT_IMAP: Error = Error(StatusCode::CONFLICT, "import_is_upload");
/// Imports that still run or wait for the person, of either kind.
const RUNNING_STATES: &str =
    "('uploading','reading','ready','copying','syncing','finishing','paused')";

mod uploads;
pub(super) use uploads::{
    complete as upload_complete, create as upload_create, piece as upload_piece,
    start as upload_start,
};
/// Time allowed for signing in and listing folders with their sizes.
const CHECK: Duration = Duration::from_secs(150);
/// Sign-in attempts against old servers per account and hour.
fn checks_per_hour() -> usize {
    std::env::var("FAY_IMPORT_CHECKS_PER_HOUR")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20)
}

/// Whether this server runs imports: FAY_IMPORTS=on, and on a hosted server
/// also the operator's switch.
async fn enabled(app: &App, tx: &mut Tx) -> Result<bool, Error> {
    if !import::configured() {
        return Ok(false);
    }
    if !app.site.saas {
        return Ok(true);
    }
    Ok(sqlx::query_scalar("SELECT fay_imports_enabled()")
        .fetch_one(&mut **tx)
        .await?)
}

pub(super) async fn on(app: &App, tx: &mut Tx) -> Result<bool, Error> {
    enabled(app, tx).await
}

/// Counts sign-in attempts so FayMail cannot be used to guess passwords.
fn allow_check(tenant: Uuid) -> bool {
    static SEEN: Mutex<Option<HashMap<Uuid, Vec<Instant>>>> = Mutex::new(None);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let map = seen.get_or_insert_with(HashMap::new);
    let now = Instant::now();
    map.retain(|_, times| {
        times.retain(|t| now.duration_since(*t) < Duration::from_secs(3600));
        !times.is_empty()
    });
    let times = map.entry(tenant).or_default();
    if times.len() >= checks_per_hour() {
        return false;
    }
    times.push(now);
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Source {
    preset: String,
    host: Option<String>,
    port: Option<u16>,
    username: String,
    password: String,
}

impl Source {
    fn server(&self) -> Result<(&'static Preset, String, u16), Error> {
        let preset = import::preset(&self.preset).ok_or(INVALID)?;
        if !preset.available {
            return Err(UNAVAILABLE);
        }
        let username = self.username.trim();
        if username.is_empty()
            || username.len() > 320
            || self.password.is_empty()
            || self.password.len() > 1024
        {
            return Err(INVALID);
        }
        if preset.id == "other" {
            let host = self
                .host
                .as_deref()
                .unwrap_or_default()
                .trim()
                .trim_end_matches('.')
                .to_ascii_lowercase();
            let port = self.port.unwrap_or(993);
            if host.is_empty() || import::client::mode(&host, port).is_none() {
                return Err(INVALID);
            }
            Ok((preset, host, port))
        } else {
            Ok((preset, preset.host.to_string(), preset.port))
        }
    }
}

/// A refused sign-in, with what to do about it and the provider's help page.
fn refused(preset: &Preset, fail: &Fail) -> Response {
    let (code, message, help) = import::advice(preset, fail);
    let detail = match fail {
        Fail::Refused(_) => String::new(),
        other => other.to_string(),
    };
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"error":code,"message":message,"help":(!help.is_empty()).then_some(help),"detail":detail})),
    )
        .into_response()
}

async fn sign_in(host: &str, port: u16, username: &str, password: &str) -> Result<Client, Fail> {
    let mut conn = Client::connect(host, port).await?;
    conn.login(username, password).await?;
    Ok(conn)
}

pub(super) async fn presets(Admin(mut g): Admin, State(app): State<App>) -> Reply {
    let enabled = enabled(&app, &mut g.tx).await?;
    g.finish(
        json!({"enabled":enabled,"presets":import::PRESETS,"per_account":import::per_tenant()}),
    )
    .await
}

/// Free storage for the mailbox, and whether storage packs could help.
async fn room(g: &mut Grant, mailbox: Uuid) -> Result<Value, Error> {
    let row: Option<(bool, bool, i64, Option<i64>)> = sqlx::query_as(
        "SELECT m.receives,m.active,t.quota_bytes+t.pack_bytes-t.used_bytes,m.quota_bytes-m.used_bytes
        FROM mailboxes m JOIN tenants t USING (tenant_id) WHERE m.tenant_id=$1 AND m.mailbox_id=$2",
    )
    .bind(g.tenant)
    .bind(mailbox)
    .fetch_optional(&mut *g.tx)
    .await?;
    let (receives, active, account, own) = row.ok_or(MISSING)?;
    if !receives {
        return Err(SEND_ONLY);
    }
    if !active {
        return Err(MISSING);
    }
    let budget: Value = sqlx::query_scalar("SELECT fay_budget($1)")
        .bind(g.tenant)
        .fetch_one(&mut *g.tx)
        .await?;
    let free = own.map_or(account, |o| o.min(account)).max(0);
    let packs = budget["available"] == true && !budget["cap"].is_null();
    Ok(
        json!({"free_bytes":free,"mailbox_limited":own.is_some_and(|o| o < account),
        "packs":packs.then(|| json!({"cap":budget["cap"],"used":budget["used"],
            "storage_bytes":budget["storage_bytes"],"storage_price":budget["storage_price"]}))}),
    )
}

pub(super) async fn check(
    Admin(mut g): Admin,
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(req): Json<Source>,
) -> Result<Response, Error> {
    if !enabled(&app, &mut g.tx).await? {
        return Err(OFF);
    }
    let (preset, host, port) = req.server()?;
    let room = room(&mut g, id).await?;
    let tenant = g.tenant;
    g.tx.commit().await?;
    if !allow_check(tenant) {
        return Err(BUSY);
    }
    let listed = tokio::time::timeout(CHECK, async {
        let mut conn = sign_in(&host, port, req.username.trim(), &req.password).await?;
        let folders = import::list(&mut conn).await?;
        conn.logout().await;
        Ok::<_, Fail>(folders)
    })
    .await
    .unwrap_or_else(|_| {
        Err(Fail::Network(
            "The server took too long to list its folders".into(),
        ))
    });
    match listed {
        Ok(folders) => Ok(Json(
            json!({"server":{"host":host,"port":port},"folders":folders,"storage":room}),
        )
        .into_response()),
        Err(fail) => Ok(refused(preset, &fail)),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Choice {
    source: String,
    selected: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Start {
    preset: String,
    host: Option<String>,
    port: Option<u16>,
    username: String,
    password: String,
    #[serde(default)]
    folders: Vec<Choice>,
    #[serde(default)]
    use_packs: bool,
}

pub(super) async fn start(
    Admin(mut g): Admin,
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(req): Json<Start>,
) -> Result<Response, Error> {
    if !enabled(&app, &mut g.tx).await? {
        return Err(OFF);
    }
    let source = Source {
        preset: req.preset.clone(),
        host: req.host.clone(),
        port: req.port,
        username: req.username.clone(),
        password: req.password.clone(),
    };
    let (preset, host, port) = source.server()?;
    let room = room(&mut g, id).await?;
    let use_packs = req.use_packs && !room["packs"].is_null();
    let (tenant, key) = (g.tenant, g.key);
    let running: i64 = sqlx::query_scalar(&format!(
        "SELECT count(*) FROM imports WHERE tenant_id=$1 AND state IN {RUNNING_STATES}"
    ))
    .bind(tenant)
    .fetch_one(&mut *g.tx)
    .await?;
    if running >= import::per_tenant() {
        return Err(TOO_MANY);
    }
    g.tx.commit().await?;
    if !allow_check(tenant) {
        return Err(BUSY);
    }
    let username = source.username.trim().to_string();
    // The folders come from the server again, so the mapping is FayMail's own.
    let listed = tokio::time::timeout(CHECK, async {
        let mut conn = sign_in(&host, port, &username, &source.password).await?;
        let folders = import::list(&mut conn).await?;
        conn.logout().await;
        Ok::<_, Fail>(folders)
    })
    .await
    .unwrap_or_else(|_| {
        Err(Fail::Network(
            "The server took too long to list its folders".into(),
        ))
    });
    let folders = match listed {
        Ok(f) => f,
        Err(fail) => return Ok(refused(preset, &fail)),
    };
    let chosen: HashMap<&str, bool> = req
        .folders
        .iter()
        .map(|c| (c.source.as_str(), c.selected))
        .collect();
    let import_id = Uuid::new_v4();
    let sealed = crate::secrets::seal(
        &app.master,
        &worker::context(tenant, import_id),
        source.password.as_bytes(),
    )
    .map_err(|_| Error(StatusCode::INTERNAL_SERVER_ERROR, "encryption_failed"))?;
    let mut tx = db::begin(&app.pool, tenant).await?;
    sqlx::query("SELECT 1 FROM tenants WHERE tenant_id=$1 FOR UPDATE")
        .bind(tenant)
        .execute(&mut *tx)
        .await?;
    let running: i64 = sqlx::query_scalar(&format!(
        "SELECT count(*) FROM imports WHERE tenant_id=$1 AND state IN {RUNNING_STATES}"
    ))
    .bind(tenant)
    .fetch_one(&mut *tx)
    .await?;
    if running >= import::per_tenant() {
        return Err(TOO_MANY);
    }
    let inserted = sqlx::query(
        "INSERT INTO imports(tenant_id,import_id,mailbox_id,preset,host,port,username,secret,use_packs,created_by)
        VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
    )
    .bind(tenant)
    .bind(import_id)
    .bind(id)
    .bind(preset.id)
    .bind(&host)
    .bind(port as i32)
    .bind(&username)
    .bind(&sealed)
    .bind(use_packs)
    .bind(key.to_string())
    .execute(&mut *tx)
    .await;
    match inserted {
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => return Err(RUNNING),
        other => {
            other?;
        }
    }
    for f in folders.iter().filter(|f| !f.skipped) {
        let selected = chosen.get(f.source.as_str()).copied().unwrap_or(f.selected);
        sqlx::query(
            "INSERT INTO import_folders(tenant_id,import_id,source,target,special,selected,position,messages,bytes)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)",
        )
        .bind(tenant)
        .bind(import_id)
        .bind(&f.source)
        .bind(&f.target)
        .bind(f.special)
        .bind(selected)
        .bind(f.position)
        .bind(f.messages.min(i32::MAX as i64) as i32)
        .bind(f.bytes)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("INSERT INTO audit_events(tenant_id,actor,action,subject) VALUES($1,$2,'import.started',$3)")
        .bind(tenant)
        .bind(key)
        .bind(import_id.to_string())
        .execute(&mut *tx)
        .await?;
    let value = view(&mut tx, import_id).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(value)).into_response())
}

/// One import as the dashboard shows it. Never includes the password.
async fn view(tx: &mut Tx, id: Uuid) -> Result<Value, Error> {
    let value: Option<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('import_id',i.import_id,'mailbox_id',i.mailbox_id,'kind',i.kind,'state',i.state,'reason',i.reason,
            'resume',i.resume,'error',i.error,'detail',i.detail,'preset',i.preset,'host',i.host,'port',i.port,'username',i.username,
            'use_packs',i.use_packs,'created_at',i.created_at,'first_pass_at',i.first_pass_at,
            'last_pass_at',i.last_pass_at,'finished_at',i.finished_at,'secret_deleted_at',i.secret_deleted_at,
            'next_run_at',i.next_run_at,'password_kept',i.kind='imap' AND i.secret_deleted_at IS NULL AND i.state IN ('copying','syncing','finishing','paused'),
            'password_deleted_by',CASE WHEN i.state='syncing' THEN i.first_pass_at+interval '14 days' END,
            'failures',(SELECT count(*) FROM import_failures x WHERE x.tenant_id=i.tenant_id AND x.import_id=i.import_id),
            'folders',coalesce((SELECT jsonb_agg(jsonb_build_object('source',f.source,'target',f.target,'special',f.special,
                'selected',f.selected,'messages',f.messages,'bytes',f.bytes,'imported',f.imported,'present',f.present,
                'failed',f.failed) ORDER BY f.position) FROM import_folders f
                WHERE f.tenant_id=i.tenant_id AND f.import_id=i.import_id),'[]'::jsonb),
            'upload',(SELECT jsonb_build_object('file_name',u.file_name,'size_bytes',u.size_bytes,'chunk_bytes',u.chunk_bytes,
                'chunks',u.chunks,'format',u.format,'keep_until',u.keep_until,'deleted',u.deleted_at IS NOT NULL,
                'messages',u.messages,'skipped_entries',u.skipped_entries,
                'received_bytes',(SELECT coalesce(sum(p.size_bytes),0) FROM import_pieces p
                    WHERE p.tenant_id=u.tenant_id AND p.import_id=u.import_id),
                'missing',CASE WHEN i.state='uploading' THEN (SELECT coalesce(jsonb_agg(s.n ORDER BY s.n),'[]'::jsonb)
                    FROM generate_series(0,u.chunks-1) s(n) WHERE NOT EXISTS (SELECT 1 FROM import_pieces p
                    WHERE p.tenant_id=u.tenant_id AND p.import_id=u.import_id AND p.n=s.n)) END)
                FROM import_uploads u WHERE u.tenant_id=i.tenant_id AND u.import_id=i.import_id))
        FROM imports i WHERE i.import_id=$1",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    let mut value = value.ok_or(MISSING)?;
    // Show the folder names as people read them.
    if let Some(folders) = value["folders"].as_array_mut() {
        for f in folders {
            let name = f["source"]
                .as_str()
                .map(|s| crate::imap::folders::decode(s.as_bytes()).unwrap_or_else(|| s.into()));
            f["name"] = json!(name);
            let target = f["target"]
                .as_str()
                .map(|s| crate::imap::folders::decode(s.as_bytes()).unwrap_or_else(|| s.into()));
            f["target_name"] = json!(target.unwrap_or_else(|| "Inbox".into()));
        }
    }
    Ok(value)
}

pub(super) async fn list(Admin(mut g): Admin, Path(id): Path<Uuid>) -> Reply {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT import_id FROM imports WHERE tenant_id=$1 AND mailbox_id=$2 ORDER BY created_at DESC LIMIT 20",
    )
    .bind(g.tenant)
    .bind(id)
    .fetch_all(&mut *g.tx)
    .await?;
    let mut imports = vec![];
    for import in ids {
        imports.push(view(&mut g.tx, import).await?);
    }
    g.finish(json!({"imports":imports})).await
}

pub(super) async fn get(
    Admin(mut g): Admin,
    State(app): State<App>,
    Path(id): Path<Uuid>,
) -> Reply {
    let mut value = view(&mut g.tx, id).await?;
    // An upload waiting for folders shows whether they fit, as a check does.
    if value["state"] == "ready"
        && let Some(mailbox) = value["mailbox_id"].as_str().and_then(|m| m.parse().ok())
    {
        value["storage"] = room(&mut g, mailbox).await.unwrap_or(Value::Null);
    }
    let domain: String = sqlx::query_scalar(
        "SELECT m.domain FROM imports i JOIN mailboxes m USING (tenant_id,mailbox_id) WHERE i.tenant_id=$1 AND i.import_id=$2",
    )
    .bind(g.tenant)
    .bind(id)
    .fetch_one(&mut *g.tx)
    .await?;
    g.tx.commit().await?;
    // Whether the domain's mail already comes here, for the move checklist.
    if let Some(expected) = app.site.mx.as_deref()
        && matches!(
            value["state"].as_str(),
            Some("syncing" | "paused" | "finishing")
        )
    {
        let found = mx(&domain).await;
        let here = found.as_ref().map(|hosts| {
            hosts.iter().any(|h| {
                h.trim_end_matches('.')
                    .eq_ignore_ascii_case(expected.trim_end_matches('.'))
            })
        });
        value["mx"] = json!({"domain":domain,"expected":expected,"found":found,"here":here});
    }
    Ok(Json(value))
}

/// The hosts a domain's MX records name, or None when DNS gave no answer.
async fn mx(domain: &str) -> Option<Vec<String>> {
    let mut cmd = tokio::process::Command::new("dig");
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .kill_on_drop(true)
        .args([
            "-r",
            "+short",
            "+time=3",
            "+tries=1",
            "MX",
            &format!("{domain}."),
        ]);
    let output = tokio::time::timeout(Duration::from_secs(5), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|l| l.split_whitespace().nth(1).map(str::to_string))
            .take(10)
            .collect(),
    )
}

pub(super) async fn failures(Admin(mut g): Admin, Path(id): Path<Uuid>) -> Reply {
    view(&mut g.tx, id).await?;
    let mut rows: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('failure_id',failure_id,'source',source,'uid',uid,'date',internal_date,
            'subject',subject,'size_bytes',size_bytes,'kind',kind,'error',error,'detail',detail,'retry',retry,'saved',saved)
        FROM import_failures WHERE tenant_id=$1 AND import_id=$2 ORDER BY source,uid LIMIT 1000",
    )
    .bind(g.tenant)
    .bind(id)
    .fetch_all(&mut *g.tx)
    .await?;
    for r in &mut rows {
        let name = r["source"]
            .as_str()
            .map(|s| crate::imap::folders::decode(s.as_bytes()).unwrap_or_else(|| s.into()));
        r["folder"] = json!(name);
    }
    g.finish(json!({"failures":rows})).await
}

/// The state of an import that still runs or waits for the person, or `ENDED`.
async fn active(tx: &mut Tx, tenant: Uuid, id: Uuid) -> Result<String, Error> {
    let state: String = sqlx::query_scalar(
        "SELECT state FROM imports WHERE tenant_id=$1 AND import_id=$2 FOR UPDATE",
    )
    .bind(tenant)
    .bind(id)
    .fetch_one(&mut **tx)
    .await?;
    if matches!(
        state.as_str(),
        "uploading" | "reading" | "ready" | "copying" | "syncing" | "finishing" | "paused"
    ) {
        Ok(state)
    } else {
        Err(ENDED)
    }
}

async fn kind(tx: &mut Tx, tenant: Uuid, id: Uuid) -> Result<String, Error> {
    Ok(
        sqlx::query_scalar("SELECT kind FROM imports WHERE tenant_id=$1 AND import_id=$2")
            .bind(tenant)
            .bind(id)
            .fetch_one(&mut **tx)
            .await?,
    )
}

/// An IMAP import that still holds its password, or an error.
async fn active_imap(tx: &mut Tx, tenant: Uuid, id: Uuid) -> Result<String, Error> {
    if kind(tx, tenant, id).await? != "imap" {
        return Err(NOT_IMAP);
    }
    active(tx, tenant, id).await
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct Retry {
    failure_ids: Option<Vec<Uuid>>,
}

pub(super) async fn retry(
    Admin(mut g): Admin,
    Path(id): Path<Uuid>,
    body: Option<Json<Retry>>,
) -> Reply {
    active_imap(&mut g.tx, g.tenant, id).await?;
    let ids = body.and_then(|Json(b)| b.failure_ids);
    let marked = sqlx::query(
        "UPDATE import_failures SET retry=true WHERE tenant_id=$1 AND import_id=$2 AND kind='unreadable'
        AND ($3::uuid[] IS NULL OR failure_id=ANY($3))",
    )
    .bind(g.tenant)
    .bind(id)
    .bind(ids)
    .execute(&mut *g.tx)
    .await?
    .rows_affected();
    soon(&mut g.tx, g.tenant, id).await?;
    g.finish(json!({"retrying":marked})).await
}

/// Runs the import's next pass now, unless it waits for a new password.
async fn soon(tx: &mut Tx, tenant: Uuid, id: Uuid) -> Result<(), Error> {
    sqlx::query(
        "UPDATE imports SET next_run_at=least(next_run_at,now()) WHERE tenant_id=$1 AND import_id=$2
        AND NOT (state='paused' AND reason IN ('login','imap_off'))",
    )
    .bind(tenant)
    .bind(id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub(super) async fn resume(Admin(mut g): Admin, Path(id): Path<Uuid>) -> Reply {
    if kind(&mut g.tx, g.tenant, id).await? == "upload" {
        let state: String =
            sqlx::query_scalar("SELECT state FROM imports WHERE tenant_id=$1 AND import_id=$2")
                .bind(g.tenant)
                .bind(id)
                .fetch_one(&mut *g.tx)
                .await?;
        if state == "failed" {
            uploads::retry_file(&mut g, id).await?;
        } else {
            active(&mut g.tx, g.tenant, id).await?;
            sqlx::query("UPDATE imports SET backoff=0 WHERE tenant_id=$1 AND import_id=$2")
                .bind(g.tenant)
                .bind(id)
                .execute(&mut *g.tx)
                .await?;
            soon(&mut g.tx, g.tenant, id).await?;
        }
        let value = view(&mut g.tx, id).await?;
        return g.finish(value).await;
    }
    active(&mut g.tx, g.tenant, id).await?;
    // A pause for the provider's limits ends early only when asked. After
    // IMAP is turned back on, the same password works again.
    sqlx::query(
        "UPDATE imports SET backoff=0,
            state=CASE WHEN state='paused' AND reason='imap_off' THEN coalesce(resume,'copying') ELSE state END,
            noticed=CASE WHEN state='paused' AND reason='imap_off' THEN NULL ELSE noticed END,
            reason=CASE WHEN state='paused' AND reason='imap_off' THEN NULL ELSE reason END
        WHERE tenant_id=$1 AND import_id=$2",
    )
        .bind(g.tenant)
        .bind(id)
        .execute(&mut *g.tx)
        .await?;
    soon(&mut g.tx, g.tenant, id).await?;
    let value = view(&mut g.tx, id).await?;
    g.finish(value).await
}

pub(super) async fn finish(Admin(mut g): Admin, Path(id): Path<Uuid>) -> Reply {
    let state = active_imap(&mut g.tx, g.tenant, id).await?;
    sqlx::query(
        "UPDATE imports SET state=CASE WHEN state='paused' THEN 'paused' ELSE 'finishing' END,
            resume=CASE WHEN state='paused' THEN 'finishing' ELSE resume END,
            next_run_at=CASE WHEN state='paused' AND reason IN ('login','imap_off') THEN next_run_at ELSE now() END
        WHERE tenant_id=$1 AND import_id=$2",
    )
    .bind(g.tenant)
    .bind(id)
    .execute(&mut *g.tx)
    .await?;
    let _ = state;
    let value = view(&mut g.tx, id).await?;
    g.change("import.finishing", id.to_string(), value).await
}

pub(super) async fn cancel(
    Admin(mut g): Admin,
    State(app): State<App>,
    Path(id): Path<Uuid>,
) -> Reply {
    if kind(&mut g.tx, g.tenant, id).await? == "upload" {
        // A failed upload's kept file can be deleted too.
        let state: String = sqlx::query_scalar(
            "SELECT state FROM imports WHERE tenant_id=$1 AND import_id=$2 FOR UPDATE",
        )
        .bind(g.tenant)
        .bind(id)
        .fetch_one(&mut *g.tx)
        .await?;
        if state != "failed" {
            active(&mut g.tx, g.tenant, id).await?;
            sqlx::query(
                "UPDATE imports SET state='cancelled',reason=NULL,finished_at=now(),lease_id=NULL,lease_expires_at=NULL
                WHERE tenant_id=$1 AND import_id=$2",
            )
            .bind(g.tenant)
            .bind(id)
            .execute(&mut *g.tx)
            .await?;
        }
        sqlx::query("INSERT INTO audit_events(tenant_id,actor,action,subject) VALUES($1,$2,'import.cancelled',$3)")
            .bind(g.tenant)
            .bind(g.key)
            .bind(id.to_string())
            .execute(&mut *g.tx)
            .await?;
        let tenant = g.tenant;
        g.tx.commit().await?;
        worker::delete_upload(&app.pool, &app.store, tenant, id)
            .await
            .map_err(|e| {
                eprintln!("Upload not deleted yet: {e}");
                Error(StatusCode::SERVICE_UNAVAILABLE, "storage_unavailable")
            })?;
        let mut tx = db::begin(&app.pool, tenant).await?;
        let value = view(&mut tx, id).await?;
        tx.commit().await?;
        return Ok(Json(value));
    }
    active(&mut g.tx, g.tenant, id).await?;
    sqlx::query(
        "UPDATE imports SET state='cancelled',reason=NULL,secret=NULL,secret_deleted_at=now(),finished_at=now(),
            lease_id=NULL,lease_expires_at=NULL WHERE tenant_id=$1 AND import_id=$2",
    )
    .bind(g.tenant)
    .bind(id)
    .execute(&mut *g.tx)
    .await?;
    sqlx::query("INSERT INTO audit_events(tenant_id,actor,action,subject) VALUES($1,$2,'import.secret_deleted',$3)")
        .bind(g.tenant)
        .bind(g.key)
        .bind(id.to_string())
        .execute(&mut *g.tx)
        .await?;
    let value = view(&mut g.tx, id).await?;
    g.change("import.cancelled", id.to_string(), value).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Password {
    password: String,
}

/// A new app password, tried before it is kept.
pub(super) async fn password(
    Admin(mut g): Admin,
    State(app): State<App>,
    Path(id): Path<Uuid>,
    Json(req): Json<Password>,
) -> Result<Response, Error> {
    active_imap(&mut g.tx, g.tenant, id).await?;
    let (preset, host, port, username): (String, String, i32, String) = sqlx::query_as(
        "SELECT preset,host,port,username FROM imports WHERE tenant_id=$1 AND import_id=$2",
    )
    .bind(g.tenant)
    .bind(id)
    .fetch_one(&mut *g.tx)
    .await?;
    if req.password.is_empty() || req.password.len() > 1024 {
        return Err(INVALID);
    }
    let (tenant, key) = (g.tenant, g.key);
    g.tx.commit().await?;
    if !allow_check(tenant) {
        return Err(BUSY);
    }
    let preset = import::preset(&preset).unwrap_or(&import::PRESETS[import::PRESETS.len() - 1]);
    match tokio::time::timeout(CHECK, sign_in(&host, port as u16, &username, &req.password)).await {
        Ok(Ok(conn)) => conn.logout().await,
        Ok(Err(fail)) => return Ok(refused(preset, &fail)),
        Err(_) => {
            return Ok(refused(
                preset,
                &Fail::Network("The server did not answer".into()),
            ));
        }
    }
    let sealed = crate::secrets::seal(
        &app.master,
        &worker::context(tenant, id),
        req.password.as_bytes(),
    )
    .map_err(|_| Error(StatusCode::INTERNAL_SERVER_ERROR, "encryption_failed"))?;
    let mut tx = db::begin(&app.pool, tenant).await?;
    active(&mut tx, tenant, id).await?;
    sqlx::query(
        "UPDATE imports SET secret=$3,login_failures=0,backoff=0,error=NULL,detail=NULL,next_run_at=now(),
            state=CASE WHEN state='paused' AND reason IN ('login','imap_off') THEN coalesce(resume,'copying') ELSE state END,
            reason=CASE WHEN state='paused' AND reason IN ('login','imap_off') THEN NULL ELSE reason END,
            noticed=CASE WHEN state='paused' AND reason IN ('login','imap_off') THEN NULL ELSE noticed END
        WHERE tenant_id=$1 AND import_id=$2",
    )
    .bind(tenant)
    .bind(id)
    .bind(&sealed)
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO audit_events(tenant_id,actor,action,subject) VALUES($1,$2,'import.password_changed',$3)")
        .bind(tenant)
        .bind(key)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
    let value = view(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(value).into_response())
}

/// A failed message, fetched again from the old server: the whole message if
/// it hands it over, otherwise its headers. Only while the import still holds
/// the password.
pub(super) async fn message(
    Admin(mut g): Admin,
    State(app): State<App>,
    Path((id, failure)): Path<(Uuid, Uuid)>,
) -> Result<Response, Error> {
    if kind(&mut g.tx, g.tenant, id).await? == "upload" {
        let (saved, uid): (bool, i64) = sqlx::query_as(
            "SELECT saved,uid FROM import_failures WHERE tenant_id=$1 AND import_id=$2 AND failure_id=$3",
        )
        .bind(g.tenant)
        .bind(id)
        .bind(failure)
        .fetch_one(&mut *g.tx)
        .await?;
        let tenant = g.tenant;
        g.tx.commit().await?;
        if !saved {
            return Err(GONE);
        }
        return uploads::saved_message(&app, tenant, id, failure, uid).await;
    }
    active(&mut g.tx, g.tenant, id).await?;
    let (host, port, username): (String, i32, String) = sqlx::query_as(
        "SELECT host,port,username FROM imports WHERE tenant_id=$1 AND import_id=$2",
    )
    .bind(g.tenant)
    .bind(id)
    .fetch_one(&mut *g.tx)
    .await?;
    let (source, validity, uid): (String, i64, i64) = sqlx::query_as(
        "SELECT source,uid_validity,uid FROM import_failures WHERE tenant_id=$1 AND import_id=$2 AND failure_id=$3",
    )
    .bind(g.tenant)
    .bind(id)
    .bind(failure)
    .fetch_one(&mut *g.tx)
    .await?;
    let sealed: Option<Vec<u8>> = sqlx::query_scalar("SELECT fay_import_secret($1)")
        .bind(id)
        .fetch_one(&mut *g.tx)
        .await?;
    let tenant = g.tenant;
    g.tx.commit().await?;
    let sealed = sealed.ok_or(ENDED)?;
    let password = crate::secrets::open(&app.master, &worker::context(tenant, id), &sealed)
        .ok()
        .and_then(|p| String::from_utf8(p).ok())
        .ok_or(ENDED)?;
    let fetched = tokio::time::timeout(CHECK, async {
        let mut conn = sign_in(&host, port as u16, &username, &password).await?;
        let (current, _) = import::examine(&mut conn, &source).await?;
        if current != validity {
            return Ok(None);
        }
        let mut found = None;
        for (section, partial) in [("BODY.PEEK[]", false), ("BODY.PEEK[HEADER]", true)] {
            let command = format!("UID FETCH {uid} (UID {section})");
            let (reply, _) = conn.exchange(&[Part::Text(&command)]).await?;
            let raw = reply.untagged.iter().find_map(|line| {
                let mut t = import::client::tokens(line)?;
                if t.len() < 3 || !t[1].is("FETCH") {
                    return None;
                }
                let Tok::List(items) = t.swap_remove(2) else {
                    return None;
                };
                match import::value(&items, "BODY[") {
                    Some(Tok::Str(raw)) if !raw.is_empty() => Some(raw.clone()),
                    _ => None,
                }
            });
            if let Some(raw) = raw {
                found = Some((raw, partial));
                break;
            }
        }
        conn.logout().await;
        Ok::<_, Fail>(found)
    })
    .await;
    let Ok(Ok(Some((raw, partial)))) = fetched else {
        return Err(GONE);
    };
    let name = if partial {
        format!("message-{uid}-headers.eml")
    } else {
        format!("message-{uid}.eml")
    };
    Response::builder()
        .header(header::CONTENT_TYPE, "message/rfc822")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{name}\""),
        )
        .header(header::CACHE_CONTROL, "no-store")
        .header("X-FayMail-Partial", if partial { "headers" } else { "no" })
        .body(Body::from(raw))
        .map_err(|_| Error(StatusCode::INTERNAL_SERVER_ERROR, "response_failed"))
}

/// Emails owners when the first copy is done, an import pauses for them, or
/// its password was deleted after 14 days.
pub(super) async fn notices(app: App) {
    let every = std::env::var("FAY_IMPORT_NOTICE_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    loop {
        if let Err(e) = notify(&app).await {
            eprintln!("Import notices not sent: {e}");
        }
        tokio::time::sleep(Duration::from_secs(every)).await;
    }
}

async fn notify(app: &App) -> Result<(), sqlx::Error> {
    if app.site.system_key.is_none() {
        return Ok(());
    }
    let due: Vec<(Uuid, Uuid, String, String, String)> =
        sqlx::query_as("SELECT tenant,import,mailbox,owner,event FROM fay_import_notices()")
            .fetch_all(&app.pool)
            .await?;
    let url = app.site.public_url.as_deref().unwrap_or_default();
    for (tenant, import, mailbox, owner, event) in due {
        let mut tx = db::begin(&app.pool, tenant).await?;
        let upload: bool = sqlx::query_scalar(
            "SELECT kind='upload' FROM imports WHERE tenant_id=$1 AND import_id=$2",
        )
        .bind(tenant)
        .bind(import)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        let (subject, text) = if upload {
            upload_notice(&app.site.name, url, &mailbox, &event)
        } else {
            notice(&app.site.name, url, &mailbox, &event)
        };
        if let Err(Error(code, e)) = send::system(
            app,
            &owner,
            &subject,
            &text,
            format!("import-{import}-{event}"),
        )
        .await
        {
            eprintln!("Import notice not sent: {code} {e}");
            continue;
        }
        sqlx::query("SELECT fay_import_noticed($1,$2,$3)")
            .bind(tenant)
            .bind(import)
            .bind(&event)
            .execute(&app.pool)
            .await?;
    }
    Ok(())
}

/// The same notices for an uploaded export file, which has no password.
fn upload_notice(site: &str, url: &str, mailbox: &str, event: &str) -> (String, String) {
    let link = if url.is_empty() {
        String::new()
    } else {
        format!("\n\nOpen {site}: {url}\n")
    };
    match event {
        "copied" => (
            format!("Your uploaded mail is in {mailbox}"),
            format!(
                "{site} finished copying the mail from your uploaded file into {mailbox}, and deleted the file.{link}"
            ),
        ),
        "paused:quota" => (
            format!("Import into {mailbox} paused: storage is full"),
            format!(
                "Copying your uploaded file into {mailbox} paused because there is no more room. Free some space or raise the limit, \
                and it carries on by itself.{link}"
            ),
        ),
        _ => (
            format!("Import into {mailbox} stopped"),
            format!(
                "{site} could not finish copying your uploaded file into {mailbox}. Mail copied so far stays. \
                The mailbox's page says why, and how long the file is kept for Try again.{link}"
            ),
        ),
    }
}

fn notice(site: &str, url: &str, mailbox: &str, event: &str) -> (String, String) {
    let link = if url.is_empty() {
        String::new()
    } else {
        format!("\n\nOpen {site}: {url}\n")
    };
    match event {
        "copied" => (
            format!("Your old mail is in {mailbox}"),
            format!(
                "{site} finished the first copy of your old mailbox into {mailbox}.\n\n\
                It checks the old mailbox every 10 minutes and brings over anything new until you finish the move. \
                Next, point your domain's MX records at {site}. When mail arrives here, press Finish move on the mailbox's page.{link}"
            ),
        ),
        "paused:quota" => (
            format!("Import into {mailbox} paused: storage is full"),
            format!(
                "The import into {mailbox} paused because there is no more room. Free some space or raise the limit, \
                and it carries on by itself.{link}"
            ),
        ),
        "paused:login" => (
            format!("Import into {mailbox} paused: the app password was refused"),
            format!(
                "Your old provider refused the app password three times, so {site} stopped trying before the account is locked. \
                Create a new app password and enter it on the mailbox's page.{link}"
            ),
        ),
        "paused:imap_off" => (
            format!("Import into {mailbox} paused: IMAP is off"),
            format!(
                "Your old provider has IMAP turned off for this account. Turn it on, then press Try again on the mailbox's page.{link}"
            ),
        ),
        "expired" => (
            format!("{site} deleted the app password for {mailbox}"),
            format!(
                "The import into {mailbox} kept checking your old mailbox for 14 days without being finished, so {site} \
                deleted the app password and stopped. All mail copied so far stays. Start a new import if you need to bring more over.{link}"
            ),
        ),
        _ => (
            format!("Import into {mailbox} stopped"),
            format!(
                "The import into {mailbox} stopped and its app password was deleted. Mail copied so far stays.{link}"
            ),
        ),
    }
}
