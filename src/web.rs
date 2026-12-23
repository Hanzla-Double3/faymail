//! The dashboard. Static files compiled into the binary, with no data of their own.
use axum::{
    Router,
    http::{HeaderValue, header},
    response::{IntoResponse, Response},
    routing::get,
};

// Nothing inline and nothing from other origins. Received mail is inserted as
// sanitized HTML, and this policy is the second barrier behind the sanitizer.
const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
    connect-src 'self'; worker-src 'self'; manifest-src 'self'; base-uri 'none'; form-action 'none'; \
    frame-ancestors 'none'; require-trusted-types-for 'script'; trusted-types faymail";

/// Cloudflare otherwise replaces the email addresses in a page with a script
/// that the policy above blocks, so visitors would read "[email protected]".
const UNCHANGED_PAGE: HeaderValue = HeaderValue::from_static("no-cache, no-transform");

fn file(kind: &'static str, body: impl IntoResponse) -> Response {
    let headers = [
        (header::CONTENT_TYPE, kind),
        (header::CACHE_CONTROL, "no-cache"),
        (header::CONTENT_SECURITY_POLICY, POLICY),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
    ];
    (headers, body).into_response()
}

/// A page made for this request, with the same headers as the files.
pub fn html(body: String) -> Response {
    let mut response = file("text/html; charset=utf-8", body);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, UNCHANGED_PAGE);
    response
}

/// Personal answers are never stored, and no proxy rewrites the pages among them.
pub fn no_store(response: &mut Response) {
    let page = response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|kind| kind.as_bytes().starts_with(b"text/html"));
    let value = match page {
        true => "no-store, no-transform",
        false => "no-store",
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(value));
}

macro_rules! file {
    ($name:literal, $kind:literal) => {
        get(|| async { file($kind, include_str!(concat!("../web/", $name))) })
    };
}

macro_rules! image {
    ($name:literal) => {
        get(|| async { file("image/png", &include_bytes!(concat!("../web/", $name))[..]) })
    };
}

/// The dashboard lives at /app. In hosted mode the root shows the product
/// page, from api/pages.rs; otherwise it is the dashboard too.
pub fn router(saas: bool) -> Router {
    let mut router = Router::new();
    if !saas {
        router = router.route("/", file!("index.html", "text/html; charset=utf-8"));
    }
    router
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
            "/overview.js",
            file!("overview.js", "text/javascript; charset=utf-8"),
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
        .route(
            "/forwarding.js",
            file!("forwarding.js", "text/javascript; charset=utf-8"),
        )
        .route(
            "/domains.js",
            file!("domains.js", "text/javascript; charset=utf-8"),
        )
        // Served from the root so its scope covers the whole dashboard.
        .route("/sw.js", file!("sw.js", "text/javascript; charset=utf-8"))
        .route("/icon.svg", file!("icon.svg", "image/svg+xml"))
        .route("/apple-touch-icon.png", image!("apple-touch-icon.png"))
        .route("/og-home.png", image!("og-home.png"))
        .route("/og-pricing.png", image!("og-pricing.png"))
        .route("/og-docs.png", image!("og-docs.png"))
        .route("/og-self-hosting.png", image!("og-self-hosting.png"))
        .route(
            "/openapi.yaml",
            file!("../openapi.yaml", "text/yaml; charset=utf-8"),
        )
}
