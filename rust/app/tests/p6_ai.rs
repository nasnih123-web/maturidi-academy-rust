//! P5/P6 (ADR-193/194) — native fatwa ask, LLM provider, ingestion and
//! the `ai` worker, all against in-process mocks. No network, no real
//! LLM key, no model files: the embedding provider is pinned to `hash`
//! through `ai.embedding_provider` (local_model parity with the Python
//! reference is the separate `embeddings_parity` test / CI job).
//!
//! * Mock Anthropic Messages API (one per process, on its own thread and
//!   runtime, because `ANTHROPIC_MESSAGES_URL` is process-global): the
//!   question text selects the behaviour — plain JSON answer, SSE
//!   stream, SSE stream that breaks mid-body, HTTP 500.
//! * `/api/v1/fatwa/ask` JSON and `?stream=true` SSE: answered /
//!   llm_unavailable / no_sources, the exact `data:` lines (Python
//!   `json.dumps` spacing), the mid-stream `error` event, `[DONE]` last.
//! * Quota: per-minute (`rate_limited`) and per-user daily
//!   (`quota_exceeded`), and the SSE quota break-off (no event at all).
//! * Ingestion: `ingest_knowledge_run` done / failed (+ cleanup) / not
//!   found / bad id; the job registration and its arg handling.
//! * Worker: unknown queue → 2, a queue with no function → 1; with
//!   `REDIS_URL` set (the CI `redis` job) a real enqueue → the Rust
//!   `ai` consumer → run `done`.

use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{Method, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Router,
};
use futures_util::StreamExt;
use maturidi_api_rs::{
    arq_worker, build_router, encrypt_value, init_test_schema,
    jobs::{self, ArqArg},
    jobs_ai::{self, JobSpec},
    llm, AppState, Config, Db, IntoArg,
};
use serde_json::{json, Map, Value};
use std::{
    net::SocketAddr,
    sync::{Mutex, OnceLock},
    time::Duration,
};
use tower::ServiceExt;
use uuid::Uuid;

// ============================ mock Anthropic ============================

/// Every request the mock received: (headers subset, JSON body).
static LLM_REQUESTS: Mutex<Vec<(Value, Value)>> = Mutex::new(Vec::new());
static MOCK_ADDR: OnceLock<SocketAddr> = OnceLock::new();

const ANSWER_PIECES: &[&str] = &["پاسخ ", "آزمایشی", " [1]"];

fn sse_event(name: &str, data: Value) -> String {
    format!("event: {name}\ndata: {data}\n\n")
}

fn anthropic_stream_events() -> Vec<String> {
    let mut v = vec![sse_event(
        "message_start",
        json!({"type": "message_start", "message": {"id": "msg_mock", "role": "assistant",
               "usage": {"input_tokens": 11, "output_tokens": 1}}}),
    )];
    v.push(sse_event(
        "content_block_start",
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
    ));
    for p in ANSWER_PIECES {
        v.push(sse_event(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": p}}),
        ));
    }
    v.push(sse_event("ping", json!({"type": "ping"})));
    v.push(sse_event(
        "content_block_stop",
        json!({"type": "content_block_stop", "index": 0}),
    ));
    v.push(sse_event("message_stop", json!({"type": "message_stop"})));
    v
}

