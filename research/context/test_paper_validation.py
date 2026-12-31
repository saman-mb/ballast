"""The retired adapter must fail before a paper ledger or process is created."""
from pathlib import Path
import subprocess
import sys
import unittest


class PaperValidationTests(unittest.TestCase):
    def test_retired_adapter_fails_before_startup(self):
        script = Path(__file__).resolve().parents[2] / "ops/paper_validation.py"
        result = subprocess.run(
            [sys.executable, str(script), "--adapter", "unused", "--seconds", "1"],
            capture_output=True, text=True, timeout=10,
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn("--adapter", result.stderr)
        self.assertEqual(result.stdout, "")
