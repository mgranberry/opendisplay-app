import struct
import unittest

import mkuf2


def elf_segment(address, data, claimed_size=None):
    header = bytearray(52)
    header[:6] = b"\x7fELF\x01\x01"
    struct.pack_into("<I", header, 28, 52)
    struct.pack_into("<HH", header, 42, 32, 1)
    size = len(data) if claimed_size is None else claimed_size
    return header + struct.pack("<8I", 1, 84, address, address, size, size, 5, 4) + data


class FlashLayoutTests(unittest.TestCase):
    def test_uf2_addresses_family_and_padding(self):
        data, base = mkuf2.elf32_to_bin(elf_segment(0x1000, b"x" * 257), mkuf2.APP_FLASH_ORIGIN)
        image = mkuf2.bin_to_uf2(data, base, mkuf2.XIAO_NRF52840_PLUS_FAMILY_ID)
        self.assertEqual(len(image), 1024)
        for i in range(2):
            self.assertEqual(struct.unpack_from("<6I", image, i * 512 + 8),
                             (0x2000, 0x1000 + i * 256, 256, i, 2, 0x28860064))
        self.assertEqual(image[544:800], b"x" + bytes(255))

    def test_flash_limits_include_last_block_padding(self):
        self.assertEqual(len(mkuf2.bin_to_uf2(bytes(256), 0xE3F00, 1)), 512)
        for base, size in [(0, 1), (0xE3F00, 257), (0xE3F01, 1), (0x1000, 0)]:
            with self.subTest(base=base, size=size), self.assertRaises(SystemExit):
                mkuf2.bin_to_uf2(bytes(size), base, 1)

    def test_wrong_origin_truncation_and_non_flash_segments(self):
        for address, size in [(0, 1), (0x27000, 1), (0x1000, 2), (0xE4000, 1), (0x20000000, 1)]:
            with self.subTest(address=address), self.assertRaises(SystemExit):
                mkuf2.elf32_to_bin(elf_segment(address, b"x", size), 0x1000)
