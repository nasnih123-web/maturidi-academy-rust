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
#   The only additions are the PDF fonts (ADR-191).

FROM rust:1.100-slim-bookworm AS build
WORKDIR /code
COPY Cargo.toml Cargo.lock ./
COPY rust ./rust
RUN cargo build --release -p maturidi-api-rs --locked

# PDF fonts (ADR-191): the native certificate/receipt renderer looks
# up the same system font paths the Python image used. Only the three
# .ttf files are copied into the runtime image (fonts-noto-core alone
# is ~100 MB of other scripts).
FROM debian:bookworm-slim AS fonts
RUN apt-get update \
    && apt-get install -y --no-install-recommends fonts-noto-core fonts-dejavu-core \
    && rm -rf /var/lib/apt/lists/*

FROM debian:bookworm-slim AS runtime
# ca-certificates: outbound HTTPS (Resend, Kavenegar, S3/R2, AlQuran Cloud,
# payment gateways, GitHub) — rustls bundles its own roots for most
# clients, the system store covers anything that reads native roots.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m -u 10001 appuser
COPY --from=fonts /usr/share/fonts/truetype/noto/NotoSansArabic-Regular.ttf /usr/share/fonts/truetype/noto/NotoSansArabic-Regular.ttf
COPY --from=fonts /usr/share/fonts/truetype/noto/NotoNaskhArabic-Regular.ttf /usr/share/fonts/truetype/noto/NotoNaskhArabic-Regular.ttf
COPY --from=fonts /usr/share/fonts/truetype/dejavu/DejaVuSans.ttf /usr/share/fonts/truetype/dejavu/DejaVuSans.ttf
WORKDIR /code
COPY --from=build /code/target/release/maturidi-api-rs ./maturidi-api-rs
RUN mkdir -p /code/storage && chown -R appuser:appuser /code
USER appuser
# Documentation only: Railway injects PORT and routes to it.
EXPOSE 8000
# No HEALTHCHECK here on purpose — Railway probes the healthcheck path
# (/ready, RAILWAY.md §2); the same image is not reused for workers.
CMD ["./maturidi-api-rs"]
