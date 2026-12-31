import unittest
from unittest.mock import patch
from research.market_lab.catalog import POLICY
from research.market_lab.observed import compare
from research.test_market_screen import CLOSE, history, quote

HOUR = 3600
SYMBOL = "BTC/GBP"


def round_data(t, *, missing=(), last=130):
    def bars(step):
        return [(t - (56-i)*step, *r[1:]) for i, r in enumerate(history(last))]
    snapshots = {}
    for k, sec in [("rank", 240), ("fill", 330), ("mark", 420)]:
        snapshots[k] = {} if k in missing else {SYMBOL:quote(t=t-CLOSE+sec)}
    return {60:{SYMBOL:bars(HOUR)},1440:{SYMBOL:bars(86400)}}, snapshots, []


class ObservedTests(unittest.TestCase):
    def replay(self, *samples, planned=None):
        folder = None
        times = [CLOSE + i * HOUR for i in range(len(samples))]
        with patch("research.market_lab.observed.capture.validate_run",return_value=times), \
             patch("research.market_lab.observed.capture.load_round",side_effect=samples):
            return compare(folder, {"test":(SYMBOL,)}, CLOSE, planned or len(samples), partial=planned is not None)

    def test_later_quotes_only_and_no_weekly_claims(self):
        result = self.replay(round_data(CLOSE), round_data(CLOSE + HOUR, last=75))
        self.assertEqual(result["rounds"], 2)
        self.assertTrue(result["sealed_window"])
        self.assertEqual(result["complete_weeks"], 0)
        hourly = result["hourly"]["test"]
        self.assertEqual(hourly["book"]["trades"], 2)
        self.assertTrue(hourly["transactions"][0]["received_ns"] < hourly["transactions"][1]["received_ns"])
        self.assertLess(hourly["latest_value_gbp"], POLICY["initial_cash_gbp"])
        self.assertEqual(result["daily"]["test"]["book"]["trades"], 1)
        self.assertTrue(all(r["net"] < 0 for r in result["mechanics"]))
        self.assertNotIn("net", result["observations"][0]["candidates"][SYMBOL])

    def test_missing_book_never_becomes_an_empty_ledger_success(self):
        for phase in ("rank","fill","mark"):
            result = self.replay(round_data(CLOSE, missing=(phase,)), planned=3)
            self.assertFalse(result["sealed_window"])
            self.assertFalse(result["full_coverage"])
            r = result["hourly"]["test"]
            self.assertEqual(r["book"]["trades"], int(phase == "mark"))
            if phase == "mark":
                self.assertIsNone(r["latest_value_gbp"])
            if phase == "rank":
                self.assertFalse(result["mechanics"])
            else:
                check, = result["mechanics"]
                self.assertEqual(check["status"], "unpriced" if phase == "mark" else "unfilled")
                self.assertIsNone(check["net"])
                self.assertGreaterEqual(check["fees_gbp"], 0)
                if phase == "mark":
                    self.assertGreater(check["fees_gbp"], 0)

    def test_no_signal_can_still_probe_costs_separately(self):
        out = self.replay(round_data(CLOSE, last=100))
        self.assertEqual(out["hourly"]["test"]["book"]["trades"], 0)
        self.assertEqual(len(out["mechanics"]), 1)
        self.assertEqual(out["hourly"]["test"]["latest_value_gbp"], POLICY["initial_cash_gbp"])

    def test_no_current_rank_after_flat_or_missing_round(self):
        with self.assertRaises(ValueError):
            self.replay(planned=2)
