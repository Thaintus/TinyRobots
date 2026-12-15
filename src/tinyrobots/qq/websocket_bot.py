from __future__ import annotations

import asyncio
import json
import logging
import time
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
        self._missed_hb_acks: int = 0

    def _on_bg_task_done(self, task: asyncio.Task[Any]) -> None:
        self._bg_tasks.discard(task)
        if task.cancelled():
            return
        exc = task.exception()
        if exc is not None:
            logger.warning("QQ WebSocket dispatch task failed: %s", exc)

    def _spawn(self, coro: Any) -> None:
        task = asyncio.create_task(coro)
        self._bg_tasks.add(task)
        task.add_done_callback(self._on_bg_task_done)

    async def run(self, stop_event: asyncio.Event) -> None:
        if not self.service.config.qq.has_credentials:
            logger.warning("QQ_APP_ID / QQ_CLIENT_SECRET not set; WebSocket gateway disabled (monitor runs in dry-run).")
            return

        backoff = 2.0
        try:
            while not stop_event.is_set():
                started = time.monotonic()
                try:
                    gateway_url = await self.service.qq_client.get_gateway_url()
                    logger.info("Connecting to QQ Bot WebSocket gateway: %s", gateway_url)
                    await self._connect_once(gateway_url, stop_event)
                    if stop_event.is_set():
                        break
                    # Avoid tight reconnect storms when gateway repeatedly returns op=9 or closes immediately
                    if (time.monotonic() - started) >= 15.0:
                        backoff = 2.0
                    else:
                        logger.info("QQ WebSocket session ended quickly; waiting %.1fs before reconnect", backoff)
                        try:
                            await asyncio.wait_for(stop_event.wait(), timeout=backoff)
                        except asyncio.TimeoutError:
                            pass
                        backoff = min(60.0, backoff * 2)
                except asyncio.CancelledError:
                    break
                except Exception as exc:
                    if (time.monotonic() - started) >= 15.0:
                        backoff = 2.0
                    logger.warning("QQ WebSocket disconnected: %s (reconnecting in %.1fs)", exc, backoff)
                    try:
                        await asyncio.wait_for(stop_event.wait(), timeout=backoff)
                    except asyncio.TimeoutError:
                        pass
                    backoff = min(60.0, backoff * 2)
        finally:
            for task in list(self._bg_tasks):
                task.cancel()
            if self._bg_tasks:
                await asyncio.gather(*self._bg_tasks, return_exceptions=True)
            await self.commands.close()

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

            self._missed_hb_acks = 0
            hb_task = asyncio.create_task(self._heartbeat_loop(ws, heartbeat_interval, stop_event))
            stop_task = asyncio.create_task(stop_event.wait())
            recv_task: asyncio.Task[Any] | None = None
            try:
                while not stop_event.is_set():
                    recv_task = asyncio.create_task(ws.recv())
                    done, _ = await asyncio.wait(
                        {recv_task, hb_task, stop_task},
                        return_when=asyncio.FIRST_COMPLETED,
                    )
                    if stop_task in done:
                        recv_task.cancel()
                        await asyncio.gather(recv_task, return_exceptions=True)
                        recv_task = None
                        await ws.close()
                        return
                    if hb_task in done:
                        recv_task.cancel()
                        await asyncio.gather(recv_task, return_exceptions=True)
                        recv_task = None
                        # Propagate heartbeat send/ACK timeout error so run() reconnects cleanly
                        hb_task.result()
                        return
                    raw_msg = recv_task.result()
                    recv_task = None
                    payload = json.loads(raw_msg)
                    should_reconnect = self._handle_frame(payload)
                    if should_reconnect:
                        await ws.close()
                        return
            finally:
                for t in (recv_task, hb_task, stop_task):
                    if t is not None and not t.done():
                        t.cancel()
                pending_all = [t for t in (recv_task, hb_task, stop_task) if t is not None]
                if pending_all:
                    await asyncio.gather(*pending_all, return_exceptions=True)

    async def _heartbeat_loop(self, ws: Any, interval: float, stop_event: asyncio.Event) -> None:
        while not stop_event.is_set():
            try:
                await asyncio.wait_for(stop_event.wait(), timeout=interval)
                return
            except asyncio.TimeoutError:
                if self._missed_hb_acks >= 2:
                    raise TimeoutError("QQ WebSocket heartbeat ACK timeout (missed 2 ACKs)")
                self._missed_hb_acks += 1
                await ws.send(json.dumps({"op": 1, "d": self._last_seq}))

    def _handle_frame(self, payload: dict[str, Any]) -> bool:
        op = payload.get("op")
        seq = payload.get("s")
        if isinstance(seq, int):
            self._last_seq = seq

        if op == 11:  # Heartbeat ACK
            self._missed_hb_acks = 0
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
