//! Monitoring, CSV export, usage summary, and admin quota endpoints.

use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Map, Value};
use std::{collections::HashMap, sync::Arc};

use crate::{
    handlers::{
        api_error, assert_tenant_scope, bad_request, require_admin, unprocessable,
        workspace_and_identity,
    },
    PortalState,
};
use amf_store::{redact_value, AuditQuery, MetricQuery, UsageQuery};

/// Parse a query parameter map from the request URI (first value per key wins, like FastAPI).
pub fn query_params(req: &Request) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some(q) = req.uri().query() {
        for pair in form_urlencoded_pairs(q) {
            map.entry(pair.0).or_insert(pair.1);
        }
    }
    map
}

fn form_urlencoded_pairs(query: &str) -> Vec<(String, String)> {
    reqwest::Url::parse(&format!("http://localhost/?{query}"))
        .map(|u| u.query_pairs().into_owned().collect())
        .unwrap_or_default()
}

fn int_query_param(
    params: &HashMap<String, String>,
    key: &str,
    default: i64,
) -> Result<i64, Response> {
    match params.get(key) {
        None => Ok(default),
        Some(raw) => {
            let trimmed = raw.trim();
            let parsed = if let Ok(v) = trimmed.parse::<i64>() {
                Ok(v)
            } else if let Ok(f) = trimmed.parse::<f64>() {
                if f.fract() == 0.0 && f.is_finite() {
                    Ok(f as i64)
                } else {
                    Err(())
                }
            } else {
                Err(())
            };
            parsed.map_err(|_| {
                unprocessable_detail(
                    "int_parsing",
                    &format!("query.{key}"),
                    &format!("query.{key}"),
                    raw,
                )
            })
        }
    }
}

fn unprocessable_detail(kind: &str, loc: &str, field: &str, input: &str) -> Response {
    let msg = match kind {
        "missing" => "Field required".to_string(),
        "int_parsing" => {
            "Input should be a valid integer, unable to parse string as an integer".to_string()
        }
        "string_type" => "Input should be a valid string".to_string(),
        "list_type" => "Input should be a valid list".to_string(),
        "dict_type" => "Input should be a valid dictionary".to_string(),
        "bool_parsing" => "Input should be a valid boolean, unable to interpret input".to_string(),
        "string_too_short" => "String should have at least 1 character".to_string(),
        "string_too_long" => "String should have at most 128 characters".to_string(),
        "greater_than_equal" => "Input should be greater than or equal to 0".to_string(),
        _ => "Invalid value".to_string(),
    };
    let loc_parts: Vec<Value> = loc.split('.').map(|p| json!(p)).collect();
    let _ = field;
    let mut item = json!({
        "type": kind,
        "loc": loc_parts,
        "msg": msg,
        "input": input,
    });
    if kind == "string_too_short" {
        item["ctx"] = json!({"min_length": 1});
    }
    let _ = field;
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail": [item]})),
    )
        .into_response()
}

fn py_float_str(v: f64) -> String {
    if v == (v.trunc()) && v.abs() < 1e16 {
        format!("{:.1}", v)
    } else {
        let s = format!("{}", v);
        s
    }
}

/// Python `csv.writer` with excel dialect (`\r\n` terminator, minimal quoting).
pub fn csv_line(fields: &[&str]) -> String {
    let mut row = String::new();
    for (i, f) in fields.iter().enumerate() {
        if i > 0 {
            row.push(',');
        }
        if f.contains([',', '"', '\n', '\r']) {
            row.push('"');
            row.push_str(&f.replace('"', "\"\""));
            row.push('"');
        } else {
            row.push_str(f);
        }
    }
    row.push_str("\r\n");
    row
}

fn csv_response(body: String, filename: &str) -> Response {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/csv; charset=utf-8"),
            ),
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

fn metric_filter_and_unit(metric_type_raw: &str) -> (Option<String>, &'static str) {
    let mt = metric_type_raw.trim().to_ascii_lowercase();
    match mt.as_str() {
        "cpu" => (Some("system.cpu".into()), "percent"),
        "memory" => (Some("system.memory".into()), "mb"),
        "storage" => (Some("system.storage".into()), "gb"),
        _ => (None, "unit"),
    }
}

