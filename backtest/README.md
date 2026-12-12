# Paper replay harness

This directory will hold a replay runner that feeds recorded signals through the engine's validation and risk checks. There is no runner yet, and the harness must stay on the paper path.

Planned inputs:

- JSONL files of `schemas/signal.schema.json` documents under `backtest/fixtures/`
- A fixed risk config and allowlist for the run
- An in-memory audit log of accepts, rejections, and kill-switch state

The runner will call `validate_signal` and `assess`. It will not call a broker and it will not read Keychain items.

Exit criteria for the first runner:

- A fixture with an allowlisted paper signal and a clear kill switch is accepted by validation.
- The same signal is rejected while the kill switch is engaged.
- A notional above `RiskLimits::scaffold_defaults` is rejected.
- The process exits without opening a socket.
