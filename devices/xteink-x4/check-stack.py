#!/usr/bin/env python3
"""Verify X4 ELF reserved stack and main->app::run call-path stack frames."""
import re
import shutil
import subprocess
import sys
from pathlib import Path

MIN_RESERVED_BYTES = 24 * 1024  # 24 KiB reserved floor (matches nRF52 coex floor)
MIN_REMAINING_BYTES = 16 * 1024  # 16 KiB headroom beyond heaviest 8-frame chain

FUNC_HEADER_RE = re.compile(r"^[0-9a-f]+ <(.+)>:$")
CALL_TARGET_RE = re.compile(r"\b(?:jal|jalr|j|call|tail)\b[^<]*<(.+?)(?:\+0x[0-9a-f]+)?>\s*$")
BRANCH_OR_CALL_RE = re.compile(r"\b(?:jal|jalr|call|tail|ret|jr|beq|bne|blt|bge|bltu|bgeu|beqz|bnez)\b")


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


STORE_OPS = frozenset({"sb", "sh", "sw", "sd", "c.sw", "c.swsp", "c.sd", "c.sdsp", "fsw", "fsd"})
INSN_DEST_RE = re.compile(r"(?:\t|\s{2,}|^)([a-z][a-z0-9.]*)\s+([a-z][a-z0-9]*),")


def prologue_alloc(lines: list[str], func_name: str) -> int:
    """Compute RISC-V stack allocation in a function prologue; reject unknown sp writes."""
    alloc = 0
    regs: dict[str, int] = {}
    for line in lines[:32]:
        if BRANCH_OR_CALL_RE.search(line):
            break
        m = re.search(r"\baddi\s+sp,\s*sp,\s*(-?(?:0x[0-9a-f]+|\d+))", line)
        if m:
            val = int(m.group(1), 0)
            if val < 0:
                alloc += -val
            continue
        m = re.search(r"\blui\s+(\w+),\s*(0x[0-9a-f]+|\d+)", line)
        if m:
            regs[m.group(1)] = int(m.group(2), 0) << 12
            continue
        m = re.search(r"\baddi\s+(\w+),\s*(\w+),\s*(-?(?:0x[0-9a-f]+|\d+))", line)
        if m:
            dst, src, imm = m.group(1), m.group(2), int(m.group(3), 0)
            if src in regs:
                regs[dst] = regs[src] + imm
            else:
                regs.pop(dst, None)
            continue
        m = re.search(r"\bli\s+(\w+),\s*(-?(?:0x[0-9a-f]+|\d+))", line)
        if m:
            regs[m.group(1)] = int(m.group(2), 0)
            continue
        m = re.search(r"\bslli\s+(\w+),\s*(\w+),\s*(0x[0-9a-f]+|\d+)", line)
        if m:
            dst, src, shamt = m.group(1), m.group(2), int(m.group(3), 0)
            if src in regs and 0 <= shamt < 32:
                regs[dst] = (regs[src] << shamt) & 0xFFFFFFFF
            else:
                regs.pop(dst, None)
            continue
        m = re.search(r"\bsub\s+sp,\s*sp,\s*(\w+)", line)
        if m:
            reg = m.group(1)
            if reg not in regs:
                raise ValueError(f"unknown prologue stack sub register {reg!r} in {func_name}")
            alloc += regs[reg]
            continue
        m = re.search(r"\badd\s+sp,\s*sp,\s*(\w+)", line)
        if m:
            reg = m.group(1)
            if reg not in regs:
                raise ValueError(f"unknown prologue stack add register {reg!r} in {func_name}")
            val = regs[reg]
            if val >= (1 << 31):
                val -= 1 << 32
            if val < 0:
                alloc += -val
            continue
        # Reject any other instruction that writes directly to sp.
        if re.search(r"\b[a-z][a-z0-9.]*\s+sp,", line):
            raise ValueError(f"unrecognized prologue sp write in {func_name}: {line.strip()}")
        # Invalidate any tracked register overwritten by an unsupported instruction
        # (such as slli, lw, mv, add, etc.) so stale constants can never be reused.
        dm = INSN_DEST_RE.search(line)
        if dm and dm.group(1) not in STORE_OPS:
            regs.pop(dm.group(2), None)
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
    """Find the heaviest call path from Embassy task poll roots (including main -> app::run -> task constructors)."""
    prologues, callees = parse_disassembly(disasm)
    main_roots = [
        name for name in prologues
        if "____embassy_main_task_inner_function" in name and "::poll" in name
    ]
    targets = [
        name for name in prologues
        if (
            name == "od_device_xteink_x4::app::run::{closure#0}"
            or (
                name.startswith("od_device_xteink_x4::app::run::<")
                and name.endswith("::{closure#0}")
            )
        )
    ]
    if len(main_roots) != 1 or len(targets) > 1:
        raise ValueError(
            f"expected 1 main poll root and <=1 app::run target, found roots={len(main_roots)} targets={len(targets)}"
        )
    main_root = main_roots[0]
    target = targets[0] if targets else None

    # Collect all independent Embassy TaskStorage poll roots (main, ble_peripheral_task,
    # ble_runner_task, board_monitor_task, etc.).
    poll_roots = [
        name for name in prologues
        if name.startswith("<embassy_executor::raw::TaskStorage<") and name.endswith(">::poll")
    ]
    if main_root not in poll_roots:
        poll_roots.append(main_root)

    frame_cache: dict[str, int] = {}

    def frame_of(fn: str) -> int:
        if fn not in frame_cache:
            frame_cache[fn] = prologue_alloc(prologues[fn], fn)
        return frame_cache[fn]

    def heaviest_from(root: str, require_node: str | None) -> tuple[list[str] | None, int]:
        best_path: list[str] | None = None
        best_total = -1

        def dfs(
            node: str, visited: set[str], path: list[str], total: int, saw_required: bool
        ) -> None:
            nonlocal best_path, best_total
            saw_required = saw_required or (require_node is None) or (node == require_node)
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

    # 1. Verify main -> app::run (and walk PAST app::run into callees such as Embassy
    #    UninitCell task constructors that execute while app::run's frame is still live).
    best_path, best_total = heaviest_from(main_root, target)
    if best_path is None:
        raise ValueError(f"no call path found from {main_root} to {target}")

    # 2. Also check every independent Embassy task poll root and take the worst-case chain.
    for root in poll_roots:
        if root == main_root:
            continue
        p, t = heaviest_from(root, None)
        if p is not None and t > best_total:
            best_path, best_total = p, t

    return [(fn, frame_of(fn)) for fn in best_path], best_total


