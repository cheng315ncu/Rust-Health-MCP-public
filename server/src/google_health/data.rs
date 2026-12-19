//! Projections for MCP responses: no account IDs, source IDs or raw metadata.
use super::*;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListResponse {
    #[serde(default)]
    data_points: Vec<Value>,
    next_page_token: Option<String>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all(deserialize = "camelCase"))]
pub(crate) struct Interval {
    pub(crate) start_time: String,
    pub(crate) end_time: String,
    start_utc_offset: Option<String>,
    pub(crate) end_utc_offset: Option<String>,
}

impl Interval {
    fn validate(&self) -> Result<()> {
        let start = DateTime::parse_from_rfc3339(&self.start_time)?;
        let end = DateTime::parse_from_rfc3339(&self.end_time)?;
        if start >= end {
            bail!("invalid interval");
        }
        Ok(())
    }
}

// Protobuf int64 values are strings. Missing optional measurements stay null.
fn optional_count<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<i64>, D::Error> {
    let value = Option::<String>::deserialize(deserializer)?;
    value
        .map(|value| {
            value
                .parse::<i64>()
                .ok()
                .filter(|n| *n >= 0)
                .ok_or_else(|| serde::de::Error::custom("invalid nonnegative count"))
        })
        .transpose()
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all(deserialize = "camelCase"))]
pub(crate) struct Sleep {
    pub(crate) interval: Interval,
    #[serde(rename = "type")]
    sleep_type: Option<String>,
    #[serde(default)]
    stages: Vec<SleepStage>,
    pub(crate) summary: Option<SleepSummary>,
    pub(crate) metadata: Option<SleepMetadata>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all(deserialize = "camelCase"))]
struct SleepStage {
    #[serde(flatten)]
    interval: Interval,
    #[serde(rename = "type")]
    stage_type: String,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all(deserialize = "camelCase"))]
pub(crate) struct SleepMetadata {
    processed: Option<bool>,
    pub(crate) main_sleep: Option<bool>,
    nap: Option<bool>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all(deserialize = "camelCase"))]
pub(crate) struct SleepSummary {
    #[serde(default, deserialize_with = "optional_count")]
    pub(crate) minutes_in_sleep_period: Option<i64>,
    #[serde(default, deserialize_with = "optional_count")]
    pub(crate) minutes_asleep: Option<i64>,
    #[serde(default, deserialize_with = "optional_count")]
    pub(crate) minutes_awake: Option<i64>,
    #[serde(default, deserialize_with = "optional_count")]
    minutes_to_fall_asleep: Option<i64>,
    #[serde(default, deserialize_with = "optional_count")]
    minutes_after_wake_up: Option<i64>,
    #[serde(default)]
    stages_summary: Vec<StageSummary>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
struct StageSummary {
    #[serde(rename = "type")]
    stage_type: String,
    #[serde(default, deserialize_with = "optional_count")]
    minutes: Option<i64>,
    #[serde(default, deserialize_with = "optional_count")]
    count: Option<i64>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all(deserialize = "camelCase"))]
pub(crate) struct Exercise {
    interval: Interval,
    exercise_type: String,
    display_name: Option<String>,
    active_duration: Option<String>,
    metrics_summary: Option<ExerciseSummary>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all(deserialize = "camelCase"))]
struct ExerciseSummary {
    calories_kcal: Option<f64>,
    distance_millimeters: Option<f64>,
    #[serde(default, deserialize_with = "optional_count")]
    steps: Option<i64>,
    #[serde(default, deserialize_with = "optional_count")]
    average_heart_rate_beats_per_minute: Option<i64>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all(deserialize = "camelCase"))]
pub(crate) struct HeartRate {
    sample_time: SampleTime,
    #[serde(default, deserialize_with = "optional_count")]
    beats_per_minute: Option<i64>,
}

/// Bounds are passed through as named by the API, which documents them as a
/// confidence interval; they are not presented as sample minimum or maximum.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DailyOxygenSaturation {
    date: CivilDate,
    average_percentage: Option<f64>,
    lower_bound_percentage: Option<f64>,
    upper_bound_percentage: Option<f64>,
    standard_deviation_percentage: Option<f64>,
}

