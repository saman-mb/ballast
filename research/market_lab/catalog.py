"""Approved research symbols and frozen comparison settings, never trading grants."""
import hashlib
import json
from pathlib import Path
import re

CONFIG = Path(__file__).resolve().parents[2] / "config"
SETTINGS = json.loads((CONFIG / "market-lab.json").read_text())
MARKETS = SETTINGS["markets"]
POLICY = SETTINGS["simulation"]
SCOPES = ("original", "core", "extended", "broad")


def costs(raw):
    # Recognize only the reviewed file. Do not guess a fee on a format change.
    if hashlib.sha256(raw).hexdigest() != SETTINGS["fees_sha256"]:
        raise ValueError("Review the market study against the changed venue schedule")
    block = raw.decode().split("\n  kraken:\n", 1)[1].split("\n  coinbase_advanced:", 1)[0]
    return tuple(int(re.search(rf'^    {k}: "(\d+)"$', block, re.M)[1]) / 10000
                 for k in ("taker_bps", "default_slippage_bps"))


FEE, SLIPPAGE = costs((CONFIG / "fees.example.yaml").read_bytes())


def select(scope, pairs=None):
    tiers = SCOPES[:SCOPES.index(scope) + 1]
    pool = tuple(name for name, market in MARKETS.items() if market["tier"] in tiers)
    if pairs is None:
        return pool
    requested = [p.strip() for p in pairs.split(",")]
    if len(set(requested)) != len(requested) or not set(requested).issubset(pool):
        raise ValueError(f"Choose unique canonical research pairs within {scope}: {', '.join(pool)}")
    return tuple(p for p in pool if p in requested)


def eligible():
    return {name: market["rest"] for name, market in MARKETS.items() if "rest" in market}
