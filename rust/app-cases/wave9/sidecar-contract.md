# Sidecar contract — the 6 routes that need the Python toolchain

Wave 9 PR-3 (ADR-159), amended by P3 (ADR-191) and P6 (ADR-194). The
Rust binary owns no ASR / STT engine, so these 6 routes (hifz grading
#3–#6, voice #7–#8) forward to the Python sidecar
(`SIDECAR_URL`) and nothing else does. The old proxy fallback is gone
(ADR-133); this contract is the whole relationship between the two
processes. The Python side is the original repo's API, unmodified —
this document states what it must serve, so staging (PR-4) can verify
each route against the real sidecar instead of a mock.

> **P3 (ADR-191): `GET /api/v1/finance/receipts/{donation_id}` is no
> longer a sidecar route** — the receipt PDF is rendered natively
> (krilla + rustybuzz + unicode-bidi); row #2 stays, struck through.
>
> **P6 (ADR-194): `POST /api/v1/fatwa/ask` is no longer a sidecar
> route.** It is served natively by the Rust binary (retrieval with the
> native embeddings of P5/ADR-193, Claude over HTTP, the same quota,
> persistence and SSE byte format). It keeps its number in the table
> below, struck through, so the numbering of the other routes is stable
> across documents. The `ai` ARQ queue (`ingest_knowledge_run`) is also
> consumed by the Rust binary (`./maturidi-api-rs worker ai`), so the
> Python side no longer needs an `ai` worker. It still needs the LLM key
> and its embedding stack for route #8 (`voice/ask`), whose `fatwa`
> intent calls the original `fatwa.service` inside the sidecar.

## Rules common to all 6 routes

- **Forwarding is verbatim**: same method, path, query, headers
  (except `Host`, which reqwest sets for the sidecar, and the
  hop-by-hop headers `Content-Length` / `Transfer-Encoding` /
  `Connection`, which the streaming body owns) and the same body.
  Status, headers and body come back verbatim.
- **Auth is enforced by the sidecar, not by the forwarder.** The
  `Authorization` header is forwarded untouched; the forwarder does
  not decode it. With no sidecar configured, the 503 below is
  returned *before* any auth check — the client learns the route is
  unavailable, not whether its token was valid.
- **No retries.** Every one of these is a POST whose execution is not
  idempotent — a grade consumes an attempt, a transcribe/ask consumes AI
  quota. A retry could double-charge or double-record. One attempt;
  on failure the honest 503 below.
- **Timeouts (ADR-187).** Three separate bounds:
  - **connect** — `SIDECAR_CONNECT_TIMEOUT_SECS` (env, seconds,
    `0` = 5 s). A dead or black-holed sidecar answers the 503 within
    this bound, not the route timeout.
  - **time to response headers** — per-route (table below).
    `SIDECAR_TIMEOUT_SECS` (env, seconds, `0` = per-route defaults)
    overrides every route at once — an operations knob and the knob the
    tests use. No headers in time → 503 with the route's code, never a
    502 and never a partial body.
  - **body idle** — `SIDECAR_STREAM_IDLE_SECS` (env, seconds,
    `0` = 120 s): the longest silence allowed between two body chunks.
    There is **no total body timeout**: a long SSE answer that keeps
    producing is never cut. On a stall (or an upstream error after the
    headers) an SSE stream ends with
    `data: {"type":"error","error":"<route code>"}` then
    `data: [DONE]`; any other body is aborted (connection error), never
    delivered silently truncated.
- **Gateway failures become the standard envelope (ADR-187).** An
  upstream 502/503/504 whose `Content-Type` is not JSON (an edge's HTML
  error page, a crashed uvicorn) is answered as the route's 503
  `{"error":{"code":"<route code>","message":"سرویس جانبی در دسترس نیست"}}`.
  The sidecar's own JSON 5xx and every 4xx pass through verbatim.
- **Stripped request headers**: `Host`, the hop-by-hop set
  (`Connection`, `Keep-Alive`, `TE`, `Trailer`, `Transfer-Encoding`,
  `Upgrade`, `Proxy-*`, anything `Connection` lists), `Content-Length`,
  and `Expect` — the forwarder has already read the whole body, so a
  forwarded `100-continue` would make the sidecar wait for nothing.
- **Body caps are enforced by the forwarder before any byte is sent
  upstream**, so a malicious client cannot make the Rust process
  buffer or forward an unbounded body. Over-cap answers carry the
  Python-equivalent error code (below), not a generic 413.
- **Streaming is never buffered.** The forwarder streams every
  upstream body chunk-by-chunk (`Body::from_stream`) instead of
  collecting it; an upstream `text/event-stream` reaches the client
  event by event (this was written for `fatwa/ask?stream=true`, which
  is native since P6; the forwarder keeps the behaviour for any
  streaming answer). There is no code path that buffers a whole
  upstream body.
- **Unset or unreachable sidecar → 503** with the route's code
  (below) and the Persian message `سرویس جانبی در دسترس نیست`.
  Never a 502, never a faked success, never a fallback to a local
  implementation that does not exist.

## Per-route contract

| # | Route | Request (Python shape) | Response (Python shape) | Timeout | Body cap / over-cap | 503 code |
|---|---|---|---|---|---|---|
| ~~1~~ | ~~`POST /api/v1/fatwa/ask`~~ | **Native since P6 (ADR-194)** — not forwarded. Same `AskIn`/`AskOut`/SSE contract, now implemented in `routes_fatwa_ask.rs` | — | — | — | — |
| 2 | ~~`GET /api/v1/finance/receipts/{donation_id}`~~ | **Native since ADR-191** — the receipt PDF is rendered by the Rust binary; this route is no longer forwarded. | — | — | — | — |
| 3 | `POST /api/v1/quran/hifz/attempts/{attempt_id}/grade` | multipart: `surah` 1–114, `ayah` 1–286, `audio` file. Audio is transient, never stored | `HifzGradeOut`: `attempt_id`, `surah`, `ayah`, `word_index?`, `engine_used`, thresholds green ≥0.8 / amber 0.5–0.8, `timing_source` phoneme/dtw_fallback/none, `words`, counts | 300 s | 32 MB / 413 `hifz_audio_too_large` | `hifz_asr_unavailable` |
| 4 | `POST /api/v1/quran/hifz/attempts/{attempt_id}/grade-word` | As #3 plus `word_index` ≥ 0 | `HifzGradeOut` (same shape) | 300 s | 32 MB / 413 `hifz_audio_too_large` | `hifz_asr_unavailable` |
| 5 | `POST /api/v1/quran/hifz/tests/{test_id}/questions/{question_id}/answer` | multipart audio | `HifzTestAnswerOut`: `question_id`, `status`, `score?`, counts, `peek_count`, `raw_events` | 300 s | 32 MB / 413 `hifz_audio_too_large` | `hifz_asr_unavailable` |
| 6 | `POST /api/v1/quran/hifz/voice-search` | multipart audio | `HifzVoiceSearchOut`: `engine_used`, `level`, `candidates`, `note`. Results are probabilistic, not definitive | 300 s | 32 MB / 413 `hifz_audio_too_large` | `hifz_asr_unavailable` |
| 7 | `POST /api/v1/voice/transcribe` | multipart: `file`, optional `lang`. AI quota `voice.transcribe` is applied by the sidecar *before* processing | `TranscribeOut`: `text`, `language`, `duration_s`, `stt_ms`, `provider` | 180 s | `voice.max_audio_mb` setting / 422 `audio_too_large` | `voice_stt_unavailable` |
| 8 | `POST /api/v1/voice/ask` | multipart audio. AI quota `voice.ask` is applied by the sidecar first | `AskOut`: `intent` quran/fatwa/general, `lang` fa/ar, `text`, `transcript?`, `audio_kind` recitation/tts/none, `audio_url`/`base64`/`mime?`, `notice?`, `ayah?`. Quran intent returns only a real recitation URL, never TTS audio | 180 s | `voice.max_audio_mb` setting / 422 `audio_too_large` | `voice_stt_unavailable` |

Timeout reasoning (ADR-159): the sidecar's own work is slow —
faster-whisper on up to ~15 minutes of audio for
#3–#6 — so the timeouts are generous; they exist to bound a hung
sidecar, not to rush a slow one. The 300 s ASR figure covers the
32 MB cap at the slowest plausible transcription speed with margin;
the 180 s voice figure covers the same for the shorter voice clips.
If staging shows real p99 latencies above these, the numbers move in
the contract (and the ADR), not silently in code.

Body-cap reasoning: the 32 MB audio cap is Python's
`MAX_AUDIO_BYTES` (hifz, ~15 min mono 16 kHz WAV); the voice cap is
the `voice.max_audio_mb` setting read by the sidecar — the forwarder
cannot read that setting, so it enforces the same 32 MB ceiling and
lets the sidecar apply the tighter configured cap itself. (The 1 MB
fatwa cap went with the route in P6; the native handler validates
`AskIn` itself.)

## What the Python sidecar must serve (staging checklist, PR-4)

For each route above, staging must prove against the *real* sidecar
(not the mock in `wave9_pr3.rs`): the route exists, the shapes match,
the quota is consumed before processing for #7/#8, and the 503 codes above are
what the Rust binary returns when the sidecar is stopped. The mock
tests prove the forwarder; only staging proves the pair.

## What PR-3 changed in the forwarder (vs Wave 8)

- Per-route timeouts (was: the shared 30 s client timeout for all
  routes — too short for LLM/ASR, and the same for a PDF as for a
  15-minute transcription).
- Per-route body caps (was: `to_bytes(body, usize::MAX)` —
  unbounded; and the axum router's 2 MB default body limit was
  silently capping the audio routes below their 32 MB contract —
  see ADR-161).
- Streaming upstream bodies (was: `upstream.bytes().await` buffered
  the whole response, which broke SSE for `?stream=true`: no event
  could reach the client until generation finished).
- No retries (was: also none — now stated as a rule, not an
  accident, because a future "add retries" change must confront the
  idempotency argument above).

## Environment (ADR-187/188)

| Variable | Default | Meaning |
|---|---|---|
| `SIDECAR_URL` | unset | Internal URL of the Python sidecar (`http://sidecar:8000` in compose). Unset → every route's 503. |
| `SIDECAR_TIMEOUT_SECS` | `0` (per-route) | Time-to-headers override for every route. |
| `SIDECAR_CONNECT_TIMEOUT_SECS` | `0` (= 5 s) | TCP connect bound. |
| `SIDECAR_STREAM_IDLE_SECS` | `0` (= 120 s) | Per-chunk body idle bound; no total body bound. |
| `JOB_BRIDGE` | unset (off) | `arq` → triggers enqueue ARQ jobs for the workers (ADR-188); the `ai` queue's consumer is the Rust binary since P6 (ADR-194). |
| `EMBEDDING_MODEL_DIR` | `/opt/models/paraphrase-multilingual-MiniLM-L12-v2` (set in the image) | Rust `local_model` files: `model.onnx` + `tokenizer.json` (ADR-193). Not a sidecar variable. |
| `ANTHROPIC_MESSAGES_URL` | `https://api.anthropic.com/v1/messages` | Rust LLM endpoint override (tests, gateways; ADR-194). The key stays the `ai.claude_api_key` setting. |

## Database URL — one database, two spellings

The Rust binary and the Python sidecar/workers/migrations must point at
the **same** Postgres database, but each driver wants its own URL form:

- Rust (`DATABASE_URL` of the Rust service): `postgres://user:pw@host:5432/db`
- Python (`DATABASE_URL` of the sidecar, workers and the `migrate`
  one-off): `postgresql+asyncpg://user:pw@host:5432/db` — SQLAlchemy's
  async driver; a plain `postgres://` makes the Python app fail at
  startup.

The secrets that sign or encrypt shared data — `JWT_SECRET`,
`ENCRYPTION_KEY` (+ any `ENCRYPTION_KEY_*` rotation keys) and
`STORAGE_SIGNING_SECRET` (+ rotation) — must be byte-identical on both
sides: a token issued by Rust is verified by the sidecar (it enforces
auth on the forwarded routes), and a value encrypted by one is read by
the other. `docker-compose.yml` + `.env.compose.example` at the repo
root wire all of this for a local/CI stack (ADR-189).
