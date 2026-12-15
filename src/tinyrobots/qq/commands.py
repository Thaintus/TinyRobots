from __future__ import annotations

import asyncio
import base64
import json
import logging
import re
from collections import OrderedDict
from dataclasses import dataclass, field
from typing import TYPE_CHECKING, Any

from datetime import datetime, timezone

import httpx

from ..formatter import format_latest_digest, format_local_time, get_zone
from ..llm import (
    MAX_IMAGES_PER_MESSAGE,
    ImageInput,
    LLMError,
    _should_recall_recent_image,
    download_image_as_input,
    looks_like_image_attachment,
    normalize_attachment_url,
)
from ..models import PushTarget
from ..weather import (
    WEATHER_MODE_LABELS,
    WeatherError,
    fetch_weather,
    format_weather_reply,
    geocode_location,
    normalize_notify_time,
    normalize_weather_mode,
    summarize_day,
)
from .client import QQApiError
from .crypto import constant_time_equals

if TYPE_CHECKING:
    from ..service import MonitorService

logger = logging.getLogger(__name__)

_MENTION_RE = re.compile(r"<@!?\w+>\s*")
_URL_RE = re.compile(r"https?://\S+", re.IGNORECASE)
_QQ_FACE_RE = re.compile(r"<faceType=\d+[^>]*>", re.IGNORECASE)
_QQ_FACE_EXT_RE = re.compile(r'ext="([^"]+)"', re.IGNORECASE)

_DEBOUNCE_MAX_MESSAGES = 6
_SAVE_CMDS = frozenset({"/save", "/steal", "存图", "存表情", "偷图", "收藏表情"})
_EDIT_ONLY_CMDS = frozenset({"/edit", "改图", "修图"})
_DRAW_CMDS = frozenset({"/draw", "/img", "/paint", "/画图", "画图", "生图", *_EDIT_ONLY_CMDS})
_WEATHER_CMDS = frozenset({"/weather", "/天气", "天气提醒"})
_CLEAR_CMDS = frozenset({"/clear", "/new", "/reset", "清空对话", "新对话", "重置对话"})
_TEXT_ONLY_CMDS = frozenset({
    "/help", "help", "/start", "帮助", "菜单",
    "/id", "id", "openid",
    "/subscribe", "/sub", "订阅",
    "/unsubscribe", "/unsub", "退订", "取消订阅",
    "/latest", "latest", "最新", "最近",
    "/status", "status", "状态",
    "/check", "check", "检查", "刷新",
    "/models", "模型列表",
    "/model", "切换模型",
    *_WEATHER_CMDS,
    *_CLEAR_CMDS,
})


def _decode_qq_faces(text: str) -> str:
    """Convert QQ Official Bot <faceType=...,ext=base64> native emoji tags into readable [表情:名] labels."""
    if "<faceType=" not in text and "<facetype=" not in text.lower():
        return text

    def _repl(match: re.Match[str]) -> str:
        ext_m = _QQ_FACE_EXT_RE.search(match.group(0))
        if ext_m:
            b64 = ext_m.group(1).strip()
            pad = "=" * (-len(b64) % 4)
            try:
                info = json.loads(base64.b64decode(b64 + pad).decode("utf-8", "ignore"))
                if isinstance(info, dict):
                    label = str(info.get("text") or "").strip().lstrip("/")[:16]
                    if label:
                        return f"[表情:{label}]"
            except Exception:
                pass
        return "[QQ表情]"

    return _QQ_FACE_RE.sub(_repl, text)


def _is_instant_command(text: str, has_attachments: bool) -> bool:
    raw = text.strip()
    if not raw and not has_attachments:
        return True
    if not raw:
        return False
    first = raw.split(None, 1)[0].lower()
    if first in _SAVE_CMDS:
        return True
    if first in _DRAW_CMDS and (first.startswith("/") or has_attachments or len(raw.split(None, 1)) > 1):
        return True
    if not has_attachments and (raw.startswith("/") or first in _TEXT_ONLY_CMDS):
        return True
    return False


def _human_image_fail_reply(err: str) -> str:
    if "过大" in err:
        return "你这图太大了我这边直接加载裂开了（超过 8MB），截个图或者压小点再甩过来瞅瞅"
    if "超时" in err:
        return "这图转圈半天刷不出来，网抽风了吧，要不过会儿再发一次"
    return "哎这图我这边裂了打不开，方便重发一张或者截个图不"


@dataclass(slots=True)
class _DebounceBatch:
    target: PushTarget
    texts: list[str]
    attachments: list[AttachmentInfo]
    latest_msg_id: str
    gen: int = 0
    count: int = 0
    waiter: asyncio.Task[Any] | None = None

# QQ C2C allows up to 4 passive replies per msg_id within 60 min; keep chunks <= 3
_CHUNK_MAX_LEN = 950
_MAX_REPLY_CHUNKS = 3

HELP_TEXT = (
    "直接发文字或图片即可正常聊天与识图！也支持以下指令：\n"
    "• /subscribe — 订阅重置推送\n"
    "• /unsubscribe — 取消订阅\n"
    "• /latest [codex|antigravity] — 查看最近重置记录\n"
    "• /status — 查看各监控源健康状态\n"
    "• /check [口令] — 立即手动拉取一次\n"
    "• /models — 查看已配置的模型供应商\n"
    "• /model [名称或模型ID] — 查看或切换当前模型\n"
    "• /save [标签] — 收藏表情包到斗图库（带图或发图后 3 分钟内发）\n"
    "• /draw <描述> — AI 画图（带图或发图后 3 分钟内发 /edit 可改图）\n"
    "• /weather <地址> [每天|仅雨雪] [HH:MM] — 开启/查询天气提醒\n"
    "• /clear — 清空当前对话记忆（开启新对话）\n"
    "• /id — 查看当前会话 OpenID\n"
    "• /help — 查看帮助"
)


