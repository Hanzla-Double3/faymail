//! The DNS records a domain needs, in one list. The dashboard, "Copy for AI",
//! the MCP tools and the reminder email all show this list.
use super::*;
use std::{collections::HashMap, sync::Mutex, time::Duration};
use tokio::{
    process::Command,
    sync::{Notify, Semaphore},
    time::Instant,
};
use uuid::Uuid;

/// What DNS says at one name, or None when it could not be asked.
type Answer = Option<Vec<String>>;

/// Lookups at the same time, for all accounts together.
static LOOKUPS: Semaphore = Semaphore::const_new(16);
/// Answers are kept briefly, so that reloading does not repeat the lookups.
const KEEP: Duration = Duration::from_secs(10);
type Seen = HashMap<(Uuid, String), (Instant, Value, Value)>;
static SEEN: Mutex<Option<Seen>> = Mutex::new(None);

/// Wakes the platform's domain sync, so a domain's sending records show up
/// seconds after it was verified.
pub(super) static VERIFIED: Notify = Notify::const_new();

/// Sleeps between two passes of the sync, less when a domain was verified.
pub(super) async fn pause(seconds: u64) {
    let least = seconds.min(3);
    tokio::time::sleep(Duration::from_secs(least)).await;
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_secs(seconds - least)) => {}
        _ = VERIFIED.notified() => {}
    }
}

const DMARC: &str = "v=DMARC1; p=none";

/// Who sends for the account: "own" for its own provider, "service" for the
/// operator's, null when nobody does yet.
pub(super) fn sending_by(app: &App, own_relay: bool) -> Option<&'static str> {
    if own_relay {
        Some("own")
    } else if app.platform.is_some() || app.resend.is_some() {
        Some("service")
    } else {
        None
    }
}

/// The steps and records of one domain, from its row. Asks nobody.
pub(super) fn describe(mx: Option<&str>, by: Option<&str>, row: &Value) -> Value {
    let name = row["domain"].as_str().unwrap_or_default();
    let verified = !row["verified_at"].is_null();
    let resend = !row["resend_state"].is_null();
    // With an own provider, what the operator's one once asked for is moot.
    let own = by == Some("own");
    let state = match (own, resend) {
        (true, _) => &Value::Null,
        (_, true) => &row["resend_state"],
        _ => &row["ses_state"],
    };
    let mut records = vec![];
    if !verified {
        records.push(
            json!({"type":"TXT","name":format!("_faymail.{name}"),"value":row["challenge"],"priority":null,
            "step":1,"use":"ownership","required":true,
            "purpose":"Proves that you own the domain"}),
        );
    }
    let mut spf = format!(
        "SPF: your sending provider says whether it needs one. A domain may have only one SPF record, so if {name} already has one, add to it instead of making a second."
    );
    if !own && resend {
        for r in row["resend_records"].as_array().into_iter().flatten() {
            let text = |field: &str| r[field].as_str().unwrap_or_default();
            // Most DNS providers have a field of its own for the priority.
            let (value, priority) = match text("type") {
                "MX" => (
                    text("value").trim_end_matches('.'),
                    Some(r["priority"].as_i64().unwrap_or(10)),
                ),
                _ => (text("value"), None),
            };
            records.push(
                json!({"type":r["type"],"name":r["name"],"value":value,"priority":priority,
                "step":2,"use":"sending","required":true,
                "purpose":match text("type") {
                    "MX" => "Takes notices about mail that could not be delivered",
                    _ if text("name").contains("._domainkey") => "Signs the mail you send, so inboxes trust it (DKIM)",
                    _ => "Allows this service to send (SPF)",
                }}),
            );
        }
        spf = format!(
            "SPF: the records above are all you need. If {name} itself already has an SPF record, leave it as it is and do not add a second one."
        );
    } else if !own {
        let tokens = row["ses_dkim"].as_array();
        for token in tokens.into_iter().flatten().filter_map(Value::as_str) {
            records.push(
                json!({"type":"CNAME","name":format!("{token}._domainkey.{name}"),
                "value":format!("{token}.dkim.amazonses.com"),"priority":null,
                "step":2,"use":"sending","required":true,
                "purpose":"Signs the mail you send, so inboxes trust it (DKIM)"}),
            );
        }
        if by.is_some() || tokens.is_some() {
            spf = format!(
                "SPF: not needed. The DKIM records do that job here. If {name} already has an SPF record, leave it as it is and do not add a second one."
            );
        }
    }
    records.push(
        json!({"type":"TXT","name":format!("_dmarc.{name}"),"value":DMARC,"priority":null,
        "step":2,"use":"policy","required":false,
        "purpose":"Tells inboxes that you look after your domain (DMARC)"}),
    );
    if let Some(host) = mx {
        records.push(json!({"type":"MX","name":name,"value":host,"priority":10,
            "step":2,"use":"receiving","required":false,
            "purpose":"Delivers incoming mail here instead of to your old provider"}));
    }
    // Said once for all of them, next to the records.
    let note = records.iter().any(|r| r["type"] == "CNAME").then_some(
        "On Cloudflare, set these CNAME records to DNS only (grey cloud). Proxied ones are not found",
    );
    let setup = match state.as_str() {
        _ if !verified => "verify",
        Some("conflict" | "refused") => "blocked",
        Some("verified") => "done",
        None if by != Some("service") => "done",
        _ => "records",
    };
    json!({"domain":name,"verified":verified,"setup":setup,"sending_by":by,"sending":state,
        "records":records,"note":note,"spf":spf})
}

