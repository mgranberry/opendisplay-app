#!/usr/bin/env python3
"""Unit tests for tools/check_stack.py."""
import importlib.util
import sys
import unittest
from pathlib import Path

_SPEC = importlib.util.spec_from_file_location(
    "check_stack", Path(__file__).with_name("check_stack.py")
)
check_stack = importlib.util.module_from_spec(_SPEC)
assert _SPEC and _SPEC.loader
sys.modules["check_stack"] = check_stack
_SPEC.loader.exec_module(check_stack)


class StackSizesTests(unittest.TestCase):
    def test_parse_stack_sizes_and_address_mapping(self) -> None:
        readobj = """
File: test.elf
Format: elf32-littleriscv
Arch: riscv32
StackSizes [
  Entry {
    Functions: [_ZN4demo4pollE, _ZN4demo10poll_aliasE]
    Size: 0x120
  }
  Entry {
    Functions: [_ZN4demo3fooE]
    Size: 0x40
  }
]
"""
        nm_mangled = """
42000100 T _ZN4demo4pollE
42000100 T _ZN4demo10poll_aliasE
42000200 T _ZN4demo3fooE
"""
        nm_demangled = """
42000100 T demo::poll::<A, B>
42000100 T demo::poll_alias
42000200 T demo::foo
"""
        mangled = check_stack.parse_stack_sizes(readobj)
        self.assertEqual(mangled["_ZN4demo4pollE"], 0x120)
        self.assertEqual(mangled["_ZN4demo10poll_aliasE"], 0x120)
        self.assertEqual(mangled["_ZN4demo3fooE"], 0x40)

        mapped = check_stack.map_stack_sizes_to_demangled(mangled, nm_mangled, nm_demangled)
        # Generic types containing commas must survive intact via address join.
        self.assertEqual(mapped["demo::poll::<A, B>"], 0x120)
        self.assertEqual(mapped["demo::foo"], 0x40)

    def test_rlib_zero_offset_function_sections_join_cleanly_and_rank(self) -> None:
        # In `.rlib` archives with `-ffunction-sections`, every symbol in a `.rcgu.o`
        # member sits at offset `0000000000000000`; ordered `(member, addr)` join must
        # map each symbol cleanly and suppress raw `_ZN` / `_R` duplicates in `--top`.
        mangled_ss = {
            "_ZN8od_proto5smallE": 32,
            "_RNvCs123_8od_proto5heavy": 1536,
        }
        nm_mangled = """
od_proto.0.rcgu.o:
0000000000000000 T _ZN8od_proto5smallE
0000000000000000 T _RNvCs123_8od_proto5heavy
"""
        nm_demangled = """
od_proto.0.rcgu.o:
0000000000000000 T od_proto::small
0000000000000000 T od_proto::heavy
"""
        mapped = check_stack.map_stack_sizes_to_demangled(mangled_ss, nm_mangled, nm_demangled)
        self.assertEqual(mapped["od_proto::small"], 32)
        self.assertEqual(mapped["od_proto::heavy"], 1536)
        ranked = check_stack.rank_top_frames(
            mangled_ss, mapped, substr_filter="od_proto::", limit=5
        )
        self.assertEqual(ranked, [("od_proto::heavy", 1536), ("od_proto::small", 32)])

    def test_stack_sizes_preferred_over_fallback_prologue(self) -> None:
        # Unparseable/exotic prologue instruction is bypassed completely when
        # LLVM `.stack_sizes` provides the exact frame size.
        disasm = """
00000100 <<embassy_executor::raw::TaskStorage<foo::____embassy_main_task_inner_function>>::poll>:
 100: weird_sp_op sp, r9
 104: bl 200 <foo::app::run::{closure#0}>

00000200 <foo::app::run::{closure#0}>:
 200: sub sp, #16
 204: bx lr
"""
        ss = {
            "<embassy_executor::raw::TaskStorage<foo::____embassy_main_task_inner_function>>::poll": 128,
            "foo::app::run::{closure#0}": 64,
        }
        chain, total = check_stack.analyze_call_chain(disasm, "arm", stack_sizes=ss)
        self.assertEqual(total, 192)
        self.assertEqual([(sz, from_ss) for _, sz, from_ss in chain], [(128, True), (64, True)])

    def test_mixed_stack_sizes_and_vendor_blob_fallback(self) -> None:
        disasm = """
00000100 <<embassy_executor::raw::TaskStorage<foo::____embassy_main_task_inner_function>>::poll>:
 100: addi sp, sp, -16
00000104 <.Ltmp0>:
 104: call 200 <vendor_c_blob>

00000200 <vendor_c_blob>:
 200: addi sp, sp, -96
 204: ret
"""
        ss = {
            "<embassy_executor::raw::TaskStorage<foo::____embassy_main_task_inner_function>>::poll": 32,
        }
        chain, total = check_stack.analyze_call_chain(disasm, "riscv32", stack_sizes=ss)
        self.assertEqual(total, 128)
        self.assertEqual([(sz, from_ss) for _, sz, from_ss in chain], [(32, True), (96, False)])

    def test_reserved_stack_supports_both_linker_conventions(self) -> None:
        self.assertEqual(
            check_stack.compute_reserved_stack("3fce0000 B _stack_start\n3fcd8000 B _stack_end\n"),
            0x8000,
        )
        self.assertEqual(
            check_stack.compute_reserved_stack("20040000 B _stack_start\n20020000 B __sheap\n"),
            0x20000,
        )

    def test_heavier_sibling_startup_branch_from_main_is_not_excluded(self) -> None:
        disasm_fwd = """
00000100 <<embassy_executor::raw::TaskStorage<foo::____embassy_main_task_inner_function>>::poll>:
 100: sub sp, #16
 104: bl 200 <foo::app::run::{closure#0}>
 108: bl 300 <setup>

00000200 <foo::app::run::{closure#0}>:
 200: bx lr

00000300 <setup>:
 300: bx lr
"""
        disasm_rev = """
00000100 <<embassy_executor::raw::TaskStorage<foo::____embassy_main_task_inner_function>>::poll>:
 100: sub sp, #16
 104: bl 300 <setup>
 108: bl 200 <foo::app::run::{closure#0}>

00000200 <foo::app::run::{closure#0}>:
 200: bx lr

00000300 <setup>:
 300: bx lr
"""
        ss = {
            "<embassy_executor::raw::TaskStorage<foo::____embassy_main_task_inner_function>>::poll": 128,
            "foo::app::run::{closure#0}": 64,
            "setup": 8192,
        }
        for disasm in (disasm_fwd, disasm_rev):
            chain, total = check_stack.analyze_call_chain(disasm, "arm", stack_sizes=ss)
            self.assertEqual(total, 8320)
            self.assertEqual(chain[-1][0], "setup")

        disasm_absent = """
00000100 <<embassy_executor::raw::TaskStorage<foo::____embassy_main_task_inner_function>>::poll>:
 100: bl 300 <setup>

00000200 <foo::app::run::{closure#0}>:
 200: bx lr

00000300 <setup>:
 300: bx lr
"""
        with self.assertRaises(ValueError):
            check_stack.analyze_call_chain(disasm_absent, "arm", stack_sizes=ss)


