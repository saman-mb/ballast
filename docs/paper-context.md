# Paper context experiments

The context classifier can recommend changes to paper shadows. It has no primary-slot target, broker client, credentials, sizing authority or live mode. The built-in analyst remains available without a model. Each decision records separate recommendations for regime, news, calendar and local-model cohorts. A neutral or disabled recommendation leaves the cohort without an active override.

## Operator controls

Shadow steering requires an explicit `set-autonomy --enabled true` for the selected paper database. Use `set-autonomy --enabled false` to return to advisory mode. The versioned sidecar next to the database ends in `.autonomy.json`. Missing, legacy, unreadable and malformed state all disable steering. Toggling the preference preserves the operator hold and cooldowns.

A manual strategy change pauses shadow changes for 30 minutes. Each cohort observes its own 10-minute cooldown between different targets. A blocked change has no authority to extend an old decision. A recommendation is usable only from its decision time until its expiry, at most two minutes. Check the current operator preference again before consuming a cached recommendation.

## Evidence and expiry

* Regime counts use one reading per symbol with a closed five-minute bar less than ten minutes old. Missing, stale and future bars contribute no evidence.
* CoinDesk and Cointelegraph titles are untrusted. The parser caps each response at 512 KiB and each title at 240 bytes. It drops malformed dates, control characters, duplicate titles and publications outside the preceding six hours. Alternative.me sentiment requires a valid publication time within 30 hours. Both expire after 15 minutes without a refresh. Only counts and an optional sentiment index reach the classifier.
* The calendar records known announcement times. It has no rate, jobs or inflation outcomes. A calendar window begins 30 minutes before the scheduled release and ends 30 minutes after it. A decision carries the schedule observation time separately from the planned announcement time. Outside a known window or the reviewed coverage period, the calendar has no active recommendation.

The [reviewed calendar](../config/macro-calendar.yaml) is embedded when building the engine and expires on 1 January 2028 UTC. Review it again when dates change, update the observation time and rebuild. The engine converts local announcement times to UTC with the relevant date's daylight-saving rules.

The [Federal Reserve meeting calendar](https://www.federalreserve.gov/monetarypolicy/fomccalendars.htm) lists tentative meeting dates. Statements normally follow the final day at [2 pm Eastern](https://www.federalreserve.gov/newsevents/pressreleases/monetary20130313a.htm). The [Bank of England calendar](https://www.bankofengland.co.uk/monetary-policy/upcoming-mpc-dates) gives MPC dates and the [policy page](https://www.bankofengland.co.uk/monetary-policy) gives the noon London publication time. The US Bureau of Labor Statistics publishes separate schedules for the [Employment Situation](https://www.bls.gov/schedule/news_release/empsit.htm) and [Consumer Price Index](https://www.bls.gov/schedule/news_release/cpi.htm).

## Local classifier

From the repository root, run the explicit diagnostic against the configured loopback providers.

```sh
cargo run --manifest-path engine/Cargo.toml -- benchmark-context --config config/agent.example.yaml
```

This command may contact local providers even when `local_context` is false. It checks residency before each synthetic request. The report separates schema validity from matching the three expected classifications. A model that always gives one valid answer fails the second check. These three cases test the interface and basic differentiation. They provide no evidence of profitability or predictive accuracy.

To opt into background classification, set `local_context: true` in a copy of the agent configuration. Keep `mode: off` for the independent entry meta-filter if only the classifier is wanted. The worker accepts up to four providers with literal loopback HTTP addresses ending in `/v1`. The [example configuration](../config/agent.example.yaml) lists oMLX, llama.cpp router and LM Studio. The generic `openai` kind requires an explicit loaded flag or loaded status in the model listing. A plain inventory of model IDs is insufficient. Set a provider's `model` field when multiple models are resident.

The worker selects the first resident model in configuration order that matches neutral, defensive and constructive synthetic cases. It pins that provider and model for the worker lifetime. When none qualify it waits ten minutes before trying again. It sends no model-management requests, authorization headers or raw articles, and follows no redirects. The provider must prevent automatic model loading if residency changes between discovery and a completion request.

The [Neap catalog](../config/context.neap.toml) packs a single prompt from aggregate features. The reply must be one JSON object with exactly one `action` field. The engine rejects aliases, repairs, extra fields, duplicate fields and surrounding prose. Only matching, unexpired features can reuse a result. The model recommendation retains the original evidence and completion time. The worker has one pending slot, requests at most one context job per minute and has a six-second total deadline per job. Discovery, timeout and parse failures give a neutral result.

Loopback telemetry under `agent_brain.local_model` reports the mode, selected model, latency, timestamps and a bounded error label. Look for `off`, `idle`, `pending`, `local` or `fallback`. The decision history includes input counts, source timestamps and expiry for each cohort.
