"""Offline checks for the pinned, sparse Kraken market-lab inputs."""
import hashlib
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import zipfile

from research.history import fetch as source
from research.market_lab import catalog, history


SYMBOLS = {"BTC/GBP": "XBTGBP", "DOGE/GBP": "XDGGBP"}
DAY = 1704067200
ROW = b"1704067200,2,3,1,2.5,10,2\n"
GAPPED = ROW + b"1704240000,3,4,2,2.5,12,5\n"


class MarketArchiveTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.folder = Path(tmp.name) / "cache"
        self.members = {f"{stem}_{interval}.csv": GAPPED
                        for stem in SYMBOLS.values() for interval in (60, 1440)}
        self.manifest = json.loads((source.HERE / "manifest.json").read_text())["kraken_manifest"]

    def archive(self, manifest=None):
        file = io.BytesIO()
        with zipfile.ZipFile(file, "w", zipfile.ZIP_DEFLATED) as archive:
            archive.writestr("MANIFEST.json", json.dumps(self.manifest if manifest is None else manifest))
            for name, payload in self.members.items():
                archive.writestr(name, payload)
        return patch.object(source, "Archive", return_value=file)

    def pins(self):
        return patch.dict(history.PINS, {name: hashlib.sha256(raw).hexdigest()
                                         for name, raw in self.members.items()})

    def test_selected_files_only_are_loaded_and_gaps_are_not_filled(self):
        with self.pins(), self.archive() as read:
            history.fetch(self.folder, SYMBOLS)
            read.assert_called_once_with(source.PARTS)
            self.assertEqual(set(self.members), {p.name for p in self.folder.iterdir()})
            history.fetch(self.folder, SYMBOLS)
            self.assertEqual(read.call_count, 1)
            for minutes in (60, 1440):
                rows = history.load(self.folder, SYMBOLS, minutes)
                self.assertEqual(rows, {pair: [(DAY, 2., 3., 1., 2.5, 10., 2),
                                              (DAY + 172800, 3., 4., 2., 2.5, 12., 5)]
                                        for pair in SYMBOLS})
            self.assertEqual(list(history.load(self.folder, {"DOGE/GBP": "XDGGBP"}, 60)), ["DOGE/GBP"])

    def test_rejects_replaced_archive_or_wrong_csv_before_installation(self):
        with self.pins():
            with self.archive({**self.manifest, "generated": "different"}), self.assertRaises(ValueError):
                history.fetch(self.folder, SYMBOLS)
            self.assertFalse(any(self.folder.glob("*.csv")))
            self.members["XBTGBP_60.csv"] = ROW
            with self.archive(), self.assertRaises(ValueError):
                history.fetch(self.folder, SYMBOLS)
            self.assertFalse((self.folder / "XBTGBP_60.csv").exists())

    def test_no_partial_install_if_a_required_member_is_absent(self):
        self.members.pop("XDGGBP_1440.csv")
        with self.pins(), self.archive(), self.assertRaisesRegex(ValueError, "XDGGBP_1440"):
            history.fetch(self.folder, SYMBOLS)
        self.assertFalse(any(self.folder.glob("*.csv")))

    def test_oversized_archive_member_and_local_file_are_rejected(self):
        with self.pins(), patch.object(history, "MAX_BYTES", len(GAPPED)-1), self.archive():
            with self.assertRaises(ValueError):
                history.fetch(self.folder, SYMBOLS)
            self.folder.mkdir(exist_ok=True)
            (self.folder / "XBTGBP_60.csv").write_bytes(GAPPED)
            with self.assertRaises(ValueError):
                history.load(self.folder, {"BTC/GBP": "XBTGBP"}, 60)

    def test_unpinned_pairs_substitutions_and_paths_fail_before_io(self):
        with patch.object(source, "Archive", side_effect=AssertionError):
            for symbols in ({}, {"AVAX/GBP": "AVAXGBP"}, {"BTC/GBP": "XDGGBP"},
                            {"DOGE/GBP": "../XDGGBP"}, {"XBT/GBP": "XBTGBP"}):
                with self.subTest(symbols=symbols), self.assertRaises(ValueError):
                    history.fetch(self.folder, symbols)
                with self.assertRaises(ValueError):
                    history.load(self.folder, symbols, 60)
            with self.assertRaises(ValueError):
                history.load(self.folder, SYMBOLS, 5)

    def test_corrupt_or_absent_cached_csv_never_yields_results(self):
        with self.pins(), self.archive():
            history.fetch(self.folder, SYMBOLS)
            file = self.folder / "XDGGBP_60.csv"
            file.write_bytes(ROW)
            with self.assertRaises(ValueError):
                history.load(self.folder, SYMBOLS, 60)
            file.unlink()
            with self.assertRaises(FileNotFoundError):
                history.load(self.folder, SYMBOLS, 60)

    def test_bad_rows_are_rejected_even_with_matching_digest(self):
        self.folder.mkdir()
        name = "XBTGBP_60.csv"
        for raw in (b"", ROW + ROW, GAPPED + ROW, ROW.replace(b"7200", b"7201"),
                    ROW.replace(b"1704067200", b"0"),
                    ROW.replace(b"1704067200", b"4102444800"),
                    ROW.replace(b",2,3,", b",4,3,"), ROW.replace(b",2.5,", b",0,"),
                    ROW.replace(b",1,", b",-1,"), ROW.replace(b",10,", b",nan,"),
                    ROW.replace(b",10,", b",-10,"), ROW.replace(b",3,", b",inf,"),
                    ROW.replace(b",2\n", b",0\n"), ROW + b"bad\n"):
            with self.subTest(raw=raw):
                self.members[name] = raw
                (self.folder / name).write_bytes(raw)
                with self.pins(), self.assertRaises(ValueError):
                    history.load(self.folder, {"BTC/GBP": "XBTGBP"}, 60)

    def test_hourly_control_pins_match_original_study(self):
        approved = json.loads((source.HERE / "manifest.json").read_text())["sha256"]
        for name in ("XBTGBP_60.csv", "ETHGBP_60.csv"):
            self.assertEqual(history.PINS[name], approved[name])
        self.assertEqual(history.SYMBOLS, catalog.eligible())
        self.assertEqual(len(history.PINS), 46)
        self.assertEqual(set(history.PINS),
                         {f"{stem}_{minutes}.csv" for stem in history.SYMBOLS.values()
                          for minutes in (60, 1440)})
