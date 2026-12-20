"""Regression tests for tools/x4-sleep/leakage.sql single-image schedule decoding."""

import datetime as dt
import os
import pathlib
import tempfile
import unittest

import duckdb


SQL_PATH = pathlib.Path(__file__).resolve().parent / "leakage.sql"
BASE_UTC = dt.datetime(2026, 12, 20, 12, 0, 0, tzinfo=dt.timezone.utc)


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


def make_advert(
    run_id: str,
    firmware: str,
    at_s: int,
    step: int,
    arm_id: int,
    g7: int,
    g6: int,
    trans_s: int,
    boot_id: int,
) -> tuple:
    return (
        run_id,
        firmware,
        BASE_UTC + dt.timedelta(seconds=at_s),
        at_s * 1000,
        "advert",
        encode_leak_msd(step, arm_id, g7, g6, trans_s, boot_id),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )


def make_window(
    run_id: str,
    firmware: str,
    boot_id: int,
    seq: int,
    download_s: int,
    start_ms: int,
    end_ms: int,
    mv: int,
) -> tuple:
    return (
        run_id,
        firmware,
        BASE_UTC + dt.timedelta(seconds=download_s),
        end_ms,
        "window",
        None,
        boot_id,
        seq,
        download_s * 1000,
        start_ms,
        end_ms,
        "refresh",
        1,
        mv,
    )


def run_leakage_sql(rows: list[tuple]) -> tuple[list[tuple], list[tuple]]:
    with tempfile.TemporaryDirectory() as tmp:
        parquet_path = pathlib.Path(tmp) / "events-0000.parquet"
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
                    line for line in stmt.splitlines() if not line.lstrip().startswith("--")
                ).lstrip()
                if not body.upper().startswith("CREATE") and cur.description is not None:
                    results.append(cur.fetchall())
        finally:
            os.chdir(old_cwd)
        return results[0], results[1]


def populate_step_windows(
    rows: list[tuple],
    run_id: str,
    firmware: str,
    boot_id: int,
    download_s: int,
    seq: int,
    trans_s: int,
    first_offset_s: int,
    slope_mv_per_h: float,
    start_mv: float,
) -> tuple[int, float]:
    start_s = trans_s + first_offset_s
    end_s = trans_s + 17_700
    cur_s = start_s
    cur_mv = start_mv
    while cur_s + 25 <= end_s:
        elapsed_h = (cur_s - start_s) / 3600.0
        cur_mv = start_mv + slope_mv_per_h * elapsed_h
        rows.append(
            make_window(
                run_id,
                firmware,
                boot_id,
                seq,
                download_s,
                cur_s * 1000,
                (cur_s + 25) * 1000,
                int(round(cur_mv)),
            )
        )
        seq += 1
        cur_s += 300
    return seq, cur_mv


