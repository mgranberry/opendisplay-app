# /// script
# requires-python = ">=3.11"
# dependencies = ["duckdb==2.0.1"]
# ///
"""Replay one collector directory without changing device timing."""
import argparse
from pathlib import Path
import subprocess

import duckdb


def observations(folder):
    rows = duckdb.connect().execute("""
        SELECT boot_id, seq, reason, old_q19, new_q19, end_ms
        FROM read_parquet(?) WHERE event='window'
        QUALIFY row_number() OVER (PARTITION BY boot_id, seq ORDER BY elapsed_ms)=1
        ORDER BY boot_id, seq
    """, [str(folder / "events-*.parquet")]).fetchall()
    if not rows:
        raise SystemExit("No downloaded windows in this run")
    previous_boot = previous_seq = None
    for boot, seq, reason, old, new, end in rows:
        if boot != previous_boot or seq != previous_seq + 1:
            yield "reset"
        previous_boot, previous_seq = boot, seq
        if reason != "refresh":
            continue
        yield f"{boot} {seq} {end} {old or 0} {new or 0}"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    parser.add_argument("--coverage", choices=["99", "99.9"], default="99.9")
    parser.add_argument("--confidence", choices=["95", "99"], default="95")
    args = parser.parse_args()
    subprocess.run(["cargo", "run", "--quiet", "--locked", "-p", "od-device",
                    "--example", "rtc_replay", "--", args.coverage, args.confidence],
                   cwd=Path(__file__).resolve().parents[2], check=True, text=True,
                   input="\n".join(observations(args.folder)))
