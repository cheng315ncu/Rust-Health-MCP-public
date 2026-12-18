//! Bounded, read-only HTTP and the seven-day availability probe. No DB access.

use std::{collections::BTreeMap, fmt, time::Duration};

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use clap::ValueEnum;
use reqwest::{Client, RequestBuilder, StatusCode};
use rmcp::schemars::{self, JsonSchema};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};

pub(crate) mod data;
pub(crate) use data::{parse_activity, parse_daily_heart_rate, parse_records};

pub(crate) const ACTIVITY_SCOPE: &str =
    "https://www.googleapis.com/auth/googlehealth.activity_and_fitness.readonly";
pub(crate) const SLEEP_SCOPE: &str = "https://www.googleapis.com/auth/googlehealth.sleep.readonly";
pub(crate) const METRICS_SCOPE: &str =
    "https://www.googleapis.com/auth/googlehealth.health_metrics_and_measurements.readonly";
/// Requested together so one consent covers steps, sleep and daily heart metrics.
pub(crate) const SCOPES: [&str; 3] = [ACTIVITY_SCOPE, SLEEP_SCOPE, METRICS_SCOPE];
/// Probed for availability; a parser follows once a real response is seen.
pub(crate) const PROBE_TYPES: [&str; 15] = [
    "sleep",
    "daily-resting-heart-rate",
    "daily-heart-rate-variability",
    "heart-rate-variability",
    "daily-oxygen-saturation",
    "oxygen-saturation",
    "daily-respiratory-rate",
    "respiratory-rate-sleep-summary",
    "weight",
    "height",
    "body-fat",
    "active-minutes",
    "active-zone-minutes",
    "blood-pressure",
    "vo2-max",
];
pub(crate) const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub(crate) const REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";
const API_URL: &str = "https://health.googleapis.com/v4";
const MAX_BODY_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum SourceFamily {
    AllSources,
    GoogleSources,
    GoogleWearables,
}

impl SourceFamily {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::AllSources => "all-sources",
            Self::GoogleSources => "google-sources",
            Self::GoogleWearables => "google-wearables",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum DailyMetric {
    Steps,
    Distance,
    ActiveCalories,
    TotalCalories,
    HeartRate,
}

impl DailyMetric {
    fn data_type(self) -> &'static str {
        match self {
            Self::Steps => "steps",
            Self::Distance => "distance",
            Self::ActiveCalories => "active-energy-burned",
            Self::TotalCalories => "total-calories",
            Self::HeartRate => "heart-rate",
        }
    }

    fn wire_field(self) -> (&'static str, &'static str) {
        match self {
            Self::Steps => ("steps", "countSum"),
            Self::Distance => ("distance", "millimetersSum"),
            Self::ActiveCalories => ("activeEnergyBurned", "kcalSum"),
            Self::TotalCalories => ("totalCalories", "kcalSum"),
            Self::HeartRate => ("heartRate", ""),
        }
    }

    pub(crate) fn max_window_days(self) -> i64 {
        match self {
            Self::TotalCalories | Self::HeartRate => 14,
            Self::Steps | Self::Distance | Self::ActiveCalories => 90,
        }
    }

