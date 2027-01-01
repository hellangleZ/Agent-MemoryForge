//! Python-compatible secret encryption and key derivation.
//!
//! Python `portal_helpers.py` uses Fernet (`alg = "fernet-sha256"`) where the Fernet key is
//! `urlsafe_b64encode(SHA256(PORTAL_SECRETS_KEY))`. AES-128-CBC + HMAC-SHA256 produces tokens that
//! Python's `cryptography.fernet.Fernet` decrypts and vice versa.

use base64::{engine::general_purpose::URL_SAFE, Engine as _};
use cbc::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::error::{StoreError, StoreResult};

type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;
type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;
type HmacSha256 = Hmac<Sha256>;

#[derive(Clone)]
pub struct FernetCompat {
    signing_key: [u8; 16],
    encryption_key: [u8; 16],
}

pub fn derive_secrets_key(material: &str) -> [u8; 32] {
    let digest = Sha256::digest(material.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

pub fn secrets_key_from_env(is_production: bool) -> StoreResult<[u8; 32]> {
    let env_name = std::env::var("APP_ENV")
        .or_else(|_| std::env::var("ENVIRONMENT"))
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let prod = is_production || matches!(env_name.as_str(), "prod" | "production");
    let material = std::env::var("PORTAL_SECRETS_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let material = match material {
        Some(m) => {
            if prod && m == "dev-secret" {
                return Err(StoreError::SecretPolicy(
                    "PORTAL_SECRETS_KEY must not use the development default".into(),
                ));
            }
            if prod {
                if let Ok(jwt_secret) = std::env::var("AUTH_JWT_SECRET") {
                    if m == jwt_secret {
                        return Err(StoreError::SecretPolicy(
                            "PORTAL_SECRETS_KEY must be distinct from AUTH_JWT_SECRET".into(),
                        ));
                    }
                }
            }
            m
        }
        None if prod => {
            return Err(StoreError::SecretPolicy(
                "PORTAL_SECRETS_KEY must be configured in production".into(),
            ))
        }
        None => "dev-secret".to_string(),
    };
    Ok(derive_secrets_key(&material))
}

impl FernetCompat {
    pub fn from_key(key32: &[u8; 32]) -> Self {
        let mut signing_key = [0u8; 16];
        let mut encryption_key = [0u8; 16];
        signing_key.copy_from_slice(&key32[..16]);
        encryption_key.copy_from_slice(&key32[16..]);
        Self {
            signing_key,
            encryption_key,
        }
    }

    pub fn from_env(is_production: bool) -> StoreResult<Self> {
        Ok(Self::from_key(&secrets_key_from_env(is_production)?))
    }

    pub fn encrypt(&self, plaintext: &[u8]) -> String {
        let mut iv = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut iv);
        let now = chrono::Utc::now().timestamp().max(0) as u64;
        let mut msg = Vec::with_capacity(1 + 8 + 16 + plaintext.len() + 32 + 16);
        msg.push(0x80);
        msg.extend_from_slice(&now.to_be_bytes());
        msg.extend_from_slice(&iv);
        let mut buf = plaintext.to_vec();
        buf.resize(buf.len() + 16, 0);
        let encrypted = Aes128CbcEnc::new(&self.encryption_key.into(), &iv.into())
            .encrypt_padded_mut::<Pkcs7>(&mut buf, plaintext.len())
            .expect("buffer has extra block room")
            .to_vec();
        msg.extend_from_slice(&encrypted);
        let mut mac = HmacSha256::new_from_slice(&self.signing_key).expect("hmac key");
        mac.update(&msg);
        msg.extend_from_slice(&mac.finalize().into_bytes());
        URL_SAFE.encode(&msg)
    }

    pub fn decrypt(&self, token: &str) -> StoreResult<Vec<u8>> {
        let raw = decode_fernet_token(token)?;
        if raw.len() < 1 + 8 + 16 + 16 + 32 {
            return Err(StoreError::InvalidInput(
                "invalid Fernet token length".into(),
            ));
        }
        if raw[0] != 0x80 {
            return Err(StoreError::InvalidInput(
                "unsupported Fernet version".into(),
            ));
        }
        let split = raw.len() - 32;
        let mut mac = HmacSha256::new_from_slice(&self.signing_key).expect("hmac key");
        mac.update(&raw[..split]);
        let expected = mac.finalize().into_bytes();
        if expected.as_slice().ct_eq(&raw[split..]).unwrap_u8() != 1 {
            return Err(StoreError::InvalidInput("Fernet HMAC mismatch".into()));
        }
        let iv = &raw[9..25];
        let ciphertext = &raw[25..split];
        let mut buf = ciphertext.to_vec();
        let decrypted = Aes128CbcDec::new(&self.encryption_key.into(), iv.into())
            .decrypt_padded_mut::<Pkcs7>(&mut buf)
            .map_err(|_| StoreError::InvalidInput("Fernet padding error".into()))?;
        Ok(decrypted.to_vec())
    }
}

fn decode_fernet_token(token: &str) -> StoreResult<Vec<u8>> {
    let trimmed = token.trim().trim_end_matches('=');
    let padded = format!("{trimmed}{}", "=".repeat((4 - trimmed.len() % 4) % 4));
    URL_SAFE
        .decode(padded.as_bytes())
        .map_err(|e| StoreError::InvalidInput(format!("invalid Fernet base64: {e}")))
}

/// Encrypt a secret string into Python's `{"v": "1", "alg": "fernet-sha256", "ciphertext": ...}`.
pub fn encrypt_secret_string(value: &str, key32: &[u8; 32]) -> serde_json::Value {
    let token = FernetCompat::from_key(key32).encrypt(value.as_bytes());
    serde_json::json!({
        "v": "1",
        "alg": "fernet-sha256",
        "ciphertext": token,
    })
}

/// Decrypt Python's secret dict (or legacy plaintext string). Returns `""` on failure, matching Python.
pub fn decrypt_secret_value(value: &serde_json::Value, key32: &[u8; 32]) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Object(_) => {
            let alg = value.get("alg").and_then(|v| v.as_str()).unwrap_or("");
            if alg != "fernet-sha256" {
                return String::new();
            }
            let Some(ct) = value.get("ciphertext").and_then(|v| v.as_str()) else {
                return String::new();
            };
            FernetCompat::from_key(key32)
                .decrypt(ct)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .unwrap_or_default()
        }
        _ => String::new(),
    }
}