class FallbackPrologueTests(unittest.TestCase):
    def test_arm_fallback_tracks_push_sub_and_rejects_unknown_sp(self) -> None:
        lines = [
            " 100: push.w {r4, r5, r6, lr}",
            " 104: sub.w sp, sp, #0x400",
        ]
        self.assertEqual(check_stack.fallback_prologue("arm", lines, "ok"), 16 + 0x400)
        with self.assertRaises(ValueError):
            check_stack.fallback_prologue("arm", [" 100: sub sp, r7"], "bad")

    def test_arm_fallback_handles_predicated_epilogue_and_shrink_wrapping(self) -> None:
        # Short branchless function with Thumb-2 IT block epilogue before panic call.
        predicated_epilogue = [
            " 6772c: push {r7, lr}",
            " 6772e: mov r7, sp",
            " 67730: sub sp, #0x8",
            " 67732: cmp r0, #0x2",
            " 67734: itttt ls",
            " 6773e: addls sp, #0x8",
            " 67740: popls {r7, pc}",
            " 67742: bl 1000 <core::panicking::panic_bounds_check>",
        ]
        self.assertEqual(
            check_stack.fallback_prologue("arm", predicated_epilogue, "num_char_count_bits"),
            16,
        )

        # Predicated addlo sp, #0x64 + poplo.w epilogue.
        predicated_wide = [
            " 3d9f0: push.w {r4, r5, r6, r7, lr}",
            " 3d9f4: sub sp, #0x64",
            " 3da04: itt lo",
            " 3da06: addlo sp, #0x64",
            " 3da08: poplo.w {r4, r5, r6, r7, pc}",
        ]
        self.assertEqual(
            check_stack.fallback_prologue("arm", predicated_wide, "wide_pred"),
            20 + 0x64,
        )

        # Shrink-wrapped early exit (`it ne; bxne lr`) BEFORE `push {r7, lr}; sub sp, #0x10`.
        shrink_wrapped = [
            " 431e: ldrb.w r1, [r0, #0x91]",
            " 4322: cmp r1, #0x1",
            " 4324: it ne",
            " 4326: bxne lr",
            " 4328: push {r7, lr}",
            " 432a: mov r7, sp",
            " 432c: sub sp, #0x10",
        ]
        self.assertEqual(
            check_stack.fallback_prologue("arm", shrink_wrapped, "on_abort"),
            24,
        )

        # A conditional return leaves the saved registers on the fall-through path.
        split_frame = [
            " 100: push {r7, lr}",
            " 102: cmp r0, #0",
            " 104: it eq",
            " 106: popeq {r7, pc}",
            " 108: sub.w sp, sp, #0x400",
        ]
        self.assertEqual(check_stack.fallback_prologue("arm", split_frame, "split"), 1032)

        # Unknown conditional `sub<cond> sp` must still fail loud.
        with self.assertRaises(ValueError):
            check_stack.fallback_prologue("arm", [" 100: subls sp, #0x8"], "bad_cond_sub")

    def test_riscv_fallback_tracks_li_slli_and_rejects_dynamic_sll(self) -> None:
        lines = [
            " 100: li a2, 0x17",
            " 104: slli a2, a2, 0x8",
            " 108: sub sp, sp, a2",
        ]
        self.assertEqual(check_stack.fallback_prologue("riscv32", lines, "ok"), 0x1700)
        with self.assertRaises(ValueError):
            check_stack.fallback_prologue(
                "riscv32",
                [" 100:\tli\ta2, 0x17", " 104:\tsll\ta2, a2, a3", " 108:\tsub\tsp, sp, a2"],
                "bad",
            )


if __name__ == "__main__":
    unittest.main(verbosity=2)
