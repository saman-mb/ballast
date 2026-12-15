#!/usr/bin/env python3
"""Parse the JSON Schemas and validate the checked-in examples."""

from __future__ import annotations

import json
import sys
from pathlib import Path

from jsonschema import Draft202012Validator, FormatChecker
from jsonschema.exceptions import ValidationError

ROOT = Path(__file__).resolve().parents[1]
SCHEMAS = ROOT / "schemas"
FIXTURES = ROOT / "tests" / "fixtures"
FORMAT_CHECKER = FormatChecker()

SCHEMA_FILES = (
    "signal.schema.json",
    "order.schema.json",
    "risk-config.schema.json",
    "audit-event.schema.json",
    "dataset-export-v1.schema.json",
)

RISK_YAML_LINES = (
    "mode: paper",
    'max_position_notional_gbp: "500.00"',
    'max_gross_exposure_gbp: "1000.00"',
    "max_daily_drawdown_bps: 200",
    "kill_switch_engaged_on_start: true",
)

ALLOWLIST_SYMBOLS = ("BTC/USD", "ETH/USD", "BTC/GBP", "ETH/GBP", "SOL/USD")

CANARY_YAML_LINES = (
    'max_position_notional_gbp: "50.00"',
    'max_gross_exposure_gbp: "100.00"',
    "max_daily_drawdown_bps: 100",
    'drift_max_price_divergence_bps: "15"',
    'drift_max_fee_divergence_bps: "5"',
    "drift_max_latency_divergence_ms: 500",
    "drift_sustained_window: 3",
    "drift_min_pairs_for_go: 5",
)

# Published retail spot entry tiers: the exact YAML block each venue must keep.
FEE_TIER_BLOCKS = (
    'kraken:\n    maker_bps: "40"\n    taker_bps: "80"',
    'coinbase_advanced:\n    maker_bps: "25"\n    taker_bps: "50"',
    'binance:\n    maker_bps: "10"\n    taker_bps: "10"',
    'paper:\n    maker_bps: "40"\n    taker_bps: "80"',
)


def load_json(path: Path) -> object:
    with path.open(encoding="utf-8") as handle:
        return json.load(handle)


def compile_schema(path: Path) -> Draft202012Validator:
    schema = load_json(path)
    if not isinstance(schema, dict):
        raise SystemExit(f"{path} is not a JSON object")
    Draft202012Validator.check_schema(schema)
    return Draft202012Validator(schema, format_checker=FORMAT_CHECKER)


def expect_invalid(validator: Draft202012Validator, instance: object, label: str) -> None:
    try:
        validator.validate(instance)
    except ValidationError:
        return
    raise SystemExit(f"expected {label} to fail schema validation")


def check_risk_yaml_alignment() -> None:
    text = (ROOT / "config" / "risk.example.yaml").read_text(encoding="utf-8")
    for line in RISK_YAML_LINES:
        if line not in text:
            raise SystemExit(f"config/risk.example.yaml is missing {line}")


def check_allowlist_pairs() -> None:
    text = (ROOT / "config" / "allowlist.example.yaml").read_text(encoding="utf-8")
    for symbol in ALLOWLIST_SYMBOLS:
        found = text.count(f"symbol: {symbol}")
        if found != 2:
            raise SystemExit(
                f"config/allowlist.example.yaml should list {symbol} twice, found {found}"
            )


def check_fee_schedule_alignment() -> None:
    """Reject a fee file that drifts back to a cheaper-than-retail book."""
    text = (ROOT / "config" / "fees.example.yaml").read_text(encoding="utf-8")
    for block in FEE_TIER_BLOCKS:
        if block not in text:
            raise SystemExit(f"config/fees.example.yaml is missing the reviewed tier {block!r}")


def check_canary_yaml_alignment() -> None:
    """Pin the reviewed micro-capital canary ceilings and drift thresholds."""
    text = (ROOT / "config" / "canary.example.yaml").read_text(encoding="utf-8")
    for line in CANARY_YAML_LINES:
        if line not in text:
            raise SystemExit(f"config/canary.example.yaml is missing {line}")


