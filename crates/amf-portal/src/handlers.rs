use axum::{
    extract::{Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{collections::BTreeMap, sync::Arc};

use crate::{PortalState, TokenResponse};
use amf_store::{
    create_portal_access_token, resolve_portal_identity, AuditQuery, MetricQuery, PortalIdentity,
    StoreError, ToolPolicy, UsageQuery,
};

#[derive(Debug, Clone, Serialize)]
pub struct PortalMeResponse {
    pub id: String,
    pub email: String,
    pub role: String,
    pub created_at: Option<String>,
}

pub fn api_error(err: StoreError) -> Response {
    let status =
        StatusCode::from_u16(err.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(json!({"detail": err.to_string()}))).into_response()
}

fn unauth(detail: &str) -> Response {
    (StatusCode::UNAUTHORIZED, Json(json!({"detail": detail}))).into_response()
}

fn forbidden(detail: &str) -> Response {
    (StatusCode::FORBIDDEN, Json(json!({"detail": detail}))).into_response()
}

fn bad_request(detail: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"detail": detail}))).into_response()
}

fn unprocessable(detail: &str) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail": detail})),
    )
        .into_response()
}

async fn identity(state: &PortalState, headers: &HeaderMap) -> Result<PortalIdentity, Response> {
    resolve_portal_identity(
        headers,
        &state.jwt_secret,
        &state.jwt_alg,
        &state.jwt_audience,
        state.auth.as_ref(),
    )
    .await
    .map_err(api_error)
}

fn workspace_header(headers: &HeaderMap) -> Result<String, Response> {
    headers
        .get("x-workspace-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| bad_request("Missing x-workspace-id"))
}

async fn assert_workspace_access(
    state: &PortalState,
    id: &PortalIdentity,
    headers: &HeaderMap,
    write: bool,
) -> Result<String, Response> {
    let ws = workspace_header(headers)?;
    if id.role == "admin" {
        return Ok(ws);
    }
    let cfg = state.config.load().await.unwrap_or_else(|_| json!({}));
    let member_role = member_role_for(&cfg, &id.tenant_id, &ws, &id.sub);
    let is_default = ws == "ws_default" || ws == "default";
    if is_default && !write {
        return Ok(ws);
    }
    let Some(mr) = member_role else {
        return Err(forbidden(if is_default {
            "workspace owner required"
        } else {
            "workspace access denied"
        }));
    };
    if write && !matches!(mr.as_str(), "owner" | "admin") {
        return Err(forbidden("workspace owner required"));
    }
    Ok(ws)
}

fn member_role_for(cfg: &Value, tenant_id: &str, ws: &str, user_id: &str) -> Option<String> {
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

async fn require_admin(
    state: &PortalState,
    headers: &HeaderMap,
) -> Result<PortalIdentity, Response> {
    let id = identity(state, headers).await?;
    if id.role != "admin" {
        return Err(forbidden("admin required"));
    }
    Ok(id)
}

async fn workspace_and_identity(
    state: &PortalState,
    headers: &HeaderMap,
    write: bool,
) -> Result<(PortalIdentity, String), Response> {
    let id = identity(state, headers).await?;
    let ws = assert_workspace_access(state, &id, headers, write).await?;
    Ok((id, ws))
}

fn assert_tenant_scope(id: &PortalIdentity, target: &str) -> Result<String, Response> {
    let t = target.trim();
    if t.is_empty() {
        return Err(bad_request("tenant_id required"));
    }
    if t == id.tenant_id || is_platform_admin(id) {
        Ok(t.to_string())
    } else {
        Err(forbidden("tenant scope denied"))
    }
}

fn is_platform_admin(id: &PortalIdentity) -> bool {
    if id.role != "admin" {
        return false;
    }
    let extra = std::env::var("PLATFORM_ADMIN_TENANTS")
        .or_else(|_| std::env::var("PORTAL_PLATFORM_ADMIN_TENANTS"))
        .unwrap_or_default();
    let mut tenants: Vec<&str> = vec!["admin"];
    tenants.extend(extra.split(',').map(str::trim).filter(|s| !s.is_empty()));
    tenants.contains(&id.tenant_id.as_str())
}

fn cookie_headers(access: &str, refresh: &str, expires_in: i64, is_prod: bool) -> HeaderMap {
    let secure = std::env::var("AUTH_COOKIE_SECURE")
        .ok()
        .map(|s| matches!(s.trim(), "1" | "true" | "yes" | "on"))
        .unwrap_or(is_prod);
    let secure_flag = if secure { "; Secure" } else { "" };
    let refresh_ttl = std::env::var("AUTH_REFRESH_TOKEN_TTL_S")
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(2_592_000);
    let mut map = HeaderMap::new();
    for val in [
        format!("portal_access_token={access}; HttpOnly; SameSite=Lax; Max-Age={expires_in}; Path=/{secure_flag}"),
        format!("portal_refresh_token={refresh}; HttpOnly; SameSite=Lax; Max-Age={refresh_ttl}; Path=/{secure_flag}"),
    ] {
        if let Ok(v) = HeaderValue::from_str(&val) {
            map.append(header::SET_COOKIE, v);
        }
    }
    map
}

fn clear_cookie_headers() -> HeaderMap {
    let mut map = HeaderMap::new();
    for val in [
        "portal_access_token=; Max-Age=0; Path=/; HttpOnly; SameSite=Lax",
        "portal_refresh_token=; Max-Age=0; Path=/; HttpOnly; SameSite=Lax",
    ] {
        if let Ok(v) = HeaderValue::from_str(val) {
            map.append(header::SET_COOKIE, v);
        }
    }
    map
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let text = headers.get(header::COOKIE)?.to_str().ok()?;
    text.split(';').map(str::trim).find_map(|part| {
        part.strip_prefix(name)
            .and_then(|rest| rest.strip_prefix('='))
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    })
}

fn ensure_nested(root: &mut Value, path: &[&str]) {
    if !root.is_object() {
        *root = json!({});
    }
    let mut cur = root;
    for key in path {
        let obj = cur.as_object_mut().expect("object");
        cur = obj.entry((*key).to_string()).or_insert_with(|| json!({}));
        if !cur.is_object() {
            *cur = json!({});
        }
    }
}

fn json_string_vec(v: Option<&Value>) -> Vec<String> {
    v.and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Deserialize)]
pub struct CredentialsRequest {
    pub username: String,
    pub password: String,
}

pub async fn signup(State(state): State<Arc<PortalState>>, req: Request) -> Response {
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let Ok(body) = serde_json::from_slice::<CredentialsRequest>(&bytes) else {
        return unprocessable("invalid signup payload");
    };
    if std::env::var("PORTAL_SIGNUP_ENABLED").ok().as_deref() != Some("1") {
        return forbidden("signup disabled");
    }
    if body.username.trim().is_empty() || body.password.is_empty() {
        return unprocessable("username and password required");
    }
    let tenant_id = format!("t_{}", body.username);
    match state
        .auth
        .create_user(&body.username, &body.password, &tenant_id, None)
        .await
    {
        Ok(_) => Json(json!({"status": "success"})).into_response(),
        Err(StoreError::Conflict(_)) => bad_request("user already exists"),
        Err(e) => api_error(e),
    }
}

async fn issue_token_pair(
    state: &PortalState,
    username: &str,
    tenant_id: &str,
    family_id: &str,
) -> Result<TokenResponse, Response> {
    let access = create_portal_access_token(
        &state.jwt_secret,
        &state.jwt_alg,
        &state.jwt_audience,
        username,
        tenant_id,
        state.jwt_expires_in_s,
    )
    .map_err(api_error)?;
    let refresh = state
        .auth
        .issue_refresh(username, tenant_id, family_id)
        .await
        .map_err(api_error)?;
    Ok(TokenResponse {
        access_token: access,
        refresh_token: refresh,
        expires_in: state.jwt_expires_in_s,
    })
}

pub async fn login(State(state): State<Arc<PortalState>>, req: Request) -> Response {
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let Ok(body) = serde_json::from_slice::<CredentialsRequest>(&bytes) else {
        return unprocessable("invalid login payload");
    };
    match state
        .auth
        .authenticate(&body.username, &body.password)
        .await
    {
        Ok(Some(user)) => {
            let mut fam = [0u8; 16];
            rand::rngs::OsRng.fill_bytes(&mut fam);
            let family_id = hex::encode(fam);
            match issue_token_pair(&state, &user.username, &user.tenant_id, &family_id).await {
                Ok(tokens) => {
                    let cookies = cookie_headers(
                        &tokens.access_token,
                        &tokens.refresh_token,
                        tokens.expires_in,
                        state.is_production,
                    );
                    (cookies, Json(tokens)).into_response()
                }
                Err(resp) => resp,
            }
        }
        Ok(None) => unauth("Invalid credentials"),
        Err(e) => api_error(e),
    }
}

pub async fn token_refresh(State(state): State<Arc<PortalState>>, req: Request) -> Response {
    let headers = req.headers().clone();
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let body_token = if bytes.is_empty() {
        None
    } else {
        serde_json::from_slice::<Value>(&bytes).ok().and_then(|v| {
            v.get("refresh_token")
                .and_then(|x| x.as_str())
                .map(str::to_string)
        })
    };
    let refresh_token = body_token.or_else(|| cookie_value(&headers, "portal_refresh_token"));
    let Some(rt) = refresh_token else {
        return unauth("Missing refresh token");
    };
    let rec = match state.auth.validate_and_rotate_refresh(&rt).await {
        Ok(r) => r,
        Err(e) => return unauth(&e.to_string()),
    };
    match issue_token_pair(&state, &rec.username, &rec.tenant_id, &rec.family_id).await {
        Ok(tokens) => {
            let cookies = cookie_headers(
                &tokens.access_token,
                &tokens.refresh_token,
                tokens.expires_in,
                state.is_production,
            );
            (cookies, Json(tokens)).into_response()
        }
        Err(resp) => resp,
    }
}

pub async fn logout(State(state): State<Arc<PortalState>>, req: Request) -> Response {
    let headers = req.headers().clone();
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let body_rt = serde_json::from_slice::<Value>(&bytes).ok().and_then(|v| {
        v.get("refresh_token")
            .and_then(|x| x.as_str())
            .map(str::to_string)
    });
    if let Some(rt) = body_rt.or_else(|| cookie_value(&headers, "portal_refresh_token")) {
        if let Ok(rec) = state.auth.validate_and_rotate_refresh(&rt).await {
            let _ = state.auth.revoke_refresh_family(&rec.family_id).await;
        }
    }
    (clear_cookie_headers(), Json(json!({"status": "success"}))).into_response()
}

pub async fn password_change(State(state): State<Arc<PortalState>>, req: Request) -> Response {
    let headers = req.headers().clone();
    let id = match identity(&state, &headers).await {
        Ok(i) => i,
        Err(r) => return r,
    };
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return unprocessable("invalid body");
    };
    let cur = val
        .get("current_password")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let new_pw = val
        .get("new_password")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if new_pw.len() < 8 {
        return unprocessable("new_password must be at least 8 characters");
    }
    match state.auth.authenticate(&id.sub, cur).await {
        Ok(Some(_)) => {}
        _ => return unauth("Invalid current password"),
    }
    if let Err(e) = state.auth.update_password(&id.sub, new_pw).await {
        return api_error(e);
    }
    let _ = state.auth.revoke_refresh_tokens_for_user(&id.sub).await;
    Json(json!({"status": "success"})).into_response()
}