async fn mock_messages(req: Request<Body>) -> Response {
    let headers = req.headers().clone();
    let bytes = axum::body::to_bytes(req.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let h = json!({
        "x-api-key": headers.get("x-api-key").and_then(|v| v.to_str().ok()),
        "anthropic-version": headers.get("anthropic-version").and_then(|v| v.to_str().ok()),
    });
    LLM_REQUESTS.lock().unwrap().push((h, body.clone()));
    let user = body["messages"][0]["content"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let stream = body["stream"] == json!(true);
    if user.contains("MODE_HTTP500") {
        return (StatusCode::INTERNAL_SERVER_ERROR, "upstream exploded").into_response();
    }
    if !stream {
        let text: String = ANSWER_PIECES.concat();
        return axum::Json(json!({
            "id": "msg_mock", "type": "message", "role": "assistant",
            "content": [{"type": "text", "text": text}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 11, "output_tokens": 7},
        }))
        .into_response();
    }
    let events = anthropic_stream_events();
    if user.contains("MODE_MIDERR") {
        // Two complete events (message_start + the first delta), then
        // the body breaks off without its terminating chunk.
        let head: Vec<Result<bytes::Bytes, std::io::Error>> = vec![
            Ok(bytes::Bytes::from(events[0].clone())),
            Ok(bytes::Bytes::from(events[2].clone())),
        ];
        let s = futures_util::stream::iter(head).chain(futures_util::stream::once(async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            Err(std::io::Error::other("mock upstream broke mid-stream"))
        }));
        return Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from_stream(s))
            .unwrap();
    }
    let s = futures_util::stream::iter(
        events
            .into_iter()
            .map(|e| Ok::<_, std::io::Error>(bytes::Bytes::from(e))),
    );
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(s))
        .unwrap()
}

/// Start the mock once per process (its own thread + runtime, so it
/// outlives every test's runtime) and point the provider at it.
fn mock_llm() -> SocketAddr {
    *MOCK_ADDR.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                tx.send(listener.local_addr().unwrap()).unwrap();
                let app = Router::new().route("/v1/messages", post(mock_messages));
                axum::serve(listener, app).await.unwrap();
            });
        });
        let addr = rx.recv().unwrap();
        // SAFETY (edition 2021: set_var is safe): set once, before any
        // provider in this process reads it.
        std::env::set_var(
            "ANTHROPIC_MESSAGES_URL",
            format!("http://{addr}/v1/messages"),
        );
        addr
    })
}

fn llm_requests_matching(marker: &str) -> Vec<(Value, Value)> {
    LLM_REQUESTS
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, b)| {
            b["messages"][0]["content"]
                .as_str()
                .is_some_and(|s| s.contains(marker))
        })
        .cloned()
        .collect()
}

// ============================ env ============================

fn test_config() -> Config {
    Config {
        app_env: "test".to_string(),
        database_url: Some("sqlite://:memory:".to_string()),
        // Never a live Redis unless a test sets it explicitly.
        redis_url: "redis://127.0.0.1:6399/0".to_string(),
        jwt_secret: "test-jwt-secret-p6-ai".to_string(),
        encryption_key: "test-encryption-key-p6-ai".to_string(),
        captcha_enabled: false,
        storage_dir: format!(
            "{}/p6-ai-storage-{}",
            std::env::temp_dir().display(),
            std::process::id()
        ),
        ..Default::default()
    }
}

struct Env {
    state: AppState,
    db: Db,
}

impl Env {
    async fn with(config: Config) -> Self {
        let db = Db::connect("sqlite://:memory:").await.expect("sqlite");
        init_test_schema(&db).await.expect("schema");
        let state = AppState::with_db(config, Some(db.clone()));
        let env = Self { state, db };
        // Pin the deterministic provider (Python: hash only in dev, so a
        // test env must say so explicitly).
        env.setting("ai.embedding_provider", "\"hash\"").await;
        env
    }

    async fn new() -> Self {
        Self::with(test_config()).await
    }

