//! `POST /api/v1/fatwa/ask` (+ `?stream=true` SSE) — native port of
//! `fatwa/router.py::ask` / `_ask_sse` and `fatwa/service.py::ask`
//! (P6, ADR-194). Until this port the route was a sidecar forward
//! (ADR-134); it no longer leaves the Rust binary.
//!
//! Flow (Python order): quota (`fatwa.ask`, per user or per client IP)
//! → session (existing id, else a new one) + the user message +
//! `fatwa.asked` → retrieval (`top_k`, scope `fatwa`) → one of
//! `no_sources` (IDK answer), `llm_unavailable` (no Claude key:
//! citations only) or `answered` (Claude `generate`) → the assistant
//! message, the `ai_usage_log` row and `fatwa.answered`.
//!
//! Python writes inside one session and commits only at the end, so a
//! failure before that (retrieval or LLM error → 500) leaves nothing
//! behind; Rust gets the same effect by deferring every write until the
//! outcome is known.
//!
//! SSE (`stream=true`), byte-for-byte Python's `_ask_sse`:
//! - the response is `200 text/event-stream; charset=utf-8` with
//!   `Cache-Control: no-cache` and `X-Accel-Buffering: no` BEFORE any
//!   work runs (Starlette starts the response, then runs the
//!   generator) — so a quota 429 (or any other error) inside
//!   `service.ask` is not an error envelope: the stream breaks off with
//!   no event at all, exactly like uvicorn aborting the response;
//! - `answered`: `service.ask` has already called Claude once (the
//!   persisted answer); the stream then calls Claude AGAIN with
//!   streaming and emits one `{"type": "token", "token": …}` event per
//!   text delta, then the final `AskOut` + `"type": "final"`;
//! - a provider error mid-stream emits `{"type": "error", "error": …}`
//!   and no final event;
//! - `no_sources` / `llm_unavailable`: only the final event;
//! - always `data: [DONE]` last.
//!
//! Data lines are `json.dumps(..., ensure_ascii=False)` — Python's
//! default `", "` / `": "` separators, Python float repr, non-ASCII
//! verbatim ([`py_json_dumps`]).

use std::net::SocketAddr;

use axum::{
    body::Body,
    extract::{ConnectInfo, State},
    http::{HeaderMap, HeaderValue, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json,
};
use futures_util::StreamExt;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{
    audit::emit_event,
    authn::{authenticate, client_ip, AuthCtx},
    db::{utc_now, IntoArg},
    embeddings::{chunk_to_citation, search_chunks},
    errors::{ApiError, ApiResult},
    llm::{self, ClaudeProvider, ContextChunk, PromptLayers},
    routes_fatwa::check_quota,
    settings::get_typed_setting,
    validate::{as_bool, as_int, parse_body, parse_query},
    AppState,
};

pub const IDK_FA: &str =
    "در پایگاه دانش تأییدشده پاسخی برای این پرسش نیافتم. لطفاً با یک عالم مورداعتماد مشورت کنید.";
pub const IDK_AR: &str =
    "لم أجد إجابة لهذا السؤال في قاعدة المعرفة المعتمدة. يرجى استشارة عالم تثق به.";
pub const IDK_EN: &str = "I could not find an answer to this question in the approved knowledge base. Please consult a trusted scholar.";

pub const AI_LABEL_FA: &str = "پاسخ تولیدشده با کمک هوش مصنوعی — مشورت با عالم توصیه می‌شود";
pub const AI_LABEL_AR: &str = "إجابة مولّدة بمساعدة الذكاء الاصطناعي — يُنصح باستشارة عالم";
pub const AI_LABEL_EN: &str = "AI-assisted answer — consulting a scholar is recommended";

fn idk(locale: &str) -> &'static str {
    match locale {
        "ar" => IDK_AR,
        "en" => IDK_EN,
        _ => IDK_FA,
    }
}

fn ai_label(locale: &str) -> &'static str {
    match locale {
        "ar" => AI_LABEL_AR,
        "en" => AI_LABEL_EN,
        _ => AI_LABEL_FA,
    }
}