impl DailyOxygenSaturation {
    fn project(self) -> Result<Oxygen> {
        let date = NaiveDate::from_ymd_opt(self.date.year, self.date.month, self.date.day)
            .context("invalid civil date")?;
        let percent = |value: Option<f64>| {
            value.map_or(Ok(None), |v| {
                if v.is_finite() && (0.0..=100.0).contains(&v) {
                    Ok(Some(v))
                } else {
                    Err(anyhow::anyhow!("invalid percentage"))
                }
            })
        };
        let average = percent(self.average_percentage)?
            .filter(|v| *v > 0.0)
            .context("missing average SpO2")?;
        let (lower, upper) = (
            percent(self.lower_bound_percentage)?,
            percent(self.upper_bound_percentage)?,
        );
        if lower.is_some_and(|l| l > average) || upper.is_some_and(|u| u < average) {
            bail!("SpO2 bounds do not contain the average");
        }
        Ok(Oxygen {
            date,
            average_percent: average,
            lower_bound_percent: lower,
            upper_bound_percent: upper,
            standard_deviation_percent: percent(self.standard_deviation_percentage)?,
        })
    }
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all(deserialize = "camelCase"))]
pub(crate) struct SampleTime {
    physical_time: String,
    utc_offset: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WeightRecord {
    sample_time: SampleTime,
    weight_grams: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HeightRecord {
    sample_time: SampleTime,
    #[serde(default, deserialize_with = "optional_count")]
    height_millimeters: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BodyFatRecord {
    sample_time: SampleTime,
    percentage: f64,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Oxygen {
    date: NaiveDate,
    average_percent: f64,
    lower_bound_percent: Option<f64>,
    upper_bound_percent: Option<f64>,
    standard_deviation_percent: Option<f64>,
}

#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
pub(crate) enum BodyMeasurement {
    Weight {
        sample_time: SampleTime,
        weight_kg: f64,
    },
    Height {
        sample_time: SampleTime,
        height_cm: f64,
    },
    BodyFat {
        sample_time: SampleTime,
        body_fat_percent: f64,
    },
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct RecordPage<T> {
    source: &'static str,
    pub(crate) records: Vec<T>,
    pub(crate) has_more: bool,
    pub(crate) next_page_token: Option<String>,
}

pub(crate) trait Record: Sized {
    fn parse(kind: RecordKind, payload: Value) -> Result<Self>;
}

impl Record for Sleep {
    fn parse(_: RecordKind, payload: Value) -> Result<Self> {
        let sleep: Sleep = serde_json::from_value(payload)?;
        sleep.interval.validate()?;
        for stage in &sleep.stages {
            stage.interval.validate()?;
            if DateTime::parse_from_rfc3339(&stage.interval.start_time)?
                < DateTime::parse_from_rfc3339(&sleep.interval.start_time)?
                || DateTime::parse_from_rfc3339(&stage.interval.end_time)?
                    > DateTime::parse_from_rfc3339(&sleep.interval.end_time)?
            {
                bail!("sleep stage outside session");
            }
        }
        Ok(sleep)
    }
}

impl Record for Exercise {
    fn parse(_: RecordKind, payload: Value) -> Result<Self> {
        let exercise: Exercise = serde_json::from_value(payload)?;
        exercise.interval.validate()?;
        if let Some(duration) = &exercise.active_duration {
            let seconds = duration
                .strip_suffix('s')
                .and_then(|s| s.parse::<f64>().ok());
            if !seconds.is_some_and(|s| s.is_finite() && s >= 0.0) {
                bail!("invalid active duration");
            }
        }
        if let Some(metrics) = &exercise.metrics_summary {
            for value in [metrics.calories_kcal, metrics.distance_millimeters]
                .into_iter()
                .flatten()
            {
                if !value.is_finite() || value < 0.0 {
                    bail!("invalid exercise measurement");
                }
            }
        }
        Ok(exercise)
    }
}

impl Record for HeartRate {
    fn parse(_: RecordKind, payload: Value) -> Result<Self> {
        let heart_rate: HeartRate = serde_json::from_value(payload)?;
        DateTime::parse_from_rfc3339(&heart_rate.sample_time.physical_time)?;
        if !heart_rate.beats_per_minute.is_some_and(|n| n > 0) {
            bail!("missing or invalid heart rate");
        }
        Ok(heart_rate)
    }
}

impl Record for Oxygen {
    fn parse(_: RecordKind, payload: Value) -> Result<Self> {
        serde_json::from_value::<DailyOxygenSaturation>(payload)?.project()
    }
}

impl Record for BodyMeasurement {
    fn parse(kind: RecordKind, payload: Value) -> Result<Self> {
        Ok(match kind {
            RecordKind::Weight => {
                let weight: WeightRecord = serde_json::from_value(payload)?;
                DateTime::parse_from_rfc3339(&weight.sample_time.physical_time)?;
                if !(weight.weight_grams > 0.0 && weight.weight_grams <= 1_000_000.0) {
                    bail!("invalid weight");
                }
                Self::Weight {
                    sample_time: weight.sample_time,
                    weight_kg: weight.weight_grams / 1000.0,
                }
            }
            RecordKind::Height => {
                let height: HeightRecord = serde_json::from_value(payload)?;
                DateTime::parse_from_rfc3339(&height.sample_time.physical_time)?;
                let mm = height
                    .height_millimeters
                    .filter(|mm| (1..=3000).contains(mm))
                    .context("missing or invalid height")?;
                Self::Height {
                    sample_time: height.sample_time,
                    height_cm: mm as f64 / 10.0,
                }
            }
            RecordKind::BodyFat => {
                let body_fat: BodyFatRecord = serde_json::from_value(payload)?;
                DateTime::parse_from_rfc3339(&body_fat.sample_time.physical_time)?;
                if !body_fat.percentage.is_finite() || !(0.0..=100.0).contains(&body_fat.percentage)
                {
                    bail!("invalid body fat percentage");
                }
                Self::BodyFat {
                    sample_time: body_fat.sample_time,
                    body_fat_percent: body_fat.percentage,
                }
            }

            _ => bail!("invalid body metric"),
        })
    }
}

pub(crate) fn parse_records<T: Record>(
    bytes: &[u8],
    kind: RecordKind,
) -> std::result::Result<RecordPage<T>, ApiError> {
    parse_records_inner(bytes, kind).map_err(|_| ApiError::InvalidResponse)
}

fn parse_records_inner<T: Record>(bytes: &[u8], kind: RecordKind) -> Result<RecordPage<T>> {
    let response: ListResponse = GoogleHttp::decode(bytes)?;
    let limit = if matches!(kind, RecordKind::HeartRate) {
        1000
    } else {
        25
    };
    if response.data_points.len() > limit
        || response
            .next_page_token
            .as_ref()
            .is_some_and(|t| t.len() > 4096)
    {
        bail!("invalid list page");
    }
    let mut records = Vec::new();
    for mut point in response.data_points {
        let payload = point
            .get_mut(kind.wire_field())
            .context("missing record payload")?
            .take();
        records.push(T::parse(kind, payload)?);
    }
    let next_page_token = response.next_page_token.filter(|t| !t.is_empty());
    Ok(RecordPage {
        source: "google-health",
        records,
        has_more: next_page_token.is_some(),
        next_page_token,
    })
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Activity {
    pub(crate) date: NaiveDate,
    pub(crate) distance_meters: Option<f64>,
    pub(crate) active_calories_kcal: Option<f64>,
    pub(crate) total_calories_kcal: Option<f64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct DayHeartRate {
    pub(crate) date: NaiveDate,
    pub(crate) avg_bpm: Option<f64>,
    pub(crate) min_bpm: Option<f64>,
    pub(crate) max_bpm: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HeartRateRollupValue {
    beats_per_minute_avg: Option<f64>,
    beats_per_minute_min: Option<f64>,
    beats_per_minute_max: Option<f64>,
}

fn parse_rollup_map(
    response: Value,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<BTreeMap<NaiveDate, Value>> {
    let points = response
        .get("rollupDataPoints")
        .cloned()
        .unwrap_or(json!([]));
    let points = points.as_array().context("invalid daily rollup")?;
    if !response.is_object() || response.get("nextPageToken").is_some_and(|v| v != "") {
        bail!("incomplete daily rollup");
    }
    let mut days = BTreeMap::new();
    for point in points {
        let civil_start: CivilTime = serde_json::from_value(point["civilStartTime"].clone())?;
        let civil_end: CivilTime = serde_json::from_value(point["civilEndTime"].clone())?;
        let date = civil_start.midnight_date()?;
        if date < start
            || date >= end
            || date.succ_opt() != Some(civil_end.midnight_date()?)
            || days.contains_key(&date)
        {
            bail!("invalid or duplicate daily bucket");
        }
        days.insert(date, point.clone());
    }
    Ok(days)
}

/// Return daily values in meters or kcal, preserving absent buckets as null.
pub(crate) fn parse_activity(
    bytes: &[u8],
    metric: DailyMetric,
    start: NaiveDate,
    end: NaiveDate,
) -> std::result::Result<Vec<Option<f64>>, ApiError> {
    parse_activity_inner(GoogleHttp::decode(bytes)?, metric, start, end)
        .map_err(|_| ApiError::InvalidResponse)
}

fn parse_activity_inner(
    response: Value,
    metric: DailyMetric,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<Vec<Option<f64>>> {
    let (field, sum_field) = metric.wire_field();
    let mut points = parse_rollup_map(response, start, end)?;
    let mut days = BTreeMap::new();
    for (date, point) in points.iter_mut() {
        let value = match point.get(field) {
            None => None,
            Some(payload) => {
                if !payload.is_object() {
                    bail!("invalid metric");
                }
                let value = match payload.get(sum_field) {
                    None => 0.0, // Present protobuf message with omitted default scalar.
                    Some(value) if matches!(metric, DailyMetric::Distance) => {
                        value
                            .as_str()
                            .and_then(|s| s.parse::<i64>().ok())
                            .filter(|n| *n >= 0)
                            .context("invalid distance")? as f64
                            / 1000.0
                    }
                    Some(value) => value
                        .as_f64()
                        .filter(|n| n.is_finite() && *n >= 0.0)
                        .context("invalid calories")?,
                };
                Some(value)
            }
        };
        days.insert(*date, value);
    }
    Ok((0..(end - start).num_days())
        .map(|day| {
            days.remove(&(start + chrono::Duration::days(day)))
                .flatten()
        })
        .collect())
}

pub(crate) fn parse_daily_heart_rate(
    bytes: &[u8],
    start: NaiveDate,
    end: NaiveDate,
) -> std::result::Result<Vec<DayHeartRate>, ApiError> {
    parse_daily_heart_rate_inner(GoogleHttp::decode(bytes)?, start, end)
        .map_err(|_| ApiError::InvalidResponse)
}

fn parse_daily_heart_rate_inner(
    response: Value,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<Vec<DayHeartRate>> {
    let mut points = parse_rollup_map(response, start, end)?;
    let mut rows = Vec::new();
    for day in 0..(end - start).num_days() {
        let date = start + chrono::Duration::days(day);
        let (avg_bpm, min_bpm, max_bpm) = match points
            .remove(&date)
            .and_then(|mut p| p.get_mut("heartRate").map(Value::take))
        {
            None => (None, None, None),
            Some(payload) => {
                let hr: HeartRateRollupValue = serde_json::from_value(payload)?;
                // Protobuf JSON omits default 0 doubles, so an empty object or a
                // 0 means "no data that day", not a malformed response.
                let valid = |v: Option<f64>| match v {
                    None | Some(0.0) => Ok(None),
                    Some(n) if n.is_finite() && n > 0.0 => Ok(Some(n)),
                    Some(_) => Err(anyhow::anyhow!("invalid heart rate rollup")),
                };
                let avg = valid(hr.beats_per_minute_avg)?;
                let min = valid(hr.beats_per_minute_min)?;
                let max = valid(hr.beats_per_minute_max)?;
                if min.zip(avg).is_some_and(|(lo, a)| lo > a)
                    || max.zip(avg).is_some_and(|(hi, a)| hi < a)
                    || min.zip(max).is_some_and(|(lo, hi)| lo > hi)
                {
                    bail!("inconsistent heart rate bounds");
                }
                (avg, min, max)
            }
        };
        rows.push(DayHeartRate {
            date,
            avg_bpm,
            min_bpm,
            max_bpm,
        });
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_records(bytes: &[u8], kind: RecordKind) -> std::result::Result<Value, ApiError> {
        Ok(match kind {
            RecordKind::Sleep => json!(super::parse_records::<Sleep>(bytes, kind)?),
            RecordKind::Exercise => json!(super::parse_records::<Exercise>(bytes, kind)?),
            RecordKind::HeartRate => json!(super::parse_records::<HeartRate>(bytes, kind)?),
            RecordKind::DailyOxygenSaturation => {
                json!(super::parse_records::<Oxygen>(bytes, kind)?)
            }
            RecordKind::Weight | RecordKind::Height | RecordKind::BodyFat => {
                json!(super::parse_records::<BodyMeasurement>(bytes, kind)?)
            }
        })
    }

    fn interval() -> Value {
        json!({"startTime":"2026-10-10T17:00:00Z", "endTime":"2026-10-11T01:00:00Z",
            "startUtcOffset":"28800s", "endUtcOffset":"28800s"})
    }

    fn page(field: &str, payload: Value) -> Vec<u8> {
        serde_json::to_vec(
            &json!({"dataPoints":[{"name":"PRIVATE_ID", "dataSource":{"name":"PRIVATE_SOURCE"},
            field:payload}], "nextPageToken":"next-page"}),
        )
        .unwrap()
    }

    #[test]
    fn sleep_keeps_stages_and_unknown_minutes_without_identifiers() {
        let payload = json!({"interval":interval(), "type":"STAGES", "metadata":{"processed":true,"externalId":"PRIVATE_ID","mainSleep":true},
            "summary":{"minutesAsleep":"420","minutesAwake":"0","stagesSummary":[{"type":"REM","minutes":"90","count":"2"}]},
            "stages":[{"startTime":"2026-10-10T17:00:00Z","endTime":"2026-10-10T18:00:00Z","type":"DEEP","externalId":"PRIVATE_ID"}]});
        let output = parse_records(&page("sleep", payload.clone()), RecordKind::Sleep).unwrap();
        assert_eq!(output["records"][0]["summary"]["minutes_asleep"], 420);
        assert_eq!(output["records"][0]["summary"]["minutes_awake"], 0);
        assert!(output["records"][0]["summary"]["minutes_to_fall_asleep"].is_null());
        assert_eq!(output["records"][0]["stages"][0]["type"], "DEEP");
        assert_eq!(output["records"][0]["metadata"]["processed"], true);
        assert_eq!(output["has_more"], true);
        assert_eq!(output["next_page_token"], "next-page");
        assert!(!output.to_string().contains("PRIVATE"));
        let mut invalid = payload;
        invalid["stages"][0]["endTime"] = json!("2026-10-12T00:00:00Z");
        assert_eq!(
            parse_records(&page("sleep", invalid), RecordKind::Sleep),
            Err(ApiError::InvalidResponse)
        );
    }

    #[test]
    fn exercise_and_heart_rate_project_metrics_and_reject_invalid_samples() {
        let payload = json!({"interval":interval(), "exerciseType":"WALKING", "displayName":"Walking", "activeDuration":"123.5s",
            "metricsSummary":{"caloriesKcal":42.5,"distanceMillimeters":1234500,"steps":"1700","averageHeartRateBeatsPerMinute":"95"},
            "exerciseMetadata":{"externalId":"PRIVATE_ID"}});
        let output =
            parse_records(&page("exercise", payload.clone()), RecordKind::Exercise).unwrap();
        assert_eq!(
            output["records"][0]["metrics_summary"]["average_heart_rate_beats_per_minute"],
            95
        );
        assert_eq!(
            output["records"][0]["metrics_summary"]["distance_millimeters"],
            1234500.0
        );
        assert!(!output.to_string().contains("PRIVATE"));
        let mut invalid = payload;
        invalid["metricsSummary"]["caloriesKcal"] = json!(-1);
        assert!(parse_records(&page("exercise", invalid), RecordKind::Exercise).is_err());
        let sample = json!({"sampleTime":{"physicalTime":"2026-10-10T17:01:00Z","utcOffset":"28800s"},"beatsPerMinute":"72","metadata":{"externalId":"PRIVATE_ID"}});
        let output =
            parse_records(&page("heartRate", sample.clone()), RecordKind::HeartRate).unwrap();
        assert_eq!(output["records"][0]["beats_per_minute"], 72);
        assert!(!output.to_string().contains("PRIVATE"));
        for value in [
            json!(null),
            json!("-1"),
            json!("0"),
            json!("9223372036854775808"),
            json!("PRIVATE_SECRET"),
        ] {
            let mut invalid = sample.clone();
            invalid["beatsPerMinute"] = value;
            let error =
                parse_records(&page("heartRate", invalid), RecordKind::HeartRate).unwrap_err();
            assert_eq!(error, ApiError::InvalidResponse);
            assert!(!error.to_string().contains("PRIVATE_SECRET"));
        }
    }

    #[test]
    fn daily_spo2_projects_percentages_and_rejects_impossible_values() {
        let payload = json!({"date":{"year":2026,"month":10,"day":14}, "averagePercentage":96,
            "lowerBoundPercentage":88, "upperBoundPercentage":98, "standardDeviationPercentage":0.7});
        let output = parse_records(
            &page("dailyOxygenSaturation", payload.clone()),
            RecordKind::DailyOxygenSaturation,
        )
        .unwrap();
        let record = &output["records"][0];
        assert_eq!(record["date"], "2026-10-14");
        assert_eq!(record["average_percent"], 96.0);
        assert_eq!(record["lower_bound_percent"], 88.0);
        assert_eq!(record["standard_deviation_percent"], 0.7);
        assert_eq!(output["has_more"], true);
        assert!(!output.to_string().contains("PRIVATE"));
        let mut sparse = payload.clone();
        for field in ["lowerBoundPercentage", "standardDeviationPercentage"] {
            sparse.as_object_mut().unwrap().remove(field);
        }
        let output = parse_records(
            &page("dailyOxygenSaturation", sparse),
            RecordKind::DailyOxygenSaturation,
        )
        .unwrap();
        assert!(output["records"][0]["lower_bound_percent"].is_null());
        assert!(output["records"][0]["standard_deviation_percent"].is_null());
        for (field, value) in [
            ("averagePercentage", json!(null)),
            ("averagePercentage", json!(0)),
            ("averagePercentage", json!(101)),
            ("averagePercentage", json!("PRIVATE_SECRET")),
            ("lowerBoundPercentage", json!(97)),
            ("upperBoundPercentage", json!(-1)),
            ("date", json!({"year":2026,"month":2,"day":30})),
        ] {
            let mut invalid = payload.clone();
            invalid[field] = value;
            assert_eq!(
                parse_records(
                    &page("dailyOxygenSaturation", invalid),
                    RecordKind::DailyOxygenSaturation
                ),
                Err(ApiError::InvalidResponse),
                "{field}"
            );
        }
    }

    #[test]
    fn empty_pages_are_complete_and_wrong_record_shapes_are_errors() {
        for kind in [
            RecordKind::Sleep,
            RecordKind::Exercise,
            RecordKind::HeartRate,
            RecordKind::DailyOxygenSaturation,
            RecordKind::Weight,
            RecordKind::Height,
            RecordKind::BodyFat,
        ] {
            let empty = parse_records(br#"{"nextPageToken":""}"#, kind).unwrap();
            assert_eq!(empty["records"], json!([]));
            assert_eq!(empty["has_more"], false);
            assert!(empty["next_page_token"].is_null());
            for bytes in [
                br#"{"dataPoints":null}"#.as_slice(),
                br#"{"dataPoints":[{}]}"#.as_slice(),
            ] {
                assert_eq!(parse_records(bytes, kind), Err(ApiError::InvalidResponse));
            }
        }
    }

    #[test]
    fn daily_activity_converts_units_and_distinguishes_zero_from_unknown() {
        let start = NaiveDate::from_ymd_opt(2026, 10, 9).unwrap();
        let end = start + chrono::Duration::days(3);
        let response = json!({"rollupDataPoints":[
            {"civilStartTime":civil(start),"civilEndTime":civil(start.succ_opt().unwrap()),"distance":{"millimetersSum":"1234500"}},
            {"civilStartTime":civil(start.succ_opt().unwrap()),"civilEndTime":civil(start+chrono::Duration::days(2)),"distance":{}}
        ]});
        let values = parse_activity(
            &serde_json::to_vec(&response).unwrap(),
            DailyMetric::Distance,
            start,
            end,
        )
        .unwrap();
        assert_eq!(values, vec![Some(1234.5), Some(0.0), None]);
        let mut calories = response.clone();
        calories["rollupDataPoints"][0]
            .as_object_mut()
            .unwrap()
            .remove("distance");
        calories["rollupDataPoints"][0]["activeEnergyBurned"] = json!({"kcalSum":81.25});
        let values = parse_activity(
            &serde_json::to_vec(&calories).unwrap(),
            DailyMetric::ActiveCalories,
            start,
            end,
        )
        .unwrap();
        assert_eq!(values, vec![Some(81.25), None, None]);
        for sum in [
            json!("-1"),
            json!("9223372036854775808"),
            json!("PRIVATE_SECRET"),
            json!(12),
        ] {
            let mut invalid = response.clone();
            invalid["rollupDataPoints"][0]["distance"]["millimetersSum"] = sum;
            assert_eq!(
                parse_activity(
                    &serde_json::to_vec(&invalid).unwrap(),
                    DailyMetric::Distance,
                    start,
                    end
                ),
                Err(ApiError::InvalidResponse)
            );
        }
        let mut duplicate = response.clone();
        duplicate["rollupDataPoints"][1] = duplicate["rollupDataPoints"][0].clone();
        assert!(parse_activity(
            &serde_json::to_vec(&duplicate).unwrap(),
            DailyMetric::Distance,
            start,
            end
        )
        .is_err());
        let mut truncated = response.clone();
        truncated["rollupDataPoints"][0]["civilEndTime"] = civil(end);
        assert!(parse_activity(
            &serde_json::to_vec(&truncated).unwrap(),
            DailyMetric::Distance,
            start,
            end
        )
        .is_err());
        let mut paged = response;
        paged["nextPageToken"] = json!("more");
        assert!(parse_activity(
            &serde_json::to_vec(&paged).unwrap(),
            DailyMetric::Distance,
            start,
            end
        )
        .is_err());
    }

    #[test]
    fn daily_heart_rate_preserves_missing_days_and_rejects_invalid_bounds() {
        let start = NaiveDate::from_ymd_opt(2026, 11, 25).unwrap();
        let end = start + chrono::Duration::days(2);
        let body = json!({"rollupDataPoints":[
            {"civilStartTime":civil(start),"civilEndTime":civil(start.succ_opt().unwrap()),
             "heartRate":{"beatsPerMinuteAvg":72.4,"beatsPerMinuteMin":51.0,"beatsPerMinuteMax":134.0}}
        ]});
        let rows = parse_daily_heart_rate(&serde_json::to_vec(&body).unwrap(), start, end).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].avg_bpm, Some(72.4));
        assert_eq!(rows[0].min_bpm, Some(51.0));
        assert_eq!(rows[0].max_bpm, Some(134.0));
        assert_eq!(rows[1].avg_bpm, None);
        assert_eq!(rows[1].min_bpm, None);
        assert_eq!(rows[1].max_bpm, None);

        // Omitted or zero protobuf defaults mean "no data", not a bad window.
        for empty in [
            json!({}),
            json!({"beatsPerMinuteAvg":0,"beatsPerMinuteMin":0,"beatsPerMinuteMax":0}),
        ] {
            let body = json!({"rollupDataPoints":[
                {"civilStartTime":civil(start),"civilEndTime":civil(start.succ_opt().unwrap()),"heartRate":empty}
            ]});
            let rows =
                parse_daily_heart_rate(&serde_json::to_vec(&body).unwrap(), start, end).unwrap();
            assert_eq!(
                (rows[0].avg_bpm, rows[0].min_bpm, rows[0].max_bpm),
                (None, None, None)
            );
        }

        for bad in [
            json!({"beatsPerMinuteAvg":-1,"beatsPerMinuteMin":50,"beatsPerMinuteMax":100}),
            json!({"beatsPerMinuteAvg":70,"beatsPerMinuteMin":75,"beatsPerMinuteMax":100}),
            json!({"beatsPerMinuteAvg":70,"beatsPerMinuteMin":50,"beatsPerMinuteMax":65}),
        ] {
            let invalid = json!({"rollupDataPoints":[
                {"civilStartTime":civil(start),"civilEndTime":civil(start.succ_opt().unwrap()),"heartRate":bad}
            ]});
            assert_eq!(
                parse_daily_heart_rate(&serde_json::to_vec(&invalid).unwrap(), start, end)
                    .unwrap_err(),
                ApiError::InvalidResponse
            );
        }
    }

    #[test]
    fn body_records_convert_units_strip_notes_and_reject_out_of_range() {
        let sample = json!({"physicalTime":"2026-11-26T08:00:00Z","utcOffset":"28800s"});
        let weight = parse_records(
            &page(
                "weight",
                json!({"sampleTime":sample,"weightGrams":71500,"notes":"PRIVATE_NOTE"}),
            ),
            RecordKind::Weight,
        )
        .unwrap();
        assert_eq!(weight["records"][0]["weight_kg"], 71.5);
        assert!(!weight.to_string().contains("PRIVATE"));

        let height = parse_records(
            &page(
                "height",
                json!({"sampleTime":sample,"heightMillimeters":"1755"}),
            ),
            RecordKind::Height,
        )
        .unwrap();
        assert_eq!(height["records"][0]["height_cm"], 175.5);

        let body_fat = parse_records(
            &page("bodyFat", json!({"sampleTime":sample,"percentage":18.4})),
            RecordKind::BodyFat,
        )
        .unwrap();
        assert_eq!(body_fat["records"][0]["body_fat_percent"], 18.4);

        assert_eq!(
            parse_records(
                &page(
                    "weight",
                    json!({"sampleTime":sample,"weightGrams":1_000_001})
                ),
                RecordKind::Weight
            ),
            Err(ApiError::InvalidResponse)
        );
        assert_eq!(
            parse_records(
                &page("weight", json!({"sampleTime":sample,"weightGrams":0})),
                RecordKind::Weight
            ),
            Err(ApiError::InvalidResponse)
        );
        assert_eq!(
            parse_records(
                &page(
                    "height",
                    json!({"sampleTime":sample,"heightMillimeters":"3001"})
                ),
                RecordKind::Height
            ),
            Err(ApiError::InvalidResponse)
        );
        assert_eq!(
            parse_records(
                &page("bodyFat", json!({"sampleTime":sample,"percentage":100.5})),
                RecordKind::BodyFat
            ),
            Err(ApiError::InvalidResponse)
        );
    }
}
