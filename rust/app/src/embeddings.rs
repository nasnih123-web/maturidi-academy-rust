//! Embedding providers + hybrid retrieval — port of
//! `app/modules/fatwa/embeddings.py` (P5, ADR-193).
//!
//! Three providers, resolved exactly like Python's
//! `resolve_provider_name` / `get_embedding_provider`:
//!
//! - **`hash`** — the deterministic hashing trick over word trigrams
//!   (SHA-256 → dimension + sign, L2-normalised). dev/test only.
//! - **`local_model`** — `sentence-transformers/paraphrase-multilingual-
//!   MiniLM-L12-v2`, run natively: the model repo's own
//!   `onnx/model.onnx` + `tokenizer.json` at a pinned revision
//!   ([`LOCAL_MODEL_REVISION`]) through ONNX Runtime (`ort`) and the
//!   `tokenizers` crate. Same pipeline as sentence-transformers'
//!   `encode(..., normalize_embeddings=True)`: truncation to 128 tokens,
//!   batches of 32, attention-masked mean pooling, L2 normalisation —
//!   then the same [`fit_dim`] folding to the stored 256 dims. The model
//!   directory is `EMBEDDING_MODEL_DIR` (default `/opt/models/
//!   paraphrase-multilingual-MiniLM-L12-v2`); it is loaded lazily on the
//!   first embed and inference runs in `spawn_blocking`.
//! - **`external_api`** — `POST ai.embedding_endpoint` with
//!   `{"model", "input"}` and an optional bearer key; the answer must be
//!   `{"embeddings": [[...], ...]}`, one vector per input.
//!
//! Resolution: an explicit `ai.embedding_provider` setting (raw value,
//! JSON-decoded when quoted); unset → `hash` when `APP_ENV=dev`,
//! `local_model` everywhere else (Python's `get_settings().is_dev` is
//! `app_env == "dev"`).
//!
//! Retrieval (`ChunkIndex.search`): on Postgres (Backend A) the
//! candidates come from the database — semantic with pgvector `<=>` on
//! `embedding_vec`, restricted to the query's embedding identity, and
//! lexical with pg_trgm `word_similarity` — each `LIMIT top_k*3`; any
//! error in the vector query falls back to the Backend B full scan
//! (SQLite always uses Backend B). The final score is always
//! `lexical_score + semantic` computed here.
//!
//! Text helpers follow Python's `str` semantics exactly: whitespace is
//! `str.isspace()` (which `re`'s `\s`, `str.split()` and `str.strip()`
//! all use), lengths are code points.

use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    db::{Arg, Db, IntoArg},
    errors::ApiError,
    settings::get_setting,
    AppState,
};

pub const EMBEDDING_DIM: usize = 256;
pub const PROJECTION_ID: &str = "folding-v1";
pub const HASH_PROVIDER: &str = "hash";
pub const HASH_MODEL: &str = "hash-trigram-v1";
pub const LOCAL_PROVIDER: &str = "local_model";
pub const LOCAL_MODEL: &str = "sentence-transformers/paraphrase-multilingual-MiniLM-L12-v2";
pub const EXTERNAL_PROVIDER: &str = "external_api";

/// The pinned Hugging Face revision of [`LOCAL_MODEL`] whose
/// `onnx/model.onnx` and `tokenizer.json` the Dockerfile downloads
/// (sha256-checked) into `EMBEDDING_MODEL_DIR`.
pub const LOCAL_MODEL_REVISION: &str = "e8f8c211226b894fcb81acc59f3b34ba3efd5f42";
/// sentence-transformers `max_seq_length` of the model (sentence_bert_config.json).
pub const LOCAL_MAX_SEQ_LEN: usize = 128;
/// sentence-transformers `encode()` default batch size.
const LOCAL_BATCH: usize = 32;
pub const DEFAULT_MODEL_DIR: &str = "/opt/models/paraphrase-multilingual-MiniLM-L12-v2";

/// States RAG may read (§9, §10) — never draft.
pub const RAG_READABLE_STATUSES: &[&str] = &["approved", "published"];

pub const AI_SCOPES: &[&str] = &[
    "fatwa",
    "assistant",
    "quiz",
    "verification",
    "semantic_search",
];

// ---------------------------------------------------------------------------
// Python `str` whitespace semantics
// ---------------------------------------------------------------------------

/// `str.isspace()` for one code point (CPython `Py_UNICODE_ISSPACE`):
/// U+0009–U+000D, U+001C–U+001F, U+0020, U+0085, U+00A0, U+1680,
/// U+2000–U+200A, U+2028, U+2029, U+202F, U+205F, U+3000. Unlike
/// Rust's `char::is_whitespace`, it includes U+001C–U+001F.
pub fn py_isspace(c: char) -> bool {
    matches!(
        c,
        '\u{09}'..='\u{0d}'
            | '\u{1c}'..='\u{20}'
            | '\u{85}'
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
    )
}

/// `str.split()` (no separator).
pub fn py_split(s: &str) -> Vec<&str> {
    s.split(py_isspace).filter(|w| !w.is_empty()).collect()
}

/// `str.strip()` (no argument).
pub fn py_strip(s: &str) -> &str {
    s.trim_matches(py_isspace)
}

