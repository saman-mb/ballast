import unittest
from research.market_lab.catalog import POLICY
from research.market_lab.study import calendar, historical, DAY, HOUR
from research.test_market_screen import CLOSE, history


class StudyTests(unittest.TestCase):
    def test_complete_calendar_counts_flat_and_preserves_missing_marks(self):
        # Monday 1970-01-05, then a gain, a gap, a loss and idle cash.
        start = 4 * DAY
        levels = {start + d * DAY: [100, 110, 110, 99, 99][d // 7] for d in range(29)}
        report = calendar(levels)
        self.assertEqual(report["weeks"], 4)
        self.assertEqual([report[k] for k in ("green", "flat", "red")], [1, 2, 1])
        self.assertAlmostEqual(report["downside_rms"], .05)
        self.assertAlmostEqual(report["sortino"], 0)
        self.assertAlmostEqual(report["drawdown"], -.1)
        self.assertAlmostEqual(report["total"], -.01)
        levels[start + 10 * DAY] = None
        missing = calendar(levels)
        self.assertEqual(missing["unscored"], 1)
        self.assertIsNone(missing["downside_rms"])
        self.assertIsNone(missing["sortino"])
        self.assertIsNone(missing["drawdown"])
        self.assertEqual(len(missing["returns"]), 4)

    def test_sortino_uses_all_weeks_and_does_not_divide_by_zero(self):
        x = {i * DAY:100 for i in range(4,26)}
        self.assertIsNone(calendar(x)["sortino"])
        x[18 * DAY] = 120
        x[25 * DAY] = 108
        self.assertAlmostEqual(calendar(x)["sortino"], (0 + .2 - .1) / 3 / (.1 / 3**.5))

    def test_no_week_claim_for_short_runs(self):
        stats = calendar({0: 100, DAY: 101})
        self.assertEqual(stats["weeks"], 0)
        self.assertIsNone(stats["downside_rms"])

    def test_ranking_never_uses_next_price_and_missing_fill_stays_unfilled(self):
        a, b = "BTC/GBP", "SOL/GBP"
        pool = {"manual": (a,b)}
        data = {a: history(), b: history()}
        later = (CLOSE + HOUR, 120, 125, 118, 124, 3000, 3)
        day = (CLOSE, 120, 125, 118, 124, 3000, 3)
        for s in data:
            data[s].append(day)
        # BTC ranks first. SOL has a later price, which cannot replace it.
        args = (pool, CLOSE, CLOSE + DAY)
        r = historical(data, {a: [], b: [later]}, *args)["manual"]
        self.assertEqual(r["book"]["trades"], 0)
        self.assertIn("missing price", r["book"]["unfilled"])
        self.assertEqual(r["calendar"]["total"], 0)
        actual = historical(data, {a: [later], b: []}, *args)["manual"]
        self.assertGreater(actual["transactions"][0]["price"], later[1])
        self.assertLess(actual["transactions"][0]["price"], later[4])
        self.assertEqual(actual["stale_held_days"], 1)
        self.assertIsNone(actual["calendar"]["total"])

    def test_volume_is_only_known_after_ranking_and_fails_closed(self):
        a, b = "BTC/GBP", "SOL/GBP"
        pools = {"manual":(a, b)}
        daily = {a:history(), b:history()}
        def bar(volume):
            return (CLOSE + HOUR, 100, 105, 95, 103, volume, 4)
        thin = {a: [bar(1)], b: [bar(500)]}
        normal = historical(daily, thin, pools, CLOSE, CLOSE + DAY)["manual"]
        trade, = normal["transactions"]
        self.assertEqual(trade["symbol"], a)
        self.assertGreater(trade["share_of_hour"], 1)
        self.assertEqual(normal["book"]["exceeded_hour_volume"], 1)
        harder = historical(daily, thin, pools, CLOSE, CLOSE + DAY, limited=True)["manual"]
        self.assertEqual(harder["transactions"], [])
        self.assertEqual(harder["book"]["unfilled"]["hourly participation"], 1)
        filled = historical(daily, {a:[bar(500)]}, pools, CLOSE, CLOSE + DAY, limited=True)["manual"]
        self.assertGreater(filled["transactions"][0]["price"], 105)
        self.assertLess(filled["transactions"][0]["share_of_hour"], .1)

    def test_same_input_and_outcomes_for_identical_scopes(self):
        a = "BTC/GBP"
        choices = {"one":(a,), "same":(a,)}
        rows = {a:history()}
        r = historical(rows, {a:[]}, choices, CLOSE, CLOSE + DAY)
        self.assertEqual(r["one"], r["same"])
        self.assertEqual(r["one"]["book"]["cash_gbp"], POLICY["initial_cash_gbp"])
