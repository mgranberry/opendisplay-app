/* Seeed XIAO nRF52840 Plus (UF2 Bootloader 0.9.2 + Stage-2 embassy-boot-nrf):
 *   0x0000_0000 .. 0x0000_1000 : MBR (4 KiB, untouched)
 *   0x0000_1000 .. 0x0000_3000 : Stage-2 embassy-boot-nrf (8 KiB)
 *   0x0000_3000 .. 0x0007_2000 : ACTIVE app slot (444 KiB)
 *   0x0007_2000 .. 0x000E_2000 : DFU staging slot (448 KiB)
 *   0x000E_2000 .. 0x000E_4000 : BOOTLOADER_STATE (8 KiB)
 *   0x000E_4000 .. 0x000E_7000 : PersistentConfigStore (3 x 4 KiB = 12 KiB)
 *   0x000E_7000 .. 0x000E_9000 : A/B bond journal (2 x 4 KiB = 8 KiB)
 *   0x000E_9000 .. 0x000E_A000 : Reserved spare (4 KiB)
 *   0x000E_A000 .. 0x0010_0000 : UF2 bootloader & settings (untouched)
 */
MEMORY
{
  FLASH            : ORIGIN = 0x00003000, LENGTH = 444K
  DFU              : ORIGIN = 0x00072000, LENGTH = 448K
  BOOTLOADER_STATE : ORIGIN = 0x000E2000, LENGTH = 8K
  RAM              : ORIGIN = 0x20000000, LENGTH = 256K
}

__bootloader_state_start = ORIGIN(BOOTLOADER_STATE);
__bootloader_state_end = ORIGIN(BOOTLOADER_STATE) + LENGTH(BOOTLOADER_STATE);

__bootloader_dfu_start = ORIGIN(DFU);
__bootloader_dfu_end = ORIGIN(DFU) + LENGTH(DFU);

/* Reserve the entire remainder up to the UF2 bootloader for config and bonds. */
_od_storage_start = 0x000E4000;
_od_storage_end = 0x000EA000;
ASSERT(_od_storage_start % 4096 == 0, "storage must be sector aligned");
ASSERT(_od_storage_start + 20K <= _od_storage_end, "no space for config and A/B bonds");
