#!/usr/bin/env bash
# coverage-combined.sh — the campaign's headline metric: BOTH profiles merged.
#
# The reference kernel measures coverage across ALL test layers; our two
# layers are complementary (the in-kernel suite lights fs/net internals,
# the userspace kselftest program lights process/mm/sched/arch through
# the real boot path). This script merges both profraw files and reports
# the combined per-subsystem table.
#
# Prerequisites (run both first):
#   make coverage                    -> run/coverage/rux.profraw   (suite)
#   scripts/coverage-kselftest.sh    -> run/coverage-kselftest/rux.profraw
#
# Usage: scripts/coverage-combined.sh [--record]

set -euo pipefail
cd "$(dirname "$0")/.."

TOOLCHAIN_BIN="$HOME/.rustup/toolchains/nightly-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-linux-gnu/bin"
PROFDATA="$TOOLCHAIN_BIN/llvm-profdata"
COVTOOL="$TOOLCHAIN_BIN/llvm-cov"

SUITE_RAW="run/coverage/rux.profraw"
USER_RAW="run/coverage-kselftest/rux.profraw"
SUITE_ELF="run/coverage/rux.elf"
USER_ELF="run/coverage-kselftest/rux.elf"
OUT_DIR="run/coverage-combined"

for f in "$SUITE_RAW" "$USER_RAW"; do
    if [ ! -s "$f" ]; then
        echo "coverage-combined: missing $f" >&2
        echo "  run 'make coverage' and 'scripts/coverage-kselftest.sh' first" >&2
        exit 1
    fi
done

mkdir -p "$OUT_DIR"
echo "=== Per-leg profdata (the exports take profdata, not profraw) ==="
"$PROFDATA" merge -sparse "$SUITE_RAW" -o "$OUT_DIR/suite.profdata"
"$PROFDATA" merge -sparse "$USER_RAW" -o "$OUT_DIR/user.profdata"

echo "=== Combined report (stable line-level union) ==="
# Each profile's counters only match the ELF that generated them (the
# suite boots a unit-test+cov-dump kernel, the userspace test a plain
# cov-dump build), and llvm-cov's multi-object export does NOT union
# the line universes (observed 2026-12-02: -object A -object B
# collapses to the first object's mapping; the historical headline
# drifted 212k -> 194k -> 164k across runs of one round because of
# it). Export each leg's DETAILED mapping against its own preserved
# object and union at the line level in coverage_summary_combined.py.
"$COVTOOL" export "$SUITE_ELF" -instr-profile="$OUT_DIR/suite.profdata" \
    > "$OUT_DIR/suite.detail.json"
"$COVTOOL" export "$USER_ELF" -instr-profile="$OUT_DIR/user.profdata" \
    > "$OUT_DIR/user.detail.json"
python3 scripts/coverage_summary_combined.py \
    "$OUT_DIR/suite.detail.json" "$OUT_DIR/user.detail.json" \
    $(find kernel/src -name '*.rs' | sort) | tee "$OUT_DIR/report.txt"

if [ "${1:-}" = "--record" ]; then
    mkdir -p docs/development
    cp "$OUT_DIR/report.txt" docs/development/coverage-latest.txt
    echo "recorded: docs/development/coverage-latest.txt"
fi
