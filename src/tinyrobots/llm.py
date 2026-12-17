from __future__ import annotations

import asyncio
import base64
import hashlib
import ipaddress
import json
import logging
import random
import re
import socket
import time
import zlib
from collections import OrderedDict, defaultdict
from dataclasses import dataclass, field, replace
from datetime import datetime, timedelta, timezone
from typing import TYPE_CHECKING, Any
from urllib.parse import quote, urljoin, urlparse

import httpx

from .formatter import format_local_time, get_zone
from .models import EVENT_KIND_LABELS, PRODUCT_LABELS
from .store import (
    DEFAULT_AFFINITY,
    DEFAULT_SYSTEM_PROMPT,
    ChatMessage,
    ChatSettings,
    LLMProvider,
    MemeItem,
    Store,
    affinity_tier,
    clamp_affinity,
    normalize_meme_tags,
)

if TYPE_CHECKING:
    from .meme_sources import RemoteMemeClient

logger = logging.getLogger(__name__)

SUPPORTED_PROTOCOLS = ("openai", "openai_responses", "anthropic", "gemini")

PROVIDER_PRESETS: list[dict[str, Any]] = [
    {
        "id": "openai",
        "name": "OpenAI",
        "protocol": "openai",
        "base_url": "https://api.openai.com/v1",
        "model": "gpt-4.1-mini",
        "models": ["gpt-4.1-mini", "gpt-4.1", "gpt-4o-mini", "o4-mini"],
        "hint": "官方 API 或任意兼容 OpenAI Chat Completions 格式的中转站",
    },
    {
        "id": "openai_responses",
        "name": "OpenAI (Responses)",
        "protocol": "openai_responses",
        "base_url": "https://api.openai.com/v1",
        "model": "gpt-5.4",
        "models": ["gpt-5.4", "chat-latest", "gpt-4.1", "o4-mini"],
        "hint": "OpenAI 新一代 Responses 协议（/v1/responses），原生支持多模态与推理强度",
    },
    {
        "id": "deepseek",
        "name": "DeepSeek",
        "protocol": "openai",
        "base_url": "https://api.deepseek.com/v1",
        "model": "deepseek-chat",
        "models": ["deepseek-chat", "deepseek-reasoner"],
        "hint": "性价比高，中文对话流畅",
    },
    {
        "id": "gemini",
        "name": "Google Gemini",
        "protocol": "gemini",
        "base_url": "https://generativelanguage.googleapis.com",
        "model": "gemini-2.5-flash",
        "models": ["gemini-2.5-flash", "gemini-2.5-pro", "gemini-3-flash-preview"],
        "hint": "原生 Gemini REST 协议（使用 x-goog-api-key 请求头）",
    },
    {
        "id": "anthropic",
        "name": "Anthropic Claude",
        "protocol": "anthropic",
        "base_url": "https://api.anthropic.com",
        "model": "claude-sonnet-4-5",
        "models": ["claude-sonnet-4-5", "claude-haiku-4-5", "claude-opus-4-1"],
        "hint": "原生 Claude Messages API（支持兼容中转站）",
    },
    {
        "id": "openrouter",
        "name": "OpenRouter",
        "protocol": "openai",
        "base_url": "https://openrouter.ai/api/v1",
        "model": "google/gemini-2.5-flash",
        "models": ["google/gemini-2.5-flash", "openai/gpt-4.1-mini", "anthropic/claude-sonnet-4.5"],
        "hint": "聚合多厂商模型，支持一键拉取全部模型",
    },
    {
        "id": "siliconflow",
        "name": "硅基流动 SiliconFlow",
        "protocol": "openai",
        "base_url": "https://api.siliconflow.cn/v1",
        "model": "deepseek-ai/DeepSeek-V3",
        "models": ["deepseek-ai/DeepSeek-V3", "Qwen/Qwen2.5-72B-Instruct"],
        "hint": "国内直连速度快，托管 DeepSeek / Qwen 等开源模型",
    },
    {
        "id": "zhipu",
        "name": "智谱 GLM",
        "protocol": "openai",
        "base_url": "https://open.bigmodel.cn/api/paas/v4",
        "model": "glm-4-flash",
        "models": ["glm-4-flash", "glm-4-plus", "glm-4.5"],
        "hint": "智谱开放平台 OpenAI 兼容接口",
    },
    {
        "id": "moonshot",
        "name": "Moonshot Kimi",
        "protocol": "openai",
        "base_url": "https://api.moonshot.cn/v1",
        "model": "moonshot-v1-8k",
        "models": ["moonshot-v1-8k", "moonshot-v1-32k", "kimi-k2-0711-preview"],
        "hint": "月之暗面 Kimi API",
    },
    {
        "id": "dashscope",
        "name": "通义千问 Qwen",
        "protocol": "openai",
        "base_url": "https://dashscope.aliyuncs.com/compatible-mode/v1",
        "model": "qwen-plus",
        "models": ["qwen-plus", "qwen-turbo", "qwen-max"],
        "hint": "阿里云百炼 OpenAI 兼容模式",
    },
    {
        "id": "custom_openai",
        "name": "自定义中转 (OneAPI / NewAPI)",
        "protocol": "openai",
        "base_url": "https://your-relay.example.com/v1",
        "model": "gpt-4.1-mini",
        "models": [],
        "hint": "填入你的中转站 Base URL 和 Key，点击“拉取模型”自动获取",
    },
    {
        "id": "ollama",
        "name": "Ollama 本地模型",
        "protocol": "openai",
        "base_url": "http://127.0.0.1:11434/v1",
        "model": "qwen2.5:7b",
        "models": ["qwen2.5:7b", "llama3.1:8b"],
        "hint": "本地部署无需 API Key",
    },
]


class LLMError(RuntimeError):
    """Raised when calling an upstream LLM provider fails."""


MAX_IMAGE_BYTES = 8 * 1024 * 1024  # 8 MiB per image safety cap
MAX_IMAGES_PER_MESSAGE = 4

_EXT_MIME_MAP = {
    ".jpg": "image/jpeg",
    ".jpeg": "image/jpeg",
    ".png": "image/png",
    ".gif": "image/gif",
    ".webp": "image/webp",
    ".bmp": "image/bmp",
}
_ANTHROPIC_IMAGE_MIMES = {"image/jpeg", "image/png", "image/gif", "image/webp"}


@dataclass(slots=True)
class ImageInput:
    data_b64: str
    mime_type: str = "image/jpeg"
    filename: str = ""
    size_bytes: int = 0


def normalize_image_mime(mime: str | None) -> str:
    m = (mime or "").split(";", 1)[0].strip().lower()
    if m in ("image/jpg", "image/pjpeg"):
        return "image/jpeg"
    if m == "image/x-png":
        return "image/png"
    return m


def detect_image_mime(raw: bytes, *, declared_mime: str = "", filename: str = "") -> str | None:
    """Detect image MIME type from magic bytes first, then header/filename fallback."""
    if raw.startswith(b"\x89PNG\r\n\x1a\n"):
        return "image/png"
    if raw.startswith(b"\xff\xd8\xff"):
        return "image/jpeg"
    if raw.startswith((b"GIF87a", b"GIF89a")):
        return "image/gif"
    if len(raw) >= 12 and raw[:4] == b"RIFF" and raw[8:12] == b"WEBP":
        return "image/webp"
    if raw.startswith(b"BM"):
        return "image/bmp"

    norm = normalize_image_mime(declared_mime)
    if norm.startswith("image/"):
        return norm

    fname = (filename or "").strip().lower()
    for ext, mime in _EXT_MIME_MAP.items():
        if fname.endswith(ext):
            return mime
    return None


def looks_like_image_attachment(*, content_type: str = "", filename: str = "", url: str = "") -> bool:
    norm = normalize_image_mime(content_type)
    if norm.startswith("image/"):
        return True
    if norm and norm not in ("application/octet-stream", "binary/octet-stream"):
        return False
    fname = (filename or "").strip().lower()
    if any(fname.endswith(ext) for ext in _EXT_MIME_MAP):
        return True
    low_url = (url or "").lower()
    if any(host in low_url for host in ("qpic.cn/", "qchatpic", "multimedia.nt.qq.com.cn/")):
        return True
    path = urlparse(low_url).path
    return any(path.endswith(ext) for ext in _EXT_MIME_MAP)


def normalize_attachment_url(raw_url: str) -> str:
    url = (raw_url or "").strip()
    if not url:
        return ""
    if url.startswith("//"):
        return "https:" + url
    if not url.startswith(("http://", "https://")):
        return "https://" + url.lstrip("/")
    return url


def _is_disallowed_ip_host(hostname: str) -> bool:
    host = (hostname or "").strip().lower()
    if not host or host in ("localhost", "localhost.localdomain"):
        return True
    try:
        ip = ipaddress.ip_address(host.strip("[]"))
        return (not ip.is_global) or ip.is_private or ip.is_loopback or ip.is_link_local or ip.is_reserved or ip.is_multicast
    except ValueError:
        pass
    try:
        infos = socket.getaddrinfo(host, None, type=socket.SOCK_STREAM)
    except OSError:
        return False
    for info in infos:
        addr = info[4][0]
        try:
            ip = ipaddress.ip_address(addr)
        except ValueError:
            continue
        if (not ip.is_global) or ip.is_private or ip.is_loopback or ip.is_link_local or ip.is_reserved or ip.is_multicast:
            return True
    return False


_GIF_FIRST_FRAME_SCAN_CAP = 4 * 1024 * 1024  # Cap streaming prefix when extracting frame 1 of oversized GIFs


def extract_gif_first_frame(data: bytes | bytearray) -> bytes | None:
    """Return a valid standalone single-frame GIF containing frame 1, or None if incomplete/invalid."""
    n = len(data)
    if n < 14 or data[:6] not in (b"GIF87a", b"GIF89a"):
        return None
    pos = 13
    if data[10] & 0x80:
        pos += 3 * (1 << ((data[10] & 0x07) + 1))

    def _skip_sub_blocks(offset: int) -> int | None:
        while True:
            if offset >= n:
                return None
            blk = data[offset]
            offset += 1
            if blk == 0:
                return offset
            offset += blk
            if offset > n:
                return None

    while pos < n:
        intro = data[pos]
        if intro == 0x21:  # Extension block (GCE / NETSCAPE2.0 / Comment / PlainText)
            if pos + 2 >= n:
                return None
            nxt = _skip_sub_blocks(pos + 2)
            if nxt is None:
                return None
            pos = nxt
        elif intro == 0x2C:  # First Image Descriptor
            if pos + 10 > n:
                return None
            img_packed = data[pos + 9]
            pos += 10
            if img_packed & 0x80:
                pos += 3 * (1 << ((img_packed & 0x07) + 1))
            if pos >= n:
                return None
            nxt = _skip_sub_blocks(pos + 1)  # Skip LZW minimum code size byte + raster sub-blocks
            if nxt is None:
                return None
            return bytes(data[:nxt]) + b"\x3b"
        elif intro == 0x00:
            pos += 1
        else:
            return None
    return None


async def download_image_as_input(
    client: httpx.AsyncClient,
    raw_url: str,
    *,
    declared_mime: str = "",
    filename: str = "",
    max_bytes: int = MAX_IMAGE_BYTES,
    timeout_seconds: float = 20.0,
    allow_gif_first_frame: bool = True,
) -> ImageInput:
    """Download a QQ attachment image safely with hop-by-hop SSRF checks and size limits."""
    url = normalize_attachment_url(raw_url)
    limit_err = f"图片过大（超过 {max_bytes // (1024 * 1024)}MB 上限）"
    headers = {"User-Agent": "TinyRobots/0.2"}
    buf = bytearray()
    resp_mime = ""
    raw: bytes | None = None
    oversized = False
    try:
        current_url = url
        for _hop in range(5):
            parsed = urlparse(current_url)
            if parsed.scheme.lower() not in ("http", "https") or not parsed.hostname:
                raise LLMError("图片链接格式无效")
            if await asyncio.to_thread(_is_disallowed_ip_host, parsed.hostname):
                raise LLMError("拒绝访问内网或本地图片地址")
            buf.clear()
            oversized = False
            async with client.stream(
                "GET", current_url, headers=headers, timeout=timeout_seconds, follow_redirects=False
            ) as resp:
                if resp.status_code in (301, 302, 303, 307, 308):
                    loc = (resp.headers.get("location") or "").strip()
                    if not loc:
                        raise LLMError("图片重定向地址为空")
                    current_url = urljoin(current_url, loc)
                    continue
                if resp.status_code >= 400:
                    raise LLMError(f"下载图片失败 (HTTP {resp.status_code})")
                resp_mime = resp.headers.get("content-type", "")
                maybe_gif = allow_gif_first_frame and (
                    "gif" in (declared_mime or "").lower()
                    or "gif" in resp_mime.lower()
                    or filename.lower().endswith(".gif")
                )
                cl = resp.headers.get("content-length")
                cl_int = int(cl) if (cl and cl.isdigit()) else 0
                oversized = cl_int > max_bytes
                if oversized and not maybe_gif:
                    raise LLMError(limit_err)
                scan_cap = min(max_bytes, _GIF_FIRST_FRAME_SCAN_CAP) if oversized else max_bytes
                async for chunk in resp.aiter_bytes(chunk_size=65536):
                    buf.extend(chunk)
                    if oversized:
                        if len(buf) >= 6 and buf[:6] not in (b"GIF87a", b"GIF89a"):
                            raise LLMError(limit_err)
                        frame = extract_gif_first_frame(buf)
                        if frame is not None and len(frame) <= max_bytes:
                            raw = frame
                            logger.info("Extracted first frame from oversized GIF (%dB -> %dB)", cl_int, len(frame))
                            break
                        if len(buf) > scan_cap:
                            raise LLMError(limit_err)
                    elif len(buf) > max_bytes:
                        if allow_gif_first_frame:
                            frame = extract_gif_first_frame(buf)
                            if frame is not None and len(frame) <= max_bytes:
                                raw = frame
                                logger.info("Extracted first frame from streamed oversized GIF (>%dB -> %dB)", max_bytes, len(frame))
                                break
                        raise LLMError(limit_err)
                break
        else:
            raise LLMError("下载图片重定向次数过多")
    except LLMError:
        raise
    except httpx.TimeoutException as exc:
        raise LLMError("下载图片超时") from exc
    except httpx.HTTPError as exc:
        raise LLMError(f"下载图片失败：{type(exc).__name__}") from exc

    if raw is None and oversized:
        raise LLMError(limit_err)
    payload_view = raw if raw is not None else buf
    size_bytes = len(payload_view)
    if not size_bytes:
        raise LLMError("下载到的图片为空")

    mime = detect_image_mime(bytes(payload_view[:32]), declared_mime=declared_mime or resp_mime, filename=filename)
    if not mime or not mime.startswith("image/"):
        raise LLMError(f"附件不是受支持的图片格式（{declared_mime or resp_mime or 'unknown'}）")

    data_b64 = base64.b64encode(payload_view).decode("ascii")
    buf.clear()
    return ImageInput(
        data_b64=data_b64,
        mime_type=mime,
        filename=filename,
        size_bytes=size_bytes,
    )


def parse_data_url_image(data_url: str, *, filename: str = "", max_bytes: int = MAX_IMAGE_BYTES) -> ImageInput:
    """Parse a browser data:image/...;base64,... string into an ImageInput."""
    raw_str = (data_url or "").strip()
    if not raw_str.startswith("data:") or "," not in raw_str:
        raise ValueError("图片数据格式无效，需要 data:image/...;base64,...")
    header, b64_part = raw_str.split(",", 1)
    if ";base64" not in header.lower():
        raise ValueError("仅支持 base64 编码的图片数据")
    declared = header[5:].split(";", 1)[0].strip()
    clean_b64 = "".join(b64_part.split())
    try:
        raw = base64.b64decode(clean_b64, validate=True)
    except Exception as exc:
        raise ValueError("图片 base64 解码失败") from exc
    if not raw:
        raise ValueError("图片内容为空")
    if len(raw) > max_bytes:
        raise ValueError(f"单张图片不能超过 {max_bytes // (1024 * 1024)}MB")
    mime = detect_image_mime(raw, declared_mime=declared, filename=filename)
    if not mime or not mime.startswith("image/"):
        raise ValueError("不支持的图片格式（支持 PNG / JPG / GIF / WEBP）")
    return ImageInput(
        data_b64=clean_b64,
        mime_type=mime,
        filename=filename,
        size_bytes=len(raw),
    )


def _looks_like_vision_unsupported(err_msg: str) -> bool:
    lower = err_msg.lower()
    has_img_kw = any(k in lower for k in ("image_url", "image", "vision", "multimodal", "inline_data", "inlinedata", "media_type"))
    has_err_kw = any(
        k in lower
        for k in (
            "not support",
            "unsupported",
            "does not support",
            "cannot read",
            "invalid type",
            "expected a string",
            "must be a string",
            "unknown variant",
            "not a multimodal",
            "vision is not",
        )
    )
    return has_img_kw and has_err_kw


@dataclass(slots=True)
class ChatReply:
    text: str
    provider_name: str
    model: str
    latency_ms: int
    prompt_tokens: int | None = None
    completion_tokens: int | None = None
    reasoning_tokens: int | None = None
    total_tokens: int | None = None
    thinking_effort: str = "off"
    meme_id: int | None = None
    meme_bytes: bytes | None = None
    meme_mime: str = ""
    meme_sha256: str = ""
    meme_tags: str = ""
    bubbles: list[str] = field(default_factory=list)


def validate_base_url(base_url: str) -> str:
    raw = (base_url or "").strip()
    if not raw:
        raise ValueError("Base URL 不能为空")
    parsed = urlparse(raw)
    if parsed.scheme.lower() not in ("http", "https") or not parsed.netloc:
        raise ValueError("Base URL 必须以 http:// 或 https:// 开头并包含有效域名/IP")
    return raw.rstrip("/")


def validate_protocol(protocol: str) -> str:
    p = (protocol or "").strip().lower()
    if p in ("responses", "openai-responses"):
        p = "openai_responses"
    if p not in SUPPORTED_PROTOCOLS:
        raise ValueError(f"不支持的协议类型: {protocol!r}（支持: {', '.join(SUPPORTED_PROTOCOLS)}）")
    return p


def _openai_endpoint(base_url: str, suffix: str) -> str:
    root = validate_base_url(base_url)
    if root.endswith(suffix):
        return root
    for tail in ("/chat/completions", "/responses"):
        if root.endswith(tail):
            return root[: -len(tail)] + suffix
    parsed = urlparse(root)
    if not parsed.path or parsed.path == "/":
        return f"{root}/v1{suffix}"
    return f"{root}{suffix}"


def _anthropic_endpoint(base_url: str, suffix: str) -> str:
    root = validate_base_url(base_url)
    if root.endswith(suffix):
        return root
    if suffix == "/models" and root.endswith("/messages"):
        return root[: -len("/messages")] + "/models"
    if root.endswith("/v1"):
        return f"{root}{suffix}"
    parsed = urlparse(root)
    if not parsed.path or parsed.path == "/":
        return f"{root}/v1{suffix}"
    return f"{root}{suffix}"


def _gemini_root(base_url: str) -> str:
    root = validate_base_url(base_url)
    for tail in ("/v1beta/models", "/v1/models", "/v1beta", "/v1"):
        if root.endswith(tail):
            return root[: -len(tail)]
    return root


def _extract_error_message(resp: httpx.Response) -> str:
    try:
        data = resp.json()
        if isinstance(data, dict):
            err = data.get("error")
            if isinstance(err, dict):
                msg = err.get("message") or err.get("status") or str(err)
                return f"HTTP {resp.status_code}: {str(msg)[:260]}"
            if isinstance(err, str) and err:
                return f"HTTP {resp.status_code}: {err[:260]}"
            msg = data.get("message") or data.get("detail") or data.get("msg")
            if msg:
                return f"HTTP {resp.status_code}: {str(msg)[:260]}"
    except ValueError:
        pass
    snippet = resp.text.strip().replace("\n", " ")[:220]
    return f"HTTP {resp.status_code}: {snippet}" if snippet else f"HTTP {resp.status_code}"