pub async fn me(State(state): State<Arc<PortalState>>, headers: HeaderMap) -> Response {
    let id = match identity(&state, &headers).await {
        Ok(i) => i,
        Err(r) => return r,
    };
    let user = state.auth.get_user(&id.sub).await.ok().flatten();
    let created_at = user.map(|u| amf_store::iso_from_ts(u.created_at as f64));
    let email = if id.sub.contains('@') {
        id.sub.clone()
    } else {
        format!("{}@local", id.sub)
    };
    Json(PortalMeResponse {
        id: id.sub,
        email,
        role: id.role,
        created_at,
    })
    .into_response()
}

static TOOLS_DISCOVERY_CACHE: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<String, (Value, f64)>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

pub async fn list_tools(State(state): State<Arc<PortalState>>, req: Request) -> Response {
    let headers = req.headers().clone();
    let (id, ws) = match workspace_and_identity(&state, &headers, false).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let refresh = req
        .uri()
        .query()
        .unwrap_or("")
        .split('&')
        .any(|kv| matches!(kv, "refresh=true" | "refresh=1"));
    let key = format!("{}:{ws}", id.tenant_id);
    let mut cache = TOOLS_DISCOVERY_CACHE.lock();
    let now = amf_store::now_ts_s();
    let cached_entry = cache.get(&key).cloned();
    let is_fresh = cached_entry
        .as_ref()
        .map(|(_, ts)| now - *ts <= 300.0)
        .unwrap_or(false);
    if refresh {
        cache.insert(key.clone(), (json!({}), now));
    }
    let _ = is_fresh;
    let (payload, ts, cached) = match cache.get(&key) {
        Some((p, ts)) => (p.clone(), *ts, true),
        None => (json!({}), 0.0, false),
    };
    Json(json!({
        "status": "success",
        "data": payload,
        "tools_by_namespace": payload,
        "warning": null,
        "discovery": {
            "cached": cached,
            "updated_at": if cached { Value::String(amf_store::iso_from_ts(ts)) } else { Value::Null },
            "stale": false,
            "refresh_required": !cached,
        }
    }))
    .into_response()
}

pub async fn tools_status(State(state): State<Arc<PortalState>>, headers: HeaderMap) -> Response {
    let (id, ws) = match workspace_and_identity(&state, &headers, false).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let cfg = state.config.load().await.unwrap_or_else(|_| json!({}));
    let policy = amf_store::tool_policy_in_config(&cfg, &id.tenant_id, &ws);
    let env_names = [
        "AGENT_MEMORY_MCP_SERVERS",
        "AGENT_MEMORY_MCP_STDIO",
        "MCP_STDIO_COMMAND",
        "MCP_STDIO_ARGS",
        "MCP_NAMESPACE",
        "MCP_ENABLED",
    ];
    let mut env_map = Map::new();
    for name in env_names {
        let set = std::env::var(name)
            .ok()
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);
        env_map.insert(name.into(), Value::Bool(set));
    }
    let env_configured = [
        "AGENT_MEMORY_MCP_SERVERS",
        "AGENT_MEMORY_MCP_STDIO",
        "MCP_STDIO_COMMAND",
    ]
    .iter()
    .any(|k| env_map.get(*k).and_then(|v| v.as_bool()).unwrap_or(false));
    let saved_mcp = cfg
        .get("tenant_workspace_mcp")
        .and_then(|v| v.get(&id.tenant_id))
        .and_then(|v| v.get(&ws))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let workspace_saved = has_workspace_mcp_connection(&saved_mcp);
    let secrets_status = secret_names_map(&cfg, &id.tenant_id, &ws);
    let secrets_any = secrets_status
        .as_object()
        .map(|m| !m.is_empty())
        .unwrap_or(false);
    Json(json!({
        "status": "success",
        "data": {
            "workspace_configured": workspace_saved,
            "workspace_saved": workspace_saved,
            "workspace_applied": false,
            "env_configured": env_configured,
            "configured": workspace_saved || env_configured,
            "env": Value::Object(env_map),
            "workspace_secrets_configured": secrets_any,
            "workspace_secrets": secrets_status,
            "policy": policy,
            "tool_inventory_cached": false,
            "tool_inventory_updated_at": null,
            "tool_inventory_stale": false,
            "tool_inventory_refresh_required": true,
        },
        "tools": [],
    }))
    .into_response()
}

fn has_workspace_mcp_connection(mcp: &Value) -> bool {
    for field in ["mcp_servers_json", "mcp_stdio_json"] {
        if let Some(raw) = mcp.get(field).and_then(|v| v.as_str()) {
            if !raw.trim().is_empty() {
                if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(raw) {
                    if arr.iter().any(|s| {
                        !s.get("command")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .is_empty()
                            || !s
                                .get("url")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .is_empty()
                    }) {
                        return true;
                    }
                } else {
                    return true;
                }
            }
        }
    }
    if let Some(raw) = mcp.get("mcp_stdio_json").and_then(|v| v.as_str()) {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) {
            if !obj
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .is_empty()
            {
                return true;
            }
        }
    }
    mcp.get("mcp_http_url")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
}

