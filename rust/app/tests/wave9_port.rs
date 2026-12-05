//! Original-repo sync tests (PRs #195 / #196 / #197 / #205, ADR-180..173).
//!
//! * Children section (PR #205, ADR-182): every one of the 15 routes —
//!   video links (link, list, reorder, unlink), CRM questions (create,
//!   list, patch, soft delete), the public quiz (auto + CRM), quiz
//!   submit stars, listen progress, progress list, dashboard, and the
//!   offline-pack manifests (validation paths only: the per-surah pack
//!   fetches live timing from the network, which a test never does).
//! * Library permanent delete (PR #196, ADR-180): 409 `item_not_archived`
//!   on a published item, then archive → purge succeeds and the row is
//!   gone.
//! * `?editions=` on `GET /quran/surah/{n}` (PR #197, ADR-184).
//! * Hifz dashboard `today_counts` / `juz_progress` and settings
//!   `green_threshold` / `amber_threshold` (PR #195 / #197).
//! * Dispute (PR #197, ADR-181): no sidecar → native flag + calibration;
//!   a mock sidecar → forwarded and relayed, no native write.
//! * Hifz live stream relay (ADR-183): a mock WebSocket sidecar proves
//!   frames and close codes travel both ways; a 503 when the sidecar
//!   is down.
//! * `wave9_port_pg_smoke`: the same flows against Postgres (gated on
//!   `WAVE2_PG_URL`, run sequentially in CI).
//!
//! Every sidecar here is an in-process mock on `127.0.0.1:0`; no real
//! network call is made. No Redis: the config points at dead port 6399.

use axum::{
    body::Body,
    extract::{
        ws::{CloseFrame, Message as AxMessage, WebSocketUpgrade},
        ConnectInfo, Path as AxPath, RawQuery,
    },
    http::{Method, Request, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use maturidi_api_rs::{build_router, init_test_schema, AppState, Config, Db, IntoArg, TEST_SCHEMA};
use serde_json::{json, Value};
use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as TgMessage;
use tower::ServiceExt;
use uuid::Uuid;

fn test_config() -> Config {
    Config {
        app_env: "test".to_string(),
        redis_url: "redis://127.0.0.1:6399/0".to_string(),
        jwt_secret: "wave9-port-test-jwt-secret-long-enough".to_string(),
        captcha_enabled: false,
        storage_dir: format!(
            "{}/wave9-port-storage-{}",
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
    async fn sqlite() -> Self {
        Self::sqlite_with(test_config()).await
    }

    async fn sqlite_with(config: Config) -> Self {
        let db = Db::connect("sqlite://:memory:")
            .await
            .expect("sqlite connect");
        init_test_schema(&db).await.expect("test schema");
        seed_embedding_provider_hash(&db).await;
        let state = AppState::with_db(config, Some(db.clone()));
        Self { state, db }
    }

    fn router(&self) -> Router {
        build_router(self.state.clone())
    }

    async fn call(&self, req: Request<Body>) -> (StatusCode, Value) {
        let res = self.router().oneshot(req).await.expect("oneshot");
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("read body");
        let value: Value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).to_string()));
        (status, value)
    }
}

fn req(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 43111))));
    match body {
        Some(v) => builder
            .body(Body::from(serde_json::to_string(&v).unwrap()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    }
}

fn authed(mut request: Request<Body>, token: &str) -> Request<Body> {
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    request
}

fn err_code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or("<no error code>")
}

fn as_uuid(s: &str) -> Uuid {
    Uuid::parse_str(s).expect("valid uuid")
}

