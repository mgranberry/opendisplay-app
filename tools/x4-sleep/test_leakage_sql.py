"""Regression tests for tools/x4-sleep/leakage.sql single-image schedule decoding."""

import datetime as dt
import os
import pathlib
import tempfile
import unittest

import duckdb


SQL_PATH = pathlib.Path(__file__).resolve().parent / "leakage.sql"


def encode_leak_msd(step: int, arm_id: int, g7: int, g6: int, trans_s: int, boot_id: int) -> str:
    payload = bytes(
        [
            0x00,
            ord("L"),
            step & 0xFF,
            arm_id & 0xFF,
            g7 & 0xFF,
            g6 & 0xFF,
            trans_s & 0xFF,
            (trans_s >> 8) & 0xFF,
            (trans_s >> 16) & 0xFF,
            boot_id & 0xFF,
            (boot_id >> 8) & 0xFF,
            0x20,
            0x9A,
            0x01,
        ]
    )
    return payload.hex()


class LeakageSqlTests(unittest.TestCase):
    def test_scheduled_run_separates_repeated_controls_and_treatments_and_excludes_crossings(self):
        with tempfile.TemporaryDirectory() as tmp:
            parquet_path = pathlib.Path(tmp) / "events-0000.parquet"
            boot_id = 0x1234ABCD
            run_id = "synth-run-1"
            base_utc = dt.datetime(2026, 12, 20, 12, 0, 0, tzinfo=dt.timezone.utc)

            # Three 5-hour steps in ONE boot:
            #   step 0: control   (start=30 s,     slope = -10.0 mV/h)
            #   step 1: control   (start=18_030 s, slope = -8.0 mV/h)
            #   step 2: miso_up   (start=36_030 s, slope = -4.0 mV/h)
            steps = [
                (0, 0, 0x04, 0x04, 30, -10.0),
                (1, 0, 0x04, 0x04, 18_030, -8.0),
                (2, 1, 0x05, 0x04, 36_030, -4.0),
            ]
            rows = []
            # Advertisements carrying 'L' frames for each step.
            for idx, (step, arm_id, g7, g6, trans_s, _) in enumerate(steps):
                msd = encode_leak_msd(step, arm_id, g7, g6, trans_s, boot_id)
                rows.append(
                    (
                        run_id,
                        "leak-schedule-test",
                        base_utc + dt.timedelta(seconds=trans_s + 60),
                        (trans_s + 60) * 1000,
                        "advert",
                        msd,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                    )
                )

            # Synthetic 25-second refresh windows across all three 5-hour arms,
            # plus an unobserved pre-step-0 window and explicit crossing windows.
            seq = 1
            mv = 4100.0
            # Unobserved window before step 0 starts at 30 s (0..25 s).
            rows.append(
                (
                    run_id,
                    "leak-schedule-test",
                    base_utc + dt.timedelta(seconds=54_000),
                    25_000,
                    "window",
                    None,
                    boot_id,
                    seq,
                    54_000_000,
                    0,
                    25_000,
                    "refresh",
                    1,
                    int(round(mv)),
                )
            )
            seq += 1

            # Explicit window crossing the step 0 -> step 1 boundary (18_015..18_040 s).
            rows.append(
                (
                    run_id,
                    "leak-schedule-test",
                    base_utc + dt.timedelta(seconds=54_000),
                    18_040_000,
                    "window",
                    None,
                    boot_id,
                    seq,
                    54_000_000,
                    18_015_000,
                    18_040_000,
                    "refresh",
                    1,
                    3500,  # Wild outlier that would poison slopes if not excluded!
                )
            )
            seq += 1

            # Populate 5-minute-spaced 25-second refresh windows strictly inside each step.
            for step_idx, (step, _, _, _, trans_s, slope_mv_per_h) in enumerate(steps):
                start_s = trans_s + 600 if step_idx == 0 else trans_s + 60
                end_s = trans_s + 17_700
                cur_s = start_s
                step_base_mv = mv
                while cur_s + 25 <= end_s:
                    elapsed_h = (cur_s - start_s) / 3600.0
                    cur_mv = step_base_mv + slope_mv_per_h * elapsed_h
                    rows.append(
                        (
                            run_id,
                            "leak-schedule-test",
                            base_utc + dt.timedelta(seconds=54_000),
                            cur_s * 1000,
                            "window",
                            None,
                            boot_id,
                            seq,
                            54_000_000,
                            cur_s * 1000,
                            (cur_s + 25) * 1000,
                            "refresh",
                            1,
                            int(round(cur_mv)),
                        )
                    )
                    seq += 1
                    cur_s += 300
                mv = cur_mv

            con = duckdb.connect()
            con.execute(
                """
                CREATE TABLE ev (
                    run_id VARCHAR,
                    firmware VARCHAR,
                    host_utc TIMESTAMPTZ,
                    elapsed_ms BIGINT,
                    event VARCHAR,
                    msd_hex VARCHAR,
                    boot_id UINTEGER,
                    seq UINTEGER,
                    device_ms UINTEGER,
                    start_ms UINTEGER,
                    end_ms UINTEGER,
                    reason VARCHAR,
                    battery_count INTEGER,
                    battery_last_mv INTEGER
                )
                """
            )
            con.executemany(
                "INSERT INTO ev VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                rows,
            )
            con.execute(f"COPY ev TO '{parquet_path}' (FORMAT PARQUET)")

            old_cwd = os.getcwd()
            try:
                os.chdir(tmp)
                sql = SQL_PATH.read_text()
                statements = [s.strip() for s in sql.split(";") if s.strip()]
                results = []
                for stmt in statements:
                    cur = con.execute(stmt)
                    body = "\n".join(
                        line for line in stmt.splitlines()
                        if not line.lstrip().startswith("--")
                    ).lstrip()
                    if not body.upper().startswith("CREATE") and cur.description is not None:
                        results.append(cur.fetchall())
            finally:
                os.chdir(old_cwd)

            # Query 1 (segment summary) must include unobserved, transition, and all 3 steps.
            seg_rows = results[0]
            seg_arms = {(r[4], r[5]) for r in seg_rows}
            self.assertIn((None, "unobserved"), seg_arms)
            self.assertIn((None, "transition"), seg_arms)
            self.assertIn((0, "control"), seg_arms)
            self.assertIn((1, "control"), seg_arms)
            self.assertIn((2, "miso_up"), seg_arms)

            # Query 2 (slope summary) must report 3 separate slopes — never pooled —
            # matching -10.0, -8.0, and -4.0 mV/h closely.
            slope_rows = results[1]
            self.assertEqual(len(slope_rows), 3)
            by_step = {r[4]: (r[5], r[10]) for r in slope_rows}
            self.assertEqual(by_step[0][0], "control")
            self.assertEqual(by_step[1][0], "control")
            self.assertEqual(by_step[2][0], "miso_up")
            self.assertAlmostEqual(by_step[0][1], -10.0, delta=0.25)
            self.assertAlmostEqual(by_step[1][1], -8.0, delta=0.25)
            self.assertAlmostEqual(by_step[2][1], -4.0, delta=0.25)


if __name__ == "__main__":
    unittest.main()
