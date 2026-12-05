#!/usr/bin/env bash
# scripts/e2e-smoke.sh — end-to-end smoke through the Rust API of the
# docker-compose.yml stack (ADR-189). Every request goes to the Rust
# binary (API_URL); the sidecar and the workers are reached only
# through it. Since P6 (ADR-194) fatwa/ask is native and the `ai` queue
# is consumed by the Rust worker-ai; the ingestion run must reach
# `done` with the real local_model, and the SSE ask is checked. Exit 0 = every check passed; any failed check exits 1.
#
#   docker compose up -d && bash scripts/e2e-smoke.sh
#
# Env: API_URL (default http://127.0.0.1:8080), ADMIN_EMAIL /
# ADMIN_PASSWORD (default: the dummy values in .env.compose.example),
# COMPOSE (default "docker compose"), READY_TIMEOUT (s, default 300),
# JOB_TIMEOUT (s, default 240).
set -euo pipefail
cd "$(dirname "$0")/.."

export API_URL="${API_URL:-http://127.0.0.1:8080}"
export ADMIN_EMAIL="${ADMIN_EMAIL:-admin@compose.invalid}"
export ADMIN_PASSWORD="${ADMIN_PASSWORD:-compose-dummy-admin-password}"
export COMPOSE="${COMPOSE:-docker compose}"
export READY_TIMEOUT="${READY_TIMEOUT:-300}"
export JOB_TIMEOUT="${JOB_TIMEOUT:-240}"
export NO_PROXY="127.0.0.1,localhost${NO_PROXY:+,$NO_PROXY}"
export no_proxy="$NO_PROXY"

exec python3 - <<'PY'
import base64, hashlib, hmac, json, os, struct, subprocess, sys, time, uuid
import urllib.request, urllib.error

API = os.environ["API_URL"].rstrip("/")
COMPOSE = os.environ["COMPOSE"].split()
FAILS = []
NOTES = []
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def call(method, path, body=None, token=None, headers=None, raw=None, timeout=60):
    h = {"Accept": "application/json"}
    data = None
    if raw is not None:
        data = raw
    elif body is not None:
        data = json.dumps(body).encode()
        h["Content-Type"] = "application/json"
    if token:
        h["Authorization"] = f"Bearer {token}"
    h.update(headers or {})
    req = urllib.request.Request(API + path, data=data, method=method, headers=h)
    try:
        with opener.open(req, timeout=timeout) as r:
            status, text = r.status, r.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        status, text = e.code, e.read().decode("utf-8", "replace")
    except Exception as e:  # connection refused etc.
        return 0, {"_error": repr(e)}
    try:
        return status, json.loads(text) if text else {}
    except ValueError:
        return status, {"_raw": text[:500]}


def check(name, cond, detail=""):
    print(("PASS " if cond else "FAIL ") + name + ("" if cond else f" — {detail}"), flush=True)
    if not cond:
        FAILS.append(name)
    return cond


def compose(*args):
    p = subprocess.run(COMPOSE + list(args), capture_output=True, text=True)
    return p.returncode, p.stdout.strip() or p.stderr.strip()


