#!/usr/bin/env python3
"""Verify nRF52840 (Cortex-M4 Thumb-2) ELF reserved stack and Embassy call-path stack frames."""
import argparse
import re
import shutil
import subprocess
import sys
from pathlib import Path

MIN_RESERVED_BYTES = 49_152  # 48 KiB reserved RAM floor above .data/.bss/.uninit
MIN_REMAINING_BYTES = 8_192  # 8 KiB headroom beyond worst-case 8-frame Embassy poll chain

FUNC_HEADER_RE = re.compile(r"^[0-9a-f]+ <(.+)>:$")
CALL_TARGET_RE = re.compile(
    r"\b(?:bl|b|b\.w|b\.n)\b[^<]*<(.+?)(?:\+0x[0-9a-f]+)?>\s*(?:@.*)?$"
)
BRANCH_OR_CALL_RE = re.compile(
    r"\b(?:bl|blx|bx|cbz|cbnz|tbb|tbh|b(?:\.[wn])?|b(?:eq|ne|cs|hs|cc|lo|mi|pl|vs|vc|hi|ls|ge|lt|gt|le)(?:\.[wn])?)\b"
)
STORE_OPS = frozenset(
    {"str", "str.w", "strb", "strb.w", "strh", "strh.w", "strd", "stm", "stmia", "stmdb", "vstr"}
)
INSN_DEST_RE = re.compile(r"(?:\t|\s{2,}|^)([a-z][a-z0-9.]*)\s+([a-z][a-z0-9]*),")


def find_tool(names: tuple[str, ...]) -> str:
    for tool in names:
        found = shutil.which(tool)
        if found:
            return found
    sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip()
    for tool in names:
        for path in Path(sysroot).rglob(tool):
            if path.is_file():
                return str(path)
    rustup_home = Path.home() / ".rustup" / "toolchains"
    if rustup_home.is_dir():
        for tool in names:
            for path in sorted(rustup_home.glob(f"*/lib/rustlib/*/bin/{tool}")):
                if path.is_file():
                    return str(path)
    raise SystemExit(f"ERROR: none of {names} found on PATH or in rustup toolchains")


def _count_reg_list(reg_list: str) -> tuple[int, int]:
    """Return (count, bytes_per_reg) for a Thumb/VFP register list like 'r4, r5, lr' or 'd8, d9'."""
    items = [r.strip() for r in reg_list.split(",") if r.strip()]
    if not items:
        return 0, 4
    first = items[0]
    width = 8 if first.startswith("d") else 4
    return len(items), width


