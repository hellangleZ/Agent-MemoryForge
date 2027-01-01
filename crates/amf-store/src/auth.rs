use async_trait::async_trait;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use hmac::{Hmac, Mac};
use jsonwebtoken::{decode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use parking_lot::Mutex;
use pbkdf2::pbkdf2_hmac;
use rand::RngCore;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use subtle::ConstantTimeEq;

use crate::{
    error::{StoreError, StoreResult},
    is_admin_tenant_id,
};

const DEFAULT_PBKDF2_ITERATIONS: u32 = 150_000;
const DEFAULT_REFRESH_TTL_S: i64 = 2_592_000;

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserRecord {
    pub username: String,
    pub password_hash: String,
    pub tenant_id: String,
    pub role: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefreshRecord {
    pub family_id: String,
    pub token_hash: String,
    pub username: String,
    pub tenant_id: String,
    pub revoked: bool,
    pub issued_at: i64,
    pub expires_at: i64,
}

pub fn normalize_user_role(role: Option<&str>, tenant_id: &str) -> String {
    match role.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "admin" | "administrator" | "owner" => "admin".into(),
        "user" | "member" | "employee" | "staff" => "user".into(),
        _ => {
            if is_admin_tenant_id(tenant_id) {
                "admin".into()
            } else {
                "user".into()
            }
        }
    }
}

pub fn hash_password(password: &str) -> String {
    hash_password_with_iterations(password, DEFAULT_PBKDF2_ITERATIONS)
}

pub fn hash_password_with_iterations(password: &str, iterations: u32) -> String {
    let mut salt = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut salt);
    let mut digest = [0u8; 32];
    pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, iterations, &mut digest);
    format!(
        "pbkdf2_sha256${iterations}${}${}",
        URL_SAFE_NO_PAD.encode(salt),
        URL_SAFE_NO_PAD.encode(digest)
    )
}

pub fn verify_password(password: &str, password_hash: &str) -> bool {
    // Python: scheme, iterations_s, salt_b64, digest_b64 = password_hash.split("$", 3)
    let parts: Vec<&str> = password_hash.splitn(4, '$').collect();
    if parts.len() != 4 || parts[0] != "pbkdf2_sha256" {
        return false;
    }
    let Ok(iterations) = parts[1].trim().parse::<u32>() else {
        return false;
    };
    if iterations == 0 {
        return false;
    }
    // Python uses `base64.urlsafe_b64decode(s + "==")` (binascii) which is indifferent to
    // trailing '=' padding. Use the indifferent decoder so padded and unpadded inputs both work.
    let b64_indiff = base64::engine::GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
    );
    let Ok(salt) = b64_indiff.decode(parts[2]) else {
        return false;
    };
    let Ok(expected) = b64_indiff.decode(parts[3]) else {
        return false;
    };
    let mut got = vec![0u8; expected.len()];
    pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, iterations, &mut got);
    got.as_slice().ct_eq(&expected).into()
}

pub fn hash_refresh_token(token: &str, secret: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(token.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

const REFRESH_SECRET_POLICY_MSG: &str =
    "AUTH_REFRESH_TOKEN_HASH_SECRET must be set to a non-default value in production (APP_ENV/ENVIRONMENT=production).";

pub(crate) fn is_production_env() -> bool {
    let env = std::env::var("APP_ENV")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var("ENVIRONMENT").ok())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    matches!(env.as_str(), "prod" | "production")
}

pub(crate) fn validate_refresh_token_secret(token_secret: &str) -> StoreResult<()> {
    let secret = token_secret.trim();
    if is_production_env() && (secret.is_empty() || secret == "dev-secret") {
        return Err(StoreError::SecretPolicy(REFRESH_SECRET_POLICY_MSG.into()));
    }
    Ok(())
}

/// Resolve `AUTH_REFRESH_TOKEN_HASH_SECRET`: non-empty env wins; otherwise `fallback`.
/// In production an unset/empty env is rejected by `validate_refresh_token_secret`
/// for fallible store constructors.
pub(crate) fn refresh_token_secret_from_env(fallback: &str) -> String {
    match std::env::var("AUTH_REFRESH_TOKEN_HASH_SECRET") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => fallback.to_string(),
    }
}

pub(crate) async fn hash_password_blocking(password: &str) -> StoreResult<String> {
    let pw = password.to_string();
    tokio::task::spawn_blocking(move || hash_password(&pw))
        .await
        .map_err(|e| StoreError::Backend(format!("hash task join failed: {e}")))
}

pub(crate) async fn verify_password_blocking(
    password: &str,
    password_hash: &str,
) -> StoreResult<bool> {
    let pw = password.to_string();
    let ph = password_hash.to_string();
    tokio::task::spawn_blocking(move || verify_password(&pw, &ph))
        .await
        .map_err(|e| StoreError::Backend(format!("verify task join failed: {e}")))
}

