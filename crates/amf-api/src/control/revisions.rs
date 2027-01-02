use super::*;

// Fingerprint a JSON object independent of the incoming map's insertion order.
fn fingerprint(payload: &Value) -> String {
    let mut sorted = payload.clone();
    sorted.sort_all_objects();
    digest(&sorted)
}

fn metadata(body: &mut Value) -> Result<(), ApiError> {
    if body["metadata"].is_null() {
        body["metadata"] = json!({});
    }
    if !body["metadata"].is_object() {
        return Err(ApiError::new(422, "metadata must be an object"));
    }
    for key in [
        "_request",
        "_fingerprint",
        "_versions",
        "revision",
        "revision_id",
        "source_actor",
    ] {
        body["metadata"].as_object_mut().unwrap().remove(key);
    }
    for k in [
        "expected_entry_id",
        "expected_revision_id",
        "fact_key",
        "source_event_id",
        "application_id",
    ] {
        if body.get(k).is_some() {
            body["metadata"][k] = json!(identifier(body, k)?);
        }
        if body["metadata"].get(k).is_some() {
            identifier(&body["metadata"], k)?;
        }
    }
    if let Some(origins) = body.get("derived_from").cloned() {
        body["metadata"]["derived_from"] = origins;
    }
    if let Some(origins) = body["metadata"].get("derived_from") {
        if !origins.as_array().is_some_and(|a| {
            a.len() <= 64
                && a.iter()
                    .all(|v| v.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 200))
        }) {
            return Err(ApiError::new(
                422,
                "derived_from must be a list of entry IDs",
            ));
        }
    }
    if body["metadata"].get("expected_revision_id").is_some() && body["tier"] != "preferences" {
        return Err(ApiError::new(
            422,
            "expected_revision_id is only for preferences",
        ));
    }
    if body["metadata"].get("source_event_id").is_some() || body.get("idempotency_key").is_some() {
        body["metadata"]["source_actor"] = body["actor_user_id"].clone();
    }
    if let Some(id) = body["metadata"]["expected_entry_id"]
        .as_str()
        .map(str::to_owned)
    {
        if body["tier"] == "preferences" {
            return Err(ApiError::new(
                422,
                "Use expected_revision_id for preferences",
            ));
        }
        let ids = json!([id]);
        for selector in [
            &body["supersedes"],
            &body["data"]["supersedes"],
            &body["metadata"]["supersedes"],
        ] {
            if !selector.is_null() && selector != &ids {
                return Err(ApiError::new(
                    422,
                    "Revision must target only the expected version",
                ));
            }
        }
        body["supersedes"] = ids;
        body["auto_supersede"] = json!(false);
    }
    Ok(())
}

fn receipt_key(body: &Value) -> Result<Option<String>, ApiError> {
    let meta = &body["metadata"];
    let token = if body.get("idempotency_key").is_some() {
        json!(["request", identifier(body, "idempotency_key")?])
    } else if let Some(event) = meta.get("source_event_id") {
        let preference_key = body["data"].get("key").unwrap_or(&meta["key"]);
        let mut token = json!([
            "event",
            event,
            body["tier"],
            meta["fact_key"],
            preference_key
        ]);
        // Trusted distillation can emit several distinct project facts from one round.
        // Keep their write receipts separate, but keep the event common for erasure.
        if body["tier"] == "semantic" && meta["source"] == "distill" {
            if let Some(dedupe) = meta["distill_dedupe"].as_str() {
                token.as_array_mut().unwrap().push(json!(dedupe));
            }
        }
        token
    } else {
        return Ok(None);
    };
    Ok(Some(digest(&json!([
        token,
        meta["application_id"],
        meta["user_id"]
    ]))))
}

// Store the server-generated parts only. Reconstruct text and native preference values
// from the identical, freshly authorized retry. Receipts are never a second memory store.
fn receipt(data: &Value, hash: &str) -> Value {
    let mut ack = data.clone();
    if let Some(obj) = ack["data"].as_object_mut() {
        obj.retain(|k, _| {
            matches!(
                k.as_str(),
                "entry_id"
                    | "recorded_at"
                    | "created_at"
                    | "updated_at"
                    | "expires_at"
                    | "supersedes"
            )
        });
    }
    json!({"fingerprint":hash,"entry_id":data["entry_id"],"result":ack})
}

