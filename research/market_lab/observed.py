"""Replay sealed public receipts through isolated in-memory paper portfolios."""
from dataclasses import asdict

from . import capture
from .book import Plan, Portfolio
from .catalog import POLICY, eligible
from .screen import assess, spread_bps
from .study import DAY, HOUR


def _control(at, books, symbol, cutoff):
    # Separate single-ticket execution check. Never feeds the strategy books.
    if symbol not in books["rank"]:
        return None
    if spread_bps(books["rank"][symbol]) > POLICY["max_spread_bps"]:
        return None
    probe = Portfolio((symbol,))
    probe.execute(Plan(at, [symbol], [], {}, []), books["fill"], after_ns=cutoff)
    status, net = "unfilled", None
    if probe.positions:
        probe.execute(Plan(at, [], [symbol], {}, []), books["mark"], after_ns=probe.last_fill_ns)
        if probe.positions:
            status = "unpriced"
        else:
            cost = POLICY["initial_cash_gbp"] - probe.trades[0]["cash_gbp"]
            status = "complete"
            net = (probe.cash - POLICY["initial_cash_gbp"]) / cost
    return dict(at=at, symbol=symbol, status=status, net=net, errors=dict(probe.failures),
                fees_gbp=probe.totals()["fees_gbp"])


def _public(row):
    fields = asdict(row)
    fields.pop("returns")
    return fields


def compare(folder, pools, start, hours, *, partial=False):
    symbols = eligible()
    times = capture.validate_run(folder, symbols, start, hours, partial=partial)
    if not times:
        raise ValueError("No sealed observations yet")
    accounts = {key: {name: Portfolio(pool) for name, pool in pools.items()}
                for key in ("hourly", "daily")}
    marks = {(k, n): [] for k in accounts for n in pools}
    observations, controls = [], []
    union = sorted(set().union(*pools.values()))
    for at in times:
        bars, books, issues = capture.load_round(folder, symbols, at)
        sample = dict(at=at, issues=issues, coverage={k: len(v) for k, v in books.items()},
                      hourly_bars=len(bars[60]), daily_bars=len(bars[1440]))
        # The entire rank round must finish before using any execution quote.
        cutoff = (at + capture.PHASES["rank"] + capture.WINDOW) * capture.NS
        for symbol in union:
            check = _control(at, books, symbol, cutoff)
            if check:
                controls.append(check)
        for cadence, step in (("hourly", HOUR), ("daily", DAY)):
            fresh = step == HOUR or at == start or at % DAY == 0
            if fresh:
                # On startup the daily comparison uses the last *completed*
                # day, even when the observation starts partway through a day.
                boundary = at - at % step
                ideas = {s: assess(s, bars[step//60].get(s, []), boundary, step, books["rank"])
                         for s in union}
                key = "candidates" if step == HOUR else "daily_candidates"
                sample[key] = {s:_public(row) for s, row in ideas.items()}
            for name, account in accounts[cadence].items():
                plan = None
                if fresh:
                    plan = account.plan(ideas)
                    plan.at = at
                elif account.pending:
                    plan = Plan(at, [], sorted(account.pending), {}, [])
                if plan:
                    account.execute(plan, books["fill"], after_ns=cutoff)
                marks[cadence, name].append(dict(at=at, value=account.nav(books["mark"]),
                                                plan=asdict(plan) if plan else None))
        observations.append(sample)

    complete = len(times) == hours and all(
        not r["issues"] and all(n == len(symbols) for n in r["coverage"].values())
        and r["hourly_bars"] == len(symbols)
        and (r["at"] != start and r["at"] % DAY != 0 or r["daily_bars"] == len(symbols))
        for r in observations)
    result = dict(start=start, hours=hours, rounds=len(times), sealed_window=len(times) == hours,
                  full_coverage=complete,
                  complete_weeks=0, observations=observations, mechanics=controls)
    for cadence, group in accounts.items():
        result[cadence] = {name: dict(book=a.totals(), transactions=a.trades,
                                     marks=marks[cadence, name],
                                     latest_value_gbp=marks[cadence, name][-1]["value"])
                           for name, a in group.items()}
    return result