pub fn generate_refresh_token() -> String {
    let mut bytes = [0u8; 48];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn jwt_algorithm(algorithm: &str) -> StoreResult<Algorithm> {
    match algorithm.trim().to_ascii_uppercase().as_str() {
        "HS256" => Ok(Algorithm::HS256),
        "HS384" => Ok(Algorithm::HS384),
        "HS512" => Ok(Algorithm::HS512),
        "RS256" => Ok(Algorithm::RS256),
        "RS384" => Ok(Algorithm::RS384),
        "RS512" => Ok(Algorithm::RS512),
        "ES256" => Ok(Algorithm::ES256),
        "ES384" => Ok(Algorithm::ES384),
        other => Err(StoreError::InvalidInput(format!(
            "unsupported JWT algorithm: {other}"
        ))),
    }
}

fn resolve_jwt_key_bytes(secret: &str) -> StoreResult<String> {
    let trimmed = secret.trim();
    if trimmed.contains("-----BEGIN") {
        return Ok(secret.to_string());
    }
    let path = PathBuf::from(trimmed);
    if !trimmed.is_empty() && path.is_file() {
        return std::fs::read_to_string(&path)
            .map_err(|e| StoreError::Backend(format!("read JWT key file failed: {e}")));
    }
    // Match Python PyJWT behavior: plain string secret can be used as PEM bytes and will
    // fail PEM parsing below with a clean error rather than panicking.
    Ok(secret.to_string())
}

fn rsa_encoding_key(pem: &str) -> StoreResult<EncodingKey> {
    if pem.contains("-----BEGIN RSA PRIVATE KEY-----") {
        // jsonwebtoken's `from_rsa_pem` unwraps PKCS#1 octet strings and PKCS#8 wrappers,
        // both of which yield PKCS#1 RSAPrivateKey DER for ring's `RsaKeyPair::from_der`.
        return EncodingKey::from_rsa_pem(pem.as_bytes())
            .map_err(|e| StoreError::Backend(format!("invalid RSA private key PEM: {e}")));
    }
    if pem.contains("-----BEGIN PRIVATE KEY-----") {
        return EncodingKey::from_rsa_pem(pem.as_bytes())
            .map_err(|e| StoreError::Backend(format!("invalid RSA private key PEM: {e}")));
    }
    Err(StoreError::InvalidInput(
        "RSA signing requires a private key PEM".into(),
    ))
}

fn ec_encoding_key(pem: &str) -> StoreResult<EncodingKey> {
    if pem.contains("-----BEGIN PRIVATE KEY-----") {
        return EncodingKey::from_ec_pem(pem.as_bytes())
            .map_err(|e| StoreError::Backend(format!("invalid EC private key PEM: {e}")));
    }
    if pem.contains("-----BEGIN EC PRIVATE KEY-----") {
        // `jsonwebtoken` 9's `from_ec_pem` rejects SEC1 (`EC PRIVATE KEY`) tags; wrap the
        // SEC1 DER into an unencrypted PKCS#8 PrivateKeyInfo envelope.
        let der = decode_single_pem_block(pem, "EC PRIVATE KEY")?;
        let pkcs8 = wrap_sec1_ec_as_pkcs8(&der)?;
        return Ok(EncodingKey::from_ec_der(&pkcs8));
    }
    Err(StoreError::InvalidInput(
        "EC signing requires a private key PEM".into(),
    ))
}

fn rsa_decoding_key(pem: &str) -> StoreResult<DecodingKey> {
    if pem.contains("-----BEGIN PUBLIC KEY-----")
        || pem.contains("-----BEGIN RSA PUBLIC KEY-----")
        || pem.contains("-----BEGIN CERTIFICATE-----")
    {
        // SPKI / PKCS#1 public keys are parsed cleanly by `from_rsa_pem` (ring verifies
        // against raw PKCS#1 RSAPublicKey DER).
        return DecodingKey::from_rsa_pem(pem.as_bytes())
            .map_err(|e| StoreError::Backend(format!("invalid RSA public key PEM: {e}")));
    }
    // Private key PEM (PKCS#1 or PKCS#8): extract (n, e) so ring verifies against public
    // components rather than `from_rsa_pem`'s private-key bitstring extraction.
    let label = if pem.contains("-----BEGIN RSA PRIVATE KEY-----") {
        "RSA PRIVATE KEY"
    } else {
        "PRIVATE KEY"
    };
    let der = decode_single_pem_block(pem, label)?;
    let pkcs1 = if label == "PRIVATE KEY" {
        extract_pkcs8_private_octet_string(&der)?
    } else {
        der
    };
    let (n, e) = parse_pkcs1_rsa_public_components(&pkcs1)?;
    Ok(DecodingKey::from_rsa_raw_components(&n, &e))
}

fn ec_decoding_key(pem: &str) -> StoreResult<DecodingKey> {
    if pem.contains("-----BEGIN PUBLIC KEY-----") {
        return DecodingKey::from_ec_pem(pem.as_bytes())
            .map_err(|e| StoreError::Backend(format!("invalid EC public key PEM: {e}")));
    }
    // Extract the uncompressed SEC1 public point (tag 0x04, 0x02 || x || y) from a private PEM.
    let label = if pem.contains("-----BEGIN EC PRIVATE KEY-----") {
        "EC PRIVATE KEY"
    } else if pem.contains("-----BEGIN PRIVATE KEY-----") {
        "PRIVATE KEY"
    } else {
        return Err(StoreError::InvalidInput("unsupported EC key PEM".into()));
    };
    let der = decode_single_pem_block(pem, label)?;
    let ec_der = if label == "PRIVATE KEY" {
        extract_pkcs8_private_octet_string(&der)?
    } else {
        der
    };
    let point = extract_ec_public_point(&ec_der).ok_or_else(|| {
        StoreError::InvalidInput("EC private key PEM missing public point".into())
    })?;
    Ok(DecodingKey::from_ec_der(&point))
}

fn ec_pkcs8_wrap(der: &[u8], oid_der: &[u8]) -> Vec<u8> {
    let mut alg_seq = Vec::new();
    alg_seq.extend_from_slice(&der_tlv(0x06, &oid_der_bytes_ec_public_key()));
    alg_seq.extend_from_slice(&der_tlv(0x06, oid_der));
    let alg = der_tlv(0x30, &alg_seq);
    let octet = der_tlv(0x04, der);
    let mut body = vec![0x02, 0x01, 0x00];
    body.extend_from_slice(&alg);
    body.extend_from_slice(&octet);
    der_tlv(0x30, &body)
}

fn oid_der_bytes_ec_public_key() -> Vec<u8> {
    // 1.2.840.10045.2.1 (id-ecPublicKey)
    vec![0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]
}

fn wrap_sec1_ec_as_pkcs8(der: &[u8]) -> StoreResult<Vec<u8>> {
    // Determine curve OID from parameters ([0] OID tag 0xa0 inside ECPrivateKey).
    let oid = find_ec_curve_oid_in_sec1(der)
        .unwrap_or_else(|| vec![0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]);
    Ok(ec_pkcs8_wrap(der, &oid))
}

fn find_ec_curve_oid_in_sec1(der: &[u8]) -> Option<Vec<u8>> {
    let (_, seq_body, _) = der_read_tlv(der, 0)?;
    let mut pos = 0usize;
    while pos < seq_body.len() {
        let (tag, body, next) = der_read_tlv(seq_body, pos)?;
        if tag == 0xa0 {
            // [0] explicit parameters -> inner OID TLV
            let (inner_tag, oid_bytes, _) = der_read_tlv(body, 0)?;
            if inner_tag == 0x06 {
                return Some(oid_bytes.to_vec());
            }
        }
        pos = next;
    }
    None
}

fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len() + 6);
    out.push(tag);
    let len = content.len();
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.push(0x81);
        out.push(len as u8);
    } else {
        out.push(0x82);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    }
    out.extend_from_slice(content);
    out
}

