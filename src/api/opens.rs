//! Open tracking: each tracked send gets one image URL, signed so it names
//! only that send. Loading the image records a time and a count; nothing
//! about who loaded it is kept.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

/// A transparent 1x1 GIF.
const GIF: &[u8] = &[
    0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00,
    0xff, 0xff, 0xff, 0x21, 0xf9, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00, 0x2c, 0x00, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44, 0x01, 0x00, 0x3b,
];
/// Loads of the same image closer together than this count once, so a
/// client that loads it repeatedly causes one write.
const QUIET: Duration = Duration::from_secs(10);

fn tag(master: &crate::secrets::Master, send: Uuid) -> [u8; 16] {
    let mut mac = Hmac::<Sha256>::new_from_slice(master).expect("any key length");
    mac.update(b"faymail open image\0");
    mac.update(send.as_bytes());
    let full = mac.finalize().into_bytes();
    let mut out = [0u8; 16];
    out.copy_from_slice(&full[..16]);
    out
}

/// The token in the image URL: the send id and a 128-bit signature.
pub(super) fn token(master: &crate::secrets::Master, send: Uuid) -> String {
    let mut raw = Vec::with_capacity(32);
    raw.extend_from_slice(send.as_bytes());
    raw.extend_from_slice(&tag(master, send));
    URL_SAFE_NO_PAD.encode(raw)
}

/// The send a token names, when its signature is right.
pub(super) fn send_of(master: &crate::secrets::Master, token: &str) -> Option<Uuid> {
    let raw = URL_SAFE_NO_PAD
        .decode(token.trim_end_matches(".gif"))
        .ok()?;
    if raw.len() != 32 {
        return None;
    }
    let send = Uuid::from_slice(&raw[..16]).ok()?;
    let mut mac = Hmac::<Sha256>::new_from_slice(master).expect("any key length");
    mac.update(b"faymail open image\0");
    mac.update(send.as_bytes());
    mac.verify_truncated_left(&raw[16..]).ok()?;
    Some(send)
}

/// The image URL for a send, when this server has a public URL.
pub(super) fn image(app: &App, send: Uuid) -> Option<String> {
    let base = app.site.public_url.as_deref()?.trim_end_matches('/');
    Some(format!("{base}/o/{}.gif", token(&app.master, send)))
}

/// Whether tracking can work here: images need the server's public URL.
pub(super) fn available(app: &App) -> bool {
    app.site.public_url.is_some()
}

fn recently(send: Uuid) -> bool {
    static SEEN: Mutex<Option<HashMap<Uuid, Instant>>> = Mutex::new(None);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let map = seen.get_or_insert_with(HashMap::new);
    let now = Instant::now();
    if map.len() > 10_000 {
        map.retain(|_, t| now.duration_since(*t) < QUIET);
    }
    match map.insert(send, now) {
        Some(before) => now.duration_since(before) < QUIET,
        None => false,
    }
}

/// GET /o/{token}: always the same image, so a token reveals nothing.
pub(super) async fn load(State(app): State<App>, Path(token): Path<String>) -> Response {
    if let Some(send) = send_of(&app.master, &token)
        && !recently(send)
        && let Err(e) = sqlx::query("SELECT fay_send_opened($1)")
            .bind(send)
            .execute(&app.pool)
            .await
    {
        eprintln!("Open not recorded: {e}");
    }
    (
        [
            (header::CONTENT_TYPE, "image/gif"),
            (header::CACHE_CONTROL, "no-store, max-age=0"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        GIF,
    )
        .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Page {
    before: Option<Uuid>,
}

/// The account's recent sends, newest first, for its admins.
pub(super) async fn sends(
    super::admin::Admin(mut g): super::admin::Admin,
    axum::extract::Query(page): axum::extract::Query<Page>,
) -> Reply {
    let mut rows: Vec<Value> = sqlx::query_scalar(
        "SELECT jsonb_build_object('id',s.send_id,'from',m.address,'status',s.status,'subject',s.content->'subject',
            'recipients',cardinality(s.recipients)+cardinality(s.bcc),'created_at',s.created_at,'send_at',s.send_at,
            'track_opens',s.open_image IS NOT NULL,'opened_at',s.opened_at,'opens',s.opens)
        FROM sends s JOIN mailboxes m USING (tenant_id,mailbox_id) WHERE s.tenant_id=$1
        AND ($2::uuid IS NULL OR (s.created_at,s.send_id)<(SELECT created_at,send_id FROM sends WHERE tenant_id=$1 AND send_id=$2))
        ORDER BY s.created_at DESC,s.send_id DESC LIMIT 26",
    )
    .bind(g.tenant)
    .bind(page.before)
    .fetch_all(&mut *g.tx)
    .await?;
    let more = rows.len() > 25;
    rows.truncate(25);
    g.finish(json!({"sends":rows,"has_more":more})).await
}

/// One send of the account, for its admins.
pub(super) async fn send(
    super::admin::Admin(mut g): super::admin::Admin,
    Path(id): Path<Uuid>,
) -> Reply {
    let value = super::send::view(&mut g.tx, g.tenant, None, id).await?;
    g.finish(value).await
}

/// Cancels any waiting send of the account, such as one scheduled by a key
/// that has since been revoked.
pub(super) async fn cancel(
    super::admin::Admin(mut g): super::admin::Admin,
    Path(id): Path<Uuid>,
) -> Reply {
    let value = super::send::withdraw(&mut g.tx, g.tenant, None, id).await?;
    g.change("send.cancelled", id.to_string(), value).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_name_one_send() {
        let master = [7u8; 32];
        let send = Uuid::new_v4();
        let t = token(&master, send);
        assert_eq!(send_of(&master, &t), Some(send));
        assert_eq!(send_of(&master, &format!("{t}.gif")), Some(send));
        assert_eq!(send_of(&[8u8; 32], &t), None);
        let mut other = URL_SAFE_NO_PAD.decode(&t).unwrap();
        other[0] ^= 1;
        assert_eq!(send_of(&master, &URL_SAFE_NO_PAD.encode(other)), None);
        assert_eq!(send_of(&master, "nonsense"), None);
        assert_eq!(GIF.len(), 43);
    }
}