class LeakageSqlTests(unittest.TestCase):
    def test_scheduled_run_separates_repeated_controls_and_treatments_and_excludes_crossings(self):
        boot_id = 0x1234ABCD
        run_id = "synth-run-1"
        fw = "leak-schedule-test"
        download_s = 54_000
        steps = [
            (0, 0, 0x04, 0x04, 30, -10.0),
            (1, 0, 0x04, 0x04, 18_030, -8.0),
            (2, 1, 0x05, 0x04, 36_030, -4.0),
        ]
        rows: list[tuple] = []
        for step, arm_id, g7, g6, trans_s, _ in steps:
            # Emit adverts near both the start and end of each 5-hour step.
            rows.append(make_advert(run_id, fw, trans_s + 60, step, arm_id, g7, g6, trans_s, boot_id))
            rows.append(make_advert(run_id, fw, trans_s + 17_940, step, arm_id, g7, g6, trans_s, boot_id))

        seq = 1
        mv = 4100.0
        # Unobserved pre-step-0 window (0..25 s).
        rows.append(make_window(run_id, fw, boot_id, seq, download_s, 0, 25_000, 4100))
        seq += 1
        # Boundary-crossing outlier window (18_015..18_040 s).
        rows.append(make_window(run_id, fw, boot_id, seq, download_s, 18_015_000, 18_040_000, 3500))
        seq += 1
        # Window inside the 1-second truncation guard of step 1 (18_030.5..18_055.5 s).
        rows.append(make_window(run_id, fw, boot_id, seq, download_s, 18_030_500, 18_055_500, 3500))
        seq += 1

        for idx, (_, _, _, _, trans_s, slope) in enumerate(steps):
            seq, mv = populate_step_windows(
                rows, run_id, fw, boot_id, download_s, seq, trans_s, 600 if idx == 0 else 60, slope, mv
            )

        seg_rows, slope_rows = run_leakage_sql(rows)
        seg_arms = {(r[4], r[5]) for r in seg_rows}
        self.assertIn((None, "unobserved"), seg_arms)
        self.assertIn((None, "transition"), seg_arms)
        self.assertIn((0, "control"), seg_arms)
        self.assertIn((1, "control"), seg_arms)
        self.assertIn((2, "miso_up"), seg_arms)

        self.assertEqual(len(slope_rows), 3)
        by_step = {r[4]: (r[5], r[10]) for r in slope_rows}
        self.assertEqual(by_step[0][0], "control")
        self.assertEqual(by_step[1][0], "control")
        self.assertEqual(by_step[2][0], "miso_up")
        self.assertAlmostEqual(by_step[0][1], -10.0, delta=0.25)
        self.assertAlmostEqual(by_step[1][1], -8.0, delta=0.25)
        self.assertAlmostEqual(by_step[2][1], -4.0, delta=0.25)

    def test_missing_trailing_and_intermediate_adverts_never_combine_arms(self):
        boot_id = 0x55AA1234
        run_id = "synth-missing-adverts"
        fw = "leak-schedule-test"
        download_s = 72_000
        # Step 0 observed, step 1 MISSED completely, step 2 observed, step 3 MISSED completely!
        rows: list[tuple] = [
            make_advert(run_id, fw, 90, 0, 0, 0x04, 0x04, 30, boot_id),
            make_advert(run_id, fw, 17_940, 0, 0, 0x04, 0x04, 30, boot_id),
            # Step 1 (18_030..36_030) has NO adverts!
            make_advert(run_id, fw, 36_090, 2, 1, 0x05, 0x04, 36_030, boot_id),
            make_advert(run_id, fw, 53_940, 2, 1, 0x05, 0x04, 36_030, boot_id),
            # Step 3 (54_030..72_030) has NO adverts!
        ]
        seq = 1
        mv = 4150.0
        for idx, (trans_s, slope) in enumerate(
            [(30, -10.0), (18_030, -2.0), (36_030, -4.0), (54_030, -15.0)]
        ):
            seq, mv = populate_step_windows(
                rows, run_id, fw, boot_id, download_s, seq, trans_s, 600 if idx == 0 else 60, slope, mv
            )

        seg_rows, slope_rows = run_leakage_sql(rows)
        seg_arms = {(r[4], r[5]) for r in seg_rows}
        # Step 0 must be ambiguous (step 1 skipped); step 3 windows must be unobserved (after step 2's last advert).
        self.assertIn((0, "ambiguous"), seg_arms)
        self.assertIn((None, "unobserved"), seg_arms)
        self.assertIn((2, "miso_up"), seg_arms)

        # ONLY step 2 produces a valid slope, and it must match -4.0 mV/h (uncontaminated by step 3's -15.0 mV/h)!
        self.assertEqual(len(slope_rows), 1)
        self.assertEqual(slope_rows[0][4], 2)
        self.assertEqual(slope_rows[0][5], "miso_up")
        self.assertAlmostEqual(slope_rows[0][10], -4.0, delta=0.25)

    def test_failed_gpio_pull_readback_excluded_from_slopes(self):
        boot_id = 0xCAFE0001
        run_id = "synth-pull-fail"
        fw = "leak-schedule-test"
        download_s = 36_000
        rows: list[tuple] = [
            # Step 0: valid control (g7=0x04, g6=0x04)
            make_advert(run_id, fw, 90, 0, 0, 0x04, 0x04, 30, boot_id),
            make_advert(run_id, fw, 17_940, 0, 0, 0x04, 0x04, 30, boot_id),
            # Step 1: arm_id=1 (miso_up), BUT gpio7_bits=0x04 (FUN_WPU failed to stick!)
            make_advert(run_id, fw, 18_090, 1, 1, 0x04, 0x04, 18_030, boot_id),
            make_advert(run_id, fw, 35_940, 1, 1, 0x04, 0x04, 18_030, boot_id),
        ]
        seq = 1
        mv = 4100.0
        seq, mv = populate_step_windows(rows, run_id, fw, boot_id, download_s, seq, 30, 600, -9.0, mv)
        seq, mv = populate_step_windows(rows, run_id, fw, boot_id, download_s, seq, 18_030, 60, -9.0, mv)

        seg_rows, slope_rows = run_leakage_sql(rows)
        seg_arms = {(r[4], r[5]) for r in seg_rows}
        self.assertIn((0, "control"), seg_arms)
        self.assertIn((1, "pull_mismatch"), seg_arms)
        # Only step 0 (control) may appear in slopes; failed step 1 must be suppressed.
        self.assertEqual(len(slope_rows), 1)
        self.assertEqual(slope_rows[0][4], 0)
        self.assertEqual(slope_rows[0][5], "control")
        self.assertAlmostEqual(slope_rows[0][10], -9.0, delta=0.25)

    def test_scheduled_firmware_without_any_adverts_marked_unobserved(self):
        boot_id = 0xBEEF0002
        run_id = "synth-no-adverts"
        fw = "leak-schedule-cardout"
        download_s = 18_000
        rows: list[tuple] = []
        populate_step_windows(rows, run_id, fw, boot_id, download_s, 1, 30, 600, -8.5, 4100.0)

        seg_rows, slope_rows = run_leakage_sql(rows)
        seg_arms = {(r[4], r[5]) for r in seg_rows}
        self.assertEqual(seg_arms, {(None, "unobserved")})
        self.assertEqual(slope_rows, [])

    def test_sleep_pull_and_input_enable_mismatches_flagged_and_excluded(self):
        boot_id = 0xAA551122
        run_id = "synth-pad-config"
        fw = "leak-schedule-test"
        download_s = 54_000
        rows: list[tuple] = [
            # Step 0: miso_up with SLP_SEL=1 (0x08) but MCU_WPU=0 / MCU_IE=0 -> 0x0D (invalid sleep config)
            make_advert(run_id, fw, 90, 0, 1, 0x0D, 0x04, 30, boot_id),
            make_advert(run_id, fw, 17_940, 0, 1, 0x0D, 0x04, 30, boot_id),
            # Step 1: miso_up with FUN_IE=0 -> 0x01 (invalid active IE)
            make_advert(run_id, fw, 18_090, 1, 1, 0x01, 0x04, 18_030, boot_id),
            make_advert(run_id, fw, 35_940, 1, 1, 0x01, 0x04, 18_030, boot_id),
            # Step 2: miso_up with SLP_SEL=1, MCU_WPU=1 (0x10), MCU_IE=1 (0x40), FUN_IE=1 (0x04), FUN_WPU=1 (0x01) -> 0x5D (valid!)
            make_advert(run_id, fw, 36_090, 2, 1, 0x5D, 0x04, 36_030, boot_id),
            make_advert(run_id, fw, 53_970, 2, 1, 0x5D, 0x04, 36_030, boot_id),
        ]
        seq = 1
        mv = 4150.0
        for idx, (trans_s, slope) in enumerate([(30, -4.0), (18_030, -4.0), (36_030, -4.0)]):
            seq, mv = populate_step_windows(
                rows, run_id, fw, boot_id, download_s, seq, trans_s, 600 if idx == 0 else 60, slope, mv
            )

        seg_rows, slope_rows = run_leakage_sql(rows)
        by_step_seg = {r[4]: (r[5], r[6], r[7]) for r in seg_rows if r[4] is not None}
        # Raw register snapshots preserved, bad sleep/IE configs flagged separately.
        self.assertEqual(by_step_seg[0], ("pad_config_mismatch", 0x0D, 0x04))
        self.assertEqual(by_step_seg[1], ("pad_config_mismatch", 0x01, 0x04))
        self.assertEqual(by_step_seg[2], ("miso_up", 0x5D, 0x04))
        # Only step 2 produces a slope.
        self.assertEqual(len(slope_rows), 1)
        self.assertEqual(slope_rows[0][4], 2)
        self.assertEqual(slope_rows[0][5], "miso_up")
        self.assertAlmostEqual(slope_rows[0][10], -4.0, delta=0.25)

    def test_truncated_boot_id_suffix_collision_and_zero_suffix(self):
        fw = "leak-schedule-test"
        download_s = 54_000

        # Case 1: Two boots sharing 16-bit suffix 0xABCD -> ambiguous, 0 slopes.
        rows: list[tuple] = [
            make_advert("synth-collision", fw, 53_970, 2, 1, 0x05, 0x04, 36_030, 0x1234ABCD),
        ]
        populate_step_windows(rows, "synth-collision", fw, 0x1234ABCD, download_s, 1, 36_030, 60, -4.0, 4100.0)
        populate_step_windows(rows, "synth-collision", fw, 0x5678ABCD, download_s, 1, 36_030, 60, -9.0, 4100.0)
        seg_rows, slope_rows = run_leakage_sql(rows)
        self.assertEqual(slope_rows, [])
        self.assertTrue(any(r[2] == 0x1234ABCD and r[5] == "ambiguous" for r in seg_rows))
        self.assertTrue(any(r[2] == 0x5678ABCD and r[5] == "ambiguous" for r in seg_rows))

        # Case 2: Zero-suffix collision (0x00000000 and 0x00010000) -> ambiguous, 0 slopes.
        rows_zero_col: list[tuple] = [
            make_advert("synth-zero-col", fw, 17_940, 0, 0, 0x04, 0x04, 30, 0x00000000),
        ]
        populate_step_windows(rows_zero_col, "synth-zero-col", fw, 0x00000000, 18_000, 1, 30, 600, -8.0, 4100.0)
        populate_step_windows(rows_zero_col, "synth-zero-col", fw, 0x00010000, 18_000, 1, 30, 600, -6.0, 4100.0)
        _, slope_zero_col = run_leakage_sql(rows_zero_col)
        self.assertEqual(slope_zero_col, [])

        # Case 3: Single boot with zero suffix (pre-first-connection) -> uniquely matched, valid slope.
        rows_zero_ok: list[tuple] = [
            make_advert("synth-zero-ok", fw, 17_940, 0, 0, 0x04, 0x04, 30, 0x00000000),
        ]
        populate_step_windows(rows_zero_ok, "synth-zero-ok", fw, 0x00000000, 18_000, 1, 30, 600, -8.0, 4100.0)
        _, slope_zero_ok = run_leakage_sql(rows_zero_ok)
        self.assertEqual(len(slope_zero_ok), 1)
        self.assertEqual(slope_zero_ok[0][5], "control")
        self.assertAlmostEqual(slope_zero_ok[0][10], -8.0, delta=0.25)


if __name__ == "__main__":
    unittest.main()
