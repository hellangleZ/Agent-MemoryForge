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
use std::{
    collections::BTreeMap,
    io::Write,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

#[derive(Parser, Debug)]
#[command(
    name = "amf",
    version,
    about = "Agent-MemoryForge high-performance Rust memory service & gateway"
)]
struct Cli {
    /// Base URL for agent gateway control plane (full-chain subcommands and `mcp` client)
    #[arg(long, global = true, env = "AGENT_GATEWAY_URL")]
    gateway_url: Option<String>,
    /// Gateway API key for x-api-key header
    #[arg(long, global = true, env = "AGENT_GATEWAY_API_KEY")]
    api_key: Option<String>,
    /// Bearer token for Authorization header
    #[arg(long, global = true, env = "AGENT_GATEWAY_AUTH_TOKEN")]
    auth_token: Option<String>,
    /// Workspace id for x-workspace-id header
    #[arg(long, global = true, env = "AGENT_GATEWAY_WORKSPACE_ID")]
    workspace_id: Option<String>,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Start the HTTP server (memory service or gateway)
    Serve {
        /// Bind host (falls back to AMF_HOST, MEMORY_SERVICE_HOST, then 0.0.0.0)
        #[arg(long)]
        host: Option<String>,
        /// Bind port (falls back to AMF_PORT, MEMORY_SERVICE_PORT, then 8001)
        #[arg(long)]
        port: Option<u16>,
        /// Process role: all (unified default), gateway, or memory-only
        #[arg(
            long,
            env = "AMF_SERVER_ROLE",
            value_parser = ["all", "gateway", "memory"]
        )]
        role: Option<String>,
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
        #[arg(long, env = "MEMORY_SERVICE_API_KEY")]
        service_key: Option<String>,
        /// Bind streamable HTTP MCP endpoint at /mcp on this address (e.g. 127.0.0.1:8010)
        #[arg(long, env = "MEMORY_MCP_HTTP_ADDR")]
        http_addr: Option<String>,
    },
    /// Show running full-chain process status
    FullChainStatus {
        /// Use local PID/log files instead of gateway HTTP API
        #[arg(long)]
        local: bool,
    },
    /// Stop running full-chain processes
    FullChainStop {
        /// Use local PID/log files instead of gateway HTTP API
        #[arg(long)]
        local: bool,
    },
    /// Print last N lines of a service log
    FullChainLogs {
        /// Service name (memory_service|gateway|distill_worker)
        service: String,
        #[arg(long, default_value_t = 200)]
        tail: i64,
        #[arg(long)]
        local: bool,
    },
    /// Stream service logs (SSE via gateway; local fallback prints tail)
    FullChainLogsStream {
        service: String,
        #[arg(long, default_value_t = 50)]
        tail: i64,
        #[arg(long, default_value_t = 0.25)]
        interval_s: f64,
        #[arg(long, default_value_t = 0)]
        max_events: i64,
        #[arg(long)]
        local: bool,
    },
    /// Show dependency probe results
    FullChainDeps {
        #[arg(long)]
        local: bool,
    },
    /// List known service names
    FullChainServices {
        #[arg(long)]
        local: bool,
    },
    /// Start services via gateway
    FullChainStart {
        #[arg(long, default_value_t = 8001)]
        memory_port: u16,
        #[arg(long, default_value_t = 8080)]
        gateway_port: u16,
        #[arg(long, default_value = "http://127.0.0.1:8001")]
        memory_url: String,
        #[arg(long)]
        start_distill_worker: bool,
        #[arg(long)]
        verbose: bool,
        #[arg(long)]
        restart: bool,
        /// Disable dependency gating (require_dependencies_healthy=false)
        #[arg(long)]
        no_deps: bool,
    },
}

/// Subset of global CLI flags used by full-chain management commands.
#[derive(Debug, Clone)]
struct FullChainClientOpts {
    gateway_url: String,
    api_key: Option<String>,
    auth_token: Option<String>,
    workspace_id: Option<String>,
}

