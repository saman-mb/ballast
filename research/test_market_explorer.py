"""Keep the offline picker and the authoritative research simulator in step."""

import json
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from research.market_lab import __main__ as cli
from research.market_lab import explorer, study
from research.market_lab.catalog import select
from research.test_market_screen import history

DAY = 86400


class ExplorerTests(unittest.TestCase):
    def test_offline_output_escapes_embedded_data_and_cannot_replace_a_file(self):
        data = {"x": "</script><script>throw Error()"}
        with tempfile.TemporaryDirectory() as tmp:
            page = Path(tmp) / "markets.html"
            with patch.object(explorer, "build", return_value=data):
                cli.main(["explore", tmp, "--output", str(page)])
            text = page.read_text()
            self.assertNotIn(data["x"], text)
            self.assertNotIn('src="http', text)
            self.assertIn("default-src 'none'", text)
            self.assertIn("Does a wider list pay?", text)
            self.assertNotIn("__BUNDLE__", text)
            self.assertNotIn("__LOGIC__", text)
            with self.assertRaises(FileExistsError):
                explorer.write(page, data)

    def test_projection_rejects_unreviewed_or_malformed_labels(self):
        for name in ["<b>/GBP", "UNKNOWN/GBP", "BTC/USD"]:
            with self.subTest(name=name), self.assertRaisesRegex(ValueError, "pair"):
                explorer.project({name: []}, {name: []}, 0, DAY, DAY)

    def test_embedded_forward_slice_drops_untrusted_strings(self):
        pool = {"original": {"book": {"trades": 1}, "latest_value_gbp": 990}}
        sample = {
            "hourly": pool,
            "daily": pool,
            "rounds": 1,
            "hours": 1,
            "start": 1798732800,
            "full_coverage": False,
            "observations": [{"issues": ["private error"]}],
        }
        summary = explorer.summary(sample)
        self.assertNotIn("private error", json.dumps(summary))
        self.assertEqual(summary["issues"], 1)
        self.assertFalse(summary["full_coverage"])
        self.assertEqual(summary["start"], 1798732800)
        self.assertEqual(summary["daily"]["original"]["fills"], 1)

    @unittest.skipUnless(shutil.which("node"), "optional JS parity check requires Node")
    def test_both_mark_policies_match_fee_turnover_and_calendar(self):
        start = 80 * DAY
        end = start + 28 * DAY
        pools = {"core": select("core"), "manual": ("SOL/GBP", "XRP/GBP")}
        daily, hourly = {}, {}
        for i, s in enumerate(pools["core"]):
            d = daily[s] = history(last=130 + i)
            h = hourly[s] = []
            # A missing final-hour mark. The first candidate also faces a thin
            # execution window. A later exit must not reuse an unfilled ticket.
            for n in range(28):
                t = start + n * DAY
                price = 130 + i if n < 10 else 60
                d.append((t, price, price + 2, price - 2, price, 3000, 3))
                h.append((t + 3600, price, price + 2, price - 2, price, 1 if i == 3 else 600, 4))
                if n != 6:
                    h.append((t + 23 * 3600, price, price + 1, price - 1, price, 500, 2))
        data = explorer.project(daily, hourly, start, start, end)
        cases = []
        expected = []
        for scenario, cost in cli.CASES:
            result = study.historical(
                daily,
                hourly,
                pools,
                start,
                end,
                stress=cost,
                limited=scenario.startswith("limited"),
                diagnostic_unfiltered=scenario == "raw",
            )
            for name, group in pools.items():
                for proxy in (True, False):
                    cases.append((group, True, scenario, proxy))
                    x = result[name]
                    expected.append(
                        (x["book"], x["daily_proxy" if proxy else "calendar"], x["transactions"])
                    )
        script = """
const {simulate}=require(process.argv[1]);
const [data,cases]=JSON.parse(require('node:fs').readFileSync(0,'utf8'));
console.log(JSON.stringify(cases.map(args=>simulate(data,...args))));
"""
        result = subprocess.check_output(
            ["node", "-e", script, str(explorer.HERE / "replay.js")],
            input=json.dumps([data, cases]),
            text=True,
        )
        for (book, calendar, transactions), actual in zip(expected, json.loads(result), strict=True):
            for field in ("fees_gbp", "turnover_gbp", "cash_gbp", "exceeded_hour_volume"):
                self.assertAlmostEqual(actual[field], book[field])
            self.assertEqual(actual["unfilled"], book["unfilled"])
            for field in (
                "weeks",
                "flat",
                "red",
                "green",
                "unscored",
                "drawdown",
                "total",
                "downside_rms",
                "geometric",
                "sortino",
            ):
                self.assertAlmostEqual(actual[field], calendar[field])
            for x, y in zip(transactions, actual["fills"], strict=True):
                for field in (
                    "at",
                    "symbol",
                    "side",
                    "units",
                    "price",
                    "cash_gbp",
                    "fee_gbp",
                    "share_of_hour",
                ):
                    self.assertAlmostEqual(x[field], y[field])
