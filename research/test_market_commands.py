import tempfile
import unittest
from contextlib import redirect_stdout, redirect_stderr
from io import StringIO
from pathlib import Path
from unittest.mock import patch

from research.market_lab import __main__ as app
from research.market_lab.catalog import eligible,select


class CommandTests(unittest.TestCase):
    def test_manual_and_auto(self):
        self.assertEqual(app.pools("core","SOL/GBP,XRP/GBP"),
                         {"original":select("original"),"manual":("SOL/GBP","XRP/GBP")})
        self.assertEqual(list(app.pools("extended",None)), ["original","core","extended"])
        with self.assertRaisesRegex(ValueError, "No direct"):
            app.pools("broad", "AVAX/GBP")
        self.assertIn("AVAX/GBP", app.pools("extended", "AVAX/GBP,SOL/GBP")["manual"])
        with self.assertRaises(ValueError):
            app.pools("core","XDG/GBP")

    def test_explicit_finite_observation(self):
        with patch.object(app.capture, "observe") as mock, redirect_stdout(StringIO()):
            app.main(["observe","--start","2027-01-01T00:00:00Z","--hours","3","new"])
            mock.assert_called_once_with(Path("new"), eligible(), 1798761600, 3)
        with self.assertRaises(SystemExit), redirect_stderr(StringIO()):
            app.main(["observe","--start","2027-01-01T00:12:00Z","--hours","3","new"])

    def test_never_overwrites_report(self):
        with tempfile.TemporaryDirectory() as d:
            f = Path(d) / "result.json"
            app.save(f, {"x": 1})
            with self.assertRaises(FileExistsError):
                app.save(f, {"x": 2})
            self.assertIn("1",f.read_text())

    def test_summary_includes_exclusions(self):
        buf = StringIO()
        with redirect_stdout(buf):
            app.main(["list","--scope","extended"])
        self.assertIn("AVAX/GBP",buf.getvalue())
        self.assertIn("No direct",buf.getvalue())
