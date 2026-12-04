//! `ai` queue jobs — port of `app/modules/fatwa/ingestion.py` and
//! `app/modules/fatwa/reindex.py` (P6, ADR-194).
//!
//! - [`run_ingestion`]: extract → normalize → provenance → chunk →
//!   embed → index for one `ingestion_runs` row. Plain async fn: the
//!   library `index-ai` route calls it inline (as Python's library
//!   service does) and the `ai` job wraps it.
//! - [`ingest_knowledge_run`]: the `@register_task("ai")` job body —
//!   reads `stats.run_config` and runs the pipeline.
//! - [`register`]: the registration hook. Any job runtime (the arq
//!   consumer in `arq_worker`, or the native P2 runtime) implements
//!   [`JobRegistrar`] and calls `jobs_ai::register(&mut runtime)`.
//! - [`run_reindex`] / [`reindex_main`]: the `reindex` subcommand.
//!
//! Failure semantics are Python's (Pass 4 / C4): on any error inside the
//! pipeline the run is marked `failed` with `stats.error =
//! "<ExceptionType>: <message>"`, the chunks this run already created
//! are deleted, and the error propagates (the job fails).

use std::{future::Future, path::PathBuf, pin::Pin};

use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::{
    db::{utc_now, IntoArg},
    embeddings::{
        self, chunk_text_paragraphs, identity_matches, py_strip, set_embedding_vec, vector_json,
        Provider, PROJECTION_ID,
    },
    errors::ApiError,
    llm::{py_str, py_truthy},
    AppState,
};

/// A job failure: Python's exception type name and message.
#[derive(Debug, Clone)]
pub struct JobError {
    pub kind: String,
    pub message: String,
}

impl JobError {
    pub fn new(kind: &str, message: impl Into<String>) -> Self {
        Self {
            kind: kind.to_string(),
            message: message.into(),
        }
    }
    fn value(message: impl Into<String>) -> Self {
        Self::new("ValueError", message)
    }
}