def _extract_openai_text(data: dict[str, Any]) -> str:
    choices = data.get("choices")
    if isinstance(choices, list) and choices:
        first = choices[0] if isinstance(choices[0], dict) else {}
        msg = first.get("message") if isinstance(first.get("message"), dict) else {}
        content = msg.get("content")
        if isinstance(content, str) and content.strip():
            return content.strip()
        if isinstance(content, list):
            parts: list[str] = []
            for block in content:
                if isinstance(block, dict) and block.get("type") in ("text", "output_text", None):
                    txt = block.get("text")
                    if isinstance(txt, str) and txt:
                        parts.append(txt)
                elif isinstance(block, str):
                    parts.append(block)
            if parts:
                return "".join(parts).strip()
        text_alt = first.get("text")
        if isinstance(text_alt, str) and text_alt.strip():
            return text_alt.strip()
        refusal = msg.get("refusal")
        if isinstance(refusal, str) and refusal.strip():
            return refusal.strip()
        finish = str(first.get("finish_reason") or "").strip().lower()
        if finish == "length":
            raise LLMError("模型未输出可见文本（finish_reason=length，推理思考可能耗尽了 token，请调大“单次最大输出 Token”）")
        if finish:
            raise LLMError(f"模型未返回文本内容（finish_reason={finish}）")
    raise LLMError("上游返回中未找到有效文本内容")


_OPENAI_EFFORT_FALLBACKS: dict[str, tuple[str, ...]] = {
    "xhigh": ("xhigh", "high", "medium"),
    "high": ("high", "medium"),
    "medium": ("medium", "low"),
    "low": ("low", "medium"),
    "minimal": ("minimal", "low", "medium"),
}

_ANTHROPIC_THINKING_BUDGETS: dict[str, int] = {
    "minimal": 1024,
    "low": 1024,
    "medium": 2048,
    "high": 4096,
    "xhigh": 8192,
}

_GEMINI_25_THINKING_BUDGETS: dict[str, int] = {
    "off": 0,
    "minimal": 512,
    "low": 1024,
    "medium": 2048,
    "high": 8192,
    "xhigh": 16384,
}

_GEMINI_3_THINKING_LEVELS: dict[str, str] = {
    "off": "minimal",
    "minimal": "minimal",
    "low": "low",
    "medium": "medium",
    "high": "high",
    "xhigh": "high",
}

_GEMINI_3PLUS_RE = re.compile(r"gemini-(?:[3-9]|\d{2})\b")


def _looks_like_reasoning_openai_model(model: str) -> bool:
    tail = model.strip().lower().rsplit("/", 1)[-1]
    return tail.startswith(
        (
            "gpt-5",
            "gpt-6",
            "o1",
            "o3",
            "o4",
            "deepseek-r",
            "qwq",
            "qwen3",
            "glm-4.5",
            "glm-4.6",
            "glm-4.7",
            "glm-5",
            "glm-z1",
            "gemini-2.5",
            "gemini-3",
            "gemini-4",
            "claude-3-7",
            "claude-sonnet-4",
            "claude-opus-4",
            "claude-haiku-4",
            "kimi-k2-thinking",
            "grok-3-mini",
            "grok-4",
        )
    )


def _pick_openai_reasoning_effort(desired: str, model: str, quirks: dict[str, Any]) -> str | None:
    if quirks.get("omit_reasoning_effort"):
        return None
    bad: set[str] = set(quirks.get("unsupported_efforts") or ())
    tail = model.strip().lower().rsplit("/", 1)[-1]
    if desired == "off":
        if not _looks_like_reasoning_openai_model(model):
            return None
        # Always-thinking models (e.g. o1/o3/o4, glm-5.4) reject 'none'; use 'low' instead of omitting
        # so they don't fall back to expensive server-side medium/high thinking budgets.
        if tail.startswith(("o1", "o3", "o4")) or quirks.get("always_thinking"):
            return None if "low" in bad else "low"
        return None if "none" in bad else "none"
    for cand in _OPENAI_EFFORT_FALLBACKS.get(desired, (desired,)):
        if cand not in bad:
            return cand
    return None


def _gemini_thinking_config(model_clean: str, desired_effort: str) -> dict[str, Any] | None:
    low = model_clean.strip().lower()
    if _GEMINI_3PLUS_RE.search(low):
        return {"thinkingLevel": _GEMINI_3_THINKING_LEVELS.get(desired_effort, "medium")}
    if "gemini-2.5" in low:
        return {"thinkingBudget": _GEMINI_25_THINKING_BUDGETS.get(desired_effort, 2048)}
    if desired_effort != "off" and "thinking" in low:
        return {"thinkingBudget": _GEMINI_25_THINKING_BUDGETS.get(desired_effort, 2048)}
    return None


def _to_float(val: Any) -> float | None:
    if val is None or isinstance(val, bool):
        return None
    try:
        return float(val)
    except (TypeError, ValueError):
        return None


def _format_money(amount: float | None, currency: str) -> str:
    if amount is None:
        return "-"
    sym = "¥" if currency.upper() in ("CNY", "RMB") else ("$" if currency.upper() == "USD" else f"{currency} ")
    return f"{sym}{amount:.4f}" if 0 < abs(amount) < 0.01 else f"{sym}{amount:.2f}"


def _default_openai_quirks(model: str) -> dict[str, Any]:
    """Conservative initial parameter hints for OpenAI-compatible models."""
    tail = model.strip().lower().rsplit("/", 1)[-1]
    is_new_openai = (
        tail.startswith("gpt-5")
        or tail.startswith("gpt-6")
        or tail.startswith("o1")
        or tail.startswith("o3")
        or tail.startswith("o4")
    )
    return {
        "token_param": "max_completion_tokens" if is_new_openai else "max_tokens",
        "omit_temperature": False,
        "system_role": "system",
        "omit_reasoning_effort": False,
        "unsupported_efforts": set(),
    }


def _attach_openai_images(content: str, images: list[ImageInput]) -> str | list[dict[str, Any]]:
    if not images:
        return content
    parts: list[dict[str, Any]] = []
    if content:
        parts.append({"type": "text", "text": content})
    for img in images:
        parts.append(
            {
                "type": "image_url",
                "image_url": {"url": f"data:{img.mime_type};base64,{img.data_b64}"},
            }
        )
    return parts


def _build_openai_body(
    *,
    model: str,
    messages: list[dict[str, str]],
    system_prompt: str,
    temperature: float,
    max_tokens: int,
    quirks: dict[str, Any],
    images: list[ImageInput] | None = None,
    reasoning_effort: str | None = None,
) -> dict[str, Any]:
    sys_text = system_prompt.strip()
    sys_role = quirks.get("system_role", "system")
    copied: list[dict[str, Any]] = [{"role": m["role"], "content": m["content"]} for m in messages]
    api_msgs: list[dict[str, Any]] = []
    if sys_text:
        if sys_role in ("system", "developer"):
            api_msgs.append({"role": sys_role, "content": sys_text})
            api_msgs.extend(copied)
        else:
            if copied and copied[0].get("role") == "user":
                copied[0]["content"] = f"[系统设定]\n{sys_text}\n\n[用户消息]\n{copied[0]['content']}"
            else:
                copied.insert(0, {"role": "user", "content": sys_text})
            api_msgs.extend(copied)
    else:
        api_msgs.extend(copied)

    if images:
        for idx in range(len(api_msgs) - 1, -1, -1):
            if api_msgs[idx].get("role") == "user":
                api_msgs[idx]["content"] = _attach_openai_images(str(api_msgs[idx]["content"]), images)
                break

    body: dict[str, Any] = {
        "model": model,
        "messages": api_msgs,
    }
    if not quirks.get("omit_temperature"):
        body["temperature"] = temperature

    token_param = quirks.get("token_param", "max_tokens")
    if token_param == "max_tokens":
        body["max_tokens"] = max_tokens
    elif token_param == "max_completion_tokens":
        body["max_completion_tokens"] = max_tokens
    if reasoning_effort:
        body["reasoning_effort"] = reasoning_effort
    return body


def _adapt_reasoning_effort_error(
    lower: str,
    quirks: dict[str, Any],
    sent_effort: str | None,
    *,
    allow_bare_reasoning: bool = False,
) -> bool:
    """Adapt reasoning_effort / reasoning.effort errors (English & Chinese always-thinking cues)."""
    if not sent_effort:
        return False
    cn_thinking_cue = "思考" in lower and any(
        k in lower for k in ("不支持", "始终", "关闭", "无效", "请使用", "仅支持")
    )
    en_reasoning_cue = (
        "reasoning_effort" in lower
        or (allow_bare_reasoning and "reasoning" in lower)
        or ("reasoning" in lower and ("effort" in lower or f"'{sent_effort}'" in lower or f'"{sent_effort}"' in lower))
        or (f"'{sent_effort}'" in lower and "effort" in lower)
        or (f'"{sent_effort}"' in lower and "effort" in lower)
    )
    if not (en_reasoning_cue or cn_thinking_cue):
        return False
    param_rejected = (
        any(
            k in lower
            for k in (
                "unknown parameter",
                "unrecognized request argument",
                "extra inputs are not permitted",
                "unexpected keyword",
                "unsupported parameter",
                "is not a valid parameter",
            )
        )
        and "value" not in lower
        and "supported values" not in lower
    )
    if param_rejected and not quirks.get("omit_reasoning_effort"):
        quirks["omit_reasoning_effort"] = True
        return True
    if cn_thinking_cue or any(
        k in lower
        for k in (
            "unsupported",
            "not support",
            "does not support",
            "invalid",
            "supported values",
            "allowed",
            "must be",
            "enum",
            "unknown",
            "cannot be disabled",
        )
    ):
        bad = set(quirks.get("unsupported_efforts") or ())
        changed = False
        if sent_effort not in bad:
            bad.add(sent_effort)
            quirks["unsupported_efforts"] = bad
            changed = True
        if (
            sent_effort == "none"
            and not quirks.get("always_thinking")
            and any(k in lower for k in ("始终思考", "不支持关闭思考", "cannot be disabled", "low", "minimal"))
        ):
            quirks["always_thinking"] = True
            changed = True
        return changed
    return False


def _adapt_openai_quirks(
    err_msg: str,
    quirks: dict[str, Any],
    *,
    sent_effort: str | None = None,
) -> bool:
    """Mutate quirks based on an HTTP 400/422 unsupported-parameter error. Returns True if changed."""
    lower = err_msg.lower()
    changed = False

    # 1. max_tokens <-> max_completion_tokens <-> omit
    cur_tp = quirks.get("token_param", "max_tokens")
    if "max_completion_tokens" in lower and "max_tokens" in lower:
        if "use 'max_completion_tokens'" in lower or 'use "max_completion_tokens"' in lower or cur_tp == "max_tokens":
            if cur_tp != "max_completion_tokens":
                quirks["token_param"] = "max_completion_tokens"
                changed = True
        elif cur_tp == "max_completion_tokens":
            quirks["token_param"] = "max_tokens"
            changed = True
    elif "max_tokens" in lower and any(k in lower for k in ("unsupported", "not support", "unknown", "unexpected", "unrecognized")):
        if cur_tp == "max_tokens":
            quirks["token_param"] = "max_completion_tokens"
            changed = True
    elif "max_completion_tokens" in lower and any(k in lower for k in ("unsupported", "not support", "unknown", "unexpected", "unrecognized")):
        if cur_tp == "max_completion_tokens":
            quirks["token_param"] = "max_tokens"
            changed = True

    # 2. temperature unsupported / only default (1) or only with reasoning_effort='none' supported
    temp_changed = False
    if (
        not quirks.get("omit_temperature")
        and "temperature" in lower
        and any(
            k in lower
            for k in (
                "unsupported",
                "not support",
                "does not support",
                "only the default",
                "only supported",
                "cannot be set",
                "unknown",
                "invalid",
            )
        )
    ):
        quirks["omit_temperature"] = True
        changed = True
        temp_changed = True

    # 3. system role unsupported -> developer -> user_prefix
    if any(k in lower for k in ("unsupported", "not support", "does not support", "invalid")) and "role" in lower:
        cur_role = quirks.get("system_role", "system")
        if cur_role == "system" and "system" in lower:
            quirks["system_role"] = "developer" if "developer" in lower else "user_prefix"
            changed = True
        elif cur_role == "developer" and "developer" in lower:
            quirks["system_role"] = "user_prefix"
            changed = True

    # 4. reasoning_effort unsupported param or rejected enum value
    # Skip if this error was actually about 'temperature' being incompatible with reasoning_effort.
    if not temp_changed and _adapt_reasoning_effort_error(lower, quirks, sent_effort):
        changed = True

    return changed


def _build_openai_responses_body(
    *,
    model: str,
    messages: list[dict[str, str]],
    system_prompt: str,
    temperature: float,
    max_tokens: int,
    quirks: dict[str, Any],
    images: list[ImageInput] | None = None,
    reasoning_effort: str | None = None,
) -> dict[str, Any]:
    """Build an OpenAI Responses API (/v1/responses) request payload."""
    input_items: list[dict[str, Any]] = []
    copied = [{"role": str(m.get("role") or "user"), "content": str(m.get("content") or "")} for m in messages]
    sys_text = system_prompt.strip()
    use_instructions = not quirks.get("omit_instructions")

    if sys_text and not use_instructions:
        if copied and copied[0].get("role") == "user":
            copied[0]["content"] = f"[系统设定]\n{sys_text}\n\n[用户消息]\n{copied[0]['content']}"
        else:
            copied.insert(0, {"role": "user", "content": sys_text})

    for m in copied:
        role = m["role"] if m["role"] in ("user", "assistant", "developer", "system") else "user"
        input_items.append({"role": role, "content": m["content"]})

    if images:
        for idx in range(len(input_items) - 1, -1, -1):
            if input_items[idx].get("role") == "user":
                txt = str(input_items[idx].get("content") or "").strip()
                parts: list[dict[str, Any]] = []
                if txt:
                    parts.append({"type": "input_text", "text": txt})
                for img in images:
                    parts.append({"type": "input_image", "image_url": f"data:{img.mime_type};base64,{img.data_b64}"})
                input_items[idx]["content"] = parts
                break

    body: dict[str, Any] = {
        "model": model,
        "input": input_items,
    }
    if sys_text and use_instructions:
        body["instructions"] = sys_text
    if not quirks.get("omit_temperature"):
        body["temperature"] = temperature
    if not quirks.get("omit_max_output_tokens"):
        body["max_output_tokens"] = max_tokens
    if reasoning_effort:
        body["reasoning"] = {"effort": reasoning_effort}
    return body


def _adapt_responses_quirks(
    err_msg: str,
    quirks: dict[str, Any],
    *,
    sent_effort: str | None = None,
) -> bool:
    """Adapt Responses API parameter quirks on HTTP 400/422."""
    lower = err_msg.lower()
    changed = False
    temp_changed = False

    if (
        not quirks.get("omit_temperature")
        and "temperature" in lower
        and any(
            k in lower
            for k in (
                "unsupported",
                "not support",
                "does not support",
                "only the default",
                "only supported",
                "cannot be set",
                "unknown",
                "invalid",
            )
        )
    ):
        quirks["omit_temperature"] = True
        changed = True
        temp_changed = True

    if (
        not quirks.get("omit_instructions")
        and "instructions" in lower
        and any(k in lower for k in ("unsupported", "not support", "unknown", "unexpected", "unrecognized"))
    ):
        quirks["omit_instructions"] = True
        changed = True

    if (
        not quirks.get("omit_max_output_tokens")
        and "max_output_tokens" in lower
        and any(k in lower for k in ("unsupported", "not support", "unknown", "unexpected", "unrecognized"))
    ):
        quirks["omit_max_output_tokens"] = True
        changed = True

    if not temp_changed and _adapt_reasoning_effort_error(
        lower, quirks, sent_effort, allow_bare_reasoning=True
    ):
        changed = True

    return changed


def _extract_openai_responses_text(data: dict[str, Any]) -> str:
    top_text = data.get("output_text")
    if isinstance(top_text, str) and top_text.strip():
        return top_text.strip()
    output = data.get("output")
    parts: list[str] = []
    if isinstance(output, list):
        for item in output:
            if not isinstance(item, dict):
                continue
            content = item.get("content")
            if isinstance(content, list):
                for block in content:
                    if isinstance(block, dict) and block.get("type") in ("output_text", "text") and block.get("text"):
                        parts.append(str(block["text"]))
            elif item.get("type") in ("output_text", "text") and item.get("text"):
                parts.append(str(item["text"]))
    if parts:
        return "\n".join(parts).strip()
    if str(data.get("status") or "").lower() == "incomplete":
        reason = ""
        inc = data.get("incomplete_details")
        if isinstance(inc, dict) and inc.get("reason"):
            reason = f"（reason={inc['reason']}）"
        raise LLMError(f"Responses 返回未包含有效文本内容{reason}，可尝试调大最大输出 Token 或降低思考强度")
    raise LLMError("Responses 返回中未找到有效文本内容")


def _extract_anthropic_text(data: dict[str, Any]) -> str:
    blocks = data.get("content")
    if isinstance(blocks, list):
        parts = [
            str(b.get("text"))
            for b in blocks
            if isinstance(b, dict) and b.get("type") == "text" and b.get("text")
        ]
        if parts:
            return "\n".join(parts).strip()
    raise LLMError("Anthropic 返回中未找到有效文本内容")


def _extract_gemini_text(data: dict[str, Any]) -> str:
    candidates = data.get("candidates")
    if isinstance(candidates, list) and candidates:
        cand = candidates[0] if isinstance(candidates[0], dict) else {}
        content = cand.get("content") if isinstance(cand.get("content"), dict) else {}
        parts = content.get("parts")
        if isinstance(parts, list):
            texts = [
                str(p.get("text"))
                for p in parts
                if isinstance(p, dict) and p.get("text") and not p.get("thought")
            ]
            if texts:
                return "".join(texts).strip()
        finish = cand.get("finishReason")
        if finish:
            raise LLMError(f"Gemini 未返回文本（finishReason={finish}）")
    raise LLMError("Gemini 返回中未找到有效文本内容")


_HTTP_LIMITS = httpx.Limits(max_connections=12, max_keepalive_connections=3, keepalive_expiry=15.0)