#[derive(Debug)]
enum FullChainRequest {
    Status {
        local: bool,
    },
    Stop {
        local: bool,
    },
    Logs {
        service: String,
        tail: i64,
        local: bool,
    },
    LogsStream {
        service: String,
        tail: i64,
        interval_s: f64,
        max_events: i64,
        local: bool,
    },
    Deps,
    Services {
        local: bool,
    },
    Start {
        memory_port: u16,
        gateway_port: u16,
        memory_url: String,
        start_distill_worker: bool,
        verbose: bool,
        restart: bool,
        require_dependencies_healthy: bool,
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
    // Load .env (or DOTENV_PATH) before clap env parsing and any env reads, never overriding
    // variables already present in the process environment (Python gateway app.py lifespan).
    match std::env::var("DOTENV_PATH") {
        Ok(p) if !p.trim().is_empty() => {
            let _ = dotenvy::from_path(p.trim());
        }
        _ => {
            let _ = dotenvy::dotenv();
        }
    }

    tracing_subscriber::registry()
        .with(log_env_filter())
        .with(
            tracing_subscriber::fmt::layer()
                .json()
                .with_writer(std::io::stderr),
        )
        .init();

    let cli = Cli::parse();
    let global_opts = FullChainClientOpts {
        gateway_url: cli
            .gateway_url
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "http://127.0.0.1:8080".to_string()),
        api_key: cli.api_key,
        auth_token: cli.auth_token,
        workspace_id: cli.workspace_id,
    };
    let mcp_gateway_override = cli.gateway_url.clone();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(2 * 1024 * 1024)
        .build()?;
    rt.block_on(run(cli.command, global_opts, mcp_gateway_override))
}

fn log_env_filter() -> EnvFilter {
    if std::env::var("RUST_LOG")
        .ok()
        .map(|v| v.trim().is_empty())
        .unwrap_or(true)
    {
        let lv = std::env::var("LOG_LEVEL")
            .unwrap_or_else(|_| "info".into())
            .trim()
            .to_lowercase();
        let lv = match lv.as_str() {
            "debug" => "debug",
            "warn" | "warning" => "warn",
            "error" => "error",
            _ => "info",
        };
        EnvFilter::try_new(lv).unwrap_or_else(|_| EnvFilter::new("info"))
    } else {
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"))
    }
}

