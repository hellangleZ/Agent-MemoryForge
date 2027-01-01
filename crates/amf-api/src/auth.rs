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

pub fn authenticate_jwt(config: &ApiConfig, token: &str) -> Result<AuthPrincipal, String> {
    let alg = algorithm_from_str(&config.jwt.algorithm);
    let key = DecodingKey::from_secret(config.jwt.secret.as_bytes());
    let mut validation = Validation::new(alg);
    validation.validate_aud = false;
    validation.leeway = 0;
    validation.required_spec_claims.insert("exp".to_string());
    let data = decode::<Claims>(token, &key, &validation)
        .map_err(|e| format!("Invalid access token: {e}"))?;
    if let Some(aud) = &data.claims.aud {
        let ok = match aud {
            Value::String(s) => s == &config.jwt.audience,
            Value::Array(arr) => arr
                .iter()
                .any(|v| v.as_str() == Some(config.jwt.audience.as_str())),
            _ => false,
        };
        if !ok {
            return Err("Invalid access token audience".into());
        }
    } else if config.jwt.audience != "portal" {
        return Err("Invalid access token audience".into());
    }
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

pub fn authenticate_principal_with_headers(
    config: &ApiConfig,
    token: &str,
    headers: &HeaderMap,
) -> Result<AuthPrincipal, String> {
    let mut p = authenticate_jwt(config, token)?;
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
    if let Some(ws) = &p.workspace_id {
        p.role = Some(resolve_actor_role(
            config,
            &p.tenant_id,
            ws,
            &p.sub,
            p.role.as_deref(),
        ));
    } else {
        p.role = Some(resolve_global_role(
            config,
            &p.tenant_id,
            p.claims.role.as_deref(),
        ));
    }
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

fn resolve_actor_role(
    config: &ApiConfig,
    tenant_id: &str,
    _ws: &str,
    _sub: &str,
    claim_role: Option<&str>,
) -> String {
    // Memory RBAC actor_role matches gateway global role (`_role_for_me`), NOT workspace member_role.
    resolve_global_role(config, tenant_id, claim_role)
}

pub fn member_role_in_config(cfg: &Value, tenant_id: &str, ws: &str, sub: &str) -> Option<String> {
    let empty = Value::Null;
    let ws_members = cfg
        .get("workspace_members")
        .unwrap_or(&empty)
        .get(tenant_id)
        .unwrap_or(&empty);
    let list: Option<&Vec<Value>> = if let Some(arr) = ws_members.as_array() {
        if ws == "default" || ws == "ws_default" {
            Some(arr)
        } else {
            None
        }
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
                return m
                    .get("role")
                    .and_then(|v| v.as_str())
                    .map(|r| r.to_lowercase());
            }
        }
    }
    // Tenant-level legacy list lookup like Python fallback for ws_default
    None
}

pub fn workspace_owner(cfg: &Value, tenant_id: &str, ws: &str) -> Option<String> {
    cfg.get("workspaces")
        .and_then(|w| w.get(tenant_id))
        .and_then(|w| w.get(ws))
        .and_then(|w| w.get("owner"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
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
    let member_role = member_role_in_config(&cfg, &p.tenant_id, &ws, &p.sub).or_else(|| {
        workspace_owner(&cfg, &p.tenant_id, &ws)
            .filter(|o| o == &p.sub)
            .map(|_| "owner".to_string())
    });

    let is_default = ws == "ws_default" || ws == "default";
    if is_default && !is_write {
        return Ok(member_role.unwrap_or_else(|| "owner".into()));
    }
    if is_default && is_write && member_role.is_none() {
        return Err("workspace access denied".into());
    }
    if member_role.is_none() {
        return Err("workspace access denied".into());
    }
    Ok(member_role.unwrap_or_else(|| "member".into()))
}

#[allow(dead_code)]
pub fn make_hs256_token(secret: &str, sub: &str, tenant_id: &str, ttl_s: i64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let claims = serde_json::json!({
        "sub": sub, "tenant_id": tenant_id, "aud": "portal",
        "iat": now, "exp": now + ttl_s, "jti": uuid::Uuid::new_v4().simple().to_string(),
    });
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()),
    )
    .unwrap()
}
