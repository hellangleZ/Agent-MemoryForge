use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use rand::RngCore;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use crate::{
    mcp::{
        build_workspace_mcp_specs, discover_tools_grouped_for_workspace, tool_status_list,
        workspace_mcp_cache_key, PortalHttpError, APPLIED_MCP_NS_REGISTRY,
    },
    monitoring::{
        admin_usage, list_admin_quotas, monitoring_audit, monitoring_audit_export,
        monitoring_metrics, monitoring_metrics_export, query_params, set_admin_quota,
    },
    PortalState, TokenResponse,
};
use amf_store::{
    create_portal_access_token, ensure_workspace_record_value, redact_value,
    resolve_portal_identity, save_workspace_members_value, workspace_members_value, PortalIdentity,
    StoreError, ToolPolicy,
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

pub fn unauth(detail: &str) -> Response {
    (StatusCode::UNAUTHORIZED, Json(json!({"detail": detail}))).into_response()
}

pub fn forbidden(detail: &str) -> Response {
    (StatusCode::FORBIDDEN, Json(json!({"detail": detail}))).into_response()
}

pub fn bad_request(detail: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"detail": detail}))).into_response()
}

pub fn not_found(detail: &str) -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"detail": detail}))).into_response()
}

pub fn unprocessable(detail: &str) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail": detail})),
    )
        .into_response()
}

/// FastAPI/Pydantic v2 `RequestValidationError` response: `{"detail": [ {"type","loc","msg","input",...} ]}`.
pub fn validation_error_response(items: Vec<Value>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail": items})),
    )
        .into_response()
}

fn perr(kind: &str, loc: Vec<Value>, msg: &str, input: &Value) -> Value {
    json!({"type": kind, "loc": loc, "msg": msg, "input": input})
}

fn loc_body(field: &str) -> Vec<Value> {
    vec![json!("body"), json!(field)]
}

fn loc_query(field: &str) -> Vec<Value> {
    vec![json!("query"), json!(field)]
}

fn err_missing(loc: Vec<Value>, input: &Value) -> Value {
    perr("missing", loc, "Field required", input)
}

fn err_string_type(loc: Vec<Value>, input: &Value) -> Value {
    perr("string_type", loc, "Input should be a valid string", input)
}

fn err_too_short(loc: Vec<Value>, input: &Value, min_len: usize, msg: &str) -> Value {
    json!({
        "type": "string_too_short",
        "loc": loc,
        "msg": msg,
        "input": input,
        "ctx": {"min_length": min_len},
    })
}

fn err_too_long(loc: Vec<Value>, input: &Value, max_len: usize, msg: &str) -> Value {
    json!({
        "type": "string_too_long",
        "loc": loc,
        "msg": msg,
        "input": input,
        "ctx": {"max_length": max_len},
    })
}

fn body_to_json(bytes: &[u8]) -> Result<Option<Value>, Response> {
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(None);
    }
    match serde_json::from_slice::<Value>(bytes) {
        Ok(v) => Ok(Some(v)),
        Err(_) => Err(unprocessable("Request body is not valid JSON")),
    }
}

/// Extract a required string field per Pydantic semantics; pushes errors to `errors`.
fn check_string_field(
    obj: &Map<String, Value>,
    field: &str,
    required: bool,
    min_len: usize,
    max_len: Option<usize>,
    allow_none: bool,
    errors: &mut Vec<Value>,
) -> Option<String> {
    let input_obj = Value::Object(obj.clone());
    match obj.get(field) {
        None => {
            if required {
                errors.push(err_missing(loc_body(field), &input_obj));
            }
            None
        }
        Some(Value::Null) if allow_none => None,
        Some(Value::String(s)) => {
            let chars = s.chars().count();
            if chars < min_len {
                errors.push(err_too_short(
                    loc_body(field),
                    &json!(s),
                    min_len,
                    &format!(
                        "String should have at least {min_len} character{}",
                        if min_len == 1 { "" } else { "s" }
                    ),
                ));
                return None;
            }
            if let Some(mx) = max_len {
                if chars > mx {
                    errors.push(err_too_long(
                        loc_body(field),
                        &json!(s),
                        mx,
                        &format!("String should have at most {mx} characters"),
                    ));
                    return None;
                }
            }
            Some(s.clone())
        }
        Some(other) => {
            errors.push(err_string_type(loc_body(field), other));
            None
        }
    }
}

fn pydantic_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_f64().and_then(|f| {
            if f == 0.0 {
                Some(false)
            } else if f == 1.0 {
                Some(true)
            } else {
                None
            }
        }),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "t" | "yes" | "y" | "on" => Some(true),
            "0" | "false" | "f" | "no" | "n" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// Python Pydantic `Optional[int]` lax-mode validation/coercion for `limit` and `top_k`.
fn coerce_optional_int_field(
    obj: &Map<String, Value>,
    field: &str,
    errors: &mut Vec<Value>,
) -> Option<i64> {
    let v = obj.get(field)?;
    if v.is_null() {
        return None;
    }
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else if let Some(f) = n.as_f64() {
                if f.fract() == 0.0 && f.is_finite() {
                    Some(f as i64)
                } else {
                    errors.push(perr(
                        "int_from_float",
                        loc_body(field),
                        "Input should be a valid integer, got a number with a fractional part",
                        v,
                    ));
                    None
                }
            } else {
                None
            }
        }
        Value::String(s) => {
            let t = s.trim();
            if let Ok(i) = t.parse::<i64>() {
                Some(i)
            } else if let Ok(f) = t.parse::<f64>() {
                if f.fract() == 0.0 && f.is_finite() {
                    Some(f as i64)
                } else {
                    errors.push(perr(
                        "int_from_float",
                        loc_body(field),
                        "Input should be a valid integer, got a number with a fractional part",
                        v,
                    ));
                    None
                }
            } else {
                errors.push(perr(
                    "int_parsing",
                    loc_body(field),
                    "Input should be a valid integer, unable to parse string as an integer",
                    v,
                ));
                None
            }
        }
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        other => {
            errors.push(perr(
                "int_type",
                loc_body(field),
                "Input should be a valid integer",
                other,
            ));
            None
        }
    }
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

fn workspace_header_checked(headers: &HeaderMap) -> Result<String, Response> {
    match headers.get("x-workspace-id").and_then(|v| v.to_str().ok()) {
        Some(s) if !s.is_empty() => Ok(s.to_string()),
        _ => Err(bad_request("Missing x-workspace-id")),
    }
}

/// FastAPI dependency resolution runs synchronously/HTTPException-raising dependencies
/// in signature order (`_bearer_token_from_headers` validates Bearer format only, `_require_workspace_id`
/// validates x-workspace-id non-empty), then `_me_from_access_token` (JWT verification) runs inside the handler
/// after body 422 collection.
pub async fn workspace_and_identity(
    state: &PortalState,
    headers: &HeaderMap,
    write: bool,
    ws_dep_first: bool,
) -> Result<(PortalIdentity, String), Response> {
    // Phase 1: `_bearer_token_from_headers` and `_require_workspace_id` dependencies.
    if ws_dep_first {
        // When no Authorization header is present at all, `_require_workspace_id` still runs even if token dep order is first?
        // Measured on FastAPI 0.115: missing both -> 400 Missing x-workspace-id; Authorization:"bad" without ws on /tools -> 401.
        let has_auth_hdr = headers.get(header::AUTHORIZATION).is_some();
        let has_access_cookie = cookie_value(headers, "portal_access_token").is_some();
        let has_token_candidate = has_auth_hdr || has_access_cookie;
        if has_token_candidate {
            amf_store::bearer_or_cookie_token(headers).map_err(api_error)?;
        }
        let ws = workspace_header_checked(headers)?;
        let _id = identity(state, headers).await?;
        let _ = ws;
    } else {
        // Export routes have token dependency before workspace_id, but missing BOTH yields 400 on FastAPI 0.115
        // because `_bearer_token_from_headers` resolves cookie param order; measured: missing both -> 400, `bad` auth -> 401.
        if headers.get(header::AUTHORIZATION).is_some() {
            amf_store::bearer_or_cookie_token(headers).map_err(api_error)?;
        }
        let _ws = workspace_header_checked(headers)?;
        let _ = amf_store::bearer_or_cookie_token(headers).map_err(api_error)?;
    }
    let ws_raw = workspace_header_checked(headers)?;
    let id = identity(state, headers).await?;
    let ws_trim = ws_raw.trim();
    if ws_trim.is_empty() {
        return Err(bad_request("Missing x-workspace-id"));
    }
    if id.role == "admin" {
        return Ok((id, ws_trim.to_string()));
    }
    let cfg = state.config.load().await.unwrap_or_else(|_| json!({}));
    let member_role =
        amf_store::workspace_member_role_in_config(&cfg, &id.tenant_id, ws_trim, &id.sub);
    let is_default = ws_trim == "ws_default";
    if is_default && !write {
        return Ok((id, ws_trim.to_string()));
    }
    if is_default && write && member_role.is_none() {
        return Err(forbidden("workspace owner required"));
    }
    let Some(mr) = member_role else {
        return Err(forbidden("workspace access denied"));
    };
    if write && !matches!(mr.as_str(), "owner" | "admin") {
        return Err(forbidden("workspace owner required"));
    }
    Ok((id, ws_trim.to_string()))
}

pub async fn require_admin(
    state: &PortalState,
    headers: &HeaderMap,
) -> Result<PortalIdentity, Response> {
    let id = identity(state, headers).await?;
    if id.role != "admin" {
        return Err(forbidden("admin required"));
    }
    Ok(id)
}

pub fn assert_tenant_scope(id: &PortalIdentity, target: &str) -> Result<String, Response> {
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

fn cookie_secure_flag(is_prod: bool) -> bool {
    if let Ok(raw) = std::env::var("AUTH_COOKIE_SECURE") {
        return matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        );
    }
    is_prod
}

fn cookie_headers(access: &str, refresh: &str, expires_in: i64, is_prod: bool) -> HeaderMap {
    let secure = cookie_secure_flag(is_prod);
    let secure_flag = if secure { "; Secure" } else { "" };
    let refresh_ttl = std::env::var("AUTH_REFRESH_TOKEN_TTL_S")
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(2_592_000);
    let mut map = HeaderMap::new();
    for val in [
        format!("portal_access_token={access}; HttpOnly; Max-Age={expires_in}; Path=/; SameSite=lax{secure_flag}"),
        format!("portal_refresh_token={refresh}; HttpOnly; Max-Age={refresh_ttl}; Path=/; SameSite=lax{secure_flag}"),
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
        "portal_access_token=\"\"; expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0; Path=/; SameSite=lax",
        "portal_refresh_token=\"\"; expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0; Path=/; SameSite=lax",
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
            .map(|v| v.trim_matches('"').to_string())
            .filter(|v| !v.is_empty())
    })
}