fn replay(body: &Value, mut ack: Value) -> Result<Value, ApiError> {
    let req: WriteRequest =
        serde_json::from_value(body.clone()).map_err(|e| ApiError::new(422, e.to_string()))?;
    let mut data = canonical::normalize_write(&req)
        .map_err(|e| ApiError::from_backend(&e))?
        .data;
    if let Some(saved) = ack["data"].as_object_mut() {
        data.append(saved);
    }
    ack["data"] = Value::Object(data);
    Ok(ack)
}

fn linked(row: &Value, origin: &Value) -> bool {
    let meta = &row["metadata"];
    let event = string(meta, "source_event_id");
    let other = &origin["metadata"];
    (!event.is_empty()
        && event == string(other, "source_event_id")
        && meta["source_actor"] == other["source_actor"]
        && meta["application_id"] == other["application_id"])
        || meta["derived_from"]
            .as_array()
            .is_some_and(|ids| ids.contains(&origin["entry_id"]))
        || meta["supersedes"]
            .as_array()
            .is_some_and(|ids| ids.contains(&origin["entry_id"]))
}

fn targets(body: &Value) -> Vec<String> {
    [
        &body["supersedes"],
        &body["data"]["supersedes"],
        &body["metadata"]["supersedes"],
    ]
    .into_iter()
    .find_map(Value::as_array)
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .map(str::to_owned)
    .collect()
}

pub(crate) async fn save(state: &AppState, mut body: Value) -> Result<Value, ApiError> {
    metadata(&mut body)?;
    let scope = Scope::new(&body);
    let stores = state.runtime_stores();
    let _guard = stores.journal.lock(&scope).await;
    save_locked(state, body).await
}

