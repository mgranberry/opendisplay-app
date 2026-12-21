#!/usr/bin/env python3
"""Unit tests for devices/nrf52/check-stack.py."""
import importlib.util
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "nrf52_check_stack", Path(__file__).with_name("check-stack.py")
)
check_stack = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check_stack)


REALISTIC_NRF52_DISASM = """\
00046828 <<embassy_executor::raw::TaskStorage<od_device_xiao_nrf52::____embassy_main_task::____embassy_main_task_inner_function::{closure#0}>>::poll>:
   46828: b580         \tpush\t{r7, lr}
   4682a: f7f7 fa5d    \tbl\t0x3dae8 <od_device_xiao_nrf52::____embassy_main_task::____embassy_main_task_inner_function::{closure#0}> @ imm = #-0x8d42

0003dae8 <od_device_xiao_nrf52::____embassy_main_task::____embassy_main_task_inner_function::{closure#0}>:
   3dae8: b5f0         \tpush\t{r4, r5, r6, r7, lr}
   3daea: af03         \tadd\tr7, sp, #0xc
   3daec: e92d 0f00    \tpush.w\t{r8, r9, r10, r11}
   3daf0: f5ad 4da5    \tsub.w\tsp, sp, #0x5280
   3daf4: b087         \tsub\tsp, #0x1c
   3daf6: 466c         \tmov\tr4, sp
   3daf8: f36f 0404    \tbfc\tr4, #0, #5
   3dafc: 46a5         \tmov\tsp, r4
   3db00: f001 f800    \tbl\t0x3ec00 <od_device_xiao_nrf52::app::run::<C>::{closure#0}>

0003ec00 <od_device_xiao_nrf52::app::run::<C>::{closure#0}>:
   3ec00: e92d 4ff0    \tpush.w\t{r4, r5, r6, r7, r8, r9, r10, r11, lr}
   3ec04: f5ad 4df0    \tsub.w\tsp, sp, #0x7f00
   3ec08: 4770         \tbx\tlr
"""

MOVW_MOVT_SUB_DISASM = """\
00046828 <<embassy_executor::raw::TaskStorage<od_device_nrf52::____embassy_main_task::____embassy_main_task_inner_function::{closure#0}>>::poll>:
   46828: f000 f800    \tbl\t0x46840 <od_device_nrf52::app::run_thread_only::<S>::{closure#0}>

00046840 <od_device_nrf52::app::run_thread_only::<S>::{closure#0}>:
   46840: b5f0         \tpush\t{r4, r5, r6, r7, lr}
   46842: f241 2334    \tmovw\tr3, #0x1234
   46846: f2c0 0301    \tmovt\tr3, #0x1
   4684a: ebad 0d03    \tsub.w\tsp, sp, r3
   4684e: 4770         \tbx\tlr
"""

UNKNOWN_PROLOGUE_DISASM = """\
00046828 <<embassy_executor::raw::TaskStorage<od_device_nrf52::____embassy_main_task::____embassy_main_task_inner_function::{closure#0}>>::poll>:
   46828: ebad 0d04    \tsub.w\tsp, sp, r4
   4682c: f000 f800    \tbl\t0x46840 <od_device_nrf52::app::run::<C>::{closure#0}>

00046840 <od_device_nrf52::app::run::<C>::{closure#0}>:
   46840: b084         \tsub\tsp, #0x10
   46842: 4770         \tbx\tlr
"""


class Nrf52CheckStackTest(unittest.TestCase):
    def test_realistic_thumb2_call_chain_and_alignment(self):
        chain, total = check_stack.analyze_call_chain(REALISTIC_NRF52_DISASM)
        self.assertEqual(len(chain), 3)
        self.assertEqual(chain[0][1], 8)
        # 5*4 + 4*4 + 0x5280 + 0x1c + 31 (bfc #0, #5)
        self.assertEqual(chain[1][1], 20 + 16 + 0x5280 + 0x1C + 31)
        # 9*4 + 0x7f00
        self.assertEqual(chain[2][1], 36 + 0x7F00)
        self.assertEqual(total, chain[0][1] + chain[1][1] + chain[2][1])

    def test_movw_movt_and_run_thread_only_target(self):
        chain, total = check_stack.analyze_call_chain(MOVW_MOVT_SUB_DISASM)
        self.assertEqual(len(chain), 2)
        self.assertEqual(chain[0][1], 0)
        self.assertEqual(chain[1][1], 20 + 0x11234)
        self.assertEqual(total, 20 + 0x11234)

    def test_unknown_prologue_rejected(self):
        with self.assertRaises(ValueError):
            check_stack.analyze_call_chain(UNKNOWN_PROLOGUE_DISASM)

    def test_unsupported_register_modification_invalidates_tracked_constant(self):
        with self.assertRaises(ValueError):
            check_stack.prologue_alloc(
                ["movw r3, #0x100", "lsls r3, r3, #2", "sub.w sp, sp, r3"],
                "shift_example",
            )
        with self.assertRaises(ValueError):
            check_stack.prologue_alloc(
                ["movw r3, #0x100", "ldr r3, [r0]", "sub.w sp, sp, r3"],
                "load_example",
            )
        with self.assertRaises(ValueError):
            check_stack.prologue_alloc(
                ["mov r4, sp", "add r4, r0", "mov sp, r4"],
                "clobbered_sp_alias",
            )


    def test_tiny_leaf_epilogue_add_sp_stops_prologue(self):
        self.assertEqual(
            check_stack.prologue_alloc(
                ["sub sp, #0x4", "strb r0, [sp, #0x3]", "add sp, #0x4", "bx lr"],
                "black_box",
            ),
            4,
        )

    def test_inlined_app_run_without_separate_symbol(self):
        inlined_disasm = """\
00030000 <<embassy_executor::raw::TaskStorage<od_device_nrf52::____embassy_main_task_inner_function::{closure#0}>>::poll>:
   30000: push {r4, lr}
   30002: sub sp, #0x18
   30004: bl 0x31000 <od_device_nrf52::____embassy_main_task_inner_function::{closure#0}>

00031000 <od_device_nrf52::____embassy_main_task_inner_function::{closure#0}>:
   31000: push.w {r4, r5, r6, r7, lr}
   31004: sub.w sp, sp, #0x1200
   31008: bx lr
"""
        chain, total = check_stack.analyze_call_chain(inlined_disasm)
        self.assertEqual(len(chain), 2)
        self.assertEqual(total, (8 + 0x18) + (20 + 0x1200))


if __name__ == "__main__":
    unittest.main()
