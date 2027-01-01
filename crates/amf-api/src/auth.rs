use crate::ApiConfig;
use axum::http::HeaderMap;
use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, PartialEq)]
pub enum AuthMode {
    Unified,
    JwtOnly,
    ServiceKeyOnly,
}

#[derive(Clone, Debug)]
pub struct JwtConfig {
    pub secret: String,
    pub algorithm: String,
    pub audience: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,
    pub tenant_id: String,
    pub exp: i64,
    #[serde(default)]
    pub iat: Option<i64>,
    #[serde(default)]
    pub aud: Option<serde_json::Value>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub workspaces: Option<Value>,
    #[serde(default)]
    pub jti: Option<String>,
}

#[derive(Clone, Debug)]
pub struct AuthPrincipal {
    pub sub: String,
    pub tenant_id: String,
    pub workspace_id: Option<String>,
    pub role: Option<String>,
    pub claims: Claims,
}

pub fn algorithm_from_str(s: &str) -> Algorithm {
    match s.trim().to_uppercase().as_str() {
        "HS384" => Algorithm::HS384,
        "HS512" => Algorithm::HS512,
        "RS256" => Algorithm::RS256,
        "RS384" => Algorithm::RS384,
        "RS512" => Algorithm::RS512,
        "ES256" => Algorithm::ES256,
        "ES384" => Algorithm::ES384,
        _ => Algorithm::HS256,
    }
}

/// Loads PEM material from an inline PEM string or from a readable existing file path.
/// Never logs key bytes; file read failure for non-PEM input returns an error.
fn load_pem_material(raw: &str) -> Result<Vec<u8>, String> {
    let trimmed = raw.trim();
    if trimmed.contains("-----BEGIN") {
        // Support env vars with escaped literal "\n" sequences (e.g. docker-compose env).
        let unescaped = if !trimmed.contains('\n') && trimmed.contains("\\n") {
            trimmed.replace("\\n", "\n")
        } else {
            trimmed.to_string()
        };
        return Ok(unescaped.into_bytes());
    }
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.len() > 4096 {
        return Err("JWT asymmetric key is neither inline PEM nor a file path".into());
    }
    let path = std::path::Path::new(trimmed);
    if !path.is_file() {
        return Err("JWT key file path does not exist".into());
    }
    std::fs::read(path).map_err(|e| format!("failed to read JWT key file: {e}"))
}

fn decoding_key_for(alg: Algorithm, secret: &str) -> Result<DecodingKey, String> {
    let name = format!("{alg:?}");
    if name.starts_with("RS") {
        let pem = load_pem_material(secret)?;
        if is_private_pem(&pem) {
            let pub_pem = extract_public_pem(&pem).ok_or_else(|| {
                "RSA verification requires a public key PEM (could not derive public key from private key PEM)"
                    .to_string()
            })?;
            return DecodingKey::from_rsa_pem(&pub_pem)
                .map_err(|e| format!("Invalid RSA public key PEM: {e}"));
        }
        DecodingKey::from_rsa_pem(&pem).map_err(|e| format!("Invalid RSA public key PEM: {e}"))
    } else if name.starts_with("ES") {
        let pem = load_pem_material(secret)?;
        if is_private_pem(&pem) {
            let pub_pem = extract_public_pem(&pem).ok_or_else(|| {
                "ES verification requires a public key PEM (could not derive public key from private key PEM)"
                    .to_string()
            })?;
            return DecodingKey::from_ec_pem(&pub_pem)
                .map_err(|e| format!("Invalid EC public key PEM: {e}"));
        }
        DecodingKey::from_ec_pem(&pem).map_err(|e| format!("Invalid EC public key PEM: {e}"))
    } else {
        Ok(DecodingKey::from_secret(secret.as_bytes()))
    }
}

fn is_private_pem(pem: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&pem[..pem.len().min(128)]);
    head.contains("-----BEGIN PRIVATE KEY-----")
        || head.contains("-----BEGIN RSA PRIVATE KEY-----")
        || head.contains("-----BEGIN EC PRIVATE KEY-----")
}

/// Extracts public-key PEM from a private PEM via `openssl pkey -pubout` without
/// touching disk or logging key material.
fn extract_public_pem(private_pem: &[u8]) -> Option<Vec<u8>> {
    run_openssl(&["pkey", "-pubout"], private_pem)
}