// The caller holds the workspace lock. Review, write and forget must be serialized together.
pub(super) async fn save_locked(state: &AppState, mut body: Value) -> Result<Value, ApiError> {
    let scope = Scope::new(&body);
    let stores = state.runtime_stores();
    let j = &stores.journal;
    let token = receipt_key(&body)?;
    let ids = targets(&body);
    let event = string(&body["metadata"], "source_event_id");
    let derived = &body["metadata"]["derived_from"];
    let candidate = body["tier"] == "semantic"
        && body["metadata"]["source"] == "distill"
        && !env_bool("AMF_TRUST_DISTILLED_PROJECT_WRITES", false);
    if j.blocked(&scope, event, derived)? || j.blocked(&scope, "", &json!(ids))? {
        return Err(ApiError::new(410, "This source was forgotten"));
    }
    if candidate {
        return observations::distill_candidate(j, &scope, &body);
    }
    let hash = fingerprint(&body);
    if let Some(key) = &token {
        if j.get(&scope, "forgotten_request", key)?.is_some() {
            return Err(ApiError::new(410, "This write was forgotten"));
        }
        if let Some(mut stored) = j.get(&scope, "receipt", key)? {
            if stored["fingerprint"] != hash {
                return Err(ApiError::new(
                    409,
                    "Idempotency key already used with different content",
                ));
            }
            if stored["result"].is_object() {
                return replay(&body, stored["result"].take());
            }
            // Recover a process interruption after the backend committed but before we
            // could acknowledge. Refuse to silently create a second assertion.
            let rows = inventory(state, &body, None).await?;
            if let Some(row) = rows.iter().find(|r| {
                r["metadata"]["_request"] == *key && r["metadata"]["_fingerprint"] == hash
            }) {
                let ack = json!({"entry_id":row["entry_id"],"path":row["path"],"line_start":row["line"],
                    "data":row["data"],"created_at":row["created_at"],"recovered":true});
                j.put(&scope, "receipt", key, &receipt(&ack, &hash))?;
                return Ok(ack);
            }
        }
        body["metadata"]["_request"] = json!(key);
        body["metadata"]["_fingerprint"] = json!(hash);
    }

    let mut fact_key = string(&body["metadata"], "fact_key").to_owned();
    if !fact_key.is_empty() && body["tier"] != "semantic" {
        return Err(ApiError::new(
            422,
            "fact_key is only valid for semantic memories",
        ));
    }
    let prior = if let Some(id) = ids.first() {
        match item(state, &body, id).await {
            Ok(row) => {
                let expected = &body["metadata"]["expected_entry_id"];
                if !expected.is_null() && row["tier"] != body["tier"] {
                    return Err(ApiError::new(422, "A revision cannot change tiers"));
                }
                let m = &row["metadata"];
                if canonical::entry_is_superseded(m.as_object().unwrap_or(&Map::new())) {
                    return Err(ApiError::json_error(
                        409,
                        json!({"reason":"already_revised","current_entry_id":m["superseded_by"]}),
                    ));
                }
                let prev = string(m, "fact_key");
                if !prev.is_empty() && !fact_key.is_empty() && prev != fact_key {
                    return Err(ApiError::new(409, "fact_key changed"));
                }
                if fact_key.is_empty() {
                    fact_key = prev.into();
                }
                body["metadata"]["revision"] = json!(m["revision"].as_u64().unwrap_or(1) + 1);
                Some(row)
            }
            Err(e)
                if e.status == StatusCode::NOT_FOUND
                    && body["metadata"]["expected_entry_id"].is_null() =>
            {
                None
            }
            Err(e) if e.status == StatusCode::NOT_FOUND => {
                return Err(ApiError::new(409, "Revision no longer available"))
            }
            Err(e) => return Err(e),
        }
    } else {
        None
    };
    if !fact_key.is_empty() {
        let rows = inventory(state, &body, Some("semantic")).await?;
        if let Some(current) = rows.iter().find(|r| {
            r["metadata"]["fact_key"] == fact_key && r["metadata"]["superseded_by"].is_null()
        }) {
            if body["metadata"]["expected_entry_id"] != current["entry_id"] {
                return Err(ApiError::json_error(
                    409,
                    json!({"reason":"expected_entry_id_required","current_entry_id":current["entry_id"]}),
                ));
            }
        }
        body["metadata"]["fact_key"] = json!(fact_key);
        if body["metadata"]["revision"].is_null() {
            body["metadata"]["revision"] = json!(1);
        }
    }
    if let Some(key) = &token {
        j.put(
            &scope,
            "receipt",
            key,
            &json!({"fingerprint":hash,"pending":true}),
        )?;
    }
    let mut result = match call(state, "/v1/memory/write", body.clone()).await {
        Ok(data) => data,
        Err(e) => {
            if e.status.is_client_error() {
                if let Some(key) = &token {
                    j.remove(&scope, "receipt", key)?;
                }
            }
            return Err(e);
        }
    };
    if let Some(old) = prior {
        if old["tier"] == "semantic" {
            let summaries = inventory(state, &body, Some("stm")).await;
            if let Ok(rows) = summaries {
                let mut reviews = Vec::new();
                for row in rows {
                    let explicit = linked(&row, &old);
                    if !explicit
                        && !amf_memory_core::conflicting_measure(
                            string(&result["data"], "text"),
                            string(&row["data"], "summary"),
                        )
                    {
                        continue;
                    }
                    let id = string(&row, "entry_id");
                    let rule = json!({"id":id,"valid_from":result["data"]["valid_from"],"at":result["data"]["recorded_at"],"linked":explicit});
                    j.put(&scope.shared(), "hold", id, &rule)?;
                    reviews.push(rule);
                }
                if !reviews.is_empty() {
                    result["summary_review"] = json!(reviews);
                }
            } else {
                result["summary_check"] = json!("pending");
            }
        }
    }
    for id in result["superseded"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect::<Vec<_>>()
    {
        if !facts::retire(j, &body, &id).await? {
            result["graph_cleanup"] = json!("pending");
        }
    }
    if let Some(key) = &token {
        j.put(&scope, "receipt", key, &receipt(&result, &hash))?;
    }
    Ok(result)
}

pub(crate) async fn delete(state: &AppState, body: Value) -> Result<Value, ApiError> {
    let stores = state.runtime_stores();
    let j = &stores.journal;
    let s = Scope::new(&body);
    let _guard = j.lock(&s).await;
    let ids = if let Some(id) = body["entry_id"].as_str().filter(|x| !x.is_empty()) {
        vec![id.to_string()]
    } else {
        let rows = inventory(state, &body, None).await?;
        rows.iter()
            .filter(|row| {
                row["path"] == body["path"]
                    && (string(&body, "key").is_empty() || row["data"]["key"] == body["key"])
            })
            .map(|r| string(r, "entry_id").to_owned())
            .collect()
    };
    let mut data = call(state, "/v1/memory/delete", body.clone()).await?;
    if data["deleted"] != true {
        return Ok(data);
    }
    for id in ids {
        j.purge(&s, &id, "")?;
        if !facts::retire(j, &body, &id).await? {
            data["graph_cleanup"] = json!("pending");
        }
    }
    Ok(data)
}

pub(super) async fn forget(state: &AppState, v: &Value, manager: bool) -> Result<Value, ApiError> {
    let stores = state.runtime_stores();
    let j = &stores.journal;
    let s = Scope::new(v);
    let _guard = j.lock(&s).await;
    if v.get("job_id").is_some() {
        if v["confirm"] != true {
            return Err(ApiError::new(422, "Confirm retry"));
        }
        let job = j
            .get(&s, "forget", identifier(v, "job_id")?)?
            .ok_or_else(|| ApiError::new(404, "Pending job not found"))?;
        if job["manager"] == true && !manager || job["role"] != v["actor_role"] {
            return Err(ApiError::new(
                403,
                "Original authorization required to resume",
            ));
        }
        let rows = inventory(state, v, None).await?;
        return execute_forget(state, v, &s, job, &rows).await;
    }
    let id = identifier(v, "entry_id")?;
    let rows = inventory(state, v, None).await?;
    let root = rows
        .iter()
        .find(|row| row["entry_id"] == id)
        .ok_or_else(|| ApiError::new(404, "Memory not found"))?;
    if root["tier"] == "semantic" && !manager {
        return Err(ApiError::new(
            403,
            "Workspace owner required for shared facts",
        ));
    }
    let selected = related_ids(&rows, id, manager);
    let targets: Vec<_> = rows
        .iter()
        .filter(|row| {
            (manager || row["tier"] != "semantic") && selected.contains(string(row, "entry_id"))
        })
        .collect();
    let preview:Vec<_>=targets.iter().map(|r|json!({
        "entry_id":r["entry_id"],"tier":r["tier"],"revision_id":r["metadata"]["revision_id"],
        "recorded_at":r["data"]["recorded_at"]
    })).collect();
    let plan = digest(&json!([s.space, s.actor, id, preview]));
    if v["confirm"] != true {
        return Ok(json!({"preview":preview,"plan":plan,"external_messages":"outside_scope"}));
    }
    if v["plan"] != plan {
        return Err(ApiError::new(409, "Impact changed. Preview again."));
    }
    // Persist only the approved identifiers and revisions. No text is copied into the job.
    let job = json!({"job_id":plan,"created_at":now_iso(),"manager":manager,"role":v["actor_role"],
        "targets":preview,"deleted":[],"pending":preview.iter().map(|r|&r["entry_id"]).collect::<Vec<_>>(),
        "graph_pending":[]});
    j.put(&s, "forget", &plan, &job)?;
    execute_forget(state, v, &s, job, &rows).await
}

fn related_ids<'a>(rows: &'a [Value], root: &'a str, manager: bool) -> HashSet<&'a str> {
    use std::collections::HashMap;
    let mut dependents: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut first_in_event: HashMap<String, &str> = HashMap::new();
    for row in rows {
        if row["tier"] == "semantic" && !manager {
            continue;
        }
        let meta = &row["metadata"];
        let id = string(row, "entry_id");
        let event = string(meta, "source_event_id");
        if !event.is_empty() {
            let key = digest(&json!([
                meta["source_actor"],
                meta["application_id"],
                event
            ]));
            if let Some(first) = first_in_event.insert(key, id) {
                dependents.entry(first).or_default().push(id);
                dependents.entry(id).or_default().push(first);
            }
        }
        for k in ["derived_from", "supersedes"] {
            for target in meta[k]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                dependents.entry(target).or_default().push(id);
                if k == "supersedes" {
                    dependents.entry(id).or_default().push(target);
                }
            }
        }
    }
    let mut stack = vec![root];
    let mut selected = HashSet::new();
    while let Some(id) = stack.pop() {
        if selected.insert(id) {
            stack.extend(dependents.remove(id).unwrap_or_default());
        }
    }
    selected
}

