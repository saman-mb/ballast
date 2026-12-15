# SDD Ledger — Ballast Phase 1 Delivery

Plan source: GitHub issues #33–#38 (phase-1 backlog from PR #23).
Branch: `phase-1/delivery` from `main` @ `0ac70e2`.
Goal: implement all six phase-1 issues in dependency order, CI green, one PR into main, merge (captain authorized "deliver to trunk").

## Ruling: sequencing (shared-file coupling)
1. #37 per-symbol state restructure (foundation: later issues persist/act on this state)
2. #36 risk/stop semantics (kill-switch exit exemption, intra-bar stops)
3. #33 hardening (persist per-symbol strategy state, on_cancel wiring, Disconnected status, process-wide caps, PID lease)
4. #34 operational realism (latency, venue filters, FX, book resync, /health, webhook, UTC rollover)
5. #38 fees/cost-gate/slippage/multi-year OOS backtest
6. #35 QA coverage across all of the above (strictly last)

CI gates (must be green before each commit): `cargo fmt --manifest-path engine/Cargo.toml --check`, `cargo clippy --manifest-path engine/Cargo.toml --all-targets -- -D warnings`, `cargo test --manifest-path engine/Cargo.toml --all-targets`.
Final PR additionally: cargo-deny, `tests/check_schemas.py`, gitleaks.

Constraints: risk ceilings/allowlist/kill-switch defaults unchanged unless failing test first + docs/risk-and-security.md update. Paper only. No broker clients in agent/.

## Progress
- [x] Task 1: #37 RegimeRouter live inputs + per-symbol state isolation — DONE @ 0931e48, verified green (concerns: broker FX cash deferred to #34 as issue cross-refs dictate)
- [x] Task 2: #36 risk-engine and stop-execution fixes — DONE @ 9ec7c8d, verified green (89/89, clippy clean)
- [x] Task 3: #33 unattended execution and risk hardening — DONE @ 439e287, verified green (99/99, clippy clean, lease + combined caps tested)
- [x] Task 4: #34 paper-soak and pre-live operational hardening — DONE @ b61b1ef, verified green (113/113, clippy clean)
- [ ] Task 5: #38 venue fee tiers, cost gate, fill realism, multi-year OOS backtest — DISPATCHED (deepseek)
- [ ] Task 4: #34 24/7 paper-soak and pre-live operational hardening
- [ ] Task 5: #38 venue fee tiers, cost gate, fill realism, multi-year OOS backtest
- [ ] Task 6: #35 phase-1 QA and test-coverage follow-ups
- [ ] Final review + PR + merge (phase 1)

## Phase 2 (after phase 1 merges): #24–32
Captain directives (2026-12-15): continue to phase 2 after phase 1; I orchestrate, children implement on **opencode-go/deepseek-v4.1-flash** (token savings); my diff+CI review is the acceptance gate.
Sequencing: #26 exporter → #28 A/B shadow; #27 meta-filter client; #24 TUI shell → #25 TUI dashboard; live chain last: #29 credential boundary → #30 Kraken adapter → #31 Coinbase adapter → #32 canary + drift monitor.
Hard rule on the live chain: paper-only gates stay enforced — `enforce_scaffold_mode` must still reject live mode; no broker credentials in repo/agent layer; keychain-only storage per AGENTS.md.
