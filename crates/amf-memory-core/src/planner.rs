use amf_clients::{DecisionClient, DecisionTuning};
use amf_contract::ContextRequest;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

const STM_BUCKETS: [i64; 4] = [0, 2, 5, 15];
const SEMANTIC_BUCKETS: [i64; 4] = [0, 2, 5, 10];
pub const MAX_PLANNER_BUDGET_MS: u64 = 150;
pub const DEFAULT_PLANNER_BUDGET_MS: u64 = 150;

pub fn planner_budget_ms_from(raw: Option<&str>) -> u64 {
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .map(|ms| ms.clamp(1, MAX_PLANNER_BUDGET_MS))
        .unwrap_or(DEFAULT_PLANNER_BUDGET_MS)
}

pub fn planner_enabled_from(raw: Option<&str>) -> bool {
    raw.map(|s| {
        let v = s.trim().to_lowercase();
        ["1", "true", "yes", "on"].contains(&v.as_str())
    })
    .unwrap_or(false)
}

/// Retrieval plan produced exclusively by A102 `/decide` (never by an LLM).
/// On planner failure/unavailability callers keep the request defaults unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextPlan {
    pub include_preferences: bool,
    pub include_stm: bool,
    pub stm_last_k: i64,
    pub include_semantic: bool,
    pub semantic_top_k: i64,
    pub include_graph: bool,
    pub graph_top_k: i64,
    pub notes: String,
}

impl ContextPlan {
    pub fn from_request(req: &ContextRequest) -> Self {
        Self {
            include_preferences: req.include_preferences,
            include_stm: req.include_stm,
            stm_last_k: req.stm_last_k,
            include_semantic: req.include_semantic,
            semantic_top_k: req.semantic_top_k.unwrap_or(req.top_k),
            include_graph: req.include_graph,
            graph_top_k: req.graph_top_k.unwrap_or(req.top_k),
            notes: "request_defaults".into(),
        }
    }

    fn apply_to(&self, req: &mut ContextRequest) {
        req.include_preferences = self.include_preferences;
        req.include_stm = self.include_stm;
        req.stm_last_k = self.stm_last_k;
        req.include_semantic = self.include_semantic;
        req.semantic_top_k = Some(self.semantic_top_k);
        req.include_graph = self.include_graph;
        req.graph_top_k = Some(self.graph_top_k);
    }
}

/// A102 Decision-backed context planner with single-flight, bounded 429 retry
/// inside a <=150ms wall-clock budget, and deterministic no-plan fallback.
/// Never invokes Muse or any LLM.
pub struct ContextPlanner {
    decision: Arc<DecisionClient>,
    enabled: bool,
    min_confidence: f64,
    budget: Duration,
}

impl ContextPlanner {
    pub fn from_env(http: reqwest::Client) -> Self {
        // Default false so `simple` is truly zero-external-dependency out of the box
        // and hermetic tests never touch the network; opt in with CONTEXT_PLANNER_ENABLED=1.
        let enabled =
            planner_enabled_from(std::env::var("CONTEXT_PLANNER_ENABLED").ok().as_deref());
        let budget_ms =
            planner_budget_ms_from(std::env::var("CONTEXT_PLANNER_TIMEOUT_MS").ok().as_deref());
        let max_retries = std::env::var("CONTEXT_PLANNER_MAX_RETRIES")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(1)
            .min(3);
        let min_confidence = std::env::var("CONTEXT_PLANNER_MIN_CONFIDENCE")
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        let decision = DecisionClient::from_env(http).with_tuning(DecisionTuning {
            timeout_budget: Duration::from_millis(budget_ms),
            max_retries,
            retry_base_delay: Duration::from_millis(25),
        });
        Self {
            decision: Arc::new(decision),
            enabled,
            min_confidence,
            budget: Duration::from_millis(budget_ms),
        }
    }

    pub fn new(decision: Arc<DecisionClient>, enabled: bool, min_confidence: f64) -> Self {
        let budget = decision
            .timeout_budget
            .min(Duration::from_millis(MAX_PLANNER_BUDGET_MS));
        Self {
            decision,
            enabled,
            min_confidence,
            budget,
        }
    }

    pub fn decision_client(&self) -> &Arc<DecisionClient> {
        &self.decision
    }

    pub fn enabled(&self) -> bool {
        self.enabled && self.decision.is_configured()
    }

    pub fn timeout_budget_ms(&self) -> u64 {
        self.budget.as_millis().try_into().unwrap_or(u64::MAX)
    }