/// `AskIn`.
#[derive(Debug, Clone)]
pub struct AskIn {
    pub question: String,
    pub session_id: Option<Uuid>,
    pub locale: String,
    pub top_k: i64,
}

fn verr(field: &str, msg: &str) -> ApiError {
    ApiError::validation(vec![json!({ "field": field, "msg": msg })])
}

/// Validate the body like Pydantic's `AskIn`: `question` str 1..4000
/// chars (not trimmed), `session_id` UUID or null, `locale` one of
/// fa/ar/en (default fa; null rejected), `top_k` int 1..10 (default 5;
/// lax int coercion; null rejected).
pub fn parse_ask_in(bytes: &[u8]) -> Result<AskIn, ApiError> {
    let body = parse_body(bytes)?;
    let question = match body.get("question") {
        Some(Value::String(s)) => {
            let n = s.chars().count();
            if !(1..=4000).contains(&n) {
                return Err(verr("question", "length out of range"));
            }
            s.clone()
        }
        Some(Value::Null) | None => return Err(verr("question", "field is required")),
        Some(_) => return Err(verr("question", "must be a string")),
    };
    let session_id = match body.get("session_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(
            s.parse::<Uuid>()
                .map_err(|_| verr("session_id", "must be a UUID"))?,
        ),
        Some(_) => return Err(verr("session_id", "must be a UUID")),
    };
    let locale = match body.get("locale") {
        None => "fa".to_string(),
        Some(Value::String(s)) if matches!(s.as_str(), "fa" | "ar" | "en") => s.clone(),
        Some(_) => return Err(verr("locale", "must be one of fa, ar, en")),
    };
    let top_k = match body.get("top_k") {
        None => 5,
        Some(v) => match as_int(v) {
            Some(n) if (1..=10).contains(&n) => n,
            _ => return Err(verr("top_k", "out of range")),
        },
    };
    Ok(AskIn {
        question,
        session_id,
        locale,
        top_k,
    })
}

/// What `service.ask` returns (the dict both paths share).
pub struct AskResult {
    pub session_id: Uuid,
    pub answer: Option<String>,
    pub status: &'static str,
    pub citations: Vec<Value>,
    pub locale: String,
    pub model: Option<String>,
    /// Present only for `answered` (the SSE path streams again).
    pub provider: Option<(ClaudeProvider, PromptLayers)>,
}

impl AskResult {
    /// `_ask_out(result)` → `AskOut.model_dump(mode="json")` key order.
    pub fn ask_out(&self) -> Result<Value, ApiError> {
        // CitationOut.source_citation is `dict | None`: anything else
        // fails Pydantic validation → 500 (after the commit, as in
        // Python).
        for c in &self.citations {
            if let Some(sc) = c.get("source_citation") {
                if !(sc.is_null() || sc.is_object()) {
                    tracing::error!("fatwa ask: citation source_citation is not a dict");
                    return Err(ApiError::internal());
                }
            }
        }
        Ok(json!({
            "session_id": self.session_id.to_string(),
            "answer": self.answer,
            "status": self.status,
            "citations": self.citations,
            "ai_label": ai_label(&self.locale),
            "model": self.model,
        }))
    }
}

/// `stream_timeout_s(db)`: float(int(ai.stream_timeout_s), default 60).
async fn stream_timeout_s(state: &AppState) -> f64 {
    let Ok(db) = state.db_or_500() else {
        return 60.0;
    };
    let Ok(v) = get_typed_setting(db, &state.config, "ai.stream_timeout_s", json!(60)).await else {
        return 60.0;
    };
    let n = match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    n.unwrap_or(60) as f64
}

