"""Run a time-bounded paper trial on a new ledger. Never targets an installed service."""
import argparse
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
            return fetch(port, route)
        except OSError:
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


def run(args, folder, log):
    engine = folder / "ballast-engine"
    shutil.copy2(ROOT / "engine/target/release/ballast-engine", engine)
    config = folder / "config"
    config.mkdir()
    for name in ("risk", "fees", "fx", "agent", "allowlist"):
        shutil.copy2(ROOT / f"config/{name}.example.yaml", config)
    db = folder / "trial.sqlite"
    command = lambda *argv: [str(engine), *argv, "--db", str(db)]
    options = dict(cwd=folder, env=ENV, stderr=log)
    info = dict(head=subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip(),
                sha256=hashlib.sha256(engine.read_bytes()).hexdigest(), seconds=args.seconds)
    model = daemon = None
    errors = []
    try:
        if args.adapter:
            adapter = args.adapter.resolve(strict=True)
            port = available_port()
            model = subprocess.Popen([sys.executable, str(ROOT / "research/context/serve.py"),
                                      "--adapter", str(adapter), "--port", str(port)], stdout=log, **options)
            wait_for(model, port, "v1/models")
            info.update(adapter_sha256=hashlib.sha256((adapter / "adapters.safetensors").read_bytes()).hexdigest(),
                        model_pid=model.pid)
            path = config / "agent.example.yaml"
            prefix = path.read_text().split("local_context:")[0]
            path.write_text(prefix + f"""local_context: true
local_providers:
  - kind: openai
    base_url: "http://127.0.0.1:{port}/v1"
    model: "ballast-context-pilot"
""")
            subprocess.run([engine, "benchmark-context"], stdout=log, check=True, **options)
        subprocess.run(command("clear", "--reason", "Isolated paper validation on new fixture"),
                       check=True, stdout=log, **options)
        subprocess.run(command("set-autonomy", "--enabled", "true"), check=True, stdout=log, **options)
        port = available_port()
        daemon = subprocess.Popen(command("run", "--symbols", "BTC/GBP,ETH/GBP",
                                           "--health-bind", f"127.0.0.1:{port}", "--report-dir", "reports"),
                                  stdout=log, **options)
        wait_for(daemon, port, "health")
        clock = time.monotonic()
        start = dt.datetime.now(dt.timezone.utc)
        info.update(daemon_pid=daemon.pid, health_port=port, started=start.isoformat(),
                    due=(start + dt.timedelta(seconds=args.seconds)).isoformat())
        (folder / "trial.json").write_text(json.dumps(info, indent=2))
        seen_quotes = seen_model = False
        samples = usable = 0
        previous = None
        last = clock
        with (folder / "samples.jsonl").open("w") as output:
            while True:
                if daemon.poll() is not None or (model and model.poll() is not None):
                    raise RuntimeError("Unexpected process exit")
                now = time.monotonic()
                elapsed = now - clock
                health = fetch(port, "health")
                telemetry = fetch(port, "telemetry")
                brain = telemetry.get("agent_brain") or {}
                local = brain.get("local_model") or {}
                valid = local.get("mode") == "local" and not local.get("error")
                seen_model |= valid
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
                print(json.dumps(dict(seconds=round(elapsed), health=health, model=local,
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
        if not seen_quotes or not info["decisions"] or (model and not seen_model):
            errors.append("missing quote, decision or model evidence")
        if elapsed >= 86400:
            if samples < 1400 or info["decisions"] < 1200:
                errors.append("incomplete daily coverage")
            if model and usable * 5 < samples * 4:
                errors.append("insufficient local model observations")
        info.update(issues=errors, elapsed_seconds=elapsed, quotes_seen=seen_quotes, model_seen=seen_model,
                    samples=samples, usable_model_samples=usable,
                    passed_24h=not errors and elapsed >= 86400)
        (folder / "result.json").write_text(json.dumps(info, indent=2))
        print(json.dumps(info), flush=True)
        return int(bool(errors))
    finally:
        try:
            finish(daemon)
        finally:
            finish(model)


def stop(signum, frame):
    raise SystemExit(128 + signum)


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, stop)
    parser = argparse.ArgumentParser()
    parser.add_argument("--adapter", type=Path)
    parser.add_argument("--seconds", type=int, default=86400)
    args = parser.parse_args()
    if args.seconds <= 0:
        parser.error("duration must be positive")
    parent = ROOT / "engine/target"
    folder = Path(tempfile.mkdtemp(prefix="paper-trial-", dir=parent))
    print(folder, flush=True)
    with (folder / "process.log").open("w") as log:
        sys.exit(run(args, folder, log))