/// Register then log in. Returns (user_id, access token).
async fn register_user(env: &Env, email: &str) -> (String, String) {
    let (status, body) = env
        .call(req(
            Method::POST,
            "/api/v1/auth/register",
            Some(json!({
                "full_name": "Test User",
                "email": email,
                "password": "correct-horse-battery",
                "accept_terms": true,
            })),
        ))
        .await;
    assert_eq!(status, StatusCode::CREATED, "register {email}: {body}");
    let user_id = body["id"].as_str().expect("register id").to_string();
    let (status, body) = env
        .call(req(
            Method::POST,
            "/api/v1/auth/login",
            Some(json!({"identifier": email, "password": "correct-horse-battery"})),
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "login {email}: {body}");
    (user_id, body["access_token"].as_str().unwrap().to_string())
}

/// Grant permission keys through one fresh non-privileged role.
async fn grant(env: &Env, user_id: &str, keys: &[&str]) {
    let now = Utc::now();
    let role_id = Uuid::new_v4();
    env.db
        .execute(
            "INSERT INTO roles (id, name, created_at) VALUES (?, ?, ?)",
            &[
                role_id.into_arg(),
                format!("editor-{role_id}").into_arg(),
                now.into_arg(),
            ],
        )
        .await
        .unwrap();
    for key in keys {
        let existing = env
            .db
            .fetch_optional(
                "SELECT id FROM permissions WHERE key = ?",
                &[(*key).into_arg()],
            )
            .await
            .unwrap();
        let perm_id: Uuid = match existing {
            Some(r) => r.try_get("id").unwrap(),
            None => {
                let id = Uuid::new_v4();
                env.db
                    .execute(
                        "INSERT INTO permissions (id, key) VALUES (?, ?)",
                        &[id.into_arg(), (*key).into_arg()],
                    )
                    .await
                    .unwrap();
                id
            }
        };
        env.db
            .execute(
                "INSERT INTO role_permissions (role_id, permission_id) VALUES (?, ?)",
                &[role_id.into_arg(), perm_id.into_arg()],
            )
            .await
            .unwrap();
    }
    env.db
        .execute(
            "INSERT INTO user_roles (user_id, role_id, created_at) VALUES (?, ?, ?)",
            &[
                as_uuid(user_id).into_arg(),
                role_id.into_arg(),
                chrono::Utc::now().into_arg(),
            ],
        )
        .await
        .unwrap();
}

/// Insert a library item directly (status / kind / visibility given).
async fn insert_item(env: &Env, kind: &str, status: &str, external_url: Option<&str>) -> Uuid {
    let id = Uuid::new_v4();
    let now = Utc::now();
    let published_at = if status == "published" {
        Some(now)
    } else {
        None
    };
    env.db
        .execute(
            "INSERT INTO library_items (id, title, workflow_status, visibility, kind, \
             external_url, topic_tags, published_at, created_at, updated_at) \
             VALUES (?, ?, ?, 'public', ?, ?, ?, ?, ?, ?)",
            &[
                id.into_arg(),
                json!({"fa": "ویدیو", "ar": "فيديو", "en": "Video"}).into_arg(),
                status.into_arg(),
                kind.into_arg(),
                external_url.map(|s| s.to_string()).into_arg(),
                json!([]).into_arg(),
                published_at.into_arg(),
                now.into_arg(),
                now.into_arg(),
            ],
        )
        .await
        .unwrap();
    id
}

async fn serve(router: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let addr = listener.local_addr().expect("server addr");
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("serve");
    });
    addr
}

async fn create_attempt(env: &Env, token: &str) -> String {
    let (status, body) = env
        .call(authed(
            req(
                Method::POST,
                "/api/v1/quran/hifz/attempts",
                Some(json!({"surah": 1, "start_ayah": 1, "end_ayah": 7})),
            ),
            token,
        ))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().unwrap().to_string()
}

/// Insert one word score on an attempt (surah 1).
async fn insert_score(
    env: &Env,
    attempt_id: &str,
    ayah: i32,
    word_index: i32,
    status: &str,
    disputed: bool,
) -> Uuid {
    let id = Uuid::new_v4();
    env.db
        .execute(
            "INSERT INTO hifz_word_scores (id, attempt_id, surah, ayah, word_index, \
             expected_text, status, prob, disputed, created_at) \
             VALUES (?, ?, 1, ?, ?, 'كلمة', ?, 0.5, ?, ?)",
            &[
                id.into_arg(),
                as_uuid(attempt_id).into_arg(),
                ayah.into_arg(),
                word_index.into_arg(),
                status.into_arg(),
                disputed.into_arg(),
                Utc::now().into_arg(),
            ],
        )
        .await
        .unwrap();
    id
}

// ============================ children section ============================

