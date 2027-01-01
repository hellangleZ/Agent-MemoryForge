use clap::Parser;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Debug, Parser)]
#[command(
    name = "amf-task-graph",
    about = "Run dynamic TaskGraph orchestration."
)]
struct Cli {
    /// User request to orchestrate.
    #[arg(long, required = true, help = "User request to orchestrate.")]
    message: String,

    /// Memory service base URL.
    #[arg(
        long,
        default_value = "http://127.0.0.1:8001",
        help = "Memory service base URL."
    )]
    memory_url: String,

    /// Tenant id.
    #[arg(long, default_value = "t_default", help = "Tenant id.")]
    tenant_id: String,

    /// Workspace id.
    #[arg(long, default_value = "ws_default", help = "Workspace id.")]
    workspace_id: String,

    /// Isolation mode for artifacts (shared or per_role).
    #[arg(
        long,
        default_value = "shared",
        value_parser = ["shared", "per_role"],
        help = "Isolation mode for artifacts (shared or per_role)."
    )]
    isolation: String,

    /// Disable persisting step artifacts to File-First memory.
    #[arg(
        long = "no-artifacts",
        help = "Disable persisting step artifacts to File-First memory."
    )]
    no_artifacts: bool,

    /// Path to coordinator instructions (Markdown).
    #[arg(
        long = "planner-md",
        default_value = "workflows/AUTO_TASK_GRAPH.md",
        help = "Path to coordinator instructions (Markdown)."
    )]
    planner_md: PathBuf,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let args = amf_task_graph::CliArgs {
        message: cli.message,
        memory_url: cli.memory_url,
        tenant_id: cli.tenant_id,
        workspace_id: cli.workspace_id,
        isolation: cli.isolation,
        no_artifacts: cli.no_artifacts,
        planner_md: cli.planner_md,
    };
    match amf_task_graph::run_cli(&args).await {
        Ok(out) => {
            println!("{out}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("amf-task-graph failed: {err:#}");
            ExitCode::FAILURE
        }
    }
}