    pub(crate) fn scope(self) -> &'static str {
        match self {
            Self::HeartRate => METRICS_SCOPE,
            Self::Steps | Self::Distance | Self::ActiveCalories | Self::TotalCalories => {
                ACTIVITY_SCOPE
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum RecordKind {
    Sleep,
    Exercise,
    HeartRate,
    DailyOxygenSaturation,
    Weight,
    Height,
    BodyFat,
}

impl RecordKind {
    pub(crate) fn filter(self, start: impl fmt::Display, end: impl fmt::Display) -> String {
        let field = match self {
            Self::Sleep => "sleep.interval.civil_end_time",
            Self::Exercise => "exercise.interval.civil_start_time",
            Self::DailyOxygenSaturation => "daily_oxygen_saturation.date",
            Self::Weight => "weight.sample_time.civil_time",
            Self::Height => "height.sample_time.civil_time",
            Self::BodyFat => "body_fat.sample_time.civil_time",
            Self::HeartRate => "heart_rate.sample_time.physical_time",
        };
        format!(r#"{field} >= "{start}" AND {field} < "{end}""#)
    }

    fn data_type(self) -> &'static str {
        match self {
            Self::Sleep => "sleep",
            Self::Exercise => "exercise",
            Self::HeartRate => "heart-rate",
            Self::DailyOxygenSaturation => "daily-oxygen-saturation",
            Self::Weight => "weight",
            Self::Height => "height",
            Self::BodyFat => "body-fat",
        }
    }

    fn wire_field(self) -> &'static str {
        match self {
            Self::Sleep => "sleep",
            Self::Exercise => "exercise",
            Self::HeartRate => "heartRate",
            Self::DailyOxygenSaturation => "dailyOxygenSaturation",
            Self::Weight => "weight",
            Self::Height => "height",
            Self::BodyFat => "bodyFat",
        }
    }

    pub(crate) fn scope(self) -> &'static str {
        match self {
            Self::Sleep => SLEEP_SCOPE,
            Self::Exercise => ACTIVITY_SCOPE,
            Self::HeartRate
            | Self::DailyOxygenSaturation
            | Self::Weight
            | Self::Height
            | Self::BodyFat => METRICS_SCOPE,
        }
    }
}

pub(crate) enum HealthQuery<'a> {
    Daily(DailyMetric, NaiveDate, NaiveDate, SourceFamily),
    Records {
        kind: RecordKind,
        filter: &'a str,
        page_token: Option<&'a str>,
        reconciled: bool,
    },
}

impl HealthQuery<'_> {
    pub(crate) fn scope(&self) -> &'static str {
        match self {
            Self::Daily(metric, ..) => metric.scope(),
            Self::Records { kind, .. } => kind.scope(),
        }
    }
}

/// Only static classifications reach stderr; upstream bodies may contain secrets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ApiError {
    Unauthorized,
    InvalidGrant,
    AccountNotLinked,
    PermissionDenied,
    InvalidRequest,
    Transient,
    InvalidResponse,
    Other,
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unauthorized => "UNAUTHORIZED: reconnect with google auth",
            Self::InvalidGrant => "INVALID_GRANT: reconnect with google auth",
            Self::AccountNotLinked => {
                "ACCOUNT_NOT_LINKED: link your account in the Google Health app"
            }
            Self::PermissionDenied => "PERMISSION_DENIED: check granted scopes and Cloud project",
            Self::InvalidRequest => "INVALID_REQUEST: check the client or API request",
            Self::Transient => "TEMPORARY_FAILURE: retry later",
            Self::InvalidResponse => {
                "INVALID_RESPONSE: upstream response does not match the contract"
            }
            Self::Other => "GOOGLE_REQUEST_FAILED",
        })
    }
}

impl std::error::Error for ApiError {}

fn classify(status: StatusCode, body: &[u8]) -> ApiError {
    let value: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    if value.get("error").and_then(Value::as_str) == Some("invalid_grant") {
        return ApiError::InvalidGrant;
    }
    if value["error"]["details"]
        .as_array()
        .is_some_and(|details| details.iter().any(|d| d["reason"] == "ACCOUNT_NOT_LINKED"))
    {
        return ApiError::AccountNotLinked;
    }
    match status {
        StatusCode::UNAUTHORIZED => ApiError::Unauthorized,
        StatusCode::FORBIDDEN => ApiError::PermissionDenied,
        StatusCode::BAD_REQUEST => ApiError::InvalidRequest,
        StatusCode::TOO_MANY_REQUESTS => ApiError::Transient,
        s if s.is_server_error() => ApiError::Transient,
        _ => ApiError::Other,
    }
}

pub(crate) struct GoogleHttp {
    client: Client,
    pub(crate) token_url: String,
    pub(crate) revoke_url: String,
    api_url: String,
}

