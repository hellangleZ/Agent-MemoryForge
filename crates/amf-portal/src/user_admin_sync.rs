//! Admin endpoints for portal user activation status and BY_RAG account sync bridge.

use crate::handlers::{api_error, bad_request, forbidden, not_found, unauth};
use crate::PortalState;
use amf_memory_core::byrag_user_sync::{ByragUserSyncClient, SyncUserEntry};
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use std::sync::Arc;

fn json_status(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn service_key_ok(state: &PortalState, headers: &HeaderMap) -> bool {
    let Some(expected) = state.service_api_key.as_deref().filter(|s| !s.is_empty()) else {
        return false;
    };
    let Some(supplied) = headers
        .get("x-agent-memory-service-key")
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let a = supplied.as_bytes();
    let b = expected.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

struct AdminCaller {
    tenant_id: Option<String>,
    is_platform: bool,
}

/// Authorize either a valid platform service key OR an admin JWT.
async fn require_admin_or_service(
    state: &PortalState,
    headers: &HeaderMap,
) -> Result<AdminCaller, Response> {
    if service_key_ok(state, headers) {
        return Ok(AdminCaller {
            tenant_id: None,
            is_platform: true,
        });
    }
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some()
        || headers
            .get(header::COOKIE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|c| c.contains("portal_access_token="));
    if !bearer {
        return Err(unauth("Missing Authorization header or service key"));
    }
    let token = amf_store::bearer_or_cookie_token(headers).map_err(api_error)?;
    let claims = amf_store::decode_portal_access_token(
        &state.jwt_secret,
        &state.jwt_alg,
        &state.jwt_audience,
        &token,
    )
    .map_err(api_error)?;
    let sub = claims
        .get("sub")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if sub.is_empty() {
        return Err(unauth("Invalid access token"));
    }
    if !state.auth.is_user_active(&sub).await.unwrap_or(true) {
        return Err(unauth("User account is disabled"));
    }
    let user = state
        .auth
        .get_user(&sub)
        .await
        .map_err(api_error)?
        .ok_or_else(|| unauth("user not found"))?;
    let role = user.role.trim().to_ascii_lowercase();
    if role != "admin" {
        return Err(forbidden("admin required"));
    }
    let extra = std::env::var("PLATFORM_ADMIN_TENANTS").unwrap_or_else(|_| "admin".to_string());
    let is_platform =
        user.tenant_id == "admin" || extra.split(',').any(|t| t.trim() == user.tenant_id);
    Ok(AdminCaller {
        tenant_id: Some(user.tenant_id),
        is_platform,
    })
}

fn resolve_target_tenant(
    caller: &AdminCaller,
    requested: Option<&str>,
    required_when_platform: bool,
) -> Result<String, Response> {
    let req_t = requested.map(str::trim).unwrap_or("");
    if caller.is_platform {
        if !req_t.is_empty() {
            return Ok(req_t.to_string());
        }
        if required_when_platform {
            return Err(bad_request(
                "tenant_id is required for service-key / platform admin callers",
            ));
        }
        return Ok("admin".to_string());
    }
    let own = caller.tenant_id.clone().unwrap_or_default();
    if !req_t.is_empty() && req_t != own {
        return Err(forbidden("tenant scope denied"));
    }
    Ok(own)
}

async fn body_json(req: axum::extract::Request) -> Result<Value, Response> {
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .map_err(|_| bad_request("invalid body"))?;
    serde_json::from_slice(&bytes).map_err(|_| {
        json_status(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail": "Invalid JSON body"}),
        )
    })
}

fn sync_result_json(attempted: bool, ok: bool, detail: String, body: Option<Value>) -> Value {
    let internal_tid = body
        .as_ref()
        .and_then(|b| b.get("internal_tenant_id").cloned())
        .unwrap_or(Value::Null);
    json!({
        "attempted": attempted,
        "ok": ok,
        "detail": detail,
        "internal_tenant_id": internal_tid,
    })
}

async fn sync_single(
    client: &ByragUserSyncClient,
    tenant_id: &str,
    workspace_id: Option<&str>,
    username: &str,
    role: &str,
    is_active: bool,
) -> Value {
    let mapped_role = if role.trim().eq_ignore_ascii_case("admin") {
        "admin"
    } else {
        "member"
    };
    let entry = SyncUserEntry {
        external_user_id: username.to_string(),
        role: mapped_role.to_string(),
        is_active,
    };
    let outcome = client
        .push_batch(tenant_id, workspace_id, std::slice::from_ref(&entry))
        .await;
    sync_result_json(true, outcome.ok, outcome.detail, outcome.body)
}

async fn set_active_handler(
    state: Arc<PortalState>,
    headers: HeaderMap,
    req: axum::extract::Request,
    target_active: bool,
) -> Response {
    let caller = match require_admin_or_service(&state, &headers).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let val = match body_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let Some(obj) = val.as_object() else {
        return json_status(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"detail": "body must be an object"}),
        );
    };
    let Some(username) = obj
        .get("username")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return bad_request("username is required");
    };
    let tenant_id = match resolve_target_tenant(
        &caller,
        obj.get("tenant_id").and_then(Value::as_str),
        caller.is_platform,
    ) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let strict_byrag_sync = obj
        .get("strict_byrag_sync")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let workspace_id = obj.get("workspace_id").and_then(Value::as_str);

    let user = match state.auth.get_user(username).await {
        Ok(Some(u)) if u.tenant_id == tenant_id => u,
        Ok(Some(_)) => return forbidden("user belongs to a different tenant"),
        Ok(None) => return not_found("user not found"),
        Err(e) => return api_error(e),
    };

    let client = ByragUserSyncClient::from_env();
    let bridge_enabled = client.config().enabled;

    if strict_byrag_sync && bridge_enabled {
        let pre = sync_single(
            &client,
            &tenant_id,
            workspace_id,
            username,
            &user.role,
            target_active,
        )
        .await;
        let ok = pre.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if !ok {
            return json_status(
                StatusCode::BAD_GATEWAY,
                json!({
                    "status": "error",
                    "detail": "strict_byrag_sync requested and BY_RAG sync failed; local state unchanged",
                    "byrag_sync": pre,
                }),
            );
        }
        // Push succeeded before mutating local state (strict mode).
        if let Err(e) = state.auth.set_user_active(username, target_active).await {
            return api_error(e);
        }
        if !target_active {
            let _ = state.auth.revoke_refresh_tokens_for_user(username).await;
        }
        return Json(json!({
            "status": "success",
            "username": username,
            "tenant_id": tenant_id,
            "is_active": target_active,
            "byrag_sync": pre,
        }))
        .into_response();
    }

    if let Err(e) = state.auth.set_user_active(username, target_active).await {
        return api_error(e);
    }
    if !target_active {
        let _ = state.auth.revoke_refresh_tokens_for_user(username).await;
    }

    let byrag_sync = if bridge_enabled {
        sync_single(
            &client,
            &tenant_id,
            workspace_id,
            username,
            &user.role,
            target_active,
        )
        .await
    } else {
        sync_result_json(
            false,
            false,
            "bridge disabled (AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED=false)".into(),
            None,
        )
    };

    Json(json!({
        "status": "success",
        "username": username,
        "tenant_id": tenant_id,
        "is_active": target_active,
        "byrag_sync": byrag_sync,
    }))
    .into_response()
}