/// `re.sub(r"\s+", " ", s)`.
fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for c in s.chars() {
        if py_isspace(c) {
            if !in_ws {
                out.push(' ');
            }
            in_ws = true;
        } else {
            out.push(c);
            in_ws = false;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Text tools
// ---------------------------------------------------------------------------

/// `_normalize`: strip, drop Arabic diacritics U+064B–U+0652 and
/// U+0670, unify ي→ی and ك→ک, then collapse whitespace runs to one
/// space. The strip runs FIRST (Python order), so a diacritic after a
/// trailing space leaves that space in place.
pub fn normalize_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in py_strip(text).chars() {
        if ('\u{064b}'..='\u{0652}').contains(&c) || c == '\u{0670}' {
            continue;
        }
        match c {
            'ي' => out.push('ی'),
            'ك' => out.push('ک'),
            _ => out.push(c),
        }
    }
    collapse_ws(&out)
}

/// `_trigrams`: character trigrams of `"  {normalized}  "`; a string
/// shorter than 3 code points yields itself (never, given the padding).
fn trigrams(text: &str) -> HashSet<String> {
    let padded = format!("  {}  ", normalize_text(text));
    let chars: Vec<char> = padded.chars().collect();
    let mut out = HashSet::new();
    if chars.len() >= 3 {
        for w in chars.windows(3) {
            out.insert(w.iter().collect());
        }
    } else {
        out.insert(padded);
    }
    out
}

/// `lexical_score`: |A∩B| / |A| over character trigrams, in [0, 1].
pub fn lexical_score(query: &str, document: &str) -> f64 {
    let q = trigrams(query);
    if q.is_empty() {
        return 0.0;
    }
    let d = trigrams(document);
    let inter = q.intersection(&d).count();
    inter as f64 / q.len() as f64
}

/// `cosine_similarity`, clipped to [0, 1]; 0.0 on empty / mismatched /
/// zero-norm inputs.
pub fn cosine_similarity(a: &[f64], b: &[f64]) -> f64 {
    if a.is_empty() || b.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let dot: f64 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let na: f64 = a.iter().map(|x| x * x).sum::<f64>().sqrt();
    let nb: f64 = b.iter().map(|x| x * x).sum::<f64>().sqrt();
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    (dot / (na * nb)).clamp(0.0, 1.0)
}

/// `HashEmbeddingProvider.embed` for one text: every trigram of
/// `<word>` picks a dimension from the first 4 SHA-256 bytes and a sign
/// from the 5th; L2-normalised at the end.
pub fn hash_embed(text: &str) -> Vec<f64> {
    let mut vec = vec![0.0f64; EMBEDDING_DIM];
    let normalized = normalize_text(text);
    for word in py_split(&normalized) {
        let padded: Vec<char> = format!("<{word}>").chars().collect();
        if padded.len() < 3 {
            continue;
        }
        for tri in padded.windows(3) {
            let s: String = tri.iter().collect();
            let h = Sha256::digest(s.as_bytes());
            let idx = (u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as usize) % EMBEDDING_DIM;
            vec[idx] += if h[4] & 1 == 1 { 1.0 } else { -1.0 };
        }
    }
    let norm: f64 = vec.iter().map(|x| x * x).sum::<f64>().sqrt();
    if norm == 0.0 {
        vec
    } else {
        vec.iter().map(|x| x / norm).collect()
    }
}

/// `fit_dim` (FIX2-03, "folding-v1"): component j is added to slot
/// `j % 256`, then L2-normalised. Shorter vectors are zero-padded.
pub fn fit_dim(vec: &[f64]) -> Vec<f64> {
    let mut out = vec![0.0f64; EMBEDDING_DIM];
    for (j, x) in vec.iter().enumerate() {
        out[j % EMBEDDING_DIM] += *x;
    }
    let norm: f64 = out.iter().map(|x| x * x).sum::<f64>().sqrt();
    if norm == 0.0 {
        out
    } else {
        out.iter().map(|x| x / norm).collect()
    }
}

// ---------------------------------------------------------------------------
// Chunking (`chunk_text_paragraphs`)
// ---------------------------------------------------------------------------

/// `re.split(r"\n\s*\n", text)`: a match starts at a `\n`, swallows the
/// whitespace run greedily and backtracks to its LAST `\n`; whitespace
/// after that last newline stays at the start of the next part.
fn split_paragraphs(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut parts: Vec<String> = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\n' {
            let mut j = i + 1;
            let mut last_nl: Option<usize> = None;
            while j < chars.len() && py_isspace(chars[j]) {
                if chars[j] == '\n' {
                    last_nl = Some(j);
                }
                j += 1;
            }
            if let Some(end) = last_nl {
                parts.push(chars[start..i].iter().collect());
                start = end + 1;
                i = end + 1;
                continue;
            }
        }
        i += 1;
    }
    parts.push(chars[start..].iter().collect());
    parts
}

/// `re.split(r"(?<=[.!?؟。])\s+", p)`.
fn split_sentences(p: &str) -> Vec<String> {
    let chars: Vec<char> = p.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < chars.len() {
        if py_isspace(chars[i]) && i > 0 && matches!(chars[i - 1], '.' | '!' | '?' | '؟' | '。') {
            out.push(chars[start..i].iter().collect());
            let mut j = i;
            while j < chars.len() && py_isspace(chars[j]) {
                j += 1;
            }
            start = j;
            i = j;
            continue;
        }
        i += 1;
    }
    out.push(chars[start..].iter().collect());
    out
}

fn word_count(s: &str) -> usize {
    py_split(s).len()
}

/// `chunk_text_paragraphs(text, max_words=500, overlap_words=50,
/// min_words=20)`: accumulate paragraphs to ~500 words with a 50-word
/// overlap; over-long paragraphs break at sentence ends.
pub fn chunk_text_paragraphs(text: &str) -> Vec<String> {
    chunk_text_paragraphs_with(text, 500, 50, 20)
}

pub fn chunk_text_paragraphs_with(
    text: &str,
    max_words: usize,
    overlap_words: usize,
    min_words: usize,
) -> Vec<String> {
    if text.is_empty() || py_strip(text).is_empty() {
        return vec![];
    }
    let paragraphs: Vec<String> = split_paragraphs(text)
        .into_iter()
        .map(|p| py_strip(&p).to_string())
        .filter(|p| !p.is_empty())
        .collect();
    let mut units: Vec<String> = Vec::new();
    for p in &paragraphs {
        if word_count(p) <= max_words {
            units.push(p.clone());
        } else {
            let mut buf: Vec<String> = Vec::new();
            for s in split_sentences(p) {
                buf.push(s);
                let total: usize = buf.iter().map(|x| word_count(x)).sum();
                if total >= max_words {
                    units.push(buf.join(" "));
                    buf = Vec::new();
                }
            }
            if !buf.is_empty() {
                units.push(buf.join(" "));
            }
        }
    }
    let mut chunks: Vec<String> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut current_words = 0usize;
    for u in &units {
        let w = word_count(u);
        if !current.is_empty() && current_words + w > max_words {
            let text_chunk = current.join("\n\n");
            let words = py_split(&text_chunk);
            if words.len() >= min_words {
                chunks.push(text_chunk.clone());
            }
            // Python `split()[-overlap_words:]` (overlap 0 → the whole list).
            let tail: &[&str] = if overlap_words == 0 || words.len() <= overlap_words {
                &words[..]
            } else {
                &words[words.len() - overlap_words..]
            };
            current = if tail.is_empty() {
                vec![]
            } else {
                vec![tail.join(" ")]
            };
            current_words = tail.len();
        }
        current.push(u.clone());
        current_words += w;
    }
    if !current.is_empty() {
        let text_chunk = current.join("\n\n");
        if word_count(&text_chunk) >= min_words {
            chunks.push(text_chunk);
        }
    }
    chunks
}

// ---------------------------------------------------------------------------
// Providers
// ---------------------------------------------------------------------------

/// `EmbeddingProviderError` — an explicit provider failure, never
/// replaced by made-up vectors. The message is Python's.
#[derive(Debug, Clone)]
pub struct EmbeddingError(pub String);

impl std::fmt::Display for EmbeddingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EmbeddingError {}

impl From<EmbeddingError> for ApiError {
    fn from(err: EmbeddingError) -> Self {
        tracing::error!("embedding provider error: {err}");
        ApiError::internal()
    }
}

/// External provider config, read from settings then env per call
/// (`ExternalAPIEmbeddingProvider._config`; never cached).
#[derive(Debug, Clone)]
pub struct ExternalConfig {
    pub endpoint: Option<String>,
    pub api_key: Option<String>,
    pub model: String,
}

#[derive(Debug, Clone)]
pub enum Provider {
    Hash,
    Local,
    External(ExternalConfig),
}