async fn insert_message(
    db: &crate::db::Db,
    session_id: Uuid,
    role: &str,
    content: Option<&str>,
    citations: Option<Value>,
    status: Option<&str>,
) -> Result<(), ApiError> {
    db.execute(
        "INSERT INTO fatwa_messages (id, session_id, role, content, citations, status, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
        &[
            Uuid::new_v4().into_arg(),
            session_id.into_arg(),
            role.into_arg(),
            content.map(str::to_string).into_arg(),
            citations.into_arg(),
            status.map(str::to_string).into_arg(),
            utc_now().into_arg(),
        ],
    )
    .await?;
    Ok(())
}

async fn log_usage_tokens(
    db: &crate::db::Db,
    user_id: Option<Uuid>,
    model: &str,
    tokens_in: i64,
    tokens_out: i64,
) -> Result<(), ApiError> {
    db.execute(
        "INSERT INTO ai_usage_log (id, user_id, endpoint, model, tokens_in, tokens_out, cost_estimate, created_at) \
         VALUES (?, ?, 'fatwa.ask', ?, ?, ?, 0.0, ?)",
        &[
            Uuid::new_v4().into_arg(),
            user_id.into_arg(),
            model.into_arg(),
            tokens_in.into_arg(),
            tokens_out.into_arg(),
            utc_now().into_arg(),
        ],
    )
    .await?;
    Ok(())
}

/// `service.ask` — one turn.
pub async fn ask_service(
    state: &AppState,
    input: &AskIn,
    user: Option<&AuthCtx>,
    ip: Option<String>,
) -> Result<AskResult, ApiError> {
    check_quota(state, "fatwa.ask", user, ip).await?;
    let db = state.db_or_500()?;
    let user_id = user.map(|c| c.user.id);

    // `_get_or_create_session`: an existing id is reused as-is (no
    // ownership check, as in Python); otherwise a new session.
    let existing = match input.session_id {
        Some(sid) => db
            .fetch_optional(
                "SELECT id FROM fatwa_sessions WHERE id = ?",
                &[sid.into_arg()],
            )
            .await?
            .map(|_| sid),
        None => None,
    };
    let session_id = existing.unwrap_or_else(Uuid::new_v4);
    let new_session = existing.is_none();

    let chunks = search_chunks(state, &input.question, input.top_k, "fatwa", None, None).await?;
    let citations: Vec<Value> = chunks.iter().map(chunk_to_citation).collect();

    // Decide the outcome before writing anything (see module docs).
    enum Outcome {
        NoSources,
        Unavailable,
        Answered(Box<(llm::LlmResult, ClaudeProvider, PromptLayers)>),
    }
    let outcome = if chunks.is_empty() {
        Outcome::NoSources
    } else {
        match llm::resolve_provider(state).await? {
            None => Outcome::Unavailable,
            Some(provider) => {
                let ctx: Vec<ContextChunk<'_>> = chunks
                    .iter()
                    .map(|c| ContextChunk {
                        chunk_text: &c.chunk_text,
                        topic_category: c.topic_category.as_deref(),
                        source_citation: c.source_citation.as_ref(),
                    })
                    .collect();
                let layers = PromptLayers {
                    system: llm::SYSTEM_PROMPT.to_string(),
                    safety: llm::SAFETY_PROMPT.to_string(),
                    context: llm::build_context_block(&ctx, &input.locale),
                    user_input: input.question.clone(),
                };
                let timeout = stream_timeout_s(state).await;
                let result = provider
                    .generate(&layers, timeout, 1024)
                    .await
                    .map_err(|e| {
                        tracing::error!("fatwa ask: {e}");
                        ApiError::internal()
                    })?;
                Outcome::Answered(Box::new((result, provider, layers)))
            }
        }
    };

    // --- writes (Python: flushes, then one commit) ---
    if new_session {
        db.execute(
            "INSERT INTO fatwa_sessions (id, user_id, locale, created_at) VALUES (?, ?, ?, ?)",
            &[
                session_id.into_arg(),
                user_id.into_arg(),
                input.locale.clone().into_arg(),
                utc_now().into_arg(),
            ],
        )
        .await?;
    }
    insert_message(db, session_id, "user", Some(&input.question), None, None).await?;
    emit_event(
        db,
        "fatwa_session",
        &session_id.to_string(),
        "fatwa.asked",
        json!({"locale": input.locale, "question_chars": input.question.chars().count()}),
    )
    .await?;

    match outcome {
        Outcome::NoSources => {
            let answer = idk(&input.locale);
            insert_message(
                db,
                session_id,
                "assistant",
                Some(answer),
                Some(json!([])),
                Some("no_sources"),
            )
            .await?;
            log_usage_tokens(db, user_id, "none", 0, 0).await?;
            emit_event(
                db,
                "fatwa_session",
                &session_id.to_string(),
                "fatwa.answered",
                json!({"status": "no_sources", "citations": 0}),
            )
            .await?;
            Ok(AskResult {
                session_id,
                answer: Some(answer.to_string()),
                status: "no_sources",
                citations: vec![],
                locale: input.locale.clone(),
                model: None,
                provider: None,
            })
        }
        Outcome::Unavailable => {
            insert_message(
                db,
                session_id,
                "assistant",
                None,
                Some(Value::Array(citations.clone())),
                Some("llm_unavailable"),
            )
            .await?;
            log_usage_tokens(db, user_id, "none", 0, 0).await?;
            emit_event(
                db,
                "fatwa_session",
                &session_id.to_string(),
                "fatwa.answered",
                json!({"status": "llm_unavailable", "citations": citations.len()}),
            )
            .await?;
            Ok(AskResult {
                session_id,
                answer: None,
                status: "llm_unavailable",
                citations,
                locale: input.locale.clone(),
                model: None,
                provider: None,
            })
        }
        Outcome::Answered(boxed) => {
            let (result, provider, layers) = *boxed;
            insert_message(
                db,
                session_id,
                "assistant",
                Some(&result.text),
                Some(Value::Array(citations.clone())),
                Some("answered"),
            )
            .await?;
            log_usage_tokens(
                db,
                user_id,
                &result.model,
                result.tokens_in,
                result.tokens_out,
            )
            .await?;
            emit_event(
                db,
                "fatwa_session",
                &session_id.to_string(),
                "fatwa.answered",
                json!({"status": "answered", "citations": citations.len(), "model": result.model}),
            )
            .await?;
            Ok(AskResult {
                session_id,
                answer: Some(result.text),
                status: "answered",
                citations,
                locale: input.locale.clone(),
                model: Some(result.model),
                provider: Some((provider, layers)),
            })
        }
    }
}