async fn execute_forget(
    state: &AppState,
    v: &Value,
    s: &Scope,
    mut job: Value,
    rows: &[Value],
) -> Result<Value, ApiError> {
    let stores = state.runtime_stores();
    let j = &stores.journal;
    let by_id: std::collections::HashMap<_, _> =
        rows.iter().map(|r| (string(r, "entry_id"), r)).collect();
    let mut deleted = job["deleted"].as_array().cloned().unwrap_or_default();
    let mut pending = Vec::new();
    let mut graph_pending = Vec::new();
    for target in job["targets"].as_array().into_iter().flatten() {
        let id = &target["entry_id"];
        let entry = string(target, "entry_id");
        if !deleted.contains(id) {
            if let Some(row) = by_id.get(entry) {
                if target["revision_id"] != row["metadata"]["revision_id"]
                    || target["recorded_at"] != row["data"]["recorded_at"]
                {
                    return Err(ApiError::new(
                        409,
                        "A version changed. Review the impact again.",
                    ));
                }
                let meta = &row["metadata"];
                for revision in
                    std::iter::once(meta).chain(meta["_versions"].as_array().into_iter().flatten())
                {
                    let mut source = s.clone();
                    if let Some(actor) = revision["source_actor"].as_str() {
                        source.actor = actor.to_string();
                    }
                    if let Some(key) = revision["_request"].as_str() {
                        j.put(&source, "forgotten_request", key, &json!(true))?;
                    }
                    let historical = revision["id"].as_str().unwrap_or(entry);
                    j.mark_forgotten(&source, historical, string(revision, "source_event_id"))?;
                }
                let mut request = identity_fields(v);
                request["entry_id"] = id.clone();
                match call(state, "/v1/memory/delete", request).await {
                    Ok(data) if data["deleted"] == true => deleted.push(id.clone()),
                    _ => pending.push(id.clone()),
                }
            } else {
                // Includes a process interruption after deletion, before the job was updated.
                deleted.push(id.clone());
            }
        }
        if !facts::retire(j, v, entry).await? {
            graph_pending.push(id.clone());
        }
    }
    let job_id = string(&job, "job_id").to_owned();
    if pending.is_empty() && graph_pending.is_empty() {
        j.remove(s, "forget", &job_id)?;
    } else {
        job["deleted"] = json!(deleted);
        job["pending"] = json!(pending);
        job["graph_pending"] = json!(graph_pending);
        j.put(s, "forget", &job_id, &job)?;
    }
    Ok(
        json!({"job_id":job_id,"deleted":deleted,"pending":pending,"graph_pending":graph_pending,
        "complete":pending.is_empty()&&graph_pending.is_empty(),"external_messages":"outside_scope"}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_event_can_produce_several_independent_writes() {
        let key = |v: &Value| receipt_key(v).ok().flatten().unwrap();
        let first = json!({"tier":"semantic","metadata":{"source":"distill","source_event_id":"round1","distill_dedupe":"one"}});
        let mut second = first.clone();
        second["content"] = json!("replayed content");
        assert_eq!(key(&first), key(&second));
        second["metadata"]["distill_dedupe"] = json!("two");
        assert_ne!(key(&first), key(&second));
        let pref =
            json!({"tier":"preferences","metadata":{"key":"lang","source_event_id":"round1"}});
        let mut alt = pref.clone();
        alt["data"] = json!({"key":"lang"});
        assert_eq!(key(&pref), key(&alt));
        alt["data"]["key"] = json!("style");
        assert_ne!(key(&pref), key(&alt));
    }
}