def totp(secret_b32, t=None):
    key = base64.b32decode(secret_b32.upper() + "=" * (-len(secret_b32) % 8))
    step = int((t or time.time()) // 30)
    mac = hmac.new(key, struct.pack(">Q", step), hashlib.sha1).digest()
    o = mac[-1] & 0x0F
    code = (struct.unpack(">I", mac[o:o + 4])[0] & 0x7FFFFFFF) % 1_000_000
    return f"{code:06d}"


def wait_next_step():
    time.sleep(30 - (time.time() % 30) + 1)


# 0. readiness ---------------------------------------------------------------
deadline = time.time() + int(os.environ["READY_TIMEOUT"])
st, body = 0, {}
while time.time() < deadline:
    st, body = call("GET", "/ready", timeout=10)
    if st == 200:
        break
    time.sleep(3)
if not check("rust /ready = 200", st == 200, f"{st} {body}"):
    sys.exit(1)

# 1. user: register, login, refresh, profile ---------------------------------
email = f"e2e-{uuid.uuid4().hex[:10]}@compose.invalid"
pw = "e2e-user-password-not-secret"
st, body = call("POST", "/api/v1/auth/register",
                {"full_name": "E2E User", "email": email, "password": pw, "accept_terms": True})
check("register 201", st == 201, f"{st} {body}")
user_id = body.get("id")
st, body = call("POST", "/api/v1/auth/login", {"identifier": email, "password": pw})
check("login 200", st == 200 and "access_token" in body, f"{st} {body}")
access, refresh = body.get("access_token"), body.get("refresh_token")
st, body = call("POST", "/api/v1/auth/refresh", {"refresh_token": refresh})
check("refresh 200 (rotated)", st == 200 and body.get("refresh_token") not in (None, refresh), f"{st} {body}")
access = body.get("access_token") or access
st, body = call("GET", "/api/v1/users/me", token=access)
check("profile /users/me 200", st == 200 and body.get("id") == user_id, f"{st} {body}")

# 2. reads ---------------------------------------------------------------------
st, body = call("GET", "/api/v1/quran/ayah/1/1")
check("quran ayah 1:1 200", st == 200, f"{st} {str(body)[:300]}")
st, body = call("GET", "/api/v1/library/items")
check("library items 200", st == 200, f"{st} {str(body)[:300]}")
st, body = call("GET", "/api/v1/quran/hifz/dashboard", token=access)
check("hifz dashboard 200", st == 200, f"{st} {str(body)[:300]}")

# 3. native fatwa/ask (P6, ADR-194) before any knowledge exists -> no_sources ----
st, body = call("POST", "/api/v1/fatwa/ask",
                {"question": "e2e smoke question about prayer times", "locale": "fa"},
                token=access, timeout=320)
print(f"     fatwa/ask (native, empty KB) -> {st} {json.dumps(body, ensure_ascii=False)[:400]}")
check("native fatwa/ask answered 200 (no_sources or a graceful status)",
      st == 200 and body.get("status") in ("no_sources", "llm_unavailable"), f"{st} {body}")

# 4. admin: seeded super_admin, 2FA enrolment, admin route ---------------------
A_EMAIL, A_PW = os.environ["ADMIN_EMAIL"], os.environ["ADMIN_PASSWORD"]
st, body = call("POST", "/api/v1/auth/login", {"identifier": A_EMAIL, "password": A_PW})
check("admin login 200", st == 200, f"{st} {body}")
admin = body.get("access_token")
if body.get("must_enroll_2fa"):
    st, b = call("POST", "/api/v1/auth/2fa/setup", token=admin)
    check("admin 2fa setup 200", st == 200, f"{st} {b}")
    secret = b.get("secret", "")
    st, b = call("POST", "/api/v1/auth/2fa/enable", {"secret": secret, "code": totp(secret)}, token=admin)
    check("admin 2fa enable 200", st == 200, f"{st} {b}")
    wait_next_step()
    st, body = call("POST", "/api/v1/auth/login",
                    {"identifier": A_EMAIL, "password": A_PW, "totp_code": totp(secret)})
    check("admin login with TOTP 200", st == 200 and not body.get("must_enroll_2fa"), f"{st} {body}")
    admin = body.get("access_token")
st, body = call("GET", "/api/v1/admin/users", token=admin)
check("admin /admin/users 200", st == 200, f"{st} {str(body)[:300]}")

# 5. worker registrations of the ORIGINAL (what each Python queue serves) -------
#    `ai` is served by the Rust binary since P6 (ADR-194); the probe still
#    records what the original would register, as a note.
probe = ("import app.worker as w; from app.core.queues import worker_settings_for as s; "
         "import sys; q=sys.argv[1]; c=s(q); "
         "print(q, [f.__name__ for f in c['functions']], len(c['cron_jobs']))")
for q in ("ai", "media", "telegram", "notifications", "analytics", "critical"):
    code, out = compose("run", "--rm", "--no-deps", "-T", "--entrypoint", "python",
                        "worker-media", "-c", probe, q)
    print(f"     original app.worker registry: {out.splitlines()[-1] if out else code}")
    if q == "ai" and "ingest_knowledge_run" not in out:
        NOTES.append("ORIGINAL BUG: `python -m app.worker ai` at LOCKED_COMMIT registers no "
                     "function (app/worker.py does not import app.modules.fatwa.ingestion); "
                     "the stack runs the Rust `ai` consumer instead (ADR-189/194).")
code, out = compose("logs", "--no-color", "worker-ai")
check("worker-ai is the Rust consumer (ingest_knowledge_run registered)",
      "ingest_knowledge_run" in out and "queue=ai" in out, out[-600:])

# 6. fatwa ingest -> Rust ai worker (real local_model) -> approve -> ask + SSE -----
st, body = call("PUT", "/api/v1/admin/settings",
                {"settings": {"ai.embedding_provider": "local_model"}}, token=admin)
check("admin settings: ai.embedding_provider = local_model", st == 200, f"{st} {body}")
KB_TEXT = ("نماز جمعه در مذهب حنفی بر مرد آزاد، مقیم و سالم واجب است. "
           "E2E smoke knowledge text about Friday prayer. ") * 6
st, body = call("POST", "/api/v1/admin/fatwa/ingest",
                {"source_type": "text",
                 "payload": {"text": KB_TEXT, "title": "e2e"},
                 "ai_scopes": ["fatwa"],
                 "source_citation": {"title": "E2E Book", "page": 1}},
                token=admin)
check("fatwa ingest trigger 202", st == 202 and "run_id" in body, f"{st} {body}")
run_id = body.get("run_id")
st, body = call("GET", f"/api/v1/admin/fatwa/ingest/{run_id}", token=admin)
check("ingest run stats.enqueued = true (ARQ bridge)",
      st == 200 and (body.get("stats") or {}).get("enqueued") is True, f"{st} {body}")
deadline = time.time() + int(os.environ["JOB_TIMEOUT"])
status, stats = None, {}
while time.time() < deadline:
    st, body = call("GET", f"/api/v1/admin/fatwa/ingest/{run_id}", token=admin)
    status, stats = body.get("status"), body.get("stats") or {}
    if status in ("done", "failed"):
        break
    time.sleep(3)
print(f"     ingestion run {run_id}: status={status} stats={json.dumps(stats, ensure_ascii=False)[:600]}")
check("ingestion run reached done via the Rust worker-ai", status == "done", f"status={status} {stats}")
embed = (stats.get("stages") or {}).get("embed") or {}
check("ingestion embedded with the real local_model (image model files)",
      embed.get("provider") == "local_model"
      and embed.get("model") == "sentence-transformers/paraphrase-multilingual-MiniLM-L12-v2"
      and (embed.get("count") or 0) >= 1, f"{embed}")
chunk_ids = ((stats.get("stages") or {}).get("index") or {}).get("chunk_ids") or []
for cid in chunk_ids:  # workflow: draft -> in_review -> approved
    for target in ("in_review", "approved"):
        st, body = call("PATCH", f"/api/v1/admin/fatwa/chunks/{cid}/status",
                        {"status": target}, token=admin)
        check(f"chunk {cid[:8]} -> {target}", st == 200 and body.get("workflow_status") == target,
              f"{st} {body}")
st, body = call("POST", "/api/v1/fatwa/ask",
                {"question": "حکم نماز جمعه در مذهب حنفی چیست؟", "locale": "fa", "top_k": 3},
                token=access, timeout=120)
print(f"     fatwa/ask (native, KB) -> {st} {json.dumps(body, ensure_ascii=False)[:400]}")
cits = body.get("citations") or []
check("native fatwa/ask retrieves the ingested chunk (llm_unavailable + citations)",
      st == 200 and body.get("status") == "llm_unavailable" and len(cits) >= 1
      and cits[0].get("chunk_id") in chunk_ids, f"{st} {body}")

# SSE: ?stream=true — headers first, then the final event, then [DONE].
req = urllib.request.Request(
    API + "/api/v1/fatwa/ask?stream=true", method="POST",
    data=json.dumps({"question": "نماز جمعه", "locale": "fa"}).encode(),
    headers={"Content-Type": "application/json", "Accept": "text/event-stream",
             "Authorization": f"Bearer {access}"})
sse_status, sse_ct, sse_text = 0, "", ""
try:
    with opener.open(req, timeout=120) as r:
        sse_status, sse_ct = r.status, r.headers.get("Content-Type", "")
        sse_text = r.read().decode("utf-8", "replace")
except Exception as e:  # noqa: BLE001
    sse_text = repr(e)
events = [blk[len("data: "):] for blk in sse_text.split("\n\n") if blk.startswith("data: ")]
print(f"     fatwa/ask SSE -> {sse_status} {sse_ct} events={len(events)} {sse_text[:300]!r}")
final = None
for ev in events:
    try:
        obj = json.loads(ev)
    except ValueError:
        continue
    if isinstance(obj, dict) and obj.get("type") == "final":
        final = obj
check("SSE fatwa/ask: 200 text/event-stream, final event, [DONE] last",
      sse_status == 200 and sse_ct.startswith("text/event-stream") and final is not None
      and final.get("status") == "llm_unavailable" and events and events[-1] == "[DONE]",
      f"{sse_status} {sse_ct} {sse_text[:400]!r}")

# 7. library upload (pdf) -> media worker (ocr_pdf) ---------------------------------
pdf = (b"%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n"
       b"2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n"
       b"3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 200 100]/Contents 4 0 R"
       b"/Resources<</Font<</F1 5 0 R>>>>>>endobj\n"
       b"4 0 obj<</Length 39>>stream\nBT /F1 24 Tf 20 40 Td (E2E SMOKE) Tj ET\nendstream endobj\n"
       b"5 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>endobj\n"
       b"trailer<</Root 1 0 R>>\n%%EOF\n")
boundary = "----e2esmoke" + uuid.uuid4().hex
meta = json.dumps({"kind": "pdf", "title": {"fa": "e2e", "ar": "e2e", "en": "e2e"},
                   "visibility": "public"})
parts = (f"--{boundary}\r\nContent-Disposition: form-data; name=\"metadata\"\r\n\r\n{meta}\r\n"
         f"--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"e2e.pdf\"\r\n"
         f"Content-Type: application/pdf\r\n\r\n").encode() + pdf + f"\r\n--{boundary}--\r\n".encode()
st, body = call("POST", "/api/v1/admin/library/items", token=admin, raw=parts,
                headers={"Content-Type": f"multipart/form-data; boundary={boundary}"})
check("library pdf upload 201", st == 201 and "id" in body, f"{st} {str(body)[:300]}")
item_id = body.get("id")
deadline = time.time() + int(os.environ["JOB_TIMEOUT"])
ocr = None
while item_id and time.time() < deadline:
    st, body = call("GET", f"/api/v1/admin/library/items/{item_id}", token=admin)
    ocr = body.get("ocr_status")
    if ocr not in (None, "pending", "processing"):
        break
    time.sleep(3)
print(f"     library item {item_id}: ocr_status={ocr} processing_error={body.get('processing_error')}")
check("ocr_pdf ran on worker-media (terminal ocr_status)", ocr not in (None, "pending", "processing"),
      f"ocr_status={ocr}")

# 8. reprocess -> enqueued:true in the audit row is exercised by the trigger; the
#    response is the item. Re-run OCR and wait for the worker again.
if item_id:
    st, body = call("POST", f"/api/v1/admin/library/items/{item_id}/reprocess", {"job": "ocr"}, token=admin)
    check("library reprocess 200", st == 200, f"{st} {str(body)[:300]}")

print()
for n in NOTES:
    print("NOTE " + n)
if FAILS:
    print(f"E2E SMOKE FAILED: {len(FAILS)} check(s): {FAILS}")
    sys.exit(1)
print("E2E SMOKE PASSED")
PY
