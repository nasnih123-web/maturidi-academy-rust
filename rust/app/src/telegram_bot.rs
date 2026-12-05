//! Telegram Bot API client — port of `app/modules/telegram/bot_service.py`
//! (python-telegram-bot 22.8) over plain HTTPS JSON with reqwest
//! (ADR-192).
//!
//! Hard rules kept from Python:
//! - the token comes only from the `telegram.bot_token` platform
//!   setting (encrypted secret); it is never logged, never put in an
//!   error, never audited. reqwest errors carry the request URL — which
//!   contains the token — so every error is logged `without_url()`.
//! - every call degrades honestly: no token → `None`/`false`; a network
//!   error or a Bot API `ok: false` → `None`/`false`, logged.
//! - no business logic here: send / delete / answer callback, and the
//!   review keyboard.
//!
//! The base URL is `Config::telegram_api_base` (`TELEGRAM_API_BASE`,
//! default `https://api.telegram.org`), so tests point it at a mock.

use std::time::Duration;

use serde_json::{json, Value};

use crate::{db::Db, errors::ApiError, settings::get_setting, Config};

/// python-telegram-bot's HTTPXRequest defaults: 5 s connect/read/write
/// (pool 1 s); one bound for the whole call here.
const BOT_TIMEOUT: Duration = Duration::from_secs(10);

/// The fallback button labels (`_DEFAULT_REVIEW_LABELS`).
fn review_labels(locale: &str) -> (&'static str, &'static str) {
    match locale {
        "ar" => ("✅ اعتماد", "❌ رفض"),
        "en" => ("✅ Approve", "❌ Reject"),
        _ => ("✅ تأیید", "❌ رد"),
    }
}

/// `_get_token` — the trimmed, non-empty bot token, or `None`.
pub async fn get_token(db: &Db, config: &Config) -> Result<Option<String>, ApiError> {
    let token = get_setting(db, config, "telegram.bot_token").await?;
    Ok(token
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty()))
}

/// A chat id as python-telegram-bot sends it: `str | int` as given.
/// Targets are stored as strings (`@channel`, `-100…`); PTB passes the
/// string through unchanged.
fn chat_id_value(chat_id: &str) -> Value {
    Value::String(chat_id.to_string())
}

/// One Bot API call: `POST {base}/bot{token}/{method}` with a JSON
/// body. `Some(result)` only on HTTP success with `ok: true`.
async fn call(
    client: &reqwest::Client,
    config: &Config,
    token: &str,
    method: &str,
    body: &Value,
) -> Option<Value> {
    let url = format!(
        "{}/bot{}/{}",
        config.telegram_api_base.trim_end_matches('/'),
        token,
        method
    );
    let resp = match client
        .post(&url)
        .timeout(BOT_TIMEOUT)
        .json(body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            tracing::error!("telegram {method} failed: {}", err.without_url());
            return None;
        }
    };
    let status = resp.status();
    let parsed: Value = match resp.json().await {
        Ok(v) => v,
        Err(err) => {
            tracing::error!(
                "telegram {method} failed: bad response ({status}): {}",
                err.without_url()
            );
            return None;
        }
    };
    if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
        let desc = parsed
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        tracing::error!("telegram {method} failed: {status} {desc}");
        return None;
    }
    Some(parsed.get("result").cloned().unwrap_or(Value::Null))
}

/// `send_message` — returns the message id, or `None` (no token, or
/// the send failed). `disable_web_page_preview=True` is the PTB 22
/// `link_preview_options={"is_disabled": true}`.
pub async fn send_message(
    db: &Db,
    config: &Config,
    client: &reqwest::Client,
    chat_id: &str,
    text: &str,
    reply_markup: Option<Value>,
    parse_mode: Option<&str>,
) -> Result<Option<i64>, ApiError> {
    let Some(token) = get_token(db, config).await? else {
        tracing::info!("telegram disabled or token missing — message not sent");
        return Ok(None);
    };
    let mut body = json!({
        "chat_id": chat_id_value(chat_id),
        "text": text,
        "link_preview_options": {"is_disabled": true},
    });
    if let Some(pm) = parse_mode {
        body["parse_mode"] = json!(pm);
    }
    if let Some(markup) = reply_markup {
        body["reply_markup"] = markup;
    }
    let result = call(client, config, &token, "sendMessage", &body).await;
    Ok(result
        .as_ref()
        .and_then(|r| r.get("message_id"))
        .and_then(Value::as_i64))
}

/// `delete_message` — `true` only when Telegram confirmed it.
pub async fn delete_message(
    db: &Db,
    config: &Config,
    client: &reqwest::Client,
    chat_id: &str,
    message_id: i64,
) -> Result<bool, ApiError> {
    let Some(token) = get_token(db, config).await? else {
        return Ok(false);
    };
    let body = json!({ "chat_id": chat_id_value(chat_id), "message_id": message_id });
    Ok(call(client, config, &token, "deleteMessage", &body)
        .await
        .is_some())
}

