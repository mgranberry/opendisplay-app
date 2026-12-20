# /// script
# requires-python = ">=3.11"
# dependencies = ["bleak==3.1.0", "dbus-fast==5.2.0", "duckdb==2.0.1"]
# ///
"""OD-139. Linux BlueZ observer and bounded X4 connection trials."""
import argparse
import asyncio
import json
import random
import signal
import struct
import time
from datetime import datetime, timezone
from pathlib import Path

import duckdb
from bleak import BleakClient, BleakScanner
from bleak.assigned_numbers import AdvertisementDataType
from bleak.backends.bluezdbus.advertisement_monitor import OrPattern
from dbus_fast import BusType, Message, MessageType
from dbus_fast.aio import MessageBus

COMPANY = 0x2446
# BlueZ uses True to disable suppression of repeated manufacturer data.
BLUEZ_FILTERS = {"DuplicateData": True}
BLOCK = 300
BLOCK_MIN = BLOCK // 60
PROBE_AT = 150
MAX_TRACE_WINDOWS = 256
# At 30 s calibration cadence plus ~12 HA connections/hour, 256 rows retain
# ~107-128 minutes. Draining every 60 minutes leaves room for a failed attempt
# before the ring wraps.
DEFAULT_DRAIN_EVERY_MIN = 60
DEFAULT_DRAIN_RETRIES = 3
# Tolerance (one 30 s calibration window) when checking whether the oldest
# retained row on the first download still covers experiment start.
INITIAL_BASELINE_UNCERTAINTY_MS = 30_000
SCHEMA = """
    run_id VARCHAR, firmware VARCHAR, address VARCHAR, host_utc TIMESTAMPTZ,
    elapsed_ms BIGINT, block_id INTEGER, arm VARCHAR, event VARCHAR,
    duration_ms INTEGER, detail VARCHAR, rssi SMALLINT, msd_hex VARCHAR,
    tag VARCHAR, minute UTINYINT, observed_s INTEGER, sleep_s INTEGER,
    connected_s INTEGER, button_us INTEGER, battery_us INTEGER, temp_us INTEGER,
    cpu_mhz UTINYINT, peak_mhz UTINYINT, entries INTEGER, refused INTEGER,
    ble_refused INTEGER, rejected INTEGER, fast_polls INTEGER,
    timer_ms INTEGER, bt_ms INTEGER, gpio_ms INTEGER, other_ms INTEGER,
    boot_id UINTEGER, seq UINTEGER, device_ms UINTEGER, overwritten UINTEGER,
    start_ms UINTEGER, end_ms UINTEGER, old_q19 UINTEGER, new_q19 UINTEGER,
    adc_overlap_us UINTEGER, min_lead_us INTEGER, max_lead_us INTEGER,
    min_mac_gap_us UINTEGER, max_sync_us UINTEGER, worst_sleep_us UINTEGER,
    worst_guard_us UINTEGER, worst_age_ms UINTEGER, reason VARCHAR, samples INTEGER,
    short_guard INTEGER, negative_lead INTEGER, missing_restore INTEGER, hci_wakes INTEGER,
    battery_count INTEGER, battery_min_mv INTEGER, battery_max_mv INTEGER, battery_last_mv INTEGER,
    residual_ppm DOUBLE, calibration_us DOUBLE
"""
COLUMNS = [field.split()[0] for field in SCHEMA.split(",")]


def decode(raw):
    fields = dict(msd_hex=raw.hex())
    if len(raw) != 14:
        return fields
    data = raw[1:11]
    tag = chr(data[0])
    if data[:2] == b"X\x02":
        fields.update(tag=tag, observed_s=int.from_bytes(data[2:5], "little"),
                      sleep_s=int.from_bytes(data[5:8], "little"),
                      connected_s=int.from_bytes(data[8:10], "little") * 4)
    elif tag in ("P", "E", "M"):
        fields.update(tag=tag, minute=data[1])
        if tag == "M":
            names = ("timer_ms", "bt_ms", "gpio_ms", "other_ms")
            fields.update(zip(names, struct.unpack_from("<4H", data, 2)))
        else:
            a, b, c, d, e = struct.unpack_from("<3H2B", data, 2)
            if tag == "E":
                fields.update(entries=a, refused=b, ble_refused=c, rejected=d, fast_polls=e)
            else:
                fields.update(button_us=a * 100, battery_us=b * 100, temp_us=c * 100,
                              cpu_mhz=d, peak_mhz=e)
    return fields


