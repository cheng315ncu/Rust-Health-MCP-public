//! Pure period splitting, coverage, statistics and rounding for `health_trends`.
//! Performs no I/O, clock lookup or credential access; callers pass `today` in.

use anyhow::{bail, Context, Result};
use chrono::{Duration, NaiveDate};
use rmcp::schemars::{self, JsonSchema};
use serde::Serialize;

use crate::{
    google_health::{ApiError, SourceFamily},
    summary::{align_inputs, MetricOutcome, MetricStatus, SummaryInputs, SummaryMetric},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct DatePeriod {
    pub(crate) start_date: NaiveDate,
    pub(crate) end_date: NaiveDate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TrendsRange {
    pub(crate) window_days: usize,
    pub(crate) current_period: DatePeriod,
    pub(crate) previous_period: DatePeriod,
    pub(crate) end_exclusive: NaiveDate,
}

/// Validates `window_days` and splits `[end - 2N + 1, end]` into equal completed periods.
/// `end_date` defaults to yesterday and must never include today or future dates.
pub(crate) fn resolve_range(
    window_days: i64,
    end_date: Option<NaiveDate>,
    today: NaiveDate,
) -> Result<TrendsRange> {
    if !matches!(window_days, 7 | 14 | 30) {
        bail!("window_days must be 7, 14, or 30");
    }
    let yesterday = today.pred_opt().context("today underflows")?;
    let current_end = end_date.unwrap_or(yesterday);
    if current_end > yesterday {
        bail!("end_date must be no later than yesterday ({yesterday})");
    }
    let current_start = current_end
        .checked_sub_signed(Duration::days(window_days - 1))
        .context("end_date underflows")?;
    let previous_end = current_end
        .checked_sub_signed(Duration::days(window_days))
        .context("end_date underflows")?;
    let previous_start = current_end
        .checked_sub_signed(Duration::days(2 * window_days - 1))
        .context("end_date underflows")?;
    let end_exclusive = current_end.succ_opt().context("end_date overflows")?;
    Ok(TrendsRange {
        window_days: window_days as usize,
        current_period: DatePeriod {
            start_date: current_start,
            end_date: current_end,
        },
        previous_period: DatePeriod {
            start_date: previous_start,
            end_date: previous_end,
        },
        end_exclusive,
    })
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
pub(crate) struct PeriodStats {
    pub(crate) observed_days: usize,
    pub(crate) missing_days: usize,
    pub(crate) missing_rate: f64,
    pub(crate) mean: Option<f64>,
    pub(crate) median: Option<f64>,
    pub(crate) min: Option<f64>,
    pub(crate) max: Option<f64>,
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
pub(crate) struct TrendDay {
    pub(crate) date: NaiveDate,
    pub(crate) value: Option<f64>,
    pub(crate) rolling_mean_7d: Option<f64>,
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
pub(crate) struct TrendSeries {
    pub(crate) current: PeriodStats,
    pub(crate) previous: PeriodStats,
    pub(crate) change: Option<f64>,
    pub(crate) percent_change: Option<f64>,
    pub(crate) days: Vec<TrendDay>,
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
pub(crate) struct StepsTrendSeries {
    pub(crate) steps: TrendSeries,
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
pub(crate) struct ActivityTrendSeries {
    pub(crate) distance_meters: TrendSeries,
    pub(crate) active_calories_kcal: TrendSeries,
    pub(crate) total_calories_kcal: TrendSeries,
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
pub(crate) struct HeartRateTrendSeries {
    pub(crate) avg_bpm: TrendSeries,
    pub(crate) min_bpm: TrendSeries,
    pub(crate) max_bpm: TrendSeries,
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
pub(crate) struct SleepTrendSeries {
    pub(crate) minutes_asleep: TrendSeries,
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
pub(crate) struct TrendMetricReport<S> {
    pub(crate) status: MetricStatus,
    pub(crate) error: Option<String>,
    pub(crate) series: Option<S>,
}

impl<S> TrendMetricReport<S> {
    fn ok(series: S) -> Self {
        Self {
            status: MetricStatus::Ok,
            error: None,
            series: Some(series),
        }
    }

    fn permission_denied(error: String) -> Self {
        Self {
            status: MetricStatus::PermissionDenied,
            error: Some(error),
            series: None,
        }
    }

    fn failed(error: String) -> Self {
        Self {
            status: MetricStatus::Error,
            error: Some(error),
            series: None,
        }
    }
}

#[derive(Debug, Default, PartialEq, Serialize, JsonSchema)]
pub(crate) struct TrendMetricReports {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) steps: Option<TrendMetricReport<StepsTrendSeries>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) activity: Option<TrendMetricReport<ActivityTrendSeries>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) heart_rate: Option<TrendMetricReport<HeartRateTrendSeries>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sleep: Option<TrendMetricReport<SleepTrendSeries>>,
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
pub(crate) struct HealthTrends {
    pub(crate) source: &'static str,
    pub(crate) source_family: &'static str,
    pub(crate) window_days: usize,
    pub(crate) current_period: DatePeriod,
    pub(crate) previous_period: DatePeriod,
    pub(crate) requested_metrics: Vec<SummaryMetric>,
    pub(crate) metrics: TrendMetricReports,
}

pub(crate) fn build_trends(
    range: TrendsRange,
    requested_metrics: Vec<SummaryMetric>,
    inputs: SummaryInputs,
) -> HealthTrends {
    let aligned = align_inputs(
        range.previous_period.start_date,
        range.end_exclusive,
        inputs,
    );
    let mut metrics = TrendMetricReports::default();
    if let Some(outcome) = aligned.steps {
        metrics.steps = Some(map_metric(outcome, &range, |days| StepsTrendSeries {
            steps: build_series(
                &days
                    .iter()
                    .map(|v| v.map(|count| count as f64))
                    .collect::<Vec<_>>(),
                range,
            ),
        }));
    }
    if let Some(outcome) = aligned.activity {
        metrics.activity = Some(map_metric(outcome, &range, |days| ActivityTrendSeries {
            distance_meters: build_series(
                &days
                    .iter()
                    .map(|d| d.as_ref().and_then(|a| a.distance_meters))
                    .collect::<Vec<_>>(),
                range,
            ),
            active_calories_kcal: build_series(
                &days
                    .iter()
                    .map(|d| d.as_ref().and_then(|a| a.active_calories_kcal))
                    .collect::<Vec<_>>(),
                range,
            ),
            total_calories_kcal: build_series(
                &days
                    .iter()
                    .map(|d| d.as_ref().and_then(|a| a.total_calories_kcal))
                    .collect::<Vec<_>>(),
                range,
            ),
        }));
    }
    if let Some(outcome) = aligned.heart_rate {
        metrics.heart_rate = Some(map_metric(outcome, &range, |days| HeartRateTrendSeries {
            avg_bpm: build_series(
                &days
                    .iter()
                    .map(|d| d.as_ref().and_then(|h| h.avg_bpm))
                    .collect::<Vec<_>>(),
                range,
            ),
            min_bpm: build_series(
                &days
                    .iter()
                    .map(|d| d.as_ref().and_then(|h| h.min_bpm))
                    .collect::<Vec<_>>(),
                range,
            ),
            max_bpm: build_series(
                &days
                    .iter()
                    .map(|d| d.as_ref().and_then(|h| h.max_bpm))
                    .collect::<Vec<_>>(),
                range,
            ),
        }));
    }
    if let Some(outcome) = aligned.sleep {
        metrics.sleep = Some(map_metric(outcome, &range, |days| SleepTrendSeries {
            minutes_asleep: build_series(
                &days
                    .iter()
                    .map(|d| d.as_ref().and_then(|s| s.minutes_asleep.map(|m| m as f64)))
                    .collect::<Vec<_>>(),
                range,
            ),
        }));
    }

    HealthTrends {
        source: "google-health",
        source_family: SourceFamily::AllSources.name(),
        window_days: range.window_days,
        current_period: range.current_period,
        previous_period: range.previous_period,
        requested_metrics,
        metrics,
    }
}

fn map_metric<T, S>(
    outcome: MetricOutcome<Vec<Option<T>>>,
    range: &TrendsRange,
    build: impl FnOnce(&[Option<T>]) -> S,
) -> TrendMetricReport<S> {
    match outcome {
        MetricOutcome::Ok(days) if days.len() == range.window_days * 2 => {
            TrendMetricReport::ok(build(&days))
        }
        MetricOutcome::Ok(_) => TrendMetricReport::failed(ApiError::InvalidResponse.to_string()),
        MetricOutcome::PermissionDenied(err) => TrendMetricReport::permission_denied(err),
        MetricOutcome::Error(err) => TrendMetricReport::failed(err),
    }
}

fn build_series(combined: &[Option<f64>], range: TrendsRange) -> TrendSeries {
    let window = range.window_days;
    let (previous, previous_mean) = period_stats(&combined[..window]);
    let (current, current_mean) = period_stats(&combined[window..]);
    let (change, percent_change) = match (current_mean, previous_mean) {
        (Some(curr), Some(prev)) => {
            let diff = curr - prev;
            let pct = (prev != 0.0).then(|| round_dp(diff / prev * 100.0, 1));
            (Some(round_dp(diff, 2)), pct)
        }
        _ => (None, None),
    };
    let days = (0..window)
        .map(|offset| {
            let idx = window + offset;
            let mut count = 0usize;
            let mut sum = 0.0;
            for value in combined[idx - 6..=idx].iter().flatten() {
                count += 1;
                sum += value;
            }
            TrendDay {
                date: range.current_period.start_date + Duration::days(offset as i64),
                value: combined[idx].map(normalize_zero),
                rolling_mean_7d: (count >= 4).then(|| round_dp(sum / count as f64, 2)),
            }
        })
        .collect();

    TrendSeries {
        current,
        previous,
        change,
        percent_change,
        days,
    }
}

fn period_stats(values: &[Option<f64>]) -> (PeriodStats, Option<f64>) {
    let window = values.len();
    let mut observed: Vec<f64> = values.iter().copied().flatten().collect();
    let observed_days = observed.len();
    let missing_days = window - observed_days;
    let missing_rate = round_dp(missing_days as f64 / window as f64, 4);
    observed.sort_by(f64::total_cmp);

    let min = observed.first().map(|&v| round_dp(v, 2));
    let max = observed.last().map(|&v| round_dp(v, 2));
    let (mean, median, raw_mean) = if observed_days > 0 && 2 * observed_days >= window {
        let raw_mean = observed.iter().sum::<f64>() / observed_days as f64;
        let mid = observed_days / 2;
        let raw_median = if observed_days % 2 == 1 {
            observed[mid]
        } else {
            (observed[mid - 1] + observed[mid]) / 2.0
        };
        (
            Some(round_dp(raw_mean, 2)),
            Some(round_dp(raw_median, 2)),
            Some(raw_mean),
        )
    } else {
        (None, None, None)
    };

    (
        PeriodStats {
            observed_days,
            missing_days,
            missing_rate,
            mean,
            median,
            min,
            max,
        },
        raw_mean,
    )
}

fn round_dp(value: f64, places: i32) -> f64 {
    let factor = 10_f64.powi(places);
    normalize_zero((value * factor).round() / factor)
}

fn normalize_zero(value: f64) -> f64 {
    if value == 0.0 {
        0.0
    } else {
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::google_health::{
        data::{Activity, Sleep},
        parse_records, DaySteps, RecordKind,
    };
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

    fn steps_input(start: NaiveDate, values: &[Option<i64>]) -> SummaryInputs {
        let rows = values
            .iter()
            .enumerate()
            .map(|(offset, steps)| DaySteps {
                date: start + Duration::days(offset as i64),
                steps: *steps,
                presence: match steps {
                    None => "no_observation",
                    Some(0) => "true_zero",
                    Some(_) => "observed",
                },
            })
            .collect();
        SummaryInputs {
            steps: Some(MetricOutcome::Ok(rows)),
            ..Default::default()
        }
    }

    #[test]
    fn validates_windows_and_completed_end_dates() -> Result<()> {
        let today = d(2026, 10, 15);
        for window in [7, 14, 30] {
            let range = resolve_range(window, None, today)?;
            assert_eq!(range.window_days, window as usize);
            assert_eq!(range.current_period.end_date, d(2026, 10, 14));
            assert_eq!(range.end_exclusive, today);
            assert_eq!(
                (range.current_period.end_date - range.previous_period.start_date).num_days() + 1,
                window * 2
            );
            assert_eq!(
                range.previous_period.end_date.succ_opt(),
                Some(range.current_period.start_date)
            );
        }
        // Invalid windows, today, future dates, and underflow are rejected.
        for bad_window in [-7, 0, 1, 10, 29, 31] {
            assert!(resolve_range(bad_window, None, today).is_err());
        }
        assert!(resolve_range(7, Some(today), today).is_err());
        assert!(resolve_range(7, Some(d(2026, 10, 16)), today).is_err());
        assert!(
            resolve_range(30, Some(NaiveDate::MIN), NaiveDate::MIN.succ_opt().unwrap()).is_err()
        );

        // Leap day and month boundary splitting.
        let leap = resolve_range(7, Some(d(2024, 3, 2)), d(2024, 3, 3))?;
        assert_eq!(
            leap.current_period,
            DatePeriod {
                start_date: d(2024, 2, 25),
                end_date: d(2024, 3, 2),
            }
        );
        assert_eq!(
            leap.previous_period,
            DatePeriod {
                start_date: d(2024, 2, 18),
                end_date: d(2024, 2, 24),
            }
        );
        Ok(())
    }

    #[test]
    fn matches_fixture_a_exactly() -> Result<()> {
        let range = resolve_range(7, Some(d(2026, 10, 14)), d(2026, 10, 15))?;
        let values = [
            Some(4000),
            Some(6000),
            None,
            Some(5000),
            Some(7000),
            Some(8000),
            Some(6000),
            Some(5000),
            Some(0),
            Some(9000),
            None,
            Some(8000),
            Some(7000),
            Some(10000),
        ];
        let trends = build_trends(
            range,
            vec![SummaryMetric::Steps],
            steps_input(range.previous_period.start_date, &values),
        );
        assert_eq!(
            serde_json::to_value(&trends)?,
            json!({
                "source": "google-health",
                "source_family": "all-sources",
                "window_days": 7,
                "current_period": { "start_date": "2026-10-08", "end_date": "2026-10-14" },
                "previous_period": { "start_date": "2026-10-01", "end_date": "2026-10-07" },
                "requested_metrics": ["steps"],
                "metrics": {
                    "steps": {
                        "status": "ok",
                        "error": null,
                        "series": {
                            "steps": {
                                "current": { "observed_days": 6, "missing_days": 1, "missing_rate": 0.1429, "mean": 6500.0, "median": 7500.0, "min": 0.0, "max": 10000.0 },
                                "previous": { "observed_days": 6, "missing_days": 1, "missing_rate": 0.1429, "mean": 6000.0, "median": 6000.0, "min": 4000.0, "max": 8000.0 },
                                "change": 500.0,
                                "percent_change": 8.3,
                                "days": [
                                    { "date": "2026-10-08", "value": 5000.0, "rolling_mean_7d": 6166.67 },
                                    { "date": "2026-10-09", "value": 0.0, "rolling_mean_7d": 5166.67 },
                                    { "date": "2026-10-10", "value": 9000.0, "rolling_mean_7d": 5714.29 },
                                    { "date": "2026-10-11", "value": null, "rolling_mean_7d": 5833.33 },
                                    { "date": "2026-10-12", "value": 8000.0, "rolling_mean_7d": 6000.0 },
                                    { "date": "2026-10-13", "value": 7000.0, "rolling_mean_7d": 5833.33 },
                                    { "date": "2026-10-14", "value": 10000.0, "rolling_mean_7d": 6500.0 }
                                ]
                            }
                        }
                    }
                }
            })
        );
        Ok(())
    }

    #[test]
    fn matches_all_seven_day_edge_fixtures() -> Result<()> {
        let range = resolve_range(7, Some(d(2026, 10, 14)), d(2026, 10, 15))?;
        let run = |prev: [Option<i64>; 7], curr: [Option<i64>; 7]| {
            let mut combined = Vec::with_capacity(14);
            combined.extend_from_slice(&prev);
            combined.extend_from_slice(&curr);
            let out = build_trends(
                range,
                vec![SummaryMetric::Steps],
                steps_input(range.previous_period.start_date, &combined),
            );
            out.metrics.steps.unwrap().series.unwrap().steps
        };

        // Zero baseline.
        let zero = run([Some(0); 7], [Some(1000); 7]);
        assert_eq!(zero.change, Some(1000.0));
        assert_eq!(zero.percent_change, None);

        // Constant.
        let constant = run([Some(60); 7], [Some(60); 7]);
        assert_eq!(constant.change, Some(0.0));
        assert_eq!(constant.percent_change, Some(0.0));

        // Decrease.
        let dec = run([Some(8000); 7], [Some(6000); 7]);
        assert_eq!(dec.change, Some(-2000.0));
        assert_eq!(dec.percent_change, Some(-25.0));

        // Sparse current: 3 observed, 4 missing -> mean/median/change/percent null, min/max kept.
        let sparse = run(
            [Some(5000); 7],
            [Some(100), None, Some(300), None, Some(200), None, None],
        );
        assert_eq!(sparse.current.observed_days, 3);
        assert_eq!(sparse.current.missing_days, 4);
        assert_eq!(sparse.current.mean, None);
        assert_eq!(sparse.current.median, None);
        assert_eq!(sparse.current.min, Some(100.0));
        assert_eq!(sparse.current.max, Some(300.0));
        assert_eq!(sparse.change, None);
        assert_eq!(sparse.percent_change, None);
        // Trailing 7d window ending Oct 14 has only 3 observed days -> rolling_mean_7d null.
        assert_eq!(sparse.days[6].rolling_mean_7d, None);

        // Coverage boundary: 4 observed, 3 missing.
        let boundary = run(
            [Some(5000); 7],
            [
                Some(6000),
                None,
                Some(6000),
                None,
                Some(6000),
                Some(6000),
                None,
            ],
        );
        assert_eq!(boundary.current.mean, Some(6000.0));
        assert_eq!(boundary.change, Some(1000.0));
        assert_eq!(boundary.percent_change, Some(20.0));
        assert_eq!(boundary.days[6].rolling_mean_7d, Some(6000.0));

        // No baseline.
        let no_base = run([None; 7], [Some(5000); 7]);
        assert_eq!(no_base.previous.missing_rate, 1.0);
        assert_eq!(no_base.previous.mean, None);
        assert_eq!(no_base.previous.median, None);
        assert_eq!(no_base.previous.min, None);
        assert_eq!(no_base.previous.max, None);
        assert_eq!(no_base.change, None);
        assert_eq!(no_base.percent_change, None);

        // Odd median.
        let odd = run(
            [Some(1); 7],
            [
                Some(1),
                Some(2),
                Some(3),
                Some(4),
                Some(5),
                Some(6),
                Some(70),
            ],
        );
        assert_eq!(odd.current.median, Some(4.0));
        assert_eq!(odd.current.mean, Some(13.0));
        Ok(())
    }

    #[test]
    fn enforces_coverage_thresholds_for_14_and_30_day_windows_and_rounds_half_away_from_zero() {
        for (window, min_obs) in [(14_i64, 7_usize), (30_i64, 15_usize)] {
            let range = resolve_range(window, Some(d(2026, 10, 14)), d(2026, 10, 15)).unwrap();
            let mut vals = vec![Some(100_i64); window as usize];
            vals.extend((0..window as usize).map(|i| (i < min_obs - 1).then_some(200)));
            let below = build_trends(
                range,
                vec![SummaryMetric::Steps],
                steps_input(range.previous_period.start_date, &vals),
            );
            assert_eq!(
                below
                    .metrics
                    .steps
                    .unwrap()
                    .series
                    .unwrap()
                    .steps
                    .current
                    .mean,
                None
            );
            vals[window as usize + min_obs - 1] = Some(200);
            let at = build_trends(
                range,
                vec![SummaryMetric::Steps],
                steps_input(range.previous_period.start_date, &vals),
            );
            let series = at.metrics.steps.unwrap().series.unwrap().steps;
            assert_eq!(series.current.mean, Some(200.0));
            assert_eq!(series.percent_change, Some(100.0));
        }
        assert_eq!(round_dp(-0.001, 2).to_bits(), 0.0_f64.to_bits());
        assert_eq!(round_dp(2.5, 0), 3.0);
        assert_eq!(round_dp(-2.5, 0), -3.0);
    }

    #[test]
    fn handles_partial_activity_dst_cross_boundary_sleep_and_failed_metrics() -> Result<()> {
        // DST fall-back week (2026-11-01) included in current period.
        let range = resolve_range(7, Some(d(2026, 11, 2)), d(2026, 11, 3))?;
        let activity = (0..14)
            .map(|offset| Activity {
                date: range.previous_period.start_date + Duration::days(offset),
                distance_meters: Some(1000.0),
                active_calories_kcal: (offset >= 7).then_some(300.0),
                total_calories_kcal: None,
            })
            .collect();
        // Overlapping sleep across previous/current boundary (Oct 26 / Oct 27); only main_sleep kept.
        let sleep = parse_sleep(json!([
            {"sleep":{"interval":{"startTime":"2026-10-26T15:00:00Z","endTime":"2026-10-26T15:50:00Z","endUtcOffset":"28800s"},
             "summary":{"minutesAsleep":"45"},"metadata":{"mainSleep":false}}},
            {"sleep":{"interval":{"startTime":"2026-10-26T15:00:00Z","endTime":"2026-10-26T16:10:00Z","endUtcOffset":"28800s"},
             "summary":{"minutesAsleep":"60"},"metadata":{"mainSleep":true}}},
            {"sleep":{"interval":{"startTime":"2026-10-31T20:00:00Z","endTime":"2026-11-01T04:30:00Z","endUtcOffset":"-18000s"},
             "summary":{"minutesAsleep":"400"}}},
            {"sleep":{"interval":{"startTime":"2026-11-01T05:00:00Z","endTime":"2026-11-01T12:00:00Z","endUtcOffset":"-18000s"},
             "summary":{"minutesAsleep":"420"}}}
        ]));
        let trends = build_trends(
            range,
            SummaryMetric::ALL.to_vec(),
            SummaryInputs {
                steps: Some(MetricOutcome::PermissionDenied("PERMISSION_DENIED".into())),
                activity: Some(MetricOutcome::Ok(activity)),
                heart_rate: Some(MetricOutcome::Error("TEMPORARY_FAILURE".into())),
                sleep: Some(MetricOutcome::Ok(sleep)),
            },
        );
        let steps = trends.metrics.steps.unwrap();
        assert_eq!(steps.status, MetricStatus::PermissionDenied);
        assert!(steps.series.is_none());

        let hr = trends.metrics.heart_rate.unwrap();
        assert_eq!(hr.status, MetricStatus::Error);
        assert!(hr.series.is_none());

        let act = trends.metrics.activity.unwrap().series.unwrap();
        assert_eq!(act.distance_meters.current.observed_days, 7);
        assert_eq!(act.active_calories_kcal.previous.observed_days, 0);
        assert_eq!(act.active_calories_kcal.current.observed_days, 7);
        assert_eq!(act.active_calories_kcal.change, None);
        assert_eq!(act.total_calories_kcal.current.observed_days, 0);

        let sl = trends.metrics.sleep.unwrap().series.unwrap().minutes_asleep;
        assert_eq!(sl.previous.observed_days, 0);
        // Oct 27 (60), Oct 31 (400), Nov 1 (420) -> 3 observed days in current period.
        assert_eq!(sl.current.observed_days, 3);
        assert_eq!(sl.current.min, Some(60.0));
        assert_eq!(sl.current.max, Some(420.0));
        assert_eq!(sl.current.mean, None);
        Ok(())
    }
}
