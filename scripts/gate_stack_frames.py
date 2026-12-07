#!/usr/bin/env python3
"""Stack-frame gate: no function's kernel-stack frame grows past the baseline.

    python3 scripts/gate_stack_frames.py                 # check the release x86_64 kernel
    python3 scripts/gate_stack_frames.py --kernel ELF    # another build
    python3 scripts/gate_stack_frames.py --update-baseline

The task kernel stack is the reference's THREAD_SIZE (16 KiB).  A frame
that does not fit is a defect at the source, so the frame size of every
function is gated: this script disassembles the kernel, measures each
function's stack reservation — 8 bytes per push plus every `sub
$imm,%rsp`, over the whole function body, which bounds the deepest rsp
reached inside it — and compares every function at or above --min
bytes with scripts/stack_frames_baseline.txt.

  fail  a function at or above --min that is not in the baseline
  fail  a function whose frame exceeds its baseline entry by more than
        --tolerance (a fraction) or --bytes (a floor), whichever is larger
  ok    a function that shrank (refresh the baseline with
        --update-baseline to lower the limit); a growth within the
        tolerance is reported but passes

The baseline is a snapshot of a release x86_64 build; the measurement
is static, so the gate needs no boot.
"""
import argparse
import os
import re
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
BASELINE = os.path.join(HERE, "stack_frames_baseline.txt")
DEFAULT_KERNEL = os.path.join(ROOT, "target/x86_64-unknown-none/release/rux")

LABEL = re.compile(r"^([0-9a-f]+) <(.+)>:$")
INSN = re.compile(r"^\s*([0-9a-f]+):\t(\S+)\s*(.*)$")


def frames(elf, disasm=None):
    """{symbol: frame bytes} for every defined text symbol."""
    if disasm and os.path.exists(disasm):
        with open(disasm, errors="replace") as f:
            lines = f.read().splitlines()
    else:
        lines = subprocess.run(["objdump", "-d", "--no-show-raw-insn", elf],
                               capture_output=True, text=True).stdout.splitlines()
    out = {}
    cur = None
    for line in lines:
        m = LABEL.match(line)
        if m:
            cur = m.group(2)
            out.setdefault(cur, 0)
            continue
        m = INSN.match(line)
        if not m or cur is None:
            continue
        _, op, rest = m.groups()
        if op.startswith("push"):
            out[cur] += 8
        elif op in ("sub", "subq") and rest.endswith(",%rsp"):
            imm = rest.split(",")[0].lstrip("$")
            try:
                v = int(imm, 16) if imm.startswith("0x") else int(imm)
            except ValueError:
                continue
            out[cur] += (v - (1 << 64)) if v >= (1 << 63) else v
    return out


def load_baseline():
    base = {}
    if os.path.exists(BASELINE):
        for line in open(BASELINE):
            line = line.rstrip("\n")
            if not line or line.startswith("#"):
                continue
            size, _, name = line.partition("\t")
            base[name] = int(size)
    return base


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--kernel", default=DEFAULT_KERNEL)
    ap.add_argument("--min", type=int, default=1024,
                    help="frame size (bytes) from which a function is gated")
    ap.add_argument("--disasm", help="reuse an existing `objdump -d` output")
    ap.add_argument("--tolerance", type=float, default=0.25,
                    help="growth allowed against the baseline, as a fraction (default 0.25)")
    ap.add_argument("--bytes", type=int, default=128,
                    help="growth always allowed, in bytes (default 128)")
    ap.add_argument("--update-baseline", action="store_true",
                    help="rewrite the baseline from this build")
    args = ap.parse_args()

    if not os.path.exists(args.kernel):
        sys.exit(f"gate_stack_frames: no such kernel: {args.kernel}")

    got = {n: v for n, v in frames(args.kernel, args.disasm).items() if v >= args.min}

    if args.update_baseline:
        with open(BASELINE, "w") as f:
            f.write("# Stack-frame baseline for scripts/gate_stack_frames.py\n")
            f.write("# frame bytes <TAB> symbol (release x86_64 build; regenerate with --update-baseline)\n")
            for n, v in sorted(got.items(), key=lambda kv: (-kv[1], kv[0])):
                f.write(f"{v}\t{n}\n")
        print(f"gate_stack_frames: baseline rewritten: {len(got)} functions at or above {args.min} bytes")
        return 0

    base = load_baseline()
    if not base:
        sys.exit("gate_stack_frames: no baseline; run with --update-baseline first")

    def over(n, v):
        """Growth beyond the tolerance: the larger of the fraction and the byte floor."""
        return v - base[n] > max(int(base[n] * args.tolerance), args.bytes)

    new = sorted((v, n) for n, v in got.items() if n not in base)
    grew = sorted((v, n) for n, v in got.items() if n in base and over(n, v))
    note = sorted((v, n) for n, v in got.items() if n in base and base[n] < v and not over(n, v))
    shrank = sorted((base[n], got[n], n) for n in got if n in base and got[n] < base[n])

    rc = 0
    for v, n in new:
        print(f"FAIL new   {v:6d}  {n}")
        rc = 1
    for v, n in grew:
        print(f"FAIL grew  {v:6d} (baseline {base[n]})  {n}")
        rc = 1
    for v, n in note:
        print(f"ok    grew  {v:6d} (baseline {base[n]}, within tolerance)  {n}")
    for old, v, n in shrank:
        print(f"ok    shrank {v:6d} (baseline {old})  {n}")
    hint = "" if (rc or not shrank) else " (refresh the baseline with --update-baseline)"
    print(f"gate_stack_frames: {len(got)} functions at or above {args.min} bytes, "
          f"{len(new)} new, {len(grew)} grew beyond tolerance, {len(note)} grew within it, "
          f"{len(shrank)} shrank{hint}")
    return rc


if __name__ == "__main__":
    sys.exit(main())
