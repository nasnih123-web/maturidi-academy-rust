//! Jobs of the ARQ `telegram` queue (ADR-192) — port of
//! `app/modules/telegram/jobs.py` and `import_service.py`.
//!
//! Plain async functions; [`register`] is the registration hook the
//! queue runtime (`arq_worker::default_registry`) calls, the
//! `@register_task("telegram")` of the Python module.
//!
//! - `telegram_publish_message(published_id)` — `send_pending`, the
//!   idempotent send of one `telegram_published` row (the retry route
//!   re-enqueues the same job).
//! - `telegram_import_channel(channel, limit, actor_id)` — the channel
//!   archive import (`run_import`): flood-wait backoff (min(wait+1,
//!   300) s, at most 3 retries per read), the §7 upload filter on every
//!   file, items created `in_review` with `source_type=telegram_import`
//!   and `source_ref={origin: "telegram", channel, message_id}`, never
//!   auto-published, idempotent per (channel, message_id).

use std::collections::HashSet;

use axum::http::StatusCode;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::arq_worker::{JobCall, JobError, Registry};
use crate::audit::log_audit;
use crate::db::{Db, IntoArg};
use crate::errors::ApiError;
use crate::routes_library::{create_imported_item, validate_upload_content, UploadOrigin};
use crate::telegram_mtproto::{self as mtproto, MtError, MtMessage, MtprotoClient};
use crate::AppState;

pub const MAX_FLOOD_WAIT_S: u64 = 300;
pub const FLOOD_MAX_RETRIES: u32 = 3;

/// `@register_task("telegram")` for both jobs.
pub fn register(r: &mut Registry) {
    r.register(
        "telegram",
        "telegram_publish_message",
        telegram_publish_message,
    );
    r.register(
        "telegram",
        "telegram_import_channel",
        telegram_import_channel,
    );
}

/// `telegram_publish_message(ctx, *, published_id)`.
pub async fn telegram_publish_message(state: AppState, call: JobCall) -> Result<Value, JobError> {
    let raw = call.kw_str("published_id")?;
    let id: Uuid = raw.parse().map_err(|_| {
        JobError::new(
            "ValueError",
            format!("badly formed hexadecimal UUID string: {raw}"),
        )
    })?;
    Ok(crate::routes_telegram::send_pending(&state, id).await?)
}

/// `telegram_import_channel(ctx, *, channel, limit, actor_id)`.
pub async fn telegram_import_channel(state: AppState, call: JobCall) -> Result<Value, JobError> {
    let channel = call.kw_str("channel")?;
    let limit = call.kw_int("limit")?;
    let raw = call.kw_str("actor_id")?;
    let actor_id: Uuid = raw.parse().map_err(|_| {
        JobError::new(
            "ValueError",
            format!("badly formed hexadecimal UUID string: {raw}"),
        )
    })?;
    Ok(run_import(&state, &channel, limit, actor_id, None).await?)
}

/// `_EXT_KIND` in insertion order (the guess for a name without an
/// extension takes the first extension of the kind).
const EXT_KIND: &[(&str, &str)] = &[
    (".mp4", "video"),
    (".webm", "video"),
    (".mov", "video"),
    (".mkv", "video"),
    (".mp3", "audio"),
    (".wav", "audio"),
    (".ogg", "audio"),
    (".m4a", "audio"),
    (".flac", "audio"),
    (".pdf", "pdf"),
    (".mm", "mindmap"),
    (".json", "mindmap"),
    (".xmind", "mindmap"),
];

