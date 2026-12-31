# Choose GBP markets for paper research

**Trading permissions stay unchanged.** Market Lab compares fixed and user-selected research lists with public data. It has no account, order client or route to the daemon. Choosing SOL/GBP here cannot change the desktop launch list, resume a paper account or add a market to an engine profile.

From the repository root, use Python 3.12 and curl. The historical reader checks the archive release, size and digest of each input. Use a private scratch directory. Saved reports include prices, diagnostics and simulated activity. A changed upstream archive fails verification.

```sh
work="$(mktemp -d)"
python3 -m research.market_lab list
python3 -m research.market_lab fetch "$work/history"
python3 -m research.market_lab explore "$work/history" --output "$work/markets.html"
python3 -m research.market_lab backtest "$work/history" --auto --scope broad --output "$work/automatic.json"
python3 -m research.market_lab backtest "$work/history" --pairs BTC/GBP,SOL/GBP,XRP/GBP --output "$work/picks.json"
```

Open `markets.html` locally in a browser. Use a group on the left or open **Choose individual pairs**. The picker recalculates the history as you tick coins. Try adverse execution and compare complete weeks, missing data, downside and fee-adjusted contribution. The HTML file includes all inputs and runs without an internet connection. Market selection here never changes the engine.

Automatic selection compares nested groups through the chosen scope. Manual picks restrict the candidates and include the original control alongside them. Manual selection never bypasses eligibility. Use canonical symbols and choose each once. An empty set, unknown pair, unsupported currency, out-of-scope pair or all-unavailable selection fails. The commands refuse to replace an existing report.

| Scope | Additional candidates |
|---|---|
| original | BTC and ETH |
| core | SOL and XRP |
| extended | ADA, AVAX, LINK, DOT, LTC and DOGE |
| broad | AAVE, ALGO, ATOM, BCH, FIL, GRT, KSM, MINA, PEPE, POPCAT, SAND, SUI, WIF and XLM |

The [research catalog](../config/market-lab.json) was checked against Kraken's [public pairs](https://docs.kraken.com/api/docs/rest-api/get-tradable-asset-pairs/), public instruments and [price archive](https://support.kraken.com/articles/360047124832-downloadable-historical-ohlcvt-open-high-low-close-volume-trades-data) on 31 Dec 2026. AVAX has no direct GBP pair in those inputs. It is explicitly unavailable. XBT and XDG are Kraken archive names for BTC and DOGE. Each group is restricted to actual direct sterling markets. There is no substitution via USD, stablecoins or another venue. Today's list conditions the historical comparison on surviving listings. No result here represents an investable historical universe.

## Public observation and paper replay

A finite foreground collector records up to 24 UTC rounds. It uses the public Kraken HTTPS endpoint and a separate public WebSocket subscription for each snapshot. The optional dependency is needed only to record. Run from a machine with a synchronized clock. The example starts at the next full UTC hour. Leave the process running until the last round has sealed. It does not install a job.

```sh
start="$(python3 -c 'from datetime import datetime,UTC,timedelta; print((datetime.now(UTC)+timedelta(hours=1)).strftime("%Y-%m-%dT%H:00:00Z"))')"
uv run --no-project --python 3.12 --with 'websockets>=15' python -m research.market_lab observe "$work/tape" --start "$start" --hours 3
python3 -m research.market_lab paper "$work/tape" --start "$start" --hours 3 --auto --output "$work/paper.json"
python3 -m research.market_lab paper "$work/tape" --start "$start" --hours 3 --pairs XRP/GBP,SOL/GBP --output "$work/manual.json"
python3 -m research.market_lab explore "$work/history" --tape "$work/tape" --start "$start" --hours 3 --output "$work/combined.html"
```

Open `combined.html` and use **Check entry screens** to inspect a particular observation. The menu uses the observation time. The period end below it identifies the closed bar used for that decision, including the earlier midnight cutoff of a daily check at startup. Choose individual pairs to filter the rows. The table gives the first failed check and flags missing bars or quotes separately. An eligible row still needs portfolio approval and a later fill. The four balances are fixed controls. Use **Replay my selection on these public observations** for a command that runs the selected portfolio on the same recording.

