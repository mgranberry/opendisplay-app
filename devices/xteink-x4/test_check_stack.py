#!/usr/bin/env python3
"""Unit tests for devices/xteink-x4/check-stack.py."""
import importlib.util
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "check_stack", Path(__file__).with_name("check-stack.py")
)
check_stack = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check_stack)


INLINED_DISASM = """\
4206958c <<embassy_executor::raw::TaskStorage<od_device_xteink_x4::__main::____embassy_main_task::____embassy_main_task_inner_function::{closure#0}>>::poll>:
4206958c: 8d010113     \taddi\tsp, sp, -0x730
42069590: 000000ef     \tjal\t0x42057678 <od_device_xteink_x4::app::run::<C>::{closure#0}>

42057678 <od_device_xteink_x4::app::run::<C>::{closure#0}>:
42057678: 7111         \taddi\tsp, sp, -0x100
42057694: 6611         \tlui\ta2, 0x4
42057696: 5f060613     \taddi\ta2, a2, 0x5f0
4205769a: 40c10133     \tsub\tsp, sp, a2
4205769e: 8082         \tret
"""

SPLIT_DISASM = """\
42070000 <<embassy_executor::raw::TaskStorage<od_device_xteink_x4::__main::____embassy_main_task::____embassy_main_task_inner_function::{closure#0}>>::poll>:
42070000: 1101         \taddi\tsp, sp, -0x20
42070004: 000000ef     \tjal\t0x42070854 <od_device_xteink_x4::__main::____embassy_main_task::____embassy_main_task_inner_function::{closure#0}>

42070854 <od_device_xteink_x4::__main::____embassy_main_task::____embassy_main_task_inner_function::{closure#0}>:
42070854: 7111         \taddi\tsp, sp, -0x100
42070858: 660d         \tlui\ta2, 0x3
4207085c: a7060613     \taddi\ta2, a2, -0x590
42070860: 40c10133     \tsub\tsp, sp, a2
42070864: 000000ef     \tjal\t0x42063150 <od_device_xteink_x4::app::run::<C>::{closure#0}>

42063150 <od_device_xteink_x4::app::run::<C>::{closure#0}>:
42063150: 7111         \taddi\tsp, sp, -0x100
42063154: 6659         \tlui\ta2, 0x16
42063158: fc060613     \taddi\ta2, a2, -0x40
4206315c: 40c10133     \tsub\tsp, sp, a2
42063160: 8082         \tret
"""

UNKNOWN_PROLOGUE_DISASM = """\
42070000 <<embassy_executor::raw::TaskStorage<od_device_xteink_x4::__main::____embassy_main_task::____embassy_main_task_inner_function::{closure#0}>>::poll>:
42070000: 40c10133     \tsub\tsp, sp, t3
42070004: 000000ef     \tjal\t0x42063150 <od_device_xteink_x4::app::run::<C>::{closure#0}>

42063150 <od_device_xteink_x4::app::run::<C>::{closure#0}>:
42063150: 7111         \taddi\tsp, sp, -0x100
42063154: 8082         \tret
"""