class LLMClient:
    """Async multi-protocol LLM client (OpenAI-compatible, Anthropic Messages, Google Gemini)."""

    def __init__(
        self,
        *,
        proxy: str = "",
        direct_client: httpx.AsyncClient | None = None,
        proxy_client: httpx.AsyncClient | None = None,
    ) -> None:
        self.proxy = proxy.strip()
        self._direct = direct_client or httpx.AsyncClient(
            timeout=60.0,
            trust_env=False,
            follow_redirects=True,
            limits=_HTTP_LIMITS,
        )
        self._owns_direct = direct_client is None
        self._proxied = proxy_client
        self._owns_proxied = False
        self._openai_quirks: dict[tuple[str, str, str], dict[str, Any]] = {}
        self._no_thinking_models: set[tuple[str, str, str, str]] = set()

    def _get_client(self, use_proxy: bool) -> httpx.AsyncClient:
        if use_proxy and self.proxy:
            if self._proxied is None:
                self._proxied = httpx.AsyncClient(
                    timeout=60.0,
                    proxy=self.proxy,
                    follow_redirects=True,
                    limits=_HTTP_LIMITS,
                )
                self._owns_proxied = True
            return self._proxied
        return self._direct

    async def close(self) -> None:
        if self._owns_direct:
            await self._direct.aclose()
        if self._owns_proxied and self._proxied is not None:
            await self._proxied.aclose()

    def _merge_extra_headers(self, headers: dict[str, str], extra: dict[str, str]) -> dict[str, str]:
        for k, v in (extra or {}).items():
            key = str(k).strip()
            if key:
                headers[key] = str(v)
        return headers

    async def chat(
        self,
        provider: LLMProvider,
        messages: list[dict[str, str]],
        *,
        images: list[ImageInput] | None = None,
        system_prompt: str = "",
        temperature: float = 0.7,
        max_tokens: int = 1024,
        timeout_seconds: float = 45.0,
    ) -> ChatReply:
        protocol = validate_protocol(provider.protocol)
        model = provider.model.strip()
        if not model:
            raise LLMError("未指定模型名称")

        img_list = list(images or [])[:MAX_IMAGES_PER_MESSAGE]
        desired_effort = provider.effective_thinking(model)
        applied_effort = desired_effort
        r_tok: Any = None
        t_tok: Any = None
        client = self._get_client(provider.use_proxy)
        started = time.perf_counter()

        try:
            if protocol == "openai":
                url = _openai_endpoint(provider.base_url, "/chat/completions")
                headers: dict[str, str] = {"Content-Type": "application/json"}
                if provider.api_key:
                    headers["Authorization"] = f"Bearer {provider.api_key}"
                self._merge_extra_headers(headers, provider.extra_headers)

                eff_bucket = "off" if desired_effort == "off" else "on"
                cache_key = (url, model.lower(), eff_bucket)
                raw_cached = self._openai_quirks.get(cache_key) or _default_openai_quirks(model)
                quirks = dict(raw_cached)
                quirks["unsupported_efforts"] = set(raw_cached.get("unsupported_efforts") or ())
                tried_token_params: set[str] = set()
                resp: httpx.Response | None = None
                sent_effort: str | None = None

                for _ in range(6):
                    tried_token_params.add(str(quirks.get("token_param")))
                    sent_effort = _pick_openai_reasoning_effort(desired_effort, model, quirks)
                    body = _build_openai_body(
                        model=model,
                        messages=messages,
                        system_prompt=system_prompt,
                        temperature=temperature,
                        max_tokens=max_tokens,
                        quirks=quirks,
                        images=img_list,
                        reasoning_effort=sent_effort,
                    )
                    resp = await client.post(url, json=body, headers=headers, timeout=timeout_seconds)
                    if resp.status_code < 400:
                        if len(self._openai_quirks) > 500:
                            self._openai_quirks.clear()
                        self._openai_quirks[cache_key] = quirks
                        applied_effort = (
                            "off" if (sent_effort in (None, "none")) else sent_effort
                        )
                        break
                    err_msg = _extract_error_message(resp)
                    if img_list and resp.status_code in (400, 422) and _looks_like_vision_unsupported(err_msg):
                        raise LLMError(
                            f"当前模型（{model}）不支持图片识别，请在 Web 控制台或用 /model 切换到支持视觉的模型（如 gpt-4.1-mini / gpt-5 / gemini-2.5-flash / claude-sonnet-4-5）。原始报错：{err_msg}"
                        )
                    if resp.status_code in (400, 422):
                        prev_tp = quirks.get("token_param")
                        if _adapt_openai_quirks(err_msg, quirks, sent_effort=sent_effort):
                            # Avoid bouncing forever between max_tokens and max_completion_tokens
                            new_tp = quirks.get("token_param")
                            if new_tp != prev_tp and str(new_tp) in tried_token_params:
                                quirks["token_param"] = None
                            logger.info(
                                "Retrying OpenAI-compatible request for %s with adapted params: %s",
                                model,
                                {k: (sorted(v) if isinstance(v, set) else v) for k, v in quirks.items()},
                            )
                            continue
                    raise LLMError(err_msg)

                assert resp is not None
                if resp.status_code >= 400:
                    raise LLMError(_extract_error_message(resp))
                data = resp.json()
                text = _extract_openai_text(data)
                usage = data.get("usage") if isinstance(data.get("usage"), dict) else {}
                p_tok = usage.get("prompt_tokens")
                c_tok = usage.get("completion_tokens")
                c_details = usage.get("completion_tokens_details") or usage.get("output_tokens_details")
                r_tok = c_details.get("reasoning_tokens") if isinstance(c_details, dict) else None
                t_tok = usage.get("total_tokens")
                actual_model = str(data.get("model") or model)

            elif protocol == "openai_responses":
                url = _openai_endpoint(provider.base_url, "/responses")
                headers = {"Content-Type": "application/json"}
                if provider.api_key:
                    headers["Authorization"] = f"Bearer {provider.api_key}"
                self._merge_extra_headers(headers, provider.extra_headers)

                eff_bucket = "off" if desired_effort == "off" else "on"
                cache_key = (url, model.lower(), eff_bucket)
                raw_cached = self._openai_quirks.get(cache_key) or _default_openai_quirks(model)
                quirks = dict(raw_cached)
                quirks["unsupported_efforts"] = set(raw_cached.get("unsupported_efforts") or ())
                resp = None
                sent_effort = None

                for _ in range(6):
                    sent_effort = _pick_openai_reasoning_effort(desired_effort, model, quirks)
                    body = _build_openai_responses_body(
                        model=model,
                        messages=messages,
                        system_prompt=system_prompt,
                        temperature=temperature,
                        max_tokens=max_tokens,
                        quirks=quirks,
                        images=img_list,
                        reasoning_effort=sent_effort,
                    )
                    resp = await client.post(url, json=body, headers=headers, timeout=timeout_seconds)
                    if resp.status_code < 400:
                        if len(self._openai_quirks) > 500:
                            self._openai_quirks.clear()
                        self._openai_quirks[cache_key] = quirks
                        applied_effort = (
                            "off" if (sent_effort in (None, "none")) else sent_effort
                        )
                        break
                    err_msg = _extract_error_message(resp)
                    if img_list and resp.status_code in (400, 422) and _looks_like_vision_unsupported(err_msg):
                        raise LLMError(
                            f"当前模型（{model}）不支持图片识别，请在 Web 控制台或用 /model 切换到支持视觉的模型（如 gpt-5.4 / gpt-4.1-mini / gemini-2.5-flash / claude-sonnet-4-5）。原始报错：{err_msg}"
                        )
                    if resp.status_code in (400, 422) and _adapt_responses_quirks(err_msg, quirks, sent_effort=sent_effort):
                        logger.info(
                            "Retrying OpenAI Responses request for %s with adapted params: %s",
                            model,
                            {k: (sorted(v) if isinstance(v, set) else v) for k, v in quirks.items()},
                        )
                        continue
                    raise LLMError(err_msg)

                assert resp is not None
                if resp.status_code >= 400:
                    raise LLMError(_extract_error_message(resp))
                data = resp.json()
                text = _extract_openai_responses_text(data)
                usage = data.get("usage") if isinstance(data.get("usage"), dict) else {}
                p_tok = usage.get("input_tokens") if usage.get("input_tokens") is not None else usage.get("prompt_tokens")
                c_tok = usage.get("output_tokens") if usage.get("output_tokens") is not None else usage.get("completion_tokens")
                c_details = usage.get("output_tokens_details") or usage.get("completion_tokens_details")
                r_tok = c_details.get("reasoning_tokens") if isinstance(c_details, dict) else None
                t_tok = usage.get("total_tokens")
                actual_model = str(data.get("model") or model)

            elif protocol == "anthropic":
                url = _anthropic_endpoint(provider.base_url, "/messages")
                headers = {
                    "Content-Type": "application/json",
                    "anthropic-version": "2023-06-01",
                }
                if provider.api_key:
                    headers["x-api-key"] = provider.api_key
                self._merge_extra_headers(headers, provider.extra_headers)

                ant_msgs: list[dict[str, Any]] = [{"role": m["role"], "content": m["content"]} for m in messages]
                if img_list:
                    for img in img_list:
                        if img.mime_type not in _ANTHROPIC_IMAGE_MIMES:
                            raise LLMError(f"Anthropic 暂不支持 {img.mime_type} 格式图片（支持 JPEG / PNG / GIF / WEBP）")
                    for idx in range(len(ant_msgs) - 1, -1, -1):
                        if ant_msgs[idx]["role"] == "user":
                            blocks: list[dict[str, Any]] = [
                                {
                                    "type": "image",
                                    "source": {
                                        "type": "base64",
                                        "media_type": img.mime_type,
                                        "data": img.data_b64,
                                    },
                                }
                                for img in img_list
                            ]
                            txt_val = str(ant_msgs[idx]["content"])
                            if txt_val:
                                blocks.append({"type": "text", "text": txt_val})
                            ant_msgs[idx]["content"] = blocks
                            break

                body = {
                    "model": model,
                    "max_tokens": max_tokens,
                    "messages": ant_msgs,
                }
                ant_tkey = ("anthropic", url, model.lower(), desired_effort)
                if desired_effort in _ANTHROPIC_THINKING_BUDGETS and ant_tkey not in self._no_thinking_models:
                    budget = _ANTHROPIC_THINKING_BUDGETS[desired_effort]
                    body["thinking"] = {"type": "enabled", "budget_tokens": budget}
                    # Anthropic requires max_tokens > budget_tokens and omits temperature != 1 when thinking is enabled
                    body["max_tokens"] = min(16384, max(max_tokens, budget + 512))
                else:
                    body["temperature"] = temperature
                    applied_effort = "off"
                if system_prompt.strip():
                    body["system"] = system_prompt.strip()
                resp = await client.post(url, json=body, headers=headers, timeout=timeout_seconds)
                if resp.status_code in (400, 422) and "thinking" in body:
                    err_low = _extract_error_message(resp).lower()
                    if "thinking" in err_low and any(
                        k in err_low for k in ("unsupported", "not support", "does not support", "invalid", "unknown", "unrecognized")
                    ):
                        logger.info("Retrying Anthropic request for %s without thinking parameter", model)
                        body.pop("thinking", None)
                        body["max_tokens"] = max_tokens
                        body["temperature"] = temperature
                        applied_effort = "off"
                        resp = await client.post(url, json=body, headers=headers, timeout=timeout_seconds)
                        if resp.status_code < 400:
                            if len(self._no_thinking_models) > 256:
                                self._no_thinking_models.clear()
                            self._no_thinking_models.add(ant_tkey)
                if resp.status_code >= 400:
                    err_msg = _extract_error_message(resp)
                    if img_list and resp.status_code in (400, 422) and _looks_like_vision_unsupported(err_msg):
                        raise LLMError(f"当前模型（{model}）不支持图片识别。原始报错：{err_msg}")
                    raise LLMError(err_msg)
                data = resp.json()
                text = _extract_anthropic_text(data)
                usage = data.get("usage") if isinstance(data.get("usage"), dict) else {}
                p_tok = usage.get("input_tokens")
                c_tok = usage.get("output_tokens")
                actual_model = str(data.get("model") or model)

            else:  # gemini
                root = _gemini_root(provider.base_url)
                model_clean = model[7:] if model.startswith("models/") else model
                url = f"{root}/v1beta/models/{quote(model_clean, safe='.-_:@')}:generateContent"
                headers = {"Content-Type": "application/json"}
                if provider.api_key:
                    headers["x-goog-api-key"] = provider.api_key
                self._merge_extra_headers(headers, provider.extra_headers)

                contents: list[dict[str, Any]] = [
                    {
                        "role": "model" if m["role"] == "assistant" else "user",
                        "parts": [{"text": m["content"]}],
                    }
                    for m in messages
                ]
                if img_list:
                    for idx in range(len(contents) - 1, -1, -1):
                        if contents[idx]["role"] == "user":
                            img_parts: list[dict[str, Any]] = [
                                {"inlineData": {"mimeType": img.mime_type, "data": img.data_b64}}
                                for img in img_list
                            ]
                            contents[idx]["parts"] = img_parts + contents[idx]["parts"]
                            break

                gen_cfg: dict[str, Any] = {
                    "temperature": temperature,
                    "maxOutputTokens": max_tokens,
                }
                gem_tkey = ("gemini", url, model_clean.lower(), desired_effort)
                t_cfg = None if gem_tkey in self._no_thinking_models else _gemini_thinking_config(model_clean, desired_effort)
                if t_cfg is not None:
                    gen_cfg["thinkingConfig"] = t_cfg
                else:
                    applied_effort = "off"
                body = {
                    "contents": contents,
                    "generationConfig": gen_cfg,
                }
                if system_prompt.strip():
                    body["systemInstruction"] = {"parts": [{"text": system_prompt.strip()}]}
                resp = await client.post(url, json=body, headers=headers, timeout=timeout_seconds)
                if resp.status_code in (400, 422) and "thinkingConfig" in gen_cfg:
                    err_low = _extract_error_message(resp).lower()
                    if "thinking" in err_low:
                        logger.info("Retrying Gemini request for %s without thinkingConfig", model_clean)
                        gen_cfg.pop("thinkingConfig", None)
                        applied_effort = "off"
                        resp = await client.post(url, json=body, headers=headers, timeout=timeout_seconds)
                        if resp.status_code < 400:
                            if len(self._no_thinking_models) > 256:
                                self._no_thinking_models.clear()
                            self._no_thinking_models.add(gem_tkey)
                if resp.status_code >= 400:
                    err_msg = _extract_error_message(resp)
                    if img_list and resp.status_code in (400, 422) and _looks_like_vision_unsupported(err_msg):
                        raise LLMError(f"当前模型（{model}）不支持图片识别。原始报错：{err_msg}")
                    raise LLMError(err_msg)
                data = resp.json()
                text = _extract_gemini_text(data)
                usage = data.get("usageMetadata") if isinstance(data.get("usageMetadata"), dict) else {}
                p_tok = usage.get("promptTokenCount")
                c_tok = usage.get("candidatesTokenCount")
                r_tok = usage.get("thoughtsTokenCount")
                t_tok = usage.get("totalTokenCount")
                actual_model = str(data.get("modelVersion") or model_clean)

        except LLMError:
            raise
        except httpx.TimeoutException as exc:
            raise LLMError(f"请求超时（>{timeout_seconds:.0f}s）") from exc
        except httpx.HTTPError as exc:
            raise LLMError(f"网络请求失败：{type(exc).__name__}: {exc}") from exc
        except ValueError as exc:
            raise LLMError(f"响应 JSON 解析失败：{exc}") from exc

        elapsed_ms = int((time.perf_counter() - started) * 1000)
        p_int = int(p_tok) if isinstance(p_tok, int) and not isinstance(p_tok, bool) else None
        c_int = int(c_tok) if isinstance(c_tok, int) and not isinstance(c_tok, bool) else None
        r_int = int(r_tok) if isinstance(r_tok, int) and not isinstance(r_tok, bool) else None
        if isinstance(t_tok, int) and not isinstance(t_tok, bool):
            t_int: int | None = int(t_tok)
        elif p_int is not None or c_int is not None:
            t_int = (p_int or 0) + (c_int or 0)
        else:
            t_int = None
        return ChatReply(
            text=text,
            provider_name=provider.name,
            model=actual_model,
            latency_ms=elapsed_ms,
            prompt_tokens=p_int,
            completion_tokens=c_int,
            reasoning_tokens=r_int,
            total_tokens=t_int,
            thinking_effort=applied_effort,
        )

    async def generate_image(
        self,
        provider: LLMProvider,
        prompt: str,
        *,
        model: str,
        source_images: list[ImageInput] | None = None,
        size: str = "1024x1024",
        timeout_seconds: float = 90.0,
    ) -> tuple[bytes, str, int, int | None, int | None, int | None]:
        """Generate or edit an image via OpenAI-compatible /images/generations or /images/edits."""
        if validate_protocol(provider.protocol) not in ("openai", "openai_responses"):
            raise LLMError("当前供应商不是 OpenAI 兼容协议，暂不支持生图")
        clean_prompt = " ".join((prompt or "").split()).strip()[:1000]
        if not clean_prompt:
            raise LLMError("画面描述不能为空")
        clean_model = (model or "").strip() or "gpt-image-2.6-flare"
        client = self._get_client(provider.use_proxy)
        headers: dict[str, str] = {"Accept": "application/json"}
        if provider.api_key:
            headers["Authorization"] = f"Bearer {provider.api_key}"
        for hk, hv in (provider.extra_headers or {}).items():
            if hk.lower() != "content-type":
                headers[hk] = hv

        srcs = list(source_images or [])[:MAX_IMAGES_PER_MESSAGE]
        ext_map = {"image/png": ".png", "image/jpeg": ".jpg", "image/webp": ".webp", "image/gif": ".gif"}
        t0 = time.monotonic()
        try:
            if srcs:
                url = _openai_endpoint(provider.base_url, "/images/edits")
                decoded_srcs: list[tuple[str, bytes, str]] = []
                for idx, img in enumerate(srcs):
                    ext = ext_map.get(img.mime_type, ".png")
                    fname = (img.filename or f"input_{idx}{ext}").strip()
                    if "." not in fname:
                        fname += ext
                    decoded_srcs.append((fname, base64.b64decode(img.data_b64), img.mime_type or "image/png"))
                form: dict[str, str] = {
                    "model": clean_model,
                    "prompt": clean_prompt,
                    "size": size,
                    "output_format": "jpeg",
                }
                field_name = "image[]"
                for _ in range(3):
                    files = [(field_name, item) for item in decoded_srcs]
                    resp = await client.post(url, data=form, files=files, headers=headers, timeout=timeout_seconds)
                    if resp.status_code != 400:
                        break
                    err_low = resp.text.lower()
                    if "output_format" in form and "output_format" in err_low:
                        form.pop("output_format", None)
                        continue
                    if field_name == "image[]" and len(decoded_srcs) == 1 and ("image[]" in err_low or "unknown parameter" in err_low):
                        field_name = "image"
                        continue
                    break
            else:
                url = _openai_endpoint(provider.base_url, "/images/generations")
                payload: dict[str, Any] = {
                    "model": clean_model,
                    "prompt": clean_prompt,
                    "size": size,
                    "output_format": "jpeg",
                }
                resp = await client.post(url, json=payload, headers=headers, timeout=timeout_seconds)
                if resp.status_code == 400 and "output_format" in resp.text.lower():
                    payload.pop("output_format", None)
                    resp = await client.post(url, json=payload, headers=headers, timeout=timeout_seconds)
        except httpx.TimeoutException as exc:
            raise LLMError("生图超时了，可以精简描述稍后再试") from exc
        except httpx.HTTPError as exc:
            raise LLMError(f"生图网络请求失败：{type(exc).__name__}") from exc

        latency_ms = int((time.monotonic() - t0) * 1000)
        if resp.status_code >= 400:
            raise LLMError(_extract_error_message(resp))
        try:
            body = resp.json()
        except ValueError as exc:
            raise LLMError("生图接口返回了非 JSON 内容") from exc
        items = body.get("data") if isinstance(body, dict) else None
        if not isinstance(items, list) or not items or not isinstance(items[0], dict):
            raise LLMError("生图接口未返回图片数据")
        first = items[0]
        raw_bytes: bytes
        mime = "image/jpeg"
        b64_val = first.get("b64_json")
        url_val = first.get("url")
        if isinstance(b64_val, str) and b64_val.strip():
            try:
                raw_bytes = base64.b64decode(b64_val.strip())
            except Exception as exc:
                raise LLMError("生图结果 base64 解码失败") from exc
            if not raw_bytes:
                raise LLMError("生图结果为空")
            if len(raw_bytes) > MAX_IMAGE_BYTES:
                raise LLMError("生成图片体积超过 8MB 上限")
            mime = detect_image_mime(raw_bytes) or "image/jpeg"
        elif isinstance(url_val, str) and url_val.strip():
            img_in = await download_image_as_input(client, url_val.strip(), max_bytes=MAX_IMAGE_BYTES)
            raw_bytes = base64.b64decode(img_in.data_b64)
            mime = img_in.mime_type or "image/jpeg"
        else:
            raise LLMError("生图接口未返回有效的图片内容或链接")

        usage = body.get("usage") if isinstance(body.get("usage"), dict) else {}
        p_tok = usage.get("input_tokens") if usage.get("input_tokens") is not None else usage.get("prompt_tokens")
        c_tok = usage.get("output_tokens") if usage.get("output_tokens") is not None else usage.get("completion_tokens")
        t_tok = usage.get("total_tokens")
        return (
            raw_bytes,
            mime,
            latency_ms,
            int(p_tok) if isinstance(p_tok, (int, float)) else None,
            int(c_tok) if isinstance(c_tok, (int, float)) else None,
            int(t_tok) if isinstance(t_tok, (int, float)) else None,
        )

    async def list_models(self, provider: LLMProvider, *, timeout_seconds: float = 15.0) -> list[str]:
        protocol = validate_protocol(provider.protocol)
        client = self._get_client(provider.use_proxy)

        try:
            if protocol in ("openai", "openai_responses"):
                url = _openai_endpoint(provider.base_url, "/models")
                headers: dict[str, str] = {"Accept": "application/json"}
                if provider.api_key:
                    headers["Authorization"] = f"Bearer {provider.api_key}"
                self._merge_extra_headers(headers, provider.extra_headers)
                resp = await client.get(url, headers=headers, timeout=timeout_seconds)
                if resp.status_code >= 400:
                    raise LLMError(_extract_error_message(resp))
                data = resp.json()
                raw_items = data.get("data") if isinstance(data, dict) else data
                ids = [
                    str(item.get("id")).strip()
                    for item in (raw_items or [])
                    if isinstance(item, dict) and item.get("id")
                ]
                return sorted(set(ids))

            if protocol == "anthropic":
                url = _anthropic_endpoint(provider.base_url, "/models")
                headers = {
                    "Accept": "application/json",
                    "anthropic-version": "2023-06-01",
                }
                if provider.api_key:
                    headers["x-api-key"] = provider.api_key
                self._merge_extra_headers(headers, provider.extra_headers)
                resp = await client.get(url, headers=headers, timeout=timeout_seconds)
                if resp.status_code >= 400:
                    raise LLMError(_extract_error_message(resp))
                data = resp.json()
                raw_items = data.get("data") if isinstance(data, dict) else []
                ids = [
                    str(item.get("id")).strip()
                    for item in (raw_items or [])
                    if isinstance(item, dict) and item.get("id")
                ]
                return sorted(set(ids))

            # gemini
            root = _gemini_root(provider.base_url)
            url = f"{root}/v1beta/models"
            headers = {"Accept": "application/json"}
            if provider.api_key:
                headers["x-goog-api-key"] = provider.api_key
            self._merge_extra_headers(headers, provider.extra_headers)
            resp = await client.get(url, params={"pageSize": 100}, headers=headers, timeout=timeout_seconds)
            if resp.status_code >= 400:
                raise LLMError(_extract_error_message(resp))
            data = resp.json()
            ids = []
            for item in data.get("models") or []:
                if not isinstance(item, dict):
                    continue
                methods = item.get("supportedGenerationMethods")
                if isinstance(methods, list) and "generateContent" not in methods:
                    continue
                name = str(item.get("name") or "").strip()
                if name.startswith("models/"):
                    name = name[7:]
                if name:
                    ids.append(name)
            return sorted(set(ids))
        except LLMError:
            raise
        except httpx.TimeoutException as exc:
            raise LLMError(f"拉取模型列表超时（>{timeout_seconds:.0f}s）") from exc
        except httpx.HTTPError as exc:
            raise LLMError(f"拉取模型列表失败：{type(exc).__name__}: {exc}") from exc
        except ValueError as exc:
            raise LLMError(f"模型列表响应解析失败：{exc}") from exc

    async def fetch_quota(
        self,
        provider: LLMProvider,
        *,
        tz_name: str = "Asia/Shanghai",
        timeout_seconds: float = 12.0,
    ) -> dict[str, Any]:
        """Query documented upstream balance/billing API for supported providers."""
        checked_at = format_local_time(datetime.now(timezone.utc), tz_name).replace(" (北京时间)", "")
        base = validate_base_url(provider.base_url)
        parsed = urlparse(base)
        host = (parsed.hostname or "").lower()
        origin = f"{parsed.scheme}://{parsed.netloc}"
        protocol = validate_protocol(provider.protocol)
        key = (provider.api_key or "").strip()

        def _unsup(summary: str, detail: str = "") -> dict[str, Any]:
            return {
                "ok": True,
                "supported": False,
                "currency": "",
                "used": None,
                "total": None,
                "remaining": None,
                "unlimited": False,
                "summary": summary,
                "detail": detail,
                "checked_at": checked_at,
            }

        if host in ("127.0.0.1", "localhost", "::1") and not key:
            return _unsup("本地模型无云端额度", "上方已实时记录本机请求与 Token 消耗。")
        if host == "generativelanguage.googleapis.com":
            return _unsup("Gemini 官方 API 不提供余额查询接口", "请前往 Google AI Studio 查看配额，本机已实时统计 Token 消耗。")
        if host == "api.anthropic.com":
            return _unsup("Anthropic 官方 API 不支持普通 Key 查余额", "请前往 console.anthropic.com 查看账单，本机已实时统计 Token 消耗。")
        if not key:
            return _unsup("未配置 API Key，无法查询上游额度", "请先填写 API Key 后重试。")

        client = self._get_client(provider.use_proxy)
        headers: dict[str, str] = {"Accept": "application/json", "Authorization": f"Bearer {key}"}
        self._merge_extra_headers(headers, provider.extra_headers)

        try:
            # 1. Official OpenAI
            if host == "api.openai.com":
                if not key.startswith("sk-admin-"):
                    return _unsup(
                        "OpenAI 普通项目 Key 无账单查询权限",
                        "官方仅允许管理员 Key（sk-admin-…）调用 /v1/organization/costs；请在 platform.openai.com/usage 查看美元账单，上方已实时统计本机 Token 消耗。",
                    )
                now_local = datetime.now(timezone.utc).astimezone(get_zone(tz_name))
                month_start_ts = int(
                    now_local.replace(day=1, hour=0, minute=0, second=0, microsecond=0).timestamp()
                )
                resp = await client.get(
                    f"{origin}/v1/organization/costs",
                    params={"start_time": month_start_ts, "limit": 31},
                    headers=headers,
                    timeout=timeout_seconds,
                )
                if resp.status_code >= 400:
                    return _unsup(f"OpenAI 账单查询失败 ({resp.status_code})", _extract_error_message(resp))
                data = resp.json()
                used = 0.0
                for bucket in data.get("data") or []:
                    if not isinstance(bucket, dict):
                        continue
                    for item in bucket.get("results") or []:
                        if not isinstance(item, dict):
                            continue
                        amt = item.get("amount") if isinstance(item.get("amount"), dict) else {}
                        v = _to_float(amt.get("value"))
                        if v is not None:
                            used += v
                return {
                    "ok": True,
                    "supported": True,
                    "currency": "USD",
                    "used": round(used, 4),
                    "total": None,
                    "remaining": None,
                    "unlimited": False,
                    "summary": f"本月已用 {_format_money(used, 'USD')}",
                    "detail": "来自 OpenAI Organization Costs API（本月累计）",
                    "checked_at": checked_at,
                }

            # 2. OpenRouter
            if host.endswith("openrouter.ai"):
                resp = await client.get(f"{origin}/api/v1/credits", headers=headers, timeout=timeout_seconds)
                if resp.status_code == 200:
                    d = resp.json().get("data") or {}
                    total = _to_float(d.get("total_credits"))
                    used = _to_float(d.get("total_usage"))
                    if total is not None and used is not None:
                        rem = max(0.0, total - used)
                        return {
                            "ok": True,
                            "supported": True,
                            "currency": "USD",
                            "used": round(used, 4),
                            "total": round(total, 4),
                            "remaining": round(rem, 4),
                            "unlimited": False,
                            "summary": f"已用 {_format_money(used, 'USD')} / {_format_money(total, 'USD')}（余 {_format_money(rem, 'USD')}）",
                            "detail": "来自 OpenRouter /api/v1/credits",
                            "checked_at": checked_at,
                        }
                resp2 = await client.get(f"{origin}/api/v1/auth/key", headers=headers, timeout=timeout_seconds)
                if resp2.status_code >= 400:
                    return _unsup(f"OpenRouter 额度查询失败 ({resp2.status_code})", _extract_error_message(resp2))
                d2 = resp2.json().get("data") or {}
                used = _to_float(d2.get("usage"))
                limit = _to_float(d2.get("limit"))
                rem = _to_float(d2.get("limit_remaining"))
                if rem is None and limit is not None and used is not None:
                    rem = max(0.0, limit - used)
                summary = (
                    f"已用 {_format_money(used, 'USD')} / {_format_money(limit, 'USD')}（余 {_format_money(rem, 'USD')}）"
                    if limit is not None
                    else f"已用 {_format_money(used, 'USD')}（无 Key 限额）"
                )
                return {
                    "ok": True,
                    "supported": True,
                    "currency": "USD",
                    "used": round(used, 4) if used is not None else None,
                    "total": round(limit, 4) if limit is not None else None,
                    "remaining": round(rem, 4) if rem is not None else None,
                    "unlimited": limit is None,
                    "summary": summary,
                    "detail": "来自 OpenRouter /api/v1/auth/key",
                    "checked_at": checked_at,
                }

            # 3. DeepSeek
            if host == "api.deepseek.com":
                resp = await client.get(f"{origin}/user/balance", headers=headers, timeout=timeout_seconds)
                if resp.status_code >= 400:
                    return _unsup(f"DeepSeek 余额查询失败 ({resp.status_code})", _extract_error_message(resp))
                infos = resp.json().get("balance_infos") or []
                if isinstance(infos, list) and infos:
                    first = infos[0] if isinstance(infos[0], dict) else {}
                    cur = str(first.get("currency") or "CNY")
                    bal = _to_float(first.get("total_balance"))
                    parts = [
                        f"{_format_money(_to_float(x.get('total_balance')), str(x.get('currency') or 'CNY'))}"
                        for x in infos
                        if isinstance(x, dict) and _to_float(x.get("total_balance")) is not None
                    ]
                    return {
                        "ok": True,
                        "supported": True,
                        "currency": cur,
                        "used": None,
                        "total": None,
                        "remaining": round(bal, 4) if bal is not None else None,
                        "unlimited": False,
                        "summary": f"可用余额 {' / '.join(parts)}" if parts else "余额信息为空",
                        "detail": "来自 DeepSeek /user/balance（接口仅返回剩余余额）",
                        "checked_at": checked_at,
                    }
                return _unsup("DeepSeek 未返回余额明细", "")

            # 4. Moonshot Kimi
            if host.endswith("moonshot.cn"):
                resp = await client.get(f"{origin}/v1/users/me/balance", headers=headers, timeout=timeout_seconds)
                if resp.status_code >= 400:
                    return _unsup(f"Moonshot 余额查询失败 ({resp.status_code})", _extract_error_message(resp))
                d = resp.json().get("data") or {}
                bal = _to_float(d.get("available_balance"))
                return {
                    "ok": True,
                    "supported": True,
                    "currency": "CNY",
                    "used": None,
                    "total": None,
                    "remaining": round(bal, 4) if bal is not None else None,
                    "unlimited": False,
                    "summary": f"可用余额 {_format_money(bal, 'CNY')}",
                    "detail": "来自 Moonshot /v1/users/me/balance",
                    "checked_at": checked_at,
                }

            # 5. SiliconFlow
            if host.endswith("siliconflow.cn"):
                resp = await client.get(f"{origin}/v1/user/info", headers=headers, timeout=timeout_seconds)
                if resp.status_code >= 400:
                    return _unsup(f"硅基流动余额查询失败 ({resp.status_code})", _extract_error_message(resp))
                d = resp.json().get("data") or {}
                total_bal = _to_float(d.get("totalBalance"))
                if total_bal is None:
                    total_bal = _to_float(d.get("balance"))
                return {
                    "ok": True,
                    "supported": True,
                    "currency": "CNY",
                    "used": None,
                    "total": None,
                    "remaining": round(total_bal, 4) if total_bal is not None else None,
                    "unlimited": False,
                    "summary": f"可用余额 {_format_money(total_bal, 'CNY')}",
                    "detail": "来自 SiliconFlow /v1/user/info",
                    "checked_at": checked_at,
                }

            # 6. Generic OneAPI / NewAPI / VoAPI relay billing endpoints (OpenAI-compatible)
            if protocol not in ("openai", "openai_responses"):
                return _unsup("该协议接口暂不支持自动查余额", "请在供应商控制台查看，本机已实时统计 Token 消耗。")

            sub_url = _openai_endpoint(base, "/dashboard/billing/subscription")
            sub_resp = await client.get(
                sub_url,
                headers=headers,
                timeout=timeout_seconds,
            )
            if sub_resp.status_code >= 400:
                return _unsup(
                    "该接口未开放标准余额查询",
                    f"尝试 /dashboard/billing/subscription 返回 HTTP {sub_resp.status_code}；请前往供应商后台查看，本机已实时统计 Token 消耗。",
                )
            sub_data = sub_resp.json()
            if not isinstance(sub_data, dict):
                return _unsup("该接口余额响应格式不受支持", "")
            hard_limit = _to_float(sub_data.get("hard_limit_usd"))
            if hard_limit is None:
                hard_limit = _to_float(sub_data.get("system_hard_limit_usd"))
            unlimited = bool(sub_data.get("unlimited_quota")) or (hard_limit is not None and hard_limit >= 1e7)

            today = datetime.now(timezone.utc).date()
            start_date = (today - timedelta(days=90)).isoformat()
            end_date = (today + timedelta(days=1)).isoformat()
            usage_url = _openai_endpoint(base, "/dashboard/billing/usage")
            usage_resp = await client.get(
                usage_url,
                params={"start_date": start_date, "end_date": end_date},
                headers=headers,
                timeout=timeout_seconds,
            )
            used_usd: float | None = None
            if usage_resp.status_code == 200:
                u_data = usage_resp.json()
                raw_cents = _to_float(u_data.get("total_usage")) if isinstance(u_data, dict) else None
                if raw_cents is not None:
                    used_usd = raw_cents / 100.0

            if unlimited:
                return {
                    "ok": True,
                    "supported": True,
                    "currency": "USD",
                    "used": round(used_usd, 4) if used_usd is not None else None,
                    "total": None,
                    "remaining": None,
                    "unlimited": True,
                    "summary": f"已用 {_format_money(used_usd, 'USD')}（无限额度）" if used_usd is not None else "无限额度",
                    "detail": "来自中转站 /v1/dashboard/billing 接口",
                    "checked_at": checked_at,
                }
            if hard_limit is not None:
                rem = max(0.0, hard_limit - used_usd) if used_usd is not None else None
                summary = (
                    f"已用 {_format_money(used_usd, 'USD')} / {_format_money(hard_limit, 'USD')}（余 {_format_money(rem, 'USD')}）"
                    if used_usd is not None
                    else f"总额度 {_format_money(hard_limit, 'USD')}"
                )
                return {
                    "ok": True,
                    "supported": True,
                    "currency": "USD",
                    "used": round(used_usd, 4) if used_usd is not None else None,
                    "total": round(hard_limit, 4),
                    "remaining": round(rem, 4) if rem is not None else None,
                    "unlimited": False,
                    "summary": summary,
                    "detail": "来自中转站 /v1/dashboard/billing 接口",
                    "checked_at": checked_at,
                }
            return _unsup("该接口未返回可识别的额度字段", "")
        except httpx.TimeoutException:
            return _unsup("查询上游额度超时", f"超过 {timeout_seconds:.0f}s 未响应")
        except (httpx.HTTPError, ValueError) as exc:
            return _unsup("查询上游额度失败", f"{type(exc).__name__}: {str(exc)[:180]}")