impl GoogleHttp {
    pub(crate) fn new() -> Result<Self> {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::ACCEPT,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        Ok(Self {
            client: Client::builder()
                .default_headers(headers)
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(30))
                .connect_timeout(Duration::from_secs(10))
                .build()
                .map_err(|_| ApiError::Other)?,
            token_url: TOKEN_URL.into(),
            revoke_url: REVOKE_URL.into(),
            api_url: API_URL.into(),
        })
    }

    #[cfg(test)]
    pub(crate) fn mock(base: &str) -> Result<Self> {
        let mut http = Self::new()?;
        http.token_url = format!("{base}/token");
        http.revoke_url = format!("{base}/revoke");
        http.api_url = base.into();
        Ok(http)
    }

    /// Token exchange/revocation: a single attempt, never retried.
    pub(crate) async fn post_form(
        &self,
        url: &str,
        form: &[(&str, &str)],
    ) -> std::result::Result<Vec<u8>, ApiError> {
        self.send(|| self.client.post(url).form(form), false).await
    }

    /// `build` is called once per attempt; only read-only API calls retry.
    async fn send(
        &self,
        build: impl Fn() -> RequestBuilder,
        retry: bool,
    ) -> std::result::Result<Vec<u8>, ApiError> {
        tokio::time::timeout(Duration::from_secs(90), async {
            for attempt in 0..3 {
                let response = build().send().await;
                let (result, retry_after) = match response {
                    Ok(mut response) => {
                        let status = response.status();
                        let retry_after = response
                            .headers()
                            .get("retry-after")
                            .and_then(|s| s.to_str().ok())
                            .and_then(|s| parse_retry_after(s, Utc::now()));
                        let body = async {
                            let mut body = Vec::new();
                            while let Some(chunk) =
                                response.chunk().await.map_err(|_| ApiError::Transient)?
                            {
                                if body.len() + chunk.len() > MAX_BODY_BYTES {
                                    return Err(ApiError::InvalidResponse);
                                }
                                body.extend_from_slice(&chunk);
                            }
                            Ok(body)
                        }
                        .await;
                        let result = match body {
                            Ok(body) if status.is_success() => Ok(body),
                            Ok(body) => Err(classify(status, &body)),
                            Err(error) => Err(error),
                        };
                        (result, retry_after)
                    }
                    Err(_) => (Err(ApiError::Transient), None),
                };
                if !retry || attempt == 2 || result != Err(ApiError::Transient) {
                    return result;
                }
                let delay = retry_after.unwrap_or(1 << attempt).min(30);
                tokio::time::sleep(Duration::from_secs(delay)).await;
            }
            unreachable!()
        })
        .await
        .unwrap_or(Err(ApiError::Transient))
    }

    pub(crate) fn decode<T: DeserializeOwned>(body: &[u8]) -> std::result::Result<T, ApiError> {
        serde_json::from_slice(body).map_err(|_| ApiError::InvalidResponse)
    }

    pub(crate) async fn identity(&self, token: &str) -> std::result::Result<String, ApiError> {
        let url = format!("{}/users/me/identity", self.api_url);
        let bytes = self
            .send(|| self.client.get(&url).bearer_auth(token), true)
            .await?;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Identity {
            health_user_id: String,
        }
        let identity: Identity = Self::decode(&bytes)?;
        if identity.health_user_id.is_empty() || identity.health_user_id.len() > 256 {
            return Err(ApiError::InvalidResponse);
        }
        Ok(identity.health_user_id)
    }

    /// Newest points of one data type, unparsed: availability evidence only.
    pub(crate) async fn recent_points(
        &self,
        token: &str,
        data_type: &str,
    ) -> std::result::Result<Value, ApiError> {
        let url = format!(
            "{}/users/me/dataTypes/{data_type}/dataPoints?pageSize=7",
            self.api_url
        );
        let bytes = self
            .send(|| self.client.get(&url).bearer_auth(token), true)
            .await?;
        Self::decode(&bytes)
    }

    pub(crate) async fn read_data(
        &self,
        token: &str,
        query: &HealthQuery<'_>,
    ) -> std::result::Result<Vec<u8>, ApiError> {
        match query {
            HealthQuery::Daily(metric, start, end, family) => {
                let body = rollup_request(*metric, *start, *end, *family)
                    .map_err(|_| ApiError::InvalidRequest)?;
                let url = format!(
                    "{}/users/me/dataTypes/{}/dataPoints:dailyRollUp",
                    self.api_url,
                    metric.data_type()
                );
                self.send(
                    || self.client.post(&url).bearer_auth(token).json(&body),
                    true,
                )
                .await
            }
            HealthQuery::Records {
                kind,
                filter,
                page_token,
                reconciled,
            } => {
                let endpoint = if *reconciled {
                    "dataPoints:reconcile"
                } else {
                    "dataPoints"
                };
                let url = format!(
                    "{}/users/me/dataTypes/{}/{endpoint}",
                    self.api_url,
                    kind.data_type()
                );
                let page_size = if matches!(kind, RecordKind::HeartRate) {
                    "1000"
                } else {
                    "25"
                };
                let mut url = reqwest::Url::parse(&url).map_err(|_| ApiError::InvalidRequest)?;
                url.query_pairs_mut()
                    .append_pair("pageSize", page_size)
                    .append_pair("filter", filter);
                if *reconciled {
                    url.query_pairs_mut().append_pair(
                        "dataSourceFamily",
                        "users/me/dataSourceFamilies/all-sources",
                    );
                }
                if let Some(token) = page_token {
                    url.query_pairs_mut().append_pair("pageToken", token);
                }
                // `list` on sleep rejects an explicit dataSourceFamily; `reconcile` uses all-sources.
                self.send(|| self.client.get(url.clone()).bearer_auth(token), true)
                    .await
            }
        }
    }
}

