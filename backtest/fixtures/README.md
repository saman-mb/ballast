# Replay fixtures

Drop recorded signal JSONL here when the replay runner exists. Keep the files free of API keys and account identifiers. The directory is otherwise empty on purpose.

`sample_market.jsonl` and `golden_kpis.json` are hand-built 16-event H1 replay
fixtures (deterministic golden KPI check). The multi-year walk-forward run
does not use a checked-in data file: `engine/tests/support/synthetic_history.rs`
generates its H4 bars from a seeded LCG, so no vendor market data is stored.
