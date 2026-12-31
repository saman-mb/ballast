# Ballast paper redesign

**Proposed design · 31 December 2026**

[Implementation plan](../plans/2026-12-31-paper-decisions.md) · [Existing strategies](../../strategies.md) · [Market study](../../market-study.md) · [Risk and security](../../risk-and-security.md)

Ballast should explain what it saw, why it acted or stayed in cash, and whether its decisions improved weekly returns after costs. A profitable week is the goal. A losing day, an unprofitable week and a genuinely quiet market must all remain possible. A broken input must be visible before it ruins another week of measurement.

## Decision

Keep the deterministic Rust engine, reviewed risk configuration, local paper broker and SQLite ledger. First record what happens at each scheduled close. In parallel, compare alternative signals on frozen public inputs. Only after measuring the difference should a separate paper experiment use independent five-minute and hourly histories.

Tuning indicators against broken histories would hide the effect of data loss. Replacing the entire stack would also change the broker, costs and measurement at the same time. A paired comparison lets Ballast answer two questions independently.

1. With the same strategy, do trustworthy closes reach the decision on time?
2. With the same trustworthy input and execution assumptions, does another rule improve the distribution of weekly results?

No proposal here activates a daemon, restarts a frozen trial, changes a risk rule, expands the market set or permits a live order. A default-off shadow reader can compare decisions without submitting anything. A second paper control requires a separate operator decision and an independent ledger.

## Why the old loop can be quiet

