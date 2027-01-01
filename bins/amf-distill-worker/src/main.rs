#[tokio::main]
async fn main() {
    // Match Python `_load_dotenv_best_effort`: best-effort `.env` load without overriding process env.
    let dotenv_path = std::env::var("DOTENV_PATH")
        .ok()
        .filter(|s| !s.trim().is_empty());
    if let Some(p) = dotenv_path {
        let _ = dotenvy::from_path(p);
    } else {
        let _ = dotenvy::dotenv();
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .or_else(|_| {
                    tracing_subscriber::EnvFilter::try_new(
                        std::env::var("LOG_LEVEL").unwrap_or_else(|_| "info".into()),
                    )
                })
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
