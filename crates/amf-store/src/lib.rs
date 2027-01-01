//! Persistent and in-memory stores for the original Python product gateway parity surface.
//!
//! Owner: **Worker B1** (`crates/amf-store/**`).
//! Other workers should depend on the traits and models exported here without editing this crate.

mod auth;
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
pub use config_store::{tool_policy_in_config, ConfigStore, FileConfigStore, ToolPolicy};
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
    chrono::DateTime::from_timestamp(
        ts_s.trunc() as i64,
        ((ts_s.fract().max(0.0)) * 1_000_000_000.0) as u32,
    )
    .unwrap_or_else(chrono::Utc::now)
    .to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

/// Python `_bearer_token_from_headers`: Bearer header first, then `portal_access_token` cookie.
pub fn bearer_or_cookie_token(headers: &axum::http::HeaderMap) -> Result<String, StoreError> {
    if let Some(auth) = headers.get(axum::http::header::AUTHORIZATION) {
        let raw = auth
            .to_str()
            .map_err(|_| StoreError::Unauthorized("Invalid Authorization header".into()))?;
        let parts: Vec<&str> = raw.splitn(2, ' ').collect();
        if parts.len() != 2
            || !parts[0].eq_ignore_ascii_case("bearer")
            || parts[1].trim().is_empty()
        {
            return Err(StoreError::Unauthorized(
                "Invalid Authorization header (expected: 'Authorization: Bearer <access_token>')"
                    .into(),
            ));
        }
        return Ok(parts[1].trim().to_string());
    }
    if let Some(cookie) = headers.get(axum::http::header::COOKIE) {
        if let Ok(text) = cookie.to_str() {
            for part in text.split(';') {
                let p = part.trim();
                if let Some(val) = p.strip_prefix("portal_access_token=") {
                    if !val.is_empty() {
                        return Ok(val.to_string());
                    }
                }
                if let Some(val) = p.strip_prefix("portal_refresh_token=") {
                    if !val.is_empty() {
                        // Not an access token; do not use it.
                        let _ = val;
                    }
                }
            }
        }
    }
    Err(StoreError::Unauthorized(
        "Missing Authorization header or portal_access_token cookie".into(),
    ))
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
    let is_default = ws == "ws_default" || ws == "default";
    if is_default && !write {
        return Ok(());
    }
    let Some(mr) = member_role else {
        return Err(StoreError::Forbidden(
            if is_default {
                "workspace owner required"
            } else {
                "workspace access denied"
            }
            .into(),
        ));
    };
    if write && !matches!(mr.as_str(), "owner" | "admin") {
        return Err(StoreError::Forbidden("workspace owner required".into()));
    }
    Ok(())
}

pub fn workspace_member_role_in_config(
    cfg: &serde_json::Value,
    tenant_id: &str,
    ws: &str,
    user_id: &str,
) -> Option<String> {
    if let Some(rec_owner) = cfg
        .get("workspaces")
        .and_then(|v| v.get(tenant_id))
        .and_then(|v| v.get(ws))
        .and_then(|v| v.get("owner"))
        .and_then(|v| v.as_str())
    {
        if rec_owner == user_id {
            return Some("owner".into());
        }
    }
    let members = cfg
        .get("workspace_members")
        .and_then(|v| v.get(tenant_id))
        .and_then(|v| {
            v.as_array().cloned().or_else(|| {
                v.get(ws).and_then(|m| m.as_array()).cloned().or_else(|| {
                    if ws == "default" || ws == "ws_default" {
                        v.get("default").and_then(|m| m.as_array()).cloned()
                    } else {
                        None
                    }
                })
            })
        })?;
    members.into_iter().find_map(|m| {
        let candidate = m
            .get("user_id")
            .or_else(|| m.get("id"))
            .and_then(|v| v.as_str());
        if candidate == Some(user_id) {
            Some(
                m.get("role")
                    .and_then(|v| v.as_str())
                    .unwrap_or("member")
                    .to_ascii_lowercase(),
            )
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