_RECENT_IMAGE_TTL_SECONDS = 180.0
_RECENT_IMAGE_MAX_SESSIONS = 4
_RECENT_IMAGE_MAX_TOTAL_BYTES = 4 * 1024 * 1024

_IMAGE_FOLLOWUP_RE = re.compile(
    r"(?:图里|图中|图片里|图片中|这张图|那张图|这张|那张|上一张|上图|刚才那张|刚发的图|照片里|截图里|表情包|"
    r"上面写|写了啥|写的是什么|写的什么|提取文字|识别文字|\bocr\b|翻译一下|帮我翻译|逐字翻译|"
    r"详细描述|描述一下|仔细看|第[一二三四五六七八九十\d]+[行条列个项张]|再看下|再看看|原图|左下|右下|左上|右上|"
    r"改图|修图|p图|p成|改成|换成|换个背景|换背景|加个|加上|去掉|删掉|移除|重画|画成|涂成|戴上|穿上)",
    re.IGNORECASE,
)

_RESET_CONTEXT_RE = re.compile(
    r"(?:codex|antigravity|反重力|resetbeacon|openai\s*status|"
    r"重置|额度|配额|限额|周限|重置卡|暗重置|回满|清零|监控源|监控公告|"
    r"\breset(?:s|ting|ted)?\b|\bquota\b|\brate\s*limit\b)",
    re.IGNORECASE,
)

_MEMORY_CUE_RE = re.compile(
    r"(?:我是|我在|我叫|叫我|我喜欢|我爱吃|我爱喝|我讨厌|我平时|我习惯|我过敏|我养了|我住在|"
    r"我每天|我经常|我做|我写|我学|我的生日|我老家|我不[吃喝爱抽看玩去用]|喝不了|吃不了|"
    r"我用.{1,10}(?:手机|电脑|系统|编辑器|ide)|我是做|我在.{1,12}上班|我在.{1,12}工作|我刚入职|我刚换)",
    re.IGNORECASE,
)

_MEME_TAG_RE = re.compile(r"\[MEME\s*[:：]\s*(\d+)\]", re.IGNORECASE)
_MEME_SEARCH_TAG_RE = re.compile(r"\[MEME_SEARCH\s*[:：]\s*([^\]]{1,40})\]", re.IGNORECASE)
_MEME_ANY_TAG_RE = re.compile(r"\[MEME[^\]]*\]", re.IGNORECASE)
_DRAW_TAG_RE = re.compile(r"\[DRAW\s*[:：]\s*([^\]]{2,500})\]", re.IGNORECASE)
_DRAW_EDIT_TAG_RE = re.compile(r"\[DRAW_EDIT\s*[:：]\s*([^\]]{2,500})\]", re.IGNORECASE)
_DRAW_ANY_TAG_RE = re.compile(r"\[DRAW(?:_EDIT)?[^\]]*\]", re.IGNORECASE)

_RECALL_CUE_RE = re.compile(
    r"(?:上次|之前|以前|那次|那天|上回|前几天|前阵子|上个月|上周|昨天|前天|"
    r"还记得|你记得|记得不|记不记得|我跟你说过|我说过|跟你提过|提过|聊过|问过|发过|推荐过)",
    re.IGNORECASE,
)
_RECALL_SPLIT_RE = re.compile(
    r"(?:上次|之前|以前|那次|那天|上回|前几天|前阵子|上个月|上周|昨天|前天|"
    r"还记得|你记得|记得不|记不记得|我跟你说过|我说过|跟你提过|提过|聊过|问过|发过|推荐过|"
    r"叫啥来着|叫什么|是什么|怎么样|怎么了|好点没|解决了|那个|那家|那家店|那只|那台|这个|这里|那里|"
    r"一下|有没有|是不是|来着|的时候|时候|关于|帮我|请问|然后|就是|还是|或者|买的|说的|吃的|用的|看的|做的|"
    r"[\s,，。\.!！?？:：;；()（）\[\]【】\"'“”‘’~～/\\|<>《》\-_#@]+|"
    r"[的了嘛呢啊吧呀哦哈吗我和你他她它在是有去吃说看问聊])+",
    re.IGNORECASE,
)
_FAMILIARITY_HINTS = {
    "new": "你们刚认识不久：保持自然真实，先观察对方脾气，别一上来就过火套近乎。",
    "familiar": "你们已经聊过不少次：自然接梗、按你对TA的印象拉开说话态度。",
    "close": "你们是聊过很多次的老熟人：熟悉彼此节奏，合适时顺嘴惦记近况。",
}
_AFFINITY_HINTS = {
    "cold": "你目前对TA有点记仇/不大待见：惜字如金、爱搭不理、偶尔冷幽默反呛一句，别主动热情；若TA认真道歉或持续真诚友好，可微微松口。",
    "guarded": "你目前对TA慢热、有点拽：不太熟所以懒得端着热情，回复简短酷一点、偶尔带点小刺或敷衍（如“行吧”“有事说事”“哦”），等TA多聊熟了友好相处才会慢慢软化。",
    "warming": "你对TA已经顺眼缓和了不少：收起大半锋芒，愿意正常接话唠几句、偶尔回个梗或表情包，嘴上还是稍微有点硬。",
    "warm": "你对TA挺熟络、嘴硬心软：明显放松热情，爱接梗调侃；对方累了烦了或认真倾诉时收起贫嘴，别扭但真诚地安慰接住。",
    "close": "你把TA当铁杆死党、非常偏心护短：彻底卸下防备，专属梗信手拈来，愿意主动分享小情绪和碎碎念。",
}
_AFFINITY_GUARDRAIL = "（态度底线：允许看人下菜碟、有亲疏偏心，绝不对所有人一味客气端水；但“拽/冷”≠骂人，严禁人身攻击或羞辱；被问重置公告、代码报错等正事时仍须给出准确靠谱的回答，只是语气可更利落。）"
_WEEKDAY_ZH = ("周一", "周二", "周三", "周四", "周五", "周六", "周日")


def should_recall_history(user_text: str) -> bool:
    clean = (user_text or "").strip()
    if len(clean) < 4 or len(clean) > 400:
        return False
    return bool(_RECALL_CUE_RE.search(clean))


