# Ballast paper decisions implementation plan

> **For agentic workers** use subagent-driven development or executing-plans, one tested increment at a time. Observe the repository's trunk workflow and paper-only boundary.

**Goal**

Explain every missed decision, restore measurable access to closed market data and test whether a strategy improves weekly after-cost returns at acceptable downside.

**Architecture**

Extend the existing Rust engine and SQLite evidence. Compare independent closed intervals with the original stream before changing which path may trade. Keep the weekly calendar and the offline research harness independently testable. Preserve the deployed trial, risk code, market permissions, operator controls and advice boundary.

**Tech stack**

Rust, existing async transport, SQLite, Python standard library for offline research and operator checks, the existing terminal and HTTP status surfaces.

**Spec**

[Paper decisions design](../specs/2026-12-31-paper-decisions-design.md)

## Delivery status

**Keep the existing paper authority.** The independent clock can measure additional decisions. It cannot submit orders. No strategy has demonstrated consistent weekly gains after costs.

| Question | Where to look | Remaining limit |
|---|---|---|
| Did an interval arrive, and did the strategy use it? | [Journal and entry checks](../../observability-and-tax.md#decision-journal), including the first missing close and longest gap | Earlier ledgers lack decision evidence. A missing close alone cannot distinguish a quiet market from an outage. |
| Did we measure the intended build? | [Trial identity and shutdown checks](../../paper-soak-runbook.md#read-the-trial-after-shutdown) | The tests cover failed transactions and restarts. A forced termination at each write boundary remains untested. A disposable validation covers one session. A sustained study across restarts still needs a frozen run manifest and a single declared observation window. |
| Does a different publication clock help? | [Same-input comparison](../../kraken-clocks.md) and [paired tests](../../../engine/tests/paired_clocks.rs) | The comparison stops at strategy and cost checks. The trade-triggered path omits periodic history repair and separate ticker input. It cannot reproduce an entire daemon or in-flight orders. |
| Can the paper broker account for a round trip? | [Runtime tests](../../../engine/tests/runtime_tests.rs) and [execution integrity tests](../../../engine/tests/paper_integrity.rs) | Simulated success under controlled conditions does not establish execution quality on public data. |
| Did the control portfolio gain in a complete week? | [Calendar score](../../paper-reports.md), with continuous drawdown and held-price checks at UTC boundaries | Earlier marks can be unchecked. Execution coverage remains unverified and liquidation returns are unavailable. |
| Which strategy merits further risk? | [Research and failed consistency screen](../../market-study.md#daily-breakout-comparison) | The public-history comparison remains exploratory. A favourable total return can depend on a few weeks. |

Check marks below reflect coverage across related fixtures and reports. Unchecked items require stronger evidence before changing the trading path. Private capture files and account results stay outside the repository.

## Increments

Tasks 1–4 can proceed independently against the same source revision. Reconcile additions to the command line and shared modules at integration. Each change starts with a failing test against its own parent and ends with the same test passing, neighboring tests, independent review and a local trunk commit. Keep raw market inputs and databases outside version control.

### 1. Expose the decision path

**Files**

Extend `db/schema.sql`, `engine/src/ledger.rs`, `engine/src/runtime.rs`, `engine/src/runtime/trading.rs`, `engine/src/observability.rs` and `engine/src/main.rs`. Keep the new records and report in focused ledger and report modules. Add `engine/tests/decision_evidence.rs`. Update `docs/observability-and-tax.md`.

- [x] Write a fixture with two symbols, repeated receipt, a missing slot, a stale close, a history reset, a cost refusal and a valid paper entry followed by an exit. Ask for a bounded report including the unavailable edges. Run `cargo test --manifest-path engine/Cargo.toml --test decision_evidence`. The old schema cannot distinguish these outcomes.
- [ ] Implement additive run, session, slot and outcome evidence with stable keys. Reconcile against signals, rejections, orders, fills and marks without relying on ambiguous historical codes. Preserve the actual input times and the first cause. A retry cannot duplicate a submission.
- [x] Record the runtime paths that currently early-return. Expose each interval's latest close, age, history and readiness separately from the chart and quote health. Add a read-only view for old ledgers that explicitly marks unavailable evidence.
- [ ] Test a crash between decision and disposition, restart, corrupt history, an engaged switch, missing quotes and observation failure. Prove that protection and exits remain available. Re-run the focused test and runtime tests. The expected count must reconcile to the mutually exclusive outcomes plus missing slots.

### 2. Compare independent interval publication

**Files**

Extend `engine/src/adapter/kraken.rs`, `engine/src/runtime/hourly.rs` and a new adjacent runtime module. Use `engine/src/session.rs` and `engine/src/strategy/mod.rs` for existing history semantics. Test in `engine/tests/kraken_adapter.rs` and module tests.

- [x] Reproduce a delayed next print, an explicit zero-volume row, a skipped row, a first partial interval, and a complete independent hour over a five-minute gap. The old path must fail the independent publication assertion. Run `cargo test --manifest-path engine/Cargo.toml --lib runtime`.
- [x] Implement a shadow comparison using only committed rows from public Kraken data, bounded asynchronous fetches and a deterministic clock. Verify interval alignment, last row exclusion, exact requested boundary, volume and count, receipt, age at processing and contiguous recovery.
- [ ] Give duplicate WS, REST, boot and repair observations one disposition. Exercise gap, conflict, out-of-order, reboot, missing predecessor, timeout, UTC rollover and reconnect. No entry from empty, stale, partial or recovered input. Never refresh a quote with a candle. The control path and its order trace must remain byte-for-byte or semantically identical on deterministic fixtures.
- [x] Run `cargo test --manifest-path engine/Cargo.toml --test kraken_adapter` and the runtime suite. Compare readiness on the same public tape. Keep the shadow path unable to submit orders. A later change of authority needs separate evidence in task 6.

### 3. Make weekly evaluation explicit

**Files**

Extend `engine/src/report.rs`, `engine/src/report/weekly.rs` or an adjacent score module, `engine/src/main.rs`, `engine/tests/report_integrity.rs` and `docs/paper-reports.md`.

- [x] Write tests for a missing first and last week, a Sunday–Monday balance jump, a carried loss over a weekly boundary, stale data, a zero-return week with no trades, and unequal account balances. Run `cargo test --manifest-path engine/Cargo.toml --test report_integrity`. The observed-row calendar cannot represent every scheduled week.
- [x] Add an explicit UTC week window and a separate backward-compatible score. Report partial and missing coverage, capital-weighted portfolio change, positive/flat/negative counts, downside, worst weeks and uninterrupted drawdown. Keep zero denominators unavailable. Distinguish accounting, execution evidence and liquidation estimates. Unavailable execution or mark coverage cannot support a profitability verdict.
- [x] Verify an account with successive closes of 100, 95 and 90 shows a continuous 10% decline, that two shadows cannot double the control portfolio and that a missing week is never counted as flat. Preserve the old weekly report's output and the original frozen window.

### 4. Reproduce the research comparisons

**Files**

Use `research/history/manifest.json`, existing history utilities and a focused offline module and tests under `research/`. Document the input scope, charge assumptions, timing and failed hypotheses in `docs/market-study.md` or a linked study. Wire the tests into `.github/workflows/ci.yml`.

- [x] Write offline tests for prior-only lookbacks, next-observation execution, missing data, flat returns, account drift, trading costs, terminal marks, carry across Monday and sensitivity to a future-data mutation. A deliberately same-close implementation must fail.
- [x] Reproduce cash, initially equal-weight passive and a frozen slow breakout with fixed assumptions. Preserve all trial results including failures, unscorable gaps and flat weeks. Verify digests and reject unknown or incomplete inputs. Never treat candles as executable orders or use the research path to call a broker.
- [x] Run the module tests and a pinned local historical comparison with no private data. Repeat on a stressed charge and delayed mark. Record why a result advances or stops. Avoid parameter searches after reviewing outcomes.

### 5. Keep measurement running independently

**Files**

Use `ops/paper_validation.py`, `research/context/test_paper_validation.py`, `tui/src/health.rs`, `tui/src/render.rs` and `docs/paper-soak-runbook.md`. Coordinate any new telemetry with task 1.

- [x] Write a fixture where the feed is healthy but hourly data are old, and a second where review or model observation fails. The initial status must expose the difference between a process heartbeat and a usable strategy.
- [x] Surface explicit run identity, missing observations and outcomes without blocking source capture. Preserve the operator's authority. A disabled service is offline even if a different process is healthy. Add a read-only troubleshooting sequence for time gaps and restart verification.
- [x] Run `python3 -m unittest discover -s research/context` and `cargo test --manifest-path tui/Cargo.toml --all-targets`. Missing runs must remain missing. Do not enable launchd, install services, alter a live ledger or reset a trial.

### 6. Demonstrate economic and execution parity before any promotion

**Files**

Use `engine/src/runtime/hourly/replay/`, `engine/src/paper_broker.rs`, `engine/tests/paper_broker_tests.rs`, `engine/tests/paper_integrity.rs`, `docs/paper-soak-runbook.md` and the linked design.

- [x] Test a sequence gap, a marketable order with partial depth, a limit touched without eligible volume, an expired order after restart and an adverse stop. The paper comparator must not derive a fill from OHLC alone.
- [ ] Compare the frozen and proposed publication paths on identical, receipt-stamped public data. Explain the earliest differing decision and prove no change to protection or order deadlines. Label missing book or time provenance unscorable. Perform any synthetic round trip in disposable fixtures only.
- [ ] Run both paper integration suites and the independent research comparisons. Report raw coverage, cost refusals, executable results, stressed costs, scheduled weekly outcomes and missing inputs separately.
- [x] If independent evidence fails, keep the current authority and reject promotion. A separate sustained paper trial requires its own operator-approved dates, account and provenance. No part of this plan authorizes live routing.

## Common integration check

Run both crate suites, the project schema tests, research suites and secret scans before integration. Use the repository's pinned toolchain and CI dependencies. Check `git diff --check`, review the actual staged paths and keep the research-only files separate. Integrate one verified increment at a time with the latest trunk. Do not open a pull request.

```sh
for crate in engine tui
do
  cargo fmt --manifest-path "$crate/Cargo.toml" --check || exit 1
  cargo clippy --manifest-path "$crate/Cargo.toml" --all-targets -- -D warnings || exit 1
  cargo test --manifest-path "$crate/Cargo.toml" --all-targets || exit 1
done
python3 tests/check_schemas.py
python3 -m unittest discover -s research/context
python3 -m unittest discover -s research/history
python3 -m unittest discover -s research -p 'test_*.py'
gitleaks detect --source . --config .gitleaks.toml --redact
gitleaks detect --no-git --source . --config .gitleaks.toml --redact
```

**Completion evidence**

A single report must distinguish an absent daemon, an unusable feed, a deliberate abstention, a refusal and an unfilled order. A clean technical run advances operational readiness only. It cannot replace fresh weekly observations or establish future profit.
