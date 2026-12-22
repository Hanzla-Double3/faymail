//! Budget packs for an account: instead of refusing at the monthly recipient
//! limit or a full mailbox store, FayMail adds a pack, up to a monthly cap the
//! account's owner agreed to. FayMail never charges. It records each pack, and
//! the operator's billing system reads them from `/v1/platform/packs`.
use super::{admin::Admin, *};
use axum::http::HeaderMap;

const UNAVAILABLE: Error = Error(StatusCode::CONFLICT, "packs_unavailable");

/// Placeholder wording until the operator's terms are settled. `{cap}` is the
/// number of packs a month.
fn consent_template(site: &str, b: &Value) -> String {
    let price = |key: &str| {
        b[key]
            .as_str()
            .map_or("at the operator's price".into(), |p| format!("at {p} each"))
    };
    let mut text = format!(
        "I agree that when this account reaches its monthly recipient limit or its storage, {site} may add \
        packs of {} recipients ({}) or {} of storage ({}), up to {{cap}} packs a month, and that each pack \
        is billed. Storage packs renew each month while the space is used.",
        count(b["recipients"].as_i64().unwrap_or_default()),
        price("recipients_price"),
        bytes(b["storage_bytes"].as_i64().unwrap_or_default()),
        price("storage_price"),
    );
    if price_each(b).is_some() {
        text.push_str(" That is at most {worst} a month.");
    }
    if let Some(note) = b["note"].as_str() {
        text.push(' ');
        text.push_str(note);
    }
    text
}

/// The amount at the start of a price label, such as "$5" or "€2.50 a month":
/// what comes before the number, and the number in cents.
fn price(label: &str) -> Option<(String, i64)> {
    let label = label.trim();
    let start = label.find(|c: char| c.is_ascii_digit())?;
    let rest = &label[start..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(rest.len());
    let (whole, cents) = match rest[..end].split_once('.') {
        None => (&rest[..end], 0),
        Some((w, c)) if (1..=2).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_digit()) => (
            w,
            c.parse::<i64>().ok()? * if c.len() == 1 { 10 } else { 1 },
        ),
        Some(_) => return None,
    };
    let whole: i64 = whole.parse().ok().filter(|w| *w < 1_000_000_000)?;
    Some((label[..start].to_owned(), whole * 100 + cents))
}

/// The highest pack price, when both kinds are priced in the same currency.
fn price_each(b: &Value) -> Option<(String, i64)> {
    let (p1, c1) = price(b["recipients_price"].as_str()?)?;
    let (p2, c2) = price(b["storage_price"].as_str()?)?;
    (p1 == p2).then(|| (p1, c1.max(c2)))
}

/// The most a month of packs can cost, written as the dashboard writes it.
fn money(prefix: &str, cents: i64) -> String {
    if cents % 100 == 0 {
        format!("{prefix}{}", cents / 100)
    } else {
        format!("{prefix}{}.{:02}", cents / 100, cents % 100)
    }
}

/// As the dashboard shows sizes, so the consent sentence matches the card.
fn bytes(n: i64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let (mut n, mut i) = (n as f64, 0);
    while n >= 1024.0 && i < 4 {
        n /= 1024.0;
        i += 1;
    }
    if i > 0 && n < 10.0 {
        format!("{n:.1} {}", UNITS[i])
    } else {
        format!("{} {}", n.round(), UNITS[i])
    }
}

/// 1000 as 1,000.
fn count(n: i64) -> String {
    let digits = n.abs().to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    if n < 0 { format!("-{out}") } else { out }
}

async fn describe(g: &mut Grant, site: &str) -> Result<Value, Error> {
    let mut b: Value = sqlx::query_scalar("SELECT fay_budget($1)")
        .bind(g.tenant)
        .fetch_one(&mut *g.tx)
        .await?;
    b["consent_template"] = consent_template(site, &b).into();
    if let Some((prefix, cents)) = price_each(&b) {
        b["price_each"] = json!({"prefix": prefix, "cents": cents});
    }
    Ok(b)
}

