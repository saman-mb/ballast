"""Daily breadth experiment. Historical prices are delayed print proxies, never quotes."""
from bisect import bisect_left
from collections import Counter
from datetime import date, timedelta
import math
from statistics import fmean

from .book import Portfolio
from .screen import assess

HOUR = 3600
DAY = 24 * HOUR
WEEK = 7 * DAY
EPOCH = date(1970, 1, 1)


def stamp(at):
    return (EPOCH + timedelta(days=at // DAY)).isoformat()


def calendar(levels):
    """Keep every scheduled full UTC week. Missing marks never count as flat."""
    start, end = min(levels), max(levels)
    weekly = {}
    peak, worst = None, 0
    missing = 0
    for at in range(start, end + 1, DAY):
        level = levels.get(at)
        if level is None:
            missing += 1
        else:
            peak = max(peak or level, level)
            worst = min(worst, level / peak - 1)
        if (at // DAY) % 7 == 4 and at + WEEK <= end:
            covered = all(levels.get(at + j * DAY) is not None for j in range(8))
            weekly[stamp(at)] = levels[at + WEEK] / level - 1 if covered else None
    valid = [x for x in weekly.values() if x is not None]
    usable = valid and len(valid) == len(weekly)
    downside = math.sqrt(fmean(min(0, x)**2 for x in valid)) if usable else None
    total = levels[end] / levels[start] - 1 if levels[end] is not None else None
    return dict(start=stamp(start), end=stamp(end), total=total, missing_days=missing,
                drawdown=None if missing else worst, weeks=len(weekly),
                green=sum(x > 0 for x in valid), red=sum(x < 0 for x in valid),
                flat=valid.count(0), unscored=len(weekly) - len(valid),
                worst=min(valid) if usable else None,
                downside_rms=downside, sortino=fmean(valid) / downside if downside else None,
                geometric=math.prod(1 + x for x in valid)**(1 / len(valid)) - 1 if usable else None,
                returns=weekly)


def _price(rows, at, field):
    i = bisect_left(rows, (at,))
    return rows[i][field] if i < len(rows) and rows[i][0] == at else None


def historical(daily, hourly, pools, start, end, *, stress=1, diagnostic_unfiltered=False, limited=False):
    if not start < end or start % DAY or end % DAY:
        raise ValueError("Use UTC day boundaries")
    accounts = {name: Portfolio(pool, stress=stress) for name, pool in pools.items()}
    names = sorted(set().union(*pools.values()))
    strict = {name: {} for name in accounts}
    coarse = {name: {} for name in accounts}
    exposure = Counter()
    stale = Counter()
    for at in range(start, end + 1, DAY):
        # A mark uses the most recently completed UTC day. The primary view
        # requires matching prints in its final hour for every held asset.
        held = {s for a in accounts.values() for s in a.positions}
        prices = {s: _price(daily[s], at-DAY, 4) for s in held}
        anchors = {s: _price(hourly[s], at-HOUR, 4) for s in held}
        for name, a in accounts.items():
            value = a.nav(prices, historical=True)
            fresh = all(anchors[s] is not None and prices[s] == anchors[s] for s in a.positions)
            coarse[name][at] = value
            strict[name][at] = value if fresh else None
            stale[name] += not fresh
        if at == end:
            break

        decisions = {s: assess(s, daily.get(s, []), at, DAY) for s in names}
        plans = {name: a.plan(decisions, diagnostic_unfiltered=diagnostic_unfiltered)
                 for name, a in accounts.items()}
        # The first print of the hour starting 01:00 UTC is unknown at
        # midnight. Missing prints leave exits pending and cancel entries.
        orders = {s for plan in plans.values() for s in plan.sells + plan.buys}
        volumes = {s: _price(hourly[s], at + HOUR, 5) for s in orders}
        for name, account in accounts.items():
            plan = plans[name]
            quotes = {}
            for s in plan.buys + plan.sells:
                field = (2 if s in plan.buys else 3) if limited else 1
                quotes[s] = _price(hourly[s], at + HOUR, field)
            account.execute(plan, quotes, historical=True, volumes=volumes, limited=limited)
            exposure[name] += bool(account.positions)
    return {name: dict(book=a.totals(), transactions=a.trades,
                       calendar=calendar(strict[name]), daily_proxy=calendar(coarse[name]),
                       stale_held_days=stale[name], days_invested=exposure[name])
            for name, a in accounts.items()}
