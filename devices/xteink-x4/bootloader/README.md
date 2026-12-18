# X4 OTA rollback

Use the ESP-IDF 6.0.2 environment. From the X4 crate directory, build just the second-stage bootloader before using the USB flash aliases.

```sh
IDF_TARGET=esp32c3 idf.py -C bootloader -B "$PWD/target/rollback" \
    -D SDKCONFIG="$PWD/target/rollback/sdkconfig" bootloader
grep '^CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE=y$' target/rollback/sdkconfig
```

The stock espflash bootloader will repeatedly select an unconfirmed image. The X4 bootloader changes NEW to PENDING_VERIFY before launching it. A reset before confirmation marks it ABORTED and selects the previous valid slot. The application confirms during BLE startup. A crash after confirmation is outside this protection.

Use the USB aliases for initial provisioning only. They target ota_0 and do not switch an existing OTA selection. Use BLE OTA for routine updates. Never write the merged image over a provisioned device to update its bootloader. The bootloader alone starts at 0x0 and must fit before the partition table at 0x8000. Back up existing flash first.

For a hardware regression test, confirm a VALID fallback and keep USB connected. Select a NEW image and reset before confirmation. Verify one attempt, automatic fallback, resumed advertising and ABORTED metadata. Next boot a healthy update, verify VALID and reboot again to check that it stays selected.
