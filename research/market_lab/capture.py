"""Finite, public Kraken observations for paper research. Replay never opens a network."""
import asyncio
from datetime import datetime, UTC
from decimal import Decimal
import hashlib
import inspect
import subprocess
import json
import math
import os
from pathlib import Path
import re
import time
import zlib

from .catalog import eligible

NS = 10**9
PHASES = {"rank": 240, "fill": 330, "mark": 420}
WINDOW = 20  # Snapshot acquisition and source age limit in this experiment.
RESULT = {"XBTGBP": "XXBTZGBP", "ETHGBP": "XETHZGBP", "XLMGBP": "XXLMZGBP"}
REST_OPEN, REST_STOP = 60, 230
REST_SPACING, REST_TIMEOUT = 2, 6
MAX_BODY = 256 * 1024
MAX_ROUND = 32 * 1024 * 1024


def _require(ok, message):
    if not ok:
        raise ValueError(message)


def _schedule(symbols, start, hours):
    _require(type(start) is int and start > 0 and start % 3600 == 0 and
             type(hours) is int and 1 <= hours <= 24, "Invalid UTC hour or duration")
    allowed = eligible()
    # Reserve room for hourly and daily requests on the same clock.
    capacity = (REST_STOP - REST_OPEN) // (2 * REST_SPACING)
    _require(isinstance(symbols, dict) and 0 < len(symbols) <= capacity and all(
        key in allowed and value == allowed[key] and re.fullmatch("[A-Z0-9]+GBP", value)
        for key, value in symbols.items()), "Invalid research symbol or REST alias")
    return range(start, start + 3600 * hours, 3600)


def _requests(symbols, at, start):
    frames = (60, 1440) if at == start or at % 86400 == 0 else (60,)
    return [(str(frame), symbol) for frame in frames for symbol in symbols]


def _now():
    return time.time_ns()


def _wait(until_ns):
    while (left := until_ns - _now()) > 0:
        time.sleep(left / NS)


def _download(pair, interval, timeout):
    # Bound the entire download, including DNS. No proxy, config, retries or redirects.
    _require(pair in eligible().values() and interval in (60, 1440), "Unexpected public query")
    data = subprocess.check_output([
        "curl", "--disable", "--noproxy", "*", "--silent", "--show-error",
        "--max-time", str(timeout), "--max-filesize", str(MAX_BODY),
        "--write-out", "%{http_code}", f"https://api.kraken.com/0/public/OHLC?pair={pair}&interval={interval}",
    ], timeout=timeout + 0.5, stderr=subprocess.PIPE)
    _require(3 <= len(data) <= MAX_BODY + 3, "Invalid OHLC response size")
    return int(data[-3:]), data[:-3].decode("utf-8")


def _collect_rest(write, symbols, at, start):
    due, stop = (at + REST_OPEN) * NS, (at + REST_STOP) * NS
    for phase, symbol in _requests(symbols, at, start):
        _wait(min(due, stop))
        sent = _now()
        raw, error = "", ""
        if sent >= stop:
            error = "REST window missed"
        else:
            due = sent + REST_SPACING * NS
            try:
                timeout = min(REST_TIMEOUT, (stop - sent) / NS)
                status, raw = _download(symbols[symbol], int(phase), timeout)
                if status != 200:
                    error = f"HTTP {status}"
            except (OSError, ValueError, subprocess.SubprocessError) as exc:
                error = f"{type(exc).__name__}: {exc}"[:200]
        write(dict(phase=phase, symbol=symbol, sent_ns=sent, received_ns=_now(),
                   raw=raw, error=error))


def _connector():
    from websockets.asyncio.client import connect
    _require("proxy" in inspect.signature(connect).parameters, "Use websockets >= 15")
    return connect


