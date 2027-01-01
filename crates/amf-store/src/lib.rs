//! Persistent and in-memory stores for the original Python product gateway parity surface.
//!
//! Owner: **Worker B1** (`crates/amf-store/**`).
//! Other workers should depend on the traits and models exported here without editing this crate.

mod auth;
mod auth_redis;
mod config_store;
mod conv;
mod crypto;
mod error;
mod obs;
mod usage;

pub use auth::{
    create_portal_access_token, decode_portal_access_token, generate_refresh_token, hash_password,
    hash_password_with_iterations, hash_refresh_token, normalize_user_role, verify_password,
    AuthStore, InMemoryAuthStore, RefreshRecord, SqliteAuthStore, UserRecord,
};
pub use auth_redis::RedisAuthStore;
pub use config_store::{
    ensure_workspace_record_value, save_workspace_members_value, tool_policy_in_config,
    workspace_members_value, ConfigStore, FileConfigStore, ToolPolicy,
};
pub use conv::{
    conversation_key, conversation_messages_key, conversation_meta_key, ConversationStore,
    InMemoryConversationStore, RedisConversationStore, ResilientConversationStore,
    SqliteConversationStore, StoredConversation,
};
pub use crypto::{
    decrypt_secret_value, derive_secrets_key, encrypt_secret_string,
    secrets_key_from_env as secrets_key_from_env_pub, FernetCompat,
};
pub use error::{StoreError, StoreResult};
pub use obs::{
    redact_value, AuditEvent, AuditQuery, InMemoryObsStore, MetricPoint, MetricQuery, ObsStore,
    RedisObsStore, SqliteObsStore,
};
pub use usage::{
    current_usage_month, estimate_tokens, estimate_tokens_value, QuotaDecision, QuotaRecord,
    SqliteUsageStore, UsageEvent, UsageQuery, UsageStore, UsageSummary,
};

pub fn now_ts_s() -> f64 {
    chrono::Utc::now().timestamp_micros() as f64 / 1_000_000.0
}

pub fn now_ts_i64() -> i64 {
    chrono::Utc::now().timestamp()
}

pub fn iso_from_ts(ts_s: f64) -> String {
    // Python: datetime.fromtimestamp(float(ts), tz=timezone.utc).isoformat()
    let micros = (ts_s * 1_000_000.0).round() as i64;
    let secs = micros.div_euclid(1_000_000);
    let sub = micros.rem_euclid(1_000_000);
    chrono::DateTime::from_timestamp(secs, (sub * 1_000) as u32)
        .unwrap_or_else(chrono::Utc::now)
        .to_rfc3339_opts(
            if sub == 0 {
                chrono::SecondsFormat::Secs
            } else {
                chrono::SecondsFormat::Micros
            },
            false,
        )
}

/// Python `_bearer_token_from_headers`: Bearer header first, then `portal_access_token` cookie.
/// Note: only header *shape* is validated here (matching Python's dependency `_bearer_token_from_headers`);
/// JWT signature/expiry validation runs separately in `_me_from_access_token`.
pub fn bearer_or_cookie_token(headers: &axum::http::HeaderMap) -> Result<String, StoreError> {
    if let Some(auth) = headers.get(axum::http::header::AUTHORIZATION) {
        let Ok(raw) = auth.to_str() else {
            return Err(StoreError::Unauthorized(
                "Invalid Authorization header (expected: 'Authorization: Bearer <access_token>')"
                    .into(),
            ));
        };
        // Python `if authorization:` is truthy for non-empty strings; `authorization.split(" ", 1)`.
        if raw.is_empty() {
            // FastAPI Header: `Authorization: ` (empty string) is falsy in Python so falls through to cookie.
            return cookie_access_token(headers).ok_or_else(|| {
                StoreError::Unauthorized(
                    "Missing Authorization header or portal_access_token cookie".into(),
                )
            });
        }
        let parts: Vec<&str> = raw.splitn(2, ' ').collect();
        if parts.len() != 2 || !parts[0].eq_ignore_ascii_case("bearer") || parts[1].is_empty() {
            return Err(StoreError::Unauthorized(
                "Invalid Authorization header (expected: 'Authorization: Bearer <access_token>')"
                    .into(),
            ));
        }
        return Ok(parts[1].to_string());
    }
    cookie_access_token(headers).ok_or_else(|| {
        StoreError::Unauthorized(
            "Missing Authorization header or portal_access_token cookie".into(),
        )
    })
}

fn cookie_access_token(headers: &axum::http::HeaderMap) -> Option<String> {
    if let Some(cookie) = headers.get(axum::http::header::COOKIE) {
        if let Ok(text) = cookie.to_str() {
            for part in text.split(';') {
                let p = part.trim();
                if let Some(val) = p.strip_prefix("portal_access_token=") {
                    let v = val.trim_matches('"');
                    if !v.is_empty() {
                        return Some(v.to_string());
                    }
                }
            }
        }
    }
    None
}

/// Python `_bearer_token_from_headers` + `_me_from_access_token` (JWT decode with audience check).
pub async fn require_bearer_and_me(
    headers: &axum::http::HeaderMap,
    jwt_secret: &str,
    jwt_alg: &str,
    jwt_aud: &str,
) -> Result<(String, serde_json::Value), StoreError> {
    let token = bearer_or_cookie_token(headers)?;
    let claims = decode_portal_access_token(jwt_secret, jwt_alg, jwt_aud, &token)?;
    Ok((token, claims))
}