// ---------------------------------------------------------------------------
// json.dumps(..., ensure_ascii=False)
// ---------------------------------------------------------------------------

fn py_json_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn py_json_into(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else {
                let f = n.as_f64().unwrap_or(0.0);
                out.push_str(&llm::py_float_repr(f));
            }
        }
        Value::String(s) => py_json_str(s, out),
        Value::Array(a) => {
            out.push('[');
            for (i, item) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                py_json_into(item, out);
            }
            out.push(']');
        }
        Value::Object(o) => {
            out.push('{');
            for (i, (k, item)) in o.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                py_json_str(k, out);
                out.push_str(": ");
                py_json_into(item, out);
            }
            out.push('}');
        }
    }
}

/// `json.dumps(value, ensure_ascii=False)`.
pub fn py_json_dumps(v: &Value) -> String {
    let mut out = String::new();
    py_json_into(v, &mut out);
    out
}

fn sse_line(v: &Value) -> bytes::Bytes {
    bytes::Bytes::from(format!("data: {}\n\n", py_json_dumps(v)))
}

fn final_event(result: &AskResult) -> Result<Value, ApiError> {
    let mut final_ = result.ask_out()?;
    if let Some(o) = final_.as_object_mut() {
        o.insert("type".into(), json!("final"));
    }
    Ok(final_)
}

/// An error that aborts the SSE body (hyper then drops the connection
/// without the terminating chunk — what a client of uvicorn sees when
/// the generator raises after the response started).
#[derive(Debug)]
struct Aborted;
impl std::fmt::Display for Aborted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("fatwa ask stream aborted")
    }
}
impl std::error::Error for Aborted {}

