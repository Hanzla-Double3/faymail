//! Domain Connect for the Domains page: find the domain's DNS provider and,
//! when it has the operator's templates, offer signed links that add the
//! records there. The return only brings the person back; the page then
//! checks DNS itself, so nothing the provider says is trusted.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// What a domain's provider offers. Kept a day.
#[derive(Clone)]
struct Found {
    name: String,
    sync_ux: String,
    supported: Vec<&'static str>,
}

const KEEP: Duration = Duration::from_secs(24 * 3600);
const LOOKUPS_PER_HOUR: u32 = 10;
const STATE_SECONDS: u64 = 30 * 60;
const REPLY_BYTES: usize = 64 * 1024;

type Cache = HashMap<String, (Instant, Option<Found>)>;
static FOUND: Mutex<Option<Cache>> = Mutex::new(None);
static LOOKUPS: Mutex<Option<HashMap<Uuid, (Instant, u32)>>> = Mutex::new(None);

fn cached(domain: &str) -> Option<Option<Found>> {
    let mut map = FOUND.lock().unwrap_or_else(|e| e.into_inner());
    let map = map.get_or_insert_with(HashMap::new);
    map.retain(|_, (at, _)| at.elapsed() < KEEP);
    map.get(domain).map(|(_, found)| found.clone())
}

fn keep(domain: &str, found: Option<Found>) {
    let mut map = FOUND.lock().unwrap_or_else(|e| e.into_inner());
    let map = map.get_or_insert_with(HashMap::new);
    if map.len() < 50_000 {
        map.insert(domain.to_owned(), (Instant::now(), found));
    }
}

/// Ten lookups that are not cached, per account and hour.
fn allow(tenant: Uuid) -> bool {
    let mut map = LOOKUPS.lock().unwrap_or_else(|e| e.into_inner());
    let map = map.get_or_insert_with(HashMap::new);
    map.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(3600));
    let (_, count) = map.entry(tenant).or_insert((Instant::now(), 0));
    *count += 1;
    *count <= LOOKUPS_PER_HOUR
}

