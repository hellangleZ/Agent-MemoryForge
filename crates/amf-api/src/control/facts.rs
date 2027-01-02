//! Explicit promotion of a stored, reviewed assertion. No graph client in the memory read path.
use super::*;

fn projection(row: &Value, request: &Value) -> Result<Value, ApiError> {
    let meta = &row["metadata"];
    let filters = canonical::TimeFilters {
        valid_at: Some((now_iso(), chrono::Utc::now().timestamp())),
        ..Default::default()
    };
    if row["tier"] != "semantic"
        || row["scope"].as_str().or_else(|| meta["scope"].as_str()) != Some("project")
        || !canonical::item_passes_filters(row, &filters)
        || !meta["superseded_by"].is_null()
        || !meta["valid_until"].is_null()
        || !meta["expires_at"].is_null()
        || !meta["expires_at_s"].is_null()
    {
        return Err(ApiError::new(
            422,
            "Only current, non-expiring shared assertions may be published",
        ));
    }
    let rel = &row["data"]["relationship"];
    let relation = identifier(request, "relation")?;
    if canonical::canonicalize_relation(relation).ok().as_deref() != Some(string(rel, "relation")) {
        return Err(ApiError::new(
            422,
            "The ontology predicate must match the stored relationship",
        ));
    }
    let subject = identifier(rel, "subject")?;
    let object = identifier(rel, "object")?;
    Ok(
        json!({"schema_revision":identifier(request,"schema_revision")?,"entry_id":identifier(row,"entry_id")?,
              "subject":{"name":subject,"type":identifier(request,"subject_type")?},
              "relation":relation,"object":{"name":object,"type":identifier(request,"object_type")?},
              "dry_run":request["confirm_tenant_share"]!=true}),
    )
}

pub(super) async fn handle(state: &AppState, v: &Value, op: &str) -> Result<Value, ApiError> {
    let client = ByragDocsClient::for_graph()
        .ok_or_else(|| ApiError::new(409, "Fact publication is not configured"))?;
    let stores = state.runtime_stores();
    let j = &stores.journal;
    let s = Scope::new(v).shared();
    let who = identity(v);
    let error = |(code, msg)| ApiError::new(code, msg);
    if op == "graph/schema" {
        let mut schema = client
            .fact_request(&who, "schema", &Value::Null)
            .await
            .map_err(error)?;
        if !schema["schema_revision"].is_string() || schema["strict_mode"] != true {
            return Err(ApiError::new(502, "No enforced fact schema"));
        }
        schema["publications"] = json!(j.recent(&s, "graph", false, -1)?);
        return Ok(schema);
    }
    let _guard = j.lock(&s).await;
    let id = identifier(v, "entry_id")?;
    if op == "graph/retract" {
        if v["confirm"] != true {
            return Err(ApiError::new(422, "Confirm retraction"));
        }
        let result = client
            .fact_request(&who, "retract", &json!({"entry_id":id}))
            .await
            .map_err(error)?;
        if result["retracted"] != true {
            return Err(ApiError::new(502, "Missing retraction receipt"));
        }
        j.remove(&s, "graph", id)?;
        return Ok(result);
    }
    let row = item(state, v, id).await?;
    let payload = projection(&row, v)?;
    let publish = payload["dry_run"] == false;
    let prior = j.get(&s, "graph", id)?;
    if publish {
        if let Some(previous) = prior.as_ref() {
            if previous["fingerprint"] != digest(&payload) {
                return Err(ApiError::new(
                    409,
                    "Retract the earlier projection before changing its mapping",
                ));
            }
        }
        j.put(
            &s,
            "graph",
            id,
            &json!({"entry_id":id,"state":"pending","fingerprint":digest(&payload)}),
        )?;
    }
    let result = match client.fact_request(&who, "publish", &payload).await {
        Ok(result) => result,
        Err((status, msg)) => {
            // Only definitive pre-write rejections are safe to clear. A timeout can hide a commit.
            if publish && matches!(status, 409 | 422) {
                if let Some(previous) = prior {
                    j.put(&s, "graph", id, &previous)?;
                } else {
                    j.remove(&s, "graph", id)?;
                }
            }
            return Err(ApiError::new(status, msg));
        }
    };
    if result["validated"] != true
        || result["published"] != publish
        || result["schema_revision"] != payload["schema_revision"]
    {
        return Err(ApiError::new(502, "Missing publication receipt"));
    }
    if publish {
        j.put(&s,"graph",id,&json!({"entry_id":id,"state":"published","fingerprint":digest(&payload),"schema_revision":payload["schema_revision"]}))?;
    }
    Ok(result)
}

// Failures are visible and retryable. A graph service outage must never roll back a memory edit.
pub(super) async fn retire(j: &Journal, v: &Value, id: &str) -> Result<bool, ApiError> {
    let s = Scope::new(v).shared();
    if j.get(&s, "graph", id)?.is_none() {
        return Ok(true);
    }
    j.put(
        &s,
        "graph",
        id,
        &json!({"entry_id":id,"state":"retraction_pending"}),
    )?;
    if let Some(client) = ByragDocsClient::for_graph() {
        if client
            .fact_request(&identity(v), "retract", &json!({"entry_id":id}))
            .await
            .is_ok_and(|d| d["retracted"] == true)
        {
            j.remove(&s, "graph", id)?;
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn graph_names_come_from_current_shared_memory_only() {
        let request = json!({"subject_type":"Service","object_type":"Cluster","relation":"DEPLOYED_IN",
            "subject":"wrong","schema_revision":"v1"});
        let mut row = json!({"entry_id":"memory1","tier":"semantic","scope":"project","metadata":{},
            "data":{"relationship":{"subject":"orders","relation":"deployed_in","object":"east"}}});
        let payload = projection(&row, &request).ok().unwrap();
        assert_eq!(payload["dry_run"], true);
        assert_eq!(payload["subject"]["name"], "orders");
        row["metadata"]["superseded_by"] = json!("memory2");
        assert!(projection(&row, &request).is_err());
        row["metadata"] = json!({});
        row["scope"] = json!("user");
        assert!(projection(&row, &request).is_err());
        row["scope"] = json!("project");
        row["tier"] = json!("preferences");
        assert!(projection(&row, &request).is_err());
    }
}