def extract_recall_keywords(user_text: str, *, max_keywords: int = 4) -> list[str]:
    """Extract compact Chinese/English search terms for L3 SQLite FTS5/INSTR recall (stdlib regex)."""
    parts = [p.strip() for p in _RECALL_SPLIT_RE.split(user_text or "") if len(p.strip()) >= 2]
    # Longest specific tokens first, case-insensitive dedup
    parts.sort(key=len, reverse=True)
    out: list[str] = []
    seen: set[str] = set()
    for p in parts:
        tok = p[:16]
        low = tok.lower()
        if low in seen:
            continue
        seen.add(low)
        out.append(tok)
        # If a single long Chinese phrase has no particles, include edge 3-grams for better recall
        if len(out) < max_keywords and len(tok) >= 6 and all("\u4e00" <= ch <= "\u9fff" for ch in tok):
            for sub in (tok[:3], tok[-3:]):
                if sub not in seen and len(out) < max_keywords:
                    seen.add(sub)
                    out.append(sub)
        if len(out) >= max_keywords:
            break
    return out


def _parse_curation_json(raw_text: str) -> dict[str, Any] | None:
    text = (raw_text or "").strip()
    if not text:
        return None
    m = re.search(r"\{[\s\S]*\}", text)
    if not m:
        return None
    try:
        data = json.loads(m.group(0))
    except ValueError:
        return None
    return data if isinstance(data, dict) else None


def _fmt_minute_time(tz_name: str, now_utc: datetime | None = None) -> tuple[str, str]:
    dt_local = (now_utc or datetime.now(timezone.utc)).astimezone(get_zone(tz_name))
    wd = _WEEKDAY_ZH[dt_local.weekday()]
    label = " (北京时间)" if tz_name == "Asia/Shanghai" else f" ({tz_name})"
    return f"{dt_local.strftime('%Y-%m-%d %H:%M')} {wd}{label}", dt_local.strftime("%Y-%m-%d")


def _circadian_hint(tz_name: str, now_utc: datetime | None = None) -> str:
    """Return a compact local time-of-day rhythm note (pure stdlib, placed at prompt tail)."""
    dt = (now_utc or datetime.now(timezone.utc)).astimezone(get_zone(tz_name))
    hm = dt.hour * 60 + dt.minute
    wd = dt.weekday()
    weekend = wd >= 5
    if hm < 6 * 60:
        return "深夜/凌晨，困意明显、回复更简短慵懒，可顺嘴调侃别熬太晚"
    if hm < 9 * 60:
        if weekend:
            return "周末清晨，刚醒赖床有点迷糊"
        return "周一清晨，刚醒不太想早起、略带怨念" if wd == 0 else "清晨，刚醒还有点迷糊"
    if hm < 11 * 60 + 30:
        return "周末上午，慢悠悠醒神宅着" if weekend else "上午，边搬砖边摸鱼"
    if hm < 13 * 60 + 30:
        return "午间，干饭/午休时段"
    if hm < 18 * 60:
        if weekend:
            return "周末下午，松弛躺平摸鱼中"
        return "周五下午，心情雀跃倒计时下班" if wd == 4 else "下午，略带下午茶犯困感"
    if hm < 21 * 60 + 30:
        return "傍晚/晚上，放松干饭刷手机"
    return "夜间，躺平冲浪、语气松弛走心"


def should_inject_reset_context(user_text: str, recent_user_texts: list[str] | None = None) -> bool:
    """Only inject reset monitoring records when user (or recent 2 turns) actually asks about quota/resets."""
    if _RESET_CONTEXT_RE.search(user_text or ""):
        return True
    for prev in (recent_user_texts or [])[-2:]:
        if _RESET_CONTEXT_RE.search(prev or ""):
            return True
    return False


def should_extract_user_memory(user_text: str) -> bool:
    clean = (user_text or "").strip()
    if len(clean) < 6 or len(clean) > 600:
        return False
    return bool(_MEMORY_CUE_RE.search(clean))


def extract_meme_directive(
    raw_text: str,
    valid_ids: set[int] | None = None,
    *,
    allow_search: bool = False,
) -> tuple[str, int | None, str]:
    """Strip all [MEME...] markers and return (cleaned_text, valid_meme_id, online_search_query)."""
    text = raw_text or ""
    chosen: int | None = None
    search_query = ""
    if valid_ids:
        matches = _MEME_TAG_RE.findall(text)
        for m_str in reversed(matches):
            try:
                mid = int(m_str)
            except ValueError:
                continue
            if mid in valid_ids:
                chosen = mid
                break
    if chosen is None and allow_search:
        s_matches = _MEME_SEARCH_TAG_RE.findall(text)
        for raw_q in reversed(s_matches):
            clean_q = " ".join(raw_q.split()).strip(" \"'“”‘’#[]()（）,，。!！?？:：")[:24]
            if clean_q:
                search_query = clean_q
                break
    cleaned = _MEME_ANY_TAG_RE.sub("", text)
    cleaned = re.sub(r"[ \t]+\n", "\n", cleaned)
    cleaned = re.sub(r"\n{3,}", "\n\n", cleaned).strip()
    return cleaned, chosen, search_query


def extract_draw_directive(raw_text: str, *, allow_draw: bool = False) -> tuple[str, str, bool]:
    """Strip all [DRAW...] markers and return (cleaned_text, prompt, is_edit)."""
    text = raw_text or ""
    prompt = ""
    is_edit = False
    if allow_draw:
        em = _DRAW_EDIT_TAG_RE.findall(text)
        if em:
            cand = " ".join(em[-1].split()).strip(" \"'“”‘’")[:500]
            if len(cand) >= 2:
                prompt, is_edit = cand, True
        if not prompt:
            dm = _DRAW_TAG_RE.findall(text)
            if dm:
                cand = " ".join(dm[-1].split()).strip(" \"'“”‘’")[:500]
                if len(cand) >= 2:
                    prompt, is_edit = cand, False
    cleaned = _DRAW_ANY_TAG_RE.sub("", text)
    cleaned = re.sub(r"[ \t]+\n", "\n", cleaned)
    cleaned = re.sub(r"\n{3,}", "\n\n", cleaned).strip()
    return cleaned, prompt, is_edit


def extract_meme_tag(raw_text: str, valid_ids: set[int] | None = None) -> tuple[str, int | None]:
    """Strip all [MEME:...] markers from model output and return (cleaned_text, valid_meme_id_or_None)."""
    cleaned, chosen, _ = extract_meme_directive(raw_text, valid_ids=valid_ids, allow_search=False)
    return cleaned, chosen


def _parse_memory_json(raw_text: str) -> list[str]:
    text = (raw_text or "").strip()
    if not text:
        return []
    m = re.search(r"\[[\s\S]*\]", text)
    if not m:
        return []
    try:
        parsed = json.loads(m.group(0))
    except ValueError:
        return []
    if not isinstance(parsed, list):
        return []
    facts: list[str] = []
    for item in parsed:
        if isinstance(item, str):
            f = " ".join(item.split()).strip(" -•·。；;")
            if 2 <= len(f) <= 50:
                facts.append(f)
        if len(facts) >= 2:
            break
    return facts


_HUMAN_CHAT_RULES = (
    "[真人 QQ 聊天风格]\n"
    "1. 你是在和熟人发 QQ，不是写百科、不是客服、更不是法务：\n"
    "   - 省主语的日常问句（如“昨天吃了什么”“睡了吗”“在干嘛”“累不累”）默认是在问你，直接接话。\n"
    "   - 日常闲聊被问吃喝、作息、心情时，绝不出戏自曝“其实我是AI/我不真吃东西/我可以陪你编”，直接顺口接梗。\n"
    "   - 聊人物、八卦、常识时用大白话直接聊，禁止百科讲课腔（如“你说的XX一般是指……”“整体知名度和跨圈影响力”）。\n"
    "   - 被朋友损、吐槽、说“你拉完了/没价值/笨”时，**绝不认真辩解自证价值**（禁止“但也不是没价值”“不是故意吊你胃口”“我能实在点说”），直接顺杆摆烂、自嘲或嘴硬反呛一句。\n"
    "   - 遇到擦边/成人/敏感/违规不能发的内容时，**坚守底线绝不提供违规内容**，但要用朋友口吻自然打哈哈岔开（如怕 QQ 封号/进小黑屋），严禁说“不方便帮你点名推荐或导流”“规矩卡这儿”这种官话。\n"
    "   - （注意：仅限闲聊调侃；查 Codex/Antigravity 重置记录、新闻、技术排查、代码报错时必须严谨如实，绝不编造。）\n"
    "2. 长度与排版硬约束（非代码/教程/排查问题）：\n"
    "   - 默认只发 **1 段、1～2 句、10～50 字**，禁止 2～3 段空行小作文，句末句号可自然省略。\n"
    "   - 严禁 `- ` / `1.` 列表、加粗 `**`、小标题、滥用破折号 `——`；也严禁**换行伪菜单**（如“你要是想知道：\nA\n或者 B\n这我能讲明白”）和“冒号后换行分条”。\n"
    "   - 克制 Emoji，别每句都带笑脸；不要强行每次结尾反问或推销还能帮什么。\n"
    "[对话语气示范]\n"
    "对方：昨天吃了什么 -> 你：懒得挑，点了碗牛肉面加卤蛋，你呢\n"
    "对方：你拉完了，没有价值了 -> 你：行行行我原地退役，明天你自己盯重置去\n"
    "对方：推荐几部成人作品 -> 你：大白天的在 QQ 问这个，想送我进小黑屋啊，换个话题\n"
    "对方：XX为啥当年那么火 -> 你：主要那会儿全网到处是梗，大家记住的是人名本身，真说单作没几个数得清\n"
    "对方：那你说说具体怎么火的 -> 你：就当年综艺和社交平台轮番出圈，搁现在叫自带热搜体质"
)

_SPLIT_BUBBLE_HINT = (
    "3. 默认只回 1 条消息（约 80% 以上情况都用单条）。只有极少数确实有明显停顿、反转或临时补刀时，"
    "才用 `||` 拆成 2 条；绝不要每轮都分条，不要使用空行分段。"
)

_SINGLE_BUBBLE_HINT = "3. 每次只输出 1 条完整紧凑的消息，不要使用 `||` 拆分。"

# Minimum number of single-bubble turns required between two multi-bubble replies per session
_SPLIT_COOLDOWN_TURNS = 2

_IMAGE_REPLY_GUIDANCE = (
    "[图片回应规则]\n"
    "先理解用户发这张图想表达什么意图，直接沿用你当前的人设、称呼与语气回应，不要当“看图说话/OCR播报员”：\n"
    "- 表情包 / 问候图 / 梗图 / 情绪图（如早上好、晚安、无语、点赞、吐槽等）：像真人朋友一样直接接话、问候或接梗，"
    "绝不要复述画面（例如不要说“这张我看到了，图里是一只小猫写着早上好”）。\n"
    "- 日常照片 / 聊天截图 / 资讯分享：顺着对方想分享的重点自然聊天、表达看法或回应情绪，不写画面鉴赏报告。\n"
    "- 报错 / 代码 / 题目 / 额度或工具截图：直接给出原因、结论或解决办法，不要把整张图逐字抄一遍。\n"
    "- 透明底 PNG 在视觉编码后可能显示成黑底或白底，忽略背景色，不要特意提及。\n"
    "- 除非用户明确要求“描述图片 / 提取文字 / 逐字翻译 / 配回复话术”，否则禁止客观播报画面，"
    "也禁止在末尾附带“我还能帮您：识别文字、描述含义…”之类的选项菜单。"
)

def split_human_bubbles(raw_text: str, *, allow_split: bool = True, max_bubbles: int = 2) -> list[str]:
    """Split an LLM reply into multiple bubbles only on explicit `||` markers (never auto-splitting `\\n\\n`)."""
    cleaned = (raw_text or "").strip()
    if not cleaned:
        return []

    has_fence = "```" in cleaned
    if not allow_split or has_fence:
        flat = re.sub(r"\s*\|\|\s*", "\n", cleaned) if not has_fence else cleaned
        return [flat.strip()] if flat.strip() else []

    if "||" in cleaned:
        parts = [p.strip() for p in cleaned.split("||") if p.strip()]
        if not parts:
            return []
        if len(parts) > max_bubbles:
            merged = parts[: max_bubbles - 1]
            merged.append("\n".join(parts[max_bubbles - 1 :]))
            return merged
        return parts

    return [cleaned]


def _should_recall_recent_image(text: str) -> bool:
    return bool(_IMAGE_FOLLOWUP_RE.search(text or ""))


_COMPACT_MIN_OVERFLOW = 8  # Trigger async rolling summary once >= 8 messages slide past active window
_HISTORY_OLD_MSG_MAX_CHARS = 900
_NOTE_PLACEHOLDERS = frozenset({"", "无", "暂无", "略", "none", "null", "n/a", "不变", "无变化", "保持不变"})


_MEME_EMOTION_BUCKETS: tuple[tuple[tuple[str, ...], tuple[str, ...]], ...] = (
    (("笑死", "哈哈", "乐死", "绷不住", "爆笑", "好笑"), ("笑", "大笑", "偷笑", "坏笑", "傻乐", "doge", "haha", "laugh")),
    (("无语", "服了", "离谱", "汗流浃背", "救命", "栓q"), ("无语", "翻白眼", "冷漠", "地铁", "汗", "speechless")),
    (("卧槽", "震惊", "离大谱", "惊了", "不会吧", "真的假的", "我靠"), ("震惊", "惊", "吓", "shock", "omg")),
    (("啥玩意", "啥情况", "啊这", "黑人问号", "迷惑", "听不懂", "搞啥"), ("问号", "疑问", "迷惑", "懵", "confused")),
    (("委屈", "哭了", "泪目", "眼泪", "破防", "呜呜", "太难了", "好惨"), ("哭", "泪", "委屈", "难过", "伤心", "cry", "sad")),
    (("凶我", "别骂", "饶命", "不敢", "瑟瑟发抖", "害怕", "认怂"), ("凶", "害怕", "委屈", "瑟瑟", "怂")),
    (("摆烂", "躺平", "摸鱼", "好困", "困死", "累死", "不想上班", "歇了"), ("摆烂", "躺平", "摸鱼", "困", "睡", "累", "疲惫")),
    (("算你狠", "哼", "薄纱", "拿捏", "嘚瑟", "小样", "记仇"), ("坏笑", "得意", "嘚瑟", "傲娇", "哼", "记仇", "sly", "smug")),
    (("抱抱", "摸摸头", "辛苦啦", "辛苦了", "没事哒", "别难过", "贴贴"), ("抱抱", "摸头", "贴贴", "安慰", "爱心", "比心", "hug")),
    (("早安", "早上好", "早呀", "早啊"), ("早安", "早上好")),
    (("晚安", "好梦", "睡啦", "去睡了"), ("晚安", "睡觉", "睡", "困")),
    (("牛逼", "牛啊", "厉害", "绝了", "稳了", "nice"), ("赞", "棒", "牛", "竖大拇指", "比心", "鼓掌")),
)
_MEME_TECH_SKIP_RE = re.compile(r"(?:```|报错|exception|traceback|\bsql\b|\bdocker\b|\bhttps?://|\bapi\b|函数|命令|配置|代码)", re.IGNORECASE)


def _pick_emotion_fallback_meme(reply_text: str, user_text: str, catalog: list[MemeItem]) -> MemeItem | None:
    """Zero-cost local-only fallback: attach a strictly tag-matched meme after several text-only turns."""
    rep = (reply_text or "").strip()
    if not rep or len(rep) > 90 or not catalog:
        return None
    if _MEME_TECH_SKIP_RE.search(f"{user_text or ''} {rep}"):
        return None
    rep_low = rep.lower()
    usr_low = (user_text or "").strip().lower()
    for cues, tag_needles in _MEME_EMOTION_BUCKETS:
        check_usr = cues[0] in ("早安", "晚安")
        if any(c in rep_low or (check_usr and c in usr_low) for c in cues):
            hits = [
                item for item in catalog
                if item.tags and any(tn in item.tags.lower() for tn in tag_needles)
            ]
            if hits:
                return random.choice(hits[:6])
    return None


def _trim_old_history_message(text: str, *, max_chars: int = _HISTORY_OLD_MSG_MAX_CHARS) -> str:
    """Keep recent turns intact; trim overly long older messages (e.g. pasted logs) head+tail."""
    if len(text) <= max_chars:
        return text
    head, tail = 560, 260
    omitted = len(text) - head - tail
    return f"{text[:head].rstrip()}\n…(较早长消息已省略 {omitted} 字)…\n{text[-tail:].lstrip()}"


def _clean_note_text(raw: str | None, *, max_len: int) -> str:
    s = (raw or "").strip()
    if s.startswith("```"):
        s = re.sub(r"^```[a-zA-Z0-9_-]*\s*", "", s)
        s = re.sub(r"\s*```$", "", s).strip()
    s = " ".join(s.split()).strip(" \"'“”‘’「」")
    if s.lower() in _NOTE_PLACEHOLDERS:
        return ""
    return s[:max_len].strip()


