use super::*;
use crate::google_health::data::{DayHeartRate, Record, RecordPage};

/// Most days one `daily` call may read; chunked by each metric's rollup limit.
const MAX_DAILY_DAYS: i64 = 92;
const MAX_CONCURRENT_REQUESTS: usize = 4;

#[derive(Serialize, JsonSchema)]
pub(crate) struct Daily<T> {
    source: &'static str,
    source_family: &'static str,
    days: Vec<Day<T>>,
}

impl<T> Daily<T> {
    fn new(days: Vec<Day<T>>) -> Self {
        Self {
            source: "google-health",
            source_family: SourceFamily::AllSources.name(),
            days,
        }
    }
}

#[derive(Serialize, JsonSchema)]
struct Day<T> {
    #[serde(flatten)]
    values: T,
    complete: bool,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Activity {
    date: NaiveDate,
    distance_meters: Option<f64>,
    active_calories_kcal: Option<f64>,
    total_calories_kcal: Option<f64>,
}

/// Shared HTTP pool + narrow credential lock for MCP tool calls.
#[derive(Clone)]
pub(crate) struct GoogleClient {
    clock: Clock,
    config_dir: PathBuf,
    http: Arc<GoogleHttp>,
    lock: Arc<tokio::sync::Mutex<()>>,
}

impl GoogleClient {
    pub(crate) fn now(&self) -> DateTime<FixedOffset> {
        (self.clock)()
    }

    pub(crate) fn new() -> Result<Self> {
        Ok(Self {
            clock: || Local::now().fixed_offset(),
            config_dir: google_config_directory()?,
            http: Arc::new(GoogleHttp::new()?),
            lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_http(config_dir: PathBuf, http: Arc<GoogleHttp>) -> Self {
        Self {
            clock: fixed_now,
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
                expires_at: fixed_now().timestamp() + 3600,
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
        GoogleSession::load(store, Arc::clone(&self.http), self.clock)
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
                    || token.expires_at <= self.now().timestamp() + 30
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
    pub(crate) async fn cached_status(&self) -> Result<Status> {
        let _guard = self.lock.lock().await;
        let store = CredentialStore::open(self.config_dir.clone())?;
        Ok(status(store.load()?.as_ref(), self.now().timestamp(), true))
    }

    /// Daily steps for an inclusive date range, read live from Google Health.
    /// Days without an observation stay `null` (never 0); `complete` is false for today.
    pub(crate) async fn daily_steps(
        &self,
        start: NaiveDate,
        last: NaiveDate,
    ) -> Result<Daily<DaySteps>> {
        let today = self.now().date_naive();
        let end = date_range_end(start, last, today)?;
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
                days.push(Day {
                    complete: day.date < today,
                    values: day,
                });
            }
            cursor = window_end;
        }
        Ok(Daily::new(days))
    }

    /// Daily reconciled aggregates; active kcal and total kcal are separate values.
    pub(crate) async fn daily_activity(
        &self,
        start: NaiveDate,
        last: NaiveDate,
    ) -> Result<Daily<Activity>> {
        let end = date_range_end(start, last, self.now().date_naive())?;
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
    ) -> Result<Daily<Activity>> {
        let today = self.now().date_naive();
        let mut days: Vec<_> = (0..(end - start).num_days())
            .map(|offset| {
                let date = start + chrono::Duration::days(offset);
                Day {
                    values: Activity {
                        date,
                        distance_meters: None,
                        active_calories_kcal: None,
                        total_calories_kcal: None,
                    },
                    complete: date < today,
                }
            })
            .collect();
        let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_REQUESTS));
        let mut set = tokio::task::JoinSet::new();
        for metric in [
            DailyMetric::Distance,
            DailyMetric::ActiveCalories,
            DailyMetric::TotalCalories,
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
                    Ok::<_, anyhow::Error>((metric, cursor, values))
                });
                cursor = window_end;
            }
        }
        while let Some(joined) = set.join_next().await {
            let (metric, cursor, values) = joined.context("daily activity task failed")??;
            let offset = (cursor - start).num_days() as usize;
            for (index, value) in values.into_iter().enumerate() {
                let day = &mut days[offset + index].values;
                match metric {
                    DailyMetric::Distance => day.distance_meters = value,
                    DailyMetric::ActiveCalories => day.active_calories_kcal = value,
                    DailyMetric::TotalCalories => day.total_calories_kcal = value,
                    _ => bail!("invalid daily activity metric"),
                }
            }
        }
        Ok(Daily::new(days))
    }

    /// Daily heart rate rollups (avg/min/max bpm) chunked in 14-day windows.
    pub(crate) async fn daily_heart_rate(
        &self,
        start: NaiveDate,
        last: NaiveDate,
    ) -> Result<Daily<DayHeartRate>> {
        let end = date_range_end(start, last, self.now().date_naive())?;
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
    ) -> Result<Daily<DayHeartRate>> {
        let today = self.now().date_naive();
        let mut days = Vec::with_capacity((end - start).num_days() as usize);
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
                Ok::<_, anyhow::Error>(rows)
            });
            cursor = window_end;
        }
        while let Some(joined) = set.join_next().await {
            let rows = joined.context("daily heart rate task failed")??;
            days.extend(rows.into_iter().map(|row| Day {
                complete: row.date < today,
                values: row,
            }));
        }
        days.sort_unstable_by_key(|day| day.values.date);
        Ok(Daily::new(days))
    }

    pub(crate) async fn records<T: Record>(
        &self,
        kind: RecordKind,
        filter: &str,
        page_token: Option<&str>,
        reconciled: bool,
    ) -> Result<RecordPage<T>> {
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
        if page_token.is_some() && result.next_page_token.as_deref() == page_token {
            bail!(ApiError::InvalidResponse);
        }
        Ok(result)
    }
}

pub(crate) fn date_range_end(
    start: NaiveDate,
    last: NaiveDate,
    today: NaiveDate,
) -> Result<NaiveDate> {
    if last < start || last > today {
        bail!("end_date must be between start_date and today ({today})");
    }
    if (last - start).num_days() >= MAX_DAILY_DAYS {
        bail!("at most {MAX_DAILY_DAYS} days per call");
    }
    last.succ_opt().context("end_date overflows")
}
