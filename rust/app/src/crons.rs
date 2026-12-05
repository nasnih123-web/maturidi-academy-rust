//! The three ARQ crons of the original repo, ported (ADR-190):
//!
//! | arq name | queue | schedule (UTC) | original |
//! |---|---|---|---|
//! | `islamic-calendar-daily` | notifications | 00:05:00.123456 daily | `content/calendar_tasks.py` → `cms_service.run_islamic_calendar_cycle` |
//! | `task-due-soon` | notifications | 00/06/12/18:00:00.123456 | `projects/due_cron.py` → `service.run_task_due_soon_cycle` |
//! | `build-status-sync` | analytics | every even minute, :00.123456 | `admin/builds_tasks.py` → `builds_service.sync_build_requests` |
//!
//! Each returns the same dict the Python coroutine returned (arq does not
//! keep cron results — `keep_result=0` — so it is only logged).

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::db::{Db, IntoArg};
use crate::errors::ApiError;
use crate::pyjson::{self, PyJson};
use crate::Config;

pub const CALENDAR_ACTIVE_KEY: &str = "cms.calendar.active";
pub const CALENDAR_DEFAULT_THEME_KEY: &str = "cms.calendar.default_theme_id";

/// `emit_event(..., source_client=…)` — the crons emit with
/// `source_client="cron"`.
pub async fn emit_event_from(
    db: &Db,
    aggregate_type: &str,
    aggregate_id: &str,
    event_type: &str,
    payload: Value,
    source_client: &str,
) -> Result<(), ApiError> {
    db.execute(
        "INSERT INTO domain_events (event_id, idempotency_key, aggregate_type, aggregate_id, \
         event_type, payload, schema_version, source_client, created_at, retry_count) \
         VALUES (?, NULL, ?, ?, ?, ?, 1, ?, ?, 0)",
        &[
            Uuid::new_v4().into_arg(),
            aggregate_type.into_arg(),
            aggregate_id.into_arg(),
            event_type.into_arg(),
            payload.into_arg(),
            source_client.into_arg(),
            Utc::now().into_arg(),
        ],
    )
    .await?;
    Ok(())
}

fn default_distribution() -> Value {
    json!({ "web": true, "mobile": false, "desktop": false, "telegram": false })
}

