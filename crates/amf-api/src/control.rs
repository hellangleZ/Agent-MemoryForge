//! Management APIs use the exact same authenticated workspace and backend as recall.
use super::*;
use crate::journal::{digest, Journal, Scope};
use amf_memory_core::canonical;
use std::collections::HashSet;
mod facts;
mod observations;
mod revisions;
pub(crate) use observations::ManagedBackend;
pub(super) use revisions::{delete, save};

fn string<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("").trim()
}
fn identifier<'a>(v: &'a Value, k: &str) -> Result<&'a str, ApiError> {
    let raw = string(v, k);
    if raw.is_empty() || raw.len() > 200 || raw.chars().any(char::is_control) {
        Err(ApiError::new(
            422,
            format!("{k} must be a nonempty identifier, up to 200 bytes"),
        ))
    } else {
        Ok(raw)
    }
}

fn identity_fields(v: &Value) -> Value {
    json!({"tenant_id":v["tenant_id"],"workspace_id":v["workspace_id"],
           "actor_user_id":v["actor_user_id"],"actor_role":v["actor_role"]})
}

fn identity(v: &Value) -> DocsCallerIdentity {
    DocsCallerIdentity {
        tenant_id: string(v, "tenant_id").into(),
        workspace_id: string(v, "workspace_id").into(),
        actor_user_id: v["actor_user_id"].as_str().map(str::to_owned),
    }
}

async fn call(state: &AppState, path: &str, body: Value) -> Result<Value, ApiError> {
    if let Some(GatewayUpstream::Http {
        base_url,
        service_key,
        timeout,
        ..
    }) = &state.upstream
    {
        let (code, mut response) = forward_upstream_http(
            state,
            base_url,
            service_key.as_ref(),
            *timeout,
            axum::http::Method::POST,
            path,
            Some(body),
        )
        .await?;
        if !code.is_success() {
            return Err(ApiError::json_error(
                code.as_u16(),
                response["detail"].take(),
            ));
        }
        Ok(response
            .get_mut("data")
            .map(Value::take)
            .unwrap_or(response))
    } else {
        local_dispatch(state, path, body).await
    }
}

async fn item(state: &AppState, v: &Value, id: &str) -> Result<Value, ApiError> {
    let mut body = identity_fields(v);
    body["entry_id"] = json!(id);
    call(state, "/v1/memory/list", body).await?["items"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["entry_id"] == id))
        .cloned()
        .ok_or_else(|| ApiError::new(404, "Memory not found in this scope"))
}

async fn inventory(
    state: &AppState,
    v: &Value,
    tier: Option<&str>,
) -> Result<Vec<Value>, ApiError> {
    let mut body = identity_fields(v);
    body["limit"] = json!(200);
    if let Some(t) = tier {
        body["tier"] = json!(t);
    }
    let mut out = Vec::new();
    loop {
        body["offset"] = json!(out.len());
        let mut page = call(state, "/v1/memory/list", body.clone()).await?;
        let total = page["total"]
            .as_u64()
            .ok_or_else(|| ApiError::new(502, "Incomplete inventory"))?;
        let items = page["items"]
            .as_array_mut()
            .filter(|a| !a.is_empty() || total == 0)
            .ok_or_else(|| ApiError::new(502, "Incomplete inventory"))?;
        out.append(items);
        if out.len() >= total as usize {
            break;
        }
    }
    Ok(out)
}

