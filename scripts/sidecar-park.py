"""Run the original Python API as the sidecar with its moved loops parked (ADR-190).

Since P2 the Rust worker (`maturidi-api-rs worker`) owns:

- the domain-event dispatcher (`app.core.dispatcher.run_dispatcher`) — it
  must be the ONLY one, so the sidecar's copy is parked here;
- the widget usage flush (`app.modules.api_keys.counter.run_usage_flush_loop`)
  — the Rust API owns the widget routes and flushes the same Redis keys;
  a second, non-atomic Python drainer could apply a delta twice;
- the ws_tickets cleanup (`app.modules.auth.service.run_ws_ticket_cleanup_loop`)
  and the hifz retention (`app.modules.quran.hifz_retention.run_hifz_retention_loop`).

The original repo is not modified: this wrapper replaces those four
coroutine functions on their modules BEFORE `app.main` is imported (the
lifespan looks them up at call time), then starts uvicorn in-process
exactly like the compose command did before. Everything else in the
lifespan is unchanged — including the Redis bus LISTENER, so the
sidecar still receives the events the Rust dispatcher PUBLISHes.

Usage (cwd = the original apps/api, i.e. the image's WORKDIR):
    python /park/sidecar_park.py [--host 0.0.0.0] [--port 8000]
"""
from __future__ import annotations

import argparse
import asyncio
import logging
import os
import sys

sys.path.insert(0, os.getcwd())

log = logging.getLogger("maturidi.sidecar_park")

PARKED = []


def _park(module_name: str, attr: str) -> None:
    import importlib

    module = importlib.import_module(module_name)
    original = getattr(module, attr)

    async def parked(*_args, **_kwargs):
        log.warning(
            "%s.%s parked on the sidecar (ADR-190): the Rust worker owns it",
            module_name,
            attr,
        )
        # Wait forever; the lifespan cancels it (or sets stop_event) on shutdown.
        stop_event = _args[0] if _args and isinstance(_args[0], asyncio.Event) else None
        if stop_event is not None:
            await stop_event.wait()
            return None
        await asyncio.Event().wait()
        return None

    parked.__wrapped__ = original  # type: ignore[attr-defined]
    setattr(module, attr, parked)
    PARKED.append(f"{module_name}.{attr}")


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--host", default="0.0.0.0")
    parser.add_argument("--port", type=int, default=8000)
    parser.add_argument("--timeout-graceful-shutdown", type=int, default=30)
    args = parser.parse_args()

    _park("app.core.dispatcher", "run_dispatcher")
    _park("app.modules.api_keys.counter", "run_usage_flush_loop")
    _park("app.modules.auth.service", "run_ws_ticket_cleanup_loop")
    _park("app.modules.quran.hifz_retention", "run_hifz_retention_loop")
    print("sidecar-park: parked " + ", ".join(PARKED), flush=True)

    import uvicorn

    uvicorn.run(
        "app.main:app",
        host=args.host,
        port=args.port,
        timeout_graceful_shutdown=args.timeout_graceful_shutdown,
    )


if __name__ == "__main__":
    main()
