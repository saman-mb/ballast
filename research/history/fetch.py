"""Read selected CSV members of Kraken's split ZIP without downloading whole parts."""
import hashlib
import io
import json
from pathlib import Path
import subprocess
import zipfile

BASE = "https://assets.kraken.com/marketing/institutions/Kraken_OHLCVT_Full.zip.part"
PARTS = [2097152000] * 4 + [1157945626]
NAMES = ["XBTGBP_5.csv", "XBTGBP_60.csv", "ETHGBP_5.csv", "ETHGBP_60.csv"]
HERE = Path(__file__).resolve().parent
CACHE = HERE.parents[1] / "engine" / "target" / "market-history"


def request_part(index, offset, length):
    end = offset + length - 1
    response = subprocess.check_output([
        "curl", "--fail", "--silent", "--show-error", "--max-time", "90",
        "--max-filesize", str(length), "--range", f"{offset}-{end}",
        "--write-out", "%{http_code}", f"{BASE}{index:02d}",
    ])
    if response[-3:] != b"206" or len(response) != length + 3:
        raise ValueError("Server did not honor the requested range")
    return response[:-3]


class Archive(io.RawIOBase):
    def __init__(self, sizes):
        self.sizes = sizes
        self.pos = 0

    def seekable(self):
        return True

    def seek(self, offset, whence=0):
        position = (0, self.pos, sum(self.sizes))[whence] + offset
        if position < 0:
            raise ValueError("Negative archive offset")
        self.pos = position
        return position

    def tell(self):
        return self.pos

    def read(self, size=-1):
        remaining = max(0, sum(self.sizes) - self.pos)
        count = remaining if size < 0 else min(size, remaining)
        if count > 16 * 1024 * 1024:
            raise ValueError("Refusing oversized range")
        offset = self.pos
        data = bytearray()
        for index, length in enumerate(self.sizes):
            if not count:
                break
            if offset >= length:
                offset -= length
                continue
            chunk = min(count, length - offset)
            data.extend(request_part(index, offset, chunk))
            offset = 0
            count -= chunk
        self.pos += len(data)
        return bytes(data)


def verify(data, expected):
    if hashlib.sha256(data).hexdigest() != expected:
        raise ValueError("Unexpected CSV digest. Review the upstream archive before updating pins.")


def main():
    pins = json.loads((HERE / "manifest.json").read_text())["sha256"]
    CACHE.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(Archive(PARTS)) as archive:
        for name in NAMES:
            if archive.getinfo(name).file_size > 64 * 1024 * 1024:
                raise ValueError("Refusing oversized ZIP member")
            data = archive.read(name)
            verify(data, pins[name])
            (CACHE / name).write_bytes(data)
            print(name, len(data), pins[name])


if __name__ == "__main__":
    main()