/// GET /v1/admin/domains/{domain}/records: the list, with what DNS has now.
pub(super) async fn show(
    admin::Admin(mut g): admin::Admin,
    State(app): State<App>,
    Path(domain): Path<String>,
) -> Reply {
    let row: Value =
        sqlx::query_scalar("SELECT to_jsonb(d) FROM domains d WHERE tenant_id=$1 AND domain=$2")
            .bind(g.tenant)
            .bind(&domain)
            .fetch_one(&mut *g.tx)
            .await?;
    let own: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM relay_settings WHERE tenant_id=$1)")
            .bind(g.tenant)
            .fetch_one(&mut *g.tx)
            .await?;
    let tenant = g.tenant;
    // DNS is asked outside the transaction.
    g.tx.commit().await?;
    let plain = describe(app.site.mx.as_deref(), sending_by(&app, own), &row);
    let key = (tenant, domain);
    {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let seen = seen.get_or_insert_with(HashMap::new);
        seen.retain(|_, (at, _, _)| at.elapsed() < KEEP);
        if let Some((_, before, checked)) = seen.get(&key)
            && *before == plain
        {
            return Ok(Json(checked.clone()));
        }
    }
    let checked = check(plain.clone()).await;
    SEEN.lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(key, (Instant::now(), plain, checked.clone()));
    Ok(Json(checked))
}

