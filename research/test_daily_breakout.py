from datetime import date
from math import prod
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import daily_breakout as benchmark

SCRIPT = Path(__file__).with_name("daily_breakout.py")


class InputTests(unittest.TestCase):
    def test_missing_and_unpinned_files_cannot_produce_a_result(self):
        with tempfile.TemporaryDirectory() as directory:
            for case in ("missing", "unverified"):
                with self.subTest(case=case):
                    if case == "unverified":
                        for name in ("XBTGBP_60.csv", "ETHGBP_60.csv"):
                            (Path(directory) / name).write_bytes(hourly({}))
                    result = subprocess.run(
                        [sys.executable, "-B", str(SCRIPT), directory],
                        text=True, capture_output=True,
                    )
                    self.assertNotEqual(result.returncode, 0)
                    self.assertEqual(result.stdout, "")
                    self.assertEqual(result.stderr, "Unscorable public history\n")


START = date(2022, 1, 1)
END = (date(2026, 10, 1) - START).days
EPOCH = (START - date(1970, 1, 1)).days


def hourly(changes):
    # One synthetic occupied hour per UTC day, indexed by closing boundary.
    rows = []
    for day in range(-365, END + 1):
        bar = changes.get(day, 100)
        if bar is None:
            continue
        high, low, close = bar if isinstance(bar, tuple) else (bar, bar, bar)
        stamp = (EPOCH + day) * 86400 - 3600
        rows.append(f"{stamp},{close},{high},{low},{close},1,1\n")
    return "".join(rows).encode()


def inputs(first, second):
    return [("XBTGBP_60.csv", first), ("ETHGBP_60.csv", second)]


