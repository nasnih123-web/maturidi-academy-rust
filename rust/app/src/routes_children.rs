//! Quran children section — mirrors `app/modules/quran/children/
//! {router,service,schemas}.py` (original PR #205, migration
//! `0f64b32a1eae`, ADR-182).
//!
//! Public: `GET /api/v1/quran/children/surahs/{surah}/videos` (optional
//! auth, library visibility rules), `/surahs/{surah}/quiz`,
//! `/offline-pack`, `/offline-pack/whole-quran`. Authenticated:
//! `POST /surahs/{surah}/quiz/submit`, `POST /progress/listen`,
//! `GET /progress`, `GET /dashboard`. CRM (`platform.settings`):
//! `/api/v1/admin/quran/children/` video links (link, unlink, reorder)
//! and quiz questions (list, create, patch, soft delete).
//!
//! Contracts kept from the Python service:
//! - videos are `library_items`; this module only stores the
//!   surah ↔ item link, and the public view applies exactly the
//!   library's visibility rules (`library_visibility::public_where`);
//! - the automatic multiple-choice questions are deterministic and
//!   built from the canonical self-hosted Uthmani text (no invented
//!   text); matching questions come only from the CRM;
//! - stars: mcq 3/3 → 3, ≥1 correct → 2, none → 1; a complete matching
//!   → 1; stars are added only the first time each kind is completed;
//! - "completed" = mcq done + matching done; days are UTC; the daily
//!   goal is 3 surahs.

use std::collections::{HashMap, HashSet};

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, Uri},
    response::Json,
};
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::{
    authn::{authenticate, require_permission, AuthCtx},
    db::{new_id, utc_now, Db, DynRow, IntoArg},
    errors::{ApiError, ApiResult},
    hifz_logic::juz_of,
    library_visibility::{
        is_privileged, library_item_from_row, public_where, signed_url, LibraryItem,
        LIBRARY_ITEM_COLUMNS,
    },
    quran_data::{get_surah, SurahMeta, SURAHS, TIMING_RECITERS},
    routes_quran::{fetch_live_timing, surah_bundle},
    validate::{
        as_bool, opt_bool_loose, parse_body, parse_path_uuid, parse_query, query_opt_int,
        req_int_loose,
    },
    AppState,
};

const DAILY_GOAL_SURAHS: i64 = 3;
const VIDEO_KINDS: [&str; 2] = ["video", "video_360"];
const UTHMANI: &str = "quran-uthmani";

fn validation_err(field: &str, msg: &str) -> ApiError {
    ApiError::validation(vec![json!({ "field": field, "msg": msg })])
}

fn unprocessable(code: &'static str, message: &str) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, code, message)
}

fn iso(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn iso_opt(dt: Option<DateTime<Utc>>) -> Value {
    match dt {
        Some(d) => Value::String(iso(d)),
        None => Value::Null,
    }
}

fn parse_surah_path(s: &str) -> ApiResult<i64> {
    s.trim()
        .parse::<i64>()
        .map_err(|_| validation_err("surah", "must be an integer"))
}

/// `_validate_surah` — unknown surah → 404 `surah_not_found`.
fn validate_surah(surah: i64) -> ApiResult<&'static SurahMeta> {
    if !(1..=114).contains(&surah) {
        return Err(ApiError::not_found(
            "surah_not_found",
            "سوره‌ای با این شماره وجود ندارد",
        ));
    }
    get_surah(surah as i32)
        .ok_or_else(|| ApiError::not_found("surah_not_found", "سوره‌ای با این شماره وجود ندارد"))
}

/// Python truthiness of a JSON value.
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python `str(value)` for the JSON scalars a payload can carry.
fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(f) = n.as_f64() {
                if f.fract() == 0.0 && f.is_finite() {
                    format!("{f:.1}")
                } else {
                    f.to_string()
                }
            } else {
                n.to_string()
            }
        }
        other => other.to_string(),
    }
}

/// `_text` — the Persian text of a LocalizedText (fallback ar, en).
fn text_of(d: Option<&Value>) -> String {
    let Some(Value::Object(o)) = d else {
        return String::new();
    };
    for key in ["fa", "ar", "en"] {
        if let Some(v) = o.get(key) {
            if truthy(v) {
                return py_str(v);
            }
        }
    }
    String::new()
}

/// `_lt` — LocalizedText for generated text (Persian in all three).
fn lt(fa: &str) -> Value {
    json!({ "fa": fa, "ar": fa, "en": fa })
}

