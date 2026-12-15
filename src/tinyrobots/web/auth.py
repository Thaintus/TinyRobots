from __future__ import annotations

import base64
import hashlib
import hmac
import time
from collections import OrderedDict, deque

SESSION_COOKIE_NAME = "rm_session"


def _derive_signing_key(admin_password: str, install_secret: str) -> bytes:
    raw = f"{install_secret}:{admin_password}".encode("utf-8")
    return hashlib.sha256(raw).digest()


def create_session_token(
    *,
    admin_password: str,
    install_secret: str,
    ttl_seconds: int,
    now: float | None = None,
) -> str:
    ts = int(time.time() if now is None else now)
    exp = ts + max(60, ttl_seconds)
    payload = f"v1.{exp}".encode("utf-8")
    key = _derive_signing_key(admin_password, install_secret)
    sig = hmac.new(key, payload, hashlib.sha256).digest()
    sig_b64 = base64.urlsafe_b64encode(sig).decode("ascii").rstrip("=")
    return f"v1.{exp}.{sig_b64}"


def verify_session_token(
    token: str | None,
    *,
    admin_password: str,
    install_secret: str,
    now: float | None = None,
) -> bool:
    if not token or not admin_password:
        return False
    parts = token.strip().split(".")
    if len(parts) != 3 or parts[0] != "v1":
        return False
    try:
        exp = int(parts[1])
    except ValueError:
        return False
    ts = int(time.time() if now is None else now)
    if exp < ts:
        return False
    payload = f"v1.{exp}".encode("utf-8")
    key = _derive_signing_key(admin_password, install_secret)
    expected_sig = hmac.new(key, payload, hashlib.sha256).digest()
    expected_b64 = base64.urlsafe_b64encode(expected_sig).decode("ascii").rstrip("=")
    return hmac.compare_digest(expected_b64, parts[2])


def check_password(expected: str, provided: str) -> bool:
    if not expected or not provided:
        return False
    return hmac.compare_digest(expected.encode("utf-8"), provided.encode("utf-8"))


class LoginRateLimiter:
    """Sliding-window brute-force protection for admin login attempts (memory-bounded)."""

    def __init__(self, *, max_failures: int = 8, window_seconds: int = 300, max_ips: int = 2048) -> None:
        self.max_failures = max_failures
        self.window_seconds = window_seconds
        self._max_ips = max(64, int(max_ips))
        self._failures: OrderedDict[str, deque[float]] = OrderedDict()

    def _prune(self, ip: str, now: float) -> deque[float] | None:
        bucket = self._failures.get(ip)
        if bucket is None:
            return None
        while bucket and (now - bucket[0]) >= self.window_seconds:
            bucket.popleft()
        if not bucket:
            self._failures.pop(ip, None)
            return None
        self._failures.move_to_end(ip)
        return bucket

    def retry_after_seconds(self, ip: str, *, now: float | None = None) -> int:
        ts = time.monotonic() if now is None else now
        bucket = self._prune(ip, ts)
        if bucket is None or len(bucket) < self.max_failures:
            return 0
        return max(1, int(self.window_seconds - (ts - bucket[0])))

    def record_failure(self, ip: str, *, now: float | None = None) -> None:
        ts = time.monotonic() if now is None else now
        bucket = self._prune(ip, ts)
        if bucket is None:
            bucket = deque()
            self._failures[ip] = bucket
        bucket.append(ts)
        while len(self._failures) > self._max_ips:
            self._failures.popitem(last=False)

    def reset(self, ip: str) -> None:
        self._failures.pop(ip, None)