def prologue_alloc(lines: list[str], func_name: str) -> int:
    """Compute Thumb-2 stack allocation in a function prologue; reject unknown sp writes."""
    alloc = 0
    regs: dict[str, int] = {}
    sp_alias: dict[str, int] = {}  # reg -> worst-case extra alignment padding from sp

    for line in lines[:32]:
        if BRANCH_OR_CALL_RE.search(line):
            break
        if re.search(r"\bpop(?:\.w)?\s+\{[^}]*\bpc\b", line):
            break

        # push {r4, r5, lr} / push.w {r8, r9, r10, r11} / stmdb sp!, {...}
        m = re.search(r"\b(?:push(?:\.w)?|stmdb\s+sp!,)\s*\{([^}]+)\}", line)
        if m:
            cnt, width = _count_reg_list(m.group(1))
            alloc += cnt * width
            continue

        # vpush {d8, d9, ...}
        m = re.search(r"\bvpush\s+\{([^}]+)\}", line)
        if m:
            cnt, width = _count_reg_list(m.group(1))
            alloc += cnt * width
            continue

        # Pre-indexed store to sp: str.w r4, [sp, #-4]!
        m = re.search(r"\bstr[a-z.]*\s+\w+,\s*\[sp,\s*#-?(0x[0-9a-f]+|\d+)\]!", line)
        if m and "#-" in line:
            alloc += int(m.group(1), 0)
            continue

        # sub sp, #imm  /  sub.w sp, sp, #imm  /  subw sp, sp, #imm
        m = re.search(
            r"\bsub(?:w|\.w)?\s+sp,\s*(?:sp,\s*)?#(0x[0-9a-f]+|\d+)", line
        )
        if m:
            alloc += int(m.group(1), 0)
            continue

        # add sp, #imm  /  add.w sp, sp, #imm  /  addw sp, sp, #imm (epilogue deallocation)
        if re.search(
            r"\badd(?:w|\.w)?\s+sp,\s*(?:sp,\s*)?#(0x[0-9a-f]+|\d+)", line
        ):
            break

        # mov rX, sp (start of dynamic stack alignment sequence)
        m = re.search(r"\bmov(?:\.w)?\s+(\w+),\s*sp\b", line)
        if m:
            dst = m.group(1)
            regs.pop(dst, None)
            sp_alias[dst] = 0
            continue

        # bfc rX, #0, #width (align down to 2^width bytes -> worst-case (2^width - 1) padding)
        m = re.search(r"\bbfc\s+(\w+),\s*#0,\s*#(0x[0-9a-f]+|\d+)", line)
        if m and m.group(1) in sp_alias:
            width = int(m.group(2), 0)
            sp_alias[m.group(1)] = max(sp_alias[m.group(1)], (1 << width) - 1)
            continue

        # bic[.w] rX, rY, #mask
        m = re.search(
            r"\bbic(?:\.w)?\s+(\w+),\s*(\w+),\s*#(0x[0-9a-f]+|\d+)", line
        )
        if m and m.group(2) in sp_alias:
            dst, src, mask = m.group(1), m.group(2), int(m.group(3), 0)
            regs.pop(dst, None)
            sp_alias[dst] = max(sp_alias[src], mask)
            continue

        # mov sp, rX (finish stack alignment)
        m = re.search(r"\bmov(?:\.w)?\s+sp,\s*(\w+)\b", line)
        if m:
            src = m.group(1)
            if src not in sp_alias:
                raise ValueError(
                    f"unknown prologue mov sp, {src!r} in {func_name}: {line.strip()}"
                )
            alloc += sp_alias[src]
            continue

        # movw / movs / mov.w rX, #imm
        m = re.search(r"\bmov(?:w|s|\.w)?\s+(\w+),\s*#(0x[0-9a-f]+|\d+)", line)
        if m:
            dst = m.group(1)
            sp_alias.pop(dst, None)
            regs[dst] = int(m.group(2), 0)
            continue

        # movt rX, #imm
        m = re.search(r"\bmovt\s+(\w+),\s*#(0x[0-9a-f]+|\d+)", line)
        if m:
            dst = m.group(1)
            sp_alias.pop(dst, None)
            if dst in regs:
                regs[dst] = (regs[dst] & 0xFFFF) | (int(m.group(2), 0) << 16)
            continue

        # sub[.w] sp, sp, rX  /  sub sp, rX
        m = re.search(r"\bsub(?:\.w)?\s+sp,\s*(?:sp,\s*)?([a-z][a-z0-9]*)\b", line)
        if m:
            reg = m.group(1)
            if reg not in regs:
                raise ValueError(
                    f"unknown prologue stack sub register {reg!r} in {func_name}"
                )
            alloc += regs[reg]
            continue

        # add[.w] sp, sp, rX  /  add sp, rX (signed negative constant)
        m = re.search(r"\badd(?:\.w)?\s+sp,\s*(?:sp,\s*)?([a-z][a-z0-9]*)\b", line)
        if m:
            reg = m.group(1)
            if reg not in regs:
                raise ValueError(
                    f"unknown prologue stack add register {reg!r} in {func_name}"
                )
            val = regs[reg]
            if val >= (1 << 31):
                val -= 1 << 32
            if val < 0:
                alloc += -val
            continue

        # Non-writeback store multiple to [sp]: stm.w sp, {r3, r4, r5} (does not modify sp)
        if re.search(r"\bstm(?:ia)?(?:\.w)?\s+sp,\s*\{", line):
            continue

        # Reject any other unrecognized instruction that writes directly to sp.
        if re.search(r"\b[a-z][a-z0-9.]*\s+sp,", line):
            raise ValueError(
                f"unrecognized prologue sp write in {func_name}: {line.strip()}"
            )

        # Invalidate any tracked register overwritten by an unsupported instruction.
        dm = INSN_DEST_RE.search(line)
        if dm and dm.group(1) not in STORE_OPS:
            regs.pop(dm.group(2), None)
            sp_alias.pop(dm.group(2), None)

    return alloc


def parse_disassembly(disasm: str) -> tuple[dict[str, list[str]], dict[str, set[str]]]:
    prologues: dict[str, list[str]] = {}
    callees: dict[str, set[str]] = {}
    cur_name: str | None = None
    for line in disasm.splitlines():
        m = FUNC_HEADER_RE.match(line)
        if m:
            cur_name = m.group(1)
            prologues[cur_name] = []
            callees[cur_name] = set()
            continue
        if cur_name is None:
            continue
        if len(prologues[cur_name]) < 32:
            prologues[cur_name].append(line)
        cm = CALL_TARGET_RE.search(line)
        if cm:
            target = cm.group(1)
            if target != cur_name:
                callees[cur_name].add(target)
    return prologues, callees