async fn run(
    cmd: Commands,
    global_opts: FullChainClientOpts,
    mcp_gateway_override: Option<String>,
) -> anyhow::Result<()> {
    match cmd {
        Commands::Serve {
            host,
            port,
            role,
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

            // Deterministic precedence: CLI flag > AMF_HOST > MEMORY_SERVICE_HOST > config > default.
            let resolved_host = host
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| amf_contract::first_non_empty_env(&["AMF_HOST", "MEMORY_SERVICE_HOST"]))
                .or(settings.host.clone())
                .unwrap_or_else(|| "0.0.0.0".to_string());
            let resolved_port = port
                .or_else(|| {
                    amf_contract::first_non_empty_env(&["AMF_PORT", "MEMORY_SERVICE_PORT"])
                        .and_then(|s| s.parse::<u16>().ok())
                })
                .or(settings.port)
                .unwrap_or(8001);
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
            // Match Python agent_memory_service/app.py: unauthenticated local dev requires an
            // explicit truthy opt-in AND non-production; missing service key otherwise returns 500.
            api_cfg.allow_unauth_local_dev = !api_cfg.is_production
                && amf_contract::first_non_empty_env(&[
                    "AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV",
                ])
                .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
                .unwrap_or(false);

            if role.as_deref() == Some("memory") {
                // Pure memory service role: only /health and /v1/memory/* (Python app.py).
                api_cfg.gateway_parity.enable_portal = false;
                api_cfg.gateway_parity.enable_chat = false;
                api_cfg.gateway_parity.enable_full_chain = false;
                api_cfg.gateway_parity.enable_portal_shell = false;
                api_cfg.default_memory_service_url = format!("http://127.0.0.1:{}", resolved_port);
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

            let addr: SocketAddr = format!("{resolved_host}:{resolved_port}").parse()?;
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
                    let default_port = if base_url.trim().starts_with("https://") {
                        443
                    } else {
                        80
                    };
                    let self_port = port_part.unwrap_or(default_port) == actual_addr.port();
                    let self_host =
                        matches!(host_part, "127.0.0.1" | "localhost" | "::1" | "0.0.0.0")
                            || host_part == actual_addr.ip().to_string();
                    if self_port && self_host {
                        tracing::warn!(%base_url, "AMF_GATEWAY_UPSTREAM points to this server itself; disabling upstream proxy");
                        state.upstream = None;
                    }
                }
            }
            // When neither an explicit upstream nor MEMORY_SERVICE_URL is set, portal memory proxy
            // targets this process's bound listener rather than hardcoded port 8001.
            // This only sets portal local proxy fallback; `state.upstream` stays None so memory
            // calls never recursively proxy to this same process.
            if explicit_upstream.is_none()
                && !matches!(role.as_deref(), Some("memory"))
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
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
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
                            ..Default::default()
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
                            ..Default::default()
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
                        ..Default::default()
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
                                ..Default::default()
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
            service_key,
            http_addr,
        } => {
            let gateway_url = mcp_gateway_override
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .or_else(|| amf_contract::first_non_empty_env(&["MEMORY_SERVICE_URL"]))
                .unwrap_or_else(|| "http://127.0.0.1:8001".to_string());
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
        Commands::FullChainStatus { local } => {
            run_full_chain(&global_opts, FullChainRequest::Status { local }).await?;
        }
        Commands::FullChainStop { local } => {
            run_full_chain(&global_opts, FullChainRequest::Stop { local }).await?;
        }
        Commands::FullChainLogs {
            service,
            tail,
            local,
        } => {
            run_full_chain(
                &global_opts,
                FullChainRequest::Logs {
                    service,
                    tail,
                    local,
                },
            )
            .await?;
        }
        Commands::FullChainLogsStream {
            service,
            tail,
            interval_s,
            max_events,
            local,
        } => {
            run_full_chain(
                &global_opts,
                FullChainRequest::LogsStream {
                    service,
                    tail,
                    interval_s,
                    max_events,
                    local,
                },
            )
            .await?;
        }
        Commands::FullChainDeps { local: _ } => {
            run_full_chain(&global_opts, FullChainRequest::Deps).await?;
        }
        Commands::FullChainServices { local } => {
            run_full_chain(&global_opts, FullChainRequest::Services { local }).await?;
        }
        Commands::FullChainStart {
            memory_port,
            gateway_port,
            memory_url,
            start_distill_worker,
            verbose,
            restart,
            no_deps,
        } => {
            run_full_chain(
                &global_opts,
                FullChainRequest::Start {
                    memory_port,
                    gateway_port,
                    memory_url,
                    start_distill_worker,
                    verbose,
                    restart,
                    require_dependencies_healthy: !no_deps,
                },
            )
            .await?;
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

const KNOWN_FULL_CHAIN_SERVICES: [&str; 3] = ["memory_service", "gateway", "distill_worker"];

fn full_chain_http_client(timeout_s: u64) -> anyhow::Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_s))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(Into::into)
}

fn apply_full_chain_headers(
    mut req: reqwest::RequestBuilder,
    opts: &FullChainClientOpts,
) -> reqwest::RequestBuilder {
    if let Some(k) = opts
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        req = req.header("x-api-key", k);
    }
    if let Some(t) = opts
        .auth_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    if let Some(w) = opts
        .workspace_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        req = req.header("x-workspace-id", w);
    }
    req
}

async fn fc_get_json(
    client: &reqwest::Client,
    opts: &FullChainClientOpts,
    path: &str,
    query: &[(&str, String)],
) -> anyhow::Result<serde_json::Value> {
    let url = format!("{}{}", opts.gateway_url.trim_end_matches('/'), path);
    let req = apply_full_chain_headers(client.get(&url), opts);
    let req = if query.is_empty() {
        req
    } else {
        req.query(query)
    };
    parse_fc_json_response(req.send().await?).await
}

async fn fc_post_json(
    client: &reqwest::Client,
    opts: &FullChainClientOpts,
    path: &str,
    payload: &serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let url = format!("{}{}", opts.gateway_url.trim_end_matches('/'), path);
    let req = apply_full_chain_headers(client.post(&url), opts).json(payload);
    parse_fc_json_response(req.send().await?).await
}