    async fn setting(&self, key: &str, plaintext: &str) {
        let v = encrypt_value(&self.state.config, plaintext);
        self.db
            .execute(
                "INSERT INTO platform_settings (key, value, encryption_key_version, updated_at) \
                 VALUES (?, ?, ?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                &[
                    key.into_arg(),
                    v.into_arg(),
                    self.state.config.encryption_key_version.into_arg(),
                    chrono::Utc::now().into_arg(),
                ],
            )
            .await
            .expect("seed setting");
    }

    async fn with_claude(&self) {
        mock_llm();
        self.setting("ai.claude_api_key", "mock-llm-key-not-a-secret")
            .await;
        self.setting("ai.claude_model", "claude-mock-model").await;
    }

    async fn count(&self, table: &str) -> i64 {
        let row = self
            .db
            .fetch_one(&format!("SELECT COUNT(*) AS n FROM {table}"), &[])
            .await
            .unwrap();
        row.try_get::<i64, _>("n").unwrap()
    }

    /// One approved, fatwa-scoped chunk through the real pipeline.
    async fn seed_chunk(&self) -> Uuid {
        let run_id = self
            .queue_run(
                // >= 20 words (chunk_text_paragraphs min_words).
                json!({"text": "نماز جمعه در مذهب حنفی واجب است. Friday prayer is obligatory. ".repeat(4)}),
            )
            .await;
        let out = jobs_ai::ingest_knowledge_run(&self.state, &run_id.to_string())
            .await
            .expect("ingest");
        assert_eq!(out["ok"], json!(true));
        let ids = out["stats"]["stages"]["index"]["chunk_ids"]
            .as_array()
            .unwrap()
            .clone();
        assert!(!ids.is_empty());
        self.db
            .execute(
                "UPDATE fiqh_knowledge_chunks SET workflow_status = 'approved'",
                &[],
            )
            .await
            .unwrap();
        ids[0].as_str().unwrap().parse().unwrap()
    }

    /// An `ingestion_runs` row shaped exactly like the admin trigger's.
    async fn queue_run(&self, payload: Value) -> Uuid {
        self.queue_run_typed("text", payload).await
    }

    async fn queue_run_typed(&self, source_type: &str, payload: Value) -> Uuid {
        let run_id = Uuid::new_v4();
        let stats = json!({
            "run_config": {
                "payload": payload,
                "topic_category": "salat",
                "madhab_scope": "hanafi",
                "ai_scopes": ["fatwa"],
                "source_citation": {"title": "Test Book", "page": 3},
                "triggered_by": Uuid::new_v4().to_string(),
            },
            "enqueued": false,
        });
        self.db
            .execute(
                "INSERT INTO ingestion_runs (id, source_type, status, stats, started_at, finished_at, created_at) \
                 VALUES (?, ?, 'queued', ?, NULL, NULL, ?)",
                &[
                    run_id.into_arg(),
                    source_type.into_arg(),
                    stats.into_arg(),
                    chrono::Utc::now().into_arg(),
                ],
            )
            .await
            .unwrap();
        run_id
    }

    async fn run_row(&self, run_id: Uuid) -> (String, Value) {
        let row = self
            .db
            .fetch_one(
                "SELECT status, stats FROM ingestion_runs WHERE id = ?",
                &[run_id.into_arg()],
            )
            .await
            .unwrap();
        (
            row.try_get("status").unwrap(),
            row.try_get::<Option<Value>, _>("stats")
                .unwrap()
                .unwrap_or(Value::Null),
        )
    }

    fn router(&self) -> Router {
        build_router(self.state.clone())
    }

    async fn send(&self, req: Request<Body>) -> Response {
        self.router().oneshot(req).await.expect("oneshot")
    }

    async fn call(&self, req: Request<Body>) -> (StatusCode, Value) {
        let res = self.send(req).await;
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("body");
        let v = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).to_string()));
        (status, v)
    }
}

/// `POST /api/v1/fatwa/ask` from a given client IP (the anonymous
/// quota key), optionally authenticated.
fn ask_req(ip: [u8; 4], body: Value, stream: bool, token: Option<&str>) -> Request<Body> {
    let uri = if stream {
        "/api/v1/fatwa/ask?stream=true"
    } else {
        "/api/v1/fatwa/ask"
    };
    let mut b = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("content-type", "application/json")
        .extension(ConnectInfo(SocketAddr::from((ip, 40000))));
    if let Some(t) = token {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    b.body(Body::from(body.to_string())).unwrap()
}

fn err_code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or("<no error code>")
}

fn data_lines(text: &str) -> Vec<String> {
    text.split("\n\n")
        .filter(|s| !s.is_empty())
        .map(|s| s.strip_prefix("data: ").unwrap_or(s).to_string())
        .collect()
}