fn parse_retry_after(value: &str, now: DateTime<Utc>) -> Option<u64> {
    let trimmed = value.trim();
    if let Ok(seconds) = trimmed.parse::<u64>() {
        return Some(seconds);
    }
    let date = DateTime::parse_from_rfc2822(trimmed).ok()?;
    Some(u64::try_from(date.timestamp().saturating_sub(now.timestamp())).unwrap_or(0))
}

fn civil(date: NaiveDate) -> Value {
    json!({"date": {"year": date.year(), "month": date.month(), "day": date.day()},
           "time": {"hours": 0, "minutes": 0, "seconds": 0, "nanos": 0}})
}

fn rollup_request(
    metric: DailyMetric,
    start: NaiveDate,
    end: NaiveDate,
    family: SourceFamily,
) -> Result<Value> {
    let max_days = metric.max_window_days();
    if end <= start || (end - start).num_days() > max_days {
        bail!("rollup range must contain 1 to {max_days} civil days");
    }
    Ok(
        json!({"range": {"start": civil(start), "end": civil(end)}, "windowSizeDays": 1,
              "dataSourceFamily": format!("users/me/dataSourceFamilies/{}", family.name())}),
    )
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct DaySteps {
    pub(crate) date: NaiveDate,
    pub(crate) steps: Option<i64>,
    pub(crate) presence: &'static str,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RollupResponse {
    // Protobuf JSON may omit an empty repeated field.
    #[serde(default)]
    rollup_data_points: Vec<RollupPoint>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RollupPoint {
    civil_start_time: CivilTime,
    civil_end_time: CivilTime,
    steps: Option<StepsValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StepsValue {
    count_sum: Option<String>,
}

#[derive(Deserialize)]
struct CivilTime {
    date: CivilDate,
    #[serde(default)]
    time: ClockTime,
}

#[derive(Default, Deserialize)]
struct ClockTime {
    #[serde(default)]
    hours: u32,
    #[serde(default)]
    minutes: u32,
    #[serde(default)]
    seconds: u32,
    #[serde(default)]
    nanos: u32,
}

#[derive(Deserialize)]
struct CivilDate {
    year: i32,
    month: u32,
    day: u32,
}

impl CivilTime {
    fn midnight_date(&self) -> Result<NaiveDate> {
        if self.time.hours != 0
            || self.time.minutes != 0
            || self.time.seconds != 0
            || self.time.nanos != 0
        {
            bail!("non-midnight daily bucket");
        }
        NaiveDate::from_ymd_opt(self.date.year, self.date.month, self.date.day)
            .filter(|d| (1..=9999).contains(&d.year()))
            .context("invalid civil date")
    }
}

pub(crate) fn parse_steps(bytes: &[u8], start: NaiveDate, end: NaiveDate) -> Result<Vec<DaySteps>> {
    let response: RollupResponse = GoogleHttp::decode(bytes)?;
    if response.next_page_token.is_some() {
        bail!("unexpected daily rollup pagination; probe is incomplete");
    }
    let mut days = BTreeMap::new();
    for point in response.rollup_data_points {
        let date = point.civil_start_time.midnight_date()?;
        let bucket_end = point.civil_end_time.midnight_date()?;
        if date < start
            || date >= end
            || date.succ_opt() != Some(bucket_end)
            || days.contains_key(&date)
        {
            bail!("invalid or duplicate daily bucket");
        }
        let steps = match point.steps {
            // A present protobuf steps message may omit its default countSum=0.
            Some(steps) => Some(match steps.count_sum {
                Some(s) => s
                    .parse::<i64>()
                    .ok()
                    .filter(|&n| n >= 0)
                    .context("invalid steps count")?,
                None => 0,
            }),
            None => None,
        };
        days.insert(date, steps);
    }
    let mut rows = Vec::new();
    let mut date = start;
    while date < end {
        let steps = days.remove(&date).flatten();
        rows.push(DaySteps {
            date,
            steps,
            presence: match steps {
                None => "no_observation",
                Some(0) => "true_zero",
                Some(_) => "observed",
            },
        });
        date = date.succ_opt().context("date overflow")?;
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stalled_and_truncated_responses_are_transient_and_client_recovers() -> Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let http = GoogleHttp::mock(&url)?;
        let server = tokio::spawn(async move {
            let (_stalled, _) = listener.accept().await?;
            for body in ["x", "ok", "ok"] {
                let (mut socket, _) = listener.accept().await?;
                let mut headers = BufReader::new(&mut socket).lines();
                while headers.next_line().await?.is_some_and(|s| !s.is_empty()) {}
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n")
                    .await?;
                socket.write_all(body.as_bytes()).await?;
                socket.shutdown().await?;
            }
            Ok::<_, std::io::Error>(())
        });
        let stalled = http
            .send(
                || http.client.get(&url).timeout(Duration::from_secs(1)),
                false,
            )
            .await;
        assert_eq!(stalled, Err(ApiError::Transient));
        let get = || http.client.get(&url).timeout(Duration::from_secs(3));
        assert_eq!(http.send(get, false).await, Err(ApiError::Transient));
        assert_eq!(http.send(get, true).await?, b"ok");
        // The peer closed the idle keep-alive socket. A later read must reconnect.
        assert_eq!(http.send(get, true).await?, b"ok");
        server.await??;
        Ok(())
    }

    #[test]
    fn wire_buckets_preserve_zero_unknown_and_order() -> Result<()> {
        let start = NaiveDate::from_ymd_opt(2026, 9, 30).unwrap();
        let end = NaiveDate::from_ymd_opt(2026, 10, 3).unwrap();
        let body = br#"{"rollupDataPoints":[
            {"civilStartTime":{"date":{"year":2026,"month":10,"day":1}},"civilEndTime":{"date":{"year":2026,"month":10,"day":2}},"steps":{}},
            {"civilStartTime":{"date":{"year":2026,"month":9,"day":30}},"civilEndTime":{"date":{"year":2026,"month":10,"day":1}},"steps":{"countSum":"1234"}}
        ]}"#;
        let days = parse_steps(body, start, end)?;
        assert_eq!(days.len(), 3);
        assert_eq!(days[0].steps, Some(1234));
        assert_eq!(days[1].presence, "true_zero");
        assert_eq!(days[2].steps, None);
        let request = rollup_request(DailyMetric::Steps, start, end, SourceFamily::AllSources)?;
        assert_eq!(request["range"]["end"]["date"]["day"], 3);
        assert!(rollup_request(
            DailyMetric::TotalCalories,
            start,
            start + chrono::Duration::days(15),
            SourceFamily::AllSources
        )
        .is_err());
        assert!(rollup_request(
            DailyMetric::Steps,
            start,
            start + chrono::Duration::days(90),
            SourceFamily::AllSources
        )
        .is_ok());
        assert!(rollup_request(
            DailyMetric::Steps,
            start,
            start + chrono::Duration::days(91),
            SourceFamily::AllSources
        )
        .is_err());
        assert!(rollup_request(
            DailyMetric::HeartRate,
            start,
            start + chrono::Duration::days(14),
            SourceFamily::AllSources
        )
        .is_ok());
        assert!(rollup_request(
            DailyMetric::HeartRate,
            start,
            start + chrono::Duration::days(15),
            SourceFamily::AllSources
        )
        .is_err());
        assert_eq!(DailyMetric::HeartRate.scope(), METRICS_SCOPE);
        Ok(())
    }

    #[test]
    fn cross_year_and_window_boundary_buckets() -> Result<()> {
        let start = NaiveDate::from_ymd_opt(2025, 12, 31).unwrap();
        let end = NaiveDate::from_ymd_opt(2026, 1, 3).unwrap();
        let body = json!({"rollupDataPoints":[
            {"civilStartTime":{"date":{"year":2025,"month":12,"day":31}},"civilEndTime":{"date":{"year":2026,"month":1,"day":1}},"steps":{"countSum":"500"}},
            {"civilStartTime":{"date":{"year":2026,"month":1,"day":2}},"civilEndTime":{"date":{"year":2026,"month":1,"day":3}},"steps":{"countSum":"0"}}
        ]});
        let days = parse_steps(&serde_json::to_vec(&body).unwrap(), start, end)?;
        assert_eq!(days.len(), 3);
        assert_eq!(days[0].date, start);
        assert_eq!(days[0].steps, Some(500));
        // Missing bucket inside the window stays unknown, never zero.
        assert_eq!(days[1].date.year(), 2026);
        assert_eq!(days[1].steps, None);
        assert_eq!(days[2].presence, "true_zero");
        // Bucket starts before the window: truncated at the left edge, rejected.
        let truncated = json!({"rollupDataPoints":[
            {"civilStartTime":{"date":{"year":2025,"month":12,"day":30}},"civilEndTime":{"date":{"year":2025,"month":12,"day":31}},"steps":{"countSum":"1"}}
        ]});
        assert!(parse_steps(&serde_json::to_vec(&truncated).unwrap(), start, end).is_err());
        // Non-consecutive civil bucket (end != start + 1 day) is rejected.
        let gap = json!({"rollupDataPoints":[
            {"civilStartTime":{"date":{"year":2025,"month":12,"day":31}},"civilEndTime":{"date":{"year":2026,"month":1,"day":2}},"steps":{"countSum":"1"}}
        ]});
        assert!(parse_steps(&serde_json::to_vec(&gap).unwrap(), start, end).is_err());
        // Bucket at or beyond the exclusive end is rejected.
        let past_end = json!({"rollupDataPoints":[
            {"civilStartTime":{"date":{"year":2026,"month":1,"day":3}},"civilEndTime":{"date":{"year":2026,"month":1,"day":4}},"steps":{"countSum":"1"}}
        ]});
        assert!(parse_steps(&serde_json::to_vec(&past_end).unwrap(), start, end).is_err());
        Ok(())
    }

    #[test]
    fn malformed_response_is_not_empty_success() {
        let start = NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
        let end = start.succ_opt().unwrap();
        for body in [
            "null",
            "{\"dataPoints\":[] ,\"rollupDataPoints\":null}",
            "{\"nextPageToken\":\"unexpected\"}",
        ] {
            assert!(parse_steps(body.as_bytes(), start, end).is_err());
        }
        for count in ["-1", "9223372036854775808", "secret-not-a-number"] {
            let body = json!({"rollupDataPoints":[{"civilStartTime":civil(start),"civilEndTime":civil(end),"steps":{"countSum":count}}]});
            assert!(parse_steps(&serde_json::to_vec(&body).unwrap(), start, end).is_err());
        }
    }

    #[test]
    fn error_classification_never_exposes_upstream_message() {
        let err = classify(
            StatusCode::BAD_REQUEST,
            br#"{"error":{"message":"SECRET","details":[{"reason":"ACCOUNT_NOT_LINKED"}]}}"#,
        );
        assert_eq!(err, ApiError::AccountNotLinked);
        assert!(!err.to_string().contains("SECRET"));
        assert_eq!(
            classify(
                StatusCode::BAD_REQUEST,
                br#"{"error":"invalid_grant","error_description":"SECRET"}"#
            ),
            ApiError::InvalidGrant
        );
    }

    #[test]
    fn retry_after_parses_seconds_and_http_dates() {
        let now = DateTime::parse_from_rfc3339("2026-11-27T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(parse_retry_after(" 12 ", now), Some(12));
        assert_eq!(
            parse_retry_after("Fri, 27 Nov 2026 12:00:25 GMT", now),
            Some(25)
        );
        assert_eq!(
            parse_retry_after("Fri, 27 Nov 2026 11:59:50 GMT", now),
            Some(0)
        );
        assert_eq!(parse_retry_after("not-a-date", now), None);
    }
}
