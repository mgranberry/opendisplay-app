# OD-128 · Bedroom Mono OTA interruption

On 2026-12-20 at 08:37:02 CST the user saw a reboot during the first data transfer. The earlier subscription failure was a separate attempt. The host reported `write OTA_DATA seq=28: Not connected`. The receiver was running the preceding USB clock build. The startup recovery code being sent could not have executed yet.

Replaying the 406,400-byte startup-recovery.bin (SHA-256 19ba84a4aec9160aa6a969f777b95bb53054621f736fc10731990331a4d58b91) through the host 512-byte-window compressor and device OtaReceiver with a memory sink gave 321,921 compressed bytes. With 240-byte payloads and acknowledgments every four frames, the replay yielded the following offsets.

| Sequence, inclusive | Inflated bytes | nRF sink implication |
| --- | ---: | --- |
| 13 | 4,207 | First page flushed, second erase scheduled |
| 27 | 8,118 | Last acknowledged frame, 4,022 bytes staged |
| 28 | 8,398 | Would flush page two if delivered |

Aborting after 27 and replaying the whole transfer passed the finish check and reproduced the image byte for byte. This exercises decoding and acknowledgment logic only. The host error does not establish delivery of 28. The second erase could already have finished. No evidence identifies a flash fault. The normal OTA reboot requires successful finish and the disconnect path aborts. The retry completed at 08:38:37. No reset flags survived in the available logs.

## Capturing a recurrence

Install the diagnostic image as the **receiver** before another transfer. Save its ELF. After an interruption, collect the first USB CDC boot line at 115200 before retrying, resetting or removing power. Opening at 1200 requests UF2. The boot line queues even on battery until the console drains it.

- resetreas contains raw nRF52840 POWER.RESETREAS flags as seen after bootloaders. Bits 0 through 3 indicate reset pin, watchdog, software request and CPU lockup respectively. Zero is inconclusive. The app clears observed bits after reading.
- panicked and fault_pc distinguish two paths that request software reset. Resolve a nonzero PC with `arm-none-eabi-addr2line -f -C -e ota-reset-diag.elf ADDRESS`.
- ota_phase values 0 through 6 mean idle, receiving, waiting for erase, writing, verifying, marking updated and update ready. offset counts inflated bytes during reception, page base during page operations and image length during finalization.
- erase is the independent worker's DFU byte offset during an erase call. 0xffffffff means idle. Neither task marker proves that NVMC was busy.

The record uses 20 bytes of uninitialized RAM. Only interpret it across a warm restart of the same binary. Bootloader memory use, image changes or loss of power may invalidate it. A second reset replaces the evidence. Validate on a spare with a known software reset, then interrupt a transfer and check that ordinary BLE disconnect alone leaves the device running. Hardware validation is pending.

## 2026-12-20 09:15 CST · confirmed panic on Bedroom Mono

The receiver and payload were both the diagnostic image, SHA-256 c96dbd2f1a46fad3813c23389bfe59580f8515bf7c1cd8d2dccc19c38728aeac. Four office runs on USB finished in 66.38–66.39 s. An intentional BlueZ disconnect requested at 106,560 bytes ended at 119,040 bytes with the same USB enumeration and successful BLE reconnection. The next upload succeeded. This exercises an orderly disconnect only.

After moving to the bedroom on battery, three uploads completed in 67.07, 67.02 and 88.09 s. The fourth stopped after 163,200 of 322,617 compressed bytes. BlueZ reported disconnect at 09:15:21.184 and advertised RSSI −95 dBm at 09:15:22.501. The user saw the reboot and attached USB without resetting. Captured lines from E1:96:E3:FA:E5:EC follow.

```
resetreas=0x4 ota_phase=3 offset=196608 erase=0xffffffff panicked=1 fault_pc=0x0
stage 1: mpsl vddh=false usb=false pwr_int=0x0 clk_int=0x0 lf=0x10001 hf=0x10001
ble: advertising confirmed, ota=AlreadyValid
```

The panic handler requested reset while the OTA sink was inside the write of zero-based DFU page 48. The erase worker was idle. This records the suspended async operation, not the panic call site. The old image remained bootable. The host reported a failed write of sequence 168. The CLI retries the entire unacknowledged batch after a 3 s timeout, so this does not identify the last frame delivered. Replay places the page crossing at zero-based frame 681 (wire sequence 169), inside that batch. The 6 s gap is consistent with two ACK timeouts.

Inspect nrf-mpsl 0.4.0 flash.rs timeslot_session_callback (OVERSTAYED panic), the MPSL and SDC assertion handlers and concurrent tasks. Capture the panic site before changing timing. Weak reception and battery power are still confounded. Local logs are target/nrf-ota-eo22x0ck/{usb,bluez}.log and target/nrf-ota-xt18u679/ota-1.log.