* `--partial` reads only a consecutive prefix of sealed rounds. The start, duration, recorded symbols and raw digests must match. An edited, dropped or extra hour fails verification. A sealed window can contain data errors. Inspect `full_coverage`, per-round `issues`, missing valuations and `unfilled`.
* At each UTC hour the reader requests completed [hourly candles](https://docs.kraken.com/api/docs/rest-api/get-ohlc-data/). It reads daily bars on startup and at UTC midnight. Missing and zero-trade bars never become new prices. Each interval has its own simulated portfolio. The hourly version is a separate short-horizon experiment.
* Ranking, execution and liquidation marks use distinct [depth snapshots](https://docs.kraken.com/api/docs/guides/spot-ws-book-v2/) requested 240, 330 and 420 seconds after the hour. The reader checks venue status, subscription, symbol, sequence of receipts, exchange time, checksum, ordering, age and displayed quantity. A late or future quote is unusable. A price received before the ranking window closed cannot fill a selection. Each book is a sample. No continuous order queue is inferred.
* Simulations buy at the later ask and sell at the bid with slippage and fees. Paper sizes round down to the catalog lot precision, then face minimum quantity and cost checks. A missing or shallow bid leaves the mark unknown. An exit that cannot fill remains pending. The separate `mechanics` records measure a hypothetical immediate purchase and subsequent sale at the next sample, including failed attempts. They cannot affect the strategy balances.
* Each run starts in cash. No short window receives a weekly score. Longer studies need a continuous ledger, bid-side valuation, restart reconciliation and later evidence before any decision to change approvals.

## Ranking and exposure

The entry rule requires a close strictly above the preceding 55 highs. An exit requires a close below the preceding 20 lows. A sale does not depend on the buy screen. The last completed 56 bars must be present for entry. The two horizons use their own bar durations. Median printed turnover is the median of close times base volume over the last 30 bars. Trading activity is a screening proxy. Actual GBP depth can differ.

The rank multiplies three factors. The first is log(1 + median turnover divided by the research ticket). The second is the population standard deviation of the last 30 close returns divided by that deviation plus round-trip friction. The third is the current close divided by the prior high. Ranking favors movement relative to cost. Volatility is not expected profit. A single [reviewed venue fee](../config/fees.example.yaml) applies to all tested pairs. It affects the score and both sides of a transaction. Historical spreads use a declared common proxy. Public observations measure them individually. Actual [venue charges](https://www.kraken.com/features/fee-schedule) depend on the account, product and tier.

The [study settings](../config/market-lab.json) fix sterling capital, ticket size, slots, turnover, maximum spread and correlation threshold. Sort by descending score and then canonical symbol. Reject repeat holdings. Compare Pearson correlations on aligned trailing returns against both holdings and earlier selections. Reject unknown, constant or excessive positive co-movement at entry. If correlations rise later the report records the drift. The experiment never forces a sale for drift. It can still carry common risk. Selling or temporarily unpriced positions keep their allocation until actually sold. A missed execution cannot cause retrospective re-ranking.

## Reading the historical comparison

The pinned archive ends on 1 Oct 2026 at midnight UTC. Both historical windows start independently in cash. Keys in `results` combine the start date and one of the following cases.

| Case | Interpretation |
|---|---|
| 1, 1.5, 2 | Original print proxy and progressively higher friction |
| raw | Offline sensitivity with the entry correlation check removed |
| limited, limited-2 | Post-review participation and adverse price test at normal and doubled costs |

The historical selection uses only completed days at midnight. The base proxy uses the first print in the hour beginning at 01:00 UTC, with synthetic half-spread, slippage and fees. A missing hour cancels an entry and defers an exit. The process never substitutes the next candidate. `share_of_hour` measures simulated units divided by all printed base volume in that hour. Some nominal fills require more than the entire hour. The limited comparison keeps the original ranking fixed before seeing the next hour. It charges its high for purchases and low for sales, rejecting orders exceeding the study's participation assumption. Actual intrahour execution is unknown. Current venue size minima and book data are never projected backward.

`calendar` requires the prior final hourly print for every asset held at a daily mark. Equity includes estimated exit costs. A missing valuation leaves the affected complete Monday-to-Monday UTC weeks unscored and suppresses drawdown and downside estimates. Total change uses the start and end valuations and can still be available. `daily_proxy` admits an earlier last print within the day as a sensitivity. All scheduled weeks remain visible. The higher cost cases stress realized charges without giving the prior ranking advance knowledge of execution costs. Downside RMS is the square root of the mean squared negative part of weekly returns, including flat and positive weeks as zero. The nonannualized weekly Sortino ratio divides arithmetic mean weekly return by this downside using a zero hurdle. It stays unavailable for incomplete weekly series or zero downside. `book.fees_gbp` covers executed sides only. The final valuation includes estimated liquidation charges on open positions.

### Results of the frozen daily comparison

Every row uses the same initial cash and capacity. These hypothetical endpoint returns include partial weeks. The recent slice begins 1 Oct 2025. It overlaps prior research and is a stress check. Unscored weeks in the longer period prevent a complete risk comparison.

| Group | Jan 2022 onward | Unscored of 247 | Recent change | Recent positive / flat / negative | Recent downside RMS | Recent adverse execution |
|---|---:|---:|---:|---:|---:|---:|
| Original | +22.45% | 0 | −1.06% | 7 / 37 / 7 | 0.52% | −1.35% |
| Core | +152.82% | 1 | −0.74% | 7 / 37 / 7 | 0.74% | −1.97% |
| Extended | +76.41% | 2 | −8.98% | 7 / 36 / 8 | 1.19% | −8.75% |
| Broad | +59.15% | 6 | −19.95% | 11 / 25 / 15 | 2.15% | −21.57% |

One SOL position from October 2023 through April 2024 supplied about 79% of core net gain. Its assumed entry used 46% of the hour's volume across only six prints. Three extended fills and four broad fills exceeded an entire hour's printed volume. The adverse model reduced long-window endpoint changes to +17.12%, +93.48%, +26.40% and +12.25%, respectively. A high total dominated by a single position does not establish consistency. The core group's small recent lead disappeared under harder execution. No group passed the weekly objective. Keep all additions in research.
