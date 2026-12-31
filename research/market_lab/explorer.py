"""Build a single local file. Price checks, signals and correlations stay in Python."""

import json
import re
from pathlib import Path

from . import catalog, history, screen
from .study import DAY, HOUR, _price

HERE = Path(__file__).resolve().parent


def project(daily, hourly, start, recent, end):
    pairs = list(daily)
    if (
        not set(pairs).issubset(catalog.eligible())
        or daily.keys() != hourly.keys()
        or not all(re.fullmatch(r"[A-Z0-9]+/GBP", k) for k in catalog.MARKETS)
    ):
        raise ValueError("Invalid research pair")
    if len(pairs) > 31:
        raise ValueError("The offline comparison uses one 31-bit market mask")
    frames = []
    for at in range(start, end + 1, DAY):
        rows = [screen.assess(s, daily[s], at, DAY) for s in pairs]
        values = []
        for s, row in zip(pairs, rows, strict=True):
            mark = _price(daily[s], at - DAY, 4)
            fresh = mark is not None and mark == _price(hourly[s], at - HOUR, 4)
            # The viewer can change the pool without guessing missing prices
            # or re-deriving trading signals. See replay.js for column usage.
            cell = [mark, int(fresh)]
            cell.extend(_price(hourly[s], at + HOUR, k) for k in (1, 2, 3, 5))
            cell.append(int(row.exit))
            if row.entry:
                corr = [screen.correlation(row, other) for other in rows]
                reject = sum(
                    1 << j
                    for j, r in enumerate(corr)
                    if r is None or r >= catalog.POLICY["correlation_limit"]
                )
                unknown = sum(1 << j for j, r in enumerate(corr) if r is None)
                cell.extend([reject, row.score, unknown])
            values.append(cell)
        frames.append(values)
    return {
        "pairs": pairs,
        "policy": catalog.POLICY,
        "first": start,
        "recent": recent,
        "frames": frames,
        "market": catalog.MARKETS,
        "fee": catalog.FEE,
        "slip": catalog.SLIPPAGE,
        "groups": {scope: catalog.select(scope) for scope in catalog.SCOPES},
    }


def summary(current):
    sample = {k: current[k] for k in ("start", "hours", "rounds", "full_coverage")}
    sample["issues"] = sum(len(r["issues"]) for r in current["observations"])
    for key in ("hourly", "daily"):
        sample[key] = {
            k: {"fills": v["book"]["trades"], "value": v["latest_value_gbp"]}
            for k, v in current[key].items()
        }
    sample["screens"] = []
    pairs = catalog.eligible()
    fields = ("at", "reason", "spread_bps", "turnover", "volatility", "breakout", "score")
    for obs in current["observations"]:
        for cadence, key in (("hourly", "candidates"), ("daily", "daily_candidates")):
            if key not in obs:
                continue
            bar_phase = "60" if cadence == "hourly" else "1440"
            rows = {}
            for symbol, candidate in obs[key].items():
                if symbol not in pairs:
                    continue
                rows[symbol] = {k: candidate[k] for k in fields}
                rows[symbol]["missing"] = [
                    issue["phase"] for issue in obs["issues"]
                    if issue["symbol"] == symbol
                    and issue["phase"] in (bar_phase, "rank", "fill", "mark")
                ]
            sample["screens"].append(dict(at=obs["at"], cadence=cadence, pairs=rows))
    return sample


def build(folder, start, recent, end):
    members = catalog.eligible()
    daily, hourly = [history.load(folder, members, m) for m in (1440, 60)]
    return project(daily, hourly, start, recent, end)


def write(path, data):
    payload = json.dumps(data, separators=(",", ":"), allow_nan=False).replace("<", r"\u003c")
    page = (HERE / "explorer.html").read_text(encoding="utf-8")
    for marker, asset in [("__LOGIC__", "replay.js"), ("__UI__", "explorer.js")]:
        page = page.replace(marker, (HERE / asset).read_text(encoding="utf-8"))
    with path.open("x", encoding="utf-8") as f:
        f.write(page.replace("__BUNDLE__", payload))
