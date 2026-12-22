/* Seeed XIAO nRF52840 Plus (UF2 Bootloader 0.9.2 + Stage-2 od-boot-xiao-nrf52):
 * Internal NVMC (1 MiB):
 *   0x0000_0000 .. 0x0000_1000 : MBR (4 KiB, untouched)
 *   0x0000_1000 .. 0x0000_3000 : Stage-2 od-boot-xiao-nrf52 (8 KiB)
 *   0x0000_3000 .. 0x000E_2000 : ACTIVE app slot (892 KiB — fits BLE + Thread!)
 *   0x000E_2000 .. 0x000E_4000 : BOOTLOADER_STATE (8 KiB)
 *   0x000E_4000 .. 0x000E_7000 : PersistentConfigStore (3 x 4 KiB = 12 KiB)
 *   0x000E_7000 .. 0x000E_9000 : A/B bond journal (2 x 4 KiB = 8 KiB)
 *   0x000E_9000 .. 0x000E_A000 : Reserved spare (4 KiB)
 *   0x000E_A000 .. 0x0010_0000 : UF2 bootloader & settings (untouched)
 *
 * External QSPI NOR (P25Q16H, 2 MiB):
 *   0x0000_0000 .. 0x000E_0000 : DFU staging slot (896 KiB = ACTIVE + 4 KiB swap)
 */
MEMORY
{
  FLASH            : ORIGIN = 0x00003000, LENGTH = 892K
  BOOTLOADER_STATE : ORIGIN = 0x000E2000, LENGTH = 8K
  RAM              : ORIGIN = 0x20000000, LENGTH = 256K
}

__bootloader_state_start = ORIGIN(BOOTLOADER_STATE);
__bootloader_state_end = ORIGIN(BOOTLOADER_STATE) + LENGTH(BOOTLOADER_STATE);

/* External QSPI NOR offset 0x0000_0000 .. 0x000E_0000 (896 KiB). */
__bootloader_dfu_start = 0x00000000;
__bootloader_dfu_end = 0x000E0000;

/* Reserve the entire remainder up to the UF2 bootloader for config and bonds. */
_od_storage_start = 0x000E4000;
_od_storage_end = 0x000EA000;
ASSERT(_od_storage_start % 4096 == 0, "storage must be sector aligned");
ASSERT(_od_storage_start + 20K <= _od_storage_end, "no space for config and A/B bonds");