async fn register_and_login(env: &Env, email: &str) -> String {
    let mk = |uri: &str, body: Value| {
        Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header("content-type", "application/json")
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 9, 9], 40001))))
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let (st, b) = env
        .call(mk(
            "/api/v1/auth/register",
            json!({"full_name": "P6 User", "email": email,
                   "password": "correct-horse-battery", "accept_terms": true}),
        ))
        .await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let (st, b) = env
        .call(mk(
            "/api/v1/auth/login",
            json!({"identifier": email, "password": "correct-horse-battery"}),
        ))
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    b["access_token"].as_str().unwrap().to_string()
}

// ============================ fatwa ask: JSON ============================

#[tokio::test]
async fn ask_json_answered_through_mock_claude() {
    let env = Env::new().await;
    env.with_claude().await;
    let chunk = env.seed_chunk().await;
    let (st, body) = env
        .call(ask_req(
            [10, 6, 0, 1],
            json!({"question": "MODE_JSON_A حکم نماز جمعه چیست؟", "locale": "fa", "top_k": 3}),
            false,
            None,
        ))
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["status"], json!("answered"));
    assert_eq!(body["answer"], json!(ANSWER_PIECES.concat()));
    assert_eq!(body["model"], json!("claude-mock-model"));
    let keys: Vec<&str> = body
        .as_object()
        .unwrap()
        .keys()
        .map(|k| k.as_str())
        .collect();
    assert_eq!(
        keys,
        [
            "session_id",
            "answer",
            "status",
            "citations",
            "ai_label",
            "model"
        ]
    );
    assert_eq!(
        body["ai_label"],
        json!("پاسخ تولیدشده با کمک هوش مصنوعی — مشورت با عالم توصیه می‌شود")
    );
    let cits = body["citations"].as_array().unwrap();
    assert_eq!(cits.len(), 1);
    assert_eq!(cits[0]["chunk_id"], json!(chunk.to_string()));
    assert_eq!(
        cits[0]["source_citation"],
        json!({"title": "Test Book", "page": 3})
    );

    // What reached the provider: headers, model, layered prompt.
    let reqs = llm_requests_matching("MODE_JSON_A");
    assert_eq!(reqs.len(), 1, "one non-stream call");
    let (h, b) = &reqs[0];
    assert_eq!(h["x-api-key"], json!("mock-llm-key-not-a-secret"));
    assert_eq!(h["anthropic-version"], json!(llm::API_VERSION));
    assert_eq!(b["model"], json!("claude-mock-model"));
    assert_eq!(b["max_tokens"], json!(1024));
    assert!(b.get("stream").is_none());
    let system = b["system"].as_str().unwrap();
    assert!(system.contains(llm::SYSTEM_PROMPT));
    assert!(system.contains(llm::SAFETY_PROMPT));
    let user = b["messages"][0]["content"].as_str().unwrap();
    assert!(user.contains("<layer name=\"retrieved_context\">"), "{user}");
    assert!(user.contains("<layer name=\"user_input\">"), "{user}");
    assert!(user.contains("نماز جمعه در مذهب حنفی"), "{user}");

    // Persisted turn: session, two messages, usage with the mock tokens.
    assert_eq!(env.count("fatwa_sessions").await, 1);
    assert_eq!(env.count("fatwa_messages").await, 2);
    let row = env
        .db
        .fetch_one(
            "SELECT model, tokens_in, tokens_out FROM ai_usage_log WHERE endpoint = 'fatwa.ask'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        row.try_get::<String, _>("model").unwrap(),
        "claude-mock-model"
    );
    assert_eq!(row.try_get::<i64, _>("tokens_in").unwrap(), 11);
    assert_eq!(row.try_get::<i64, _>("tokens_out").unwrap(), 7);
}

#[tokio::test]
async fn ask_json_llm_unavailable_and_no_sources() {
    let env = Env::new().await;
    // No sources at all → the IDK answer, LLM never consulted.
    let (st, body) = env
        .call(ask_req(
            [10, 6, 0, 2],
            json!({"question": "anything", "locale": "en"}),
            false,
            None,
        ))
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["status"], json!("no_sources"));
    assert_eq!(
        body["answer"],
        json!("I could not find an answer to this question in the approved knowledge base. Please consult a trusted scholar.")
    );
    assert_eq!(body["citations"], json!([]));
    assert_eq!(body["model"], Value::Null);

    // A source but no Claude key → citations only.
    env.seed_chunk().await;
    let (st, body) = env
        .call(ask_req(
            [10, 6, 0, 2],
            json!({"question": "نماز جمعه", "locale": "ar"}),
            false,
            None,
        ))
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["status"], json!("llm_unavailable"));
    assert_eq!(body["answer"], Value::Null);
    assert_eq!(body["citations"].as_array().unwrap().len(), 1);
    assert_eq!(
        body["ai_label"],
        json!("إجابة مولّدة بمساعدة الذكاء الاصطناعي — يُنصح باستشارة عالم")
    );
}