fn ensure_nested(root: &mut Value, path: &[&str]) {
    if !root.is_object() {
        *root = json!({});
    }
    let mut cur = root;
    for key in &path[..path.len().saturating_sub(1)] {
        let obj = cur.as_object_mut().expect("object");
        cur = obj.entry((*key).to_string()).or_insert_with(|| json!({}));
        if !cur.is_object() {
            *cur = json!({});
        }
    }
    if let Some(last) = path.last() {
        let obj = cur.as_object_mut().expect("object");
        let entry = obj.entry((*last).to_string()).or_insert_with(|| json!({}));
        if !entry.is_object() {
            *entry = json!({});
        }
    }
}

fn mcp_error_response(e: PortalHttpError) -> Response {
    (
        StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_REQUEST),
        Json(json!({"detail": e.detail})),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Auth routes
// ---------------------------------------------------------------------------

pub async fn signup(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let body = match body_to_json(&bytes) {
        Ok(Some(Value::Object(m))) => Value::Object(m),
        Ok(Some(v)) => {
            return validation_error_response(vec![perr(
                "model_type",
                vec![json!("body")],
                "Input should be a valid dictionary or object to extract fields from",
                &v,
            )]);
        }
        Ok(None) => {
            return validation_error_response(vec![err_missing(vec![json!("body")], &Value::Null)])
        }
        Err(r) => return r,
    };
    let obj = body.as_object().cloned().unwrap_or_default();
    let mut errors = Vec::new();
    let username = check_string_field(&obj, "username", true, 1, None, false, &mut errors);
    let password = check_string_field(&obj, "password", true, 1, None, false, &mut errors);
    if !errors.is_empty() {
        return validation_error_response(errors);
    }
    // Python signup disabled check comes before username/password validation inside the route,
    // while SignupRequest Pydantic validation still runs first. Username/password already validated above.
    let signup_enabled = std::env::var("PORTAL_SIGNUP_ENABLED")
        .map(|v| v.trim() == "1")
        .unwrap_or(false);
    if !signup_enabled {
        return forbidden("signup disabled");
    }
    let (Some(username), Some(password)) = (username, password) else {
        return forbidden("signup disabled");
    };
    let tenant_id = format!("t_{username}");
    match state
        .auth
        .create_user(&username, &password, &tenant_id, None)
        .await
    {
        Ok(_) => Json(json!({"status": "success"})).into_response(),
        Err(StoreError::Conflict(_)) => bad_request("user already exists"),
        Err(e) => {
            if matches!(e, StoreError::InvalidInput(_)) {
                bad_request("user already exists")
            } else {
                api_error(e)
            }
        }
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

pub async fn login(State(state): State<Arc<PortalState>>, req: axum::extract::Request) -> Response {
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let body = match body_to_json(&bytes) {
        Ok(Some(Value::Object(m))) => Value::Object(m),
        Ok(Some(v)) => {
            return validation_error_response(vec![perr(
                "model_type",
                vec![json!("body")],
                "Input should be a valid dictionary or object to extract fields from",
                &v,
            )])
        }
        Ok(None) => {
            return validation_error_response(vec![err_missing(vec![json!("body")], &Value::Null)])
        }
        Err(r) => return r,
    };
    let obj = body.as_object().cloned().unwrap_or_default();
    let mut errors = Vec::new();
    let username = check_string_field(&obj, "username", true, 1, None, false, &mut errors);
    let password = check_string_field(&obj, "password", true, 1, None, false, &mut errors);
    if !errors.is_empty() {
        return validation_error_response(errors);
    }
    let (username, password) = (username.unwrap_or_default(), password.unwrap_or_default());
    match state.auth.authenticate(&username, &password).await {
        Ok(Some(user)) => {
            if !state
                .auth
                .is_user_active(&user.username)
                .await
                .unwrap_or(true)
            {
                return unauth("User account is disabled");
            }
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

pub async fn token_refresh(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    let headers = req.headers().clone();
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    // Python: req: Optional[TokenRefreshRequest] = None, Cookie portal_refresh_token.
    // When body is None/empty/literal null -> req is None -> cookie used.
    // When body is an object: refresh_token is REQUIRED Field(min_length=1) -> 422 if missing/null/empty.
    let parsed = if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        None
    } else {
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Null) => None,
            Ok(Value::Object(m)) => Some(Value::Object(m)),
            Ok(other) => {
                return validation_error_response(vec![perr(
                    "model_type",
                    vec![json!("body")],
                    "Input should be a valid dictionary or object to extract fields from",
                    &other,
                )])
            }
            Err(_) => return unprocessable("Invalid JSON body"),
        }
    };
    let refresh_token = if let Some(body) = parsed {
        let obj = body.as_object().cloned().unwrap_or_default();
        let input = Value::Object(obj.clone());
        match obj.get("refresh_token") {
            None => {
                return validation_error_response(vec![err_missing(
                    loc_body("refresh_token"),
                    &input,
                )])
            }
            Some(Value::Null) => {
                return validation_error_response(vec![err_string_type(
                    loc_body("refresh_token"),
                    &Value::Null,
                )])
            }
            Some(Value::String(s)) if s.is_empty() => {
                return validation_error_response(vec![err_too_short(
                    loc_body("refresh_token"),
                    &json!(s),
                    1,
                    "String should have at least 1 character",
                )]);
            }
            Some(Value::String(s)) => s.clone(),
            Some(other) => {
                return validation_error_response(vec![err_string_type(
                    loc_body("refresh_token"),
                    other,
                )])
            }
        }
    } else {
        match cookie_value(&headers, "portal_refresh_token") {
            Some(c) => c,
            None => return unauth("Missing refresh token"),
        }
    };
    let rec = match state.auth.validate_and_rotate_refresh(&refresh_token).await {
        Ok(r) => r,
        Err(e) => return unauth(&e.to_string()),
    };
    // Re-check the live user record so stale refresh tokens cannot mint JWTs for a
    // deleted user or a tenant the user has since moved out of.
    let current_user = match state.auth.get_user(&rec.username).await {
        Ok(Some(u)) => u,
        Ok(None) => {
            let _ = state.auth.revoke_refresh_family(&rec.family_id).await;
            let _ = state
                .auth
                .revoke_refresh_tokens_for_user(&rec.username)
                .await;
            return unauth("user no longer exists");
        }
        Err(_) => {
            let _ = state.auth.revoke_refresh_family(&rec.family_id).await;
            return unauth("user lookup failed");
        }
    };
    if !state
        .auth
        .is_user_active(&current_user.username)
        .await
        .unwrap_or(true)
    {
        let _ = state
            .auth
            .revoke_refresh_tokens_for_user(&rec.username)
            .await;
        return unauth("User account is disabled");
    }
    match issue_token_pair(
        &state,
        &current_user.username,
        &current_user.tenant_id,
        &rec.family_id,
    )
    .await
    {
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

pub async fn logout(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    let headers = req.headers().clone();
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let body_rt: Option<String> = if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        None
    } else {
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Null) => None,
            Ok(Value::Object(obj)) => match obj.get("refresh_token") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if s.is_empty() => {
                    return validation_error_response(vec![err_too_short(
                        loc_body("refresh_token"),
                        &json!(s),
                        1,
                        "String should have at least 1 character",
                    )]);
                }
                Some(Value::String(s)) => Some(s.clone()),
                Some(other) => {
                    return validation_error_response(vec![err_string_type(
                        loc_body("refresh_token"),
                        other,
                    )])
                }
            },
            Ok(other) => {
                return validation_error_response(vec![perr(
                    "model_type",
                    vec![json!("body")],
                    "Input should be a valid dictionary or object to extract fields from",
                    &other,
                )])
            }
            Err(_) => return unprocessable("Invalid JSON body"),
        }
    };
    if let Some(rt) = body_rt.or_else(|| cookie_value(&headers, "portal_refresh_token")) {
        if let Ok(rec) = state.auth.validate_and_rotate_refresh(&rt).await {
            let _ = state.auth.revoke_refresh_family(&rec.family_id).await;
        }
    }
    (clear_cookie_headers(), Json(json!({"status": "success"}))).into_response()
}

pub async fn password_change(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    let headers = req.headers().clone();
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    // Python PasswordChangeRequest Pydantic validation produces RequestValidationError (collected, not short-circuiting);
    // `_bearer_token_from_headers` + `_me_from_access_token` raise HTTPException which short-circuits body validation errors.
    let body_val = match body_to_json(&bytes) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut errors = Vec::new();
    let mut creds = (None, None);
    match &body_val {
        None => errors.push(err_missing(vec![json!("body")], &Value::Null)),
        Some(Value::Object(obj)) => {
            let cur =
                check_string_field(obj, "current_password", true, 1, None, false, &mut errors);
            let new_pw = check_string_field(obj, "new_password", true, 8, None, false, &mut errors);
            creds = (cur, new_pw);
        }
        Some(v) => errors.push(perr(
            "model_type",
            vec![json!("body")],
            "Input should be a valid dictionary or object to extract fields from",
            v,
        )),
    }
    let id = match identity(&state, &headers).await {
        Ok(i) => i,
        Err(r) => return r,
    };
    if !errors.is_empty() {
        return validation_error_response(errors);
    }
    let (cur, new_pw) = (creds.0.unwrap_or_default(), creds.1.unwrap_or_default());
    match state.auth.authenticate(&id.sub, &cur).await {
        Ok(Some(_)) => {}
        _ => return unauth("Invalid current password"),
    }
    if let Err(e) = state.auth.update_password(&id.sub, &new_pw).await {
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
    let created_at = user
        .as_ref()
        .filter(|u| u.created_at != 0)
        .map(|u| amf_store::iso_from_ts(u.created_at as f64));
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

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

type ToolCacheMap = BTreeMap<String, (Value, Option<String>, f64)>;
static TOOLS_DISCOVERY_CACHE: std::sync::LazyLock<parking_lot::Mutex<ToolCacheMap>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(BTreeMap::new()));

fn tools_cache_ttl_s() -> f64 {
    [
        "AGENT_MCP_TOOL_DISCOVERY_CACHE_TTL_S",
        "PORTAL_TOOLS_DISCOVERY_CACHE_TTL_S",
    ]
    .into_iter()
    .find_map(|name| {
        std::env::var(name)
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
    })
    .unwrap_or(300.0)
}

/// Python `datetime.fromtimestamp(ts, tz=timezone.utc).isoformat()`.
fn iso_py(ts_s: f64) -> String {
    if !ts_s.is_finite() {
        return String::new();
    }
    let micros = (ts_s * 1_000_000.0).round() as i64;
    let secs = micros.div_euclid(1_000_000);
    let sub = micros.rem_euclid(1_000_000);
    chrono::DateTime::from_timestamp(secs, (sub * 1_000) as u32)
        .map(|dt| {
            dt.to_rfc3339_opts(
                if sub == 0 {
                    chrono::SecondsFormat::Secs
                } else {
                    chrono::SecondsFormat::Micros
                },
                false,
            )
        })
        .unwrap_or_default()
}

fn tools_cache_entry(cache_key: &str) -> Option<(Value, Option<String>, Option<String>, bool)> {
    let cache = TOOLS_DISCOVERY_CACHE.lock();
    let (payload, warning, cached_at_s) = cache.get(cache_key)?.clone();
    let ttl_s = tools_cache_ttl_s();
    let now = amf_store::now_ts_s();
    let stale = ttl_s > 0.0 && cached_at_s > 0.0 && now - cached_at_s > ttl_s;
    Some((payload, warning, Some(iso_py(cached_at_s)), stale))
}

fn tools_discovery_meta(cache_key: &str) -> Value {
    match tools_cache_entry(cache_key) {
        None => {
            json!({"cached": false, "updated_at": null, "stale": false, "refresh_required": true})
        }
        Some((_, _, updated_at, stale)) => json!({
            "cached": true,
            "updated_at": updated_at,
            "stale": stale,
            "refresh_required": stale,
        }),
    }
}

pub async fn list_tools(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    let headers = req.headers().clone();
    let params = query_params(&req);
    let refresh = match params.get("refresh") {
        None => false,
        Some(v) => match pydantic_bool(&Value::String(v.clone())) {
            Some(b) => b,
            None => {
                return validation_error_response(vec![perr(
                    "bool_parsing",
                    loc_query("refresh"),
                    "Input should be a valid boolean, unable to interpret input",
                    &json!(v),
                )]);
            }
        },
    };
    let (id, ws) = match workspace_and_identity(&state, &headers, false, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let cache_key = workspace_mcp_cache_key(&id.tenant_id, &ws);
    let cached = tools_cache_entry(&cache_key);
    if !refresh {
        let payload = cached
            .as_ref()
            .map(|c| c.0.clone())
            .unwrap_or_else(|| json!({}));
        let warning = cached
            .as_ref()
            .and_then(|c| c.1.clone())
            .map(Value::String)
            .unwrap_or(Value::Null);
        return Json(json!({
            "status": "success",
            "data": payload,
            "tools_by_namespace": payload,
            "warning": warning,
            "discovery": tools_discovery_meta(&cache_key),
        }))
        .into_response();
    }

    let cfg = state.config.load().await.unwrap_or_else(|_| json!({}));
    let applied_cfg = state.applied_mcp.get(&id.tenant_id, &ws);
    let (grouped, warn_detail) = discover_tools_grouped_for_workspace(
        applied_cfg.as_ref(),
        &cfg,
        &id.tenant_id,
        &ws,
        state.is_production,
        state.applied_mcp.as_ref(),
    )
    .await;
    let payload = serde_json::to_value(grouped).unwrap_or_else(|_| json!({}));
    let warning = warn_detail.map(|d| format!("Tool discovery unavailable: {d}"));
    {
        let mut cache = TOOLS_DISCOVERY_CACHE.lock();
        cache.insert(
            cache_key.clone(),
            (payload.clone(), warning.clone(), amf_store::now_ts_s()),
        );
    }
    Json(json!({
        "status": "success",
        "data": payload,
        "tools_by_namespace": payload,
        "warning": warning,
        "discovery": tools_discovery_meta(&cache_key),
    }))
    .into_response()
}

pub async fn tools_status(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    let headers = req.headers().clone();
    let (id, ws) = match workspace_and_identity(&state, &headers, false, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let cfg = state.config.load().await.unwrap_or_else(|_| json!({}));
    let policy = state
        .config
        .get_tool_policy(&id.tenant_id, &ws)
        .await
        .unwrap_or_default();
    let policy_val = serde_json::to_value(&policy)
        .unwrap_or_else(|_| json!({"allowlist": [], "denylist": [], "overrides": {}}));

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
    let secrets_status = secret_names_map(&cfg, &id.tenant_id, &ws, state.is_production);
    let secrets_any = secrets_status
        .as_object()
        .map(|m| !m.is_empty())
        .unwrap_or(false);
    let cache_key = workspace_mcp_cache_key(&id.tenant_id, &ws);
    let ns_applied = APPLIED_MCP_NS_REGISTRY
        .lock()
        .get(&cache_key)
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let snap_applied = !ns_applied
        && state
            .applied_mcp
            .get(&id.tenant_id, &ws)
            .and_then(|snap| {
                build_workspace_mcp_specs(&snap, &id.tenant_id, &ws, state.is_production).ok()
            })
            .map(|specs| !specs.is_empty())
            .unwrap_or(false);
    let workspace_applied = ns_applied || snap_applied;
    let cached = tools_cache_entry(&cache_key);
    let tools_payload = cached
        .as_ref()
        .map(|c| c.0.clone())
        .unwrap_or_else(|| json!({}));
    let tools_list = tool_status_list(&tools_payload, &policy_val);
    let discovery_meta = tools_discovery_meta(&cache_key);

    Json(json!({
        "status": "success",
        "data": {
            "workspace_configured": workspace_saved || workspace_applied,
            "workspace_saved": workspace_saved,
            "workspace_applied": workspace_applied,
            "env_configured": env_configured,
            "configured": workspace_saved || workspace_applied || env_configured,
            "env": Value::Object(env_map),
            "workspace_secrets_configured": secrets_any,
            "workspace_secrets": secrets_status,
            "policy": policy_val,
            "tool_inventory_cached": discovery_meta["cached"],
            "tool_inventory_updated_at": discovery_meta["updated_at"],
            "tool_inventory_stale": discovery_meta["stale"],
            "tool_inventory_refresh_required": discovery_meta["refresh_required"],
        },
        "tools": tools_list,
    }))
    .into_response()
}

fn has_workspace_mcp_connection(mcp: &Value) -> bool {
    let servers_json = mcp
        .get("mcp_servers_json")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !servers_json.is_empty() {
        match serde_json::from_str::<Value>(&servers_json) {
            Ok(Value::Array(arr)) => {
                for s in arr {
                    if !s.is_object() {
                        continue;
                    }
                    let cmd = s.get("command").and_then(|v| v.as_str()).unwrap_or("");
                    let url = s.get("url").and_then(|v| v.as_str()).unwrap_or("");
                    if !cmd.trim().is_empty() || !url.trim().is_empty() {
                        return true;
                    }
                }
            }
            _ => return true,
        }
    }
    let stdio_json = mcp
        .get("mcp_stdio_json")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !stdio_json.is_empty() {
        match serde_json::from_str::<Value>(&stdio_json) {
            Ok(Value::Object(obj)) => {
                if obj
                    .get("command")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
                {
                    return true;
                }
            }
            _ => return true,
        }
    }
    mcp.get("mcp_http_url")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
}

pub async fn get_tool_policy(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    let headers = req.headers().clone();
    let (id, ws) = match workspace_and_identity(&state, &headers, false, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    match state.config.get_tool_policy(&id.tenant_id, &ws).await {
        Ok(p) => Json(json!({"status": "success", "data": p})).into_response(),
        Err(e) => api_error(e),
    }
}

pub async fn set_tool_policy(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    let headers = req.headers().clone();
    let body_bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let (id, ws) = match workspace_and_identity(&state, &headers, true, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let val = match body_to_json(&body_bytes) {
        Ok(Some(Value::Object(m))) => Value::Object(m),
        Ok(Some(v)) => {
            return validation_error_response(vec![perr(
                "model_type",
                vec![json!("body")],
                "Input should be a valid dictionary or object to extract fields from",
                &v,
            )])
        }
        Ok(None) => {
            return validation_error_response(vec![err_missing(vec![json!("body")], &Value::Null)])
        }
        Err(r) => return r,
    };
    let obj = val.as_object().cloned().unwrap_or_default();
    let mut errors = Vec::new();
    let mut allowlist = Vec::new();
    let mut denylist = Vec::new();
    for field in ["allowlist", "denylist"] {
        let target = if field == "allowlist" {
            &mut allowlist
        } else {
            &mut denylist
        };
        if let Some(v) = obj.get(field).filter(|v| !v.is_null()) {
            match v.as_array() {
                Some(arr) => {
                    for (i, item) in arr.iter().enumerate() {
                        match item.as_str() {
                            Some(s) => target.push(s.to_string()),
                            None => errors.push(err_string_type(
                                vec![json!("body"), json!(field), json!(i)],
                                item,
                            )),
                        }
                    }
                }
                None => errors.push(perr(
                    "list_type",
                    loc_body(field),
                    "Input should be a valid list",
                    v,
                )),
            }
        }
    }
    let mut overrides = Map::new();
    if let Some(v) = obj.get("overrides").filter(|v| !v.is_null()) {
        match v.as_object() {
            Some(map) => {
                for (k, bv) in map {
                    match pydantic_bool(bv) {
                        Some(b) => {
                            overrides.insert(k.clone(), Value::Bool(b));
                        }
                        None => errors.push(perr(
                            "bool_parsing",
                            vec![json!("body"), json!("overrides"), json!(k)],
                            "Input should be a valid boolean, unable to interpret input",
                            bv,
                        )),
                    }
                }
            }
            None => errors.push(perr(
                "dict_type",
                loc_body("overrides"),
                "Input should be a valid dictionary",
                v,
            )),
        }
    }
    if !errors.is_empty() {
        return validation_error_response(errors);
    }
    let policy = ToolPolicy {
        allowlist,
        denylist,
        overrides,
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

// ---------------------------------------------------------------------------
// Agents
// ---------------------------------------------------------------------------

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
            return out;
        }
        for (k, v) in map {
            if let Some(obj) = v.as_object() {
                let is_nested_ws =
                    obj.values().any(|val| val.is_object()) && obj.get("id").is_none();
                let ws_match = obj
                    .get("workspace_id")
                    .and_then(|w| w.as_str())
                    .map(|w| w.is_empty() || w == ws)
                    .unwrap_or(true);
                if !is_nested_ws && ws_match {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
    }
    out
}

pub async fn list_agents(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    let headers = req.headers().clone();
    let (id, ws) = match workspace_and_identity(&state, &headers, false, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let cfg = state.config.load().await.unwrap_or_else(|_| json!({}));
    let mut agents = json!({
        "code-assistant": {
            "id": "code-assistant",
            "name": "code-assistant",
            "description": "Gateway-runnable code assistant.\n\n    The gateway product registry only runs DemoAgent subclasses; the\n    CodeAssistantAgent above uses the lower-level Agent interface. This thin\n    DemoAgent exposes the ``code-assistant`` key to the gateway/portal.",
            "spec": "agent_runtime.product.templates.code_assistant:CodeAssistantDemoAgent",
            "custom": false,
            "tools": []
        },
        "pm-minimal": {
            "id": "pm-minimal",
            "name": "pm-minimal",
            "description": null,
            "spec": "agent_runtime.product.templates.minimal_demo:MyBusinessAgent",
            "custom": false,
            "tools": []
        }
    });
    if let Some(obj) = agents.as_object_mut() {
        for (k, v) in custom_agents_in_cfg(&cfg, &id.tenant_id, &ws) {
            let name = v
                .get("name")
                .filter(|n| !n.is_null() && n.as_str() != Some(""))
                .cloned()
                .unwrap_or_else(|| json!(k));
            let tools = v
                .get("tools")
                .and_then(|t| t.as_array())
                .cloned()
                .unwrap_or_default();
            obj.insert(
                k.clone(),
                json!({
                    "id": k,
                    "name": name,
                    "description": v.get("description").cloned().unwrap_or(Value::Null),
                    "system_prompt": v.get("system_prompt").cloned().unwrap_or(Value::Null),
                    "tools": tools,
                    "custom": true,
                    "workspace_id": v.get("workspace_id").cloned().unwrap_or(Value::Null),
                }),
            );
        }
    }
    Json(json!({"status": "success", "agents": agents})).into_response()
}

pub async fn upsert_agent(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    let headers = req.headers().clone();
    let body_bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let (id, ws) = match workspace_and_identity(&state, &headers, true, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let val = match body_to_json(&body_bytes) {
        Ok(Some(Value::Object(m))) => Value::Object(m),
        Ok(Some(v)) => {
            return validation_error_response(vec![perr(
                "model_type",
                vec![json!("body")],
                "Input should be a valid dictionary or object to extract fields from",
                &v,
            )])
        }
        Ok(None) => {
            return validation_error_response(vec![err_missing(vec![json!("body")], &Value::Null)])
        }
        Err(r) => return r,
    };
    let obj = val.as_object().cloned().unwrap_or_default();
    let mut errors = Vec::new();
    let agent_id_raw = check_string_field(&obj, "id", true, 0, None, false, &mut errors);
    let name = check_string_field(&obj, "name", false, 0, None, true, &mut errors);
    let description = check_string_field(&obj, "description", false, 0, None, true, &mut errors);
    let system_prompt =
        check_string_field(&obj, "system_prompt", false, 0, None, true, &mut errors);
    let workspace_id_body =
        check_string_field(&obj, "workspace_id", false, 0, None, true, &mut errors);
    let mut tools: Vec<String> = Vec::new();
    if let Some(v) = obj.get("tools") {
        match v {
            Value::Null => {
                // Python PortalAgentUpsertRequest.tools: List[str] = Field(default_factory=list) rejects explicit None!
                errors.push(perr(
                    "list_type",
                    loc_body("tools"),
                    "Input should be a valid list",
                    v,
                ));
            }
            Value::Array(arr) => {
                for (i, item) in arr.iter().enumerate() {
                    match item.as_str() {
                        Some(s) => tools.push(s.to_string()),
                        None => errors.push(err_string_type(
                            vec![json!("body"), json!("tools"), json!(i)],
                            item,
                        )),
                    }
                }
            }
            other => errors.push(perr(
                "list_type",
                loc_body("tools"),
                "Input should be a valid list",
                other,
            )),
        }
    }
    if !errors.is_empty() {
        return validation_error_response(errors);
    }
    let target_workspace = workspace_id_body
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&ws)
        .to_string();
    if let Some(ref bws) = workspace_id_body {
        if !bws.is_empty() && bws.trim() != ws {
            return bad_request("workspace_id in request body must match x-workspace-id");
        }
    }
    let agent_id = agent_id_raw.unwrap_or_default().trim().to_string();
    if agent_id.is_empty() {
        return bad_request("agent id is required");
    }
    let tenant = id.tenant_id.clone();
    let ws_c = target_workspace.clone();
    let aid = agent_id.clone();
    let now = amf_store::iso_from_ts(amf_store::now_ts_s());
    let res = state
        .config
        .update(Box::new(move |cfg| {
            ensure_workspace_record_value(cfg, &tenant, &ws_c);
            let existing_created = custom_agents_in_cfg(cfg, &tenant, &ws_c)
                .get(&aid)
                .and_then(|v| v.get("created_at").and_then(|t| t.as_str()))
                .map(str::to_string)
                .unwrap_or_else(|| now.clone());
            let payload = json!({
                "id": aid,
                "name": name.filter(|n| !n.is_empty()).unwrap_or_else(|| aid.clone()),
                "description": description,
                "system_prompt": system_prompt,
                "tools": tools,
                "workspace_id": ws_c,
                "created_at": existing_created,
                "updated_at": now,
            });
            ensure_nested(cfg, &["custom_agents", &tenant, &ws_c]);
            cfg["custom_agents"][&tenant][&ws_c][&aid] = payload;
        }))
        .await;
    match res {
        Ok(cfg) => {
            let saved = custom_agents_in_cfg(&cfg, &id.tenant_id, &target_workspace)
                .get(&agent_id)
                .cloned()
                .unwrap_or_else(|| json!({"id": agent_id}));
            Json(json!({"status": "success", "data": saved})).into_response()
        }
        Err(e) => api_error(e),
    }
}

pub async fn delete_agent(
    State(state): State<Arc<PortalState>>,
    Path(agent_id): Path<String>,
    req: axum::extract::Request,
) -> Response {
    let headers = req.headers().clone();
    let (id, ws) = match workspace_and_identity(&state, &headers, true, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let existed = {
        let cfg_before = state.config.load().await.unwrap_or_else(|_| json!({}));
        let ws_exists =
            custom_agents_in_cfg(&cfg_before, &id.tenant_id, &ws).contains_key(&agent_id);
        let flat_exists = cfg_before
            .get("custom_agents")
            .and_then(|v| v.get(&id.tenant_id))
            .and_then(|v| v.get(&agent_id))
            .map(|v| v.is_object())
            .unwrap_or(false);
        ws_exists || flat_exists
    };
    if !existed {
        return not_found("agent not found");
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
            if let Some(tmap) = cfg
                .get_mut("custom_agents")
                .and_then(|v| v.get_mut(&tenant))
                .and_then(|v| v.as_object_mut())
            {
                if tmap.get(&agent_id).map(|v| v.is_object()).unwrap_or(false) {
                    tmap.remove(&agent_id);
                }
            }
        }))
        .await;
    match res {
        Ok(_) => Json(json!({"status": "success"})).into_response(),
        Err(e) => api_error(e),
    }
}

// ---------------------------------------------------------------------------
// Workspace config & secrets
// ---------------------------------------------------------------------------

fn workspace_prompt_for_tenant(cfg: &Value, tenant: &str, ws: &str) -> Value {
    cfg.get("tenant_workspace_system_prompts")
        .and_then(|v| v.get(tenant))
        .and_then(|v| v.get(ws))
        .cloned()
        .map(|v| {
            if v.is_null() {
                Value::Null
            } else {
                json!(v
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| v.to_string()))
            }
        })
        .unwrap_or(Value::Null)
}

fn workspace_mcp_for_tenant(cfg: &Value, tenant: &str, ws: &str) -> Value {
    cfg.get("tenant_workspace_mcp")
        .and_then(|v| v.get(tenant))
        .and_then(|v| v.get(ws))
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}))
}

pub async fn get_workspace_config(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    let headers = req.headers().clone();
    let (id, ws) = match workspace_and_identity(&state, &headers, false, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let cfg = state.config.load().await.unwrap_or_else(|_| json!({}));
    Json(json!({"status": "success", "data": {
        "tenant_id": id.tenant_id,
        "workspace_id": ws,
        "system_prompt": workspace_prompt_for_tenant(&cfg, &id.tenant_id, &ws),
        "mcp": workspace_mcp_for_tenant(&cfg, &id.tenant_id, &ws),
        "mcp_secrets": secret_names_map(&cfg, &id.tenant_id, &ws, state.is_production),
    }}))
    .into_response()
}

fn secret_names_map(cfg: &Value, tenant: &str, ws: &str, is_prod: bool) -> Value {
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    let key = amf_store::secrets_key_from_env_pub(is_prod).ok();
    if let Some(raw) = cfg
        .get("tenant_workspace_mcp_secrets")
        .and_then(|v| v.get(tenant))
        .and_then(|v| v.get(ws))
        .and_then(|v| v.as_object())
    {
        for (name, val) in raw {
            if !valid_secret_name(name) {
                continue;
            }
            // Python `_workspace_mcp_secrets_for_tenant` decrypts each secret and skips
            // empty/failed decryptions; status is then `{name: bool(value)}`.
            let decrypted = match (&key, val) {
                (Some(k), Value::Object(_)) => amf_store::decrypt_secret_value(val, k),
                (_, Value::String(s)) => s.clone(),
                (_, Value::Number(n)) => n.to_string(),
                (_, Value::Bool(b)) => b.to_string(),
                _ => String::new(),
            };
            if !decrypted.is_empty() {
                out.insert(name.clone(), Value::Bool(!decrypted.is_empty()));
            }
        }
    }
    serde_json::to_value(out).unwrap_or_else(|_| json!({}))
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

fn validate_secret_updates(
    values: &Value,
    clear: &Value,
) -> Result<(BTreeMap<String, String>, Vec<String>), Response> {
    let mut kv: BTreeMap<String, String> = BTreeMap::new();
    if let Some(obj) = values.as_object() {
        for (k, v) in obj {
            if !valid_secret_name(k) {
                return Err(bad_request(
                    "secret names must be environment-style identifiers such as NEON_API_KEY",
                ));
            }
            let s = match v {
                Value::String(s) => s.clone(),
                _ => {
                    return Err(validation_error_response(vec![err_string_type(
                        vec![json!("body"), json!("values"), json!(k)],
                        v,
                    )]))
                }
            };
            if s.len() > 8192 {
                return Err(bad_request(&format!("secret {k} is too large")));
            }
            kv.insert(k.clone(), s);
        }
    } else if !values.is_null() {
        return Err(validation_error_response(vec![perr(
            "dict_type",
            loc_body("values"),
            "Input should be a valid dictionary",
            values,
        )]));
    }
    let mut clear_list = Vec::new();
    if let Some(arr) = clear.as_array() {
        for (i, item) in arr.iter().enumerate() {
            let Some(s) = item.as_str() else {
                return Err(validation_error_response(vec![err_string_type(
                    vec![json!("body"), json!("clear"), json!(i)],
                    item,
                )]));
            };
            if !valid_secret_name(s) {
                return Err(bad_request(
                    "secret names must be environment-style identifiers such as NEON_API_KEY",
                ));
            }
            clear_list.push(s.to_string());
        }
    }
    Ok((kv, clear_list))
}

fn apply_secret_changes(
    cfg: &mut Value,
    tenant: &str,
    ws: &str,
    values: &BTreeMap<String, String>,
    clear: &[String],
    key: &[u8; 32],
) {
    ensure_workspace_record_value(cfg, tenant, ws);
    ensure_nested(cfg, &["tenant_workspace_mcp_secrets", tenant, ws]);
    let mut current: Map<String, Value> = cfg["tenant_workspace_mcp_secrets"][tenant][ws]
        .as_object()
        .cloned()
        .unwrap_or_default();
    for name in clear {
        current.remove(name);
    }
    for (name, value) in values {
        if !value.is_empty() {
            current.insert(name.clone(), amf_store::encrypt_secret_string(value, key));
        }
    }
    if current.is_empty() {
        if let Some(tmap) = cfg
            .get_mut("tenant_workspace_mcp_secrets")
            .and_then(|v| v.get_mut(tenant))
            .and_then(|v| v.as_object_mut())
        {
            tmap.remove(ws);
        }
    } else {
        cfg["tenant_workspace_mcp_secrets"][tenant][ws] = Value::Object(current);
    }
}

pub async fn get_workspace_secrets(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    let headers = req.headers().clone();
    let (id, ws) = match workspace_and_identity(&state, &headers, false, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let cfg = state.config.load().await.unwrap_or_else(|_| json!({}));
    let configured = secret_names_map(&cfg, &id.tenant_id, &ws, state.is_production);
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
    req: axum::extract::Request,
) -> Response {
    let headers = req.headers().clone();
    let bytes = axum::body::to_bytes(req.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let (id, ws) = match workspace_and_identity(&state, &headers, true, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let val = match body_to_json(&bytes) {
        Ok(Some(Value::Object(m))) => Value::Object(m),
        Ok(None) => {
            return validation_error_response(vec![err_missing(vec![json!("body")], &Value::Null)])
        }
        Ok(Some(v)) => {
            return validation_error_response(vec![perr(
                "model_type",
                vec![json!("body")],
                "Input should be a valid dictionary or object to extract fields from",
                &v,
            )])
        }
        Err(r) => return r,
    };
    let obj = val.as_object().cloned().unwrap_or_default();
    let values_v = obj.get("values").cloned().unwrap_or_else(|| json!({}));
    let clear_v = obj.get("clear").cloned().unwrap_or_else(|| json!([]));
    let (values, clear) = match validate_secret_updates(&values_v, &clear_v) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let key = match amf_store::secrets_key_from_env_pub(state.is_production) {
        Ok(k) => k,
        Err(e) => return api_error(e),
    };
    let t = id.tenant_id.clone();
    let w = ws.clone();
    let res = state
        .config
        .update(Box::new(move |cfg| {
            apply_secret_changes(cfg, &t, &w, &values, &clear, &key);
        }))
        .await;
    match res {
        Ok(cfg) => {
            // Python `portal_set_workspace_secrets` pops `_workspace_mcp_clients()[cache_key]`,
            // deactivating MCP clients until `/workspace/apply` is called again.
            state.applied_mcp.remove(&id.tenant_id, &ws);
            APPLIED_MCP_NS_REGISTRY
                .lock()
                .remove(&workspace_mcp_cache_key(&id.tenant_id, &ws));
            let configured = secret_names_map(&cfg, &id.tenant_id, &ws, state.is_production);
            let mut names: Vec<String> = configured
                .as_object()
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            names.sort();
            Json(json!({"status": "success", "data": {
                "tenant_id": id.tenant_id, "workspace_id": ws, "configured": configured, "names": names
            }})).into_response()
        }
        Err(e) => api_error(e),
    }
}

pub async fn set_workspace_config(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    let headers = req.headers().clone();
    let bytes = axum::body::to_bytes(req.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let (id, ws) = match workspace_and_identity(&state, &headers, true, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let val = match body_to_json(&bytes) {
        Ok(Some(Value::Object(m))) => Value::Object(m),
        Ok(None) => Value::Object(Map::new()),
        Ok(Some(v)) => {
            return validation_error_response(vec![perr(
                "model_type",
                vec![json!("body")],
                "Input should be a valid dictionary or object to extract fields from",
                &v,
            )])
        }
        Err(r) => return r,
    };
    let obj = val.as_object().cloned().unwrap_or_default();
    let mut errors = Vec::new();
    let system_prompt =
        check_string_field(&obj, "system_prompt", false, 0, None, true, &mut errors);
    let mut top_fields: BTreeMap<String, Option<String>> = BTreeMap::new();
    for f in [
        "mcp_servers_json",
        "mcp_stdio_json",
        "mcp_http_url",
        "mcp_http_namespace",
        "mcp_http_headers_json",
    ] {
        let v = check_string_field(&obj, f, false, 0, None, true, &mut errors);
        top_fields.insert(f.to_string(), v);
    }
    let mut mcp_obj = Map::new();
    if let Some(mv) = obj.get("mcp") {
        match mv {
            Value::Null => {}
            Value::Object(m) => mcp_obj = m.clone(),
            other => errors.push(perr(
                "dict_type",
                loc_body("mcp"),
                "Input should be a valid dictionary",
                other,
            )),
        }
    }
    if !errors.is_empty() {
        return validation_error_response(errors);
    }
    let mut entry = Map::new();
    for f in [
        "mcp_servers_json",
        "mcp_stdio_json",
        "mcp_http_url",
        "mcp_http_namespace",
        "mcp_http_headers_json",
    ] {
        let chosen = match top_fields.get(f).cloned().flatten() {
            Some(s) => Value::String(s),
            None => mcp_obj.get(f).cloned().unwrap_or(Value::Null),
        };
        entry.insert(f.into(), chosen);
    }
    let (sanitized_entry, inline_values) = extract_inline_workspace_mcp_secrets(entry);
    let entry_val = Value::Object(sanitized_entry);
    let key = match amf_store::secrets_key_from_env_pub(state.is_production) {
        Ok(k) => k,
        Err(e) => return api_error(e),
    };
    for (k, v) in &inline_values {
        if !valid_secret_name(k) || v.len() > 8192 {
            return bad_request("invalid inline MCP secret value");
        }
    }
    let t = id.tenant_id.clone();
    let w = ws.clone();
    let sp = system_prompt.clone();
    let ev = entry_val.clone();
    let iv = inline_values.clone();
    let res = state
        .config
        .update(Box::new(move |cfg| {
            if !iv.is_empty() {
                let mut str_map: BTreeMap<String, String> = BTreeMap::new();
                for (k, v) in &iv {
                    str_map.insert(k.clone(), v.clone());
                }
                apply_secret_changes(cfg, &t, &w, &str_map, &[], &key);
            }
            ensure_workspace_record_value(cfg, &t, &w);
            ensure_nested(cfg, &["tenant_workspace_mcp", &t, &w]);
            cfg["tenant_workspace_mcp"][&t][&w] = ev;
            if let Some(prompt) = sp {
                ensure_nested(cfg, &["tenant_workspace_system_prompts", &t, &w]);
                cfg["tenant_workspace_system_prompts"][&t][&w] = Value::String(prompt);
            }
        }))
        .await;
    match res {
        Ok(_) => Json(json!({
            "status": "success",
            "data": {
                "tenant_id": id.tenant_id,
                "workspace_id": ws,
                "saved": {"system_prompt": system_prompt, "mcp": entry_val},
                "note": "MCP config saved. Call /portal/v1/workspace/apply to activate (starts MCP server processes in gateway).",
            }
        })).into_response(),
        Err(err) => api_error(err),
    }
}

pub async fn apply_workspace_config(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    let headers = req.headers().clone();
    let (id, ws) = match workspace_and_identity(&state, &headers, true, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let cfg = state.config.load().await.unwrap_or_else(|_| json!({}));
    let specs = match build_workspace_mcp_specs(&cfg, &id.tenant_id, &ws, state.is_production) {
        Ok(s) => s,
        Err(e) => return mcp_error_response(e),
    };
    let mut namespaces: Vec<String> = specs.keys().cloned().collect();
    namespaces.sort();
    let cache_key = workspace_mcp_cache_key(&id.tenant_id, &ws);
    state.applied_mcp.set(&id.tenant_id, &ws, cfg.clone());
    APPLIED_MCP_NS_REGISTRY
        .lock()
        .insert(cache_key.clone(), namespaces.clone());
    TOOLS_DISCOVERY_CACHE.lock().remove(&cache_key);
    Json(json!({"status": "success", "data": {"workspace_id": ws, "namespaces": namespaces}}))
        .into_response()
}

// ---------------------------------------------------------------------------
// Memory proxy
// ---------------------------------------------------------------------------

fn normalize_base_url_py(raw: &str, field_name: &str) -> Result<String, Response> {
    let s = raw.trim();
    if s.is_empty() {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": format!("{field_name} is not configured")})),
        )
            .into_response());
    }
    let parsed =
        reqwest::Url::parse(s).map_err(|_| bad_request(&format!("Invalid {field_name}")))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(bad_request(&format!("Invalid {field_name}")));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(bad_request(&format!("Invalid {field_name}")));
    }
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let port_part = match parsed.port() {
        Some(p)
            if !((parsed.scheme() == "http" && p == 80)
                || (parsed.scheme() == "https" && p == 443)) =>
        {
            format!(":{p}")
        }
        _ => String::new(),
    };
    let path = parsed.path().trim_end_matches('/');
    Ok(format!(
        "{}://{}{}{}",
        parsed.scheme().to_ascii_lowercase(),
        host,
        port_part,
        path
    ))
}

fn resolve_memory_url(state: &PortalState, requested: Option<&str>) -> Result<String, Response> {
    // Python get_config().memory_service_url defaults to env MEMORY_SERVICE_URL or http://127.0.0.1:8001.
    // runtime_init sets PortalState.default_memory_service_url from ApiConfig.default_memory_service_url.
    let configured_raw = std::env::var("MEMORY_SERVICE_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| state.default_memory_service_url.clone());
    let configured = normalize_base_url_py(&configured_raw, "MEMORY_SERVICE_URL")?;
    let requested_raw = requested.map(str::trim).unwrap_or("");
    if requested_raw.is_empty() {
        return Ok(configured);
    }
    let req_norm = normalize_base_url_py(requested_raw, "memory_url")?;
    if req_norm == configured {
        return Ok(req_norm);
    }
    // Allowlist: env AGENT_GATEWAY_MEMORY_URL_ALLOWLIST plus PortalState allowlist.
    let mut allowed = BTreeSet::new();
    for a in &state.memory_url_allowlist {
        if let Ok(n) = normalize_base_url_py(a, "allowlist") {
            allowed.insert(n);
        }
    }
    if let Ok(env_allow) = std::env::var("AGENT_GATEWAY_MEMORY_URL_ALLOWLIST") {
        for item in env_allow
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Ok(n) = normalize_base_url_py(item, "AGENT_GATEWAY_MEMORY_URL_ALLOWLIST") {
                allowed.insert(n);
            }
        }
    }
    if allowed.contains(&req_norm) {
        return Ok(req_norm);
    }
    Err(bad_request(
        "memory_url override is not allowed. Configure MEMORY_SERVICE_URL on the gateway or add the exact URL to AGENT_GATEWAY_MEMORY_URL_ALLOWLIST.",
    ))
}

pub async fn memory_read(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    proxy_memory(&state, "/v1/memory/read", "read", req).await
}

pub async fn memory_stats(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    proxy_memory(&state, "/v1/memory/stats", "stats", req).await
}

pub async fn memory_index_rebuild(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    proxy_memory(&state, "/v1/memory/index/rebuild", "rebuild", req).await
}

async fn proxy_memory(
    state: &PortalState,
    upstream_path: &str,
    kind: &str,
    req: axum::extract::Request,
) -> Response {
    let headers = req.headers().clone();
    let host_header = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = axum::body::to_bytes(req.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let parsed_body: Option<Value> = if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        None
    } else {
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(v) => Some(v),
            Err(_) => return unprocessable("Invalid JSON body"),
        }
    };
    let write = kind == "rebuild";
    // FastAPI dependency order: token + workspace HTTPExceptions short-circuit body 422.
    let (id, ws) = match workspace_and_identity(state, &headers, write, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    // Now body schema checks.
    let body_obj: Map<String, Value> = match &parsed_body {
        None => {
            if kind == "read" {
                return validation_error_response(vec![err_missing(
                    vec![json!("body")],
                    &Value::Null,
                )]);
            }
            Map::new()
        }
        Some(Value::Null) if kind != "read" => Map::new(),
        Some(Value::Null) => {
            return validation_error_response(vec![err_missing(vec![json!("body")], &Value::Null)]);
        }
        Some(Value::Object(m)) => m.clone(),
        Some(v) => {
            return validation_error_response(vec![perr(
                "model_type",
                vec![json!("body")],
                "Input should be a valid dictionary or object to extract fields from",
                v,
            )])
        }
    };
    let mut errors = Vec::new();
    if kind == "read" {
        let _tier = check_string_field(&body_obj, "tier", true, 0, None, false, &mut errors);
        for opt_str_field in ["conversation_id", "task_id", "user_id", "key", "query"] {
            let _ = check_string_field(&body_obj, opt_str_field, false, 0, None, true, &mut errors);
        }
        for int_field in ["limit", "top_k"] {
            let _ = coerce_optional_int_field(&body_obj, int_field, &mut errors);
        }
        if let Some(sc) = body_obj.get("scopes") {
            if !sc.is_null() {
                if let Some(arr) = sc.as_array() {
                    for (idx, item) in arr.iter().enumerate() {
                        if !item.is_string() {
                            errors.push(perr(
                                "string_type",
                                vec![json!("body"), json!("scopes"), json!(idx)],
                                "Input should be a valid string",
                                item,
                            ));
                        }
                    }
                } else {
                    errors.push(perr(
                        "list_type",
                        loc_body("scopes"),
                        "Input should be a valid list",
                        sc,
                    ));
                }
            }
        }
    }
    if let Some(mu) = body_obj.get("memory_url") {
        if !mu.is_null() && mu.as_str().is_none() {
            errors.push(err_string_type(loc_body("memory_url"), mu));
        }
    }
    if !errors.is_empty() {
        return validation_error_response(errors);
    }
    let requested_url = body_obj.get("memory_url").and_then(|v| v.as_str());
    let target_url = match resolve_memory_url(state, requested_url) {
        Ok(u) => u,
        Err(r) => return r,
    };

    // Build server-scoped upstream payload. Never forward client actor_user_id / actor_role.
    let mut payload = Map::new();
    if kind == "read" {
        let tier_raw = body_obj
            .get("tier")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let tier_lc = tier_raw.trim().to_ascii_lowercase();
        let mut user_id_val = body_obj
            .get("user_id")
            .filter(|v| v.is_string())
            .cloned()
            .unwrap_or(Value::Null);
        if matches!(tier_lc.as_str(), "preferences" | "stm") {
            let requested_user = user_id_val.as_str().unwrap_or("").trim().to_string();
            if !requested_user.is_empty() && requested_user != id.sub && id.role != "admin" {
                return forbidden("preference user scope denied");
            }
            if requested_user.is_empty() {
                user_id_val = json!(id.sub);
            }
        }
        payload.insert("tenant_id".into(), json!(id.tenant_id));
        payload.insert("workspace_id".into(), json!(ws));
        payload.insert("tier".into(), json!(tier_raw));
        for f in ["conversation_id", "task_id", "key", "query"] {
            payload.insert(f.into(), body_obj.get(f).cloned().unwrap_or(Value::Null));
        }
        for f in ["limit", "top_k"] {
            payload.insert(
                f.into(),
                coerce_optional_int_field(&body_obj, f, &mut Vec::new())
                    .map(Value::from)
                    .unwrap_or(Value::Null),
            );
        }
        let scopes = body_obj
            .get("scopes")
            .filter(|v| v.as_array().map(|a| !a.is_empty()).unwrap_or(false))
            .cloned()
            .unwrap_or(Value::Null);
        payload.insert("scopes".into(), scopes);
        payload.insert("user_id".into(), user_id_val);
        payload.insert("actor_user_id".into(), json!(id.sub));
        payload.insert(
            "actor_role".into(),
            json!(if id.role.is_empty() {
                "user"
            } else {
                id.role.as_str()
            }),
        );
        // 3-tier canonical read fields forwarded verbatim when supplied.
        if let Some(v) = body_obj
            .get("exclude_recent_turns")
            .filter(|v| !v.is_null())
        {
            if let Some(n) =
                coerce_optional_int_field(&body_obj, "exclude_recent_turns", &mut Vec::new())
            {
                payload.insert("exclude_recent_turns".into(), json!(n));
            }
        }
        for f in ["as_of", "valid_at"] {
            if let Some(v) = body_obj.get(f).filter(|v| !v.is_null()).cloned() {
                payload.insert(f.into(), v);
            }
        }
        if body_obj
            .get("include_superseded")
            .and_then(|v| v.as_bool())
            == Some(true)
        {
            payload.insert("include_superseded".into(), json!(true));
        }
    } else {
        payload.insert("tenant_id".into(), json!(id.tenant_id));
        payload.insert("workspace_id".into(), json!(ws));
    }
    let Value::Object(payload) = Value::Object(payload) else {
        unreachable!()
    };
    proxy_memory_http(
        state,
        &target_url,
        upstream_path,
        Value::Object(payload),
        &headers,
        &ws,
        &host_header,
    )
    .await
}

async fn proxy_memory_http(
    state: &PortalState,
    target_base: &str,
    path: &str,
    body: Value,
    _headers: &HeaderMap,
    ws: &str,
    _host_header: &str,
) -> Response {
    let url = format!("{}{}", target_base.trim_end_matches('/'), path);
    // `/v1/memory/*` is a direct memory-service route, not `/portal/v1/memory/*`, and redirects are
    // disabled below, so a self/default local target cannot loop through the portal proxy.
    // Never trust the client-supplied Host header to make proxy security decisions.

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_default();
    let mut r = client.post(&url).json(&body).header("x-workspace-id", ws);

    // Match Python `_scoped_memory_client` (`MemoryClient` configured with server `api_key`):
    // send the server service key and never forward the caller's JWT or cookies.
    let service_key = state
        .service_api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            ["MEMORY_SERVICE_API_KEY", "AGENT_MEMORY_SERVICE_API_KEY"]
                .into_iter()
                .find_map(|k| {
                    std::env::var(k)
                        .ok()
                        .map(|v| v.trim().to_string())
                        .filter(|v| !v.is_empty())
                })
        });
    if let Some(key) = service_key {
        r = r.header("x-agent-memory-service-key", key);
    }

    match r.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let ct = resp.headers().get(header::CONTENT_TYPE).cloned();
            let bytes = resp.bytes().await.unwrap_or_default();
            let mut out_headers = HeaderMap::new();
            if let Some(ct) = ct {
                out_headers.insert(header::CONTENT_TYPE, ct);
            } else {
                out_headers.insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                );
            }
            (
                StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
                out_headers,
                bytes,
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"detail": format!("memory service unreachable: {e}")})),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// Workspaces & members (admin)
// ---------------------------------------------------------------------------

fn workspace_ids_for_tenant(cfg: &Value, tenant: &str) -> Vec<String> {
    let mut set = BTreeSet::new();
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

fn workspace_record_for_tenant(cfg: &Value, tenant: &str, ws: &str) -> Map<String, Value> {
    let mut out = cfg
        .get("workspaces")
        .and_then(|v| v.get(tenant))
        .and_then(|v| v.get(ws))
        .filter(|v| v.is_object())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let default_name = if ws == "ws_default" {
        "Default Workspace".to_string()
    } else {
        format!("Workspace {ws}")
    };
    let id_val = out
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    out.insert(
        "id".into(),
        json!(if id_val.is_empty() {
            ws.to_string()
        } else {
            id_val
        }),
    );
    out.entry("name".to_string())
        .or_insert_with(|| json!(default_name.clone()));
    out.entry("owner".to_string())
        .or_insert_with(|| json!(tenant));
    out.entry("created_at".to_string())
        .or_insert_with(|| json!(amf_store::iso_from_ts(amf_store::now_ts_s())));
    out.entry("status".to_string())
        .or_insert_with(|| json!("active"));
    out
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
    let now_iso = amf_store::iso_from_ts(amf_store::now_ts_s());
    let mut items = Vec::new();
    for ws_id in workspace_ids_for_tenant(&cfg, &id.tenant_id) {
        let rec = workspace_record_for_tenant(&cfg, &id.tenant_id, &ws_id);
        let prompt = workspace_prompt_for_tenant(&cfg, &id.tenant_id, &ws_id);
        let mcp = workspace_mcp_for_tenant(&cfg, &id.tenant_id, &ws_id);
        let configured = (!prompt.is_null() && prompt.as_str() != Some(""))
            || mcp.as_object().map(|m| !m.is_empty()).unwrap_or(false);
        let name = rec
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("Workspace {ws_id}"));
        let owner = rec
            .get("owner")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| id.tenant_id.clone());
        let created_at = rec
            .get("created_at")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| now_iso.clone());
        let status = rec
            .get("status")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                if configured || ws_id == "ws_default" {
                    "active".into()
                } else {
                    "inactive".into()
                }
            });
        items.push(json!({"id": ws_id, "name": name, "owner": owner, "created_at": created_at, "status": status}));
    }
    let total = items.len();
    Json(json!({"workspaces": items, "total": total})).into_response()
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
    let mcp = workspace_mcp_for_tenant(&cfg, &id.tenant_id, &workspace_id);
    let prompt = workspace_prompt_for_tenant(&cfg, &id.tenant_id, &workspace_id);
    let configured = (!prompt.is_null() && prompt.as_str() != Some(""))
        || mcp.as_object().map(|m| !m.is_empty()).unwrap_or(false);
    let rec = workspace_record_for_tenant(&cfg, &id.tenant_id, &workspace_id);
    let name = rec
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Workspace {workspace_id}"));
    let owner = rec
        .get("owner")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| id.tenant_id.clone());
    let created_at = rec
        .get("created_at")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| amf_store::iso_from_ts(amf_store::now_ts_s()));
    let status = rec
        .get("status")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if configured {
                "active".into()
            } else {
                "inactive".into()
            }
        });
    Json(json!({
        "id": workspace_id,
        "name": name,
        "owner": owner,
        "created_at": created_at,
        "status": status,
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
    let existing = state.config.load().await.unwrap_or_else(|_| json!({}));
    if !workspace_ids_for_tenant(&existing, &id.tenant_id).contains(&workspace_id) {
        return not_found("workspace not found");
    }
    let t = id.tenant_id.clone();
    let w = workspace_id.clone();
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
                    map.remove(&w);
                }
            }
        }))
        .await;
    match res {
        Ok(_) => Json(
            json!({"status": "success", "message": format!("Workspace {workspace_id} deleted")}),
        )
        .into_response(),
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
    let members = workspace_members_value(&cfg, &id.tenant_id, Some(&workspace_id));
    Json(json!({"status": "success", "members": members})).into_response()
}