/// A reply of at most 64 KB.
async fn small(res: reqwest::Response) -> Option<Vec<u8>> {
    let mut res = res;
    if res.content_length().is_some_and(|n| n > REPLY_BYTES as u64) {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = res.chunk().await.ok()? {
        body.extend_from_slice(&chunk);
        if body.len() > REPLY_BYTES {
            return None;
        }
    }
    Some(body)
}

/// The provider named by `_domainconnect.<domain>`, and the templates it has.
/// The name is chosen by whoever owns the domain, so it goes through the
/// guard: public HTTPS hosts only.
async fn discover(
    app: &App,
    config: &crate::domain_connect::Config,
    domain: &str,
) -> Option<Found> {
    let host = admin::txt(&format!("_domainconnect.{domain}."))
        .await
        .ok()?
        .into_iter()
        .next()?;
    let host = host.trim().trim_end_matches('/');
    let settings = app
        .guard
        .parse(&format!("https://{host}/v2/{domain}/settings"))?;
    let res = app
        .guard
        .get(settings)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let settings: Value = serde_json::from_slice(&small(res).await?).ok()?;
    let name = settings["providerDisplayName"]
        .as_str()
        .or(settings["providerName"].as_str())?
        .chars()
        .filter(|c| !c.is_control())
        .take(60)
        .collect::<String>();
    let sync_ux = app
        .guard
        .parse(settings["urlSyncUX"].as_str()?)?
        .to_string();
    let api = app.guard.parse(settings["urlAPI"].as_str()?)?.to_string();
    let api = api.trim_end_matches('/');
    let checks = crate::domain_connect::SERVICES.map(|service| {
        let url = format!(
            "{api}/v2/domainTemplates/providers/{}/services/{service}",
            config.provider_id
        );
        async move {
            let url = app.guard.parse(&url)?;
            let res = app
                .guard
                .get(url)
                .timeout(Duration::from_secs(5))
                .send()
                .await
                .ok()?;
            res.status().is_success().then_some(service)
        }
    });
    let supported: Vec<&'static str> = futures_join(checks).await.into_iter().flatten().collect();
    (!name.trim().is_empty() && !supported.is_empty()).then(|| Found {
        name,
        sync_ux: sync_ux.trim_end_matches('/').to_owned(),
        supported,
    })
}

async fn futures_join<F: std::future::Future>(futures: [F; 5]) -> [F::Output; 5] {
    let [a, b, c, d, e] = futures;
    let (a, b, c, d, e) = tokio::join!(a, b, c, d, e);
    [a, b, c, d, e]
}

fn mac(master: &crate::secrets::Master) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(master).expect("any key length");
    mac.update(b"faymail domain connect\0");
    mac
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// The state sent to the provider: the account, the domain and an expiry,
/// signed so the return can only lead back to that account's page.
fn state(master: &crate::secrets::Master, tenant: Uuid, domain: &str, until: u64) -> String {
    let mut raw = tenant.as_bytes().to_vec();
    raw.extend_from_slice(&until.to_be_bytes());
    raw.extend_from_slice(domain.as_bytes());
    let mut mac = mac(master);
    mac.update(&raw);
    raw.extend_from_slice(&mac.finalize().into_bytes()[..16]);
    URL_SAFE_NO_PAD.encode(raw)
}

fn read_state(master: &crate::secrets::Master, value: &str) -> Option<(Uuid, String)> {
    let raw = URL_SAFE_NO_PAD.decode(value).ok()?;
    if raw.len() < 16 + 8 + 1 + 16 || raw.len() > 400 {
        return None;
    }
    let (body, tag) = raw.split_at(raw.len() - 16);
    let mut mac = mac(master);
    mac.update(body);
    mac.verify_truncated_left(tag).ok()?;
    let tenant = Uuid::from_slice(&body[..16]).ok()?;
    let until = u64::from_be_bytes(body[16..24].try_into().ok()?);
    let domain = String::from_utf8(body[24..].to_vec()).ok()?;
    (until >= now()).then_some((tenant, domain))
}

#[derive(sqlx::FromRow)]
struct Row {
    challenge: String,
    verified: bool,
    ses_dkim: Option<Vec<String>>,
    ses_state: Option<String>,
    resend_records: Option<Value>,
    resend_state: Option<String>,
}

/// GET /v1/admin/domains/{domain}/connect: the provider and the links that
/// apply to this domain now. Empty when there is nothing to offer.
pub(super) async fn offer(
    admin::Admin(g): admin::Admin,
    State(app): State<App>,
    Path(domain): Path<String>,
) -> Reply {
    let mut g = g;
    let row: Row = sqlx::query_as(
        "SELECT challenge,verified_at IS NOT NULL AS verified,ses_dkim,ses_state,resend_records,resend_state
        FROM domains WHERE tenant_id=$1 AND domain=$2",
    )
    .bind(g.tenant)
    .bind(&domain)
    .fetch_one(&mut *g.tx)
    .await?;
    let tenant = g.tenant;
    // DNS and the provider are asked outside the transaction.
    g.tx.commit().await?;
    let none = || Ok(Json(json!({"provider": null, "links": {}})));
    let (Some(config), Some(public)) = (app.connect.as_ref(), app.site.public_url.as_deref())
    else {
        return none();
    };
    let found = match cached(&domain) {
        Some(found) => found,
        None if !allow(tenant) => {
            return Err(Error(StatusCode::TOO_MANY_REQUESTS, "too_many_lookups"));
        }
        None => {
            let found = discover(&app, config, &domain).await;
            keep(&domain, found.clone());
            found
        }
    };
    let Some(found) = found else {
        return none();
    };
    let redirect = format!("{public}/v1/domain-connect/return");
    let state = state(&app.master, tenant, &domain, now() + STATE_SECONDS);
    let link = |service: &str, vars: &[(&str, &str)]| {
        found
            .supported
            .contains(&service)
            .then(|| config.apply_url(&found.sync_ux, service, &domain, vars, &redirect, &state))
    };
    let mut links = serde_json::Map::new();
    if !row.verified {
        links.insert(
            "verify".into(),
            json!(link("verify", &[("challenge", &row.challenge)])),
        );
    }
    let dkim = row.ses_dkim.unwrap_or_default();
    if dkim.len() == 3 && row.ses_state.as_deref() != Some("verified") {
        let vars = [
            ("dkim1", dkim[0].as_str()),
            ("dkim2", &dkim[1]),
            ("dkim3", &dkim[2]),
        ];
        links.insert("send".into(), json!(link("send-ses", &vars)));
    } else if let Some(records) = row.resend_records.as_ref().and_then(Value::as_array)
        && row.resend_state.as_deref().is_some_and(|s| s != "verified")
    {
        let field = |r: &Value, f: &str| r[f].as_str().unwrap_or_default().to_owned();
        let key = records
            .iter()
            .find(|r| r["type"] == "TXT" && field(r, "name").contains("._domainkey"));
        let mx = records.iter().find(|r| r["type"] == "MX");
        if let (Some(key), Some(mx)) = (key, mx) {
            let vars = [
                ("dkimhost", field(key, "name")),
                ("dkim", field(key, "value")),
                ("sendhost", field(mx, "name")),
                ("feedback", field(mx, "value")),
            ];
            let vars: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (*k, v.as_str())).collect();
            links.insert("send".into(), json!(link("send-resend", &vars)));
        }
    }
    // Only when DNS surely has none: a second DMARC record breaks both.
    if row.verified
        && found.supported.contains(&"dmarc")
        && super::records::policy(&domain).await == Some(vec![])
    {
        links.insert("dmarc".into(), json!(link("dmarc", &[])));
    }
    if row.verified
        && let Some(mx) = app.site.mx.as_deref()
    {
        links.insert("receive".into(), json!(link("receive", &[("mx", mx)])));
    }
    links.retain(|_, v| !v.is_null());
    Ok(Json(json!({"provider": found.name, "links": links})))
}

/// GET /v1/domain-connect/return: back from the provider. Whatever it says,
/// the person lands on their Domains page, which checks DNS.
pub(super) async fn back(
    State(app): State<App>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Response {
    let found = url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .find(|(k, _)| k == "state")
        .and_then(|(_, v)| read_state(&app.master, &v));
    let to = match found {
        Some((tenant, domain)) => {
            let domain: String = url::form_urlencoded::byte_serialize(domain.as_bytes()).collect();
            format!("/app#/admin/{tenant}/domains/connected/{domain}")
        }
        None => "/app#/expired".into(),
    };
    (
        StatusCode::SEE_OTHER,
        [
            (header::LOCATION, to),
            (header::REFERRER_POLICY, "no-referrer".into()),
            (header::CACHE_CONTROL, "no-store".into()),
        ],
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_lead_back_to_one_account() {
        let master = [7u8; 32];
        let tenant = Uuid::new_v4();
        let value = state(&master, tenant, "shop.test", now() + 60);
        assert_eq!(
            read_state(&master, &value),
            Some((tenant, "shop.test".into()))
        );
        assert_eq!(
            read_state(&master, &state(&master, tenant, "shop.test", now() - 1)),
            None
        );
        let mut raw = URL_SAFE_NO_PAD.decode(&value).unwrap();
        raw[20] ^= 1;
        assert_eq!(read_state(&master, &URL_SAFE_NO_PAD.encode(raw)), None);
        assert_eq!(read_state(&master, "nonsense"), None);
    }
}