/// Adds to each record whether DNS has it (`found`, null when DNS did not
/// answer) and what is there instead or as well (`current`).
pub(super) async fn check(mut domain: Value) -> Value {
    let name = domain["domain"].as_str().unwrap_or_default().to_owned();
    let list = domain["records"].as_array().cloned().unwrap_or_default();
    let looked = list.into_iter().map(|mut record| {
        let name = name.clone();
        tokio::spawn(async move {
            let field = |f: &str| record[f].as_str().unwrap_or_default().to_owned();
            let answer = if record["use"] == "policy" {
                policy(&name).await
            } else {
                lookup(&field("type"), &field("name")).await
            };
            let (mut found, mut current) =
                compare(&field("use"), &field("type"), &field("value"), answer);
            if record["use"] == "receiving" && !current.is_empty() {
                // An older name of this server delivers here as well.
                let here = addresses(&field("value")).await;
                let (mut others, mut unknown) = (vec![], vec![]);
                for mx in current {
                    let host = mx.split_whitespace().last().unwrap_or_default();
                    match ours(here.as_deref(), addresses(host).await.as_deref()) {
                        Some(true) => found = Some(true),
                        Some(false) => others.push(mx),
                        None => unknown.push(mx),
                    }
                }
                // Not called missing, nor something to remove, without an answer.
                if found != Some(true) && !unknown.is_empty() {
                    found = None;
                    others.append(&mut unknown);
                }
                current = others;
            }
            record["found"] = json!(found);
            record["current"] = json!(current);
            record
        })
    });
    let looked: Vec<_> = looked.collect();
    let spf = lookup("TXT", &name).await;
    let mut records = vec![];
    for one in looked {
        records.extend(one.await);
    }
    domain["records"] = json!(records);
    domain["spf_current"] = json!(spf.map(|all| {
        all.into_iter()
            .filter(|v| is_spf(v))
            .take(5)
            .map(short)
            .collect::<Vec<_>>()
    }));
    domain
}

/// Where a host is, or None when either lookup failed.
async fn addresses(host: &str) -> Answer {
    let (v4, v6) = tokio::join!(lookup("A", host), lookup("AAAA", host));
    Some(v4?.into_iter().chain(v6?).collect())
}

/// Whether a host is this server: every address it has must belong here.
fn ours(here: Option<&[String]>, host: Option<&[String]>) -> Option<bool> {
    let (here, host) = (here?, host?);
    Some(!host.is_empty() && host.iter().all(|a| here.contains(a)))
}

fn is_spf(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    value == "v=spf1" || value.starts_with("v=spf1 ")
}

fn is_dmarc(value: &str) -> bool {
    value
        .split(';')
        .next()
        .is_some_and(|v| v.replace(' ', "").eq_ignore_ascii_case("v=DMARC1"))
}

fn short(value: String) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(300)
        .collect()
}

/// Whether the wanted record is there, and the others at its name.
fn compare(purpose: &str, kind: &str, wanted: &str, answer: Answer) -> (Option<bool>, Vec<String>) {
    let Some(answer) = answer else {
        return (None, vec![]);
    };
    let host = |v: &str| v.trim_end_matches('.').to_ascii_lowercase();
    let target = |v: &str| host(v.split_whitespace().last().unwrap_or_default());
    let packed = |v: &str| v.split_whitespace().collect::<String>();
    let same = |v: &str| match kind {
        "CNAME" => host(v) == host(wanted),
        // Another priority delivers here too.
        "MX" => target(v) == target(wanted),
        _ if purpose == "policy" => is_dmarc(v),
        // More may be allowed in the same record.
        _ if is_spf(wanted) => {
            is_spf(v)
                && wanted
                    .split_whitespace()
                    .filter(|p| p.starts_with("include:"))
                    .all(|p| v.split_whitespace().any(|q| q.eq_ignore_ascii_case(p)))
        }
        _ => packed(v) == packed(wanted),
    };
    let found = answer.iter().any(|v| same(v));
    let current = answer
        .into_iter()
        .filter(|v| purpose == "policy" || !same(v))
        .take(5)
        .map(short)
        .collect();
    (Some(found), current)
}

/// The DMARC record that applies: the domain's own or a parent's.
pub(super) async fn policy(domain: &str) -> Answer {
    let mut name = domain;
    for _ in 0..5 {
        let own: Vec<String> = lookup("TXT", &format!("_dmarc.{name}"))
            .await?
            .into_iter()
            .filter(|v| is_dmarc(v))
            .collect();
        if !own.is_empty() {
            return Some(own);
        }
        match name.split_once('.') {
            Some((_, parent)) if parent.contains('.') => name = parent,
            _ => break,
        }
    }
    Some(vec![])
}

/// Asks for one record type. Unlike `dig +short`, this tells "not there"
/// from "the name server failed".
async fn lookup(kind: &str, name: &str) -> Answer {
    let _slot = LOOKUPS.acquire().await.ok()?;
    parse(kind, &dig(kind, name).await?)
}