fn der_read_tlv(buf: &[u8], pos: usize) -> Option<(u8, &[u8], usize)> {
    if pos + 2 > buf.len() {
        return None;
    }
    let tag = buf[pos];
    let first = buf[pos + 1];
    let (len, header_len) = if first & 0x80 == 0 {
        (first as usize, 2usize)
    } else {
        let n = (first & 0x7f) as usize;
        if n == 0 || n > 4 || pos + 2 + n > buf.len() {
            return None;
        }
        let mut l = 0usize;
        for b in &buf[pos + 2..pos + 2 + n] {
            l = (l << 8) | (*b as usize);
        }
        (l, 2 + n)
    };
    let end = pos.checked_add(header_len)?.checked_add(len)?;
    if end > buf.len() {
        return None;
    }
    Some((tag, &buf[pos + header_len..end], end))
}

fn decode_single_pem_block(pem: &str, label: &str) -> StoreResult<Vec<u8>> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let start = pem
        .find(&begin)
        .ok_or_else(|| StoreError::InvalidInput(format!("missing PEM header {label}")))?;
    let after = &pem[start + begin.len()..];
    let finish = after
        .find(&end)
        .ok_or_else(|| StoreError::InvalidInput(format!("missing PEM footer {label}")))?;
    let b64: String = after[..finish]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    base64::engine::general_purpose::STANDARD
        .decode(b64.as_bytes())
        .map_err(|e| StoreError::InvalidInput(format!("invalid base64 in PEM {label}: {e}")))
}

fn extract_pkcs8_private_octet_string(der: &[u8]) -> StoreResult<Vec<u8>> {
    let (_, seq, _) = der_read_tlv(der, 0)
        .ok_or_else(|| StoreError::InvalidInput("malformed PKCS#8 key".into()))?;
    let (_, _, mut pos) = der_read_tlv(seq, 0)
        .ok_or_else(|| StoreError::InvalidInput("malformed PKCS#8 version".into()))?;
    // Optional version 2 OneAsymmetricKey has [0] public key before privateKey? RFC 5958
    // puts attributes [0] (optional) before privateKey OCTET STRING; skip non-OCTET STRING tags.
    while pos < seq.len() {
        let (tag, body, next) = der_read_tlv(seq, pos)
            .ok_or_else(|| StoreError::InvalidInput("malformed PKCS#8 structure".into()))?;
        if tag == 0x04 {
            return Ok(body.to_vec());
        }
        pos = next;
    }
    Err(StoreError::InvalidInput(
        "PKCS#8 private key octet string not found".into(),
    ))
}

fn strip_leading_zeros(mut v: &[u8]) -> &[u8] {
    while v.len() > 1 && v[0] == 0 {
        v = &v[1..];
    }
    v
}

fn parse_pkcs1_rsa_public_components(der: &[u8]) -> StoreResult<(Vec<u8>, Vec<u8>)> {
    let (_, seq, _) = der_read_tlv(der, 0)
        .ok_or_else(|| StoreError::InvalidInput("malformed RSA private key".into()))?;
    let (t0, _, p1) = der_read_tlv(seq, 0)
        .ok_or_else(|| StoreError::InvalidInput("malformed RSA version".into()))?;
    if t0 != 0x02 {
        return Err(StoreError::InvalidInput("malformed RSA version tag".into()));
    }
    let (t1, n, p2) = der_read_tlv(seq, p1)
        .ok_or_else(|| StoreError::InvalidInput("malformed RSA modulus".into()))?;
    let (t2, e, _) = der_read_tlv(seq, p2)
        .ok_or_else(|| StoreError::InvalidInput("malformed RSA exponent".into()))?;
    if t1 != 0x02 || t2 != 0x02 {
        return Err(StoreError::InvalidInput(
            "RSA modulus/exponent must be INTEGER".into(),
        ));
    }
    Ok((
        strip_leading_zeros(n).to_vec(),
        strip_leading_zeros(e).to_vec(),
    ))
}

fn extract_ec_public_point(der: &[u8]) -> Option<Vec<u8>> {
    let (_, seq, _) = der_read_tlv(der, 0)?;
    let mut pos = 0usize;
    while pos < seq.len() {
        let (tag, body, next) = der_read_tlv(seq, pos)?;
        if tag == 0xa1 {
            // [1] publicKey EXPLICIT BIT STRING
            let (inner_tag, bitstr, _) = der_read_tlv(body, 0)?;
            if inner_tag == 0x03 && bitstr.len() >= 2 && bitstr[0] == 0 {
                let point = &bitstr[1..];
                if point.first() == Some(&0x04) {
                    return Some(point.to_vec());
                }
            }
        }
        pos = next;
    }
    None
}

pub fn create_portal_access_token(
    secret: &str,
    algorithm: &str,
    audience: &str,
    sub: &str,
    tenant_id: &str,
    expires_in_s: i64,
) -> StoreResult<String> {
    let alg = jwt_algorithm(algorithm)?;
    let key = match alg {
        Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512 => {
            EncodingKey::from_secret(secret.as_bytes())
        }
        Algorithm::RS256 | Algorithm::RS384 | Algorithm::RS512 => {
            rsa_encoding_key(&resolve_jwt_key_bytes(secret)?)?
        }
        Algorithm::ES256 | Algorithm::ES384 => ec_encoding_key(&resolve_jwt_key_bytes(secret)?)?,
        _ => return Err(StoreError::InvalidInput("unsupported JWT algorithm".into())),
    };
    let now = chrono::Utc::now().timestamp();
    let claims = serde_json::json!({
        "sub": sub,
        "tenant_id": tenant_id,
        "aud": audience,
        "iat": now,
        "exp": now + expires_in_s,
        "jti": uuid::Uuid::new_v4().simple().to_string(),
    });
    jsonwebtoken::encode(&Header::new(alg), &claims, &key)
        .map_err(|e| StoreError::Backend(format!("jwt encode failed: {e}")))
}

pub fn decode_portal_access_token(
    secret: &str,
    algorithm: &str,
    audience: &str,
    token: &str,
) -> StoreResult<serde_json::Value> {
    let alg = jwt_algorithm(algorithm)?;
    let key = match alg {
        Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512 => {
            DecodingKey::from_secret(secret.as_bytes())
        }
        Algorithm::RS256 | Algorithm::RS384 | Algorithm::RS512 => {
            rsa_decoding_key(&resolve_jwt_key_bytes(secret)?)?
        }
        Algorithm::ES256 | Algorithm::ES384 => ec_decoding_key(&resolve_jwt_key_bytes(secret)?)?,
        _ => return Err(StoreError::InvalidInput("unsupported JWT algorithm".into())),
    };
    let mut validation = Validation::new(alg);
    validation.set_audience(&[audience]);
    validation.validate_aud = true;
    validation.validate_nbf = true;
    validation.leeway = 0;
    validation.required_spec_claims.insert("exp".to_string());
    validation.required_spec_claims.insert("aud".to_string());
    let data = decode::<serde_json::Value>(token, &key, &validation)
        .map_err(|_| StoreError::Unauthorized("Invalid access token".into()))?;
    Ok(data.claims)
}