impl Provider {
    pub fn name(&self) -> &'static str {
        match self {
            Provider::Hash => HASH_PROVIDER,
            Provider::Local => LOCAL_PROVIDER,
            Provider::External(_) => EXTERNAL_PROVIDER,
        }
    }

    /// `provider_identity(...)[1]`: the model recorded on each chunk.
    pub fn model(&self) -> String {
        match self {
            Provider::Hash => HASH_MODEL.to_string(),
            Provider::Local => LOCAL_MODEL.to_string(),
            Provider::External(cfg) => cfg.model.clone(),
        }
    }

    /// The (provider, model, projection, dim) identity of this space.
    pub fn identity(&self) -> Identity {
        Identity {
            provider: self.name().to_string(),
            model: self.model(),
            projection: PROJECTION_ID.to_string(),
            dim: EMBEDDING_DIM,
        }
    }

    /// `embed(texts)`: one 256-dim vector per text; empty in → empty out.
    pub async fn embed(
        &self,
        client: &reqwest::Client,
        texts: &[String],
    ) -> Result<Vec<Vec<f64>>, EmbeddingError> {
        match self {
            Provider::Hash => Ok(texts.iter().map(|t| hash_embed(t)).collect()),
            Provider::Local => {
                if texts.is_empty() {
                    return Ok(vec![]);
                }
                let model = local_model().await?;
                let owned = texts.to_vec();
                let raw = tokio::task::spawn_blocking(move || model.encode(&owned))
                    .await
                    .map_err(|e| EmbeddingError(format!("local model task failed: {e}")))??;
                Ok(raw
                    .iter()
                    .map(|v| fit_dim(&v.iter().map(|x| *x as f64).collect::<Vec<_>>()))
                    .collect())
            }
            Provider::External(cfg) => external_embed(client, cfg, texts).await,
        }
    }
}

/// One embedding space (FIX3-04 / Pass 4 C2).
#[derive(Debug, Clone, PartialEq)]
pub struct Identity {
    pub provider: String,
    pub model: String,
    pub projection: String,
    pub dim: usize,
}

/// `_identity_matches`.
pub fn identity_matches(
    prov: Option<&str>,
    model: Option<&str>,
    proj: Option<&str>,
    dim: usize,
    current: &Identity,
) -> bool {
    prov == Some(current.provider.as_str())
        && model.unwrap_or("") == current.model
        && proj == Some(current.projection.as_str())
        && dim == current.dim
}

/// `_decode_provider_name`: tolerate a JSON-encoded setting value.
pub fn decode_provider_name(raw: &str) -> String {
    let text = py_strip(raw);
    if text.chars().count() >= 2 && text.starts_with('"') && text.ends_with('"') {
        if let Ok(Value::String(decoded)) = serde_json::from_str(text) {
            return decoded;
        }
    }
    text.to_string()
}

/// `resolve_provider_name` (M-07): explicit setting, else `hash` in dev
/// and `local_model` everywhere else.
pub async fn resolve_provider_name(state: &AppState) -> Result<String, ApiError> {
    let db = state.db_or_500()?;
    match get_setting(db, &state.config, "ai.embedding_provider").await? {
        Some(raw) if !raw.is_empty() => Ok(decode_provider_name(&raw)),
        _ => Ok(if state.config.app_env == "dev" {
            HASH_PROVIDER.to_string()
        } else {
            LOCAL_PROVIDER.to_string()
        }),
    }
}

/// `_config(key, env)`: the raw setting when truthy, else the env var
/// when non-empty, else None.
async fn external_config_value(
    state: &AppState,
    key: &str,
    env_name: &str,
) -> Result<Option<String>, ApiError> {
    let db = state.db_or_500()?;
    if let Some(v) = get_setting(db, &state.config, key).await? {
        if !v.is_empty() {
            return Ok(Some(v));
        }
    }
    Ok(std::env::var(env_name).ok().filter(|v| !v.is_empty()))
}

pub async fn external_config(state: &AppState) -> Result<ExternalConfig, ApiError> {
    Ok(ExternalConfig {
        endpoint: external_config_value(state, "ai.embedding_endpoint", "AI_EMBEDDING_ENDPOINT")
            .await?,
        api_key: external_config_value(state, "ai.embedding_api_key", "AI_EMBEDDING_API_KEY")
            .await?,
        model: external_config_value(state, "ai.embedding_model", "AI_EMBEDDING_MODEL")
            .await?
            .unwrap_or_else(|| "default".to_string()),
    })
}

/// `get_embedding_provider(db, name)`: an explicit name (decoded) or the
/// resolved one. An unknown name is `EmbeddingProviderError`.
pub async fn get_provider(
    state: &AppState,
    name: Option<&str>,
) -> Result<Provider, ProviderLookupError> {
    let selected = match name {
        Some(n) if !n.is_empty() => decode_provider_name(n),
        _ => resolve_provider_name(state).await?,
    };
    match selected.as_str() {
        HASH_PROVIDER => Ok(Provider::Hash),
        LOCAL_PROVIDER => Ok(Provider::Local),
        EXTERNAL_PROVIDER => Ok(Provider::External(external_config(state).await?)),
        other => Err(ProviderLookupError::Embedding(EmbeddingError(format!(
            "provider ناشناخته: {other}"
        )))),
    }
}

/// Either a database/settings failure or an unknown provider name.
#[derive(Debug)]
pub enum ProviderLookupError {
    Api(ApiError),
    Embedding(EmbeddingError),
}

impl From<ApiError> for ProviderLookupError {
    fn from(e: ApiError) -> Self {
        ProviderLookupError::Api(e)
    }
}

impl From<ProviderLookupError> for ApiError {
    fn from(e: ProviderLookupError) -> Self {
        match e {
            ProviderLookupError::Api(a) => a,
            ProviderLookupError::Embedding(err) => err.into(),
        }
    }
}

impl std::fmt::Display for ProviderLookupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProviderLookupError::Api(_) => f.write_str("database error"),
            ProviderLookupError::Embedding(e) => write!(f, "{e}"),
        }
    }
}

/// The resolved provider for a request path (Python
/// `get_embedding_provider(db)`); any failure is a 500.
pub async fn current_provider(state: &AppState) -> Result<Provider, ApiError> {
    Ok(get_provider(state, None).await?)
}

/// Embed texts with the resolved provider; failure → 500.
pub async fn embed_with(
    state: &AppState,
    provider: &Provider,
    texts: &[String],
) -> Result<Vec<Vec<f64>>, ApiError> {
    Ok(provider.embed(&state.client, texts).await?)
}