fn custom_agents_in_cfg(cfg: &Value, tenant: &str, ws: &str) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    if let Some(map) = cfg
        .get("custom_agents")
        .and_then(|v| v.get(tenant))
        .and_then(|v| v.as_object())
    {
        if let Some(by_ws) = map.get(ws).and_then(|v| v.as_object()) {
            for (k, v) in by_ws {
                if v.is_object() {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
        for (k, v) in map {
            if let Some(obj) = v.as_object() {
                let is_nested_ws = obj
                    .values()
                    .next()
                    .map(|val| val.is_object() && obj.get("id").is_none())
                    .unwrap_or(false);
                let ws_match = obj
                    .get("workspace_id")
                    .and_then(|w| w.as_str())
                    .map(|w| w == ws)
                    .unwrap_or(true);
                if !is_nested_ws && ws_match {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
    }
    out
}

pub async fn list_agents(State(state): State<Arc<PortalState>>, headers: HeaderMap) -> Response {
    let (id, ws) = match workspace_and_identity(&state, &headers, false).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let cfg = state.config.load().await.unwrap_or_else(|_| json!({}));
    let mut agents = json!({
        "code-assistant": {"id": "code-assistant", "name": "code-assistant", "spec": "agent_runtime.product.templates.code_assistant:CodeAssistantDemoAgent", "custom": false, "tools": []},
        "pm-minimal": {"id": "pm-minimal", "name": "pm-minimal", "spec": "agent_runtime.product.templates.minimal_demo:MyBusinessAgent", "custom": false, "tools": []},
    });
    if let Some(obj) = agents.as_object_mut() {
        for (k, v) in custom_agents_in_cfg(&cfg, &id.tenant_id, &ws) {
            let mut merged = v.as_object().cloned().unwrap_or_default();
            merged.insert("id".into(), json!(k));
            merged.entry("name".to_string()).or_insert_with(|| json!(k));
            merged.insert("custom".into(), json!(true));
            merged
                .entry("tools".to_string())
                .or_insert_with(|| json!([]));
            obj.insert(k, Value::Object(merged));
        }
    }
    Json(json!({"status": "success", "agents": agents})).into_response()
}

pub async fn upsert_agent(State(state): State<Arc<PortalState>>, req: Request) -> Response {
    let headers = req.headers().clone();
    let (id, ws) = match workspace_and_identity(&state, &headers, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let Ok(body) = serde_json::from_slice::<Value>(&bytes) else {
        return unprocessable("invalid body");
    };
    let agent_id = body
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if agent_id.is_empty() {
        return bad_request("agent id is required");
    }
    if let Some(bws) = body.get("workspace_id").and_then(|v| v.as_str()) {
        if !bws.is_empty() && bws != ws {
            return bad_request("workspace_id in request body must match x-workspace-id");
        }
    }
    let tenant = id.tenant_id.clone();
    let ws_c = ws.clone();
    let aid = agent_id.clone();
    let body_c = body.clone();
    let updated = state
        .config
        .update(Box::new(move |cfg| {
            let now = amf_store::iso_from_ts(amf_store::now_ts_s());
            let existing_created = custom_agents_in_cfg(cfg, &tenant, &ws_c)
                .get(&aid)
                .and_then(|v| v.get("created_at").and_then(|t| t.as_str()))
                .map(str::to_string)
                .unwrap_or_else(|| now.clone());
            let entry = json!({
                "id": aid,
                "name": body_c.get("name").and_then(|v| v.as_str()).unwrap_or(&aid),
                "description": body_c.get("description").cloned().unwrap_or(Value::Null),
                "system_prompt": body_c.get("system_prompt").cloned().unwrap_or(Value::Null),
                "tools": body_c.get("tools").cloned().unwrap_or_else(|| json!([])),
                "workspace_id": ws_c,
                "created_at": existing_created,
                "updated_at": now,
            });
            ensure_nested(cfg, &["custom_agents", &tenant, &ws_c, &aid]);
            cfg["custom_agents"][&tenant][&ws_c][&aid] = entry;
        }))
        .await;
    match updated {
        Ok(cfg) => {
            let saved = custom_agents_in_cfg(&cfg, &id.tenant_id, &ws)
                .get(&agent_id)
                .cloned()
                .unwrap_or(body);
            Json(json!({"status": "success", "data": saved})).into_response()
        }
        Err(e) => api_error(e),
    }
}

pub async fn delete_agent(
    State(state): State<Arc<PortalState>>,
    Path(agent_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (id, ws) = match workspace_and_identity(&state, &headers, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let cfg_before = state.config.load().await.unwrap_or_else(|_| json!({}));
    let existed = custom_agents_in_cfg(&cfg_before, &id.tenant_id, &ws).contains_key(&agent_id);
    if !existed {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "agent not found"})),
        )
            .into_response();
    }
    let tenant = id.tenant_id.clone();
    let res = state
        .config
        .update(Box::new(move |cfg| {
            if let Some(map) = cfg
                .get_mut("custom_agents")
                .and_then(|v| v.get_mut(&tenant))
                .and_then(|v| v.get_mut(&ws))
                .and_then(|v| v.as_object_mut())
            {
                map.remove(&agent_id);
            }
        }))
        .await;
    match res {
        Ok(_) => Json(json!({"status": "success"})).into_response(),
        Err(e) => api_error(e),
    }
}

pub async fn get_tool_policy(
    State(state): State<Arc<PortalState>>,
    headers: HeaderMap,
) -> Response {
    let (id, ws) = match workspace_and_identity(&state, &headers, false).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    match state.config.get_tool_policy(&id.tenant_id, &ws).await {
        Ok(p) => Json(json!({"status": "success", "data": p})).into_response(),
        Err(e) => api_error(e),
    }
}

pub async fn set_tool_policy(State(state): State<Arc<PortalState>>, req: Request) -> Response {
    let headers = req.headers().clone();
    let (id, ws) = match workspace_and_identity(&state, &headers, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return unprocessable("invalid body");
    };
    let policy = ToolPolicy {
        allowlist: json_string_vec(val.get("allowlist")),
        denylist: json_string_vec(val.get("denylist")),
        overrides: val
            .get("overrides")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default(),
    };
    match state
        .config
        .set_tool_policy(&id.tenant_id, &ws, &policy)
        .await
    {
        Ok(()) => Json(json!({"status": "success", "data": policy})).into_response(),
        Err(e) => api_error(e),
    }
}

pub async fn get_workspace_config(
    State(state): State<Arc<PortalState>>,
    headers: HeaderMap,
) -> Response {
    let (id, ws) = match workspace_and_identity(&state, &headers, false).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let cfg = state.config.load().await.unwrap_or_else(|_| json!({}));
    let prompt = cfg
        .get("tenant_workspace_system_prompts")
        .and_then(|v| v.get(&id.tenant_id))
        .and_then(|v| v.get(&ws))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let mcp = cfg
        .get("tenant_workspace_mcp")
        .and_then(|v| v.get(&id.tenant_id))
        .and_then(|v| v.get(&ws))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let secrets = secret_names_map(&cfg, &id.tenant_id, &ws);
    Json(json!({"status": "success", "data": {
        "tenant_id": id.tenant_id,
        "workspace_id": ws,
        "system_prompt": prompt,
        "mcp": mcp,
        "mcp_secrets": secrets,
    }}))
    .into_response()
}

fn secret_names_map(cfg: &Value, tenant: &str, ws: &str) -> Value {
    let keys: Vec<String> = cfg
        .get("tenant_workspace_mcp_secrets")
        .and_then(|v| v.get(tenant))
        .and_then(|v| v.get(ws))
        .and_then(|v| v.as_object())
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    let mut obj = Map::new();
    for k in keys {
        obj.insert(k, Value::Bool(true));
    }
    Value::Object(obj)
}

static SECRET_NAME_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"^[A-Za-z_][A-Za-z0-9_]{0,127}$").unwrap());
static SECRET_SUFFIX_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)(^|_)(API_KEY|ACCESS_TOKEN|TOKEN|SECRET|PASSWORD|PRIVATE_KEY|ACCESS_KEY)$",
    )
    .unwrap()
});
static SECRET_PLACEHOLDER_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"^\$\{[A-Za-z_][A-Za-z0-9_]{0,127}\}$").unwrap()
});
static SECRET_LIKE_VALUE_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)\b(Bearer\s+)?(sk-[A-Za-z0-9_-]{8,}|[A-Za-z0-9_-]{24,})\b").unwrap()
});

