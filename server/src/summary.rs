//! Pure date alignment, deduplication and summary statistics for `health_summary`.
//! Performs no I/O or credential access.

use anyhow::{bail, Context, Result};
use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

use crate::google_health::{
    data::{Activity, DayHeartRate, Sleep},
    ApiError, DaySteps, SourceFamily, ACTIVITY_SCOPE, METRICS_SCOPE, SLEEP_SCOPE,
};

/// Maximum inclusive local calendar days one `health_summary` call may cover.
pub(crate) const MAX_SUMMARY_DAYS: i64 = 31;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SummaryMetric {
    Steps,
    Activity,
    HeartRate,
    Sleep,
}

impl SummaryMetric {
    pub(crate) const ALL: [Self; 4] = [Self::Steps, Self::Activity, Self::HeartRate, Self::Sleep];

    pub(crate) fn scope(self) -> &'static str {
        match self {
            Self::Steps | Self::Activity => ACTIVITY_SCOPE,
            Self::HeartRate => METRICS_SCOPE,
            Self::Sleep => SLEEP_SCOPE,
        }
    }
}

/// Validates and deduplicates requested metrics into canonical order.
pub(crate) fn normalize_metrics(metrics: Option<Vec<SummaryMetric>>) -> Result<Vec<SummaryMetric>> {
    match metrics {
        None => Ok(SummaryMetric::ALL.to_vec()),
        Some(requested) if requested.is_empty() => {
            bail!("metrics must contain at least one metric")
        }
        Some(requested) => Ok(SummaryMetric::ALL
            .into_iter()
            .filter(|metric| requested.contains(metric))
            .collect()),
    }
}

/// Validates an inclusive local date range for `health_summary` and returns the exclusive end date.
pub(crate) fn summary_range_end(
    start: NaiveDate,
    last: NaiveDate,
    today: NaiveDate,
) -> Result<NaiveDate> {
    if last < start || last > today {
        bail!("end_date must be between start_date and today ({today})");
    }
    if (last - start).num_days() >= MAX_SUMMARY_DAYS {
        bail!("at most {MAX_SUMMARY_DAYS} days per call");
    }
    last.succ_opt().context("end_date overflows")
}

pub(crate) enum MetricOutcome<T> {
    Ok(T),
    PermissionDenied(String),
    Error(String),
}

