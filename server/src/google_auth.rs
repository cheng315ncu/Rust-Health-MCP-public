//! Human-owned Google OAuth credentials and live Google Health reads. Nothing
//! but tokens and the private probe report is stored.

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{bail, Context, Result};
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use chrono::{Local, NaiveDate, Utc};
use clap::Subcommand;
use oauth2::{
    basic::BasicClient, AuthUrl, ClientId, CsrfToken, PkceCodeChallenge, PkceCodeVerifier,
    RedirectUrl, Scope,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::oneshot;

use crate::google_health::{
    self, ApiError, DailyMetric, DaySteps, GoogleHttp, HealthQuery, RecordKind, SourceFamily,
    ACTIVITY_SCOPE, METRICS_SCOPE, PROBE_TYPES, SCOPES, SLEEP_SCOPE,
};

const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const MAX_CREDENTIAL_BYTES: u64 = 64 * 1024;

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

#[derive(Deserialize, Serialize)]
struct ClientConfig {
    client_id: String,
    #[serde(default)]
    client_secret: Option<String>,
}

#[derive(Deserialize)]
struct DownloadedClient {
    installed: ClientConfig,
}

#[derive(Serialize, Deserialize)]
struct StoredToken {
    access_token: String,
    refresh_token: Option<String>,
    expires_at: i64,
    scopes: Vec<String>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    token_type: String,
    expires_in: u64,
    refresh_token: Option<String>,
    scope: Option<String>,
}

impl TokenResponse {
    fn into_stored(self, previous: Option<&StoredToken>) -> Result<StoredToken> {
        if self.access_token.is_empty()
            || !self.token_type.eq_ignore_ascii_case("bearer")
            || self.expires_in == 0
            || self.refresh_token.as_ref().is_some_and(String::is_empty)
        {
            bail!(ApiError::InvalidResponse);
        }
        let lifetime = i64::try_from(self.expires_in).map_err(|_| ApiError::InvalidResponse)?;
        let expires_at = Utc::now()
            .timestamp()
            .checked_add(lifetime)
            .context(ApiError::InvalidResponse)?;
        // RFC 6749 allows refresh to omit scope when it is unchanged. Initial
        // exchange never infers granted scopes from what we requested.
        let scopes = match self.scope {
            Some(scope) => scope.split_whitespace().map(str::to_owned).collect(),
            None => previous.map(|p| p.scopes.clone()).unwrap_or_default(),
        };
        let refresh_token = self
            .refresh_token
            .or_else(|| previous.and_then(|p| p.refresh_token.clone()));
        Ok(StoredToken {
            access_token: self.access_token,
            refresh_token,
            expires_at,
            scopes,
        })
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ConnectionState {
    Unverified,
    Connected,
    AccountNotLinked,
    NeedsAuthorization,
    Disconnected,
}

#[derive(Serialize, Deserialize)]
struct Credentials {
    client: ClientConfig,
    token: Option<StoredToken>,
    state: ConnectionState,
    health_user_id: Option<String>,
    verified_at: Option<i64>,
    #[serde(default)]
    authorized_at: Option<i64>,
}

/// OS lock covers refresh, auth, report writes and disconnect across processes.
/// Future serve ingestion must use this same owner, not a second token writer.
struct CredentialStore {
    directory: PathBuf,
    _lock: File,
}

fn private_open(path: &Path, create: bool) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(create).create(create);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        let file = options
            .open(path)
            .context("cannot open protected Google state file")?;
        let metadata = file.metadata()?;
        // SAFETY: geteuid has no arguments or memory preconditions.
        let owner = unsafe { libc::geteuid() };
        if !metadata.is_file() || metadata.uid() != owner || metadata.mode() & 0o077 != 0 {
            bail!("Google state files must be owned by you, regular, and mode 0600");
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    bail!("protected Google credential storage currently requires a Unix platform")
}

fn ensure_outside_checkout(directory: &Path, checkout: &Path) -> Result<()> {
    let checkout = match checkout.canonicalize() {
        Ok(checkout) => checkout,
        // Installed release binaries need not retain their build machine's checkout.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("cannot resolve source checkout directory"),
    };
    if directory.starts_with(checkout) {
        bail!("Google credentials and reports must be outside this repository");
    }
    Ok(())
}

impl CredentialStore {
    fn open(directory: PathBuf) -> Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, MetadataExt};
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder
                .create(&directory)
                .context("cannot create Google state directory")?;
            let meta = fs::symlink_metadata(&directory)?;
            // SAFETY: geteuid has no arguments or memory preconditions.
            let owner = unsafe { libc::geteuid() };
            if !meta.is_dir() || meta.uid() != owner || meta.mode() & 0o077 != 0 {
                bail!("Google state directory must be owned by you, not a symlink, and mode 0700");
            }
        }
        let directory = directory
            .canonicalize()
            .context("cannot resolve Google state directory")?;
        ensure_outside_checkout(&directory, Path::new(env!("CARGO_MANIFEST_DIR")))?;
        let lock = private_open(&directory.join("credentials.lock"), true)?;
        lock.try_lock()
            .context("another Google command owns credentials; wait for it to finish")?;
        Ok(Self {
            directory,
            _lock: lock,
        })
    }

    fn load(&self) -> Result<Option<Credentials>> {
        let path = self.directory.join("credentials.json");
        if !path.try_exists()? {
            return Ok(None);
        }
        let file = private_open(&path, false)?;
        let mut bytes = Vec::new();
        file.take(MAX_CREDENTIAL_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_CREDENTIAL_BYTES {
            bail!("Google state file is too large");
        }
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| anyhow::anyhow!("invalid Google state file; reconnect using google auth"))
    }

    fn save(&self, credentials: &Credentials) -> Result<()> {
        self.write_json("credentials.json", credentials)
    }

    fn write_json(&self, name: &str, value: &impl Serialize) -> Result<()> {
        let bytes =
            serde_json::to_vec_pretty(value).context("cannot serialize protected Google state")?;
        if name == "credentials.json" && bytes.len() as u64 > MAX_CREDENTIAL_BYTES {
            bail!("Google state file is too large");
        }
        let temporary = self
            .directory
            .join(format!(".{name}.{}.tmp", std::process::id()));
        let target = self.directory.join(name);
        let result = (|| {
            // An OS lock owns this directory. O_NOFOLLOW also rejects stale symlinks.
            let mut file = private_open(&temporary, true)?;
            file.set_len(0)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&temporary, &target).context("cannot replace protected Google state")?;
            File::open(&self.directory)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }
}

struct GoogleSession {
    store: CredentialStore,
    http: Arc<GoogleHttp>,
    credentials: Credentials,
}

impl GoogleSession {
    async fn refresh(&mut self) -> Result<()> {
        if matches!(
            self.credentials.state,
            ConnectionState::Disconnected | ConnectionState::NeedsAuthorization
        ) {
            bail!("Google access is disabled; reconnect using google auth");
        }
        let token = self
            .credentials
            .token
            .as_ref()
            .context("no Google token; run google auth")?;
        let Some(refresh) = token.refresh_token.as_deref() else {
            self.credentials.state = ConnectionState::NeedsAuthorization;
            self.store.save(&self.credentials)?;
            bail!("no refresh token; run google auth --reconsent");
        };
        let mut form = vec![
            ("grant_type", "refresh_token"),
            ("client_id", self.credentials.client.client_id.as_str()),
            ("refresh_token", refresh),
        ];
        if let Some(secret) = self.credentials.client.client_secret.as_deref() {
            form.push(("client_secret", secret));
        }
        let response = self.http.post_form(&self.http.token_url, &form).await;
        match response {
            Ok(bytes) => {
                let response: TokenResponse = GoogleHttp::decode(&bytes)?;
                self.credentials.token =
                    Some(response.into_stored(self.credentials.token.as_ref())?);
                self.store.save(&self.credentials)?;
                Ok(())
            }
            Err(ApiError::InvalidGrant | ApiError::Unauthorized) => {
                self.credentials.state = ConnectionState::NeedsAuthorization;
                self.credentials.health_user_id = None;
                self.store.save(&self.credentials)?;
                bail!(ApiError::InvalidGrant)
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn ensure_token(&mut self) -> Result<()> {
        if matches!(
            self.credentials.state,
            ConnectionState::Disconnected | ConnectionState::NeedsAuthorization
        ) {
            bail!("Google access is disabled; reconnect using google auth");
        }
        if self
            .credentials
            .token
            .as_ref()
            .context("no Google token; run google auth")?
            .expires_at
            <= Utc::now().timestamp() + 30
        {
            self.refresh().await?;
        }
        Ok(())
    }

    fn access_token(&self) -> Result<&str> {
        self.credentials
            .token
            .as_ref()
            .map(|t| t.access_token.as_str())
            .context("no Google token")
    }

    async fn verify_identity(&mut self) -> Result<()> {
        self.ensure_token().await?;
        let mut result = self.http.identity(self.access_token()?).await;
        if result == Err(ApiError::Unauthorized) {
            self.refresh().await?;
            result = self.http.identity(self.access_token()?).await;
        }
        match result {
            Ok(id) => {
                // Do not quietly attach credentials for another account to cached identity.
                if self
                    .credentials
                    .health_user_id
                    .as_ref()
                    .is_some_and(|previous| previous != &id)
                {
                    bail!("Google account changed; reconnect explicitly before reading data");
                }
                self.credentials.health_user_id = Some(id);
                self.credentials.state = ConnectionState::Connected;
                self.credentials.verified_at = Some(Utc::now().timestamp());
                self.store.save(&self.credentials)
            }
            Err(error) => {
                self.credentials.state = match error {
                    ApiError::AccountNotLinked => ConnectionState::AccountNotLinked,
                    ApiError::Unauthorized => ConnectionState::NeedsAuthorization,
                    _ => ConnectionState::Unverified,
                };
                self.credentials.verified_at = None;
                self.store.save(&self.credentials)?;
                Err(error.into())
            }
        }
    }

    fn require_scope(&self, scope: &str) -> Result<()> {
        if !self
            .credentials
            .token
            .as_ref()
            .is_some_and(|t| t.scopes.iter().any(|s| s == scope))
        {
            bail!("required Google read scope {scope} was not granted; reconnect using google auth --reconsent");
        }
        Ok(())
    }

    /// All health reads share refresh, scope checks and the repeated-401 guard.
    async fn read(&mut self, query: &HealthQuery<'_>) -> Result<Vec<u8>> {
        self.ensure_token().await?;
        self.require_scope(query.scope())?;
        let mut result = self.http.read_data(self.access_token()?, query).await;
        if matches!(result, Err(ApiError::Unauthorized)) {
            self.refresh().await?;
            self.require_scope(query.scope())?;
            result = self.http.read_data(self.access_token()?, query).await;
        }
        if matches!(result, Err(ApiError::Unauthorized)) {
            self.credentials.state = ConnectionState::NeedsAuthorization;
            self.credentials.verified_at = None;
            self.store.save(&self.credentials)?;
        }
        Ok(result?)
    }

    async fn steps(
        &mut self,
        start: NaiveDate,
        end: NaiveDate,
        family: SourceFamily,
    ) -> Result<Vec<DaySteps>> {
        let bytes = self
            .read(&HealthQuery::Daily(DailyMetric::Steps, start, end, family))
            .await?;
        google_health::parse_steps(&bytes, start, end).map_err(|_| ApiError::InvalidResponse.into())
    }

    async fn probe(&mut self, family: SourceFamily, compare: bool) -> Result<Value> {
        self.verify_identity().await?;
        self.require_scope(ACTIVITY_SCOPE)?;
        let end = Local::now().date_naive();
        let start = end
            .checked_sub_signed(chrono::Duration::days(7))
            .context("invalid probe dates")?;
        let families = if compare {
            vec![
                SourceFamily::AllSources,
                SourceFamily::GoogleSources,
                SourceFamily::GoogleWearables,
            ]
        } else {
            vec![family]
        };
        let mut reports = Vec::new();
        let mut summaries = Vec::new();
        for family in families {
            let rows = self.steps(start, end, family).await?;
            let observed = rows.iter().filter(|d| d.steps.is_some()).count();
            let zeros = rows.iter().filter(|d| d.steps == Some(0)).count();
            summaries.push(json!({"source_family":family.name(),"observed_days":observed,"true_zero_days":zeros,"unknown_days":7-observed}));
            reports.push(json!({"source_family":family.name(),"days":rows}));
        }
        let any_data = summaries
            .iter()
            .any(|s| s["observed_days"].as_u64().unwrap_or(0) > 0);
        // Other types: newest points only, so their wire shape can be checked
        // before any parser exists. Raw bodies stay in the private report.
        let mut types = Vec::new();
        let mut raw_types = Vec::new();
        for data_type in PROBE_TYPES {
            match self
                .http
                .recent_points(self.access_token()?, data_type)
                .await
            {
                Ok(body) => {
                    let points = body["dataPoints"].as_array().map_or(0, Vec::len);
                    types.push(json!({"data_type":data_type,"recent_points":points}));
                    raw_types.push(json!({"data_type":data_type,"response":body}));
                }
                Err(error) => types.push(json!({"data_type":data_type,"error":error.to_string()})),
            }
        }
        let report = json!({"schema_version":1,"fetched_at":Utc::now().to_rfc3339(),"start_date":start,"end_date_exclusive":end,
            "identity_verified":true,"activity_scope_granted":true,"families":reports,"data_available":any_data,
            "other_types":raw_types,
            "note":"Availability evidence only. Compare private values with the Google Health app and confirm the device/data path."});
        self.store.write_json("probe.json", &report)?;
        Ok(
            json!({"identity_verified":true,"activity_scope_granted":true,"start_date":start,"end_date_exclusive":end,
            "families":summaries,"other_types":types,"data_available":any_data,"private_report":self.store.directory.join("probe.json"),
            "p0_complete":false,"remaining":"Confirm the account/device/data path, app comparison and intended downstream sharing."}),
        )
    }

    async fn disconnect(&mut self) -> Result<()> {
        self.credentials.state = ConnectionState::Disconnected;
        self.credentials.health_user_id = None;
        self.credentials.verified_at = None;
        self.credentials.authorized_at = None;
        // Persist disabled state before network access. A failed revoke can be
        // retried by disconnect, but status/probe can no longer refresh/read.
        self.store.save(&self.credentials)?;
        if let Some(token) = self.credentials.token.as_ref() {
            let revoke = token
                .refresh_token
                .as_deref()
                .unwrap_or(&token.access_token);
            self.http
                .post_form(&self.http.revoke_url, &[("token", revoke)])
                .await
                .context(
                    "local access disabled; remote revocation pending, retry google disconnect",
                )?;
        }
        self.credentials.token = None;
        self.store.save(&self.credentials)?;
        Ok(())
    }
}

fn status(credentials: Option<&Credentials>) -> Value {
    match credentials {
        None => {
            json!({"configured":false,"connection_state":"not_configured","activity_scope_granted":false,
                "sleep_scope_granted":false,"health_metrics_scope_granted":false})
        }
        Some(c) => {
            let has_scope = |scope: &str| {
                !matches!(
                    c.state,
                    ConnectionState::NeedsAuthorization | ConnectionState::Disconnected
                ) && c
                    .token
                    .as_ref()
                    .is_some_and(|t| t.scopes.iter().any(|s| s == scope))
            };
            let refresh_token_age_days = c
                .token
                .as_ref()
                .filter(|t| t.refresh_token.is_some())
                .and(c.authorized_at)
                .map(|at| (Utc::now().timestamp() - at).max(0) / 86_400);
            let reauth_recommended = refresh_token_age_days.is_some_and(|days| days >= 6);
            json!({"configured":true,"connection_state":c.state,"identity_last_verified_at":c.verified_at,
            "status_is_cached":true,"activity_scope_granted":has_scope(ACTIVITY_SCOPE),
            "sleep_scope_granted":has_scope(SLEEP_SCOPE),
            "health_metrics_scope_granted":has_scope(METRICS_SCOPE),
            "access_token_expired":c.token.as_ref().map(|t| t.expires_at <= Utc::now().timestamp()),
            "refresh_token_present":c.token.as_ref().is_some_and(|t| t.refresh_token.is_some()),
            "refresh_token_age_days":refresh_token_age_days,
            "reauth_recommended":reauth_recommended,
            "remote_revocation_pending":c.state == ConnectionState::Disconnected && c.token.is_some()})
        }
    }
}

#[derive(Clone)]
struct CallbackState {
    expected: CsrfToken,
    host: String,
    sender: Arc<Mutex<Option<oneshot::Sender<CallbackResult>>>>,
}

type CallbackResult = std::result::Result<String, &'static str>;

async fn callback(
    State(state): State<CallbackState>,
    headers: HeaderMap,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    let result = validate_callback(&state, &headers, &params);
    let (code, message) = match result {
        Ok(result) => {
            let mut sender = state.sender.lock().unwrap_or_else(|p| p.into_inner());
            match sender.take() {
                Some(sender) => {
                    let denied = result.is_err();
                    let _ = sender.send(result);
                    if denied {
                        (
                            StatusCode::BAD_REQUEST,
                            "Authorization declined. Return to the terminal.",
                        )
                    } else {
                        (StatusCode::OK, "Authorization received. You can close this tab and return to the terminal.")
                    }
                }
                None => (
                    StatusCode::CONFLICT,
                    "This authorization callback was already used.",
                ),
            }
        }
        Err(_) => (StatusCode::BAD_REQUEST, "Invalid authorization callback."),
    };
    (
        code,
        [
            ("cache-control", "no-store"),
            ("referrer-policy", "no-referrer"),
            ("x-content-type-options", "nosniff"),
        ],
        message,
    )
        .into_response()
}

fn validate_callback(
    state: &CallbackState,
    headers: &HeaderMap,
    params: &[(String, String)],
) -> Result<std::result::Result<String, &'static str>> {
    if headers.get("host").and_then(|v| v.to_str().ok()) != Some(state.host.as_str()) {
        bail!("invalid callback host");
    }
    let get_one = |key: &str| -> Result<Option<&str>> {
        let mut values = params
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.as_str());
        let value = values.next();
        if values.next().is_some() {
            bail!("duplicate callback parameter");
        }
        Ok(value)
    };
    let received = get_one("state")?.context("missing callback state")?;
    if CsrfToken::new(received.into()) != state.expected {
        bail!("callback state mismatch");
    }
    if get_one("error")?.is_some() {
        if get_one("code")?.is_some() {
            bail!("ambiguous callback");
        }
        return Ok(Err("Google authorization was declined; no token saved"));
    }
    let code = get_one("code")?
        .filter(|s| !s.is_empty() && s.len() <= 4096)
        .context("missing callback code")?;
    Ok(Ok(code.to_owned()))
}

async fn wait_callback(
    listener: tokio::net::TcpListener,
    state: CallbackState,
    receiver: oneshot::Receiver<CallbackResult>,
    timeout: Duration,
) -> Result<String> {
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let app = Router::new().route("/", get(callback)).with_state(state);
    let mut server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
    });
    let received = tokio::select! {
        result = tokio::time::timeout(timeout, receiver) => match result {
            Ok(Ok(Ok(code))) => Ok(code),
            Ok(Ok(Err(error))) => Err(anyhow::anyhow!(error)),
            Ok(Err(_)) => Err(anyhow::anyhow!("authorization callback closed; no token saved")),
            Err(_) => Err(anyhow::anyhow!("authorization timed out; no token saved")),
        },
        _ = &mut server => Err(anyhow::anyhow!("authorization callback server stopped; no token saved")),
    };
    let _ = shutdown_tx.send(());
    if !server.is_finished()
        && tokio::time::timeout(Duration::from_secs(2), &mut server)
            .await
            .is_err()
    {
        server.abort();
    }
    received
}