class ReplayTests(unittest.TestCase):
    def replay(self, first, second):
        return benchmark.study(inputs(hourly(first), hourly(second)))["scenarios"]

    def test_bad_rows_and_missing_marks_are_unscorable(self):
        valid = hourly({})
        first = valid.splitlines(keepends=True)[0]
        for bad in (hourly({-365: None}), hourly({9: None}), hourly({END: None}),
                    hourly({7: "inf"}), hourly({8: (50, 10, 51)}), first + valid,
                    b"1,1,1,1,1,1,1\n" + valid):
            with self.assertRaises(ValueError):
                benchmark.study(inputs(valid, bad))
        single = inputs(valid, valid)[:1]
        for bad in (single, single * 2, single + [("unknown", valid)]):
            with self.assertRaises(ValueError):
                benchmark.study(bad)

    def test_sparse_day_uses_all_highs_and_lows_and_the_final_print(self):
        early = f"{EPOCH * 86400 - 86400},90,120,70,95,2,1\n".encode()
        raw = hourly({}).replace(f"{EPOCH * 86400 - 3600},".encode(),
                                early + f"{EPOCH * 86400 - 7200},".encode())
        bars, coverage = benchmark.daily(raw)
        self.assertEqual(bars[START], (120, 70, 100))
        self.assertEqual(coverage["days_without_last_hour"], 1)
        self.assertEqual(coverage["missing_hours"], 2100 * 23 - 1)

    def test_unknown_rule_and_zero_delay_are_rejected(self):
        bars, _ = benchmark.daily(hourly({}))
        for rule, lag in (("unknown", 1), ("breakout", 0)):
            with self.assertRaises(ValueError):
                benchmark.sleeve(bars, rule, 0.009, lag)

    def test_no_new_position_at_the_terminal_mark(self):
        prices = {END - 1: 120, END: 150}
        for row in self.replay(prices, prices).values():
            self.assertEqual(row["breakout"]["entries"], 0)
            self.assertEqual(row["breakout"]["friction_pct"], 0)

    def test_all_flat_weeks_and_sparse_hours_remain_visible(self):
        raw = hourly({})
        result = benchmark.study(inputs(raw, raw))
        self.assertEqual(result["coverage"]["ETHGBP_60.csv"]["missing_hours"], 2100 * 23)
        self.assertEqual(result["calendar"]["leading_days"], 2)
        self.assertEqual(result["calendar"]["trailing_days"], 3)
        for row in result["scenarios"].values():
            for name in ("cash", "breakout"):
                r = row[name]
                self.assertEqual((r["positive"], r["flat"], r["negative"]), (0, 247, 0))
                self.assertEqual(r["return_pct"], 0)
                self.assertEqual(r["longest_nonpositive"], 247)
                self.assertEqual(r["downside_rms_pct"], 0)

    def test_equal_initial_funding_drifts_and_carries_across_mondays(self):
        r = self.replay({1: 200, 9: 300, 16: 50}, {})["90bps_lag1"]["hold"]
        weekly = r["weekly_pct"]
        self.assertEqual((len(weekly), min(weekly), max(weekly)),
                         (247, "2022-01-03", "2026-09-21"))
        self.assertAlmostEqual(weekly["2022-01-03"], 100 * (1.25 / 0.75 - 1))
        self.assertEqual(weekly["2022-01-10"], -50)
        self.assertEqual(weekly["2022-01-17"], 20)

        self.assertEqual(r["drawdown_pct"], -50)
        self.assertEqual(r["worst_week_pct"], -50)
        self.assertEqual(r["worst_four_weeks_pct"], -40)
        self.assertAlmostEqual(r["positive_share_pct"], 200 / 247)
        self.assertEqual(r["geometric_week_pct"], 0)
        self.assertAlmostEqual(r["worst_5pct_mean_pct"], -50 / 13)
        self.assertEqual(r["without_best_five_pct"], -50)
        self.assertEqual((r["all_green"], r["batch_count"]), (0, 61))
        self.assertAlmostEqual(prod(1 + y / 100 for y in r["by_year_pct"].values()),
                               1 + r["return_pct"] / 100)
        self.assertAlmostEqual(r["downside_rms_pct"], 50 / 247 ** 0.5)
        self.assertAlmostEqual(r["return_pct"], 100 * (0.75 * 0.991 / 1.009 - 1))

    def test_strict_prior_55_and_20_and_future_mutation(self):
        # The old high blocks day 0. The old low blocks day 6 but expires on day 7.
        prices = {-55: (160, 100, 100), -14: (100, 30, 100), 0: 150, 1: 150,
                  2: 160, 3: 200, 4: 50, 5: 50, 6: 40, 7: 35, 8: 80}
        r = self.replay(prices, prices)["90bps_lag1"]["breakout"]
        self.assertEqual(r["entries"], 2)
        self.assertAlmostEqual(r["return_pct"], 100 * (80 / 200 * 0.991 / 1.009 - 1))
        self.assertEqual(r["weekly_pct"]["2022-01-03"], r["return_pct"])
        prices.update({10: 240, 11: 300})
        changed = self.replay(prices, prices)["90bps_lag1"]["breakout"]
        self.assertEqual(changed["weekly_pct"]["2022-01-03"], r["return_pct"])
        self.assertNotEqual(changed["return_pct"], r["return_pct"])

    def test_delayed_marks_and_both_sides_of_terminal_liquidation(self):
        prices = {0: 150, 1: 300, 2: 250, END: 200}
        scenarios = self.replay(prices, prices)
        self.assertEqual(len(scenarios), 4)
        for bps, lag in ((90, 1), (135, 1), (180, 1), (90, 2)):
            cost = bps / 10000
            for name in ("hold", "breakout"):
                r = scenarios[f"{bps}bps_lag{lag}"][name]
                self.assertEqual((r["entries"], r["exits"]), (2, 2))
                self.assertAlmostEqual(
                    r["return_pct"], 100 * (200 / prices[lag] * (1 - cost) / (1 + cost) - 1)
                )
                self.assertAlmostEqual(r["friction_pct"], 100 * r["turnover"] * cost)


if __name__ == "__main__":
    unittest.main()
