//! local_model embedding parity (P5, ADR-193) — Rust (ONNX Runtime +
//! tokenizers, the pinned onnx/model.onnx + tokenizer.json) against the
//! Python reference (the original's `LocalModelEmbeddingProvider.embed`
//! on sentence-transformers + PyTorch), produced in CI by
//! scripts/embeddings-parity-ref.py.
//!
//! Runs only when `PARITY_REF` names the reference JSON and
//! `EMBEDDING_MODEL_DIR` holds the model files (the `embeddings-parity`
//! CI job); otherwise it passes as a no-op, so plain `cargo test` needs
//! neither the model nor Python.
//!
//! Two comparisons, both per text by cosine similarity, threshold
//! `PARITY_MIN_COSINE` (default 0.999):
//! - `raw`: `LocalModel::encode` (384-dim, L2-normalised) vs
//!   `SentenceTransformer.encode(normalize_embeddings=True)`;
//! - `stored`: the production path `Provider::Local.embed` (lazy load,
//!   spawn_blocking, batches of 32, `fit_dim` to 256) vs the original
//!   provider's `embed` — the vectors that end up in the database.
//!
//! The report (worst / mean / per-text minimum) is printed and, when
//! `PARITY_REPORT` is set, written there as JSON for the CI summary.

use maturidi_api_rs::embeddings::{self, Provider};
use serde_json::{json, Value};

fn cosine(a: &[f64], b: &[f64]) -> f64 {
    let dot: f64 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na: f64 = a.iter().map(|x| x * x).sum::<f64>().sqrt();
    let nb: f64 = b.iter().map(|x| x * x).sum::<f64>().sqrt();
    if na == 0.0 || nb == 0.0 {
        return if na == nb { 1.0 } else { 0.0 };
    }
    dot / (na * nb)
}

fn as_vecs(v: &Value) -> Vec<Vec<f64>> {
    v.as_array()
        .expect("array of vectors")
        .iter()
        .map(|row| {
            row.as_array()
                .expect("vector")
                .iter()
                .map(|x| x.as_f64().expect("float"))
                .collect()
        })
        .collect()
}

struct Stats {
    worst: f64,
    worst_index: usize,
    mean: f64,
    max_abs_diff: f64,
}

fn compare(rust: &[Vec<f64>], py: &[Vec<f64>]) -> (Stats, Vec<f64>) {
    assert_eq!(rust.len(), py.len(), "vector count");
    let mut cos = Vec::with_capacity(rust.len());
    let mut max_abs = 0f64;
    for (r, p) in rust.iter().zip(py) {
        assert_eq!(r.len(), p.len(), "dimension");
        cos.push(cosine(r, p));
        for (x, y) in r.iter().zip(p) {
            max_abs = max_abs.max((x - y).abs());
        }
    }
    let (worst_index, worst) =
        cos.iter()
            .copied()
            .enumerate()
            .fold(
                (0, f64::INFINITY),
                |acc, (i, c)| {
                    if c < acc.1 {
                        (i, c)
                    } else {
                        acc
                    }
                },
            );
    let mean = cos.iter().sum::<f64>() / cos.len() as f64;
    (
        Stats {
            worst,
            worst_index,
            mean,
            max_abs_diff: max_abs,
        },
        cos,
    )
}

fn preview(s: &str) -> String {
    let p: String = s.chars().take(48).collect();
    if s.chars().count() > 48 {
        format!("{p}…")
    } else {
        p
    }
}