/// Python `isinstance(x, int)` (bool included) as an i64.
fn py_int(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Videos
// ---------------------------------------------------------------------------

/// `_video_source` — (kind, label, embed_url, stream_url).
fn video_source(
    item: &LibraryItem,
) -> (&'static str, &'static str, Option<String>, Option<String>) {
    let Some(url) = item.external_url.as_deref().filter(|u| !u.is_empty()) else {
        return ("upload", "فایل", None, None);
    };
    if let Some(vid) = crate::video_links::parse_youtube_video_id(Some(url)) {
        return (
            "youtube",
            "یوتیوب",
            Some(crate::video_links::youtube_embed_url(&vid)),
            None,
        );
    }
    if let Some(h) = crate::video_links::parse_aparat_video_hash(Some(url)) {
        return (
            "aparat",
            "آپارات",
            Some(crate::video_links::aparat_embed_url(&h)),
            None,
        );
    }
    ("direct", "لینک مستقیم", None, Some(url.to_string()))
}

struct VideoLink {
    id: Uuid,
    surah: i64,
    item_id: Uuid,
    position: i64,
}

fn video_link_from_row(r: &DynRow) -> ApiResult<VideoLink> {
    let surah: i32 = r.try_get("surah")?;
    let position: i32 = r.try_get("position")?;
    Ok(VideoLink {
        id: r.try_get("id")?,
        surah: i64::from(surah),
        item_id: r.try_get("item_id")?,
        position: i64::from(position),
    })
}

fn video_out(state: &AppState, link: &VideoLink, item: &LibraryItem) -> ApiResult<Value> {
    let (source, label, embed_url, stream_url) = video_source(item);
    let mut cover_url = signed_url(&state.config, item.cover_media_key.as_deref())?;
    if cover_url.is_none() && source == "youtube" {
        if let Some(vid) = crate::video_links::parse_youtube_video_id(item.external_url.as_deref())
        {
            cover_url = Some(crate::video_links::youtube_thumbnail_url(&vid));
        }
    }
    let title = if truthy(&item.title) {
        item.title.clone()
    } else {
        json!({})
    };
    Ok(json!({
        "id": link.id.to_string(),
        "surah": link.surah,
        "position": link.position,
        "item_id": item.id.to_string(),
        "title": title,
        "source": source,
        "source_label": label,
        "external_url": item.external_url,
        "embed_url": embed_url,
        "stream_url": stream_url,
        "duration_seconds": item.duration_seconds,
        "cover_url": cover_url,
    }))
}

async fn surah_links(db: &Db, surah: i64) -> ApiResult<Vec<VideoLink>> {
    let rows = db
        .fetch_all(
            "SELECT id, surah, item_id, position FROM children_surah_videos WHERE surah = ? \
             ORDER BY position ASC, created_at ASC",
            &[surah.into_arg()],
        )
        .await?;
    rows.iter().map(video_link_from_row).collect()
}

/// `GET /api/v1/quran/children/surahs/{surah}/videos`.
pub async fn list_surah_videos(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(surah_s): Path<String>,
) -> ApiResult<Json<Value>> {
    let surah = parse_surah_path(&surah_s)?;
    let user: Option<AuthCtx> = authenticate(&state, &headers, "/api/v1/quran/children")
        .await
        .ok();
    validate_surah(surah)?;
    let db = state.db_or_500()?;
    let links = surah_links(db, surah).await?;
    if links.is_empty() {
        return Ok(Json(json!([])));
    }
    let privileged = is_privileged(db, user.as_ref()).await?;
    let placeholders = vec!["?"; links.len()].join(", ");
    // `public_where` is a fixed literal; ids travel as bound args.
    let sql = format!(
        "SELECT {LIBRARY_ITEM_COLUMNS} FROM library_items WHERE {} AND id IN ({placeholders})",
        public_where(privileged, user.is_some())
    );
    let args: Vec<_> = links.iter().map(|l| l.item_id.into_arg()).collect();
    let rows = db.fetch_all(&sql, &args).await?;
    let mut visible: HashMap<Uuid, LibraryItem> = HashMap::new();
    for r in &rows {
        let item = library_item_from_row(r)?;
        visible.insert(item.id, item);
    }
    let mut out = Vec::new();
    for link in &links {
        if let Some(item) = visible.get(&link.item_id) {
            out.push(video_out(&state, link, item)?);
        }
    }
    Ok(Json(Value::Array(out)))
}

async fn admin_ctx(state: &AppState, headers: &HeaderMap) -> ApiResult<AuthCtx> {
    let ctx = authenticate(state, headers, "/api/v1/admin/quran/children").await?;
    require_permission(state, &ctx, "platform.settings").await?;
    Ok(ctx)
}

/// `POST /api/v1/admin/quran/children/surahs/{surah}/videos`.
pub async fn link_video(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(surah_s): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let surah = parse_surah_path(&surah_s)?;
    admin_ctx(&state, &headers).await?;
    let parsed = parse_body(&body)?;
    let item_id = match parsed.get("item_id") {
        Some(Value::String(s)) => {
            Uuid::parse_str(s.trim()).map_err(|_| validation_err("item_id", "must be a UUID"))?
        }
        Some(Value::Null) | None => return Err(validation_err("item_id", "field is required")),
        Some(_) => return Err(validation_err("item_id", "must be a UUID")),
    };
    let position = match parsed.get("position") {
        None | Some(Value::Null) => 0,
        Some(_) => req_int_loose(&parsed, "position", i64::MIN, i64::MAX)?,
    };
    validate_surah(surah)?;
    let db = state.db_or_500()?;
    let row = db
        .fetch_optional(
            &format!("SELECT {LIBRARY_ITEM_COLUMNS} FROM library_items WHERE id = ?"),
            &[item_id.into_arg()],
        )
        .await?;
    let Some(row) = row else {
        return Err(ApiError::not_found(
            "item_not_found",
            "آیتم ویدیویی پیدا نشد",
        ));
    };
    let item = library_item_from_row(&row)?;
    if !VIDEO_KINDS.contains(&item.kind.as_str()) {
        return Err(unprocessable("item_not_video", "آیتم انتخاب‌شده ویدیو نیست"));
    }
    let existing = db
        .fetch_optional(
            "SELECT id FROM children_surah_videos WHERE surah = ? AND item_id = ?",
            &[surah.into_arg(), item_id.into_arg()],
        )
        .await?;
    if existing.is_some() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "video_already_linked",
            "این ویدیو به سوره وصل است",
        ));
    }
    let link = VideoLink {
        id: new_id(),
        surah,
        item_id,
        position,
    };
    db.execute(
        "INSERT INTO children_surah_videos (id, surah, item_id, position, created_at) \
         VALUES (?, ?, ?, ?, ?)",
        &[
            link.id.into_arg(),
            surah.into_arg(),
            item_id.into_arg(),
            position.into_arg(),
            utc_now().into_arg(),
        ],
    )
    .await?;
    Ok(Json(video_out(&state, &link, &item)?))
}