/// `_in_window(starts_at, ends_at, now)` — `None` is open.
fn in_window(
    starts_at: Option<DateTime<Utc>>,
    ends_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> bool {
    !(starts_at.is_some_and(|s| s > now) || ends_at.is_some_and(|e| e < now))
}

/// `hijri_month_day(day)` — public for the cron tests.
pub fn hijri_for(day: NaiveDate) -> (i32, i32) {
    crate::hijri::hijri_month_day(day).unwrap_or((1, 1))
}

/// `run_islamic_calendar_cycle(db, today)`.
pub async fn run_islamic_calendar_cycle(
    db: &Db,
    config: &Config,
    today: Option<NaiveDate>,
) -> Result<Value, ApiError> {
    let today = today.unwrap_or_else(|| Utc::now().date_naive());
    let now = Utc::now();
    let (month, day) = crate::hijri::hijri_month_day(today).unwrap_or((1, 1));
    let mut published: Vec<String> = Vec::new();

    // 1) auto-publish today's events.
    let candidates = db
        .fetch_all(
            "SELECT id, workflow_status, needs_admin_confirmation, version, theme_id, \
             CASE WHEN distribution IS NULL THEN 1 ELSE 0 END AS dist_null \
             FROM islamic_events WHERE hijri_month = ? AND hijri_day = ? AND auto_publish = ? \
             AND workflow_status IN ('draft', 'in_review', 'approved')",
            &[
                (month as i64).into_arg(),
                (day as i64).into_arg(),
                true.into_arg(),
            ],
        )
        .await?;
    for row in candidates {
        let id: Uuid = row.try_get("id")?;
        let status: String = row.try_get("workflow_status")?;
        let needs_confirmation: bool = row.try_get("needs_admin_confirmation")?;
        if needs_confirmation && status != "approved" {
            continue; // waiting for an admin from the CRM
        }
        let version: Option<i64> = row.try_get("version")?;
        let theme_id: Option<Uuid> = row.try_get("theme_id")?;
        let dist_null: i64 = row.try_get("dist_null")?;
        // draft → in_review → approved → published (the remaining §9 steps).
        if dist_null == 1 {
            db.execute(
                "UPDATE islamic_events SET workflow_status = 'published', version = ?, \
                 distribution = ?, updated_at = ? WHERE id = ?",
                &[
                    (version.unwrap_or(0) + 1).into_arg(),
                    default_distribution().into_arg(),
                    now.into_arg(),
                    id.into_arg(),
                ],
            )
            .await?;
        } else {
            db.execute(
                "UPDATE islamic_events SET workflow_status = 'published', version = ?, \
                 updated_at = ? WHERE id = ?",
                &[
                    (version.unwrap_or(0) + 1).into_arg(),
                    now.into_arg(),
                    id.into_arg(),
                ],
            )
            .await?;
        }
        emit_event_from(
            db,
            "islamic_event",
            &id.to_string(),
            "islamic_event.auto_published",
            json!({
                "hijri_month": month,
                "hijri_day": day,
                "theme_id": theme_id.map(|t| t.to_string()),
            }),
            "cron",
        )
        .await?;
        published.push(id.to_string());
    }

    // 2) the occasion theme: today's published, themed event whose
    // window is open (oldest first).
    let themed = db
        .fetch_all(
            "SELECT id, theme_id, starts_at, ends_at FROM islamic_events \
             WHERE hijri_month = ? AND hijri_day = ? AND workflow_status = 'published' \
             AND theme_id IS NOT NULL ORDER BY created_at ASC",
            &[(month as i64).into_arg(), (day as i64).into_arg()],
        )
        .await?;
    let mut candidate: Option<(Uuid, Uuid)> = None;
    for row in themed {
        let starts_at: Option<DateTime<Utc>> = row.try_get("starts_at")?;
        let ends_at: Option<DateTime<Utc>> = row.try_get("ends_at")?;
        if in_window(starts_at, ends_at, now) {
            candidate = Some((row.try_get("id")?, row.try_get("theme_id")?));
            break;
        }
    }

    let raw = crate::settings::get_setting(db, config, CALENDAR_ACTIVE_KEY).await?;
    let active: Value = match raw.as_deref() {
        Some(r) if !r.is_empty() => serde_json::from_str(r).map_err(|_| ApiError::internal())?,
        _ => json!({}),
    };
    let active_event_id: Option<String> = active
        .get("event_id")
        .and_then(Value::as_str)
        .map(str::to_string);

    let theme = match candidate {
        Some((cid, ctheme)) if Some(cid.to_string()) != active_event_id => {
            let activated_at = crate::dispatcher::py_isoformat(&now);
            let stored = pyjson::dumps(&PyJson::Dict(vec![
                ("event_id".into(), PyJson::str(cid.to_string())),
                ("theme_id".into(), PyJson::str(ctheme.to_string())),
                ("activated_at".into(), PyJson::str(&activated_at)),
            ]));
            crate::settings::stage_setting(db, config, CALENDAR_ACTIVE_KEY, &stored).await?;
            emit_event_from(
                db,
                "islamic_event",
                &cid.to_string(),
                "islamic_event.theme_activated",
                json!({ "theme_id": ctheme.to_string() }),
                "cron",
            )
            .await?;
            json!({
                "action": "activated",
                "event_id": cid.to_string(),
                "theme_id": ctheme.to_string(),
                "activated_at": activated_at,
            })
        }
        None if active_event_id.as_deref().is_some_and(|s| !s.is_empty()) => {
            let active_id = active_event_id.clone().unwrap_or_default();
            let default_theme =
                crate::settings::get_setting(db, config, CALENDAR_DEFAULT_THEME_KEY).await?;
            let theme_value = default_theme.clone().filter(|s| !s.is_empty());
            let stored = pyjson::dumps(&PyJson::Dict(vec![
                ("event_id".into(), PyJson::Null),
                ("theme_id".into(), PyJson::opt_str(theme_value.as_deref())),
                ("activated_at".into(), PyJson::Null),
            ]));
            crate::settings::stage_setting(db, config, CALENDAR_ACTIVE_KEY, &stored).await?;
            emit_event_from(
                db,
                "islamic_event",
                &active_id,
                "islamic_event.theme_reverted",
                json!({ "theme_id": default_theme }),
                "cron",
            )
            .await?;
            json!({
                "action": "reverted",
                "event_id": Value::Null,
                "theme_id": theme_value,
                "activated_at": Value::Null,
            })
        }
        _ => {
            json!({ "action": "unchanged", "event_id": active.get("event_id").cloned().unwrap_or(Value::Null) })
        }
    };
    // bump_settings_version([...]) is process-local in Python: in the
    // worker process it reached nobody, so there is nothing to bump here.
    Ok(json!({
        "date": today.format("%Y-%m-%d").to_string(),
        "hijri": { "month": month, "day": day },
        "published": published,
        "theme": theme,
    }))
}

/// `task-due-soon` → `service.run_task_due_soon_cycle(db).model_dump()`.
pub async fn run_task_due_soon(db: &Db, config: &Config) -> Result<Value, ApiError> {
    let (scanned, notified) =
        crate::routes_projects::run_task_due_soon_cycle(db, config, Utc::now()).await?;
    Ok(json!({ "scanned": scanned, "notified": notified }))
}

// --- build-status-sync (port of builds_service.sync_build_requests) --------

pub const GITHUB_API_BASE: &str = "https://api.github.com";
const PROVIDER_GITHUB: &str = "github_actions";

/// `map_run_status(run)`.
pub fn map_run_status(run: &Value) -> Option<&'static str> {
    match run.get("status").and_then(Value::as_str) {
        Some("queued") => Some("queued"),
        Some("in_progress" | "waiting" | "pending" | "requested") => Some("running"),
        Some("completed") => Some(
            if run.get("conclusion").and_then(Value::as_str) == Some("success") {
                "completed"
            } else {
                "failed"
            },
        ),
        _ => None,
    }
}