async fn authorize(
    store: CredentialStore,
    client_path: &Path,
    no_browser: bool,
    timeout_secs: u64,
    reconsent: bool,
) -> Result<GoogleSession> {
    let mut bytes = Vec::new();
    File::open(client_path)
        .context("cannot read Desktop OAuth client JSON")?
        .take(MAX_CREDENTIAL_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CREDENTIAL_BYTES {
        bail!("client JSON is too large");
    }
    let downloaded: DownloadedClient = serde_json::from_slice(&bytes).map_err(|_| {
        anyhow::anyhow!("expected a Google Desktop client JSON with an installed object")
    })?;
    if downloaded.installed.client_id.is_empty() {
        bail!("client JSON has no client_id");
    }
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let host = listener.local_addr()?.to_string();
    let redirect = format!("http://{host}/");
    let (url, expected, verifier) =
        authorization_url(&downloaded.installed.client_id, &redirect, reconsent)?;
    eprintln!("This grants read access to activity, sleep and health metrics. Tokens and a private probe report are stored locally outside the repository; the local health-mcp server reads data on demand and stores none.");
    if no_browser {
        eprintln!("Open this one-time authorization link in your system browser:\n{url}");
    } else {
        #[cfg(target_os = "macos")]
        let opener = "/usr/bin/open";
        #[cfg(not(target_os = "macos"))]
        let opener = "xdg-open";
        let opened = tokio::process::Command::new(opener)
            .arg(&url)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .context("cannot open system browser; retry with --no-browser")?;
        if !opened.success() {
            bail!("cannot open system browser; retry with --no-browser");
        }
        eprintln!("Complete consent in your system browser. Waiting up to {timeout_secs} seconds.");
    }
    let (sender, receiver) = oneshot::channel();
    let state = CallbackState {
        expected,
        host,
        sender: Arc::new(Mutex::new(Some(sender))),
    };
    let code = wait_callback(listener, state, receiver, Duration::from_secs(timeout_secs)).await?;
    finish_authorization(
        store,
        Arc::new(GoogleHttp::new()?),
        downloaded.installed,
        &code,
        &redirect,
        &verifier,
    )
    .await
}

fn authorization_url(
    client_id: &str,
    redirect: &str,
    reconsent: bool,
) -> Result<(String, CsrfToken, PkceCodeVerifier)> {
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let client = BasicClient::new(ClientId::new(client_id.to_owned()))
        .set_auth_uri(AuthUrl::new(AUTH_URL.into())?)
        .set_redirect_uri(RedirectUrl::new(redirect.to_owned())?);
    let mut request = client
        .authorize_url(CsrfToken::new_random)
        .add_scopes(SCOPES.iter().map(|s| Scope::new((*s).into())))
        .add_extra_param("access_type", "offline")
        .set_pkce_challenge(challenge);
    if reconsent {
        request = request.add_extra_param("prompt", "consent");
    }
    let (url, expected) = request.url();
    Ok((url.to_string(), expected, verifier))
}

async fn finish_authorization(
    store: CredentialStore,
    http: Arc<GoogleHttp>,
    client: ClientConfig,
    code: &str,
    redirect: &str,
    verifier: &PkceCodeVerifier,
) -> Result<GoogleSession> {
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("client_id", client.client_id.as_str()),
        ("code", code),
        ("redirect_uri", redirect),
        ("code_verifier", verifier.secret()),
    ];
    if let Some(secret) = client.client_secret.as_deref() {
        form.push(("client_secret", secret));
    }
    let bytes = http.post_form(&http.token_url, &form).await?;
    let token = GoogleHttp::decode::<TokenResponse>(&bytes)?.into_stored(None)?;
    let authorized_at = token.refresh_token.as_ref().map(|_| Utc::now().timestamp());
    let credentials = Credentials {
        client,
        token: Some(token),
        state: ConnectionState::Unverified,
        health_user_id: None,
        verified_at: None,
        authorized_at,
    };
    store.save(&credentials)?;
    let mut session = GoogleSession {
        store,
        http,
        credentials,
    };
    session.verify_identity().await?;
    session.require_scope(ACTIVITY_SCOPE)?;
    Ok(session)
}

