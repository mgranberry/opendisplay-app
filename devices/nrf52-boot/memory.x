/* Seeed XIAO nRF52840 Plus — Stage-2 embassy-boot-nrf layout (behind factory UF2):
 *   0x0000_0000 .. 0x0000_1000 : MBR (4 KiB, untouched)
 *   0x0000_1000 .. 0x0000_3000 : Stage-2 embassy-boot-nrf (8 KiB; binary is ~3.5 KiB)
 *   0x0000_3000 .. 0x0007_2000 : ACTIVE app slot (444 KiB)
 *   0x0007_2000 .. 0x000E_2000 : DFU staging slot (448 KiB = ACTIVE + 4 KiB)
 *   0x000E_2000 .. 0x000E_4000 : BOOTLOADER_STATE (8 KiB)
 *   0x000E_4000 .. 0x000E_A000 : PersistentConfigStore + Bonds (24 KiB, untouched)
 *   0x000E_A000 .. 0x0010_0000 : Factory UF2 bootloader & settings (untouched)
 */
MEMORY
{
  FLASH            : ORIGIN = 0x00001000, LENGTH = 8K
  ACTIVE           : ORIGIN = 0x00003000, LENGTH = 444K
  DFU              : ORIGIN = 0x00072000, LENGTH = 448K
  BOOTLOADER_STATE : ORIGIN = 0x000E2000, LENGTH = 8K
  RAM              : ORIGIN = 0x20000000, LENGTH = 256K
}

__bootloader_state_start = ORIGIN(BOOTLOADER_STATE);
__bootloader_state_end = ORIGIN(BOOTLOADER_STATE) + LENGTH(BOOTLOADER_STATE);

__bootloader_active_start = ORIGIN(ACTIVE);
__bootloader_active_end = ORIGIN(ACTIVE) + LENGTH(ACTIVE);

__bootloader_dfu_start = ORIGIN(DFU);
__bootloader_dfu_end = ORIGIN(DFU) + LENGTH(DFU);