    /// Returns `Some(plan)` on a usable A102 decision, `None` on disabled / error /
    /// timeout / unparseable response so callers deterministically keep defaults.
    pub async fn plan(&self, req: &ContextRequest) -> Option<ContextPlan> {
        if !self.enabled() || req.query.trim().is_empty() {
            return None;
        }
        let defaults = ContextPlan::from_request(req);
        let state = json!({
            "user_query": req.query.chars().take(1500).collect::<String>(),
            "defaults": {
                "include_preferences": defaults.include_preferences,
                "include_stm": defaults.include_stm,
                "stm_last_k": defaults.stm_last_k,
                "include_semantic": defaults.include_semantic,
                "semantic_top_k": defaults.semantic_top_k,
                "include_graph": defaults.include_graph,
                "graph_top_k": defaults.graph_top_k,
            }
        });
        let questions = json!({
            "include_preferences": {
                "type": "choice",
                "instructions": "Should the agent retrieve durable user preferences for this query?",
                "criteria": {"include": "Preferences likely help answer", "exclude": "Preferences not needed"}
            },
            "include_stm": {
                "type": "choice",
                "instructions": "Should the agent retrieve recent conversation memory (STM)?",
                "criteria": {"include": "Recent turns or ongoing task context needed", "exclude": "Standalone question, STM not needed"}
            },
            "include_semantic": {
                "type": "choice",
                "instructions": "Should the agent search durable semantic facts?",
                "criteria": {"include": "Factual knowledge recall likely helps", "exclude": "Factual lookup not needed"}
            },
            "include_graph": {
                "type": "choice",
                "instructions": "Should the agent search relation triple memories?",
                "criteria": {"include": "Relation triple memory or multi-hop reasoning needed", "exclude": "Direct lookup, relation triples not needed"}
            },
            "stm_last_k": {
                "type": "score",
                "instructions": "How much recent conversation context (STM) is needed?",
                "criteria": ["none", "a little", "moderate", "generous"]
            },
            "semantic_top_k": {
                "type": "score",
                "instructions": "How many durable semantic facts are needed?",
                "criteria": ["none", "a little", "moderate", "many"]
            }
        });
        let outcome = tokio::time::timeout(
            self.budget,
            self.decision
                .decide_nonblocking_with_budget(state, questions, self.budget),
        )
        .await
        .ok()??;
        let answers = outcome
            .body
            .get("answers")
            .or_else(|| outcome.body.get("data").and_then(|d| d.get("answers")))?
            .as_object()?;

        let inc_pref = choice_flag(answers.get("include_preferences"), self.min_confidence);
        let inc_stm = choice_flag(answers.get("include_stm"), self.min_confidence);
        let inc_sem = choice_flag(answers.get("include_semantic"), self.min_confidence);
        let inc_graph = choice_flag(answers.get("include_graph"), self.min_confidence);
        if inc_pref.is_none()
            && inc_stm.is_none()
            && inc_sem.is_none()
            && inc_graph.is_none()
            && score_bucket(answers.get("stm_last_k"), &STM_BUCKETS).is_none()
            && score_bucket(answers.get("semantic_top_k"), &SEMANTIC_BUCKETS).is_none()
        {
            return None;
        }

        let include_stm = inc_stm.unwrap_or(defaults.include_stm);
        let include_semantic = inc_sem.unwrap_or(defaults.include_semantic);
        let stm_last_k = if include_stm {
            score_bucket(answers.get("stm_last_k"), &STM_BUCKETS)
                .unwrap_or(defaults.stm_last_k)
                .clamp(1, 15)
        } else {
            0
        };
        let semantic_top_k = if include_semantic {
            score_bucket(answers.get("semantic_top_k"), &SEMANTIC_BUCKETS)
                .unwrap_or(defaults.semantic_top_k)
                .clamp(1, 50)
        } else {
            0
        };
        amf_metrics::METRICS.inc_counter("context_planner_decision_success");
        Some(ContextPlan {
            include_preferences: inc_pref.unwrap_or(defaults.include_preferences),
            include_stm,
            stm_last_k,
            include_semantic,
            semantic_top_k,
            include_graph: inc_graph.unwrap_or(defaults.include_graph),
            graph_top_k: if inc_graph == Some(false) {
                0
            } else {
                defaults.graph_top_k
            },
            notes: format!("a102_decision_attempts_{}", outcome.attempts),
        })
    }

    /// Applies a planned retrieval selection to `req`, or leaves it unchanged
    /// when the A102 planner is unavailable. Never invokes an LLM.
    pub async fn apply(&self, req: &mut ContextRequest) -> bool {
        if let Some(plan) = self.plan(req).await {
            plan.apply_to(req);
            true
        } else {
            amf_metrics::METRICS.inc_counter("context_planner_no_plan");
            false
        }
    }
}

fn choice_flag(val: Option<&Value>, min_conf: f64) -> Option<bool> {
    let obj = val?.as_object()?;
    if let Some(c) = obj.get("confidence").and_then(|v| v.as_f64()) {
        if c < min_conf {
            return None;
        }
    }
    if let Some(choice) = obj.get("choice").and_then(|v| v.as_str()) {
        return match choice.trim().to_lowercase().as_str() {
            "include" | "yes" | "true" => Some(true),
            "exclude" | "no" | "false" => Some(false),
            _ => None,
        };
    }
    if let Some(probs) = obj.get("probabilities").and_then(|p| p.as_object()) {
        let best = probs
            .iter()
            .filter_map(|(k, v)| v.as_f64().map(|p| (k.as_str(), p)))
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))?;
        return match best.0 {
            "include" | "yes" => Some(true),
            "exclude" | "no" => Some(false),
            _ => None,
        };
    }
    None
}

fn score_bucket(val: Option<&Value>, buckets: &[i64]) -> Option<i64> {
    let obj = val?.as_object()?;
    if let Some(probs) = obj.get("probabilities").and_then(|p| p.as_object()) {
        if let Some((k, _)) = probs.iter().max_by(|a, b| {
            a.1.as_f64()
                .unwrap_or(0.0)
                .partial_cmp(&b.1.as_f64().unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        }) {
            if let Ok(idx) = k.parse::<usize>() {
                if let Some(b) = buckets.get(idx) {
                    return Some(*b);
                }
            }
        }
    }
    let score = obj
        .get("score")
        .and_then(|s| s.as_i64().or_else(|| s.as_f64().map(|f| f.round() as i64)))?;
    if score < 0 {
        return None;
    }
    buckets.get(score as usize).copied()
}