fn run_openssl(args: &[&str], input: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write;
    let mut child = std::process::Command::new("openssl")
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input).ok()?;
        drop(stdin);
    }
    let out = child.wait_with_output().ok()?;
    if out.status.success() && !out.stdout.is_empty() {
        Some(out.stdout)
    } else {
        None
    }
}

pub fn authenticate_jwt(config: &ApiConfig, token: &str) -> Result<AuthPrincipal, String> {
    let alg = algorithm_from_str(&config.jwt.algorithm);
    let key = decoding_key_for(alg, &config.jwt.secret)?;
    let mut validation = Validation::new(alg);
    validation.set_audience(&[config.jwt.audience.as_str()]);
    validation.validate_aud = true;
    validation.validate_nbf = true;
    validation.leeway = 0;
    validation.required_spec_claims.insert("exp".to_string());
    validation.required_spec_claims.insert("aud".to_string());
    let data = decode::<Claims>(token, &key, &validation)
        .map_err(|e| format!("Invalid access token: {e}"))?;
    if data.claims.sub.trim().is_empty() || data.claims.tenant_id.trim().is_empty() {
        return Err("Invalid access token: missing sub or tenant_id".into());
    }
    Ok(AuthPrincipal {
        sub: data.claims.sub.clone(),
        tenant_id: data.claims.tenant_id.clone(),
        workspace_id: data.claims.workspace_id.clone(),
        role: data.claims.role.clone(),
        claims: data.claims,
    })
}

pub async fn authenticate_principal_with_headers(
    config: &ApiConfig,
    token: &str,
    headers: &HeaderMap,
    auth_store: &dyn amf_store::AuthStore,
) -> Result<AuthPrincipal, String> {
    let mut p = authenticate_jwt(config, token)?;
    if !auth_store.is_user_active(&p.sub).await.unwrap_or(true) {
        return Err("User account is disabled".into());
    }
    let hdr_ws = headers
        .get("x-workspace-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let claim_ws = p.workspace_id.clone().filter(|s| !s.trim().is_empty());
    if let (Some(h), Some(c)) = (&hdr_ws, &claim_ws) {
        if h != c {
            return Err("x-workspace-id does not match token workspace".into());
        }
    }
    p.workspace_id = hdr_ws.or(claim_ws);
    // Match Python `_role_for_me`: DB user role is authoritative when user exists;
    // client JWT `role` claim is never trusted to elevate privileges. Unknown subs
    // only get admin on exact "admin" tenant if not found in DB (legacy compat),
    // never on arbitrary `admin_*` prefixes.
    let db_role = auth_store.get_user(&p.sub).await.ok().flatten().map(|u| {
        let r = u.role.trim().to_ascii_lowercase();
        if r == "admin" {
            "admin".to_string()
        } else {
            "user".to_string()
        }
    });
    let resolved = db_role.unwrap_or_else(|| {
        if p.tenant_id == "admin" {
            "admin".to_string()
        } else {
            "user".to_string()
        }
    });
    p.claims.role = Some(resolved.clone());
    p.role = Some(resolved);
    Ok(p)
}

fn resolve_global_role(_config: &ApiConfig, tenant_id: &str, claim_role: Option<&str>) -> String {
    if let Some(r) = claim_role {
        if r.eq_ignore_ascii_case("admin") {
            return "admin".into();
        }
    }
    if tenant_id == "admin" || tenant_id.starts_with("admin_") || tenant_id.starts_with("admin:") {
        return "admin".into();
    }
    "user".into()
}

pub fn member_role_in_config(cfg: &Value, tenant_id: &str, ws: &str, sub: &str) -> Option<String> {
    let empty = Value::Null;
    let ws_members = cfg
        .get("workspace_members")
        .unwrap_or(&empty)
        .get(tenant_id)
        .unwrap_or(&empty);
    let list: Option<&Vec<Value>> = if let Some(arr) = ws_members.as_array() {
        Some(arr)
    } else if let Some(m) = ws_members.as_object() {
        m.get(ws).and_then(|v| v.as_array())
    } else {
        None
    };
    if let Some(items) = list {
        for m in items {
            let candidate = m
                .get("user_id")
                .or_else(|| m.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if candidate == sub {
                // Python `_workspace_member_role`: `str(member.get("role") or "member")`.
                let role = m
                    .get("role")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|r| !r.is_empty())
                    .unwrap_or("member")
                    .to_lowercase();
                return Some(role);
            }
        }
    }
    // Tenant-level legacy list lookup like Python fallback for ws_default
    None
}

pub fn read_portal_config(config: &ApiConfig) -> Value {
    if let Some(path) = &config.portal_config_path {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(val) = serde_json::from_str::<Value>(&text) {
                return val;
            }
        }
    }
    Value::Object(Default::default())
}

