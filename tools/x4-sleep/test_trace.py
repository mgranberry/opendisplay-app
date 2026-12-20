"""Run with uv run --with bleak --with duckdb python -B test_trace.py."""
import argparse
import asyncio
import json
import struct
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import collect
from collect import Recorder, drain_trace, drain_with_retries


class Link:
    def __init__(self, pages):
        self.pages = iter(pages)
        self.requests = []

    async def start_notify(self, _, receive):
        self.receive = receive

    async def write_gatt_char(self, characteristic, request, response):
        self.requests.append(request)
        item = next(self.pages)
        if isinstance(item, Exception):
            raise item
        self.receive(characteristic, item)

    async def stop_notify(self, _):
        self.receive = None


def page(start, end, *, boot=17, first=2, start_ms=0, end_ms=200, now=200):
    header = struct.pack("<BBB5I", 0, 0xa4, 1, boot, first, start, end, now)
    row = struct.pack("<5I2i5I10H", start_ms, end_ms, 3000000, 3000300, 230, -7, 30,
                      5, 6, 2000000, 20000, 90, 3, 3, 2, 1, 0, 0, 1, 3870, 3870, 3870)
    return header + row


def empty_page(end, *, boot=17, first=0):
    return struct.pack("<BBB5I", 0, 0xa4, 1, boot, first, end, end, 200)


