import unittest

from research.market_lab.catalog import POLICY
from research.market_lab.screen import assess, correlation, screen

DAY = 86400
CLOSE = 80 * DAY


def history(last=130, volume=5000, tilt=1):
    values = [100 + tilt * (i % 4) for i in range(55)] + [last]
    return [(CLOSE + (i - 56) * DAY, p, p + 1, p - 1, p, volume, 4)
            for i, p in enumerate(values)]


def quote(bid=99.98, ask=100.02, quantity=12, t=300):
    at = (CLOSE + t) * 10**9
    return dict(bid=bid, ask=ask, bid_qty=quantity, ask_qty=quantity, received_ns=at, source_ns=at)


class ScreenTests(unittest.TestCase):
    def test_closed_prior_55_only(self):
        candles = history()
        a = assess("BTC/GBP", candles, CLOSE, DAY)
        self.assertTrue(a.entry)
        self.assertGreater(a.score, 0)
        self.assertEqual(a, assess("BTC/GBP", candles + [(CLOSE, 0, 0, 0, 0, 0, 0)], CLOSE, DAY))
        self.assertFalse(assess("BTC/GBP", history(104), CLOSE, DAY).entry)
        self.assertFalse(assess("BTC/GBP", candles[:-1], CLOSE, DAY).entry)
        self.assertFalse(assess("BTC/GBP", candles[:3] + candles[4:], CLOSE, DAY).entry)

    def test_sale_independent_of_buy_screen(self):
        a = assess("ETH/GBP", history(70, volume=0.0001)[-21:], CLOSE, DAY)
        self.assertTrue(a.exit)
        self.assertFalse(a.entry)

    def test_cost_depth_coverage_and_momentum_are_distinct(self):
        pair = "BTC/GBP"
        def run(q, rows=None):
            return assess(pair, rows or history(), CLOSE, DAY, books={pair: q})
        tight = run(quote())
        self.assertTrue(tight.entry)
        self.assertLess(run(quote(99.9, 100.1)).score, tight.score)
        self.assertLess(run(quote(), history(107)).score, tight.score)
        self.assertLess(run(quote(), history(volume=500)).score, tight.score)
        self.assertEqual(run(None).reason, "no ranking book")
        self.assertEqual(run(quote(100, 99)).reason, "invalid book")
        self.assertEqual(run(quote(90, 110)).reason, "spread")
        self.assertEqual(run(quote(quantity=0.001)).reason, "depth")
        self.assertEqual(run(quote(), history(volume=0.2)).reason, "turnover")
        self.assertEqual(run(quote(), history(last=100)).reason, "no breakout")
        self.assertFalse(assess("BTC/GBP", history(), CLOSE, DAY, books={}).entry)
        self.assertTrue(assess("AVAX/GBP", [], CLOSE, DAY).reason)

    def test_correlation_and_ties_cannot_be_gamed_by_input_order(self):
        a = assess("SOL/GBP", history(), CLOSE, DAY)
        b = assess("BTC/GBP", history(), CLOSE, DAY)
        self.assertAlmostEqual(correlation(a, b), 1)
        self.assertIsNone(correlation(a, assess("ETH/GBP", history()[:4], CLOSE, DAY)))
        self.assertIsNone(correlation(a, assess("ETH/GBP", history(100, tilt=0), CLOSE, DAY)))
        self.assertIsNone(correlation(a, assess("ETH/GBP", history(), CLOSE - DAY, DAY)))
        for picks in [[a,b], [b,a]]:
            result, reasons = screen(picks, [], POLICY["capacity"])
            self.assertEqual([r.symbol for r in result], ["BTC/GBP"])
            self.assertEqual(reasons["SOL/GBP"], "correlation")
        self.assertEqual(screen([a], [b], 1)[1]["SOL/GBP"], "correlation")
        unknown = assess("XRP/GBP", [], CLOSE, DAY)
        self.assertEqual(screen([a], [unknown], 1)[1]["SOL/GBP"], "unknown correlation")

    def test_qualified_candidate_does_not_consume_more_than_one_slot(self):
        a = assess("BTC/GBP", history(), CLOSE, DAY)
        b = assess("ETH/GBP", history(), CLOSE, DAY)
        self.assertEqual(screen([a], [a], 1)[1]["BTC/GBP"], "held")
        self.assertEqual(screen([a,b], [], 0)[0], [])
