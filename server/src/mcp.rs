use std::{future::Future, sync::Arc};

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, Utc};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    schemars, tool, tool_handler, tool_router, ServerHandler,
};
use serde::Deserialize;
use tokio::sync::Mutex;

use crate::{google_auth, google_health::RecordKind};

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct DailyParams {
    /// Inclusive start date in YYYY-MM-DD format.
    start_date: String,
    /// Inclusive end date in YYYY-MM-DD format; at most today, at most 92 days.
    end_date: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct RecordParams {
    /// Inclusive date in YYYY-MM-DD format. Sleep uses the wake date.
    start_date: String,
    /// Inclusive date, at most today; at most 92 calendar days per call.
    end_date: String,
    /// Continue the preceding response using the same dates; omit for first page.
    page_token: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct HeartRateParams {
    /// Inclusive RFC3339 timestamp with offset, e.g. 2026-10-09T14:00:00+08:00.
    start_time: String,
    /// Exclusive RFC3339 timestamp; at most now and at most 14 days after start.
    end_time: String,
    /// Continue the preceding response using the same interval.
    page_token: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct HealthMcpServer {
    /// The credential store takes an exclusive OS lock; serialize calls in-process
    /// so two concurrent tool calls wait instead of failing.
    credentials: Arc<Mutex<()>>,
    tool_router: ToolRouter<Self>,
}

impl HealthMcpServer {
    fn new() -> Self {
        Self {
            credentials: Arc::new(Mutex::new(())),
            tool_router: Self::tool_router(),
        }
    }

    async fn dated_records(
        &self,
        kind: RecordKind,
        params: RecordParams,
    ) -> std::result::Result<String, String> {
        let start = parse_date(&params.start_date)?;
        let last = parse_date(&params.end_date)?;
        let end = google_auth::date_range_end(start, last).map_err(display_error)?;
        let field = match kind {
            RecordKind::Sleep => "sleep.interval.civil_end_time",
            RecordKind::Exercise => "exercise.interval.civil_start_time",
            RecordKind::DailyOxygenSaturation => "daily_oxygen_saturation.date",
            RecordKind::HeartRate => unreachable!("heart rate uses physical timestamps"),
        };
        let filter = format!("{field} >= \"{start}\" AND {field} < \"{end}\"");
        let _guard = self.credentials.lock().await;
        google_auth::records(kind, &filter, params.page_token.as_deref())
            .await
            .map(|mut output| {
                output["start_date"] = serde_json::json!(start);
                output["end_date"] = serde_json::json!(last);
                output.to_string()
            })
            .map_err(display_error)
    }
}

#[tool_router(router = tool_router)]
impl HealthMcpServer {
    #[tool(
        name = "daily",
        description = "Daily step totals from the wearable (Google Health, all sources) for an inclusive date range. steps is null when nothing was recorded; complete is false for today."
    )]
    #[tracing::instrument(skip(self, params), fields(tool = "daily"))]
    async fn daily(
        &self,
        Parameters(params): Parameters<DailyParams>,
    ) -> std::result::Result<String, String> {
        let start = parse_date(&params.start_date)?;
        let last = parse_date(&params.end_date)?;
        google_auth::date_range_end(start, last).map_err(display_error)?;
        let _guard = self.credentials.lock().await;
        google_auth::daily_steps(start, last)
            .await
            .map(|output| output.to_string())
            .map_err(display_error)
    }

    #[tool(
        name = "daily_activity",
        description = "Daily distance (meters), active calories (kcal) and total calories (kcal), inclusive dates, all Google Health sources. Missing measurements are null; complete is false today. Active calories are part of total calories; never add them together."
    )]
    #[tracing::instrument(skip(self, params), fields(tool = "daily_activity"))]
    async fn daily_activity(
        &self,
        Parameters(params): Parameters<DailyParams>,
    ) -> std::result::Result<String, String> {
        let start = parse_date(&params.start_date)?;
        let last = parse_date(&params.end_date)?;
        google_auth::date_range_end(start, last).map_err(display_error)?;
        let _guard = self.credentials.lock().await;
        google_auth::daily_activity(start, last)
            .await
            .map(|output| output.to_string())
            .map_err(display_error)
    }

    #[tool(
        name = "sleep",
        description = "Sleep sessions, stages and minute summaries from Google Health, selected by inclusive local WAKE dates. Returns up to 25 source records; follow next_page_token with the same dates. Records may come from different sources; do not sum overlapping sessions."
    )]
    #[tracing::instrument(skip(self, params), fields(tool = "sleep"))]
    async fn sleep(
        &self,
        Parameters(params): Parameters<RecordParams>,
    ) -> std::result::Result<String, String> {
        self.dated_records(RecordKind::Sleep, params).await
    }

    #[tool(
        name = "exercise",
        description = "Exercise sessions selected by inclusive local START dates: type, interval, active duration (protobuf seconds), and available distance/calorie/average-heart-rate summaries. Up to 25 source records; follow next_page_token with the same dates. No GPS routes; do not sum overlapping sessions."
    )]
    #[tracing::instrument(skip(self, params), fields(tool = "exercise"))]
    async fn exercise(
        &self,
        Parameters(params): Parameters<RecordParams>,
    ) -> std::result::Result<String, String> {
        self.dated_records(RecordKind::Exercise, params).await
    }

    #[tool(
        name = "daily_spo2",
        description = "Daily blood oxygen saturation (SpO2, percent) by inclusive local date, usually computed over sleep. lower/upper_bound_percent are the API's documented confidence bounds, not the lowest or highest reading. Days without a record are absent. Up to 25 source records; follow next_page_token with the same dates; do not average records from different sources."
    )]
    #[tracing::instrument(skip(self, params), fields(tool = "daily_spo2"))]
    async fn daily_spo2(
        &self,
        Parameters(params): Parameters<RecordParams>,
    ) -> std::result::Result<String, String> {
        self.dated_records(RecordKind::DailyOxygenSaturation, params)
            .await
    }

    #[tool(
        name = "heart_rate",
        description = "Heart rate samples (bpm) within an exact [start_time, end_time) RFC3339 interval, e.g. an exercise session. Up to 1000 source samples; follow next_page_token with the same interval. Does not infer exercise context, resting heart rate or Xiaomi provenance."
    )]
    #[tracing::instrument(skip(self, params), fields(tool = "heart_rate"))]
    async fn heart_rate(
        &self,
        Parameters(params): Parameters<HeartRateParams>,
    ) -> std::result::Result<String, String> {
        let start = DateTime::parse_from_rfc3339(&params.start_time)
            .map_err(|_| "start_time must be RFC3339 with an offset".to_owned())?;
        let end = DateTime::parse_from_rfc3339(&params.end_time)
            .map_err(|_| "end_time must be RFC3339 with an offset".to_owned())?;
        if end <= start || end > Utc::now() || end - start > chrono::Duration::days(14) {
            return Err(
                "interval must be positive, at most 14 days, and end at or before now".into(),
            );
        }
        let field = "heart_rate.sample_time.physical_time";
        let filter = format!(
            "{field} >= \"{}\" AND {field} < \"{}\"",
            start.to_rfc3339(),
            end.to_rfc3339()
        );
        let _guard = self.credentials.lock().await;
        google_auth::records(RecordKind::HeartRate, &filter, params.page_token.as_deref())
            .await
            .map(|output| output.to_string())
            .map_err(display_error)
    }

    #[tool(
        name = "status",
        description = "Cached Google Health connection state; no health values and no network access."
    )]
    #[tracing::instrument(skip(self), fields(tool = "status"))]
    async fn status(&self) -> std::result::Result<String, String> {
        let _guard = self.credentials.lock().await;
        google_auth::cached_status()
            .map(|output| output.to_string())
            .map_err(display_error)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for HealthMcpServer {}

pub(crate) async fn serve(
    listener: tokio::net::TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    use rmcp::transport::streamable_http_server::{
        session::local::LocalSessionManager, StreamableHttpService,
    };

    let server = HealthMcpServer::new();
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
    use rmcp::{
        model::{CallToolRequestParams, ClientInfo},
        transport::StreamableHttpClientTransport,
        ServiceExt,
    };
    use serde_json::json;

    #[tokio::test]
    async fn serves_daily_and_status_and_rejects_bad_dates() -> Result<()> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let url = format!("http://{}/mcp", listener.local_addr()?);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve(listener, async {
            let _ = shutdown_rx.await;
        }));
        let client = ClientInfo::default()
            .serve(StreamableHttpClientTransport::from_uri(url))
            .await?;

        let mut names: Vec<_> = client
            .list_all_tools()
            .await?
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "daily",
                "daily_activity",
                "daily_spo2",
                "exercise",
                "heart_rate",
                "sleep",
                "status"
            ]
        );

        // Rejected before any credential or network access.
        let result = client
            .call_tool(
                CallToolRequestParams::new("daily").with_arguments(
                    json!({"start_date": "2026/10/01", "end_date": "2026-10-02"})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
            )
            .await?;
        assert_eq!(result.is_error, Some(true));

        for (tool, arguments) in [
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
        ] {
            let result = client
                .call_tool(
                    CallToolRequestParams::new(tool)
                        .with_arguments(arguments.as_object().unwrap().clone()),
                )
                .await?;
            assert_eq!(result.is_error, Some(true), "{tool} accepted invalid input");
        }

        client.cancel().await?;
        let _ = shutdown_tx.send(());
        server.await??;
        Ok(())
    }
}