#[tokio::test]
async fn ask_json_provider_http_error_is_500_and_writes_nothing() {
    let env = Env::new().await;
    env.with_claude().await;
    env.seed_chunk().await;
    let before_usage = env.count("ai_usage_log").await;
    let (st, body) = env
        .call(ask_req(
            [10, 6, 0, 3],
            json!({"question": "MODE_HTTP500 q"}),
            false,
            None,
        ))
        .await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(err_code(&body), "internal_error");
    // Python commits only at the end: nothing of the turn survives.
    assert_eq!(env.count("fatwa_sessions").await, 0);
    assert_eq!(env.count("fatwa_messages").await, 0);
    assert_eq!(env.count("ai_usage_log").await, before_usage);
}

#[tokio::test]
async fn ask_validation_errors() {
    let env = Env::new().await;
    for body in [
        json!({}),
        json!({"question": ""}),
        json!({"question": "x", "locale": "de"}),
        json!({"question": "x", "top_k": 11}),
        json!({"question": "x", "session_id": "not-a-uuid"}),
    ] {
        let (st, b) = env
            .call(ask_req([10, 6, 0, 4], body.clone(), false, None))
            .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body} -> {b}");
    }
}

// ============================ fatwa ask: SSE ============================

#[tokio::test]
async fn ask_sse_answered_streams_tokens_then_final_then_done() {
    let env = Env::new().await;
    env.with_claude().await;
    env.seed_chunk().await;
    let res = env
        .send(ask_req(
            [10, 6, 1, 1],
            json!({"question": "MODE_SSE_OK سؤال", "locale": "fa"}),
            true,
            None,
        ))
        .await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers()["content-type"],
        "text/event-stream; charset=utf-8"
    );
    assert_eq!(res.headers()["cache-control"], "no-cache");
    assert_eq!(res.headers()["x-accel-buffering"], "no");
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("complete SSE body");
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
    let lines = data_lines(&text);
    // token events — Python json.dumps(ensure_ascii=False) spacing.
    for (i, p) in ANSWER_PIECES.iter().enumerate() {
        assert_eq!(
            lines[i],
            format!("{{\"type\": \"token\", \"token\": \"{p}\"}}"),
            "{text}"
        );
    }
    let final_: Value = serde_json::from_str(&lines[ANSWER_PIECES.len()]).unwrap();
    assert_eq!(final_["type"], json!("final"));
    assert_eq!(final_["status"], json!("answered"));
    assert_eq!(final_["answer"], json!(ANSWER_PIECES.concat()));
    assert!(lines[ANSWER_PIECES.len()].starts_with("{\"session_id\": \""));
    assert_eq!(lines.len(), ANSWER_PIECES.len() + 2);
    assert_eq!(lines.last().unwrap(), "[DONE]");
    // Python order: one non-stream generate (persisted), then the stream.
    let reqs = llm_requests_matching("MODE_SSE_OK");
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].1.get("stream").is_none());
    assert_eq!(reqs[1].1["stream"], json!(true));
}

