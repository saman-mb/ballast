# Kraken GBP historical opportunity study

**The held-out evidence does not support promoting any of the four strategies.** From October 2025 through September 2026, 240 of 9,216 entry signals cleared the configured cost gate. Only 42 of those 240 ended above the assumed round-trip cost. Restricting each pair and strategy to non-overlapping windows left 22 positive outcomes out of 100. These are forward price changes measured from signal closes. No orders or fills were simulated.

Hourly trend breakout produced 238 of the 240 qualifying signals. After removing overlaps, its average 24-hour price change less assumed costs was −197.26 basis points for BTC/GBP and −212.21 for ETH/GBP. Each of the two other qualifying signals came from a different strategy, so neither provides repeatable evidence. Squeeze had no qualifying signals. Keep any follow-up experiments in paper shadows.

## Data and splits

[Kraken's historical OHLCVT archive](https://support.kraken.com/articles/360047124832-downloadable-historical-ohlcvt-open-high-low-close-volume-trades-data) records candles for intervals in which trades occurred. The [manifest](../research/history/manifest.json) identifies the September 2026 release, the four selected CSV files and their SHA-256 digests. Kraken labels BTC as XBT in these files. HTTP range requests read the ZIP directory and the selected members from the five published parts. ZIP CRC checks and pinned member digests protect repeatability. We did not download or verify the full multipart archive.

The fixed yearly splits start on 1 October at midnight UTC and end just before the next split. The final split ends on 1 October 2026. No strategy parameters were fitted or selected on these data. The train and validation labels mark earlier comparison periods. The overlap analysis was added after inspecting the initial held-out results, so it is an exploratory sensitivity check.

| Period | Observed bars | Missing intervals | Signals | Complete outcomes | Base gate passes | Stress gate passes |
|---|---:|---:|---:|---:|---:|---:|
| Train 2023–24 | 209,557 | 18,827 | 6,899 | 6,023 | 335 | 159 |
| Validation 2024–25 | 217,496 | 10,264 | 8,632 | 7,824 | 313 | 198 |
| Held out 2025–26 | 219,900 | 7,860 | 9,216 | 8,526 | 240 | 119 |

The 646,953 bars count both resolutions separately. Of 36,951 missing intervals, 9,630 are BTC five-minute bars, 27,278 are ETH five-minute bars, 20 are BTC hourly bars and 23 are ETH hourly bars. No empty bars were created. A gap restarts indicators, the regime router and strategy state. This especially reduces five-minute coverage during quieter periods. The study drops a forward outcome if any required bar is missing or falls outside the split. One validation signal passed the base gate without a complete outcome.

## Held-out results

The [engine fee configuration](../config/fees.example.yaml) and its round-trip cost calculation give a base assumption of **180 bps** including both taker fees, base slippage and adverse selection. Stress raises this total by half to **270 bps**. Both scenarios rerun the engine cost gate with the signal's expected move. These assumptions apply uniformly across the historical period. They do not estimate the fee tier or actual trading costs of a particular account.

Means are in basis points after the specified cost. The all-signals mean includes every measurable outcome, even when the gate rejected the signal. The pass means include only qualifying signals with a measurable outcome. A dash means there was no qualifying observation.

| Pair | Strategy | Signals | Complete | All, base mean | Base passes | Base pass mean | Stress passes | Stress pass mean |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| BTC/GBP | EMA momentum | 701 | 656 | −177.22 | 0 | — | 0 | — |
| BTC/GBP | Range reversion | 500 | 479 | −181.58 | 0 | — | 0 | — |
| BTC/GBP | Volatility squeeze | 4,031 | 3,834 | −180.54 | 0 | — | 0 | — |
| BTC/GBP | Trend breakout | 212 | 212 | −192.03 | 99 | −186.82 | 38 | −198.87 |
| ETH/GBP | EMA momentum | 538 | 461 | −179.09 | 1 | −381.44 | 0 | — |
| ETH/GBP | Range reversion | 363 | 318 | −180.87 | 1 | 499.77 | 0 | — |
| ETH/GBP | Volatility squeeze | 2,668 | 2,364 | −180.78 | 0 | — | 0 | — |
| ETH/GBP | Trend breakout | 203 | 202 | −212.93 | 139 | −239.98 | 81 | −321.00 |

A later high exceeded the cost threshold for 106 of 240 base cases, yet only 42 ended above it. Under stress those counts fell to 41 and 16 out of 119. A high is an upper-bound diagnostic. Candle data cannot establish that an order could have executed at that price.

### Overlap and complete UTC weeks

For each pair, strategy and cost scenario, the first qualifying signal reserves its entire horizon before we look at its outcome. Signals inside that interval are skipped even when a future gap prevents measuring the first one. The following comparison focuses on the only strategy with multiple qualifying observations.

| Hourly trend breakout | Cost | Non-overlapping outcomes | Positive | Mean bps | Median bps | Positive weeks / measured weeks |
|---|---|---:|---:|---:|---:|---:|
| BTC/GBP | Base | 40 | 6 | −197.26 | −217.71 | 5 / 30 |
| ETH/GBP | Base | 58 | 15 | −212.21 | −243.72 | 6 / 32 |
| BTC/GBP | Stress | 14 | 3 | −194.14 | −205.77 | 2 / 11 |
| ETH/GBP | Stress | 35 | 5 | −286.18 | −333.55 | 3 / 22 |

The held-out period contains 51 complete Monday-to-Monday UTC weeks. Weekly summaries include a signal only when its entire forward horizon fits inside one such week. An omitted week has no qualifying measurable observation. A positive week has positive mean price change after costs among its retained signals. The counts are descriptive and do not establish independence across markets or time.

## Method and limitations

The [study runner](../engine/examples/market_study.rs) uses the built-in strategy factory and a separate regime router for each pair, interval and uninterrupted period. The router receives the engine's ADX and ATR calculations. Until both are available the regime is stale. There is no order book in these files, so the spread input is zero and the experiment cannot detect illiquidity from spreads.

Each call to the strategy receives closed bars only, a flat position and a fixed sizing input. Each emitted entry is recorded and immediately rejected to clear pending state. After every strategy finishes its chronological pass, the runner measures change from the signal close to the close 12 five-minute bars later for EMA, range and squeeze, or 24 hourly bars later for trend breakout. It subtracts each assumed round-trip cost from that percentage change expressed in basis points. The later high excludes the signal bar.

The cost gate is the only acceptance check measured. This experiment does not run the full execution, position or risk lifecycle. Candle prices cannot reconstruct maker queue position, spread, depth, partial fills, execution timing, stops or exits. Price changes do not represent portfolio returns. No historical headlines or future model classifications were attached to the bars. Reusing these splits for tuning would require a new untouched evaluation window.

## Reproduce

Run from the repository root with Python 3.12, curl and the repository Rust toolchain. The importer writes the four CSVs into the ignored `engine/target/market-history/` directory. The Rust runner checks their SHA-256 digests again. The [checked-in measurements](../research/history/results.json) include the fee configuration digest, missing intervals, gate counts, medians, positive outcomes and weekly summaries indexed by UTC Monday.

```sh
python3.12 research/history/test_fetch.py
python3.12 research/history/fetch.py
cargo test --manifest-path engine/Cargo.toml --locked --example market_study
cargo run --manifest-path engine/Cargo.toml --release --locked --example market_study > engine/target/repeated-study.json
cmp research/history/results.json engine/target/repeated-study.json
```

If Kraken replaces the archive, verify its release and review new member hashes and part sizes before updating the pins. A change to strategies, costs or source data can change the output. Preserve the prior results for comparison.
