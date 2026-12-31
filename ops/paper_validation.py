"""Run a time-bounded paper trial on a new ledger. Never targets an installed service."""
import argparse
from collections import Counter
import datetime as dt
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
# Children need the local model cache and system paths. They use no model or broker keys.
ENV = {k: os.environ[k] for k in ("HOME", "PATH", "TMPDIR", "LANG") if k in os.environ}
ENV.update(BALLAST_MODE="paper", HF_HUB_OFFLINE="1")
HTTP = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def available_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def fetch(port, route):
    with HTTP.open(f"http://127.0.0.1:{port}/{route}", timeout=5) as response:
        return json.load(response)


def wait_for(child, port, route):
    for _ in range(90):
        if child.poll() is not None:
            raise RuntimeError("Child exited during startup")
        try:
            snapshot = fetch(port, route)
            # HTTP can bind before recovery and journal registration. Health
            # omits session_id until then. Never poll past a startup fault.
            if route != "health" or session_id(snapshot) or journal_fault(snapshot):
                return snapshot
        except OSError:
            pass
        time.sleep(1)
    raise RuntimeError("Startup timeout")


def finish(child):
    if child and child.poll() is None:
        child.terminate()
        try:
            child.wait(timeout=30)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()
            raise


def model_is_off(status):
    return status.get("mode") == "off" and not status.get("error")


def decision_rows(health):
    rows = health.get("decision_intervals")
    return [r for r in rows if isinstance(r, dict)] if isinstance(rows, list) else []


def journal_fault(health):
    return health.get("journal_fault") is True or any(
        row.get("state") == "journal_fault" for row in decision_rows(health))


def session_id(health):
    session = health.get("session_id")
    return session if isinstance(session, str) and session.strip() else None


def decision_sample(health, elapsed, previous):
    """Compare consecutive, same-session observations, never chart or model activity."""
    session = session_id(health)
    current = {}
    intervals = []
    for row in decision_rows(health):
        symbol, period = row.get("symbol"), row.get("interval_seconds")
        if not isinstance(symbol, str) or not symbol or type(period) is not int or period <= 0:
            continue
        progress = row.get("state")
        if progress == "evaluated":
            try:
                close = dt.datetime.fromisoformat(str(row.get("evaluated_close_utc")).replace("Z", "+00:00"))
            except ValueError:
                close = None
            if not close or not close.tzinfo:
                progress = "missing"
            elif session:
                key = (session, symbol, period)
                last, since = previous.get(key, (close, elapsed))
                if close > last:
                    progress = "advancing"
                    last, since = close, elapsed
                elif close < last or elapsed - since > period:
                    progress = "stuck"
                current[key] = (last, since)
        elif progress not in ("history_only", "overdue", "awaiting_history", "stale_quote", "journal_fault"):
            progress = "missing"
        intervals.append(dict(symbol=symbol, interval_seconds=period, progress=progress,
                              last_outcome=row.get("last_outcome"),
                              history_close_utc=row.get("history_close_utc"),
                              evaluated_close_utc=row.get("evaluated_close_utc")))
    previous.clear()
    previous.update(current)
    fault = journal_fault(health)
    summary = ", ".join(f"{r['symbol']} {r['interval_seconds']}s {r['progress']}" for r in intervals)
    return dict(session_id=session, journal_fault=fault or health.get("journal_fault"),
                summary="journal fault" if fault else summary or "missing", intervals=intervals)


def review_dates(start, due):
    """All UTC dates touched by the requested observation, excluding a midnight endpoint."""
    day = dt.timedelta(days=1)
    return (start.date().isoformat(),
            ((due - dt.timedelta(microseconds=1)).date() + day).isoformat())


def verify_trial(trial, recorded, observed):
    """Check this disposable run's identity independently of its market activity."""
    if not recorded:
        return None
    expected = trial["session_id"]
    if (not expected or observed != [expected] or len(recorded) != 1
            or recorded[0]["session_id"] != expected):
        return False
    manifest = recorded[0]["manifest"]
    return (manifest.get("clock") == "utc" and manifest.get("binary_sha256") == trial["sha256"]
            and all(manifest.get(name + "_sha256") == digest
                    for name, digest in trial["config_sha256"].items()))


