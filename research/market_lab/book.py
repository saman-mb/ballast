"""Small cash-funded research index. No engine, account files or order endpoints."""
from collections import Counter
from dataclasses import dataclass
from itertools import combinations
import math

from .catalog import FEE, MARKETS, POLICY, SLIPPAGE
from .screen import correlation, screen, spread_bps, valid_book


@dataclass
class Plan:
    at: int
    buys: list
    sells: list
    reasons: dict
    drift: list


class Portfolio:
    def __init__(self, pool, *, stress=1):
        if not pool or len(set(pool)) != len(pool) or not set(pool).issubset(MARKETS):
            raise ValueError("Invalid research pool")
        self.pool = tuple(pool)
        self.stress = stress
        self.cash = POLICY["initial_cash_gbp"]
        self.positions = {}
        self.pending = set()
        self.failures = Counter()
        self.reasons = Counter()
        self.trades = []
        self.last_fill_ns = 0
        self.drift = Counter()

    def plan(self, decisions, *, diagnostic_unfiltered=False):
        if not set(self.pool).issubset(decisions):
            raise ValueError("Missing a research decision")
        rows = [decisions[symbol] for symbol in self.pool]
        held = [decisions[symbol] for symbol in self.positions]
        drift = []
        for a, b in combinations(held, 2):
            r = correlation(a, b)
            if r is None or r >= POLICY["correlation_limit"]:
                drift.append((a.symbol, b.symbol, r))
        # Do not count proceeds or capacity from an exit that has not filled.
        slots = min(POLICY["capacity"] - len(held), int(self.cash // POLICY["ticket_gbp"]))
        selected, reasons = screen(rows, held, slots, diagnostic_unfiltered=diagnostic_unfiltered)
        sells = self.pending | {r.symbol for r in held if r.exit}
        return Plan(rows[0].at, [r.symbol for r in selected], sorted(sells), reasons, drift)

    def _price(self, symbol, q, buy, historical, after_ns):
        if q is None:
            return None, "missing price"
        sign = 1 if buy else -1
        if historical:
            if not math.isfinite(q) or q <= 0:
                raise ValueError("Non-positive historical price")
            friction = (SLIPPAGE + POLICY["proxy_spread_bps"] / 20000) * self.stress
            return q * (1 + sign * friction), None
        if not valid_book(q) or q["source_ns"] <= after_ns:
            return None, "invalid or earlier book"
        if buy and spread_bps(q) > POLICY["max_spread_bps"]:
            return None, "spread widened"
        side = "ask" if buy else "bid"
        price = q[side] * (1 + sign * SLIPPAGE)
        if not buy and q["bid_qty"] < self.positions[symbol]:
            return None, "insufficient displayed size"
        return price, None

    def execute(self, plan, quotes, *, historical=False, after_ns=None, volumes=None, limited=False):
        if not historical and (not after_ns or self.stress != 1):
            raise ValueError("Observed simulation needs a prior ranking and the observed fee case")
        self.reasons.update(plan.reasons.values())
        self.drift.update("unknown" if r is None else "concentrated" for _, _, r in plan.drift)
        self.pending.update(plan.sells)
        rate = FEE * self.stress
        actions = plan.sells + plan.buys
        if not historical:
            actions.sort(key=lambda s: (quotes.get(s) or {}).get("received_ns", math.inf))
        for symbol in actions:
            buy = symbol in plan.buys
            if buy == (symbol in self.positions) or "unavailable" in MARKETS[symbol]:
                raise ValueError("Order inconsistent with candidate or holdings")
            q = quotes.get(symbol)
            price, error = self._price(symbol, q, buy, historical, after_ns)
            if error:
                self.failures[error] += 1
                continue
            if buy:
                units = POLICY["ticket_gbp"] / ((1 + rate) * price)
                if not historical:
                    scale = 10 ** MARKETS[symbol]["decimals"]
                    units = math.floor(units * scale) / scale
                    if units > q["ask_qty"]:
                        self.failures["insufficient displayed size"] += 1
                        continue
            else:
                units = self.positions[symbol]
            share = units / volumes[symbol] if volumes is not None else None
            if limited and (share is None or share > POLICY["hourly_participation"]):
                self.failures["hourly participation"] += 1
                continue
            gross = units * price
            market = MARKETS[symbol]
            if not historical and (units < market["qty_min"] or gross < market["cost_min"]):
                self.failures["below venue minimum"] += 1
                continue
            fee = rate * gross
            if buy:
                if (gross + fee > self.cash + 1e-9 or len(self.positions) >= POLICY["capacity"]
                        or gross > POLICY["ticket_gbp"]):
                    raise ValueError("Invalid cash or capacity")
                self.positions[symbol] = units
                self.cash -= gross + fee
            else:
                self.pending.remove(symbol)
                del self.positions[symbol]
                self.cash += gross - fee
            observed = None if historical else q["received_ns"]
            self.last_fill_ns = max(self.last_fill_ns, observed or 0)
            self.trades.append(dict(at=plan.at, symbol=symbol, side="buy" if buy else "sell",
                                    price=price, units=units, fee_gbp=fee, cash_gbp=self.cash,
                                    received_ns=observed, share_of_hour=share))

    def nav(self, quotes, *, historical=False):
        value = self.cash
        for symbol, units in self.positions.items():
            price, error = self._price(symbol, quotes.get(symbol), False, historical, self.last_fill_ns)
            if error:
                return None
            if not historical and (units < MARKETS[symbol]["qty_min"]
                                   or units * price < MARKETS[symbol]["cost_min"]):
                return None
            value += units * price * (1 - self.stress * FEE)
        return value

    def totals(self):
        return dict(trades=len(self.trades), buys=sum(t["side"] == "buy" for t in self.trades),
                    fees_gbp=sum(t["fee_gbp"] for t in self.trades),
                    turnover_gbp=sum(t["price"] * t["units"] for t in self.trades),
                    cash_gbp=self.cash, held=dict(self.positions), pending_exits=sorted(self.pending),
                    exceeded_hour_volume=sum((t["share_of_hour"] or 0) > 1 for t in self.trades),
                    screening=dict(self.reasons), unfilled=dict(self.failures), drift=dict(self.drift))