async fn parse_fc_json_response(resp: reqwest::Response) -> anyhow::Result<serde_json::Value> {
    let status = resp.status();
    let bytes = resp.bytes().await?;
    if !status.is_success() {
        let detail = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|v| v.get("detail").cloned())
            .map(|d| match d {
                serde_json::Value::String(s) => s,
                other => other.to_string(),
            })
            .unwrap_or_else(|| {
                let raw = String::from_utf8_lossy(&bytes);
                raw.chars().take(200).collect()
            });
        // Never print auth headers/keys in errors.
        anyhow::bail!("gateway returned HTTP {}: {}", status.as_u16(), detail);
    }
    let val: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("gateway returned non-JSON response"))?;
    if !val.is_object() {
        anyhow::bail!("gateway returned non-object json");
    }
    Ok(val)
}

fn fc_data_items(data: &serde_json::Value) -> &serde_json::Value {
    data.get("data").unwrap_or(&serde_json::Value::Null)
}

fn print_fc_status_map(items: &serde_json::Value) -> bool {
    let mut entries: Vec<(&String, &serde_json::Value)> = match items.as_object() {
        Some(map) => map.iter().collect(),
        None => Vec::new(),
    };
    entries.sort_by(|a, b| a.0.cmp(b.0));
    if entries.is_empty() {
        println!("no running services");
        return false;
    }
    for (name, info) in entries {
        let pid = info
            .get("pid")
            .map(|v| {
                v.as_u64()
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| v.to_string())
            })
            .unwrap_or_else(|| "None".to_string());
        let log_path = info
            .get("log_path")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("-");
        println!("{name}\tpid={pid}\tlog={log_path}");
    }
    true
}