fn valid_secret_name(name: &str) -> bool {
    SECRET_NAME_RE.is_match(name)
}

fn should_extract_secret(name: &str, value: &str) -> bool {
    let upper = name.trim().to_ascii_uppercase();
    let val = value.trim();
    !val.is_empty()
        && SECRET_NAME_RE.is_match(&upper)
        && (SECRET_SUFFIX_RE.is_match(&upper)
            || matches!(upper.as_str(), "AUTHORIZATION" | "X_API_KEY" | "API_KEY")
            || SECRET_LIKE_VALUE_RE.is_match(val))
        && !SECRET_PLACEHOLDER_RE.is_match(val)
}

fn extract_inline_workspace_mcp_secrets(
    mut entry: Map<String, Value>,
) -> (Map<String, Value>, BTreeMap<String, String>) {
    fn visit(v: &Value, values: &mut BTreeMap<String, String>) -> (Value, bool) {
        match v {
            Value::Array(arr) => {
                let mut changed = false;
                let next: Vec<Value> = arr
                    .iter()
                    .map(|item| {
                        let (nv, ch) = visit(item, values);
                        changed |= ch;
                        nv
                    })
                    .collect();
                if changed {
                    (Value::Array(next), true)
                } else {
                    (v.clone(), false)
                }
            }
            Value::Object(map) => {
                let mut changed = false;
                let mut next = Map::new();
                for (k, rv) in map {
                    if let Some(s) = rv.as_str() {
                        if should_extract_secret(k, s) {
                            let secret_name = k.trim().to_ascii_uppercase();
                            values.insert(secret_name.clone(), s.trim().to_string());
                            next.insert(k.clone(), Value::String(format!("${{{secret_name}}}")));
                            changed = true;
                            continue;
                        }
                    }
                    let (nv, ch) = visit(rv, values);
                    next.insert(k.clone(), nv);
                    changed |= ch;
                }
                if changed {
                    (Value::Object(next), true)
                } else {
                    (v.clone(), false)
                }
            }
            _ => (v.clone(), false),
        }
    }

    let mut values = BTreeMap::new();
    for field in [
        "mcp_servers_json",
        "mcp_stdio_json",
        "mcp_http_headers_json",
    ] {
        let raw = entry
            .get(field)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if raw.is_empty() {
            continue;
        }
        if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
            let (next_val, changed) = visit(&parsed, &mut values);
            if changed {
                if let Ok(formatted) = serde_json::to_string_pretty(&next_val) {
                    entry.insert(field.into(), Value::String(formatted));
                }
            }
        }
    }
    (entry, values)
}

pub async fn set_workspace_config(State(state): State<Arc<PortalState>>, req: Request) -> Response {
    let headers = req.headers().clone();
    let (id, ws) = match workspace_and_identity(&state, &headers, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return unprocessable("invalid body");
    };
    let prompt = val
        .get("system_prompt")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let mcp_in = val.get("mcp").and_then(|v| v.as_object());
    let pick = |name: &str| {
        val.get(name)
            .cloned()
            .or_else(|| mcp_in.and_then(|m| m.get(name)).cloned())
            .unwrap_or(Value::Null)
    };
    let mut entry = Map::new();
    for f in [
        "mcp_servers_json",
        "mcp_stdio_json",
        "mcp_http_url",
        "mcp_http_namespace",
        "mcp_http_headers_json",
    ] {
        entry.insert(f.into(), pick(f));
    }
    let (sanitized_entry, inline_values) = extract_inline_workspace_mcp_secrets(entry);
    let entry_val = Value::Object(sanitized_entry);
    let t = id.tenant_id.clone();
    let w = ws.clone();
    let p = prompt.clone();
    let e = entry_val.clone();
    let key = match amf_store::secrets_key_from_env_pub(state.is_production) {
        Ok(k) => k,
        Err(err) => return api_error(err),
    };
    let inline_encrypted: Vec<(String, Value)> = inline_values
        .into_iter()
        .map(|(k, v)| (k, amf_store::encrypt_secret_string(&v, &key)))
        .collect();
    let res = state
        .config
        .update(Box::new(move |cfg| {
            ensure_nested(cfg, &["tenant_workspace_mcp", &t, &w]);
            cfg["tenant_workspace_mcp"][&t][&w] = e;
            if let Some(sp) = p {
                ensure_nested(cfg, &["tenant_workspace_system_prompts", &t, &w]);
                cfg["tenant_workspace_system_prompts"][&t][&w] = Value::String(sp);
            }
            if !inline_encrypted.is_empty() {
                ensure_nested(cfg, &["tenant_workspace_mcp_secrets", &t, &w]);
                if let Some(slot) = cfg["tenant_workspace_mcp_secrets"][&t][&w].as_object_mut() {
                    for (k, v) in inline_encrypted {
                        slot.insert(k, v);
                    }
                }
            }
        }))
        .await;
    match res {
        Ok(_) => Json(json!({
            "status": "success",
            "data": {
                "tenant_id": id.tenant_id,
                "workspace_id": ws,
                "saved": {"system_prompt": prompt, "mcp": entry_val},
                "note": "MCP config saved. Call /portal/v1/workspace/apply to activate (starts MCP server processes in gateway).",
            }
        }))
        .into_response(),
        Err(err) => api_error(err),
    }
}

pub async fn get_workspace_secrets(
    State(state): State<Arc<PortalState>>,
    headers: HeaderMap,
) -> Response {
    let (id, ws) = match workspace_and_identity(&state, &headers, false).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let cfg = state.config.load().await.unwrap_or_else(|_| json!({}));
    let configured = secret_names_map(&cfg, &id.tenant_id, &ws);
    let mut names: Vec<String> = configured
        .as_object()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    names.sort();
    Json(json!({"status": "success", "data": {
        "tenant_id": id.tenant_id, "workspace_id": ws, "configured": configured, "names": names
    }}))
    .into_response()
}

pub async fn set_workspace_secrets(
    State(state): State<Arc<PortalState>>,
    req: Request,
) -> Response {
    let headers = req.headers().clone();
    let (id, ws) = match workspace_and_identity(&state, &headers, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return unprocessable("invalid body");
    };
    let key = match amf_store::secrets_key_from_env_pub(state.is_production) {
        Ok(k) => k,
        Err(e) => return api_error(e),
    };
    let values = val
        .get("values")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let clear = json_string_vec(val.get("clear"));
    for name in values.keys() {
        if !valid_secret_name(name) {
            return bad_request(
                "secret names must be environment-style identifiers such as NEON_API_KEY",
            );
        }
    }
    for name in &clear {
        if !valid_secret_name(name) {
            return bad_request(
                "secret names must be environment-style identifiers such as NEON_API_KEY",
            );
        }
    }
    for v in values.values() {
        if let Some(s) = v.as_str() {
            if s.len() > 8192 {
                return bad_request("secret value is too large");
            }
        }
    }
    let t = id.tenant_id.clone();
    let w = ws.clone();
    let res = state
        .config
        .update(Box::new(move |cfg| {
            ensure_nested(cfg, &["tenant_workspace_mcp_secrets", &t, &w]);
            if let Some(slot) = cfg["tenant_workspace_mcp_secrets"][&t][&w].as_object_mut() {
                for name in clear {
                    slot.remove(&name);
                }
                for (k, v) in values {
                    if let Some(s) = v.as_str() {
                        if !s.trim().is_empty() {
                            slot.insert(k, amf_store::encrypt_secret_string(s, &key));
                        }
                    }
                }
            }
        }))
        .await;
    match res {
        Ok(cfg) => {
            let configured = secret_names_map(&cfg, &id.tenant_id, &ws);
            let mut names: Vec<String> = configured
                .as_object()
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            names.sort();
            Json(json!({"status": "success", "data": {
                "tenant_id": id.tenant_id, "workspace_id": ws, "configured": configured, "names": names
            }}))
            .into_response()
        }
        Err(e) => api_error(e),
    }
}

pub async fn apply_workspace_config(
    State(state): State<Arc<PortalState>>,
    headers: HeaderMap,
) -> Response {
    let Ok((_id, ws)) = workspace_and_identity(&state, &headers, true).await else {
        return unauthorized_fallback();
    };
    Json(json!({"status": "success", "data": {"workspace_id": ws, "namespaces": []}}))
        .into_response()
}

fn unauthorized_fallback() -> Response {
    unauth("Unauthorized")
}