/// `ExternalAPIEmbeddingProvider.embed`.
async fn external_embed(
    client: &reqwest::Client,
    cfg: &ExternalConfig,
    texts: &[String],
) -> Result<Vec<Vec<f64>>, EmbeddingError> {
    if texts.is_empty() {
        return Ok(vec![]);
    }
    let Some(endpoint) = cfg.endpoint.as_deref() else {
        return Err(EmbeddingError(
            "ai.embedding_endpoint تنظیم نشده است".to_string(),
        ));
    };
    let wrap = |e: String| EmbeddingError(format!("خطای provider خارجی embedding: {e}"));
    let mut req = client
        .post(endpoint)
        .timeout(std::time::Duration::from_secs(30))
        .header("Content-Type", "application/json")
        .json(&json!({ "model": cfg.model, "input": texts }));
    if let Some(key) = cfg.api_key.as_deref() {
        req = req.header("Authorization", format!("Bearer {key}"));
    }
    let resp = req.send().await.map_err(|e| wrap(e.to_string()))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(wrap(crate::llm::httpx_status_message(
            status,
            resp.url().as_str(),
            resp.headers(),
        )));
    }
    let data: Value = resp.json().await.map_err(|e| wrap(e.to_string()))?;
    let invalid =
        || EmbeddingError("پاسخ embedding نامعتبر است (embeddings با طول ورودی)".to_string());
    let Some(obj) = data.as_object() else {
        return Err(wrap(format!(
            "'{}' object has no attribute 'get'",
            py_type_name(&data)
        )));
    };
    let Some(Value::Array(vectors)) = obj.get("embeddings") else {
        return Err(invalid());
    };
    if vectors.len() != texts.len() {
        return Err(invalid());
    }
    let mut out = Vec::with_capacity(vectors.len());
    for v in vectors {
        let Some(items) = v.as_array() else {
            return Err(wrap(format!(
                "'{}' object is not iterable",
                py_type_name(v)
            )));
        };
        let mut floats = Vec::with_capacity(items.len());
        for x in items {
            floats.push(py_float(x).map_err(wrap)?);
        }
        out.push(fit_dim(&floats));
    }
    Ok(out)
}

fn py_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// Python `float(x)` on a decoded JSON value.
fn py_float(x: &Value) -> Result<f64, String> {
    match x {
        Value::Number(n) => n.as_f64().ok_or_else(|| "number out of range".to_string()),
        Value::Bool(b) => Ok(if *b { 1.0 } else { 0.0 }),
        Value::String(s) => py_strip(s)
            .parse::<f64>()
            .map_err(|_| format!("could not convert string to float: '{s}'")),
        other => Err(format!(
            "float() argument must be a string or a real number, not '{}'",
            py_type_name(other)
        )),
    }
}

// ---------------------------------------------------------------------------
// local_model: ONNX Runtime + tokenizers
// ---------------------------------------------------------------------------

/// The loaded model. ONNX Runtime sessions are not `Sync` for `run`
/// (`&mut self`), so inference is serialised behind a mutex — the
/// Python provider is one process-wide `SentenceTransformer` too.
pub struct LocalModel {
    tokenizer: tokenizers::Tokenizer,
    session: Mutex<ort::session::Session>,
    input_names: Vec<String>,
    output_index: usize,
    _env: ort::environment::Environment,
}

static LOCAL_MODEL_CELL: tokio::sync::OnceCell<Arc<LocalModel>> =
    tokio::sync::OnceCell::const_new();

