use super::*;
use crate::{
    google_health::data::{Activity, DayHeartRate, Record, RecordPage, Sleep},
    summary::{self, HealthSummary, MetricOutcome, SummaryInputs, SummaryMetric},
    trends::{self, HealthTrends},
};
use std::{
    collections::HashSet,
    sync::atomic::{AtomicUsize, Ordering},
};

/// Most days one `daily` call may read; chunked by each metric's rollup limit.
const MAX_DAILY_DAYS: i64 = 92;
const MAX_CONCURRENT_REQUESTS: usize = 4;
// shortcut: caps reconciled sleep pagination at 20 pages (500 sessions per 31-day summary);
// raise if legitimate multi-session schedules exceed 500 sessions/month.
const MAX_SUMMARY_SLEEP_PAGES: usize = 20;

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

    async fn token_and_scopes(&self) -> Result<(Arc<str>, Vec<String>)> {
        let _guard = self.lock.lock().await;
        let mut session = self.open_session()?;
        session.ensure_token().await?;
        let token = session.access_token()?.to_owned();
        let scopes = session
            .credentials
            .token
            .as_ref()
            .map(|t| t.scopes.clone())
            .unwrap_or_default();
        Ok((token.into(), scopes))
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
        let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_REQUESTS));
        let rows = self
            .fetch_activity_rows(start, end, token, semaphore, None)
            .await?;
        Ok(Daily::new(
            rows.into_iter()
                .map(|values| Day {
                    complete: values.date < today,
                    values,
                })
                .collect(),
        ))
    }

    async fn fetch_steps_rows(
        &self,
        start: NaiveDate,
        end: NaiveDate,
        token: Arc<str>,
        semaphore: Arc<tokio::sync::Semaphore>,
        requests: Option<Arc<AtomicUsize>>,
    ) -> Result<Vec<DaySteps>> {
        let mut rows = Vec::with_capacity((end - start).num_days() as usize);
        let mut cursor = start;
        while cursor < end {
            let window_end =
                (cursor + chrono::Duration::days(DailyMetric::Steps.max_window_days())).min(end);
            let bytes = {
                let _permit = semaphore.acquire().await.context("semaphore closed")?;
                if let Some(counter) = &requests {
                    counter.fetch_add(1, Ordering::Relaxed);
                }
                let query = HealthQuery::Daily(
                    DailyMetric::Steps,
                    cursor,
                    window_end,
                    SourceFamily::AllSources,
                );
                self.read_with(&token, &query).await?
            };
            rows.extend(
                google_health::parse_steps(&bytes, cursor, window_end)
                    .map_err(|_| ApiError::InvalidResponse)?,
            );
            cursor = window_end;
        }
        Ok(rows)
    }

    async fn fetch_activity_rows(
        &self,
        start: NaiveDate,
        end: NaiveDate,
        token: Arc<str>,
        semaphore: Arc<tokio::sync::Semaphore>,
        requests: Option<Arc<AtomicUsize>>,
    ) -> Result<Vec<Activity>> {
        let mut rows: Vec<_> = (0..(end - start).num_days())
            .map(|offset| Activity {
                date: start + chrono::Duration::days(offset),
                distance_meters: None,
                active_calories_kcal: None,
                total_calories_kcal: None,
            })
            .collect();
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
                let requests = requests.clone();
                set.spawn(async move {
                    let _permit = permit.acquire_owned().await.context("semaphore closed")?;
                    if let Some(counter) = &requests {
                        counter.fetch_add(1, Ordering::Relaxed);
                    }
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
                let day = &mut rows[offset + index];
                match metric {
                    DailyMetric::Distance => day.distance_meters = value,
                    DailyMetric::ActiveCalories => day.active_calories_kcal = value,
                    DailyMetric::TotalCalories => day.total_calories_kcal = value,
                    _ => bail!("invalid daily activity metric"),
                }
            }
        }
        Ok(rows)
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
        let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_REQUESTS));
        let rows = self
            .fetch_heart_rate_rows(start, end, token, semaphore, None)
            .await?;
        Ok(Daily::new(
            rows.into_iter()
                .map(|values| Day {
                    complete: values.date < today,
                    values,
                })
                .collect(),
        ))
    }

    async fn fetch_heart_rate_rows(
        &self,
        start: NaiveDate,
        end: NaiveDate,
        token: Arc<str>,
        semaphore: Arc<tokio::sync::Semaphore>,
        requests: Option<Arc<AtomicUsize>>,
    ) -> Result<Vec<DayHeartRate>> {
        let mut rows = Vec::with_capacity((end - start).num_days() as usize);
        let mut set = tokio::task::JoinSet::new();
        let mut cursor = start;
        while cursor < end {
            let window_end = (cursor
                + chrono::Duration::days(DailyMetric::HeartRate.max_window_days()))
            .min(end);
            let client = self.clone();
            let permit = semaphore.clone();
            let token = token.clone();
            let requests = requests.clone();
            set.spawn(async move {
                let _permit = permit.acquire_owned().await.context("semaphore closed")?;
                if let Some(counter) = &requests {
                    counter.fetch_add(1, Ordering::Relaxed);
                }
                let query = HealthQuery::Daily(
                    DailyMetric::HeartRate,
                    cursor,
                    window_end,
                    SourceFamily::AllSources,
                );
                let bytes = client.read_with(&token, &query).await?;
                let chunk = google_health::parse_daily_heart_rate(&bytes, cursor, window_end)?;
                Ok::<_, anyhow::Error>(chunk)
            });
            cursor = window_end;
        }
        while let Some(joined) = set.join_next().await {
            rows.extend(joined.context("daily heart rate task failed")??);
        }
        rows.sort_unstable_by_key(|row| row.date);
        Ok(rows)
    }

    async fn fetch_reconciled_sleep(
        &self,
        start: NaiveDate,
        end: NaiveDate,
        token: Arc<str>,
        semaphore: Arc<tokio::sync::Semaphore>,
        requests: Option<Arc<AtomicUsize>>,
    ) -> Result<Vec<Sleep>> {
        let filter = RecordKind::Sleep.filter(start, end);
        let mut records = Vec::new();
        let mut page_token: Option<String> = None;
        let mut seen_tokens = HashSet::new();
        for _ in 0..MAX_SUMMARY_SLEEP_PAGES {
            let bytes = {
                let _permit = semaphore.acquire().await.context("semaphore closed")?;
                if let Some(counter) = &requests {
                    counter.fetch_add(1, Ordering::Relaxed);
                }
                let query = HealthQuery::Records {
                    kind: RecordKind::Sleep,
                    filter: &filter,
                    page_token: page_token.as_deref(),
                    reconciled: true,
                };
                self.read_with(&token, &query).await?
            };
            let page = google_health::parse_records::<Sleep>(&bytes, RecordKind::Sleep)?;
            records.extend(page.records);
            if !page.has_more {
                return Ok(records);
            }
            let Some(next) = page.next_page_token else {
                bail!(ApiError::InvalidResponse);
            };
            if next.len() > 4096 || !seen_tokens.insert(next.clone()) {
                bail!(ApiError::InvalidResponse);
            }
            page_token = Some(next);
        }
        bail!(ApiError::InvalidResponse)
    }

    async fn fetch_metric_inputs(
        &self,
        start: NaiveDate,
        end: NaiveDate,
        metrics: &[SummaryMetric],
    ) -> Result<(SummaryInputs, usize)> {
        let (token, scopes) = self.token_and_scopes().await?;
        let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_REQUESTS));
        let requests = Arc::new(AtomicUsize::new(0));
        let budget = Duration::from_secs(180);
        let (steps, activity, heart_rate, sleep) = tokio::join!(
            run_summary_metric(metrics, SummaryMetric::Steps, &scopes, budget, || {
                self.fetch_steps_rows(
                    start,
                    end,
                    token.clone(),
                    semaphore.clone(),
                    Some(requests.clone()),
                )
            }),
            run_summary_metric(metrics, SummaryMetric::Activity, &scopes, budget, || {
                self.fetch_activity_rows(
                    start,
                    end,
                    token.clone(),
                    semaphore.clone(),
                    Some(requests.clone()),
                )
            }),
            run_summary_metric(metrics, SummaryMetric::HeartRate, &scopes, budget, || {
                self.fetch_heart_rate_rows(
                    start,
                    end,
                    token.clone(),
                    semaphore.clone(),
                    Some(requests.clone()),
                )
            }),
            run_summary_metric(metrics, SummaryMetric::Sleep, &scopes, budget, || {
                self.fetch_reconciled_sleep(
                    start,
                    end,
                    token.clone(),
                    semaphore.clone(),
                    Some(requests.clone()),
                )
            }),
        );
        Ok((
            SummaryInputs {
                steps,
                activity,
                heart_rate,
                sleep,
            },
            requests.load(Ordering::Relaxed),
        ))
    }

    /// Multi-metric daily summary across requested metrics with shared bounded concurrency.
    pub(crate) async fn health_summary(
        &self,
        start: NaiveDate,
        last: NaiveDate,
        metrics: &[SummaryMetric],
    ) -> Result<(HealthSummary, usize)> {
        let today = self.now().date_naive();
        let end = summary::summary_range_end(start, last, today)?;
        let (inputs, requests) = self.fetch_metric_inputs(start, end, metrics).await?;
        let summary = summary::build_summary(start, last, today, metrics.to_vec(), inputs)?;
        Ok((summary, requests))
    }

    /// Compares two adjacent completed-day periods, fetching each requested metric once.
    pub(crate) async fn health_trends(
        &self,
        window_days: i64,
        end_date: Option<NaiveDate>,
        metrics: &[SummaryMetric],
    ) -> Result<(HealthTrends, usize)> {
        let today = self.now().date_naive();
        let range = trends::resolve_range(window_days, end_date, today)?;
        let (inputs, requests) = self
            .fetch_metric_inputs(
                range.previous_period.start_date,
                range.end_exclusive,
                metrics,
            )
            .await?;
        Ok((
            trends::build_trends(range, metrics.to_vec(), inputs),
            requests,
        ))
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

pub(super) async fn run_summary_metric<T, F, Fut>(
    metrics: &[SummaryMetric],
    metric: SummaryMetric,
    scopes: &[String],
    budget: Duration,
    fetch: F,
) -> Option<MetricOutcome<T>>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    if !metrics.contains(&metric) {
        return None;
    }
    if !scopes.iter().any(|s| s == metric.scope()) {
        return Some(missing_scope_outcome(metric.scope()));
    }
    Some(match tokio::time::timeout(budget, fetch()).await {
        Ok(Ok(rows)) => MetricOutcome::Ok(rows),
        Ok(Err(err)) => classify_metric_error(err),
        Err(_) => MetricOutcome::Error("Google health summary metric timed out".into()),
    })
}

fn missing_scope_outcome<T>(scope: &str) -> MetricOutcome<T> {
    MetricOutcome::PermissionDenied(format!(
        "PERMISSION_DENIED: required Google read scope {scope} was not granted; reconnect using google auth --reconsent"
    ))
}

fn classify_metric_error<T>(error: anyhow::Error) -> MetricOutcome<T> {
    let message = format!("{error:#}");
    if error
        .downcast_ref::<ApiError>()
        .is_some_and(|e| *e == ApiError::PermissionDenied)
        || message.contains("was not granted")
    {
        MetricOutcome::PermissionDenied(if message.starts_with("PERMISSION_DENIED") {
            message
        } else {
            format!("PERMISSION_DENIED: {message}")
        })
    } else {
        MetricOutcome::Error(message)
    }
}