async fn demo() -> Result<Value, ApiError> {
    // No client-controlled storage path, actor or corpus. Drop the complete workspace on return.
    let dir = tempfile::tempdir().map_err(|_| ApiError::new(500, "Demo unavailable"))?;
    let backend = amf_memory_core::LocalFileBackend::new(amf_memory_core::LocalConfig {
        file_root: dir.path().to_owned(),
        rebuild_enabled: false,
        neo4j_url: None,
    })
    .map_err(|_| ApiError::new(500, "Demo unavailable"))?
    .offline();
    let failure = |e: BackendError| ApiError::from_backend(&e);
    let write = |tier: &str, scope: &str, text: &str, data: Value| WriteRequest {
        tenant_id: "sandbox".into(),
        workspace_id: "releases".into(),
        actor_user_id: Some("lin".into()),
        actor_role: Some("user".into()),
        tier: tier.into(),
        scope: scope.into(),
        content: text.into(),
        data: Some(data),
        ..Default::default()
    };
    let ask = |user: &str| ContextRequest {
        tenant_id: "sandbox".into(),
        workspace_id: "releases".into(),
        actor_user_id: Some(user.into()),
        user_id: Some(user.into()),
        conversation_id: Some("another_session".into()),
        actor_role: Some("user".into()),
        query: "OrcaPay".into(),
        ..Default::default()
    };
    backend
        .write(write(
            "preferences",
            "user",
            "先给结论，再列依据。",
            json!({"key":"reply_style","value":"先给结论，再列依据。"}),
        ))
        .await
        .map_err(failure)?;
    let initial = "OrcaPay 的发布回滚窗口为 15 分钟。";
    let first = backend
        .write(write(
            "semantic",
            "project",
            initial,
            json!({"text":initial,"category":"decision"}),
        ))
        .await
        .map_err(failure)?;
    let lin = amf_memory_core::build_context_for(&backend, ask("lin"))
        .await
        .map_err(failure)?;
    let other = amf_memory_core::build_context_for(&backend, ask("chen"))
        .await
        .map_err(failure)?;
    let updated = "OrcaPay 的发布回滚窗口为 30 分钟。";
    backend
        .write(write(
            "semantic",
            "project",
            updated,
            json!({"text":updated,"category":"decision","supersedes":[first["entry_id"]]}),
        ))
        .await
        .map_err(failure)?;
    let revised = amf_memory_core::build_context_for(&backend, ask("lin"))
        .await
        .map_err(failure)?;
    Ok(
        json!({"lin":lin.selections,"chen":other.selections,"revised":revised.selections,"isolated":true}),
    )
}

