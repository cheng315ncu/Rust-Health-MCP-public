# Google Health verification matrix

The server reads Google Health, not the watch. A successful query with no observations does not establish whether a device, sync step, or account supports that metric. Keep individual results private. Never attach responses, credentials, probe reports, screenshots, or measurement values to issues or CI logs.

## Repeatable checks

From the repository root, use Python 3.10+ with `jsonschema` 4.23.0 (test-only; no Python dependency for the server):

```sh
(cd server && cargo build --locked)
python3 scripts/test_smoke.py
python3 scripts/smoke-test.py server/target/debug/health-mcp
# Only on your own machine, after authorization, with consent to read measurements:
python3 scripts/smoke-test.py server/target/debug/health-mcp --live
```

The default run starts a loopback server on an OS-assigned port with a temporary `GOOGLE_HEALTH_CONFIG_DIR`. It checks discovery, input and output schema syntax, and cached CLI/MCP status without an account. Live mode uses the configured account, may refresh credentials, and refuses to run under CI. Both modes stop their own server. Only fixed case labels and outcomes are printed.

Live mode checks structured results against their advertised schema and compares JSON text. `PASS` means the sample contains an observation, not that the phone agrees. `EMPTY` means no observation in the sampled data; it is not an error. `FAIL` makes the run exit nonzero. Resolve authorization problems locally with `health-mcp google status --online` and, if required, `health-mcp google auth --reconsent` before rerunning.

| Tool | Automated sample | Manual comparison after sync |
| --- | --- | --- |
| `status` | Cached CLI vs MCP, connection state | Confirm expected grants and reauthorization advice |
| `daily` | Dates, completion, missing vs zero | Compare a completed day's steps |
| `daily_activity` | Distance and calorie rollups | Compare meters and kcal; active is included in total |
| `daily_heart_rate` | Daily rollup windows | Compare average, min and max bpm, not resting bpm |
| `sleep` | Raw and reconciled sessions | Check local wake date, overnight stages, naps and overlaps |
| `exercise` | Raw and reconciled sessions | Check local start date, duration, millimeters and kcal |
| `daily_spo2` | Raw and reconciled records | Compare percent; confidence bounds are not extrema |
| `body` | Weight, height and body fat, both source modes | Check kg, cm and percent independently |
| `heart_rate` | UTC intervals, both source modes | Compare timestamps with local offsets and midnight boundaries |
| `health_summary` | 1, 7 and 30d overviews, coverage and per-metric status | Compare aligned days against individual tools; today is `complete: false` |
| `health_trends` | 7, 14 and 30d comparisons ending yesterday, per-metric status and series | Compare period stats, nulls and trailing 7-day means against hand calculations |

Date queries cover the last 1, 7, 30 and 92 calendar days including today (`health_summary` caps at 31 days and runs 1, 7 and 30; `health_trends` runs 7, 14 and 30 completed days ending yesterday). Heart-rate samples use 1 and 7 days instead (14-day API limit). Run away from local midnight. Record checks follow one continuation when present, not the full history. The matrix can issue dozens of reads plus upstream windowing and retries; do not schedule it. Compare overlapping sources without summing them. Repeat after both phone sync steps to investigate gaps; do not infer the cause from missing data. Record only pass/empty/failure categories privately.