class Recorder:
    def __init__(self, args):
        self.args = args
        self.run = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
        self.folder = args.output.expanduser().resolve() / self.run
        self.folder.mkdir(parents=True)
        rng = random.Random(args.seed)
        self.arms = []
        if getattr(args, "trace_at_end", False):
            self.arms = ["scan"] * (2 * args.pairs)
        else:
            for _ in range(args.pairs):
                self.arms.extend(rng.sample(["scan", "probe"], 2))
        self.scan_mode = getattr(args, "scan_mode", "active")
        self.trace_requested = bool(
            getattr(args, "trace", False) or getattr(args, "trace_at_end", False)
        )
        self.drain_every_min = getattr(args, "drain_every_min", None)
        if self.drain_every_min is None:
            self.drain_every_min = DEFAULT_DRAIN_EVERY_MIN if getattr(args, "trace_at_end", False) else 0
        if self.drain_every_min < 0 or (self.drain_every_min > 0 and self.drain_every_min % BLOCK_MIN != 0):
            raise ValueError(
                f"--drain-every-min must be 0 or a positive multiple of {BLOCK_MIN} minutes, "
                f"got {self.drain_every_min}"
            )
        self.drain_retries = max(1, getattr(args, "drain_retries", DEFAULT_DRAIN_RETRIES))
        scan_backend_notes = (
            "Bleak BlueZ passive scan via org.bluez.AdvertisementMonitor1 OrPattern (requires BlueZ experimental)"
            if self.scan_mode == "passive"
            else "Bleak BlueZ default active scan without mid-run probes; scan requests may still occur"
        )
        meta = dict(vars(args), arms=self.arms, block_s=BLOCK, probe_at_s=PROBE_AT,
                    bluez_filters=BLUEZ_FILTERS, run=self.run, schema=SCHEMA,
                    scan_mode=self.scan_mode, scan_backend_notes=scan_backend_notes,
                    effective_drain_every_min=self.drain_every_min,
                    effective_drain_retries=self.drain_retries,
                    max_trace_windows=MAX_TRACE_WINDOWS,
                    script=Path(__file__).read_text())
        (self.folder / "run.json").write_text(json.dumps(meta, default=str, indent=2))
        self.db = duckdb.connect(config={"threads": 1})
        self.db.execute(f"CREATE TABLE events ({SCHEMA})")
        self.rows = []
        self.part = 0
        self.boot = self.cursor = 0
        self.drains_attempted = 0
        self.drains_succeeded = 0
        self.drains_failed = 0
        self.windows_captured = 0
        self.in_run_overwritten = 0
        self.reboots_detected = 0
        self.start = time.monotonic()
        self.block = -1
        self.arm = "setup"
        print(self.folder, flush=True)

    def terminal_status(self):
        if not self.trace_requested:
            return "complete", 0
        if self.drains_failed > 0:
            return ("partial", 2) if self.windows_captured > 0 else ("failed", 1)
        if self.windows_captured == 0:
            return "failed", 1
        if self.in_run_overwritten > 0 or self.reboots_detected > 0:
            return "partial", 2
        return "complete", 0

    def record(self, event, since=None, **fields):
        now = time.monotonic()
        row = dict(run_id=self.run, firmware=self.args.firmware, address=self.args.address,
                   host_utc=datetime.now(timezone.utc), elapsed_ms=round((now-self.start)*1000),
                   block_id=self.block, arm=self.arm, event=event, **fields)
        if since is not None:
            row["duration_ms"] = round((now-since)*1000)
        self.rows.append(tuple(row.get(k) for k in COLUMNS))

    def flush(self):
        if not self.rows:
            return
        dest = self.folder / f"events-{self.part:04d}.parquet"
        tmp = dest.with_suffix(".tmp")
        self.db.execute("DELETE FROM events")
        self.db.executemany("INSERT INTO events VALUES (" + ",".join("?" for _ in COLUMNS) + ")", self.rows)
        self.db.table("events").write_parquet(str(tmp), compression="zstd")
        tmp.replace(dest)
        self.rows.clear()
        self.part += 1


