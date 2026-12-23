# `health_trends` specification (v0.6.0)

Status: **approved, not implemented.** Compares two equal, adjacent periods of completed local days using the same normalized daily values as `health_summary`. Rust computes the numbers; the MCP client explains them. No diagnoses, scores or estimated values.

## Input

| Field | Type | Rule |
| --- | --- | --- |
| `window_days` | integer, required | `7`, `14` or `30`; anything else is an error |
| `end_date` | `YYYY-MM-DD`, optional | Last day of the current period. Defaults to yesterday and must be no later than yesterday |
| `metrics` | list, optional | `steps`, `activity`, `heart_rate`, `sleep`; same defaults and deduplication as `health_summary`; an empty list is an error |

For window `N` and end date `E`, both ranges inclusive:

- Current period: `E - (N - 1)` to `E`
- Previous period: `E - (2N - 1)` to `E - N`

Today is always excluded because it is incomplete. A completed day can still change if a device syncs late.

## Series

Each series has its own coverage, because one field can be missing on a day when another is present.

| Metric | Series | Daily value |
| --- | --- | --- |
| `steps` | `steps` | count |
| `activity` | `distance_meters`, `active_calories_kcal`, `total_calories_kcal` | Daily total; active is included in total |
| `heart_rate` | `avg_bpm`, `min_bpm`, `max_bpm` | Daily average, minimum and maximum; none is resting heart rate |
| `sleep` | `minutes_asleep` | Total by local wake date, including naps; unknown if any session that day is incomplete |

## Statistics

For each series and period:

- `observed_days`, `missing_days`, and `missing_rate = missing_days / N`.
- `min` and `max`: extrema of observed daily values; null when nothing was observed.
- `mean` and `median`: over observed days only. An even count uses the mean of the two middle values.
- `mean` and `median` are null when coverage is insufficient. Coverage is sufficient when `2 * observed_days >= N`: at least 4 of 7, 7 of 14, or 15 of 30 days.

An observed zero is a value. A missing day never becomes zero and never enters a denominator.

Comparison of the current period with the previous one:

- `change = current.mean - previous.mean`
- `percent_change = change / previous.mean * 100`
- Both are null if either mean is null. `percent_change` is also null when the previous mean is zero.
- Totals are not compared, because unequal coverage would look like a change in behavior.

Rolling mean:

- `rolling_mean_7d` is a trailing seven-day mean ending on each day of the current period.
- The previous period supplies the six earlier days, so the first days need no special case.
- It is null when fewer than 4 of the 7 days were observed.

Calculate with unrounded values and round only on output, half away from zero: statistics, `change` and rolling means to 2 decimals, `percent_change` to 1, `missing_rate` to 4. Normalize negative zero to zero.

## Output

`metrics` contains only requested metrics. Text and structured results are identical. Per-metric `status` and `error` follow `health_summary`: `ok`, `permission_denied` or `error`. A metric that is not `ok` has `series: null`, so a failed query is never reported as missing days. One failed metric leaves the others intact.

Abbreviated example (dates and values are synthetic; `days` shows two of seven entries):

```json
{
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
            { "date": "2026-10-11", "value": null, "rolling_mean_7d": 5833.33 }
          ]
        }
      }
    }
  }
}
```

## Hand-checked fixtures

Fixture A, the example above:

- Previous: `4000, 6000, null, 5000, 7000, 8000, 6000`. Sum 36000 / 6 = 6000. Sorted middle values 6000 and 6000, median 6000.
- Current: `5000, 0, 9000, null, 8000, 7000, 10000`. Sum 39000 / 6 = 6500. Sorted middle values 7000 and 8000, median 7500.
- Change 500; 500 / 6000 = 8.333…%, reported as 8.3.
- Rolling means: `6166.67, 5166.67, 5714.29, 5833.33, 6000, 5833.33, 6500`.

Other seven-day cases:

| Case | Previous | Current | Expected |
| --- | --- | --- | --- |
| Zero baseline | seven zeros | seven × 1000 | change 1000, percent null |
| Constant | seven × 60 | seven × 60 | change 0, percent 0 |
| Decrease | seven × 8000 | seven × 6000 | change -2000, percent -25 |
| Sparse current | seven × 5000 | 3 observed, 4 missing | current mean and median null; min and max kept; change and percent null |
| Coverage boundary | seven × 5000 | 4 × 6000, 3 missing | mean 6000, change 1000, percent 20 |
| No baseline | seven missing | seven × 5000 | previous statistics null, missing rate 1; change and percent null |
| Odd median | seven × 1 | `1, 2, 3, 4, 5, 6, 70` | current median 4, mean 13 |

Also test all three windows, leap dates, month boundaries, daylight-saving transitions, partial activity fields, overlapping sleep across the period boundary, partial grants, timeouts, and rejection of today or future end dates.

## Implementation notes

- Fetch each metric once for the combined 14, 28 or 60 days, then split in memory.
- `build_summary` enforces the 31-day limit and mixes date alignment with statistics. Extract the alignment for both tools; keep the `health_summary` limit, schema and results unchanged.
- Keep the existing four-request concurrency limit, 180-second budget per metric, scopes and sleep page cap. No cache.
- Expected upstream requests for all metrics at `window_days: 30`: 1 for steps, 7 for activity, 5 for heart rate and at least 1 for sleep (25 sessions per page), so about 16 with one or two sessions a day, before retries.
- Discovery grows from ten to eleven tools; update the smoke inventory, README and verification matrix in the same PR.

## Out of scope for v0.6.0

Weekday/weekend grouping, custom windows, arbitrary comparison periods, significance claims and sleep-stage trends. Clients can group the returned daily values by weekday themselves.
