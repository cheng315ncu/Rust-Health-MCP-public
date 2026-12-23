# Rust-Health-MCP development plan

Baseline: v0.5.1. Later versions are proposed milestones, not published releases. Keep the ten existing tools compatible. Prioritize trustworthy observations over more tools. Rust computes deterministic statistics; the MCP client explains them.

## Phase 1 closeout — reliability and delivery (v0.4.1, P0)

- [ ] **Pending verification:** Run the [verification matrix](docs/data-availability.md) on each supported account configuration before claiming device coverage. Resolve any authorization or API failures and rerun affected cases. Compare completed days against the phone after both sync steps, including overnight sleep, naps, overlapping sources, units and time-zone boundaries. Keep personal results out of the repository. (The comparison against the phone and watch has not been confirmed yet.)
- [x] Add synthetic regression tests for transport timeouts, interrupted responses, recovery after peer disconnects and exhausted 5xx retries. Preserve bounded retry and one refresh/replay on 401.
- Release checklist: run the GitHub release workflow manually and inspect all three downloads. Verify SHA-256 before extraction. Test the universal binary on Apple Silicon as well as Intel; checking both slices is not an execution test on both architectures.
- Release checklist: review the patch through a PR. Update the package and lockfile together, wait for green main CI, then tag the reviewed commit. Check the published assets and repeat the offline smoke test from a fresh directory.

Exit: no unexplained contract failures, known coverage limitations documented without personal data, and reproducible offline checks for each distribution.

## Phase 2 — daily health summary (v0.5.0, P0)

- [x] Define `health_summary(start_date, end_date, metrics)` with inclusive local dates, at most 31 days, no future dates, an explicit metric allowlist and typed output. Agree on the schema and synthetic examples before implementation.
- [x] Start with steps, activity and daily heart rate. Use actual average/minimum/maximum bpm; do not label an average as resting heart rate. Include sleep and SpO₂ only once reconciliation, pagination and local date semantics are verified. (Included reconciled `sleep` aligned via `endTime + endUtcOffset`; deferred `spo2` because Google Health sets `daily-oxygen-saturation.date` from UTC wake date.)
- [x] Reuse `GoogleClient`, the shared HTTP pool and existing scopes. Bound total concurrent work across metrics. Query only requested metrics. Do not add a persistent cache. Keep date alignment and statistics separate from I/O.
- [x] Represent missing values as null and preserve observed zeros. Track per-metric observed, missing and requested days. Mark today incomplete independently of whether observations exist. Report missing permission and failed queries separately from missing observations. Never report a truncated page as complete.
- [x] Test partial grants, all-empty intervals, duplicate sessions, failed pages, leap dates, midnight and daylight-saving boundaries. Verify identical text and structured results, discovery of ten tools, and unchanged contracts for the original nine. Update the smoke inventory and README in the same PR.

- [x] Verify the seven-day overview against all four individual tools, including both reconciled sleep pages. Confirm that one timed-out metric leaves successful results intact and that incomplete sleep sessions preserve unknown values.

Phase 2 verification used synthetic data. One seven-day call issued seven upstream requests, peaked at four concurrent requests and returned 2,037 bytes of compact summary JSON. Median client latency was 5.274 ms across 11 local debug runs against the loopback fixture, excluding serialization and MCP transport. Live latency depends on Google Health. The v0.5.0 release build advertised ten tools and matched all nine v0.4.1 input and output schemas.

## Phase 3 — trends and comparisons (v0.6.0, P1)

The [`health_trends` specification](docs/health-trends.md) is approved and is the source of truth for inputs, statistics, null rules, rounding, output and fixtures. If the code makes a rule impractical, stop and ask instead of changing the rule. Work through the PRs in order, each on its own branch from an up-to-date `main`.

### PR 1 — specification (docs only)

- [ ] Commit `docs/health-trends.md` and this plan from the local branch `docs/health-trends-spec`. No code changes.

### PR 2 — shared daily alignment (refactor only)

