"""The retired adapter must fail before a paper ledger or process is created."""
from pathlib import Path
import runpy
import subprocess
import sys
import unittest


SCRIPT = Path(__file__).resolve().parents[2] / "ops/paper_validation.py"


class PaperValidationTests(unittest.TestCase):
    def test_paper_only_requires_explicitly_disabled_model(self):
        is_off = runpy.run_path(str(SCRIPT))["model_is_off"]
        self.assertTrue(is_off({"mode": "off", "error": None}))
        for mode in ("fallback", "pending", "local", "idle", "abstain", None):
            with self.subTest(mode=mode):
                self.assertFalse(is_off({"mode": mode}))
        self.assertFalse(is_off({}))
        self.assertFalse(is_off({"mode": "off", "error": "unexpected"}))

    def test_retired_adapter_fails_before_startup(self):
        result = subprocess.run(
            [sys.executable, str(SCRIPT), "--adapter", "unused", "--seconds", "1"],
            capture_output=True, text=True, timeout=10,
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn("--adapter", result.stderr)
        self.assertEqual(result.stdout, "")
