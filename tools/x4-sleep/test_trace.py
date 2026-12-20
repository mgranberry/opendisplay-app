"""Run with uv run --with bleak --with duckdb python -B test_trace.py."""
import argparse
import struct
import tempfile
import unittest
from pathlib import Path

from collect import Recorder, drain_trace


class Link:
    def __init__(self, pages):
        self.pages = iter(pages)
        self.requests = []

    async def start_notify(self, _, receive):
        self.receive = receive

    async def write_gatt_char(self, characteristic, request, response):
        self.requests.append(request)
        self.receive(characteristic, next(self.pages))

    async def stop_notify(self, _):
        self.receive = None


def page(start, end):
    header = struct.pack("<BBB5I", 0, 0xa4, 1, 17, 2, start, end, 200)
    row = struct.pack("<5I2i5I10H", 0, 200, 3000000, 3000300, 230, -7, 30,
                      5, 6, 2000000, 20000, 90, 3, 3, 2, 1, 0, 0, 1, 3870, 3870, 3870)
    return header + row


class TraceTest(unittest.IsolatedAsyncioTestCase):
    async def test_snapshot(self):
        with tempfile.TemporaryDirectory() as path:
            rec = Recorder(argparse.Namespace(output=Path(path), seed=1, pairs=1,
                                              firmware="test", address="test"))
            self.addCleanup(rec.db.close)
            link = Link([page(2, 4), page(3, 4)])
            await drain_trace(link, rec)
            self.assertEqual(link.requests[1], struct.pack("<BBBII", 0, 164, 1, 17, 3))
            rec.flush()
            rows = rec.db.read_parquet(str(rec.folder / "*.parquet"))
            self.assertEqual(rows.aggregate("sum(overwritten), min(min_lead_us), max(residual_ppm)").fetchall()[0],
                             (2, -7, 100))
            with self.assertRaises(ValueError):
                await drain_trace(Link([page(4, 5)[:-1]]), rec)
            self.assertEqual((rec.boot, rec.cursor), (17, 4))

    async def test_large_buffer_bounds(self):
        with tempfile.TemporaryDirectory() as path:
            rec = Recorder(argparse.Namespace(output=Path(path), seed=1, pairs=2,
                                              firmware="test", address="test",
                                              trace_at_end=True))
            self.addCleanup(rec.db.close)
            self.assertEqual(rec.arms, ["scan", "scan", "scan", "scan"])
            # 1024-window ring (first=0, end=1024) is accepted; 1025 is rejected.
            ok_page = struct.pack("<BBB5I", 0, 0xa4, 1, 19, 0, 1023, 1024, 500) + struct.pack(
                "<5I2i5I10H", 0, 200, 3000000, 3000300, 230, -7, 30,
                5, 6, 2000000, 20000, 90, 3, 3, 2, 1, 0, 0, 1, 3870, 3870, 3870)
            rec.boot, rec.cursor = 19, 1023
            await drain_trace(Link([ok_page]), rec)
            self.assertEqual(rec.cursor, 1024)
            bad_page = struct.pack("<BBB5I", 0, 0xa4, 1, 19, 0, 1024, 1025, 500) + struct.pack(
                "<5I2i5I10H", 0, 200, 3000000, 3000300, 230, -7, 30,
                5, 6, 2000000, 20000, 90, 3, 3, 2, 1, 0, 0, 1, 3870, 3870, 3870)
            with self.assertRaises(ValueError):
                await drain_trace(Link([bad_page]), rec)


if __name__ == "__main__":
    unittest.main()