@dataclass(slots=True)
class AttachmentInfo:
    url: str
    content_type: str = ""
    filename: str = ""
    size: int = 0


@dataclass(slots=True)
class IncomingMessage:
    target: PushTarget
    text: str
    msg_id: str
    attachments: list[AttachmentInfo] = field(default_factory=list)
    message_type: int = 0


def split_qq_chunks(text: str, *, max_len: int = _CHUNK_MAX_LEN, max_chunks: int = _MAX_REPLY_CHUNKS) -> list[str]:
    """Split long replies neatly on paragraph/line boundaries within QQ message limits."""
    cleaned = text.strip()
    if not cleaned:
        return []
    if len(cleaned) <= max_len:
        return [cleaned]

    chunks: list[str] = []
    remaining = cleaned
    while remaining and len(chunks) < max_chunks:
        if len(remaining) <= max_len:
            chunks.append(remaining)
            remaining = ""
            break
        if len(chunks) == max_chunks - 1:
            chunks.append(remaining[: max_len - 18].rstrip() + "…\n（回复较长，已截断）")
            remaining = ""
            break

        window = remaining[:max_len]
        cut = max(window.rfind("\n\n"), window.rfind("\n"), window.rfind("。"), window.rfind(". "))
        if cut < int(max_len * 0.45):
            cut = max_len
        else:
            cut += 1
        part = remaining[:cut].strip()
        if part:
            chunks.append(part)
        remaining = remaining[cut:].lstrip()

    return chunks


def _strip_bare_urls(text: str) -> str:
    no_url = _URL_RE.sub("[链接已省略]", text)
    return re.sub(r"[ \t]{2,}", " ", no_url).strip()


def _parse_attachments(raw: Any) -> list[AttachmentInfo]:
    if not isinstance(raw, list):
        return []
    items: list[AttachmentInfo] = []
    for entry in raw:
        if not isinstance(entry, dict):
            continue
        url = normalize_attachment_url(str(entry.get("url") or ""))
        if not url:
            continue
        ct = str(entry.get("content_type") or "").strip()
        fn = str(entry.get("filename") or "").strip()
        try:
            size = int(entry.get("size") or 0)
        except (TypeError, ValueError):
            size = 0
        items.append(AttachmentInfo(url=url, content_type=ct, filename=fn, size=size))
    return items


def parse_incoming_message(payload: dict[str, Any]) -> IncomingMessage | None:
    """Extract normalized IncomingMessage (including attachments) from a QQ Dispatch (op=0) payload."""
    event_type = str(payload.get("t") or "").strip().upper()
    data = payload.get("d")
    if not isinstance(data, dict):
        return None

    msg_id = str(data.get("id") or "").strip()
    raw_content = str(data.get("content") or "")
    cleaned = _decode_qq_faces(_MENTION_RE.sub("", raw_content)).strip()
    attachments = _parse_attachments(data.get("attachments"))
    try:
        message_type = int(data.get("message_type") or 0)
    except (TypeError, ValueError):
        message_type = 0

    if event_type == "C2C_MESSAGE_CREATE":
        author = data.get("author") if isinstance(data.get("author"), dict) else {}
        oid = str(author.get("user_openid") or author.get("id") or "").strip()
        if not oid:
            return None
        return IncomingMessage(PushTarget("c2c", oid, origin="subscriber"), cleaned, msg_id, attachments, message_type)

    if event_type in ("GROUP_AT_MESSAGE_CREATE", "GROUP_MESSAGE_CREATE"):
        gid = str(data.get("group_openid") or "").strip()
        if not gid:
            return None
        return IncomingMessage(PushTarget("group", gid, origin="subscriber"), cleaned, msg_id, attachments, message_type)

    if event_type in ("AT_MESSAGE_CREATE", "MESSAGE_CREATE"):
        cid = str(data.get("channel_id") or "").strip()
        if not cid:
            return None
        return IncomingMessage(PushTarget("channel", cid, origin="subscriber"), cleaned, msg_id, attachments, message_type)

    if event_type in ("FRIEND_ADD", "GROUP_ADD_ROBOT"):
        oid = str(data.get("openid") or data.get("group_openid") or "").strip()
        if oid:
            logger.info("QQ event %s received: openid=%s", event_type, oid)
        return None

    return None