#[derive(Default)]
pub(crate) struct SummaryInputs {
    pub(crate) steps: Option<MetricOutcome<Vec<DaySteps>>>,
    pub(crate) activity: Option<MetricOutcome<Vec<Activity>>>,
    pub(crate) heart_rate: Option<MetricOutcome<Vec<DayHeartRate>>>,
    pub(crate) sleep: Option<MetricOutcome<Vec<Sleep>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MetricStatus {
    Ok,
    PermissionDenied,
    Error,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct MetricReport<S> {
    pub(crate) status: MetricStatus,
    pub(crate) requested_days: usize,
    pub(crate) observed_days: Option<usize>,
    pub(crate) missing_days: Option<usize>,
    pub(crate) error: Option<String>,
    pub(crate) summary: Option<S>,
}

impl<S> MetricReport<S> {
    fn ok(requested_days: usize, observed_days: usize, summary: Option<S>) -> Self {
        Self {
            status: MetricStatus::Ok,
            requested_days,
            observed_days: Some(observed_days),
            missing_days: Some(requested_days.saturating_sub(observed_days)),
            error: None,
            summary,
        }
    }

    fn permission_denied(requested_days: usize, error: String) -> Self {
        Self {
            status: MetricStatus::PermissionDenied,
            requested_days,
            observed_days: None,
            missing_days: None,
            error: Some(error),
            summary: None,
        }
    }

    fn failed(requested_days: usize, error: String) -> Self {
        Self {
            status: MetricStatus::Error,
            requested_days,
            observed_days: None,
            missing_days: None,
            error: Some(error),
            summary: None,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct StepsStats {
    pub(crate) total: i64,
    pub(crate) daily_avg: f64,
    pub(crate) min: i64,
    pub(crate) max: i64,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct SeriesTotal {
    pub(crate) observed_days: usize,
    pub(crate) total: f64,
    pub(crate) daily_avg: f64,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct ActivityStats {
    pub(crate) distance_meters: Option<SeriesTotal>,
    pub(crate) active_calories_kcal: Option<SeriesTotal>,
    pub(crate) total_calories_kcal: Option<SeriesTotal>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct HeartRateStats {
    pub(crate) mean_daily_avg_bpm: Option<f64>,
    pub(crate) min_bpm: Option<f64>,
    pub(crate) max_bpm: Option<f64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct SleepStats {
    pub(crate) sessions: usize,
    pub(crate) total_minutes_asleep: Option<i64>,
    pub(crate) avg_minutes_asleep: Option<f64>,
}

#[derive(Debug, Default, Serialize, JsonSchema)]
pub(crate) struct MetricReports {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) steps: Option<MetricReport<StepsStats>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) activity: Option<MetricReport<ActivityStats>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) heart_rate: Option<MetricReport<HeartRateStats>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sleep: Option<MetricReport<SleepStats>>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct DayActivity {
    pub(crate) distance_meters: Option<f64>,
    pub(crate) active_calories_kcal: Option<f64>,
    pub(crate) total_calories_kcal: Option<f64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct DayHeartRateSummary {
    pub(crate) avg_bpm: Option<f64>,
    pub(crate) min_bpm: Option<f64>,
    pub(crate) max_bpm: Option<f64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct DaySleep {
    pub(crate) sessions: usize,
    pub(crate) minutes_asleep: Option<i64>,
    pub(crate) minutes_in_sleep_period: Option<i64>,
    pub(crate) minutes_awake: Option<i64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct SummaryDay {
    pub(crate) date: NaiveDate,
    pub(crate) complete: bool,
    pub(crate) steps: Option<i64>,
    pub(crate) activity: Option<DayActivity>,
    pub(crate) heart_rate: Option<DayHeartRateSummary>,
    pub(crate) sleep: Option<DaySleep>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct HealthSummary {
    pub(crate) source: &'static str,
    pub(crate) source_family: &'static str,
    pub(crate) start_date: NaiveDate,
    pub(crate) end_date: NaiveDate,
    pub(crate) requested_days: usize,
    pub(crate) requested_metrics: Vec<SummaryMetric>,
    pub(crate) metrics: MetricReports,
    pub(crate) days: Vec<SummaryDay>,
}

pub(crate) struct AlignedDays {
    pub(crate) steps: Option<MetricOutcome<Vec<Option<i64>>>>,
    pub(crate) activity: Option<MetricOutcome<Vec<Option<DayActivity>>>>,
    pub(crate) heart_rate: Option<MetricOutcome<Vec<Option<DayHeartRateSummary>>>>,
    pub(crate) sleep: Option<MetricOutcome<Vec<Option<DaySleep>>>>,
}

/// Aligns raw metric outcomes onto `[start, end)` without enforcing `MAX_SUMMARY_DAYS`.
/// Sleep intervals are deduplicated across the entire fetched range before bucketing by day.
pub(crate) fn align_inputs(start: NaiveDate, end: NaiveDate, inputs: SummaryInputs) -> AlignedDays {
    let day_count = (end - start).num_days().max(0) as usize;
    AlignedDays {
        steps: inputs
            .steps
            .map(|outcome| align_steps(outcome, start, end, day_count)),
        activity: inputs
            .activity
            .map(|outcome| align_activity(outcome, start, end, day_count)),
        heart_rate: inputs
            .heart_rate
            .map(|outcome| align_heart_rate(outcome, start, end, day_count)),
        sleep: inputs
            .sleep
            .map(|outcome| align_sleep(outcome, start, end, day_count)),
    }
}

pub(crate) fn build_summary(
    start: NaiveDate,
    last: NaiveDate,
    today: NaiveDate,
    requested_metrics: Vec<SummaryMetric>,
    inputs: SummaryInputs,
) -> Result<HealthSummary> {
    let end = summary_range_end(start, last, today)?;
    let requested_days = (end - start).num_days() as usize;
    let mut days: Vec<_> = (0..requested_days)
        .map(|offset| {
            let date = start + chrono::Duration::days(offset as i64);
            SummaryDay {
                date,
                complete: date < today,
                steps: None,
                activity: None,
                heart_rate: None,
                sleep: None,
            }
        })
        .collect();

    let aligned = align_inputs(start, end, inputs);
    let mut reports = MetricReports::default();
    if let Some(outcome) = aligned.steps {
        reports.steps = Some(summarize_steps(outcome, requested_days, &mut days));
    }
    if let Some(outcome) = aligned.activity {
        reports.activity = Some(summarize_activity(outcome, requested_days, &mut days));
    }
    if let Some(outcome) = aligned.heart_rate {
        reports.heart_rate = Some(summarize_heart_rate(outcome, requested_days, &mut days));
    }
    if let Some(outcome) = aligned.sleep {
        reports.sleep = Some(summarize_sleep(outcome, requested_days, &mut days));
    }

    Ok(HealthSummary {
        source: "google-health",
        source_family: SourceFamily::AllSources.name(),
        start_date: start,
        end_date: last,
        requested_days,
        requested_metrics,
        metrics: reports,
        days,
    })
}

fn day_index(date: NaiveDate, start: NaiveDate, end: NaiveDate) -> Option<usize> {
    (date >= start && date < end).then(|| (date - start).num_days() as usize)
}

fn empty_days<T>(day_count: usize) -> Vec<Option<T>> {
    (0..day_count).map(|_| None).collect()
}

fn align_steps(
    outcome: MetricOutcome<Vec<DaySteps>>,
    start: NaiveDate,
    end: NaiveDate,
    day_count: usize,
) -> MetricOutcome<Vec<Option<i64>>> {
    let rows = match outcome {
        MetricOutcome::Ok(rows) => rows,
        MetricOutcome::PermissionDenied(err) => return MetricOutcome::PermissionDenied(err),
        MetricOutcome::Error(err) => return MetricOutcome::Error(err),
    };
    let mut per_day = empty_days(day_count);
    for row in rows {
        if let Some(index) = day_index(row.date, start, end) {
            per_day[index] = row.steps;
        }
    }
    MetricOutcome::Ok(per_day)
}

fn summarize_steps(
    outcome: MetricOutcome<Vec<Option<i64>>>,
    requested_days: usize,
    days: &mut [SummaryDay],
) -> MetricReport<StepsStats> {
    let per_day = match outcome {
        MetricOutcome::Ok(per_day) => per_day,
        MetricOutcome::PermissionDenied(err) => {
            return MetricReport::permission_denied(requested_days, err)
        }
        MetricOutcome::Error(err) => return MetricReport::failed(requested_days, err),
    };
    let mut observed = 0usize;
    let mut total = 0i64;
    let mut min_val: Option<i64> = None;
    let mut max_val: Option<i64> = None;
    for (day, steps) in days.iter_mut().zip(per_day) {
        day.steps = steps;
        if let Some(count) = steps {
            let Some(sum) = total.checked_add(count) else {
                for clear in days.iter_mut() {
                    clear.steps = None;
                }
                return MetricReport::failed(requested_days, ApiError::InvalidResponse.to_string());
            };
            total = sum;
            observed += 1;
            min_val = Some(min_val.map_or(count, |m| m.min(count)));
            max_val = Some(max_val.map_or(count, |m| m.max(count)));
        }
    }
    let summary = (observed > 0).then(|| StepsStats {
        total,
        daily_avg: total as f64 / observed as f64,
        min: min_val.unwrap(),
        max: max_val.unwrap(),
    });
    MetricReport::ok(requested_days, observed, summary)
}

#[derive(Default)]
struct FloatAccumulator {
    count: usize,
    total: f64,
}

impl FloatAccumulator {
    fn push(&mut self, value: Option<f64>) {
        if let Some(v) = value {
            self.count += 1;
            self.total += v;
        }
    }

    fn finish(self) -> Option<SeriesTotal> {
        (self.count > 0).then(|| SeriesTotal {
            observed_days: self.count,
            total: self.total,
            daily_avg: self.total / self.count as f64,
        })
    }
}

fn align_activity(
    outcome: MetricOutcome<Vec<Activity>>,
    start: NaiveDate,
    end: NaiveDate,
    day_count: usize,
) -> MetricOutcome<Vec<Option<DayActivity>>> {
    let rows = match outcome {
        MetricOutcome::Ok(rows) => rows,
        MetricOutcome::PermissionDenied(err) => return MetricOutcome::PermissionDenied(err),
        MetricOutcome::Error(err) => return MetricOutcome::Error(err),
    };
    let mut per_day = empty_days(day_count);
    for row in rows {
        let Some(index) = day_index(row.date, start, end) else {
            continue;
        };
        if row.distance_meters.is_none()
            && row.active_calories_kcal.is_none()
            && row.total_calories_kcal.is_none()
        {
            continue;
        }
        per_day[index] = Some(DayActivity {
            distance_meters: row.distance_meters,
            active_calories_kcal: row.active_calories_kcal,
            total_calories_kcal: row.total_calories_kcal,
        });
    }
    MetricOutcome::Ok(per_day)
}

fn summarize_activity(
    outcome: MetricOutcome<Vec<Option<DayActivity>>>,
    requested_days: usize,
    days: &mut [SummaryDay],
) -> MetricReport<ActivityStats> {
    let per_day = match outcome {
        MetricOutcome::Ok(per_day) => per_day,
        MetricOutcome::PermissionDenied(err) => {
            return MetricReport::permission_denied(requested_days, err)
        }
        MetricOutcome::Error(err) => return MetricReport::failed(requested_days, err),
    };
    let mut observed = 0usize;
    let mut distance = FloatAccumulator::default();
    let mut active = FloatAccumulator::default();
    let mut total = FloatAccumulator::default();
    for (day, activity) in days.iter_mut().zip(per_day) {
        if let Some(a) = activity {
            observed += 1;
            distance.push(a.distance_meters);
            active.push(a.active_calories_kcal);
            total.push(a.total_calories_kcal);
            day.activity = Some(a);
        }
    }
    let summary = (observed > 0).then(|| ActivityStats {
        distance_meters: distance.finish(),
        active_calories_kcal: active.finish(),
        total_calories_kcal: total.finish(),
    });
    MetricReport::ok(requested_days, observed, summary)
}

fn align_heart_rate(
    outcome: MetricOutcome<Vec<DayHeartRate>>,
    start: NaiveDate,
    end: NaiveDate,
    day_count: usize,
) -> MetricOutcome<Vec<Option<DayHeartRateSummary>>> {
    let rows = match outcome {
        MetricOutcome::Ok(rows) => rows,
        MetricOutcome::PermissionDenied(err) => return MetricOutcome::PermissionDenied(err),
        MetricOutcome::Error(err) => return MetricOutcome::Error(err),
    };
    let mut per_day = empty_days(day_count);
    for row in rows {
        let Some(index) = day_index(row.date, start, end) else {
            continue;
        };
        if row.avg_bpm.is_none() && row.min_bpm.is_none() && row.max_bpm.is_none() {
            continue;
        }
        per_day[index] = Some(DayHeartRateSummary {
            avg_bpm: row.avg_bpm,
            min_bpm: row.min_bpm,
            max_bpm: row.max_bpm,
        });
    }
    MetricOutcome::Ok(per_day)
}

fn summarize_heart_rate(
    outcome: MetricOutcome<Vec<Option<DayHeartRateSummary>>>,
    requested_days: usize,
    days: &mut [SummaryDay],
) -> MetricReport<HeartRateStats> {
    let per_day = match outcome {
        MetricOutcome::Ok(per_day) => per_day,
        MetricOutcome::PermissionDenied(err) => {
            return MetricReport::permission_denied(requested_days, err)
        }
        MetricOutcome::Error(err) => return MetricReport::failed(requested_days, err),
    };
    let mut observed = 0usize;
    let mut avg = FloatAccumulator::default();
    let mut min_bpm: Option<f64> = None;
    let mut max_bpm: Option<f64> = None;
    for (day, hr) in days.iter_mut().zip(per_day) {
        if let Some(h) = hr {
            observed += 1;
            avg.push(h.avg_bpm);
            if let Some(lo) = h.min_bpm {
                min_bpm = Some(min_bpm.map_or(lo, |m| m.min(lo)));
            }
            if let Some(hi) = h.max_bpm {
                max_bpm = Some(max_bpm.map_or(hi, |m| m.max(hi)));
            }
            day.heart_rate = Some(h);
        }
    }
    let summary = (observed > 0).then(|| HeartRateStats {
        mean_daily_avg_bpm: avg.finish().map(|s| s.daily_avg),
        min_bpm,
        max_bpm,
    });
    MetricReport::ok(requested_days, observed, summary)
}

struct ParsedSleep {
    start_utc: DateTime<Utc>,
    end_utc: DateTime<Utc>,
    wake_date: NaiveDate,
    main_sleep: bool,
    minutes_asleep: Option<i64>,
    minutes_in_sleep_period: Option<i64>,
    minutes_awake: Option<i64>,
}

fn parse_utc_offset(raw: &str) -> Result<FixedOffset> {
    let body = raw.strip_suffix('s').context("invalid utc offset")?;
    let secs_str = match body.split_once('.') {
        Some((whole, frac)) if !frac.is_empty() && frac.bytes().all(|b| b == b'0') => whole,
        Some(_) => bail!("fractional utc offset"),
        None => body,
    };
    let secs: i32 = secs_str.parse().context("invalid utc offset seconds")?;
    if !(-18 * 3600..=18 * 3600).contains(&secs) {
        bail!("utc offset out of range");
    }
    FixedOffset::east_opt(secs).context("invalid utc offset")
}

fn parse_sleep_session(sleep: &Sleep) -> Result<ParsedSleep> {
    let start_dt = DateTime::parse_from_rfc3339(&sleep.interval.start_time)?;
    let end_dt = DateTime::parse_from_rfc3339(&sleep.interval.end_time)?;
    if start_dt >= end_dt {
        bail!("invalid sleep interval");
    }
    let wake_date = match sleep.interval.end_utc_offset.as_deref() {
        Some(raw) => end_dt.with_timezone(&parse_utc_offset(raw)?).date_naive(),
        None => end_dt.date_naive(),
    };
    Ok(ParsedSleep {
        start_utc: start_dt.to_utc(),
        end_utc: end_dt.to_utc(),
        wake_date,
        main_sleep: sleep
            .metadata
            .as_ref()
            .and_then(|m| m.main_sleep)
            .unwrap_or(false),
        minutes_asleep: sleep.summary.as_ref().and_then(|s| s.minutes_asleep),
        minutes_in_sleep_period: sleep
            .summary
            .as_ref()
            .and_then(|s| s.minutes_in_sleep_period),
        minutes_awake: sleep.summary.as_ref().and_then(|s| s.minutes_awake),
    })
}

fn add_opt(acc: Option<i64>, value: Option<i64>) -> Result<Option<i64>> {
    match (acc, value) {
        // An incomplete session makes just this daily measurement unknown.
        (None, _) | (_, None) => Ok(None),
        (Some(a), Some(v)) => Ok(Some(a.checked_add(v).context("minute overflow")?)),
    }
}

fn align_sleep(
    outcome: MetricOutcome<Vec<Sleep>>,
    start: NaiveDate,
    end: NaiveDate,
    day_count: usize,
) -> MetricOutcome<Vec<Option<DaySleep>>> {
    let records = match outcome {
        MetricOutcome::Ok(records) => records,
        MetricOutcome::PermissionDenied(err) => return MetricOutcome::PermissionDenied(err),
        MetricOutcome::Error(err) => return MetricOutcome::Error(err),
    };

    let mut parsed = Vec::with_capacity(records.len());
    for record in &records {
        let Ok(session) = parse_sleep_session(record) else {
            return MetricOutcome::Error(ApiError::InvalidResponse.to_string());
        };
        parsed.push(session);
    }

    // Deduplicate identical or overlapping physical intervals before daily alignment
    // so multi-source leaks cannot double-count across a day or period boundary.
    parsed.sort_by(|a, b| {
        b.main_sleep
            .cmp(&a.main_sleep)
            .then_with(|| b.minutes_asleep.is_some().cmp(&a.minutes_asleep.is_some()))
            .then_with(|| (b.end_utc - b.start_utc).cmp(&(a.end_utc - a.start_utc)))
            .then_with(|| a.start_utc.cmp(&b.start_utc))
            .then_with(|| a.end_utc.cmp(&b.end_utc))
            .then_with(|| b.minutes_asleep.cmp(&a.minutes_asleep))
    });
    let mut kept: Vec<ParsedSleep> = Vec::with_capacity(parsed.len());
    for session in parsed {
        let overlaps = kept.iter().any(|existing| {
            session.start_utc < existing.end_utc && existing.start_utc < session.end_utc
        });
        if !overlaps {
            kept.push(session);
        }
    }

    let mut per_day: Vec<Option<DaySleep>> = empty_days(day_count);
    for session in kept {
        let Some(index) = day_index(session.wake_date, start, end) else {
            continue;
        };
        let entry = per_day[index].get_or_insert(DaySleep {
            sessions: 0,
            minutes_asleep: Some(0),
            minutes_in_sleep_period: Some(0),
            minutes_awake: Some(0),
        });
        let Ok(asleep) = add_opt(entry.minutes_asleep, session.minutes_asleep) else {
            return MetricOutcome::Error(ApiError::InvalidResponse.to_string());
        };
        let Ok(period) = add_opt(
            entry.minutes_in_sleep_period,
            session.minutes_in_sleep_period,
        ) else {
            return MetricOutcome::Error(ApiError::InvalidResponse.to_string());
        };
        let Ok(awake) = add_opt(entry.minutes_awake, session.minutes_awake) else {
            return MetricOutcome::Error(ApiError::InvalidResponse.to_string());
        };
        entry.sessions += 1;
        entry.minutes_asleep = asleep;
        entry.minutes_in_sleep_period = period;
        entry.minutes_awake = awake;
    }

    MetricOutcome::Ok(per_day)
}

fn summarize_sleep(
    outcome: MetricOutcome<Vec<Option<DaySleep>>>,
    requested_days: usize,
    days: &mut [SummaryDay],
) -> MetricReport<SleepStats> {
    let per_day = match outcome {
        MetricOutcome::Ok(per_day) => per_day,
        MetricOutcome::PermissionDenied(err) => {
            return MetricReport::permission_denied(requested_days, err)
        }
        MetricOutcome::Error(err) => return MetricReport::failed(requested_days, err),
    };

    let mut observed = 0usize;
    let mut total_sessions = 0usize;
    let mut asleep_days = 0usize;
    let mut total_asleep = 0i64;
    for (day, sleep) in days.iter_mut().zip(per_day) {
        if let Some(s) = sleep {
            observed += 1;
            total_sessions += s.sessions;
            if let Some(minutes) = s.minutes_asleep {
                let Some(sum) = total_asleep.checked_add(minutes) else {
                    for clear in days.iter_mut() {
                        clear.sleep = None;
                    }
                    return MetricReport::failed(
                        requested_days,
                        ApiError::InvalidResponse.to_string(),
                    );
                };
                total_asleep = sum;
                asleep_days += 1;
            }
            day.sleep = Some(s);
        }
    }

    let summary = (observed > 0).then(|| SleepStats {
        sessions: total_sessions,
        total_minutes_asleep: (asleep_days > 0).then_some(total_asleep),
        avg_minutes_asleep: (asleep_days > 0).then(|| total_asleep as f64 / asleep_days as f64),
    });
    MetricReport::ok(requested_days, observed, summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::google_health::{parse_records, RecordKind};
    use serde_json::{json, Value};

    fn d(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    fn parse_sleep(points: Value) -> Vec<Sleep> {
        let bytes = serde_json::to_vec(&json!({"dataPoints": points})).unwrap();
        parse_records::<Sleep>(&bytes, RecordKind::Sleep)
            .unwrap()
            .records
    }

    #[test]
    fn validates_range_and_metric_allowlist() -> Result<()> {
        let today = d(2026, 10, 31);
        assert_eq!(
            summary_range_end(d(2026, 10, 1), today, today)?,
            d(2026, 11, 1)
        );
        // 32 calendar days rejected.
        assert!(summary_range_end(d(2026, 9, 30), today, today).is_err());
        // Future and reversed ranges rejected.
        assert!(summary_range_end(today, d(2026, 11, 1), today).is_err());
        assert!(summary_range_end(today, d(2026, 10, 30), today).is_err());
        // Empty metrics rejected; duplicates normalized to canonical order.
        assert!(normalize_metrics(Some(vec![])).is_err());
        assert_eq!(normalize_metrics(None)?, SummaryMetric::ALL);
        assert_eq!(
            normalize_metrics(Some(vec![
                SummaryMetric::Sleep,
                SummaryMetric::Steps,
                SummaryMetric::Sleep
            ]))?,
            vec![SummaryMetric::Steps, SummaryMetric::Sleep]
        );
        Ok(())
    }

    #[test]
    fn preserves_zeros_nulls_today_incomplete_and_all_empty_intervals() -> Result<()> {
        let start = d(2026, 10, 9);
        let today = d(2026, 10, 10);
        let empty = build_summary(
            start,
            today,
            today,
            SummaryMetric::ALL.to_vec(),
            SummaryInputs {
                steps: Some(MetricOutcome::Ok(vec![
                    DaySteps {
                        date: start,
                        steps: None,
                        presence: "no_observation",
                    },
                    DaySteps {
                        date: today,
                        steps: None,
                        presence: "no_observation",
                    },
                ])),
                activity: Some(MetricOutcome::Ok(vec![])),
                heart_rate: Some(MetricOutcome::Ok(vec![])),
                sleep: Some(MetricOutcome::Ok(vec![])),
            },
        )?;
        assert!(empty.days[0].complete);
        assert!(!empty.days[1].complete);
        assert_eq!(empty.metrics.steps.as_ref().unwrap().observed_days, Some(0));
        assert_eq!(empty.metrics.steps.as_ref().unwrap().missing_days, Some(2));
        assert!(empty.metrics.steps.as_ref().unwrap().summary.is_none());
        assert!(empty.metrics.activity.as_ref().unwrap().summary.is_none());
        assert!(empty.metrics.heart_rate.as_ref().unwrap().summary.is_none());
        assert!(empty.metrics.sleep.as_ref().unwrap().summary.is_none());

        // True zero on today still keeps today incomplete and preserves 0 (not null).
        let with_zero = build_summary(
            start,
            today,
            today,
            vec![
                SummaryMetric::Steps,
                SummaryMetric::Activity,
                SummaryMetric::HeartRate,
            ],
            SummaryInputs {
                steps: Some(MetricOutcome::Ok(vec![
                    DaySteps {
                        date: start,
                        steps: None,
                        presence: "no_observation",
                    },
                    DaySteps {
                        date: today,
                        steps: Some(0),
                        presence: "true_zero",
                    },
                ])),
                activity: Some(MetricOutcome::Ok(vec![Activity {
                    date: today,
                    distance_meters: Some(0.0),
                    active_calories_kcal: None,
                    total_calories_kcal: Some(0.0),
                }])),
                heart_rate: Some(MetricOutcome::Ok(vec![
                    DayHeartRate {
                        date: start,
                        avg_bpm: Some(64.0),
                        min_bpm: Some(50.0),
                        max_bpm: Some(110.0),
                    },
                    DayHeartRate {
                        date: today,
                        avg_bpm: Some(72.0),
                        min_bpm: Some(54.0),
                        max_bpm: Some(125.0),
                    },
                ])),
                sleep: None,
            },
        )?;
        assert_eq!(with_zero.days[0].steps, None);
        assert_eq!(with_zero.days[1].steps, Some(0));
        assert!(!with_zero.days[1].complete);
        let step_stats = with_zero
            .metrics
            .steps
            .as_ref()
            .unwrap()
            .summary
            .as_ref()
            .unwrap();
        assert_eq!(step_stats.total, 0);
        assert_eq!(step_stats.min, 0);
        assert_eq!(step_stats.max, 0);
        assert_eq!(step_stats.daily_avg, 0.0);

        let act = with_zero.days[1].activity.as_ref().unwrap();
        assert_eq!(act.distance_meters, Some(0.0));
        assert_eq!(act.active_calories_kcal, None);
        assert_eq!(act.total_calories_kcal, Some(0.0));
        let act_stats = with_zero
            .metrics
            .activity
            .as_ref()
            .unwrap()
            .summary
            .as_ref()
            .unwrap();
        assert!(act_stats.active_calories_kcal.is_none());
        assert_eq!(act_stats.distance_meters.as_ref().unwrap().total, 0.0);

        let hr_stats = with_zero
            .metrics
            .heart_rate
            .as_ref()
            .unwrap()
            .summary
            .as_ref()
            .unwrap();
        assert_eq!(hr_stats.mean_daily_avg_bpm, Some(68.0));
        assert_eq!(hr_stats.min_bpm, Some(50.0));
        assert_eq!(hr_stats.max_bpm, Some(125.0));
        assert!(with_zero.metrics.sleep.is_none());
        Ok(())
    }

    #[test]
    fn incomplete_sleep_sessions_only_clear_affected_daily_totals() -> Result<()> {
        let date = d(2026, 10, 10);
        let records = parse_sleep(json!([
            {"sleep":{"interval":{"startTime":"2026-10-10T01:00:00Z","endTime":"2026-10-10T07:00:00Z"},
                "metadata":{"mainSleep":true},
                "summary":{"minutesAwake":"0","minutesInSleepPeriod":"360"}}},
            {"sleep":{"interval":{"startTime":"2026-10-10T13:00:00Z","endTime":"2026-10-10T13:30:00Z"},
                "summary":{"minutesAsleep":"30","minutesAwake":"0"}}}
        ]));
        let result = build_summary(
            date,
            date,
            date,
            vec![SummaryMetric::Sleep],
            SummaryInputs {
                sleep: Some(MetricOutcome::Ok(records)),
                ..Default::default()
            },
        )?;
        let day = result.days[0].sleep.as_ref().unwrap();
        assert_eq!(day.sessions, 2);
        assert_eq!(day.minutes_asleep, None);
        assert_eq!(day.minutes_in_sleep_period, None);
        assert_eq!(day.minutes_awake, Some(0));
        let report = result.metrics.sleep.unwrap();
        assert_eq!(report.observed_days, Some(1));
        let stats = report.summary.unwrap();
        assert_eq!(stats.total_minutes_asleep, None);
        assert_eq!(stats.avg_minutes_asleep, None);
        Ok(())
    }

    #[test]
    fn deduplicates_duplicate_and_overlapping_sleep_while_keeping_naps() -> Result<()> {
        let start = d(2026, 10, 10);
        let records = parse_sleep(json!([
            // Overlapping secondary source (shorter, not main_sleep): must be dropped.
            {"sleep":{"interval":{"startTime":"2026-10-09T15:05:00Z","endTime":"2026-10-09T22:55:00Z","endUtcOffset":"28800s"},
             "summary":{"minutesAsleep":"430","minutesInSleepPeriod":"460","minutesAwake":"30"},
             "metadata":{"mainSleep":false}}},
            // Exact duplicate of primary session: must be dropped.
            {"sleep":{"interval":{"startTime":"2026-10-09T15:00:00Z","endTime":"2026-10-09T23:00:00Z","endUtcOffset":"28800s"},
             "summary":{"minutesAsleep":"450","minutesInSleepPeriod":"480","minutesAwake":"30"},
             "metadata":{"mainSleep":true}}},
            {"sleep":{"interval":{"startTime":"2026-10-09T15:00:00Z","endTime":"2026-10-09T23:00:00Z","endUtcOffset":"28800s"},
             "summary":{"minutesAsleep":"450","minutesInSleepPeriod":"480","minutesAwake":"30"},
             "metadata":{"mainSleep":true}}},
            // Disjoint afternoon nap on the same local wake date (2026-10-10 14:00-14:40 +08:00): kept.
            {"sleep":{"interval":{"startTime":"2026-10-10T06:00:00Z","endTime":"2026-10-10T06:40:00Z","endUtcOffset":"28800s"},
             "summary":{"minutesAsleep":"35","minutesInSleepPeriod":"40","minutesAwake":"5"},
             "metadata":{"mainSleep":false,"nap":true}}}
        ]));
        let summary = build_summary(
            start,
            start,
            d(2026, 10, 11),
            vec![SummaryMetric::Sleep],
            SummaryInputs {
                sleep: Some(MetricOutcome::Ok(records)),
                ..Default::default()
            },
        )?;
        let day = summary.days[0].sleep.as_ref().unwrap();
        assert_eq!(day.sessions, 2);
        assert_eq!(day.minutes_asleep, Some(485));
        assert_eq!(day.minutes_in_sleep_period, Some(520));
        assert_eq!(day.minutes_awake, Some(35));
        let stats = summary
            .metrics
            .sleep
            .as_ref()
            .unwrap()
            .summary
            .as_ref()
            .unwrap();
        assert_eq!(stats.sessions, 2);
        assert_eq!(stats.total_minutes_asleep, Some(485));
        assert_eq!(stats.avg_minutes_asleep, Some(485.0));
        Ok(())
    }

    #[test]
    fn aligns_leap_dates_midnight_and_dst_boundaries() -> Result<()> {
        // Leap day 2024-02-29 included cleanly.
        let leap = build_summary(
            d(2024, 2, 28),
            d(2024, 3, 1),
            d(2024, 3, 2),
            vec![SummaryMetric::Steps],
            SummaryInputs {
                steps: Some(MetricOutcome::Ok(vec![DaySteps {
                    date: d(2024, 2, 29),
                    steps: Some(2900),
                    presence: "observed",
                }])),
                ..Default::default()
            },
        )?;
        assert_eq!(leap.requested_days, 3);
        assert_eq!(leap.days[1].date, d(2024, 2, 29));
        assert_eq!(leap.days[1].steps, Some(2900));

        // Midnight boundary in UTC+8 (+28800s): 15:59:59Z -> Oct 9, 16:00:00Z -> Oct 10.
        let midnight_records = parse_sleep(json!([
            {"sleep":{"interval":{"startTime":"2026-10-09T14:00:00Z","endTime":"2026-10-09T15:59:59Z","endUtcOffset":"28800s"},
             "summary":{"minutesAsleep":"100"}}},
            {"sleep":{"interval":{"startTime":"2026-10-09T15:59:59Z","endTime":"2026-10-09T16:00:00Z","endUtcOffset":"28800s"},
             "summary":{"minutesAsleep":"0"}}}
        ]));
        let midnight = build_summary(
            d(2026, 10, 9),
            d(2026, 10, 10),
            d(2026, 10, 11),
            vec![SummaryMetric::Sleep],
            SummaryInputs {
                sleep: Some(MetricOutcome::Ok(midnight_records)),
                ..Default::default()
            },
        )?;
        assert_eq!(
            midnight.days[0].sleep.as_ref().unwrap().minutes_asleep,
            Some(100)
        );
        // True zero sleep minute on Oct 10 is preserved (not null).
        assert_eq!(
            midnight.days[1].sleep.as_ref().unwrap().minutes_asleep,
            Some(0)
        );

        // DST spring-forward (2026-03-08, America/New_York -18000s -> -14400s):
        // 04:30Z is 23:30 EST on Mar 7 (-18000s), whereas 04:30Z with EDT (-14400s) is 00:30 on Mar 8.
        let spring = parse_sleep(json!([
            {"sleep":{"interval":{"startTime":"2026-03-07T02:00:00Z","endTime":"2026-03-08T04:30:00Z","endUtcOffset":"-18000s"},
             "summary":{"minutesAsleep":"300"}}},
            {"sleep":{"interval":{"startTime":"2026-03-08T05:00:00Z","endTime":"2026-03-08T11:00:00Z","endUtcOffset":"-14400s"},
             "summary":{"minutesAsleep":"350"}}}
        ]));
        let spring_summary = build_summary(
            d(2026, 3, 7),
            d(2026, 3, 8),
            d(2026, 3, 9),
            vec![SummaryMetric::Sleep],
            SummaryInputs {
                sleep: Some(MetricOutcome::Ok(spring)),
                ..Default::default()
            },
        )?;
        assert_eq!(
            spring_summary.days[0]
                .sleep
                .as_ref()
                .unwrap()
                .minutes_asleep,
            Some(300)
        );
        assert_eq!(
            spring_summary.days[1]
                .sleep
                .as_ref()
                .unwrap()
                .minutes_asleep,
            Some(350)
        );

        // DST fall-back (2026-11-01, America/New_York -14400s -> -18000s):
        // 04:30Z with -14400s is Nov 1 00:30; 04:30Z with -18000s is Oct 31 23:30.
        let fall = parse_sleep(json!([
            {"sleep":{"interval":{"startTime":"2026-10-31T20:00:00Z","endTime":"2026-11-01T04:30:00Z","endUtcOffset":"-18000s"},
             "summary":{"minutesAsleep":"400"}}},
            {"sleep":{"interval":{"startTime":"2026-11-01T05:00:00Z","endTime":"2026-11-01T12:00:00Z","endUtcOffset":"-18000s"},
             "summary":{"minutesAsleep":"410"}}}
        ]));
        let fall_summary = build_summary(
            d(2026, 10, 31),
            d(2026, 11, 1),
            d(2026, 11, 2),
            vec![SummaryMetric::Sleep],
            SummaryInputs {
                sleep: Some(MetricOutcome::Ok(fall)),
                ..Default::default()
            },
        )?;
        assert_eq!(
            fall_summary.days[0].sleep.as_ref().unwrap().minutes_asleep,
            Some(400)
        );
        assert_eq!(
            fall_summary.days[1].sleep.as_ref().unwrap().minutes_asleep,
            Some(410)
        );

        // Malformed endUtcOffset marks sleep as error rather than misaligning dates.
        let bad = parse_sleep(json!([
            {"sleep":{"interval":{"startTime":"2026-10-09T23:00:00Z","endTime":"2026-10-10T07:00:00Z","endUtcOffset":"999999s"}}}
        ]));
        let bad_summary = build_summary(
            d(2026, 10, 10),
            d(2026, 10, 10),
            d(2026, 10, 11),
            vec![SummaryMetric::Sleep],
            SummaryInputs {
                sleep: Some(MetricOutcome::Ok(bad)),
                ..Default::default()
            },
        )?;
        assert_eq!(
            bad_summary.metrics.sleep.as_ref().unwrap().status,
            MetricStatus::Error
        );
        assert!(bad_summary.days[0].sleep.is_none());
        Ok(())
    }

    #[test]
    fn distinguishes_permission_denied_and_errors_from_missing_observations() -> Result<()> {
        let day = d(2026, 10, 10);
        let summary = build_summary(
            day,
            day,
            d(2026, 10, 11),
            vec![
                SummaryMetric::Steps,
                SummaryMetric::HeartRate,
                SummaryMetric::Sleep,
            ],
            SummaryInputs {
                steps: Some(MetricOutcome::Ok(vec![DaySteps {
                    date: day,
                    steps: None,
                    presence: "no_observation",
                }])),
                activity: None,
                heart_rate: Some(MetricOutcome::PermissionDenied("PERMISSION_DENIED".into())),
                sleep: Some(MetricOutcome::Error("TEMPORARY_FAILURE".into())),
            },
        )?;
        let steps = summary.metrics.steps.as_ref().unwrap();
        assert_eq!(steps.status, MetricStatus::Ok);
        assert_eq!(steps.observed_days, Some(0));
        assert_eq!(steps.missing_days, Some(1));
        assert!(steps.error.is_none());

        let hr = summary.metrics.heart_rate.as_ref().unwrap();
        assert_eq!(hr.status, MetricStatus::PermissionDenied);
        assert_eq!(hr.observed_days, None);
        assert_eq!(hr.missing_days, None);
        assert_eq!(hr.error.as_deref(), Some("PERMISSION_DENIED"));

        let sleep = summary.metrics.sleep.as_ref().unwrap();
        assert_eq!(sleep.status, MetricStatus::Error);
        assert_eq!(sleep.observed_days, None);
        assert_eq!(sleep.missing_days, None);
        assert_eq!(sleep.error.as_deref(), Some("TEMPORARY_FAILURE"));
        assert!(summary.metrics.activity.is_none());
        Ok(())
    }

    #[test]
    fn pins_complete_health_summary_json_before_alignment_refactor() -> Result<()> {
        let start = d(2026, 10, 8);
        let today = d(2026, 10, 10);
        let sleep_records = parse_sleep(json!([
            // Secondary overlapping session: must be dropped in favor of mainSleep.
            {"sleep":{"interval":{"startTime":"2026-10-07T15:10:00Z","endTime":"2026-10-07T22:50:00Z","endUtcOffset":"28800s"},
             "summary":{"minutesAsleep":"400","minutesInSleepPeriod":"440","minutesAwake":"40"},
             "metadata":{"mainSleep":false}}},
            {"sleep":{"interval":{"startTime":"2026-10-07T15:00:00Z","endTime":"2026-10-07T23:00:00Z","endUtcOffset":"28800s"},
             "summary":{"minutesAsleep":"450","minutesInSleepPeriod":"480","minutesAwake":"30"},
             "metadata":{"mainSleep":true}}},
            {"sleep":{"interval":{"startTime":"2026-10-07T15:00:00Z","endTime":"2026-10-07T23:00:00Z","endUtcOffset":"28800s"},
             "summary":{"minutesAsleep":"450","minutesInSleepPeriod":"480","minutesAwake":"30"},
             "metadata":{"mainSleep":true}}},
            // Afternoon nap on Oct 8 wake date: kept.
            {"sleep":{"interval":{"startTime":"2026-10-08T05:00:00Z","endTime":"2026-10-08T05:30:00Z","endUtcOffset":"28800s"},
             "summary":{"minutesAsleep":"25","minutesInSleepPeriod":"30","minutesAwake":"5"},
             "metadata":{"nap":true}}},
            // Oct 10 observed zero sleep.
            {"sleep":{"interval":{"startTime":"2026-10-09T22:00:00Z","endTime":"2026-10-09T22:15:00Z","endUtcOffset":"28800s"},
             "summary":{"minutesAsleep":"0","minutesInSleepPeriod":"15","minutesAwake":"15"}}}
        ]));
        let full = build_summary(
            start,
            today,
            today,
            SummaryMetric::ALL.to_vec(),
            SummaryInputs {
                steps: Some(MetricOutcome::Ok(vec![
                    DaySteps {
                        date: start,
                        steps: Some(6000),
                        presence: "observed",
                    },
                    DaySteps {
                        date: d(2026, 10, 9),
                        steps: None,
                        presence: "no_observation",
                    },
                    DaySteps {
                        date: today,
                        steps: Some(0),
                        presence: "true_zero",
                    },
                ])),
                activity: Some(MetricOutcome::Ok(vec![
                    Activity {
                        date: start,
                        distance_meters: Some(4200.0),
                        active_calories_kcal: Some(250.5),
                        total_calories_kcal: Some(1900.0),
                    },
                    Activity {
                        date: d(2026, 10, 9),
                        distance_meters: None,
                        active_calories_kcal: None,
                        total_calories_kcal: None,
                    },
                    Activity {
                        date: today,
                        distance_meters: Some(0.0),
                        active_calories_kcal: None,
                        total_calories_kcal: Some(0.0),
                    },
                ])),
                heart_rate: Some(MetricOutcome::Ok(vec![
                    DayHeartRate {
                        date: start,
                        avg_bpm: Some(64.0),
                        min_bpm: Some(50.0),
                        max_bpm: Some(112.0),
                    },
                    DayHeartRate {
                        date: today,
                        avg_bpm: Some(70.0),
                        min_bpm: None,
                        max_bpm: Some(120.0),
                    },
                ])),
                sleep: Some(MetricOutcome::Ok(sleep_records)),
            },
        )?;
        assert_eq!(
            serde_json::to_value(&full)?,
            json!({
                "source": "google-health",
                "source_family": "all-sources",
                "start_date": "2026-10-08",
                "end_date": "2026-10-10",
                "requested_days": 3,
                "requested_metrics": ["steps", "activity", "heart_rate", "sleep"],
                "metrics": {
                    "steps": {
                        "status": "ok",
                        "requested_days": 3,
                        "observed_days": 2,
                        "missing_days": 1,
                        "error": null,
                        "summary": {
                            "total": 6000,
                            "daily_avg": 3000.0,
                            "min": 0,
                            "max": 6000
                        }
                    },
                    "activity": {
                        "status": "ok",
                        "requested_days": 3,
                        "observed_days": 2,
                        "missing_days": 1,
                        "error": null,
                        "summary": {
                            "distance_meters": { "observed_days": 2, "total": 4200.0, "daily_avg": 2100.0 },
                            "active_calories_kcal": { "observed_days": 1, "total": 250.5, "daily_avg": 250.5 },
                            "total_calories_kcal": { "observed_days": 2, "total": 1900.0, "daily_avg": 950.0 }
                        }
                    },
                    "heart_rate": {
                        "status": "ok",
                        "requested_days": 3,
                        "observed_days": 2,
                        "missing_days": 1,
                        "error": null,
                        "summary": {
                            "mean_daily_avg_bpm": 67.0,
                            "min_bpm": 50.0,
                            "max_bpm": 120.0
                        }
                    },
                    "sleep": {
                        "status": "ok",
                        "requested_days": 3,
                        "observed_days": 2,
                        "missing_days": 1,
                        "error": null,
                        "summary": {
                            "sessions": 3,
                            "total_minutes_asleep": 475,
                            "avg_minutes_asleep": 237.5
                        }
                    }
                },
                "days": [
                    {
                        "date": "2026-10-08",
                        "complete": true,
                        "steps": 6000,
                        "activity": {
                            "distance_meters": 4200.0,
                            "active_calories_kcal": 250.5,
                            "total_calories_kcal": 1900.0
                        },
                        "heart_rate": {
                            "avg_bpm": 64.0,
                            "min_bpm": 50.0,
                            "max_bpm": 112.0
                        },
                        "sleep": {
                            "sessions": 2,
                            "minutes_asleep": 475,
                            "minutes_in_sleep_period": 510,
                            "minutes_awake": 35
                        }
                    },
                    {
                        "date": "2026-10-09",
                        "complete": true,
                        "steps": null,
                        "activity": null,
                        "heart_rate": null,
                        "sleep": null
                    },
                    {
                        "date": "2026-10-10",
                        "complete": false,
                        "steps": 0,
                        "activity": {
                            "distance_meters": 0.0,
                            "active_calories_kcal": null,
                            "total_calories_kcal": 0.0
                        },
                        "heart_rate": {
                            "avg_bpm": 70.0,
                            "min_bpm": null,
                            "max_bpm": 120.0
                        },
                        "sleep": {
                            "sessions": 1,
                            "minutes_asleep": 0,
                            "minutes_in_sleep_period": 15,
                            "minutes_awake": 15
                        }
                    }
                ]
            })
        );

        let partial = build_summary(
            today,
            today,
            today,
            vec![
                SummaryMetric::Steps,
                SummaryMetric::HeartRate,
                SummaryMetric::Sleep,
            ],
            SummaryInputs {
                steps: Some(MetricOutcome::Ok(vec![])),
                activity: None,
                heart_rate: Some(MetricOutcome::PermissionDenied("PERMISSION_DENIED".into())),
                sleep: Some(MetricOutcome::Error("TEMPORARY_FAILURE".into())),
            },
        )?;
        assert_eq!(
            serde_json::to_value(&partial)?,
            json!({
                "source": "google-health",
                "source_family": "all-sources",
                "start_date": "2026-10-10",
                "end_date": "2026-10-10",
                "requested_days": 1,
                "requested_metrics": ["steps", "heart_rate", "sleep"],
                "metrics": {
                    "steps": {
                        "status": "ok",
                        "requested_days": 1,
                        "observed_days": 0,
                        "missing_days": 1,
                        "error": null,
                        "summary": null
                    },
                    "heart_rate": {
                        "status": "permission_denied",
                        "requested_days": 1,
                        "observed_days": null,
                        "missing_days": null,
                        "error": "PERMISSION_DENIED",
                        "summary": null
                    },
                    "sleep": {
                        "status": "error",
                        "requested_days": 1,
                        "observed_days": null,
                        "missing_days": null,
                        "error": "TEMPORARY_FAILURE",
                        "summary": null
                    }
                },
                "days": [
                    {
                        "date": "2026-10-10",
                        "complete": false,
                        "steps": null,
                        "activity": null,
                        "heart_rate": null,
                        "sleep": null
                    }
                ]
            })
        );
        Ok(())
    }

    #[test]
    fn align_inputs_accepts_60_days_and_dedups_sleep_across_period_boundary() -> Result<()> {
        let start = d(2026, 8, 16);
        let end = d(2026, 10, 15);
        // 60 days exclusive; boundary is 2026-09-15 (day index 30).
        // Primary wakes 2026-09-15 00:10+08:00; overlapping secondary wakes on 2026-09-14 and must be dropped.
        let records = parse_sleep(json!([
            {"sleep":{"interval":{"startTime":"2026-09-14T15:00:00Z","endTime":"2026-09-14T15:55:00Z","endUtcOffset":"28800s"},
             "summary":{"minutesAsleep":"50"},
             "metadata":{"mainSleep":false}}},
            {"sleep":{"interval":{"startTime":"2026-09-14T15:00:00Z","endTime":"2026-09-14T16:10:00Z","endUtcOffset":"28800s"},
             "summary":{"minutesAsleep":"65"},
             "metadata":{"mainSleep":true}}}
        ]));
        let aligned = align_inputs(
            start,
            end,
            SummaryInputs {
                sleep: Some(MetricOutcome::Ok(records)),
                ..Default::default()
            },
        );
        let MetricOutcome::Ok(days) = aligned.sleep.unwrap() else {
            panic!("expected ok sleep alignment");
        };
        assert_eq!(days.len(), 60);
        assert!(days[29].is_none());
        assert_eq!(days[30].as_ref().unwrap().minutes_asleep, Some(65));
        assert_eq!(days[30].as_ref().unwrap().sessions, 1);
        Ok(())
    }
}
