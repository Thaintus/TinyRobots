from __future__ import annotations

import hmac
from functools import lru_cache
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey, Ed25519PublicKey

_ED25519_SEED_SIZE = 32


@lru_cache(maxsize=8)
def derive_private_key(client_secret: str) -> Ed25519PrivateKey:
    """Derive QQ Official Bot Ed25519 private key from client_secret (repeat & truncate to 32 bytes)."""
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

    raw = client_secret.encode("utf-8")
    if not raw:
        raise ValueError("QQ client_secret must not be empty")
    seed = raw
    while len(seed) < _ED25519_SEED_SIZE:
        seed = seed + seed
    return Ed25519PrivateKey.from_private_bytes(seed[:_ED25519_SEED_SIZE])


@lru_cache(maxsize=8)
def _derive_public_key(client_secret: str) -> Ed25519PublicKey:
    return derive_private_key(client_secret).public_key()


def sign_webhook_validation(client_secret: str, event_ts: str, plain_token: str) -> str:
    """Compute hex Ed25519 signature for QQ Webhook callback validation (op=13)."""
    private_key = derive_private_key(client_secret)
    message = f"{event_ts}{plain_token}".encode("utf-8")
    return private_key.sign(message).hex()


def verify_webhook_signature(
    client_secret: str,
    signature_hex: str | None,
    timestamp: str | None,
    raw_body: bytes,
) -> bool:
    """Verify QQ Webhook X-Signature-Ed25519 against timestamp + raw HTTP body."""
    if not signature_hex or not timestamp:
        return False
    try:
        signature = bytes.fromhex(signature_hex.strip())
    except ValueError:
        return False
    if len(signature) != 64:
        return False
    from cryptography.exceptions import InvalidSignature

    try:
        public_key = _derive_public_key(client_secret)
        message = timestamp.encode("utf-8") + raw_body
        public_key.verify(signature, message)
        return True
    except (InvalidSignature, ValueError):
        return False


def constant_time_equals(expected: str, actual: str) -> bool:
    return hmac.compare_digest(expected.encode("utf-8"), actual.encode("utf-8"))