#[async_trait]
pub trait AuthStore: Send + Sync {
    async fn create_user(
        &self,
        username: &str,
        password: &str,
        tenant_id: &str,
        role: Option<&str>,
    ) -> StoreResult<UserRecord>;
    async fn get_user(&self, username: &str) -> StoreResult<Option<UserRecord>>;
    async fn list_users(&self) -> StoreResult<Vec<UserRecord>>;
    async fn authenticate(&self, username: &str, password: &str)
        -> StoreResult<Option<UserRecord>>;
    async fn update_password(&self, username: &str, new_password: &str) -> StoreResult<()>;
    async fn update_user(
        &self,
        username: &str,
        tenant_id: Option<&str>,
        role: Option<&str>,
    ) -> StoreResult<UserRecord>;
    async fn delete_user(&self, username: &str) -> StoreResult<()>;
    async fn revoke_refresh_tokens_for_user(&self, username: &str) -> StoreResult<u64>;
    async fn issue_refresh(
        &self,
        username: &str,
        tenant_id: &str,
        family_id: &str,
    ) -> StoreResult<String>;
    async fn revoke_refresh_family(&self, family_id: &str) -> StoreResult<()>;
    /// Validate + revoke old refresh token atomically (or persist family revocation on reuse).
    /// The caller then issues the replacement refresh token with the returned `family_id`.
    async fn validate_and_rotate_refresh(&self, refresh_token: &str) -> StoreResult<RefreshRecord>;
    /// Whether a user account is active (not disabled via admin offboarding).
    /// Default returns `true` so custom/legacy `AuthStore` implementations stay source-compatible.
    async fn is_user_active(&self, _username: &str) -> StoreResult<bool> {
        Ok(true)
    }
    /// Set a user's active/disabled flag (default no-op for custom impls without status storage).
    async fn set_user_active(&self, _username: &str, _is_active: bool) -> StoreResult<()> {
        Ok(())
    }
    /// Map of `username -> is_active` for overrides recorded for a tenant (None = all).
    async fn user_active_map(
        &self,
        _tenant_id: Option<&str>,
    ) -> StoreResult<std::collections::HashMap<String, bool>> {
        Ok(std::collections::HashMap::new())
    }
}

struct InMemoryAuthInner {
    users: HashMap<String, UserRecord>,
    refresh: HashMap<String, RefreshRecord>,
    family_revoked: HashMap<String, bool>,
    user_active: HashMap<String, bool>,
}

#[derive(Clone)]
pub struct InMemoryAuthStore {
    inner: Arc<Mutex<InMemoryAuthInner>>,
    token_secret: String,
    refresh_ttl_s: i64,
    secret_policy_error: Option<StoreError>,
}

impl Default for InMemoryAuthStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryAuthStore {
    pub fn new() -> Self {
        Self::with_config(
            refresh_token_secret_from_env("dev-secret"),
            refresh_ttl_from_env(),
        )
    }

    pub fn with_config(token_secret: impl Into<String>, refresh_ttl_s: i64) -> Self {
        let token_secret = token_secret.into();
        let secret_policy_error = validate_refresh_token_secret(&token_secret).err();
        Self {
            inner: Arc::new(Mutex::new(InMemoryAuthInner {
                users: HashMap::new(),
                refresh: HashMap::new(),
                family_revoked: HashMap::new(),
                user_active: HashMap::new(),
            })),
            token_secret,
            refresh_ttl_s: refresh_ttl_s.max(1),
            secret_policy_error,
        }
    }

    /// Fallible constructor enforcing the production refresh-secret policy immediately.
    pub fn try_new() -> StoreResult<Self> {
        Self::try_with_config(
            refresh_token_secret_from_env("dev-secret"),
            refresh_ttl_from_env(),
        )
    }

    /// Fallible counterpart to `with_config` that returns `Err` on policy violation.
    pub fn try_with_config(
        token_secret: impl Into<String>,
        refresh_ttl_s: i64,
    ) -> StoreResult<Self> {
        let store = Self::with_config(token_secret, refresh_ttl_s);
        store.check_secret_policy()?;
        Ok(store)
    }

    fn check_secret_policy(&self) -> StoreResult<()> {
        match &self.secret_policy_error {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }

    pub fn sqlite(db_path: impl AsRef<Path>) -> StoreResult<SqliteAuthStore> {
        SqliteAuthStore::open(db_path)
    }
}

#[async_trait]
impl AuthStore for InMemoryAuthStore {
    async fn create_user(
        &self,
        username: &str,
        password: &str,
        tenant_id: &str,
        role: Option<&str>,
    ) -> StoreResult<UserRecord> {
        self.check_secret_policy()?;
        if username.trim().is_empty() || password.is_empty() {
            return Err(StoreError::InvalidInput(
                "username and password required".into(),
            ));
        }
        {
            let guard = self.inner.lock();
            if guard.users.contains_key(username) {
                return Err(StoreError::Conflict("user already exists".into()));
            }
        }
        let password_hash = hash_password_blocking(password).await?;
        let record = UserRecord {
            username: username.to_string(),
            password_hash,
            tenant_id: tenant_id.to_string(),
            role: normalize_user_role(role, tenant_id),
            created_at: chrono::Utc::now().timestamp(),
        };
        let mut guard = self.inner.lock();
        if guard.users.contains_key(username) {
            return Err(StoreError::Conflict("user already exists".into()));
        }
        guard.users.insert(username.to_string(), record.clone());
        Ok(record)
    }

    async fn get_user(&self, username: &str) -> StoreResult<Option<UserRecord>> {
        self.check_secret_policy()?;
        Ok(self.inner.lock().users.get(username).cloned())
    }

    async fn list_users(&self) -> StoreResult<Vec<UserRecord>> {
        self.check_secret_policy()?;
        let mut list: Vec<_> = self.inner.lock().users.values().cloned().collect();
        list.sort_by(|a, b| a.username.cmp(&b.username));
        Ok(list)
    }

