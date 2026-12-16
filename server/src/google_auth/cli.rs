use super::*;
use clap::Subcommand;

#[derive(Debug, Subcommand)]
pub(crate) enum GoogleCommand {
    /// Authorize activity read access in a system browser. No DB, Turso or MCP.
    Auth {
        /// Downloaded Google Desktop client JSON (path only; never pass a secret).
        #[arg(long)]
        client: PathBuf,
        /// Print the authorization link instead of launching the system browser.
        #[arg(long)]
        no_browser: bool,
        /// Maximum time for the browser callback.
        #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u64).range(1..=600))]
        timeout_secs: u64,
        /// Request consent again only when a new refresh token is needed.
        #[arg(long)]
        reconsent: bool,
    },
    /// Show sanitized cached state; --online also verifies identity.
    Status {
        #[arg(long)]
        online: bool,
    },
    /// Check seven completed local-calendar days; private values stay in a 0600 report.
    Probe {
        #[arg(long, value_enum, default_value_t = SourceFamily::AllSources)]
        source_family: SourceFamily,
        /// Compare the three supported source families, without summing them.
        #[arg(long)]
        compare_sources: bool,
    },
    /// Disable local access and revoke the Google token. Does not delete health caches.
    Disconnect,
}

pub(crate) async fn run(command: GoogleCommand) -> Result<()> {
    let store = CredentialStore::open(google_config_directory()?)?;
    let clock: Clock = || Local::now().fixed_offset();
    let output = match command {
        GoogleCommand::Auth {
            client,
            no_browser,
            timeout_secs,
            reconsent,
        } => {
            let session =
                oauth::authorize(store, &client, no_browser, timeout_secs, reconsent, clock)
                    .await?;
            serde_json::to_value(status(
                Some(&session.credentials),
                clock().timestamp(),
                true,
            ))?
        }
        GoogleCommand::Status { online: false } => {
            serde_json::to_value(status(store.load()?.as_ref(), clock().timestamp(), true))?
        }
        GoogleCommand::Status { online: true } => {
            let mut session = GoogleSession::load(store, Arc::new(GoogleHttp::new()?), clock)?;
            session.verify_identity().await?;
            serde_json::to_value(status(
                Some(&session.credentials),
                clock().timestamp(),
                false,
            ))?
        }
        GoogleCommand::Probe {
            source_family,
            compare_sources,
        } => {
            let mut session = GoogleSession::load(store, Arc::new(GoogleHttp::new()?), clock)?;
            let output = tokio::time::timeout(
                Duration::from_secs(180),
                session.probe(source_family, compare_sources),
            )
            .await
            .context("Google availability probe timed out; no complete report saved")??;
            println!("{}", serde_json::to_string_pretty(&output)?);
            if output["data_available"] != true {
                bail!("no step observations found; verify account, device sync and source family (P0 not passed)");
            }
            return Ok(());
        }
        GoogleCommand::Disconnect => {
            GoogleSession::load(store, Arc::new(GoogleHttp::new()?), clock)?
                .disconnect()
                .await?;
            json!({"connection_state":"disconnected","remote_revocation_pending":false,"health_cache_deleted":false})
        }
    };
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}
