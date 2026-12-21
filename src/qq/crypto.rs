use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use subtle::ConstantTimeEq;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CryptoError {
    #[error("QQ client_secret is empty")]
    EmptySecret,
}

pub fn derive_signing_key(client_secret: &str) -> Result<SigningKey, CryptoError> {
    let raw = client_secret.as_bytes();
    if raw.is_empty() {
        return Err(CryptoError::EmptySecret);
    }
    let mut seed = raw.to_vec();
    while seed.len() < 32 {
        seed.extend_from_slice(raw);
    }
    let mut key_bytes = [0u8; 32];
    key_bytes.copy_from_slice(&seed[..32]);
    Ok(SigningKey::from_bytes(&key_bytes))
}

pub fn derive_verifying_key(client_secret: &str) -> Result<VerifyingKey, CryptoError> {
    Ok(derive_signing_key(client_secret)?.verifying_key())
}

/// Sign QQ Bot Webhook validation payload (`op=13`) with a precomputed `SigningKey`.
pub fn sign_webhook_validation_with_key(
    key: &SigningKey,
    event_ts: &str,
    plain_token: &str,
) -> String {
    let mut msg = Vec::with_capacity(event_ts.len() + plain_token.len());
    msg.extend_from_slice(event_ts.as_bytes());
    msg.extend_from_slice(plain_token.as_bytes());
    let sig = key.sign(&msg);
    hex::encode(sig.to_bytes())
}

/// Sign QQ Bot Webhook validation payload (`op=13`): signs `{event_ts}{plain_token}` and returns lowercase hex.
pub fn sign_webhook_validation(
    client_secret: &str,
    event_ts: &str,
    plain_token: &str,
) -> Result<String, CryptoError> {
    let key = derive_signing_key(client_secret)?;
    Ok(sign_webhook_validation_with_key(
        &key,
        event_ts,
        plain_token,
    ))
}

/// Verify incoming QQ Webhook Ed25519 signature using a precomputed `VerifyingKey`.
pub fn verify_webhook_signature_with_key(
    vk: &VerifyingKey,
    signature_hex: &str,
    timestamp: &str,
    raw_body: &[u8],
) -> bool {
    let sig_clean = signature_hex.trim();
    let ts_clean = timestamp.trim();
    if sig_clean.is_empty() || ts_clean.is_empty() {
        return false;
    }
    let Ok(sig_bytes) = hex::decode(sig_clean) else {
        return false;
    };
    let Ok(sig_arr): Result<[u8; 64], _> = sig_bytes.try_into() else {
        return false;
    };
    let signature = Signature::from_bytes(&sig_arr);
    let mut payload = Vec::with_capacity(ts_clean.len() + raw_body.len());
    payload.extend_from_slice(ts_clean.as_bytes());
    payload.extend_from_slice(raw_body);
    vk.verify(&payload, &signature).is_ok()
}

/// Verify incoming QQ Webhook Ed25519 signature over `timestamp.as_bytes() + raw_body`.
pub fn verify_webhook_signature(
    client_secret: &str,
    signature_hex: &str,
    timestamp: &str,
    raw_body: &[u8],
) -> bool {
    let Ok(vk) = derive_verifying_key(client_secret) else {
        return false;
    };
    verify_webhook_signature_with_key(&vk, signature_hex, timestamp, raw_body)
}

pub fn constant_time_equals(expected: &str, actual: &str) -> bool {
    let a = expected.as_bytes();
    let b = actual.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    bool::from(a.ct_eq(b))
}
