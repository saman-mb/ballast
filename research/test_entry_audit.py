import json
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("entry_audit.py")
SCHEMA = (SCRIPT.parent.parent / "db/schema.sql").read_text()
TIME = "2026-12-29T01:00:00Z"
LEGACY = "expected move does not clear cost gate"


class EntryAuditTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = Path(tmp.name) / "private #?mode=rw%20.sqlite"
        self.db = sqlite3.connect(str(self.path))
        self.addCleanup(self.db.close)
        self.sql = self.db.execute
        self.db.executescript(SCHEMA)

    def signal(self, key, time=TIME, side="buy", intent="enter", source="strategy"):
        self.sql("""INSERT INTO signals VALUES
                 (?,?,?,'paper','BTC/GBP','BTC','GBP',?,?,'1','intraday','private','{}')""",
                 (key, time, source, side, intent))

    def reject(self, key, code="risk_or_kill_switch", detail=LEGACY, rid=None):
        self.sql("INSERT INTO risk_rejections VALUES (?,?,?,?,?,NULL)",
                 (rid or key, key, TIME, code, detail))

    def order(self, key, oid=None, side="buy", status="cancelled"):
        self.sql("""INSERT INTO orders VALUES
                 (?,?,?,'paper','paper','BTC/GBP','BTC','GBP',?,'market','ioc','1',NULL,?)""",
                 (oid or key, key, TIME, side, status))

    def fill(self, key, fid, qty):
        self.sql("""INSERT INTO fills VALUES
                 (?,?,?,'BTC','GBP',?,'1','0','GBP','1','1','test',NULL,NULL)""",
                 (fid, key, TIME, qty))

    def cli(self, *args):
        self.db.commit()
        return subprocess.run([sys.executable, "-B", str(SCRIPT), *args],
                              capture_output=True, text=True)

    def report(self):
        result = self.cli(self.path)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr, "")
        return json.loads(result.stdout)

    def invalid(self, *args):
        result = self.cli(*args)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")
        self.assertEqual(result.stderr, '{"error":"audit failed"}\n')

    def test_zero(self):
        self.assertEqual(self.report(), dict(signals=0, first_signal_utc=None,
            last_signal_utc=None, cost_gate=0, legacy_cost_gate=0, other_rejection=0,
            submitted=0, unresolved=0, entry_orders=0, filled_orders=0, fill_events=0))

    def test_mixed_and_unchanged(self):
        for key in ("explicit", "legacy", "near", "wrong", "cancel", "open"):
            self.signal(key)
        self.signal("private", "2026-12-29T01:00:00.000000001+00:00")
        self.reject("explicit", "cost_gate", "different")
        self.reject("legacy")
        self.reject("near", detail=LEGACY + " ")
        self.reject("wrong", "other")
        self.order("cancel")
        self.fill("cancel", "one", "0.2")
        self.fill("cancel", "two", "0.3")
        self.order("open", status="open")
        self.signal("exit", side="sell", intent="exit")
        self.order("exit", side="sell")
        self.fill("exit", "three", "1")
        self.signal("api", source="api")
        self.signal("hold", intent="hold")
        self.signal("sell", side="sell")
        self.db.commit()
        before = self.path.read_bytes()
        self.assertEqual(self.report(), dict(signals=7, first_signal_utc=TIME,
            last_signal_utc="2026-12-29T01:00:00.000000001Z", cost_gate=1,
            legacy_cost_gate=1, other_rejection=2, submitted=2, unresolved=1,
            entry_orders=2, filled_orders=1, fill_events=2))
        self.assertEqual(self.path.read_bytes(), before)

    def test_active_wal(self):
        self.assertEqual(self.sql("PRAGMA journal_mode=WAL").fetchone()[0], "wal")
        self.signal("private")
        self.db.commit()
        self.assertGreater(Path(str(self.path) + "-wal").stat().st_size, 32)
        self.assertEqual(self.report()["unresolved"], 1)

    def test_arguments(self):
        missing = self.path.with_name("private.sqlite")
        for args in ((), (missing,), (self.path.parent,), (self.path, self.path),
                     (self.path.as_uri() + "?mode=rw",)):
            self.invalid(*args)
        self.assertFalse(missing.exists())

    def test_missing_schema(self):
        self.sql("DROP TABLE fills")
        self.invalid(self.path)

    def test_orphans(self):
        self.sql("PRAGMA foreign_keys=OFF")
        for table, insert in (("orders", self.order), ("risk_rejections", self.reject),
                              ("fills", lambda k: self.fill(k, "f", "1"))):
            insert("missing")
            self.invalid(self.path)
            self.sql("DELETE FROM " + table)

    def test_conflicts(self):
        self.signal("a")
        self.order("a")
        self.reject("a")
        self.invalid(self.path)
        self.sql("DELETE FROM orders")
        self.reject("a", rid="b")
        self.invalid(self.path)
        self.sql("DELETE FROM risk_rejections")
        self.order("a")
        self.order("a", oid="b")
        self.invalid(self.path)

    def test_order_and_fill_integrity(self):
        self.signal("a")
        self.order("a")
        self.fill("a", "f", "0.9")
        self.fill("a", "g", "0.1")
        self.assertEqual(self.report()["filled_orders"], 1)
        for field, value in (("mode", "live"), ("side", "sell"), ("venue", "kraken"),
                             ("symbol", "other"), ("base_asset", "other"),
                             ("quote_asset", "other"), ("quantity", "NaN")):
            self.sql("UPDATE orders SET " + field + "=?", (value,))
            self.invalid(self.path)
            self.sql("UPDATE orders SET mode='paper',side='buy',venue='paper',"
                     "symbol='BTC/GBP',base_asset='BTC',quote_asset='GBP',quantity='1'")
        for qty in ("0", "-1", "Infinity", "bad", "0.10000000000000000000000000001"):
            self.sql("UPDATE fills SET quantity=? WHERE fill_id='g'", (qty,))
            self.invalid(self.path)
        self.sql("UPDATE fills SET quantity='0.1', quote_asset='other'")
        self.invalid(self.path)