class TraceTest(unittest.IsolatedAsyncioTestCase):
    async def test_snapshot_and_initial_baseline_overwrite_excluded(self):
        with tempfile.TemporaryDirectory() as path:
            rec = Recorder(argparse.Namespace(output=Path(path), seed=1, pairs=1,
                                              firmware="test", address="test",
                                              trace=True))
            self.addCleanup(rec.db.close)
            link = Link([page(2, 4), page(3, 4)])
            await drain_trace(link, rec)
            self.assertEqual(link.requests[1], struct.pack("<BBBII", 0, 164, 1, 17, 3))
            # Initial pre-baseline history lost (first=2) is recorded in parquet `overwritten`
            # but does NOT mark the run partial because it predated our baseline.
            self.assertEqual(rec.in_run_overwritten, 0)
            self.assertEqual(rec.terminal_status(), ("complete", 0))
            rec.flush()
            rows = rec.db.read_parquet(str(rec.folder / "*.parquet"))
            self.assertEqual(rows.aggregate("sum(overwritten), min(min_lead_us), max(residual_ppm)").fetchall()[0],
                             (2, -7, 100))
            with self.assertRaises(ValueError):
                await drain_trace(Link([page(4, 5)[:-1]]), rec)
            self.assertEqual((rec.boot, rec.cursor), (17, 4))

    async def test_large_buffer_bounds_and_metadata(self):
        with tempfile.TemporaryDirectory() as path:
            rec = Recorder(argparse.Namespace(output=Path(path), seed=1, pairs=2,
                                              firmware="test", address="test",
                                              trace_at_end=True, scan_mode="active"))
            self.addCleanup(rec.db.close)
            self.assertEqual(rec.arms, ["scan", "scan", "scan", "scan"])
            meta = json.loads((rec.folder / "run.json").read_text())
            self.assertEqual(meta["scan_mode"], "active")
            self.assertIn("active scan", meta["scan_backend_notes"])
            self.assertEqual(meta["effective_drain_every_min"], 60)
            self.assertEqual(meta["max_trace_windows"], 256)
            # 256-window ring (first=0, end=256) is accepted; 257 is rejected.
            ok_page = page(255, 256, boot=19, first=0)
            rec.boot, rec.cursor = 19, 255
            await drain_trace(Link([ok_page]), rec)
            self.assertEqual(rec.cursor, 256)
            bad_page = page(256, 257, boot=19, first=0)
            with self.assertRaises(ValueError):
                await drain_trace(Link([bad_page]), rec)

    async def test_scan_only_and_zero_observation_trace_statuses(self):
        with tempfile.TemporaryDirectory() as path:
            # Scan-only (no trace requested) completes cleanly with 0 windows.
            scan_rec = Recorder(argparse.Namespace(output=Path(path) / "scan", seed=1, pairs=1,
                                                   firmware="test", address="test"))
            self.addCleanup(scan_rec.db.close)
            self.assertEqual(scan_rec.terminal_status(), ("complete", 0))

            # Trace requested, but all probes failed before any drain ran -> failed.
            no_probe_rec = Recorder(argparse.Namespace(output=Path(path) / "noprobe", seed=1, pairs=1,
                                                       firmware="test", address="test", trace=True))
            self.addCleanup(no_probe_rec.db.close)
            self.assertEqual(no_probe_rec.terminal_status(), ("failed", 1))

            # Trace requested, drain succeeded with 0 rows -> failed.
            empty_rec = Recorder(argparse.Namespace(output=Path(path) / "empty", seed=1, pairs=1,
                                                    firmware="test", address="test", trace=True))
            self.addCleanup(empty_rec.db.close)
            await drain_trace(Link([empty_page(0, boot=25, first=0)]), empty_rec)
            self.assertEqual(empty_rec.windows_captured, 0)
            self.assertEqual(empty_rec.terminal_status(), ("failed", 1))

    async def test_in_run_overwrite_and_reboot_mark_partial(self):
        with tempfile.TemporaryDirectory() as path:
            rec = Recorder(argparse.Namespace(output=Path(path) / "ow", seed=1, pairs=1,
                                              firmware="test", address="test", trace=True))
            self.addCleanup(rec.db.close)
            rec.boot, rec.cursor = 21, 10
            # Ring wrapped mid-run: oldest available is now 40, so 30 rows were overwritten.
            link = Link([page(40, 42, boot=21, first=40), page(41, 42, boot=21, first=40)])
            await drain_trace(link, rec)
            self.assertEqual((rec.boot, rec.cursor), (21, 42))
            self.assertEqual(rec.windows_captured, 2)
            self.assertEqual(rec.in_run_overwritten, 30)
            self.assertEqual(rec.terminal_status(), ("partial", 2))
            rec.flush()
            rows = rec.db.read_parquet(str(rec.folder / "*.parquet"))
            self.assertEqual(rows.aggregate("sum(overwritten)").fetchall()[0][0], 30)

            # Mid-run reboot (boot ID changes 21 -> 22) marks partial even with 0 overwritten.
            rb = Recorder(argparse.Namespace(output=Path(path) / "rb", seed=1, pairs=1,
                                             firmware="test", address="test", trace=True))
            self.addCleanup(rb.db.close)
            await drain_trace(Link([page(0, 1, boot=21, first=0)]), rb)
            self.assertEqual(rb.terminal_status(), ("complete", 0))
            await drain_trace(Link([page(0, 1, boot=22, first=0)]), rb)
            self.assertEqual(rb.reboots_detected, 1)
            self.assertEqual(rb.terminal_status(), ("partial", 2))

    async def test_truncated_first_download_after_long_run_marks_partial(self):
        with tempfile.TemporaryDirectory() as path:
            rec = Recorder(argparse.Namespace(output=Path(path), seed=1, pairs=18,
                                              firmware="test", address="test",
                                              trace_at_end=True, drain_every_min=0))
            self.addCleanup(rec.db.close)
            # Simulate a 3-hour run (10,800 s) where the 256-row ring wrapped at ~128 min
            # (7,680 s): first=105, end=361, oldest retained row starts at 3,120 s while now=10,800 s.
            rec.start -= 10_800.0
            first_page = page(105, 106, boot=77, first=105,
                              start_ms=3_120_000, end_ms=3_150_000, now=10_800_000)
            await drain_trace(Link([first_page]), rec)
            self.assertEqual(rec.windows_captured, 1)
            self.assertEqual(rec.in_run_overwritten, 105)
            self.assertEqual(rec.terminal_status(), ("partial", 2))

    async def test_rejects_non_multiple_drain_interval(self):
        with tempfile.TemporaryDirectory() as path:
            with self.assertRaises(ValueError):
                Recorder(argparse.Namespace(output=Path(path), seed=1, pairs=2,
                                            firmware="test", address="test",
                                            trace_at_end=True, drain_every_min=7))

    async def test_slow_periodic_drain_preserves_next_block_duration_and_distinct_ids(self):
        with tempfile.TemporaryDirectory() as path:
            rec = Recorder(argparse.Namespace(output=Path(path), seed=1, pairs=1,
                                              firmware="test", address="TEST",
                                              trace_at_end=True, drain_every_min=5))
            self.addCleanup(rec.db.close)

            class FakeDevice:
                address = "TEST"

            class FakeAdv:
                rssi = -60
                manufacturer_data = {}

            class FakeScanner:
                def __init__(self, cb, **_kw):
                    self.cb = cb
                    self._task = None

                async def _emit(self):
                    while True:
                        self.cb(FakeDevice(), FakeAdv())
                        await asyncio.sleep(0.002)

                async def start(self):
                    if self._task is None:
                        self._task = asyncio.create_task(self._emit())

                async def stop(self):
                    if self._task is not None:
                        self._task.cancel()
                        try:
                            await self._task
                        except asyncio.CancelledError:
                            pass
                        self._task = None

            class FakeClient:
                def __init__(self, _dev, **_kw):
                    self.services = []
                    self.is_connected = True

                async def __aenter__(self):
                    # Simulate a slow connection/drain exceeding a block duration.
                    await asyncio.sleep(0.06)
                    return self

                async def __aexit__(self, *_exc):
                    pass

            pages_per_drain = [
                Link([page(0, 1, boot=55, first=0)]),
                Link([page(1, 2, boot=55, first=0)]),
            ]
            drain_idx = 0

            async def fake_drain(_client, r):
                nonlocal drain_idx
                await drain_trace(pages_per_drain[drain_idx], r)
                drain_idx += 1

            with (
                mock.patch.object(collect, "BLOCK", 0.04),
                mock.patch.object(collect, "PROBE_AT", 0.01),
                mock.patch.object(collect, "make_scanner", lambda cb, _m: FakeScanner(cb)),
                mock.patch.object(collect, "BleakClient", FakeClient),
                mock.patch.object(collect, "drain_trace", fake_drain),
            ):
                await collect.experiment(rec)

            rec.flush()
            rows = rec.db.read_parquet(str(rec.folder / "*.parquet"))
            ends = rows.filter("event = 'block_end'").project("block_id, arm, duration_ms").fetchall()
            # 2 scan blocks (ids 0, 1) + 1 periodic_trace (id 2) + 1 final_trace (id 3).
            self.assertEqual([e[0] for e in ends], [0, 2, 1, 3])
            self.assertEqual([e[1] for e in ends], ["scan", "periodic_trace", "scan", "final_trace"])
            # Second scan block (after the 60ms slow periodic drain) must STILL get ~40ms exposure.
            self.assertGreaterEqual(ends[2][2], 35)
            self.assertEqual(rec.terminal_status(), ("complete", 0))

    async def test_failure_before_first_page(self):
        with tempfile.TemporaryDirectory() as path:
            rec = Recorder(argparse.Namespace(output=Path(path), seed=1, pairs=1,
                                              firmware="test", address="test",
                                              trace_at_end=True))
            self.addCleanup(rec.db.close)
            attempts = 0

            async def failing_attempt(_attempt):
                nonlocal attempts
                attempts += 1
                raise TimeoutError("discovery timed out")

            ok = await drain_with_retries(rec, failing_attempt, retries=3, retry_delay=0)
            self.assertFalse(ok)
            self.assertEqual(attempts, 3)
            self.assertEqual((rec.boot, rec.cursor, rec.windows_captured), (0, 0, 0))
            self.assertEqual(rec.terminal_status(), ("failed", 1))

    async def test_failure_after_partial_download_preserves_cursor_and_rows(self):
        with tempfile.TemporaryDirectory() as path:
            rec = Recorder(argparse.Namespace(output=Path(path), seed=1, pairs=1,
                                              firmware="test", address="test",
                                              trace_at_end=True))
            self.addCleanup(rec.db.close)

            async def partial_attempt(attempt):
                if attempt == 1:
                    link = Link([page(2, 4, boot=33, first=2), RuntimeError("link dropped")])
                else:
                    link = Link([RuntimeError("reconnect failed")])
                await drain_trace(link, rec)

            ok = await drain_with_retries(rec, partial_attempt, retries=2, retry_delay=0)
            self.assertFalse(ok)
            self.assertEqual((rec.boot, rec.cursor, rec.windows_captured), (33, 3, 1))
            self.assertEqual(rec.terminal_status(), ("partial", 2))
            rows = rec.db.read_parquet(str(rec.folder / "*.parquet"))
            window_seqs = rows.filter("event = 'window'").project("seq").fetchall()
            self.assertEqual(window_seqs, [(2,)])

    async def test_bounded_retry_recovers_after_partial_progress(self):
        with tempfile.TemporaryDirectory() as path:
            rec = Recorder(argparse.Namespace(output=Path(path), seed=1, pairs=1,
                                              firmware="test", address="test",
                                              trace_at_end=True))
            self.addCleanup(rec.db.close)
            links = [
                Link([page(2, 4, boot=44, first=2), RuntimeError("transient drop")]),
                Link([page(3, 4, boot=44, first=2)]),
            ]

            async def flaky_attempt(attempt):
                await drain_trace(links[attempt - 1], rec)

            ok = await drain_with_retries(rec, flaky_attempt, retries=3, retry_delay=0)
            self.assertTrue(ok)
            self.assertEqual((rec.boot, rec.cursor, rec.windows_captured), (44, 4, 2))
            # Second attempt resumed from cursor 3.
            self.assertEqual(links[1].requests[0], struct.pack("<BBBII", 0, 164, 1, 44, 3))
            self.assertEqual(rec.terminal_status(), ("complete", 0))


if __name__ == "__main__":
    unittest.main()