def main() -> None:
    present = sorted(path.name for path in SCHEMAS.glob("*.json"))
    if present != sorted(SCHEMA_FILES):
        raise SystemExit(f"unexpected schema files: {present}")

    signal = compile_schema(SCHEMAS / "signal.schema.json")
    order = compile_schema(SCHEMAS / "order.schema.json")
    risk = compile_schema(SCHEMAS / "risk-config.schema.json")
    audit = compile_schema(SCHEMAS / "audit-event.schema.json")
    dataset = compile_schema(SCHEMAS / "dataset-export-v1.schema.json")

    signal.validate(load_json(ROOT / "agent" / "examples" / "signal.example.json"))
    signal.validate(
        {
            **load_json(ROOT / "agent" / "examples" / "signal.example.json"),
            "venue": "binance",
        }
    )
    order.validate(load_json(FIXTURES / "order.json"))
    order.validate({**load_json(FIXTURES / "order.json"), "venue": "binance"})
    risk.validate(load_json(FIXTURES / "risk-config.json"))
    dataset_example = load_json(FIXTURES / "dataset-export-v1.json")
    dataset.validate(dataset_example)
    expect_invalid(
        dataset,
        {**dataset_example, "net_pnl_gbp": 7.475},
        "dataset export with a binary float pnl",
    )
    expect_invalid(
        dataset,
        {
            **dataset_example,
            "indicators": {**dataset_example["indicators"], "adx": 30.5},
        },
        "dataset export with a binary float indicator",
    )

    audit_dir = FIXTURES / "audit"
    audit_files = sorted(audit_dir.glob("*.json"))
    if len(audit_files) != 5:
        raise SystemExit(f"expected 5 audit fixtures, found {len(audit_files)}")
    for path in audit_files:
        audit.validate(load_json(path))

    expect_invalid(signal, {"source": "strategy"}, "signal missing required fields")
    expect_invalid(
        signal,
        {
            **load_json(ROOT / "agent" / "examples" / "signal.example.json"),
            "source": "external_repo",
        },
        "signal with legacy external source",
    )
    expect_invalid(
        signal,
        {
            **load_json(ROOT / "agent" / "examples" / "signal.example.json"),
            "risk_limit_gbp": "1.00",
        },
        "signal with an extra field",
    )

    fill = load_json(audit_dir / "fill.json")
    if not isinstance(fill, dict):
        raise SystemExit("fill fixture is not an object")
    incomplete_fill = dict(fill)
    del incomplete_fill["gbp_value"]
    expect_invalid(audit, incomplete_fill, "fill missing gbp_value")

    check_risk_yaml_alignment()
    check_allowlist_pairs()
    check_fee_schedule_alignment()
    check_canary_yaml_alignment()

    # Validate versioned agent schemas and concrete instances (kept separate from SCHEMA_FILES).
    feat_schema = compile_schema(ROOT / "agent" / "schemas" / "feature-snapshot-v1.schema.json")
    meta_schema = compile_schema(ROOT / "agent" / "schemas" / "meta-filter-v1.schema.json")
    feat_schema.validate(
        {
            "feature_schema_version": 1,
            "symbol": "BTC/GBP",
            "regime": "trend",
            "strategy_id": "strategy_a_trend_breakout",
            "candle_close_utc": "2026-12-12T18:00:00Z",
            "spread_bps": "5",
            "expected_move_bps": 200,
            "round_trip_cost_bps": 50,
            "day_pnl_bps": 0,
            "open_positions": 0,
        }
    )
    meta_schema.validate(
        {
            "feature_schema_version": 1,
            "action": "scale",
            "size_multiplier": "0.5",
            "confidence": "0.8",
            "rationale": "moderate volatility",
        }
    )
    expect_invalid(
        meta_schema,
        {"feature_schema_version": 2, "action": "approve", "size_multiplier": "1", "confidence": "1", "rationale": "x"},
        "meta-filter wrong schema version",
    )

    print("schema sanity: ok")


if __name__ == "__main__":
    try:
        main()
    except ValidationError as exc:
        print(f"schema sanity failed: {exc.message}", file=sys.stderr)
        sys.exit(1)
    except OSError as exc:
        print(f"schema sanity failed: {exc}", file=sys.stderr)
        sys.exit(1)
