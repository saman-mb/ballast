"""Market recorder tests use a virtual clock and no network dependencies."""
import json
import tempfile
import unittest
from datetime import UTC, datetime
from pathlib import Path
from unittest.mock import patch

from research.market_lab import capture

H = 1_798_588_800  # UTC midnight
NS = 10**9
PAIR = {"DOGE/GBP": "XDGGBP"}


def candle(frame, end):
    step = frame * 60
    current = end // step * step
    rows = [[current - step * 2, "4", "6", "3", "5", "4.2", "8", 2],
            [current - step, "5", "5", "5", "5", "0", "0", 0],
            [current, "5", "5", "4", "4", "5", "1", 1]]
    return {"error": [], "result": {"last": current - step, "XDGGBP": rows}}


def snapshot(stamp):
    def levels(prices):
        return ",".join('{"price":%d.00,"qty":0.1000}' % p for p in prices)
    utc = datetime.fromtimestamp(stamp, UTC).strftime("%Y-%m-%dT%H:%M:%SZ")
    return ('{"channel":"book","type":"snapshot","data":[{"symbol":"DOGE/GBP",'
            '"timestamp":"%s","bids":[%s],"asks":[%s],"checksum":3317963610}]}'
            % (utc, levels(range(100, 90, -1)), levels(range(101, 111))))


