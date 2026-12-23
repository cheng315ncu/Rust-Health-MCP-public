use std::{future::Future, time::Instant};

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    schemars, tool, tool_handler, tool_router, Json, ServerHandler,
};
use serde::{Deserialize, Serialize};

use crate::{
    google_auth::{self, Daily, Status},
    google_health::{
        data::{
            Activity, BodyMeasurement, DayHeartRate, Exercise, HeartRate, Oxygen, Record,
            RecordPage, Sleep,
        },
        DailyMetric, DaySteps, RecordKind,
    },
    summary::{self, HealthSummary, SummaryMetric},
    trends::{self, HealthTrends},
};

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct DailyParams {
    /// Inclusive start date in YYYY-MM-DD format.
    start_date: String,
    /// Inclusive end date in YYYY-MM-DD format; at most today, at most 92 days.
    end_date: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct SummaryParams {
    /// Inclusive local start date in YYYY-MM-DD format.
    start_date: String,
    /// Inclusive local end date in YYYY-MM-DD format; at most today, at most 31 days.
    end_date: String,
    /// Metrics to include: steps, activity, heart_rate, sleep (defaults to all four when omitted).
    #[serde(default)]
    metrics: Option<Vec<SummaryMetric>>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct TrendsParams {
    /// Period length in completed local days: 7, 14, or 30.
    window_days: i64,
    /// Inclusive last day of the current period in YYYY-MM-DD format; defaults to yesterday and must be before today.
    #[serde(default)]
    end_date: Option<String>,
    /// Metrics to include: steps, activity, heart_rate, sleep (defaults to all four when omitted).
    #[serde(default)]
    metrics: Option<Vec<SummaryMetric>>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct RecordParams {
    /// Inclusive date in YYYY-MM-DD format. Sleep uses the wake date.
    start_date: String,
    /// Inclusive date, at most today; at most 92 calendar days per call.
    end_date: String,
    /// Continue the preceding response using the same dates; omit for first page.
    page_token: Option<String>,
    /// Use Google Health reconciled stream across sources (default false).
    #[serde(default)]
    reconciled: Option<bool>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum BodyMetric {
    Weight,
    Height,
    BodyFat,
}

impl BodyMetric {
    fn record_kind(self) -> RecordKind {
        match self {
            Self::Weight => RecordKind::Weight,
            Self::Height => RecordKind::Height,
            Self::BodyFat => RecordKind::BodyFat,
        }
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct BodyParams {
    /// Body metric to fetch: weight, height, or body_fat.
    metric: BodyMetric,
    /// Inclusive date in YYYY-MM-DD format.
    start_date: String,
    /// Inclusive date, at most today; at most 92 calendar days per call.
    end_date: String,
    /// Continue the preceding response using the same dates; omit for first page.
    page_token: Option<String>,
    /// Use Google Health reconciled stream across sources (default false).
    #[serde(default)]
    reconciled: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct HeartRateParams {
    /// Inclusive RFC3339 timestamp with offset, e.g. 2026-10-09T14:00:00+08:00.
    start_time: String,
    /// Exclusive RFC3339 timestamp; at most now and at most 14 days after start.
    end_time: String,
    /// Continue the preceding response using the same interval.
    page_token: Option<String>,
    /// Use Google Health reconciled stream across sources (default false).
    #[serde(default)]
    reconciled: Option<bool>,
}

#[derive(Serialize, schemars::JsonSchema)]
struct DatedRecords<T> {
    start_date: NaiveDate,
    end_date: NaiveDate,
    #[serde(flatten)]
    page: RecordPage<T>,
}

#[derive(Serialize, schemars::JsonSchema)]
struct BodyRecords {
    metric: BodyMetric,
    #[serde(flatten)]
    records: DatedRecords<BodyMeasurement>,
}

#[derive(Clone)]
pub(crate) struct HealthMcpServer {
    client: google_auth::GoogleClient,
    tool_router: ToolRouter<Self>,
}

impl HealthMcpServer {
    fn new() -> Result<Self> {
        Ok(Self {
            client: google_auth::GoogleClient::new()?,
            tool_router: Self::tool_router(),
        })
    }

    #[cfg(test)]
    fn with_client(client: google_auth::GoogleClient) -> Self {
        Self {
            client,
            tool_router: Self::tool_router(),
        }
    }

    async fn dated_records<T: Record>(
        &self,
        tool: &'static str,
        kind: RecordKind,
        params: RecordParams,
    ) -> std::result::Result<DatedRecords<T>, String> {
        let started = Instant::now();
        let start = parse_date(&params.start_date)?;
        let last = parse_date(&params.end_date)?;
        let end = google_auth::date_range_end(start, last, self.client.now().date_naive())
            .map_err(display_error)?;
        let filter = kind.filter(start, end);
        let reconciled = params.reconciled.unwrap_or(false);
        let result = self
            .client
            .records(kind, &filter, params.page_token.as_deref(), reconciled)
            .await
            .map(|page| DatedRecords {
                start_date: start,
                end_date: last,
                page,
            })
            .map_err(display_error);
        log_tool(tool, 1, started, result.is_ok());
        result
    }
}

#[tool_router(router = tool_router)]
impl HealthMcpServer {
    #[tool(
        name = "daily",
        description = "Daily step totals from the wearable (Google Health, all sources) for an inclusive date range. steps is null when nothing was recorded; complete is false for today."
    )]
    #[tracing::instrument(skip(self, params), fields(tool = "daily"), err)]
    async fn daily(
        &self,
        Parameters(params): Parameters<DailyParams>,
    ) -> std::result::Result<Json<Daily<DaySteps>>, String> {
        let started = Instant::now();
        let start = parse_date(&params.start_date)?;
        let last = parse_date(&params.end_date)?;
        let end = google_auth::date_range_end(start, last, self.client.now().date_naive())
            .map_err(display_error)?;
        let result = self
            .client
            .daily_steps(start, last)
            .await
            .map(Json)
            .map_err(display_error);
        log_tool(
            "daily",
            rollup_windows(start, end, DailyMetric::Steps),
            started,
            result.is_ok(),
        );
        result
    }

    #[tool(
        name = "daily_activity",
        description = "Daily distance (meters), active calories (kcal) and total calories (kcal), inclusive dates, all Google Health sources. Missing measurements are null; complete is false today. Active calories are part of total calories; never add them together."
    )]
    #[tracing::instrument(skip(self, params), fields(tool = "daily_activity"), err)]
    async fn daily_activity(
        &self,
        Parameters(params): Parameters<DailyParams>,
    ) -> std::result::Result<Json<Daily<Activity>>, String> {
        let started = Instant::now();
        let start = parse_date(&params.start_date)?;
        let last = parse_date(&params.end_date)?;
        let end = google_auth::date_range_end(start, last, self.client.now().date_naive())
            .map_err(display_error)?;
        let result = self
            .client
            .daily_activity(start, last)
            .await
            .map(Json)
            .map_err(display_error);
        let windows = [
            DailyMetric::Distance,
            DailyMetric::ActiveCalories,
            DailyMetric::TotalCalories,
        ]
        .into_iter()
        .map(|metric| rollup_windows(start, end, metric))
        .sum();
        log_tool("daily_activity", windows, started, result.is_ok());
        result
    }

    #[tool(
        name = "daily_heart_rate",
        description = "Daily heart rate rollups (avg_bpm, min_bpm, max_bpm) from Google Health (all sources) for an inclusive date range up to 92 days. Days without data keep avg_bpm, min_bpm and max_bpm null; complete is false for today."
    )]
    #[tracing::instrument(skip(self, params), fields(tool = "daily_heart_rate"), err)]
    async fn daily_heart_rate(
        &self,
        Parameters(params): Parameters<DailyParams>,
    ) -> std::result::Result<Json<Daily<DayHeartRate>>, String> {
        let started = Instant::now();
        let start = parse_date(&params.start_date)?;
        let last = parse_date(&params.end_date)?;
        let end = google_auth::date_range_end(start, last, self.client.now().date_naive())
            .map_err(display_error)?;
        let result = self
            .client
            .daily_heart_rate(start, last)
            .await
            .map(Json)
            .map_err(display_error);
        log_tool(
            "daily_heart_rate",
            rollup_windows(start, end, DailyMetric::HeartRate),
            started,
            result.is_ok(),
        );
        result
    }

    #[tool(
        name = "sleep",
        description = "Sleep sessions, stages and minute summaries from Google Health, selected by inclusive local WAKE dates. Returns up to 25 source records; follow next_page_token with the same dates. Records may come from different sources; do not sum overlapping sessions."
    )]
    #[tracing::instrument(skip(self, params), fields(tool = "sleep"), err)]
    async fn sleep(
        &self,
        Parameters(params): Parameters<RecordParams>,
    ) -> std::result::Result<Json<DatedRecords<Sleep>>, String> {
        self.dated_records("sleep", RecordKind::Sleep, params)
            .await
            .map(Json)
    }

    #[tool(
        name = "exercise",
        description = "Exercise sessions selected by inclusive local START dates: type, interval, active duration (protobuf seconds), and available distance/calorie/average-heart-rate summaries. Up to 25 source records; follow next_page_token with the same dates. No GPS routes; do not sum overlapping sessions."
    )]
    #[tracing::instrument(skip(self, params), fields(tool = "exercise"), err)]
    async fn exercise(
        &self,
        Parameters(params): Parameters<RecordParams>,
    ) -> std::result::Result<Json<DatedRecords<Exercise>>, String> {
        self.dated_records("exercise", RecordKind::Exercise, params)
            .await
            .map(Json)
    }

    #[tool(
        name = "daily_spo2",
        description = "Daily blood oxygen saturation (SpO2, percent) by inclusive local date, usually computed over sleep. lower/upper_bound_percent are the API's documented confidence bounds, not the lowest or highest reading. Days without a record are absent. Up to 25 source records; follow next_page_token with the same dates; do not average records from different sources."
    )]
    #[tracing::instrument(skip(self, params), fields(tool = "daily_spo2"), err)]
    async fn daily_spo2(
        &self,
        Parameters(params): Parameters<RecordParams>,
    ) -> std::result::Result<Json<DatedRecords<Oxygen>>, String> {
        self.dated_records("daily_spo2", RecordKind::DailyOxygenSaturation, params)
            .await
            .map(Json)
    }

    #[tool(
        name = "body",
        description = "Body measurements (weight in kg, height in cm, or body_fat in percent) by inclusive local date. Up to 25 records per page; follow next_page_token with the same dates."
    )]
    #[tracing::instrument(skip(self, params), fields(tool = "body"), err)]
    async fn body(
        &self,
        Parameters(params): Parameters<BodyParams>,
    ) -> std::result::Result<Json<BodyRecords>, String> {
        let metric = params.metric;
        let record_params = RecordParams {
            start_date: params.start_date,
            end_date: params.end_date,
            page_token: params.page_token,
            reconciled: params.reconciled,
        };
        let records = self
            .dated_records("body", metric.record_kind(), record_params)
            .await?;
        Ok(Json(BodyRecords { metric, records }))
    }

    #[tool(
        name = "heart_rate",
        description = "Heart rate samples (bpm) within an exact [start_time, end_time) RFC3339 interval, e.g. an exercise session. Up to 1000 source samples; follow next_page_token with the same interval. Does not infer exercise context, resting heart rate or Xiaomi provenance."
    )]
    #[tracing::instrument(skip(self, params), fields(tool = "heart_rate"), err)]
    async fn heart_rate(
        &self,
        Parameters(params): Parameters<HeartRateParams>,
    ) -> std::result::Result<Json<RecordPage<HeartRate>>, String> {
        let started = Instant::now();
        let start = DateTime::parse_from_rfc3339(&params.start_time)
            .map_err(|_| "start_time must be RFC3339 with an offset".to_owned())?;
        let end = DateTime::parse_from_rfc3339(&params.end_time)
            .map_err(|_| "end_time must be RFC3339 with an offset".to_owned())?;
        if end <= start || end > self.client.now() || end - start > chrono::Duration::days(14) {
            return Err(
                "interval must be positive, at most 14 days, and end at or before now".into(),
            );
        }
        let filter = RecordKind::HeartRate.filter(start.to_rfc3339(), end.to_rfc3339());
        let result = self
            .client
            .records(
                RecordKind::HeartRate,
                &filter,
                params.page_token.as_deref(),
                params.reconciled.unwrap_or(false),
            )
            .await
            .map(Json)
            .map_err(display_error);
        log_tool("heart_rate", 1, started, result.is_ok());
        result
    }

    #[tool(
        name = "health_summary",
        description = "Normalized daily health overview for an inclusive local date range (at most 31 days, ending no later than today) across an explicit allowlist: steps, activity (distance_meters, active_calories_kcal, total_calories_kcal; active is included in total), heart_rate (actual avg/min/max bpm, not resting HR), and reconciled sleep (aligned by local wake date). Missing observations are null, observed zeros are preserved, today has complete=false, and missing permissions or failed queries are reported per metric rather than as missing observations."
    )]
    #[tracing::instrument(skip(self, params), fields(tool = "health_summary"), err)]
    async fn health_summary(
        &self,
        Parameters(params): Parameters<SummaryParams>,
    ) -> std::result::Result<Json<HealthSummary>, String> {
        let started = Instant::now();
        let start = parse_date(&params.start_date)?;
        let last = parse_date(&params.end_date)?;
        summary::summary_range_end(start, last, self.client.now().date_naive())
            .map_err(display_error)?;
        let metrics = summary::normalize_metrics(params.metrics).map_err(display_error)?;
        let result = self.client.health_summary(start, last, &metrics).await;
        let (windows, response) = match result {
            Ok((summary, requests)) => (requests, Ok(Json(summary))),
            Err(err) => (0, Err(display_error(err))),
        };
        log_tool("health_summary", windows, started, response.is_ok());
        response
    }

    #[tool(
        name = "health_trends",
        description = "Compares two adjacent, equal periods of completed local days (window_days: 7, 14, or 30; end_date defaults to yesterday and excludes today) across steps, activity (distance_meters, active_calories_kcal, total_calories_kcal; active is included in total), heart_rate (actual avg/min/max bpm, not resting HR), and reconciled sleep (minutes_asleep by local wake date, null if any session is incomplete). Reports per-series coverage, extrema, mean/median (when at least half the window is observed), mean change, percent change (null on zero or missing baseline), and trailing 7-day rolling means. Missing permissions or failed queries return status != ok and series: null rather than missing days."
    )]
    #[tracing::instrument(skip(self, params), fields(tool = "health_trends"), err)]
    async fn health_trends(
        &self,
        Parameters(params): Parameters<TrendsParams>,
    ) -> std::result::Result<Json<HealthTrends>, String> {
        let started = Instant::now();
        let end_date = params.end_date.as_deref().map(parse_date).transpose()?;
        trends::resolve_range(params.window_days, end_date, self.client.now().date_naive())
            .map_err(display_error)?;
        let metrics = summary::normalize_metrics(params.metrics).map_err(display_error)?;
        let result = self
            .client
            .health_trends(params.window_days, end_date, &metrics)
            .await;
        let (windows, response) = match result {
            Ok((trends, requests)) => (requests, Ok(Json(trends))),
            Err(err) => (0, Err(display_error(err))),
        };
        log_tool("health_trends", windows, started, response.is_ok());
        response
    }

    #[tool(
        name = "status",
        description = "Cached Google Health connection state; no health values and no network access."
    )]
    #[tracing::instrument(skip(self), fields(tool = "status"), err)]
    async fn status(&self) -> std::result::Result<Json<Status>, String> {
        let started = Instant::now();
        let result = self
            .client
            .cached_status()
            .await
            .map(Json)
            .map_err(display_error);
        log_tool("status", 0, started, result.is_ok());
        result
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for HealthMcpServer {}

pub(crate) async fn serve(
    listener: tokio::net::TcpListener,
    shutdown: impl Future<Output = Result<()>>,
) -> Result<()> {
    let stop = std::sync::Arc::new(tokio::sync::Notify::new());
    let server = serve_with(
        listener,
        HealthMcpServer::new()?,
        stop.clone().notified_owned(),
    );
    tokio::pin!(server);
    tokio::select! {
        result = &mut server => result,
        signal = shutdown => {
            stop.notify_one();
            server.await?;
            signal
        }
    }
}

async fn serve_with(
    listener: tokio::net::TcpListener,
    server: HealthMcpServer,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    use rmcp::transport::streamable_http_server::{
        session::local::LocalSessionManager, StreamableHttpService,
    };

    let service = StreamableHttpService::new(
        move || Ok(server.clone()),
        LocalSessionManager::default().into(),
        Default::default(),
    );
    let router = axum::Router::new().nest_service("/mcp", service);

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown)
        .await
        .context("health-mcp server failed")?;
    Ok(())
}

