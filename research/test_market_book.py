import unittest
from research.market_lab.book import Portfolio
from research.market_lab.catalog import FEE, POLICY, SLIPPAGE
from research.market_lab.screen import assess
from research.test_market_screen import CLOSE, DAY, history, quote


class BookTests(unittest.TestCase):
    def setUp(self):
        self.a, self.b = "BTC/GBP", "SOL/GBP"
        self.account = Portfolio((self.a, self.b))
        self.ideas = {s: assess(s, history(), CLOSE, DAY) for s in self.account.pool}

    def test_invest_only_at_later_quote_and_charge_both_legs(self):
        q = quote(t=330)
        a = self.account
        plan = a.plan(self.ideas)
        self.assertEqual(plan.buys, [self.a])
        a.execute(plan, {self.a: q}, after_ns=quote()["received_ns"])
        self.assertEqual(len(a.positions), 1)
        self.assertEqual(len(a.trades), 1)
        units = a.positions[self.a]
        spent = units * q["ask"] * (1 + SLIPPAGE) * (1 + FEE)
        self.assertLessEqual(spent, POLICY["ticket_gbp"])
        self.assertAlmostEqual(a.cash, POLICY["initial_cash_gbp"] - spent)
        liquidation = units * q["bid"] * (1 - SLIPPAGE) * (1 - FEE)
        self.assertAlmostEqual(a.nav({self.a: quote(t=420)}), a.cash + liquidation)
        self.assertIsNone(a.nav({}))
        self.assertIsNone(a.nav({self.a: quote(quantity=0.001)}))
        self.assertEqual(a.plan(self.ideas).buys, [])
        self.assertIsNone(a.nav({self.a: quote(t=320)}))

    def test_observed_buy_checks_the_rounded_units_including_the_fee(self):
        a = self.account
        units = POLICY["ticket_gbp"] / (100.02 * (1 + SLIPPAGE) * (1 + FEE))
        a.execute(a.plan(self.ideas), {self.a: quote(quantity=units * 1.003, t=330)},
                  after_ns=quote()["received_ns"])
        self.assertAlmostEqual(units, a.positions[self.a], places=7)

    def test_cannot_sell_a_missing_quote_or_release_the_slot(self):
        a = self.account
        a.execute(a.plan(self.ideas), {self.a: 100}, historical=True)
        self.ideas[self.a] = assess(self.a, history(80), CLOSE, DAY)
        p = a.plan(self.ideas)
        self.assertEqual(p.sells, [self.a])
        a.execute(p, {}, historical=True)
        self.assertIn(self.a, a.positions)
        self.ideas[self.a] = assess(self.a, [], CLOSE, DAY)
        p = a.plan(self.ideas)
        self.assertEqual(p.sells, [self.a])
        self.assertFalse(p.buys)
        value = a.nav({self.a: 75}, historical=True)
        a.execute(p, {self.a: 75}, historical=True)
        self.assertEqual(a.cash, value)
        self.assertEqual(a.positions, {})
        self.assertEqual(len(a.trades), 2)
        self.assertEqual(a.trades[-1]["side"], "sell")
        self.assertAlmostEqual(a.totals()["fees_gbp"], sum(t["fee_gbp"] for t in a.trades))

    def test_history_of_cash_follows_observed_receipts_not_ranking(self):
        a = self.account
        plan = a.plan(self.ideas, diagnostic_unfiltered=True)
        self.assertEqual(plan.buys, [self.a, self.b])
        a.execute(plan, {self.a: quote(t=340), self.b: quote(t=330)}, after_ns=quote()["received_ns"])
        self.assertEqual([t["symbol"] for t in a.trades], [self.b, self.a])
        self.assertGreater(a.trades[0]["cash_gbp"], a.trades[1]["cash_gbp"])

    def test_no_substitution_or_pricing_from_earlier_book(self):
        for bad in (None, quote(t=240), quote(quantity=.0001, t=330), quote(50, 100, t=330)):
            with self.subTest(book=bad):
                a = Portfolio((self.a, self.b))
                a.execute(a.plan(self.ideas), {self.a: bad, self.b: quote(t=330)},
                          after_ns=quote()["received_ns"])
                self.assertFalse(a.positions)
                self.assertFalse(a.trades)
                self.assertEqual(sum(a.failures.values()), 1)

    def test_missing_holdings_never_marked_as_cash_and_no_unknown_members(self):
        with self.assertRaises(ValueError):
            Portfolio(("NONSENSE/GBP",))
        with self.assertRaises(ValueError):
            Portfolio((self.a, self.a))
        a = self.account
        a.execute(a.plan(self.ideas), {self.a: 100}, historical=True)
        self.assertIsNone(a.nav({}, historical=True))
        with self.assertRaises(ValueError):
            a.plan({self.b: self.ideas[self.b]})

    def test_historical_cost_stress_is_applied_at_both_ends(self):
        values = []
        for multiple in (1, 1.5, 2):
            a = Portfolio((self.a,), stress=multiple)
            a.execute(a.plan(self.ideas), {self.a: 100}, historical=True)
            values.append(a.nav({self.a: 100}, historical=True))
        self.assertGreater(values[0], values[1])
        self.assertGreater(values[1], values[2])
