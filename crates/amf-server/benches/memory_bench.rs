use amf_contract::{ContextRequest, MemoryBackend, SearchRequest, WriteRequest};
use amf_memory_core::{LocalConfig, LocalFileBackend};
use criterion::{criterion_group, criterion_main, BatchSize, Criterion, Throughput};
use serde_json::json;
use std::sync::Arc;

fn local_backend() -> (tempfile::TempDir, Arc<LocalFileBackend>) {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(
        LocalFileBackend::new(LocalConfig {
            file_root: dir.path().to_path_buf(),
            rebuild_enabled: true,
            neo4j_url: None,
        })
        .unwrap(),
    );
    (dir, backend)
}

fn bench_memory(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    let (_dir, b) = local_backend();

    // Pre-populate corpus for realistic search & context benchmarks
    rt.block_on(async {
        for i in 0..2000 {
            b.write(WriteRequest {
                tenant_id: "bench".into(),
                workspace_id: "w".into(),
                tier: "semantic".into(),
                scope: "project".into(),
                content: format!("fact_{i} 财务报销 SLA refresh T+1 milestone {i}"),
                metadata: Default::default(),
                target: None,
                conversation_id: None,
                task_id: None,
                user_id: None,
                key: None,
                value: None,
                subject: None,
                relation: None,
                obj: None,
                state: None,
                ttl_s: None,
                actor_user_id: Some("svc".into()),
                actor_role: Some("service".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        }
    });

    let mut group = c.benchmark_group("file_first");
    group.throughput(Throughput::Elements(1));

    group.bench_function("write", |bench| {
        bench.iter_batched(
            || (),
            |()| {
                rt.block_on(async {
                    b.write(WriteRequest {
                        tenant_id: "bench".into(),
                        workspace_id: "w".into(),
                        tier: "semantic".into(),
                        scope: "project".into(),
                        content: "write benchmark content 中文写入".into(),
                        metadata: Default::default(),
                        target: None,
                        conversation_id: None,
                        task_id: None,
                        user_id: None,
                        key: None,
                        value: None,
                        subject: None,
                        relation: None,
                        obj: None,
                        state: None,
                        ttl_s: None,
                        actor_user_id: Some("svc".into()),
                        actor_role: Some("service".into()),
                        ..Default::default()
                    })
                    .await
                    .unwrap();
                });
            },
            BatchSize::SmallInput,
        );
    });

    group.bench_function("search", |bench| {
        bench.to_async(&rt).iter(|| {
            b.search(SearchRequest {
                tenant_id: "bench".into(),
                workspace_id: "w".into(),
                query: "fact_123 财务报销".into(),
                top_k: 10,
                tiers: None,
                scopes: None,
                memory_kinds: None,
                path_prefixes: None,
                actor_user_id: Some("svc".into()),
                actor_role: Some("service".into()),
                ..Default::default()
            })
        });
    });

    group.bench_function("build_context", |bench| {
        bench.to_async(&rt).iter(|| async {
            amf_memory_core::build_context_for(
                b.as_ref(),
                ContextRequest {
                    tenant_id: "bench".into(),
                    workspace_id: "w".into(),
                    query: "财务报销".into(),
                    user_id: Some("alice".into()),
                    conversation_id: Some("c1".into()),
                    task_id: None,
                    system_prompt: None,
                    top_k: 5,
                    semantic_top_k: None,
                    graph_top_k: None,
                    stm_last_k: 2,
                    preference_limit: 50,
                    include_preferences: true,
                    include_stm: true,
                    include_semantic: true,
                    include_graph: true,
                    include_wm: false,
                    include_sources: false,
                    fail_open: true,
                    max_chars: 6000,
                    max_search_queries: 2,
                    actor_user_id: Some("alice".into()),
                    actor_role: Some("user".into()),
                    ..Default::default()
                },
            )
            .await
        });
    });
    group.finish();
    let _ = json!(null);
}

criterion_group!(benches, bench_memory);
criterion_main!(benches);
