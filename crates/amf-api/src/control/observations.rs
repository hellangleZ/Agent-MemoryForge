use super::*;

// Capture only the selected user statement. External observation never harvests a conversation.
fn queue(j: &Journal, s: &Scope, v: &Value, distill: bool) -> Result<Value, ApiError> {
    let event = identifier(v, "event_id")?;
    let text = string(v, "text");
    let id = digest(&json!([event, if distill { text } else { "" }]));
    if j.blocked(s, event, &Value::Null)? {
        return Err(ApiError::new(410, "Event was forgotten"));
    }
    let hash = digest(&json!([
        text,
        v["tier"],
        v["key"],
        v["consent"],
        v["author"]
    ]));
    if let Some(prior) = j.get(s, "observation", &id)? {
        if prior["fingerprint"] != hash {
            return Err(ApiError::new(
                409,
                "This event has already been submitted with different content",
            ));
        }
        return Ok(prior);
    }
    let reason = if v["consent"] != true {
        Some("no_consent")
    } else if v["author"] != "user" {
        Some("not_user_authored")
    } else if text.is_empty() || text.chars().count() > 4000 {
        Some("select_one_statement")
    } else if !matches!(v["tier"].as_str(), Some("semantic" | "preferences") | None) {
        Some("unsupported_tier")
    } else {
        None
    };
    let mut row = json!({"event_id":event,"job_id":id,"fingerprint":hash,"created_at":now_iso(),
       "state":if reason.is_some(){"skipped"}else{"queued"},"reason":reason});
    if reason.is_none() {
        row["text"] = json!(text);
        row["tier"] = v["tier"].clone();
        row["key"] = v["key"].clone();
        row["conversation_id"] = v["conversation_id"].clone();
        if distill {
            row["suggestion"] = v["suggestion"].clone();
        }
    }
    j.put(s, "observation", &id, &row)?;
    Ok(row)
}

fn extract(j: &Journal, s: &Scope, mut row: Value) -> Result<Value, ApiError> {
    if row["state"] != "queued" {
        return Ok(row);
    }
    let text = string(&row, "text");
    let statement = text
        .strip_prefix("请记住")
        .or_else(|| text.strip_prefix("记住"))
        .unwrap_or(text)
        .trim_start_matches([' ', '，', '。', '：', ':'])
        .to_owned();
    let lower = statement.to_lowercase();
    let preference = [
        "我偏好",
        "我希望",
        "以后请",
        "我喜欢",
        "i prefer ",
        "please always ",
    ]
    .iter()
    .any(|cue| lower.starts_with(cue));
    if statement.is_empty() {
        row["state"] = json!("skipped");
        row["reason"] = json!("empty_statement");
        row["text"] = Value::Null;
    } else {
        if row["tier"].is_null() {
            row["tier"] = json!(if preference {
                "preferences"
            } else {
                "semantic"
            });
        }
        row["text"] = json!(statement);
        row["state"] = json!("awaiting_confirmation");
    }
    j.put(s, "observation", string(&row, "job_id"), &row)?;
    Ok(row)
}

pub(super) fn distill_candidate(j: &Journal, s: &Scope, body: &Value) -> Result<Value, ApiError> {
    let proposal = json!({"event_id":body["metadata"]["source_event_id"],"author":"user","consent":true,"tier":"semantic",
        "text":body["content"],"suggestion":body["data"],"conversation_id":body["metadata"]["conversation_id"]});
    let row = extract(j, s, queue(j, s, &proposal, true)?)?;
    Ok(json!({"candidate":true,"state":row["state"],"job_id":row["job_id"]}))
}

