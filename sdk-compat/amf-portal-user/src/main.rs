use clap::{ArgGroup, Parser};
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Debug, Parser)]
#[command(
    name = "amf-portal-user",
    about = "Create a local Portal user in .runtime/portal_auth.db.",
    group = ArgGroup::new("password_source").multiple(false)
)]
struct Cli {
    /// Portal username
    #[arg(long, required = true, help = "Portal username")]
    username: String,

    /// Tenant id for the user (default: admin)
    #[arg(
        long = "tenant-id",
        default_value = "admin",
        help = "Tenant id for the user (default: admin)"
    )]
    tenant_id: String,

    /// Portal role (default: admin)
    #[arg(
        long,
        default_value = "admin",
        value_parser = ["admin", "user"],
        help = "Portal role (default: admin)"
    )]
    role: String,

    /// SQLite auth DB path (default: <repo>/.runtime/portal_auth.db, or PORTAL_AUTH_DB)
    #[arg(long = "db-path", help = "SQLite auth DB path")]
    db_path: Option<PathBuf>,

    /// Read one password line from stdin for automation
    #[arg(
        long = "password-stdin",
        group = "password_source",
        help = "Read one password line from stdin for automation"
    )]
    password_stdin: bool,

    /// Explicit password (non-interactive alternative to --password-stdin)
    #[arg(
        long = "password",
        group = "password_source",
        help = "Password value (prefer --password-stdin to avoid shell history)"
    )]
    password: Option<String>,

    /// Update tenant/role/password when the user already exists
    #[arg(
        long = "replace-password",
        visible_alias = "update",
        help = "Update tenant/role/password when the user already exists"
    )]
    replace_password: bool,

    /// Optional portal/gateway base URL for admin API mode instead of direct SQLite
    #[arg(
        long,
        help = "Portal/gateway base URL (use admin HTTP API instead of direct SQLite)"
    )]
    url: Option<String>,

    /// Admin access token for --url mode (or env PORTAL_ACCESS_TOKEN)
    #[arg(
        long,
        env = "PORTAL_ACCESS_TOKEN",
        help = "Admin bearer token for --url mode"
    )]
    token: Option<String>,

    /// Admin username for login in --url mode (or env PORTAL_ADMIN_USERNAME)
    #[arg(
        long = "admin-username",
        env = "PORTAL_ADMIN_USERNAME",
        help = "Admin username for --url login"
    )]
    admin_username: Option<String>,

    /// Admin password for login in --url mode (or env PORTAL_ADMIN_PASSWORD)
    #[arg(
        long = "admin-password",
        env = "PORTAL_ADMIN_PASSWORD",
        help = "Admin password for --url login"
    )]
    admin_password: Option<String>,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();

    let password = match cli.password.clone() {
        Some(p) => p,
        None if cli.password_stdin => {
            match amf_portal_user::read_password_stdin_line(io::stdin().lock()) {
                Ok(p) => p,
                Err(e) => return fail(&e),
            }
        }
        None => match amf_portal_user::read_password_prompted() {
            Ok(p) => p,
            Err(e) => return fail(&e),
        },
    };

    let cli_db_str = cli
        .db_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    let (db_display, db_path) = amf_portal_user::resolve_db_path(cli_db_str.as_deref());

    let req = amf_portal_user::CreateUserRequest {
        username: cli.username.clone(),
        password,
        tenant_id: cli.tenant_id.clone(),
        role: cli.role.clone(),
        db_path,
        replace_password: cli.replace_password,
    };

    if let Some(url) = &cli.url {
        let opts = amf_portal_user::UrlModeOptions {
            base_url: url,
            token: cli.token.as_deref(),
            admin_username: cli.admin_username.as_deref(),
            admin_password: cli.admin_password.as_deref(),
        };
        return match amf_portal_user::create_or_update_via_url(&req, &opts).await {
            Ok((_action, line)) => {
                println!("{line}");
                let _ = io::stdout().flush();
                ExitCode::SUCCESS
            }
            Err(e) => fail(&e),
        };
    }

    match amf_portal_user::create_or_update_sqlite(&req) {
        Ok(action) => {
            println!(
                "{}",
                amf_portal_user::format_sqlite_success(
                    &cli.username,
                    action,
                    &cli.tenant_id,
                    &cli.role,
                    &db_display
                )
            );
            let _ = io::stdout().flush();
            ExitCode::SUCCESS
        }
        Err(e) => fail(&e),
    }
}

fn fail(msg: &str) -> ExitCode {
    eprintln!("create_portal_user failed: {msg}");
    let _ = io::stderr().flush();
    ExitCode::from(1)
}