async def _collect_book(write, connect, symbols, at, phase):
    due = (at + PHASES[phase]) * NS
    _wait(due)
    sent = _now()
    remaining = (due + WINDOW * NS - sent) / NS

    def keep(t, raw="", error=""):
        write(dict(phase=phase, sent_ns=sent, received_ns=t, raw=raw, error=error))

    if remaining <= 0:
        keep(sent, error="snapshot window missed")
        return
    seen = set()
    try:
        async with asyncio.timeout(remaining):
            async with connect("wss://ws.kraken.com/v2", proxy=None, open_timeout=8,
                               close_timeout=1, max_size=16 * 1024) as ws:
                await ws.send(json.dumps(dict(method="subscribe", params=dict(
                    channel="book", depth=10, snapshot=True, symbol=list(symbols)))))
                for _ in range(2000):
                    raw = await ws.recv()
                    t = _now()
                    _require(isinstance(raw, str), "non-text WS message")
                    try:
                        item = json.loads(raw)
                    except ValueError:
                        keep(t, raw)
                        raise
                    if item.get("channel") == "heartbeat" or (
                        item.get("channel") == "book" and item.get("type") == "update"
                    ):
                        continue
                    keep(t, raw)
                    if item.get("channel") == "book" and item.get("type") == "snapshot":
                        seen.update(row["symbol"] for row in item["data"])
                        if set(symbols) <= seen:
                            return
                raise ValueError("WS frame limit")
    except Exception as exc:
        keep(_now(), error=f"{type(exc).__name__}: {exc}"[:200])


def _line(item):
    return (json.dumps(item, separators=(",", ":")) + "\n").encode()


def _private(path):
    return os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "wb")


def observe(folder: Path, symbols: dict[str, str], start: int, hours: int):
    """Run in the foreground and publish each complete UTC hour atomically."""
    hours_utc = _schedule(symbols, start, hours)
    created = _now()
    _require(created <= start * NS, "Observation must start before the first UTC hour")
    connect = _connector()
    manifest = _line(dict(version=1, symbols=symbols, start=start, hours=hours, created_ns=created))
    folder.mkdir(mode=0o700)
    with _private(folder/"manifest.json") as f:
        f.write(manifest)
    for at in hours_utc:
        part = folder / f"{at}.jsonl.part"
        digest = hashlib.sha256(manifest + _line(at))
        with _private(part) as out:
            def write(record):
                raw = _line(record)
                if out.tell() + len(raw) > MAX_ROUND - 256:
                    raise OSError("Round capacity exceeded")
                digest.update(raw)
                out.write(raw)
                out.flush()

            _collect_rest(write, symbols, at, start)
            for phase in PHASES:
                asyncio.run(_collect_book(write, connect, symbols, at, phase))
            out.write(_line(dict(at=at, sha256=digest.hexdigest())))
            out.flush()
            os.fsync(out.fileno())
        part.rename(folder / f"{at}.jsonl")


def _unique(pairs):
    result = dict(pairs)
    _require(len(result) == len(pairs), "duplicate JSON key")
    return result


def _manifest(folder, symbols):
    path = folder/"manifest.json"
    _require(path.is_file() and path.stat().st_size <= 4096, "Missing or oversized manifest")
    raw = path.read_bytes()
    doc = json.loads(raw, object_pairs_hook=_unique)
    _require(isinstance(doc, dict) and set(doc) == {
        "version", "symbols", "start", "hours", "created_ns"
    } and type(doc["version"]) is int and doc["version"] == 1 and
        doc["symbols"] == symbols, "Manifest mismatch")
    times = _schedule(symbols, doc["start"], doc["hours"])
    _require(type(doc["created_ns"]) is int and
             0 < doc["created_ns"] <= times.start * NS, "Invalid run origin")
    return raw, times, doc["symbols"]


def _records(folder, manifest, at):
    path = folder/f"{at}.jsonl"
    _require(path.is_file() and path.stat().st_size <= MAX_ROUND, "Missing or oversized round")
    lines = path.read_bytes().splitlines(keepends=True)
    digest = hashlib.sha256(manifest + _line(at))
    for line in lines[:-1]:
        digest.update(line)
    _require(len(lines) > 1 and lines[-1] == _line(dict(at=at, sha256=digest.hexdigest())),
             "Invalid round digest")
    records = [json.loads(line, object_pairs_hook=_unique) for line in lines[:-1]]
    last = 0
    for r in records:
        _require(isinstance(r, dict) and type(r.get("sent_ns")) is int and
                 type(r.get("received_ns")) is int and r["received_ns"] >= r["sent_ns"] and
                 r["received_ns"] >= last and isinstance(r.get("raw"), str) and
                 isinstance(r.get("error"), str), "Invalid receipt chronology")
        last = r["received_ns"]
    return records