/// Python `_assert_workspace_access` shared across portal (B1) and chat (B2).
pub fn assert_workspace_access_in_config(
    cfg: &serde_json::Value,
    id: &PortalIdentity,
    workspace_id: &str,
    write: bool,
) -> StoreResult<()> {
    let ws = workspace_id.trim();
    if ws.is_empty() {
        return Err(StoreError::InvalidInput("Missing x-workspace-id".into()));
    }
    if id.role == "admin" {
        return Ok(());
    }
    let member_role = workspace_member_role_in_config(cfg, &id.tenant_id, ws, &id.sub);
    let is_default = ws == "ws_default";
    if is_default && !write {
        return Ok(());
    }
    if is_default && write && member_role.is_none() {
        return Err(StoreError::Forbidden("workspace owner required".into()));
    }
    let Some(mr) = member_role else {
        return Err(StoreError::Forbidden("workspace access denied".into()));
    };
    if write && !matches!(mr.as_str(), "owner" | "admin") {
        return Err(StoreError::Forbidden("workspace owner required".into()));
    }
    Ok(())
}

pub fn is_admin_tenant_id(tenant_id: &str) -> bool {
    let t = tenant_id.trim();
    t == "admin" || t.starts_with("admin_") || t.starts_with("admin:")
}

pub fn workspace_members_for_tenant(
    cfg: &serde_json::Value,
    tenant_id: &str,
    workspace_id: Option<&str>,
) -> Vec<serde_json::Value> {
    let Some(members) = cfg.get("workspace_members").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let Some(tenant_members) = members.get(tenant_id) else {
        return Vec::new();
    };
    if let Some(arr) = tenant_members.as_array() {
        // Back-compat: older config stored a per-tenant list (no workspace nesting).
        return arr.clone();
    }
    let Some(obj) = tenant_members.as_object() else {
        return Vec::new();
    };
    let Some(ws) = workspace_id else {
        if let Some(def) = obj.get("default").and_then(|v| v.as_array()) {
            return def.clone();
        }
        for v in obj.values() {
            if let Some(arr) = v.as_array() {
                return arr.clone();
            }
        }
        return Vec::new();
    };
    obj.get(ws)
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
}

pub fn workspace_member_role_in_config(
    cfg: &serde_json::Value,
    tenant_id: &str,
    ws: &str,
    user_id: &str,
) -> Option<String> {
    workspace_members_for_tenant(cfg, tenant_id, Some(ws))
        .into_iter()
        .find_map(|m| {
            let raw_cand = m.get("user_id").or_else(|| m.get("id"));
            let cand_str = raw_cand
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .or_else(|| raw_cand.map(|v| v.to_string()))
                .unwrap_or_default();
            let candidate = cand_str.trim();
            if candidate == user_id {
                let role = m
                    .get("role")
                    .and_then(|v| v.as_str())
                    .unwrap_or("member")
                    .trim()
                    .to_ascii_lowercase();
                Some(if role.is_empty() {
                    "member".into()
                } else {
                    role
                })
            } else {
                None
            }
        })
}

/// Python `validate_private_id` for `conversation_id`.
pub fn validate_private_id(value: &str) -> Result<String, String> {
    let text = value.trim();
    if text.is_empty()
        || text.chars().count() > 200
        || matches!(text, "." | "..")
        || text
            .chars()
            .any(|c| matches!(c, '/' | '\\' | '\0' | '\r' | '\n'))
    {
        return Err("Invalid conversation_id".into());
    }
    Ok(text.to_string())
}

#[derive(Debug, Clone)]
pub struct PortalIdentity {
    pub sub: String,
    pub tenant_id: String,
    pub role: String,
}

/// Python `_me_from_access_token` + `_role_for_me` against configured JWT secret/audience and `AuthStore`.
pub async fn resolve_portal_identity(
    headers: &axum::http::HeaderMap,
    jwt_secret: &str,
    jwt_alg: &str,
    jwt_aud: &str,
    auth_store: &dyn AuthStore,
) -> StoreResult<PortalIdentity> {
    let token = bearer_or_cookie_token(headers)?;
    let claims = decode_portal_access_token(jwt_secret, jwt_alg, jwt_aud, &token)?;
    let sub = claims
        .get("sub")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let tenant_id = claims
        .get("tenant_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if sub.is_empty() || tenant_id.is_empty() {
        return Err(StoreError::Unauthorized("Invalid access token".into()));
    }
    if !auth_store.is_user_active(&sub).await.unwrap_or(true) {
        return Err(StoreError::Unauthorized("User account is disabled".into()));
    }
    let user = auth_store.get_user(&sub).await.ok().flatten();
    let role = match user.as_ref().map(|u| u.role.trim().to_ascii_lowercase()) {
        Some(r) if !r.is_empty() => {
            if r == "admin" {
                "admin".to_string()
            } else {
                "user".to_string()
            }
        }
        _ => {
            if tenant_id == "admin"
                || tenant_id.starts_with("admin_")
                || tenant_id.starts_with("admin:")
            {
                "admin".to_string()
            } else {
                "user".to_string()
            }
        }
    };
    Ok(PortalIdentity {
        sub,
        tenant_id,
        role,
    })
}
