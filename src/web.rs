//! The dashboard. Static files compiled into the binary, with no data of their own.
use axum::{Router, http::header, response::IntoResponse, routing::get};

// Nothing inline and nothing from other origins. Received mail is inserted as
// sanitized HTML, and this policy is the second barrier behind the sanitizer.
const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
    connect-src 'self'; worker-src 'self'; manifest-src 'self'; base-uri 'none'; form-action 'none'; \
    frame-ancestors 'none'; require-trusted-types-for 'script'; trusted-types faymail";

macro_rules! file {
    ($name:literal, $kind:literal) => {
        get(|| async {
            (
                [
                    (header::CONTENT_TYPE, $kind),
                    (header::CACHE_CONTROL, "no-cache"),
                    (header::CONTENT_SECURITY_POLICY, POLICY),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                    (header::REFERRER_POLICY, "no-referrer"),
                ],
                include_str!(concat!("../web/", $name)),
            )
                .into_response()
        })
    };
}

/// The dashboard lives at /app. In hosted mode the root shows the product
/// page; otherwise it is the dashboard too.
pub fn router(saas: bool) -> Router {
    let root = match saas {
        true => file!("landing.html", "text/html; charset=utf-8"),
        false => file!("index.html", "text/html; charset=utf-8"),
    };
    Router::new()
        .route("/", root)
        .route("/app", file!("index.html", "text/html; charset=utf-8"))
        .route(
            "/landing.js",
            file!("landing.js", "text/javascript; charset=utf-8"),
        )
        .route("/app.css", file!("app.css", "text/css; charset=utf-8"))
        .route("/app.js", file!("app.js", "text/javascript; charset=utf-8"))
        .route("/ui.js", file!("ui.js", "text/javascript; charset=utf-8"))
        .route(
            "/admin.js",
            file!("admin.js", "text/javascript; charset=utf-8"),
        )
        .route(
            "/platform.js",
            file!("platform.js", "text/javascript; charset=utf-8"),
        )
        .route(
            "/providers.js",
            file!("providers.js", "text/javascript; charset=utf-8"),
        )
        .route(
            "/assist.js",
            file!("assist.js", "text/javascript; charset=utf-8"),
        )
        .route(
            "/mail.js",
            file!("mail.js", "text/javascript; charset=utf-8"),
        )
        .route(
            "/imports.js",
            file!("imports.js", "text/javascript; charset=utf-8"),
        )
        // Served from the root so its scope covers the whole dashboard.
        .route("/sw.js", file!("sw.js", "text/javascript; charset=utf-8"))
        .route("/icon.svg", file!("icon.svg", "image/svg+xml"))
}
