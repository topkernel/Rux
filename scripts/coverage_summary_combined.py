#!/usr/bin/env python3
# MIT License
# Copyright (c) 2026 Fei Wang

"""Combined-coverage summarizer: line-level UNION of the two legs.

The campaign's two legs boot DIFFERENT kernels (the suite leg a
unit-test+cov-dump build, the kselftest leg a plain cov-dump build), so
each leg's coverage mapping is only valid against its own ELF — and
llvm-cov's multi-object export does not union the line universes the way
the campaign's headline needs (observed 2026-12-02: the -object A
-object B export collapses to the first object's universe, and the
historical headline drifted 212k -> 194k -> 164k across runs of the same
round because of it).

Stable definition, computed HERE from the two legs' DETAILED exports:

  per file:  denominator = |mapped lines in leg A  UNION  leg B|
             numerator  = |executed lines in leg A  UNION  leg B|

A line executed by either leg counts once; a line mapped by either leg
belongs to the measured universe once. The table format matches
coverage_summary.py (overall totals, per-subsystem, worst files).

Usage:
    python3 scripts/coverage_summary_combined.py suite.json user.json \
        [file.rs ...]
"""

import json
import sys
from collections import defaultdict
from pathlib import Path


def subsystem_of(path: str) -> str:
    parts = Path(path).parts
    if len(parts) >= 3 and parts[0] == "kernel" and parts[1] == "src":
        return parts[2] if len(parts) > 3 else "<top>"
    return "<other>"


def line_maps(detailed_json_path: str):
    """Per-file sets: (mapped_line_set, executed_line_set).

    llvm-cov emits ABSOLUTE paths; the summary joins on the
    kernel/src-relative tail so the table matches the source tree.
    """
    with open(detailed_json_path) as f:
        data = json.load(f)
    out = {}
    for f in data["data"][0]["files"]:
        name = f["filename"]
        marker = "kernel/src/"
        if marker in name:
            name = name[name.index(marker):]
        mapped = set()
        executed = set()
        # llvm-cov detail JSON: each file carries `segments` —
        # [line, col, count, hasCount, isRegionEntry, isGapRegion] rows.
        for seg in f.get("segments", []):
            line = seg[0]
            mapped.add(line)
            if seg[2] > 0:
                executed.add(line)
        prev = out.get(name, (set(), set()))
        out[name] = (prev[0] | mapped, prev[1] | executed)
    return out


def main():
    suite_json, user_json = sys.argv[1], sys.argv[2]
    file_args = sys.argv[3:]
    suite = line_maps(suite_json)
    user = line_maps(user_json)

    # The measured universe: every kernel/src file in the source tree
    # (files neither leg maps still show 0% — see coverage_summary.py).
    all_files = list(file_args)
    rows = []  # (path, covered, total)
    for path in all_files:
        s_mapped, s_exec = suite.get(path, (set(), set()))
        u_mapped, u_exec = user.get(path, (set(), set()))
        mapped = s_mapped | u_mapped
        executed = s_exec | u_exec
        rows.append((path, len(executed & mapped), len(mapped)))

    total_c = sum(r[1] for r in rows)
    total_t = sum(r[2] for r in rows)
    pct = 100.0 * total_c / total_t if total_t else 0.0
    print(f"KERNEL COVERAGE (line-level union of the two legs)")
    print(f"  files: {sum(1 for r in rows if r[1] > 0)}/{len(rows)} exercised "
          f"({100.0 * sum(1 for r in rows if r[1] > 0) / len(rows):.1f}%)")
    print(f"  lines: {total_c}/{total_t} ({pct:.1f}%)")

    subs = defaultdict(lambda: [0, 0, 0])  # covered, total, files
    for path, c, t in rows:
        s = subsystem_of(path)
        subs[s][0] += c
        subs[s][1] += t
        subs[s][2] += 1
    print()
    print("subsystem        lines%        lines  files")
    for s in sorted(subs, key=lambda k: -subs[k][1]):
        c, t, n = subs[s]
        p = 100.0 * c / t if t else 0.0
        print(f"{s:<16} {p:5.1f}%  {c:>6}/{t:<8} {n}")

    print()
    print("worst files (lines% ascending, files with any coverage):")
    for path, c, t in sorted(rows, key=lambda r: (r[1] / r[2] if r[2] else 1.0)):
        if t == 0 or c == t:
            continue
        p = 100.0 * c / t
        print(f"{p:7.1f}%  {c}/{t:<8} {path}")


if __name__ == "__main__":
    main()
