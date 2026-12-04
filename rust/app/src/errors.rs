//! Unified error envelope — mirrors `app/core/errors.py` exactly.
//!
//! Every error (including validation 422s and 404s) is returned as:
//! `{"error": {"code": "...", "message": "...", "details": {...}},
//!   "request_id": "<uuid>"}`.

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};

/// A domain error: HTTP status + stable machine code + Persian message.
#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub details: Value,
}

/// `"<status> <code>: <message>"` — for logs and job results (Python's
/// `str(APIError)` carries the same three parts).
impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {}: {}",
            self.status.as_u16(),
            self.code,
            self.message
        )
    }
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            details: json!({}),
        }
    }

    pub fn with_details(
        status: StatusCode,
        code: &'static str,
        message: impl Into<String>,
        details: Value,
    ) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            details,
        }
    }

    /// 422 validation error, like FastAPI's `RequestValidationError` handler
    /// in `errors.py`: code `validation_error`, message
    /// «خطای اعتبارسنجی ورودی», details `{"errors": [...]}`.
    /// The individual field messages differ from Pydantic's wording
    /// (ADR-006); the status, code and shape are pinned instead.
    pub fn validation(errors: Vec<Value>) -> Self {
        Self::with_details(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_error",
            "خطای اعتبارسنجی ورودی",
            json!({ "errors": errors }),
        )
    }

    pub fn internal() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "خطای داخلی سرور",
        )
    }

    pub fn unauthorized(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, code, message)
    }

    pub fn forbidden(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, code, message)
    }

    pub fn not_found(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, code, message)
    }
}

tokio::task_local! {
    /// The current request's id, set by
    /// `http_layers::request_id_and_access_log` for the whole request.
    pub static REQUEST_ID: String;
}

/// The id of the request being handled (the `X-Request-ID` echoed on
/// the response), or a fresh UUID outside a request scope.
pub fn current_request_id() -> String {
    REQUEST_ID
        .try_with(|r| r.clone())
        .unwrap_or_else(|_| uuid::Uuid::new_v4().to_string())
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let request_id = current_request_id();
        let body = json!({
            "error": {
                "code": self.code,
                "message": self.message,
                "details": self.details,
            },
            "request_id": request_id,
        });
        (self.status, Json(body)).into_response()
    }
}

/// Anything that can go wrong inside a handler. Unique-constraint
/// violations become a 409 `conflict`; every other database error is a
/// 500 `internal_error` (like Python's unhandled-exception handler); all
/// expected failures are `ApiError`s.
pub type ApiResult<T> = Result<T, ApiError>;

/// Postgres SQLSTATE for `unique_violation`.
const PG_UNIQUE_VIOLATION: &str = "23505";
/// SQLite extended result codes `SQLITE_CONSTRAINT_UNIQUE` (2067) and
/// `SQLITE_CONSTRAINT_PRIMARYKEY` (1555).
const SQLITE_UNIQUE_CODES: &[&str] = &["2067", "1555"];

/// True when `err` is a unique / primary-key constraint violation on
/// either backend (sqlx's `ErrorKind`, with the raw codes as a fallback).
pub fn is_unique_violation(err: &sqlx::Error) -> bool {
    let sqlx::Error::Database(db_err) = err else {
        return false;
    };
    if db_err.is_unique_violation() {
        return true;
    }
    match db_err.code() {
        Some(code) => {
            let code: &str = &code;
            code == PG_UNIQUE_VIOLATION || SQLITE_UNIQUE_CODES.contains(&code)
        }
        None => false,
    }
}

impl ApiError {
    /// 409 `conflict`: a write lost against a unique constraint
    /// (duplicate email/phone, a concurrent double insert). Python
    /// answers these from its `IntegrityError` handlers instead of 500.
    pub fn conflict() -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "conflict",
            "این رکورد قبلاً ثبت شده است",
        )
    }

    /// True for the 409 produced from a unique-constraint violation.
    pub fn is_conflict(&self) -> bool {
        self.status == StatusCode::CONFLICT && self.code == "conflict"
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(err: sqlx::Error) -> Self {
        if is_unique_violation(&err) {
            tracing::warn!("unique constraint violation: {err}");
            return Self::conflict();
        }
        tracing::error!("database error: {err}");
        Self::internal()
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(_: serde_json::Error) -> Self {
        Self::validation(vec![json!({"msg": "invalid JSON body"})])
    }
}