    async fn authenticate(
        &self,
        username: &str,
        password: &str,
    ) -> StoreResult<Option<UserRecord>> {
        self.check_secret_policy()?;
        let rec = self.get_user(username).await?;
        match rec {
            Some(r) => {
                if verify_password_blocking(password, &r.password_hash).await? {
                    Ok(Some(r))
                } else {
                    Ok(None)
                }
            }
            None => Ok(None),
        }
    }

    async fn update_password(&self, username: &str, new_password: &str) -> StoreResult<()> {
        self.check_secret_policy()?;
        {
            let guard = self.inner.lock();
            if !guard.users.contains_key(username) {
                return Err(StoreError::NotFound("user not found".into()));
            }
        }
        let hash = hash_password_blocking(new_password).await?;
        let mut guard = self.inner.lock();
        let rec = guard
            .users
            .get_mut(username)
            .ok_or_else(|| StoreError::NotFound("user not found".into()))?;
        rec.password_hash = hash;
        Ok(())
    }

    async fn update_user(
        &self,
        username: &str,
        tenant_id: Option<&str>,
        role: Option<&str>,
    ) -> StoreResult<UserRecord> {
        self.check_secret_policy()?;
        let mut guard = self.inner.lock();
        let rec = guard
            .users
            .get_mut(username)
            .ok_or_else(|| StoreError::NotFound("user not found".into()))?;
        if let Some(t) = tenant_id {
            if t.trim().is_empty() {
                return Err(StoreError::InvalidInput("tenant_id required".into()));
            }
            rec.tenant_id = t.trim().to_string();
        }
        if role.is_some() {
            rec.role = normalize_user_role(role, &rec.tenant_id);
        }
        Ok(rec.clone())
    }

    async fn delete_user(&self, username: &str) -> StoreResult<()> {
        self.check_secret_policy()?;
        let mut guard = self.inner.lock();
        if guard.users.remove(username).is_none() {
            return Err(StoreError::NotFound("user not found".into()));
        }
        guard.refresh.retain(|_, r| r.username != username);
        Ok(())
    }

    async fn revoke_refresh_tokens_for_user(&self, username: &str) -> StoreResult<u64> {
        self.check_secret_policy()?;
        let mut guard = self.inner.lock();
        let mut count = 0;
        for rec in guard.refresh.values_mut() {
            if rec.username == username {
                if !rec.revoked {
                    count += 1;
                }
                rec.revoked = true;
            }
        }
        let families: Vec<String> = guard
            .refresh
            .values()
            .filter(|r| r.username == username)
            .map(|r| r.family_id.clone())
            .collect();
        for f in families {
            guard.family_revoked.insert(f, true);
        }
        Ok(count)
    }

    async fn issue_refresh(
        &self,
        username: &str,
        tenant_id: &str,
        family_id: &str,
    ) -> StoreResult<String> {
        self.check_secret_policy()?;
        let token = generate_refresh_token();
        let token_hash = hash_refresh_token(&token, &self.token_secret);
        let now = chrono::Utc::now().timestamp();
        self.inner.lock().refresh.insert(
            token_hash.clone(),
            RefreshRecord {
                family_id: family_id.to_string(),
                token_hash,
                username: username.to_string(),
                tenant_id: tenant_id.to_string(),
                revoked: false,
                issued_at: now,
                expires_at: now + self.refresh_ttl_s,
            },
        );
        Ok(token)
    }

    async fn revoke_refresh_family(&self, family_id: &str) -> StoreResult<()> {
        self.check_secret_policy()?;
        let mut guard = self.inner.lock();
        guard.family_revoked.insert(family_id.to_string(), true);
        for rec in guard.refresh.values_mut() {
            if rec.family_id == family_id {
                rec.revoked = true;
            }
        }
        Ok(())
    }

    async fn validate_and_rotate_refresh(&self, refresh_token: &str) -> StoreResult<RefreshRecord> {
        self.check_secret_policy()?;
        let token_hash = hash_refresh_token(refresh_token, &self.token_secret);
        let mut guard = self.inner.lock();
        let rec = guard
            .refresh
            .get(&token_hash)
            .cloned()
            .ok_or_else(|| StoreError::Unauthorized("invalid refresh token".into()))?;
        if guard
            .family_revoked
            .get(&rec.family_id)
            .copied()
            .unwrap_or(false)
        {
            return Err(StoreError::Unauthorized(
                "refresh token family revoked".into(),
            ));
        }
        let now = chrono::Utc::now().timestamp();
        if rec.expires_at <= now {
            if let Some(stored) = guard.refresh.get_mut(&token_hash) {
                stored.revoked = true;
            }
            return Err(StoreError::Unauthorized("refresh token expired".into()));
        }
        if rec.revoked {
            guard.family_revoked.insert(rec.family_id.clone(), true);
            for r in guard.refresh.values_mut() {
                if r.family_id == rec.family_id {
                    r.revoked = true;
                }
            }
            return Err(StoreError::Unauthorized(
                "refresh token reuse detected".into(),
            ));
        }
        if let Some(stored) = guard.refresh.get_mut(&token_hash) {
            stored.revoked = true;
        }
        Ok(RefreshRecord {
            revoked: true,
            ..rec
        })
    }
    async fn is_user_active(&self, username: &str) -> StoreResult<bool> {
        Ok(self
            .inner
            .lock()
            .user_active
            .get(username)
            .copied()
            .unwrap_or(true))
    }
    async fn set_user_active(&self, username: &str, is_active: bool) -> StoreResult<()> {
        let mut g = self.inner.lock();
        g.user_active.insert(username.to_string(), is_active);
        if !is_active {
            let mut fams = Vec::new();
            for rec in g.refresh.values_mut() {
                if rec.username == username {
                    rec.revoked = true;
                    fams.push(rec.family_id.clone());
                }
            }
            for f in fams {
                g.family_revoked.insert(f, true);
            }
        }
        Ok(())
    }
    async fn user_active_map(&self, tenant_id: Option<&str>) -> StoreResult<HashMap<String, bool>> {
        let g = self.inner.lock();
        let mut out = HashMap::new();
        for (u, rec) in &g.users {
            if tenant_id.map(|t| rec.tenant_id == t).unwrap_or(true) {
                out.insert(u.clone(), g.user_active.get(u).copied().unwrap_or(true));
            }
        }
        Ok(out)
    }
}

pub struct SqliteAuthStore {
    conn: Arc<Mutex<Connection>>,
    token_secret: String,
    refresh_ttl_s: i64,
}

impl SqliteAuthStore {
    /// Resolve `token_secret` for fallible constructors and enforce the prod policy.
    pub(crate) fn checked_env_secret(fallback: &str) -> StoreResult<String> {
        let secret = refresh_token_secret_from_env(fallback);
        validate_refresh_token_secret(&secret)?;
        Ok(secret)
    }

