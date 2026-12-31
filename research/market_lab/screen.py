"""Point-in-time entry screen shared by offline and observed comparisons."""
from bisect import bisect_left
from dataclasses import dataclass
import math
from statistics import median
from .catalog import FEE, MARKETS, POLICY, SLIPPAGE


@dataclass(frozen=True)
class Candidate:
    symbol: str
    at: int
    step: int
    reason: str
    exit: bool = False
    returns: tuple = ()
    score: float | None = None
    turnover: float | None = None
    volatility: float | None = None
    spread_bps: float | None = None
    breakout: float | None = None

    @property
    def entry(self):
        return self.reason == "eligible"


def valid_book(q):
    return bool(q and all(math.isfinite(q[key]) and q[key] > 0
                          for key in ("bid", "ask", "bid_qty", "ask_qty"))
                and q["bid"] < q["ask"] and q["source_ns"] <= q["received_ns"])


def spread_bps(q):
    return 20000 * (q["ask"] - q["bid"]) / (q["ask"] + q["bid"])


def assess(symbol, rows, at, step, books=None, stress=1):
    """Rows are sorted and verified at ingestion. None means history, {} means no quotes."""
    if "unavailable" in MARKETS[symbol]:
        return Candidate(symbol, at, step, "no direct market")
    end = bisect_left(rows, (at,))
    bars = rows[max(0, end - 56):end]
    if not bars or bars[-1][0] != at - step:
        return Candidate(symbol, at, step, "no closed bar")
    close = bars[-1][4]
    # The first 20 lows can be available before the entry window has warmed.
    sell = (len(bars) >= 21 and bars[-21][0] == at - 21 * step
            and close < min(row[3] for row in bars[-21:-1]))
    if len(bars) < 56 or bars[0][0] != at - 56 * step:
        return Candidate(symbol, at, step, "short or gapped history", sell)

    window = POLICY["return_periods"]
    recent = bars[-window - 1:]
    returns = tuple(b[4] / a[4] - 1 for a, b in zip(recent, recent[1:]))
    mean = sum(returns) / window
    volatility = math.sqrt(sum((r - mean)**2 for r in returns) / window)
    turnover = median(row[4] * row[5] for row in recent[1:])
    distance = close / max(row[2] for row in bars[:-1]) - 1
    ticket = POLICY["ticket_gbp"]
    spread = POLICY["proxy_spread_bps"]
    if books is not None:
        q = books.get(symbol)
        if not valid_book(q):
            why = "invalid book" if q else "no ranking book"
            return Candidate(symbol, at, step, why, sell, returns, None, turnover, volatility, None, distance)
        spread = spread_bps(q)

    # A day's volatility is not an expected return. This ranks a qualifying
    # setup by trading activity and movement relative to estimated friction.
    friction = stress * (2 * (FEE + SLIPPAGE) + spread / 10000)
    score = math.log1p(turnover / ticket) * volatility / (volatility + friction) * (1 + distance)
    reason = "eligible"
    if turnover < ticket * POLICY["liquidity_multiple"]:
        reason = "turnover"
    elif spread > POLICY["max_spread_bps"]:
        reason = "spread"
    elif books is not None and min(q["bid"] * q["bid_qty"], q["ask"] * q["ask_qty"]) < ticket:
        reason = "depth"
    elif not volatility:
        reason = "no variation"
    elif distance <= 0:
        reason = "no breakout"
    return Candidate(symbol, at, step, reason, sell, returns, score, turnover, volatility, spread, distance)


def correlation(a, b):
    if (a.at, a.step) != (b.at, b.step) or not a.volatility or not b.volatility:
        return None
    n = len(a.returns)
    x, y = sum(a.returns) / n, sum(b.returns) / n
    cov = sum((r - x) * (s - y) for r, s in zip(a.returns, b.returns, strict=True)) / n
    return max(-1.0, min(1.0, cov / (a.volatility * b.volatility)))


def screen(candidates, held, slots, *, diagnostic_unfiltered=False):
    """Reserve a slot before execution. A failed fill cannot change a prior decision."""
    chosen, reasons = [], {}
    occupied = {r.symbol for r in held}
    for row in sorted(candidates, key=lambda r: (-(r.score or 0), r.symbol)):
        if row.symbol in occupied:
            reason = "held"
        elif not row.entry:
            reason = row.reason
        elif len(chosen) >= slots:
            reason = "capacity"
        else:
            against = [] if diagnostic_unfiltered else [correlation(row, r) for r in held + chosen]
            if None in against:
                reason = "unknown correlation"
            elif any(r >= POLICY["correlation_limit"] for r in against):
                reason = "correlation"
            else:
                chosen.append(row)
                occupied.add(row.symbol)
                reason = "selected"
        reasons[row.symbol] = reason
    return chosen, reasons
