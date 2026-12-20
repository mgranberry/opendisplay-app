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
from dbus_fast import BusType, Message, MessageType
from dbus_fast.aio import MessageBus

COMPANY = 0x2446
# BlueZ uses True to disable suppression of repeated manufacturer data.
BLUEZ_FILTERS = {"DuplicateData": True}
BLOCK = 300
PROBE_AT = 150
MAX_TRACE_WINDOWS = 1024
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
        meta = dict(vars(args), arms=self.arms, block_s=BLOCK, probe_at_s=PROBE_AT,
                    bluez_filters=BLUEZ_FILTERS, run=self.run, schema=SCHEMA,
                    script=Path(__file__).read_text())
        (self.folder / "run.json").write_text(json.dumps(meta, default=str, indent=2))
        self.db = duckdb.connect(config={"threads": 1})
        self.db.execute(f"CREATE TABLE events ({SCHEMA})")
        self.rows = []
        self.part = 0
        self.boot = self.cursor = 0
        self.start = time.monotonic()
        self.block = -1
        self.arm = "setup"
        print(self.folder, flush=True)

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
            cursor = rec.cursor if boot == rec.boot else 0
            if ((ack, op, version) != (0, TRACE, VERSION) or not boot
                    or start != max(first, cursor) or start+count > end
                    or end-first > MAX_TRACE_WINDOWS or (not count and start < end)):
                raise ValueError("invalid trace header")
            rows = [unpack_window(row) for row in ROW.iter_unpack(data[PAGE.size:])]
            rec.record("trace_page", before, boot_id=boot, seq=start, device_ms=now,
                       overwritten=start-cursor, detail=str(end))
            for seq, row in enumerate(rows, start):
                rec.record("window", boot_id=boot, seq=seq, device_ms=now, **row)
            rec.boot, rec.cursor = boot, start+count
            if rec.cursor == end:
                return
    finally:
        await client.stop_notify(COMMAND)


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

    scanner = BleakScanner(advert, bluez={"adapter": "hci0", "filters": BLUEZ_FILTERS})
    await scanner.start()
    scanning = True
    rec.record("scan_start")
    try:
        for i, arm in enumerate(rec.arms):
            rec.block, rec.arm = i, arm
            rec.record("block_start")
            start = rec.start + BLOCK*i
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
                    await scanner.stop()
                    scanning = False
                    rec.record("scan_stop")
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
                                read_start = time.monotonic()
                                try:
                                    await asyncio.wait_for(drain_trace(client, rec), timeout=60)
                                    rec.record("trace_complete", read_start)
                                except Exception as exc:
                                    rec.record("trace_error", read_start, detail=repr(exc))
                            phase = "disconnect"
                        rec.record("closed", t)
                    except Exception as exc:
                        rec.record(phase+"_error", t, detail=repr(exc))
                    finally:
                        await scanner.start()
                        scanning = True
                        rec.record("scan_start")
                    t = time.monotonic()
                    try:
                        await fresh(18)
                        rec.record("rediscovered", t)
                    except TimeoutError:
                        rec.record("rediscovery_timeout", t)
            await asyncio.sleep(max(0, start+BLOCK-time.monotonic()))
            rec.record("block_end")
        if getattr(rec.args, "trace_at_end", False):
            rec.block, rec.arm = len(rec.arms), "final_trace"
            rec.record("block_start")
            t = time.monotonic()
            rec.record("discovery_start")
            try:
                device = await fresh(35)
            except TimeoutError:
                rec.record("discovery_timeout", t)
            else:
                rec.record("discovered", t)
                await scanner.stop()
                scanning = False
                rec.record("scan_stop")
                t = time.monotonic()
                rec.record("connect_start")
                phase = "connect"
                try:
                    async with BleakClient(device, timeout=25) as client:
                        rec.record("connected", t, detail=str(len(list(client.services))))
                        phase = "trace"
                        read_start = time.monotonic()
                        try:
                            await asyncio.wait_for(drain_trace(client, rec), timeout=60)
                            rec.record("trace_complete", read_start)
                        except Exception as exc:
                            rec.record("trace_error", read_start, detail=repr(exc))
                        phase = "disconnect"
                    rec.record("closed", t)
                except Exception as exc:
                    rec.record(phase+"_error", t, detail=repr(exc))
            rec.record("block_end")
    finally:
        if scanning:
            await scanner.stop()
            rec.record("scan_stop")


async def main(args):
    rec = Recorder(args)
    bus = await bluez(rec)
    rec.record("start")
    rec.flush()
    task = asyncio.create_task(experiment(rec))
    for sig in (signal.SIGINT, signal.SIGTERM):
        asyncio.get_running_loop().add_signal_handler(sig, task.cancel)
    try:
        while not task.done():
            await asyncio.wait([task], timeout=30)
            rec.record("heartbeat")
            rec.flush()
        await task
        rec.record("complete")
    except asyncio.CancelledError:
        rec.record("stopped")
    except Exception as exc:
        rec.record("failure", detail=repr(exc))
        raise
    finally:
        bus.disconnect()
        rec.flush()
        rec.db.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=Path.home()/".local/share/rodie/OD-139")
    parser.add_argument("--address", type=str.upper, default="16:63:93:F6:8F:A5")
    parser.add_argument("--trace", action="store_true",
                        help="fetch OD-139 v1 RAM windows after each scheduled successful hold")
    parser.add_argument("--trace-at-end", action="store_true",
                        help="passive scan for the full run (no mid-run probes), then connect once at the end to download all buffered trace windows")
    parser.add_argument("--firmware", required=True)
    parser.add_argument("--pairs", type=int, default=12)
    parser.add_argument("--seed", type=int, default=139)
    asyncio.run(main(parser.parse_args()))
