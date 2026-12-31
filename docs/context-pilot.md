# Local context experiment

The production decision is to keep the controls operator-managed. The classifier imitates a rule on counts. Running the rule directly is cheaper and exact. A model earns a role only after a prospective comparison shows better results after costs and an acceptable downside. No such evidence exists yet.

## How the harness works

1. The engine reads recent closed bars, deduplicated headlines, a sentiment reading and scheduled events. The reviewed [calendar](../config/macro-calendar.yaml) covers the Fed, Bank of England and US CPI and employment announcements. Its dates describe release windows. It has no announcement outcomes, surprises or forecasts. Outside its coverage the macro layer has no new evidence.
2. [Neap](https://github.com/saman-mb/neap) packs the [catalog](../config/context.neap.toml) with seven aggregate fields. No headline text, keys, balances, tickers, sizing instructions or risk configuration go to the model. Rust checks exact JSON, one permitted action, no repairs and no extra fields.
3. An optional worker probes up to four resident loopback providers, checks model identity and three known responses, then chooses the calibrated provider with the lowest worst probe latency. A one-job queue and a deadline keep inference off the event loop. A synthetic probe can catch a constant answer. It cannot measure market forecasting skill.
4. Disagreement with the current aggregate inputs, expiry, failure or missing calibration pauses the classifier experiment. Even a syntactically correct constructive label needs corroboration. Disruption, a known release window, absent or weak sentiment, and mixed trend or headline evidence block it. Only a valid neutral response inherits the preceding layer. A defensive label requests a pause. Changing strategy never transfers an existing position to a new exit policy.
5. The daemon stores observations, expiry, labels, effective sources and recommendations in SQLite. The dashboard displays the current model, status, latency and the selected decision's inputs. The source describes the requested strategy. Actual ownership can lag while inventory remains. The separate optional meta-filter can veto or scale an accepted idea in its own pair.

## Measured on Apple Silicon

[Cutter-LM](https://github.com/saman-mb/cutter-lm) at commit `dc1345f3340ffeb20a3691b4f7d6c3f3ce8428f3` trained a rank 16 LoRA on the cached Qwen3-0.6B snapshot `c1899de289a04d12100db370d81485cdf75e47ca`. The final run used 1,400 updates. The leakage filter removed two examples, leaving 5,098 training and 900 validation examples. The resulting adapter SHA-256 was `30b2130d046c1427bf22fb98839415b0466aad2bcc4ba7f687fb4c224ec084ef`. Weights and generated data stay outside Git.

| Test | Correct | p95 inference |
| --- | ---: | ---: |
| Untuned model, same 24-token budget, final split | 0/300 | 48 ms |
| Final adapter, 100 fresh examples per action | 300/300 | 70 ms |
| Final adapter, additional balanced near-ties and boundary inputs | 300/300 | 124 ms |
| Previously inspected stress grid | 420/420 | 72 ms |

The baseline returned invalid output at this token budget. An early small run always answered neutral. A subsequent run got 60/60 on its own simple split but 389/420 on the stress grid, including one defensive case classified constructive. The grid informed the expanded training distribution and contains only four constructive examples. Its per-class sample gate still fails. The two balanced sets are disjoint from final training and from each other. All examples are synthetic. The labels contain no returns or trading outcomes.

## Reproduce offline after preparing the cache

Use a fresh checkout of Cutter-LM at the revision above with its locked Python environment installed and the model snapshot cached. Run the following from the Ballast root, setting `CUTTER` to the absolute path of that checkout. The filter expects an isolated project directory. An offline run must fail if dependencies or model files are missing.

```sh
export HF_HUB_OFFLINE=1
ROOT="$PWD"
python3 research/context/pilot.py --prepare "$CUTTER"
cd "$CUTTER"
uv run --offline cutter-lm filter --project ballast_context
uv run --offline cutter-lm train --project ballast_context --model pilot
ADAPTER="$(ls -dt "$CUTTER"/artifacts/ballast_context/runs/*/adapters | head -1)"
cd "$ROOT"
PY="$CUTTER/.venv/bin/python"
"$PY" research/context/pilot.py --baseline
"$PY" research/context/pilot.py --adapter "$ADAPTER"
"$PY" research/context/pilot.py --adapter "$ADAPTER" --blind
"$PY" research/context/pilot.py --adapter "$ADAPTER" --challenge
"$PY" research/context/serve.py --adapter "$ADAPTER"
```

For a standalone probe, copy `config/agent.example.yaml` to a scratch location. Replace the provider list with the block below. Leave `mode: off` and `local_context: false` for the explicit benchmark. Run `ballast-engine benchmark-context --config PATH`. The loopback runner accepts only the canonical structured prompt. It does not offer general chat.

```yaml
local_providers:
  - kind: openai
    base_url: "http://127.0.0.1:18751/v1"
    model: "ballast-context-pilot"
```

Classification and replay can run disconnected. Fresh exchange quotes, RSS and sentiment readings require network access. The isolated paper trial below starts its own classifier and uses a new temporary ledger, a separate health port and public Kraken data. It never reads or clears the installed daemon's database.

```sh
cargo build --release --locked --manifest-path engine/Cargo.toml
"$PY" ops/paper_validation.py --adapter "$ADAPTER"
```

The script prints the trial directory first. It records health samples, model state, binary and adapter hashes and a weekly report after graceful shutdown. For the local model to enter weekly comparisons, each full UTC day must contain at least 1,200 evaluations and usable model responses on at least 80% of evaluations. These are coverage requirements chosen for the once-per-minute sampler. They measure availability only. A short run with `--seconds 130` exercises startup and shutdown and can never pass the 24-hour duration gate. Check the final result and process log before interpreting any result. A quiet session with zero fills says nothing about fill quality or profitability. No run changes live eligibility.