impl std::fmt::Display for JobError {
    /// `f"{type(exc).__name__}: {exc}"`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

impl std::error::Error for JobError {}

impl From<ApiError> for JobError {
    fn from(e: ApiError) -> Self {
        JobError::new("DatabaseError", format!("{e:?}"))
    }
}

impl From<embeddings::EmbeddingError> for JobError {
    fn from(e: embeddings::EmbeddingError) -> Self {
        JobError::new("EmbeddingProviderError", e.0)
    }
}

impl From<embeddings::ProviderLookupError> for JobError {
    fn from(e: embeddings::ProviderLookupError) -> Self {
        match e {
            embeddings::ProviderLookupError::Api(a) => a.into(),
            embeddings::ProviderLookupError::Embedding(err) => err.into(),
        }
    }
}

// ---------------------------------------------------------------------------
// Registration hook
// ---------------------------------------------------------------------------

pub type JobFuture = Pin<Box<dyn Future<Output = Result<Value, JobError>> + Send>>;
/// A job body: `(state, positional args, keyword args) -> result`.
pub type JobFn = fn(AppState, Vec<Value>, Map<String, Value>) -> JobFuture;

/// One registered job (Python `@register_task(queue)`).
#[derive(Clone, Copy)]
pub struct JobSpec {
    pub queue: &'static str,
    pub name: &'static str,
    pub run: JobFn,
}

/// What a job runtime implements to receive registrations.
pub trait JobRegistrar {
    fn register(&mut self, spec: JobSpec);
}

impl JobRegistrar for Vec<JobSpec> {
    fn register(&mut self, spec: JobSpec) {
        self.push(spec);
    }
}

fn ingest_job(state: AppState, args: Vec<Value>, kwargs: Map<String, Value>) -> JobFuture {
    Box::pin(async move {
        // `ingest_knowledge_run(ctx, run_id)` — positional or keyword.
        let run_id = args
            .first()
            .cloned()
            .or_else(|| kwargs.get("run_id").cloned())
            .ok_or_else(|| {
                JobError::new(
                    "TypeError",
                    "ingest_knowledge_run() missing 1 required positional argument: 'run_id'",
                )
            })?;
        let run_id = match run_id {
            Value::String(s) => s,
            other => py_str(&other),
        };
        ingest_knowledge_run(&state, &run_id).await
    })
}

/// Register every `ai` queue job.
pub fn register(registrar: &mut dyn JobRegistrar) {
    registrar.register(JobSpec {
        queue: "ai",
        name: "ingest_knowledge_run",
        run: ingest_job,
    });
}

// ---------------------------------------------------------------------------
// Ingestion pipeline
// ---------------------------------------------------------------------------

/// `ingestion.normalize_text`: unify line endings, collapse `[ \t]+`,
/// cap blank-line runs at one, strip.
pub fn ingestion_normalize(raw: &str) -> String {
    let t = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(t.len());
    let mut prev_space = false;
    for c in t.chars() {
        if c == ' ' || c == '\t' {
            if !prev_space {
                out.push(' ');
            }
            prev_space = true;
        } else {
            out.push(c);
            prev_space = false;
        }
    }
    // re.sub(r"\n{3,}", "\n\n", ...)
    let mut collapsed = String::with_capacity(out.len());
    let mut nl = 0usize;
    for c in out.chars() {
        if c == '\n' {
            nl += 1;
        } else {
            if nl > 0 {
                collapsed.push_str(if nl >= 3 { "\n\n" } else { &"\n\n"[..nl] });
            }
            nl = 0;
            collapsed.push(c);
        }
    }
    if nl > 0 {
        collapsed.push_str(if nl >= 3 { "\n\n" } else { &"\n\n"[..nl] });
    }
    py_strip(&collapsed).to_string()
}

/// Lexically normalise a path (`.` / `..`), like `Path.resolve()` for
/// a path that does not exist.
fn lexical_normalize(p: &std::path::Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_path(p: &std::path::Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| lexical_normalize(p))
}

/// `extract_source(source_type, payload)`.
pub fn extract_source(source_type: &str, payload: &Value) -> Result<String, JobError> {
    match source_type {
        "text" | "library_item" => match payload.get("text") {
            Some(Value::String(s)) if !py_strip(s).is_empty() => Ok(s.clone()),
            _ => Err(JobError::value("payload.text خالی است")),
        },
        "file" => {
            let path = match payload.get("file_path") {
                Some(Value::String(s)) => s.clone(),
                None => String::new(),
                Some(other) => {
                    return Err(JobError::new(
                        "TypeError",
                        format!(
                            "unsupported operand type(s) for /: 'PosixPath' and '{}'",
                            match other {
                                Value::Number(_) => "int",
                                Value::Bool(_) => "bool",
                                Value::Array(_) => "list",
                                Value::Object(_) => "dict",
                                _ => "NoneType",
                            }
                        ),
                    ))
                }
            };
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
            let base = resolve_path(&cwd.join("uploads"));
            let target = resolve_path(&base.join(&path));
            // Python: `base not in target.parents and target != base`.
            if !target.starts_with(&base) {
                return Err(JobError::value("مسیر فایل خارج از دایرکتوری مجاز است"));
            }
            let suffix = target
                .extension()
                .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
                .unwrap_or_default();
            if !matches!(suffix.as_str(), ".txt" | ".md" | ".markdown") {
                return Err(JobError::value("فقط فایل متنی (.txt/.md) پشتیبانی می‌شود"));
            }
            match std::fs::read(&target) {
                Ok(bytes) => String::from_utf8(bytes).map_err(|e| {
                    JobError::new(
                        "UnicodeDecodeError",
                        format!("'utf-8' codec can't decode bytes: {e}"),
                    )
                }),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(JobError::new(
                    "FileNotFoundError",
                    format!(
                        "[Errno 2] No such file or directory: '{}'",
                        target.display()
                    ),
                )),
                Err(e) => Err(JobError::new("OSError", e.to_string())),
            }
        }
        other => Err(JobError::value(format!("source_type ناشناخته: {other}"))),
    }
}

/// Arguments of `run_ingestion` besides the run id.
#[derive(Debug, Clone, Default)]
pub struct IngestParams {
    pub source_type: String,
    pub payload: Value,
    pub topic_category: Option<String>,
    pub madhab_scope: Option<String>,
    pub ai_scopes: Vec<String>,
    pub source_citation: Option<Value>,
}

/// `run_ingestion(db, run_id, ...)` → the run's stats.
pub async fn run_ingestion(
    state: &AppState,
    run_id: Uuid,
    params: &IngestParams,
) -> Result<Value, JobError> {
    let db = state.db_or_500()?;
    let exists = db
        .fetch_optional(
            "SELECT id FROM ingestion_runs WHERE id = ?",
            &[run_id.into_arg()],
        )
        .await?;
    if exists.is_none() {
        return Err(JobError::value(format!("ingestion run یافت نشد: {run_id}")));
    }
    db.execute(
        "UPDATE ingestion_runs SET status = 'running', started_at = ? WHERE id = ?",
        &[utc_now().into_arg(), run_id.into_arg()],
    )
    .await?;

    let mut stages = Map::new();
    let mut created: Vec<Uuid> = Vec::new();
    match pipeline(state, run_id, params, &mut stages, &mut created).await {
        Ok(()) => {
            let stats = json!({ "stages": Value::Object(stages) });
            db.execute(
                "UPDATE ingestion_runs SET status = 'done', stats = ?, finished_at = ? WHERE id = ?",
                &[stats.clone().into_arg(), utc_now().into_arg(), run_id.into_arg()],
            )
            .await?;
            Ok(stats)
        }
        Err(err) => {
            let stats = json!({ "stages": Value::Object(stages), "error": err.to_string() });
            for cid in &created {
                if db
                    .execute(
                        "DELETE FROM fiqh_knowledge_chunks WHERE id = ?",
                        &[cid.into_arg()],
                    )
                    .await
                    .is_err()
                {
                    tracing::debug!("ingestion failure cleanup: chunk delete skipped");
                }
            }
            if db
                .execute(
                    "UPDATE ingestion_runs SET status = 'failed', stats = ?, finished_at = ? WHERE id = ?",
                    &[stats.into_arg(), utc_now().into_arg(), run_id.into_arg()],
                )
                .await
                .is_err()
            {
                tracing::error!("ingestion run {run_id}: could not record the failure");
            }
            Err(err)
        }
    }
}

async fn pipeline(
    state: &AppState,
    run_id: Uuid,
    params: &IngestParams,
    stages: &mut Map<String, Value>,
    created: &mut Vec<Uuid>,
) -> Result<(), JobError> {
    let db = state.db_or_500()?;
    let raw = extract_source(&params.source_type, &params.payload)?;
    stages.insert("extract".into(), json!({"chars": raw.chars().count()}));

    let normalized = ingestion_normalize(&raw);
    stages.insert(
        "normalize".into(),
        json!({"chars": normalized.chars().count()}),
    );

    let pick = |key: &str, default: Value| -> Value {
        match params.payload.get(key) {
            Some(v) if py_truthy(v) => v.clone(),
            _ => default,
        }
    };
    let source_ref = json!({
        "type": params.source_type,
        "id": pick("source_id", json!(run_id.to_string())),
        "version": pick("source_version", json!("v1")),
    });
    stages.insert("provenance".into(), source_ref.clone());

    let chunks = chunk_text_paragraphs(&normalized);
    stages.insert("chunk".into(), json!({"count": chunks.len()}));

    // FIX2-03: the same resolution as retrieval.
    let name = embeddings::resolve_provider_name(state).await?;
    let provider = embeddings::get_provider(state, Some(&name)).await?;
    let vectors = provider.embed(&state.client, &chunks).await?;
    let (prov_name, prov_model) = (provider.name(), provider.model());
    stages.insert(
        "embed".into(),
        json!({"provider": prov_name, "model": prov_model, "count": vectors.len()}),
    );

    let scopes = Value::Array(params.ai_scopes.iter().map(|s| json!(s)).collect());
    let mut chunk_ids: Vec<Value> = Vec::new();
    for (text_chunk, vec) in chunks.iter().zip(vectors.iter()) {
        let id = Uuid::new_v4();
        let now = utc_now();
        db.execute(
            "INSERT INTO fiqh_knowledge_chunks (id, chunk_text, embedding, embedding_provider, \
             embedding_model, embedding_projection, source_type, source_ref, source_library_item_ref, \
             source_citation, topic_category, madhab_scope, workflow_status, approved_by, ai_scopes, \
             created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, 'ingested', ?, NULL, ?, ?, ?, 'draft', \
             NULL, ?, ?, ?)",
            &[
                id.into_arg(),
                text_chunk.clone().into_arg(),
                vector_json(vec).into_arg(),
                prov_name.into_arg(),
                prov_model.clone().into_arg(),
                PROJECTION_ID.into_arg(),
                source_ref.clone().into_arg(),
                params.source_citation.clone().into_arg(),
                params.topic_category.clone().into_arg(),
                params.madhab_scope.clone().into_arg(),
                scopes.clone().into_arg(),
                now.into_arg(),
                now.into_arg(),
            ],
        )
        .await?;
        created.push(id);
        set_embedding_vec(db, id, vec).await?;
        chunk_ids.push(json!(id.to_string()));
    }
    stages.insert("index".into(), json!({"chunk_ids": chunk_ids}));
    Ok(())
}

/// The `ai` job `ingest_knowledge_run(ctx, run_id)`.
pub async fn ingest_knowledge_run(state: &AppState, run_id: &str) -> Result<Value, JobError> {
    let rid: Uuid = run_id
        .parse()
        .map_err(|_| JobError::value("badly formed hexadecimal UUID string"))?;
    let db = state.db_or_500()?;
    let Some(row) = db
        .fetch_optional(
            "SELECT source_type, stats FROM ingestion_runs WHERE id = ?",
            &[rid.into_arg()],
        )
        .await?
    else {
        return Ok(json!({"ok": false, "error": "run not found"}));
    };
    let source_type: String = row.try_get("source_type")?;
    let stats: Option<Value> = row.try_get("stats")?;
    // (run.stats or {}).get("run_config") or {}
    let cfg = stats
        .as_ref()
        .and_then(|s| s.get("run_config"))
        .filter(|c| py_truthy(c))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let get_opt_str = |k: &str| -> Option<String> {
        match cfg.get(k) {
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Null) | None => None,
            Some(other) => Some(py_str(other)),
        }
    };
    let payload = cfg
        .get("payload")
        .filter(|p| py_truthy(p))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let ai_scopes: Vec<String> = match cfg.get("ai_scopes") {
        Some(Value::Array(a)) => a.iter().map(py_str).collect(),
        _ => vec![],
    };
    let source_citation = cfg.get("source_citation").filter(|v| !v.is_null()).cloned();
    let params = IngestParams {
        source_type,
        payload,
        topic_category: get_opt_str("topic_category"),
        madhab_scope: get_opt_str("madhab_scope"),
        ai_scopes,
        source_citation,
    };
    let stats = run_ingestion(state, rid, &params).await?;
    Ok(json!({"ok": true, "stats": stats}))
}

