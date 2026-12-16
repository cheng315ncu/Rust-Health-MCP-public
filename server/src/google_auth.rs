//! Human-owned Google OAuth credentials and live Google Health reads. Nothing
//! but tokens and the private probe report is stored.

mod cli;
mod client;
mod oauth;
mod store;
#[cfg(test)]
mod tests;

use crate::google_health::{
    self, ApiError, DailyMetric, DaySteps, GoogleHttp, HealthQuery, RecordKind, SourceFamily,
    ACTIVITY_SCOPE, METRICS_SCOPE, PROBE_TYPES, SCOPES, SLEEP_SCOPE,
};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, FixedOffset, Local, NaiveDate};
pub(crate) use cli::{run, GoogleCommand};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc, time::Duration};

pub(crate) use client::{date_range_end, Activity, Daily, GoogleClient};
use store::CredentialStore;

type Clock = fn() -> DateTime<FixedOffset>;

#[cfg(test)]
pub(crate) fn fixed_now() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2026-12-17T12:00:00+08:00").unwrap()
}

const MAX_CREDENTIAL_BYTES: u64 = 64 * 1024;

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
    fn into_stored(self, previous: Option<&StoredToken>, now: i64) -> Result<StoredToken> {
        if self.access_token.is_empty()
            || !self.token_type.eq_ignore_ascii_case("bearer")
            || self.expires_in == 0
            || self.refresh_token.as_ref().is_some_and(String::is_empty)
        {
            bail!(ApiError::InvalidResponse);
        }
        let lifetime = i64::try_from(self.expires_in).map_err(|_| ApiError::InvalidResponse)?;
        let expires_at = now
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

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ConnectionState {
    #[serde(skip_deserializing)]
    NotConfigured,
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

struct GoogleSession {
    clock: Clock,
    store: CredentialStore,
    http: Arc<GoogleHttp>,
    credentials: Credentials,
}

impl GoogleSession {
    fn load(store: CredentialStore, http: Arc<GoogleHttp>, clock: Clock) -> Result<Self> {
        let credentials = store
            .load()?
            .context("Google is not configured; run google auth --client <Desktop JSON path>")?;
        Ok(Self {
            clock,
            store,
            http,
            credentials,
        })
    }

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
                self.credentials.token = Some(
                    response
                        .into_stored(self.credentials.token.as_ref(), (self.clock)().timestamp())?,
                );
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
            <= (self.clock)().timestamp() + 30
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
                self.credentials.verified_at = Some((self.clock)().timestamp());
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
        let end = (self.clock)().date_naive();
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
        let report = json!({"schema_version":1,"fetched_at":(self.clock)().to_utc().to_rfc3339(),"start_date":start,"end_date_exclusive":end,
            "identity_verified":true,"activity_scope_granted":true,"families":reports,"data_available":any_data,
            "other_types":raw_types,
            "note":"Availability evidence only. Compare private values with the Google Health app and confirm the device/data path."});
        let private_report = self.store.save_probe(&report)?;
        Ok(
            json!({"identity_verified":true,"activity_scope_granted":true,"start_date":start,"end_date_exclusive":end,
            "families":summaries,"other_types":types,"data_available":any_data,"private_report":private_report,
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

#[derive(Serialize, JsonSchema)]
pub(crate) struct Status {
    configured: bool,
    connection_state: ConnectionState,
    activity_scope_granted: bool,
    sleep_scope_granted: bool,
    health_metrics_scope_granted: bool,
    #[serde(flatten)]
    details: Option<TokenStatus>,
}

#[derive(Serialize, JsonSchema)]
struct TokenStatus {
    identity_last_verified_at: Option<i64>,
    status_is_cached: bool,
    access_token_expired: Option<bool>,
    refresh_token_present: bool,
    refresh_token_age_days: Option<i64>,
    reauth_recommended: bool,
    remote_revocation_pending: bool,
}

fn status(credentials: Option<&Credentials>, now: i64, cached: bool) -> Status {
    let has_scope = |scope: &str| {
        credentials.is_some_and(|c| {
            !matches!(
                c.state,
                ConnectionState::NeedsAuthorization | ConnectionState::Disconnected
            ) && c
                .token
                .as_ref()
                .is_some_and(|t| t.scopes.iter().any(|s| s == scope))
        })
    };
    Status {
        configured: credentials.is_some(),
        connection_state: credentials.map_or(ConnectionState::NotConfigured, |c| c.state),
        activity_scope_granted: has_scope(ACTIVITY_SCOPE),
        sleep_scope_granted: has_scope(SLEEP_SCOPE),
        health_metrics_scope_granted: has_scope(METRICS_SCOPE),
        details: credentials.map(|c| {
            let token = c.token.as_ref();
            let refresh_token_present = token.is_some_and(|t| t.refresh_token.is_some());
            let refresh_token_age_days = c
                .authorized_at
                .filter(|_| refresh_token_present)
                .map(|at| now.saturating_sub(at).max(0) / 86_400);
            TokenStatus {
                identity_last_verified_at: c.verified_at,
                status_is_cached: cached,
                access_token_expired: token.map(|t| t.expires_at <= now),
                refresh_token_present,
                refresh_token_age_days,
                reauth_recommended: refresh_token_age_days.is_some_and(|days| days >= 6),
                remote_revocation_pending: c.state == ConnectionState::Disconnected
                    && token.is_some(),
            }
        }),
    }
}

fn google_config_directory() -> Result<PathBuf> {
    match std::env::var_os("GOOGLE_HEALTH_CONFIG_DIR") {
        Some(directory) => Ok(PathBuf::from(directory)),
        None => Ok(std::env::var_os("HOME")
            .map(PathBuf::from)
            .context("HOME is not set; set GOOGLE_HEALTH_CONFIG_DIR")?
            .join(".health-mcp/google-health")),
    }
}