fn parse_github_ts(v: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(v)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

/// `str(run.get("id", ""))` — GitHub ids are JSON ints.
fn run_id_str(run: &Value) -> String {
    match run.get("id") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(Value::Bool(b)) => if *b { "True" } else { "False" }.to_string(),
        Some(other) => other.to_string(),
    }
}

/// `pick_run_for_request(runs, dispatched_at, claimed_run_ids)`.
pub fn pick_run_for_request<'a>(
    runs: &'a [Value],
    dispatched_at: DateTime<Utc>,
    claimed: &std::collections::HashSet<String>,
) -> Option<&'a Value> {
    let threshold = dispatched_at - chrono::Duration::seconds(60);
    runs.iter()
        .filter(|run| {
            let id = run_id_str(run);
            if id.is_empty() || claimed.contains(&id) {
                return false;
            }
            run.get("created_at")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .and_then(parse_github_ts)
                .is_some_and(|c| c >= threshold)
        })
        .min_by_key(|run| {
            run.get("created_at")
                .and_then(Value::as_str)
                .and_then(parse_github_ts)
        })
}

#[derive(Debug, Clone)]
struct BuildReq {
    id: Uuid,
    platform: String,
    status: String,
    provider_run_id: Option<String>,
    provider_run_url: Option<String>,
    artifact_name: Option<String>,
    dispatched_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
}

/// `_apply_run(db, req, run)` on the in-memory row; true = changed.
fn apply_run(req: &mut BuildReq, run: &Value) -> bool {
    let mut changed = false;
    let run_id = run_id_str(run);
    if !run_id.is_empty() && req.provider_run_id.as_deref() != Some(run_id.as_str()) {
        req.provider_run_id = Some(run_id);
        changed = true;
    }
    if let Some(url) = run
        .get("html_url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if req.provider_run_url.as_deref() != Some(url) {
            req.provider_run_url = Some(url.to_string());
            changed = true;
        }
    }
    if let Some(mapped) = map_run_status(run) {
        if mapped != req.status {
            req.status = mapped.to_string();
            changed = true;
        }
    }
    if matches!(req.status.as_str(), "completed" | "failed") && req.finished_at.is_none() {
        req.finished_at = Some(Utc::now());
        changed = true;
    }
    changed
}

async fn gh_get(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    path: &str,
    query: &[(&str, &str)],
) -> Result<Value, String> {
    let resp = client
        .get(format!("{}{}", base.trim_end_matches('/'), path))
        .query(query)
        .timeout(std::time::Duration::from_secs(20))
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .header("User-Agent", "maturidi-academy-builds")
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("status {}", resp.status()));
    }
    // A JSON decode error is not an httpx.HTTPError in Python either:
    // here it is treated as an empty body (the row is left unchanged).
    Ok(resp.json::<Value>().await.unwrap_or(Value::Null))
}