async def bluez(rec):
    # Observe local link and service transitions independently of Bleak's connect timeout.
    bus = await MessageBus(bus_type=BusType.SYSTEM).connect()
    path = "/org/bluez/hci0/dev_" + rec.args.address.replace(":", "_")
    rule = f"type='signal',sender='org.bluez',interface='org.freedesktop.DBus.Properties',member='PropertiesChanged',path='{path}'"

    def changed(msg):
        if msg.path != path or msg.member != "PropertiesChanged" or msg.body[0] != "org.bluez.Device1":
            return
        for prop, event in (("Connected", "link"), ("ServicesResolved", "services")):
            if prop in msg.body[1]:
                rec.record(event + ("_up" if msg.body[1][prop].value else "_down"))

    bus.add_message_handler(changed)
    reply = await bus.call(Message(destination="org.freedesktop.DBus", path="/org/freedesktop/DBus",
                                   interface="org.freedesktop.DBus", member="AddMatch",
                                   signature="s", body=[rule]))
    if reply.message_type == MessageType.ERROR:
        raise RuntimeError(reply.body)
    return bus


# Private OD-139 read on the OpenDisplay command characteristic.
COMMAND = "00002446-0000-1000-8000-00805f9b34fb"
TRACE = 0xA4
VERSION = 1
PAGE = struct.Struct("<BBB5I")
ROW = struct.Struct("<5I2i5I10H")
REASONS = {1: "connect", 2: "disconnect", 3: "refresh"}


def unpack_window(values):
    (start, end, old, new, elapsed, low, high, gap, sync, sleep, guard, age,
     reason, samples, short, negative, missing, hci, n, vmin, vmax, last) = values
    if reason not in REASONS or short > samples or negative > samples:
        raise ValueError("invalid trace counters")
    return dict(start_ms=start, end_ms=end, old_q19=old or None, new_q19=new or None,
                adc_overlap_us=elapsed if reason == 3 else None,
                min_lead_us=low if samples else None, max_lead_us=high if samples else None,
                min_mac_gap_us=gap if samples else None, max_sync_us=sync if samples else None,
                worst_sleep_us=sleep if samples else None, worst_guard_us=guard if samples else None,
                worst_age_ms=age if age != 0xffffffff else None, reason=REASONS[reason],
                samples=samples, short_guard=short, negative_lead=negative,
                missing_restore=missing, hci_wakes=hci,
                battery_count=n, battery_min_mv=vmin if n else None,
                battery_max_mv=vmax if n else None, battery_last_mv=last if n else None,
                # Larger measured period means the old alarm would fire late.
                residual_ppm=(new-old)*1_000_000/old if new and old else None,
                calibration_us=16*new/(1 << 19) if new else None)


async def drain_trace(client, rec):
    replies = asyncio.Queue()

    def receive(_, data):
        if len(data) >= 2 and data[1] == TRACE:
            replies.put_nowait(bytes(data))

    security_retries = 0
    await client.start_notify(COMMAND, receive)
    try:
        while True:
            before = time.monotonic()
            await client.write_gatt_char(COMMAND, struct.pack("<BBBII", 0, TRACE, VERSION,
                                         rec.boot, rec.cursor), response=True)
            data = await asyncio.wait_for(replies.get(), timeout=3)
            if data[:2] == bytes((0xFE, TRACE)) and security_retries < 4:
                security_retries += 1
                await asyncio.sleep(0.5)
                continue
            if len(data) < PAGE.size or (len(data)-PAGE.size) % ROW.size:
                raise ValueError(f"trace rejected or truncated: {data[:5].hex()}")
            ack, op, version, boot, first, start, end, now = PAGE.unpack_from(data)
            count = (len(data)-PAGE.size)//ROW.size
            prev_boot = rec.boot
            cursor = rec.cursor if boot == prev_boot else 0
            if ((ack, op, version) != (0, TRACE, VERSION) or not boot
                    or start != max(first, cursor) or start+count > end
                    or end-first > MAX_TRACE_WINDOWS or (not count and start < end)):
                raise ValueError("invalid trace header")
            rows = [unpack_window(row) for row in ROW.iter_unpack(data[PAGE.size:])]
            overwritten = start - cursor
            if prev_boot != 0:
                if boot != prev_boot:
                    rec.reboots_detected += 1
                elif overwritten > 0:
                    rec.in_run_overwritten += overwritten
            elif overwritten > 0:
                # First download of the run: check whether the oldest retained row
                # still reaches back to experiment start (accounting for u32 wrap and
                # one calibration-window tolerance). If not, rows from this run wrapped.
                elapsed_ms = max(0, round((before - rec.start) * 1000))
                if rows:
                    retained_age_ms = (now - rows[0]["start_ms"]) & 0xFFFFFFFF
                    if elapsed_ms > retained_age_ms + INITIAL_BASELINE_UNCERTAINTY_MS:
                        rec.in_run_overwritten += overwritten
                elif elapsed_ms > INITIAL_BASELINE_UNCERTAINTY_MS:
                    rec.in_run_overwritten += overwritten
            rec.record("trace_page", before, boot_id=boot, seq=start, device_ms=now,
                       overwritten=overwritten, detail=str(end))
            for seq, row in enumerate(rows, start):
                rec.record("window", boot_id=boot, seq=seq, device_ms=now, **row)
            rec.windows_captured += len(rows)
            rec.boot, rec.cursor = boot, start+count
            if rec.cursor == end:
                return
    finally:
        await client.stop_notify(COMMAND)