#[tokio::test]
async fn ask_sse_mid_stream_error_emits_error_event_and_done() {
    let env = Env::new().await;
    env.with_claude().await;
    env.seed_chunk().await;
    let res = env
        .send(ask_req(
            [10, 6, 1, 2],
            json!({"question": "MODE_MIDERR q"}),
            true,
            None,
        ))
        .await;
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = tokio::time::timeout(
        Duration::from_secs(30),
        axum::body::to_bytes(res.into_body(), usize::MAX),
    )
    .await
    .expect("stream ends")
    .expect("our SSE body itself completes");
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    let lines = data_lines(&text);
    assert_eq!(
        lines[0],
        format!(
            "{{\"type\": \"token\", \"token\": \"{}\"}}",
            ANSWER_PIECES[0]
        ),
        "{text}"
    );
    let err: Value = serde_json::from_str(&lines[1]).unwrap();
    assert_eq!(err["type"], json!("error"), "{text}");
    let msg = err["error"].as_str().unwrap();
    assert!(msg.starts_with("خطای استریم Claude: "), "{msg}");
    // No final event after an error; [DONE] still last.
    assert!(!text.contains("\"type\": \"final\""), "{text}");
    assert_eq!(lines.len(), 3, "{text}");
    assert_eq!(lines[2], "[DONE]");
    // The persisted answer came from the non-stream call before it.
    assert_eq!(env.count("fatwa_messages").await, 2);
}

#[tokio::test]
async fn ask_sse_graceful_paths_send_only_final() {
    let env = Env::new().await;
    let res = env
        .send(ask_req(
            [10, 6, 1, 3],
            json!({"question": "x", "locale": "en"}),
            true,
            None,
        ))
        .await;
    let text = String::from_utf8(
        axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let lines = data_lines(&text);
    assert_eq!(lines.len(), 2, "{text}");
    let final_: Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(final_["status"], json!("no_sources"));
    assert_eq!(final_["type"], json!("final"));
    assert_eq!(lines[1], "[DONE]");
}

// ============================ quota ============================

#[tokio::test]
async fn quota_per_minute_rate_limited() {
    let env = Env::new().await;
    env.setting("ai.rate_per_minute", "2").await;
    let ip = [10, 6, 2, 1];
    for _ in 0..2 {
        let (st, b) = env
            .call(ask_req(ip, json!({"question": "q"}), false, None))
            .await;
        assert_eq!(st, StatusCode::OK, "{b}");
    }
    let (st, b) = env
        .call(ask_req(ip, json!({"question": "q"}), false, None))
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "{b}");
    assert_eq!(err_code(&b), "rate_limited");
    assert_eq!(b["error"]["details"]["retry_after_s"], json!(60));
    // Another client is not affected.
    let (st, _) = env
        .call(ask_req(
            [10, 6, 2, 2],
            json!({"question": "q"}),
            false,
            None,
        ))
        .await;
    assert_eq!(st, StatusCode::OK);
}

#[tokio::test]
async fn quota_daily_per_user_counts_usage_log() {
    let env = Env::new().await;
    env.setting("ai.daily_quota_per_user", "1").await;
    let token = register_and_login(&env, "p6-quota@example.test").await;
    let (st, b) = env
        .call(ask_req(
            [10, 6, 2, 3],
            json!({"question": "q"}),
            false,
            Some(&token),
        ))
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let (st, b) = env
        .call(ask_req(
            [10, 6, 2, 3],
            json!({"question": "q"}),
            false,
            Some(&token),
        ))
        .await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS, "{b}");
    assert_eq!(err_code(&b), "quota_exceeded");
    assert_eq!(b["error"]["details"]["quota"], json!(1));
}

#[tokio::test]
async fn quota_inside_sse_breaks_the_stream_without_an_event() {
    let env = Env::new().await;
    env.setting("ai.rate_per_minute", "1").await;
    let ip = [10, 6, 2, 4];
    let (st, _) = env
        .call(ask_req(ip, json!({"question": "q"}), false, None))
        .await;
    assert_eq!(st, StatusCode::OK);
    let res = env
        .send(ask_req(ip, json!({"question": "q"}), true, None))
        .await;
    // Starlette starts the response first: 200 + SSE headers …
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers()["content-type"],
        "text/event-stream; charset=utf-8"
    );
    // … then the generator raises: the body aborts, no event, no [DONE].
    let mut body = res.into_body().into_data_stream();
    let mut seen = Vec::new();
    let mut errored = false;
    while let Some(chunk) = body.next().await {
        match chunk {
            Ok(b) => seen.extend_from_slice(&b),
            Err(_) => {
                errored = true;
                break;
            }
        }
    }
    assert!(errored, "the body must abort");
    assert!(seen.is_empty(), "{}", String::from_utf8_lossy(&seen));
}

