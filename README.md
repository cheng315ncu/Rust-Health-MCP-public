# Rust-Health-MCP

Device-agnostic health data source for multiple wearables, served over MCP via the [Google Health API v4](https://developers.google.com/health).

```text
server/            Rust crate: health-mcp CLI and MCP server
  src/main.rs        CLI commands and loopback server startup
  src/upgrade.rs     Verified release upgrades
  src/mcp.rs         MCP tool definitions and input validation
  src/summary.rs     Pure daily health summary alignment and statistics
  src/trends.rs      Pure trend period comparison, coverage, and rounding
  src/google_auth.rs OAuth, credential store, tool data assembly
  src/google_health.rs, src/google_health/data.rs
                     Google Health HTTP client and response mapping
```

## Quick Start

### Install a release

Open [GitHub Releases](https://github.com/cheng315ncu/Rust-Health-MCP-public/releases/latest) and download **both** the `.tar.gz` archive and its matching `.tar.gz.sha256` file into the same directory. Use `uname -sm` to choose the archive:

| System | Archive suffix |
| --- | --- |
| macOS (Apple silicon or Intel) | `macos-universal` |
| Linux ARM64 (`aarch64`) | `linux-aarch64` |
| Linux Intel/AMD (`x86_64`) | `linux-x86_64` |

In the download directory, set `archive` to the exact filename you downloaded. Verify the checksum **before** extracting. The commands below install only if verification succeeds:

```sh
archive=health-mcp-v0.5.1-linux-x86_64.tar.gz
shasum -a 256 -c "$archive.sha256" &&
  tar -xzf "$archive" health-mcp &&
  mkdir -p "$HOME/.local/bin" &&
  install -m 755 health-mcp "$HOME/.local/bin/health-mcp"
```

On Linux, `sha256sum -c "$archive.sha256"` also works. If verification fails, stop and download both files again. Ensure `~/.local/bin` is on your `PATH` (for this shell: `export PATH="$HOME/.local/bin:$PATH"`).

### Or build from source

From the repository root with [rustup](https://rustup.rs/) installed:

```sh
cd server
cargo test --workspace --all-features --locked
cargo install --path . --locked
```

### Upgrade

Run `health-mcp upgrade` (v0.6.0 and later) to install the latest stable GitHub release. On v0.5.1, run `health-mcp --upgrade`; later versions still accept that flag. For v0.5.0 and earlier, install a newer release manually once.

The command needs `tar` and write access to the executable’s directory. It checks the archive’s SHA-256 and runs the downloaded binary with `--version` before replacing the current executable. It skips equal or older versions. Restart any running server to use the new version. Google credentials stay in place.

### Authorize Google Health and start the server

1. In the [Google Cloud console](https://console.cloud.google.com/), enable the Google Health API for your project. Configure the OAuth consent screen and the [three read-only scopes](#auth--scopes). If the app is in Testing, add your Google account as a test user.
2. Create an OAuth client of type **Desktop app**. Download its JSON file and keep it outside the repository. Replace the path below with the path to that file.
3. Run `google auth` and approve access in the browser on the same machine. Add `--no-browser` to print the link if the browser doesn't open automatically.

```sh
health-mcp google auth --client /absolute/path/to/client-desktop.json
health-mcp google status --online   # verify the connection
health-mcp serve
```

Leave the server running and connect your MCP client using **Streamable HTTP** at `http://127.0.0.1:8213/mcp` (set `HEALTH_MCP_PORT` to change the port). Call `status` to check the cached state without reading measurements. Optionally run `health-mcp google probe` to check which data is available for your account.

The server reads Google Health live and caches no health measurements. OAuth credentials and private probe reports live outside the checkout in `~/.health-mcp/google-health/` (override with `GOOGLE_HEALTH_CONFIG_DIR`) with `0700`/`0600` permissions.

> **Loopback only:** The HTTP MCP endpoint binds `127.0.0.1` with no authentication. Responses contain private health measurements and should only be exposed to local clients.

## MCP Tools

| Tool | Arguments | Output |
| --- | --- | --- |
| `daily` | `start_date`, `end_date` | Daily step totals (`steps`, `presence`, `complete`) |
| `daily_activity` | `start_date`, `end_date` | Daily `distance_meters`, `active_calories_kcal`, `total_calories_kcal`, `complete` |
| `daily_heart_rate` | `start_date`, `end_date` | Daily heart rate rollups (`avg_bpm`, `min_bpm`, `max_bpm`, `complete`) |
| `sleep` | `start_date`, `end_date`, `page_token?`, `reconciled?` | Sessions, stages, and minute summaries selected by local **wake date** |
| `exercise` | `start_date`, `end_date`, `page_token?`, `reconciled?` | Sessions selected by local **start date** with calorie, distance, step, and avg-HR summaries |
| `daily_spo2` | `start_date`, `end_date`, `page_token?`, `reconciled?` | Daily SpO₂ `average_percent`, confidence bounds, and std dev by local date |
| `body` | `metric` (`weight` \| `height` \| `body_fat`), `start_date`, `end_date`, `page_token?`, `reconciled?` | Body measurements (`weight_kg`, `height_cm`, or `body_fat_percent`) by local date |
| `heart_rate` | `start_time`, `end_time`, `page_token?`, `reconciled?` | Timestamped bpm samples; pass an exercise interval to fetch workout HR |
| `health_summary` | `start_date`, `end_date`, `metrics?` (`steps`, `activity`, `heart_rate`, `sleep`) | Multi-metric daily overview (<= 31 days) with per-metric status, coverage, and period stats |
| `health_trends` | `window_days` (`7` \| `14` \| `30`), `end_date?`, `metrics?` | Adjacent completed-day period comparison with per-series stats, changes, and 7-day rolling means |
| `status` | none | Sanitized cached connection state, per-scope grant flags, and refresh token age warning |

Example calls:

```json
{"name":"health_summary","arguments":{"start_date":"2026-10-09","end_date":"2026-10-15"}}
{"name":"health_trends","arguments":{"window_days":7,"end_date":"2026-10-14","metrics":["steps"]}}
{"name":"sleep","arguments":{"start_date":"2026-10-09","end_date":"2026-10-15"}}
{"name":"heart_rate","arguments":{"start_time":"2026-10-09T14:00:00+08:00","end_time":"2026-10-09T15:00:00+08:00"}}
```

## Data Contract

All eleven tools advertise an `outputSchema`. Successful calls return the same JSON object in `structuredContent` and as a text block for clients that read `content`.

- **Date & time bounds:** Single-metric date tools take inclusive `YYYY-MM-DD`, at most **92 days**, ending no later than today. `health_summary` takes inclusive local `YYYY-MM-DD`, at most **31 days**, ending no later than today. `health_trends` takes `window_days` (`7`, `14`, or `30`) and optional `end_date` defaulting to yesterday (today and future dates are rejected). `heart_rate` takes a closed-open `[start_time, end_time)` RFC3339 interval with explicit offsets, at most **14 days**, ending no later than now.
- **Missing vs zero:** Missing daily measurements stay `null`; recorded zeros stay `0`. Today has `complete: false` independently of whether observations exist.
- **Summary coverage** — `health_summary` defaults to steps, activity, heart rate and sleep. It queries only the selected metrics, with at most four simultaneous upstream requests per call. Each metric has a 180-second deadline and reports its own status (`ok`, `permission_denied` or `error`). A timeout or a failed or truncated page discards only that metric’s results. Its observed and missing day counts are then `null`.
- **Trends** — `health_trends` fetches each requested metric once over the combined 14-, 28-, or 60-day range, reusing the same alignment, concurrency limit, 180-second deadline, scopes, and sleep page cap. Each series reports `mean`/`median` only when at least half the window is observed, compares means (never totals), sets `percent_change` to `null` when the previous mean is zero or missing, and emits `series: null` when `status` is not `ok`.
- **Sleep totals** — Reconciled sessions count toward their local wake date. If any session lacks a measurement, that day’s total for the measurement is `null`. The session count and other measurements remain available. Period sleep totals and averages use days with known minutes asleep. `daily_spo2` remains separate because Google Health groups oxygen saturation by UTC wake date.
- **Units & semantics:** Active calories are included in total calories (never add them). Exercise summaries keep wire units (`distance_millimeters`, `calories_kcal`); `active_duration` is a protobuf duration string (e.g. `"123.5s"`). `body` projects `weight_kg`, `height_cm`, and `body_fat_percent` (notes omitted). SpO₂ `lower_bound_percent`/`upper_bound_percent` are API confidence bounds, not min/max readings; days without a record are omitted.
- **Pagination & windows:** `sleep`, `exercise`, `daily_spo2`, and `body` return up to **25** records per page; `heart_rate` returns up to **1000**. When `has_more` is `true`, pass `next_page_token` as `page_token` with the same range. Empty pages mean no records, not zero values. Daily rollups use 90-day windows (14 days for `total-calories` and `daily_heart_rate`), with a 180s deadline and bounded concurrency.
- **Sources & privacy:** Daily aggregates use Google Health's reconciled `all-sources` family. Record tools default to raw `dataPoints.list` across all connected apps/devices (`reconciled: false`) — do not sum overlapping sessions or assume Xiaomi Watch 2 provenance; pass `reconciled: true` to query `dataPoints:reconcile` with `all-sources`. Account IDs, source IDs, and raw metadata are stripped.

## Auth & Scopes

`google auth` uses PKCE (S256), `access_type=offline`, and a one-time loopback callback in the system browser, requesting three read-only scopes:

- `googlehealth.activity_and_fitness.readonly` — `daily`, `daily_activity`, `exercise`, `health_summary` (`steps`, `activity`), `health_trends` (`steps`, `activity`)
- `googlehealth.sleep.readonly` — `sleep`, `health_summary` (`sleep`), `health_trends` (`sleep`)
- `googlehealth.health_metrics_and_measurements.readonly` — `heart_rate`, `daily_heart_rate`, `daily_spo2`, `body`, `health_summary` (`heart_rate`), `health_trends` (`heart_rate`)

`status` reports `activity_scope_granted`, `sleep_scope_granted`, `health_metrics_scope_granted`, `refresh_token_age_days`, and `reauth_recommended` (`true` when age >= 6 days; this warns about the 7-day refresh-token expiry of OAuth clients in Testing mode, so ignore it for a Production client). Missing scopes require `google auth --reconsent`; expired or revoked tokens always return an error, never empty data. Use `google disconnect` to disable local access and revoke tokens.

## Limitations

Data reaches this server via **Mi Fitness → Health Connect → Google Health → `health-mcp`** (official, scoped, revocable — no unofficial Xiaomi cloud client):

- **Coverage:** Only types Mi Fitness writes to Health Connect and Google Health exposes. Run `google probe` to check availability for your account. Mi-specific metrics (stress, GPS routes, per-second workout detail) are omitted, never estimated.
- **Freshness:** Watch → Mi Fitness and phone Health Connect → Google Health syncs must both complete before today's data appears.
- **Testing OAuth expiry:** While the Google OAuth app is in Testing mode, refresh tokens expire after ~7 days. Run `google auth --reconsent` when `status` reports `needs_authorization`.

## Verification and delivery

See the [verification matrix](docs/data-availability.md) for offline checks, opt-in local Google Health verification and manual phone comparisons. Do not configure personal Google credentials in GitHub. See [plan.md](plan.md) for remaining work.

- **CI** runs on pull requests, pushes to `main`, weekly and on manual dispatch. Linux and Intel macOS run formatting, Clippy, locked tests, a build and offline MCP checks. Linux also checks RustSec advisories.
- **Release rehearsal:** dispatch `release` from GitHub Actions to run CI and build the three archives without publishing. Download the workflow artifacts to inspect them.
- **Publishing:** merge the reviewed version bump (including `server/Cargo.lock`) through a PR, wait for `main` CI, then push the matching `vMAJOR.MINOR.PATCH` tag on that commit. The release workflow reruns CI, checks the package version, tests the Linux ARM64 target, verifies the universal macOS slices and smoke-tests each extracted archive, including native runs on Intel and Apple Silicon. Only the final tag-push job can write a GitHub Release, after all three archives and SHA-256 sidecars pass verification.

## References

- [users.dataTypes.dataPoints.list](https://developers.google.com/health/reference/rest/v4/users.dataTypes.dataPoints/list)
- [users.dataTypes.dataPoints.reconcile](https://developers.google.com/health/reference/rest/v4/users.dataTypes.dataPoints/reconcile)
- [users.dataTypes.dataPoints](https://developers.google.com/health/reference/rest/v4/users.dataTypes.dataPoints)
- [users.dataTypes.dataPoints.dailyRollUp](https://developers.google.com/health/reference/rest/v4/users.dataTypes.dataPoints/dailyRollUp)
- [HeartRateRollupValue](https://developers.google.com/health/reference/rest/v4/HeartRateRollupValue)
- [users.getIdentity](https://developers.google.com/health/reference/rest/v4/users/getIdentity)
- [Google Health OAuth Scopes](https://developers.google.com/health/scopes)

## License

Licensed under the [Apache License 2.0](LICENSE).
