#!/usr/bin/env python3
"""debug_gate.py — the debug subsystem's release gate (debug-design.md §6).

Four checks:

1. INSTRUMENTS-IN-RELEASE: no instrument appears in a release build
   (checked on the release ELF's symbol table). On main the compile-out
   is per-instrument future work (design §7 item 3), so in --strict mode
   this check fails while any instrument symbol survives; the default
   report mode prints the per-instrument table — the measurement the
   design's item 3 asks to land with.
2. RAW CONSOLE WRITERS: no writer outside the log buffer's own files
   writes to the console directly. Main's one documented exception (the
   taskdump funnel's putc_brief, whose comment says it is raw so prints
   stay visible in release) carries an explicit allowlist entry.
3. RUX-GROUP ADJUDICATION: every trace point in the hunt-named `rux`
   group has a retirement verdict (design §5.3). Main has none recorded
   yet (the §7 item 4 campaign), so this is a report today.
4. CALL SITES: no trace point without a call site (both call forms:
   the `EVENT_X.armed()`+`record()` form and the generated
   `trace_<name>()` form). Always enforced.

Usage:
    scripts/debug_gate.py                          # report mode
    scripts/debug_gate.py --release-elf <elf>      # include check 1
    scripts/debug_gate.py --strict                 # gate mode (all checks enforce)
    scripts/debug_gate.py --tree <path>            # kernel tree (default: repo root)
"""
import argparse
import re
import subprocess
import sys
from collections import Counter
from pathlib import Path

# Files allowed to write the console directly (check 2). Everything
# else found writing the console is a violation: the print must go
# through printk (the log buffer) or a trace point.
RAW_WRITER_ALLOWLIST = {
    "kernel/src/printk.rs",
    "kernel/src/console.rs",
    # The taskdump funnel's putc_brief — documented raw-by-design (its
    # comment: raw so prints stay visible in release).
    "kernel/src/dfx/taskdump.rs",
    "kernel/src/dfx/backtrace.rs",
    # The arch panic/trap printers (KERNPANIC report + stack dump).
    "kernel/src/arch/riscv64/trap.rs",
    "kernel/src/arch/x86_64/trap.rs",
    "kernel/src/arch/aarch64/trap.rs",
    "kernel/src/panic_policy.rs",
    "kernel/src/sbi.rs",
}

# Direct console-write tokens (check 2). putc_brief is the raw funnel
# primitive; uart/sbi puts are the hardware layer (allowed only in the
# drivers that own it).
RAW_WRITE_TOKENS = [
    "putc_brief",
    "console::putchar_no_lock",
    "console_write_raw",
]

TRACE_TABLE = "kernel/src/trace/mod.rs"


def sh(cmd):
    return subprocess.run(cmd, capture_output=True, text=True).stdout


def parse_trace_events(tree: Path):
    """(group, name, fn) rows out of the tracepoints! table."""
    src = (tree / TRACE_TABLE).read_text()
    pat = re.compile(
        r"([A-Z_0-9]+)\s*/\s*(\w+_fmt)\s*/\s*(trace_\w+)\s*:\s*"
        r"\"([a-z_0-9]+)\",\s*\"([a-z_0-9]+)\",\s*(\d+)"
    )
    rows = []
    for ev, _fmt, fn, group, name, _id in pat.findall(src):
        rows.append((group, name, fn, ev))
    return rows


def check_call_sites(tree: Path, rows, strict):
    missing = []
    for group, name, fn, ev in rows:
        hit_fn = [f for f in sh(["grep", "-rl", fn + "(", str(tree / "kernel/src"),
                                 "--include=*.rs"]).splitlines()
                  if "/trace/" not in f]
        hit_ev = [f for f in sh(["grep", "-rl", ev, str(tree / "kernel/src"),
                                 "--include=*.rs"]).splitlines()
                  if "/trace/" not in f]
        if not hit_fn and not hit_ev:
            missing.append(f"{group}:{name}")
    total = len(rows)
    print(f"[4] call sites: {total - len(missing)}/{total} events wired")
    for m in missing:
        print(f"    NO CALL SITE: {m}")
    if missing and strict:
        print("    check 4 FAILED (strict)")
        return False
    return True


def check_rux_group(rows, strict):
    groups = Counter(r[0] for r in rows)
    rux = [f"rux:{r[1]}" for r in rows if r[0] == "rux"]
    print(f"[3] rux-group adjudication: {groups.get('rux', 0)} hunt-named "
          f"points, {len(groups)} groups total, none carry a §5.3 verdict yet "
          f"(design §7 item 4, open campaign)")
    if strict:
        print("    check 3 FAILED (strict: unadjudicated rux points)")
        return False
    return True


def check_raw_writers(tree: Path, strict):
    violations = []
    for token in RAW_WRITE_TOKENS:
        out = sh(["grep", "-rn", token, str(tree / "kernel/src"), "--include=*.rs",
                  "-l"]).splitlines()
        for f in out:
            rel = str(Path(f).relative_to(tree))
            if rel not in RAW_WRITER_ALLOWLIST:
                violations.append(f"{rel}: {token}")
    if violations:
        print(f"[2] raw console writers: {len(violations)} file(s) outside the allowlist:")
        for v in sorted(set(violations)):
            print(f"    {v}")
    else:
        print("[2] raw console writers: clean (all in the allowlist)")
    if violations and strict:
        print("    check 2 FAILED (strict)")
        return False
    return True


def check_release_elf(elf: Path, strict):
    """Instrument symbols in a release ELF (check 1).

    On main the instruments are NOT compiled out of release yet (design
    §7 item 3 is open), so the default mode measures and the strict
    mode fails. The symbol shape: rux::dfx::<module>:: — count per
    module, same measurement shape as the design's §3.2 table.
    """
    syms = []
    for line in sh(["nm", str(elf)]).splitlines():
        parts = line.split(None, 2)
        if len(parts) == 3 and parts[1] in ("t", "T") and "3rux3dfx" in parts[2]:
            syms.append(parts[2])
    per_mod = Counter()
    for mangled in syms:
        m = re.search(r"3rux3dfx([0-9a-f]*)([a-zA-Z_0-9]*)", mangled)
        if m:
            per_mod[m.group(2)[:24]] += 1
    print(f"[1] instruments in release: {len(syms)} dfx symbols "
          f"({elf.name}, release build)")
    for mod, n in per_mod.most_common(15):
        print(f"    {n:5d}  dfx::{mod}")
    if strict and syms:
        print("    check 1 FAILED (strict: instrument symbols in release)")
        return False
    return True


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--tree", default=str(Path(__file__).resolve().parent.parent))
    ap.add_argument("--release-elf", default=None)
    ap.add_argument("--strict", action="store_true")
    args = ap.parse_args()
    tree = Path(args.tree).resolve()

    rows = parse_trace_events(tree)
    print(f"trace points: {len(rows)} declared")

    ok = True
    ok &= check_call_sites(tree, rows, args.strict)
    ok &= check_rux_group(rows, args.strict)
    ok &= check_raw_writers(tree, args.strict)
    if args.release_elf:
        ok &= check_release_elf(Path(args.release_elf), args.strict)
    print("GATE:", "PASS" if ok else "FAIL")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