pub(crate) fn google_config_directory() -> Result<PathBuf> {
    match std::env::var_os("GOOGLE_HEALTH_CONFIG_DIR") {
        Some(directory) => Ok(PathBuf::from(directory)),
        None => Ok(std::env::var_os("HOME")
            .map(PathBuf::from)
            .context("HOME is not set; set GOOGLE_HEALTH_CONFIG_DIR")?
            .join(".health-mcp/google-health")),
    }
}

fn load_session(store: CredentialStore) -> Result<GoogleSession> {
    let credentials = store
        .load()?
        .context("Google is not configured; run google auth --client <Desktop JSON path>")?;
    Ok(GoogleSession {
        store,
        http: Arc::new(GoogleHttp::new()?),
        credentials,
    })
}

pub(crate) async fn run(command: GoogleCommand) -> Result<()> {
    let store = CredentialStore::open(google_config_directory()?)?;
    let output = match command {
        GoogleCommand::Auth {
            client,
            no_browser,
            timeout_secs,
            reconsent,
        } => {
            let session = authorize(store, &client, no_browser, timeout_secs, reconsent).await?;
            status(Some(&session.credentials))
        }
        GoogleCommand::Status { online: false } => status(store.load()?.as_ref()),
        GoogleCommand::Status { online: true } => {
            let mut session = load_session(store)?;
            session.verify_identity().await?;
            let mut output = status(Some(&session.credentials));
            output["status_is_cached"] = json!(false);
            output
        }
        GoogleCommand::Probe {
            source_family,
            compare_sources,
        } => {
            let mut session = load_session(store)?;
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
            load_session(store)?.disconnect().await?;
            json!({"connection_state":"disconnected","remote_revocation_pending":false,"health_cache_deleted":false})
        }
    };
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

/// Most days one `daily` call may read; chunked by each metric's rollup limit.
const MAX_DAILY_DAYS: i64 = 92;
const MAX_CONCURRENT_REQUESTS: usize = 4;

/// Shared HTTP pool + narrow credential lock for MCP tool calls.
#[derive(Clone)]
pub(crate) struct GoogleClient {
    config_dir: PathBuf,
    http: Arc<GoogleHttp>,
    lock: Arc<tokio::sync::Mutex<()>>,
}

impl GoogleClient {
    pub(crate) fn new() -> Result<Self> {
        Ok(Self {
            config_dir: google_config_directory()?,
            http: Arc::new(GoogleHttp::new()?),
            lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_http(config_dir: PathBuf, http: Arc<GoogleHttp>) -> Self {
        Self {
            config_dir,
            http,
            lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_with_credentials(
        config_dir: PathBuf,
        base: &str,
        authorized_at: Option<i64>,
    ) -> Result<Self> {
        let store = CredentialStore::open(config_dir.clone())?;
        store.save(&Credentials {
            client: ClientConfig {
                client_id: "synthetic-client".into(),
                client_secret: None,
            },
            token: Some(StoredToken {
                access_token: "ACCESS_SECRET_MARKER".into(),
                refresh_token: Some("REFRESH_SECRET_MARKER".into()),
                expires_at: Utc::now().timestamp() + 3600,
                scopes: SCOPES.iter().map(|s| (*s).to_owned()).collect(),
            }),
            state: ConnectionState::Connected,
            health_user_id: Some("PRIVATE_ID_MARKER".into()),
            verified_at: Some(123),
            authorized_at,
        })?;
        Ok(Self::with_http(
            config_dir,
            Arc::new(GoogleHttp::mock(base)?),
        ))
    }

    fn open_session(&self) -> Result<GoogleSession> {
        let store = CredentialStore::open(self.config_dir.clone())?;
        let credentials = store
            .load()?
            .context("Google is not configured; run google auth --client <Desktop JSON path>")?;
        Ok(GoogleSession {
            store,
            http: Arc::clone(&self.http),
            credentials,
        })
    }

    async fn access_token_for(&self, scope: &str) -> Result<String> {
        let _guard = self.lock.lock().await;
        let mut session = self.open_session()?;
        session.ensure_token().await?;
        session.require_scope(scope)?;
        Ok(session.access_token()?.to_owned())
    }

    async fn refresh_if_stale(&self, failed_token: &str, scope: &str) -> Result<String> {
        let _guard = self.lock.lock().await;
        let mut session = self.open_session()?;
        if matches!(
            session.credentials.state,
            ConnectionState::Disconnected | ConnectionState::NeedsAuthorization
        ) {
            bail!("Google access is disabled; reconnect using google auth");
        }
        let needs_refresh = match session.credentials.token.as_ref() {
            Some(token) => {
                token.access_token == failed_token
                    || token.expires_at <= Utc::now().timestamp() + 30
            }
            None => bail!("no Google token; run google auth"),
        };
        if needs_refresh {
            session.refresh().await?;
        }
        session.require_scope(scope)?;
        Ok(session.access_token()?.to_owned())
    }

    async fn mark_needs_authorization(&self, failed_token: &str) -> Result<()> {
        let _guard = self.lock.lock().await;
        let mut session = self.open_session()?;
        if session
            .credentials
            .token
            .as_ref()
            .is_some_and(|t| t.access_token == failed_token)
        {
            session.credentials.state = ConnectionState::NeedsAuthorization;
            session.credentials.verified_at = None;
            session.store.save(&session.credentials)?;
        }
        Ok(())
    }

    async fn read(&self, query: &HealthQuery<'_>) -> Result<Vec<u8>> {
        let token = self.access_token_for(query.scope()).await?;
        self.read_with(&token, query).await
    }

    /// Reads with a token the caller already holds, so fan-out tasks do not
    /// each reopen the credential store (its OS lock is non-blocking).
    async fn read_with(&self, token: &str, query: &HealthQuery<'_>) -> Result<Vec<u8>> {
        let mut result = self.http.read_data(token, query).await;
        if matches!(result, Err(ApiError::Unauthorized)) {
            let refreshed = self.refresh_if_stale(token, query.scope()).await?;
            result = self.http.read_data(&refreshed, query).await;
            if matches!(result, Err(ApiError::Unauthorized)) {
                self.mark_needs_authorization(&refreshed).await?;
            }
        }
        Ok(result?)
    }

    /// Sanitized cached state for the MCP `status` tool; no network access.
    pub(crate) async fn cached_status(&self) -> Result<Value> {
        let _guard = self.lock.lock().await;
        let store = CredentialStore::open(self.config_dir.clone())?;
        Ok(status(store.load()?.as_ref()))
    }

    /// Daily steps for an inclusive date range, read live from Google Health.
    /// Days without an observation stay `null` (never 0); `complete` is false for today.
    pub(crate) async fn daily_steps(&self, start: NaiveDate, last: NaiveDate) -> Result<Value> {
        let end = date_range_end(start, last)?;
        let today = Local::now().date_naive();
        let mut days = Vec::new();
        let mut cursor = start;
        while cursor < end {
            let window_end =
                (cursor + chrono::Duration::days(DailyMetric::Steps.max_window_days())).min(end);
            let bytes = self
                .read(&HealthQuery::Daily(
                    DailyMetric::Steps,
                    cursor,
                    window_end,
                    SourceFamily::AllSources,
                ))
                .await?;
            for day in google_health::parse_steps(&bytes, cursor, window_end)
                .map_err(|_| ApiError::InvalidResponse)?
            {
                days.push(json!({"date":day.date,"steps":day.steps,"presence":day.presence,"complete":day.date < today}));
            }
            cursor = window_end;
        }
        Ok(
            json!({"source":"google-health","source_family":SourceFamily::AllSources.name(),"days":days}),
        )
    }

    /// Daily reconciled aggregates; active kcal and total kcal are separate values.
    pub(crate) async fn daily_activity(&self, start: NaiveDate, last: NaiveDate) -> Result<Value> {
        let end = date_range_end(start, last)?;
        let token = self.access_token_for(ACTIVITY_SCOPE).await?;
        tokio::time::timeout(
            Duration::from_secs(180),
            self.daily_activity_windows(start, end, token.into()),
        )
        .await
        .context("Google daily activity query timed out")?
    }

    async fn daily_activity_windows(
        &self,
        start: NaiveDate,
        end: NaiveDate,
        token: Arc<str>,
    ) -> Result<Value> {
        let today = Local::now().date_naive();
        let mut days: Vec<Value> = (0..(end - start).num_days())
            .map(|offset| {
                let date = start + chrono::Duration::days(offset);
                json!({"date":date,"distance_meters":null,"active_calories_kcal":null,"total_calories_kcal":null,"complete":date < today})
            })
            .collect();
        let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_REQUESTS));
        let mut set = tokio::task::JoinSet::new();
        for (metric, field) in [
            (DailyMetric::Distance, "distance_meters"),
            (DailyMetric::ActiveCalories, "active_calories_kcal"),
            (DailyMetric::TotalCalories, "total_calories_kcal"),
        ] {
            let mut cursor = start;
            while cursor < end {
                let window_end =
                    (cursor + chrono::Duration::days(metric.max_window_days())).min(end);
                let client = self.clone();
                let permit = semaphore.clone();
                let token = token.clone();
                set.spawn(async move {
                    let _permit = permit.acquire_owned().await.context("semaphore closed")?;
                    let query =
                        HealthQuery::Daily(metric, cursor, window_end, SourceFamily::AllSources);
                    let bytes = client.read_with(&token, &query).await?;
                    let values = google_health::parse_activity(&bytes, metric, cursor, window_end)?;
                    Ok::<_, anyhow::Error>((field, cursor, values))
                });
                cursor = window_end;
            }
        }
        while let Some(joined) = set.join_next().await {
            let (field, cursor, values) = joined.context("daily activity task failed")??;
            let offset = (cursor - start).num_days() as usize;
            for (index, value) in values.into_iter().enumerate() {
                days[offset + index][field] = json!(value);
            }
        }
        Ok(json!({"source":"google-health","source_family":"all-sources","days":days}))
    }

    /// Daily heart rate rollups (avg/min/max bpm) chunked in 14-day windows.
    pub(crate) async fn daily_heart_rate(
        &self,
        start: NaiveDate,
        last: NaiveDate,
    ) -> Result<Value> {
        let end = date_range_end(start, last)?;
        let token = self.access_token_for(METRICS_SCOPE).await?;
        tokio::time::timeout(
            Duration::from_secs(180),
            self.daily_heart_rate_windows(start, end, token.into()),
        )
        .await
        .context("Google daily heart rate query timed out")?
    }

    async fn daily_heart_rate_windows(
        &self,
        start: NaiveDate,
        end: NaiveDate,
        token: Arc<str>,
    ) -> Result<Value> {
        let today = Local::now().date_naive();
        let mut days = vec![Value::Null; (end - start).num_days() as usize];
        let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_REQUESTS));
        let mut set = tokio::task::JoinSet::new();
        let mut cursor = start;
        while cursor < end {
            let window_end = (cursor
                + chrono::Duration::days(DailyMetric::HeartRate.max_window_days()))
            .min(end);
            let client = self.clone();
            let permit = semaphore.clone();
            let token = token.clone();
            set.spawn(async move {
                let _permit = permit.acquire_owned().await.context("semaphore closed")?;
                let query = HealthQuery::Daily(
                    DailyMetric::HeartRate,
                    cursor,
                    window_end,
                    SourceFamily::AllSources,
                );
                let bytes = client.read_with(&token, &query).await?;
                let rows = google_health::parse_daily_heart_rate(&bytes, cursor, window_end)?;
                Ok::<_, anyhow::Error>((cursor, rows))
            });
            cursor = window_end;
        }
        while let Some(joined) = set.join_next().await {
            let (cursor, rows) = joined.context("daily heart rate task failed")??;
            let offset = (cursor - start).num_days() as usize;
            for (index, row) in rows.into_iter().enumerate() {
                days[offset + index] = json!({
                    "date": row.date,
                    "avg_bpm": row.avg_bpm,
                    "min_bpm": row.min_bpm,
                    "max_bpm": row.max_bpm,
                    "complete": row.date < today,
                });
            }
        }
        Ok(json!({"source":"google-health","source_family":"all-sources","days":days}))
    }

    pub(crate) async fn records(
        &self,
        kind: RecordKind,
        filter: &str,
        page_token: Option<&str>,
        reconciled: bool,
    ) -> Result<Value> {
        if page_token.is_some_and(|t| t.is_empty() || t.len() > 4096) {
            bail!("page_token must contain 1 to 4096 bytes");
        }
        let bytes = self
            .read(&HealthQuery::Records {
                kind,
                filter,
                page_token,
                reconciled,
            })
            .await?;
        let result = google_health::parse_records(&bytes, kind)?;
        if page_token.is_some() && result["next_page_token"].as_str() == page_token {
            bail!(ApiError::InvalidResponse);
        }
        Ok(result)
    }
}

pub(crate) fn date_range_end(start: NaiveDate, last: NaiveDate) -> Result<NaiveDate> {
    let today = Local::now().date_naive();
    if last < start || last > today {
        bail!("end_date must be between start_date and today ({today})");
    }
    if (last - start).num_days() >= MAX_DAILY_DAYS {
        bail!("at most {MAX_DAILY_DAYS} days per call");
    }
    last.succ_opt().context("end_date overflows")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::to_bytes, extract::Request, routing::any, Json};
    use std::{
        collections::VecDeque,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct Temporary(PathBuf);
    impl Temporary {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!(
                "google-health-test-{}-{}",
                std::process::id(),
                NEXT_ID.fetch_add(1, Ordering::Relaxed)
            )))
        }
        fn store(&self) -> Result<CredentialStore> {
            CredentialStore::open(self.0.clone())
        }
    }
    impl Drop for Temporary {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Clone)]
    struct Replies {
        calls: Arc<Mutex<Vec<(String, String, String)>>>,
    }
    struct Mock {
        base: String,
        task: tokio::task::JoinHandle<()>,
        replies: Replies,
    }
    impl Drop for Mock {
        fn drop(&mut self) {
            self.task.abort();
        }
    }
    impl Mock {
        async fn start(responses: Vec<(StatusCode, Value)>) -> Self {
            let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
            Self::start_with(move |_, _, _| {
                queue
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or((StatusCode::INTERNAL_SERVER_ERROR, json!({})))
            })
            .await
        }

        async fn start_with<F>(handler: F) -> Self
        where
            F: Fn(&str, &str, &str) -> (StatusCode, Value) + Send + Sync + 'static,
        {
            let handler = Arc::new(handler);
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let calls = Arc::new(Mutex::new(Vec::new()));
            let replies = Replies {
                calls: calls.clone(),
            };
            let app = Router::new().fallback(any(move |request: Request| {
                let handler = handler.clone();
                let calls = calls.clone();
                async move {
                    let (parts, body) = request.into_parts();
                    let body = to_bytes(body, 1024 * 1024).await.unwrap();
                    let uri = parts.uri.to_string();
                    let auth = parts
                        .headers
                        .get("authorization")
                        .and_then(|h| h.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    let body = String::from_utf8(body.to_vec()).unwrap();
                    calls
                        .lock()
                        .unwrap()
                        .push((uri.clone(), auth.clone(), body.clone()));
                    let response = handler(&uri, &auth, &body);
                    (response.0, Json(response.1))
                }
            }));
            let task = tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            Self {
                base,
                task,
                replies,
            }
        }
    }

    fn credentials(expired: bool) -> Credentials {
        Credentials {
            client: ClientConfig {
                client_id: "synthetic-client".into(),
                client_secret: Some("CLIENT_SECRET_MARKER".into()),
            },
            token: Some(StoredToken {
                access_token: "ACCESS_SECRET_MARKER".into(),
                refresh_token: Some("REFRESH_SECRET_MARKER".into()),
                expires_at: Utc::now().timestamp() + if expired { -1 } else { 3600 },
                scopes: vec![ACTIVITY_SCOPE.into()],
            }),
            state: ConnectionState::Connected,
            health_user_id: Some("PRIVATE_ID_MARKER".into()),
            verified_at: Some(123),
            authorized_at: None,
        }
    }

    fn test_client(temp: &Temporary, creds: &Credentials, base: &str) -> Result<GoogleClient> {
        temp.store()?.save(creds)?;
        Ok(GoogleClient::with_http(
            temp.0.clone(),
            Arc::new(GoogleHttp::mock(base)?),
        ))
    }

    fn refreshed() -> Value {
        json!({"access_token":"NEW_ACCESS_MARKER","token_type":"Bearer","expires_in":3600})
    }
    fn identity() -> Value {
        json!({"healthUserId":"PRIVATE_ID_MARKER"})
    }

    const STEPS_JSON: &str = r#"{"rollupDataPoints":[
        {"civilStartTime":{"date":{"year":2026,"month":10,"day":7}},"civilEndTime":{"date":{"year":2026,"month":10,"day":8}},"steps":{"countSum":"1000"}},
        {"civilStartTime":{"date":{"year":2026,"month":10,"day":8}},"civilEndTime":{"date":{"year":2026,"month":10,"day":9}},"steps":{"countSum":"0"}}
    ]}"#;

    #[test]
    fn tokens_keep_old_refresh_and_scope_but_initial_scope_is_not_inferred() -> Result<()> {
        let c = credentials(false);
        let response: TokenResponse = GoogleHttp::decode(&serde_json::to_vec(&refreshed())?)?;
        let stored = response.into_stored(c.token.as_ref())?;
        assert_eq!(
            stored.refresh_token.as_deref(),
            Some("REFRESH_SECRET_MARKER")
        );
        assert_eq!(stored.scopes, vec![ACTIVITY_SCOPE]);
        let response: TokenResponse = GoogleHttp::decode(&serde_json::to_vec(&refreshed())?)?;
        assert!(response.into_stored(None)?.scopes.is_empty());
        let response: TokenResponse = GoogleHttp::decode(
            br#"{"access_token":"safe","token_type":"Bearer","expires_in":1,"scope":""}"#,
        )?;
        assert!(response.into_stored(c.token.as_ref())?.scopes.is_empty());
        Ok(())
    }

    #[test]
    fn public_status_does_not_contain_credentials_or_identity() {
        let value = status(Some(&credentials(true)));
        let output = value.to_string();
        for private in [
            "CLIENT_SECRET_MARKER",
            "ACCESS_SECRET_MARKER",
            "REFRESH_SECRET_MARKER",
            "PRIVATE_ID_MARKER",
        ] {
            assert!(!output.contains(private));
        }
        assert_eq!(value["access_token_expired"], true);
        assert_eq!(value["activity_scope_granted"], true);
        assert_eq!(value["sleep_scope_granted"], false);
        assert_eq!(value["health_metrics_scope_granted"], false);
        assert_eq!(status(None)["sleep_scope_granted"], false);
        assert_eq!(status(None)["health_metrics_scope_granted"], false);
    }

    #[test]
    fn credential_directory_check_allows_missing_build_checkout() -> Result<()> {
        let temporary = Temporary::new();
        let store = temporary.store()?;
        let checkout = temporary.0.join("build-checkout");
        assert!(!checkout.try_exists()?);
        ensure_outside_checkout(&store.directory, &checkout)?;
        assert!(store.load()?.is_none());
        Ok(())
    }

    #[test]
    fn credential_directory_check_rejects_checkout_and_symlinks_into_it() -> Result<()> {
        use std::os::unix::fs::symlink;

        let temporary = Temporary::new();
        let store = temporary.store()?;
        let checkout = temporary.0.join("build-checkout");
        fs::create_dir(&checkout)?;
        let checkout = checkout.canonicalize()?;
        let credentials = checkout.join("credentials");
        fs::create_dir(&credentials)?;
        ensure_outside_checkout(&store.directory, &checkout)?;
        assert!(ensure_outside_checkout(&checkout, &checkout).is_err());
        assert!(ensure_outside_checkout(&credentials, &checkout).is_err());
        let linked_checkout = temporary.0.join("linked-checkout");
        symlink(&checkout, &linked_checkout)?;
        assert!(ensure_outside_checkout(&credentials, &linked_checkout).is_err());
        Ok(())
    }

    #[test]
    fn state_files_are_private_atomic_and_exclusively_owned() -> Result<()> {
        use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
        let temporary = Temporary::new();
        let store = temporary.store()?;
        store.save(&credentials(false))?;
        assert_eq!(fs::metadata(&temporary.0)?.mode() & 0o777, 0o700);
        assert_eq!(
            fs::metadata(temporary.0.join("credentials.json"))?.mode() & 0o777,
            0o600
        );
        assert!(temporary.store().is_err());
        store.save(&credentials(true))?;
        assert!(store.load()?.unwrap().token.unwrap().expires_at < Utc::now().timestamp());
        assert!(!temporary
            .0
            .join(format!(".credentials.json.{}.tmp", std::process::id()))
            .exists());
        fs::set_permissions(
            temporary.0.join("credentials.json"),
            fs::Permissions::from_mode(0o644),
        )?;
        assert!(store.load().is_err());
        fs::remove_file(temporary.0.join("credentials.json"))?;
        symlink(
            temporary.0.join("credentials.lock"),
            temporary.0.join("credentials.json"),
        )?;
        assert!(store.load().is_err());
        Ok(())
    }

    #[test]
    fn authorization_uses_read_scopes_offline_and_pkce_s256() -> Result<()> {
        let (url, state, verifier) =
            authorization_url("synthetic-client", "http://127.0.0.1:12345/", false)?;
        let url = reqwest::Url::parse(&url)?;
        let params: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(params["scope"], SCOPES.join(" "));
        assert_eq!(params["access_type"], "offline");
        assert_eq!(params["code_challenge_method"], "S256");
        assert_eq!(params["state"], *state.secret());
        assert!(!params.contains_key("prompt"));
        assert!((43..=128).contains(&verifier.secret().len()));
        assert!(!url.as_str().contains(verifier.secret()));
        let (url, _, _) = authorization_url("synthetic-client", "http://127.0.0.1:12345/", true)?;
        assert!(url.contains("prompt=consent"));
        Ok(())
    }

    fn callback_state(
        host: String,
    ) -> (
        CallbackState,
        oneshot::Receiver<std::result::Result<String, &'static str>>,
    ) {
        let (sender, receiver) = oneshot::channel();
        (
            CallbackState {
                expected: CsrfToken::new("EXPECTED_STATE".into()),
                host,
                sender: Arc::new(Mutex::new(Some(sender))),
            },
            receiver,
        )
    }

    #[tokio::test]
    async fn callback_checks_host_state_duplicates_denial_timeout_and_single_use() -> Result<()> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let host = listener.local_addr()?.to_string();
        let (state, receiver) = callback_state(host.clone());
        let task = tokio::spawn(wait_callback(
            listener,
            state,
            receiver,
            Duration::from_secs(2),
        ));
        let http = reqwest::Client::new();
        let base = format!("http://{host}");
        for query in [
            "state=WRONG&code=SECRET",
            "state=EXPECTED_STATE&state=EXPECTED_STATE&code=SECRET",
            "state=EXPECTED_STATE&code=SECRET&error=denied",
        ] {
            let response = http.get(format!("{base}/?{query}")).send().await?;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(!response.text().await?.contains("SECRET"));
        }
        let response = http
            .get(format!("{base}/?state=EXPECTED_STATE&code=SECRET"))
            .header("host", "attacker.invalid")
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = http
            .get(format!("{base}/?state=EXPECTED_STATE&code=SECRET"))
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert!(!response.text().await?.contains("SECRET"));
        assert_eq!(task.await??, "SECRET");

        let (state, receiver) = callback_state("127.0.0.1:1".into());
        let app = Router::new().route("/", get(callback)).with_state(state);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for expected in [StatusCode::BAD_REQUEST, StatusCode::CONFLICT] {
            let response = http
                .get(format!("http://{addr}/?state=EXPECTED_STATE&error=denied"))
                .header("host", "127.0.0.1:1")
                .send()
                .await?;
            assert_eq!(response.status(), expected);
        }
        assert!(receiver.await?.is_err());
        server.abort();

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let (state, receiver) = callback_state(listener.local_addr()?.to_string());
        assert!(
            wait_callback(listener, state, receiver, Duration::from_millis(20))
                .await
                .unwrap_err()
                .to_string()
                .contains("timed out")
        );
        Ok(())
    }

    #[tokio::test]
    async fn auth_exchanges_code_and_checks_identity_before_connected() -> Result<()> {
        let temporary = Temporary::new();
        let mock = Mock::start(vec![(StatusCode::OK, json!({"access_token":"ACCESS_SECRET_MARKER","refresh_token":"REFRESH_SECRET_MARKER","token_type":"Bearer","expires_in":3600,"scope":ACTIVITY_SCOPE})), (StatusCode::OK, identity())]).await;
        let (_, _, verifier) =
            authorization_url("synthetic-client", "http://127.0.0.1:12345/", false)?;
        let session = finish_authorization(
            temporary.store()?,
            Arc::new(GoogleHttp::mock(&mock.base)?),
            credentials(false).client,
            "CODE_SECRET_MARKER",
            "http://127.0.0.1:12345/",
            &verifier,
        )
        .await?;
        let state = status(Some(&session.credentials));
        assert_eq!(state["connection_state"], "connected");
        assert_eq!(state["refresh_token_age_days"], 0);
        assert_eq!(state["reauth_recommended"], false);
        let calls = mock.replies.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "/token");
        let params: std::collections::HashMap<_, _> =
            reqwest::Url::parse(&format!("http://localhost/?{}", calls[0].2))?
                .query_pairs()
                .into_owned()
                .collect();
        assert_eq!(params["grant_type"], "authorization_code");
        assert_eq!(params["code_verifier"], *verifier.secret());
        assert_eq!(params["code"], "CODE_SECRET_MARKER");
        assert_eq!(calls[1].1, "Bearer ACCESS_SECRET_MARKER");
        Ok(())
    }

    #[tokio::test]
    async fn unlinked_account_is_not_connected_and_error_is_sanitized() -> Result<()> {
        let temporary = Temporary::new();
        let mock = Mock::start(vec![(StatusCode::BAD_REQUEST, json!({"error":{"message":"PRIVATE_SECRET_MARKER","details":[{"reason":"ACCOUNT_NOT_LINKED"}]}}))]).await;
        let mut session = GoogleSession {
            store: temporary.store()?,
            http: Arc::new(GoogleHttp::mock(&mock.base)?),
            credentials: credentials(false),
        };
        let error = session.verify_identity().await.unwrap_err().to_string();
        assert!(error.contains("ACCOUNT_NOT_LINKED"));
        assert!(!error.contains("PRIVATE_SECRET_MARKER"));
        assert_eq!(
            status(session.store.load()?.as_ref())["connection_state"],
            "account_not_linked"
        );
        assert_eq!(mock.replies.calls.lock().unwrap().len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn expired_token_refresh_is_serialized_and_invalid_grant_disables_reads() -> Result<()> {
        let temporary = Temporary::new();
        let mock = Mock::start(vec![
            (StatusCode::OK, refreshed()),
            (StatusCode::OK, identity()),
            (StatusCode::OK, identity()),
            (
                StatusCode::BAD_REQUEST,
                json!({"error":"invalid_grant","error_description":"PRIVATE_SECRET_MARKER"}),
            ),
        ])
        .await;
        let mut session = GoogleSession {
            store: temporary.store()?,
            http: Arc::new(GoogleHttp::mock(&mock.base)?),
            credentials: credentials(true),
        };
        session.verify_identity().await?;
        session.verify_identity().await?;
        assert_eq!(
            mock.replies
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.0 == "/token")
                .count(),
            1
        );
        let error = session.refresh().await.unwrap_err().to_string();
        assert!(error.contains("INVALID_GRANT"));
        assert!(!error.contains("PRIVATE_SECRET_MARKER"));
        assert!(session.verify_identity().await.is_err());
        assert_eq!(mock.replies.calls.lock().unwrap().len(), 4);
        assert_eq!(
            status(session.store.load()?.as_ref())["connection_state"],
            "needs_authorization"
        );
        Ok(())
    }

    #[tokio::test]
    async fn server_401_refreshes_once_and_partial_scope_blocks_only_activity() -> Result<()> {
        let temporary = Temporary::new();
        let mock = Mock::start(vec![
            (StatusCode::UNAUTHORIZED, json!({})),
            (StatusCode::OK, refreshed()),
            (StatusCode::OK, identity()),
            (StatusCode::OK, identity()),
        ])
        .await;
        let mut session = GoogleSession {
            store: temporary.store()?,
            http: Arc::new(GoogleHttp::mock(&mock.base)?),
            credentials: credentials(false),
        };
        session.verify_identity().await?;
        assert_eq!(mock.replies.calls.lock().unwrap().len(), 3);
        session.credentials.token.as_mut().unwrap().scopes =
            vec!["https://www.googleapis.com/auth/googlehealth.sleep.readonly".into()];
        assert!(session
            .probe(SourceFamily::AllSources, false)
            .await
            .unwrap_err()
            .to_string()
            .contains(ACTIVITY_SCOPE));
        assert_eq!(mock.replies.calls.lock().unwrap().len(), 4);
        assert!(!temporary.0.join("probe.json").exists());
        Ok(())
    }

    #[tokio::test]
    async fn private_probe_is_separate_from_sanitized_output() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let temporary = Temporary::new();
        let end = Local::now().date_naive();
        let start = end - chrono::Duration::days(7);
        let civil = |date: chrono::NaiveDate| {
            use chrono::Datelike;
            json!({"date":{"year":date.year(),"month":date.month(),"day":date.day()}})
        };
        let data = json!({"rollupDataPoints":[{"civilStartTime":civil(start),"civilEndTime":civil(start.succ_opt().unwrap()),"steps":{"countSum":"54321"}}]});
        let mut responses = vec![
            (StatusCode::OK, identity()),
            (StatusCode::OK, data),
            (StatusCode::OK, json!({"dataPoints":[{"sleep":{}}]})),
            (StatusCode::FORBIDDEN, json!({})),
        ];
        responses.resize_with(PROBE_TYPES.len() + 2, || (StatusCode::OK, json!({})));
        let mock = Mock::start(responses).await;
        let mut session = GoogleSession {
            store: temporary.store()?,
            http: Arc::new(GoogleHttp::mock(&mock.base)?),
            credentials: credentials(false),
        };
        let output = session.probe(SourceFamily::AllSources, false).await?;
        assert_eq!(output["data_available"], true);
        assert_eq!(output["other_types"][0]["recent_points"], 1);
        assert_eq!(
            output["other_types"][1]["error"],
            ApiError::PermissionDenied.to_string()
        );
        assert_eq!(output["other_types"][2]["recent_points"], 0);
        assert_eq!(output["families"][0]["observed_days"], 1);
        assert_eq!(output["p0_complete"], false);
        assert!(!output.to_string().contains("54321"));
        assert!(!output.to_string().contains("PRIVATE_ID_MARKER"));
        let report: Value = serde_json::from_slice(&fs::read(temporary.0.join("probe.json"))?)?;
        assert_eq!(report["families"][0]["days"][0]["steps"], 54321);
        assert_eq!(
            fs::metadata(temporary.0.join("probe.json"))?.mode() & 0o777,
            0o600
        );
        assert!(!temporary.0.join("health.db").exists());
        Ok(())
    }

    #[tokio::test]
    async fn failed_disconnect_stops_access_and_can_retry_remote_revoke() -> Result<()> {
        let temporary = Temporary::new();
        let mock = Mock::start(vec![
            (
                StatusCode::BAD_GATEWAY,
                json!({"message":"PRIVATE_SECRET_MARKER"}),
            ),
            (StatusCode::OK, json!({})),
        ])
        .await;
        let mut session = GoogleSession {
            store: temporary.store()?,
            http: Arc::new(GoogleHttp::mock(&mock.base)?),
            credentials: credentials(false),
        };
        assert!(session.disconnect().await.is_err());
        assert_eq!(
            status(session.store.load()?.as_ref())["remote_revocation_pending"],
            true
        );
        assert!(session.verify_identity().await.is_err());
        assert_eq!(mock.replies.calls.lock().unwrap().len(), 1);
        session.disconnect().await?;
        assert!(session.store.load()?.unwrap().token.is_none());
        assert_eq!(mock.replies.calls.lock().unwrap().len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn read_retry_is_bounded_and_permission_errors_are_not_retried() -> Result<()> {
        let mock = Mock::start(vec![
            (StatusCode::TOO_MANY_REQUESTS, json!({})),
            (StatusCode::OK, identity()),
            (
                StatusCode::FORBIDDEN,
                json!({"error":{"message":"PRIVATE_SECRET_MARKER"}}),
            ),
        ])
        .await;
        let http = GoogleHttp::mock(&mock.base)?;
        assert_eq!(
            http.identity("synthetic-access").await?,
            "PRIVATE_ID_MARKER"
        );
        assert_eq!(mock.replies.calls.lock().unwrap().len(), 2);
        assert_eq!(
            http.identity("synthetic-access").await,
            Err(ApiError::PermissionDenied)
        );
        assert_eq!(mock.replies.calls.lock().unwrap().len(), 3);
        Ok(())
    }

    #[tokio::test]
    async fn repeated_401_requires_reauthorization_without_further_requests() -> Result<()> {
        let temporary = Temporary::new();
        let mock = Mock::start(vec![
            (StatusCode::UNAUTHORIZED, json!({})),
            (StatusCode::OK, refreshed()),
            (StatusCode::UNAUTHORIZED, json!({})),
        ])
        .await;
        let mut session = GoogleSession {
            store: temporary.store()?,
            http: Arc::new(GoogleHttp::mock(&mock.base)?),
            credentials: credentials(false),
        };
        assert!(session.verify_identity().await.is_err());
        assert!(session.verify_identity().await.is_err());
        assert_eq!(
            status(session.store.load()?.as_ref())["connection_state"],
            "needs_authorization"
        );
        assert_eq!(
            status(session.store.load()?.as_ref())["activity_scope_granted"],
            false
        );
        assert_eq!(mock.replies.calls.lock().unwrap().len(), 3);
        Ok(())
    }

    #[tokio::test]
    async fn oversized_body_is_rejected_without_echoing_or_retry() -> Result<()> {
        let mock = Mock::start(vec![(
            StatusCode::OK,
            json!({"healthUserId":"x".repeat(1024*1024)}),
        )])
        .await;
        assert_eq!(
            GoogleHttp::mock(&mock.base)?
                .identity("synthetic-access")
                .await,
            Err(ApiError::InvalidResponse)
        );
        assert_eq!(mock.replies.calls.lock().unwrap().len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn empty_probe_stays_unknown_and_does_not_pass_p0() -> Result<()> {
        let temporary = Temporary::new();
        let mut responses = vec![(StatusCode::OK, identity()), (StatusCode::OK, json!({}))];
        responses.resize_with(PROBE_TYPES.len() + 2, || (StatusCode::OK, json!({})));
        let mock = Mock::start(responses).await;
        let mut session = GoogleSession {
            store: temporary.store()?,
            http: Arc::new(GoogleHttp::mock(&mock.base)?),
            credentials: credentials(false),
        };
        let output = session.probe(SourceFamily::AllSources, false).await?;
        assert_eq!(output["data_available"], false);
        assert_eq!(output["families"][0]["unknown_days"], 7);
        assert_eq!(output["families"][0]["true_zero_days"], 0);
        assert_eq!(output["p0_complete"], false);
        Ok(())
    }

    #[tokio::test]
    async fn daily_splits_into_90_day_windows_and_keeps_unknown_null() -> Result<()> {
        let temporary = Temporary::new();
        let mock = Mock::start(vec![
            (StatusCode::OK, serde_json::from_str(STEPS_JSON)?),
            (StatusCode::OK, json!({})),
        ])
        .await;
        let client = test_client(&temporary, &credentials(false), &mock.base)?;
        // Two windows: [07-16, 10-14) carries STEPS_JSON, [10-14, 10-15) is empty.
        let start = NaiveDate::from_ymd_opt(2026, 7, 16).unwrap();
        let last = NaiveDate::from_ymd_opt(2026, 10, 14).unwrap();
        let output = client.daily_steps(start, last).await?;
        let days = output["days"].as_array().unwrap();
        assert_eq!(days.len(), 91);
        assert_eq!(days[83]["steps"], 1000);
        assert_eq!(days[84]["presence"], "true_zero");
        assert_eq!(days[90]["steps"], Value::Null);
        assert_eq!(mock.replies.calls.lock().unwrap().len(), 2);
        assert!(!output.to_string().contains("PRIVATE_ID_MARKER"));
        assert!(client.daily_steps(last, start).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn daily_activity_keeps_units_missing_days_and_calories_separate() -> Result<()> {
        let start = NaiveDate::from_ymd_opt(2026, 10, 9).unwrap();
        let civil = |date: NaiveDate| {
            use chrono::Datelike;
            json!({"date":{"year":date.year(),"month":date.month(),"day":date.day()}})
        };
        let response = |field: &str, value: Value| {
            json!({"rollupDataPoints":[{
                "civilStartTime":civil(start),"civilEndTime":civil(start.succ_opt().unwrap()),field:value
            }]})
        };
        let dist = response("distance", json!({"millimetersSum":"1500500"}));
        let active = response("activeEnergyBurned", json!({"kcalSum":75.5}));
        let total = response("totalCalories", json!({"kcalSum":1500.0}));
        let temporary = Temporary::new();
        let mock = Mock::start_with(move |uri, _, _| {
            if uri.contains("/distance/") {
                (StatusCode::OK, dist.clone())
            } else if uri.contains("/active-energy-burned/") {
                (StatusCode::OK, active.clone())
            } else if uri.contains("/total-calories/") {
                (StatusCode::OK, total.clone())
            } else {
                (StatusCode::NOT_FOUND, json!({}))
            }
        })
        .await;
        let client = test_client(&temporary, &credentials(false), &mock.base)?;
        let result = client
            .daily_activity(start, start.succ_opt().unwrap())
            .await?;
        assert_eq!(result["days"][0]["distance_meters"], 1500.5);
        assert_eq!(result["days"][0]["active_calories_kcal"], 75.5);
        assert_eq!(result["days"][0]["total_calories_kcal"], 1500.0);
        assert!(result["days"][1]["distance_meters"].is_null());
        assert!(result["days"][1]["total_calories_kcal"].is_null());
        assert!(!result.to_string().contains("PRIVATE_ID"));
        {
            let calls = mock.replies.calls.lock().unwrap();
            assert_eq!(calls.len(), 3);
            assert!(calls
                .iter()
                .any(|c| c.0.contains("/distance/dataPoints:dailyRollUp")));
            assert!(calls
                .iter()
                .any(|c| c.0.contains("/active-energy-burned/dataPoints:dailyRollUp")));
            assert!(calls
                .iter()
                .any(|c| c.0.contains("/total-calories/dataPoints:dailyRollUp")));
            for call in calls.iter() {
                let body: Value = serde_json::from_str(&call.2)?;
                assert_eq!(body["windowSizeDays"], 1);
                assert_eq!(
                    body["dataSourceFamily"],
                    "users/me/dataSourceFamilies/all-sources"
                );
            }
        }
        // 20-day range: 1 call each for distance/active-energy-burned (90d cap), 2 for total-calories (14d cap).
        let window_mock = Mock::start(vec![(StatusCode::OK, json!({})); 4]).await;
        let client = GoogleClient::with_http(
            temporary.0.clone(),
            Arc::new(GoogleHttp::mock(&window_mock.base)?),
        );
        let twenty = client
            .daily_activity(start, start + chrono::Duration::days(19))
            .await?;
        assert_eq!(twenty["days"].as_array().unwrap().len(), 20);
        assert_eq!(window_mock.replies.calls.lock().unwrap().len(), 4);

        // 92-day range: 2 distance + 2 active-energy-burned + 7 total-calories = 11 concurrent windows.
        let full_mock = Mock::start(vec![(StatusCode::OK, json!({})); 11]).await;
        let client = GoogleClient::with_http(
            temporary.0.clone(),
            Arc::new(GoogleHttp::mock(&full_mock.base)?),
        );
        let full_end = Local::now().date_naive();
        let full_start = full_end - chrono::Duration::days(91);
        let full = client.daily_activity(full_start, full_end).await?;
        assert_eq!(full["days"].as_array().unwrap().len(), 92);
        assert_eq!(full_mock.replies.calls.lock().unwrap().len(), 11);
        Ok(())
    }

    #[tokio::test]
    async fn record_reads_refresh_paginate_encode_filters_and_check_each_scope() -> Result<()> {
        let temporary = Temporary::new();
        let mock = Mock::start(vec![
            (StatusCode::UNAUTHORIZED,json!({"error":{"message":"PRIVATE_SECRET"}})),
            (StatusCode::OK,refreshed()),
            (StatusCode::OK,json!({"dataPoints":[{"name":"PRIVATE_ID","sleep":{
                "interval":{"startTime":"2026-10-10T17:00:00Z","endTime":"2026-10-11T01:00:00Z"},
                "summary":{"minutesAsleep":"420"}}}],"nextPageToken":"next+/=&"})),
            (StatusCode::OK,json!({})),
            (StatusCode::OK,json!({"dataPoints":[{"heartRate":{"sampleTime":{"physicalTime":"2026-10-10T17:00:00Z"},"beatsPerMinute":"70"}}]})),
        ]).await;
        let mut creds = credentials(false);
        creds.token.as_mut().unwrap().scopes = vec![
            google_health::SLEEP_SCOPE.into(),
            google_health::METRICS_SCOPE.into(),
        ];
        let client = test_client(&temporary, &creds, &mock.base)?;
        let filter = "sleep.interval.civil_end_time >= \"2026-10-11\" AND sleep.interval.civil_end_time < \"2026-10-12\"";
        let first = client
            .records(RecordKind::Sleep, filter, None, false)
            .await?;
        assert_eq!(first["records"][0]["summary"]["minutes_asleep"], 420);
        assert!(!first.to_string().contains("PRIVATE_ID"));
        let second = client
            .records(
                RecordKind::Sleep,
                filter,
                first["next_page_token"].as_str(),
                false,
            )
            .await?;
        assert_eq!(second["has_more"], false);
        let rate = client
            .records(
                RecordKind::HeartRate,
                "heart_rate.sample_time.physical_time >= \"2026-10-10T00:00:00Z\"",
                None,
                false,
            )
            .await?;
        assert_eq!(rate["records"][0]["beats_per_minute"], 70);
        assert!(client
            .records(RecordKind::Exercise, "unused", None, false)
            .await
            .is_err());
        let calls = mock.replies.calls.lock().unwrap();
        assert_eq!(calls.len(), 5);
        let url = reqwest::Url::parse(&format!("{}{}", mock.base, calls[3].0))?;
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query.get("filter").map(|s| s.as_ref()), Some(filter));
        assert_eq!(query.get("pageToken").map(|s| s.as_ref()), Some("next+/=&"));
        assert!(!query.contains_key("dataSourceFamily"));
        assert_eq!(calls[2].1, "Bearer NEW_ACCESS_MARKER");
        Ok(())
    }

    #[tokio::test]
    async fn record_reads_stop_after_repeated_401_or_scope_loss() -> Result<()> {
        for lose_scope in [false, true] {
            let temporary = Temporary::new();
            let mut refreshed = refreshed();
            if lose_scope {
                refreshed["scope"] = json!(ACTIVITY_SCOPE);
            }
            let mock = Mock::start(vec![
                (StatusCode::UNAUTHORIZED, json!({})),
                (StatusCode::OK, refreshed),
                (StatusCode::UNAUTHORIZED, json!({})),
            ])
            .await;
            let mut creds = credentials(false);
            creds
                .token
                .as_mut()
                .unwrap()
                .scopes
                .push(google_health::SLEEP_SCOPE.into());
            let client = test_client(&temporary, &creds, &mock.base)?;
            assert!(client
                .records(RecordKind::Sleep, "unused", None, false)
                .await
                .is_err());
            assert!(client
                .records(RecordKind::Sleep, "unused", None, false)
                .await
                .is_err());
            assert_eq!(
                mock.replies.calls.lock().unwrap().len(),
                if lose_scope { 2 } else { 3 }
            );
            if !lose_scope {
                assert_eq!(
                    client.cached_status().await?["connection_state"],
                    "needs_authorization"
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_reads_and_status_do_not_block_on_http_io() -> Result<()> {
        let temporary = Temporary::new();
        let mut creds = credentials(false);
        creds
            .token
            .as_mut()
            .unwrap()
            .scopes
            .push(SLEEP_SCOPE.into());
        let steps_started = Arc::new(tokio::sync::Notify::new());
        let release_steps = Arc::new(tokio::sync::Notify::new());
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let base = format!("http://{}", listener.local_addr()?);
        let app = Router::new().fallback(any({
            let steps_started = steps_started.clone();
            let release_steps = release_steps.clone();
            move |request: Request| {
                let steps_started = steps_started.clone();
                let release_steps = release_steps.clone();
                async move {
                    if request.uri().path().contains("/steps/") {
                        steps_started.notify_one();
                        release_steps.notified().await;
                    }
                    (StatusCode::OK, Json(json!({})))
                }
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = test_client(&temporary, &creds, &base)?;
        let day = NaiveDate::from_ymd_opt(2026, 10, 10).unwrap();
        let slow = tokio::spawn({
            let client = client.clone();
            async move { client.daily_steps(day, day).await }
        });
        steps_started.notified().await;
        assert_eq!(
            client.cached_status().await?["connection_state"],
            "connected"
        );
        let sleep = client
            .records(
                RecordKind::Sleep,
                "sleep.interval.civil_end_time >= \"2026-10-10\"",
                None,
                false,
            )
            .await?;
        assert_eq!(sleep["records"], json!([]));
        release_steps.notify_one();
        assert_eq!(slow.await??["days"][0]["date"], "2026-10-10");
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn single_flight_401_refresh_hits_token_endpoint_once() -> Result<()> {
        let temporary = Temporary::new();
        let mut creds = credentials(false);
        creds
            .token
            .as_mut()
            .unwrap()
            .scopes
            .push(SLEEP_SCOPE.into());
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let token_calls = Arc::new(AtomicU64::new(0));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let base = format!("http://{}", listener.local_addr()?);
        let app = Router::new().fallback(any({
            let barrier = barrier.clone();
            let token_calls = token_calls.clone();
            move |request: Request| {
                let barrier = barrier.clone();
                let token_calls = token_calls.clone();
                async move {
                    if request.uri().path() == "/token" {
                        token_calls.fetch_add(1, Ordering::SeqCst);
                        return (StatusCode::OK, Json(refreshed()));
                    }
                    let auth = request
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if auth == "Bearer ACCESS_SECRET_MARKER" {
                        barrier.wait().await;
                        return (StatusCode::UNAUTHORIZED, Json(json!({})));
                    }
                    (StatusCode::OK, Json(json!({})))
                }
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = test_client(&temporary, &creds, &base)?;
        let day = NaiveDate::from_ymd_opt(2026, 10, 10).unwrap();
        let (a, b) = tokio::join!(
            client.daily_steps(day, day),
            client.records(RecordKind::Sleep, "unused", None, false)
        );
        assert!(a.is_ok());
        assert!(b.is_ok());
        assert_eq!(token_calls.load(Ordering::SeqCst), 1);
        server.abort();
        Ok(())
    }

    #[test]
    fn authorized_at_is_backward_compatible_and_warns_after_six_days() -> Result<()> {
        let legacy: Credentials = serde_json::from_value(json!({
            "client": {"client_id": "synthetic"},
            "token": {
                "access_token": "A",
                "refresh_token": "R",
                "expires_at": Utc::now().timestamp() + 3600,
                "scopes": [ACTIVITY_SCOPE]
            },
            "state": "connected",
            "health_user_id": null,
            "verified_at": null
        }))?;
        let legacy_status = status(Some(&legacy));
        assert!(legacy_status["refresh_token_age_days"].is_null());
        assert_eq!(legacy_status["reauth_recommended"], false);

        let mut five_days = credentials(false);
        five_days.authorized_at = Some(Utc::now().timestamp() - 5 * 86_400 - 60);
        let s5 = status(Some(&five_days));
        assert_eq!(s5["refresh_token_age_days"], 5);
        assert_eq!(s5["reauth_recommended"], false);

        let mut six_days = credentials(false);
        six_days.authorized_at = Some(Utc::now().timestamp() - 6 * 86_400);
        let s6 = status(Some(&six_days));
        assert_eq!(s6["refresh_token_age_days"], 6);
        assert_eq!(s6["reauth_recommended"], true);
        Ok(())
    }

    #[tokio::test]
    async fn daily_heart_rate_92_days_body_and_reconcile_endpoints() -> Result<()> {
        let temporary = Temporary::new();
        let mut creds = credentials(false);
        creds
            .token
            .as_mut()
            .unwrap()
            .scopes
            .push(METRICS_SCOPE.into());
        let mock = Mock::start_with(|uri, _, _| {
            if uri.contains("dataPoints:reconcile") {
                (
                    StatusCode::OK,
                    json!({"dataPoints":[{"dataPointName":"users/1/dataTypes/weight/dataPoints/r1",
                        "weight":{"sampleTime":{"physicalTime":"2026-10-10T08:00:00Z"},"weightGrams":70250}}],
                        "nextPageToken":"reconcile-2"}),
                )
            } else {
                (StatusCode::OK, json!({}))
            }
        })
        .await;
        let client = test_client(&temporary, &creds, &mock.base)?;
        let end = NaiveDate::from_ymd_opt(2026, 10, 10).unwrap();
        let start = end - chrono::Duration::days(91);
        let hr = client.daily_heart_rate(start, end).await?;
        assert_eq!(hr["days"].as_array().unwrap().len(), 92);
        assert!(hr["days"][0]["avg_bpm"].is_null());
        // 92 days / 14-day window = 7 requests.
        assert_eq!(mock.replies.calls.lock().unwrap().len(), 7);

        let weight = client
            .records(
                RecordKind::Weight,
                "weight.sample_time.civil_time >= \"2026-10-10\"",
                None,
                true,
            )
            .await?;
        assert_eq!(weight["records"][0]["weight_kg"], 70.25);
        assert_eq!(weight["next_page_token"], "reconcile-2");
        assert!(!weight.to_string().contains("dataPointName"));
        let calls = mock.replies.calls.lock().unwrap();
        let last_uri = &calls.last().unwrap().0;
        assert!(last_uri.contains("/dataTypes/weight/dataPoints:reconcile"));
        assert!(last_uri.contains("dataSourceFamily=users%2Fme%2FdataSourceFamilies%2Fall-sources"));
        Ok(())
    }
}