/// `_detect_kind` — extension first, then the MIME family.
pub fn detect_kind(file_name: Option<&str>, mime_type: Option<&str>) -> Option<&'static str> {
    if let Some(name) = file_name {
        if let Some(pos) = name.rfind('.') {
            let ext = format!(".{}", name[pos + 1..].to_lowercase());
            if let Some((_, k)) = EXT_KIND.iter().find(|(e, _)| *e == ext) {
                return Some(k);
            }
        }
    }
    if let Some(mt) = mime_type {
        let mt = mt.to_lowercase();
        if mt.starts_with("video/") {
            return Some("video");
        }
        if mt.starts_with("audio/") {
            return Some("audio");
        }
        if mt == "application/pdf" {
            return Some("pdf");
        }
    }
    None
}

/// Python `str.isspace` for one character (`str.strip()` with no
/// argument): Unicode `White_Space` plus the C0 separators
/// U+001C..U+001F, which Python also counts.
fn py_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Python `str.splitlines()` (no `keepends`): splits on `\n`, `\r`,
/// `\r\n`, `\v`, `\f`, U+001C..U+001E, U+0085, U+2028, U+2029; an
/// empty string has no lines.
fn py_splitlines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut it = s.char_indices().peekable();
    while let Some((i, c)) = it.next() {
        let brk = matches!(
            c,
            '\n' | '\r'
                | '\u{0b}'
                | '\u{0c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if brk {
            out.push(&s[start..i]);
            let mut end = i + c.len_utf8();
            if c == '\r' {
                if let Some(&(j, '\n')) = it.peek() {
                    it.next();
                    end = j + 1;
                }
            }
            start = end;
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// `_title_for` — first line of the stripped text (200 chars) when it
/// is non-empty after stripping, else the file name, else
/// `Telegram message <id>`. Python `str.strip`/`splitlines` semantics;
/// a text that is all whitespace makes Python's
/// `"".splitlines()[0]` raise `IndexError`, which aborts the whole
/// import (it is outside `_process_message`'s try) — `Err` here.
pub fn title_for(msg: &MtMessage) -> Result<String, ApiError> {
    if let Some(text) = msg.text.as_deref().filter(|t| !t.is_empty()) {
        let Some(first) = py_splitlines(text.trim_matches(py_isspace))
            .first()
            .copied()
        else {
            tracing::error!(
                "telegram import: IndexError in _title_for for message {} (whitespace-only text)",
                msg.id
            );
            return Err(ApiError::internal());
        };
        let first = first.trim_matches(py_isspace);
        if !first.is_empty() {
            return Ok(first.chars().take(200).collect());
        }
    }
    if let Some(name) = msg.file_name.as_deref().filter(|n| !n.is_empty()) {
        return Ok(name.chars().take(200).collect());
    }
    Ok(format!("Telegram message {}", msg.id))
}

fn mt_to_api(e: MtError) -> ApiError {
    tracing::error!("telegram mtproto: {e}");
    ApiError::internal()
}

/// `(channel, message_id)` of every `telegram_import` item — the
/// `_already_imported` lookup, read once (JSON on both SQLite and PG).
async fn imported_keys(db: &Db) -> Result<HashSet<(String, i64)>, ApiError> {
    let rows = db
        .fetch_all(
            "SELECT source_ref FROM library_items WHERE source_type = 'telegram_import'",
            &[],
        )
        .await?;
    let mut out = HashSet::new();
    for r in rows {
        let v: Option<Value> = r.try_get("source_ref")?;
        let Some(v) = v else { continue };
        let channel = match v.get("channel") {
            Some(Value::String(s)) => s.clone(),
            _ => continue,
        };
        let mid = match v.get("message_id") {
            Some(Value::Number(n)) => n.as_i64(),
            Some(Value::String(s)) => s.trim().parse().ok(),
            _ => None,
        };
        if let Some(mid) = mid {
            out.insert((channel, mid));
        }
    }
    Ok(out)
}

/// `_iter_messages_with_backoff`.
async fn read_with_backoff(
    client: &mut dyn MtprotoClient,
    channel: &str,
    limit: usize,
) -> Result<Vec<MtMessage>, ApiError> {
    let mut retries = 0u32;
    loop {
        match client.iter_messages(channel, limit).await {
            Ok(msgs) => return Ok(msgs),
            Err(MtError::FloodWait(secs)) => {
                retries += 1;
                let wait = (u64::from(secs) + 1).min(MAX_FLOOD_WAIT_S);
                tracing::warn!(
                    "telegram flood-wait: sleeping {wait}s (attempt {retries}/{FLOOD_MAX_RETRIES})"
                );
                if retries > FLOOD_MAX_RETRIES {
                    return Err(ApiError::new(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "telegram_flood_wait",
                        "محدودیت نرخ تلگرام؛ بعداً دوباره تلاش کنید",
                    ));
                }
                tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            }
            Err(e) => return Err(mt_to_api(e)),
        }
    }
}

/// `run_import` — from the job, or directly with a client (tests).
pub async fn run_import(
    state: &AppState,
    channel: &str,
    limit: i64,
    actor_id: Uuid,
    client: Option<Box<dyn MtprotoClient>>,
) -> Result<Value, ApiError> {
    let db = state.db_or_500()?;
    let actor = db
        .fetch_optional("SELECT id FROM users WHERE id = ?", &[actor_id.into_arg()])
        .await?;
    if actor.is_none() {
        return Err(ApiError::not_found(
            "actor_not_found",
            "کاربر اجراکننده یافت نشد",
        ));
    }
    let owns_client = client.is_none();
    let mut client = match client {
        Some(c) => c,
        None => {
            let (api_id, api_hash) =
                crate::routes_telegram::telethon_creds(db, &state.config).await?;
            let session =
                crate::settings::get_setting(db, &state.config, "telegram.session").await?;
            let Some(session) = session.filter(|s| !s.is_empty()) else {
                return Err(ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "telegram_not_connected",
                    "حساب تلگرام متصل نیست؛ اول از /connect وارد شوید",
                ));
            };
            let mut c = mtproto::create_client(Some(session), api_id as i32, api_hash);
            c.connect().await.map_err(mt_to_api)?;
            let authorized = c.is_user_authorized().await.map_err(mt_to_api)?;
            if !authorized {
                c.disconnect().await;
                return Err(ApiError::new(
                    StatusCode::UNAUTHORIZED,
                    "telegram_unauthorized",
                    "session تلگرام نامعتبر است",
                ));
            }
            c
        }
    };

    let mut stats: Vec<(&'static str, i64)> = vec![
        ("imported", 0),
        ("duplicate", 0),
        ("no_media", 0),
        ("unsupported_kind", 0),
        ("rejected_security", 0),
        ("download_failed", 0),
        ("failed", 0),
    ];
    let mut errors: Vec<Value> = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();
    let result: Result<(), ApiError> = async {
        let messages = read_with_backoff(client.as_mut(), channel, limit.max(0) as usize).await?;
        let mut imported = imported_keys(db).await?;
        for msg in &messages {
            if !seen.insert(msg.id) {
                continue;
            }
            let outcome = process_message(
                state,
                db,
                client.as_mut(),
                channel,
                msg,
                actor_id,
                &mut imported,
            )
            .await?;
            if let Some(slot) = stats.iter_mut().find(|(k, _)| *k == outcome) {
                slot.1 += 1;
            }
            if outcome == "failed" {
                errors.push(json!({ "message_id": msg.id }));
            }
        }
        Ok(())
    }
    .await;
    if owns_client {
        client.disconnect().await;
    }
    result?;

    let mut audit_values = serde_json::Map::new();
    audit_values.insert("channel".into(), json!(channel));
    audit_values.insert("limit".into(), json!(limit));
    for (k, v) in &stats {
        audit_values.insert((*k).into(), json!(v));
    }
    log_audit(
        db,
        Some(actor_id),
        "admin",
        "telegram.import.completed",
        "telegram_import",
        Some(channel),
        None,
        Some(Value::Object(audit_values)),
        None,
        None,
    )
    .await?;
    let mut out = serde_json::Map::new();
    out.insert("channel".into(), json!(channel));
    for (k, v) in &stats {
        out.insert((*k).into(), json!(v));
    }
    out.insert("errors".into(), Value::Array(errors));
    Ok(Value::Object(out))
}

/// `_process_message` — the stats key for one message.
async fn process_message(
    state: &AppState,
    db: &Db,
    client: &mut dyn MtprotoClient,
    channel: &str,
    msg: &MtMessage,
    actor_id: Uuid,
    imported: &mut HashSet<(String, i64)>,
) -> Result<&'static str, ApiError> {
    if imported.contains(&(channel.to_string(), msg.id)) {
        return Ok("duplicate");
    }
    if !msg.has_media {
        return Ok("no_media");
    }
    let Some(kind) = detect_kind(msg.file_name.as_deref(), msg.mime_type.as_deref()) else {
        return Ok("unsupported_kind");
    };
    let content = match client.download_media_bytes(msg).await {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("telegram media download failed for {}: {e}", msg.id);
            return Ok("download_failed");
        }
    };
    if content.is_empty() {
        return Ok("download_failed");
    }
    let mut filename = msg
        .file_name
        .clone()
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| format!("telegram_{}", msg.id));
    if !filename.contains('.') {
        let guess = EXT_KIND
            .iter()
            .find(|(_, k)| *k == kind)
            .map(|(e, _)| *e)
            .unwrap_or("");
        filename.push_str(guess);
    }
    if validate_upload_content(kind, Some(&filename), &content).is_err() {
        return Ok("rejected_security");
    }
    let title = title_for(msg)?;
    match create_imported_item(
        state,
        db,
        kind,
        json!({"fa": title, "ar": title, "en": title}),
        content,
        filename,
        actor_id,
        UploadOrigin {
            initial_status: "in_review",
            source_type: "telegram_import",
            source_ref: Some(json!({
                "origin": "telegram",
                "channel": channel,
                "message_id": msg.id,
            })),
        },
    )
    .await
    {
        Ok(_) => {
            imported.insert((channel.to_string(), msg.id));
            Ok("imported")
        }
        Err(e) => {
            tracing::error!("telegram import: create_item failed for {}: {e}", msg.id);
            Ok("failed")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds() {
        assert_eq!(detect_kind(Some("a.MP4"), None), Some("video"));
        assert_eq!(detect_kind(Some("a.jpg"), Some("image/jpeg")), None);
        assert_eq!(detect_kind(None, Some("audio/ogg")), Some("audio"));
        assert_eq!(detect_kind(Some("x"), Some("application/pdf")), Some("pdf"));
        assert_eq!(detect_kind(Some("m.xmind"), None), Some("mindmap"));
    }

    #[test]
    fn titles() {
        let mut m = MtMessage {
            id: 7,
            text: Some("  first line \nsecond".into()),
            file_name: Some("f.pdf".into()),
            mime_type: None,
            file_size: None,
            has_media: true,
            raw: None,
            media_bytes: None,
        };
        assert_eq!(title_for(&m).unwrap(), "first line");
        // Python splitlines also breaks on \r, \x0b, U+2028 …
        m.text = Some("\u{1f} alpha\rbeta".into());
        assert_eq!(title_for(&m).unwrap(), "alpha");
        m.text = Some("a\u{2028}b".into());
        assert_eq!(title_for(&m).unwrap(), "a");
        // … and an all-whitespace text raises IndexError in Python.
        m.text = Some(" \n\t ".into());
        assert!(title_for(&m).is_err());
        m.text = Some(String::new());
        assert_eq!(title_for(&m).unwrap(), "f.pdf");
        m.text = None;
        assert_eq!(title_for(&m).unwrap(), "f.pdf");
        m.file_name = None;
        assert_eq!(title_for(&m).unwrap(), "Telegram message 7");
    }
}
