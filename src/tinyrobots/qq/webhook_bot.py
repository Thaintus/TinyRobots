from __future__ import annotations

import asyncio
from contextlib import asynccontextmanager
import json
import logging
from typing import TYPE_CHECKING, Any, AsyncIterator

from fastapi import FastAPI, HTTPException, Request
from fastapi.responses import JSONResponse

from .commands import CommandHandler
from .crypto import sign_webhook_validation, verify_webhook_signature

if TYPE_CHECKING:
    from ..service import MonitorService

logger = logging.getLogger(__name__)


def register_webhook_routes(app: FastAPI, service: MonitorService) -> None:
    """Mount QQ Official Bot Webhook endpoint (op=13 validation + Ed25519 verify) on an existing FastAPI app."""
    commands = CommandHandler(service)
    bg_tasks: set[asyncio.Task[Any]] = set()
    webhook_path = service.config.qq.webhook.path

    def _on_done(task: asyncio.Task[Any]) -> None:
        bg_tasks.discard(task)
        if task.cancelled():
            return
        exc = task.exception()
        if exc is not None:
            logger.warning("QQ webhook dispatch task failed: %s", exc)

    async def _on_shutdown() -> None:
        tasks = list(bg_tasks)
        for t in tasks:
            t.cancel()
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)
        bg_tasks.clear()
        await commands.close()

    prev_lifespan = app.router.lifespan_context

    @asynccontextmanager
    async def _webhook_lifespan(target_app: FastAPI) -> AsyncIterator[Any]:
        async with prev_lifespan(target_app) as state:
            try:
                yield state
            finally:
                await _on_shutdown()

    app.router.lifespan_context = _webhook_lifespan

    @app.post(webhook_path)
    async def qq_webhook(request: Request) -> JSONResponse:
        secret = service.config.qq.client_secret
        if not secret:
            raise HTTPException(status_code=503, detail="QQ_CLIENT_SECRET is not configured")

        raw_body = await request.body()
        try:
            payload = json.loads(raw_body.decode("utf-8"))
        except (UnicodeDecodeError, ValueError) as exc:
            raise HTTPException(status_code=400, detail="Invalid JSON payload") from exc

        if not isinstance(payload, dict):
            raise HTTPException(status_code=400, detail="Payload must be a JSON object")

        op = payload.get("op")
        if op == 13:
            data = payload.get("d") or {}
            plain_token = str(data.get("plain_token") or "")
            event_ts = str(data.get("event_ts") or "")
            if not plain_token or not event_ts:
                raise HTTPException(status_code=400, detail="Missing plain_token or event_ts")
            signature = sign_webhook_validation(secret, event_ts, plain_token)
            logger.info("Responded to QQ webhook validation challenge (op=13)")
            return JSONResponse({"plain_token": plain_token, "signature": signature})

        sig_header = request.headers.get("X-Signature-Ed25519")
        ts_header = request.headers.get("X-Signature-Timestamp")
        if not verify_webhook_signature(secret, sig_header, ts_header, raw_body):
            logger.warning("Rejected QQ webhook request with invalid Ed25519 signature")
            raise HTTPException(status_code=401, detail="Invalid signature")

        if op == 0:
            task = asyncio.create_task(commands.handle_dispatch(payload))
            bg_tasks.add(task)
            task.add_done_callback(_on_done)

        return JSONResponse({"op": 12, "d": 0})


def create_webhook_app(service: MonitorService) -> FastAPI:
    """Create standalone FastAPI app implementing QQ Official Bot Webhook."""
    app = FastAPI(title="TinyRobots QQ Webhook", docs_url=None, redoc_url=None)

    @app.get("/health")
    async def health() -> dict[str, Any]:
        return {
            "status": "ok",
            "dry_run": service.config.qq.effective_dry_run,
            "enabled_sources": len(service.config.enabled_sources),
            "targets": len(service.get_push_targets()),
            "pending_pushes": service.store.count_pending_pushes(),
        }

    register_webhook_routes(app, service)
    return app
