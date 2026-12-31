import io
import unittest
import zipfile
from unittest.mock import patch

import fetch


class SourceTest(unittest.TestCase):
    def test_member_crosses_part_boundary(self):
        source = io.BytesIO()
        payload = b"one member" * 200
        with zipfile.ZipFile(source, "w", compression=zipfile.ZIP_DEFLATED) as archive:
            archive.writestr("test.csv", payload)
        raw = source.getvalue()
        parts = [raw[:40], raw[40:]]

        def read(index, offset, length):
            return parts[index][offset:offset + length]

        with patch.object(fetch, "request_part", read):
            with zipfile.ZipFile(fetch.Archive([len(p) for p in parts])) as remote:
                self.assertEqual(remote.read("test.csv"), payload)

    def test_refuse_full_download_and_corrupt_member(self):
        with self.assertRaises(ValueError):
            fetch.Archive([99_000_000]).read()
        with self.assertRaises(ValueError):
            fetch.verify(b"tampered", "0" * 64)


if __name__ == "__main__":
    unittest.main()