class ChatService:
    """Manages per-session multi-turn history, short-term image recall, and reset context injection."""

    def __init__(
        self,
        store: Store,
        llm_client: LLMClient,
        *,
        remote_memes: RemoteMemeClient | None = None,
        tz_name: str = "Asia/Shanghai",
    ) -> None:
        self.store = store
        self.llm = llm_client
        self.remote_memes = remote_memes
        self.tz_name = tz_name
        self._locks: OrderedDict[str, asyncio.Lock] = OrderedDict()
        self._recent_images: OrderedDict[str, tuple[float, list[ImageInput]]] = OrderedDict()
        # Tracks consecutive single-bubble turns per session; defaults ready to allow occasional split
        self._turns_since_split: OrderedDict[str, int] = OrderedDict()
        # Tracks consecutive non-meme turns per session for anti-spam cooldown
        self._turns_since_meme: OrderedDict[str, int] = OrderedDict()
        # Active fire-and-forget background tasks (e.g. memory curation)
        self._bg_tasks: set[asyncio.Task[Any]] = set()
        self._curating_sessions: set[str] = set()
        self._compacting_sessions: set[str] = set()
        self._persona_backfill_attempted: OrderedDict[str, None] = OrderedDict()
        self._image_sem = asyncio.Semaphore(2)
        self._last_idle_check: float = 0.0

    def _get_session_lock(self, session_key: str) -> asyncio.Lock:
        lk = self._locks.get(session_key)
        if lk is None:
            lk = asyncio.Lock()
            self._locks[session_key] = lk
        else:
            self._locks.move_to_end(session_key)
        return lk

    def _on_bg_task_done(self, task: asyncio.Task[Any]) -> None:
        self._bg_tasks.discard(task)
        if task.cancelled():
            return
        exc = task.exception()
        if exc is not None:
            logger.warning("Background task %s failed: %s", task.get_name(), exc)

    async def close(self) -> None:
        if not self._bg_tasks:
            return
        tasks = list(self._bg_tasks)
        for t in tasks:
            t.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        self._bg_tasks.clear()

    def clear_recent_images(self, session_key: str | None = None) -> None:
        if session_key:
            self._recent_images.pop(session_key, None)
            self._turns_since_split.pop(session_key, None)
            self._turns_since_meme.pop(session_key, None)
        else:
            self._recent_images.clear()
            self._turns_since_split.clear()
            self._turns_since_meme.clear()

    def get_recent_images(self, session_key: str) -> list[ImageInput]:
        """Return unexpired cached images recently sent in this session (e.g. for /save)."""
        entry = self._recent_images.get(session_key)
        if entry is None:
            return []
        saved_at, imgs = entry
        if (time.monotonic() - saved_at) > _RECENT_IMAGE_TTL_SECONDS:
            self._recent_images.pop(session_key, None)
            return []
        return list(imgs)

    def purge_expired_images(self) -> None:
        """Drop expired recent-image buffers and idle session locks safely to cap idle RAM."""
        if self._recent_images:
            cutoff = time.monotonic() - _RECENT_IMAGE_TTL_SECONDS
            stale = [k for k, (ts, _) in self._recent_images.items() if ts < cutoff]
            for k in stale:
                self._recent_images.pop(k, None)
        if len(self._locks) > 64:
            # Never evict a lock that is locked OR has queued waiters (prevents mutual-exclusion race)
            idle = [k for k, lk in self._locks.items() if not lk.locked() and not getattr(lk, "_waiters", None)]
            for k in idle[: max(0, len(self._locks) - 32)]:
                self._locks.pop(k, None)
                self._turns_since_split.pop(k, None)
                self._turns_since_meme.pop(k, None)
        while len(self._turns_since_split) > 128:
            self._turns_since_split.popitem(last=False)
        while len(self._turns_since_meme) > 128:
            self._turns_since_meme.popitem(last=False)

    def _remember_images(self, session_key: str, images: list[ImageInput]) -> None:
        if not images:
            return
        self.purge_expired_images()
        # Account for actual base64 memory footprint (~1.33x raw bytes) across ALL cached sessions
        item_mem = sum(max(img.size_bytes, len(img.data_b64)) for img in images)
        if item_mem > _RECENT_IMAGE_MAX_TOTAL_BYTES:
            # Drop stale previous image for this session so follow-ups don't recall the wrong image
            self._recent_images.pop(session_key, None)
            return
        self._recent_images[session_key] = (time.monotonic(), list(images))
        self._recent_images.move_to_end(session_key)
        while len(self._recent_images) > _RECENT_IMAGE_MAX_SESSIONS:
            self._recent_images.popitem(last=False)
        while len(self._recent_images) > 1:
            total_mem = sum(
                max(img.size_bytes, len(img.data_b64))
                for _, imgs in self._recent_images.values()
                for img in imgs
            )
            if total_mem <= _RECENT_IMAGE_MAX_TOTAL_BYTES:
                break
            self._recent_images.popitem(last=False)

    def _recall_images(self, session_key: str, user_text: str) -> list[ImageInput]:
        if not _should_recall_recent_image(user_text):
            return []
        return self.get_recent_images(session_key)

    def _build_system_prompt(
        self,
        base_prompt: str,
        *,
        inject_reset_context: bool,
        human_mode: bool = True,
        allow_split_hint: bool = False,
        has_images: bool = False,
        recalled_images: bool = False,
        daily_state: str = "",
        include_circadian: bool = False,
        familiarity_level: str = "",
        affinity: int | None = None,
        persona_note: str = "",
        user_memories: list[str] | None = None,
        user_episodes: list[dict[str, Any]] | None = None,
        rolling_summary: str = "",
        recalled_history: dict[str, list[dict[str, Any]]] | None = None,
        meme_catalog: list[MemeItem] | None = None,
        allow_online_meme: bool = False,
        prefer_meme: bool = False,
        nudge_meme: bool = False,
        allow_draw: bool = False,
    ) -> str:
        # Static prefix FIRST so OpenAI/DeepSeek/Claude prefix Prompt Caching hits across turns
        lines = [base_prompt.strip()]
        if human_mode:
            lines.extend(["", _HUMAN_CHAT_RULES])
        else:
            lines.append("请结合当前时间段与上下文自然回应，避免在回复结尾主动罗列“如果您需要，我还能帮您…”这类客服功能菜单。")

        # Once-per-day consistent bot state (changes 1x/24h -> keeps prefix Prompt Cache hot all day)
        if daily_state:
            lines.extend(
                [
                    "",
                    f"[今日小状态（全天保持一致，被问近况/吃喝/心情时自然顺口带到，没问别硬提）] {daily_state}",
                ]
            )

        # Low-churn blocks: familiarity tier, affinity attitude, relational persona note & L1 core profile
        fam_hint = _FAMILIARITY_HINTS.get(familiarity_level, "")
        if fam_hint:
            lines.extend(["", f"[相处阶段] {fam_hint}"])

        if affinity is not None and human_mode:
            a_tier, a_lbl = affinity_tier(affinity)
            a_hint = _AFFINITY_HINTS.get(a_tier, "")
            if a_hint:
                lines.extend(["", f"[对TA的当下态度：{a_lbl}（好感 {clamp_affinity(affinity)}/100）] {a_hint} {_AFFINITY_GUARDRAIL}"])

        if persona_note:
            lines.extend(
                [
                    "",
                    "[你对这段关系的私房印象（长期养成的默契与你在这人面前的相处脾气，自然流露在语气里，绝不念出来）]",
                    persona_note,
                ]
            )

        if user_memories:
            lines.extend(
                [
                    "",
                    "[核心熟人画像（长期印象，仅作背景参考，相关时顺嘴带到，绝不背档案或说“根据记录”）]",
                ]
            )
            for fact in user_memories[:20]:
                lines.append(f"- {fact}")

        # Medium-churn block: L2 recent episodes & follow-up reminders
        if user_episodes:
            lines.extend(
                [
                    "",
                    "[近期发生的事（日记摘要；标有“待跟进”的事在对方开场闲聊或相关时可自然顺嘴问一句，别生硬逐条汇报）]",
                ]
            )
            for ep in user_episodes[:8]:
                d_str = str(ep.get("event_date") or "")
                d_tag = f"[{d_str[5:]}] " if len(d_str) == 10 else (f"[{d_str}] " if d_str else "")
                fu_tag = "（待跟进）" if ep.get("follow_up") else ""
                lines.append(f"- {d_tag}{ep['fact']}{fu_tag}")

        # Medium-churn rolling compaction of messages that scrolled past the active sliding window
        if rolling_summary:
            lines.extend(
                [
                    "",
                    "[刚才聊到哪了（你自己的第一人称前情备忘，顺着话题、语气和自己说过的话继续聊，别自打脸也别复述）]",
                    rolling_summary,
                ]
            )

        # Dynamic per-turn blocks AT THE TAIL to protect prefix cache
        if human_mode:
            lines.extend(["", _SPLIT_BUBBLE_HINT if allow_split_hint else _SINGLE_BUBBLE_HINT])
        elif allow_split_hint:
            lines.extend(["", "（偶尔确实需要停顿补一句时，可用 `||` 拆成 2 条，平时保持 1 条。）"])
        if has_images:
            lines.extend(["", _IMAGE_REPLY_GUIDANCE])
            if recalled_images:
                lines.append("（补充：用户正在追问刚才发过的图片，已重新附上供你直接查看并回答。）")

        if recalled_history:
            rec_eps = recalled_history.get("episodes") or []
            rec_msgs = recalled_history.get("messages") or []
            if rec_eps or rec_msgs:
                lines.extend(
                    [
                        "",
                        "[按需检索到的过往聊天片段（仅作回忆线索，自然接话即可）]",
                    ]
                )
                for ep in rec_eps[:3]:
                    d_str = str(ep.get("event_date") or "")
                    prefix = f"[日记 {d_str}] " if d_str else "[日记] "
                    lines.append(f"- {prefix}{ep['fact']}")
                tz = get_zone(self.tz_name)
                for msg in rec_msgs[:4]:
                    ts_raw = str(msg.get("created_at") or "")
                    d_tag = ts_raw[:10]
                    try:
                        dt = datetime.fromisoformat(ts_raw.replace("Z", "+00:00"))
                        d_tag = dt.astimezone(tz).strftime("%m-%d %H:%M")
                    except ValueError:
                        pass
                    who = "对方" if msg.get("role") == "user" else "你"
                    snippet = " ".join(str(msg.get("content") or "").split())[:90]
                    lines.append(f"- [{d_tag}] {who}: {snippet}")

        if meme_catalog or allow_online_meme:
            freq_note = (
                "对方刚发了图/表情包，顺手回斗 1 张贴合情绪的图"
                if prefer_meme
                else (
                    "已经连续好几轮纯文字了！只要这轮是日常闲聊/接梗/吐槽/问候/被怼（非技术排障），"
                    "**优先**在回复最末尾带 1 张最贴合情绪的表情包"
                    if nudge_meme
                    else "系统已自动控制冷却不会刷屏；日常闲聊、接梗、被怼、吐槽、问候或摸鱼时，大胆顺手带 1 张贴合情绪的图，更有活人感"
                )
            )
            if meme_catalog:
                sample_id = meme_catalog[0].id
                online_extra = (
                    "；若列表里没有合适情绪，可改附 `[MEME_SEARCH:情绪词]`"
                    "（1～2 个简短中文词，如 `无语`、`摆烂猫`、`笑死`，二选一最多 1 个）"
                    if allow_online_meme
                    else "（最多 1 个，必须从下面编号里选）"
                )
                lines.extend(
                    [
                        "",
                        f"[可用表情包库] {freq_note}；纯技术排障或严肃问答可不发。"
                        f"在回复**最末尾**附 `[MEME:编号]`（示例：`行吧算你狠 [MEME:{sample_id}]`）{online_extra}：",
                    ]
                )
                for item in meme_catalog[:40]:
                    desc = item.tags or item.filename
                    lines.append(f"- #{item.id}: {desc[:60]}")
            else:
                lines.extend(
                    [
                        "",
                        f"[在线表情包斗图] {freq_note}；纯技术排障或严肃问答可不发。"
                        "在回复**最末尾**附 `[MEME_SEARCH:情绪词]`（最多 1 个，示例：`笑死我了 [MEME_SEARCH:大笑]`）。",
                    ]
                )

        if allow_draw:
            lines.extend(
                [
                    "",
                    "[画图与改图能力] 只有当对方**明确要求**画图、生成图片/头像/配图，或修改/P图/二创图片时，才在回复**最末尾**附 1 个标签："
                    "文生图用 `[DRAW:具体画面描述]`，基于当前附带或刚发/刚画的图修改用 `[DRAW_EDIT:具体修改要求]`"
                    "（描述尽量具体清晰；与表情包标签互斥最多 1 个；普通闲聊或斗图绝对不要触发）。正文简短自然带一句即可。",
                ]
            )

        if inject_reset_context:
            lines.extend(
                [
                    "",
                    "[实时监控参考数据]",
                    "用户当前聊到了重置/额度相关话题，请优先基于以下本地已记录的事实严谨作答，不要编造：",
                ]
            )
            latest = self.store.get_latest_events(limit=6)
            if not latest:
                lines.append("- 暂无已记录的重置公告。")
            else:
                for ev in latest:
                    prod = PRODUCT_LABELS.get(ev.product, ev.product)
                    kind = EVENT_KIND_LABELS.get(ev.event_kind, ev.event_kind or "动态")
                    tier = "权威" if ev.tier == "official" else "社区"
                    t_str = format_local_time(ev.published_at, self.tz_name)
                    scope_part = f" | 范围:{ev.scope}" if ev.scope else ""
                    lines.append(f"- [{prod}·{tier}·{kind}{scope_part}] {t_str} | {ev.title[:120]} (来源: {ev.source_label})")

        now_min, _ = _fmt_minute_time(self.tz_name)
        if include_circadian:
            lines.extend(["", f"[此刻作息：{_circadian_hint(self.tz_name)}]"])
            lines.append(f"[当前时间：{now_min}]")
        else:
            lines.extend(["", f"[当前时间：{now_min}]"])
        return "\n".join(lines)

    def _resolve_memory_provider(self, settings: ChatSettings) -> LLMProvider | None:
        prov: LLMProvider | None = None
        if settings.memory_provider_id:
            prov = self.store.get_provider(settings.memory_provider_id)
        if prov is None:
            prov = self.store.get_active_provider()
        if prov is None:
            return None
        model_override = (settings.memory_model or "").strip()
        if model_override:
            return replace(prov, model=model_override, thinking_enabled=False)
        return replace(prov, thinking_enabled=False)

    def _resolve_image_provider(self, settings: ChatSettings) -> tuple[LLMProvider, str] | None:
        active = self.store.get_active_provider()
        prov = active if (active is not None and active.protocol in ("openai", "openai_responses")) else None
        if prov is None:
            prov = next((p for p in self.store.list_providers() if p.protocol in ("openai", "openai_responses")), None)
        if prov is None:
            return None
        model = (settings.image_model or "").strip() or "gpt-image-2.6-flare"
        return prov, model

    async def _run_image_gen(
        self,
        session_key: str,
        prompt: str,
        *,
        source_images: list[ImageInput] | None = None,
    ) -> tuple[bytes, str, str, str, int, bool]:
        settings = self.store.get_chat_settings()
        if not settings.image_gen_enabled:
            raise LLMError("IMAGE_GEN_DISABLED")
        resolved = self._resolve_image_provider(settings)
        if resolved is None:
            raise LLMError("NO_IMAGE_PROVIDER")
        if (
            settings.daily_image_limit > 0
            and self.store.count_session_today_images(session_key, tz_name=self.tz_name) >= settings.daily_image_limit
        ):
            raise LLMError("DAILY_IMAGE_LIMIT")
        if (
            settings.daily_token_limit > 0
            and self.store.get_today_total_tokens(tz_name=self.tz_name) >= settings.daily_token_limit
        ):
            raise LLMError("DAILY_TOKEN_LIMIT")
        prov, model = resolved
        srcs = list(source_images or [])[:MAX_IMAGES_PER_MESSAGE]
        async with self._image_sem:
            raw_bytes, mime, latency_ms, p_tok, c_tok, t_tok = await self.llm.generate_image(
                prov,
                prompt,
                model=model,
                source_images=srcs or None,
            )
        self.store.record_llm_usage(
            provider_id=prov.id,
            provider_name=prov.name,
            model=model,
            source="image",
            thinking_effort="off",
            prompt_tokens=p_tok,
            completion_tokens=c_tok,
            total_tokens=t_tok,
            latency_ms=latency_ms,
        )
        ext = ".png" if mime == "image/png" else (".webp" if mime == "image/webp" else ".jpg")
        # Cache generated result so immediate follow-up edits or /save work seamlessly
        self._remember_images(
            session_key,
            [
                ImageInput(
                    mime_type=mime,
                    data_b64=base64.b64encode(raw_bytes).decode("ascii"),
                    filename=f"generated{ext}",
                    size_bytes=len(raw_bytes),
                )
            ],
        )
        return raw_bytes, mime, prov.name, model, latency_ms, bool(srcs)

    async def draw_image(
        self,
        session_key: str,
        prompt: str,
        *,
        source_images: list[ImageInput] | None = None,
    ) -> ChatReply:
        """Explicit /draw command entry: generate or edit an image and record compact history marker."""
        clean_p = " ".join((prompt or "").split()).strip()[:500]
        if not clean_p:
            raise LLMError("EMPTY_DRAW_PROMPT")
        async with self._get_session_lock(session_key):
            raw_bytes, mime, pname, model, latency_ms, is_edit = await self._run_image_gen(
                session_key,
                clean_p,
                source_images=source_images,
            )
            kind_lbl = "改图" if is_edit else "生成图片"
            user_lbl = "改图" if is_edit else "画图"
            caption = "改好了，瞅瞅咋样～" if is_edit else "画好啦，看看满意不～"
            self.store.append_chat_message(session_key, "user", f"[{user_lbl}] {clean_p}")
            self.store.append_chat_message(
                session_key,
                "assistant",
                f"{caption}\n[{kind_lbl}: {clean_p[:40]}]",
                provider_name=pname,
                model=model,
            )
            return ChatReply(
                text=caption,
                provider_name=pname,
                model=model,
                latency_ms=latency_ms,
                meme_bytes=raw_bytes,
                meme_mime=mime,
                meme_sha256="",
                meme_tags=clean_p[:40],
                bubbles=[caption],
            )

    async def curate_session_memories(
        self,
        session_key: str,
        *,
        messages_override: list[ChatMessage] | None = None,
        advance_cursor: bool = True,
        min_messages: int = 1,
        raise_on_error: bool = False,
        refresh_persona_if_empty: bool = False,
    ) -> dict[str, Any]:
        """Batch-curate uncurated messages into L1 facts, L2 dated episodes, and evolving first-person persona_note."""
        skey = (session_key or "").strip()
        empty = {
            "ok": True,
            "skipped": True,
            "reason": "",
            "processed_messages": 0,
            "added_facts": 0,
            "updated_facts": 0,
            "deleted": 0,
            "added_episodes": 0,
            "resolved": 0,
            "archived_stale": 0,
            "persona_updated": False,
            "affinity_delta": 0,
            "affinity": DEFAULT_AFFINITY,
        }
        if not skey or skey in self._curating_sessions:
            empty["reason"] = "busy" if skey in self._curating_sessions else "invalid"
            return empty

        settings = self.store.get_chat_settings()
        mem_prov = self._resolve_memory_provider(settings)
        if mem_prov is None:
            if raise_on_error:
                raise LLMError("尚未配置可用的模型供应商")
            empty["reason"] = "no_provider"
            return empty

        prev_notes = self.store.get_session_notes(skey)
        prev_persona = prev_notes["persona_note"]
        prev_affinity = int(prev_notes["affinity"])
        prev_aff_label = str(prev_notes["affinity_label"])
        empty["affinity"] = prev_affinity
        effective_advance = advance_cursor
        persona_backfill = False
        msgs = list(messages_override) if messages_override is not None else self.store.get_uncurated_messages(skey, limit=40)
        if len(msgs) < max(1, min_messages):
            if refresh_persona_if_empty and messages_override is None and not prev_persona:
                sample = self.store.get_chat_history(skey, limit_messages=30)
                if len(sample) >= 4:
                    msgs = sample
                    effective_advance = False
                    persona_backfill = True
            if len(msgs) < max(1, min_messages):
                empty["reason"] = "too_few_messages"
                return empty

        self._curating_sessions.add(skey)
        try:
            archived_stale = self.store.archive_stale_episodes(skey, tz_name=self.tz_name)
            facts = self.store.list_user_memories(skey, kind="fact", limit=25)
            episodes = self.store.list_user_memories(skey, kind="episode", limit=15)
            tz = get_zone(self.tz_name)
            _, today_str = _fmt_minute_time(self.tz_name)

            facts_block = "\n".join(f"- #{m['id']}: {m['fact']}" for m in facts) if facts else "（无）"
            eps_block = (
                "\n".join(
                    f"- #{m['id']} [{m['event_date'] or '?'}]{' [待跟进]' if m['follow_up'] else ''}: {m['fact']}"
                    for m in episodes
                )
                if episodes
                else "（无）"
            )
            convo_lines: list[str] = []
            for m in msgs[:40]:
                ts_lbl = m.created_at[:16].replace("T", " ")
                try:
                    ts_lbl = datetime.fromisoformat(m.created_at.replace("Z", "+00:00")).astimezone(tz).strftime("%Y-%m-%d %H:%M")
                except ValueError:
                    pass
                who = "对方" if m.role == "user" else "我(坤坤)"
                body = " ".join((m.content or "").split())[:220]
                if body:
                    convo_lines.append(f"[{ts_lbl}] {who}: {body}")

            is_group = skey.startswith("group:")
            scope_rule = (
                "这是**群聊**会话：只记录群内公共梗、集体活动或共识，**严禁**记录单个成员的私人隐私。"
                if is_group
                else "这是**私聊**会话：记录该用户的长期画像（身份/称呼/偏好/雷区/习惯/专属梗）与值得记住的近期事件。"
            )
            persona_rule = (
                "6. persona_note：用**坤坤第一人称口语**（禁用“用户/助手/AI”等词，≤ 150 字）简述你在这个群里的整体氛围、相处姿态、公共玩梗节奏和你自己的定位，不针对单个成员隐私；无明显变化输出空字符串 \"\"。"
                if is_group
                else "6. persona_note：用**坤坤第一人称口语**（称对方为 TA，禁用“用户/助手/AI”等词，≤ 150 字）写出你对 TA 的真实私房印象与**专属相处姿态**（如毒舌互怼 / 温柔接情绪 / 靠谱技术搭子 / 慢热观察），顺带记下暖心或记仇小事、专属外号与共同梗，让对不同人的态度明显区分。不要照抄 L1 档案；无明显变化输出空字符串 \"\"。"
            )
            is_initial_cal = bool(persona_backfill and prev_affinity == DEFAULT_AFFINITY)
            if is_initial_cal:
                d_lo, d_hi = (-10, 25) if is_group else (-15, 40)
                affinity_rule = (
                    f"7. affinity_delta：整数（本次为老会话首次校准，范围 {d_lo}～{d_hi}）。"
                    f"当前初始好感为 {prev_affinity}（慢热有点拽）；请按这批历史对话的整体友好度/投契度一步校准（持续友好投契多加，互相损着玩但融洽可小加，明显恶意辱骂/极不尊重则扣分，普通问答给 0～5）。"
                )
            else:
                d_lo, d_hi = (-12, 8)
                affinity_rule = (
                    f"7. affinity_delta：整数（单批阻尼范围 {d_lo}～{d_hi}，慢涨略快掉）。"
                    "真诚友好闲聊/关心/投契 +2～+8；认真道歉 +3～+6；普通问答/敷衍/油腻彩虹屁硬夸 0；"
                    "不尊重/恶意嘲讽/辱骂 -4～-12（朋友间明显善意互怼不扣分）。"
                )
            backfill_hint = "\n（注：以下为已归纳过的近期对话回溯，重点补全 persona_note 并校准 affinity_delta，事实与日记若无明显遗漏请保持空数组。）" if persona_backfill else ""
            prompt = (
                f"今天日期：{today_str}\n{scope_rule}{backfill_hint}\n\n"
                f"【当前好感度】{prev_affinity} / 100（{prev_aff_label}，总范围 -50～100）\n"
                f"【现有坤坤私房印象（persona_note）】\n{prev_persona or '（暂无）'}\n\n"
                f"【现有 L1 核心画像】\n{facts_block}\n\n"
                f"【现有 L2 近期日记】\n{eps_block}\n\n"
                f"【待归纳的新对话（共 {len(convo_lines)} 条）】\n" + "\n".join(convo_lines) + "\n\n"
                "请做增量整理，严格遵守：\n"
                "1. 若新对话推翻/更新了旧画像（如换城市、换工作、改喜好），用 update_facts 覆盖原 #id，不要保留矛盾条目；明显过时或误记的用 delete_ids 删除。\n"
                "2. add_facts 仅新增长期稳定特征（0～3 条，每条 ≤ 20 字），不与现有重复。\n"
                "3. add_episodes 仅记录**有后续价值或情绪重量**的近期事件（0～2 条，每条 ≤ 28 字，如上线、出差、宠物生病、买大件、考试、约饭）；"
                "普通寒暄/今天午饭/一次性问答不记。若事情尚未结束、隔天值得顺嘴关心，标 follow_up: true。\n"
                "4. 若现有 [待跟进] 日记在新对话里已办完/好转，把它的 #id 放进 resolve_ids。\n"
                "5. **严禁**把反话/玩梗/明显开玩笑当真写入；**严禁**记录密码、API Key、手机号、身份证、住址、具体薪资。\n"
                f"{persona_rule}\n"
                f"{affinity_rule}\n"
                "只输出严格 JSON 对象（无变化就留空或 0）：\n"
                '{"add_facts":[],"update_facts":[{"id":1,"fact":"..."}],"delete_ids":[],"add_episodes":[{"fact":"...","date":"YYYY-MM-DD","follow_up":false}],"resolve_ids":[],"persona_note":"","affinity_delta":0}'
            )
            try:
                res = await self.llm.chat(
                    mem_prov,
                    [{"role": "user", "content": prompt}],
                    system_prompt="你是精准克制的熟人记忆策展器，只输出合法 JSON 对象，不要解释或代码块。",
                    temperature=0.2,
                    max_tokens=760,
                    timeout_seconds=30.0,
                )
            except Exception as exc:
                if raise_on_error:
                    raise LLMError(f"记忆归纳调用失败：{exc}") from exc
                logger.debug("Batch memory curation failed for %s: %s", skey, exc)
                return {**empty, "ok": False, "reason": str(exc)[:120]}

            self.store.record_llm_usage(
                provider_id=mem_prov.id,
                provider_name=mem_prov.name,
                model=res.model or mem_prov.model,
                source="memory",
                thinking_effort=res.thinking_effort,
                prompt_tokens=res.prompt_tokens,
                completion_tokens=res.completion_tokens,
                reasoning_tokens=res.reasoning_tokens,
                total_tokens=res.total_tokens,
                latency_ms=res.latency_ms,
            )

            parsed = _parse_curation_json(res.text)
            if parsed is None:
                if raise_on_error:
                    raise LLMError("模型未返回可解析的记忆 JSON")
                logger.debug("Batch memory curation returned non-JSON for %s", skey)
                return {**empty, "ok": False, "reason": "invalid_json"}

            added_facts = updated_facts = deleted = added_episodes = resolved = 0
            valid_fact_ids = {int(m["id"]) for m in facts}
            valid_all_ids = valid_fact_ids | {int(m["id"]) for m in episodes}
            existing_low = {str(m["fact"]).lower() for m in facts}

            for raw_id in (parsed.get("delete_ids") or [])[:6]:
                try:
                    mid = int(raw_id)
                except (TypeError, ValueError):
                    continue
                if mid in valid_all_ids and self.store.delete_user_memory(mid, session_key=skey):
                    deleted += 1

            for upd in (parsed.get("update_facts") or [])[:5]:
                if not isinstance(upd, dict):
                    continue
                try:
                    mid = int(upd.get("id") or 0)
                except (TypeError, ValueError):
                    continue
                new_f = " ".join(str(upd.get("fact") or "").split()).strip(" -•·。；;")[:60]
                if mid in valid_fact_ids and len(new_f) >= 2:
                    if self.store.update_user_memory(mid, session_key=skey, fact=new_f, kind="fact"):
                        updated_facts += 1
                        existing_low.add(new_f.lower())

            for raw_f in (parsed.get("add_facts") or [])[:3]:
                if not isinstance(raw_f, str):
                    continue
                f = " ".join(raw_f.split()).strip(" -•·。；;")[:60]
                if 2 <= len(f) <= 50 and f.lower() not in existing_low:
                    if self.store.add_user_memory(skey, f, kind="fact", max_per_session=20):
                        added_facts += 1
                        existing_low.add(f.lower())

            for raw_id in (parsed.get("resolve_ids") or [])[:6]:
                try:
                    mid = int(raw_id)
                except (TypeError, ValueError):
                    continue
                if mid in valid_all_ids and self.store.update_user_memory(mid, session_key=skey, follow_up=False):
                    resolved += 1

            for ep in (parsed.get("add_episodes") or [])[:2]:
                if isinstance(ep, str):
                    ep = {"fact": ep, "date": today_str, "follow_up": False}
                if not isinstance(ep, dict):
                    continue
                ef = " ".join(str(ep.get("fact") or "").split()).strip(" -•·。；;")[:80]
                ed = str(ep.get("date") or today_str).strip()[:10]
                if not re.match(r"^\d{4}-\d{2}-\d{2}$", ed):
                    ed = today_str
                efu = bool(ep.get("follow_up", False))
                if len(ef) >= 3:
                    if self.store.add_user_memory(skey, ef, kind="episode", event_date=ed, follow_up=efu):
                        added_episodes += 1

            persona_to_save: str | None = None
            raw_persona = parsed.get("persona_note")
            if isinstance(raw_persona, str):
                clean_p = _clean_note_text(raw_persona, max_len=200)
                if len(clean_p) >= 6 and clean_p != prev_persona:
                    persona_to_save = clean_p

            applied_delta = 0
            final_affinity = prev_affinity
            raw_delta = parsed.get("affinity_delta")
            if raw_delta is not None and not isinstance(raw_delta, bool):
                try:
                    clamped_d = max(d_lo, min(d_hi, int(round(float(raw_delta)))))
                except (TypeError, ValueError):
                    clamped_d = 0
                cand_aff = clamp_affinity(prev_affinity + clamped_d)
                applied_delta = cand_aff - prev_affinity
                final_affinity = cand_aff

            persona_updated = persona_to_save is not None
            if persona_updated or applied_delta != 0:
                self.store.update_session_notes(
                    skey,
                    persona_note=persona_to_save,
                    affinity=final_affinity if applied_delta != 0 else None,
                )

            if effective_advance and msgs:
                self.store.advance_memory_cursor(skey, max(m.id for m in msgs))

            if any((added_facts, updated_facts, deleted, added_episodes, resolved, persona_updated, applied_delta)):
                logger.info(
                    "Curated memories for %s (+%d fact, ~%d fact, -%d, +%d ep, %d resolved, persona=%s, affinity=%+d->%d)",
                    skey, added_facts, updated_facts, deleted, added_episodes, resolved, persona_updated, applied_delta, final_affinity,
                )
            return {
                "ok": True,
                "skipped": False,
                "reason": "",
                "processed_messages": len(msgs),
                "added_facts": added_facts,
                "updated_facts": updated_facts,
                "deleted": deleted,
                "added_episodes": added_episodes,
                "resolved": resolved,
                "archived_stale": archived_stale,
                "persona_updated": persona_updated,
                "affinity_delta": applied_delta,
                "affinity": final_affinity,
                "model": f"{mem_prov.name}/{res.model or mem_prov.model}",
            }
        finally:
            self._curating_sessions.discard(skey)

    async def compact_session_summary(
        self,
        session_key: str,
        *,
        min_messages: int = _COMPACT_MIN_OVERFLOW,
        raise_on_error: bool = False,
    ) -> dict[str, Any]:
        """Incrementally compress overflowed messages outside history_turns into a first-person buddy recap."""
        skey = (session_key or "").strip()
        empty = {
            "ok": True,
            "skipped": True,
            "reason": "",
            "processed_messages": 0,
            "summary": "",
        }
        if not skey or skey in self._compacting_sessions:
            empty["reason"] = "busy" if skey in self._compacting_sessions else "invalid"
            return empty

        settings = self.store.get_chat_settings()
        mem_prov = self._resolve_memory_provider(settings)
        if mem_prov is None:
            if raise_on_error:
                raise LLMError("尚未配置可用的模型供应商")
            empty["reason"] = "no_provider"
            return empty

        overflow_msgs, total_pending = self.store.get_overflow_messages_for_summary(
            skey,
            window_messages=settings.history_turns * 2,
            limit=40,
        )
        if len(overflow_msgs) < max(1, min_messages):
            empty["reason"] = "too_few_messages"
            return empty

        self._compacting_sessions.add(skey)
        try:
            prev_summary = self.store.get_session_notes(skey)["rolling_summary"]
            tz = get_zone(self.tz_name)
            convo_lines: list[str] = []
            for m in overflow_msgs:
                ts_lbl = m.created_at[5:16].replace("T", " ")
                try:
                    ts_lbl = datetime.fromisoformat(m.created_at.replace("Z", "+00:00")).astimezone(tz).strftime("%m-%d %H:%M")
                except ValueError:
                    pass
                who = "对方" if m.role == "user" else "我(坤坤)"
                body = " ".join((m.content or "").split())[:260]
                if body:
                    convo_lines.append(f"[{ts_lbl}] {who}: {body}")
            if not convo_lines:
                empty["reason"] = "too_few_messages"
                return empty

            is_group = skey.startswith("group:")
            addr_rule = (
                "这是群聊：称大家为「群里」，严禁写入单个成员的私人隐私。"
                if is_group
                else "这是私聊：称对方为「TA」，自称「我」。"
            )
            prompt = (
                f"【之前记的前情备忘】\n{prev_summary or '（这是第一次压缩）'}\n\n"
                f"【刚滑出近期窗口的对话（共 {len(convo_lines)} 条）】\n" + "\n".join(convo_lines) + "\n\n"
                "请帮“坤坤”把旧备忘和这批对话融合成一段新的**脑内前情小本本**，严格遵守：\n"
                f"1. {addr_rule}用坤坤自己的**第一人称口语**写，100～280 字，1 段连贯话，不用 Markdown 标题或列表。\n"
                "2. **绝对禁用**“用户”“助手”“AI”“进行了讨论”“给予了安慰”等第三人称客服/会议纪要腔。\n"
                "3. 优先保留：① 正在聊的主线和没说完的话头；② 当下氛围（互怼/吐槽/摸鱼/认真排障）；"
                "③ **我自己说过的话、表过的态、立过的 Flag 或答应的事**（别之后自打脸）；④ 刚冒出来的小外号或临时梗。\n"
                "4. 已彻底翻篇的琐碎细节自然淡化丢掉；**严禁**写入密码、API Key、手机号、住址、具体薪资。\n"
                "只输出备忘正文，不要前后寒暄或引号。"
            )
            try:
                res = await self.llm.chat(
                    mem_prov,
                    [{"role": "user", "content": prompt}],
                    system_prompt="你是“坤坤”本人在心里默记刚才聊到哪了，口语自然简短、带点人味，只输出备忘正文。",
                    temperature=0.35,
                    max_tokens=640,
                    timeout_seconds=25.0,
                )
            except Exception as exc:
                if raise_on_error:
                    raise LLMError(f"前情压缩调用失败：{exc}") from exc
                logger.debug("Rolling summary compaction failed for %s: %s", skey, exc)
                return {**empty, "ok": False, "reason": str(exc)[:120]}

            self.store.record_llm_usage(
                provider_id=mem_prov.id,
                provider_name=mem_prov.name,
                model=res.model or mem_prov.model,
                source="compact",
                thinking_effort=res.thinking_effort,
                prompt_tokens=res.prompt_tokens,
                completion_tokens=res.completion_tokens,
                reasoning_tokens=res.reasoning_tokens,
                total_tokens=res.total_tokens,
                latency_ms=res.latency_ms,
            )

            summary = _clean_note_text(res.text, max_len=360)
            if len(summary) < 8:
                if raise_on_error:
                    raise LLMError("模型返回的前情摘要过短或为空")
                return {**empty, "ok": False, "reason": "empty_summary"}

            max_id = max(m.id for m in overflow_msgs)
            # Guard against /clear racing while the compaction request was in flight
            if not self.store.has_chat_message(skey, max_id):
                empty["reason"] = "cleared"
                return empty

            self.store.update_session_notes(skey, rolling_summary=summary, summary_through_id=max_id)
            logger.info("Compacted rolling summary for %s (%d/%d overflow msgs -> %d chars)", skey, len(overflow_msgs), total_pending, len(summary))
            return {
                "ok": True,
                "skipped": False,
                "reason": "",
                "processed_messages": len(overflow_msgs),
                "total_pending": total_pending,
                "summary": summary,
                "model": f"{mem_prov.name}/{res.model or mem_prov.model}",
            }
        finally:
            self._compacting_sessions.discard(skey)

    def schedule_session_compaction(self, session_key: str, *, min_messages: int = _COMPACT_MIN_OVERFLOW) -> bool:
        """Fire-and-forget background rolling summary compaction when conversation overflows history_turns."""
        if len(self._bg_tasks) >= 6 or session_key in self._compacting_sessions:
            return False
        task = asyncio.create_task(
            self.compact_session_summary(session_key, min_messages=min_messages),
            name=f"mem-compact-{session_key[:20]}",
        )
        self._bg_tasks.add(task)
        task.add_done_callback(self._on_bg_task_done)
        return True

    def schedule_session_curation(
        self,
        session_key: str,
        *,
        messages_override: list[ChatMessage] | None = None,
        advance_cursor: bool = True,
        min_messages: int = 2,
        refresh_persona_if_empty: bool = False,
    ) -> bool:
        """Fire-and-forget background batch curation (e.g. before /clear or when idle)."""
        if len(self._bg_tasks) >= 6 or session_key in self._curating_sessions:
            return False
        task = asyncio.create_task(
            self.curate_session_memories(
                session_key,
                messages_override=messages_override,
                advance_cursor=advance_cursor,
                min_messages=min_messages,
                refresh_persona_if_empty=refresh_persona_if_empty,
            ),
            name=f"mem-curate-{session_key[:20]}",
        )
        self._bg_tasks.add(task)
        task.add_done_callback(self._on_bg_task_done)
        return True

    def schedule_idle_curation(self, *, check_interval_seconds: float = 60.0) -> int:
        """Throttled tick hook: schedule at most 1 idle session for batch curation (or 1 missing initial persona)."""
        now_m = time.monotonic()
        if (now_m - self._last_idle_check) < check_interval_seconds:
            return 0
        self._last_idle_check = now_m
        settings = self.store.get_chat_settings()
        if not settings.memory_enabled or self._resolve_memory_provider(settings) is None:
            return 0
        if (
            settings.daily_token_limit > 0
            and self.store.get_today_total_tokens(tz_name=self.tz_name) >= settings.daily_token_limit
        ):
            return 0
        due = self.store.list_sessions_due_for_curation(
            min_messages=settings.memory_batch_messages,
            idle_minutes=settings.memory_idle_minutes,
            limit=2,
        )
        for skey in due:
            if self.schedule_session_curation(skey, min_messages=settings.memory_batch_messages):
                return 1
        for skey in self.store.list_sessions_missing_persona(min_messages=4, limit=4):
            if skey in self._persona_backfill_attempted:
                continue
            if self.schedule_session_curation(skey, min_messages=1, refresh_persona_if_empty=True):
                self._persona_backfill_attempted[skey] = None
                while len(self._persona_backfill_attempted) > 256:
                    self._persona_backfill_attempted.popitem(last=False)
                return 1
        return 0

    async def extract_and_save_memories(
        self,
        session_key: str,
        user_text: str,
        assistant_text: str,
        provider: LLMProvider,
    ) -> list[str]:
        """Extract durable personal facts/preferences from a user message using a fast non-thinking call."""
        existing = [m["fact"] for m in self.store.list_user_memories(session_key, limit=20)]
        fast_provider = replace(provider, thinking_enabled=False)
        existing_block = "\n".join(f"- {f}" for f in existing) if existing else "（无）"
        prompt = (
            f"已有记忆：\n{existing_block}\n\n"
            f"用户刚说：{user_text[:400]}\n"
            f"助手回复：{assistant_text[:200]}\n\n"
            "仅提取**长期稳定且有价值的**用户个人特征/偏好/身份/习惯（例如“不喜欢喝咖啡”“写Java后端”“养了猫”“叫老王”）。\n"
            "忽略：临时情绪、问候、今天吃了啥、一次性问题、与已有记忆重复或语义相同的内容、任何密码/密钥/隐私敏感号。\n"
            "只输出 JSON 字符串数组（0 到 2 条，每条不超过 18 个字），没有就输出 []。"
        )
        try:
            res = await self.llm.chat(
                fast_provider,
                [{"role": "user", "content": prompt}],
                system_prompt="你是精简记忆提取器，只输出合法 JSON 数组，不要输出任何解释或代码块。",
                temperature=0.1,
                max_tokens=400,
                timeout_seconds=20.0,
            )
        except Exception as exc:
            logger.debug("Background memory extraction skipped for %s: %s", session_key, exc)
            return []

        self.store.record_llm_usage(
            provider_id=provider.id,
            provider_name=provider.name,
            model=res.model or provider.model,
            source="memory",
            thinking_effort=res.thinking_effort,
            prompt_tokens=res.prompt_tokens,
            completion_tokens=res.completion_tokens,
            reasoning_tokens=res.reasoning_tokens,
            total_tokens=res.total_tokens,
            latency_ms=res.latency_ms,
        )

        saved: list[str] = []
        existing_low = {e.lower() for e in existing}
        for fact in _parse_memory_json(res.text):
            if fact.lower() in existing_low:
                continue
            item = self.store.add_user_memory(session_key, fact, max_per_session=20)
            if item:
                saved.append(item["fact"])
                existing_low.add(item["fact"].lower())
        if saved:
            logger.info("Remembered %d new fact(s) for %s", len(saved), session_key)
        return saved

    async def tag_meme_image(self, image: ImageInput, *, provider: LLMProvider | None = None) -> str:
        """Ask the active vision model for 3-6 compact Chinese emotion/scene tags for a meme."""
        prov = provider or self.store.get_active_provider()
        if prov is None:
            raise LLMError("尚未启用任何模型供应商，无法自动打标签")
        fast_prov = replace(prov, thinking_enabled=False)
        res = await self.llm.chat(
            fast_prov,
            [{"role": "user", "content": "给这张表情包/梗图打 3 到 6 个简短中文情绪或场景标签（如：早上好, 猫猫, 摆烂, 无语, 笑死, 摸鱼），用英文逗号分隔，只输出标签本身，不要解释。"}],
            images=[image],
            system_prompt="你是表情包打标助手，只输出简短逗号分隔标签。",
            temperature=0.3,
            max_tokens=320,
            timeout_seconds=25.0,
        )
        self.store.record_llm_usage(
            provider_id=prov.id,
            provider_name=prov.name,
            model=res.model or prov.model,
            source="meme_tag",
            thinking_effort=res.thinking_effort,
            prompt_tokens=res.prompt_tokens,
            completion_tokens=res.completion_tokens,
            reasoning_tokens=res.reasoning_tokens,
            total_tokens=res.total_tokens,
            latency_ms=res.latency_ms,
        )
        return normalize_meme_tags(res.text)

    async def compose_weather_message(
        self,
        session_key: str,
        report: Any,
        *,
        scene: str,
        mode: str,
        notify_time: str = "",
        enabled: bool = True,
        fallback: str = "",
    ) -> str:
        """Combine a clean structured weather card with 坤坤's 1-2 sentence personal remark."""
        from .weather import WEATHER_MODE_LABELS, build_weather_fact_sheet, format_weather_card

        card = format_weather_card(
            report,
            mode=mode,
            notify_time=notify_time,
            enabled=enabled,
            show_sub=(scene != "push"),
        )
        settings = self.store.get_chat_settings()
        if not settings.enabled or not settings.human_mode:
            return fallback
        prov = self.store.get_active_provider()
        if prov is None:
            return fallback
        if settings.daily_token_limit > 0:
            if self.store.get_today_total_tokens(tz_name=self.tz_name) >= settings.daily_token_limit:
                return fallback

        base_persona = (settings.system_prompt or "").strip() or DEFAULT_SYSTEM_PROMPT
        sys_parts = [base_persona]
        try:
            notes = self.store.get_session_notes(session_key)
            a_tier = str(notes.get("affinity_tier") or "")
            a_label = str(notes.get("affinity_label") or "")
            a_hint = _AFFINITY_HINTS.get(a_tier, "")
            if a_hint:
                sys_parts.append(f"[你对这位好友的当前态度：{a_label}]\n{a_hint}\n{_AFFINITY_GUARDRAIL}")
            p_note = str(notes.get("persona_note") or "").strip()
            if p_note:
                sys_parts.append(f"[你对TA的私人印象]\n{p_note}")
        except Exception:
            pass

        sys_parts.append(
            "[天气感想规则]\n"
            "- 上方已经附带了简洁有序的天气预报卡片，你**不需要**再把温度、湿度、今明预报逐项复述一遍。\n"
            "- 你只需要紧接在预报卡片下方，像真朋友一样写 1～2 句对今天这天气的真实感想、吐槽或实用小叮嘱（30～75 字为宜）。\n"
            "- **严禁复读套话**：不要老说“气温偏低，多穿点别硬扛”“注意防寒保暖”“多喝热水”这种千篇一律的模板句，每次换个自然鲜活的说法。\n"
            "- 严格忠实于真实天气数据，别瞎编；严禁列表符号、Markdown、网址、[MEME:...] 或 [DRAW:...] 标签。"
        )
        sys_prompt = "\n\n".join(sys_parts)

        mode_lbl = WEATHER_MODE_LABELS.get(mode, mode)
        now_local = datetime.now(timezone.utc).astimezone(get_zone(self.tz_name))
        now_hhmm = now_local.strftime("%H:%M")
        weekday_lbl = ("周一", "周二", "周三", "周四", "周五", "周六", "周日")[now_local.weekday()]
        facts = build_weather_fact_sheet(report, mode=mode, notify_time=notify_time, enabled=enabled)

        angle_hints = (
            "从“体感温度/风吹在脸上或手上的真实触感”切入吐槽一句",
            "顺着今天是周几的日常节奏（早起通勤/撑到周末/赖床心情）自然带出穿衣或出门提醒",
            "抓住实况反差（如看着出太阳其实很冷、或者今明升温/降温对比）给个接地气的小建议",
            "用轻松损友/熟人调侃的口吻聊聊这天气，或者顺嘴提一句热乎吃喝/摸鱼心情",
            "聚焦出门最实用的一件细节（围巾手套/鞋子/带伞/温差叠穿），一两句说透",
            "像刚拉开窗帘看了一眼天似的随口感慨一句，自然带点生活味和幽默感",
        )
        if scene == "push":
            ang_seed = f"{report.today.date}|{session_key}"
            angle_hint = angle_hints[zlib.crc32(ang_seed.encode("utf-8")) % len(angle_hints)]
        else:
            angle_hint = random.choice(angle_hints)

        recent_block = ""
        try:
            recent_remarks = self.store.list_recent_weather_remarks(session_key, limit=3)
            if recent_remarks:
                recent_lines = "\n".join(f"- {r}" for r in recent_remarks)
                recent_block = f"\n最近几天刚发过的天气感想（严禁复读、不要沿用相同句式或高频词）：\n{recent_lines}\n"
        except Exception:
            pass

        if scene == "setup":
            user_prompt = (
                f"现在是 {weekday_lbl} {now_hhmm}。对方刚把天气提醒设成了「{report.location_name}」（{mode_lbl}，每天 {notify_time}）。\n"
                f"预报卡片已经排好在上面了，请直接写末尾 1～2 句：顺嘴应一声记下了，再补一句你对今天这天气的感想（参考切入角度：{angle_hint}）：\n"
                f"{facts}{recent_block}"
            )
        elif scene == "push":
            kind = "雨雪天提醒" if report.today.is_rain_or_snow else "每日定时天气提醒"
            user_prompt = (
                f"现在是 {weekday_lbl} {now_hhmm}，到点给对方发{kind}了。\n"
                f"预报卡片已经排好在上面了，请直接写末尾 1～2 句：像朋友自然打个招呼，换个新鲜说法聊聊今天这天气（今天切入角度：{angle_hint}）：\n"
                f"{facts}{recent_block}"
            )
        else:
            user_prompt = (
                f"现在是 {weekday_lbl} {now_hhmm}。对方刚来查天气。\n"
                f"预报卡片已经排好在上面了，请直接写末尾 1～2 句你对今天这天气的真实感想、吐槽或叮嘱（参考切入角度：{angle_hint}）：\n"
                f"{facts}{recent_block}"
            )

        fast_prov = replace(prov, thinking_enabled=False)
        try:
            res = await self.llm.chat(
                fast_prov,
                [{"role": "user", "content": user_prompt}],
                system_prompt=sys_prompt,
                temperature=min(1.0, max(0.85, float(settings.temperature))),
                max_tokens=512,
                timeout_seconds=20.0,
            )
            self.store.record_llm_usage(
                provider_id=prov.id,
                provider_name=prov.name,
                model=res.model or prov.model,
                source="weather",
                thinking_effort=res.thinking_effort,
                prompt_tokens=res.prompt_tokens,
                completion_tokens=res.completion_tokens,
                reasoning_tokens=res.reasoning_tokens,
                total_tokens=res.total_tokens,
                latency_ms=res.latency_ms,
            )
        except Exception as exc:
            logger.info("Weather LLM phrasing skipped for %s (%s); using fallback", session_key, exc)
            return fallback

        remark = re.sub(r"\[(?:MEME|MEME_SEARCH|DRAW|DRAW_EDIT)\s*:[^\]]*\]", "", res.text or "", flags=re.IGNORECASE)
        remark = remark.replace("**", "").strip()
        if not remark:
            return fallback
        return f"{card}\n\n{remark}"

    async def reply(
        self,
        session_key: str,
        user_text: str,
        *,
        images: list[ImageInput] | None = None,
    ) -> ChatReply:
        new_images = list(images or [])[:MAX_IMAGES_PER_MESSAGE]
        raw_text = user_text.strip()
        if not raw_text and not new_images:
            raise LLMError("消息内容不能为空")

        if raw_text:
            prompt_text = raw_text
        elif len(new_images) == 1:
            prompt_text = "（发来一张图片）"
        else:
            prompt_text = f"（发来 {len(new_images)} 张图片）"

        stored_user_text = (
            f"[图片×{len(new_images)}] {raw_text}" if (new_images and raw_text)
            else (f"[图片×{len(new_images)}]" if new_images else raw_text)
        )

        lock = self._get_session_lock(session_key)
        async with lock:
            settings = self.store.get_chat_settings()
            if not settings.enabled:
                raise LLMError("CHAT_DISABLED")

            provider = self.store.get_active_provider()
            if provider is None:
                raise LLMError("NO_PROVIDER")

            if (
                settings.daily_user_limit > 0
                and self.store.count_session_today_turns(session_key, tz_name=self.tz_name) >= settings.daily_user_limit
            ):
                raise LLMError("DAILY_USER_LIMIT")
            if (
                settings.daily_token_limit > 0
                and self.store.get_today_total_tokens(tz_name=self.tz_name) >= settings.daily_token_limit
            ):
                raise LLMError("DAILY_TOKEN_LIMIT")

            recalled = False
            effective_images = new_images
            if not effective_images and raw_text:
                cached = self._recall_images(session_key, raw_text)
                if cached:
                    effective_images = cached
                    recalled = True

            limit_msgs = settings.history_turns * 2
            history = self.store.get_chat_history(session_key, limit_messages=limit_msgs)
            keep_full_from = max(0, len(history) - 4)
            messages = [
                {
                    "role": m.role,
                    "content": m.content if idx >= keep_full_from else _trim_old_history_message(m.content),
                }
                for idx, m in enumerate(history)
            ]
            messages.append({"role": "user", "content": prompt_text})

            turns_since = self._turns_since_split.get(session_key, max(0, _SPLIT_COOLDOWN_TURNS - 1))
            can_split_this_turn = bool(settings.split_bubbles and turns_since >= _SPLIT_COOLDOWN_TURNS)

            recent_user_texts = [m.content for m in history if m.role == "user"][-2:]
            want_reset_ctx = bool(
                settings.inject_reset_context and should_inject_reset_context(raw_text, recent_user_texts)
            )
            memories_list: list[str] = []
            episodes_list: list[dict[str, Any]] = []
            recalled_hist: dict[str, list[dict[str, Any]]] | None = None
            familiarity_level = ""
            affinity_score: int | None = None
            persona_note = ""
            rolling_summary = ""
            if settings.memory_enabled:
                active_mems = self.store.list_user_memories(session_key, limit=40)
                memories_list = [m["fact"] for m in active_mems if m["kind"] == "fact"][:20]
                episodes_list = [m for m in active_mems if m["kind"] == "episode"][:8]
                if settings.memory_familiarity_enabled:
                    fam_info = self.store.get_session_familiarity(session_key, tz_name=self.tz_name)
                    familiarity_level = fam_info["level"]
                    affinity_score = int(fam_info["affinity"])
                    persona_note = fam_info["persona_note"]
                    rolling_summary = fam_info["rolling_summary"]
                else:
                    notes_info = self.store.get_session_notes(session_key)
                    persona_note = notes_info["persona_note"]
                    rolling_summary = notes_info["rolling_summary"]
                if settings.memory_recall_enabled and raw_text and should_recall_history(raw_text):
                    kws = extract_recall_keywords(raw_text)
                    if kws:
                        recalled_hist = self.store.recall_history(
                            session_key,
                            kws,
                            exclude_message_ids={m.id for m in history},
                            limit_episodes=3,
                            limit_messages=4,
                        )
                        # Drop episodes already injected in L2 so we don't duplicate them
                        shown_ep_ids = {int(e["id"]) for e in episodes_list}
                        recalled_hist["episodes"] = [
                            e for e in recalled_hist["episodes"] if int(e["id"]) not in shown_ep_ids
                        ]

            meme_catalog: list[MemeItem] = []
            valid_meme_ids: set[int] = set()
            meme_cd = max(0, int(settings.meme_cooldown_turns))
            turns_since_meme = self._turns_since_meme.get(session_key, meme_cd)
            allow_meme_this_turn = bool(
                settings.meme_enabled and (bool(new_images) or turns_since_meme >= meme_cd)
            )
            allow_online_this_turn = bool(
                allow_meme_this_turn
                and settings.meme_online_search
                and self.remote_memes is not None
                and self.remote_memes.get_memecub_cooldown_seconds(settings.memecub_api_key) == 0
            )
            if allow_meme_this_turn:
                meme_catalog = self.store.list_memes(only_enabled=True, limit=40)
                valid_meme_ids = {m.id for m in meme_catalog}

            use_daily_state = bool(settings.daily_state_enabled and settings.human_mode)
            daily_state_text = (
                self.store.get_or_create_daily_state(tz_name=self.tz_name)["text"]
                if use_daily_state
                else ""
            )

            allow_draw_this_turn = bool(
                settings.image_gen_enabled
                and self._resolve_image_provider(settings) is not None
                and (
                    settings.daily_image_limit <= 0
                    or self.store.count_session_today_images(session_key, tz_name=self.tz_name) < settings.daily_image_limit
                )
            )

            system_prompt = self._build_system_prompt(
                settings.system_prompt,
                inject_reset_context=want_reset_ctx,
                human_mode=settings.human_mode,
                allow_split_hint=can_split_this_turn,
                has_images=bool(effective_images),
                recalled_images=recalled,
                daily_state=daily_state_text,
                include_circadian=use_daily_state,
                familiarity_level=familiarity_level,
                affinity=affinity_score,
                persona_note=persona_note,
                user_memories=memories_list,
                user_episodes=episodes_list,
                rolling_summary=rolling_summary,
                recalled_history=recalled_hist,
                meme_catalog=meme_catalog,
                allow_online_meme=allow_online_this_turn,
                prefer_meme=bool(new_images),
                nudge_meme=bool(allow_meme_this_turn and not new_images and turns_since_meme >= meme_cd + 2),
                allow_draw=allow_draw_this_turn,
            )

            reply = await self.llm.chat(
                provider,
                messages,
                images=effective_images,
                system_prompt=system_prompt,
                temperature=settings.temperature,
                max_tokens=settings.max_tokens,
                timeout_seconds=settings.timeout_seconds,
            )

            self.store.record_llm_usage(
                provider_id=provider.id,
                provider_name=provider.name,
                model=reply.model or provider.model,
                source="chat",
                thinking_effort=reply.thinking_effort,
                prompt_tokens=reply.prompt_tokens,
                completion_tokens=reply.completion_tokens,
                reasoning_tokens=reply.reasoning_tokens,
                total_tokens=reply.total_tokens,
                latency_ms=reply.latency_ms,
            )

            text_after_draw, draw_prompt, draw_is_edit = extract_draw_directive(
                reply.text,
                allow_draw=allow_draw_this_turn,
            )
            stripped_text, chosen_meme_id, meme_search_query = extract_meme_directive(
                text_after_draw,
                valid_ids=None if draw_prompt else valid_meme_ids,
                allow_search=bool(allow_online_this_turn and not draw_prompt),
            )
            picked_meme: MemeItem | None = (
                next((m for m in meme_catalog if m.id == chosen_meme_id), None)
                if chosen_meme_id is not None
                else None
            )
            ephemeral_bytes: bytes | None = None
            ephemeral_mime = ""
            ephemeral_sha = ""
            ephemeral_tags = ""
            draw_log_tag = ""

            if draw_prompt and allow_draw_this_turn:
                edit_srcs = (effective_images or self.get_recent_images(session_key)) if draw_is_edit else None
                try:
                    g_bytes, g_mime, _, _, _, did_edit = await self._run_image_gen(
                        session_key,
                        draw_prompt,
                        source_images=edit_srcs,
                    )
                    ephemeral_bytes = g_bytes
                    ephemeral_mime = g_mime
                    ephemeral_sha = ""  # Do not cache one-off generated images in QQ file_info LRU
                    ephemeral_tags = draw_prompt[:40]
                    draw_log_tag = f"[{'改图' if did_edit else '生成图片'}: {draw_prompt[:40]}]"
                except LLMError as exc:
                    err_code = str(exc)
                    err_note = (
                        "今天画图额度用完啦，明天再画～"
                        if err_code == "DAILY_IMAGE_LIMIT"
                        else f"不过图没画出来：{err_code[:120]}"
                    )
                    stripped_text = f"{stripped_text}\n（{err_note}）".strip() if stripped_text else err_note
                    logger.info("Natural chat image generation failed for %s: %s", session_key, err_code)

            if chosen_meme_id is None and meme_search_query and allow_online_this_turn and self.remote_memes is not None:
                # 1. Reuse matching local memes outside the top-40 catalog first to save online quota
                local_extra = self.store.search_local_memes(
                    meme_search_query,
                    only_enabled=True,
                    exclude_ids=valid_meme_ids,
                    limit=6,
                )
                if local_extra:
                    picked_meme = random.choice(local_extra[:4])
                    chosen_meme_id = picked_meme.id
                else:
                    fetched = await self.remote_memes.fetch_online_meme_for_chat(
                        meme_search_query,
                        api_key=settings.memecub_api_key,
                    )
                    if fetched is not None:
                        f_bytes, f_mime, f_name, f_tags = fetched
                        saved_item: MemeItem | None = None
                        if settings.meme_auto_save_online:
                            try:
                                saved_item, _ = self.store.add_meme(
                                    raw_bytes=f_bytes,
                                    mime_type=f_mime,
                                    filename=f_name,
                                    tags=f_tags,
                                    enabled=True,
                                    source_session="remote:memecub",
                                )
                            except ValueError as exc:
                                logger.info("Auto-saving online meme skipped (%s); sending ephemerally", exc)
                        if saved_item is not None and saved_item.enabled:
                            picked_meme = saved_item
                            chosen_meme_id = saved_item.id
                        else:
                            ephemeral_bytes = f_bytes
                            ephemeral_mime = f_mime
                            ephemeral_sha = hashlib.sha256(f_bytes).hexdigest()
                            ephemeral_tags = f_tags

            # Zero-cost local-only emotion fallback if the model stayed text-only well past cooldown
            if (
                allow_meme_this_turn
                and settings.human_mode
                and chosen_meme_id is None
                and ephemeral_bytes is None
                and not draw_prompt
                and not want_reset_ctx
                and turns_since_meme >= meme_cd + 3
                and meme_catalog
            ):
                fb = _pick_emotion_fallback_meme(stripped_text, raw_text, meme_catalog)
                if fb is not None:
                    picked_meme = fb
                    chosen_meme_id = fb.id

            has_any_meme = chosen_meme_id is not None or ephemeral_bytes is not None
            if has_any_meme:
                self._turns_since_meme[session_key] = 0
                self._turns_since_meme.move_to_end(session_key)
            elif settings.meme_enabled:
                self._turns_since_meme[session_key] = min(turns_since_meme + 1, meme_cd + 4)
                self._turns_since_meme.move_to_end(session_key)

            if not stripped_text and not has_any_meme and meme_search_query:
                stripped_text = "（本来想甩你张表情包，结果没搜到合适的）"

            bubbles = split_human_bubbles(stripped_text, allow_split=can_split_this_turn, max_bubbles=2)
            if len(bubbles) > 1:
                self._turns_since_split[session_key] = 0
                self._turns_since_split.move_to_end(session_key)
            else:
                self._turns_since_split[session_key] = min(turns_since + 1, _SPLIT_COOLDOWN_TURNS + 1)
                self._turns_since_split.move_to_end(session_key)

            clean_text = "\n".join(bubbles) if bubbles else stripped_text.strip()
            reply.text = clean_text
            reply.bubbles = bubbles or ([clean_text] if clean_text else [])
            reply.meme_id = chosen_meme_id
            reply.meme_bytes = ephemeral_bytes
            reply.meme_mime = ephemeral_mime
            reply.meme_sha256 = ephemeral_sha
            reply.meme_tags = ephemeral_tags

            if new_images and not draw_log_tag:
                self._remember_images(session_key, new_images)

            meme_log_tag = draw_log_tag
            if not meme_log_tag and chosen_meme_id is not None:
                t_hint = f": {picked_meme.tags[:30]}" if (picked_meme and picked_meme.tags) else ""
                meme_log_tag = f"[表情包 #{chosen_meme_id}{t_hint}]"
            elif not meme_log_tag and ephemeral_bytes is not None:
                t_hint = f": {ephemeral_tags[:30]}" if ephemeral_tags else ""
                meme_log_tag = f"[在线表情包{t_hint}]"
            stored_assistant_text = (
                f"{clean_text}\n{meme_log_tag}" if (clean_text and meme_log_tag)
                else (meme_log_tag or clean_text)
            )

            keep_max = max(2000, limit_msgs + 200)
            self.store.append_chat_message(session_key, "user", stored_user_text, keep_max=keep_max)
            self.store.append_chat_message(
                session_key,
                "assistant",
                stored_assistant_text,
                provider_name=reply.provider_name,
                model=reply.model,
                keep_max=keep_max,
            )

            _, today_str = _fmt_minute_time(self.tz_name)
            self.store.record_session_turn(session_key, today_str)
            # Trigger non-blocking rolling summary only once the active sliding window has overflowed
            within_budget = (
                settings.daily_token_limit <= 0
                or self.store.get_today_total_tokens(tz_name=self.tz_name) < settings.daily_token_limit
            )
            if (
                within_budget
                and settings.memory_enabled
                and limit_msgs > 0
                and len(history) >= limit_msgs
                and self.store.count_overflow_messages(session_key, window_messages=limit_msgs) >= _COMPACT_MIN_OVERFLOW
            ):
                self.schedule_session_compaction(session_key, min_messages=_COMPACT_MIN_OVERFLOW)
            # Batch curation runs on idle / pre-/clear / manual trigger (saves ~75% tokens vs per-turn calls)
            return reply
