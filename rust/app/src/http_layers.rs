//! HTTP middleware stack — parity with the Python app's middleware
//! (`app/core/middleware.py`, `app/main.py`, `modules/widgets/cors.py`;
//! audit M-9 / L-9).
//!
//! Outermost first, like Python's order (RequestId → AccessLog →
//! SecurityHeaders → GZip, with CORS around the app):
//!
//! 1. [`request_id_and_access_log`] — `X-Request-ID` (the client's
//!    value when it is a sane token, else a fresh UUID) is echoed on
//!    the response and is the `request_id` in every error envelope of
//!    that request; one `http_access` log line per request (method,
//!    path without query, status, duration, request id).
//! 2. [`widget_cors`] — `Access-Control-Allow-Origin: *` on
//!    `/api/v1/widgets/*` only, never with credentials; `OPTIONS` there
//!    answers 204 with the widget preflight headers.
//! 3. [`cors_layer`] — `CORS_ALLOW_ORIGINS` (comma-separated) with
//!    credentials, any method/header mirrored, like Starlette's
//!    `CORSMiddleware(allow_origins=..., allow_credentials=True,
//!    allow_methods=["*"], allow_headers=["*"])`. Off when unset.
//! 4. [`security_headers`] — nosniff, `X-Frame-Options: DENY`,
//!    `Referrer-Policy`, COOP, `Permissions-Policy` (set only when the
//!    handler did not), plus HSTS in production/staging.
//! 5. [`compression_layer`] — gzip for responses ≥ 1000 bytes when
//!    the client accepts it; never SSE, images, gRPC or bodiless
//!    statuses.
//! 6. [`catch_panic_layer`] — a panicking handler answers 500 in the
//!    standard JSON envelope instead of dropping the connection.

use std::{any::Any, time::Instant};

use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Version},
    middleware::Next,
    response::{IntoResponse, Response},
};
use http::Extensions;
use tower_http::{
    catch_panic::CatchPanicLayer,
    compression::{
        predicate::{And, NotForContentType, Predicate, SizeAbove},
        CompressionLayer,
    },
    cors::{AllowHeaders, AllowMethods, AllowOrigin, CorsLayer},
};

use crate::errors::{ApiError, REQUEST_ID};

pub const REQUEST_ID_HEADER: &str = "x-request-id";
pub const WIDGETS_PREFIX: &str = "/api/v1/widgets/";

/// A client-supplied request id is kept only when it is 1–128 chars of
/// `[A-Za-z0-9._:-]` — anything else (log injection, huge values) is
/// replaced by a fresh UUID.
fn sane_request_id(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 128
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

pub async fn request_id_and_access_log(req: Request, next: Next) -> Response {
    let rid = req
        .headers()
        .get(REQUEST_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| sane_request_id(v))
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let start = Instant::now();
    let mut res = REQUEST_ID.scope(rid.clone(), next.run(req)).await;
    let duration_ms = (start.elapsed().as_secs_f64() * 100_000.0).round() / 100.0;
    tracing::info!(
        target: "http_access",
        "http_access method={} path={} status={} duration_ms={} request_id={}",
        method,
        path,
        res.status().as_u16(),
        duration_ms,
        rid
    );
    if let Ok(v) = HeaderValue::from_str(&rid) {
        res.headers_mut()
            .insert(HeaderName::from_static(REQUEST_ID_HEADER), v);
    }
    res
}

/// Widget CORS (Python `WidgetCorsMiddleware`).
pub async fn widget_cors(req: Request, next: Next) -> Response {
    if !req.uri().path().starts_with(WIDGETS_PREFIX) {
        return next.run(req).await;
    }
    if req.method() == Method::OPTIONS {
        let mut res = StatusCode::NO_CONTENT.into_response();
        let h = res.headers_mut();
        h.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        h.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, OPTIONS"),
        );
        h.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("X-API-Key, Content-Type"),
        );
        h.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("86400"),
        );
        return res;
    }
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    // Wildcard only — never credentials on widget routes, even if the
    // app-wide CORS layer inside added them.
    h.remove(header::ACCESS_CONTROL_ALLOW_CREDENTIALS);
    // Append, not insert: the gzip layer inside may already have set
    // `Vary: accept-encoding`.
    h.append(header::VARY, HeaderValue::from_static("Origin"));
    res
}