// ============================ ingestion ============================

#[tokio::test]
async fn ingestion_run_done_with_stages_and_draft_chunks() {
    let env = Env::new().await;
    let para = "پاراگراف آزمایشی درباره طهارت و وضو. ".repeat(30);
    let run_id = env
        .queue_run(json!({"text": format!("{para}\r\n\r\n\r\n{para}"),
                          "source_id": "book-7", "source_version": "v2"}))
        .await;
    let out = jobs_ai::ingest_knowledge_run(&env.state, &run_id.to_string())
        .await
        .expect("job ok");
    assert_eq!(out["ok"], json!(true));
    let (status, stats) = env.run_row(run_id).await;
    assert_eq!(status, "done");
    assert_eq!(stats, out["stats"]);
    let stages = stats["stages"].as_object().unwrap();
    let names: Vec<&str> = stages.keys().map(|k| k.as_str()).collect();
    assert_eq!(
        names,
        [
            "extract",
            "normalize",
            "provenance",
            "chunk",
            "embed",
            "index"
        ]
    );
    assert_eq!(
        stages["provenance"],
        json!({"type": "text", "id": "book-7", "version": "v2"})
    );
    assert_eq!(stages["embed"]["provider"], json!("hash"));
    assert_eq!(stages["embed"]["model"], json!("hash-trigram-v1"));
    let n = stages["chunk"]["count"].as_i64().unwrap();
    assert!(n >= 1);
    assert_eq!(stages["embed"]["count"], json!(n));
    assert_eq!(
        stages["index"]["chunk_ids"].as_array().unwrap().len() as i64,
        n
    );
    let rows = env
        .db
        .fetch_all(
            "SELECT workflow_status, embedding_provider, embedding_projection, topic_category, \
             madhab_scope, ai_scopes, source_type FROM fiqh_knowledge_chunks",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(rows.len() as i64, n);
    for r in &rows {
        assert_eq!(r.try_get::<String, _>("workflow_status").unwrap(), "draft");
        assert_eq!(
            r.try_get::<String, _>("embedding_provider").unwrap(),
            "hash"
        );
        assert_eq!(
            r.try_get::<String, _>("embedding_projection").unwrap(),
            "folding-v1"
        );
        assert_eq!(r.try_get::<String, _>("topic_category").unwrap(), "salat");
        assert_eq!(r.try_get::<String, _>("madhab_scope").unwrap(), "hanafi");
        assert_eq!(r.try_get::<String, _>("source_type").unwrap(), "ingested");
        assert_eq!(
            r.try_get::<Option<Value>, _>("ai_scopes").unwrap(),
            Some(json!(["fatwa"]))
        );
    }
}

#[tokio::test]
async fn ingestion_failure_marks_failed_and_cleans_up() {
    let env = Env::new().await;
    // Empty text → ValueError in extract.
    let run_id = env.queue_run(json!({"text": "   "})).await;
    let err = jobs_ai::ingest_knowledge_run(&env.state, &run_id.to_string())
        .await
        .expect_err("must fail");
    assert_eq!(err.to_string(), "ValueError: payload.text خالی است");
    let (status, stats) = env.run_row(run_id).await;
    assert_eq!(status, "failed");
    assert_eq!(stats["error"], json!("ValueError: payload.text خالی است"));
    assert_eq!(stats["stages"], json!({}));

    // Path traversal on a file source.
    let run_id = env
        .queue_run_typed("file", json!({"file_path": "../../etc/passwd"}))
        .await;
    let err = jobs_ai::ingest_knowledge_run(&env.state, &run_id.to_string())
        .await
        .expect_err("must fail");
    assert_eq!(err.kind, "ValueError");
    assert_eq!(env.run_row(run_id).await.0, "failed");

    // Embedding failure after chunking (external_api without an
    // endpoint) → the run fails and no chunk of it survives.
    env.setting("ai.embedding_provider", "\"external_api\"")
        .await;
    // (>= 20 words, so chunking yields a chunk and embed really runs)
    let run_id = env
        .queue_run(json!({"text": "some text to embed with a missing endpoint ".repeat(5)}))
        .await;
    let err = jobs_ai::ingest_knowledge_run(&env.state, &run_id.to_string())
        .await
        .expect_err("must fail");
    let (status, stats) = env.run_row(run_id).await;
    assert_eq!(status, "failed");
    assert_eq!(stats["error"], json!(err.to_string()));
    assert_eq!(env.count("fiqh_knowledge_chunks").await, 0);
}

#[tokio::test]
async fn ingestion_missing_run_and_bad_id() {
    let env = Env::new().await;
    let out = jobs_ai::ingest_knowledge_run(&env.state, &Uuid::new_v4().to_string())
        .await
        .unwrap();
    assert_eq!(out, json!({"ok": false, "error": "run not found"}));
    let err = jobs_ai::ingest_knowledge_run(&env.state, "nope")
        .await
        .unwrap_err();
    assert_eq!(err.kind, "ValueError");
}

#[tokio::test]
async fn ai_job_registration_and_arguments() {
    let mut specs: Vec<JobSpec> = Vec::new();
    jobs_ai::register(&mut specs);
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].queue, "ai");
    assert_eq!(specs[0].name, "ingest_knowledge_run");

    let env = Env::new().await;
    let run_id = env.queue_run(json!({"text": "positional"})).await;
    let out = (specs[0].run)(
        env.state.clone(),
        vec![json!(run_id.to_string())],
        Map::new(),
    )
    .await
    .unwrap();
    assert_eq!(out["ok"], json!(true));

    let run_id = env.queue_run(json!({"text": "keyword"})).await;
    let mut kw = Map::new();
    kw.insert("run_id".into(), json!(run_id.to_string()));
    let out = (specs[0].run)(env.state.clone(), vec![], kw).await.unwrap();
    assert_eq!(out["ok"], json!(true));

    let err = (specs[0].run)(env.state.clone(), vec![], Map::new())
        .await
        .unwrap_err();
    assert_eq!(err.kind, "TypeError");
}