pub(super) async fn handler(
    State(state): State<AppState>,
    axum::extract::Extension(ctx): axum::extract::Extension<Ctx>,
    OriginalUri(uri): OriginalUri,
    raw: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let mut v = parse_body(raw)?;
    let mut p = ctx.principal.clone();
    let op = uri.path().trim_start_matches("/v1/memory/");
    if ctx.is_service_key {
        scope_service_body(&mut v, &p, &state)?;
        identifier(&v, "tenant_id")?;
        identifier(&v, "workspace_id")?;
    } else {
        resolve_jwt_workspace_id(&mut v, &mut p, &state, false)?;
        apply_gateway_scope(&mut v, &p, &state, false)?;
    }
    // JWT callers cannot set delegated permissions. An authenticated gateway may only
    // narrow the service credential to the original user's workspace permissions.
    let delegated = v
        .as_object_mut()
        .and_then(|o| o.remove("_gateway_access"))
        .filter(|_| ctx.is_service_key);
    let admin = match &delegated {
        Some(access) => access["admin"] == true,
        None => ctx.is_service_key || p.role.as_deref() == Some("admin"),
    };
    let manager = admin
        || match &delegated {
            Some(access) => access["manage"] == true,
            None => {
                matches!(op, "forget" | "capabilities")
                    && auth::assert_workspace_access(&state.config, &mut p, true).is_ok()
            }
        };
    if op.starts_with("graph/") && !admin {
        return Err(ApiError::new(403, "Tenant administrator required"));
    }
    let stores = state.runtime_stores();
    let journal = &stores.journal;
    let scope = Scope::new(&v);

    // Publication, pending cleanup and observations must share the same journal
    // as writes and deletions. Only the outer gateway records the combined call.
    let stored_with_memory = matches!(
        op,
        "observe"
            | "observations"
            | "review"
            | "maintenance"
            | "forget"
            | "graph/schema"
            | "graph/publish"
            | "graph/retract"
    );
    if stored_with_memory && matches!(state.upstream, Some(GatewayUpstream::Http { .. })) {
        v["_gateway_access"] = json!({"admin":admin,"manage":manager});
        let response = call(&state, uri.path(), v).await?;
        if op == "forget" {
            for entry in response["deleted"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                journal.purge(&scope, entry, "")?;
            }
        }
        return Ok(Json(success_json(response)).into_response());
    }
    let data = match op {
        "demo" => demo().await?,
        "capabilities" => json!({
            "tenant_id":v["tenant_id"],"actor_user_id":v["actor_user_id"],
            "user_sync":admin && amf_memory_core::byrag_user_sync::ByragUserSyncConfig::from_env().enabled,
            "profile":if matches!(state.upstream,Some(GatewayUpstream::Http{..})){"upstream"}else if matches!(state.backend,MemoryBackendHandle::Local(_)){"simple"}else{"byrag"},
            "documents":ByragDocsClient::from_env().is_some(),
            "publish_facts":admin && ByragDocsClient::for_graph().is_some(),
            "team_traces":admin,"memory_graph":false,"manual":true,
            "can_manage":manager
        }),
        "traces" => {
            let all = v["team"] == true;
            if all && !admin {
                return Err(ApiError::new(403, "Team traces require an administrator"));
            }
            let traces = journal.recent(
                &scope,
                "trace",
                all,
                v["limit"].as_i64().unwrap_or(60).clamp(1, 300),
            )?;
            json!({"items":traces})
        }
        "passage" => {
            let trace = journal
                .get(&scope, "trace", identifier(&v, "trace_id")?)?
                .ok_or_else(|| ApiError::new(404, "Trace not found"))?;
            let reference = v["index"]
                .as_u64()
                .and_then(|i| trace["passages"].get(i as usize))
                .ok_or_else(|| ApiError::new(404, "No such passage"))?;
            let (Some(id), Some(revision)) = (
                reference["id"].as_str(),
                reference["passage_revision"].as_str(),
            ) else {
                return Err(ApiError::new(410, "Unversioned citation"));
            };
            let client = ByragDocsClient::from_env()
                .ok_or_else(|| ApiError::new(503, "Document service unavailable"))?;
            client
                .passage(&identity(&v), id, revision)
                .await
                .map_err(|(status, msg)| ApiError::new(status, msg))?
        }
        "receipt" => {
            let _guard = journal.lock(&scope).await;
            let tag = identifier(&v, "trace_id")?;
            let mut trace = journal
                .get(&scope, "trace", tag)?
                .ok_or_else(|| ApiError::new(404, "Trace not found"))?;
            if trace["delivery"] == "built_in" {
                return Err(ApiError::new(409, "Built-in delivery is already recorded"));
            }
            if trace["delivery"] == "preview" {
                return Err(ApiError::new(
                    409,
                    "A preview cannot be acknowledged as sent",
                ));
            }
            let ids = v["sent_entry_ids"]
                .as_array()
                .ok_or_else(|| ApiError::new(422, "sent_entry_ids must be an array"))?;
            if ids.iter().any(|id| {
                !id.is_string()
                    || !trace["selections"].as_array().is_some_and(|rows| {
                        rows.iter()
                            .any(|x| x["reason"] == "included" && &x["entry_id"] == id)
                    })
            }) {
                return Err(ApiError::new(
                    422,
                    "Only assembled entry IDs can be acknowledged",
                ));
            }
            if trace["delivery"] == "reported" && trace["sent_entry_ids"] != v["sent_entry_ids"] {
                return Err(ApiError::new(409, "Receipt already recorded"));
            }
            trace["delivery"] = json!("reported");
            trace["sent_entry_ids"] = json!(ids);
            journal.put(&scope, "trace", tag, &trace)?;
            trace
        }
        "observe" | "observations" | "review" => observations::handle(&state, &v, op).await?,
        "maintenance" => {
            let jobs = journal.recent(&scope, "forget", false, -1)?;
            let retractions = if admin {
                journal
                    .recent(&scope.shared(), "graph", false, -1)?
                    .into_iter()
                    .filter(|g| {
                        g["state"] == "retraction_pending"
                            && !jobs.iter().any(|job| {
                                job["graph_pending"]
                                    .as_array()
                                    .is_some_and(|ids| ids.contains(&g["entry_id"]))
                            })
                    })
                    .map(|g| g["entry_id"].clone())
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            json!({"forget":jobs,"retractions":retractions})
        }
        "forget" => revisions::forget(&state, &v, manager).await?,
        "graph/schema" | "graph/publish" | "graph/retract" if admin => {
            facts::handle(&state, &v, op).await?
        }
        _ => return Err(ApiError::new(403, "Tenant administrator required")),
    };
    Ok(Json(success_json(data)).into_response())
}
