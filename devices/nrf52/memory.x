/* Seeed XIAO nRF52840 (Adafruit UF2 bootloader + SoftDevice S140 layout):
 *   0x0000_0000 .. 0x0000_1000 : MBR (4 KiB)
 *   0x0000_1000 .. 0x0002_7000 : SoftDevice S140 (152 KiB, unused by nrf-sdc)
 *   0x0002_7000 .. 0x000E_8000 : Application flash (772 KiB)
 *   0x000E_8000 .. 0x000E_B000 : PersistentConfigStore (3 x 4 KiB = 12 KiB)
 *   0x000E_B000 .. 0x000E_C000 : Reserved / bond store (4 KiB)
 *   0x000F_4000 .. 0x0010_0000 : Adafruit UF2 bootloader (48 KiB)
 */
MEMORY
{
  FLASH : ORIGIN = 0x00027000, LENGTH = 772K
  RAM   : ORIGIN = 0x20000000, LENGTH = 256K
}