class CommandHandler:
    """Handles QQ interactive slash commands and natural-language multimodal AI chat."""

    def __init__(
        self,
        service: MonitorService,
        *,
        media_client: httpx.AsyncClient | None = None,
        bubble_delay: bool = True,
        debounce_enabled: bool | None = None,
    ) -> None:
        self.service = service
        self._media_client = media_client
        self._owned_media_client: httpx.AsyncClient | None = None
        self._bubble_delay = bubble_delay
        self._debounce_enabled = bubble_delay if debounce_enabled is None else bool(debounce_enabled)
        self._seen_msg_ids: OrderedDict[str, None] = OrderedDict()
        self._pending_batches: dict[str, _DebounceBatch] = {}

    async def close(self) -> None:
        for batch in list(self._pending_batches.values()):
            if batch.waiter is not None and not batch.waiter.done():
                batch.waiter.cancel()
        self._pending_batches.clear()
        if self._owned_media_client is not None:
            await self._owned_media_client.aclose()
            self._owned_media_client = None

    def _get_media_client(self) -> httpx.AsyncClient:
        if self._media_client is not None:
            return self._media_client
        if self._owned_media_client is None:
            # Direct pooled client avoids proxy interference and per-message SSL/TCP setup overhead
            self._owned_media_client = httpx.AsyncClient(
                timeout=20.0,
                trust_env=False,
                follow_redirects=False,
                limits=httpx.Limits(max_connections=4, max_keepalive_connections=2, keepalive_expiry=15.0),
            )
        return self._owned_media_client

    def _mark_msg_seen(self, msg_id: str) -> bool:
        """Return True if msg_id was already seen recently."""
        if not msg_id:
            return False
        if msg_id in self._seen_msg_ids:
            return True
        self._seen_msg_ids[msg_id] = None
        while len(self._seen_msg_ids) > 256:
            self._seen_msg_ids.popitem(last=False)
        return False

    async def _download_image_attachments(
        self,
        attachments: list[AttachmentInfo],
        *,
        allow_gif_first_frame: bool = True,
    ) -> tuple[list[ImageInput], list[str], list[str]]:
        """Download image attachments. Returns (images, download_errors, skipped_non_images)."""
        img_atts: list[AttachmentInfo] = []
        non_images: list[str] = []
        for att in attachments:
            if looks_like_image_attachment(content_type=att.content_type, filename=att.filename, url=att.url):
                img_atts.append(att)
            else:
                non_images.append(att.content_type or att.filename or "unknown")

        if not img_atts:
            return [], [], non_images

        selected = img_atts[:MAX_IMAGES_PER_MESSAGE]
        errors: list[str] = []
        images: list[ImageInput] = []

        async def _fetch_all(client: httpx.AsyncClient) -> None:
            tasks = [
                download_image_as_input(
                    client,
                    att.url,
                    declared_mime=att.content_type,
                    filename=att.filename,
                    allow_gif_first_frame=allow_gif_first_frame,
                )
                for att in selected
            ]
            results = await asyncio.gather(*tasks, return_exceptions=True)
            for att, res in zip(selected, results):
                if isinstance(res, ImageInput):
                    images.append(res)
                else:
                    logger.warning(
                        "Failed to download QQ image attachment (%s, ct=%s): %s",
                        att.filename or "unnamed",
                        att.content_type or "n/a",
                        res,
                    )
                    errors.append(str(res))

        await _fetch_all(self._get_media_client())
        return images, errors, non_images

    def _check_token(self, provided: str) -> bool:
        expected = self.service.config.qq.subscribe_token
        if not expected:
            return True
        if not provided:
            return False
        return constant_time_equals(expected, provided)

    async def _send_single_chunk(self, target: PushTarget, chunk: str, *, msg_id: str | None) -> None:
        try:
            await self.service.qq_client.send_text(target, chunk, msg_id=msg_id)
        except QQApiError as exc:
            if self.service.config.qq.fallback_without_url and exc.looks_like_url_rejection:
                logger.warning(
                    "QQ rejected reply containing URL for %s:%s; retrying without URLs",
                    target.target_type,
                    target.target_id,
                )
                await self.service.qq_client.send_text(target, _strip_bare_urls(chunk), msg_id=msg_id)
            else:
                raise

    async def _send_reply_safe(
        self,
        target: PushTarget,
        text: str,
        *,
        msg_id: str | None,
        bubbles: list[str] | None = None,
        meme_id: int | None = None,
        meme_raw_bytes: bytes | None = None,
        meme_cache_key: str = "",
    ) -> None:
        meme_item = self.service.store.get_meme(meme_id) if meme_id else None
        meme_bytes: bytes | None = None
        meme_path = None
        cache_key = meme_cache_key
        if meme_item is not None and meme_item.enabled:
            try:
                p = self.service.store.get_meme_path(meme_item)
                if p.is_file():
                    meme_path = p
                    cache_key = meme_item.sha256
            except Exception as exc:
                logger.warning("Failed locating meme #%d on disk: %s", meme_item.id, exc)
        elif meme_raw_bytes:
            meme_bytes = meme_raw_bytes

        has_meme = bool(meme_bytes or meme_path is not None)
        # Reserve 1 passive slot when sending a follow-up meme (QQ C2C limit <= 4 per msg_id)
        text_slot_cap = (_MAX_REPLY_CHUNKS - 1) if has_meme else _MAX_REPLY_CHUNKS
        sent_any_text = False

        if bubbles and len(bubbles) > 1:
            parts: list[str] = []
            for b in bubbles:
                parts.extend(split_qq_chunks(b, max_len=_CHUNK_MAX_LEN, max_chunks=text_slot_cap))
            parts = parts[:text_slot_cap]
            for idx, part in enumerate(parts):
                if idx > 0 and self._bubble_delay:
                    delay = min(1.5, max(0.45, 0.35 + len(part) * 0.035))
                    await asyncio.sleep(delay)
                try:
                    await self._send_single_chunk(target, part, msg_id=msg_id)
                    sent_any_text = True
                except Exception as exc:
                    if idx == 0 and not has_meme:
                        raise
                    logger.warning("Failed to send follow-up bubble %d/%d: %s", idx + 1, len(parts), exc)
                    break
        elif text.strip():
            for chunk in split_qq_chunks(text, max_chunks=text_slot_cap):
                await self._send_single_chunk(target, chunk, msg_id=msg_id)
                sent_any_text = True

        if has_meme:
            if sent_any_text and self._bubble_delay:
                await asyncio.sleep(0.45)
            try:
                if meme_path is not None:
                    # Atomic cache lookup inside send_image loads disk bytes off-loop only on cache miss/retry
                    p_local = meme_path
                    await self.service.qq_client.send_image(
                        target,
                        None,
                        image_loader=lambda: asyncio.to_thread(p_local.read_bytes),
                        cache_key=cache_key,
                        msg_id=msg_id,
                    )
                else:
                    await self.service.qq_client.send_image(
                        target,
                        meme_bytes,
                        cache_key=cache_key,
                        msg_id=msg_id,
                    )
                if meme_item is not None:
                    self.service.store.increment_meme_use(meme_item.id)
            except Exception as exc:
                label = f"#{meme_item.id}" if meme_item is not None else "online"
                logger.warning("Failed to send meme %s to %s:%s: %s", label, target.target_type, target.target_id, exc)
                if not sent_any_text:
                    fail_msg = (
                        "（图片已生成但没发出去，请稍后再试）"
                        if (meme_item is None and not cache_key)
                        else "（本来想甩你一张表情包的，结果图没发出去）"
                    )
                    await self._send_single_chunk(target, fail_msg, msg_id=msg_id)

    async def handle_dispatch(self, payload: dict[str, Any]) -> str | None:
        incoming = parse_incoming_message(payload)
        if incoming is None:
            return None
        if self._mark_msg_seen(incoming.msg_id):
            logger.debug("Skipping duplicate QQ msg_id=%s", incoming.msg_id)
            return None

        session_key = f"{incoming.target.target_type}:{incoming.target.target_id}"
        is_cmd = _is_instant_command(incoming.text, bool(incoming.attachments))
        if is_cmd:
            first_tok = incoming.text.strip().split(None, 1)[0].lower() if incoming.text.strip() else ""
            if first_tok in _CLEAR_CMDS and not incoming.attachments:
                old_batch = self._pending_batches.pop(session_key, None)
                if old_batch is not None and old_batch.waiter is not None and not old_batch.waiter.done():
                    old_batch.waiter.cancel()
        elif self._debounce_enabled:
            debounce_sec = float(self.service.store.get_chat_settings().debounce_seconds)
            if debounce_sec > 0:
                batch = self._pending_batches.get(session_key)
                if batch is None:
                    batch = _DebounceBatch(
                        target=incoming.target,
                        texts=[],
                        attachments=[],
                        latest_msg_id=incoming.msg_id,
                    )
                    self._pending_batches[session_key] = batch
                if incoming.text:
                    batch.texts.append(incoming.text)
                if incoming.attachments:
                    room = max(0, MAX_IMAGES_PER_MESSAGE * 2 - len(batch.attachments))
                    if room:
                        batch.attachments.extend(incoming.attachments[:room])
                if incoming.msg_id:
                    batch.latest_msg_id = incoming.msg_id
                batch.count += 1
                batch.gen += 1
                my_gen = batch.gen
                prev_waiter = batch.waiter
                if prev_waiter is not None and not prev_waiter.done():
                    prev_waiter.cancel()
                if batch.count < _DEBOUNCE_MAX_MESSAGES:
                    sleep_task = asyncio.create_task(asyncio.sleep(debounce_sec))
                    batch.waiter = sleep_task
                    try:
                        await sleep_task
                    except asyncio.CancelledError:
                        # Either superseded by a newer message in the same burst, or cancelled externally
                        if self._pending_batches.get(session_key) is batch and batch.gen == my_gen:
                            self._pending_batches.pop(session_key, None)
                        cur_task = asyncio.current_task()
                        if cur_task is not None and cur_task.cancelling() > 0:
                            raise
                        return None
                    if self._pending_batches.get(session_key) is not batch or batch.gen != my_gen:
                        return None
                if self._pending_batches.get(session_key) is batch:
                    self._pending_batches.pop(session_key, None)
                else:
                    return None
                if batch.count > 1:
                    logger.debug("Merged %d rapid QQ messages for %s", batch.count, session_key)
                incoming = IncomingMessage(
                    target=batch.target,
                    text="\n".join(batch.texts),
                    msg_id=batch.latest_msg_id,
                    attachments=batch.attachments,
                    message_type=incoming.message_type,
                )

        if incoming.attachments:
            types_summary = ", ".join(
                f"{a.content_type or 'unknown'}({a.size}B)" for a in incoming.attachments[:5]
            )
            logger.info(
                "Received QQ message with %d attachment(s) from %s (message_type=%d): %s",
                len(incoming.attachments),
                incoming.target.target_type,
                incoming.message_type,
                types_summary,
            )

        bubbles: list[str] = []
        meta_out: dict[str, Any] = {}
        reply = await self.handle_command(
            incoming.target,
            incoming.text,
            attachments=incoming.attachments,
            out_bubbles=bubbles,
            out_meta=meta_out,
        )
        meme_id = meta_out.get("meme_id")
        meme_raw = meta_out.get("meme_bytes")
        meme_ck = str(meta_out.get("meme_cache_key") or "")
        if not reply and not meme_id and not meme_raw:
            return None

        try:
            await self._send_reply_safe(
                incoming.target,
                reply,
                msg_id=incoming.msg_id or None,
                bubbles=bubbles or None,
                meme_id=meme_id if isinstance(meme_id, int) else None,
                meme_raw_bytes=meme_raw if isinstance(meme_raw, (bytes, bytearray)) else None,
                meme_cache_key=meme_ck,
            )
        except Exception as exc:
            logger.error("Failed to reply to %s:%s: %s", incoming.target.target_type, incoming.target.target_id, exc)
        return reply or (f"[表情包 #{meme_id}]" if meme_id else ("[在线表情包]" if meme_raw else None))

    async def handle_command(
        self,
        target: PushTarget,
        text: str,
        *,
        attachments: list[AttachmentInfo] | None = None,
        out_bubbles: list[str] | None = None,
        out_meta: dict[str, Any] | None = None,
    ) -> str:
        raw = text.strip()
        atts = list(attachments or [])
        session_key = f"{target.target_type}:{target.target_id}"

        if not raw and not atts:
            if self.service.store.get_chat_settings().human_mode:
                return "嗯？找我啥事呀（发 /help 可看指令）"
            return HELP_TEXT

        # Check explicit /save (meme collect) BEFORE attachment check so users can send image + "/save 标签" together
        raw_parts = raw.split(None, 1) if raw else []
        first_tok = raw_parts[0].lower() if raw_parts else ""
        if first_tok in _SAVE_CMDS:
            tag_arg = raw_parts[1].strip() if len(raw_parts) > 1 else ""
            return await self._handle_save_meme(session_key, atts, tag_arg)

        if first_tok in _DRAW_CMDS and (first_tok.startswith("/") or atts or len(raw_parts) > 1):
            draw_arg = raw_parts[1].strip() if len(raw_parts) > 1 else ""
            return await self._handle_draw_image(session_key, first_tok, atts, draw_arg, out_meta=out_meta)

        # Only run slash/keyword commands when the message has no attachments
        if raw and not atts:
            parts = raw.split()
            cmd = parts[0].lower()
            arg = parts[1].strip() if len(parts) > 1 else ""
        else:
            parts = []
            cmd = ""
            arg = ""

        if cmd in ("/help", "help", "/start", "帮助", "菜单"):
            return HELP_TEXT

        if cmd in ("/id", "id", "openid"):
            env_hint = {
                "c2c": "QQ_C2C_OPENIDS",
                "group": "QQ_GROUP_OPENIDS",
                "channel": "QQ_CHANNEL_IDS",
            }[target.target_type]
            return f"当前会话类型：{target.target_type}\nOpenID：{target.target_id}\n可填入 .env 的 {env_hint}。"

        if cmd in ("/subscribe", "/sub", "订阅"):
            if not self.service.config.qq.allow_self_subscribe:
                return "当前服务已关闭自助订阅，请联系管理员将你的 OpenID 写入配置（发送 /id 可查看）。"
            added = self.service.store.add_subscriber(target.target_type, target.target_id)
            if added:
                logger.info("Added QQ subscriber %s:%s", target.target_type, target.target_id)
                return f"订阅成功！有新的 Codex / Antigravity 重置消息时会及时推送。\n（当前 ID：{target.target_id}）"
            return "你已在订阅列表中，无需重复订阅。发送 /latest 可查看最近记录。"

        if cmd in ("/unsubscribe", "/unsub", "退订", "取消订阅"):
            removed = self.service.store.remove_subscriber(target.target_type, target.target_id)
            if removed:
                logger.info("Removed QQ subscriber %s:%s", target.target_type, target.target_id)
                return "已取消订阅。如配置了静态 OpenID，也请从 .env 中移除。"
            return "当前会话未在动态订阅列表中。"

        if cmd in ("/latest", "latest", "最新", "最近"):
            product: str | None = None
            a_low = arg.lower()
            if a_low in ("codex", "c"):
                product = "codex"
            elif a_low in ("antigravity", "ag", "反重力"):
                product = "antigravity"
            events = self.service.store.get_latest_events(product=product, limit=5)
            return format_latest_digest(
                events,
                tz_name=self.service.config.app.timezone,
                url_mode=self.service.config.qq.url_mode,
            )

        if cmd in ("/status", "status", "状态"):
            return self._build_status_text()

        if cmd in ("/check", "check", "检查", "刷新"):
            if not self._check_token(arg):
                return "需要口令才能手动触发抓取，请发送：/check 你的口令"
            summary = await self.service.poll_once(force_all=True)
            return (
                f"手动检查完成：检查 {summary.sources_checked} 个源"
                f"（304 跳过 {summary.sources_not_modified}，失败 {summary.sources_failed}），"
                f"新匹配 {summary.new_events} 条，基线录入 {summary.seeded} 条，"
                f"去重抑制 {summary.suppressed} 条，推送成功 {summary.sent} 条。"
            )

        if cmd in ("/clear", "/new", "/reset", "清空对话", "新对话", "重置对话"):
            snap = []
            if self.service.store.get_chat_settings().memory_enabled:
                snap = self.service.store.get_uncurated_messages(session_key, limit=40)
            deleted = self.service.store.clear_chat_history(session_key)
            self.service.chat_service.clear_recent_images(session_key)
            if len(snap) >= 2:
                self.service.chat_service.schedule_session_curation(
                    session_key,
                    messages_override=snap,
                    advance_cursor=False,
                    min_messages=2,
                )
            return f"已清空当前会话记忆（共清除 {deleted} 条消息），开始新对话吧。"

        if cmd in ("/models", "模型列表"):
            return self._build_models_text()

        if cmd in ("/model", "切换模型"):
            return self._handle_model_switch(parts[1:])

        if cmd in _WEATHER_CMDS or cmd.startswith("/weather+") or cmd.startswith("/天气+"):
            rest = raw[len(parts[0]):].strip()
            if "+" in cmd:
                prefix_arg = parts[0].split("+", 1)[1].strip()
                rest = f"{prefix_arg} {rest}".strip() if rest else prefix_arg
            reply_text = await self._handle_weather(target, session_key, rest)
            self.service.store.append_chat_message(session_key, "user", raw)
            self.service.store.append_chat_message(
                session_key,
                "assistant",
                reply_text,
                provider_name="天气",
                model="weather",
            )
            return reply_text

        # Unknown explicit slash commands remain explicit so typos don't burn LLM tokens
        if raw.startswith("/") and not atts:
            return "未识别的指令。发送 /help 查看可用命令，或直接发送文字/图片与我聊天。"

        # Download any attached images before calling the multimodal LLM
        images: list[ImageInput] = []
        note_prefix = ""
        chat_text = raw
        human_mode = self.service.store.get_chat_settings().human_mode
        if atts:
            images, dl_errors, non_images = await self._download_image_attachments(atts)
            if not images and not raw:
                if dl_errors:
                    return _human_image_fail_reply(dl_errors[0]) if human_mode else f"收到图片，但读取失败：{dl_errors[0]}。请稍后重发一张试试。"
                if non_images:
                    if human_mode:
                        return "你发的是非图片附件，我这边暂时只看得懂文字和图片哦"
                    return f"收到非图片附件（{', '.join(non_images[:3])}），当前暂仅支持文字与图片识别。"
                return "你发的这个我这边没刷出图来，要不重发一下？" if human_mode else "未能从消息中提取到有效图片附件。"
            if not images and dl_errors:
                if human_mode:
                    chat_text = f"{raw}\n（附带的图没加载出来：{dl_errors[0]}，顺嘴提一句再接着回上面的话）"
                else:
                    return f"图片下载失败，暂时无法读取图片内容：{dl_errors[0]}。请稍后重试。"
            elif dl_errors and images:
                note_prefix = (
                    "（有张图没刷出来，先按能看到的跟你说哈）\n"
                    if human_mode
                    else f"（提示：有 {len(dl_errors)} 张图片下载失败，已基于成功读取的 {len(images)} 张回答）\n"
                )
            elif len([a for a in atts if looks_like_image_attachment(content_type=a.content_type, filename=a.filename, url=a.url)]) > MAX_IMAGES_PER_MESSAGE:
                note_prefix = (
                    f"（一次发太多图啦，我先瞅前 {MAX_IMAGES_PER_MESSAGE} 张）\n"
                    if human_mode
                    else f"（提示：单次最多同时识别 {MAX_IMAGES_PER_MESSAGE} 张图片，已自动读取前 {MAX_IMAGES_PER_MESSAGE} 张）\n"
                )

        # Natural-language / multimodal chat
        reply_text, chat_bubbles, meme_id = await self._handle_chat(session_key, chat_text, images=images, out_meta=out_meta)
        if out_meta is not None and meme_id is not None:
            out_meta["meme_id"] = meme_id
        if note_prefix:
            if out_bubbles is not None and chat_bubbles:
                out_bubbles.extend([f"{note_prefix}{chat_bubbles[0]}", *chat_bubbles[1:]])
            return f"{note_prefix}{reply_text}"
        if out_bubbles is not None and chat_bubbles:
            out_bubbles.extend(chat_bubbles)
        return reply_text

    async def _handle_save_meme(
        self,
        session_key: str,
        atts: list[AttachmentInfo],
        tag_arg: str,
    ) -> str:
        images: list[ImageInput] = []
        if atts:
            images, dl_errors, _ = await self._download_image_attachments(atts, allow_gif_first_frame=False)
            if not images:
                err = dl_errors[0] if dl_errors else "未检测到支持的图片格式"
                return f"存图失败：{err}"
        else:
            images = self.service.chat_service.get_recent_images(session_key)
            if not images:
                return "请带着表情包一起发 `/save 标签`，或者发完图后 3 分钟内发 `/save 标签` 收藏。"

        saved_lines: list[str] = []
        errors: list[str] = []
        for img in images[:4]:
            try:
                raw_bytes = base64.b64decode(img.data_b64)
            except Exception:
                errors.append("图片解码失败")
                continue
            tags = tag_arg
            if not tags and self.service.store.get_active_provider() is not None:
                try:
                    tags = await self.service.chat_service.tag_meme_image(img)
                except Exception as exc:
                    logger.debug("Auto-tagging saved meme skipped: %s", exc)
                    tags = ""
            try:
                item, created = self.service.store.add_meme(
                    raw_bytes=raw_bytes,
                    mime_type=img.mime_type,
                    filename=img.filename or "qq-meme",
                    tags=tags,
                    enabled=True,
                    source_session=session_key,
                )
            except ValueError as exc:
                errors.append(str(exc))
                continue
            tag_show = f"（标签：{item.tags}）" if item.tags else "（无标签，可在控制台补写）"
            saved_lines.append(f"{'已收进' if created else '图库已有'} #{item.id}{tag_show}")

        if not saved_lines:
            return f"存图失败：{errors[0] if errors else '未知错误'}"
        msg = "表情包" + "；".join(saved_lines)
        if errors:
            msg += f"\n另有 {len(errors)} 张未存入：{errors[0]}"
        return msg

    async def _handle_draw_image(
        self,
        session_key: str,
        first_tok: str,
        atts: list[AttachmentInfo],
        prompt_arg: str,
        *,
        out_meta: dict[str, Any] | None = None,
    ) -> str:
        if not prompt_arg:
            return "请附上画面描述，例如：/draw 一只戴墨镜喝冰奶茶的橘猫（带图或发图/画图后 3 分钟内发 /edit 可改图）"
        src_images: list[ImageInput] | None = None
        if atts:
            imgs, dl_errors, _ = await self._download_image_attachments(atts)
            if not imgs:
                return f"读取原图失败：{dl_errors[0] if dl_errors else '未检测到支持的图片格式'}"
            src_images = imgs
        elif first_tok in _EDIT_ONLY_CMDS or _should_recall_recent_image(prompt_arg):
            recent = self.service.chat_service.get_recent_images(session_key)
            if recent:
                src_images = recent
            elif first_tok in _EDIT_ONLY_CMDS:
                return "请带着原图一起发 `/edit 修改要求`，或在发完图/画完图后 3 分钟内再发改图指令～"
        try:
            reply = await self.service.chat_service.draw_image(session_key, prompt_arg, source_images=src_images)
        except LLMError as exc:
            code = str(exc)
            if code == "IMAGE_GEN_DISABLED":
                return "画图功能当前已关闭，可在 Web 控制台「聊天设置」中开启。"
            if code == "NO_IMAGE_PROVIDER":
                return "暂未找到 OpenAI 兼容供应商，无法调用生图接口。"
            if code == "DAILY_IMAGE_LIMIT":
                return "今天画图手都画酸啦，额度用完明天再帮你画～"
            if code == "DAILY_TOKEN_LIMIT":
                return "今天电量耗光提前躺平充电啦，明天满血复活再画～"
            logger.warning("Draw command failed for %s: %s", session_key, code)
            return f"图没画出来：{code[:200]}"
        if out_meta is not None and reply.meme_bytes:
            out_meta["meme_bytes"] = reply.meme_bytes
            out_meta["meme_cache_key"] = ""
        return reply.text

    async def _handle_weather(self, target: PushTarget, session_key: str, arg_str: str) -> str:
        tz_name = self.service.config.app.timezone
        existing = self.service.store.get_weather_subscription(session_key)
        clean_arg = arg_str.strip()

        if not clean_arg or clean_arg.lower() in ("查", "查询", "now", "status", "状态"):
            if existing is None:
                return (
                    "用法：/weather 城市名（如 `/weather 深圳`），默认每天 07:30 仅雨雪天提醒。\n"
                    "也可一步指定：`/weather 深圳 每天 08:00`\n"
                    "随时调整：`/weather 每天` · `/weather 仅雨雪` · `/weather 08:00` · `/weather 关闭`"
                )
            try:
                report = await fetch_weather(
                    self.service.fetch_client,
                    existing.latitude,
                    existing.longitude,
                    location_name=existing.location_name,
                    tz_name=tz_name,
                )
            except WeatherError as exc:
                return f"查询 {existing.location_name} 天气失败：{exc}"
            fallback = format_weather_reply(
                report,
                mode=existing.mode,
                notify_time=existing.notify_time,
                enabled=existing.enabled,
            )
            return await self.service.chat_service.compose_weather_message(
                session_key,
                report,
                scene="query",
                mode=existing.mode,
                notify_time=existing.notify_time,
                enabled=existing.enabled,
                fallback=fallback,
            )

        low = clean_arg.lower()
        if low in ("关闭", "关", "off", "stop", "取消", "退订", "关闭提醒"):
            if existing is None or not existing.enabled:
                return "你这边本来就没开天气提醒呀，想开直接发 /weather 城市名 就行。"
            self.service.store.update_weather_subscription(session_key, enabled=False)
            return f"好嘞，{existing.location_name} 的天气提醒已关闭，以后想开再发 /weather 开启 叫我。"

        if low in ("开启", "开", "on", "恢复") and existing is not None:
            upd = self.service.store.update_weather_subscription(session_key, enabled=True)
            assert upd is not None
            return f"行，{upd.location_name} 的天气提醒给你重新打开了，{WEATHER_MODE_LABELS.get(upd.mode, upd.mode)}，每天 {upd.notify_time} 喊你。"

        # Parse optional mode / notify_time tokens alongside optional location query
        tokens = [t.strip() for t in re.split(r"[\s+]+", clean_arg) if t.strip()]
        parsed_mode: str | None = None
        parsed_time: str | None = None
        loc_parts: list[str] = []
        for tok in tokens:
            m = normalize_weather_mode(tok)
            if m is not None and parsed_mode is None:
                parsed_mode = m
                continue
            tm = normalize_notify_time(tok)
            if tm is not None and parsed_time is None:
                parsed_time = tm
                continue
            loc_parts.append(tok)

        if not loc_parts:
            if existing is None:
                return "你还没说在哪呢～ 先发个 /weather 城市名（比如 /weather 烟台莱山区 每天 07:00）。"
            upd = self.service.store.update_weather_subscription(
                session_key,
                mode=parsed_mode,
                notify_time=parsed_time,
                enabled=True,
            )
            assert upd is not None
            return (
                f"行，{upd.location_name} 改成{WEATHER_MODE_LABELS.get(upd.mode, upd.mode)}了，"
                f"每天 {upd.notify_time} 喊你看天气。"
            )

        location_query = " ".join(loc_parts).strip()
        try:
            geo = await geocode_location(self.service.fetch_client, location_query)
            report = await fetch_weather(
                self.service.fetch_client,
                geo.latitude,
                geo.longitude,
                location_name=geo.display_name,
                tz_name=tz_name,
            )
        except WeatherError as exc:
            return str(exc)

        final_mode = parsed_mode or (existing.mode if existing else "rain_snow")
        final_time = parsed_time or (existing.notify_time if existing else "07:30")
        sub = self.service.store.upsert_weather_subscription(
            session_key,
            target.target_type,
            target.target_id,
            location_query=location_query,
            location_name=geo.display_name,
            latitude=geo.latitude,
            longitude=geo.longitude,
            mode=final_mode,
            notify_time=final_time,
            enabled=True,
        )
        # If today's notify_time has already passed, mark checked today to avoid a duplicate push 15s later
        local_now = datetime.now(timezone.utc).astimezone(get_zone(tz_name))
        if local_now.strftime("%H:%M") >= sub.notify_time:
            self.service.store.mark_weather_checked(
                session_key,
                checked_date=local_now.strftime("%Y-%m-%d"),
                summary=summarize_day(report.today),
            )
        fallback = format_weather_reply(
            report,
            mode=sub.mode,
            notify_time=sub.notify_time,
            enabled=True,
            header=f"行，{geo.display_name} 记下了～",
        )
        return await self.service.chat_service.compose_weather_message(
            session_key,
            report,
            scene="setup",
            mode=sub.mode,
            notify_time=sub.notify_time,
            enabled=True,
            fallback=fallback,
        )

    def _build_models_text(self) -> str:
        providers = self.service.store.list_providers()
        if not providers:
            return "暂未配置任何模型供应商，请先在 Web 控制台添加。"
        lines = ["已配置的模型供应商："]
        for p in providers:
            mark = " [当前]" if p.is_active else ""
            alts = f"（可选：{', '.join(p.models[:6])}）" if len(p.models) > 1 else ""
            lines.append(f"• {p.name}{mark} | {p.protocol} | {p.model}{alts}")
        lines.append("发送 /model <供应商名或模型ID> 可快速切换。")
        return "\n".join(lines)[:950]

    def _handle_model_switch(self, args: list[str]) -> str:
        if not args:
            active = self.service.store.get_active_provider()
            if not active:
                return "当前未配置模型供应商，请先在 Web 控制台添加。"
            return f"当前模型：{active.name} / {active.model}（协议：{active.protocol}）\n发送 /models 查看全部已保存供应商。"

        if self.service.config.qq.subscribe_token:
            provided = args[-1] if len(args) >= 2 else ""
            if not self._check_token(provided):
                return "切换模型需要口令，请发送：/model <名称或模型ID> <口令>"
            query = " ".join(args[:-1]).strip()
        else:
            query = " ".join(args).strip()

        providers = self.service.store.list_providers()
        if not providers:
            return "暂未配置任何模型供应商，请先在 Web 控制台添加。"

        # 1. Exact provider name match (case-insensitive)
        for p in providers:
            if p.name.lower() == query.lower():
                self.service.store.set_active_provider(p.id)
                return f"已切换供应商：{p.name} / {p.model}"

        # 2. Match provider with saved model ID
        for p in providers:
            if p.model.lower() == query.lower():
                self.service.store.set_active_provider(p.id)
                return f"已切换模型：{p.name} / {p.model}"
            for m in p.models:
                if m.lower() == query.lower():
                    self.service.store.set_active_provider(p.id, model=m)
                    return f"已切换模型：{p.name} / {m}"

        # 3. Otherwise update active provider's model ID directly
        active = self.service.store.get_active_provider()
        if active:
            self.service.store.set_active_provider(active.id, model=query)
            return f"已将当前供应商（{active.name}）的模型切换为：{query}"
        return "未找到匹配的供应商或模型，请发送 /models 查看列表。"

    async def _handle_chat(
        self,
        session_key: str,
        text: str,
        *,
        images: list[ImageInput] | None = None,
        out_meta: dict[str, Any] | None = None,
    ) -> tuple[str, list[str], int | None]:
        try:
            reply = await self.service.chat_service.reply(session_key, text, images=images)
            bubbles = list(reply.bubbles) if reply.bubbles else ([reply.text] if reply.text else [])
            if out_meta is not None and reply.meme_bytes:
                out_meta["meme_bytes"] = reply.meme_bytes
                out_meta["meme_cache_key"] = reply.meme_sha256
            return reply.text, bubbles, reply.meme_id
        except LLMError as exc:
            code = str(exc)
            if code == "CHAT_DISABLED":
                return "聊天功能当前已关闭。可在 Web 控制台“聊天设置”中开启，或发送 /help 查看监控指令。", [], None
            if code == "NO_PROVIDER":
                return "我还没配置 AI 聊天模型哦～ 请先在 Web 控制台添加并启用一个供应商（发送 /help 查看监控指令）。", [], None
            if code == "DAILY_USER_LIMIT":
                return "今天咱俩唠得嘴皮子都磨秃了，先歇会儿，明天再接着唠～", [], None
            if code == "DAILY_TOKEN_LIMIT":
                return "今天电量耗光提前躺平充电啦，明天满血复活再找你玩～（/latest 等监控指令仍可用）", [], None
            logger.warning("Chat reply failed for %s: %s", session_key, code)
            if self.service.store.get_chat_settings().human_mode:
                return "脑子刚卡壳了一下，稍等会儿再戳我试试～", [], None
            return f"聊天模型暂时调用失败：{code[:260]}", [], None

    def _build_status_text(self) -> str:
        states = self.service.store.list_source_states()
        targets = self.service.get_push_targets()
        pending = self.service.store.count_pending_pushes()
        tz = self.service.config.app.timezone
        active = self.service.store.get_active_provider()
        chat_cfg = self.service.store.get_chat_settings()

        chat_line = (
            f"聊天：{'开启' if chat_cfg.enabled else '关闭'} | 模型：{active.name}/{active.model}"
            if active
            else f"聊天：{'开启' if chat_cfg.enabled else '关闭'} | 模型：未配置"
        )
        enabled_sources = self.service.get_enabled_sources()
        lines = [
            f"监控状态：已启用 {len(enabled_sources)} 个源 | 推送目标 {len(targets)} 个 | 待重试 {pending} 条",
            chat_line,
        ]
        for src in enabled_sources:
            st = states.get(src.name)
            if not st or not st.last_checked_at:
                lines.append(f"• {src.label}：尚未检查")
            elif st.last_error:
                lines.append(f"• {src.label}：异常(连续{st.consecutive_errors}次) - {st.last_error[:45]}")
            else:
                t_str = format_local_time(st.last_checked_at, tz).split(" (")[0]
                lines.append(f"• {src.label}：正常（{t_str}，{st.last_duration_ms}ms）")
        return "\n".join(lines)[:950]
