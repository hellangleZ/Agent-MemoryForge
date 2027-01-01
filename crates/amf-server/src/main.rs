use amf_api::{build_router, ApiConfig, AppState, AuthMode, GatewayUpstream};
use amf_contract::{ContextRequest, MemoryBackend, SearchRequest, WriteRequest};
use amf_memory_core::{
    backend_from_profile, ensure_single_authoritative_profile, ContextPlanner, MemoryBackendHandle,
};
use axum::http::StatusCode;
use clap::{Parser, Subcommand};
use figment::{
    providers::{Env, Format, Serialized, Toml},
    Figment,
};
use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Instant};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

#[derive(Parser, Debug)]
#[command(
    name = "amf",
    version,
    about = "Agent-MemoryForge high-performance Rust memory service & gateway"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Start the HTTP server (memory service or gateway)
    Serve {
        #[arg(long, default_value = "0.0.0.0", env = "AMF_HOST")]
        host: String,
        #[arg(long, default_value_t = 8001, env = "AMF_PORT")]
        port: u16,
        /// Path to a TOML config file (env overrides apply)
        #[arg(long, env = "AMF_CONFIG")]
        config: Option<PathBuf>,
        /// Legacy alias for storage profile/backend: simple, byrag, file_first or byrag_http
        #[arg(long)]
        backend: Option<String>,
        /// Storage profile: simple (default, local file-first) or byrag
        #[arg(long, env = "AMF_PROFILE")]
        profile: Option<String>,
        /// Override AGENT_MEMORY_FILE_ROOT
        #[arg(long, env = "AGENT_MEMORY_FILE_ROOT")]
        file_root: Option<PathBuf>,
        /// Optional upstream Python/HTTP memory service URL to proxy gateway calls to
        #[arg(long, env = "AMF_GATEWAY_UPSTREAM")]
        upstream_url: Option<String>,
        /// Auth mode: unified | service | gateway
        #[arg(long, env = "AMF_AUTH_MODE")]
        auth_mode: Option<String>,
    },
    /// Run an in-process latency benchmark of write/search/build_context
    Bench {
        #[arg(long, default_value_t = 2000)]
        iterations: usize,
        #[arg(long, env = "AGENT_MEMORY_FILE_ROOT")]
        file_root: Option<PathBuf>,
    },
    /// Query a running server's /health and /v1/memory/status
    Status {
        #[arg(
            long,
            default_value = "http://127.0.0.1:8001",
            env = "MEMORY_SERVICE_URL"
        )]
        url: String,
        #[arg(long, env = "MEMORY_SERVICE_API_KEY")]
        service_key: Option<String>,
    },
    /// Run an MCP server over the gateway (stdio by default, or streamable HTTP with --http-addr).
    Mcp {
        #[arg(
            long,
            env = "MEMORY_SERVICE_URL",
            default_value = "http://127.0.0.1:8001"
        )]
        gateway_url: String,
        #[arg(long, env = "MEMORY_SERVICE_API_KEY")]
        service_key: Option<String>,
        /// Bind streamable HTTP MCP endpoint at /mcp on this address (e.g. 127.0.0.1:8010)
        #[arg(long, env = "MEMORY_MCP_HTTP_ADDR")]
        http_addr: Option<String>,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct FileSettings {
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    backend: Option<String>,
    #[serde(default)]
    file_root: Option<String>,
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .with(
            tracing_subscriber::fmt::layer()
                .json()
                .with_writer(std::io::stderr),
        )
        .init();

    let cli = Cli::parse();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(2 * 1024 * 1024)
        .build()?;
    rt.block_on(run(cli))
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    match cli.command {
        Commands::Serve {
            host,
            port,
            config,
            backend,
            profile,
            file_root,
            upstream_url,
            auth_mode,
        } => {
            let mut figment = Figment::new().merge(Env::prefixed("AMF__").split("__"));
            if let Some(cfg_path) = &config {
                if cfg_path.exists() {
                    figment = figment.merge(Toml::file(cfg_path));
                }
            }
            if let Some(b) = &backend {
                figment = figment.merge(Serialized::defaults(FileSettings {
                    backend: Some(b.clone()),
                    ..Default::default()
                }));
            }
            let settings: FileSettings = figment.extract().unwrap_or(FileSettings {
                host: None,
                port: None,
                backend: None,
                file_root: None,
            });

            let cli_profile = profile.or(backend).or(settings.backend);
            if let Some(p) = &cli_profile {
                std::env::set_var("AMF_PROFILE", p.as_str());
            }
            if let Some(fr) = file_root.or_else(|| settings.file_root.map(PathBuf::from)) {
                std::env::set_var("AGENT_MEMORY_FILE_ROOT", fr);
            }
            if let Some(mode) = &auth_mode {
                std::env::set_var("AMF_AUTH_MODE", mode);
            }

            let handle =
                backend_from_profile(cli_profile.as_deref()).map_err(|e| anyhow::anyhow!(e))?;
            let authoritative = ensure_single_authoritative_profile(cli_profile.as_deref())
                .map_err(|e| anyhow::anyhow!(e))?;
            tracing::info!(
                profile = authoritative,
                dual_configured = amf_memory_core::dual_profile_configured(),
                "storage profile authority resolved (exactly one backend writes)"
            );
            if let MemoryBackendHandle::Local(b) = &handle {
                let b = b.clone();
                let root = b.config.file_root.clone();
                let reconciled = tokio::task::spawn_blocking(move || b.reconcile_all_workspaces())
                    .await
                    .map_err(|e| anyhow::anyhow!(e))?
                    .map_err(|e| anyhow::anyhow!(e.detail))?;
                tracing::info!(
                    root = %root.display(),
                    reconciled_workspaces = reconciled,
                    "startup index reconciliation complete"
                );
            }
            if let MemoryBackendHandle::Byrag(b) = &handle {
                let (status_ok, bulk_ok) = b.probe_startup().await;
                tracing::info!(
                    status_ok,
                    bulk_retrieve = bulk_ok,
                    "BY_RAG startup probe complete"
                );
                if !status_ok {
                    tracing::warn!(
                        "BY_RAG /v1/memory/status probe failed; continuing with fail-open reads"
                    );
                }
            }
            let mut api_cfg = ApiConfig::from_env();
            if let Some(mode) = auth_mode.as_deref() {
                api_cfg.auth_mode = match mode {
                    "service" | "service_key" => AuthMode::ServiceKeyOnly,
                    "gateway" | "jwt" => AuthMode::JwtOnly,
                    _ => AuthMode::Unified,
                };
            }
            // When binding default AMF service without explicit upstream, enable local-dev unauth if key unset and not prod.
            if api_cfg.service_api_key.is_none() && !api_cfg.is_production {
                api_cfg.allow_unauth_local_dev =
                    std::env::var("AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV")
                        .map(|v| !matches!(v.as_str(), "0" | "false" | "no" | "off"))
                        .unwrap_or(true);
            }
            api_cfg.validate().map_err(|e| anyhow::anyhow!(e))?;

            let explicit_upstream: Option<String> = upstream_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    std::env::var("AMF_GATEWAY_UPSTREAM")
                        .ok()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                });
            let mut state = AppState::new(handle.clone(), api_cfg.clone());
            let planner = std::sync::Arc::new(ContextPlanner::from_env(
                amf_clients::build_http_client(1, 16),
            ));
            state = state.with_context_planner(planner);
            if let Some(upstream) = explicit_upstream.as_ref() {
                let client = amf_clients::build_http_client(30, 64);
                let base_url = upstream.trim_end_matches('/').to_string();
                api_cfg.default_memory_service_url = base_url.clone();
                state.config.default_memory_service_url = base_url.clone();
                state.upstream = Some(GatewayUpstream::Http {
                    client,
                    base_url,
                    service_key: api_cfg.service_api_key.clone(),
                    timeout: api_cfg.request_timeout,
                });
            }

            let addr: SocketAddr = format!(
                "{}:{}",
                settings.host.as_deref().unwrap_or(&host),
                settings.port.unwrap_or(port)
            )
            .parse()?;
            let listener = tokio::net::TcpListener::bind(addr).await?;
            let actual_addr = listener.local_addr()?;
            // Prevent upstream HTTP proxy self-recursion (AMF_GATEWAY_UPSTREAM pointing at self).
            if let Some(GatewayUpstream::Http { base_url, .. }) = &state.upstream {
                let trimmed = base_url
                    .trim()
                    .trim_start_matches("http://")
                    .trim_start_matches("https://");
                let authority = trimmed.split('/').next().unwrap_or("");
                if !authority.is_empty() {
                    let (host_part, port_part) = match authority.rsplit_once(':') {
                        Some((h, p)) => (h.trim_matches(['[', ']']), p.parse::<u16>().ok()),
                        None => (authority.trim_matches(['[', ']']), None),
                    };
                    let default_port = if base_url.trim().starts_with("https://") { 443 } else { 80 };
                    let self_port = port_part.unwrap_or(default_port) == actual_addr.port();
                    let self_host = matches!(host_part, "127.0.0.1" | "localhost" | "::1" | "0.0.0.0")
                        || host_part == actual_addr.ip().to_string();
                    if self_port && self_host {
                        tracing::warn!(%base_url, "AMF_GATEWAY_UPSTREAM points to this server itself; disabling upstream proxy");
                        state.upstream = None;
                    }
                }
            }
            // When neither an explicit upstream nor MEMORY_SERVICE_URL is set, portal memory proxy
            // targets this process's bound listener rather than hardcoded port 8001.
            if explicit_upstream.is_none()
                && std::env::var("MEMORY_SERVICE_URL")
                    .ok()
                    .map(|v| v.trim().is_empty())
                    .unwrap_or(true)
            {
                let self_base = format!("http://{}", actual_addr);
                api_cfg.default_memory_service_url = self_base.clone();
                state.config.default_memory_service_url = self_base;
            }
            tracing::info!(%actual_addr, backend = handle.as_backend().name(), auth_mode = ?api_cfg.auth_mode, "Agent-MemoryForge Rust server listening");
            // `build_router` is sync, so initialize SQLite runtime stores + bootstrap admin before it.
            state.init_runtime_stores().await;
            let app = build_router(state);
            axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
                .with_graceful_shutdown(shutdown_signal())
                .await?;
        }
        Commands::Bench {
            iterations,
            file_root,
        } => {
            let root = file_root.unwrap_or_else(|| tempfile::tempdir().expect("tempdir").keep());
            std::env::set_var("AGENT_MEMORY_FILE_ROOT", &root);
            let backend = Arc::new(
                amf_memory_core::LocalFileBackend::new(amf_memory_core::LocalConfig {
                    file_root: root,
                    rebuild_enabled: true,
                    neo4j_url: None,
                })
                .map_err(|e| anyhow::anyhow!(e))?,
            );
            let n = iterations.max(10);
            let write_lat = run_bench("write", n, {
                let backend = backend.clone();
                move |i: usize| {
                    let b = backend.clone();
                    async move {
                        b.write(WriteRequest {
                            tenant_id: "bench_t".into(),
                            workspace_id: "bench_w".into(),
                            tier: "semantic".into(),
                            scope: "project".into(),
                            content: format!(
                                "semantic fact number {i} finance_mrr refresh T+1 中文记忆测试"
                            ),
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
                            actor_user_id: Some("service".into()),
                            actor_role: Some("service".into()),
                        })
                        .await
                        .map(|_| ())
                    }
                }
            })
            .await;
            let search_lat = run_bench("search", n, {
                let backend = backend.clone();
                move |i: usize| {
                    let b = backend.clone();
                    async move {
                        b.search(SearchRequest {
                            tenant_id: "bench_t".into(),
                            workspace_id: "bench_w".into(),
                            query: format!("finance_mrr {}", i % 200),
                            top_k: 5,
                            tiers: Some(vec!["semantic".into()]),
                            scopes: None,
                            memory_kinds: None,
                            path_prefixes: None,
                            actor_user_id: Some("service".into()),
                            actor_role: Some("service".into()),
                        })
                        .await
                        .map(|_| ())
                    }
                }
            })
            .await;
            // Seed preferences and stm so build_context fans out 4 calls
            for u in ["alice", "bob"] {
                let _ = backend
                    .write(WriteRequest {
                        tenant_id: "bench_t".into(),
                        workspace_id: "bench_w".into(),
                        tier: "preferences".into(),
                        scope: "user".into(),
                        content: "dark mode".into(),
                        metadata: [
                            ("key".into(), serde_json::json!("theme")),
                            ("value".into(), serde_json::json!("dark")),
                        ]
                        .into_iter()
                        .collect(),
                        target: None,
                        conversation_id: None,
                        task_id: None,
                        user_id: Some(u.into()),
                        key: Some("theme".into()),
                        value: Some(serde_json::json!("dark")),
                        subject: None,
                        relation: None,
                        obj: None,
                        state: None,
                        ttl_s: None,
                        actor_user_id: Some(u.into()),
                        actor_role: Some("user".into()),
                    })
                    .await;
            }
            let ctx_lat = run_bench("build_context", n, {
                let backend = backend.clone();
                move |_i: usize| {
                    let b = backend.clone();
                    async move {
                        amf_memory_core::build_context_for(
                            b.as_ref(),
                            ContextRequest {
                                tenant_id: "bench_t".into(),
                                workspace_id: "bench_w".into(),
                                query: "finance_mrr 中文".into(),
                                user_id: Some("alice".into()),
                                conversation_id: Some("conv1".into()),
                                task_id: None,
                                system_prompt: Some("You are helpful.".into()),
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
                            },
                        )
                        .await
                        .map(|_| ())
                    }
                }
            })
            .await;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "iterations": n, "write": write_lat, "search": search_lat, "build_context": ctx_lat,
                }))?
            );
        }
        Commands::Status { url, service_key } => {
            let client = amf_clients::build_http_client(10, 8);
            let mut health_req = client.get(format!("{}/health", url.trim_end_matches('/')));
            if let Some(k) = service_key.as_deref() {
                health_req = health_req.header("x-agent-memory-service-key", k);
            }
            let health = health_req.send().await?;
            let hstatus: StatusCode = health.status();
            let hbody: serde_json::Value = health.json().await.unwrap_or(serde_json::json!(null));
            let mut req = client.get(format!("{}/v1/memory/status", url.trim_end_matches('/')));
            if let Some(k) = service_key {
                req = req.header("x-agent-memory-service-key", k);
            }
            let s = req.send().await?;
            let sstatus = s.status();
            let sbody: serde_json::Value = s.json().await.unwrap_or(serde_json::json!(null));
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "health_status": hstatus.as_u16(), "health": hbody, "status_http": sstatus.as_u16(), "memory_status": sbody,
                }))?
            );
        }
        Commands::Mcp {
            gateway_url,
            service_key,
            http_addr,
        } => {
            let jwt = std::env::var("MEMORY_JWT_TOKEN")
                .ok()
                .filter(|s| !s.trim().is_empty());
            if let Some(addr) = http_addr {
                let mut credentials = amf_server::McpCredentials::from_env();
                if let Some(key) = service_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    credentials.service_key = Some(key.to_string());
                }
                if jwt.is_some() {
                    credentials.jwt = jwt;
                }
                if credentials.service_key.is_none() && credentials.jwt.is_none() {
                    return Err(anyhow::anyhow!(
                        "HTTP MCP requires authentication: set MEMORY_SERVICE_API_KEY, --service-key, or MEMORY_JWT_TOKEN"
                    ));
                }
                if credentials.service_key.is_some() {
                    credentials.jwt = None;
                }
                let server =
                    std::sync::Arc::new(amf_server::McpServer::with_identity_and_credentials(
                        gateway_url,
                        amf_server::McpIdentity::from_env(),
                        credentials,
                    )?);
                amf_server::run_streamable_http_mcp(server, &addr).await?;
            } else {
                amf_server::run_stdio_mcp(gateway_url, service_key, jwt).await?;
            }
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct LatSummary {
    count: usize,
    mean_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
    ops_per_sec: f64,
}

async fn run_bench<F, Fut>(name: &str, n: usize, mut f: F) -> LatSummary
where
    F: FnMut(usize) -> Fut,
    Fut: std::future::Future<Output = Result<(), amf_contract::BackendError>>,
{
    let mut lat = Vec::with_capacity(n);
    let start = Instant::now();
    for i in 0..n {
        let t = Instant::now();
        f(i).await.expect("benchmark operation must succeed");
        lat.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    let total_s = start.elapsed().as_secs_f64();
    lat.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p = |q: f64| lat[((lat.len() - 1) as f64 * q).round() as usize];
    let mean = lat.iter().sum::<f64>() / lat.len() as f64;
    let _ = name;
    LatSummary {
        count: n,
        mean_ms: mean,
        p50_ms: p(0.5),
        p95_ms: p(0.95),
        p99_ms: p(0.99),
        max_ms: lat[lat.len() - 1],
        ops_per_sec: n as f64 / total_s.max(1e-9),
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.ok();
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<Option<()>>();
    tokio::select! { _ = ctrl_c => {}, _ = terminate => {} }
}
