#!/usr/bin/env python3
"""embeddings-parity-ref.py OUT_JSON — the Python reference for the
local_model embedding parity check (P5, ADR-193; CI job
`embeddings-parity`).

Runs the ORIGINAL repo's own `LocalModelEmbeddingProvider.embed` (from
the read-only checkout at LOCKED_COMMIT, on PYTHONPATH) with the real
sentence-transformers + PyTorch weights of
paraphrase-multilingual-MiniLM-L12-v2 at the pinned revision, and writes:

    {"model": ..., "revision": ..., "texts": [...],
     "raw":    [[384 floats], ...],   # encode(..., normalize_embeddings=True)
     "stored": [[256 floats], ...]}   # provider.embed(texts) = fit_dim(raw)

The Rust side (rust/app/tests/embeddings_parity.rs) embeds the same
texts with ONNX Runtime + tokenizers and compares both arrays by cosine.

The only deviation from the original's construction: the
SentenceTransformer is built with `revision=REV`, so the reference uses
exactly the revision whose onnx/model.onnx + tokenizer.json the image
ships (the original passes no revision, i.e. whatever `main` is).
"""

import asyncio
import json
import os
import sys

REPO = "sentence-transformers/paraphrase-multilingual-MiniLM-L12-v2"
REV = os.environ.get("EMBEDDING_MODEL_REVISION", "e8f8c211226b894fcb81acc59f3b34ba3efd5f42")

LONG_FA = (
    "در مذهب حنفی، نماز جمعه بر مرد آزاد، مقیم، سالم و بالغ واجب است و "
    "شرایط صحت آن عبارت‌اند از شهر بودن، اذن سلطان، وقت ظهر، خطبه پیش از نماز، "
    "جماعت و اذن عام. "
) * 6
LONG_EN = ("The Maturidi school holds that the intellect can know the existence of God "
           "and the goodness of certain acts even before revelation arrives. ") * 8

TEXTS = [
    "",
    " ",
    "سلام",
    "حکم نماز جمعه در مذهب حنفی چیست؟",
    "ما حكم صلاة الجمعة عند الحنفية؟",
    "What is the ruling on Friday prayer in the Hanafi school?",
    "بِسْمِ ٱللَّهِ ٱلرَّحْمَٰنِ ٱلرَّحِيمِ",
    "ٱلْحَمْدُ لِلَّهِ رَبِّ ٱلْعَٰلَمِينَ",
    "قُلْ هُوَ اللَّهُ أَحَدٌ ۝ اللَّهُ الصَّمَدُ",
    "امام ابومنصور ماتریدی (متوفی ۳۳۳ ق) از متکلمان بزرگ اهل سنت است.",
    "Abu Mansur al-Maturidi died in 333 AH (944 CE) in Samarqand.",
    "زکات فطر قبل از نماز عید پرداخت می‌شود؛ مقدار آن نیم صاع گندم است.",
    "الوضوء: غسل الوجه واليدين إلى المرفقين ومسح ربع الرأس وغسل الرجلين إلى الكعبين.",
    "Mixed: نماز prayer صلاة 123 ۱۲۳ ١٢٣",
    "ZWNJ: می‌خواهم — نیم‌فاصله و کشیده‌ـــ",
    "Emoji 🕌🌙✨ and symbols © ® ™ € ﷼",
    "UPPER lower MiXeD CaSe",
    "tabs\tand\nnewlines\r\nand   spaces",
    "Türkçe: Cuma namazı farz-ı ayındır.",
    "Русский: пятничная молитва обязательна.",
    "中文：星期五的礼拜是义务。",
    "اردو: جمعہ کی نماز فرض ہے۔",
    "Bahasa: Salat Jumat wajib bagi laki-laki.",
    "a",
    "?!",
    "1234567890",
    "https://example.org/fatwa/123?q=salat",
    "پرسش: آیا وضو با لمس زن باطل می‌شود؟ پاسخ: در مذهب حنفی خیر.",
    "سؤال: هل ينقض الوضوء بلمس المرأة؟ الجواب: لا عند الحنفية.",
    "Q: Does touching a woman break wudu? A: Not according to the Hanafis.",
    LONG_FA,
    LONG_EN,
    LONG_FA + " " + LONG_EN,
    "روزه " * 200,
    "اللّه " * 3 + "\u200c" * 5 + "end",
    "repeat " * 40,
    "Al-Fiqh al-Akbar attributed to Abu Hanifa.",
    "الفقه الأكبر المنسوب إلى أبي حنيفة",
    "فقه اکبر منسوب به ابوحنیفه",
    "Last text in the parity corpus, past one batch of 32.",
]


def main() -> int:
    out_path = sys.argv[1]
    from sentence_transformers import SentenceTransformer

    from app.modules.fatwa import embeddings as orig  # original repo, read-only

    assert orig.LocalModelEmbeddingProvider.model_name == REPO, orig.LocalModelEmbeddingProvider.model_name
    provider = orig.LocalModelEmbeddingProvider.__new__(orig.LocalModelEmbeddingProvider)
    provider._model = SentenceTransformer(REPO, revision=REV, device="cpu")
    raw = provider._model.encode(TEXTS, normalize_embeddings=True)
    stored = asyncio.run(provider.embed(list(TEXTS)))
    doc = {
        "model": REPO,
        "revision": REV,
        "max_seq_length": provider._model.max_seq_length,
        "texts": TEXTS,
        "raw": [[float(x) for x in v] for v in raw],
        "stored": stored,
    }
    with open(out_path, "w", encoding="utf-8") as f:
        json.dump(doc, f, ensure_ascii=False)
    print(f"reference: {len(TEXTS)} texts, raw dim {len(doc['raw'][0])}, "
          f"stored dim {len(stored[0])}, max_seq_length {doc['max_seq_length']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
