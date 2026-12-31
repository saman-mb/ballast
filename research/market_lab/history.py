"""Pinned Kraken GBP OHLCVT observations for offline research, without gap filling."""
from collections import Counter
import csv
from datetime import date
import io
import json
import math
from pathlib import Path
from tempfile import NamedTemporaryFile
import zipfile

from research.history import fetch as source


RELEASE = json.loads((source.HERE / "manifest.json").read_text())["kraken_manifest"]
FIRST, LAST = ((date.fromisoformat(RELEASE["coverage"][key]) - date(1970, 1, 1)).days
               for key in ("start", "end"))
INDEX = json.loads(Path(__file__).with_name("archive.json").read_text())
SYMBOLS = INDEX["symbols"]
PINS = INDEX["sha256"]
MAX_BYTES = 8 * 1024 * 1024
INTERVALS = (60, 1440)


def _members(symbols, minutes):
    if minutes not in INTERVALS or not symbols:
        raise ValueError("Expected hourly or daily history for at least one market")
    names = {}
    for pair, stem in symbols.items():
        if pair not in SYMBOLS or stem != SYMBOLS[pair]:
            raise ValueError(f"Unknown Kraken GBP market or archive name for {pair}")
        name = f"{stem}_{minutes}.csv"
        if name not in PINS:
            raise ValueError(f"Unpinned archive member: {name}")
        names[pair] = name
    return names


def _cached(path):
    with path.open("rb") as file:
        raw = file.read(MAX_BYTES + 1)
    if len(raw) > MAX_BYTES:
        raise ValueError(f"Oversized cache file: {path.name}")
    source.verify(raw, PINS[path.name])
    return raw


def _read(archive, name, limit):
    info = archive.getinfo(name)
    if max(info.file_size, info.compress_size) > limit:
        raise ValueError(f"Oversized archive member: {name}")
    return archive.read(info)


def fetch(folder: Path, symbols: dict[str, str]) -> None:
    """Fetch only missing members and fail closed on changed archive or cache bytes."""
    missing = []
    for minutes in INTERVALS:
        for name in _members(symbols, minutes).values():
            if (folder / name).exists():
                _cached(folder / name)
            else:
                missing.append(name)
    if not missing:
        return

    with zipfile.ZipFile(source.Archive(source.PARTS)) as archive:
        counts = Counter(archive.namelist())
        for name in ["MANIFEST.json", *missing]:
            if counts[name] != 1:
                raise ValueError(f"Missing or ambiguous Kraken archive member: {name}")
        if json.loads(_read(archive, "MANIFEST.json", 65536)) != RELEASE:
            raise ValueError("Kraken release differs from the approved history manifest")
        folder.mkdir(parents=True, exist_ok=True, mode=0o700)
        for name in missing:
            raw = _read(archive, name, MAX_BYTES)
            source.verify(raw, PINS[name])
            temp = NamedTemporaryFile(dir=folder, delete=False)
            try:
                with temp:
                    temp.write(raw)
                Path(temp.name).replace(folder / name)
            finally:
                Path(temp.name).unlink(missing_ok=True)


def _rows(path, minutes):
    previous = -1
    raw = _cached(path)
    if not raw:
        raise ValueError(f"Empty history: {path.name}")
    for line, row in enumerate(csv.reader(io.StringIO(raw.decode("ascii"))), 1):
        try:
            stamp, op, high, low, close, volume, count = row
            stamp, count = int(stamp), int(count)
            op, high, low, close, volume = map(float, (op, high, low, close, volume))
        except ValueError as exc:
            raise ValueError(f"Invalid row in {path.name}:{line}") from exc
        if (stamp <= previous or stamp % (60 * minutes) or not FIRST <= stamp // 86400 <= LAST
                or not (0 < low <= op <= high < math.inf and low <= close <= high)
                or not 0 < volume < math.inf or count <= 0):
            raise ValueError(f"Invalid OHLCVT observation in {path.name}:{line}")
        previous = stamp
        yield stamp, op, high, low, close, volume, count


def load(folder: Path, symbols: dict[str, str], minutes: int) -> dict[str, list[tuple]]:
    """Return observed rows keyed by canonical pair, preserving UTC open seconds."""
    return {pair: list(_rows(folder / name, minutes))
            for pair, name in _members(symbols, minutes).items()}