fn workflow_for(platform: &str) -> Option<&'static str> {
    match platform {
        "android" | "ios" => Some("mobile.yml"),
        "desktop" => Some("desktop.yml"),
        _ => None,
    }
}

/// `sync_build_requests(db, limit=50)` against `base` (the GitHub API
/// root; tests point it at a mock).
pub async fn sync_build_requests(
    db: &Db,
    client: &reqwest::Client,
    base: &str,
) -> Result<Value, ApiError> {
    let token = std::env::var("GITHUB_DISPATCH_TOKEN")
        .unwrap_or_default()
        .trim()
        .to_string();
    let repo = std::env::var("GITHUB_REPO")
        .unwrap_or_default()
        .trim()
        .to_string();
    if token.is_empty() || repo.is_empty() {
        return Ok(json!({ "provider_configured": false, "checked": 0, "updated": 0 }));
    }
    let rows = db
        .fetch_all(
            "SELECT id, platform, status, provider_run_id, provider_run_url, artifact_name, \
             dispatched_at, finished_at FROM build_requests \
             WHERE provider = ? AND status IN ('queued', 'running') \
             ORDER BY created_at ASC LIMIT 50",
            &[PROVIDER_GITHUB.into_arg()],
        )
        .await?;
    let mut reqs = Vec::with_capacity(rows.len());
    for row in &rows {
        reqs.push(BuildReq {
            id: row.try_get("id")?,
            platform: row.try_get("platform")?,
            status: row.try_get("status")?,
            provider_run_id: row.try_get("provider_run_id")?,
            provider_run_url: row.try_get("provider_run_url")?,
            artifact_name: row.try_get("artifact_name")?,
            dispatched_at: row.try_get("dispatched_at")?,
            finished_at: row.try_get("finished_at")?,
        });
    }
    let checked = reqs.len();
    let mut updated = 0;
    // Python mutates the ORM rows and commits once at the end, so a row
    // touched before a later HTTP error in the same iteration is still
    // written (only `changed` stays false). The Rust port keeps the
    // same split: `dirty` (persist) vs `changed` (count).
    let mut dirty: Vec<BuildReq> = Vec::new();
    for mut req in reqs {
        let before = req.clone();
        let changed = match req.provider_run_id.clone() {
            Some(run_id) if !run_id.is_empty() => {
                match gh_get(
                    client,
                    base,
                    &token,
                    &format!("/repos/{repo}/actions/runs/{run_id}"),
                    &[],
                )
                .await
                {
                    Ok(run) => {
                        let mut changed = apply_run(&mut req, &run);
                        if matches!(req.status.as_str(), "completed" | "failed")
                            && req.artifact_name.is_none()
                        {
                            match gh_get(
                                client,
                                base,
                                &token,
                                &format!("/repos/{repo}/actions/runs/{run_id}/artifacts"),
                                &[],
                            )
                            .await
                            {
                                Ok(art) => {
                                    let first = art
                                        .get("artifacts")
                                        .and_then(Value::as_array)
                                        .and_then(|a| a.first().cloned());
                                    if let Some(first) = first {
                                        let name = match first.get("name") {
                                            Some(Value::String(s)) => s.clone(),
                                            Some(Value::Null) | None => String::new(),
                                            Some(v) => v.to_string(),
                                        };
                                        req.artifact_name =
                                            if name.is_empty() { None } else { Some(name) };
                                        changed = true;
                                    }
                                }
                                Err(err) => {
                                    // httpx.HTTPError: retried next cycle.
                                    tracing::debug!("build sync: artifacts fetch failed: {err}");
                                    changed = false;
                                }
                            }
                        }
                        changed
                    }
                    Err(err) => {
                        tracing::debug!("build sync: GitHub call failed: {err}");
                        false
                    }
                }
            }
            _ => {
                // _match_and_apply_run
                match (req.dispatched_at, workflow_for(&req.platform)) {
                    (None, _) => false,
                    (Some(_), None) => {
                        // KeyError in Python: the whole cron run fails, nothing commits.
                        return Err(ApiError::internal());
                    }
                    (Some(dispatched_at), Some(workflow)) => {
                        match gh_get(
                            client,
                            base,
                            &token,
                            &format!("/repos/{repo}/actions/workflows/{workflow}/runs"),
                            &[("event", "workflow_dispatch"), ("per_page", "20")],
                        )
                        .await
                        {
                            Ok(data) => {
                                let runs: Vec<Value> = data
                                    .get("workflow_runs")
                                    .and_then(Value::as_array)
                                    .cloned()
                                    .unwrap_or_default();
                                let claimed_rows = db
                                    .fetch_all(
                                        "SELECT provider_run_id FROM build_requests \
                                         WHERE provider_run_id IS NOT NULL AND id != ?",
                                        &[req.id.into_arg()],
                                    )
                                    .await?;
                                let mut claimed: std::collections::HashSet<String> = claimed_rows
                                    .iter()
                                    .filter_map(|r| {
                                        r.try_get::<Option<String>, _>("provider_run_id")
                                            .ok()
                                            .flatten()
                                    })
                                    .filter(|s| !s.is_empty())
                                    .collect();
                                // Rows matched earlier in this same run are not
                                // committed yet in Python either, but the ORM
                                // autoflushes them before this SELECT.
                                for d in &dirty {
                                    if d.id != req.id {
                                        if let Some(r) = &d.provider_run_id {
                                            claimed.insert(r.clone());
                                        }
                                    }
                                }
                                match pick_run_for_request(&runs, dispatched_at, &claimed) {
                                    Some(run) => {
                                        let run = run.clone();
                                        apply_run(&mut req, &run)
                                    }
                                    None => false,
                                }
                            }
                            Err(err) => {
                                tracing::debug!("build sync: GitHub call failed: {err}");
                                false
                            }
                        }
                    }
                }
            }
        };
        if changed {
            updated += 1;
        }
        let touched = req.status != before.status
            || req.provider_run_id != before.provider_run_id
            || req.provider_run_url != before.provider_run_url
            || req.artifact_name != before.artifact_name
            || req.finished_at != before.finished_at;
        if touched {
            dirty.push(req);
        }
    }
    for req in &dirty {
        db.execute(
            "UPDATE build_requests SET status = ?, provider_run_id = ?, provider_run_url = ?, \
             artifact_name = ?, finished_at = ? WHERE id = ?",
            &[
                req.status.clone().into_arg(),
                req.provider_run_id.clone().into_arg(),
                req.provider_run_url.clone().into_arg(),
                req.artifact_name.clone().into_arg(),
                req.finished_at.into_arg(),
                req.id.into_arg(),
            ],
        )
        .await?;
    }
    Ok(json!({ "provider_configured": true, "checked": checked, "updated": updated }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_and_pick_match_python() {
        assert_eq!(map_run_status(&json!({"status": "queued"})), Some("queued"));
        assert_eq!(
            map_run_status(&json!({"status": "waiting"})),
            Some("running")
        );
        assert_eq!(
            map_run_status(&json!({"status": "completed", "conclusion": "success"})),
            Some("completed")
        );
        assert_eq!(
            map_run_status(&json!({"status": "completed", "conclusion": "cancelled"})),
            Some("failed")
        );
        assert_eq!(map_run_status(&json!({"status": "weird"})), None);
        let dispatched = parse_github_ts("2026-12-04T10:00:00Z").unwrap();
        let runs = vec![
            json!({"id": 1, "created_at": "2026-12-04T09:58:00Z"}),
            json!({"id": 2, "created_at": "2026-12-04T10:00:30Z"}),
            json!({"id": 3, "created_at": "2026-12-04T09:59:30Z"}),
        ];
        let mut claimed = std::collections::HashSet::new();
        assert_eq!(
            pick_run_for_request(&runs, dispatched, &claimed).unwrap()["id"],
            3
        );
        claimed.insert("3".to_string());
        assert_eq!(
            pick_run_for_request(&runs, dispatched, &claimed).unwrap()["id"],
            2
        );
    }

    #[test]
    fn window_is_open_on_none() {
        let now = Utc::now();
        assert!(in_window(None, None, now));
        assert!(!in_window(
            Some(now + chrono::Duration::seconds(1)),
            None,
            now
        ));
        assert!(!in_window(
            None,
            Some(now - chrono::Duration::seconds(1)),
            now
        ));
    }
}