pub async fn memory_read(State(state): State<Arc<PortalState>>, req: Request) -> Response {
    proxy_portal_memory(&state, "/v1/memory/read", req, false).await
}

pub async fn memory_stats(State(state): State<Arc<PortalState>>, req: Request) -> Response {
    let headers = req.headers().clone();
    let (id, ws) = match workspace_and_identity(&state, &headers, false).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let body_in: Value = if bytes.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}))
    };
    let target_url =
        match resolve_memory_url(&state, body_in.get("memory_url").and_then(|v| v.as_str())) {
            Ok(u) => u,
            Err(r) => return r,
        };
    let body = json!({"tenant_id": id.tenant_id, "workspace_id": ws});
    proxy_json(
        &target_url,
        "/v1/memory/stats",
        body,
        headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
        headers.get(header::COOKIE).and_then(|v| v.to_str().ok()),
    )
    .await
}

pub async fn memory_index_rebuild(State(state): State<Arc<PortalState>>, req: Request) -> Response {
    let headers = req.headers().clone();
    let (id, ws) = match workspace_and_identity(&state, &headers, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let body_in: Value = if bytes.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}))
    };
    let target_url =
        match resolve_memory_url(&state, body_in.get("memory_url").and_then(|v| v.as_str())) {
            Ok(u) => u,
            Err(r) => return r,
        };
    let body = json!({"tenant_id": id.tenant_id, "workspace_id": ws});
    proxy_json(
        &target_url,
        "/v1/memory/index/rebuild",
        body,
        headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
        headers.get(header::COOKIE).and_then(|v| v.to_str().ok()),
    )
    .await
}

fn normalize_base(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_ascii_lowercase()
}

fn resolve_memory_url(state: &PortalState, requested: Option<&str>) -> Result<String, Response> {
    let configured = normalize_base(&state.default_memory_service_url);
    let Some(raw) = requested.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(configured);
    };
    let parsed = match reqwest::Url::parse(raw) {
        Ok(u)
            if matches!(u.scheme(), "http" | "https")
                && u.host_str().is_some()
                && u.username().is_empty()
                && u.password().is_none() =>
        {
            u
        }
        _ => return Err(bad_request("Invalid memory_url")),
    };
    let mut norm = format!(
        "{}://{}",
        parsed.scheme(),
        parsed.host_str().unwrap_or("").to_ascii_lowercase()
    );
    if let Some(port) = parsed.port() {
        norm.push_str(&format!(":{port}"));
    }
    let path = parsed.path().trim_end_matches('/');
    if !path.is_empty() {
        norm.push_str(path);
    }
    let norm = normalize_base(&norm);
    if norm != configured
        && !state
            .memory_url_allowlist
            .iter()
            .any(|a| normalize_base(a) == norm)
    {
        return Err(bad_request(
            "memory_url override is not allowed. Configure MEMORY_SERVICE_URL on the gateway or add the exact URL to AGENT_GATEWAY_MEMORY_URL_ALLOWLIST.",
        ));
    }
    Ok(norm)
}

async fn proxy_portal_memory(
    state: &PortalState,
    path: &str,
    req: Request,
    _admin: bool,
) -> Response {
    let headers = req.headers().clone();
    let (id, ws) = match workspace_and_identity(state, &headers, false).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let bytes = axum::body::to_bytes(req.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let mut val: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
    let target_url = match resolve_memory_url(state, val.get("memory_url").and_then(|v| v.as_str()))
    {
        Ok(u) => u,
        Err(r) => return r,
    };
    if let Some(obj) = val.as_object_mut() {
        obj.remove("memory_url");
        obj.insert("tenant_id".into(), json!(id.tenant_id));
        obj.insert("workspace_id".into(), json!(ws));
        let tier = obj
            .get("tier")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(tier.as_str(), "preferences" | "stm" | "wm") {
            let req_user = obj
                .get("user_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if !req_user.is_empty() && req_user != id.sub && id.role != "admin" {
                return forbidden("preference user scope denied");
            }
            obj.insert(
                "user_id".into(),
                json!(if req_user.is_empty() {
                    id.sub.clone()
                } else {
                    req_user
                }),
            );
        }
    }
    proxy_json(
        &target_url,
        path,
        val,
        headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
        headers.get(header::COOKIE).and_then(|v| v.to_str().ok()),
    )
    .await
}

async fn proxy_json(
    target_base: &str,
    path: &str,
    body: Value,
    auth_hdr: Option<&str>,
    cookie_hdr: Option<&str>,
) -> Response {
    let url = format!("{}{}", target_base.trim_end_matches('/'), path);
    let client = reqwest::Client::new();
    let mut r = client.post(&url).json(&body);
    // Forward user JWT (Bearer or portal_access_token cookie) so PR #2's auth_middleware
    // derives tenant/workspace/user scope from the token instead of service-key rules.
    if let Some(h) = auth_hdr {
        r = r.header("authorization", h);
    } else if let Some(c) = cookie_hdr {
        r = r.header("cookie", c);
    }
    if let Some(ws) = body.get("workspace_id").and_then(|v| v.as_str()) {
        if !ws.is_empty() {
            r = r.header("x-workspace-id", ws);
        }
    }
    match r.send().await {
        Ok(resp) => {
            let status = resp.status();
            let bytes = resp.bytes().await.unwrap_or_default();
            (
                StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
                [(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                )],
                bytes,
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"detail": e.to_string()})),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub struct MonitoringMetricsQuery {
    pub workspace_id: Option<String>,
    pub metric_type: Option<String>,
    pub time_range: Option<String>,
    pub limit: Option<usize>,
    pub tenant_id: Option<String>,
}

pub async fn monitoring_metrics(
    State(state): State<Arc<PortalState>>,
    Query(q): Query<MonitoringMetricsQuery>,
    headers: HeaderMap,
) -> Response {
    let (id, ws) = match workspace_and_identity(&state, &headers, false).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let ws = q.workspace_id.unwrap_or(ws);
    let tenant = match assert_tenant_scope(&id, q.tenant_id.as_deref().unwrap_or(&id.tenant_id)) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let metric_type = q.metric_type.unwrap_or_default().to_ascii_lowercase();
    let name_filter = match metric_type.as_str() {
        "cpu" => Some("system.cpu".to_string()),
        "memory" => Some("system.memory".to_string()),
        "storage" => Some("system.storage".to_string()),
        _ => None,
    };
    let mut points = state
        .obs
        .query_metrics(&MetricQuery {
            tenant_id: tenant,
            workspace_id: Some(ws),
            limit: q.limit.unwrap_or(200).max(1),
            name: name_filter,
        })
        .await
        .unwrap_or_default();
    let window_s: Option<f64> = match q.time_range.unwrap_or_default().as_str() {
        "1h" => Some(3600.0),
        "24h" => Some(86400.0),
        "7d" => Some(604800.0),
        _ => None,
    };
    if let Some(w) = window_s {
        let cutoff = amf_store::now_ts_s() - w;
        points.retain(|p| p.ts_s >= cutoff);
    }
    let unit = match metric_type.as_str() {
        "cpu" => "percent",
        "memory" => "mb",
        "storage" => "gb",
        _ => "unit",
    };
    let metrics: Vec<Value> = points
        .into_iter()
        .map(|p| json!({"timestamp": amf_store::iso_from_ts(p.ts_s), "value": p.value, "unit": unit}))
        .collect();
    let total = metrics.len();
    Json(json!({"metrics": metrics, "total": total})).into_response()
}

#[derive(Deserialize)]
pub struct MonitoringAuditQuery {
    pub page: Option<usize>,
    pub limit: Option<usize>,
    pub action: Option<String>,
    pub user_id: Option<String>,
    pub workspace_id: Option<String>,
    pub tenant_id: Option<String>,
}

async fn query_audit_entries(
    state: &PortalState,
    headers: &HeaderMap,
    q: &MonitoringAuditQuery,
) -> Result<(Vec<Value>, usize), Response> {
    let (id, ws_hdr) = workspace_and_identity(state, headers, false).await?;
    let ws = q.workspace_id.clone().unwrap_or(ws_hdr);
    let tenant = assert_tenant_scope(&id, q.tenant_id.as_deref().unwrap_or(&id.tenant_id))?;
    let events = state
        .obs
        .query_audit_all(&AuditQuery {
            tenant_id: tenant,
            workspace_id: Some(ws),
            limit: 1_000_000,
            action: q.action.clone(),
            actor: q.user_id.clone(),
        })
        .await
        .unwrap_or_default();
    let total = events.len();
    let page = q.page.unwrap_or(1).max(1);
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    let start = (page - 1) * limit;
    let audits: Vec<Value> = events
        .into_iter()
        .skip(start)
        .take(limit)
        .enumerate()
        .map(|(i, e)| {
            json!({
                "id": format!("{}-{i}", e.ts_s as i64),
                "user_id": e.actor,
                "action": e.action,
                "resource": e.resource,
                "timestamp": amf_store::iso_from_ts(e.ts_s),
                "metadata": e.detail.map(|d| amf_store::redact_value(&Value::Object(d), 5000)),
            })
        })
        .collect();
    Ok((audits, total))
}

pub async fn monitoring_audit(
    State(state): State<Arc<PortalState>>,
    Query(q): Query<MonitoringAuditQuery>,
    headers: HeaderMap,
) -> Response {
    match query_audit_entries(&state, &headers, &q).await {
        Ok((audits, total)) => Json(json!({"audits": audits, "total": total})).into_response(),
        Err(r) => r,
    }
}

pub async fn monitoring_metrics_export(
    State(state): State<Arc<PortalState>>,
    Query(q): Query<MonitoringMetricsQuery>,
    headers: HeaderMap,
) -> Response {
    let (id, ws_hdr) = match workspace_and_identity(&state, &headers, false).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let ws = q.workspace_id.unwrap_or(ws_hdr);
    let tenant = match assert_tenant_scope(&id, q.tenant_id.as_deref().unwrap_or(&id.tenant_id)) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let name_filter = match q
        .metric_type
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "cpu" => Some("system.cpu".to_string()),
        "memory" => Some("system.memory".to_string()),
        "storage" => Some("system.storage".to_string()),
        _ => None,
    };
    let metric_type = q.metric_type.unwrap_or_default().to_ascii_lowercase();
    let unit = match metric_type.as_str() {
        "cpu" => "percent",
        "memory" => "mb",
        "storage" => "gb",
        _ => "unit",
    };
    let points = state
        .obs
        .query_metrics(&MetricQuery {
            tenant_id: tenant,
            workspace_id: Some(ws),
            limit: q.limit.unwrap_or(2000).max(1),
            name: name_filter,
        })
        .await
        .unwrap_or_default();
    let mut csv = String::from("timestamp,value,unit\n");
    for p in points {
        csv.push_str(&format!(
            "{},{},{}\n",
            amf_store::iso_from_ts(p.ts_s),
            p.value,
            unit
        ));
    }
    csv_response(csv, "metrics.csv")
}

pub async fn monitoring_audit_export(
    State(state): State<Arc<PortalState>>,
    Query(q): Query<MonitoringAuditQuery>,
    headers: HeaderMap,
) -> Response {
    let (id, ws_hdr) = match workspace_and_identity(&state, &headers, false).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let ws = q.workspace_id.unwrap_or(ws_hdr);
    let tenant = match assert_tenant_scope(&id, q.tenant_id.as_deref().unwrap_or(&id.tenant_id)) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let events = state
        .obs
        .query_audit_all(&AuditQuery {
            tenant_id: tenant,
            workspace_id: Some(ws),
            limit: 1_000_000,
            action: q.action,
            actor: q.user_id,
        })
        .await
        .unwrap_or_default();
    let mut csv = String::from("timestamp,user_id,action,resource\n");
    for e in events.into_iter() {
        csv.push_str(&format!(
            "{},{},{},{}\n",
            amf_store::iso_from_ts(e.ts_s),
            csv_escape(&e.actor),
            csv_escape(&e.action),
            csv_escape(&e.resource)
        ));
    }
    csv_response(csv, "audit.csv")
}

fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn csv_response(body: String, filename: &str) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("text/csv")),
            (
                header::CONTENT_DISPOSITION,
                HeaderValue::from_str(&format!("attachment; filename={filename}"))
                    .unwrap_or_else(|_| HeaderValue::from_static("attachment")),
            ),
        ],
        body,
    )
        .into_response()
}

