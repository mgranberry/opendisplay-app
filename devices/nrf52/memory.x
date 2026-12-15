/* Seeed XIAO nRF52840 Plus (UF2 Bootloader 0.9.2, SoftDevice not found):
 *   0x0000_0000 .. 0x0000_1000 : MBR (4 KiB)
 *   0x0000_1000 .. 0x000E_4000 : Application flash (908 KiB)
 *   0x000E_4000 .. 0x000E_7000 : PersistentConfigStore (3 x 4 KiB = 12 KiB)
 *   0x000E_7000 .. 0x000E_8000 : Reserved / bond store (4 KiB)
 *   0x000E_A000 .. 0x0010_0000 : UF2 bootloader & settings (untouched)
 */
MEMORY
{
  FLASH : ORIGIN = 0x00001000, LENGTH = 908K
  RAM   : ORIGIN = 0x20000000, LENGTH = 256K
}