// ============================ worker ============================

#[tokio::test]
async fn worker_unknown_queue_and_queue_without_functions() {
    let env = Env::new().await;
    assert_eq!(arq_worker::run(env.state.clone(), "nope").await, 2);
    // arq refuses a worker with nothing registered: media has no Rust job.
    assert_eq!(arq_worker::run(env.state.clone(), "media").await, 1);
}

/// Real Redis (the CI `redis` job sets REDIS_URL): the API-side enqueue
/// → the Rust `ai` consumer → the run reaches `done`. Skipped (passes
/// trivially) without REDIS_URL.
#[tokio::test]
async fn worker_ai_consumes_an_enqueued_ingestion_redis() {
    let Ok(url) = std::env::var("REDIS_URL") else {
        eprintln!("REDIS_URL unset: skipping the live worker test");
        return;
    };
    let mut config = test_config();
    config.redis_url = url;
    config.job_bridge = "arq".to_string();
    let env = Env::with(config).await;
    let run_id = env
        .queue_run(json!({"text": "متن آزمایشی برای کارگر صف هوش مصنوعی. ".repeat(20)}))
        .await;
    let job = jobs::enqueue(
        &env.state,
        "ai",
        "ingest_knowledge_run",
        &[ArqArg::Str(run_id.to_string())],
        &[],
    )
    .await;
    assert!(job.is_some(), "enqueue on a live Redis");
    // Worker and poller on the same task (the consumer future runs
    // until a signal; dropping it at the end of select! stops it).
    let poll = async {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let (status, _) = env.run_row(run_id).await;
            if status == "done" || status == "failed" || std::time::Instant::now() > deadline {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    let status = tokio::select! {
        code = arq_worker::run(env.state.clone(), "ai") => panic!("worker exited early: {code}"),
        s = poll => s,
    };
    assert_eq!(status, "done");
    assert!(env.count("fiqh_knowledge_chunks").await >= 1);
}
