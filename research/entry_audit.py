"""Offline audit of one local Ballast SQLite file (pass its path as sole argument).

One read snapshot, including committed WAL data. Counts only recorded strategy
buy/enter signals, across accounts (NULL means unknown). Bounds are receipt
times in UTC. An order is submission evidence at any status, and any recorded
fill counts its order once, even after cancellation. No inference about missing
records, strategy identity, execution quality or profitability. Checks links
ledger-wide and dispositions and plain decimal quantities for entries only.
SQLite may need WAL shared-memory sidecars. Use a trusted local filesystem.
"""

from contextlib import closing
from datetime import datetime
from fractions import Fraction
import json
from pathlib import Path
import re
import sqlite3
import sys


def quantity(value):
    if not re.fullmatch(r"[0-9]+(?:\.[0-9]+)?", value):
        raise ValueError
    amount = Fraction(value)
    if amount <= 0:
        raise ValueError
    return amount


def utc(value):
    match = re.fullmatch(r"([0-9T:-]{19})(\.[0-9]{1,9})?(?:Z|\+00:00)", value)
    if not match:
        raise ValueError
    seconds, fraction = match.groups()
    datetime.strptime(seconds, "%Y-%m-%dT%H:%M:%S")
    return seconds + (fraction or "").rstrip("0").rstrip(".")


def audit(db):
    for child, parent, key in (("risk_rejections", "signals", "signal_id"),
                               ("orders", "signals", "signal_id"),
                               ("fills", "orders", "order_id")):
        if db.execute(f"SELECT 1 FROM {child} c LEFT JOIN {parent} p USING ({key}) "
                      f"WHERE p.{key} IS NULL LIMIT 1").fetchone():
            raise ValueError

    counts = dict(cost_gate=0, legacy_cost_gate=0, other_rejection=0,
                  submitted=0, unresolved=0)
    seen = set()
    orders = {}
    first = last = None
    for row in db.execute("""
        SELECT s.signal_id, s.received_at_utc, r.signal_id, r.code, r.detail,
               o.signal_id, o.order_id, o.quantity, o.base_asset, o.quote_asset,
               o.mode='paper' AND o.side=s.side AND o.venue=s.venue
               AND o.symbol=s.symbol AND o.base_asset=s.base_asset
               AND o.quote_asset=s.quote_asset
        FROM signals s
        LEFT JOIN risk_rejections r ON r.signal_id=s.signal_id
        LEFT JOIN orders o ON o.signal_id=s.signal_id
        WHERE s.source='strategy' AND s.side='buy' AND s.intent='enter'
    """):
        sid, stamp, rejected, code, detail, submitted, oid, qty, base, quote, valid = row
        if not sid or sid in seen or (rejected is not None and submitted is not None):
            raise ValueError
        seen.add(sid)
        time = utc(stamp)
        first = min(first or time, time)
        last = max(last or time, time)
        if submitted is not None:
            if not valid or not oid or oid in orders:
                raise ValueError
            orders[oid] = (quantity(qty), base, quote)
            counts["submitted"] += 1
        elif rejected is None:
            counts["unresolved"] += 1
        elif code == "cost_gate":
            counts["cost_gate"] += 1
        elif (code, detail) == ("risk_or_kill_switch", "expected move does not clear cost gate"):
            counts["legacy_cost_gate"] += 1
        else:
            counts["other_rejection"] += 1

    if sum(counts.values()) != len(seen):
        raise ValueError
    filled = set()
    events = 0
    for oid, qty, base, quote in db.execute(
            "SELECT order_id, quantity, base_asset, quote_asset FROM fills"):
        if oid not in orders:
            continue
        remaining, expected_base, expected_quote = orders[oid]
        remaining -= quantity(qty)
        if remaining < 0 or (base, quote) != (expected_base, expected_quote):
            raise ValueError
        orders[oid] = (remaining, base, quote)
        filled.add(oid)
        events += 1
    return dict(signals=len(seen), first_signal_utc=first and first + "Z",
                last_signal_utc=last and last + "Z", **counts,
                entry_orders=len(orders), filled_orders=len(filled), fill_events=events)


def main():
    try:
        arg, = sys.argv[1:]
        path = Path(arg).resolve(strict=True)
        if not path.is_file():
            raise ValueError
        with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
            db.execute("PRAGMA query_only=ON")
            db.execute("BEGIN")
            result = audit(db)
    except (OSError, RuntimeError, sqlite3.Error, ValueError, TypeError, OverflowError):
        print('{"error":"audit failed"}', file=sys.stderr)
        return 1
    print(json.dumps(result, separators=(",", ":")))
    return 0


if __name__ == "__main__":
    sys.exit(main())