/// What a name takes mail with.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Takes {
    Mail,
    /// The name does not exist.
    Nothing,
    /// RFC 7505: the only MX is ".".
    NoMail,
}

/// None when DNS gave no clear answer. The caller limits how many run.
pub(super) async fn takes(domain: &str) -> Option<Takes> {
    taken(&dig("MX", domain).await?)
}

fn taken(output: &str) -> Option<Takes> {
    let found = parse("MX", output)?;
    Some(match &found[..] {
        [] if output.contains("status: NXDOMAIN") => Takes::Nothing,
        [only] if only.split_whitespace().nth(1) == Some(".") => Takes::NoMail,
        _ => Takes::Mail,
    })
}

async fn dig(kind: &str, name: &str) -> Option<String> {
    let mut cmd = Command::new("dig");
    cmd.env_clear()
        .env("PATH", env::var_os("PATH").unwrap_or_default())
        .kill_on_drop(true)
        .args(["-r", "+noall", "+time=3", "+tries=1", kind])
        .arg(format!("{}.", name.trim_end_matches('.')))
        .args(["+answer", "+comments"]);
    let output = tokio::time::timeout(Duration::from_secs(5), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn parse(kind: &str, output: &str) -> Answer {
    let status = output.split("status: ").nth(1)?.split(',').next()?;
    if !matches!(status, "NOERROR" | "NXDOMAIN") {
        return None;
    }
    let mut found = vec![];
    for line in output.lines().filter(|l| !l.starts_with(';')) {
        // name, TTL, class, type, data
        let mut rest = line;
        let mut field = || {
            let (first, tail) = rest.trim_start().split_once(char::is_whitespace)?;
            rest = tail;
            Some(first)
        };
        if field().and(field()).and(field()).is_none() || field() != Some(kind) {
            continue;
        }
        let data = rest.trim();
        found.push(match kind {
            "TXT" => strings(data),
            _ => data.to_owned(),
        });
    }
    Some(found)
}

/// Joins the quoted strings of a TXT record and undoes dig's escapes.
fn strings(data: &str) -> String {
    let (mut out, mut quoted) = (String::new(), false);
    let mut chars = data.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => quoted = !quoted,
            '\\' if quoted => out.extend(chars.next()),
            c if quoted => out.push(c),
            _ => {}
        }
    }
    out
}

/// Emails owners who proved a domain and left before adding its records.
pub(super) async fn reminders(app: App) {
    let every = env::var("FAY_SETUP_NOTICE_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    loop {
        if let Err(e) = remind(&app).await {
            eprintln!("Setup notices stopped early: {e:#}");
        }
        tokio::time::sleep(Duration::from_secs(every)).await;
    }
}

#[derive(sqlx::FromRow)]
struct Notice {
    tenant_id: Uuid,
    domain: String,
    owner_email: String,
    ses_dkim: Option<Vec<String>>,
    ses_state: Option<String>,
    resend_records: Option<Value>,
    resend_state: Option<String>,
}

async fn remind(app: &App) -> anyhow::Result<()> {
    let due: Vec<Notice> = sqlx::query_as("SELECT * FROM fay_setup_notices()")
        .fetch_all(&app.pool)
        .await?;
    for n in due {
        let row = json!({"domain":n.domain,"verified_at":true,"ses_dkim":n.ses_dkim,"ses_state":n.ses_state,
            "resend_records":n.resend_records,"resend_state":n.resend_state});
        let checked = check(describe(None, Some("service"), &row)).await;
        let found: Vec<_> = checked["records"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| r["required"] == true)
            .map(|r| r["found"].as_bool())
            .collect();
        // Nothing to ask for when everything is there and the provider just has
        // not looked yet. Without an answer from DNS, look again next time.
        if found.contains(&None) || !found.contains(&Some(false)) {
            continue;
        }
        let subject = format!("One step left for {}", n.domain);
        let text = words(&app.site, n.tenant_id, &checked);
        let key = format!("faymail-setup-{}-{}", n.tenant_id, n.domain);
        // Once per domain, also when it was removed and added again.
        if let Err(Error(code, e)) =
            send::system_once(app, &n.owner_email, &subject, &text, key).await
        {
            eprintln!("Setup notice not sent: {code} {e}");
            continue;
        }
        sqlx::query("SELECT fay_setup_noticed($1,$2)")
            .bind(n.tenant_id)
            .bind(&n.domain)
            .execute(&app.pool)
            .await?;
    }
    Ok(())
}