pub async fn disable_user(
    State(state): State<Arc<PortalState>>,
    headers: HeaderMap,
    req: axum::extract::Request,
) -> Response {
    set_active_handler(state, headers, req, false).await
}

pub async fn enable_user(
    State(state): State<Arc<PortalState>>,
    headers: HeaderMap,
    req: axum::extract::Request,
) -> Response {
    set_active_handler(state, headers, req, true).await
}

pub async fn list_user_status(
    State(state): State<Arc<PortalState>>,
    headers: HeaderMap,
) -> Response {
    build_user_list(&state, &headers).await
}

async fn build_user_list(state: &PortalState, headers: &HeaderMap) -> Response {
    let caller = match require_admin_or_service(state, headers).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let users = match state.auth.list_users().await {
        Ok(u) => u,
        Err(e) => return api_error(e),
    };
    let active_map = state.auth.user_active_map(None).await.unwrap_or_default();
    let sync_enabled = ByragUserSyncClient::from_env().config().enabled;

    let mut items = Vec::new();
    for u in &users {
        if !caller.is_platform {
            if let Some(t) = &caller.tenant_id {
                if &u.tenant_id != t {
                    continue;
                }
            }
        }
        let is_active = state
            .auth
            .is_user_active(&u.username)
            .await
            .unwrap_or_else(|_| active_map.get(&u.username).copied().unwrap_or(true));
        items.push(json!({
            "username": u.username,
            "id": u.username,
            "role": u.role,
            "tenant_id": u.tenant_id,
            "created_at": if u.created_at != 0 { Value::String(amf_store::iso_from_ts(u.created_at as f64)) } else { Value::Null },
            "is_active": is_active,
            "byrag_sync_enabled": sync_enabled,
        }));
    }
    let total = items.len();
    let body = if headers.get("x-agent-memory-service-key").is_some() {
        json!({"tenant_id": caller.tenant_id, "byrag_sync_enabled": sync_enabled, "users": items, "total": total})
    } else {
        json!({"users": items, "total": total})
    };
    Json(body).into_response()
}