def validate_run(folder, symbols, start, hours, *, partial=False):
    """Verify identity and return a contiguous prefix of sealed rounds."""
    _schedule(symbols, start, hours)
    manifest, times, _ = _manifest(folder, symbols)
    _require((times.start, len(times)) == (start, hours), "Run duration or start mismatch")
    names = {p.name for p in folder.iterdir()}
    present = {name for name in names if name.endswith(".jsonl")}
    prefix = list(times[:len(present)])
    _require(present == {f"{at}.jsonl" for at in prefix} and
             (partial or len(prefix) == hours), "Missing or unexpected UTC hour")
    active = {name for name in names if name.endswith(".jsonl.part")}
    if active:
        _require(partial and len(prefix) < hours and
                 active == {f"{times[len(prefix)]}.jsonl.part"}, "Unexpected unsealed hour")
    for at in prefix:
        _records(folder, manifest, at)
    return prefix


def _decimal(token):
    _require(re.fullmatch(r"[0-9]+(?:\.[0-9]+)?", token), "invalid decimal")
    return Decimal(token)


def _candles(raw, pair, frame, at):
    payload = json.loads(raw, object_pairs_hook=_unique)
    _require(payload["error"] == [], f"Kraken REST error {payload['error']}"[:200])
    result = payload["result"]
    key = RESULT.get(pair, pair)
    _require(set(result) == {"last", key}, "Mismatched pair")
    step = frame * 60
    end = at // step * step
    _require(type(result["last"]) is int and result["last"] == end - step,
             "Latest closed candle not published")
    rows = result[key]
    _require(1 <= len(rows) <= 721, "Unexpected OHLC length")
    bars, prev = [], None
    for row in rows:
        stamp, op, hi, lo, cl, _, volume, count = row
        _require(type(stamp) is int and stamp % step == 0 and stamp <= end and
                 (prev is None or stamp == prev + step), "OHLC gap, future or duplicate")
        prev = stamp
        if stamp == end:
            continue  # Kraken appends the open interval.
        _require(all(isinstance(v, str) for v in (op, hi, lo, cl, volume)), "Invalid OHLC types")
        o, h, l, c, v = (float(_decimal(x)) for x in (op, hi, lo, cl, volume))
        _require(0 < l <= o <= h < math.inf and l <= c <= h and 0 <= v < math.inf and
                 type(count) is int and count >= 0 and (count > 0) == (v > 0), "Invalid OHLC row")
        if count:
            bars.append((stamp, o, h, l, c, v, count))
        else:
            _require(l == h, "Non-flat empty candle")
    _require(any(r[0] == end-step for r in rows), "Missing latest closed candle")
    return bars


def _timestamp(value):
    match = re.fullmatch(r"(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d)(?:\.(\d{1,9}))?Z", value)
    _require(match, "Invalid exchange timestamp")
    dt = datetime.fromisoformat(match[1]).replace(tzinfo=UTC)
    return int(dt.timestamp()) * NS + int((match[2] or "").ljust(9, "0"))


def _quote(row, t):
    source = _timestamp(row["timestamp"])
    _require(source <= t, "future book")
    _require(t - source <= WINDOW * NS, "stale book")
    digits = []
    for side in ("asks", "bids"):
        levels = row[side]
        _require(len(levels) == 10, "incomplete depth")
        prev = None
        for level in levels:
            price = level["price"]
            for x in (price, level["qty"]):
                _require(type(x) in (int, Decimal) and 0 < float(x) < math.inf,
                         "invalid numeric level")
                token = str(x) if type(x) is int else format(x, "f")
                digits.append(token.replace(".", "").lstrip("0"))
            if prev is not None:
                _require(price > prev if side == "asks" else price < prev, "unsorted levels")
            prev = price
    ask, bid = row["asks"][0], row["bids"][0]
    _require(bid["price"] < ask["price"], "crossed book")
    _require(type(row["checksum"]) is int and
             zlib.crc32("".join(digits).encode()) == row["checksum"], "invalid checksum")
    return dict(source_ns=source, received_ns=t, ask=float(ask["price"]), bid=float(bid["price"]),
                ask_qty=float(ask["qty"]), bid_qty=float(bid["qty"]))