class CheckStackTest(unittest.TestCase):
    def test_inlined_layout(self):
        chain, total = check_stack.analyze_call_chain(INLINED_DISASM)
        self.assertEqual(len(chain), 2)
        self.assertEqual(chain[0][1], 0x730)
        self.assertEqual(chain[1][1], 0x100 + 0x45F0)
        self.assertEqual(total, 1840 + 18160)

    def test_split_inner_coroutine_layout(self):
        chain, total = check_stack.analyze_call_chain(SPLIT_DISASM)
        self.assertEqual(len(chain), 3)
        self.assertEqual(chain[0][1], 32)
        self.assertEqual(chain[1][1], 11120)
        self.assertEqual(chain[2][1], 90304)
        self.assertEqual(total, 32 + 11120 + 90304)

    def test_unknown_prologue_rejected(self):
        with self.assertRaises(ValueError):
            check_stack.analyze_call_chain(UNKNOWN_PROLOGUE_DISASM)

    def test_compressed_li_slli_constant_formation_accepted(self):
        # LLVM emits `c.li a2, 0x17; c.slli a2, 0x8; sub sp, sp, a2` for 256B-aligned frames.
        self.assertEqual(
            check_stack.prologue_alloc(
                ["addi sp, sp, -0x100", "li a2, 0x17", "slli a2, a2, 0x8", "sub sp, sp, a2"],
                "slli_const_example",
            ),
            0x1800,
        )

    def test_unsupported_register_modification_invalidates_tracked_constant(self):
        # Register-variable shift or slli from an untracked source must invalidate a2.
        with self.assertRaises(ValueError):
            check_stack.prologue_alloc(
                ["li a2, 16", "sll a2, a2, a0", "sub sp, sp, a2"], "var_shift_example"
            )
        with self.assertRaises(ValueError):
            check_stack.prologue_alloc(
                ["li a2, 16", "slli a2, s0, 8", "sub sp, sp, a2"], "unknown_src_slli"
            )
        # Load replacing a tracked constant must invalidate a2 and reject sub sp, sp, a2.
        with self.assertRaises(ValueError):
            check_stack.prologue_alloc(
                ["li a2, 16", "lw a2, 0(s0)", "sub sp, sp, a2"], "load_example"
            )
        # addi from an unknown source register must also invalidate a2.
        with self.assertRaises(ValueError):
            check_stack.prologue_alloc(
                ["li a2, 16", "addi a2, s0, 4", "sub sp, sp, a2"], "unknown_src_addi"
            )

    def test_task_constructor_past_app_run_pushes_over_budget(self):
        # main poll (1840 B) + app::run (3984 B) = 5824 B (well under budget alone),
        # but app::run calls UninitCell::write_in_place (7088 B) while still live -> 12912 B.
        disasm = """\
4206958c <<embassy_executor::raw::TaskStorage<od_device_xteink_x4::__main::____embassy_main_task::____embassy_main_task_inner_function::{closure#0}>>::poll>:
4206958c: 8d010113     \taddi\tsp, sp, -0x730
42069590: 000000ef     \tjal\t0x42057678 <od_device_xteink_x4::app::run::{closure#0}>

42057678 <od_device_xteink_x4::app::run::{closure#0}>:
42057678: 7111         \taddi\tsp, sp, -0x100
42057694: 6605         \tlui\ta2, 0x1
42057696: e9060613     \taddi\ta2, a2, -0x170
4205769a: 40c10133     \tsub\tsp, sp, a2
4205769e: 000000ef     \tjal\t0x42060b54 <<embassy_executor::raw::util::UninitCell<od_device_xteink_x4::app::__ble_peripheral_task_task>>::write_in_place>

42060b54 <<embassy_executor::raw::util::UninitCell<od_device_xteink_x4::app::__ble_peripheral_task_task>>::write_in_place>:
42060b54: 7111         \taddi\tsp, sp, -0x100
42060b58: 6609         \tlui\ta2, 0x2
42060b5c: ab060613     \taddi\ta2, a2, -0x550
42060b60: 40c10133     \tsub\tsp, sp, a2
42060b64: 8082         \tret
"""
        chain, total = check_stack.analyze_call_chain(disasm)
        self.assertEqual(len(chain), 3)
        self.assertEqual([sz for _, sz in chain], [1840, 3984, 7088])
        self.assertEqual(total, 12912)
        # main+app::run (5824 B) alone would appear safe (+3 KiB above floor),
        # but including the 7088 B task constructor pushes remaining below MIN_REMAINING_BYTES.
        reserved = check_stack.MIN_REMAINING_BYTES + (1840 + 3984) + 3_000
        self.assertGreaterEqual(reserved - (1840 + 3984), check_stack.MIN_REMAINING_BYTES)
        self.assertLess(reserved - total, check_stack.MIN_REMAINING_BYTES)


if __name__ == "__main__":
    unittest.main()