#[derive(Deserialize)]
pub struct UsageQueryParams {
    pub tenant_id: Option<String>,
    pub workspace_id: Option<String>,
    pub user_id: Option<String>,
    pub month: Option<String>,
}

pub async fn admin_usage(
    State(state): State<Arc<PortalState>>,
    Query(params): Query<UsageQueryParams>,
    headers: HeaderMap,
) -> Response {
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let target_tenant =
        match assert_tenant_scope(&id, params.tenant_id.as_deref().unwrap_or(&id.tenant_id)) {
            Ok(t) => t,
            Err(r) => return r,
        };
    let rows = state
        .usage
        .list_usage_summary(&UsageQuery {
            tenant_id: target_tenant.clone(),
            workspace_id: params.workspace_id.clone(),
            user_id: params.user_id.clone(),
            month: params.month.clone(),
        })
        .await
        .unwrap_or_default();
    let month = params.month.unwrap_or_else(amf_store::current_usage_month);
    Json(json!({"status": "success", "data": {
        "tenant_id": target_tenant,
        "workspace_id": params.workspace_id,
        "user_id": params.user_id,
        "month": month,
        "items": rows,
        "total": rows.len(),
    }}))
    .into_response()
}

pub async fn list_admin_quotas(
    State(state): State<Arc<PortalState>>,
    Query(params): Query<UsageQueryParams>,
    headers: HeaderMap,
) -> Response {
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let target_tenant =
        match assert_tenant_scope(&id, params.tenant_id.as_deref().unwrap_or(&id.tenant_id)) {
            Ok(t) => t,
            Err(r) => return r,
        };
    let rows = state
        .usage
        .list_quotas(
            &target_tenant,
            params.workspace_id.as_deref(),
            params.user_id.as_deref(),
        )
        .await
        .unwrap_or_default();
    let total = rows.len();
    Json(json!({"status": "success", "data": {
        "tenant_id": target_tenant, "workspace_id": params.workspace_id, "user_id": params.user_id, "items": rows, "total": total
    }}))
    .into_response()
}

pub async fn set_admin_quota(State(state): State<Arc<PortalState>>, req: Request) -> Response {
    let headers = req.headers().clone();
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return unprocessable("invalid body");
    };
    let target_tenant = match assert_tenant_scope(
        &id,
        val.get("tenant_id")
            .and_then(|v| v.as_str())
            .unwrap_or(&id.tenant_id),
    ) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let ws = val
        .get("workspace_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let user_id = val.get("user_id").and_then(|v| v.as_str()).unwrap_or("");
    let quota = val
        .get("monthly_token_quota")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let enabled = val.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
    if enabled && quota <= 0 {
        return bad_request(
            "monthly_token_quota must be greater than 0 when quota enforcement is enabled",
        );
    }
    match state
        .usage
        .set_quota(&target_tenant, ws, user_id, quota, enabled)
        .await
    {
        Ok(q) => {
            let mut detail = Map::new();
            detail.insert("tenant_id".into(), json!(target_tenant));
            detail.insert("monthly_token_quota".into(), json!(q.monthly_token_quota));
            detail.insert("enabled".into(), json!(q.enabled));
            let _ = state
                .obs
                .record_audit(amf_store::AuditEvent {
                    ts_s: amf_store::now_ts_s(),
                    tenant_id: target_tenant.clone(),
                    workspace_id: ws.to_string(),
                    actor: id.sub.clone(),
                    action: "quota.set".into(),
                    resource: format!("user:{user_id}"),
                    ok: true,
                    detail: Some(detail),
                })
                .await;
            Json(json!({"status": "success", "data": {"quota": q}})).into_response()
        }
        Err(e) => api_error(e),
    }
}

fn workspace_ids_for_tenant(cfg: &Value, tenant: &str) -> Vec<String> {
    let mut set = std::collections::BTreeSet::new();
    set.insert("ws_default".to_string());
    for key in [
        "workspaces",
        "tenant_workspace_system_prompts",
        "tenant_workspace_mcp",
        "tenant_workspace_mcp_secrets",
    ] {
        if let Some(map) = cfg
            .get(key)
            .and_then(|v| v.get(tenant))
            .and_then(|v| v.as_object())
        {
            for k in map.keys() {
                if !k.trim().is_empty() {
                    set.insert(k.clone());
                }
            }
        }
    }
    if let Some(map) = cfg
        .get("workspace_members")
        .and_then(|v| v.get(tenant))
        .and_then(|v| v.as_object())
    {
        for k in map.keys() {
            if !k.trim().is_empty() {
                set.insert(k.clone());
            }
        }
    }
    set.into_iter().collect()
}