/// `DELETE /api/v1/admin/quran/children/surahs/{surah}/videos/{item_id}`.
pub async fn unlink_video(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((surah_s, item_id_s)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let surah = parse_surah_path(&surah_s)?;
    let item_id = parse_path_uuid(&item_id_s, "item_id")?;
    admin_ctx(&state, &headers).await?;
    validate_surah(surah)?;
    let db = state.db_or_500()?;
    let link = db
        .fetch_optional(
            "SELECT id FROM children_surah_videos WHERE surah = ? AND item_id = ?",
            &[surah.into_arg(), item_id.into_arg()],
        )
        .await?;
    let Some(link) = link else {
        return Err(ApiError::not_found(
            "video_not_linked",
            "این ویدیو به سوره وصل نیست",
        ));
    };
    let link_id: Uuid = link.try_get("id")?;
    db.execute(
        "DELETE FROM children_surah_videos WHERE id = ?",
        &[link_id.into_arg()],
    )
    .await?;
    Ok(Json(json!({ "ok": true })))
}

/// `PUT /api/v1/admin/quran/children/surahs/{surah}/videos/order`.
pub async fn reorder_videos(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(surah_s): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let surah = parse_surah_path(&surah_s)?;
    admin_ctx(&state, &headers).await?;
    let parsed = parse_body(&body)?;
    let Some(Value::Array(raw)) = parsed.get("item_ids") else {
        return Err(validation_err(
            "item_ids",
            "field is required (list of UUIDs)",
        ));
    };
    let mut item_ids: Vec<Uuid> = Vec::with_capacity(raw.len());
    for v in raw {
        let id = v
            .as_str()
            .and_then(|s| Uuid::parse_str(s.trim()).ok())
            .ok_or_else(|| validation_err("item_ids", "must be a list of UUIDs"))?;
        item_ids.push(id);
    }
    validate_surah(surah)?;
    let db = state.db_or_500()?;
    let links = surah_links(db, surah).await?;
    let current: HashSet<Uuid> = links.iter().map(|l| l.item_id).collect();
    let wanted: HashSet<Uuid> = item_ids.iter().copied().collect();
    if wanted != current || item_ids.len() != current.len() {
        return Err(unprocessable(
            "order_mismatch",
            "فهرست باید دقیقاً همان ویدیوهای فعلی سوره باشد",
        ));
    }
    for (pos, item_id) in item_ids.iter().enumerate() {
        db.execute(
            "UPDATE children_surah_videos SET position = ? WHERE surah = ? AND item_id = ?",
            &[
                (pos as i64).into_arg(),
                surah.into_arg(),
                item_id.into_arg(),
            ],
        )
        .await?;
    }
    Ok(Json(json!({ "ok": true })))
}

// ---------------------------------------------------------------------------
// Automatic multiple-choice questions (deterministic, canonical text)
// ---------------------------------------------------------------------------

/// `_rotate` — deterministic rotation; `options[0]` is the answer.
fn rotate(options: Vec<Value>, seed: i64) -> (Vec<Value>, i64) {
    if options.is_empty() {
        return (options, 0);
    }
    let k = (seed.rem_euclid(options.len() as i64)) as usize;
    let mut rotated: Vec<Value> = options[k..].to_vec();
    rotated.extend_from_slice(&options[..k]);
    let correct = rotated.iter().position(|o| *o == options[0]).unwrap_or(0) as i64;
    (rotated, correct)
}

/// `_bare` — letters without tashkeel; alef wasla → alef.
fn bare(word: &str) -> String {
    const TASHKEEL: [u32; 10] = [
        0x064B, 0x064C, 0x064D, 0x064E, 0x064F, 0x0650, 0x0651, 0x0652, 0x0670, 0x0640,
    ];
    word.chars()
        .filter(|c| !TASHKEEL.contains(&(*c as u32)))
        .map(|c| if c == '\u{0671}' { '\u{0627}' } else { c })
        .collect()
}

/// `_first_word_of_ayah1` — the first word of ayah 1, without the
/// basmala the self-hosted text prefixes (except surahs 1 and 9).
fn first_word_of_ayah1(text: &str, surah: i64) -> String {
    let mut words: Vec<&str> = text.split_whitespace().collect();
    if surah != 1
        && surah != 9
        && words.len() >= 5
        && bare(words[0]) == "بسم"
        && bare(words[1]) == "الله"
    {
        words = words[4..].to_vec();
    }
    words.first().map(|w| w.to_string()).unwrap_or_default()
}

/// The Uthmani-only bundle of one surah (`only_editions=["quran-uthmani"]`).
async fn uthmani_bundle(state: &AppState, surah: i64) -> ApiResult<Value> {
    let db = state.db_or_500()?;
    let only = [UTHMANI.to_string()];
    surah_bundle(db, &state.config, surah, None, None, None, Some(&only)).await
}

async fn first_words(state: &AppState, surahs: &[i64]) -> ApiResult<HashMap<i64, String>> {
    let mut out = HashMap::new();
    for &n in surahs {
        let bundle = uthmani_bundle(state, n).await?;
        let text = bundle["ayahs"][0]["editions"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_string();
        out.insert(n, first_word_of_ayah1(&text, n));
    }
    Ok(out)
}

/// `auto_mcq_questions` — three deterministic questions per surah.
async fn auto_mcq_questions(state: &AppState, surah: i64) -> ApiResult<Vec<Value>> {
    let meta = validate_surah(surah)?;
    let n = i64::from(meta.ayahs);
    let name = meta.name_ar;
    let mut questions = Vec::new();

    // 1) ayah count
    let distractors: Vec<i64> = [n - 2, n - 1, n + 1, n + 2, n + 3, n - 3]
        .into_iter()
        .filter(|c| *c >= 1 && *c != n)
        .take(3)
        .collect();
    let mut opts = vec![lt(&n.to_string())];
    opts.extend(distractors.iter().map(|c| lt(&c.to_string())));
    let (rotated, correct) = rotate(opts, surah);
    questions.push(json!({
        "id": format!("auto-mcq-{surah}-count"),
        "surah": surah,
        "question_type": "mcq",
        "source": "auto",
        "payload": {
            "question": lt(&format!("سورهٔ {name} چند آیه دارد؟")),
            "options": rotated,
            "correct_index": correct,
            "explanation": lt(&format!("سورهٔ {name} {n} آیه دارد.")),
        },
    }));

    // 2) first word of the surah
    let others: Vec<i64> = (1..=6).map(|d| (surah + d - 1) % 114 + 1).collect();
    let mut all = vec![surah];
    all.extend(others.iter().copied());
    let firsts = first_words(state, &all).await?;
    let word = firsts.get(&surah).cloned().unwrap_or_default();
    let mut wrong: Vec<String> = Vec::new();
    for other in &others {
        let w = firsts.get(other).cloned().unwrap_or_default();
        if !w.is_empty() && w != word && !wrong.contains(&w) {
            wrong.push(w);
        }
        if wrong.len() == 3 {
            break;
        }
    }
    let mut opts = vec![lt(&word)];
    opts.extend(wrong.iter().map(|w| lt(w)));
    let (rotated, correct) = rotate(opts, surah + 7);
    questions.push(json!({
        "id": format!("auto-mcq-{surah}-first-word"),
        "surah": surah,
        "question_type": "mcq",
        "source": "auto",
        "payload": {
            "question": lt(&format!("سورهٔ {name} با کدام کلمه شروع می‌شود؟")),
            "options": rotated,
            "correct_index": correct,
            "explanation": lt(&format!("سورهٔ {name} با کلمهٔ «{word}» شروع می‌شود.")),
        },
    }));

    // 3) the surah's number in the mushaf
    let distractors: Vec<i64> = [surah - 2, surah - 1, surah + 1, surah + 2]
        .into_iter()
        .filter(|c| (1..=114).contains(c))
        .take(3)
        .collect();
    let mut opts = vec![lt(&surah.to_string())];
    opts.extend(distractors.iter().map(|c| lt(&c.to_string())));
    let (rotated, correct) = rotate(opts, surah + 13);
    questions.push(json!({
        "id": format!("auto-mcq-{surah}-number"),
        "surah": surah,
        "question_type": "mcq",
        "source": "auto",
        "payload": {
            "question": lt(&format!("سورهٔ {name} چندمین سورهٔ قرآن است؟")),
            "options": rotated,
            "correct_index": correct,
            "explanation": lt(&format!("سورهٔ {name} {surah}مین سورهٔ قرآن است.")),
        },
    }));
    Ok(questions)
}

/// `_validate_payload` — CRM question payload shape, else 422.
fn validate_payload(question_type: &str, payload: &Value) -> ApiResult<()> {
    let invalid = |msg: &str| unprocessable("invalid_payload", msg);
    match question_type {
        "mcq" => {
            let q = payload.get("question");
            if !matches!(q, Some(Value::Object(_))) || text_of(q).is_empty() {
                return Err(invalid("سؤال چندگزینه‌ای باید question داشته باشد"));
            }
            let options = match payload.get("options") {
                Some(Value::Array(a)) if a.len() >= 2 => a,
                _ => return Err(invalid("سؤال چندگزینه‌ای دست‌کم ۲ گزینه می‌خواهد")),
            };
            if options
                .iter()
                .any(|o| !o.is_object() || text_of(Some(o)).is_empty())
            {
                return Err(invalid("همهٔ گزینه‌ها باید متن داشته باشند"));
            }
            match payload.get("correct_index").and_then(py_int) {
                Some(c) if c >= 0 && (c as usize) < options.len() => Ok(()),
                _ => Err(invalid("correct_index نامعتبر است")),
            }
        }
        "matching" => {
            let pairs = match payload.get("pairs") {
                Some(Value::Array(a)) if a.len() >= 2 => a,
                _ => return Err(invalid("جورکردنی دست‌کم ۲ جفت می‌خواهد")),
            };
            for pair in pairs {
                let Value::Object(p) = pair else {
                    return Err(invalid("هر جفت باید word و meaning داشته باشد"));
                };
                let word_ok = p.get("word").map(truthy).unwrap_or(false);
                if !word_ok || !matches!(p.get("meaning"), Some(Value::Object(_))) {
                    return Err(invalid("هر جفت باید word و meaning داشته باشد"));
                }
                if text_of(p.get("meaning")).is_empty() {
                    return Err(invalid("meaning هر جفت باید متن داشته باشد"));
                }
            }
            Ok(())
        }
        _ => Err(unprocessable(
            "invalid_question_type",
            "نوع سؤال باید mcq یا matching باشد",
        )),
    }
}

fn question_row_json(r: &DynRow, with_active: bool) -> ApiResult<Value> {
    let id: Uuid = r.try_get("id")?;
    let surah: i32 = r.try_get("surah")?;
    let question_type: String = r.try_get("question_type")?;
    let source: String = r.try_get("source")?;
    let payload: Value = r.try_get("payload")?;
    let mut out = json!({
        "id": id.to_string(),
        "surah": surah,
        "question_type": question_type,
        "source": source,
        "payload": payload,
        "is_active": true,
    });
    if with_active {
        let active: Option<bool> = r.try_get("is_active")?;
        out["is_active"] = json!(active.unwrap_or(false));
    }
    Ok(out)
}

/// `list_questions` — auto mcq (for `None`/`mcq`) + active CRM rows.
async fn list_questions(
    state: &AppState,
    surah: i64,
    question_type: Option<&str>,
) -> ApiResult<Vec<Value>> {
    validate_surah(surah)?;
    let mut out = Vec::new();
    if matches!(question_type, None | Some("mcq")) {
        out.extend(auto_mcq_questions(state, surah).await?);
    }
    let db = state.db_or_500()?;
    let rows = match question_type {
        Some(t @ ("mcq" | "matching")) => {
            db.fetch_all(
                "SELECT id, surah, question_type, source, payload, is_active \
                 FROM children_quiz_questions WHERE surah = ? AND is_active = TRUE \
                 AND question_type = ? ORDER BY created_at ASC",
                &[surah.into_arg(), t.into_arg()],
            )
            .await?
        }
        _ => {
            db.fetch_all(
                "SELECT id, surah, question_type, source, payload, is_active \
                 FROM children_quiz_questions WHERE surah = ? AND is_active = TRUE \
                 ORDER BY created_at ASC",
                &[surah.into_arg()],
            )
            .await?
        }
    };
    for r in &rows {
        out.push(question_row_json(r, false)?);
    }
    Ok(out)
}

/// `GET /api/v1/quran/children/surahs/{surah}/quiz`.
pub async fn list_surah_quiz(
    State(state): State<AppState>,
    Path(surah_s): Path<String>,
    uri: Uri,
) -> ApiResult<Json<Value>> {
    let surah = parse_surah_path(&surah_s)?;
    let params = parse_query(&uri);
    let question_type = match params.get("question_type").map(|s| s.as_str()) {
        None => None,
        Some(t @ ("mcq" | "matching")) => Some(t.to_string()),
        Some(_) => {
            return Err(validation_err(
                "question_type",
                "string should match pattern '^(mcq|matching)$'",
            ))
        }
    };
    Ok(Json(Value::Array(
        list_questions(&state, surah, question_type.as_deref()).await?,
    )))
}

fn score_mcq(question: &Value, answer: Option<&Value>) -> bool {
    let Some(given) = answer.and_then(py_int) else {
        return false;
    };
    question["payload"]
        .get("correct_index")
        .and_then(py_int)
        .map(|c| c == given)
        .unwrap_or(false)
}

fn score_matching(question: &Value, answer: Option<&Value>) -> bool {
    let Some(Value::Object(given)) = answer else {
        return false;
    };
    let pairs = match question["payload"].get("pairs") {
        Some(Value::Array(a)) if !a.is_empty() => a,
        _ => return false,
    };
    for pair in pairs {
        let Some(word) = pair.get("word").and_then(|w| w.as_str()) else {
            return false;
        };
        match given.get(word) {
            None | Some(Value::Null) => return false,
            Some(v) => {
                if py_str(v).trim() != text_of(pair.get("meaning")).trim() {
                    return false;
                }
            }
        }
    }
    true
}

fn mcq_stars(correct: i64, total: i64) -> i64 {
    if total <= 0 {
        0
    } else if correct >= total {
        3
    } else if correct >= 1 {
        2
    } else {
        1
    }
}

#[derive(Clone, PartialEq)]
struct Progress {
    id: Uuid,
    surah: i64,
    stars: i64,
    status: String,
    last_ayah: i64,
    listened_ayahs: i64,
    quiz_done: bool,
    match_done: bool,
    created_at: DateTime<Utc>,
    updated_at: Option<DateTime<Utc>>,
}

const PROGRESS_COLUMNS: &str = "id, surah, stars, status, last_ayah, listened_ayahs, quiz_done, \
    match_done, created_at, updated_at";

fn progress_from_row(r: &DynRow) -> ApiResult<Progress> {
    let surah: i32 = r.try_get("surah")?;
    let stars: i32 = r.try_get("stars")?;
    let last_ayah: i32 = r.try_get("last_ayah")?;
    let listened: i32 = r.try_get("listened_ayahs")?;
    Ok(Progress {
        id: r.try_get("id")?,
        surah: i64::from(surah),
        stars: i64::from(stars),
        status: r.try_get("status")?,
        last_ayah: i64::from(last_ayah),
        listened_ayahs: i64::from(listened),
        quiz_done: r.try_get("quiz_done")?,
        match_done: r.try_get("match_done")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}

fn progress_out(p: &Progress) -> Value {
    json!({
        "surah": p.surah,
        "stars": p.stars,
        "status": p.status,
        "last_ayah": p.last_ayah,
        "listened_ayahs": p.listened_ayahs,
        "quiz_done": p.quiz_done,
        "match_done": p.match_done,
        "updated_at": iso_opt(p.updated_at),
    })
}

/// `_get_or_create_progress` — a new row is inserted with the model
/// defaults (and `updated_at` = now, like SQLAlchemy's default).
async fn get_or_create_progress(db: &Db, user_id: Uuid, surah: i64) -> ApiResult<Progress> {
    let row = db
        .fetch_optional(
            &format!(
                "SELECT {PROGRESS_COLUMNS} FROM children_progress WHERE user_id = ? AND surah = ?"
            ),
            &[user_id.into_arg(), surah.into_arg()],
        )
        .await?;
    if let Some(r) = row {
        return progress_from_row(&r);
    }
    let now = utc_now();
    let p = Progress {
        id: new_id(),
        surah,
        stars: 0,
        status: "not_started".to_string(),
        last_ayah: 1,
        listened_ayahs: 0,
        quiz_done: false,
        match_done: false,
        created_at: now,
        updated_at: Some(now),
    };
    db.execute(
        "INSERT INTO children_progress (id, user_id, surah, stars, status, last_ayah, \
         listened_ayahs, quiz_done, match_done, created_at, updated_at) \
         VALUES (?, ?, ?, 0, 'not_started', 1, 0, FALSE, FALSE, ?, ?)",
        &[
            p.id.into_arg(),
            user_id.into_arg(),
            surah.into_arg(),
            now.into_arg(),
            now.into_arg(),
        ],
    )
    .await?;
    Ok(p)
}

/// Persist a progress row if anything changed (SQLAlchemy only issues
/// the UPDATE — and the `onupdate` timestamp — on a net change).
async fn save_progress(db: &Db, before: &Progress, after: &mut Progress) -> ApiResult<()> {
    if before == after {
        return Ok(());
    }
    let now = utc_now();
    after.updated_at = Some(now);
    db.execute(
        "UPDATE children_progress SET stars = ?, status = ?, last_ayah = ?, listened_ayahs = ?, \
         quiz_done = ?, match_done = ?, updated_at = ? WHERE id = ?",
        &[
            after.stars.into_arg(),
            after.status.clone().into_arg(),
            after.last_ayah.into_arg(),
            after.listened_ayahs.into_arg(),
            after.quiz_done.into_arg(),
            after.match_done.into_arg(),
            now.into_arg(),
            after.id.into_arg(),
        ],
    )
    .await?;
    Ok(())
}

fn refresh_status(p: &mut Progress) {
    p.status = if p.quiz_done && p.match_done {
        "completed".to_string()
    } else {
        "learning".to_string()
    };
}

fn question_type_field(body: &Value) -> ApiResult<String> {
    match body.get("question_type") {
        Some(Value::String(t)) if t == "mcq" || t == "matching" => Ok(t.clone()),
        Some(Value::Null) | None => Err(validation_err("question_type", "field is required")),
        Some(_) => Err(validation_err(
            "question_type",
            "input should be 'mcq' or 'matching'",
        )),
    }
}

/// `POST /api/v1/quran/children/surahs/{surah}/quiz/submit`.
pub async fn submit_quiz(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(surah_s): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let surah = parse_surah_path(&surah_s)?;
    let ctx = authenticate(&state, &headers, "/api/v1/quran/children").await?;
    let parsed = parse_body(&body)?;
    let question_type = question_type_field(&parsed)?;
    let answers: Map<String, Value> = match parsed.get("answers") {
        Some(Value::Object(o)) => o.clone(),
        Some(Value::Null) | None => return Err(validation_err("answers", "field is required")),
        Some(_) => {
            return Err(validation_err(
                "answers",
                "input should be a valid dictionary",
            ))
        }
    };
    validate_surah(surah)?;
    if answers.is_empty() {
        return Err(unprocessable("empty_answers", "پاسخی نفرستاده‌اید"));
    }
    let available = list_questions(&state, surah, Some(question_type.as_str())).await?;
    let mut resolved: Vec<&Value> = Vec::new();
    for qid in answers.keys() {
        match available
            .iter()
            .find(|q| q["id"].as_str() == Some(qid.as_str()))
        {
            Some(q) => resolved.push(q),
            None => return Err(unprocessable("unknown_question", "شناسهٔ سؤال ناشناخته است")),
        }
    }
    let is_mcq = question_type == "mcq";
    let correct = resolved
        .iter()
        .filter(|q| {
            let answer = q["id"].as_str().and_then(|id| answers.get(id));
            if is_mcq {
                score_mcq(q, answer)
            } else {
                score_matching(q, answer)
            }
        })
        .count() as i64;
    let total = resolved.len() as i64;
    let stars = if is_mcq {
        mcq_stars(correct, total)
    } else if total > 0 && correct >= total {
        1
    } else {
        0
    };
    let db = state.db_or_500()?;
    let before = get_or_create_progress(db, ctx.user.id, surah).await?;
    let mut progress = before.clone();
    let already_done = if is_mcq {
        progress.quiz_done
    } else {
        progress.match_done
    };
    let mut stars_added = 0;
    if !already_done && stars > 0 {
        stars_added = stars;
        progress.stars += stars;
        if is_mcq {
            progress.quiz_done = true;
        } else {
            progress.match_done = true;
        }
    }
    refresh_status(&mut progress);
    save_progress(db, &before, &mut progress).await?;
    let question_ids: Vec<Value> = resolved.iter().map(|q| q["id"].clone()).collect();
    db.execute(
        "INSERT INTO children_quiz_attempts (id, user_id, surah, question_type, question_ids, \
         answers, correct_count, total, stars, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        &[
            new_id().into_arg(),
            ctx.user.id.into_arg(),
            surah.into_arg(),
            question_type.clone().into_arg(),
            Value::Array(question_ids).into_arg(),
            Value::Object(answers.clone()).into_arg(),
            correct.into_arg(),
            total.into_arg(),
            stars.into_arg(),
            utc_now().into_arg(),
        ],
    )
    .await?;
    Ok(Json(json!({
        "correct_count": correct,
        "total": total,
        "stars": stars,
        "stars_added": stars_added,
        "completed": progress.status == "completed",
    })))
}

// ---------------------------------------------------------------------------
// Progress and dashboard
// ---------------------------------------------------------------------------

/// `POST /api/v1/quran/children/progress/listen`.
pub async fn record_listen(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let ctx = authenticate(&state, &headers, "/api/v1/quran/children").await?;
    let parsed = parse_body(&body)?;
    let surah = req_int_loose(&parsed, "surah", 1, 114)?;
    let last_ayah = req_int_loose(&parsed, "last_ayah", 1, i64::MAX)?;
    let meta = validate_surah(surah)?;
    if last_ayah > i64::from(meta.ayahs) {
        return Err(unprocessable(
            "ayah_out_of_range",
            "شمارهٔ آیه از سوره بزرگ‌تر است",
        ));
    }
    let db = state.db_or_500()?;
    let before = get_or_create_progress(db, ctx.user.id, surah).await?;
    let mut row = before.clone();
    row.last_ayah = last_ayah;
    row.listened_ayahs = row.listened_ayahs.max(last_ayah);
    refresh_status(&mut row);
    save_progress(db, &before, &mut row).await?;
    Ok(Json(progress_out(&row)))
}

async fn user_progress(db: &Db, user_id: Uuid) -> ApiResult<Vec<Progress>> {
    let rows = db
        .fetch_all(
            &format!(
                "SELECT {PROGRESS_COLUMNS} FROM children_progress WHERE user_id = ? \
                 ORDER BY surah ASC"
            ),
            &[user_id.into_arg()],
        )
        .await?;
    rows.iter().map(progress_from_row).collect()
}

/// `GET /api/v1/quran/children/progress`.
pub async fn get_progress(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let ctx = authenticate(&state, &headers, "/api/v1/quran/children").await?;
    let db = state.db_or_500()?;
    let rows = user_progress(db, ctx.user.id).await?;
    Ok(Json(Value::Array(rows.iter().map(progress_out).collect())))
}

/// `_streak` — (current, best); an active day = any activity that day.
fn streak(active: &HashSet<NaiveDate>, today: NaiveDate) -> (i64, i64) {
    if active.is_empty() {
        return (0, 0);
    }
    let mut current = 0;
    let mut day = today;
    if !active.contains(&day) {
        day = today - chrono::Duration::days(1);
    }
    while active.contains(&day) {
        current += 1;
        day -= chrono::Duration::days(1);
    }
    let mut best = 0;
    let mut run = 0;
    let mut day = *active.iter().min().unwrap_or(&today);
    while day <= today {
        if active.contains(&day) {
            run += 1;
            best = best.max(run);
        } else {
            run = 0;
        }
        day += chrono::Duration::days(1);
    }
    (current, best)
}

/// `_WEEKDAY_FA` — short Persian day labels (Saturday first).
fn weekday_fa(day: NaiveDate) -> &'static str {
    match day.weekday().num_days_from_monday() {
        0 => "د",
        1 => "س",
        2 => "چ",
        3 => "پ",
        4 => "ج",
        5 => "ش",
        _ => "ی",
    }
}

fn surah_names(surah: i64) -> (&'static str, &'static str, i64) {
    match get_surah(surah as i32) {
        Some(m) => (m.name_ar, m.name_en, i64::from(m.ayahs)),
        None => ("", "", 0),
    }
}

/// `GET /api/v1/quran/children/dashboard` — real, traceable stats only.
pub async fn dashboard(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let ctx = authenticate(&state, &headers, "/api/v1/quran/children").await?;
    let db = state.db_or_500()?;
    let today = utc_now().date_naive();
    // Newest first, like `ORDER BY updated_at DESC`.
    let mut rows = user_progress(db, ctx.user.id).await?;
    rows.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
    let attempts = db
        .fetch_all(
            "SELECT created_at FROM children_quiz_attempts WHERE user_id = ?",
            &[ctx.user.id.into_arg()],
        )
        .await?;
    let mut active: HashSet<NaiveDate> = HashSet::new();
    for r in &rows {
        if let Some(u) = r.updated_at {
            active.insert(u.date_naive());
        }
    }
    for a in &attempts {
        let created: Option<DateTime<Utc>> = a.try_get("created_at")?;
        if let Some(c) = created {
            active.insert(c.date_naive());
        }
    }
    let by_surah: HashMap<i64, &Progress> = rows.iter().map(|r| (r.surah, r)).collect();
    let mut today_rows: Vec<&Progress> = rows
        .iter()
        .filter(|r| {
            r.updated_at
                .map(|u| u.date_naive() == today)
                .unwrap_or(false)
        })
        .collect();
    today_rows.sort_by_key(|r| r.surah);
    let today_surahs: Vec<Value> = today_rows
        .iter()
        .map(|r| {
            let (ar, en, _) = surah_names(r.surah);
            json!({ "surah": r.surah, "name_ar": ar, "name_en": en, "stars": r.stars })
        })
        .collect();
    let (streak_current, streak_best) = streak(&active, today);
    let week: Vec<Value> = (0..7)
        .rev()
        .map(|delta| {
            let day = today - chrono::Duration::days(delta);
            json!({
                "date": day.format("%Y-%m-%d").to_string(),
                "label": weekday_fa(day),
                "active": active.contains(&day),
                "is_today": day == today,
            })
        })
        .collect();
    let learning: Vec<&Progress> = rows.iter().filter(|r| r.status == "learning").collect();
    let mut weak = learning.clone();
    weak.sort_by(|a, b| {
        (a.stars, a.updated_at.unwrap_or(a.created_at))
            .cmp(&(b.stars, b.updated_at.unwrap_or(b.created_at)))
    });
    let weak_surahs: Vec<Value> = weak
        .iter()
        .take(5)
        .map(|r| {
            let (ar, en, _) = surah_names(r.surah);
            json!({
                "surah": r.surah,
                "name_ar": ar,
                "name_en": en,
                "stars": r.stars,
                "last_ayah": r.last_ayah,
            })
        })
        .collect();
    let continue_row = learning.first().copied();
    let continue_surah = match continue_row {
        Some(r) => {
            let (ar, en, ayahs) = surah_names(r.surah);
            json!({
                "surah": r.surah,
                "name_ar": ar,
                "name_en": en,
                "ayahs": ayahs,
                "last_ayah": r.last_ayah,
                "stars": r.stars,
            })
        }
        None => Value::Null,
    };
    let continue_juz = continue_row.map(|r| juz_of(r.surah as i32, 1));
    let mut juz_progress = Vec::with_capacity(30);
    for juz in 1..=30 {
        let members: Vec<i64> = SURAHS
            .iter()
            .filter(|m| juz_of(m.number, 1) == juz)
            .map(|m| i64::from(m.number))
            .collect();
        let completed = members
            .iter()
            .filter(|n| {
                by_surah
                    .get(n)
                    .map(|p| p.status == "completed")
                    .unwrap_or(false)
            })
            .count();
        let started = members.iter().filter(|n| by_surah.contains_key(n)).count();
        let state_label = if !members.is_empty() && completed == members.len() {
            "done"
        } else if Some(juz) == continue_juz {
            "current"
        } else if started > 0 {
            "started"
        } else {
            "locked"
        };
        juz_progress.push(json!({
            "juz": juz,
            "total_surahs": members.len(),
            "completed_surahs": completed,
            "started_surahs": started,
            "state": state_label,
        }));
    }
    let total_stars: i64 = rows.iter().map(|r| r.stars).sum();
    let learned_count = rows.iter().filter(|r| r.status == "completed").count();
    let goal_today = today_rows.len() as i64;
    let mut progress_sorted: Vec<&Progress> = rows.iter().collect();
    progress_sorted.sort_by_key(|r| r.surah);
    Ok(Json(json!({
        "total_stars": total_stars,
        "learned_count": learned_count,
        "streak_current": streak_current,
        "streak_best": streak_best,
        "goal_surahs": DAILY_GOAL_SURAHS,
        "goal_today_surahs": goal_today,
        "goal_met": goal_today >= DAILY_GOAL_SURAHS,
        "today_surahs": today_surahs,
        "week": week,
        "weak_surahs": weak_surahs,
        "continue_surah": continue_surah,
        "juz_progress": juz_progress,
        "progress": progress_sorted.iter().map(|r| progress_out(r)).collect::<Vec<_>>(),
    })))
}

// ---------------------------------------------------------------------------
// Offline pack manifests
// ---------------------------------------------------------------------------

fn reciter_known(reciter: &str) -> bool {
    TIMING_RECITERS.iter().any(|(id, _)| *id == reciter)
}

/// `GET /api/v1/quran/children/offline-pack?surah=&reciter=` — the
/// self-hosted text, the surah's full audio file and the word segments
/// when available. Audio is never bundled or mirrored.
pub async fn offline_pack(State(state): State<AppState>, uri: Uri) -> ApiResult<Json<Value>> {
    let params = parse_query(&uri);
    let Some(surah) = query_opt_int(&params, "surah", 1, 114)? else {
        return Err(validation_err("surah", "field is required"));
    };
    let reciter = params
        .get("reciter")
        .cloned()
        .unwrap_or_else(|| "minshawi".to_string());
    validate_surah(surah)?;
    if !reciter_known(&reciter) {
        return Err(unprocessable("unknown_reciter", "قاری شناخته‌شده نیست"));
    }
    let bundle = uthmani_bundle(&state, surah).await?;
    let mut ayahs = Vec::new();
    if let Some(items) = bundle["ayahs"].as_array() {
        for item in items {
            let mut text = String::new();
            if let Some(eds) = item["editions"].as_array() {
                for e in eds {
                    if e["edition"].as_str() == Some(UTHMANI) {
                        text = e["text"].as_str().unwrap_or("").to_string();
                        break;
                    }
                }
            }
            ayahs.push(json!({ "number": item["ayah"].clone(), "text": text }));
        }
    }
    let timing = fetch_live_timing(&reciter, surah).await.ok();
    let audio_url = timing
        .as_ref()
        .and_then(|t| t.get("audio_url").cloned())
        .unwrap_or(Value::Null);
    Ok(Json(json!({
        "surah": surah,
        "reciter": reciter,
        "audio_url": audio_url,
        "timing_available": timing.is_some(),
        "timing": timing,
        "ayahs": ayahs,
    })))
}

/// `GET /api/v1/quran/children/offline-pack/whole-quran?reciter=`.
pub async fn whole_quran_pack(uri: Uri) -> ApiResult<Json<Value>> {
    let params = parse_query(&uri);
    let reciter = params
        .get("reciter")
        .cloned()
        .unwrap_or_else(|| "minshawi".to_string());
    if !reciter_known(&reciter) {
        return Err(unprocessable("unknown_reciter", "قاری شناخته‌شده نیست"));
    }
    let surahs: Vec<Value> = SURAHS
        .iter()
        .map(|m| {
            json!({
                "surah": m.number,
                "name_ar": m.name_ar,
                "pack_url": format!(
                    "/api/v1/quran/children/offline-pack?surah={}&reciter={reciter}",
                    m.number
                ),
            })
        })
        .collect();
    Ok(Json(json!({ "reciter": reciter, "surahs": surahs })))
}

// ---------------------------------------------------------------------------
// CRM question management
// ---------------------------------------------------------------------------

/// `GET /api/v1/admin/quran/children/questions?surah=`.
pub async fn list_admin_questions(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> ApiResult<Json<Value>> {
    let params = parse_query(&uri);
    let surah = query_opt_int(&params, "surah", 1, 114)?;
    admin_ctx(&state, &headers).await?;
    let db = state.db_or_500()?;
    let rows = match surah {
        Some(s) => {
            validate_surah(s)?;
            db.fetch_all(
                "SELECT id, surah, question_type, source, payload, is_active \
                 FROM children_quiz_questions WHERE surah = ? ORDER BY surah ASC, created_at ASC",
                &[s.into_arg()],
            )
            .await?
        }
        None => {
            db.fetch_all(
                "SELECT id, surah, question_type, source, payload, is_active \
                 FROM children_quiz_questions ORDER BY surah ASC, created_at ASC",
                &[],
            )
            .await?
        }
    };
    let out: Result<Vec<Value>, ApiError> =
        rows.iter().map(|r| question_row_json(r, true)).collect();
    Ok(Json(Value::Array(out?)))
}

fn opt_payload(body: &Value) -> ApiResult<Option<Value>> {
    match body.get("payload") {
        None | Some(Value::Null) => Ok(None),
        Some(v @ Value::Object(_)) => Ok(Some(v.clone())),
        Some(_) => Err(validation_err(
            "payload",
            "input should be a valid dictionary",
        )),
    }
}

async fn question_by_id(db: &Db, question_id: Uuid) -> ApiResult<DynRow> {
    db.fetch_optional(
        "SELECT id, surah, question_type, source, payload, is_active \
         FROM children_quiz_questions WHERE id = ?",
        &[question_id.into_arg()],
    )
    .await?
    .ok_or_else(|| ApiError::not_found("question_not_found", "سؤال پیدا نشد"))
}

/// `POST /api/v1/admin/quran/children/questions`.
pub async fn create_question(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let ctx = admin_ctx(&state, &headers).await?;
    let parsed = parse_body(&body)?;
    let surah = req_int_loose(&parsed, "surah", 1, 114)?;
    let question_type = question_type_field(&parsed)?;
    let Some(payload) = opt_payload(&parsed)? else {
        return Err(validation_err("payload", "field is required"));
    };
    let is_active = match parsed.get("is_active") {
        None | Some(Value::Null) => true,
        Some(v) => as_bool(v).ok_or_else(|| validation_err("is_active", "must be a boolean"))?,
    };
    validate_surah(surah)?;
    validate_payload(&question_type, &payload)?;
    let db = state.db_or_500()?;
    let id = new_id();
    let now = utc_now();
    db.execute(
        "INSERT INTO children_quiz_questions (id, surah, question_type, source, payload, \
         is_active, created_by, created_at, updated_at) VALUES (?, ?, ?, 'crm', ?, ?, ?, ?, ?)",
        &[
            id.into_arg(),
            surah.into_arg(),
            question_type.clone().into_arg(),
            payload.clone().into_arg(),
            is_active.into_arg(),
            ctx.user.id.into_arg(),
            now.into_arg(),
            now.into_arg(),
        ],
    )
    .await?;
    Ok(Json(json!({
        "id": id.to_string(),
        "surah": surah,
        "question_type": question_type,
        "source": "crm",
        "payload": payload,
        "is_active": is_active,
    })))
}

/// `PATCH /api/v1/admin/quran/children/questions/{question_id}`.
pub async fn update_question(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(question_id_s): Path<String>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let question_id = parse_path_uuid(&question_id_s, "question_id")?;
    admin_ctx(&state, &headers).await?;
    let parsed = parse_body(&body)?;
    let payload = opt_payload(&parsed)?;
    let is_active = opt_bool_loose(&parsed, "is_active")?;
    let db = state.db_or_500()?;
    let row = question_by_id(db, question_id).await?;
    let question_type: String = row.try_get("question_type")?;
    if let Some(p) = &payload {
        validate_payload(&question_type, p)?;
        db.execute(
            "UPDATE children_quiz_questions SET payload = ?, updated_at = ? WHERE id = ?",
            &[
                p.clone().into_arg(),
                utc_now().into_arg(),
                question_id.into_arg(),
            ],
        )
        .await?;
    }
    if let Some(a) = is_active {
        db.execute(
            "UPDATE children_quiz_questions SET is_active = ?, updated_at = ? WHERE id = ?",
            &[a.into_arg(), utc_now().into_arg(), question_id.into_arg()],
        )
        .await?;
    }
    let row = question_by_id(db, question_id).await?;
    Ok(Json(question_row_json(&row, true)?))
}

/// `DELETE /api/v1/admin/quran/children/questions/{question_id}` — soft
/// delete (deactivate); recorded attempts stay untouched.
pub async fn delete_question(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(question_id_s): Path<String>,
) -> ApiResult<Json<Value>> {
    let question_id = parse_path_uuid(&question_id_s, "question_id")?;
    admin_ctx(&state, &headers).await?;
    let db = state.db_or_500()?;
    question_by_id(db, question_id).await?;
    db.execute(
        "UPDATE children_quiz_questions SET is_active = FALSE, updated_at = ? WHERE id = ?",
        &[utc_now().into_arg(), question_id.into_arg()],
    )
    .await?;
    Ok(Json(json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotate_keeps_answer_index() {
        let opts = vec![lt("a"), lt("b"), lt("c"), lt("d")];
        let (rotated, correct) = rotate(opts, 6);
        assert_eq!(rotated[correct as usize], lt("a"));
        assert_eq!(rotated[0], lt("c"));
    }

    #[test]
    fn first_word_strips_basmala() {
        let text = "بِسْمِ ٱللَّهِ ٱلرَّحْمَٰنِ ٱلرَّحِيمِ الٓمٓ";
        assert_eq!(first_word_of_ayah1(text, 2), "الٓمٓ");
        assert_eq!(first_word_of_ayah1(text, 1), "بِسْمِ");
        assert_eq!(bare("ٱللَّهِ"), "الله");
    }

    #[test]
    fn streak_counts_runs() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let mut active = HashSet::new();
        for d in [0, 1, 2, 5, 6, 7, 8] {
            active.insert(today - chrono::Duration::days(d));
        }
        assert_eq!(streak(&active, today), (3, 4));
        active.remove(&today);
        assert_eq!(streak(&active, today), (2, 4));
    }

    #[test]
    fn weekday_labels() {
        // 2026-12-05 is a Saturday.
        let sat = NaiveDate::from_ymd_opt(2026, 12, 5).unwrap();
        assert_eq!(weekday_fa(sat), "ش");
        assert_eq!(weekday_fa(sat + chrono::Duration::days(1)), "ی");
        assert_eq!(weekday_fa(sat + chrono::Duration::days(6)), "ج");
    }
}
