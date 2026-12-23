mod google_auth;
mod google_health;
mod mcp;
mod summary;
mod trends;
mod upgrade;

use std::{env, process::ExitCode};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

const DEFAULT_PORT: u16 = 8213;

#[derive(Debug, Parser)]
#[command(
    name = "health-mcp",
    version,
    args_conflicts_with_subcommands = true,
    arg_required_else_help = true,
    about = "Device-agnostic wearable data over MCP (Google Health today)"
)]
struct Cli {
    /// Alias for `upgrade`, kept because v0.5.1 shipped only this flag.
    #[arg(long, hide = true)]
    upgrade: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Authorize, check or disconnect Google Health.
    Google {
        #[command(subcommand)]
        command: google_auth::GoogleCommand,
    },
    /// Serve MCP on 127.0.0.1 (HEALTH_MCP_PORT, default 8213).
    Serve,
    /// Install the latest stable GitHub release over this executable.
    Upgrade,
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::INFO)
        .init();

    match run(Cli::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("health-mcp: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
    if cli.upgrade {
        return upgrade::run().await;
    }
    match cli.command.context("expected a command")? {
        Command::Google { command } => google_auth::run(command).await,
        Command::Serve => {
            let port = configured_port()?;
            // Loopback only: the HTTP server has no authentication.
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .with_context(|| format!("cannot bind 127.0.0.1:{port}"))?;
            let port = listener.local_addr()?.port();
            tracing::info!(port, "serving MCP on http://127.0.0.1:{port}/mcp");
            mcp::serve(listener, shutdown_signal()).await
        }
        Command::Upgrade => upgrade::run().await,
    }
}

fn configured_port() -> Result<u16> {
    match env::var("HEALTH_MCP_PORT") {
        Ok(value) => value
            .parse::<u16>()
            .with_context(|| format!("HEALTH_MCP_PORT must be a valid TCP port, got {value:?}")),
        Err(env::VarError::NotPresent) => Ok(DEFAULT_PORT),
        Err(error) => Err(error).context("failed to read HEALTH_MCP_PORT"),
    }
}

async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .context("failed to install SIGTERM handler")?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result.context("failed to listen for Ctrl+C")?,
            _ = terminate.recv() => {}
        }
    }

    #[cfg(not(unix))]
    tokio::signal::ctrl_c()
        .await
        .context("failed to listen for Ctrl+C")?;

    Ok(())
}