pub async fn add_workspace_member(
    State(state): State<Arc<PortalState>>,
    Path(workspace_id): Path<String>,
    req: axum::extract::Request,
) -> Response {
    let headers = req.headers().clone();
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let val = match body_to_json(&bytes) {
        Ok(Some(Value::Object(m))) => Value::Object(m),
        Ok(None) => {
            return validation_error_response(vec![err_missing(vec![json!("body")], &Value::Null)])
        }
        Ok(Some(v)) => {
            return validation_error_response(vec![perr(
                "model_type",
                vec![json!("body")],
                "Input should be a valid dictionary or object to extract fields from",
                &v,
            )])
        }
        Err(r) => return r,
    };
    let obj = val.as_object().cloned().unwrap_or_default();
    let mut errors = Vec::new();
    let user_id_raw = check_string_field(&obj, "user_id", true, 0, None, false, &mut errors);
    let role_raw = check_string_field(&obj, "role", false, 0, None, true, &mut errors);
    if !errors.is_empty() {
        return validation_error_response(errors);
    }
    let user_id = user_id_raw.unwrap_or_default().trim().to_string();
    if user_id.is_empty() {
        return bad_request("user_id required");
    }
    let role = role_raw
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "member".into());
    let t = id.tenant_id.clone();
    let w = workspace_id.clone();
    let res = state
        .config
        .update(Box::new(move |cfg| {
            ensure_workspace_record_value(cfg, &t, &w);
            let mut members = workspace_members_value(cfg, &t, Some(&w));
            let now = amf_store::iso_from_ts(amf_store::now_ts_s());
            let mut updated = false;
            for entry in members.iter_mut() {
                let entry_uid = entry
                    .get("user_id")
                    .map(|v| {
                        v.as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| v.to_string())
                    })
                    .unwrap_or_default();
                if entry_uid == user_id {
                    if let Some(obj) = entry.as_object_mut() {
                        obj.insert("role".into(), json!(role));
                        obj.insert("updated_at".into(), json!(now));
                    }
                    updated = true;
                    break;
                }
            }
            if !updated {
                members.push(json!({"user_id": user_id, "role": role, "added_at": now}));
            }
            save_workspace_members_value(cfg, &t, &w, members);
        }))
        .await;
    match res {
        Ok(cfg) => {
            let members = workspace_members_value(&cfg, &id.tenant_id, Some(&workspace_id));
            Json(json!({"status": "success", "members": members})).into_response()
        }
        Err(e) => api_error(e),
    }
}