/// `answer_callback_query` — stops the button's spinner in Telegram.
pub async fn answer_callback_query(
    db: &Db,
    config: &Config,
    client: &reqwest::Client,
    callback_query_id: &str,
    text: Option<&str>,
) -> Result<bool, ApiError> {
    let Some(token) = get_token(db, config).await? else {
        return Ok(false);
    };
    let mut body = json!({ "callback_query_id": callback_query_id });
    if let Some(t) = text {
        body["text"] = json!(t);
    }
    Ok(call(client, config, &token, "answerCallbackQuery", &body)
        .await
        .is_some())
}

/// `build_review_keyboard` — inline approve/reject buttons; the
/// callback data stays short (`tg:<nonce>`, Telegram's 64-byte cap).
pub fn build_review_keyboard(approve_nonce: &str, reject_nonce: &str, locale: &str) -> Value {
    let (approve, reject) = review_labels(locale);
    json!({
        "inline_keyboard": [[
            {"text": approve, "callback_data": format!("tg:{approve_nonce}")},
            {"text": reject, "callback_data": format!("tg:{reject_nonce}")},
        ]]
    })
}

/// Python `html.escape(s, quote=False)`.
pub fn html_escape_noquote(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Python `str.format(**kwargs)` for the review/publish templates:
/// `{{`/`}}` escapes, `{name}` replaced from `vars`; any other field
/// (unknown name, format spec, positional, unbalanced brace) is an
/// error, like `KeyError`/`IndexError`/`ValueError`.
#[allow(clippy::result_unit_err)]
pub fn py_format(tpl: &str, vars: &[(&str, &str)]) -> Result<String, ()> {
    let mut out = String::new();
    let mut chars = tpl.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' => {
                if chars.peek() == Some(&'{') {
                    chars.next();
                    out.push('{');
                    continue;
                }
                let mut name = String::new();
                let mut closed = false;
                for n in chars.by_ref() {
                    if n == '}' {
                        closed = true;
                        break;
                    }
                    name.push(n);
                }
                if !closed {
                    return Err(());
                }
                match vars.iter().find(|(k, _)| *k == name) {
                    Some((_, v)) => out.push_str(v),
                    None => return Err(()),
                }
            }
            '}' => {
                if chars.peek() == Some(&'}') {
                    chars.next();
                    out.push('}');
                } else {
                    return Err(());
                }
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

/// `send_fatwa_review_request` — the review notice with the inline
/// approve/reject keyboard, sent with `parse_mode=HTML`. `title` and
/// `excerpt` are user input and HTML-escaped (SEC-17-05). A policy
/// template for the locale (or `fa`) is `str.format`ted with them; a
/// template that does not format raises in Python (the hook swallows
/// it), so it is an `Err` here too.
#[allow(clippy::too_many_arguments)]
pub async fn send_fatwa_review_request(
    db: &Db,
    config: &Config,
    client: &reqwest::Client,
    chat_id: &str,
    title: &str,
    excerpt: &str,
    approve_nonce: &str,
    reject_nonce: &str,
    template: Option<&Value>,
    locale: &str,
) -> Result<Option<i64>, ApiError> {
    let title = html_escape_noquote(title);
    let excerpt = html_escape_noquote(excerpt);
    let tpl = template
        .and_then(|t| {
            t.get(locale)
                .filter(|v| py_truthy(v))
                .or_else(|| t.get("fa").filter(|v| py_truthy(v)))
        })
        .cloned();
    let text = match tpl {
        Some(Value::String(tpl)) => py_format(&tpl, &[("title", &title), ("excerpt", &excerpt)])
            .map_err(|_| ApiError::internal())?,
        // A non-string truthy template: Python's `tpl.format` raises
        // AttributeError, swallowed by the hook.
        Some(_) => return Err(ApiError::internal()),
        None => format!(
            "📝 درخواست بازبینی فتوا\n\n<b>{title}</b>\n\n{excerpt}\n\nلطفاً تأیید یا رد کنید:"
        ),
    };
    let keyboard = build_review_keyboard(approve_nonce, reject_nonce, locale);
    send_message(
        db,
        config,
        client,
        chat_id,
        &text,
        Some(keyboard),
        Some("HTML"),
    )
    .await
}

/// Python truthiness of a JSON value.
pub fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_like_python() {
        let v = [("title", "T"), ("excerpt", "E")];
        assert_eq!(py_format("{title}: {excerpt}", &v).unwrap(), "T: E");
        assert_eq!(py_format("{{x}} {title}", &v).unwrap(), "{x} T");
        assert!(py_format("{url}", &v).is_err());
        assert!(py_format("{title", &v).is_err());
        assert!(py_format("a } b", &v).is_err());
    }

    #[test]
    fn escape_and_keyboard() {
        assert_eq!(html_escape_noquote("<b>&\"'"), "&lt;b&gt;&amp;\"'");
        let kb = build_review_keyboard("a1", "b2", "en");
        assert_eq!(kb["inline_keyboard"][0][0]["callback_data"], json!("tg:a1"));
        assert_eq!(kb["inline_keyboard"][0][1]["text"], json!("❌ Reject"));
        let kb = build_review_keyboard("a1", "b2", "xx");
        assert_eq!(kb["inline_keyboard"][0][0]["text"], json!("✅ تأیید"));
    }
}