def trial_review(decisions, score):
    """Keep the quote, close, strategy and ledger denominators separate."""
    intervals = decisions["intervals"]
    scheduled = bool(intervals) and all(row["scheduled"] is not None for row in intervals)
    dispositions, outcomes = Counter(), Counter()
    for row in intervals:
        dispositions.update(row["dispositions"])
    for row in decisions["strategies"]:
        outcomes.update(row["outcomes"])
    # Both controls see the same close. Only one may act on its interval.
    outcomes.pop("other_interval", None)
    checks = [row.get("entry_checks") for row in decisions["strategies"]]
    entry_checks = None
    if (checks or scheduled) and all(row is not None for row in checks):
        fields = ("with_fresh_quote", "proposals", "priced_proposals", "cost_refusals",
                  "other_refusals", "ordered", "filled", "unreconciled")
        entry_checks = {key: sum(row[key] for row in checks) for key in fields}
    return dict(
        entry_checks=entry_checks,
        decision_history_available=decisions["decision_history_available"],
        scheduled_closes=sum(row["scheduled"] for row in intervals) if scheduled else None,
        missing_closes=sum(row["missing"] for row in intervals) if scheduled else None,
        missing_control_evaluations=sum(row["missing_control_evaluations"] for row in intervals)
        if intervals else None,
        stale_quote_closes=sum(row["stale_quotes"] for row in intervals) if intervals else None,
        off_grid_closes=sum(row["off_grid"] for row in intervals) if intervals else None,
        history_resets=sum(row["history_resets"] for row in intervals) if intervals else None,
        dispositions=dispositions, outcomes=outcomes, paper_ledger=decisions["ledger_all_time"],
        calendar={key: score[key] for key in (
            "scheduled_full_weeks", "complete_weeks", "partial_weeks", "missing_weeks",
            "invalid_weeks", "execution_coverage")},
    )


def reports(command, options, folder, start, due):
    def export(name, *args):
        path = folder / f"{name}.json"
        with path.open("w") as output:
            subprocess.run(command(name, *args), check=True, stdout=output, **options)
        return json.loads(path.read_text())

    first, end = review_dates(start, due)
    decisions = export("decision-report", "--from", start.isoformat(), "--until", due.isoformat())
    score = export("weekly-score", "--start", first, "--end-exclusive", end)
    return trial_review(decisions, score)


