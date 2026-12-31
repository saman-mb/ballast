# Paper context experiments

The built-in analyst can recommend changes to paper shadows. The local classifier is disconnected from daemon startup. Historical model observations remain available for reporting.

## Operator controls

Shadow steering requires an explicit `set-autonomy --enabled true` for the selected paper database. Use `set-autonomy --enabled false` to return to advisory mode. The versioned sidecar next to the database ends in `.autonomy.json`. Missing, legacy, unreadable and malformed state all disable steering. Toggling the preference preserves the operator hold and cooldowns.

A manual strategy change pauses shadow changes for 30 minutes. Each cohort observes its own 10-minute cooldown between different targets. A blocked change has no authority to extend an old decision. A recommendation is usable only from its decision time until its expiry, at most two minutes. Check the current operator preference again before consuming a cached recommendation.

## Evidence and expiry

* Regime counts use one reading per symbol with a closed five-minute bar less than ten minutes old. Missing, stale and future bars contribute no evidence.
* CoinDesk and Cointelegraph titles are untrusted. The parser caps each response at 512 KiB and each title at 240 bytes. It drops malformed dates, control characters, duplicate titles and publications outside the preceding six hours. Alternative.me sentiment requires a valid publication time within 30 hours. Both expire after 15 minutes without a refresh. Only counts and an optional sentiment index reach the classifier.
* The calendar records known announcement times. It has no rate, jobs or inflation outcomes. A calendar window begins 30 minutes before the scheduled release and ends 30 minutes after it. A decision carries the schedule observation time separately from the planned announcement time. Outside a known window or the reviewed coverage period, the calendar has no active recommendation.

The [reviewed calendar](../config/macro-calendar.yaml) is embedded when building the engine and expires on 1 January 2028 UTC. Review it again when dates change, update the observation time and rebuild. The engine converts local announcement times to UTC with the relevant date's daylight-saving rules.

The [Federal Reserve meeting calendar](https://www.federalreserve.gov/monetarypolicy/fomccalendars.htm) lists tentative meeting dates. Statements normally follow the final day at [2 pm Eastern](https://www.federalreserve.gov/newsevents/pressreleases/monetary20130313a.htm). The [Bank of England calendar](https://www.bankofengland.co.uk/monetary-policy/upcoming-mpc-dates) gives MPC dates and the [policy page](https://www.bankofengland.co.uk/monetary-policy) gives the noon London publication time. The US Bureau of Labor Statistics publishes separate schedules for the [Employment Situation](https://www.bls.gov/schedule/news_release/empsit.htm) and [Consumer Price Index](https://www.bls.gov/schedule/news_release/cpi.htm).

## Offline advice

Remove `local_context` and `local_providers` from existing YAML configurations, including disabled entries. The engine rejects both keys. Use the [offline experiment](context-pilot.md) for classifier evaluation. New advice comparisons use synthetic evidence and cannot change the paper daemon.

The isolated paper validation script records `trial_kind=paper_only` and rejects adapter arguments before starting any processes. Its results cover daemon health and paper activity only. Historical model coverage must be evaluated separately on the matching engine revision.