// ---------------------------------------------------------------------------
// reindex (reindex.py)
// ---------------------------------------------------------------------------

fn fmt_opt(v: &Value) -> String {
    py_str(v)
}

/// `_print_report`.
pub fn print_report(report: &Value, log: &mut dyn FnMut(&str)) {
    let cur = &report["current"];
    log(&format!(
        "current identity: provider={} model={} projection={} dim={}",
        fmt_opt(&cur["provider"]),
        fmt_opt(&cur["model"]),
        fmt_opt(&cur["projection"]),
        fmt_opt(&cur["dim"])
    ));
    if let Some(groups) = report["groups"].as_array() {
        for g in groups {
            log(&format!(
                "  group provider={} model={} projection={} dim={}: {} chunk(s) {}",
                fmt_opt(&g["provider"]),
                fmt_opt(&g["model"]),
                fmt_opt(&g["projection"]),
                fmt_opt(&g["dim"]),
                fmt_opt(&g["count"]),
                if g["compatible"].as_bool() == Some(true) {
                    "compatible"
                } else {
                    "INCOMPATIBLE"
                }
            ));
        }
    }
    log(&format!(
        "total={} compatible={} incompatible={}",
        fmt_opt(&report["chunks_total"]),
        fmt_opt(&report["chunks_compatible"]),
        fmt_opt(&report["chunks_incompatible"])
    ));
    if report["embedding_vec_checked"].as_bool() == Some(true) {
        log(&format!(
            "embedding_vec checked (PG): {} JSON-compatible chunk(s) missing embedding_vec — included in reindex",
            report["chunks_vec_missing"].as_i64().unwrap_or(0)
        ));
    }
}