async def drain_with_retries(rec, attempt_fn, retries=DEFAULT_DRAIN_RETRIES, retry_delay=2.0):
    """Run a single-session trace drain up to `retries` times, preserving cursor and partial rows."""
    rec.drains_attempted += 1
    last_exc = None
    for attempt in range(1, max(1, retries) + 1):
        read_start = time.monotonic()
        try:
            await attempt_fn(attempt)
            rec.drains_succeeded += 1
            rec.record("trace_complete", read_start, detail=f"attempt={attempt}")
            return True
        except Exception as exc:
            last_exc = exc
            rec.record("trace_error", read_start, detail=f"attempt={attempt}/{retries}: {exc!r}")
            rec.flush()
            if attempt < retries and retry_delay > 0:
                await asyncio.sleep(retry_delay)
    rec.drains_failed += 1
    rec.record("trace_failed", detail=f"attempts={retries}: {last_exc!r}")
    return False


def make_scanner(advert, scan_mode):
    if scan_mode == "passive":
        pattern = OrPattern(0, AdvertisementDataType.MANUFACTURER_SPECIFIC_DATA,
                            struct.pack("<H", COMPANY))
        return BleakScanner(advert, scanning_mode="passive",
                            bluez={"adapter": "hci0", "or_patterns": [pattern]})
    return BleakScanner(advert, scanning_mode="active",
                        bluez={"adapter": "hci0", "filters": BLUEZ_FILTERS})