class Capture(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.folder = Path(tmp.name) / "capture"
        self.now = H - 3610
        self.calls = []
        self.frame = snapshot
        self.candle = candle
        self.status = "online"
        for target, kwargs in [
            ("_now", dict(side_effect=lambda: round(self.now * NS))),
            ("_wait", dict(side_effect=self.wait)),
            ("_download", dict(side_effect=self.get)),
            ("_connector", dict(return_value=self.socket)),
        ]:
            p = patch.object(capture, target, **kwargs)
            p.start()
            self.addCleanup(p.stop)

    def wait(self, until_ns):
        self.now = max(self.now, until_ns / NS)

    def get(self, pair, interval, timeout):
        self.assertEqual(pair, "XDGGBP")
        self.calls.append((self.now, interval))
        return 200, json.dumps(self.candle(interval, int(self.now // 3600) * 3600))

    def socket(self, url, **kwargs):
        self.assertEqual(url, "wss://ws.kraken.com/v2")
        self.calls.append((self.now, "ws"))
        test = self

        class WS:
            async def __aenter__(self):
                return self

            async def __aexit__(self, *args):
                pass

            async def send(self, raw):
                params = json.loads(raw)["params"]
                test.assertEqual(params["symbol"], ["DOGE/GBP"])
                test.assertEqual(params["channel"], "book")
                test.assertEqual(params["depth"], 10)
                payload = test.frame(int(test.now))
                self.frames = [
                    json.dumps({"channel": "status", "data": [{"system": test.status}]}),
                    json.dumps({"method": "subscribe", "success": True,
                                "result": dict(params, symbol="DOGE/GBP")}),
                ]
                if payload is not None:
                    self.frames.append(payload)

            async def recv(self):
                if not self.frames:
                    raise TimeoutError("snapshot absent")
                return self.frames.pop(0)
        return WS()

    def run_once(self):
        capture.observe(self.folder, PAIR, H, 1)
        return capture.load_round(self.folder, PAIR, H)

    def test_schedule_decimal_checksum_and_finalized_prices(self):
        bars, books, issues = self.run_once()
        self.assertEqual(issues, [])
        self.assertEqual(self.calls, [(H+60, 60), (H+62, 1440), (H+240, "ws"),
                                      (H+330, "ws"), (H+420, "ws")])
        self.assertEqual(bars[60]["DOGE/GBP"], [(H-7200, 4, 6, 3, 5, 8, 2)])
        self.assertEqual(bars[1440]["DOGE/GBP"][0][0], H-172800)
        self.assertEqual(books["rank"]["DOGE/GBP"], dict(
            received_ns=(H+240)*NS, source_ns=(H+240)*NS, bid=100, ask=101,
            bid_qty=.1, ask_qty=.1))
        self.assertEqual(capture.validate_run(self.folder, PAIR, H, 1), [H])
        self.assertEqual(self.folder.stat().st_mode & 0o777, 0o700)
        self.assertTrue(all(p.stat().st_mode & 0o077 == 0 for p in self.folder.iterdir()))

    def test_previous_round_replays_during_next_partial_round(self):
        calls = []
        def get(frame, hour):
            if hour == H + 3600:
                calls.append(capture.validate_run(self.folder, PAIR, H, 2, partial=True))
                self.assertFalse(capture.load_round(self.folder, PAIR, H)[2])
                with self.assertRaises(ValueError):
                    capture.validate_run(self.folder, PAIR, H, 2)
            return candle(frame, hour)
        self.candle = get
        capture.observe(self.folder, PAIR, H, 2)
        self.assertEqual(calls, [[H]])
        self.assertEqual(capture.load_round(self.folder, PAIR, H+3600)[0][1440], {})

    def test_initial_and_midnight_refresh(self):
        capture.observe(self.folder, PAIR, H-3600, 2)
        daily = [n for n, frame in self.calls if frame == 1440]
        self.assertEqual(daily, [H-3600+62, H+62])

    def test_invalid_or_late_schedules_never_collect(self):
        for start, hours, symbols in [
            (H-7200, 1, PAIR), (H+1, 1, PAIR), (H, 0, PAIR), (H, 25, PAIR),
            (H, True, PAIR), (H, 1, {}), (H, 1, {"DOGE/GBP":"XBTGBP"}),
            (H, 1, {"DOGE/GBP":"XDGGBP&pair=foo"}),
        ]:
            with self.subTest(start=start, hours=hours, symbols=symbols):
                with self.assertRaises(ValueError):
                    capture.observe(self.folder, symbols, start, hours)
                self.assertFalse(self.folder.exists())
                self.assertFalse(self.calls)

    def test_wrong_inputs_and_edited_round_are_rejected(self):
        self.run_once()
        for args in [(PAIR, H+3600, 1), (PAIR, H, 2), ({"BTC/GBP":"XBTGBP"}, H, 1)]:
            with self.assertRaises(ValueError):
                capture.validate_run(self.folder, *args)
        path = self.folder / f"{H}.jsonl"
        path.write_bytes(path.read_bytes().replace(b'"rank"', b'"fill"'))
        with self.assertRaises(ValueError):
            capture.load_round(self.folder, PAIR, H)
        with self.assertRaises(ValueError):
            capture.validate_run(self.folder, PAIR, H, 1, partial=True)

    def test_reject_unusable_books_per_phase(self):
        def faulty(stamp):
            offset = stamp-H
            if offset == 240:
                return snapshot(stamp).replace("0.1000", "0.1")
            if offset == 330:
                return snapshot(stamp+1)
            return snapshot(stamp-21)
        self.frame = faulty
        _, books, issues = self.run_once()
        self.assertFalse(any(books.values()))
        for phase, reason in [("rank", "checksum"), ("fill", "future"), ("mark", "stale")]:
            self.assertTrue(any(r["phase"] == phase and reason in r["reason"] for r in issues))

    def test_offline_book_never_becomes_permitted(self):
        self.status = "maintenance"
        _, books, issues = self.run_once()
        self.assertFalse(any(books.values()))
        self.assertTrue(all("offline" in e["reason"] for e in issues))

    def test_no_snapshot_is_unavailable(self):
        self.frame = lambda _: None
        _, books, issues = self.run_once()
        self.assertFalse(any(books.values()))
        self.assertEqual({e["phase"] for e in issues}, {"rank", "fill", "mark"})

    def test_crossed_book_bad_price_and_incomplete_depth(self):
        def corrupt(stamp):
            before, after = {240: ("100.00", "101.00"), 330: ("110.00", "0.00"),
                             420: ('{"price":91.00,"qty":0.1000}', "")}[stamp-H]
            return snapshot(stamp).replace(before, after)
        self.frame = corrupt
        _, books, issues = self.run_once()
        self.assertFalse(any(books.values()))
        self.assertTrue(any("crossed" in e["reason"] for e in issues))

    def test_wrong_rest_pair_and_unfinalized_bars(self):
        def bad(frame, end):
            doc = candle(frame, end)
            result = doc["result"]
            if frame == 60:
                result["LTCGBP"] = result.pop("XDGGBP")
            else:
                result["last"] -= 86400
            return doc
        self.candle = bad
        bars, _, issues = self.run_once()
        self.assertEqual(bars, {60: {}, 1440: {}})
        self.assertEqual(len(issues), 2)

    def test_past_cutoff_excludes_attempt_and_prevents_catchup(self):
        def overrun(frame, end):
            self.now = H+231
            return candle(frame, end)
        self.candle = overrun
        bars, books, issues = self.run_once()
        self.assertEqual(bars, {60: {}, 1440: {}})
        self.assertNotIn(1440, [frame for _,frame in self.calls])
        self.assertTrue(books["rank"])
        self.assertEqual(len(issues), 2)

    def test_an_unsealed_or_out_of_schedule_file_cannot_count(self):
        self.run_once()
        (self.folder / f"{H+3600}.jsonl.part").write_bytes(b"")
        with self.assertRaises(ValueError):
            capture.validate_run(self.folder, PAIR, H, 1, partial=True)

    def test_malformed_native_data_stays_out(self):
        def bad(frame, end):
            doc = candle(frame, end)
            doc["result"]["XDGGBP"][0][2] = "1_0"
            return doc
        self.candle = bad
        self.frame = lambda t: snapshot(t).replace('"qty":0.1000', '"qty":1.000e-1')
        bars, books, issues = self.run_once()
        self.assertFalse(any(bars.values()))
        self.assertFalse(any(books.values()))
        self.assertEqual(len(issues), 5)

    def test_silent_late_request_records_are_excluded(self):
        def slow(*args):
            self.now += 7
            return self.get(*args)
        with patch.object(capture, "_download", side_effect=slow):
            bars, _, issues = self.run_once()
        self.assertFalse(any(bars.values()))
        self.assertEqual(len(issues), 2)

    def test_unavailable_pair_leaves_clean_books_and_records_failure(self):
        self.frame = lambda t: snapshot(t).replace("3317963610", "123")
        pairs = {"DOGE/GBP": "XDGGBP", "SOL/GBP": "SOLGBP"}
        stamp = (H+240)*NS
        def record(data):
            return dict(raw=data, error="", sent_ns=stamp, received_ns=stamp)
        frames = [record('{"channel":"status","data":[{"system":"online"}]}')]
        for symbol in reversed(pairs):
            frames.append(record(json.dumps(dict(method="subscribe", success=True, result=dict(
                channel="book", depth=10, snapshot=True, symbol=symbol)))))
            raw = self.frame(H+240) if symbol == "DOGE/GBP" else snapshot(H+240)
            frames.append(record(raw.replace("DOGE/GBP", symbol)))
        issues = []
        valid = capture._book_phase(frames, "rank", pairs, H, issues)
        self.assertEqual(list(valid), ["SOL/GBP"])
        self.assertEqual([i["symbol"] for i in issues], ["DOGE/GBP"])
        frames[-1]["received_ns"] += 21 * NS  # Only one symbol was late.
        issues = []
        valid = capture._book_phase(frames, "rank", pairs, H, issues)
        self.assertEqual(list(valid), ["SOL/GBP"])

    def test_ranking_rechecks_age_at_the_common_receipt(self):
        at = (H + 240) * NS
        old = snapshot(H + 221)
        def message(raw, seconds=0):
            return dict(raw=raw, error="", sent_ns=at, received_ns=at + seconds * NS)
        frames = [message('{"channel":"status","data":[{"system":"online"}]}'),
                  message(json.dumps(dict(method="subscribe", success=True, result=dict(
                      channel="book", depth=10, snapshot=True, symbol="DOGE/GBP")))),
                  message(old), message(snapshot(H+242).replace("DOGE/GBP", "SOL/GBP"), 2)]
        issues = []
        result = capture._book_phase(frames, "rank", {**PAIR, "SOL/GBP": "SOLGBP"}, H, issues)
        self.assertNotIn("DOGE/GBP", result)
        self.assertIn("stale", issues[0]["reason"])

    def test_download_errors_are_retained(self):
        with patch.object(capture, "_download", side_effect=[
            TimeoutError("network timeout"), (503, '{"error":["Unavailable"]}'),
        ]):
            bars, _, issues = self.run_once()
        self.assertFalse(any(bars.values()))
        self.assertIn("timeout", issues[0]["reason"])
        self.assertIn("503", issues[1]["reason"])
        self.assertIn("Unavailable", (self.folder/f"{H}.jsonl").read_text())

    def test_submicrosecond_future_timestamp_is_not_rounded_away(self):
        self.frame = lambda t: snapshot(t).replace('Z"', '.000000001Z"')
        _, books, issues = self.run_once()
        self.assertFalse(any(books.values()))
        self.assertTrue(all("future" in e["reason"] for e in issues))

    def test_replay_honors_rest_aliases(self):
        for alt, key in [("XBTGBP", "XXBTZGBP"), ("ETHGBP", "XETHZGBP"),
                         ("XLMGBP", "XXLMZGBP"), ("XDGGBP", "XDGGBP")]:
            payload = json.dumps(candle(60, H)).replace("XDGGBP", key)
            self.assertEqual(capture._candles(payload, alt, 60, H)[0][0], H-7200)

    def test_rejected_subscription_keeps_other_confirmed_pair_scorable(self):
        t = (H+240)*NS
        def record(payload):
            return dict(raw=payload, received_ns=t, sent_ns=t, error="")
        frames = [
            record('{"channel":"status","data":[{"system":"online"}]}'),
            record('{"method":"subscribe","success":false,"error":"market unavailable"}'),
            record(json.dumps(dict(method="subscribe", success=True, result=dict(
                channel="book", symbol="DOGE/GBP", snapshot=True, depth=10)))),
            record(snapshot(H+240)),
        ]
        issues = []
        quotes = capture._book_phase(frames, "rank", {**PAIR, "SOL/GBP":"SOLGBP"}, H, issues)
        self.assertEqual(list(quotes), ["DOGE/GBP"])
        self.assertEqual([i["symbol"] for i in issues], ["SOL/GBP"])
        self.assertIn("market unavailable", issues[0]["reason"])

    def test_creating_run_fails_on_existing_evidence(self):
        self.folder.mkdir()
        marker = self.folder / "manifest.json"
        marker.write_text("earlier")
        with self.assertRaises(FileExistsError):
            capture.observe(self.folder, PAIR, H, 1)
        self.assertEqual(marker.read_text(), "earlier")
        self.assertFalse(self.calls)

    def test_replay_requires_sealed_hour_and_verified_manifest(self):
        self.run_once()
        with self.assertRaises(ValueError):
            capture.load_round(self.folder, PAIR, H+3600)
        manifest = self.folder / "manifest.json"
        metadata = json.loads(manifest.read_bytes())
        metadata["created_ns"] -= 1
        manifest.write_text(json.dumps(metadata))
        with self.assertRaises(ValueError):
            capture.load_round(self.folder, PAIR, H)

    def test_malformed_pair_event_cannot_mark_another_pair(self):
        self.frame = lambda t: snapshot(t).replace("DOGE/GBP", "LTC/GBP")
        _, books, issues = self.run_once()
        self.assertFalse(any(books.values()))
        self.assertEqual(len(issues), 3)


class PublicHttp(unittest.TestCase):
    def test_rest_request_has_no_redirect_or_second_attempt(self):
        with patch("subprocess.check_output", return_value=b'{"redirect":"elsewhere"}302') as call:
            self.assertEqual(capture._download("XDGGBP", 60, 6)[0], 302)
        call.assert_called_once()
        cmd = call.call_args.args[0]
        self.assertEqual(cmd[0:2], ["curl", "--disable"])
        self.assertIn("--max-time", cmd)
        self.assertLessEqual(call.call_args.kwargs["timeout"], 7)
        self.assertIn("--max-filesize", cmd)
        self.assertNotIn("--location", cmd)
        self.assertNotIn("--retry", cmd)
        self.assertEqual(cmd[-1], "https://api.kraken.com/0/public/OHLC?pair=XDGGBP&interval=60")

    def test_oversized_http_body_is_unusable(self):
        with patch("subprocess.check_output", return_value=b"x" * (capture.MAX_BODY + 1) + b"200"):
            with self.assertRaises(ValueError):
                capture._download("XDGGBP", 60, 6)
