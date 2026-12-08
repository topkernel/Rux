#!/usr/bin/env python3
# MIT License
# Copyright (c) 2026 Fei Wang

"""Inline asm flags gate.

`options(preserves_flags)` tells the compiler that an `asm!` block
leaves the flags register alone (EFLAGS on x86_64, NZCV on aarch64;
riscv64 has no flags register). The compiler uses that promise: it may
keep the result of a comparison in the flags across the block and place
the conditional jump after it. When the block does write the flags, the
jump reads the flags of the last instruction of the block instead.

The one instance so far: the x86_64 preempt count add (`lock add`,
commit 7e95b1451, 2026-12-06) carried `preserves_flags`. A locked
addition writes the arithmetic flags. In the virtio-input probe the
compiler kept `is_pointer` in EFLAGS across the preempt disable of a
spinlock acquisition and branched on the flags of the addition: the
keyboard was stored as the pointer and the touchscreen was dropped
(2026-12-08).

This gate reads every `asm!` block in kernel/src, finds the
architecture of each block (the file's arch directory, an enclosing
`mod x86_64` / `mod aarch64` block, or the enclosing `#[cfg(feature
= "...")]` block) and fails when a block that promises to preserve the
flags starts a statement with an instruction that writes them. The
check is textual, so the mnemonic tables below are the rule: a new
instruction is reviewed by hand and added here.

Exit codes: 0 = clean, 1 = violation found.

Usage:
    python3 scripts/asm_flags_gate.py           # check
    python3 scripts/asm_flags_gate.py --list    # every block with its architecture
"""

import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
KERNEL_SRC = os.path.join(ROOT, "kernel", "src")
ARCHES = ("x86_64", "aarch64", "riscv64")

# x86_64 instructions that write EFLAGS. mov, lea, xchg, not, bswap,
# cpuid, rdtsc, the fences, crc32 and the SIMD register moves do not.
X86_FLAG_WRITERS = {
    "add", "adc", "sub", "sbb", "cmp", "neg", "inc", "dec", "mul",
    "imul", "div", "idiv", "and", "or", "xor", "test", "shl", "sal",
    "shr", "sar", "rol", "ror", "rcl", "rcr", "shld", "shrd", "bt",
    "bts", "btr", "btc", "bsf", "bsr", "tzcnt", "lzcnt", "popcnt",
    "bzhi", "blsi", "blsr", "blsmsk", "cmpxchg", "xadd", "clc", "stc",
    "cmc", "cld", "std", "cli", "sti", "clac", "stac", "popf", "popfd",
    "popfq", "iret", "iretd", "iretq", "sysret", "sysretq", "sysretl",
    "lar", "lsl", "verr", "verw", "arpl", "rdrand", "rdseed", "enqcmd",
    "enqcmds", "adcx", "adox", "cmpsb", "cmpsw", "cmpsd", "cmpsq",
    "scasb", "scasw", "scasd", "scasq", "aaa", "aad", "aam", "aas",
    "daa", "das", "xbegin",
}
X86_PREFIXES = {
    "lock", "rep", "repe", "repz", "repne", "repnz", "data16", "rex",
    "rex64", "notrack", "bnd", "cs", "ds", "es", "fs", "gs", "ss",
}

# aarch64 instructions that write NZCV (the forms without the `s`
# suffix, and the register, shift and extend aliases, do not).
AARCH64_FLAG_WRITERS = {
    "adds", "subs", "adcs", "sbcs", "ands", "cmp", "cmn", "tst",
    "fcmp", "fcmpe", "ccmp", "ccmpe", "fccmp", "fccmpe",
}

STRING = re.compile(r'"(?:[^"\\]|\\.)*"')
MOD_ARCH = re.compile(r"\b(?:pub(?:\([^)]*\))?\s+)?mod\s+(%s)\b" % "|".join(ARCHES))
CFG_FULL = re.compile(r"^\s*#\[cfg\((.*)\)\]\s*$")
CFG_ANY = re.compile(r"#\[cfg\(([^]]*)\)\]")
LBRACE = re.compile(r"[{]")
FEATURE = re.compile(r'feature\s*=\s*"(%s)"' % "|".join(ARCHES))


def cfg_arches(expr):
    """Architectures a cfg expression can be compiled for."""
    text = expr.strip()
    if text.startswith("not(") and text.endswith(")"):
        inner = cfg_arches(text[4:-1])
        return tuple(a for a in ARCHES if a not in inner)
    # The expressions in this tree are one feature test, `any(...)`,
    # `all(...)` and `not(...)` of feature tests; for the latter the
    # intersection is taken over the parts that each allow.
    head = re.match(r"^(any|all)\((.*)\)$", text, re.S)
    if head:
        parts = split_args(head.group(2))
        sets = [set(cfg_arches(p)) for p in parts]
        if head.group(1) == "any":
            return tuple(a for s in sets for a in s)
        return tuple(a for a in ARCHES if all(a in s for s in sets))
    feats = FEATURE.findall(text)
    if feats:
        return tuple(dict.fromkeys(feats))
    # A test on something other than a feature: no information.
    return ARCHES