    pub fn open(db_path: impl AsRef<Path>) -> StoreResult<Self> {
        Self::open_with_redis(db_path, None)
    }

    /// SQLite is the single source of truth for this store; `redis_url_override` is accepted
    /// only for API compatibility and never consulted or written.
    pub fn open_with_redis(
        db_path: impl AsRef<Path>,
        _redis_url_override: Option<&str>,
    ) -> StoreResult<Self> {
        let token_secret = Self::checked_env_secret("dev-secret")?;
        let path = db_path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| StoreError::Backend(format!("create auth db dir: {e}")))?;
        }
        let conn = Connection::open(path)?;
        let store = Self {
            conn: Arc::new(Mutex::new(conn)),
            token_secret,
            refresh_ttl_s: refresh_ttl_from_env(),
        };
        store.init_schema()?;
        Ok(store)
    }

    pub fn open_in_memory() -> StoreResult<Self> {
        // Non-prod tests keep the convenient non-`dev-secret` fallback; in production
        // an explicit non-default `AUTH_REFRESH_TOKEN_HASH_SECRET` is mandatory.
        let fallback = if is_production_env() {
            "dev-secret"
        } else {
            "test-refresh-secret"
        };
        let token_secret = Self::checked_env_secret(fallback)?;
        let store = Self {
            conn: Arc::new(Mutex::new(Connection::open_in_memory()?)),
            token_secret,
            refresh_ttl_s: refresh_ttl_from_env(),
        };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&self) -> StoreResult<()> {
        let conn = self.conn.lock();
        conn.execute_batch(
            r#"
            PRAGMA busy_timeout=30000;
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            CREATE TABLE IF NOT EXISTS portal_users (
              username TEXT PRIMARY KEY,
              password_hash TEXT NOT NULL,
              tenant_id TEXT NOT NULL,
              role TEXT NOT NULL DEFAULT 'user',
              created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS portal_refresh_tokens (
              token_hash TEXT PRIMARY KEY,
              family_id TEXT NOT NULL,
              username TEXT NOT NULL,
              tenant_id TEXT NOT NULL,
              revoked INTEGER NOT NULL,
              issued_at INTEGER NOT NULL,
              expires_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS portal_refresh_families (
              family_id TEXT PRIMARY KEY,
              revoked INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_portal_refresh_family ON portal_refresh_tokens(family_id);
            CREATE TABLE IF NOT EXISTS portal_user_status (
              username TEXT PRIMARY KEY,
              tenant_id TEXT NOT NULL,
              is_active INTEGER NOT NULL DEFAULT 1,
              updated_at INTEGER NOT NULL
            );
            "#,
        )?;
        // Python auth_store.py legacy migration: add `role` column when missing and backfill admin tenants.
        let has_role: bool = {
            let mut stmt = conn.prepare("PRAGMA table_info(portal_users)")?;
            let names: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(Result::ok)
                .collect();
            names.iter().any(|n| n == "role")
        };
        if !has_role {
            conn.execute(
                "ALTER TABLE portal_users ADD COLUMN role TEXT NOT NULL DEFAULT 'user'",
                [],
            )?;
        }
        conn.execute(
            "UPDATE portal_users SET role='admin' WHERE (tenant_id='admin' OR tenant_id LIKE 'admin_%' OR tenant_id LIKE 'admin:%') AND (role IS NULL OR role='' OR role='user')",
            [],
        )?;
        // Legacy auth.db without expires_at column (Python SQLiteAuthStore migration).
        let has_expires_at: bool = {
            let mut stmt = conn.prepare("PRAGMA table_info(portal_refresh_tokens)")?;
            let names: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(Result::ok)
                .collect();
            names.iter().any(|n| n == "expires_at")
        };
        if has_expires_at {
            conn.execute(
                "UPDATE portal_refresh_tokens SET expires_at=issued_at+?1 WHERE expires_at=0 AND issued_at>0",
                params![self.refresh_ttl_s],
            )?;
        } else {
            conn.execute(
                "ALTER TABLE portal_refresh_tokens ADD COLUMN expires_at INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
            conn.execute(
                "UPDATE portal_refresh_tokens SET expires_at=issued_at+?1 WHERE expires_at=0",
                params![self.refresh_ttl_s],
            )?;
        }
        Ok(())
    }

    fn row_to_user(row: &rusqlite::Row<'_>) -> rusqlite::Result<UserRecord> {
        let username: String = row.get(0)?;
        let password_hash: String = row.get(1)?;
        let tenant_id: String = row.get(2)?;
        let raw_role: Option<String> = row.get(3)?;
        let role = normalize_user_role(raw_role.as_deref(), &tenant_id);
        Ok(UserRecord {
            username,
            password_hash,
            tenant_id,
            role,
            created_at: row.get(4)?,
        })
    }
}

fn refresh_ttl_from_env() -> i64 {
    std::env::var("AUTH_REFRESH_TOKEN_TTL_S")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(DEFAULT_REFRESH_TTL_S)
        .max(1)
}

#[async_trait]
impl AuthStore for SqliteAuthStore {
    async fn create_user(
        &self,
        username: &str,
        password: &str,
        tenant_id: &str,
        role: Option<&str>,
    ) -> StoreResult<UserRecord> {
        let password_hash = hash_password_blocking(password).await?;
        let record = UserRecord {
            username: username.to_string(),
            password_hash,
            tenant_id: tenant_id.to_string(),
            role: normalize_user_role(role, tenant_id),
            created_at: chrono::Utc::now().timestamp(),
        };
        let conn_arc = self.conn.clone();
        let rec_for_db = record.clone();
        tokio::task::spawn_blocking(move || {
            let conn = conn_arc.lock();
            conn.execute(
                "INSERT INTO portal_users(username, password_hash, tenant_id, role, created_at) VALUES (?,?,?,?,?)",
                params![
                    rec_for_db.username,
                    rec_for_db.password_hash,
                    rec_for_db.tenant_id,
                    rec_for_db.role,
                    rec_for_db.created_at
                ],
            )
            .map_err(|e| match e {
                rusqlite::Error::SqliteFailure(ref err, _)
                    if err.code == rusqlite::ErrorCode::ConstraintViolation =>
                {
                    StoreError::Conflict("user already exists".into())
                }
                other => StoreError::from(other),
            })?;
            Ok(record)
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite task join failed: {e}")))?
    }

    async fn get_user(&self, username: &str) -> StoreResult<Option<UserRecord>> {
        let conn_arc = self.conn.clone();
        let username = username.to_string();
        tokio::task::spawn_blocking(move || {
            let conn = conn_arc.lock();
            conn.query_row(
                "SELECT username, password_hash, tenant_id, role, created_at FROM portal_users WHERE username=?",
                params![username],
                Self::row_to_user,
            )
            .optional()
            .map_err(StoreError::from)
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite task join failed: {e}")))?
    }

    async fn list_users(&self) -> StoreResult<Vec<UserRecord>> {
        let conn_arc = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let conn = conn_arc.lock();
            let mut stmt = conn.prepare(
                "SELECT username, password_hash, tenant_id, role, created_at FROM portal_users ORDER BY username",
            )?;
            let rows = stmt.query_map([], Self::row_to_user)?;
            let users = rows.collect::<Result<Vec<_>, _>>()?;
            Ok(users)
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite task join failed: {e}")))?
    }

    async fn authenticate(
        &self,
        username: &str,
        password: &str,
    ) -> StoreResult<Option<UserRecord>> {
        // Reads and drops the connection lock inside `get_user` before PBKDF2 verification.
        let rec = self.get_user(username).await?;
        match rec {
            Some(r) => {
                if verify_password_blocking(password, &r.password_hash).await? {
                    Ok(Some(r))
                } else {
                    Ok(None)
                }
            }
            None => Ok(None),
        }
    }

    async fn update_password(&self, username: &str, new_password: &str) -> StoreResult<()> {
        let new_hash = hash_password_blocking(new_password).await?;
        let conn_arc = self.conn.clone();
        let username = username.to_string();
        tokio::task::spawn_blocking(move || {
            let conn = conn_arc.lock();
            let n = conn.execute(
                "UPDATE portal_users SET password_hash=? WHERE username=?",
                params![new_hash, username],
            )?;
            if n == 0 {
                return Err(StoreError::NotFound("user not found".into()));
            }
            Ok(())
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite task join failed: {e}")))?
    }

    async fn update_user(
        &self,
        username: &str,
        tenant_id: Option<&str>,
        role: Option<&str>,
    ) -> StoreResult<UserRecord> {
        let conn_arc = self.conn.clone();
        let username = username.to_string();
        let tenant_id = tenant_id.map(str::to_string);
        let role = role.map(str::to_string);
        tokio::task::spawn_blocking(move || {
            let mut conn = conn_arc.lock();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let current = tx
                .query_row(
                    "SELECT username, password_hash, tenant_id, role, created_at FROM portal_users WHERE username=?",
                    params![username],
                    Self::row_to_user,
                )
                .optional()?
                .ok_or_else(|| StoreError::NotFound("user not found".into()))?;
            let next_tenant = match tenant_id.as_deref() {
                Some(t) => t.trim().to_string(),
                None => current.tenant_id.clone(),
            };
            if next_tenant.is_empty() {
                return Err(StoreError::InvalidInput("tenant_id required".into()));
            }
            let next_role = if role.is_some() {
                normalize_user_role(role.as_deref(), &next_tenant)
            } else {
                current.role.clone()
            };
            tx.execute(
                "UPDATE portal_users SET tenant_id=?, role=? WHERE username=?",
                params![next_tenant, next_role, username],
            )?;
            tx.commit()?;
            Ok(UserRecord {
                tenant_id: next_tenant,
                role: next_role,
                ..current
            })
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite task join failed: {e}")))?
    }

    async fn delete_user(&self, username: &str) -> StoreResult<()> {
        let conn_arc = self.conn.clone();
        let username = username.to_string();
        tokio::task::spawn_blocking(move || {
            let mut conn = conn_arc.lock();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute(
                "DELETE FROM portal_refresh_tokens WHERE username=?",
                params![username],
            )?;
            let n = tx.execute(
                "DELETE FROM portal_users WHERE username=?",
                params![username],
            )?;
            if n == 0 {
                return Err(StoreError::NotFound("user not found".into()));
            }
            tx.commit()?;
            Ok(())
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite task join failed: {e}")))?
    }

    async fn revoke_refresh_tokens_for_user(&self, username: &str) -> StoreResult<u64> {
        let conn_arc = self.conn.clone();
        let username = username.to_string();
        tokio::task::spawn_blocking(move || {
            let mut conn = conn_arc.lock();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let mut stmt = tx
                .prepare("SELECT DISTINCT family_id FROM portal_refresh_tokens WHERE username=?")?;
            let families = stmt
                .query_map(params![username], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<String>, _>>()?;
            drop(stmt);
            let n = tx.execute(
                "UPDATE portal_refresh_tokens SET revoked=1 WHERE username=? AND revoked=0",
                params![username],
            )?;
            for family_id in families {
                tx.execute(
                    "INSERT OR REPLACE INTO portal_refresh_families(family_id, revoked) VALUES (?,1)",
                    params![family_id],
                )?;
            }
            tx.commit()?;
            Ok(n as u64)
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite task join failed: {e}")))?
    }

    async fn issue_refresh(
        &self,
        username: &str,
        tenant_id: &str,
        family_id: &str,
    ) -> StoreResult<String> {
        let token = generate_refresh_token();
        let token_hash = hash_refresh_token(&token, &self.token_secret);
        let now = chrono::Utc::now().timestamp();
        let conn_arc = self.conn.clone();
        let username = username.to_string();
        let tenant_id = tenant_id.to_string();
        let family_id = family_id.to_string();
        let refresh_ttl_s = self.refresh_ttl_s;
        let token_for_ret = token.clone();
        tokio::task::spawn_blocking(move || {
            let conn = conn_arc.lock();
            conn.execute(
                "INSERT INTO portal_refresh_tokens(token_hash, family_id, username, tenant_id, revoked, issued_at, expires_at) VALUES (?,?,?,?,0,?,?)",
                params![token_hash, family_id, username, tenant_id, now, now + refresh_ttl_s],
            )?;
            Ok(token_for_ret)
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite task join failed: {e}")))?
    }

    async fn revoke_refresh_family(&self, family_id: &str) -> StoreResult<()> {
        let conn_arc = self.conn.clone();
        let family_id = family_id.to_string();
        tokio::task::spawn_blocking(move || {
            let mut conn = conn_arc.lock();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT OR REPLACE INTO portal_refresh_families(family_id, revoked) VALUES (?,1)",
                params![family_id],
            )?;
            tx.execute(
                "UPDATE portal_refresh_tokens SET revoked=1 WHERE family_id=?",
                params![family_id],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite task join failed: {e}")))?
    }

    async fn validate_and_rotate_refresh(&self, refresh_token: &str) -> StoreResult<RefreshRecord> {
        let token_hash = hash_refresh_token(refresh_token, &self.token_secret);
        let conn_arc = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = conn_arc.lock();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let row: Option<(String, String, String, String, i64, i64, i64)> = tx
                .query_row(
                    "SELECT family_id, token_hash, username, tenant_id, issued_at, expires_at, revoked FROM portal_refresh_tokens WHERE token_hash=?",
                    params![token_hash],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                        ))
                    },
                )
                .optional()?;
            let Some((
                family_id,
                stored_hash,
                username,
                tenant_id,
                issued_at,
                expires_at,
                revoked_int,
            )) = row
            else {
                return Err(StoreError::Unauthorized("invalid refresh token".into()));
            };
            let family_revoked: Option<i64> = tx
                .query_row(
                    "SELECT revoked FROM portal_refresh_families WHERE family_id=?",
                    params![family_id],
                    |r| r.get(0),
                )
                .optional()?;
            if family_revoked.unwrap_or(0) == 1 {
                return Err(StoreError::Unauthorized(
                    "refresh token family revoked".into(),
                ));
            }
            let now = chrono::Utc::now().timestamp();
            if expires_at <= now {
                tx.execute(
                    "UPDATE portal_refresh_tokens SET revoked=1 WHERE token_hash=?",
                    params![token_hash],
                )?;
                tx.commit()?;
                return Err(StoreError::Unauthorized("refresh token expired".into()));
            }
            if revoked_int == 1 {
                tx.execute(
                    "INSERT OR REPLACE INTO portal_refresh_families(family_id, revoked) VALUES (?,1)",
                    params![family_id],
                )?;
                tx.execute(
                    "UPDATE portal_refresh_tokens SET revoked=1 WHERE family_id=?",
                    params![family_id],
                )?;
                tx.commit()?;
                return Err(StoreError::Unauthorized(
                    "refresh token reuse detected".into(),
                ));
            }
            let changed = tx.execute(
                "UPDATE portal_refresh_tokens SET revoked=1 WHERE token_hash=? AND revoked=0",
                params![token_hash],
            )?;
            if changed != 1 {
                return Err(StoreError::Unauthorized(
                    "refresh token already rotated".into(),
                ));
            }
            tx.commit()?;
            Ok(RefreshRecord {
                family_id,
                token_hash: stored_hash,
                username,
                tenant_id,
                revoked: true,
                issued_at,
                expires_at,
            })
        })
        .await
        .map_err(|e| StoreError::Backend(format!("sqlite task join failed: {e}")))?
    }
    async fn is_user_active(&self, username: &str) -> StoreResult<bool> {
        let conn_arc = self.conn.clone();
        let username = username.to_string();
        tokio::task::spawn_blocking(move || {
            let conn = conn_arc.lock();
            let mut stmt = conn
                .prepare_cached("SELECT is_active FROM portal_user_status WHERE username = ?1")?;
            let mut rows = stmt.query(rusqlite::params![username])?;
            match rows.next()? {
                Some(r) => {
                    let v: i64 = r.get(0)?;
                    Ok(v != 0)
                }
                None => Ok(true),
            }
        })
        .await
        .map_err(|e| StoreError::Backend(format!("is_user_active join failed: {e}")))?
    }
    async fn set_user_active(&self, username: &str, is_active: bool) -> StoreResult<()> {
        let conn_arc = self.conn.clone();
        let username = username.to_string();
        tokio::task::spawn_blocking(move || {
            let mut conn = conn_arc.lock();
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let now = chrono::Utc::now().timestamp();
            let tenant_id: String = tx
                .query_row(
                    "SELECT tenant_id FROM portal_users WHERE username = ?1",
                    rusqlite::params![username],
                    |r| r.get(0),
                )
                .unwrap_or_default();
            tx.execute(
                "INSERT INTO portal_user_status (username, tenant_id, is_active, updated_at) VALUES (?1, ?2, ?3, ?4)                  ON CONFLICT(username) DO UPDATE SET is_active = excluded.is_active, tenant_id = excluded.tenant_id, updated_at = excluded.updated_at",
                rusqlite::params![username, tenant_id, if is_active { 1 } else { 0 }, now],
            )?;
            if !is_active {
                tx.execute(
                    "UPDATE portal_refresh_tokens SET revoked = 1 WHERE username = ?1",
                    rusqlite::params![username],
                )?;
                tx.execute(
                    "UPDATE portal_refresh_families SET revoked = 1 WHERE family_id IN (SELECT DISTINCT family_id FROM portal_refresh_tokens WHERE username = ?1)",
                    rusqlite::params![username],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
        .map_err(|e| StoreError::Backend(format!("set_user_active join failed: {e}")))?
    }
    async fn user_active_map(&self, tenant_id: Option<&str>) -> StoreResult<HashMap<String, bool>> {
        let conn_arc = self.conn.clone();
        let tenant_id = tenant_id.map(str::to_string);
        tokio::task::spawn_blocking(move || {
            let conn = conn_arc.lock();
            let mut out = HashMap::new();
            match tenant_id {
                Some(t) => {
                    let mut stmt = conn.prepare_cached(
                        "SELECT username, is_active FROM portal_user_status WHERE tenant_id = ?1",
                    )?;
                    let rows = stmt.query_map(rusqlite::params![t], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                    })?;
                    for row in rows {
                        let (u, a) = row?;
                        out.insert(u, a != 0);
                    }
                }
                None => {
                    let mut stmt =
                        conn.prepare_cached("SELECT username, is_active FROM portal_user_status")?;
                    let rows =
                        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
                    for row in rows {
                        let (u, a) = row?;
                        out.insert(u, a != 0);
                    }
                }
            }
            Ok(out)
        })
        .await
        .map_err(|e| StoreError::Backend(format!("user_active_map join failed: {e}")))?
    }
}