pub async fn bulk_sync_users(
    State(state): State<Arc<PortalState>>,
    headers: HeaderMap,
    req: axum::extract::Request,
) -> Response {
    let caller = match require_admin_or_service(&state, &headers).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let val = match body_json(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let obj = val.as_object().cloned().unwrap_or_default();
    let tenant_id =
        match resolve_target_tenant(&caller, obj.get("tenant_id").and_then(Value::as_str), false) {
            Ok(t) => t,
            Err(r) => return r,
        };
    let workspace_id = obj.get("workspace_id").and_then(Value::as_str);

    let client = ByragUserSyncClient::from_env();
    if !client.config().enabled {
        return json_status(
            StatusCode::BAD_REQUEST,
            json!({
                "status": "error",
                "ok": false,
                "detail": format!("BY_RAG user sync bridge is not configured: {}", client.config().misconfiguration_hint()),
            }),
        );
    }

    let all_users = match state.auth.list_users().await {
        Ok(u) => u,
        Err(e) => return api_error(e),
    };
    let active_map = state
        .auth
        .user_active_map(Some(&tenant_id))
        .await
        .unwrap_or_default();
    let mut entries = Vec::new();
    for u in all_users.iter().filter(|u| u.tenant_id == tenant_id) {
        let is_active = state
            .auth
            .is_user_active(&u.username)
            .await
            .unwrap_or_else(|_| active_map.get(&u.username).copied().unwrap_or(true));
        entries.push(SyncUserEntry {
            external_user_id: u.username.clone(),
            role: if u.role.eq_ignore_ascii_case("admin") {
                "admin".into()
            } else {
                "member".into()
            },
            is_active,
        });
    }

    let users_total = entries.len();
    let (ok, batches, synced_batches, errors, body) =
        client.push_all(&tenant_id, workspace_id, &entries).await;
    let byrag_info = body.unwrap_or_else(|| json!({}));
    Json(json!({
        "tenant_id": tenant_id,
        "users_total": users_total,
        "batches": batches,
        "synced_batches": synced_batches,
        "ok": ok,
        "byrag": byrag_info,
        "errors": errors,
    }))
    .into_response()
}