/// `_incompatible_ids`.
async fn incompatible_ids(
    state: &AppState,
    current: &embeddings::Identity,
    resume_from: Option<Uuid>,
) -> Result<Vec<Uuid>, ApiError> {
    let db = state.db_or_500()?;
    let rows = embeddings::chunk_identity_rows(db).await?;
    let vec_present = embeddings::pg_vec_presence(db).await?;
    let mut ids = Vec::new();
    for r in rows {
        let ok = identity_matches(
            r.provider.as_deref(),
            r.model.as_deref(),
            r.projection.as_deref(),
            r.dim,
            current,
        );
        let missing = matches!(&vec_present, Some(set) if ok && !set.contains(&r.id));
        if !ok || missing {
            ids.push(r.id);
        }
    }
    ids.sort();
    if let Some(from) = resume_from {
        ids.retain(|id| *id > from);
    }
    Ok(ids)
}

/// Options of `run_reindex`.
#[derive(Debug, Clone)]
pub struct ReindexOptions {
    pub dry_run: bool,
    pub batch_size: usize,
    pub resume_from: Option<Uuid>,
    pub provider_name: Option<String>,
    pub debug: bool,
}

impl Default for ReindexOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            batch_size: 50,
            resume_from: None,
            provider_name: None,
            debug: false,
        }
    }
}

