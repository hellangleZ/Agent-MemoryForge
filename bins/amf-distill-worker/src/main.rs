#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    match amf_distill::run_worker_from_env().await {
        Ok(code) => std::process::exit(code),
        Err(err) => {
            eprintln!("amf-distill-worker error: {err}");
            std::process::exit(1);
        }
    }
}