fn safe_service_name(service: &str) -> bool {
    !service.is_empty()
        && service.len() <= 64
        && service != "."
        && service != ".."
        && service
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn local_root_dir() -> PathBuf {
    for key in ["FULL_CHAIN_REPO_ROOT", "AMF_REPO_ROOT"] {
        if let Ok(v) = std::env::var(key) {
            if !v.trim().is_empty() {
                return PathBuf::from(v.trim());
            }
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn local_log_path(root: &Path, service: &str) -> anyhow::Result<PathBuf> {
    if !safe_service_name(service) {
        anyhow::bail!("invalid service name: {service}");
    }
    let log_root = root.join("logs/full_chain");
    let direct = log_root.join(format!("{service}.log"));
    if direct.is_file() {
        return Ok(direct);
    }
    if let Some(ws) = opts_workspace_slug() {
        let scoped = log_root.join(ws).join(format!("{service}.log"));
        if scoped.is_file() {
            return Ok(scoped);
        }
    }
    Ok(direct)
}

fn opts_workspace_slug() -> Option<String> {
    let tenant = amf_contract::first_non_empty_env(&["AGENT_GATEWAY_TENANT_ID"])?;
    let ws = amf_contract::first_non_empty_env(&["AGENT_GATEWAY_WORKSPACE_ID"])?;
    Some(format!("t_{}__ws_{}", slug_local(&tenant), slug_local(&ws)))
}

fn slug_local(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

fn is_pid_running(pid: u32) -> bool {
    if pid <= 1 || pid > i32::MAX as u32 {
        return false;
    }
    std::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn local_running_services(root: &Path) -> BTreeMap<String, serde_json::Value> {
    let mut out = BTreeMap::new();
    let pid_dir = root.join(".runtime/full_chain");
    for name in KNOWN_FULL_CHAIN_SERVICES {
        let pid_file = pid_dir.join(format!("{name}.pid"));
        let pid = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok());
        match pid {
            Some(p) if is_pid_running(p) => {
                let log_path = local_log_path(root, name)
                    .ok()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| {
                        root.join("logs/full_chain")
                            .join(format!("{name}.log"))
                            .display()
                            .to_string()
                    });
                out.insert(
                    name.to_string(),
                    serde_json::json!({"pid": p, "log_path": log_path}),
                );
            }
            _ => {
                if pid_file.exists() {
                    let _ = std::fs::remove_file(&pid_file);
                }
            }
        }
    }
    out
}

fn local_tail_lines(root: &Path, service: &str, tail: i64) -> anyhow::Result<Vec<String>> {
    let path = local_log_path(root, service)?;
    let text =
        std::fs::read_to_string(&path).map_err(|_| anyhow::anyhow!("no logs for service"))?;
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    if tail <= 0 {
        return Ok(Vec::new());
    }
    let start = lines.len().saturating_sub(tail as usize);
    Ok(lines[start..].to_vec())
}

async fn run_full_chain(opts: &FullChainClientOpts, req: FullChainRequest) -> anyhow::Result<()> {
    let root = local_root_dir();
    match req {
        FullChainRequest::Status { local } => {
            if local {
                let running =
                    serde_json::Value::Object(local_running_services(&root).into_iter().collect());
                print_fc_status_map(&running);
                return Ok(());
            }
            let client = full_chain_http_client(5)?;
            let data = fc_get_json(&client, opts, "/v1/full-chain/status", &[]).await?;
            print_fc_status_map(fc_data_items(&data));
        }
        FullChainRequest::Stop { local } => {
            if local {
                let pid_dir = root.join(".runtime/full_chain");
                for name in KNOWN_FULL_CHAIN_SERVICES {
                    let pid_file = pid_dir.join(format!("{name}.pid"));
                    let pid = std::fs::read_to_string(&pid_file)
                        .ok()
                        .and_then(|s| s.trim().parse::<u32>().ok());
                    if let Some(p) = pid {
                        // Strictly positive PID > 1 only; never pass negative PIDs or 0/1 to kill.
                        if p > 1 && p <= i32::MAX as u32 {
                            let _ = std::process::Command::new("kill")
                                .arg("-TERM")
                                .arg(p.to_string())
                                .stdout(std::process::Stdio::null())
                                .stderr(std::process::Stdio::null())
                                .status();
                        }
                    }
                    let _ = std::fs::remove_file(&pid_file);
                }
                println!("stopped");
                return Ok(());
            }
            let client = full_chain_http_client(10)?;
            fc_post_json(&client, opts, "/v1/full-chain/stop", &serde_json::json!({})).await?;
            println!("stopped");
        }
        FullChainRequest::Logs {
            service,
            tail,
            local,
        } => {
            if local {
                for line in local_tail_lines(&root, &service, tail)? {
                    println!("{line}");
                }
                return Ok(());
            }
            let client = full_chain_http_client(5)?;
            let tail_s = tail.max(1).to_string();
            let data = fc_get_json(
                &client,
                opts,
                "/v1/full-chain/logs",
                &[("service", service), ("tail", tail_s)],
            )
            .await?;
            let obj = fc_data_items(&data);
            let lines_val = obj.get("lines").or_else(|| obj.get("logs"));
            let Some(lines_val) = lines_val else {
                anyhow::bail!("no logs for service");
            };
            match lines_val {
                serde_json::Value::Array(items) => {
                    for line in items {
                        match line {
                            serde_json::Value::String(s) => println!("{s}"),
                            other => println!("{other}"),
                        }
                    }
                }
                serde_json::Value::String(s) => {
                    for line in s.lines() {
                        println!("{line}");
                    }
                }
                _ => anyhow::bail!("no logs for service"),
            }
        }
        FullChainRequest::LogsStream {
            service,
            tail,
            interval_s,
            max_events,
            local,
        } => {
            if local {
                for line in local_tail_lines(&root, &service, tail)? {
                    println!("{line}");
                }
                return Ok(());
            }
            let client = full_chain_http_client(30)?;
            let url = format!(
                "{}/v1/full-chain/logs/stream",
                opts.gateway_url.trim_end_matches('/')
            );
            let query = [
                ("service", service),
                ("tail", tail.to_string()),
                ("interval_s", interval_s.to_string()),
                ("max_events", max_events.to_string()),
            ];
            let query_refs: Vec<(&str, &str)> =
                query.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let resp = apply_full_chain_headers(client.get(&url), opts)
                .query(&query_refs)
                .send()
                .await?;
            if !resp.status().is_success() {
                let status = resp.status().as_u16();
                anyhow::bail!("gateway returned HTTP {status} for log stream");
            }
            use futures::StreamExt;
            let mut stream = resp.bytes_stream();
            let mut buf: Vec<u8> = Vec::new();
            let mut emitted: i64 = 0;
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                buf.extend_from_slice(&chunk);
                while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
                    let raw: Vec<u8> = buf.drain(..=pos).collect();
                    let line = String::from_utf8_lossy(&raw);
                    let line = line.trim_end_matches(['\r', '\n']);
                    if line.is_empty() {
                        continue;
                    }
                    if let Some(rest) = line.strip_prefix("data: ") {
                        println!("{rest}");
                    } else if let Some(rest) = line.strip_prefix("data:") {
                        println!("{}", rest.trim_start_matches(' '));
                    } else if line.starts_with("event: error") {
                        println!("{line}");
                    } else {
                        continue;
                    }
                    let _ = std::io::stdout().flush();
                    emitted += 1;
                    if max_events > 0 && emitted >= max_events {
                        return Ok(());
                    }
                }
            }
            if !buf.is_empty() {
                let line = String::from_utf8_lossy(&buf);
                let line = line.trim_end_matches(['\r', '\n']);
                if let Some(rest) = line.strip_prefix("data: ") {
                    println!("{rest}");
                } else if line.starts_with("event: error") {
                    println!("{line}");
                }
            }
        }
        FullChainRequest::Deps => {
            // Python cli.py: full-chain-deps always queries the gateway HTTP endpoint.
            let client = full_chain_http_client(5)?;
            let data = fc_get_json(&client, opts, "/v1/full-chain/dependencies", &[]).await?;
            let deps = fc_data_items(&data)
                .get("dependencies")
                .unwrap_or_else(|| fc_data_items(&data));
            let Some(map) = deps.as_object().filter(|m| !m.is_empty()) else {
                // An empty dependency map is still valid structured dependency data when present.
                if deps.as_object().is_some() {
                    return Ok(());
                }
                anyhow::bail!("no dependency data");
            };
            for (name, info) in map {
                let Some(info) = info.as_object() else {
                    continue;
                };
                let ok = match info.get("ok") {
                    Some(serde_json::Value::Bool(b)) => b.to_string(),
                    Some(other) => other.to_string(),
                    None => "None".to_string(),
                };
                let extra = info
                    .get("detail")
                    .and_then(|v| match v {
                        serde_json::Value::String(s) if !s.is_empty() => Some(s.as_str()),
                        _ => None,
                    })
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default();
                println!("{name}\tok={ok}{extra}");
            }
        }
        FullChainRequest::Services { local } => {
            if local {
                for name in KNOWN_FULL_CHAIN_SERVICES {
                    println!("{name}");
                }
                return Ok(());
            }
            let client = full_chain_http_client(5)?;
            let data = fc_get_json(&client, opts, "/v1/full-chain/services", &[]).await?;
            let services = fc_data_items(&data)
                .get("services")
                .and_then(|v| v.as_array())
                .ok_or_else(|| anyhow::anyhow!("no services"))?;
            for name in services {
                if let Some(s) = name.as_str() {
                    println!("{s}");
                } else {
                    println!("{name}");
                }
            }
        }
        FullChainRequest::Start {
            memory_port,
            gateway_port,
            memory_url,
            start_distill_worker,
            verbose,
            restart,
            require_dependencies_healthy,
        } => {
            let payload = serde_json::json!({
                "memory_port": memory_port,
                "gateway_port": gateway_port,
                "memory_url": memory_url,
                "verbose": verbose,
                "start_distill_worker": start_distill_worker,
                "restart": restart,
                "require_dependencies_healthy": require_dependencies_healthy,
            });
            let client = full_chain_http_client(10)?;
            let data = fc_post_json(&client, opts, "/v1/full-chain/start", &payload).await?;
            let items = fc_data_items(&data);
            if items.as_object().map(|m| m.is_empty()).unwrap_or(true) {
                return Ok(());
            }
            print_fc_status_map(items);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::{Request, State},
        http::StatusCode,
        response::{IntoResponse, Response},
        routing::get,
        Json, Router,
    };
    use std::sync::Mutex;

    #[derive(Clone)]
    struct RecordedReq {
        method: String,
        path: String,
        query: String,
        headers: BTreeMap<String, String>,
        body: serde_json::Value,
    }

    #[derive(Default)]
    struct MockFcState {
        records: Mutex<Vec<RecordedReq>>,
        fail_next: Mutex<Option<u16>>,
        logs_use_rust_key: bool,
    }

    async fn record_fc(State(state): State<Arc<MockFcState>>, req: Request) -> Response {
        let method = req.method().to_string();
        let path = req.uri().path().to_string();
        let query = req.uri().query().unwrap_or("").to_string();
        let headers: BTreeMap<String, String> = req
            .headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_lowercase(),
                    v.to_str().unwrap_or("").to_string(),
                )
            })
            .collect();
        let bytes = axum::body::to_bytes(req.into_body(), 1 << 20)
            .await
            .unwrap();
        let body: serde_json::Value =
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        state.records.lock().unwrap().push(RecordedReq {
            method,
            path: path.clone(),
            query,
            headers,
            body,
        });
        if let Some(code) = state.fail_next.lock().unwrap().take() {
            return (
                StatusCode::from_u16(code).unwrap(),
                Json(serde_json::json!({"detail": "boom"})),
            )
                .into_response();
        }
        match path.as_str() {
            "/v1/full-chain/status" => Json(serde_json::json!({
                "status": "success",
                "data": {"gateway": {"pid": 123, "log_path": "/tmp/g.log"}}
            }))
            .into_response(),
            "/v1/full-chain/stop" => Json(serde_json::json!({"status": "success"})).into_response(),
            "/v1/full-chain/logs" => {
                let payload = if state.logs_use_rust_key {
                    serde_json::json!({"logs": ["l1", "l2"]})
                } else {
                    serde_json::json!({"lines": ["l1", "l2"]})
                };
                Json(serde_json::json!({"status": "success", "data": payload})).into_response()
            }
            "/v1/full-chain/logs/stream" => {
                let body = "data: hello\n\nevent: error\ndata: world\n\n";
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(body))
                    .unwrap()
            }
            "/v1/full-chain/dependencies" => Json(serde_json::json!({
                "status": "success",
                "data": {"redis": {"ok": true}, "memory": {"ok": false, "detail": "down"}}
            }))
            .into_response(),
            "/v1/full-chain/services" => Json(serde_json::json!({
                "status": "success",
                "data": {"services": ["memory_service", "gateway", "distill_worker"]}
            }))
            .into_response(),
            "/v1/full-chain/start" => Json(serde_json::json!({
                "status": "success",
                "data": {"memory_service": {"pid": 11, "log_path": "/tmp/m.log"}}
            }))
            .into_response(),
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }

    async fn spawn_fc_mock(logs_use_rust_key: bool) -> (String, Arc<MockFcState>) {
        let state = Arc::new(MockFcState {
            logs_use_rust_key,
            ..Default::default()
        });
        let app = Router::new()
            .route("/v1/full-chain/{*rest}", get(record_fc).post(record_fc))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), state)
    }

    #[tokio::test]
    async fn full_chain_http_calls_match_python_contract() {
        let (base, state) = spawn_fc_mock(false).await;
        let opts = FullChainClientOpts {
            gateway_url: format!("{base}/"),
            api_key: Some("key-1".into()),
            auth_token: Some("tok-1".into()),
            workspace_id: Some("ws-1".into()),
        };
        run_full_chain(&opts, FullChainRequest::Status { local: false })
            .await
            .unwrap();
        run_full_chain(&opts, FullChainRequest::Stop { local: false })
            .await
            .unwrap();
        run_full_chain(
            &opts,
            FullChainRequest::Logs {
                service: "gateway".into(),
                tail: 17,
                local: false,
            },
        )
        .await
        .unwrap();
        run_full_chain(
            &opts,
            FullChainRequest::LogsStream {
                service: "gateway".into(),
                tail: 50,
                interval_s: 0.25,
                max_events: 2,
                local: false,
            },
        )
        .await
        .unwrap();
        run_full_chain(&opts, FullChainRequest::Deps).await.unwrap();
        run_full_chain(&opts, FullChainRequest::Services { local: false })
            .await
            .unwrap();
        run_full_chain(
            &opts,
            FullChainRequest::Start {
                memory_port: 9001,
                gateway_port: 9002,
                memory_url: "http://127.0.0.1:9001".into(),
                start_distill_worker: true,
                verbose: true,
                restart: true,
                require_dependencies_healthy: false,
            },
        )
        .await
        .unwrap();

        {
            let recs = state.records.lock().unwrap();
            assert_eq!(recs.len(), 7);
            for r in recs.iter() {
                assert_eq!(
                    r.headers.get("x-api-key").map(String::as_str),
                    Some("key-1")
                );
                assert_eq!(
                    r.headers.get("authorization").map(String::as_str),
                    Some("Bearer tok-1")
                );
                assert_eq!(
                    r.headers.get("x-workspace-id").map(String::as_str),
                    Some("ws-1")
                );
            }
            assert_eq!(recs[0].method, "GET");
            assert_eq!(recs[0].path, "/v1/full-chain/status");
            assert_eq!(recs[1].method, "POST");
            assert_eq!(recs[1].path, "/v1/full-chain/stop");
            assert_eq!(recs[2].path, "/v1/full-chain/logs");
            assert!(recs[2].query.contains("service=gateway"));
            assert!(recs[2].query.contains("tail=17"));
            assert_eq!(recs[3].path, "/v1/full-chain/logs/stream");
            assert!(recs[3].query.contains("interval_s=0.25"));
            assert!(recs[3].query.contains("max_events=2"));
            assert_eq!(recs[4].path, "/v1/full-chain/dependencies");
            assert_eq!(recs[5].path, "/v1/full-chain/services");
            assert_eq!(recs[6].method, "POST");
            assert_eq!(
                recs[6].body,
                serde_json::json!({
                    "memory_port": 9001,
                    "gateway_port": 9002,
                    "memory_url": "http://127.0.0.1:9001",
                    "verbose": true,
                    "start_distill_worker": true,
                    "restart": true,
                    "require_dependencies_healthy": false,
                })
            );
        }
        // Non-2xx surfaces as Err -> non-zero exit.
        *state.fail_next.lock().unwrap() = Some(403);
        let err = run_full_chain(&opts, FullChainRequest::Status { local: false })
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("403"), "unexpected error: {err}");
        assert!(!err.contains("key-1") && !err.contains("tok-1"));
    }

    #[tokio::test]
    async fn full_chain_logs_accepts_rust_logs_key() {
        let (base, _state) = spawn_fc_mock(true).await;
        let opts = FullChainClientOpts {
            gateway_url: base,
            api_key: None,
            auth_token: None,
            workspace_id: None,
        };
        run_full_chain(
            &opts,
            FullChainRequest::Logs {
                service: "memory_service".into(),
                tail: 10,
                local: false,
            },
        )
        .await
        .unwrap();
    }

    #[test]
    fn cli_parses_global_flags_and_role_values() {
        let c = Cli::try_parse_from([
            "amf",
            "--gateway-url",
            "http://g:9000",
            "full-chain-start",
            "--no-deps",
            "--api-key",
            "k",
        ])
        .unwrap();
        assert_eq!(c.gateway_url.as_deref(), Some("http://g:9000"));
        assert_eq!(c.api_key.as_deref(), Some("k"));
        assert!(matches!(
            c.command,
            Commands::FullChainStart {
                memory_port: 8001,
                gateway_port: 8080,
                no_deps: true,
                ..
            }
        ));
        assert!(Cli::try_parse_from(["amf", "serve", "--role", "memory"]).is_ok());
        assert!(Cli::try_parse_from(["amf", "serve", "--role", "gateway"]).is_ok());
        assert!(Cli::try_parse_from(["amf", "serve", "--role", "bogus"]).is_err());
        assert!(Cli::try_parse_from(["amf", "mcp", "--gateway-url", "http://m:8001"]).is_ok());
    }
}
