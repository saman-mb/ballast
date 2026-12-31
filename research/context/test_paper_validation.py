"""Offline trials with synthetic health samples and no child processes."""
import contextlib
import datetime as dt
import io
import json
from pathlib import Path
import runpy
import sqlite3
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch


SCRIPT = Path(__file__).resolve().parents[2] / "ops/paper_validation.py"


def interval(state, close=None, seconds=300):
    return dict(symbol="BTC/GBP", interval_seconds=seconds, history_bars=12,
                history_close_utc=close, evaluated_close_utc=close if state == "evaluated" else None,
                state=state, regime=None, last_outcome="no_setup" if state == "evaluated" else None)


class PaperValidationTests(unittest.TestCase):
    def trial(self, snapshots, *, startup=None, model=None, telemetry_failure=False, decisions=1, receipt=None):
        run = runpy.run_path(str(SCRIPT))["run"]
        daemon = SimpleNamespace(pid=42, poll=lambda: None, terminate=lambda: None,
                                 wait=lambda timeout: None, returncode=0)
        def fake_report(cmd, **options):
            if cmd[1] == "decision-report":
                self.assertIn("--from", cmd)
                self.assertIn("--until", cmd)
                recorded = []
                if receipt:
                    trial = json.loads((folder / "trial.json").read_text())
                    manifest = {"clock":"utc", "binary_sha256":trial["sha256"]}
                    manifest.update({k + "_sha256": v for k, v in trial["config_sha256"].items()})
                    if receipt == "drift":
                        manifest["risk_sha256"] = "changed"
                    recorded.append(dict(session_id="first", manifest=manifest, journal_fault=receipt == "fault"))
                json.dump(dict(decision_history_available=bool(recorded), intervals=[], strategies=[],
                               sessions=recorded, ledger_all_time={"fills": 0}), options["stdout"])
            if cmd[1] == "weekly-score":
                json.dump(dict(scheduled_full_weeks=0, complete_weeks=0, partial_weeks=1,
                               missing_weeks=0, invalid_weeks=0, execution_coverage="unverified"),
                          options["stdout"])

        processes = SimpleNamespace(check_output=lambda *a, **kw: "test",
                                    run=fake_report, Popen=lambda *a, **kw: daemon)
        elapsed = iter([0, *range(0, len(snapshots) * 60, 60)])
        clock = SimpleNamespace(monotonic=lambda: next(elapsed), sleep=lambda _: None)
        health = iter(snapshots)

        def fetch(port, route):
            if route == "health":
                return dict(mode="paper", status="ok", **next(health))
            tick = next(ticks)
            if tick == 0 and telemetry_failure:
                raise TimeoutError("telemetry unavailable")
            return dict(markets=[dict(bid="1", ask="2")] * 2,
                        updated_at_utc=str(tick), agent_brain=dict(
                            auto_steer_enabled=True, local_model=model or {"mode": "off"}))

        def fixture_file(source, target):
            if source.suffix == ".yaml":
                (target / source.name).write_bytes(source.name.encode())

        ticks = iter(range(len(snapshots)))
        with tempfile.TemporaryDirectory() as tmp, patch.dict(
            run.__globals__, subprocess=processes, time=clock, available_port=lambda: 1,
            fetch=fetch, wait_for=lambda *a: startup or {}, shutil=SimpleNamespace(copy2=fixture_file)
        ):
            folder = Path(tmp)
            (folder / "ballast-engine").write_bytes(b"fixture")
            with sqlite3.connect(folder / "trial.sqlite") as db:
                db.executescript("CREATE TABLE fills(id); CREATE TABLE context_decisions(id);")
                db.executemany("INSERT INTO context_decisions VALUES (?)", ((n,) for n in range(decisions)))
            stdout = io.StringIO()
            with contextlib.redirect_stdout(stdout):
                code = run(SimpleNamespace(seconds=60 * (len(snapshots) - 1)), folder, None)
            result = json.loads((folder / "result.json").read_text())
            self.assertEqual(json.loads(stdout.getvalue()), result)
            for name in ("decision-report", "weekly-score"):
                self.assertTrue(json.loads((folder / f"{name}.json").read_text()))
            self.assertEqual(result["review"]["calendar"]["complete_weeks"], 0)
            self.assertIsNone(result["review"]["scheduled_closes"])
            self.assertIsNone(result["review"]["stale_quote_closes"])
            self.assertIsNone(result["review"]["off_grid_closes"])
            samples = [json.loads(line) for line in (folder / "samples.jsonl").read_text().splitlines()]
            return code, result, samples

    def test_match_trial_to_the_ledger_after_the_last_health_sample(self):
        for receipt, verified, message in [
            ("matching", True, None),
            ("drift", False, "trial identity mismatch"),
            ("fault", True, "decision journal fault"),
        ]:
            with self.subTest(receipt=receipt):
                code, result, _ = self.trial([{"session_id":"first"}] * 2,
                    startup={"session_id":"first"}, receipt=receipt)
                self.assertEqual(result["trial_verified"], verified)
                self.assertEqual(code, int(message is not None))
                if message:
                    self.assertIn(message, result["issues"])

    def test_disposable_run_requires_the_same_session_binary_and_configs(self):
        check = runpy.run_path(str(SCRIPT))["verify_trial"]
        trial = dict(session_id="first", sha256="binary", config_sha256={"fees": "a", "fx": "b"})
        manifest = dict(clock="utc", binary_sha256="binary", fees_sha256="a", fx_sha256="b")
        session = dict(session_id="first", manifest=manifest, journal_fault=False)
        self.assertIsNone(check(trial, [], ["first"]))
        self.assertTrue(check(trial, [session], ["first"]))
        for sessions, observed in [
            ([session], ["first", "other"]),
            ([session, session], ["first"]),
            ([dict(session, session_id="other")], ["first"]),
            ([dict(session, manifest=dict(manifest, clock="event"))], ["first"]),
            ([dict(session, manifest=dict(manifest, binary_sha256="other"))], ["first"]),
            ([dict(session, manifest=dict(manifest, fees_sha256="changed"))], ["first"]),
            ([dict(session, manifest={"binary_sha256": "binary", "clock":"utc"})], ["first"]),
        ]:
            with self.subTest(sessions=sessions, observed=observed):
                self.assertFalse(check(trial, sessions, observed))

    def test_review_separates_physical_closes_from_strategy_checks(self):
        review = runpy.run_path(str(SCRIPT))["trial_review"]
        summary = dict(decision_history_available=True, ledger_all_time={
            "entry_signals": 1, "cost_refused": 1, "orders": 0, "fills": 0},
            sessions=[dict(journal_fault=False)],
            intervals=[dict(scheduled=4, missing=1, history_resets=1, missing_control_evaluations=1,
                            stale_quotes=2, off_grid=0,
                            dispositions=dict(evaluated=2, late=1))],
            strategies=[dict(outcomes=dict(other_interval=2)),
                        dict(outcomes=dict(warming_up=1, cost_refused=1))])
        score = dict(scheduled_full_weeks=0, complete_weeks=0, partial_weeks=1,
                     missing_weeks=0, invalid_weeks=0, execution_coverage="unverified")
        result = review(summary, score)
        self.assertEqual((result["scheduled_closes"], result["missing_closes"]), (4, 1))
        self.assertEqual(result["dispositions"], {"evaluated": 2, "late": 1})
        self.assertEqual(result["outcomes"], {"warming_up": 1, "cost_refused": 1})
        self.assertEqual(result["missing_control_evaluations"], 1)
        self.assertEqual(result["stale_quote_closes"], 2)
        self.assertEqual(result["off_grid_closes"], 0)
        self.assertEqual(result["paper_ledger"]["cost_refused"], 1)
        self.assertIsNone(result["entry_checks"])
        for i,row in enumerate(summary["strategies"]):
            row["entry_checks"] = dict(with_fresh_quote=1, proposals=i, priced_proposals=i,
                cost_refusals=i, other_refusals=0, ordered=0, filled=0, unreconciled=0)
        review_counts = review(summary, score)["entry_checks"]
        self.assertEqual(review_counts["with_fresh_quote"], 2)
        self.assertEqual(review_counts["cost_refusals"], 1)
        self.assertEqual(review_counts["filled"], 0)
        self.assertEqual(result["calendar"]["partial_weeks"], 1)
        summary["intervals"][0]["scheduled"] = None
        self.assertIsNone(review(summary, score)["scheduled_closes"])
        self.assertEqual(review(summary, score)["entry_checks"], review_counts)

    def test_weekly_dates_cover_touched_utc_dates_only(self):
        dates = runpy.run_path(str(SCRIPT))["review_dates"]
        a = dt.datetime(2026, 12, 31, 21, 15, tzinfo=dt.timezone.utc)
        b = dt.datetime(2027, 1, 1, tzinfo=dt.timezone.utc)
        self.assertEqual(dates(a, b), ("2026-12-31", "2027-01-01"))
        self.assertEqual(dates(a, b + dt.timedelta(microseconds=1)), ("2026-12-31", "2027-01-02"))

    def test_wait_for_health_requires_declared_session_before_measurement(self):
        wait = runpy.run_path(str(SCRIPT))["wait_for"]
        child = SimpleNamespace(poll=lambda: None)
        startup = dict(journal_fault=False, session_id=None, decision_intervals=[])
        replies = iter([{"status": "ok", "mode": "paper"}, startup, dict(startup, session_id="  "), dict(startup, session_id="ready")])
        with patch.dict(wait.__globals__, fetch=lambda *_: next(replies), time=SimpleNamespace(sleep=lambda _: None)):
            self.assertEqual(wait(child, 1, "health")["session_id"], "ready")
        health = dict(startup, journal_fault=True)
        with patch.dict(wait.__globals__, fetch=lambda *_: health):
            self.assertEqual(wait(child, 1, "health"), health)
        with patch.dict(wait.__globals__, fetch=lambda *_: startup, time=SimpleNamespace(sleep=lambda _: None)):
            with self.assertRaisesRegex(RuntimeError, "timeout"):
                wait(child, 1, "health")

    def test_fresh_quotes_do_not_imply_advancing_strategy_closes(self):
        cold = interval("history_only", "2026-12-31T04:00:00Z", 3600)

        def sample(close, session="A"):
            return dict(session_id=session, journal_fault=False,
                        decision_intervals=[interval("evaluated", close), cold])
        first = sample("2026-12-31T09:00:00Z")
        second = sample("2026-12-31T09:05:00Z")
        code, result, samples = self.trial([first, first, *([second] * 7),
                                            sample("2026-12-31T09:10:00Z", "B"), {}])
        self.assertEqual(code, 0)
        self.assertTrue(result["quotes_seen"])
        self.assertEqual(result["fills"], 0)
        self.assertFalse(result["passed_24h"])
        self.assertIn("decision_coverage", samples[0])
        coverage = [s["decision_coverage"] for s in samples]
        self.assertEqual([coverage[i]["intervals"][0]["progress"] for i in [0, 1, 2, 8, 9]],
                         ["evaluated", "evaluated", "advancing", "stuck", "evaluated"])
        self.assertEqual(coverage[2]["intervals"][1]["progress"], "history_only")
        self.assertEqual(coverage[2]["intervals"][0]["last_outcome"], "no_setup")
        summary = result["decision_coverage"]
        self.assertEqual(summary["session_ids"], ["A", "B"])
        self.assertEqual(summary["missing_samples"], 1)
        self.assertEqual(summary["observations"]["advancing"], 1)
        self.assertGreaterEqual(summary["observations"]["stuck"], 1)
        self.assertEqual(summary["latest"]["summary"], "missing")

    def test_journal_fault_fails_the_trial_even_if_it_recovers(self):
        for startup, sample in [({"journal_fault": True}, {}), ({}, {"journal_fault": True}),
                                ({}, {"decision_intervals": [interval("journal_fault")]})]:
            with self.subTest(startup=startup, sample=sample):
                code, result, samples = self.trial([sample, {}], startup=startup)
                self.assertEqual(code, 1)
                self.assertIn("decision journal fault", result["issues"])
                self.assertTrue(result["decision_coverage"]["journal_fault_seen"])
                self.assertEqual(len(samples), 2)

    def test_legacy_health_does_not_weaken_model_checks(self):
        code, result, _ = self.trial([{}, {}], model={"mode": "off", "error": "failed"})
        self.assertEqual(code, 1)
        self.assertTrue(result["model_seen"])
        self.assertIn("unexpected local model activity in model-free trial", result["issues"])
        self.assertIn("decision_coverage", result)
        self.assertEqual(result["decision_coverage"]["missing_samples"], 2)

    def test_legacy_daily_score_and_missing_strategy_evidence_are_separate(self):
        code, result, _ = self.trial([{}] * 1441, decisions=1200)
        self.assertEqual(code, 0)
        self.assertTrue(result["passed_24h"])
        self.assertEqual(result["decision_coverage"]["missing_samples"], 1441)
        self.assertEqual(result["decision_coverage"]["observations"], {})

    def test_initial_session_and_later_session_are_both_recorded(self):
        code, result, _ = self.trial([{"session_id": "next"}, {}], startup={"session_id": "first"})
        self.assertEqual(code, 0)
        self.assertEqual(result["decision_coverage"]["session_ids"], ["first", "next"])
        self.assertIsNone(result["trial_verified"])
        self.assertTrue(result["trial_id"])
        self.assertEqual(set(result["config_sha256"]), {"risk", "fees", "allowlist", "fx", "agent"})

    def test_failed_model_observation_keeps_health_samples_but_fails_trial(self):
        overdue = interval("overdue", "2026-12-31T04:00:00Z", 3600)
        health = dict(session_id="A", decision_intervals=[overdue])
        code, result, samples = self.trial([health, health], telemetry_failure=True)
        self.assertEqual(code, 1)
        self.assertIn([0, "telemetry unavailable"], result["issues"])
        self.assertEqual(len(samples), 2)
        self.assertEqual(result["decision_coverage"]["observations"], {"overdue": 2})
        self.assertIn("overdue", result["decision_coverage"]["latest"]["summary"])
        self.assertTrue(result["quotes_seen"])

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