type Chunk = Result<bytes::Bytes, Aborted>;

fn ask_sse(state: AppState, input: AskIn, user: Option<AuthCtx>, ip: Option<String>) -> Response {
    let body = futures_util::stream::once(async move {
        let result = match ask_service(&state, &input, user.as_ref(), ip).await {
            Ok(r) => r,
            Err(err) => {
                tracing::warn!(
                    "fatwa ask (SSE): service failed after the response started: {err:?}"
                );
                return futures_util::stream::iter(vec![Err::<bytes::Bytes, Aborted>(Aborted)])
                    .boxed();
            }
        };
        match &result.provider {
            Some((provider, layers)) => {
                // `provider.generate_stream(layers)` — default 60 s timeout
                // (the router passes none).
                let pieces = provider.generate_stream(layers, 60.0, 1024);
                let tail = futures_util::stream::unfold(
                    (pieces, Some(result), true, false),
                    |(mut pieces, result, mut ok, finished)| async move {
                        if finished {
                            return None;
                        }
                        let result = result?;
                        if ok {
                            match pieces.next().await {
                                Some(Ok(piece)) => {
                                    let line = sse_line(&json!({"type": "token", "token": piece}));
                                    return Some((
                                        vec![Ok(line)],
                                        (pieces, Some(result), true, false),
                                    ));
                                }
                                Some(Err(e)) => {
                                    ok = false;
                                    let line = sse_line(&json!({"type": "error", "error": e.0}));
                                    return Some((
                                        vec![
                                            Ok(line),
                                            Ok(bytes::Bytes::from_static(b"data: [DONE]\n\n")),
                                        ],
                                        (pieces, Some(result), ok, true),
                                    ));
                                }
                                None => {}
                            }
                        }
                        let mut out: Vec<Chunk> = Vec::new();
                        if ok {
                            match final_event(&result) {
                                Ok(v) => out.push(Ok(sse_line(&v))),
                                Err(_) => {
                                    out.push(Err(Aborted));
                                    return Some((out, (pieces, Some(result), false, true)));
                                }
                            }
                        }
                        out.push(Ok(bytes::Bytes::from_static(b"data: [DONE]\n\n")));
                        Some((out, (pieces, Some(result), ok, true)))
                    },
                )
                .flat_map(futures_util::stream::iter);
                tail.boxed()
            }
            None => {
                // Graceful path: the whole payload at once.
                let mut out: Vec<Chunk> = Vec::new();
                match final_event(&result) {
                    Ok(v) => {
                        out.push(Ok(sse_line(&v)));
                        out.push(Ok(bytes::Bytes::from_static(b"data: [DONE]\n\n")));
                    }
                    Err(_) => out.push(Err(Aborted)),
                }
                futures_util::stream::iter(out).boxed()
            }
        }
    })
    .flatten();
    let mut resp = Response::new(Body::from_stream(body));
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(
        "content-type",
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    h.insert("cache-control", HeaderValue::from_static("no-cache"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp
}

/// `POST /api/v1/fatwa/ask` — public; optional auth (any auth failure
/// → guest).
pub async fn ask(
    State(state): State<AppState>,
    headers: HeaderMap,
    peer: ConnectInfo<SocketAddr>,
    uri: Uri,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let params = parse_query(&uri);
    let stream = match params.get("stream") {
        None => false,
        Some(raw) => as_bool(&Value::String(raw.clone()))
            .ok_or_else(|| verr("stream", "must be a boolean"))?,
    };
    let input = parse_ask_in(&body)?;
    let user = authenticate(&state, &headers, "/api/v1/fatwa/ask")
        .await
        .ok();
    let ip = client_ip(&headers, Some(peer.0), &state.config.trusted_proxies);
    if stream {
        return Ok(ask_sse(state, input, user, ip));
    }
    let result = ask_service(&state, &input, user.as_ref(), ip).await?;
    Ok(Json(result.ask_out()?).into_response())
}