async fn children_flow(env: &Env, tag: &str) {
    let (admin_id, admin) = register_user(env, &format!("kids-admin-{tag}@example.com")).await;
    let (_kid_id, kid) = register_user(env, &format!("kid-{tag}@example.com")).await;

    // CRM routes need platform.settings.
    let (status, body) = env
        .call(authed(
            req(Method::GET, "/api/v1/admin/quran/children/questions", None),
            &admin,
        ))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    grant(env, &admin_id, &["platform.settings"]).await;

    // --- video links ---
    let v1 = insert_item(
        env,
        "video",
        "published",
        Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
    )
    .await;
    let v2 = insert_item(env, "video", "published", Some("https://example.com/v.mp4")).await;
    let not_video = insert_item(env, "book", "published", None).await;
    for (item, pos) in [(v1, 0), (v2, 1)] {
        let (status, body) = env
            .call(authed(
                req(
                    Method::POST,
                    "/api/v1/admin/quran/children/surahs/1/videos",
                    Some(json!({"item_id": item.to_string(), "position": pos})),
                ),
                &admin,
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["item_id"], json!(item.to_string()));
    }
    let (status, body) = env
        .call(authed(
            req(
                Method::POST,
                "/api/v1/admin/quran/children/surahs/1/videos",
                Some(json!({"item_id": v1.to_string()})),
            ),
            &admin,
        ))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(err_code(&body), "video_already_linked");
    let (status, body) = env
        .call(authed(
            req(
                Method::POST,
                "/api/v1/admin/quran/children/surahs/1/videos",
                Some(json!({"item_id": not_video.to_string()})),
            ),
            &admin,
        ))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(err_code(&body), "item_not_video");

    // Public list (anonymous).
    let (status, body) = env
        .call(req(
            Method::GET,
            "/api/v1/quran/children/surahs/1/videos",
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let list = body.as_array().expect("video list");
    assert_eq!(list.len(), 2, "{body}");
    assert_eq!(list[0]["item_id"], json!(v1.to_string()));
    assert_eq!(list[0]["source"], json!("youtube"));
    assert_eq!(list[1]["source"], json!("direct"));
    let (status, body) = env
        .call(req(
            Method::GET,
            "/api/v1/quran/children/surahs/115/videos",
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(err_code(&body), "surah_not_found");

    // Reorder: a wrong set is 422, the exact set flips the order.
    let (status, body) = env
        .call(authed(
            req(
                Method::PUT,
                "/api/v1/admin/quran/children/surahs/1/videos/order",
                Some(json!({"item_ids": [v1.to_string()]})),
            ),
            &admin,
        ))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(err_code(&body), "order_mismatch");
    let (status, body) = env
        .call(authed(
            req(
                Method::PUT,
                "/api/v1/admin/quran/children/surahs/1/videos/order",
                Some(json!({"item_ids": [v2.to_string(), v1.to_string()]})),
            ),
            &admin,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, body) = env
        .call(req(
            Method::GET,
            "/api/v1/quran/children/surahs/1/videos",
            None,
        ))
        .await;
    assert_eq!(body[0]["item_id"], json!(v2.to_string()), "{body}");

    // Unlink, then unlinking again is 404.
    let unlink = format!("/api/v1/admin/quran/children/surahs/1/videos/{v2}");
    let (status, body) = env
        .call(authed(req(Method::DELETE, &unlink, None), &admin))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], json!(true));
    let (status, body) = env
        .call(authed(req(Method::DELETE, &unlink, None), &admin))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(err_code(&body), "video_not_linked");

    // --- CRM questions ---
    let (status, body) = env
        .call(authed(
            req(
                Method::POST,
                "/api/v1/admin/quran/children/questions",
                Some(json!({
                    "surah": 1,
                    "question_type": "matching",
                    "payload": {"pairs": [
                        {"word": "رب", "meaning": {"fa": "پروردگار"}},
                        {"word": "يوم", "meaning": {"fa": "روز"}},
                    ]},
                })),
            ),
            &admin,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let matching_id = body["id"].as_str().unwrap().to_string();
    assert_eq!(body["source"], json!("crm"));
    let (status, body) = env
        .call(authed(
            req(
                Method::POST,
                "/api/v1/admin/quran/children/questions",
                Some(json!({
                    "surah": 1,
                    "question_type": "mcq",
                    "payload": {"question": {"fa": "؟"}, "options": [{"fa": "الف"}], "correct_index": 0},
                })),
            ),
            &admin,
        ))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(err_code(&body), "invalid_payload");
    let (status, body) = env
        .call(authed(
            req(
                Method::POST,
                "/api/v1/admin/quran/children/questions",
                Some(json!({
                    "surah": 1,
                    "question_type": "mcq",
                    "payload": {
                        "question": {"fa": "سؤال آزمایشی"},
                        "options": [{"fa": "الف"}, {"fa": "ب"}],
                        "correct_index": 1,
                    },
                })),
            ),
            &admin,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let crm_mcq_id = body["id"].as_str().unwrap().to_string();
    let (status, body) = env
        .call(authed(
            req(
                Method::GET,
                "/api/v1/admin/quran/children/questions?surah=1",
                None,
            ),
            &admin,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 2, "{body}");
    // Patch: deactivate the CRM mcq, then soft-delete it.
    let qpath = format!("/api/v1/admin/quran/children/questions/{crm_mcq_id}");
    let (status, body) = env
        .call(authed(
            req(Method::PATCH, &qpath, Some(json!({"is_active": false}))),
            &admin,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["is_active"], json!(false));
    let (status, body) = env
        .call(authed(req(Method::DELETE, &qpath, None), &admin))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = env
        .call(authed(
            req(
                Method::DELETE,
                &format!("/api/v1/admin/quran/children/questions/{}", Uuid::new_v4()),
                None,
            ),
            &admin,
        ))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(err_code(&body), "question_not_found");

    // --- public quiz: 3 auto mcq + the active CRM matching ---
    let (status, body) = env
        .call(req(
            Method::GET,
            "/api/v1/quran/children/surahs/1/quiz",
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let quiz = body.as_array().unwrap().clone();
    assert_eq!(quiz.len(), 4, "{body}");
    let autos: Vec<&Value> = quiz
        .iter()
        .filter(|q| q["source"] == json!("auto"))
        .collect();
    assert_eq!(autos.len(), 3);
    assert_eq!(autos[0]["id"], json!("auto-mcq-1-count"));
    let (status, body) = env
        .call(req(
            Method::GET,
            "/api/v1/quran/children/surahs/1/quiz?question_type=matching",
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 1);
    let (status, _) = env
        .call(req(
            Method::GET,
            "/api/v1/quran/children/surahs/1/quiz?question_type=essay",
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // --- submit: auth required; all correct mcq → 3 stars ---
    let mut answers = serde_json::Map::new();
    for q in &autos {
        answers.insert(
            q["id"].as_str().unwrap().to_string(),
            q["payload"]["correct_index"].clone(),
        );
    }
    let submit = "/api/v1/quran/children/surahs/1/quiz/submit";
    let (status, _) = env
        .call(req(
            Method::POST,
            submit,
            Some(json!({"question_type": "mcq", "answers": answers.clone()})),
        ))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = env
        .call(authed(
            req(
                Method::POST,
                submit,
                Some(json!({"question_type": "mcq", "answers": {"nope": 0}})),
            ),
            &kid,
        ))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(err_code(&body), "unknown_question");
    let (status, body) = env
        .call(authed(
            req(
                Method::POST,
                submit,
                Some(json!({"question_type": "mcq", "answers": answers.clone()})),
            ),
            &kid,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["correct_count"], json!(3));
    assert_eq!(body["stars"], json!(3));
    assert_eq!(body["stars_added"], json!(3));
    assert_eq!(body["completed"], json!(false));
    // A second completion adds no stars.
    let (_, body) = env
        .call(authed(
            req(
                Method::POST,
                submit,
                Some(json!({"question_type": "mcq", "answers": answers})),
            ),
            &kid,
        ))
        .await;
    assert_eq!(body["stars_added"], json!(0), "{body}");
    // Matching all correct → 1 star, surah completed.
    let mut matching_answers = serde_json::Map::new();
    matching_answers.insert(matching_id.clone(), json!({"رب": "پروردگار", "يوم": "روز"}));
    let (status, body) = env
        .call(authed(
            req(
                Method::POST,
                submit,
                Some(json!({"question_type": "matching", "answers": matching_answers})),
            ),
            &kid,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["stars"], json!(1));
    assert_eq!(body["completed"], json!(true));

    // --- listen progress ---
    let (status, body) = env
        .call(authed(
            req(
                Method::POST,
                "/api/v1/quran/children/progress/listen",
                Some(json!({"surah": 114, "last_ayah": 7})),
            ),
            &kid,
        ))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(err_code(&body), "ayah_out_of_range");
    let (status, body) = env
        .call(authed(
            req(
                Method::POST,
                "/api/v1/quran/children/progress/listen",
                Some(json!({"surah": 114, "last_ayah": 3})),
            ),
            &kid,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["listened_ayahs"], json!(3));
    assert_eq!(body["status"], json!("learning"));

    let (status, body) = env
        .call(authed(
            req(Method::GET, "/api/v1/quran/children/progress", None),
            &kid,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let progress = body.as_array().unwrap();
    assert_eq!(progress.len(), 2, "{body}");
    assert_eq!(progress[0]["surah"], json!(1));
    assert_eq!(progress[0]["status"], json!("completed"));
    assert_eq!(progress[0]["stars"], json!(4));

    // --- dashboard ---
    let (status, body) = env
        .call(authed(
            req(Method::GET, "/api/v1/quran/children/dashboard", None),
            &kid,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total_stars"], json!(4));
    assert_eq!(body["learned_count"], json!(1));
    assert_eq!(body["goal_surahs"], json!(3));
    assert_eq!(body["goal_today_surahs"], json!(2));
    assert_eq!(body["goal_met"], json!(false));
    assert_eq!(body["streak_current"], json!(1));
    assert_eq!(body["week"].as_array().unwrap().len(), 7);
    assert_eq!(body["juz_progress"].as_array().unwrap().len(), 30);
    assert_eq!(body["juz_progress"][29]["state"], json!("current"));
    assert_eq!(body["continue_surah"]["surah"], json!(114));
    assert_eq!(body["weak_surahs"].as_array().unwrap().len(), 1);
    let (status, _) = env
        .call(req(Method::GET, "/api/v1/quran/children/dashboard", None))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // --- offline packs (validation; the per-surah pack's happy path
    // fetches live timing over the network, so it is not exercised) ---
    let (status, body) = env
        .call(req(
            Method::GET,
            "/api/v1/quran/children/offline-pack",
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = env
        .call(req(
            Method::GET,
            "/api/v1/quran/children/offline-pack?surah=1&reciter=nobody",
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(err_code(&body), "unknown_reciter");
    let (status, body) = env
        .call(req(
            Method::GET,
            "/api/v1/quran/children/offline-pack/whole-quran",
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["reciter"], json!("minshawi"));
    let surahs = body["surahs"].as_array().unwrap();
    assert_eq!(surahs.len(), 114);
    assert_eq!(
        surahs[0]["pack_url"],
        json!("/api/v1/quran/children/offline-pack?surah=1&reciter=minshawi")
    );
    let (status, body) = env
        .call(req(
            Method::GET,
            "/api/v1/quran/children/offline-pack/whole-quran?reciter=nobody",
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

#[tokio::test]
async fn children_routes_end_to_end() {
    let env = Env::sqlite().await;
    children_flow(&env, "sqlite").await;
}

// ============================ library permanent delete ============================

async fn purge_flow(env: &Env, tag: &str) {
    let (uid, token) = register_user(env, &format!("lib-admin-{tag}@example.com")).await;
    grant(env, &uid, &["library.manage"]).await;
    let item = insert_item(env, "video", "published", None).await;
    let permanent = format!("/api/v1/admin/library/items/{item}/permanent");

    let (status, body) = env
        .call(authed(req(Method::DELETE, &permanent, None), &token))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(err_code(&body), "item_not_archived");

    // Archive (the plain DELETE), then the permanent delete succeeds.
    let (status, body) = env
        .call(authed(
            req(
                Method::DELETE,
                &format!("/api/v1/admin/library/items/{item}"),
                None,
            ),
            &token,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["workflow_status"], json!("archived"));
    let (status, body) = env
        .call(authed(req(Method::DELETE, &permanent, None), &token))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], json!(item.to_string()));
    let row = env
        .db
        .fetch_optional(
            "SELECT id FROM library_items WHERE id = ?",
            &[item.into_arg()],
        )
        .await
        .unwrap();
    assert!(row.is_none(), "item row must be physically deleted");
    let (status, body) = env
        .call(authed(req(Method::DELETE, &permanent, None), &token))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn library_permanent_delete_409_then_success() {
    let env = Env::sqlite().await;
    purge_flow(&env, "sqlite").await;
    // Without library.manage → 403.
    let (_uid, token) = register_user(&env, "lib-nobody@example.com").await;
    let item = insert_item(&env, "video", "archived", None).await;
    let (status, _) = env
        .call(authed(
            req(
                Method::DELETE,
                &format!("/api/v1/admin/library/items/{item}/permanent"),
                None,
            ),
            &token,
        ))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

// ============================ ?editions= ============================

#[tokio::test]
async fn quran_surah_editions_filter() {
    let env = Env::sqlite().await;
    let (status, body) = env
        .call(req(
            Method::GET,
            "/api/v1/quran/surah/1?editions=quran-uthmani",
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["edition_ids"], json!(["quran-uthmani"]));
    let ayahs = body["ayahs"].as_array().unwrap();
    assert_eq!(ayahs.len(), 7);
    for a in ayahs {
        let eds = a["editions"].as_array().unwrap();
        assert_eq!(eds.len(), 1, "{a}");
        assert_eq!(eds[0]["edition"], json!("quran-uthmani"));
    }
    let (status, body) = env
        .call(req(
            Method::GET,
            "/api/v1/quran/surah/1?editions=bad%20id!",
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(err_code(&body), "invalid_edition");
    let (status, body) = env
        .call(req(
            Method::GET,
            "/api/v1/quran/surah/1?editions=no.such-edition",
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(err_code(&body), "unknown_edition");
}

// ============================ hifz dashboard / settings ============================

async fn dashboard_settings_flow(env: &Env, tag: &str) {
    let (_uid, token) = register_user(env, &format!("hifz-dash-{tag}@example.com")).await;
    let (status, body) = env
        .call(authed(
            req(Method::GET, "/api/v1/quran/hifz/settings", None),
            &token,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["green_threshold"].is_null(), "{body}");
    assert!(body["amber_threshold"].is_null(), "{body}");

    let attempt = create_attempt(env, &token).await;
    insert_score(env, &attempt, 1, 0, "correct", false).await;
    insert_score(env, &attempt, 1, 1, "correct", false).await;
    insert_score(env, &attempt, 2, 0, "wrong", false).await;
    insert_score(env, &attempt, 3, 0, "close", false).await;
    let (status, body) = env
        .call(authed(
            req(Method::GET, "/api/v1/quran/hifz/dashboard", None),
            &token,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["today_counts"],
        json!({"correct": 2, "close": 1, "wrong": 1, "skipped": 0}),
        "{body}"
    );
    let juz = body["juz_progress"].as_array().unwrap();
    assert_eq!(juz.len(), 30);
    assert_eq!(juz[0]["juz"], json!(1));
    assert_eq!(juz[0]["total_ayahs"], json!(148));
    // Ayahs 1:1 and 1:3 are clean, 1:2 has a wrong word.
    assert_eq!(juz[0]["clean_ayahs"], json!(2), "{body}");
    assert_eq!(juz[29]["start_surah"], json!(78));
}

#[tokio::test]
async fn hifz_dashboard_and_settings_fields() {
    let env = Env::sqlite().await;
    dashboard_settings_flow(&env, "sqlite").await;
}

// ============================ dispute ============================

/// 100 scored words: 20 `close` (10 already disputed) + 80 `correct`.
/// Disputing one more close word crosses the 50% gate → green 0.65.
async fn dispute_fixture(env: &Env, token: &str) -> (String, Uuid) {
    let attempt = create_attempt(env, token).await;
    let mut target = None;
    for i in 0..100 {
        let (status, disputed) = if i < 10 {
            ("close", true)
        } else if i < 20 {
            ("close", false)
        } else {
            ("correct", false)
        };
        let id = insert_score(env, &attempt, 1 + i / 20, i % 20, status, disputed).await;
        if i == 15 {
            target = Some(id);
        }
    }
    (attempt, target.unwrap())
}

async fn dispute_native_flow(env: &Env, tag: &str) {
    let (_uid, token) = register_user(env, &format!("dispute-{tag}@example.com")).await;
    let (attempt, target) = dispute_fixture(env, &token).await;
    let (status, body) = env
        .call(authed(
            req(
                Method::POST,
                &format!("/api/v1/quran/hifz/attempts/{attempt}/dispute"),
                Some(json!({"word_score_id": target.to_string()})),
            ),
            &token,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["disputed"], json!(true));
    assert_eq!(body["word_score_id"], json!(target.to_string()));
    let row = env
        .db
        .fetch_one(
            "SELECT disputed FROM hifz_word_scores WHERE id = ?",
            &[target.into_arg()],
        )
        .await
        .unwrap();
    assert!(row.try_get::<bool, _>("disputed").unwrap());
    let (_, body) = env
        .call(authed(
            req(Method::GET, "/api/v1/quran/hifz/settings", None),
            &token,
        ))
        .await;
    assert_eq!(body["green_threshold"], json!(0.65), "{body}");
    assert!(body["amber_threshold"].is_null(), "{body}");
    // Unknown word score → 404.
    let (status, body) = env
        .call(authed(
            req(
                Method::POST,
                &format!("/api/v1/quran/hifz/attempts/{attempt}/dispute"),
                Some(json!({"word_score_id": Uuid::new_v4().to_string()})),
            ),
            &token,
        ))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(err_code(&body), "hifz_word_score_not_found");
}

#[tokio::test]
async fn hifz_dispute_without_sidecar_flags_and_calibrates() {
    let env = Env::sqlite().await;
    dispute_native_flow(&env, "sqlite").await;
}

#[tokio::test]
async fn hifz_dispute_forwarded_to_mock_sidecar() {
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    let mock = Router::new().route(
        "/api/v1/quran/hifz/attempts/{attempt_id}/dispute",
        post(move |AxPath(attempt_id): AxPath<String>, body: String| {
            let h = h.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                Json(json!({
                    "word_score_id": parsed["word_score_id"],
                    "disputed": true,
                    "via": "sidecar",
                    "attempt": attempt_id,
                }))
            }
        }),
    );
    let addr = serve(mock).await;
    let mut config = test_config();
    config.sidecar_url = Some(format!("http://{addr}"));
    let env = Env::sqlite_with(config).await;
    let (_uid, token) = register_user(&env, "dispute-fwd@example.com").await;
    let (attempt, target) = dispute_fixture(&env, &token).await;
    let (status, body) = env
        .call(authed(
            req(
                Method::POST,
                &format!("/api/v1/quran/hifz/attempts/{attempt}/dispute"),
                Some(json!({"word_score_id": target.to_string()})),
            ),
            &token,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["via"], json!("sidecar"), "{body}");
    assert_eq!(body["attempt"], json!(attempt));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    // The sidecar owns the write: the binary did not flag natively.
    let row = env
        .db
        .fetch_one(
            "SELECT disputed FROM hifz_word_scores WHERE id = ?",
            &[target.into_arg()],
        )
        .await
        .unwrap();
    assert!(!row.try_get::<bool, _>("disputed").unwrap());
}

#[tokio::test]
async fn hifz_dispute_sidecar_5xx_falls_back_native() {
    let mock = Router::new().route(
        "/api/v1/quran/hifz/attempts/{attempt_id}/dispute",
        post(|| async { (StatusCode::BAD_GATEWAY, "down").into_response() }),
    );
    let addr = serve(mock).await;
    let mut config = test_config();
    config.sidecar_url = Some(format!("http://{addr}"));
    let env = Env::sqlite_with(config).await;
    dispute_native_flow(&env, "fallback").await;
}

// ============================ hifz live stream relay ============================

#[tokio::test]
async fn hifz_stream_relays_to_mock_ws_sidecar() {
    // Mock sidecar: echoes each text frame with the ticket it saw,
    // then closes with the sidecar's own 4409 code.
    let mock =
        Router::new().route(
            "/api/v1/quran/hifz/attempts/{attempt_id}/stream",
            get(
                |ws: WebSocketUpgrade,
                 AxPath(attempt_id): AxPath<String>,
                 RawQuery(q): RawQuery| async move {
                    ws.on_upgrade(move |mut socket| async move {
                        if let Some(Ok(AxMessage::Text(t))) = socket.recv().await {
                            let reply = format!(
                                "echo:{}:{}:{}",
                                t.as_str(),
                                attempt_id,
                                q.unwrap_or_default()
                            );
                            let _ = socket.send(AxMessage::Text(reply.into())).await;
                        }
                        if let Some(Ok(AxMessage::Binary(b))) = socket.recv().await {
                            let _ = socket.send(AxMessage::Binary(b)).await;
                        }
                        let _ = socket
                            .send(AxMessage::Close(Some(CloseFrame {
                                code: 4409,
                                reason: "busy".into(),
                            })))
                            .await;
                    })
                },
            ),
        );
    let sidecar = serve(mock).await;
    let mut config = test_config();
    config.sidecar_url = Some(format!("http://{sidecar}"));
    let env = Env::sqlite_with(config).await;
    let app = serve(env.router()).await;
    let attempt = Uuid::new_v4();
    let url = format!("ws://{app}/api/v1/quran/hifz/attempts/{attempt}/stream?ticket=t-123");
    let (mut client, _resp) = tokio::time::timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async(url.as_str()),
    )
    .await
    .expect("connect timeout")
    .expect("ws connect through the relay");
    client
        .send(TgMessage::Text("hello".into()))
        .await
        .expect("send text");
    let msg = tokio::time::timeout(Duration::from_secs(10), client.next())
        .await
        .expect("echo timeout")
        .expect("stream open")
        .expect("echo frame");
    assert_eq!(
        msg,
        TgMessage::Text(format!("echo:hello:{attempt}:ticket=t-123").into())
    );
    client
        .send(TgMessage::Binary(vec![1u8, 2, 3].into()))
        .await
        .expect("send binary");
    let msg = tokio::time::timeout(Duration::from_secs(10), client.next())
        .await
        .expect("binary timeout")
        .expect("stream open")
        .expect("binary frame");
    assert_eq!(msg, TgMessage::Binary(vec![1u8, 2, 3].into()));
    let msg = tokio::time::timeout(Duration::from_secs(10), client.next())
        .await
        .expect("close timeout")
        .expect("stream open")
        .expect("close frame");
    match msg {
        TgMessage::Close(Some(frame)) => {
            assert_eq!(u16::from(frame.code), 4409);
            assert_eq!(frame.reason.as_str(), "busy");
        }
        other => panic!("expected a 4409 close frame, got {other:?}"),
    }
}

#[tokio::test]
async fn hifz_stream_sidecar_down_is_503() {
    // A bound-then-dropped listener gives a port nothing answers on.
    let dead = {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap()
    };
    let mut config = test_config();
    config.sidecar_url = Some(format!("http://{dead}"));
    let env = Env::sqlite_with(config).await;
    let app = serve(env.router()).await;
    let url = format!(
        "ws://{app}/api/v1/quran/hifz/attempts/{}/stream",
        Uuid::new_v4()
    );
    let err = tokio_tungstenite::connect_async(url.as_str())
        .await
        .expect_err("upgrade must be refused");
    match err {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status().as_u16(), 503);
        }
        other => panic!("expected an HTTP 503 handshake error, got {other:?}"),
    }
    // A plain GET (no upgrade) keeps the explicit 503 too.
    let (status, body) = env
        .call(req(
            Method::GET,
            &format!("/api/v1/quran/hifz/attempts/{}/stream", Uuid::new_v4()),
            None,
        ))
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(err_code(&body), "hifz_live_unavailable");
}

// ============================ Postgres smoke ============================

/// The same flows against Postgres (`WAVE2_PG_URL`). CI runs the PG
/// smokes one binary at a time; each drops and re-creates the schema.
#[tokio::test]
async fn wave9_port_pg_smoke() {
    let Some(url) = std::env::var("WAVE2_PG_URL")
        .ok()
        .filter(|u| !u.trim().is_empty())
    else {
        eprintln!("wave9_port_pg_smoke: WAVE2_PG_URL unset, skipping");
        return;
    };
    let db = Db::connect(&url).await.expect("pg connect");
    let mut tables = Vec::new();
    for part in TEST_SCHEMA.split("CREATE TABLE") {
        let name: String = part
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if !name.is_empty() {
            tables.push(name);
        }
    }
    for table in tables {
        db.execute(&format!("DROP TABLE IF EXISTS {table} CASCADE"), &[])
            .await
            .unwrap();
    }
    init_test_schema(&db).await.expect("pg test schema");
    seed_embedding_provider_hash(&db).await;
    let state = AppState::with_db(test_config(), Some(db.clone()));
    let env = Env { state, db };
    children_flow(&env, "pg").await;
    purge_flow(&env, "pg").await;
    dashboard_settings_flow(&env, "pg").await;
    dispute_native_flow(&env, "pg").await;
}

/// Python's test suite runs with `app_env == "dev"`, where an unset
/// `ai.embedding_provider` resolves to `hash`; these tests run with
/// `APP_ENV=test`, where the P5 resolution picks `local_model`
/// (ADR-193). Pin the provider the Python tests effectively use.
async fn seed_embedding_provider_hash(db: &maturidi_api_rs::Db) {
    use maturidi_api_rs::IntoArg as _;
    let envelope = maturidi_api_rs::encrypt_value(&test_config(), "\"hash\"");
    db.execute(
        "INSERT INTO platform_settings (key, value, encryption_key_version, updated_at) VALUES ('ai.embedding_provider', ?, 1, CURRENT_TIMESTAMP)",
        &[envelope.into_arg()],
    )
    .await
    .expect("seed ai.embedding_provider");
}
