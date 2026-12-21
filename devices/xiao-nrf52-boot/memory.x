/* Seeed XIAO nRF52840 Plus — Stage-2 embassy-boot-nrf with external QSPI DFU slot:
 * Internal NVMC (1 MiB):
 *   0x0000_0000 .. 0x0000_1000 : MBR (4 KiB, untouched)
 *   0x0000_1000 .. 0x0000_3000 : Stage-2 od-boot-xiao-nrf52 (8 KiB; binary is ~4.4 KiB)
 *   0x0000_3000 .. 0x000E_2000 : ACTIVE app slot (892 KiB — fits BLE + Thread!)
 *   0x000E_2000 .. 0x000E_4000 : BOOTLOADER_STATE (8 KiB)
 *   0x000E_4000 .. 0x000E_A000 : PersistentConfigStore + Bonds (24 KiB, untouched)
 *   0x000E_A000 .. 0x0010_0000 : Factory UF2 bootloader & settings (untouched)
 *
 * External QSPI NOR (P25Q16H, 2 MiB):
 *   0x0000_0000 .. 0x000E_0000 : DFU staging slot (896 KiB = ACTIVE + 4 KiB swap)
 */
MEMORY
{
  FLASH            : ORIGIN = 0x00001000, LENGTH = 8K
  ACTIVE           : ORIGIN = 0x00003000, LENGTH = 892K
  BOOTLOADER_STATE : ORIGIN = 0x000E2000, LENGTH = 8K
  RAM              : ORIGIN = 0x20000000, LENGTH = 256K
}

__bootloader_state_start = ORIGIN(BOOTLOADER_STATE);
__bootloader_state_end = ORIGIN(BOOTLOADER_STATE) + LENGTH(BOOTLOADER_STATE);

__bootloader_active_start = ORIGIN(ACTIVE);
__bootloader_active_end = ORIGIN(ACTIVE) + LENGTH(ACTIVE);

/* External QSPI NOR offset 0x0000_0000 .. 0x000E_0000 (896 KiB = ACTIVE + 4 KiB). */
__bootloader_dfu_start = 0x00000000;
__bootloader_dfu_end = 0x000E0000;