async def experiment(rec):
    seen = asyncio.Queue(maxsize=1)

    def advert(device, adv):
        if device.address.upper() != rec.args.address:
            return
        rec.record("advert", rssi=adv.rssi, **decode(adv.manufacturer_data.get(COMPANY, b"")))
        if seen.empty():
            seen.put_nowait(device)

    async def fresh(timeout):
        if not seen.empty():
            seen.get_nowait()
        return await asyncio.wait_for(seen.get(), timeout)

    scanner = make_scanner(advert, rec.scan_mode)
    await scanner.start()
    scanning = True
    rec.record("scan_start", detail=rec.scan_mode)

    async def stop_scan():
        nonlocal scanning
        if scanning:
            await scanner.stop()
            scanning = False
            rec.record("scan_stop")

    async def start_scan():
        nonlocal scanning
        if not scanning:
            await scanner.start()
            scanning = True
            rec.record("scan_start", detail=rec.scan_mode)

    async def scheduled_drain(block_id, arm_label, resume_scan):
        rec.block, rec.arm = block_id, arm_label
        drain_start = time.monotonic()
        rec.record("block_start")

        async def one_attempt(_attempt):
            await start_scan()
            t = time.monotonic()
            rec.record("discovery_start")
            try:
                device = await fresh(35)
            except TimeoutError:
                rec.record("discovery_timeout", t)
                raise
            rec.record("discovered", t)
            await stop_scan()
            t = time.monotonic()
            rec.record("connect_start")
            phase = "connect"
            try:
                async with BleakClient(device, timeout=25) as client:
                    rec.record("connected", t, detail=str(len(list(client.services))))
                    phase = "trace"
                    await asyncio.wait_for(drain_trace(client, rec), timeout=60)
                    phase = "disconnect"
                rec.record("closed", t)
            except Exception as exc:
                rec.record(phase + "_error", t, detail=repr(exc))
                raise

        try:
            await drain_with_retries(rec, one_attempt, retries=rec.drain_retries)
        finally:
            if resume_scan:
                await start_scan()
            rec.record("block_end", drain_start)

    drain_interval_blocks = (
        rec.drain_every_min // BLOCK_MIN
        if getattr(rec.args, "trace_at_end", False) and rec.drain_every_min > 0
        else 0
    )
    next_drain_block_id = len(rec.arms)

    try:
        for i, arm in enumerate(rec.arms):
            rec.block, rec.arm = i, arm
            # Anchor each observation block to its actual start after any prior drain
            # so slow drains/retries never shorten the next scan block's exposure.
            start = time.monotonic()
            rec.record("block_start")
            await asyncio.sleep(max(0, start+PROBE_AT-time.monotonic()))
            t = time.monotonic()
            rec.record("discovery_start")
            try:
                device = await fresh(35)
            except TimeoutError:
                rec.record("discovery_timeout", t)
            else:
                rec.record("discovered", t)
                if arm == "probe":
                    await stop_scan()
                    t = time.monotonic()
                    rec.record("connect_start")
                    phase = "connect"
                    try:
                        async with BleakClient(device, timeout=25) as client:
                            rec.record("connected", t, detail=str(len(list(client.services))))
                            phase = "hold"
                            hold = time.monotonic()
                            await asyncio.sleep(3)
                            rec.record("held" if client.is_connected else "dropped", hold)
                            if rec.args.trace and client.is_connected:
                                async def in_hold_drain(_attempt):
                                    await asyncio.wait_for(drain_trace(client, rec), timeout=60)
                                await drain_with_retries(rec, in_hold_drain, retries=1, retry_delay=0)
                            phase = "disconnect"
                        rec.record("closed", t)
                    except Exception as exc:
                        rec.record(phase+"_error", t, detail=repr(exc))
                    finally:
                        await start_scan()
                    t = time.monotonic()
                    try:
                        await fresh(18)
                        rec.record("rediscovered", t)
                    except TimeoutError:
                        rec.record("rediscovery_timeout", t)
            await asyncio.sleep(max(0, start+BLOCK-time.monotonic()))
            rec.record("block_end", start)
            # Periodic intermediate drain inside 256-row retention window (skip if this is the last block;
            # the final drain immediately follows).
            if drain_interval_blocks and (i + 1) % drain_interval_blocks == 0 and (i + 1) < len(rec.arms):
                await scheduled_drain(next_drain_block_id, "periodic_trace", resume_scan=True)
                next_drain_block_id += 1
        if getattr(rec.args, "trace_at_end", False):
            await scheduled_drain(next_drain_block_id, "final_trace", resume_scan=False)
    finally:
        await stop_scan()


async def main(args):
    rec = Recorder(args)
    bus = await bluez(rec)
    rec.record("start")
    rec.flush()
    task = asyncio.create_task(experiment(rec))
    for sig in (signal.SIGINT, signal.SIGTERM):
        asyncio.get_running_loop().add_signal_handler(sig, task.cancel)
    exit_code = 0
    try:
        while not task.done():
            await asyncio.wait([task], timeout=30)
            rec.record("heartbeat")
            rec.flush()
        await task
        status, exit_code = rec.terminal_status()
        rec.record(status, detail=f"drains={rec.drains_succeeded}/{rec.drains_attempted} windows={rec.windows_captured}")
    except asyncio.CancelledError:
        rec.record("stopped")
        exit_code = 130
    except Exception as exc:
        rec.record("failure", detail=repr(exc))
        raise
    finally:
        bus.disconnect()
        rec.flush()
        rec.db.close()
    return exit_code


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=Path.home()/".local/share/rodie/OD-139")
    parser.add_argument("--address", type=str.upper, default="16:63:93:F6:8F:A5")
    parser.add_argument("--trace", action="store_true",
                        help="fetch OD-139 v1 RAM windows after each scheduled successful hold")
    parser.add_argument("--trace-at-end", action="store_true",
                        help="suppress mid-run connection probes and drain trace windows at periodic checkpoints and at run end")
    parser.add_argument("--drain-every-min", type=int, default=None,
                        help="minutes between intermediate trace drains with --trace-at-end (default 60; 0 disables intermediate drains)")
    parser.add_argument("--drain-retries", type=int, default=DEFAULT_DRAIN_RETRIES,
                        help="bounded retry attempts for scheduled trace drains (default 3)")
    parser.add_argument("--scan-mode", choices=("active", "passive"), default="active",
                        help="BLE scan mode (default active; passive requires BlueZ experimental AdvertisementMonitor1)")
    parser.add_argument("--firmware", required=True)
    parser.add_argument("--pairs", type=int, default=12)
    parser.add_argument("--seed", type=int, default=139)
    raise SystemExit(asyncio.run(main(parser.parse_args())))