async fn compute_metrics(
    state: &PortalState,
    tenant: &str,
    ws: &str,
    metric_type: &str,
    time_range: &str,
    limit: i64,
) -> Vec<Value> {
    let (name_filter, unit) = metric_filter_and_unit(metric_type);
    let effective_limit = if limit < 1 { 1 } else { limit } as usize;
    let mut points = state
        .obs
        .query_metrics(&MetricQuery {
            tenant_id: tenant.to_string(),
            workspace_id: Some(ws.to_string()),
            limit: effective_limit,
            name: name_filter,
        })
        .await
        .unwrap_or_default();
    let window_s: Option<f64> = match time_range.trim().to_ascii_lowercase().as_str() {
        "1h" => Some(3600.0),
        "24h" => Some(86400.0),
        "7d" => Some(604800.0),
        _ => None,
    };
    if let Some(w) = window_s {
        let cutoff = amf_store::now_ts_s() - w;
        points.retain(|p| p.ts_s >= cutoff);
    }
    points
        .into_iter()
        .map(|p| json!({"timestamp": amf_store::iso_from_ts(p.ts_s), "value": p.value, "unit": unit}))
        .collect()
}

pub async fn monitoring_metrics(State(state): State<Arc<PortalState>>, req: Request) -> Response {
    let params = query_params(&req);
    let headers = req.headers().clone();
    // Python signature: workspace_id: Depends(_require_workspace_id) comes before token: Depends(_bearer_token_from_headers).
    let (id, ws) = match workspace_and_identity(&state, &headers, false, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    // Python `tenant_id: Optional[str] = Depends(lambda: None)` ignores query tenant_id on this route.
    let tenant = id.tenant_id.clone();
    let limit = match int_query_param(&params, "limit", 200) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let metric_type = params.get("metric_type").map(|s| s.as_str()).unwrap_or("");
    let time_range = params.get("time_range").map(|s| s.as_str()).unwrap_or("");
    let metrics = compute_metrics(&state, &tenant, &ws, metric_type, time_range, limit).await;
    let total = metrics.len();
    Json(json!({"metrics": metrics, "total": total})).into_response()
}

async fn query_audit_entries(
    state: &PortalState,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
    is_export: bool,
) -> Result<(Vec<Value>, usize, Vec<amf_store::AuditEvent>), Response> {
    let (id, ws) = match workspace_and_identity(state, headers, false, true).await {
        Ok(v) => v,
        Err(r) => return Err(r),
    };
    let tenant = if is_export {
        let tq = params
            .get("tenant_id")
            .map(|s| s.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&id.tenant_id);
        assert_tenant_scope(&id, tq)?
    } else {
        // `tenant_id: Optional[str] = Depends(lambda: None)` on /monitoring/audit.
        id.tenant_id.clone()
    };
    let action = params.get("action").filter(|s| !s.is_empty()).cloned();
    let user_id = params.get("user_id").filter(|s| !s.is_empty()).cloned();
    let events = state
        .obs
        .query_audit_all(&AuditQuery {
            tenant_id: tenant,
            workspace_id: Some(ws),
            limit: 1_000_000,
            action,
            actor: user_id,
        })
        .await
        .unwrap_or_default();
    let total = events.len();
    if is_export {
        return Ok((Vec::new(), total, events));
    }
    let page_raw = match int_query_param(params, "page", 1) {
        Ok(v) => v,
        Err(r) => return Err(r),
    };
    let limit_raw = match int_query_param(params, "limit", 50) {
        Ok(v) => v,
        Err(r) => return Err(r),
    };
    let page = page_raw.max(1);
    let limit = limit_raw.clamp(1, 500);
    let start = (page - 1) * limit;
    let mut slice: Vec<&amf_store::AuditEvent> = events
        .iter()
        .skip(start as usize)
        .take(limit as usize)
        .collect();
    // Python slices `events[start:end]` in newest-first order and enumerates 0..n for id suffix.
    let mut audits = Vec::with_capacity(slice.len());
    for (i, e) in slice.drain(..).enumerate() {
        let metadata = match &e.detail {
            Some(d) if !d.is_empty() => redact_value(&Value::Object(d.clone()), 5000),
            _ => Value::Null,
        };
        audits.push(json!({
            "id": format!("{}-{i}", e.ts_s as i64),
            "user_id": e.actor,
            "action": e.action,
            "resource": e.resource,
            "timestamp": amf_store::iso_from_ts(e.ts_s),
            "metadata": metadata,
        }));
    }
    Ok((audits, total, Vec::new()))
}

pub async fn monitoring_audit(State(state): State<Arc<PortalState>>, req: Request) -> Response {
    let params = query_params(&req);
    let headers = req.headers().clone();
    // Check query int parsing before workspace/token only when workspace & token succeed (Python Depends order).
    match query_audit_entries(&state, &headers, &params, false).await {
        Ok((audits, total, _)) => Json(json!({"audits": audits, "total": total})).into_response(),
        Err(r) => r,
    }
}

pub async fn monitoring_metrics_export(
    State(state): State<Arc<PortalState>>,
    req: Request,
) -> Response {
    let params = query_params(&req);
    let headers = req.headers().clone();
    let (id, ws) = match workspace_and_identity(&state, &headers, false, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let tenant_q = params
        .get("tenant_id")
        .filter(|s| !s.is_empty())
        .map(|s| s.as_str())
        .unwrap_or(&id.tenant_id);
    let tenant = match assert_tenant_scope(&id, tenant_q) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let limit = match int_query_param(&params, "limit", 2000) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let metric_type = params.get("metric_type").map(|s| s.as_str()).unwrap_or("");
    let time_range = params.get("time_range").map(|s| s.as_str()).unwrap_or("");
    let metrics = compute_metrics(&state, &tenant, &ws, metric_type, time_range, limit).await;
    let mut csv = csv_line(&["timestamp", "value", "unit"]);
    for m in &metrics {
        let ts = m["timestamp"].as_str().unwrap_or("");
        let val = m["value"]
            .as_f64()
            .map(py_float_str)
            .unwrap_or_else(|| "0.0".into());
        let unit = m["unit"].as_str().unwrap_or("unit");
        csv.push_str(&csv_line(&[ts, &val, unit]));
    }
    csv_response(csv, "metrics.csv")
}

pub async fn monitoring_audit_export(
    State(state): State<Arc<PortalState>>,
    req: Request,
) -> Response {
    let params = query_params(&req);
    let headers = req.headers().clone();
    // Parse limit after auth & tenant scope succeed, matching Python signature order.
    let (_, _, events) = match query_audit_entries(&state, &headers, &params, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let limit = match int_query_param(&params, "limit", 2000) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let selected: Vec<&amf_store::AuditEvent> = if limit > 0 {
        events.iter().take(limit as usize).collect()
    } else {
        events.iter().collect()
    };
    let mut csv = csv_line(&["timestamp", "user_id", "action", "resource"]);
    for e in selected {
        let ts = amf_store::iso_from_ts(e.ts_s);
        csv.push_str(&csv_line(&[&ts, &e.actor, &e.action, &e.resource]));
    }
    csv_response(csv, "audit.csv")
}

pub async fn admin_usage(State(state): State<Arc<PortalState>>, req: Request) -> Response {
    let params = query_params(&req);
    let headers = req.headers().clone();
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let target_tenant_raw = params
        .get("tenant_id")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(&id.tenant_id)
        .to_string();
    let target_tenant = match assert_tenant_scope(&id, &target_tenant_raw) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let workspace_id = params
        .get("workspace_id")
        .cloned()
        .filter(|s| !s.is_empty());
    let user_id = params.get("user_id").cloned().filter(|s| !s.is_empty());
    let month_param = params.get("month").cloned();
    let rows = match state
        .usage
        .list_usage_summary(&UsageQuery {
            tenant_id: target_tenant.clone(),
            workspace_id: workspace_id.clone(),
            user_id: user_id.clone(),
            month: month_param.clone(),
        })
        .await
    {
        Ok(r) => r,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": "month must use YYYY-MM"})),
            )
                .into_response();
        }
    };
    let month = rows
        .first()
        .map(|r| r.month.clone())
        .or_else(|| {
            month_param
                .clone()
                .filter(|s| !s.is_empty())
                .or_else(|| Some(amf_store::current_usage_month()))
        })
        .unwrap_or_default();
    let items: Vec<Value> = rows
        .iter()
        .filter_map(|r| serde_json::to_value(r).ok())
        .collect();
    let total = items.len();
    Json(json!({"status": "success", "data": {
        "tenant_id": target_tenant,
        "workspace_id": workspace_id,
        "user_id": user_id,
        "month": month,
        "items": items,
        "total": total,
    }}))
    .into_response()
}

pub async fn list_admin_quotas(State(state): State<Arc<PortalState>>, req: Request) -> Response {
    let params = query_params(&req);
    let headers = req.headers().clone();
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let target_tenant_raw = params
        .get("tenant_id")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(&id.tenant_id)
        .to_string();
    let target_tenant = match assert_tenant_scope(&id, &target_tenant_raw) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let ws_param = params.get("workspace_id").cloned();
    let user_param = params.get("user_id").cloned();
    let rows = state
        .usage
        .list_quotas(
            &target_tenant,
            ws_param.as_deref().filter(|s| !s.is_empty()),
            user_param.as_deref().filter(|s| !s.is_empty()),
        )
        .await
        .unwrap_or_default();
    let items: Vec<Value> = rows
        .iter()
        .filter_map(|r| serde_json::to_value(r).ok())
        .collect();
    let total = items.len();
    Json(json!({"status": "success", "data": {
        "tenant_id": target_tenant, "workspace_id": ws_param, "user_id": user_param, "items": items, "total": total
    }}))
    .into_response()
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

pub async fn set_admin_quota(State(state): State<Arc<PortalState>>, req: Request) -> Response {
    let headers = req.headers().clone();
    // Python `_require_admin` dependency raises HTTPException before body validation runs.
    let id = match require_admin(&state, &headers).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let val: Value = match serde_json::from_slice::<Value>(&bytes) {
        Ok(v) if v.is_object() => v,
        _ => return unprocessable("body must be a JSON object"),
    };
    let ws_val = val.get("workspace_id");
    if ws_val.is_none() || ws_val.map(|v| v.is_null()).unwrap_or(false) {
        return unprocessable_detail("missing", "body.workspace_id", "workspace_id", "");
    }
    let Some(ws_str) = ws_val.and_then(|v| v.as_str()) else {
        return unprocessable_detail("string_type", "body.workspace_id", "workspace_id", "");
    };
    if ws_str.is_empty() {
        return unprocessable_detail("string_too_short", "body.workspace_id", "workspace_id", "");
    }
    let user_val = val.get("user_id");
    if user_val.is_none() || user_val.map(|v| v.is_null()).unwrap_or(false) {
        return unprocessable_detail("missing", "body.user_id", "user_id", "");
    }
    let Some(user_str) = user_val.and_then(|v| v.as_str()) else {
        return unprocessable_detail("string_type", "body.user_id", "user_id", "");
    };
    if user_str.is_empty() {
        return unprocessable_detail("string_too_short", "body.user_id", "user_id", "");
    }
    let quota_val = val.get("monthly_token_quota");
    if quota_val.is_none() || quota_val.map(|v| v.is_null()).unwrap_or(false) {
        return unprocessable_detail(
            "missing",
            "body.monthly_token_quota",
            "monthly_token_quota",
            "",
        );
    }
    let quota = match quota_val {
        Some(Value::Number(n)) => match n.as_i64() {
            Some(v) => v,
            None => match n.as_f64() {
                Some(f) if f.fract() == 0.0 => f as i64,
                _ => {
                    return unprocessable_detail(
                        "int_parsing",
                        "body.monthly_token_quota",
                        "monthly_token_quota",
                        "",
                    )
                }
            },
        },
        Some(Value::String(s)) => match s.trim().parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                return unprocessable_detail(
                    "int_parsing",
                    "body.monthly_token_quota",
                    "monthly_token_quota",
                    "",
                )
            }
        },
        _ => {
            return unprocessable_detail(
                "int_parsing",
                "body.monthly_token_quota",
                "monthly_token_quota",
                "",
            )
        }
    };
    if quota < 0 {
        return unprocessable_detail(
            "greater_than_equal",
            "body.monthly_token_quota",
            "monthly_token_quota",
            "",
        );
    }
    let enabled = match val.get("enabled") {
        None | Some(Value::Null) => {
            if val.get("enabled").map(|v| v.is_null()).unwrap_or(false) {
                return unprocessable_detail("bool_parsing", "body.enabled", "enabled", "");
            }
            true
        }
        Some(v) => match pydantic_bool(v) {
            Some(b) => b,
            None => return unprocessable_detail("bool_parsing", "body.enabled", "enabled", ""),
        },
    };
    if let Some(t) = val.get("tenant_id") {
        if !t.is_null() && t.as_str().is_none() {
            return unprocessable_detail("string_type", "body.tenant_id", "tenant_id", "");
        }
    }

    let tenant_raw = val
        .get("tenant_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&id.tenant_id);
    let target_tenant = match assert_tenant_scope(&id, tenant_raw) {
        Ok(t) => t,
        Err(r) => return r,
    };
    if enabled && quota <= 0 {
        return bad_request(
            "monthly_token_quota must be greater than 0 when quota enforcement is enabled",
        );
    }
    match state
        .usage
        .set_quota(&target_tenant, ws_str, user_str, quota, enabled)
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
                    workspace_id: ws_str.to_string(),
                    actor: id.sub.clone(),
                    action: "quota.set".into(),
                    resource: format!("user:{user_str}"),
                    ok: true,
                    detail: Some(detail),
                })
                .await;
            Json(json!({"status": "success", "data": {"quota": q}})).into_response()
        }
        Err(e) => api_error(e),
    }
}
