//! Sending holds. When an account's hard bounces or spam complaints pass the
//! operator's limits, its sending stops until the operator releases it. For
//! bounces that has two stages: first only normal mail stops, and urgent sends
//! go on. The owner and the operator are told by email.
use super::{App, Error, send};
use serde_json::Value;
use uuid::Uuid;

/// Checks every few minutes. Tests shorten the wait.
pub(super) async fn run(app: App) {
    let every = std::env::var("FAY_HOLD_CHECK_SECONDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    loop {
        if let Err(e) = check(&app).await {
            eprintln!("Sending holds not checked: {e}");
        }
        tokio::time::sleep(std::time::Duration::from_secs(every)).await;
    }
}

async fn check(app: &App) -> Result<(), sqlx::Error> {
    let held: i32 = sqlx::query_scalar("SELECT fay_hold_senders()")
        .fetch_one(&app.pool)
        .await?;
    if held > 0 {
        eprintln!("Held sending for {held} account(s) over the bounce or complaint limit");
    }
    // Without a system key nobody can be told, so the hold stays unnoticed.
    if app.site.system_key.is_none() {
        return Ok(());
    }
    type Due = (
        Uuid,
        Option<String>,
        String,
        String,
        i64,
        Value,
        Option<String>,
    );
    // Microseconds: a release and a new hold can fall in the same second.
    let due: Vec<Due> = sqlx::query_as(
        "SELECT tenant_id,owner_email,name,held_at::text,(extract(epoch FROM held_at)*1000000)::bigint,hold,alert_email
        FROM fay_hold_notices()",
    )
    .fetch_all(&app.pool)
    .await?;
    for (tenant, owner, account, at, stamp, hold, alert) in due {
        if let Err(Error(code, e)) = notify(app, tenant, owner, &account, stamp, &hold, alert).await
        {
            eprintln!("Hold notice not sent: {code} {e}");
            continue;
        }
        sqlx::query("SELECT fay_hold_noticed($1,$2::timestamptz)")
            .bind(tenant)
            .bind(at)
            .execute(&app.pool)
            .await?;
    }
    service(app).await
}

/// Tells the operator, once a day, that all accounts together pass the limit.
/// Nothing is held: the accounts behind it already are, or are too small to judge.
async fn service(app: &App) -> Result<(), sqlx::Error> {
    let over: Option<(i64, i64, String, String)> = sqlx::query_as(
        "SELECT recipients,bounces,alert_email,(clock_timestamp() AT TIME ZONE 'UTC')::date::text FROM fay_service_bounces()",
    )
    .fetch_optional(&app.pool)
    .await?;
    let Some((recipients, bounces, alert, day)) = over else {
        return Ok(());
    };
    let (subject, text) = service_text(
        &app.site.name,
        app.site.public_url.as_deref().unwrap_or_default(),
        recipients,
        bounces,
    );
    let key = format!("faymail-service-bounces-{day}");
    // The numbers change during the day, the key does not.
    if let Err(Error(code, e)) = send::system_once(app, &alert, &subject, &text, key).await {
        eprintln!("Service bounce alert not sent: {code} {e}");
    }
    Ok(())
}

fn service_text(name: &str, url: &str, recipients: i64, bounces: i64) -> (String, String) {
    let percent = bounces as f64 * 100.0 / recipients.max(1) as f64;
    (
        format!("URGENT: {percent:.1}% of all mail from {name} bounces"),
        format!(
            "In the last 7 days, {bounces} of {recipients} recipients of mail through your sending \
            provider bounced for good. That is {percent:.1}%, above your limit. Providers review or \
            pause a whole account at about this rate, which would stop mail for everyone.\n\n\
            Nothing was held because of this email. See which accounts bounce most on the Platform \
            page and hold them if needed: {url}/app\n\nThis email repeats daily while the rate is above \
            the limit."
        ),
    )
}

async fn notify(
    app: &App,
    tenant: Uuid,
    owner: Option<String>,
    account: &str,
    stamp: i64,
    hold: &Value,
    alert: Option<String>,
) -> Result<(), Error> {
    let name = &app.site.name;
    let url = app.site.public_url.as_deref().unwrap_or_default();
    let reason = hold["reason"].as_str().unwrap_or_default();
    if let Some(owner) = owner {
        let (subject, text) = owner_text(name, url, account, hold);
        let key = format!("faymail-hold-{tenant}-{stamp}");
        send::system_urgent(app, &owner, &subject, &text, key).await?;
    }
    // The operator made operator holds, so only automatic ones are reported.
    if let (Some(alert), true) = (alert, reason != "operator") {
        let (subject, text) = alert_text(name, url, tenant, account, hold);
        let key = format!("faymail-hold-alert-{tenant}-{stamp}");
        send::system_urgent(app, &alert, &subject, &text, key).await?;
    }
    Ok(())
}

fn count(hold: &Value, field: &str) -> i64 {
    hold[field].as_i64().unwrap_or_default()
}

/// The first stage: normal mail waits, urgent sends go on.
fn normal_only(hold: &Value) -> bool {
    hold["urgent_allowed"] == true
}