| Current behavior | Consequence | Required evidence |
|---|---|---|
| [Kraken WebSocket OHLC](https://docs.kraken.com/exchange/api-reference/spot-websocket-v2/ohlc) is trade-driven. The [adapter](../../../engine/src/adapter/kraken.rs) can finalize a candle on an update for a later bucket. | Publication can be late even while top-of-book quotes are fresh. The [runtime](../../../engine/src/runtime.rs) can drop the event before history sees it. | Scheduled end, exchange event time, receipt time, decision time and disposition for each bucket. |
| [Session history](../../../engine/src/session.rs) resets on gaps. The [hourly rollup](../../../engine/src/strategy/mod.rs) requires consecutive shorter bars. | Losing a few five-minute intervals can starve two strategies. Chart history can disagree with strategy history. | Separate latest close, consecutive depth, indicator readiness, regime and gap reason per interval. |
| [Hourly recovery](../../../engine/src/runtime/hourly.rs) can bridge bounded, contiguous gaps from an existing predecessor. | Restored indicator history cannot recover missed decisions. A full buffer can still end hours ago. | Count live evaluations and historical warmup separately. |
| Both [range](../../../engine/src/strategy/range_mean_reversion.rs) and [breakout](../../../engine/src/strategy/trend_breakout.rs) rules use price distances. | A distance to a mean or across a channel is an uncalibrated proxy for a future move. The [cost check](../../../engine/src/risk.rs) can legitimately reject every proposal. | Show the proxy, modeled cost components, gate result and later outcomes, including rejected proposals. |
| Equity, uptime, advisory output and submitted orders are separate records. | A healthy process or many model updates need not imply a single tradable decision. | Reconcile each stage to the next and classify missing coverage independently. |

The [existing historical study](../../market-study.md) already found weak outcomes after costs. More opportunities to trade could increase losses. Neither entry count nor fill count is a performance target.

## 1. Account for every opportunity

Freeze a run manifest before observation. Include a run ID, source and executable digests, strategy versions, fee and configuration digests, advice mode, declared accounts, UTC boundaries and expected intervals. Store digests and labels only. A restart gets a new session ID under the same run, never a fresh denominator. An incompatible change starts a new run.

A slot is identified by run, venue, instrument, interval and scheduled UTC close. A decision adds the control account and strategy version. Generate expected slots from the manifest even if the daemon was absent. Keep physical market observations separate from account decisions so two accounts do not double the measured uptime. A missing observation remains unknown until independently explained.

| Stage | Terminal outcomes or linked records |
|---|---|
| Coverage | Outside the frozen window, offline, absent at deadline, invalid, verified empty, late, or received in time |
| Readiness | Warming from startup or recovery, insufficient contiguous history, stale book, indicator unavailable, or ready |
| Strategy | Regime excluded, no setup, position management only, or proposed entry |
| Engine | Invalid signal, rejected cost, blocked by a specific safety check, approved, or interrupted before submission |
| Broker | Durable order identity followed by acceptance or rejection, then distinct partial fills, cancellation, expiry, fill and position closure events |

Each expected entry evaluation has exactly one final reason for stopping or a link to its next stage. Store additional observations as details. Do not sum mutually overlapping counts. Preserve the first cause and the decision timestamp. A later correction can append a discrepancy but cannot turn a missed decision into a historical trade. Paper partial fills are events on an order, not independent entries.

Use the existing ledger transaction boundary to link decision, signal, rejection and paper order IDs. Reconstruct an interrupted transition from durable state and reconcile open orders and positions before resuming. A duplicate delivery or crash may never generate another entry. If evidence cannot be persisted, suspend new entries, surface the fault and keep protective handling independent. Never infer a generic kill-switch cause from an ambiguous historical rejection code.

## 2. Separate clocks and keep history honest

Keep quotes, order-book updates, trade prints and protective checks on their existing path. One serialized owner per instrument and interval reconciles startup history, WebSocket candidates, REST responses and gap repair. The initial comparison runs in a separate shadow state. Only one source can finalize a decision for a given slot. Never combine a live rollup, an independent hourly close and a periodic repair as three decisions.

Use a bounded asynchronous fetch for each due interval with independent progress and backoff. The [public REST specification](https://docs.kraken.com/api-reference/market-data/get-ohlc-data) identifies the trailing row as uncommitted. Exclude it. Match venue, symbol, interval, aligned open, exact scheduled end, OHLC consistency, volume and count. Preserve raw source identity and actual receipt. A later trade is not proof that a response was available earlier.

| Evidence at the slot | History | Action |
|---|---|---|
| Committed, occupied, received and processed on time with a fresh synchronized book | Advance exactly once | Evaluate only after warmup, regime, position and all other normal checks |
| Explicitly verified empty interval | Preserve the venue's prior-close row with a zero-volume flag in shadow history | No entry. Never synthesize a trade, quote, mark, liquidity or fill. |
| Fully verified late, startup or recovered bar | Advance only checked, contiguous history, in order | No entry, no replay of a missed opportunity and no change to the original expiry |
| Omitted, partial, malformed, conflicting, future or off-grid row | Keep the gap visible, invalidate dependent readiness and use existing gap protection | No entry. Bounded recovery or a fresh validated bootstrap is required. |

Maintain source time, close, arrival, processing and decision time separately. Check current freshness at use, including after any queue delay. Preserve exchange and receipt order using a sequence number for ties. Record clock uncertainty. Use monotonic time for elapsed work within a process and UTC for audit and restart.

A first partial bar cannot advance readiness. Wait for a complete, committed replacement and treat it as history only. History-only inputs may update indicators. In the explicit shadow variant, a verified empty advances the price window but supplies no evidence of spread or liquidity. Measure its effect against the occupied-only policy. Never default an absent quote to a zero spread. Keep the router unready until its required real inputs exist. An independent hour remains evaluable despite a shorter gap only when its own evidence is complete. Gaps still trigger required cancellations and protection. Startup and recovery must not reset position ownership, extend a holding deadline or deactivate stops.

## 3. Preserve the evidence needed for a costed comparison

Capture bounded local segments of public book snapshots, ordered changes, integrity outcomes, trades, candle receipts, reconnects, clock corrections and the data known at each decision. Keep model provenance and expiry separately. Store no credentials. Use checksummed segments, a retention budget and explicit missing ranges. If capture falls behind, report the affected range as unusable. The reviewer and report writer read these segments without blocking market observation.

Replay the same event stream twice, first through the frozen control and then changing only the publication path. A second comparison changes only the strategy. Assert common inputs and record the earliest divergence. Reproduce normal validation, position checks, cost gate, sizing, order deadlines and stop behavior. An order becomes eligible only **after** the decision and modeled latency. A candle high, low or touch cannot establish queue priority. If depth, sequence, receipt or fills are unknowable, report the result as an execution sensitivity or unscorable.

Separate expected costs from paid fees. Record actual simulated fee amounts and execution prices, maker or taker role, slippage versus the decision reference, missed fills, inventory and liquidation value. Reconcile once to balance changes. Stress delayed arrival, lower maker participation, thinner depth, adverse selection, higher costs and restart. A candidate that survives only an optimistic fill convention fails.

## 4. Run a small research programme

Use the [referenced collection at a fixed revision](https://github.com/Carm1ne6/quant-strategies/tree/0338f66b88e6244a773ae98d2e17332cb0e8c92e) as methods to test. Its executable code, credentials, example costs and sizing rules do not enter the engine.

| Method | Ballast use |
|---|---|
| Tick store, streaming and execution studies | Reproducible, time-ordered inputs, arrival-time simulation and measured fill uncertainty |
| Gate, risk report and research review | Falsifiable hypothesis, paired controls, independent challenge and a ledger of failed trials |
| Slow trend, time-series momentum and breakout | Long-or-cash comparison, prior closed bars only, turnover and regime attribution. Published [momentum research](https://www.aqr.com/Insights/Research/Journal-Article/Time-Series-Momentum) is a source of hypotheses for a different market. |
| Relative strength, event and book research | Test selection versus identical exposure dates. Defer event studies without as-published inputs and order-book ideas without synchronized depth. |
| Pairs, large cross-sectional ranks, leverage and unconstrained sizing | Exclude methods whose hedge, universe or risk assumptions conflict with this experiment. Do not import their permissions. |

First freeze the current rules. For each raw proposal and reason for abstaining, measure forward executable movement at its predefined horizon in a separate offline label pass. Include adverse excursion, missed entry, fees, coverage and non-overlapping sample counts. Do not let outcome labels reach online inputs. If price distances fail to predict net returns, retire their forecasting interpretation. Do not inflate the estimate to clear the hurdle.

A single low-turnover **offline comparator** can show whether a longer horizon helps. Use daily closes above the previous 55 completed highs for entry and below the previous 20 completed lows for exit, long or cash only. Evaluate the following day's first eligible event under a frozen timing convention. Until it has a justified point-in-time forecast, this is a signal study only. Do not bypass the engine to get an order. No parameter search or model steering in this comparison.

Log all attempted families, failures, missing data and stopping decisions. Lock hypotheses, sample boundaries, cost stress and evidence requirements before opening an independent period. Purge overlapping labels across chronological splits. A change after inspection consumes that sample for development. Use the [backtest overfitting literature](https://www.davidhbailey.com/dhbpapers/backtest-prob.pdf) as motivation to retain unsuccessful work.

## 5. Score what the owner actually wants

* Publish every scheduled Monday 00:00 to Monday 00:00 UTC week. Label leading and trailing partial weeks and include them in full-window wealth. Never reset a losing position at the boundary. Report missing, invalid and complete weeks separately. A verified flat week is zero and remains in the denominator. A missing week is unknown and prevents promotion.
* Maintain the existing accounting view plus a conservative liquidation view. Value inventory at an executable bid using available depth and remaining exit costs. Do not charge entry costs or spread twice. A missing or stale executable mark invalidates that estimate. Reconcile opening plus cash flows and net change to closing equity. Isolate any undocumented capital change. Aggregate independent control capital before computing portfolio returns. Exclude shadow duplicates.
* With no flows, weekly return is ending wealth divided by starting wealth minus one. Report positive, flat and negative weeks, positive share of **all scheduled full weeks**, geometric growth, downside RMS against zero, worst week, mean of the worst 5% of weeks, rolling four-week loss, longest nonpositive run, time exposed and continuous peak-to-trough drawdown. Show sample counts and missing ranges. Undefined ratios stay unavailable.
* Compare cash, initially equal-funded passive spot, the unchanged control and a timing-matched passive basket over the same calendar and charge assumptions. Passive exposure is diagnostic. Compare both absolute gain and incremental value. Losing less than a falling market is still a loss.
* Freeze an eligibility decision date and minimum independent observations from a development-only power assessment. Review reliability first, then economics. As a proposed research screen require a majority of all full weeks positive, net growth above zero and the registered comparators, no worse downside or continuous drawdown than the passive risk comparator, and intact safety and stressed-cost checks. Treat cash as the return floor. Do not require zero downside against cash.
* Confirm one frozen candidate on untouched chronological data. Use paired blocks of consecutive weeks across all accounts, sensitivity to block length, and predeclared simultaneous lower bounds for green share and excess log growth. Require the lower bounds to clear the screen, with the selection and repeat-look budget accounted for. Too little data or sensitivity to assumptions is inconclusive. Four green weeks alone cannot establish consistency. Keep the original review criteria and failed weeks unchanged.

## Operator view

The first screen answers whether the service is observing, deciding, holding, blocked or offline. Show last verified receipt, run identity, interval readiness and the oldest unresolved gap above the performance chart. Provide a drill-down from a weekly result to each account, decision, rejection or order and its evidence.

An example of the intended language for an illustrative case follows.

> **Paper · data incomplete**
>
> Quotes are current. Hourly decisions are paused because history has a gap.
> The range strategy evaluated its last close and declined entry on cost.
> This week's return is provisional. The next check is the missing hourly publication.

The observer must remain independent of the advisor. A failed review records a fault, while observation continues. Deduplicate incidents until the cause changes or resolves. A machine shutdown counts as missed coverage. Use a continuously available supervised host for any separately approved uninterrupted trial. Match the service, manifest, executable and ledger before attributing a green status to a run.

**Exit decision**

When the pipeline works but the strategies still fail, document a negative result and leave the paper account in cash. If an independent candidate meets the frozen evidence standard, the next decision is whether to authorize a separate paper trial. No reporting result authorizes live operation.