pub(super) async fn handle(state: &AppState, v: &Value, op: &str) -> Result<Value, ApiError> {
    let s = Scope::new(v);
    if s.actor.is_empty() {
        return Err(ApiError::new(422, "A user identity is required"));
    }
    let j = state.runtime_stores().journal.clone();
    let guard = j.lock(&s).await;
    if op == "observe" {
        let row = queue(&j, &s, v, false)?;
        let id = string(&row, "job_id").to_owned();
        drop(guard);
        tokio::spawn(async move {
            let _guard = j.lock(&s).await;
            if let Ok(Some(task)) = j.get(&s, "observation", &id) {
                let _ = extract(&j, &s, task);
            }
        });
        return Ok(row);
    }
    if op == "observations" {
        // Polling is also crash recovery for queued events.
        let rows = if let Some(id) = v["job_id"].as_str() {
            j.get(&s, "observation", id)?.into_iter().collect()
        } else {
            j.recent(&s, "observation", false, 100)?
        };
        let rows = rows
            .into_iter()
            .map(|r| extract(&j, &s, r))
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(json!({"items":rows}));
    }
    let id = identifier(v, "job_id")?;
    let mut row = j
        .get(&s, "observation", id)?
        .ok_or_else(|| ApiError::new(404, "Observation not found"))?;
    if row["state"] == "written" {
        return Ok(row);
    }
    if row["state"] != "awaiting_confirmation" {
        return Err(ApiError::new(409, "This candidate cannot be reviewed"));
    }
    if v["action"] == "dismiss" {
        row["state"] = json!("skipped");
        row["reason"] = json!("dismissed");
        row["text"] = Value::Null;
        row["suggestion"] = Value::Null;
        j.put(&s, "observation", id, &row)?;
        return Ok(row);
    }
    if v["action"] != "approve" {
        return Err(ApiError::new(
            422,
            "Review action must be approve or dismiss",
        ));
    }
    let mut body = identity_fields(v);
    let text = v["text"].as_str().unwrap_or(string(&row, "text")).trim();
    if text.is_empty() || text.chars().count() > 4000 {
        return Err(ApiError::new(422, "Select one statement"));
    }
    body["tier"] = row["tier"].clone();
    body["content"] = json!(text);
    body["metadata"] =
        json!({"source":"confirmed","user_id":s.actor,"source_event_id":row["event_id"]});
    body["idempotency_key"] = json!(format!("review-{id}"));
    if row["tier"] == "preferences" {
        let key = v["key"].as_str().unwrap_or(string(&row, "key")).trim();
        if key.is_empty() {
            return Err(ApiError::new(422, "A preference key is required"));
        }
        body["scope"] = json!("user");
        body["data"] = json!({"key":key,"value":text});
    } else {
        if v["confirm_share"] != true {
            return Err(ApiError::new(
                422,
                "Explicit workspace sharing confirmation required",
            ));
        }
        body["scope"] = json!("project");
        body["data"] = json!({"text":text,"source":"confirmed","category":"fact"});
        if text == row["text"] && row["suggestion"].is_object() {
            for key in [
                "category",
                "relationship",
                "valid_from",
                "valid_until",
                "occurred_at",
            ] {
                body["data"][key] = row["suggestion"][key].clone();
            }
        }
    }
    // Keep the same workspace lock through the write and its receipt. If interrupted,
    // retrying this approval uses the identical idempotency key to recover the stored entry.
    body["metadata"]["source_actor"] = json!(s.actor);
    let stored = revisions::save_locked(state, body).await;
    match stored {
        Ok(out) => {
            row["state"] = json!("written");
            row["entry_id"] = out["entry_id"].clone();
            row["text"] = Value::Null;
            row["suggestion"] = Value::Null;
            j.put(&s, "observation", id, &row)?;
            Ok(row)
        }
        Err(e) => {
            row["state"] = json!("awaiting_confirmation");
            j.put(&s, "observation", id, &row)?;
            Err(e)
        }
    }
}

// Built-in agent writes use the same consent boundary as an external agent.
pub(crate) struct ManagedBackend {
    pub inner: Arc<dyn MemoryBackend>,
    pub journal: Arc<Journal>,
}
#[async_trait::async_trait]
impl MemoryBackend for ManagedBackend {
    fn name(&self) -> &str {
        self.inner.name()
    }
    async fn write(&self, mut req: WriteRequest) -> Result<Value, BackendError> {
        let actor = req.actor_user_id.as_deref().unwrap_or_default();
        let s = Scope::from_ids(&req.tenant_id, &req.workspace_id, actor);
        let _guard = self.journal.lock(&s).await;
        let body = json!(req);
        let failure = |e: ApiError| {
            BackendError::new(
                e.status.as_u16(),
                e.detail.as_str().unwrap_or("Memory control failed"),
            )
        };
        if self
            .journal
            .blocked(
                &s,
                string(&body["metadata"], "source_event_id"),
                &body["metadata"]["derived_from"],
            )
            .map_err(failure)?
        {
            return Err(BackendError::new(410, "Event was forgotten"));
        }
        if req.tier == "semantic"
            && body["metadata"]["source"] == "distill"
            && !env_bool("AMF_TRUST_DISTILLED_PROJECT_WRITES", false)
        {
            return distill_candidate(&self.journal, &s, &body).map_err(failure);
        }
        if req.metadata.contains_key("source_event_id") {
            req.metadata.insert("source_actor".into(), json!(actor));
        }
        self.inner.write(req).await
    }
    async fn search(&self, r: SearchRequest) -> Result<Value, BackendError> {
        self.inner.search(r).await
    }
    async fn read(&self, r: ReadRequest) -> Result<Value, BackendError> {
        self.inner.read(r).await
    }
    async fn get(&self, r: GetRequest) -> Result<Value, BackendError> {
        self.inner.get(r).await
    }
    async fn delete(&self, r: DeleteRequest) -> Result<Value, BackendError> {
        self.inner.delete(r).await
    }
    async fn stats(&self, t: &str, w: &str) -> Result<Value, BackendError> {
        self.inner.stats(t, w).await
    }
    async fn rebuild_index(&self, t: &str, w: &str) -> Result<Value, BackendError> {
        self.inner.rebuild_index(t, w).await
    }
    async fn retrieve(&self, r: RetrieveRequest) -> Result<RetrieveData, BackendError> {
        self.inner.retrieve(r).await
    }
    async fn status(&self) -> Value {
        self.inner.status().await
    }
}