/// `run_reindex(db, ...)` → the result dict (status ok | nothing_to_do |
/// provider_unavailable | error | partial).
pub async fn run_reindex(
    state: &AppState,
    opts: &ReindexOptions,
    log: &mut dyn FnMut(&str),
) -> Result<Value, ApiError> {
    let report = embeddings::chunk_compatibility_report(state).await?;
    print_report(&report, log);
    let current = embeddings::current_identity(state).await?;
    let ids = incompatible_ids(state, &current, opts.resume_from).await?;
    let mut result = json!({
        "status": "ok",
        "dry_run": opts.dry_run,
        "total_incompatible": ids.len(),
        "processed": 0,
        "succeeded": 0,
        "failed": 0,
        "skipped": 0,
        "remaining": ids.len(),
        "failed_ids": [],
        "last_id": null,
    });
    if ids.is_empty() {
        result["status"] = json!("nothing_to_do");
        result["remaining"] = json!(0);
        log("reindex: nothing to do — all chunks match the current identity");
        return Ok(result);
    }
    if opts.dry_run {
        log(&format!(
            "reindex (dry-run): {} chunk(s) would be re-embedded",
            ids.len()
        ));
        result["last_id"] = json!(ids[ids.len() - 1].to_string());
        return Ok(result);
    }

    // Build the provider and run a real probe before any write.
    let probe: Result<Provider, JobError> = async {
        let name = match &opts.provider_name {
            Some(n) => n.clone(),
            None => embeddings::resolve_provider_name(state).await?,
        };
        let provider = embeddings::get_provider(state, Some(&name)).await?;
        provider
            .embed(&state.client, &["reindex availability probe".to_string()])
            .await?;
        Ok(provider)
    }
    .await;
    let provider = match probe {
        Ok(p) => p,
        Err(e) => {
            result["status"] = json!("provider_unavailable");
            result["error"] = json!(e.to_string());
            log(&format!(
                "reindex: provider unavailable — no writes made: {e}"
            ));
            return Ok(result);
        }
    };
    let (prov_name, prov_model) = (provider.name(), provider.model());
    let db = state.db_or_500()?;

    let mut succeeded = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;
    let mut processed = 0usize;
    let mut failed_ids: Vec<Value> = Vec::new();
    let batch_size = opts.batch_size.max(1);
    let run: Result<(), ApiError> = async {
        for batch_ids in ids.chunks(batch_size) {
            let placeholders = vec!["?"; batch_ids.len()].join(", ");
            let args: Vec<crate::db::Arg> = batch_ids.iter().map(|id| id.into_arg()).collect();
            let rows = db
                .fetch_all(
                    &format!(
                        "SELECT id, chunk_text FROM fiqh_knowledge_chunks WHERE id IN ({placeholders})"
                    ),
                    &args,
                )
                .await?;
            let mut by_id: std::collections::HashMap<Uuid, String> = std::collections::HashMap::new();
            for r in rows {
                by_id.insert(r.try_get("id")?, r.try_get("chunk_text")?);
            }
            let ordered: Vec<(Uuid, String)> = batch_ids
                .iter()
                .filter_map(|id| by_id.get(id).map(|t| (*id, t.clone())))
                .collect();
            skipped += batch_ids.len() - ordered.len();
            let texts: Vec<String> = ordered.iter().map(|(_, t)| t.clone()).collect();
            let pairs: Vec<(Uuid, Vec<f64>)> = match provider.embed(&state.client, &texts).await {
                Ok(vectors) => ordered.iter().map(|(id, _)| *id).zip(vectors).collect(),
                Err(_) => {
                    let mut pairs = Vec::new();
                    for (id, text) in &ordered {
                        match provider.embed(&state.client, std::slice::from_ref(text)).await {
                            Ok(mut v) if !v.is_empty() => pairs.push((*id, v.remove(0))),
                            Ok(_) => {
                                failed += 1;
                                failed_ids.push(json!({"id": id.to_string(), "error": "IndexError: list index out of range"}));
                            }
                            Err(e) => {
                                failed += 1;
                                failed_ids.push(json!({
                                    "id": id.to_string(),
                                    "error": format!("EmbeddingProviderError: {}", e.0),
                                }));
                            }
                        }
                    }
                    pairs
                }
            };
            let now = utc_now();
            for (id, vec) in &pairs {
                db.execute(
                    "UPDATE fiqh_knowledge_chunks SET embedding = ?, embedding_provider = ?, \
                     embedding_model = ?, embedding_projection = ?, updated_at = ? WHERE id = ?",
                    &[
                        vector_json(vec).into_arg(),
                        prov_name.into_arg(),
                        prov_model.clone().into_arg(),
                        PROJECTION_ID.into_arg(),
                        now.into_arg(),
                        id.into_arg(),
                    ],
                )
                .await?;
                set_embedding_vec(db, *id, vec).await?;
            }
            succeeded += pairs.len();
            processed = succeeded + failed;
            let last_id = ordered
                .last()
                .map(|(id, _)| *id)
                .unwrap_or(batch_ids[batch_ids.len() - 1]);
            result["last_id"] = json!(last_id.to_string());
            log(&format!(
                "reindex: processed {processed}/{} (last_id={last_id})",
                ids.len()
            ));
        }
        Ok(())
    }
    .await;
    if let Err(e) = run {
        result["status"] = json!("error");
        result["error"] = json!(format!("DatabaseError: {e:?}"));
        if opts.debug {
            return Err(e);
        }
        log(&format!(
            "reindex: FAILED mid-run — checkpoint last_id={} (resume with --resume-from)",
            py_str(&result["last_id"])
        ));
    }
    result["processed"] = json!(processed);
    result["succeeded"] = json!(succeeded);
    result["failed"] = json!(failed);
    result["skipped"] = json!(skipped);
    result["failed_ids"] = Value::Array(failed_ids.clone());
    result["remaining"] =
        json!(ids.len() as i64 - succeeded as i64 - failed as i64 - skipped as i64);
    if result["status"] == json!("ok") && failed > 0 {
        result["status"] = json!("partial");
    }
    log(&format!(
        "reindex: done — {succeeded} chunk(s) re-embedded (succeeded={succeeded} failed={failed} skipped={skipped} remaining={} last_id={})",
        py_str(&result["remaining"]),
        py_str(&result["last_id"])
    ));
    for item in &failed_ids {
        log(&format!(
            "reindex: failed chunk {}: {}",
            py_str(&item["id"]),
            py_str(&item["error"])
        ));
    }
    Ok(result)
}