fn rollup_windows(start: NaiveDate, end: NaiveDate, metric: DailyMetric) -> usize {
    let max_days = metric.max_window_days();
    ((end - start).num_days() + max_days - 1) as usize / max_days as usize
}

fn log_tool(tool: &'static str, windows: usize, started: Instant, ok: bool) {
    tracing::info!(
        tool,
        windows,
        elapsed_ms = started.elapsed().as_millis() as u64,
        ok,
        "mcp tool completed"
    );
}

fn parse_date(value: &str) -> std::result::Result<NaiveDate, String> {
    NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .map_err(|_| format!("expected YYYY-MM-DD, got {value:?}"))
}

fn display_error(error: anyhow::Error) -> String {
    format!("{error:#}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::google_health::GoogleHttp;
    use axum::{body::to_bytes, extract::Request, http::StatusCode, routing::any, Json, Router};
    use rmcp::{
        model::{CallToolRequestParams, ClientConfig},
        transport::StreamableHttpClientTransport,
        ServiceExt,
    };
    use serde_json::{json, Value};
    use std::{
        path::PathBuf,
        sync::{
            atomic::{AtomicU64, Ordering},
            Arc, Mutex,
        },
    };

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "health-mcp-test-{}-{}",
                std::process::id(),
                TEST_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn call_args(value: Value) -> serde_json::Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    fn text_json(result: &rmcp::model::CallToolResult) -> Value {
        assert_ne!(result.is_error, Some(true));
        let text = result.content[0].as_text().unwrap().text.as_str();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(result.structured_content.as_ref(), Some(&parsed));
        parsed
    }

    #[tokio::test]
    async fn shutdown_failure_reaches_the_cli() -> Result<()> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let error = serve(listener, async { anyhow::bail!("signal failed") })
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "signal failed");
        Ok(())
    }

    #[tokio::test]
    async fn serves_all_tools_and_rejects_bad_dates() -> Result<()> {
        let dir = TempDir::new();
        let client_cfg = google_auth::GoogleClient::with_http(
            dir.0.clone(),
            Arc::new(GoogleHttp::mock("http://127.0.0.1:1")?),
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let url = format!("http://{}/mcp", listener.local_addr()?);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve_with(
            listener,
            HealthMcpServer::with_client(client_cfg),
            async {
                let _ = shutdown_rx.await;
            },
        ));
        let client = ClientConfig::default()
            .serve(StreamableHttpClientTransport::from_uri(url))
            .await?;

        let mut names: Vec<_> = client
            .list_all_tools()
            .await?
            .into_iter()
            .map(|tool| {
                let schema = tool.output_schema.as_ref().expect("tool output schema");
                assert_eq!(schema["type"], "object", "{}", tool.name);
                let key = match tool.name.as_ref() {
                    "daily" | "daily_activity" | "daily_heart_rate" | "health_summary" => "days",
                    "health_trends" => "current_period",
                    "status" => "configured",
                    _ => "records",
                };
                assert!(schema["properties"].get(key).is_some(), "{}", tool.name);
                if tool.name.as_ref() == "health_summary" {
                    assert!(schema["properties"].get("metrics").is_some());
                }
                if tool.name.as_ref() == "health_trends" {
                    for prop in [
                        "window_days",
                        "previous_period",
                        "requested_metrics",
                        "metrics",
                    ] {
                        assert!(schema["properties"].get(prop).is_some(), "missing {prop}");
                    }
                }
                tool.name.to_string()
            })
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "body",
                "daily",
                "daily_activity",
                "daily_heart_rate",
                "daily_spo2",
                "exercise",
                "health_summary",
                "health_trends",
                "heart_rate",
                "sleep",
                "status"
            ]
        );

        let status_res = client
            .call_tool(CallToolRequestParams::new("status"))
            .await?;
        let status_json = text_json(&status_res);
        assert_eq!(status_json["configured"], false);
        assert_eq!(status_json["connection_state"], "not_configured");

        // Rejected before any credential or network access.
        for (tool, arguments) in [
            (
                "daily",
                json!({"start_date":"2026/10/01","end_date":"2026-10-02"}),
            ),
            (
                "daily_heart_rate",
                json!({"start_date":"2026-10-02","end_date":"2026-10-01"}),
            ),
            (
                "daily_heart_rate",
                json!({"start_date":"2026-01-01","end_date":"2026-10-01"}),
            ),
            (
                "body",
                json!({"metric":"weight","start_date":"2026/10/01","end_date":"2026-10-02"}),
            ),
            (
                "body",
                json!({"metric":"weight","start_date":"2026-10-01","end_date":"2999-01-01"}),
            ),
            (
                "sleep",
                json!({"start_date":"2026/10/01","end_date":"2026-10-02"}),
            ),
            (
                "exercise",
                json!({"start_date":"2026-10-02","end_date":"2026-10-01"}),
            ),
            (
                "daily_activity",
                json!({"start_date":"2026-01-01","end_date":"2026-10-01"}),
            ),
            (
                "daily_spo2",
                json!({"start_date":"2026-10-01","end_date":"2999-01-01"}),
            ),
            (
                "heart_rate",
                json!({"start_time":"2026-10-01","end_time":"2026-10-02"}),
            ),
            (
                "heart_rate",
                json!({"start_time":"2026-10-02T10:00:00+08:00","end_time":"2026-10-02T09:00:00+08:00"}),
            ),
            (
                "heart_rate",
                json!({"start_time":"2026-01-01T00:00:00Z","end_time":"2026-02-01T00:00:00Z"}),
            ),
            (
                "health_summary",
                json!({"start_date":"2026/10/01","end_date":"2026-10-02"}),
            ),
            (
                "health_summary",
                json!({"start_date":"2026-10-02","end_date":"2026-10-01"}),
            ),
            (
                "health_summary",
                json!({"start_date":"2026-09-01","end_date":"2026-10-02"}),
            ),
            (
                "health_summary",
                json!({"start_date":"2026-10-01","end_date":"2999-01-01"}),
            ),
            (
                "health_summary",
                json!({"start_date":"2026-10-01","end_date":"2026-10-02","metrics":[]}),
            ),
            (
                "health_summary",
                json!({"start_date":"2026-10-01","end_date":"2026-10-02","metrics":["spo2"]}),
            ),
            ("health_trends", json!({"window_days":0})),
            ("health_trends", json!({"window_days":10})),
            ("health_trends", json!({"window_days":31})),
            (
                "health_trends",
                json!({"window_days":7,"end_date":"2026/10/01"}),
            ),
            (
                "health_trends",
                json!({"window_days":7,"end_date":"2026-12-17"}),
            ),
            (
                "health_trends",
                json!({"window_days":7,"end_date":"2999-01-01"}),
            ),
            ("health_trends", json!({"window_days":7,"metrics":[]})),
            ("health_trends", json!({"window_days":7,"metrics":["spo2"]})),
        ] {
            let result = client
                .call_tool(CallToolRequestParams::new(tool).with_arguments(call_args(arguments)))
                .await?;
            assert_eq!(result.is_error, Some(true), "{tool} accepted invalid input");
        }

        client.cancel().await?;
        let _ = shutdown_tx.send(());
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn serves_configured_status_and_mocked_tools_end_to_end() -> Result<()> {
        let uris = Arc::new(Mutex::new(Vec::<String>::new()));
        let mock_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let mock_base = format!("http://{}", mock_listener.local_addr()?);
        let mock_app = Router::new().fallback(any({
            let uris = uris.clone();
            move |request: Request| {
                let uris = uris.clone();
                async move {
                    let (parts, body) = request.into_parts();
                    let _ = to_bytes(body, 1024 * 1024).await.unwrap();
                    let uri = parts.uri.to_string();
                    uris.lock().unwrap().push(uri.clone());
                    if uri.contains("/steps/") {
                        (StatusCode::OK, Json(json!({"rollupDataPoints":[
                            {"civilStartTime":{"date":{"year":2026,"month":10,"day":10}},
                             "civilEndTime":{"date":{"year":2026,"month":10,"day":11}},
                             "steps":{"countSum":"2500"}}
                        ]})))
                    } else if uri.contains("/heart-rate/dataPoints:dailyRollUp") {
                        (StatusCode::OK, Json(json!({"rollupDataPoints":[
                            {"civilStartTime":{"date":{"year":2026,"month":10,"day":10}},
                             "civilEndTime":{"date":{"year":2026,"month":10,"day":11}},
                             "heartRate":{"beatsPerMinuteAvg":68.5,"beatsPerMinuteMin":52.0,"beatsPerMinuteMax":110.0}}
                        ]})))
                    } else if uri.contains("/exercise/") || uri.contains("/daily-oxygen-saturation/") || uri.contains("/heart-rate/") {
                        (StatusCode::OK, Json(json!({"dataPoints":[]})))
                    } else if uri.contains("dataPoints:dailyRollUp") {
                        (StatusCode::OK, Json(json!({"rollupDataPoints":[]})))
                    } else if uri.contains("/weight/") {
                        (StatusCode::OK, Json(json!({"dataPoints":[
                            {"weight":{"sampleTime":{"physicalTime":"2026-10-10T08:00:00Z"},"weightGrams":72100}}
                        ]})))
                    } else if uri.contains("/height/") {
                        (StatusCode::OK, Json(json!({"dataPoints":[
                            {"height":{"sampleTime":{"physicalTime":"2026-10-10T08:00:00Z"},"heightMillimeters":"1760"}}
                        ]})))
                    } else if uri.contains("/body-fat/") {
                        (StatusCode::OK, Json(json!({"dataPoints":[
                            {"bodyFat":{"sampleTime":{"physicalTime":"2026-10-10T08:00:00Z"},"percentage":17.5}}
                        ]})))
                    } else if uri.contains("/sleep/dataPoints:reconcile") {
                        (StatusCode::OK, Json(json!({"dataPoints":[
                            {"dataPointName":"users/1/dataTypes/sleep/dataPoints/r1",
                             "sleep":{"interval":{"startTime":"2026-10-09T23:00:00Z","endTime":"2026-10-10T07:00:00Z"},
                             "summary":{"minutesAsleep":"450"}}}
                        ]})))
                    } else {
                        (StatusCode::NOT_FOUND, Json(json!({})))
                    }
                }
            }
        }));
        let mock_server =
            tokio::spawn(async move { axum::serve(mock_listener, mock_app).await.unwrap() });

        let dir = TempDir::new();
        let auth_client = google_auth::GoogleClient::test_with_credentials(
            dir.0.clone(),
            &mock_base,
            Some(google_auth::fixed_now().timestamp() - 6 * 86_400),
        )?;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let url = format!("http://{}/mcp", listener.local_addr()?);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve_with(
            listener,
            HealthMcpServer::with_client(auth_client),
            async {
                let _ = shutdown_rx.await;
            },
        ));
        let client = ClientConfig::default()
            .serve(StreamableHttpClientTransport::from_uri(url))
            .await?;

        let status = text_json(
            &client
                .call_tool(CallToolRequestParams::new("status"))
                .await?,
        );
        assert_eq!(status["configured"], true);
        assert_eq!(status["refresh_token_age_days"], 6);
        assert_eq!(status["reauth_recommended"], true);

        let steps = text_json(
            &client
                .call_tool(
                    CallToolRequestParams::new("daily").with_arguments(call_args(json!({
                        "start_date": "2026-10-10", "end_date": "2026-10-10"
                    }))),
                )
                .await?,
        );
        assert_eq!(steps["days"][0]["steps"], 2500);

        let hr = text_json(
            &client
                .call_tool(
                    CallToolRequestParams::new("daily_heart_rate").with_arguments(call_args(
                        json!({"start_date": "2026-10-10", "end_date": "2026-10-10"}),
                    )),
                )
                .await?,
        );
        assert_eq!(hr["days"][0]["avg_bpm"], 68.5);

        let dates = json!({"start_date":"2026-10-10","end_date":"2026-10-10"});
        for (name, args) in [
            ("daily_activity", dates.clone()),
            ("exercise", dates.clone()),
            ("daily_spo2", dates),
            (
                "heart_rate",
                json!({"start_time":"2026-10-10T00:00:00Z","end_time":"2026-10-10T01:00:00Z"}),
            ),
        ] {
            let response = client
                .call_tool(CallToolRequestParams::new(name).with_arguments(call_args(args)))
                .await?;
            let output = text_json(&response);
            if name == "daily_activity" {
                assert_eq!(output["days"][0]["complete"], true);
            } else {
                assert_eq!(output["records"], json!([]));
            }
        }

        let weight = text_json(
            &client
                .call_tool(
                    CallToolRequestParams::new("body").with_arguments(call_args(json!({
                        "metric": "weight", "start_date": "2026-10-10", "end_date": "2026-10-10"
                    }))),
                )
                .await?,
        );
        assert_eq!(weight["metric"], "weight");
        assert_eq!(weight["records"][0]["weight_kg"], 72.1);

        let height = text_json(
            &client
                .call_tool(
                    CallToolRequestParams::new("body").with_arguments(call_args(json!({
                        "metric": "height", "start_date": "2026-10-10", "end_date": "2026-10-10"
                    }))),
                )
                .await?,
        );
        assert_eq!(height["metric"], "height");
        assert_eq!(height["records"][0]["height_cm"], 176.0);

        let body_fat = text_json(
            &client
                .call_tool(
                    CallToolRequestParams::new("body").with_arguments(call_args(json!({
                        "metric": "body_fat", "start_date": "2026-10-10", "end_date": "2026-10-10"
                    }))),
                )
                .await?,
        );
        assert_eq!(body_fat["metric"], "body_fat");
        assert_eq!(body_fat["records"][0]["body_fat_percent"], 17.5);

        let sleep = text_json(
            &client
                .call_tool(
                    CallToolRequestParams::new("sleep").with_arguments(call_args(json!({
                        "start_date": "2026-10-10", "end_date": "2026-10-10", "reconciled": true
                    }))),
                )
                .await?,
        );
        assert_eq!(sleep["records"][0]["summary"]["minutes_asleep"], 450);
        assert!(uris
            .lock()
            .unwrap()
            .iter()
            .any(|u| u.contains("/sleep/dataPoints:reconcile")));

        // End-to-end health_summary agrees with the individual tools above and returns identical text/structured JSON.
        let summary = text_json(
            &client
                .call_tool(
                    CallToolRequestParams::new("health_summary").with_arguments(call_args(json!({
                        "start_date": "2026-10-10", "end_date": "2026-10-10"
                    }))),
                )
                .await?,
        );
        assert_eq!(summary["requested_days"], 1);
        assert_eq!(
            summary["requested_metrics"],
            json!(["steps", "activity", "heart_rate", "sleep"])
        );
        assert_eq!(summary["days"][0]["complete"], true);
        assert_eq!(summary["days"][0]["steps"], steps["days"][0]["steps"]);
        assert_eq!(
            summary["days"][0]["heart_rate"]["avg_bpm"],
            hr["days"][0]["avg_bpm"]
        );
        assert_eq!(
            summary["days"][0]["sleep"]["minutes_asleep"],
            sleep["records"][0]["summary"]["minutes_asleep"]
        );
        assert!(summary["days"][0]["activity"].is_null());
        assert_eq!(summary["metrics"]["activity"]["observed_days"], 0);
        assert_eq!(summary["metrics"]["activity"]["missing_days"], 1);

        // Subset metric request omits unrequested metric reports.
        let steps_only = text_json(
            &client
                .call_tool(
                    CallToolRequestParams::new("health_summary").with_arguments(call_args(json!({
                        "start_date": "2026-10-10", "end_date": "2026-10-10", "metrics": ["steps"]
                    }))),
                )
                .await?,
        );
        assert_eq!(steps_only["requested_metrics"], json!(["steps"]));
        assert!(steps_only["metrics"].get("steps").is_some());
        assert!(steps_only["metrics"].get("sleep").is_none());

        // End-to-end health_trends returns identical text/structured JSON and matches daily values.
        let trends = text_json(
            &client
                .call_tool(
                    CallToolRequestParams::new("health_trends").with_arguments(call_args(json!({
                        "window_days": 7, "end_date": "2026-10-10"
                    }))),
                )
                .await?,
        );
        assert_eq!(trends["window_days"], 7);
        assert_eq!(
            trends["previous_period"],
            json!({"start_date": "2026-09-27", "end_date": "2026-10-03"})
        );
        assert_eq!(
            trends["current_period"],
            json!({"start_date": "2026-10-04", "end_date": "2026-10-10"})
        );
        assert_eq!(
            trends["metrics"]["steps"]["series"]["steps"]["days"][6]["value"],
            2500.0
        );
        assert_eq!(
            trends["metrics"]["heart_rate"]["series"]["avg_bpm"]["days"][6]["value"],
            68.5
        );
        assert_eq!(
            trends["metrics"]["sleep"]["series"]["minutes_asleep"]["days"][6]["value"],
            450.0
        );
        assert_eq!(
            trends["metrics"]["activity"]["series"]["distance_meters"]["current"]["missing_days"],
            7
        );

        let trends_steps = text_json(
            &client
                .call_tool(
                    CallToolRequestParams::new("health_trends").with_arguments(call_args(json!({
                        "window_days": 7, "end_date": "2026-10-10", "metrics": ["steps"]
                    }))),
                )
                .await?,
        );
        assert_eq!(trends_steps["requested_metrics"], json!(["steps"]));
        assert!(trends_steps["metrics"].get("steps").is_some());
        assert!(trends_steps["metrics"].get("sleep").is_none());

        client.cancel().await?;
        let _ = shutdown_tx.send(());
        server.await??;
        mock_server.abort();
        Ok(())
    }
}