pub fn assert_workspace_access(
    config: &ApiConfig,
    p: &mut AuthPrincipal,
    is_write: bool,
) -> Result<String, String> {
    let ws = p.workspace_id.as_deref().unwrap_or("").trim().to_string();
    if ws.is_empty() {
        return Err("Missing x-workspace-id".into());
    }
    let global_role = resolve_global_role(config, &p.tenant_id, p.claims.role.as_deref());
    p.role = Some(global_role.clone());
    if global_role == "admin" {
        return Ok("admin".into());
    }
    let cfg = read_portal_config(config);
    let member_role = member_role_in_config(&cfg, &p.tenant_id, &ws, &p.sub);

    let is_default = ws == "ws_default";
    if is_default && !is_write {
        return Ok(member_role.unwrap_or_else(|| "owner".into()));
    }
    if is_default && is_write && member_role.is_none() {
        return Err("workspace owner required".into());
    }
    if member_role.is_none() {
        return Err("workspace access denied".into());
    }
    if is_write && !matches!(member_role.as_deref(), Some("owner" | "admin")) {
        return Err("workspace owner required".into());
    }
    Ok(member_role.unwrap_or_else(|| "member".into()))
}

#[allow(dead_code)]
pub fn make_hs256_token(secret: &str, sub: &str, tenant_id: &str, ttl_s: i64) -> String {
    create_access_token("HS256", secret, sub, tenant_id, ttl_s)
        .expect("HS256 signing never fails for valid claims")
}

/// Signs an access token with the configured JWT algorithm (HS*, RS*, or ES*).
/// For RS* / ES* algorithms, `secret` may be inline PEM or a file path to a private key PEM.
#[allow(dead_code)]
pub fn create_access_token(
    algorithm: &str,
    secret: &str,
    sub: &str,
    tenant_id: &str,
    ttl_s: i64,
) -> Result<String, String> {
    let alg = algorithm_from_str(algorithm);
    let key_material = if matches!(
        alg,
        Algorithm::RS256
            | Algorithm::RS384
            | Algorithm::RS512
            | Algorithm::ES256
            | Algorithm::ES384
    ) {
        load_pem_material(secret)?
    } else {
        secret.as_bytes().to_vec()
    };
    let encoding_key = match alg {
        Algorithm::RS256 | Algorithm::RS384 | Algorithm::RS512 => {
            jsonwebtoken::EncodingKey::from_rsa_pem(&key_material)
                .map_err(|e| format!("Invalid RSA signing key PEM: {e}"))?
        }
        Algorithm::ES256 | Algorithm::ES384 => {
            match jsonwebtoken::EncodingKey::from_ec_pem(&key_material) {
                Ok(k) => k,
                Err(_) => {
                    // Convert SEC1 `BEGIN EC PRIVATE KEY` to PKCS#8 for ring/jsonwebtoken.
                    let pkcs8 = run_openssl(&["pkcs8", "-topk8", "-nocrypt"], &key_material)
                        .ok_or_else(|| {
                            "Invalid EC signing key PEM (PKCS#8 private key required)".to_string()
                        })?;
                    jsonwebtoken::EncodingKey::from_ec_pem(&pkcs8)
                        .map_err(|e| format!("Invalid EC signing key PEM: {e}"))?
                }
            }
        }
        _ => jsonwebtoken::EncodingKey::from_secret(&key_material),
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let claims = serde_json::json!({
        "sub": sub, "tenant_id": tenant_id, "aud": "portal",
        "iat": now, "exp": now + ttl_s, "jti": uuid::Uuid::new_v4().simple().to_string(),
    });
    let mut header = jsonwebtoken::Header::new(alg);
    header.typ = Some("JWT".to_string());
    jsonwebtoken::encode(&header, &claims, &encoding_key).map_err(|e| e.to_string())
}