def split_args(text):
    parts, depth, start = [], 0, 0
    for i, c in enumerate(text):
        if c == "(":
            depth += 1
        elif c == ")":
            depth -= 1
        elif c == "," and depth == 0:
            parts.append(text[start:i])
            start = i + 1
    parts.append(text[start:])
    return parts


def file_arch(path):
    norm = path.replace(os.sep, "/")
    for arch in ARCHES:
        if f"/arch/{arch}/" in norm:
            return arch
    return None


def arch_of_lines(path):
    """Per line, the architectures an `asm!` written on that line is
    built for (a tuple; the first entry names the instruction set when
    the line is built for one)."""
    default = (file_arch(path),) if file_arch(path) else None
    arches = []
    stack = []  # (brace depth of the block's interior, architectures)
    pending = None  # architectures of an attribute waiting for its item
    depth = 0
    lines = open(path, encoding="utf-8", errors="replace").read().split("\n")
    for line in lines:
        attrs = CFG_ANY.findall(line)
        record = None
        if pending is not None:
            record = pending
        if CFG_FULL.search(line) and not LBRACE.search(line):
            # an attribute line of its own: the item follows
            pending = tuple(a for attr in attrs for a in cfg_arches(attr)) or pending
            arches.append(pending)
            continue
        code = re.sub(r'"(?:[^"\\]|\\.)*"', '""', line)
        code = code.split("//", 1)[0]
        opens, closes = code.count("{"), code.count("}")
        if record is None:
            inside = [a for d, a in stack if d <= depth]
            record = inside[-1] if inside else default
        if attrs:
            # the attribute and its item share the line
            allowed = tuple(a for attr in attrs for a in cfg_arches(attr))
            record = tuple(a for a in (record or ARCHES) if a in allowed) or allowed
        arches.append(record)
        mod = MOD_ARCH.search(code)
        if mod and opens:
            stack.append((depth + 1, (mod.group(1),)))
        if pending is not None and opens:
            stack.append((depth + 1, pending))
            pending = None
        elif pending is not None and ";" in code:
            pending = None
        depth += opens - closes
        while stack and stack[-1][0] > depth:
            stack.pop()
    return arches


def find_blocks(text):
    """Yield (line number, inner text) for every asm!( ... ) call."""
    for m in re.finditer(r"(?<![A-Za-z0-9_])asm!\s*\(", text):
        depth, i = 1, m.end()
        while i < len(text) and depth:
            c = text[i]
            if c == '"':
                i = STRING.match(text, i).end()
                continue
            if c == "(":
                depth += 1
            elif c == ")":
                depth -= 1
            i += 1
        yield text.count("\n", 0, m.start()), text[m.end():i - 1]


def statements(template):
    for raw in re.split(r"[;\n]", template):
        words = re.findall(r"[A-Za-z_][A-Za-z0-9_'.]*", raw)
        while words and words[0].lower() in X86_PREFIXES:
            words = words[1:]
        if words:
            yield words[0]


def flag_writers(template, arch):
    table = {"x86_64": X86_FLAG_WRITERS, "aarch64": AARCH64_FLAG_WRITERS}.get(arch)
    if not table:
        return []
    hits = set()
    for word in statements(template):
        low = word.lower()
        if low in table or (arch == "x86_64" and low[-1:] in "bwql" and low[:-1] in table):
            hits.add(word)
    return sorted(hits)


def main():
    listing = "--list" in sys.argv[1:]
    files = []
    for directory, _, names in os.walk(KERNEL_SRC):
        files += [os.path.join(directory, n) for n in sorted(names) if n.endswith(".rs")]
    blocks = 0
    rc = 0
    for path in sorted(files):
        text = open(path, encoding="utf-8", errors="replace").read()
        arches = None
        for line, inner in find_blocks(text):
            if "preserves_flags" not in inner:
                continue
            blocks += 1
            if arches is None:
                arches = arch_of_lines(path)
            arch = arches[line][0] if line < len(arches) and arches[line] else None
            template = " ".join(STRING.findall(inner))
            hits = flag_writers(template, arch)
            rel = os.path.relpath(path, ROOT)
            if listing:
                print(f"{rel}:{line + 1}: [{arch or 'generic'}] {template[:110]}")
            if hits:
                rc = 1
                print(
                    f"asm_flags_gate: FAIL {rel}:{line + 1}: this block promises to "
                    f"preserve the flags and writes them ({', '.join(hits)} on "
                    f"{arch}). A locked arithmetic instruction sets the arithmetic "
                    f"flags like an unlocked one; drop preserves_flags from the "
                    f"options (the compiler then keeps comparison results out of "
                    f"the flags across the block)."
                )
    if not listing:
        print(
            f"asm_flags_gate: {'FAIL' if rc else 'OK'} ({blocks} asm! blocks with "
            f"preserves_flags checked)"
        )
    return rc


if __name__ == "__main__":
    sys.exit(main())