- [ ] First add a synthetic characterization test that pins the complete `health_summary` JSON: all four metrics, missing values, observed zeros, a permission failure, a query failure and overlapping sleep. It must pass on the unmodified code.
- [ ] Extract daily alignment from `build_summary` and the `apply_*` functions in `server/src/summary.rs`, separate from statistics and from the 31-day check, so it accepts 60 days.
- [ ] Deduplicate sleep over the whole fetched range before splitting it by day or period. Otherwise a night crossing the period boundary can count twice.
- Done when: existing tests pass unedited, the pinned JSON is identical, and the `health_summary` 31-day limit and schemas are unchanged.

### PR 3 — statistics (pure functions)

- [ ] Add `server/src/trends.rs` with period splitting, coverage, mean, median, extrema, changes, rolling means and output rounding. No I/O, clock or credential access; pass dates in.
- [ ] Test every hand-checked fixture and edge case in the specification that does not need the network. Compare period means, never totals.
- Done when: all fixtures match. If unused code fails Clippy before the tool exists, merge this PR into PR 4 rather than adding `allow(dead_code)`.

### PR 4 — MCP tool

- [ ] Add the `health_trends` fetch to `server/src/google_auth/client.rs`, reusing the `health_summary` helpers. Fetch each metric once for both periods. Keep the four-request limit, 180-second budget, existing scopes and sleep page cap. No cache.
- [ ] Register the typed tool in `server/src/mcp.rs`. Reject today and future end dates. A missing permission, failed query or timeout affects only its own metric.
- [ ] Update tool discovery from ten to eleven in the Rust tests and `scripts/smoke-test.py`, plus the README and `docs/data-availability.md`.
- Done when: text and structured results are identical, partial-grant and timeout tests pass, and the existing ten tool schemas are unchanged.

### Rules for every PR

- Run from `server/`: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` and `cargo test --workspace --all-features --locked`. Then run deslop and the offline smoke checks in `docs/data-availability.md`.
- Use synthetic data only. Do not run `--live`, read real health data or commit measurements or credentials.
- Do not change the version, tag, publish, add permissions or include dependency updates.
- Open the PR, wait for Linux and macOS CI, then stop. Merge only after the owner approves.

### Release gate (owner)

- [ ] Complete the pending phone and watch comparison in Phase 1 before tagging v0.6.0. Synthetic tests prove the calculations, not that Google Health agrees with the watch. Development does not depend on this step.

Deferred: weekday/weekend grouping, custom windows and arbitrary comparison periods.

Exit: fixed examples agree with hand calculations. No diagnoses, inferred stress scores or invented measurements.

## Phase 4 — additional metrics (v0.7.0, P1)

- [ ] Investigate HRV, respiratory rate and sleeping heart rate first; consider skin temperature, blood pressure, glucose and VO₂ max later. These are candidates, not claims of API support.
- [ ] Verify each link: device → Mi Fitness → Health Connect → Google Health → official API. Record documented fields, units, scope requirements, availability limitations and reconciliation rules in the matrix. Obtain explicit review before expanding permissions.
- [ ] Ship only verified metrics with typed schemas, privacy checks and synthetic end-to-end fixtures. Defer proprietary stress scores, GPS routes and unofficial cloud integrations.

## Phase 5 — usability and performance (v0.8.0, P2)

- [ ] Test client configuration examples and prompts. Improve tool selection descriptions. Add a local-first `doctor` command only for gaps not covered by `google status` and `google probe`; require opt-in for online checks.
- [ ] Benchmark requests, p50/p95 latency, payload bytes and estimated token use on synthetic 1-, 7- and 30-day workloads. Consider request coalescing or short-lived in-memory caching only for measured bottlenecks, with account isolation and invalidation tests.
- [ ] Reassess `chrono` maintenance and migration cost separately from feature work. Keep RustSec advisories visible.

## Stable release (v1.0.0)

Freeze documented CLI, MCP, error and pagination contracts after compatibility testing with multiple clients. Document supported targets, credential lifecycle, upgrades, rollback and limitations. Require an installation rehearsal and a reviewed release checklist. Keep loopback-only serving, read-only scopes and sanitized logging. Multi-user hosting, persistent measurement storage and a web dashboard are out of scope.

For each milestone: run formatting, warnings-as-errors Clippy, locked workspace tests, release build, deslop and offline smoke checks. Keep live reads local and optional, never in GitHub Actions. Separate dependency changes from feature PRs.
