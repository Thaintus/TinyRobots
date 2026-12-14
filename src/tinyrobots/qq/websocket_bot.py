from __future__ import annotations

import asyncio
import json
import logging
from typing import TYPE_CHECKING, Any

import websockets

from .commands import CommandHandler

if TYPE_CHECKING:
    from ..service import MonitorService

logger = logging.getLogger(__name__)

# Official QQ Bot Gateway Intent bitmasks
INTENT_GROUP_AND_C2C_EVENT = 1 << 25  # 33554432: C2C & Group messages
INTENT_PUBLIC_GUILD_MESSAGES = 1 << 30  # 1073741824: Public guild @bot messages


class QQWebSocketRunner:
    """QQ Official Bot WebSocket v2 Gateway client (no public IP / HTTPS domain required)."""

    def __init__(self, service: MonitorService, *, include_guild_intent: bool = False) -> None:
        self.service = service
        self.commands = CommandHandler(service)
        self.intents = INTENT_GROUP_AND_C2C_EVENT
        if include_guild_intent or service.config.qq.channel_ids:
            self.intents |= INTENT_PUBLIC_GUILD_MESSAGES
        self._session_id: str | None = None
        self._last_seq: int | None = None
        self._bg_tasks: set[asyncio.Task[Any]] = set()

    def _spawn(self, coro: Any) -> None:
        task = asyncio.create_task(coro)
        self._bg_tasks.add(task)
        task.add_done_callback(self._bg_tasks.discard)

    async def run(self, stop_event: asyncio.Event) -> None:
        if not self.service.config.qq.has_credentials:
            logger.warning("QQ_APP_ID / QQ_CLIENT_SECRET not set; WebSocket gateway disabled (monitor runs in dry-run).")
            return

        backoff = 2.0
        while not stop_event.is_set():
            try:
                gateway_url = await self.service.qq_client.get_gateway_url()
                logger.info("Connecting to QQ Bot WebSocket gateway: %s", gateway_url)
                await self._connect_once(gateway_url, stop_event)
                backoff = 2.0
            except asyncio.CancelledError:
                break
            except Exception as exc:
                logger.warning("QQ WebSocket disconnected: %s (reconnecting in %.1fs)", exc, backoff)
                try:
                    await asyncio.wait_for(stop_event.wait(), timeout=backoff)
                except asyncio.TimeoutError:
                    pass
                backoff = min(60.0, backoff * 2)

        for task in list(self._bg_tasks):
            task.cancel()
        if self._bg_tasks:
            await asyncio.gather(*self._bg_tasks, return_exceptions=True)

    async def _connect_once(self, gateway_url: str, stop_event: asyncio.Event) -> None:
        async with websockets.connect(gateway_url, ping_interval=None, max_size=4 * 1024 * 1024) as ws:
            hello_raw = await asyncio.wait_for(ws.recv(), timeout=15.0)
            hello = json.loads(hello_raw)
            if hello.get("op") != 10:
                raise RuntimeError(f"Expected Hello (op=10), got: {hello}")

            interval_ms = int((hello.get("d") or {}).get("heartbeat_interval", 41250))
            heartbeat_interval = max(5.0, interval_ms / 1000.0)

            token = await self.service.qq_client.get_access_token()
            if self._session_id and self._last_seq is not None:
                logger.info("Resuming QQ WebSocket session")
                await ws.send(
                    json.dumps(
                        {
                            "op": 6,
                            "d": {
                                "token": f"QQBot {token}",
                                "session_id": self._session_id,
                                "seq": self._last_seq,
                            },
                        }
                    )
                )
            else:
                await ws.send(
                    json.dumps(
                        {
                            "op": 2,
                            "d": {
                                "token": f"QQBot {token}",
                                "intents": self.intents,
                                "shard": [0, 1],
                                "properties": {
                                    "$os": "python",
                                    "$browser": "TinyRobots",
                                    "$device": "TinyRobots",
                                },
                            },
                        }
                    )
                )

            hb_task = asyncio.create_task(self._heartbeat_loop(ws, heartbeat_interval, stop_event))
            try:
                while not stop_event.is_set():
                    recv_task = asyncio.create_task(ws.recv())
                    stop_task = asyncio.create_task(stop_event.wait())
                    done, pending = await asyncio.wait(
                        {recv_task, stop_task},
                        return_when=asyncio.FIRST_COMPLETED,
                    )
                    for p in pending:
                        p.cancel()
                    if stop_task in done:
                        await ws.close()
                        return
                    raw_msg = recv_task.result()
                    payload = json.loads(raw_msg)
                    should_reconnect = self._handle_frame(payload)
                    if should_reconnect:
                        await ws.close()
                        return
            finally:
                hb_task.cancel()
                await asyncio.gather(hb_task, return_exceptions=True)

    async def _heartbeat_loop(self, ws: Any, interval: float, stop_event: asyncio.Event) -> None:
        while not stop_event.is_set():
            try:
                await asyncio.wait_for(stop_event.wait(), timeout=interval)
                return
            except asyncio.TimeoutError:
                await ws.send(json.dumps({"op": 1, "d": self._last_seq}))

    def _handle_frame(self, payload: dict[str, Any]) -> bool:
        op = payload.get("op")
        seq = payload.get("s")
        if isinstance(seq, int):
            self._last_seq = seq

        if op == 11:  # Heartbeat ACK
            return False
        if op == 7:  # Reconnect
            logger.info("QQ Gateway requested reconnect (op=7)")
            return True
        if op == 9:  # Invalid session
            resumable = bool(payload.get("d", False))
            logger.warning("QQ Gateway invalid session (op=9, resumable=%s)", resumable)
            if not resumable:
                self._session_id = None
                self._last_seq = None
                self.service.qq_client.invalidate_token()
            return True
        if op == 0:  # Dispatch
            event_type = str(payload.get("t") or "")
            if event_type == "READY":
                data = payload.get("d") or {}
                self._session_id = data.get("session_id")
                bot_user = (data.get("user") or {}).get("username", "unknown")
                logger.info("QQ Bot WebSocket READY (bot=%s, intents=%s)", bot_user, self.intents)
                return False
            if event_type == "RESUMED":
                logger.info("QQ Bot WebSocket session RESUMED")
                return False
            self._spawn(self.commands.handle_dispatch(payload))
        return False