pub(super) async fn get(State(app): State<App>, Admin(mut g): Admin) -> Reply {
    let b = describe(&mut g, &app.site.name).await?;
    g.tx.commit().await?;
    Ok(Json(b))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Change {
    /// Packs a month, 1 to 100. Null turns packs off.
    cap: Option<i16>,
    /// Must be true to turn packs on or change the cap.
    #[serde(default)]
    consent: bool,
}

/// Turning packs on or changing the cap takes a person signed in to the
/// dashboard (the account's owner, or any admin if the operator allows), who
/// ticks the consent box. The owner is emailed about every change.
pub(super) async fn set(
    State(app): State<App>,
    headers: HeaderMap,
    Json(req): Json<Change>,
) -> Reply {
    if headers.contains_key(header::AUTHORIZATION) {
        return Err(DENIED);
    }
    if req.cap.is_some_and(|c| !(1..=100).contains(&c)) {
        return Err(INVALID);
    }
    let me = people::me(&app, &headers).await?;
    let (key, token) = session::selected(&headers).ok_or(UNAUTHORIZED)?;
    if token.starts_with(platform::SESSION_PREFIX) {
        return Err(DENIED);
    }
    let mut g = Grant::from_session(&app.pool, key, token)
        .await?
        .admit(&Method::PUT, "/v1/admin/budget")?;
    if g.scope != "admin" {
        return Err(DENIED);
    }
    // Hold the tenant so the cap cannot change under a send that is adding packs.
    sqlx::query("SELECT 1 FROM tenants WHERE tenant_id=$1 FOR UPDATE")
        .bind(g.tenant)
        .execute(&mut *g.tx)
        .await?;
    let b = describe(&mut g, &app.site.name).await?;
    let owner = b["owner_email"].as_str().map(str::to_owned);
    let is_owner = owner
        .as_deref()
        .is_some_and(|o| o.eq_ignore_ascii_case(&me.email));
    if b["role"] == "owner" && !is_owner {
        return Err(Error(StatusCode::FORBIDDEN, "owner_only"));
    }
    let consent = match req.cap {
        Some(cap) => {
            if b["available"] != true {
                return Err(UNAVAILABLE);
            }
            if !req.consent {
                return Err(Error(StatusCode::UNPROCESSABLE_ENTITY, "consent_required"));
            }
            Some(
                b["consent_template"]
                    .as_str()
                    .unwrap_or_default()
                    .replace("{cap}", &cap.to_string())
                    .replace(
                        "{worst}",
                        &price_each(&b)
                            .map(|(p, c)| money(&p, c * cap as i64))
                            .unwrap_or_default(),
                    ),
            )
        }
        None => None,
    };
    sqlx::query("SELECT fay_budget_set($1,$2,$3,$4)")
        .bind(g.tenant)
        .bind(req.cap)
        .bind(&me.email)
        .bind(&consent)
        .execute(&mut *g.tx)
        .await?;
    let tenant = g.tenant;
    let before = b["cap"].as_i64();
    let after = describe(&mut g, &app.site.name).await?;
    let reply = g.change("budget.changed", me.email.clone(), after).await?;
    if let (Some(to), true) = (owner, before != req.cap.map(i64::from)) {
        notify(
            &app,
            tenant,
            &to,
            &me.email,
            before,
            req.cap,
            consent.as_deref(),
        )
        .await;
    }
    Ok(reply)
}

/// Best effort: the change stands even when the email cannot be sent.
async fn notify(
    app: &App,
    tenant: Uuid,
    to: &str,
    by: &str,
    before: Option<i64>,
    cap: Option<i16>,
    consent: Option<&str>,
) {
    if app.site.system_key.is_none() {
        return;
    }
    let name = &app.site.name;
    let text = match (before, cap, consent) {
        (None, Some(cap), Some(consent)) => format!(
            "{by} turned on budget packs for your {name} account, up to {cap} packs a month.\n\n\
            They agreed to this:\n\n{consent}\n\n\
            You can change the cap or turn packs off on the Sending page."
        ),
        (Some(before), Some(cap), Some(consent)) => format!(
            "{by} changed the budget cap of your {name} account from {before} to {cap} packs a month.\n\n\
            They agreed to this:\n\n{consent}\n\n\
            You can change the cap or turn packs off on the Sending page."
        ),
        _ => format!(
            "{by} turned off budget packs for your {name} account. Packs already added this month stay. \
            From now on, sending stops at the monthly limit and new mail is held when storage is full."
        ),
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let key = format!("faymail-budget-{tenant}-{stamp}");
    let subject = format!("Budget packs changed on {name}");
    if let Err(e) = send::system(app, to, &subject, &text, key).await {
        eprintln!("Budget notice not sent: {}", e.1);
    }
}

/// Renews or lets lapse storage packs when a month turns, and tells owners
/// about new packs (once a day at most), the cap reached, and storage packs
/// that ran out. Tests shorten the wait.
pub(super) async fn run(app: App) {
    let every = std::env::var("FAY_PACK_CHECK_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(600);
    loop {
        if let Err(e) = check(&app).await {
            eprintln!("Budget packs not checked: {e}");
        }
        tokio::time::sleep(std::time::Duration::from_secs(every)).await;
    }
}

async fn check(app: &App) -> Result<(), sqlx::Error> {
    let _: i32 = sqlx::query_scalar("SELECT fay_pack_rollover()")
        .fetch_one(&app.pool)
        .await?;
    // Without a system key nobody can be told, so notices wait.
    if app.site.system_key.is_none() {
        return Ok(());
    }
    let due: Vec<(Uuid, String, String, String, Value)> =
        sqlx::query_as("SELECT tenant_id,owner_email,name,kind,details FROM fay_pack_notices()")
            .fetch_all(&app.pool)
            .await?;
    let url = app.site.public_url.as_deref().unwrap_or_default();
    for (tenant, owner, account, kind, details) in due {
        let Some((subject, text, key)) =
            notice(&app.site.name, url, tenant, &account, &kind, &details)
        else {
            continue;
        };
        if let Err(Error(code, e)) = send::system(app, &owner, &subject, &text, key).await {
            eprintln!("Budget notice not sent: {code} {e}");
            continue;
        }
        sqlx::query("SELECT fay_pack_noticed($1,$2,$3::timestamptz)")
            .bind(tenant)
            .bind(&kind)
            .bind(details["last"].as_str())
            .execute(&app.pool)
            .await?;
    }
    Ok(())
}

/// Subject, text and idempotency key of one owner notice.
fn notice(
    name: &str,
    url: &str,
    tenant: Uuid,
    account: &str,
    kind: &str,
    d: &Value,
) -> Option<(String, String, String)> {
    let month = d["month"].as_str().unwrap_or_default();
    match kind {
        "packs" => {
            let packs = d["packs"].as_array()?;
            let lines: Vec<String> = packs
                .iter()
                .map(|p| {
                    let what = match p["kind"].as_str() {
                        Some("storage") => format!("{} of storage", bytes(p["amount"].as_i64()?)),
                        _ => format!("{} recipients", count(p["amount"].as_i64()?)),
                    };
                    let renewed = if p["renewed"] == true {
                        ", renewed"
                    } else {
                        ""
                    };
                    let price = p["price"]
                        .as_str()
                        .map(|p| format!(" ({p})"))
                        .unwrap_or_default();
                    Some(format!("- {what}{price}{renewed}"))
                })
                .collect::<Option<_>>()?;
            Some((
                format!("Budget packs added to {account}"),
                format!(
                    "{name} added {} budget pack(s) to {account}:\n\n{}\n\n\
                    This month: {} of your cap of {} packs. Change the cap or turn packs off on the \
                    Sending page: {url}/app",
                    lines.len(),
                    lines.join("\n"),
                    d["used"].as_i64().unwrap_or_default(),
                    d["cap"].as_i64().unwrap_or_default(),
                ),
                format!("faymail-packs-{tenant}-{}", d["stamp"].as_i64()?),
            ))
        }
        "cap" => Some((
            format!("{account} reached its budget cap"),
            format!(
                "{account} has used all {} budget packs allowed this month. Until the month ends, \
                sending stops at the monthly recipient limit and new mail is held when storage is full. \
                Nothing is deleted.\n\nRaise the cap on the Sending page: {url}/app",
                d["cap"].as_i64().unwrap_or_default(),
            ),
            format!("faymail-cap-{tenant}-{month}"),
        )),
        "lapsed" => Some((
            format!("{account} is over its storage"),
            format!(
                "A new month started and the storage packs {account} needs could not all be renewed \
                within your budget cap, so the account is over its storage of {} (using {}).\n\n\
                The account is now read-only for new mail: mail sent to it is held and not delivered \
                to mailboxes until there is room. Nothing has been deleted, and you can still read, \
                move and send mail.\n\nTo make room, delete mail you no longer need, or raise the \
                budget cap on the Sending page: {url}/app",
                bytes(
                    d["quota_bytes"].as_i64().unwrap_or_default()
                        + d["pack_bytes"].as_i64().unwrap_or_default()
                ),
                bytes(d["used_bytes"].as_i64().unwrap_or_default()),
            ),
            format!("faymail-lapsed-{tenant}-{month}"),
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn worst_case_reads_the_prices() {
        assert_eq!(price("$5"), Some(("$".into(), 500)));
        assert_eq!(price("€2.5 a month"), Some(("€".into(), 250)));
        assert_eq!(price("US$ 4.99"), Some(("US$ ".into(), 499)));
        assert_eq!(price("free"), None);
        assert_eq!(price("$1.999"), None);
        let b = json!({"recipients_price":"$5","storage_price":"$2 a month"});
        assert_eq!(price_each(&b), Some(("$".into(), 500)));
        assert_eq!(
            price_each(&json!({"recipients_price":"$5","storage_price":"€2"})),
            None
        );
        assert_eq!(price_each(&json!({"recipients_price":"$5"})), None);
        assert_eq!(money("$", 4000), "$40");
        assert_eq!(money("$", 2495), "$24.95");
        assert!(consent_template("FayMail", &b).contains("That is at most {worst} a month."));
    }

    #[test]
    fn consent_names_the_packs() {
        let b = json!({"recipients":1000,"recipients_price":"$5","storage_bytes":1073741824,"note":"See the terms."});
        let text = consent_template("FayMail", &b);
        assert!(text.contains(
            "packs of 1,000 recipients (at $5 each) or 1.0 GB of storage (at the operator's price)"
        ));
        assert!(text.contains("up to {cap} packs a month") && text.ends_with("See the terms."));
    }

    #[test]
    fn lapsed_notice_says_nothing_is_deleted() {
        let d = json!({"quota_bytes":1073741824,"pack_bytes":0,"used_bytes":1610612736,"month":"2027-01"});
        let (subject, text, key) = notice(
            "FayMail",
            "https://x.test",
            Uuid::nil(),
            "Acme",
            "lapsed",
            &d,
        )
        .unwrap();
        assert_eq!(subject, "Acme is over its storage");
        assert!(
            text.contains("read-only for new mail") && text.contains("Nothing has been deleted")
        );
        assert!(text.contains("storage of 1.0 GB (using 1.5 GB)"));
        assert!(key.ends_with("-2027-01"));
        let d = json!({"packs":[{"kind":"recipients","amount":1000,"price":"$5","renewed":false},
            {"kind":"storage","amount":1073741824,"renewed":true}],"used":2,"cap":5,"stamp":17});
        let (_, text, key) = notice("FayMail", "", Uuid::nil(), "Acme", "packs", &d).unwrap();
        assert!(text.contains("- 1,000 recipients ($5)\n- 1.0 GB of storage, renewed"));
        assert!(text.contains("2 of your cap of 5 packs") && key.ends_with("-17"));
    }
}