def analyze_call_chain(disasm: str) -> tuple[list[tuple[str, int]], int]:
    """Find the heaviest call path from Embassy task poll roots (including main -> app::run*)."""
    prologues, callees = parse_disassembly(disasm)
    main_roots = [
        name
        for name in prologues
        if "____embassy_main_task_inner_function" in name and "::poll" in name
    ]
    targets = [
        name
        for name in prologues
        if (
            ("::app::run::" in name or "::app::run_thread_only::" in name)
            and name.endswith("::{closure#0}")
        )
    ]
    if len(main_roots) != 1 or len(targets) > 1:
        raise ValueError(
            f"expected 1 main poll root and <=1 app::run* target, found roots={len(main_roots)} targets={len(targets)}"
        )
    main_root = main_roots[0]
    target = targets[0] if targets else None

    poll_roots = [
        name
        for name in prologues
        if name.startswith("<embassy_executor::raw::TaskStorage<")
        and name.endswith(">::poll")
    ]
    if main_root not in poll_roots:
        poll_roots.append(main_root)

    frame_cache: dict[str, int] = {}

    def frame_of(fn: str) -> int:
        if fn not in frame_cache:
            frame_cache[fn] = prologue_alloc(prologues[fn], fn)
        return frame_cache[fn]

    def heaviest_from(
        root: str, require_node: str | None
    ) -> tuple[list[str] | None, int]:
        best_path: list[str] | None = None
        best_total = -1

        def dfs(
            node: str,
            visited: set[str],
            path: list[str],
            total: int,
            saw_required: bool,
        ) -> None:
            nonlocal best_path, best_total
            saw_required = (
                saw_required or (require_node is None) or (node == require_node)
            )
            if saw_required and total > best_total:
                best_total = total
                best_path = list(path)
            if len(path) >= 8:
                return
            for nxt in callees.get(node, ()):
                if nxt in visited or nxt not in prologues:
                    continue
                visited.add(nxt)
                path.append(nxt)
                dfs(nxt, visited, path, total + frame_of(nxt), saw_required)
                path.pop()
                visited.remove(nxt)

        root_bytes = frame_of(root)
        dfs(root, {root}, [root], root_bytes, root == require_node)
        return best_path, best_total

    best_path, best_total = heaviest_from(main_root, target)
    if best_path is None:
        raise ValueError(f"no call path found from {main_root} to {target}")

    for root in poll_roots:
        if root == main_root:
            continue
        p, t = heaviest_from(root, None)
        if p is not None and t > best_total:
            best_path, best_total = p, t

    return [(fn, frame_of(fn)) for fn in best_path], best_total


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Verify nRF52840 ELF reserved stack and worst-case Embassy poll call chain."
    )
    parser.add_argument("elf", help="Path to compiled thumbv7em-none-eabihf ELF")
    parser.add_argument(
        "--min-reserved",
        type=int,
        default=MIN_RESERVED_BYTES,
        help=f"Minimum reserved stack above __sheap (default: {MIN_RESERVED_BYTES} B)",
    )
    parser.add_argument(
        "--min-remaining",
        type=int,
        default=MIN_REMAINING_BYTES,
        help=f"Minimum remaining stack headroom (default: {MIN_REMAINING_BYTES} B)",
    )
    args = parser.parse_args()

    nm_tool = find_tool(("llvm-nm", "llvm-nm-18", "arm-none-eabi-nm", "nm"))
    nm = subprocess.check_output([nm_tool, args.elf], text=True)
    syms: dict[str, int] = {}
    for line in nm.splitlines():
        parts = line.split(None, 2)
        if len(parts) == 3 and parts[2] in ("_stack_start", "__sheap", "__ebss"):
            syms[parts[2]] = int(parts[0], 16)
    stack_bottom = syms.get("__sheap", syms.get("__ebss"))
    if "_stack_start" not in syms or stack_bottom is None:
        print(
            f"ERROR: missing _stack_start/__sheap symbols in {args.elf}!",
            file=sys.stderr,
        )
        return 1
    reserved = syms["_stack_start"] - stack_bottom

    objdump = find_tool(
        ("llvm-objdump", "llvm-objdump-18", "rust-objdump", "arm-none-eabi-objdump")
    )
    disasm = subprocess.check_output([objdump, "-d", "-C", args.elf], text=True)
    try:
        chain, combined = analyze_call_chain(disasm)
    except ValueError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1

    remaining = reserved - combined
    chain_desc = " -> ".join(f"{name.split('::')[-1]}={sz}B" for name, sz in chain)
    print(
        f"nRF52 stack check: reserved={reserved} B ({reserved / 1024:.1f} KiB), "
        f"chain=[{chain_desc}], combined={combined} B, "
        f"remaining={remaining} B ({remaining / 1024:.1f} KiB) [excludes deeper callees/ISRs]"
    )

    if reserved < args.min_reserved:
        print(
            f"ERROR: reserved stack {reserved} B is below {args.min_reserved} B floor!",
            file=sys.stderr,
        )
        return 1
    if remaining < args.min_remaining:
        print(
            f"ERROR: remaining stack {remaining} B (after chain={combined} B) "
            f"is below {args.min_remaining} B safe floor!",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