def run(args, folder, log):
    engine = folder / "ballast-engine"
    shutil.copy2(ROOT / "engine/target/release/ballast-engine", engine)
    config = folder / "config"
    config.mkdir()
    config_sha256 = {}
    for name in ("risk", "fees", "fx", "agent", "allowlist"):
        shutil.copy2(ROOT / f"config/{name}.example.yaml", config)
        config_sha256[name] = hashlib.sha256((config / f"{name}.example.yaml").read_bytes()).hexdigest()
    db = folder / "trial.sqlite"
    command = lambda *argv: [str(engine), *argv, "--db", str(db)]
    options = dict(cwd=folder, env=ENV, stderr=log)
    info = dict(trial_id=folder.name, config_sha256=config_sha256,
                head=subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip(),
                sha256=hashlib.sha256(engine.read_bytes()).hexdigest(), seconds=args.seconds)
    daemon = None
    errors = []
    try:
        subprocess.run(command("clear", "--reason", "Isolated paper validation on new fixture"),
                       check=True, stdout=log, **options)
        subprocess.run(command("set-autonomy", "--enabled", "true"), check=True, stdout=log, **options)
        port = available_port()
        daemon = subprocess.Popen(command("run", "--symbols", "BTC/GBP,ETH/GBP",
                                           "--health-bind", f"127.0.0.1:{port}", "--report-dir", "reports"),
                                  stdout=log, **options)
        startup = wait_for(daemon, port, "health")
        fault_seen = journal_fault(startup)
        info["session_id"] = session_id(startup)
        closes = {}
        sessions = [info["session_id"]] if info["session_id"] else []
        observations = Counter()
        missing = 0
        clock = time.monotonic()
        start = dt.datetime.now(dt.timezone.utc)
        due = start + dt.timedelta(seconds=args.seconds)
        info.update(daemon_pid=daemon.pid, health_port=port, started=start.isoformat(),
                    due=due.isoformat())
        (folder / "trial.json").write_text(json.dumps(info, indent=2))
        seen_quotes = seen_model = False
        samples = usable = 0
        previous = None
        last = clock
        with (folder / "samples.jsonl").open("w") as output:
            while True:
                if daemon.poll() is not None:
                    raise RuntimeError("Unexpected process exit")
                now = time.monotonic()
                elapsed = now - clock
                health = fetch(port, "health")
                coverage = decision_sample(health, elapsed, closes)
                fault_seen |= coverage["journal_fault"] is True
                if coverage["session_id"] and coverage["session_id"] not in sessions:
                    sessions.append(coverage["session_id"])
                missing += int(not coverage["intervals"])
                observations.update(row["progress"] for row in coverage["intervals"])
                try:
                    telemetry = fetch(port, "telemetry")
                except (OSError, ValueError):
                    # Retain this health sample, but never pass a failed observation.
                    errors.append([round(elapsed), "telemetry unavailable"])
                    telemetry = {}
                brain = telemetry.get("agent_brain") or {}
                local = brain.get("local_model") or {}
                valid = local.get("mode") == "local" and not local.get("error")
                seen_model |= not model_is_off(local)
                if elapsed >= 120:
                    samples += 1
                    usable += int(valid)
                    current = telemetry.get("updated_at_utc")
                    if not brain.get("auto_steer_enabled") or not current or (current == previous and now - last > 5):
                        errors.append([round(elapsed), "no shadow telemetry progress"])
                    previous = current
                seen_quotes |= len(telemetry.get("markets", [])) == 2 and all(
                    m.get("bid") and m.get("ask") for m in telemetry["markets"])
                if health.get("mode") != "paper":
                    raise RuntimeError("Unexpected mode")
                if now - last > 100 or health["status"] in ("halt", "stuck") or (
                        elapsed > 120 and health["status"] != "ok"):
                    errors.append([round(elapsed), health["status"], round(now - last)])
                last = now
                print(json.dumps(dict(seconds=round(elapsed), health=health, model=local, decision_coverage=coverage,
                                      shadows=brain.get("auto_steer_enabled"))), file=output, flush=True)
                if elapsed >= args.seconds:
                    break
                time.sleep(min(60, args.seconds - elapsed))
        finish(daemon)
        if daemon.returncode:
            raise RuntimeError("Engine failed during shutdown")
        with sqlite3.connect(f"file:{db}?mode=ro", uri=True) as con:
            if con.execute("pragma integrity_check").fetchall() != [("ok",)] or con.execute("pragma foreign_key_check").fetchone():
                raise RuntimeError("Ledger integrity check failed")
            info["fills"] = con.execute("select count(*) from fills").fetchone()[0]
            info["decisions"] = con.execute("select count(*) from context_decisions").fetchone()[0]
        with (folder / "weekly.json").open("w") as output:
            subprocess.run(command("weekly-report"), check=True, stdout=output, **options)
        info["review"] = reports(command, options, folder, start, due)
        recorded = json.loads((folder / "decision-report.json").read_text())["sessions"]
        info["trial_verified"] = verify_trial(info, recorded, sessions)
        if info["trial_verified"] is False:
            errors.append("trial identity mismatch")
        fault_seen |= any(s["journal_fault"] for s in recorded)
        if not seen_quotes or not info["decisions"]:
            errors.append("missing quote or decision evidence")
        if elapsed >= 86400:
            if samples < 1400 or info["decisions"] < 1200:
                errors.append("incomplete daily coverage")
        if seen_model:
            errors.append("unexpected local model activity in model-free trial")
        if fault_seen:
            errors.append("decision journal fault")
        info["decision_coverage"] = dict(session_ids=sessions, observations=observations, missing_samples=missing,
                                         journal_fault_seen=fault_seen, latest=coverage)
        info.update(trial_kind="paper_only", issues=errors, elapsed_seconds=elapsed, quotes_seen=seen_quotes, model_seen=seen_model,
                    samples=samples, usable_model_samples=usable,
                    passed_24h=not errors and elapsed >= 86400)
        (folder / "result.json").write_text(json.dumps(info, indent=2))
        print(json.dumps(info), flush=True)
        return int(bool(errors))
    finally:
        finish(daemon)


def stop(signum, frame):
    raise SystemExit(128 + signum)


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, stop)
    parser = argparse.ArgumentParser(description="Run an isolated paper trial without a model adapter.")
    parser.add_argument("--seconds", type=int, default=86400)
    args = parser.parse_args()
    if args.seconds <= 0:
        parser.error("duration must be positive")
    parent = ROOT / "engine/target"
    folder = Path(tempfile.mkdtemp(prefix="paper-trial-", dir=parent))
    print(folder, flush=True)
    with (folder / "process.log").open("w") as log:
        sys.exit(run(args, folder, log))