fn owner_text(name: &str, url: &str, account: &str, hold: &Value) -> (String, String) {
    let (recipients, bounces, complaints) = (
        count(hold, "recipients"),
        count(hold, "bounces"),
        count(hold, "complaints"),
    );
    let why = match hold["reason"].as_str() {
        Some("bounces") => format!(
            "In the last 7 days, {bounces} of the {recipients} recipients of mail from {account} \
            bounced because the address does not exist or refused mail. That is above the limit \
            in our acceptable use policy. Remove addresses that bounce and only send to people \
            who asked for your mail."
        ),
        Some("complaints") => format!(
            "In the last 7 days, {complaints} of the {recipients} recipients of mail from {account} \
            marked it as spam. That is above the limit in our acceptable use policy. Only send to \
            people who asked for your mail, and make it easy to unsubscribe."
        ),
        Some("provider") => format!(
            "Our sending provider paused mail from {account} because of its delivery record, \
            usually after bounces or spam complaints."
        ),
        _ => format!("The {name} team has held sending for {account}."),
    };
    if normal_only(hold) {
        return (
            format!("Normal mail is held for {account}"),
            format!(
                "{why}\n\nTo protect delivery for everyone, normal mail from {account} is held. Urgent \
                sends, such as sign-in codes, still go out. If more mail bounces, those stop too. Mail \
                already waiting is not lost: it goes out after the release. New normal mail is refused \
                until then. Mail \
                keeps arriving and you can still read it. Contact us once the cause is fixed and we \
                will release it.\n\nYour dashboard: {url}/app"
            ),
        );
    }
    (
        format!("Sending is held for {account}"),
        format!(
            "{why}\n\nTo protect delivery for everyone, sending from {account} is held. Mail \
            already waiting is not lost: it goes out after the release. Mail keeps \
            arriving and you can still read it. Contact us once the cause is fixed and we will \
            release it.\n\nYour dashboard: {url}/app"
        ),
    )
}

fn alert_text(
    name: &str,
    url: &str,
    tenant: Uuid,
    account: &str,
    hold: &Value,
) -> (String, String) {
    let reason = hold["reason"].as_str().unwrap_or_default();
    if reason == "provider" {
        return (
            format!("{name}: Amazon SES paused sending for {account}"),
            format!(
                "Amazon SES paused the SES tenant for {account} ({tenant}), so sending is held. \
                Cause: {}.\n\nCheck the tenant's reputation findings in the SES console. Resuming it \
                there releases the hold within ten minutes: {url}/app",
                hold["cause"].as_str().unwrap_or("none given"),
            ),
        );
    }
    let (title, what, more) = match normal_only(hold) {
        true => (
            "normal mail held",
            "Normal mail",
            "Urgent sends, such as sign-in codes, still go out. They stop too when bounces pass twice your \
            limit, with at least 20 of them.\n\n",
        ),
        false => ("sending held", "Sending", ""),
    };
    (
        format!("{name}: {title} for {account}"),
        format!(
            "{what} for {account} ({tenant}) was held automatically for {reason}: {} hard bounces \
            and {} spam complaints out of {} recipients in the last 7 days.\n\n{more}\
            Release it on the Platform page once the cause is fixed: {url}/app",
            count(hold, "bounces"),
            count(hold, "complaints"),
            count(hold, "recipients"),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn texts_name_the_cause() {
        let hold = json!({"reason":"bounces","recipients":60,"bounces":5,"complaints":0});
        let (subject, text) = owner_text("FayMail", "https://x.test", "Acme", &hold);
        assert_eq!(subject, "Sending is held for Acme");
        assert!(text.contains("5 of the 60 recipients"));
        assert!(text.contains("https://x.test/app"));
        let first = json!({"reason":"bounces","recipients":60,"bounces":5,"complaints":0,"urgent_allowed":true});
        let (subject, text) = owner_text("FayMail", "https://x.test", "Acme", &first);
        assert_eq!(subject, "Normal mail is held for Acme");
        assert!(text.contains("sign-in codes, still go out"));
        let (subject, text) = alert_text("FayMail", "", Uuid::nil(), "Acme", &first);
        assert_eq!(subject, "FayMail: normal mail held for Acme");
        assert!(text.contains("twice your limit"));
        let (subject, text) = service_text("FayMail", "https://x.test", 1000, 45);
        assert_eq!(subject, "URGENT: 4.5% of all mail from FayMail bounces");
        assert!(text.contains("45 of 1000 recipients"));
        let hold = json!({"reason":"complaints","recipients":100,"bounces":0,"complaints":2});
        assert!(
            owner_text("FayMail", "", "Acme", &hold)
                .1
                .contains("marked it as spam")
        );
        let hold = json!({"reason":"operator"});
        assert!(
            owner_text("FayMail", "", "Acme", &hold)
                .1
                .contains("FayMail team")
        );
        let hold = json!({"reason":"provider","cause":"bounce rate"});
        assert!(
            owner_text("FayMail", "", "Acme", &hold)
                .1
                .contains("sending provider paused")
        );
        let (subject, text) = alert_text("FayMail", "", Uuid::nil(), "Acme", &hold);
        assert!(subject.contains("Amazon SES paused") && text.contains("Cause: bounce rate."));
        let id = Uuid::nil();
        let hold = json!({"reason":"bounces","recipients":60,"bounces":5,"complaints":1});
        let (subject, text) = alert_text("FayMail", "https://x.test", id, "Acme", &hold);
        assert_eq!(subject, "FayMail: sending held for Acme");
        assert!(text.contains("5 hard bounces and 1 spam complaints out of 60 recipients"));
    }
}