/// Parse `CORS_ALLOW_ORIGINS`. `None` when unset (no CORS layer, like
/// Python). A `*` entry allows any origin but then **without**
/// credentials — a credentialed wildcard would let every site read
/// authenticated responses.
pub fn cors_layer(cors_allow_origins: &str) -> Option<CorsLayer> {
    let entries: Vec<&str> = cors_allow_origins
        .split(',')
        .map(|o| o.trim().trim_end_matches('/'))
        .filter(|o| !o.is_empty())
        .collect();
    if entries.is_empty() {
        return None;
    }
    let base = CorsLayer::new()
        .allow_methods(AllowMethods::mirror_request())
        .allow_headers(AllowHeaders::mirror_request())
        .expose_headers([HeaderName::from_static(REQUEST_ID_HEADER)])
        .max_age(std::time::Duration::from_secs(600));
    if entries.contains(&"*") {
        tracing::warn!("CORS_ALLOW_ORIGINS contains '*': any origin allowed, credentials disabled");
        return Some(base.allow_origin(AllowOrigin::any()));
    }
    let origins: Vec<HeaderValue> = entries
        .iter()
        .filter_map(|o| match HeaderValue::from_str(o) {
            Ok(v) => Some(v),
            Err(_) => {
                tracing::warn!("CORS_ALLOW_ORIGINS: ignoring invalid origin entry");
                None
            }
        })
        .collect();
    if origins.is_empty() {
        return None;
    }
    Some(
        base.allow_origin(AllowOrigin::list(origins))
            .allow_credentials(true),
    )
}

const SECURITY_HEADERS: &[(&str, &str)] = &[
    ("x-content-type-options", "nosniff"),
    ("x-frame-options", "DENY"),
    ("referrer-policy", "strict-origin-when-cross-origin"),
    ("cross-origin-opener-policy", "same-origin"),
    (
        "permissions-policy",
        "camera=(), microphone=(), geolocation=()",
    ),
];

pub const HSTS_VALUE: &str = "max-age=31536000; includeSubDomains";

/// Security headers; `hsts` is true in production/staging (behind TLS).
pub async fn security_headers(State(hsts): State<bool>, req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    for (name, value) in SECURITY_HEADERS {
        let name = HeaderName::from_static(name);
        if !h.contains_key(&name) {
            h.insert(name, HeaderValue::from_static(value));
        }
    }
    if hsts && !h.contains_key(header::STRICT_TRANSPORT_SECURITY) {
        h.insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static(HSTS_VALUE),
        );
    }
    res
}

/// No compression for bodiless or upgrade responses.
fn compressible_status(status: StatusCode, _: Version, _: &HeaderMap, _: &Extensions) -> bool {
    !(status == StatusCode::SWITCHING_PROTOCOLS
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
        || status.is_informational())
}

type StatusPredicate = fn(StatusCode, Version, &HeaderMap, &Extensions) -> bool;

/// The compression predicate: size, content type and status.
pub type CompressPredicate = And<
    And<And<And<SizeAbove, NotForContentType>, NotForContentType>, NotForContentType>,
    StatusPredicate,
>;

/// gzip, minimum 1000 bytes (Python `GZipMiddleware(minimum_size=1000)`).
pub fn compression_layer() -> CompressionLayer<CompressPredicate> {
    let predicate = SizeAbove::new(1000)
        .and(NotForContentType::GRPC)
        .and(NotForContentType::IMAGES)
        .and(NotForContentType::SSE)
        .and(compressible_status as StatusPredicate);
    CompressionLayer::new().compress_when(predicate)
}

fn panic_response(err: Box<dyn Any + Send + 'static>) -> Response<Body> {
    let detail = err
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| err.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-string panic payload".to_string());
    tracing::error!("handler panicked: {detail}");
    ApiError::internal().into_response()
}

/// The panic handler's type.
pub type PanicHandler = fn(Box<dyn Any + Send + 'static>) -> Response<Body>;

/// A panic in a handler becomes a 500 `internal_error` envelope.
pub fn catch_panic_layer() -> CatchPanicLayer<PanicHandler> {
    CatchPanicLayer::custom(panic_response as PanicHandler)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_id_sanitizing() {
        assert!(sane_request_id("abc-123_x.y:z"));
        assert!(!sane_request_id(""));
        assert!(!sane_request_id("has space"));
        assert!(!sane_request_id("new\nline"));
        assert!(!sane_request_id(&"a".repeat(129)));
    }

    #[test]
    fn cors_layer_off_when_unset() {
        assert!(cors_layer("").is_none());
        assert!(cors_layer(" , ").is_none());
        assert!(cors_layer("https://crm.example.org, https://example.org/").is_some());
        assert!(cors_layer("*").is_some());
    }

    #[test]
    fn bodiless_statuses_are_not_compressed() {
        let h = HeaderMap::new();
        let e = Extensions::new();
        assert!(!compressible_status(
            StatusCode::SWITCHING_PROTOCOLS,
            Version::HTTP_11,
            &h,
            &e
        ));
        assert!(!compressible_status(
            StatusCode::NO_CONTENT,
            Version::HTTP_11,
            &h,
            &e
        ));
        assert!(compressible_status(
            StatusCode::OK,
            Version::HTTP_11,
            &h,
            &e
        ));
    }
}
