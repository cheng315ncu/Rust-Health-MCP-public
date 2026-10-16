mod google_auth;
mod google_health;
mod mcp;

use std::{env, process::ExitCode};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

const DEFAULT_PORT: u16 = 8213;

#[derive(Debug, Parser)]
#[command(
    name = "health-mcp",
    version,
    about = "Device-agnostic wearable data over MCP (Google Health today)"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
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
    match cli.command {
        Command::Google { command } => google_auth::run(command).await,
        Command::Serve => {
            let port = configured_port()?;
            // Loopback only: the HTTP server has no authentication.
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .with_context(|| format!("cannot bind 127.0.0.1:{port}"))?;
            tracing::info!(port, "serving MCP on http://127.0.0.1:{port}/mcp");
            mcp::serve(listener, async {
                if let Err(error) = shutdown_signal().await {
                    tracing::warn!(error = %format!("{error:#}"), "signal handler failed");
                }
            })
            .await
        }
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