const REINDEX_USAGE: &str = "usage: reindex [-h] [--report] [--dry-run] [--batch-size BATCH_SIZE] [--resume-from RESUME_FROM] [--debug] [--provider PROVIDER]";

/// `python -m app.modules.fatwa.reindex` → `maturidi-api-rs reindex`.
/// Returns the process exit code (0 ok, 1 error/partial, 2 provider
/// unavailable or usage error — argparse's code).
pub async fn reindex_main(state: &AppState, argv: &[String]) -> i32 {
    let mut report_only = false;
    let mut opts = ReindexOptions::default();
    let mut i = 0;
    let usage_err = |msg: String| {
        eprintln!("{REINDEX_USAGE}");
        eprintln!("reindex: error: {msg}");
        2
    };
    while i < argv.len() {
        let a = argv[i].as_str();
        let (flag, inline) = match a.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (a, None),
        };
        let mut take_value = |name: &str| -> Result<String, i32> {
            if let Some(v) = inline.clone() {
                return Ok(v);
            }
            i += 1;
            argv.get(i)
                .cloned()
                .ok_or_else(|| usage_err(format!("argument {name}: expected one argument")))
        };
        match flag {
            "-h" | "--help" => {
                println!("{REINDEX_USAGE}");
                return 0;
            }
            "--report" => report_only = true,
            "--dry-run" => opts.dry_run = true,
            "--debug" => opts.debug = true,
            "--batch-size" => {
                let v = match take_value("--batch-size") {
                    Ok(v) => v,
                    Err(c) => return c,
                };
                match v.trim().parse::<i64>() {
                    Ok(n) => opts.batch_size = n.max(1) as usize,
                    Err(_) => {
                        return usage_err(format!(
                            "argument --batch-size: invalid int value: '{v}'"
                        ))
                    }
                }
            }
            "--resume-from" => {
                let v = match take_value("--resume-from") {
                    Ok(v) => v,
                    Err(c) => return c,
                };
                match v.parse::<Uuid>() {
                    Ok(u) => opts.resume_from = Some(u),
                    Err(_) => {
                        return usage_err(format!(
                            "argument --resume-from: invalid UUID for --resume-from: '{v}'"
                        ))
                    }
                }
            }
            "--provider" => {
                let v = match take_value("--provider") {
                    Ok(v) => v,
                    Err(c) => return c,
                };
                opts.provider_name = Some(v);
            }
            other => return usage_err(format!("unrecognized arguments: {other}")),
        }
        i += 1;
    }
    let mut out = |line: &str| println!("{line}");
    if report_only {
        return match embeddings::chunk_compatibility_report(state).await {
            Ok(r) => {
                print_report(&r, &mut out);
                0
            }
            Err(e) => {
                eprintln!("reindex FAILED: {e:?}");
                1
            }
        };
    }
    let result = match run_reindex(state, &opts, &mut out).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("reindex FAILED mid-run: {e:?}");
            return 1;
        }
    };
    match result["status"].as_str() {
        Some("provider_unavailable") => {
            eprintln!(
                "reindex FAILED: embedding provider unavailable — {}",
                py_str(&result["error"])
            );
            2
        }
        Some("error") => {
            eprintln!(
                "reindex FAILED mid-run: {} — checkpoint last_id={} (resume with --resume-from)",
                py_str(&result["error"]),
                py_str(&result["last_id"])
            );
            1
        }
        Some("partial") => {
            eprintln!(
                "reindex PARTIAL: succeeded={} failed={} — see failed chunk list above",
                py_str(&result["succeeded"]),
                py_str(&result["failed"])
            );
            1
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_matches_python() {
        assert_eq!(
            ingestion_normalize("a\r\n\r\n\r\n\r\nb  \t c\rd \n"),
            "a\n\nb c\nd"
        );
        assert_eq!(ingestion_normalize("x\n\ny"), "x\n\ny");
    }

    #[test]
    fn registers_ingest_job() {
        let mut v: Vec<JobSpec> = Vec::new();
        register(&mut v);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].queue, "ai");
        assert_eq!(v[0].name, "ingest_knowledge_run");
    }

    #[test]
    fn extract_rejects_escape_and_suffix() {
        let e = extract_source("file", &json!({"file_path": "../../etc/passwd"})).unwrap_err();
        assert_eq!(e.message, "مسیر فایل خارج از دایرکتوری مجاز است");
        let e = extract_source("file", &json!({"file_path": "a.pdf"})).unwrap_err();
        assert_eq!(e.message, "فقط فایل متنی (.txt/.md) پشتیبانی می‌شود");
        let e = extract_source("nope", &json!({})).unwrap_err();
        assert_eq!(e.to_string(), "ValueError: source_type ناشناخته: nope");
        let e = extract_source("text", &json!({"text": "  "})).unwrap_err();
        assert_eq!(e.to_string(), "ValueError: payload.text خالی است");
    }
}