/// `EMBEDDING_MODEL_DIR` (default [`DEFAULT_MODEL_DIR`]).
pub fn model_dir() -> PathBuf {
    std::env::var("EMBEDDING_MODEL_DIR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_MODEL_DIR))
}

/// Whether the model files are present (the Rust analogue of Python's
/// "sentence-transformers installed" check in `semantic_search_status`).
pub fn local_model_files_present() -> bool {
    let dir = model_dir();
    dir.join("model.onnx").is_file() && dir.join("tokenizer.json").is_file()
}

/// Python's construction error when the model cannot be used.
pub const LOCAL_UNAVAILABLE: &str =
    "sentence-transformers نصب نیست؛ ai.embedding_provider را به hash یا external_api برگردانید";

/// Lazily load the model once per process (a failed load is retried
/// on the next call, like Python's cache which only stores successes).
pub async fn local_model() -> Result<Arc<LocalModel>, EmbeddingError> {
    LOCAL_MODEL_CELL
        .get_or_try_init(|| async {
            let dir = model_dir();
            tokio::task::spawn_blocking(move || LocalModel::load(&dir).map(Arc::new))
                .await
                .map_err(|e| EmbeddingError(format!("local model load task failed: {e}")))?
        })
        .await
        .cloned()
}

/// The process-wide ONNX Runtime environment. `ort` allows exactly
/// one per process ("only one environment is allowed per process"), so
/// it is created once and shared: a second `LocalModel::load` (a retry
/// after a failed model load, or a test loading the model directly
/// next to the provider) reuses it instead of failing.
fn ort_environment() -> Result<ort::environment::Environment, String> {
    static ENV: Mutex<Option<ort::environment::Environment>> = Mutex::new(None);
    let mut guard = ENV
        .lock()
        .map_err(|_| "ort environment lock poisoned".to_string())?;
    if let Some(env) = guard.as_ref() {
        return Ok(env.clone());
    }
    let env = ort::init()
        .with_name("maturidi-embeddings")
        .build()
        .map_err(|e| e.to_string())?;
    *guard = Some(env.clone());
    Ok(env)
}

impl LocalModel {
    pub fn load(dir: &std::path::Path) -> Result<Self, EmbeddingError> {
        let model_path = dir.join("model.onnx");
        let tok_path = dir.join("tokenizer.json");
        if !model_path.is_file() || !tok_path.is_file() {
            tracing::error!(
                "local_model: {} / {} missing (EMBEDDING_MODEL_DIR)",
                model_path.display(),
                tok_path.display()
            );
            return Err(EmbeddingError(LOCAL_UNAVAILABLE.to_string()));
        }
        let fail = |what: &str, e: String| {
            tracing::error!("local_model: {what}: {e}");
            EmbeddingError(LOCAL_UNAVAILABLE.to_string())
        };
        let mut tokenizer = tokenizers::Tokenizer::from_file(&tok_path)
            .map_err(|e| fail("tokenizer.json", e.to_string()))?;
        tokenizer
            .with_truncation(Some(tokenizers::TruncationParams {
                max_length: LOCAL_MAX_SEQ_LEN,
                strategy: tokenizers::TruncationStrategy::LongestFirst,
                stride: 0,
                direction: tokenizers::TruncationDirection::Right,
            }))
            .map_err(|e| fail("truncation", e.to_string()))?;
        let pad_id = tokenizer.token_to_id("<pad>").unwrap_or(1);
        tokenizer.with_padding(Some(tokenizers::PaddingParams {
            strategy: tokenizers::PaddingStrategy::BatchLongest,
            direction: tokenizers::PaddingDirection::Right,
            pad_to_multiple_of: None,
            pad_id,
            pad_type_id: 0,
            pad_token: "<pad>".to_string(),
        }));
        let env = ort_environment().map_err(|e| fail("ort environment", e))?;
        let threads: usize = std::env::var("EMBEDDING_THREADS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
        let mut builder = ort::session::Session::builder(&env)
            .map_err(|e| fail("session builder", e.to_string()))?;
        if threads > 0 {
            builder = builder
                .with_intra_threads(threads)
                .map_err(|e| fail("intra threads", e.to_string()))?;
        }
        let session = builder
            .commit_from_file(&model_path)
            .map_err(|e| fail("model.onnx", e.to_string()))?;
        let input_names: Vec<String> = session
            .inputs()
            .iter()
            .map(|i| i.name().to_string())
            .collect();
        let output_index = session
            .outputs()
            .iter()
            .position(|o| o.name() == "last_hidden_state")
            .unwrap_or(0);
        tracing::info!(
            "local_model loaded from {} (inputs={:?})",
            dir.display(),
            input_names
        );
        Ok(Self {
            tokenizer,
            session: Mutex::new(session),
            input_names,
            output_index,
            _env: env,
        })
    }

    /// sentence-transformers `encode(texts, normalize_embeddings=True)`:
    /// 384-dim, L2-normalised, input order preserved.
    pub fn encode(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        let mut out = Vec::with_capacity(texts.len());
        for batch in texts.chunks(LOCAL_BATCH) {
            out.extend(self.encode_batch(batch)?);
        }
        Ok(out)
    }

    fn encode_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        let err = |e: String| EmbeddingError(format!("local model inference failed: {e}"));
        let encodings = self
            .tokenizer
            .encode_batch(texts.to_vec(), true)
            .map_err(|e| err(e.to_string()))?;
        let n = encodings.len();
        let seq = encodings
            .iter()
            .map(|e| e.get_ids().len())
            .max()
            .unwrap_or(0);
        let mut ids = vec![0i64; n * seq];
        let mut mask = vec![0i64; n * seq];
        let mut types = vec![0i64; n * seq];
        for (r, e) in encodings.iter().enumerate() {
            for (c, &v) in e.get_ids().iter().enumerate() {
                ids[r * seq + c] = v as i64;
            }
            for (c, &v) in e.get_attention_mask().iter().enumerate() {
                mask[r * seq + c] = v as i64;
            }
            for (c, &v) in e.get_type_ids().iter().enumerate() {
                types[r * seq + c] = v as i64;
            }
        }
        let shape = [n, seq];
        let mut inputs: Vec<(String, ort::session::SessionInputValue<'static>)> = Vec::new();
        for name in &self.input_names {
            let data = match name.as_str() {
                "input_ids" => ids.clone(),
                "attention_mask" => mask.clone(),
                "token_type_ids" => types.clone(),
                other => return Err(err(format!("unexpected model input {other}"))),
            };
            let tensor =
                ort::value::Tensor::from_array((shape, data)).map_err(|e| err(e.to_string()))?;
            inputs.push((name.clone(), tensor.into()));
        }
        let mut session = self
            .session
            .lock()
            .map_err(|_| err("session lock poisoned".to_string()))?;
        let outputs = session.run(inputs).map_err(|e| err(e.to_string()))?;
        let (out_shape, data) = outputs[self.output_index]
            .try_extract_tensor::<f32>()
            .map_err(|e| err(e.to_string()))?;
        if out_shape.len() != 3 || out_shape[0] as usize != n || out_shape[1] as usize != seq {
            return Err(err(format!("unexpected output shape {out_shape:?}")));
        }
        let hidden = out_shape[2] as usize;
        Ok(mean_pool_normalize(data, &mask, n, seq, hidden))
    }
}

/// sentence-transformers `Pooling(mean)` + `normalize_embeddings`:
/// `sum(h * mask) / clamp(sum(mask), 1e-9)`, then `x / max(‖x‖, 1e-12)`.
pub fn mean_pool_normalize(
    data: &[f32],
    mask: &[i64],
    n: usize,
    seq: usize,
    hidden: usize,
) -> Vec<Vec<f32>> {
    let mut out = Vec::with_capacity(n);
    for r in 0..n {
        let mut acc = vec![0f32; hidden];
        let mut count = 0f32;
        for t in 0..seq {
            let m = mask[r * seq + t] as f32;
            if m == 0.0 {
                continue;
            }
            count += m;
            let base = (r * seq + t) * hidden;
            for (h, a) in acc.iter_mut().enumerate() {
                *a += data[base + h] * m;
            }
        }
        let denom = count.max(1e-9);
        for a in acc.iter_mut() {
            *a /= denom;
        }
        let norm = acc.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-12);
        for a in acc.iter_mut() {
            *a /= norm;
        }
        out.push(acc);
    }
    out
}

// ---------------------------------------------------------------------------
// pgvector storage helpers
// ---------------------------------------------------------------------------

/// `pgvector_available()`: Backend A is used on Postgres.
pub fn pgvector_available(db: &Db) -> bool {
    matches!(db, Db::Pg(_))
}

/// pgvector text literal `[x,y,...]` (Python
/// `"[" + ",".join(repr(float(x)) ...) + "]"`; any float spelling
/// parses to the same float4).
pub fn vector_literal(v: &[f64]) -> String {
    let parts: Vec<String> = v.iter().map(|x| format!("{x:?}")).collect();
    format!("[{}]", parts.join(","))
}

/// The JSON `embedding` column value.
pub fn vector_json(v: &[f64]) -> Value {
    Value::Array(v.iter().map(|x| json!(x)).collect())
}

/// Write `embedding_vec` for a chunk on Postgres (B-03: ingestion,
/// chunk create, add-to-RAG and reindex fill both columns); a no-op on
/// SQLite, where Python leaves the column NULL.
pub async fn set_embedding_vec(db: &Db, chunk_id: Uuid, v: &[f64]) -> Result<(), ApiError> {
    if !pgvector_available(db) {
        return Ok(());
    }
    db.execute(
        &format!(
            "UPDATE fiqh_knowledge_chunks SET embedding_vec = CAST(? AS vector({EMBEDDING_DIM})) WHERE id = ?"
        ),
        &[vector_literal(v).into_arg(), chunk_id.into_arg()],
    )
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Retrieval
// ---------------------------------------------------------------------------

/// One scored chunk — mirrors `ScoredChunk`.
#[derive(Debug, Clone)]
pub struct ScoredChunk {
    pub chunk_id: Uuid,
    pub chunk_text: String,
    pub source_citation: Option<Value>,
    pub topic_category: Option<String>,
    pub madhab_scope: Option<String>,
    pub score: f64,
    pub lexical: f64,
    pub semantic: f64,
}

/// Read a stored JSON embedding as `Vec<f64>` (empty when absent or
/// malformed).
pub fn stored_embedding(value: Option<Value>) -> Vec<f64> {
    match value {
        Some(Value::Array(items)) if items.iter().all(|i| i.is_number()) => {
            items.iter().filter_map(|i| i.as_f64()).collect()
        }
        _ => Vec::new(),
    }
}

const CHUNK_SCORE_COLS: &str = "id, chunk_text, source_citation, topic_category, madhab_scope, \
     embedding, embedding_provider, embedding_model, embedding_projection, ai_scopes";

/// `_pg_filters` (known keys only, every value bound).
fn pg_filters(
    ai_scope: &str,
    topic_category: Option<&str>,
    madhab_scope: Option<&str>,
) -> (Vec<String>, Vec<Arg>) {
    let mut where_: Vec<String> = vec!["workflow_status IN ('approved', 'published')".to_string()];
    let mut args: Vec<Arg> = Vec::new();
    if !ai_scope.is_empty() {
        // `ai_scopes::jsonb ? :scope` — written as jsonb_exists so the
        // `?` operator is not mistaken for a bind placeholder.
        where_.push("jsonb_exists(ai_scopes::jsonb, ?)".to_string());
        args.push(ai_scope.into_arg());
    }
    if let Some(tc) = topic_category.filter(|t| !t.is_empty()) {
        where_.push("topic_category = ?".to_string());
        args.push(tc.into_arg());
    }
    if let Some(ms) = madhab_scope.filter(|m| !m.is_empty()) {
        where_.push("(madhab_scope IS NULL OR madhab_scope = ?)".to_string());
        args.push(ms.into_arg());
    }
    (where_, args)
}

/// `_pgvector_search`: None → fall back to Backend B.
async fn pgvector_search(
    db: &Db,
    query_vec: &[f64],
    top_k: i64,
    ai_scope: &str,
    topic_category: Option<&str>,
    madhab_scope: Option<&str>,
    identity: &Identity,
) -> Option<Vec<(Uuid, f64)>> {
    let (mut where_, filter_args) = pg_filters(ai_scope, topic_category, madhab_scope);
    where_.push("embedding_vec IS NOT NULL".to_string());
    where_.push("embedding_provider = ?".to_string());
    where_.push("embedding_model = ?".to_string());
    where_.push("embedding_projection = ?".to_string());
    let mut args = vec![vector_literal(query_vec).into_arg()];
    args.extend(filter_args);
    args.push(identity.provider.clone().into_arg());
    args.push(identity.model.clone().into_arg());
    args.push(identity.projection.clone().into_arg());
    args.push((top_k * 3).into_arg());
    let sql = format!(
        "SELECT id, (embedding_vec <=> CAST(? AS vector({EMBEDDING_DIM})))::float8 AS dist \
         FROM fiqh_knowledge_chunks WHERE {} ORDER BY dist ASC LIMIT ?",
        where_.join(" AND ")
    );
    match db.fetch_all(&sql, &args).await {
        Ok(rows) => {
            let mut out = Vec::with_capacity(rows.len());
            for r in rows {
                let id: Uuid = r.try_get("id").ok()?;
                let dist: f64 = r.try_get("dist").ok()?;
                out.push((id, (1.0 - dist).max(0.0)));
            }
            Some(out)
        }
        Err(_) => {
            tracing::warn!("pgvector search failed; falling back to the full scan (Backend B)");
            None
        }
    }
}

/// `_pg_trgm_search`: None when pg_trgm is unavailable.
async fn pg_trgm_search(
    db: &Db,
    query: &str,
    top_k: i64,
    ai_scope: &str,
    topic_category: Option<&str>,
    madhab_scope: Option<&str>,
) -> Option<Vec<Uuid>> {
    let (mut where_, filter_args) = pg_filters(ai_scope, topic_category, madhab_scope);
    where_.push("word_similarity(?, chunk_text) > 0.05".to_string());
    let mut args = vec![query.into_arg()];
    args.extend(filter_args);
    args.push(query.into_arg());
    args.push((top_k * 3).into_arg());
    let sql = format!(
        "SELECT id, word_similarity(?, chunk_text)::float8 AS sim FROM fiqh_knowledge_chunks \
         WHERE {} ORDER BY sim DESC LIMIT ?",
        where_.join(" AND ")
    );
    match db.fetch_all(&sql, &args).await {
        Ok(rows) => Some(
            rows.iter()
                .filter_map(|r| r.try_get::<Uuid, _>("id").ok())
                .collect(),
        ),
        Err(_) => None,
    }
}

fn scopes_of(v: Option<Value>) -> Vec<String> {
    match v {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

/// `ChunkIndex._score`: None when the chunk lacks the requested scope.
fn score_row(
    row: &crate::db::DynRow,
    query: &str,
    query_vec: &[f64],
    ai_scope: &str,
    pg_semantic: Option<&std::collections::HashMap<Uuid, f64>>,
    identity: &Identity,
) -> Result<Option<ScoredChunk>, ApiError> {
    let scopes = scopes_of(row.try_get::<Option<Value>, _>("ai_scopes")?);
    if !scopes.iter().any(|s| s == ai_scope) {
        return Ok(None);
    }
    let id: Uuid = row.try_get("id")?;
    let chunk_text: String = row.try_get("chunk_text")?;
    let lex = lexical_score(query, &chunk_text);
    let embedding = stored_embedding(row.try_get::<Option<Value>, _>("embedding")?);
    let provider: Option<String> = row.try_get("embedding_provider")?;
    let model: Option<String> = row.try_get("embedding_model")?;
    let projection: Option<String> = row.try_get("embedding_projection")?;
    let ok = identity_matches(
        provider.as_deref(),
        model.as_deref(),
        projection.as_deref(),
        embedding.len(),
        identity,
    );
    let sem = if !ok {
        0.0
    } else if let Some(s) = pg_semantic.and_then(|m| m.get(&id)) {
        *s
    } else if !embedding.is_empty() {
        cosine_similarity(query_vec, &embedding)
    } else {
        0.0
    };
    Ok(Some(ScoredChunk {
        chunk_id: id,
        chunk_text,
        source_citation: row.try_get("source_citation")?,
        topic_category: row.try_get("topic_category")?,
        madhab_scope: row.try_get("madhab_scope")?,
        score: lex + sem,
        lexical: lex,
        semantic: sem,
    }))
}

fn sort_truncate(mut scored: Vec<ScoredChunk>, top_k: i64) -> Vec<ScoredChunk> {
    // Python `list.sort(key=score, reverse=True)` is stable.
    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    scored.truncate(top_k.max(0) as usize);
    scored
}

/// `retrieve()` / `ChunkIndex(get_embedding_provider(db)).search(...)`.
pub async fn search_chunks(
    state: &AppState,
    query: &str,
    top_k: i64,
    ai_scope: &str,
    topic_category: Option<&str>,
    madhab_scope: Option<&str>,
) -> Result<Vec<ScoredChunk>, ApiError> {
    let provider = current_provider(state).await?;
    search_chunks_with(
        state,
        &provider,
        query,
        top_k,
        ai_scope,
        topic_category,
        madhab_scope,
    )
    .await
}

pub async fn search_chunks_with(
    state: &AppState,
    provider: &Provider,
    query: &str,
    top_k: i64,
    ai_scope: &str,
    topic_category: Option<&str>,
    madhab_scope: Option<&str>,
) -> Result<Vec<ScoredChunk>, ApiError> {
    if !AI_SCOPES.contains(&ai_scope) {
        tracing::error!("invalid ai_scope: {ai_scope}");
        return Err(ApiError::internal());
    }
    let query_vec = embed_with(state, provider, &[query.to_string()])
        .await?
        .into_iter()
        .next()
        .unwrap_or_default();
    let identity = provider.identity();
    let db = state.db_or_500()?;

    if pgvector_available(db) {
        if let Some(sem_rows) = pgvector_search(
            db,
            &query_vec,
            top_k,
            ai_scope,
            topic_category,
            madhab_scope,
            &identity,
        )
        .await
        {
            let pg_semantic: std::collections::HashMap<Uuid, f64> =
                sem_rows.iter().copied().collect();
            let mut candidates: Vec<Uuid> = sem_rows.iter().map(|(id, _)| *id).collect();
            if let Some(lex_ids) =
                pg_trgm_search(db, query, top_k, ai_scope, topic_category, madhab_scope).await
            {
                for id in lex_ids {
                    if !candidates.contains(&id) {
                        candidates.push(id);
                    }
                }
            }
            if candidates.is_empty() {
                return Ok(vec![]);
            }
            let placeholders = vec!["?"; candidates.len()].join(", ");
            let args: Vec<Arg> = candidates.iter().map(|id| id.into_arg()).collect();
            let rows = db
                .fetch_all(
                    &format!(
                        "SELECT {CHUNK_SCORE_COLS} FROM fiqh_knowledge_chunks WHERE id IN ({placeholders})"
                    ),
                    &args,
                )
                .await?;
            let mut scored = Vec::new();
            for row in &rows {
                if let Some(s) = score_row(
                    row,
                    query,
                    &query_vec,
                    ai_scope,
                    Some(&pg_semantic),
                    &identity,
                )? {
                    scored.push(s);
                }
            }
            return Ok(sort_truncate(scored, top_k));
        }
    }

    // Backend B: full scan, no cap.
    let mut sql = format!(
        "SELECT {CHUNK_SCORE_COLS} FROM fiqh_knowledge_chunks \
         WHERE workflow_status IN ('approved', 'published')"
    );
    let mut args: Vec<Arg> = Vec::new();
    if let Some(tc) = topic_category.filter(|t| !t.is_empty()) {
        sql.push_str(" AND topic_category = ?");
        args.push(tc.into_arg());
    }
    if let Some(ms) = madhab_scope.filter(|m| !m.is_empty()) {
        sql.push_str(" AND (madhab_scope IS NULL OR madhab_scope = ?)");
        args.push(ms.into_arg());
    }
    let rows = db.fetch_all(&sql, &args).await?;
    let mut scored = Vec::new();
    for row in &rows {
        if let Some(s) = score_row(row, query, &query_vec, ai_scope, None, &identity)? {
            scored.push(s);
        }
    }
    Ok(sort_truncate(scored, top_k))
}

/// `_chunk_to_citation`: first 400 chars + "…" when longer; score
/// rounded to 4 decimals.
pub fn chunk_to_citation(c: &ScoredChunk) -> Value {
    let chars: Vec<char> = c.chunk_text.chars().collect();
    let excerpt: String = if chars.len() > 400 {
        let mut s: String = chars[..400].iter().collect();
        s.push('…');
        s
    } else {
        c.chunk_text.clone()
    };
    json!({
        "chunk_id": c.chunk_id.to_string(),
        "excerpt": excerpt,
        "source_citation": c.source_citation,
        "topic_category": c.topic_category,
        "madhab_scope": c.madhab_scope,
        "score": py_round(c.score, 4),
    })
}

/// Python `round(x, n)` for the magnitudes used here (half-even on the
/// exact decimal expansion of the double, like CPython).
pub fn py_round(x: f64, n: i32) -> f64 {
    // CPython: format with %.{n}f (correctly rounded, half-even on the
    // exact binary value), then parse back.
    let s = format!("{:.*}", n as usize, x);
    s.parse::<f64>().unwrap_or(x)
}

// ---------------------------------------------------------------------------
// Compatibility report (FIX3-04) — used by `reindex`
// ---------------------------------------------------------------------------

/// `current_embedding_identity`.
pub async fn current_identity(state: &AppState) -> Result<Identity, ApiError> {
    let name = resolve_provider_name(state).await?;
    let model = match name.as_str() {
        HASH_PROVIDER => HASH_MODEL.to_string(),
        LOCAL_PROVIDER => LOCAL_MODEL.to_string(),
        EXTERNAL_PROVIDER => external_config(state).await?.model,
        _ => String::new(),
    };
    Ok(Identity {
        provider: name,
        model,
        projection: PROJECTION_ID.to_string(),
        dim: EMBEDDING_DIM,
    })
}

/// One chunk's recorded identity.
#[derive(Debug, Clone)]
pub struct ChunkIdentityRow {
    pub id: Uuid,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub projection: Option<String>,
    pub dim: usize,
}

/// `_chunk_identity_rows`: every chunk with a JSON embedding.
pub async fn chunk_identity_rows(db: &Db) -> Result<Vec<ChunkIdentityRow>, ApiError> {
    let rows = db
        .fetch_all(
            "SELECT id, embedding_provider, embedding_model, embedding_projection, embedding \
             FROM fiqh_knowledge_chunks WHERE embedding IS NOT NULL",
            &[],
        )
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let emb: Option<Value> = r.try_get("embedding")?;
        // JSON `null` stored in a JSON column is NOT SQL NULL in SQL,
        // but SQLAlchemy maps None → SQL NULL, so a JSON null never
        // occurs; arrays count their elements like jsonb_array_length.
        let dim = match &emb {
            Some(Value::Array(a)) => a.len(),
            _ => 0,
        };
        if matches!(emb, None | Some(Value::Null)) {
            continue;
        }
        out.push(ChunkIdentityRow {
            id: r.try_get("id")?,
            provider: r.try_get("embedding_provider")?,
            model: r.try_get("embedding_model")?,
            projection: r.try_get("embedding_projection")?,
            dim,
        });
    }
    Ok(out)
}

/// `_pg_vec_presence`: ids with a non-NULL `embedding_vec` (Postgres
/// only; None on SQLite).
pub async fn pg_vec_presence(db: &Db) -> Result<Option<HashSet<Uuid>>, ApiError> {
    if !pgvector_available(db) {
        return Ok(None);
    }
    let rows = db
        .fetch_all(
            "SELECT id FROM fiqh_knowledge_chunks WHERE embedding_vec IS NOT NULL",
            &[],
        )
        .await?;
    let mut set = HashSet::new();
    for r in rows {
        set.insert(r.try_get::<Uuid, _>("id")?);
    }
    Ok(Some(set))
}

/// (provider, model, projection, dim) of a chunk group.
type IdentityKey = (Option<String>, Option<String>, Option<String>, usize);

/// `chunk_compatibility_report`.
pub async fn chunk_compatibility_report(state: &AppState) -> Result<Value, ApiError> {
    let current = current_identity(state).await?;
    let db = state.db_or_500()?;
    let vec_present = pg_vec_presence(db).await?;
    let mut groups: Vec<(Value, i64, bool, i64)> = Vec::new(); // (key, count, compatible, vec_missing)
    let mut keys: Vec<IdentityKey> = Vec::new();
    let mut total = 0i64;
    let mut compatible = 0i64;
    let mut vec_missing = 0i64;
    for row in chunk_identity_rows(db).await? {
        let key = (
            row.provider.clone(),
            row.model.clone(),
            row.projection.clone(),
            row.dim,
        );
        let ident_ok = identity_matches(
            row.provider.as_deref(),
            row.model.as_deref(),
            row.projection.as_deref(),
            row.dim,
            &current,
        );
        let row_vec_missing =
            matches!(&vec_present, Some(set) if ident_ok && !set.contains(&row.id));
        let idx = match keys.iter().position(|k| *k == key) {
            Some(i) => i,
            None => {
                keys.push(key.clone());
                groups.push((
                    json!({
                        "provider": key.0, "model": key.1, "projection": key.2, "dim": key.3,
                    }),
                    0,
                    ident_ok,
                    0,
                ));
                groups.len() - 1
            }
        };
        groups[idx].1 += 1;
        total += 1;
        if row_vec_missing {
            groups[idx].3 += 1;
            vec_missing += 1;
        } else if ident_ok {
            compatible += 1;
        }
    }
    // sorted(key=(compatible, -count)) — stable.
    groups.sort_by_key(|g| (g.2, -g.1));
    let groups_json: Vec<Value> = groups
        .into_iter()
        .map(|(mut g, count, ok, missing)| {
            if let Some(o) = g.as_object_mut() {
                o.insert("count".into(), json!(count));
                o.insert("compatible".into(), json!(ok));
                o.insert("vec_missing".into(), json!(missing));
            }
            g
        })
        .collect();
    Ok(json!({
        "current": {
            "provider": current.provider, "model": current.model,
            "projection": current.projection, "dim": current.dim,
        },
        "groups": groups_json,
        "chunks_total": total,
        "chunks_compatible": compatible,
        "chunks_incompatible": total - compatible,
        "embedding_vec_checked": vec_present.is_some(),
        "chunks_vec_missing": vec_missing,
        "reindex_recommended": (total - compatible) > 0,
    }))
}

// ---------------------------------------------------------------------------
// semantic_search_status (M-07 / FIX2-03 / FIX3-04)
// ---------------------------------------------------------------------------

/// `_semantic_search_status_base`.
async fn semantic_status_base(state: &AppState) -> Result<Value, ApiError> {
    let provider = resolve_provider_name(state).await?;
    Ok(match provider.as_str() {
        HASH_PROVIDER => json!({
            "provider": "hash",
            "semantic_enabled": false,
            "reason": "semantic search disabled: hash provider is dev/test only",
        }),
        EXTERNAL_PROVIDER => {
            let db = state.db_or_500()?;
            let mut endpoint = get_setting(db, &state.config, "ai.embedding_endpoint")
                .await?
                .filter(|v| !v.is_empty());
            if endpoint.is_none() {
                endpoint = std::env::var("AI_EMBEDDING_ENDPOINT")
                    .ok()
                    .filter(|v| !v.is_empty());
            }
            if endpoint.is_none() {
                json!({
                    "provider": "external_api",
                    "semantic_enabled": false,
                    "reason": "semantic search disabled: ai.embedding_endpoint not configured",
                })
            } else {
                json!({"provider": "external_api", "semantic_enabled": true, "reason": null})
            }
        }
        LOCAL_PROVIDER => {
            if local_model_files_present() {
                json!({"provider": "local_model", "semantic_enabled": true, "reason": null})
            } else {
                // Python: "sentence-transformers not installed"; the Rust
                // analogue is the model files missing from EMBEDDING_MODEL_DIR.
                json!({
                    "provider": "local_model",
                    "semantic_enabled": false,
                    "reason": "semantic search disabled: sentence-transformers not installed",
                })
            }
        }
        other => json!({
            "provider": other,
            "semantic_enabled": false,
            "reason": format!("semantic search disabled: unknown provider {other}"),
        }),
    })
}

/// `chunk_provider_stats`.
async fn chunk_provider_stats(db: &Db, provider_name: &str) -> Result<Value, ApiError> {
    let count = |sql: &'static str, args: Vec<Arg>| async move {
        let row = db.fetch_one(sql, &args).await?;
        row.try_get::<i64, _>("n")
    };
    let total = count(
        "SELECT COUNT(*) AS n FROM fiqh_knowledge_chunks WHERE embedding IS NOT NULL",
        vec![],
    )
    .await?;
    let without = count(
        "SELECT COUNT(*) AS n FROM fiqh_knowledge_chunks WHERE embedding IS NOT NULL AND embedding_provider IS NULL",
        vec![],
    )
    .await?;
    let other = count(
        "SELECT COUNT(*) AS n FROM fiqh_knowledge_chunks WHERE embedding IS NOT NULL AND embedding_provider IS NOT NULL AND embedding_provider != ?",
        vec![provider_name.into_arg()],
    )
    .await?;
    Ok(json!({
        "chunks_total": total,
        "chunks_without_provider": without,
        "chunks_other_provider": other,
        "reindex_recommended": (without + other) > 0,
    }))
}

/// `semantic_search_status(db)` — the CRM connections dashboard and
/// the startup log read it.
pub async fn semantic_search_status(state: &AppState) -> Result<Value, ApiError> {
    let mut status = semantic_status_base(state).await?;
    let provider = status["provider"].as_str().unwrap_or("").to_string();
    let db = state.db_or_500()?;
    let stats = chunk_provider_stats(db, &provider).await?;
    if let (Some(o), Some(extra)) = (status.as_object_mut(), stats.as_object()) {
        for (k, v) in extra {
            o.insert(k.clone(), v.clone());
        }
        o.insert(
            "compatibility".into(),
            chunk_compatibility_report(state).await?,
        );
    }
    Ok(status)
}

/// `log_semantic_search_status`: enabled → info; disabled → info in
/// dev, CRITICAL (error) elsewhere — never silent.
pub async fn log_semantic_search_status(state: &AppState) {
    match semantic_search_status(state).await {
        Ok(status) => {
            if status["semantic_enabled"].as_bool() == Some(true) {
                tracing::info!(
                    "semantic search: enabled (provider={})",
                    status["provider"].as_str().unwrap_or("")
                );
            } else if state.config.app_env == "dev" {
                tracing::info!(
                    "semantic search: {}",
                    status["reason"].as_str().unwrap_or("")
                );
            } else {
                tracing::error!("CRITICAL {}", status["reason"].as_str().unwrap_or(""));
            }
        }
        Err(_) => tracing::warn!("semantic search status unavailable (database)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isspace_matches_python() {
        for c in ['\x1c', '\x1f', '\u{85}', '\u{a0}', '\u{3000}', '\t', '\x0b'] {
            assert!(py_isspace(c), "{c:?}");
        }
        for c in ['\u{200b}', '\u{200c}', '\u{feff}', 'a', '\u{180e}'] {
            assert!(!py_isspace(c), "{c:?}");
        }
    }

    #[test]
    fn normalize_keeps_python_order() {
        // strip happens before the diacritic removal.
        assert_eq!(normalize_text("a \u{064b}"), "a ");
        assert_eq!(normalize_text("  يك  \x1c b "), "یک b");
    }

    #[test]
    fn fit_dim_folds() {
        let v: Vec<f64> = (0..384).map(|i| i as f64).collect();
        let f = fit_dim(&v);
        assert_eq!(f.len(), 256);
        let n: f64 = f.iter().map(|x| x * x).sum::<f64>().sqrt();
        assert!((n - 1.0).abs() < 1e-12);
        assert!(f[0] > 0.0 && (f[0] / f[1] - (0.0 + 256.0) / (1.0 + 257.0)).abs() < 1e-12);
    }

    #[test]
    fn split_paragraphs_backtracks_to_last_newline() {
        assert_eq!(
            split_paragraphs("a\n \n  b"),
            vec!["a".to_string(), "  b".to_string()]
        );
        assert_eq!(split_paragraphs("a\nb"), vec!["a\nb".to_string()]);
    }

    #[test]
    fn mean_pool_masks_padding() {
        let data = vec![1.0, 0.0, 3.0, 0.0, 9.0, 9.0];
        let mask = vec![1, 1, 0];
        let out = mean_pool_normalize(&data, &mask, 1, 3, 2);
        assert!((out[0][0] - 1.0).abs() < 1e-6 && out[0][1].abs() < 1e-6);
    }
}
