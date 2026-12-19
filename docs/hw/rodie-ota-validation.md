# Rodie OTA hardware validation

OD-38 and OD-40 cover the existing Rodie update path. OD-138 tracks adding MCUmgr SMP interoperability for Rodie devices. The shared service and transfer state can build on the existing OTA sink, with boot state adapters for Embassy Boot on nRF52840 and ESP-IDF on X4. SMP upload completion and trial selection are separate operations. Upstream clients must select a Rodie image with the correct board and flash layout.

## Bedroom Mono, December 18, 2026

- The erase-ahead receiver accepted a distinct 407,128-byte production image in 109.24 s. The compressed transfer was 322,160 bytes. A fresh BLE scan saw production advertising after the swap.
- A separate trial image transferred in 84.66 s while USB was connected. Serial recorded the trial render followed by its deliberate reset before confirmation. The previous production image booted, refreshed the panel and resumed advertising. Home Assistant received the display again. Production was left running.
- The host sent up to four frames per cumulative acknowledgement using BLE writes without response. The throughput samples used different conditions, so they cannot isolate the effect of erase-ahead.
- Zephyr MCUboot SMP host interoperability and Rodie device-side SMP remain separate work.