fn words(site: &Site, tenant: Uuid, domain: &Value) -> String {
    let name = domain["domain"].as_str().unwrap_or_default();
    let mut text = format!(
        "You have proved that {name} is yours. One step is left before it can send mail: add these records where you manage the domain's DNS.\n"
    );
    for r in domain["records"].as_array().into_iter().flatten() {
        // A DMARC record is suggested only when DNS surely has none.
        if r["found"] == true || (r["required"] != true && r["found"] != false) {
            continue;
        }
        let field = |f: &str| r[f].as_str().unwrap_or_default();
        let priority = r["priority"]
            .as_i64()
            .map(|p| format!("Priority: {p}\n"))
            .unwrap_or_default();
        text.push_str(&format!(
            "\n{}{}\nName: {}\n{priority}Value: {}\n",
            field("type"),
            if r["required"] == true {
                ""
            } else {
                " (recommended)"
            },
            field("name"),
            field("value")
        ));
    }
    if let Some(note) = domain["note"].as_str() {
        text.push_str(&format!("\n{note}.\n"));
    }
    text.push_str(&format!(
        "\n{}\n",
        domain["spf"].as_str().unwrap_or_default()
    ));
    if let Some(url) = &site.public_url {
        text.push_str(&format!(
            "\nThe same list, with what is already found: {url}/app#/admin/{tenant}/domains\n"
        ));
    }
    text.push_str("\nSending starts by itself once the records are found.");
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uses(value: &Value) -> Vec<&str> {
        let records = value["records"].as_array().unwrap();
        records.iter().map(|r| r["use"].as_str().unwrap()).collect()
    }

    #[test]
    fn steps_follow_the_domain() {
        let mut row = json!({"domain":"shop.test","challenge":"c","verified_at":null,"ses_state":null,"resend_state":null});
        let mx = Some("mx.test");
        let first = describe(mx, Some("service"), &row);
        assert_eq!(first["setup"], "verify");
        assert_eq!(uses(&first), ["ownership", "policy", "receiving"]);
        row["verified_at"] = json!("now");
        // No records to show yet, but the domain is not done.
        assert_eq!(describe(mx, Some("service"), &row)["setup"], "records");
        assert_eq!(describe(mx, Some("own"), &row)["setup"], "done");
        assert_eq!(describe(mx, None, &row)["setup"], "done");
        row["ses_state"] = json!("pending");
        row["ses_dkim"] = json!(["a", "b", "c"]);
        let ses = describe(mx, Some("service"), &row);
        assert_eq!(ses["setup"], "records");
        assert_eq!(
            uses(&ses),
            ["sending", "sending", "sending", "policy", "receiving"]
        );
        assert!(ses["spf"].as_str().unwrap().starts_with("SPF: not needed"));
        // With an own provider the operator's records are not asked for.
        assert_eq!(
            uses(&describe(mx, Some("own"), &row)),
            ["policy", "receiving"]
        );
        for (state, setup) in [
            ("failed", "records"),
            ("verified", "done"),
            ("conflict", "blocked"),
        ] {
            row["ses_state"] = json!(state);
            assert_eq!(describe(mx, Some("service"), &row)["setup"], setup);
        }
    }

    #[tokio::test]
    async fn a_verified_domain_ends_the_pause() {
        VERIFIED.notify_one();
        let done = tokio::time::timeout(Duration::from_secs(10), pause(3600)).await;
        assert!(done.is_ok());
    }

    #[test]
    fn answers_are_read_and_a_failure_is_not_an_absence() {
        let head = ";; ->>HEADER<<- opcode: QUERY, status: NOERROR, id: 1\n;; ANSWER SECTION:\n";
        assert_eq!(
            parse(
                "TXT",
                &format!(
                    "{head}a.test.\t60\tIN\tCNAME\tb.test.\nb.test.\t60\tIN\tTXT\t\"v=DMARC1\\; \" \"p=none\"\n"
                )
            ),
            Some(vec!["v=DMARC1; p=none".into()])
        );
        assert_eq!(
            parse("MX", &format!("{head}a.test.  60  IN  MX  5 mx.test.\n")),
            Some(vec!["5 mx.test.".into()])
        );
        assert_eq!(parse("MX", head), Some(vec![]));
        assert_eq!(
            parse(
                "MX",
                ";; ->>HEADER<<- opcode: QUERY, status: SERVFAIL, id: 1\n"
            ),
            None
        );
        assert_eq!(parse("MX", ";; connection timed out\n"), None);
        let answer = |status: &str, mx: &str| {
            taken(&format!(
                ";; ->>HEADER<<- opcode: QUERY, status: {status}, id: 1\n{mx}"
            ))
        };
        assert_eq!(answer("NXDOMAIN", ""), Some(Takes::Nothing));
        // Without MX, mail goes to the address record.
        assert_eq!(answer("NOERROR", ""), Some(Takes::Mail));
        assert_eq!(
            answer("NOERROR", "a.test. 60 IN MX 0 .\n"),
            Some(Takes::NoMail)
        );
        assert_eq!(
            answer("NOERROR", "a.test. 60 IN MX 5 mx.a.test.\n"),
            Some(Takes::Mail)
        );
        assert_eq!(answer("SERVFAIL", ""), None);
    }

    #[test]
    fn another_name_is_ours_only_with_all_its_addresses() {
        let list = |all: &[&str]| all.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        let here = list(&["192.0.2.1", "2001:db8::1"]);
        let check = |host: &[&str]| ours(Some(&here), Some(&list(host)));
        assert_eq!(check(&["192.0.2.1"]), Some(true));
        assert_eq!(check(&["192.0.2.1", "192.0.2.9"]), Some(false));
        assert_eq!(check(&[]), Some(false));
        assert_eq!(ours(Some(&here), None), None);
        assert_eq!(ours(None, Some(&here)), None);
    }

    #[test]
    fn records_are_compared_by_meaning() {
        let check = |purpose, kind, wanted, there: &[&str]| {
            compare(
                purpose,
                kind,
                wanted,
                Some(there.iter().map(|v| v.to_string()).collect()),
            )
        };
        assert_eq!(
            check("sending", "CNAME", "a.dkim.test", &["A.dkim.test."]),
            (Some(true), vec![])
        );
        assert_eq!(
            check(
                "receiving",
                "MX",
                "mx.test",
                &["20 MX.test.", "1 old.test."]
            ),
            (Some(true), vec!["1 old.test.".into()])
        );
        assert_eq!(
            check(
                "sending",
                "TXT",
                "v=spf1 include:a.test ~all",
                &["v=spf1 include:b.test include:a.test -all"]
            )
            .0,
            Some(true)
        );
        assert_eq!(check("sending", "TXT", "p=KEY", &["p=K EY"]).0, Some(true));
        // Any DMARC policy counts, and it is shown.
        assert_eq!(
            check("policy", "TXT", DMARC, &["v=DMARC1;p=reject"]),
            (Some(true), vec!["v=DMARC1;p=reject".into()])
        );
        assert_eq!(check("policy", "TXT", DMARC, &["v=DMARC10"]).0, Some(false));
        assert_eq!(compare("policy", "TXT", DMARC, None), (None, vec![]));
    }
}