fn workspace_record(cfg: &Value, tenant: &str, ws: &str) -> Map<String, Value> {
    let mut obj = cfg
        .get("workspaces")
        .and_then(|v| v.get(tenant))
        .and_then(|v| v.get(ws))
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let default_name = if ws == "ws_default" {
        "Default Workspace".to_string()
    } else {
        format!("Workspace {ws}")
    };
    obj.entry("id".to_string()).or_insert_with(|| json!(ws));
    obj.entry("name".to_string())
        .or_insert_with(|| json!(default_name));
    obj.entry("owner".to_string())
        .or_insert_with(|| json!(tenant));
    obj.entry("created_at".to_string())
        .or_insert_with(|| json!(amf_store::iso_from_ts(amf_store::now_ts_s())));
    obj.entry("status".to_string())
        .or_insert_with(|| json!("active"));
    obj
}

pub async fn list_workspaces(
    State(state): State<Arc<PortalState>>,
    headers: HeaderMap,
) -> Response {
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let cfg = state.config.load().await.unwrap_or_else(|_| json!({}));
    let mut items = Vec::new();
    for ws_id in workspace_ids_for_tenant(&cfg, &id.tenant_id) {
        let rec = workspace_record(&cfg, &id.tenant_id, &ws_id);
        items.push(json!({
            "id": ws_id,
            "name": rec.get("name").and_then(|v| v.as_str()).unwrap_or("Default Workspace"),
            "owner": rec.get("owner").and_then(|v| v.as_str()).unwrap_or(&id.tenant_id),
            "created_at": rec.get("created_at").and_then(|v| v.as_str()).unwrap_or(""),
            "status": rec.get("status").and_then(|v| v.as_str()).unwrap_or("active"),
        }));
    }
    let total = items.len();
    Json(json!({"workspaces": items, "total": total})).into_response()
}

fn workspace_members(cfg: &Value, tenant: &str, ws: &str) -> Vec<Value> {
    cfg.get("workspace_members")
        .and_then(|v| v.get(tenant))
        .and_then(|v| {
            v.as_array().cloned().or_else(|| {
                v.get(ws).and_then(|m| m.as_array()).cloned().or_else(|| {
                    if ws == "ws_default" || ws == "default" {
                        v.get("default").and_then(|m| m.as_array()).cloned()
                    } else {
                        None
                    }
                })
            })
        })
        .unwrap_or_default()
}

pub async fn get_workspace(
    State(state): State<Arc<PortalState>>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let cfg = state.config.load().await.unwrap_or_else(|_| json!({}));
    let rec = workspace_record(&cfg, &id.tenant_id, &workspace_id);
    let prompt = cfg
        .get("tenant_workspace_system_prompts")
        .and_then(|v| v.get(&id.tenant_id))
        .and_then(|v| v.get(&workspace_id))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let mcp = cfg
        .get("tenant_workspace_mcp")
        .and_then(|v| v.get(&id.tenant_id))
        .and_then(|v| v.get(&workspace_id))
        .cloned()
        .unwrap_or_else(|| json!({}));
    Json(json!({
        "id": workspace_id,
        "name": rec.get("name").and_then(|v| v.as_str()).unwrap_or("Default Workspace"),
        "owner": rec.get("owner").and_then(|v| v.as_str()).unwrap_or(&id.tenant_id),
        "created_at": rec.get("created_at").and_then(|v| v.as_str()).unwrap_or(""),
        "status": rec.get("status").and_then(|v| v.as_str()).unwrap_or("active"),
        "config": {"system_prompt": prompt, "mcp": mcp},
        "agents": [],
    }))
    .into_response()
}

pub async fn delete_workspace(
    State(state): State<Arc<PortalState>>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if workspace_id == "ws_default" {
        return bad_request("Cannot delete default workspace");
    }
    let t = id.tenant_id.clone();
    let existing = state.config.load().await.unwrap_or_else(|_| json!({}));
    if !workspace_ids_for_tenant(&existing, &t).contains(&workspace_id) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "workspace not found"})),
        )
            .into_response();
    }
    let res = state
        .config
        .update(Box::new(move |cfg| {
            for key in [
                "workspaces",
                "tenant_workspace_system_prompts",
                "tenant_workspace_mcp",
                "tenant_workspace_mcp_secrets",
                "workspace_tool_policies",
                "custom_agents",
                "workspace_members",
            ] {
                if let Some(map) = cfg
                    .get_mut(key)
                    .and_then(|v| v.get_mut(&t))
                    .and_then(|v| v.as_object_mut())
                {
                    map.remove(&workspace_id);
                }
            }
        }))
        .await;
    match res {
        Ok(_) => Json(json!({"status": "success", "message": "Workspace deleted"})).into_response(),
        Err(e) => api_error(e),
    }
}

pub async fn list_workspace_members(
    State(state): State<Arc<PortalState>>,
    Path(workspace_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let cfg = state.config.load().await.unwrap_or_else(|_| json!({}));
    let members = workspace_members(&cfg, &id.tenant_id, &workspace_id);
    Json(json!({"status": "success", "members": members})).into_response()
}

pub async fn add_workspace_member(
    State(state): State<Arc<PortalState>>,
    Path(workspace_id): Path<String>,
    req: Request,
) -> Response {
    let headers = req.headers().clone();
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return unprocessable("invalid body");
    };
    let user_id = val
        .get("user_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if user_id.is_empty() {
        return bad_request("user_id required");
    }
    let role = val
        .get("role")
        .and_then(|v| v.as_str())
        .unwrap_or("member")
        .to_string();
    let t = id.tenant_id.clone();
    let ws_for_query = workspace_id.clone();
    let res = state
        .config
        .update(Box::new(move |cfg| {
            let now = amf_store::iso_from_ts(amf_store::now_ts_s());
            let mut list = workspace_members(cfg, &t, &workspace_id);
            if let Some(existing) = list
                .iter_mut()
                .find(|m| m.get("user_id").and_then(|u| u.as_str()) == Some(user_id.as_str()))
            {
                if let Some(obj) = existing.as_object_mut() {
                    obj.insert("role".into(), json!(role));
                    obj.insert("updated_at".into(), json!(now));
                }
            } else {
                list.push(json!({"user_id": user_id, "role": role, "added_at": now}));
            }
            ensure_nested(cfg, &["workspaces", &t, &workspace_id]);
            ensure_nested(cfg, &["workspace_members", &t, &workspace_id]);
            cfg["workspace_members"][&t][&workspace_id] = Value::Array(list);
        }))
        .await;
    match res {
        Ok(cfg) => {
            let members = workspace_members(&cfg, &id.tenant_id, &ws_for_query);
            Json(json!({"status": "success", "members": members})).into_response()
        }
        Err(e) => api_error(e),
    }
}

pub async fn delete_workspace_member(
    State(state): State<Arc<PortalState>>,
    Path((workspace_id, user_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let cfg = state.config.load().await.unwrap_or_else(|_| json!({}));
    let list = workspace_members(&cfg, &id.tenant_id, &workspace_id);
    if !list
        .iter()
        .any(|m| m.get("user_id").and_then(|u| u.as_str()) == Some(user_id.as_str()))
    {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "member not found"})),
        )
            .into_response();
    }
    let next: Vec<Value> = list
        .into_iter()
        .filter(|m| m.get("user_id").and_then(|u| u.as_str()) != Some(user_id.as_str()))
        .collect();
    let t = id.tenant_id.clone();
    let next_c = next.clone();
    let res = state
        .config
        .update(Box::new(move |cfg| {
            ensure_nested(cfg, &["workspace_members", &t, &workspace_id]);
            cfg["workspace_members"][&t][&workspace_id] = Value::Array(next_c);
        }))
        .await;
    match res {
        Ok(_) => Json(json!({"status": "success", "members": next})).into_response(),
        Err(e) => api_error(e),
    }
}

