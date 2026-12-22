//! One-click unsubscribe (RFC 8058). A bulk send to one recipient carries a
//! signed link. Mail apps POST to it from their own button; a person who
//! opens it in a browser gets a page with one button. Opening the page alone
//! changes nothing, so link scanners cannot unsubscribe anyone.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};

fn mac(master: &crate::secrets::Master, send: Uuid) -> Hmac<Sha256> {
    let mut mac = Hmac::<Sha256>::new_from_slice(master).expect("any key length");
    mac.update(b"faymail unsubscribe\0");
    mac.update(send.as_bytes());
    mac
}

fn token(master: &crate::secrets::Master, send: Uuid) -> String {
    let mut raw = send.as_bytes().to_vec();
    raw.extend_from_slice(&mac(master, send).finalize().into_bytes()[..16]);
    URL_SAFE_NO_PAD.encode(raw)
}

fn send_of(master: &crate::secrets::Master, token: &str) -> Option<Uuid> {
    let raw = URL_SAFE_NO_PAD.decode(token).ok()?;
    if raw.len() != 32 {
        return None;
    }
    let send = Uuid::from_slice(&raw[..16]).ok()?;
    mac(master, send).verify_truncated_left(&raw[16..]).ok()?;
    Some(send)
}

/// The link for a send, when this server has a public URL.
pub(super) fn url(app: &App, send: Uuid) -> Option<String> {
    let base = app.site.public_url.as_deref()?;
    Some(format!("{base}/u/{}", token(&app.master, send)))
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// A page on the dashboard's stylesheet, with nothing inline.
fn page(status: StatusCode, name: &str, title: &str, body: &str) -> Response {
    let html = format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><meta name="robots" content="noindex"><title>{title} · {name}</title><link rel="stylesheet" href="/app.css"></head><body class="bg-canvas text-ink"><main class="mx-auto max-w-md px-5 py-16 space-y-5 wrap-anywhere"><h1 class="text-xl font-semibold">{title}</h1>{body}</main></body></html>"#,
        name = escape(name),
        title = escape(title),
    );
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        html,
    )
        .into_response()
}

fn not_found(app: &App) -> Response {
    page(
        StatusCode::NOT_FOUND,
        &app.site.name,
        "This link does not work",
        r#"<p class="text-muted">It may be incomplete. Copy the whole link from the message, or reply to the sender and ask them to stop.</p>"#,
    )
}

async fn sender(app: &App, send: Uuid, apply: bool) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT fay_unsubscribe($1,$2)")
        .bind(send)
        .bind(apply)
        .fetch_one(&app.pool)
        .await
}

/// GET /u/{token}: asks before doing anything.
pub(super) async fn ask(State(app): State<App>, Path(token): Path<String>) -> Response {
    let Some(send) = send_of(&app.master, &token) else {
        return not_found(&app);
    };
    match sender(&app, send, false).await {
        Ok(Some(from)) => page(
            StatusCode::OK,
            &app.site.name,
            "Unsubscribe",
            &format!(
                r#"<p>Stop receiving bulk mail from <strong class="break-all">{}</strong>?</p><p class="text-muted">Receipts, sign-in codes and other messages you need may still arrive.</p><form method="post"><button class="btn btn-primary" type="submit">Unsubscribe</button></form>"#,
                escape(&from)
            ),
        ),
        Ok(None) => not_found(&app),
        Err(_) => page(
            StatusCode::SERVICE_UNAVAILABLE,
            &app.site.name,
            "Try again shortly",
            r#"<p class="text-muted">The page could not load.</p>"#,
        ),
    }
}

/// POST /u/{token}: from a mail app's button (`List-Unsubscribe=One-Click`)
/// or the page's form. Repeating it is harmless.
pub(super) async fn leave(State(app): State<App>, Path(token): Path<String>) -> Response {
    let Some(send) = send_of(&app.master, &token) else {
        return not_found(&app);
    };
    match sender(&app, send, true).await {
        Ok(Some(from)) => page(
            StatusCode::OK,
            &app.site.name,
            "You are unsubscribed",
            &format!(
                r#"<p>You will not get more bulk mail from <strong class="break-all">{}</strong>.</p>"#,
                escape(&from)
            ),
        ),
        Ok(None) => not_found(&app),
        Err(e) => {
            eprintln!("Unsubscribe not recorded: {e}");
            page(
                StatusCode::SERVICE_UNAVAILABLE,
                &app.site.name,
                "Try again shortly",
                r#"<p class="text-muted">Your request was not saved. Please try again in a few minutes.</p>"#,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_name_one_send() {
        let master = [3u8; 32];
        let send = Uuid::new_v4();
        let value = token(&master, send);
        assert_eq!(send_of(&master, &value), Some(send));
        assert_eq!(send_of(&[4u8; 32], &value), None);
        let mut raw = URL_SAFE_NO_PAD.decode(&value).unwrap();
        raw[31] ^= 1;
        assert_eq!(send_of(&master, &URL_SAFE_NO_PAD.encode(raw)), None);
        // Open-tracking tokens are signed for another purpose.
        assert_eq!(
            send_of(&master, &super::super::opens::token(&master, send)),
            None
        );
        assert_eq!(escape("<a&\">"), "&lt;a&amp;&quot;&gt;");
    }
}
