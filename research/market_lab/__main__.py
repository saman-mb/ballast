"""Run from the repository root with python3 -m research.market_lab."""

import argparse
import json
import os
from datetime import datetime
from pathlib import Path

from . import capture, explorer, history, observed, study
from .catalog import FEE, MARKETS, SCOPES, SETTINGS, SLIPPAGE, eligible, select

START = "2022-01-01"
RECENT = "2025-10-01"
END = "2026-10-01"
CASES = (("1", 1), ("1.5", 1.5), ("2", 2), ("raw", 1), ("limited", 1), ("limited-2", 2))


def pools(scope, pairs):
    if pairs is not None:
        manual = select(scope, pairs)
        if not set(manual).intersection(eligible()):
            raise ValueError("No direct Kraken GBP market in the selected research pairs")
        return {"original": select("original"), "manual": manual}
    return {name: select(name) for name in SCOPES[: SCOPES.index(scope) + 1]}


def utc(value):
    when = datetime.fromisoformat(value)
    if not value.endswith("Z") or when.minute or when.second or when.microsecond:
        raise argparse.ArgumentTypeError("Choose an exact UTC hour ending in Z")
    return int(when.timestamp())


def save(path, data):
    payload = json.dumps(data, allow_nan=False, indent=2) + "\n"
    if path is None:
        print(payload, end="")
    else:
        with path.open("x", encoding="utf-8") as out:
            out.write(payload)


def backtest(folder, groups):
    pool = set().union(*groups.values())
    selected = {k: v for k, v in eligible().items() if k in pool}
    daily, hourly = [history.load(folder, selected, m) for m in (1440, 60)]
    results = {}
    for start in (START, RECENT):
        for case, multiple in CASES:
            key = start + "-" + case
            results[key] = study.historical(
                daily,
                hourly,
                groups,
                utc(start + "T00:00:00Z"),
                utc(END + "T00:00:00Z"),
                stress=multiple,
                diagnostic_unfiltered=case == "raw",
                limited=case.startswith("limited"),
            )
    return results


def main(args=None):
    parser = argparse.ArgumentParser(
        description="Study public GBP markets without changing trading permissions."
    )
    sub = parser.add_subparsers(dest="command", required=True)
    for name, description in (
        ("list", "Show candidate pairs and unavailable markets"),
        ("fetch", "Download verified Kraken price files"),
        ("backtest", "Run the frozen history and stress comparisons offline"),
        ("explore", "Create an offline HTML market picker from a verified archive"),
        ("observe", "Collect public prices for a finite UTC window"),
        ("paper", "Replay sealed observations through simulated portfolios"),
    ):
        cmd = sub.add_parser(name, help=description)
        if name != "list":
            cmd.add_argument("folder", type=Path)
        if name in ("list", "backtest", "paper"):
            cmd.add_argument("--scope", choices=SCOPES, default="broad")
        if name in ("backtest", "paper"):
            group = cmd.add_mutually_exclusive_group()
            group.add_argument(
                "--auto", action="store_true", help="Rank candidates across nested lists (default)"
            )
            group.add_argument(
                "--pairs", help="Restrict ranking to canonical pairs, e.g. SOL/GBP,XRP/GBP"
            )
            cmd.add_argument("--output", type=Path, help="New JSON file (default stdout)")
        if name in ("observe", "paper"):
            cmd.add_argument("--start", type=utc, required=True)
            cmd.add_argument("--hours", type=int, required=True)
        if name == "explore":
            cmd.add_argument("--output", type=Path, required=True, help="New offline HTML file")
            cmd.add_argument("--tape", type=Path, help="Include a completed public observation")
            cmd.add_argument("--start", type=utc)
            cmd.add_argument("--hours", type=int)
        if name == "paper":
            cmd.add_argument(
                "--partial", action="store_true", help="Inspect a sealed prefix while recording"
            )
    opts = parser.parse_args(args)
    try:
        if opts.command == "list":
            for s in select(opts.scope):
                print(s, MARKETS[s]["tier"], MARKETS[s].get("unavailable", "research only"), sep="\t")
        elif opts.command == "fetch":
            history.fetch(opts.folder, eligible())
        elif opts.command == "explore":
            fields = (opts.tape, opts.start, opts.hours)
            if any(x is not None for x in fields) and not all(x is not None for x in fields):
                parser.error("Supply --tape, --start, --hours together")
            data = explorer.build(opts.folder, *(utc(d + "T00:00:00Z") for d in (START, RECENT, END)))
            if opts.tape:
                paper = observed.compare(opts.tape, pools("broad", None), opts.start, opts.hours)
                data["sample"] = explorer.summary(paper)
            explorer.write(opts.output, data)
        elif opts.command == "observe":
            capture.observe(opts.folder, eligible(), opts.start, opts.hours)
        else:
            groups = pools(opts.scope, opts.pairs)
            if opts.command == "backtest":
                result = backtest(opts.folder, groups)
            else:
                result = observed.compare(
                    opts.folder, groups, opts.start, opts.hours, partial=opts.partial
                )
            save(
                opts.output,
                {
                    "experiment": opts.command,
                    "settings": SETTINGS,
                    "groups": groups,
                    "taker": FEE,
                    "slippage": SLIPPAGE,
                    "results": result,
                },
            )
    except (OSError, ValueError, ModuleNotFoundError) as exc:
        parser.error(str(exc))


if __name__ == "__main__":
    os.umask(0o077)
    main()
