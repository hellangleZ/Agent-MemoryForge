//! Async memory distillation: Python-compatible Redis queue, LLM provider, parser, safety gates and writers.
//! Owner: **Worker C** (`crates/amf-distill/**` and `bins/amf-distill-worker/**`).

pub mod job;
mod local_queue;
pub mod parser;
pub mod provider;
pub mod queue;
pub mod safety;
pub mod settings;
pub mod value_filter;
pub mod worker;
pub mod writer;

pub use job::{
    content_fingerprint, new_job, stable_job_id, DistillJob, DistillResult, KgRelation,
    PreferenceCandidate, SemanticFact,
};
pub use parser::{build_distill_messages, build_stm_checkpoint_messages, parse_distill_output};
pub use provider::{call_distill_llm, DistillLLMConfig, DistillProvider, HttpDistillProvider};
pub use queue::{
    ack_distill_job, dead_letter_job, enqueue_distill_job, heartbeat_distill_job, pop_distill_job,
    record_job_result, recover_processing_jobs, requeue_with_backoff, DistillQueue,
    LocalDistillQueue, RedisDistillQueue,
};
pub use safety::{
    allows_durable_distill_from_user_messages, contains_synthetic_marker, is_safe_preference,
    is_uncertain_memory, is_user_grounded, should_persist_distilled_memory,
};
pub use settings::{DistillSettings, MemoryDistillSettings};
pub use value_filter::{ConversationItem, ConversationValueFilter, FilterResult};
pub use worker::{
    run_worker, run_worker_from_env, run_worker_with_shutdown, WorkerConfig,
    DEFAULT_WORKER_EXIT_DISABLED,
};
pub use writer::store_distilled_memories;