#[tokio::test]
async fn local_model_matches_python_sentence_transformers() {
    let Ok(ref_path) = std::env::var("PARITY_REF") else {
        eprintln!("PARITY_REF unset: skipping the embeddings parity check");
        return;
    };
    // Surface the provider's own load/inference errors (tracing) in the log.
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info")
        .with_test_writer()
        .try_init();
    let min_cos: f64 = std::env::var("PARITY_MIN_COSINE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.999);
    let doc: Value =
        serde_json::from_str(&std::fs::read_to_string(&ref_path).expect("read PARITY_REF"))
            .expect("reference JSON");
    assert_eq!(doc["model"], json!(embeddings::LOCAL_MODEL));
    assert_eq!(doc["revision"], json!(embeddings::LOCAL_MODEL_REVISION));
    assert_eq!(
        doc["max_seq_length"],
        json!(embeddings::LOCAL_MAX_SEQ_LEN),
        "sentence-transformers max_seq_length"
    );
    let texts: Vec<String> = doc["texts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t.as_str().unwrap().to_string())
        .collect();
    let py_raw = as_vecs(&doc["raw"]);
    let py_stored = as_vecs(&doc["stored"]);

    // raw 384-dim — the process-wide model the provider itself uses
    // (`local_model()` loads it once; the ORT environment is global).
    let model = embeddings::local_model()
        .await
        .unwrap_or_else(|e| panic!("load model from {:?}: {e:?}", embeddings::model_dir()));
    let texts_raw = texts.clone();
    let rust_raw: Vec<Vec<f64>> = tokio::task::spawn_blocking(move || {
        model
            .encode(&texts_raw)
            .expect("encode")
            .into_iter()
            .map(|v| v.into_iter().map(f64::from).collect())
            .collect()
    })
    .await
    .unwrap();

    // stored 256-dim, the production provider path
    let rust_stored = Provider::Local
        .embed(&reqwest::Client::new(), &texts)
        .await
        .expect("Provider::Local.embed");

    let (raw_stats, raw_cos) = compare(&rust_raw, &py_raw);
    let (stored_stats, stored_cos) = compare(&rust_stored, &py_stored);

    let mut rows: Vec<(usize, f64, f64)> = (0..texts.len())
        .map(|i| (i, raw_cos[i], stored_cos[i]))
        .collect();
    rows.sort_by(|a, b| a.1.min(a.2).partial_cmp(&b.1.min(b.2)).unwrap());
    println!(
        "embeddings parity: {} texts, threshold {min_cos}",
        texts.len()
    );
    println!(
        "  raw    (384): worst {:.13} (1-cos {:.2e}, #{} {:?}), mean {:.13}, max |Δ| {:.2e}",
        raw_stats.worst,
        1.0 - raw_stats.worst,
        raw_stats.worst_index,
        preview(&texts[raw_stats.worst_index]),
        raw_stats.mean,
        raw_stats.max_abs_diff
    );
    println!(
        "  stored (256): worst {:.13} (1-cos {:.2e}, #{} {:?}), mean {:.13}, max |Δ| {:.2e}",
        stored_stats.worst,
        1.0 - stored_stats.worst,
        stored_stats.worst_index,
        preview(&texts[stored_stats.worst_index]),
        stored_stats.mean,
        stored_stats.max_abs_diff
    );
    println!("  five lowest (index, raw, stored, text):");
    for (i, r, s) in rows.iter().take(5) {
        println!("    #{i:<3} {r:.13} {s:.13} {:?}", preview(&texts[*i]));
    }

    if let Ok(report_path) = std::env::var("PARITY_REPORT") {
        let report = json!({
            "texts": texts.len(),
            "threshold": min_cos,
            "raw": {"dim": rust_raw[0].len(), "worst": raw_stats.worst,
                    "worst_index": raw_stats.worst_index,
                    "worst_text": preview(&texts[raw_stats.worst_index]),
                    "mean": raw_stats.mean, "max_abs_diff": raw_stats.max_abs_diff},
            "stored": {"dim": rust_stored[0].len(), "worst": stored_stats.worst,
                       "worst_index": stored_stats.worst_index,
                       "worst_text": preview(&texts[stored_stats.worst_index]),
                       "mean": stored_stats.mean, "max_abs_diff": stored_stats.max_abs_diff},
            "lowest": rows.iter().take(5).map(|(i, r, s)| json!({
                "index": i, "raw": r, "stored": s, "text": preview(&texts[*i])
            })).collect::<Vec<_>>(),
        });
        std::fs::write(&report_path, serde_json::to_string_pretty(&report).unwrap())
            .expect("write PARITY_REPORT");
    }

    assert!(
        raw_stats.worst > min_cos,
        "raw parity: worst cosine {} (text #{}) <= {min_cos}",
        raw_stats.worst,
        raw_stats.worst_index
    );
    assert!(
        stored_stats.worst > min_cos,
        "stored parity: worst cosine {} (text #{}) <= {min_cos}",
        stored_stats.worst,
        stored_stats.worst_index
    );
}