fn admin_user_item(u: &amf_store::UserRecord) -> Value {
    let email = if u.username.contains('@') {
        u.username.clone()
    } else {
        format!("{}@local", u.username)
    };
    json!({
        "id": u.username,
        "email": email,
        "role": u.role,
        "created_at": amf_store::iso_from_ts(u.created_at as f64),
        "last_login": Value::Null,
        "tenant_id": u.tenant_id,
    })
}

async fn admin_user_count(state: &PortalState) -> usize {
    state
        .auth
        .list_users()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|u| u.role.eq_ignore_ascii_case("admin"))
        .count()
}

async fn record_admin_audit(
    state: &PortalState,
    actor: &str,
    action: &str,
    target: &str,
    detail: Map<String, Value>,
) {
    let _ = state
        .obs
        .record_audit(amf_store::AuditEvent {
            ts_s: amf_store::now_ts_s(),
            tenant_id: "admin".into(),
            workspace_id: "admin".into(),
            actor: actor.into(),
            action: action.into(),
            resource: format!("user:{target}"),
            ok: true,
            detail: Some(detail),
        })
        .await;
}

pub async fn list_admin_users(
    State(state): State<Arc<PortalState>>,
    headers: HeaderMap,
) -> Response {
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let users: Vec<Value> = state
        .auth
        .list_users()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|u| u.tenant_id == id.tenant_id || is_platform_admin(&id))
        .map(admin_user_item)
        .collect();
    let total = users.len();
    Json(json!({"users": users, "total": total})).into_response()
}

pub async fn create_admin_user(State(state): State<Arc<PortalState>>, req: Request) -> Response {
    let headers = req.headers().clone();
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let val: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
    let username = val
        .get("username")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let password = val.get("password").and_then(|v| v.as_str()).unwrap_or("");
    let role = val
        .get("role")
        .and_then(|v| v.as_str())
        .unwrap_or("user")
        .trim()
        .to_ascii_lowercase();
    let tenant_raw = val
        .get("tenant_id")
        .and_then(|v| v.as_str())
        .unwrap_or(&id.tenant_id);
    if username.is_empty() {
        return bad_request("username required");
    }
    if password.len() < 8 {
        return bad_request("password must be at least 8 characters");
    }
    if !matches!(role.as_str(), "admin" | "user") {
        return bad_request("role must be admin or user");
    }
    let tenant = match assert_tenant_scope(&id, tenant_raw) {
        Ok(t) => t,
        Err(r) => return r,
    };
    match state
        .auth
        .create_user(&username, password, &tenant, Some(&role))
        .await
    {
        Ok(u) => {
            record_admin_audit(
                &state,
                &id.sub,
                "admin.user.create",
                &username,
                Map::from_iter([
                    ("tenant_id".into(), json!(tenant)),
                    ("role".into(), json!(role)),
                ]),
            )
            .await;
            Json(json!({"status": "success", "data": admin_user_item(&u)})).into_response()
        }
        Err(StoreError::Conflict(_)) => bad_request("user already exists"),
        Err(e) => api_error(e),
    }
}

pub async fn update_admin_user(
    State(state): State<Arc<PortalState>>,
    Path(username): Path<String>,
    req: Request,
) -> Response {
    let headers = req.headers().clone();
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let target = username.trim().to_string();
    if target.is_empty() {
        return bad_request("username required");
    }
    let Some(current) = state.auth.get_user(&target).await.ok().flatten() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "user not found"})),
        )
            .into_response();
    };
    if let Err(r) = assert_tenant_scope(&id, &current.tenant_id) {
        return r;
    }
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let val: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
    let role = val
        .get("role")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase());
    let tenant = val
        .get("tenant_id")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string());
    if let Some(ref r) = role {
        if !matches!(r.as_str(), "admin" | "user") {
            return bad_request("role must be admin or user");
        }
    }
    let tenant = match tenant {
        Some(t) if t.is_empty() => return bad_request("tenant_id required"),
        Some(t) => match assert_tenant_scope(&id, &t) {
            Ok(v) => Some(v),
            Err(r) => return r,
        },
        None => None,
    };
    if role.is_none() && tenant.is_none() {
        return bad_request("no changes provided");
    }
    if target == id.sub {
        if role.as_deref().map(|r| r != current.role).unwrap_or(false) {
            return bad_request("cannot change your own role");
        }
        if tenant
            .as_deref()
            .map(|t| t != current.tenant_id)
            .unwrap_or(false)
        {
            return bad_request("cannot change your own tenant");
        }
    }
    if current.role.eq_ignore_ascii_case("admin")
        && role.as_deref() == Some("user")
        && admin_user_count(&state).await <= 1
    {
        return bad_request("cannot demote the last admin");
    }
    match state
        .auth
        .update_user(&target, tenant.as_deref(), role.as_deref())
        .await
    {
        Ok(u) => {
            record_admin_audit(
                &state,
                &id.sub,
                "admin.user.update",
                &target,
                Map::from_iter([
                    ("tenant_id".into(), json!(u.tenant_id)),
                    ("role".into(), json!(u.role)),
                ]),
            )
            .await;
            Json(json!({"status": "success", "data": admin_user_item(&u)})).into_response()
        }
        Err(e) => api_error(e),
    }
}

pub async fn reset_admin_user_password(
    State(state): State<Arc<PortalState>>,
    Path(username): Path<String>,
    req: Request,
) -> Response {
    let headers = req.headers().clone();
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let target = username.trim().to_string();
    if target.is_empty() {
        return bad_request("username required");
    }
    if target == id.sub {
        return bad_request("use profile password change for your own account");
    }
    let Some(user) = state.auth.get_user(&target).await.ok().flatten() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "user not found"})),
        )
            .into_response();
    };
    if let Err(r) = assert_tenant_scope(&id, &user.tenant_id) {
        return r;
    }
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let val: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
    let new_password = val
        .get("new_password")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if new_password.len() < 8 {
        return bad_request("new_password must be at least 8 characters");
    }
    if let Err(e) = state.auth.update_password(&target, new_password).await {
        return bad_request(&e.to_string());
    }
    let revoked = state
        .auth
        .revoke_refresh_tokens_for_user(&target)
        .await
        .unwrap_or(0);
    record_admin_audit(
        &state,
        &id.sub,
        "admin.user.password_reset",
        &target,
        Map::from_iter([("tenant_id".into(), json!(user.tenant_id))]),
    )
    .await;
    Json(json!({"status": "success", "data": {"id": target, "revoked_refresh_tokens": revoked}}))
        .into_response()
}

pub async fn delete_admin_user(
    State(state): State<Arc<PortalState>>,
    Path(username): Path<String>,
    headers: HeaderMap,
) -> Response {
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let target = username.trim().to_string();
    if target.is_empty() {
        return bad_request("username required");
    }
    if target == id.sub {
        return bad_request("cannot delete your own account");
    }
    let Some(user) = state.auth.get_user(&target).await.ok().flatten() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "user not found"})),
        )
            .into_response();
    };
    if let Err(r) = assert_tenant_scope(&id, &user.tenant_id) {
        return r;
    }
    if user.role.eq_ignore_ascii_case("admin") && admin_user_count(&state).await <= 1 {
        return bad_request("cannot delete the last admin");
    }
    if let Err(e) = state.auth.delete_user(&target).await {
        return api_error(e);
    }
    let removed_quotas = state
        .usage
        .delete_quotas_for_user(&user.tenant_id, &target)
        .await
        .unwrap_or(0);
    let t = user.tenant_id.clone();
    let target_c = target.clone();
    let _ = state
        .config
        .update(Box::new(move |cfg| {
            if let Some(members_root) = cfg.get_mut("workspace_members").and_then(|v| v.get_mut(&t))
            {
                if let Some(obj) = members_root.as_object_mut() {
                    for (_ws, list_val) in obj.iter_mut() {
                        if let Some(arr) = list_val.as_array_mut() {
                            arr.retain(|m| {
                                m.get("user_id").and_then(|u| u.as_str()) != Some(target_c.as_str())
                            });
                        }
                    }
                }
            }
        }))
        .await;
    record_admin_audit(
        &state,
        &id.sub,
        "admin.user.delete",
        &target,
        Map::from_iter([
            ("tenant_id".into(), json!(user.tenant_id)),
            ("removed_quotas".into(), json!(removed_quotas)),
        ]),
    )
    .await;
    Json(json!({"status": "success", "data": {"id": target, "tenant_id": user.tenant_id, "removed_quotas": removed_quotas}})).into_response()
}