BAD_DATA = (ValueError, TypeError, KeyError, ArithmeticError, AttributeError, IndexError)


def _book_phase(frames, phase, symbols, at, issues):
    due = (at + PHASES[phase]) * NS
    quotes, reasons = {}, {}
    subscribed, seen = set(), set()
    common = subscription_error = None
    online = False
    missing = "missing snapshot"
    for record in frames:
        t = record["received_ns"]
        if record["error"]:
            missing = record["error"]
            continue
        try:
            timely = due <= record["sent_ns"] <= t <= due+WINDOW*NS
            item = json.loads(record["raw"], parse_float=_decimal, object_pairs_hook=_unique)
            if item.get("channel") == "status":
                _require(timely and item["data"][0]["system"] == "online", "venue offline or late")
                online = True
            elif item.get("method") == "subscribe":
                if item["success"] is False:
                    subscription_error = f"subscription failed {item.get('error')}"[:200]
                    continue
                _require(timely and item["success"] is True, "late or invalid subscription")
                result = item["result"]
                symbol = result["symbol"]
                _require(symbol in symbols and result["channel"] == "book" and
                         result["depth"] == 10 and result["snapshot"] is True and
                         symbol not in subscribed, "invalid book acknowledgement")
                subscribed.add(symbol)
            else:
                _require(item["channel"] == "book" and item["type"] == "snapshot",
                         "unexpected WS frame")
                for entry in item["data"]:
                    symbol = entry["symbol"]
                    _require(symbol in symbols, "unrequested book")
                    try:
                        _require(timely, "late or premature snapshot")
                        _require(symbol not in seen, "duplicate snapshot")
                        seen.add(symbol)
                        quotes[symbol] = _quote(entry, t)
                    except BAD_DATA as exc:
                        reasons[symbol] = str(exc) or "invalid snapshot"
        except BAD_DATA as exc:
            common = str(exc) or "invalid WS data"
    # Ranking and liquidation are joint decisions, so all surviving quotes
    # must still be fresh when the last receipt in the sample arrives.
    end = min(max((r["received_ns"] for r in frames), default=due), due + WINDOW * NS)
    for symbol in symbols:
        why = common or reasons.get(symbol)
        if phase != "fill" and symbol in quotes and end - quotes[symbol]["source_ns"] > WINDOW * NS:
            why = why or "stale at common observation"
        if symbol not in subscribed:
            why = why or subscription_error
        if symbol not in quotes:
            why = why or missing
        if not online or symbol not in subscribed:
            why = why or "missing online or subscription confirmation"
        if why:
            quotes.pop(symbol, None)
            issues.append(dict(phase=phase, symbol=symbol, reason=why))
    return quotes


def load_round(folder: Path, symbols: dict[str, str], at: int):
    """Return closed occupied candles, isolated book snapshots and exclusions."""
    manifest, times, symbols = _manifest(folder, symbols)
    _require(type(at) is int and at in times, "UTC hour outside capture")
    rows = _records(folder, manifest, at)
    requests = _requests(symbols, at, times.start)
    frames = rows[len(requests):]
    _require([(r.get("phase"), r.get("symbol")) for r in rows[:len(requests)]] == requests and
             all(r.get("phase") in PHASES for r in frames), "Unexpected target sequence")
    bars, issues = {60: {}, 1440: {}}, []
    previous = 0
    for (phase, symbol), r in zip(requests, rows):
        try:
            _require(not r["error"], r["error"])
            sent = r["sent_ns"]
            _require((at + REST_OPEN) * NS <= sent and r["received_ns"] <= (at + REST_STOP) * NS,
                     "late REST response")
            _require(r["received_ns"] - sent <= REST_TIMEOUT*NS, "REST timeout")
            _require(sent >= previous + REST_SPACING * NS, "overlapping REST requests")
            previous = sent
            bars[int(phase)][symbol] = _candles(r["raw"], symbols[symbol], int(phase), at)
        except BAD_DATA as exc:
            issues.append(dict(phase=phase, symbol=symbol, reason=str(exc) or "invalid candle"))
    books = {p: _book_phase([r for r in frames if r["phase"] == p], p, symbols, at, issues)
             for p in PHASES}
    return bars, books, issues