def main() -> int:
    if len(sys.argv) != 2:
        print(f"usage: {sys.argv[0]} <elf-path>", file=sys.stderr)
        return 2
    elf = sys.argv[1]

    nm_tool = find_tool(("nm", "llvm-nm", "riscv32-esp-elf-nm"))
    nm = subprocess.check_output([nm_tool, elf], text=True)
    syms: dict[str, int] = {}
    for line in nm.splitlines():
        parts = line.split(None, 2)
        if len(parts) == 3 and parts[2] in ("_stack_start", "_stack_end"):
            syms[parts[2]] = int(parts[0], 16)
    if "_stack_start" not in syms or "_stack_end" not in syms:
        print(f"ERROR: missing _stack_start/_stack_end symbols in {elf}!", file=sys.stderr)
        return 1
    reserved = syms["_stack_start"] - syms["_stack_end"]

    objdump = find_tool(("llvm-objdump", "rust-objdump", "riscv32-esp-elf-objdump"))
    disasm = subprocess.check_output([objdump, "-d", "-C", elf], text=True)
    try:
        chain, combined = analyze_call_chain(disasm)
    except ValueError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1

    remaining = reserved - combined
    chain_desc = " -> ".join(f"{name.split('::')[-1]}={sz}B" for name, sz in chain)
    print(
        f"X4 stack check: reserved={reserved} B ({reserved / 1024:.1f} KiB), "
        f"chain=[{chain_desc}], combined={combined} B, "
        f"remaining={remaining} B ({remaining / 1024:.1f} KiB) [excludes deeper callees/ISRs]"
    )

    if reserved < MIN_RESERVED_BYTES:
        print(
            f"ERROR: reserved stack {reserved} B is below {MIN_RESERVED_BYTES} B floor!",
            file=sys.stderr,
        )
        return 1
    if remaining < MIN_REMAINING_BYTES:
        print(
            f"ERROR: remaining stack {remaining} B (after main->app::run={combined} B) "
            f"is below {MIN_REMAINING_BYTES} B safe floor!",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