// ---------------------------------------------------------------------------
// Admin users
// ---------------------------------------------------------------------------

fn admin_user_item(u: &amf_store::UserRecord) -> Value {
    admin_user_item_with_active(u, true, false)
}

fn admin_user_item_with_active(
    u: &amf_store::UserRecord,
    is_active: bool,
    byrag_sync_enabled: bool,
) -> Value {
    let email = if u.username.contains('@') {
        u.username.clone()
    } else {
        format!("{}@local", u.username)
    };
    json!({
        "id": u.username,
        "username": u.username,
        "email": email,
        "role": u.role,
        "created_at": if u.created_at != 0 { Value::String(amf_store::iso_from_ts(u.created_at as f64)) } else { Value::Null },
        "last_login": Value::Null,
        "tenant_id": u.tenant_id,
        "is_active": is_active,
        "byrag_sync_enabled": byrag_sync_enabled,
    })
}

async fn admin_user_count(state: &PortalState) -> usize {
    state
        .auth
        .list_users()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|u| u.role.trim().eq_ignore_ascii_case("admin"))
        .count()
}

async fn record_admin_audit(
    state: &PortalState,
    tenant_id: &str,
    actor: &str,
    action: &str,
    target: &str,
    detail: Map<String, Value>,
) {
    let _ = state
        .obs
        .record_audit(amf_store::AuditEvent {
            ts_s: amf_store::now_ts_s(),
            tenant_id: tenant_id.to_string(),
            workspace_id: "admin".into(),
            actor: actor.to_string(),
            action: action.to_string(),
            resource: format!("user:{target}"),
            ok: true,
            detail: Some(
                redact_value(&Value::Object(detail), 5000)
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            ),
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
    let all_users = state.auth.list_users().await.unwrap_or_default();
    let sync_enabled = amf_memory_core::byrag_user_sync::ByragUserSyncConfig::from_env().enabled;
    let mut users: Vec<Value> = Vec::new();
    for u in all_users
        .iter()
        .filter(|u| u.tenant_id == id.tenant_id || is_platform_admin(&id))
    {
        let active = state.auth.is_user_active(&u.username).await.unwrap_or(true);
        users.push(admin_user_item_with_active(u, active, sync_enabled));
    }
    let total = users.len();
    Json(json!({"users": users, "total": total})).into_response()
}

pub async fn create_admin_user(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    let headers = req.headers().clone();
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let body_val = match body_to_json(&bytes) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut errors = Vec::new();
    let mut vals = (None, None, None, None);
    match &body_val {
        None => errors.push(err_missing(vec![json!("body")], &Value::Null)),
        Some(Value::Object(obj)) => {
            let u = check_string_field(obj, "username", true, 1, Some(128), false, &mut errors);
            let p = check_string_field(obj, "password", true, 8, Some(256), false, &mut errors);
            let r = if obj.contains_key("role") {
                check_string_field(obj, "role", true, 0, None, false, &mut errors)
            } else {
                Some("user".to_string())
            };
            let t = check_string_field(obj, "tenant_id", false, 0, None, true, &mut errors);
            vals = (u, p, r, t);
        }
        Some(v) => errors.push(perr(
            "model_type",
            vec![json!("body")],
            "Input should be a valid dictionary or object to extract fields from",
            v,
        )),
    }
    if !errors.is_empty() {
        return validation_error_response(errors);
    }
    let username = vals.0.unwrap_or_default().trim().to_string();
    let password = vals.1.unwrap_or_default();
    let role = vals
        .2
        .unwrap_or_else(|| "user".into())
        .trim()
        .to_ascii_lowercase();
    let tenant_raw = vals
        .3
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&id.tenant_id)
        .to_string();
    if username.is_empty() {
        return bad_request("username required");
    }
    if password.chars().count() < 8 {
        return validation_error_response(vec![err_too_short(
            loc_body("password"),
            &json!(password),
            8,
            "String should have at least 8 characters",
        )]);
    }
    if !matches!(role.as_str(), "admin" | "user") {
        return bad_request("role must be admin or user");
    }
    if tenant_raw.is_empty() {
        return bad_request("tenant_id required");
    }
    let tenant = match assert_tenant_scope(&id, &tenant_raw) {
        Ok(t) => t,
        Err(r) => return r,
    };
    match state
        .auth
        .create_user(&username, &password, &tenant, Some(&role))
        .await
    {
        Ok(u) => {
            record_admin_audit(
                &state,
                &id.tenant_id,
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
        Err(e) => {
            if matches!(e, StoreError::InvalidInput(_)) {
                bad_request("user already exists")
            } else {
                api_error(e)
            }
        }
    }
}

pub async fn update_admin_user(
    State(state): State<Arc<PortalState>>,
    Path(username): Path<String>,
    req: axum::extract::Request,
) -> Response {
    let headers = req.headers().clone();
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let target_username = username.trim().to_string();
    if target_username.is_empty() {
        return bad_request("username required");
    }
    let Some(current) = state.auth.get_user(&target_username).await.ok().flatten() else {
        return not_found("user not found");
    };
    if let Err(r) = assert_tenant_scope(&id, &current.tenant_id) {
        return r;
    }
    let body_val = match body_to_json(&bytes) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let obj = match &body_val {
        Some(Value::Object(m)) => m.clone(),
        None => Map::new(),
        Some(v) => {
            return validation_error_response(vec![perr(
                "model_type",
                vec![json!("body")],
                "Input should be a valid dictionary or object to extract fields from",
                v,
            )])
        }
    };
    let mut errors = Vec::new();
    let role_raw = check_string_field(&obj, "role", false, 0, None, true, &mut errors);
    let tenant_raw_in = check_string_field(&obj, "tenant_id", false, 0, None, true, &mut errors);
    if !errors.is_empty() {
        return validation_error_response(errors);
    }
    let role = role_raw.map(|r| r.trim().to_ascii_lowercase());
    let tenant_in = tenant_raw_in.map(|t| t.trim().to_string());
    if let Some(ref r) = role {
        if !matches!(r.as_str(), "admin" | "user") {
            return bad_request("role must be admin or user");
        }
    }
    if tenant_in.as_deref() == Some("") {
        return bad_request("tenant_id required");
    }
    let tenant = match tenant_in {
        Some(t) => match assert_tenant_scope(&id, &t) {
            Ok(v) => Some(v),
            Err(r) => return r,
        },
        None => None,
    };
    if role.is_none() && tenant.is_none() {
        return bad_request("no changes provided");
    }
    if target_username == id.sub {
        let current_role = current.role.trim().to_ascii_lowercase();
        if role.as_deref().map(|r| r != current_role).unwrap_or(false) {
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
    if current.role.trim().eq_ignore_ascii_case("admin")
        && role.as_deref() == Some("user")
        && admin_user_count(&state).await <= 1
    {
        return bad_request("cannot demote the last admin");
    }
    match state
        .auth
        .update_user(&target_username, tenant.as_deref(), role.as_deref())
        .await
    {
        Ok(u) => {
            if u.tenant_id != current.tenant_id
                || !u.role.trim().eq_ignore_ascii_case(current.role.trim())
            {
                // Tenant/role changes invalidate outstanding refresh tokens so they
                // cannot mint JWTs carrying the previous tenant/role.
                let _ = state
                    .auth
                    .revoke_refresh_tokens_for_user(&target_username)
                    .await;
            }
            record_admin_audit(
                &state,
                &id.tenant_id,
                &id.sub,
                "admin.user.update",
                &target_username,
                Map::from_iter([
                    ("tenant_id".into(), json!(u.tenant_id)),
                    ("role".into(), json!(u.role)),
                ]),
            )
            .await;
            Json(json!({"status": "success", "data": admin_user_item(&u)})).into_response()
        }
        Err(e) => bad_request(&e.to_string()),
    }
}

pub async fn reset_admin_user_password(
    State(state): State<Arc<PortalState>>,
    Path(username): Path<String>,
    req: axum::extract::Request,
) -> Response {
    let headers = req.headers().clone();
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let target_username = username.trim().to_string();
    if target_username.is_empty() {
        return bad_request("username required");
    }
    if target_username == id.sub {
        return bad_request("use profile password change for your own account");
    }
    let Some(user) = state.auth.get_user(&target_username).await.ok().flatten() else {
        return not_found("user not found");
    };
    if let Err(r) = assert_tenant_scope(&id, &user.tenant_id) {
        return r;
    }
    let body_val = match body_to_json(&bytes) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut errors = Vec::new();
    let mut pw: Option<String> = None;
    match &body_val {
        None => errors.push(err_missing(vec![json!("body")], &Value::Null)),
        Some(Value::Object(obj)) => {
            pw = check_string_field(obj, "new_password", true, 8, Some(256), false, &mut errors);
        }
        Some(v) => errors.push(perr(
            "model_type",
            vec![json!("body")],
            "Input should be a valid dictionary or object to extract fields from",
            v,
        )),
    }
    if !errors.is_empty() {
        return validation_error_response(errors);
    }
    let new_password = pw.unwrap_or_default();
    if let Err(e) = state
        .auth
        .update_password(&target_username, &new_password)
        .await
    {
        return bad_request(&e.to_string());
    }
    let revoked = state
        .auth
        .revoke_refresh_tokens_for_user(&target_username)
        .await
        .unwrap_or(0);
    record_admin_audit(
        &state,
        &id.tenant_id,
        &id.sub,
        "admin.user.password_reset",
        &target_username,
        Map::from_iter([
            ("tenant_id".into(), json!(user.tenant_id)),
            ("role".into(), json!(user.role)),
        ]),
    )
    .await;
    Json(json!({"status": "success", "data": {"id": target_username, "revoked_refresh_tokens": revoked}})).into_response()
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
    let target_username = username.trim().to_string();
    if target_username.is_empty() {
        return bad_request("username required");
    }
    if target_username == id.sub {
        return bad_request("cannot delete your own account");
    }
    let Some(user) = state.auth.get_user(&target_username).await.ok().flatten() else {
        return not_found("user not found");
    };
    if let Err(r) = assert_tenant_scope(&id, &user.tenant_id) {
        return r;
    }
    if user.role.trim().eq_ignore_ascii_case("admin") && admin_user_count(&state).await <= 1 {
        return bad_request("cannot delete the last admin");
    }
    if let Err(e) = state.auth.delete_user(&target_username).await {
        return bad_request(&e.to_string());
    }
    let removed_quotas = state
        .usage
        .delete_quotas_for_user(&user.tenant_id, &target_username)
        .await
        .unwrap_or(0);
    let t = user.tenant_id.clone();
    let count_for_user = |cfg: &Value, uid: &str| -> usize {
        match cfg.get("workspace_members").and_then(|v| v.get(&t)) {
            Some(Value::Array(list)) => list
                .iter()
                .filter(|m| {
                    m.get("user_id")
                        .map(|v| {
                            v.as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| v.to_string())
                        })
                        .as_deref()
                        == Some(uid)
                })
                .count(),
            Some(Value::Object(map)) => map
                .values()
                .filter_map(|v| v.as_array())
                .flat_map(|arr| arr.iter())
                .filter(|m| {
                    m.get("user_id")
                        .map(|v| {
                            v.as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| v.to_string())
                        })
                        .as_deref()
                        == Some(uid)
                })
                .count(),
            _ => 0,
        }
    };
    let before_cfg = state.config.load().await.unwrap_or_else(|_| json!({}));
    let removed_members = count_for_user(&before_cfg, &target_username);
    if removed_members > 0 {
        let target_for_cfg = target_username.clone();
        let _ = state
            .config
            .update(Box::new(move |cfg| {
                if let Some(tenant_members) =
                    cfg.get_mut("workspace_members").and_then(|v| v.get_mut(&t))
                {
                    if let Some(arr) = tenant_members.as_array_mut() {
                        arr.retain(|m| {
                            m.get("user_id")
                                .map(|v| {
                                    v.as_str()
                                        .map(str::to_string)
                                        .unwrap_or_else(|| v.to_string())
                                })
                                .as_deref()
                                != Some(target_for_cfg.as_str())
                        });
                    } else if let Some(map) = tenant_members.as_object_mut() {
                        for (_ws, list_val) in map.iter_mut() {
                            if let Some(arr) = list_val.as_array_mut() {
                                arr.retain(|m| {
                                    m.get("user_id")
                                        .map(|v| {
                                            v.as_str()
                                                .map(str::to_string)
                                                .unwrap_or_else(|| v.to_string())
                                        })
                                        .as_deref()
                                        != Some(target_for_cfg.as_str())
                                });
                            }
                        }
                    }
                }
            }))
            .await;
    }
    record_admin_audit(
        &state,
        &id.tenant_id,
        &id.sub,
        "admin.user.delete",
        &target_username,
        Map::from_iter([
            ("tenant_id".into(), json!(user.tenant_id)),
            ("role".into(), json!(user.role)),
            ("removed_quotas".into(), json!(removed_quotas)),
            ("removed_members".into(), json!(removed_members)),
        ]),
    )
    .await;
    Json(json!({"status": "success", "data": {
        "id": target_username, "tenant_id": user.tenant_id, "removed_quotas": removed_quotas, "removed_members": removed_members
    }})).into_response()
}

pub async fn monitoring_metrics_req(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    monitoring_metrics(State(state), req).await
}
pub async fn monitoring_audit_req(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    monitoring_audit(State(state), req).await
}
pub async fn monitoring_metrics_export_req(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    monitoring_metrics_export(State(state), req).await
}
pub async fn monitoring_audit_export_req(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    monitoring_audit_export(State(state), req).await
}
pub async fn admin_usage_req(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    admin_usage(State(state), req).await
}
pub async fn list_admin_quotas_req(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    list_admin_quotas(State(state), req).await
}
pub async fn set_admin_quota_req(
    State(state): State<Arc<PortalState>>,
    req: axum::extract::Request,
) -> Response {
    set_admin_quota(State(state), req).await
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
    let t = id.tenant_id.clone();
    let w = workspace_id.clone();
    let uid_for_check = user_id.clone();
    let exists = {
        let cfg = state.config.load().await.unwrap_or_else(|_| json!({}));
        workspace_members_value(&cfg, &t, Some(&w)).iter().any(|m| {
            m.get("user_id")
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string())
                })
                .as_deref()
                == Some(uid_for_check.as_str())
        })
    };
    if !exists {
        return not_found("member not found");
    }
    let res = state
        .config
        .update(Box::new(move |cfg| {
            let members = workspace_members_value(cfg, &t, Some(&w));
            let next: Vec<Value> = members
                .into_iter()
                .filter(|m| {
                    m.get("user_id")
                        .map(|v| {
                            v.as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| v.to_string())
                        })
                        .as_deref()
                        != Some(user_id.as_str())
                })
                .collect();
            save_workspace_members_value(cfg, &t, &w, next);
        }))
        .await;
    match res {
        Ok(cfg) => {
            let members = workspace_members_value(&cfg, &id.tenant_id, Some(&workspace_id));
            Json(json!({"status": "success", "members": members})).into_response()
        }
        Err(e) => api_error(e),
    }
}
