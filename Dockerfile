# Maturidi Academy API — Rust (production image)
#
# Multi-stage build for the pure-Rust Axum server (no proxy fallback, no
# Python runtime). The Quran data under rust/app/data/ is compiled into
# the binary with include_str!, so the runtime image needs only the
# binary, CA roots for outbound TLS, and a non-root user.
#
# Build context: the repository root (the Cargo workspace lives there).
# Built in CI on every push by the `docker` job (ADR-150), which also
# boots the image and probes it (ADR-171): /health answers on $PORT, and
# APP_ENV=production with local storage refuses to boot (ADR-162).
# Not yet built on Railway (Release Blockers #11).
#
# Deploy contract (RAILWAY.md):
# - Start: the image CMD itself — no shell wrapper, no start script.
#   The binary reads PORT (default 8000) and binds 0.0.0.0:$PORT.
# - No migrations and no seed run here, ever (ADR-171): the schema is
#   moved only by scripts/release-migrate.sh as one explicit release step.
# - Storage: S3-compatible in production (ADR-162). /code/storage exists
#   only for APP_ENV=dev/test runs of this image; nothing durable lives
#   in the container.
# - Kept minimal on purpose: the original's Python image needed
#   ffmpeg/tesseract/poppler for the media toolchain; the Rust binary
#   owns no media toolchain (ADR-137), so none of those are installed.
#   The only additions are the PDF fonts (ADR-191) and the embedding
#   model (ADR-193).
# - P5 (ADR-193): the local_model embedding files (pinned
#   paraphrase-multilingual-MiniLM-L12-v2 onnx/model.onnx +
#   tokenizer.json, sha256-checked by scripts/fetch-embedding-model.sh)
#   are baked in at EMBEDDING_MODEL_DIR. ONNX Runtime is linked
#   statically into the binary (ort `download-binaries`), which is C++:
#   the build stage needs g++ (libstdc++ to link against), the runtime
#   libstdc++6. The base is Debian trixie (glibc 2.41, GCC 14), not
#   bookworm: the prebuilt ORT archive references glibc 2.38 symbols
#   (`__isoc23_strtol`, …) and GCC 13 libstdc++ symbols
#   (`basic_string::_M_replace_cold`) that bookworm's glibc 2.36 /
#   GCC 12 do not have — the link fails there. The same image runs the
#   `ai` queue consumer (`./maturidi-api-rs worker ai`, ADR-194).

FROM debian:trixie-slim AS model
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
COPY scripts/fetch-embedding-model.sh /usr/local/bin/fetch-embedding-model.sh
RUN sh /usr/local/bin/fetch-embedding-model.sh /opt/models/paraphrase-multilingual-MiniLM-L12-v2

FROM rust:1.100-slim-trixie AS build
# g++: the statically linked ONNX Runtime archive needs libstdc++ at
# link time (rust-lld: unable to find library -lstdc++ without it).
RUN apt-get update \
    && apt-get install -y --no-install-recommends g++ \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /code
COPY Cargo.toml Cargo.lock ./
COPY rust ./rust
RUN cargo build --release -p maturidi-api-rs --locked

# PDF fonts (ADR-191): the native certificate/receipt renderer looks
# up the same system font paths the Python image used. Only the three
# .ttf files are copied into the runtime image (fonts-noto-core alone
# is ~100 MB of other scripts).
FROM debian:trixie-slim AS fonts
RUN apt-get update \
    && apt-get install -y --no-install-recommends fonts-noto-core fonts-dejavu-core \
    && rm -rf /var/lib/apt/lists/*

FROM debian:trixie-slim AS runtime
# ca-certificates: outbound HTTPS (Resend, Kavenegar, S3/R2, AlQuran Cloud,
# payment gateways, GitHub) — rustls bundles its own roots for most
# clients, the system store covers anything that reads native roots.
# libstdc++6: the C++ runtime of the statically linked ONNX Runtime.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libstdc++6 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m -u 10001 appuser
COPY --from=fonts /usr/share/fonts/truetype/noto/NotoSansArabic-Regular.ttf /usr/share/fonts/truetype/noto/NotoSansArabic-Regular.ttf
COPY --from=fonts /usr/share/fonts/truetype/noto/NotoNaskhArabic-Regular.ttf /usr/share/fonts/truetype/noto/NotoNaskhArabic-Regular.ttf
COPY --from=fonts /usr/share/fonts/truetype/dejavu/DejaVuSans.ttf /usr/share/fonts/truetype/dejavu/DejaVuSans.ttf
WORKDIR /code
COPY --from=build /code/target/release/maturidi-api-rs ./maturidi-api-rs
COPY --from=model /opt/models /opt/models
ENV EMBEDDING_MODEL_DIR=/opt/models/paraphrase-multilingual-MiniLM-L12-v2
RUN mkdir -p /code/storage && chown -R appuser:appuser /code
USER appuser
# Documentation only: Railway injects PORT and routes to it.
EXPOSE 8000
# No HEALTHCHECK here on purpose — Railway probes the healthcheck path
# (/ready, RAILWAY.md §2). The same image also runs the `ai` worker
# with the command `./maturidi-api-rs worker ai` (no HTTP port).
CMD ["./maturidi-api-rs"]
