"""Descriptive indices from pinned public history. No order or fill model."""
import argparse
import csv
from datetime import date, timedelta
from itertools import groupby
import json
import math
from pathlib import Path
from statistics import fmean
from typing import NamedTuple

from history import fetch

DAY = timedelta(days=1)
WEEK = 7 * DAY
WARMUP = date(2021, 1, 1)
START, END = date(2022, 1, 1), date(2026, 10, 1)
DAYS = [START + n * DAY for n in range((END - START).days + 1)]
MONDAYS = [d for d in DAYS if d.weekday() == 0 and d + WEEK <= END]
MEMBERS = ("XBTGBP_60.csv", "ETHGBP_60.csv")
RULES = ("cash", "hold", "breakout")
SCENARIOS = ((90, 1), (135, 1), (180, 1), (90, 2))


class Bar(NamedTuple):
    high: float
    low: float
    close: float


def verified_inputs(directory):
    pins = json.loads((fetch.HERE / "manifest.json").read_text())["sha256"]
    for name in MEMBERS:
        raw = (directory / name).read_bytes()
        fetch.verify(raw, pins[name])
        yield name, raw


def daily(raw):
    """Label each UTC day by its ending midnight. Missing hours stay missing."""
    bars = {}
    previous = -1
    hours = final_hours = 0
    for stamp, op, hi, lo, cl, vol, count in csv.reader(raw.decode("ascii").splitlines()):
        stamp = int(stamp)
        if stamp <= previous or stamp % 3600:
            raise ValueError("Invalid hourly sequence")
        previous = stamp
        day = date(1970, 1, 1) + (stamp // 86400 + 1) * DAY
        if day < WARMUP:
            continue
        o, h, l, c, v = map(float, (op, hi, lo, cl, vol))
        if not (0 < l <= o <= h < math.inf and l <= c <= h and 0 < v < math.inf and int(count) > 0):
            raise ValueError("Invalid occupied hour")
        high, low, _ = bars.get(day, Bar(h, l, c))
        bars[day] = Bar(max(high, h), min(low, l), c)
        hours += 1
        final_hours += stamp % 86400 == 23 * 3600
    if len(bars) != (END - WARMUP).days + 1 or max(bars) != END:
        raise ValueError("Incomplete daily calendar")
    return bars, dict(days=len(bars), missing_hours=24 * len(bars) - hours,
                      days_without_last_hour=len(bars) - final_hours)


def sleeve(bars, rule, cost, lag):
    """One initially funded unit. A decision can affect only a later mark."""
    if rule not in RULES:
        raise ValueError("Unexpected comparison")
    if lag < 1:
        raise ValueError("A later mark is required")
    cash, units, turnover = 1.0, 0.0, 0.0
    entries = exits = occupied = 0
    levels = {}
    for day in DAYS:
        decision = day - lag * DAY
        long = False
        if decision >= START and day < END:
            if rule == "hold":
                long = True
            elif rule == "breakout":
                close = bars[decision].close
                if units:
                    long = close >= min(bars[decision - i * DAY].low for i in range(1, 21))
                else:
                    long = close > max(bars[decision - i * DAY].high for i in range(1, 56))
        mark = bars[day].close
        if long and not units:
            units = cash / (mark * (1 + cost))
            turnover += units * mark
            cash = 0.0
            entries += 1
        elif not long and units:
            turnover += units * mark
            cash = units * mark * (1 - cost)
            units = 0.0
            exits += 1
        levels[day] = cash + units * mark
        occupied += long
    return levels, entries, exits, turnover, occupied


def pct(change):
    return round(100 * change, 8)


def compare(markets, rule, bps, lag):
    cost = bps / 10000
    sleeves = [sleeve(b, rule, cost, lag) for b in markets]
    paths, entries, exits, turnover, occupied = zip(*sleeves)
    # Average levels, not returns. Never reset weights, inventory or peaks on Monday.
    levels = {d: fmean(p[d] for p in paths) for d in DAYS}
    peak, drawdown = 1.0, 0.0
    for level in levels.values():
        peak = max(peak, level)
        drawdown = min(drawdown, level / peak - 1)

    weeks = [levels[d + WEEK] / levels[d] - 1 for d in MONDAYS]
    ordered = sorted(weeks)
    positives = sum(x > 0 for x in weeks)
    four_week_returns = [levels[d + 4 * WEEK] / levels[d] - 1 for d in MONDAYS[:-3]]
    batches = [weeks[i:i + 4] for i in range(0, len(weeks) - 3, 4)]
    runs = groupby(weeks, key=lambda x: x <= 0)
    years = [date(y, 1, 1) for y in range(START.year, END.year + 1)] + [END]
    return dict(
        return_pct=pct(levels[END] - 1), drawdown_pct=pct(drawdown),
        entries=sum(entries), exits=sum(exits), turnover=round(fmean(turnover), 8),
        friction_pct=pct(fmean(turnover) * cost), occupied_pct=pct(fmean(occupied) / (END - START).days),
        positive=positives, flat=weeks.count(0), negative=sum(x < 0 for x in weeks),
        positive_share_pct=pct(positives / len(weeks)), worst_four_weeks_pct=pct(min(four_week_returns)),
        worst_week_pct=pct(ordered[0]), worst_5pct_mean_pct=pct(fmean(ordered[:math.ceil(len(weeks) / 20)])),
        downside_rms_pct=pct(math.sqrt(fmean(min(x, 0) ** 2 for x in weeks))),
        geometric_week_pct=pct(math.prod(1 + x for x in weeks) ** (1 / len(weeks)) - 1),
        without_best_five_pct=pct(math.prod(1 + x for x in ordered[:-5]) - 1),
        longest_nonpositive=max((len(list(g)) for nonpositive, g in runs if nonpositive), default=0),
        all_green=sum(min(group) > 0 for group in batches), batch_count=len(batches),
        last12_pct=pct(math.prod(1 + x for x in weeks[-12:]) - 1),
        by_year_pct={a.year: pct(levels[b] / levels[a] - 1) for a, b in zip(years, years[1:])},
        weekly_pct={d.isoformat(): pct(x) for d, x in zip(MONDAYS, weeks)},
    )


def study(inputs):
    markets, coverage = {}, {}
    for name, raw in inputs:
        if name not in MEMBERS or name in markets:
            raise ValueError("Unexpected member")
        markets[name], coverage[name] = daily(raw)
    if len(markets) != len(MEMBERS):
        raise ValueError("Incomplete market set")
    return dict(
        coverage=coverage,
        calendar=dict(start=START.isoformat(), end=END.isoformat(), full_weeks=len(MONDAYS),
                      leading_days=(MONDAYS[0] - START).days,
                      trailing_days=(END - MONDAYS[-1] - WEEK).days),
        scenarios={f"{bps}bps_lag{lag}": {
            rule: compare(markets.values(), rule, bps, lag)
            for rule in RULES
        } for bps, lag in SCENARIOS},
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, nargs="?", default=fetch.CACHE)
    directory = parser.parse_args().directory
    try:
        print(json.dumps(study(verified_inputs(directory)), indent=2, allow_nan=False))
    except (OSError, KeyError, ValueError, OverflowError, csv.Error):
        raise SystemExit("Unscorable public history")
