#!/bin/bash
# perf-gate.sh — one-command merge-gate performance check (user policy
# 2026-10-25, AGENTS.md "tiered perf gate").
#
#   Tier 1  one quiet OpenHarmony boot of the DEFAULT release kernel
#           (scripts/test/tier1_boot.py: q35, KVM, smp2; 300 s settle,
#           60 s passive window; about 7 minutes per boot). Standard interfaces only: procfs and
#           tracefs, read by the guest probe test/t1probe.c, plus the
#           scheduler census lines the kernel prints with
#           trace_event=wwcensus. No instrumented kernel build.
#           Checks: boot (panic/OOM), census counts, tick delivery,
#           syscall rate, per-op in-kernel duration (sys_enter/sys_exit
#           pairs), quiet-window rates and free memory. Bands:
#           docs/development/perf-gate-tier1.json.
#   Tier 2  pbench P1-P7 boot (scripts/test/pbench_boot.py) -> median compare
#           vs the KVM debug-class anchor column (medians only; p99 is
#           host-noise-dominated — perf-report.md 8.5)
#   Tier 3  IF=0 share: needs the EFLAGS probe hooks compiled into the
#           kernel; a release kernel reports SKIP (NO-DATA) for it.
#
# Boots are sequential and this script runs at most one QEMU at a
# time; it refuses to start when 2+ foreign QEMUs are already up
# (host-capacity discipline). Every FAIL prints the rerun-once rule
# (same as the LTP flake policy): rerun in isolation before calling a
# regression.
#
# Baseline update rule: Tier 1 bands live in
# docs/development/perf-gate-tier1.json and are regenerated with
#   scripts/test/tier1_boot.py --propose <run dirs that passed>
# from runs that passed their own gate; refresh that file in the same
# commit that changes the kernel's performance. Tier 2 anchors are the
# table in tier2_check and mirror docs/development/perf-gate-baseline.md.
#
# Usage: scripts/perf-gate.sh [--tiers 1,2] [--kernel PATH] [--tag NAME]
#                        [--settle 300] [--secs 480] [--skip-boot]
#                        [--log DIR] [--pbench-baseline FILE]
#   --skip-boot --log DIR   re-judge an existing Tier-1 run directory
#                            (work/tier1/<tag>: serial.log + report.txt)
#   --settle N              Tier-1 probe start time in guest uptime
#   --secs N                the old horizon; mapped to --settle N-180
#   --pbench-baseline       a pbench results file whose medians are the
#                            anchor (default: the KVM debug-class column)
# Env: ACCEL, T1_BASELINE (Tier-1 band file), PB_KERNEL, PB_ACCEL

set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
RUN_BASE="${RUN_BASE:-/tmp/perf-gate}"
mkdir -p "$RUN_BASE"
TIERS="1"
KERNEL=""
TAG="gate-$(date +%m%d-%H%M)"
SETTLE=""
SECS=""
SKIP_BOOT=0
LOG=""
PB_BASELINE=""
T1_BASELINE="${T1_BASELINE:-$ROOT/docs/development/perf-gate-tier1.json}"

while [ $# -gt 0 ]; do
    case "$1" in
        --tiers) TIERS="$2"; shift 2 ;;
        --kernel) KERNEL="$2"; shift 2 ;;
        --tag) TAG="$2"; shift 2 ;;
        --settle) SETTLE="$2"; shift 2 ;;
        --secs) SECS="$2"; shift 2 ;;
        --skip-boot) SKIP_BOOT=1; shift ;;
        --log) LOG="$2"; SKIP_BOOT=1; shift 2 ;;
        --pbench-baseline) PB_BASELINE="$2"; shift 2 ;;
        *) echo "unknown arg: $1" >&2; exit 2 ;;
    esac
done
# --secs was the whole boot horizon of the old syscost gate (780 s then,
# 480 s now); the probe phases after the settle time take about 110 s
# (window, counting, the per-op loops, the tick check, the census tail).
# The settle time is counted from boot: the boot burst of the standard
# image ends by 180 s (trend rows in scripts/test/tier1_boot.py runs).
[ -z "$SETTLE" ] && [ -n "$SECS" ] && SETTLE=$((SECS - 180))

PASS=0; FAIL=0; SKIP=0
verdict() { # verdict PASS|FAIL|SKIP|INFO <metric> <value> <band> [note]
    local v="$1" m="$2" val="$3" band="$4" note="${5:-}"
    case "$v" in
        PASS) PASS=$((PASS+1)) ;;
        FAIL) FAIL=$((FAIL+1)); note="$note RERUN-ONCE-RULE: rerun in isolation before calling a regression." ;;
        SKIP) SKIP=$((SKIP+1)) ;;
        INFO) : ;;
    esac
    printf '%-5s %-34s %-28s band: %s%s\n' "$v" "$m" "$val" "$band" \
        "${note:+  [$note]}"
}

tier1_run() { # tier1_run <kernel|-> <run dir|-> : the Tier-1 boot and its verdicts
    local kernel="$1" log="$2" args=() rc
    if [ -n "$log" ]; then
        args=(--parse "$log")
        echo "== Tier 1: judging run directory $log =="
    else
        args=(--bzimage "$kernel" --tag "$TAG")
        [ -n "$SETTLE" ] && args+=(--settle "$SETTLE")
        echo "== Tier 1: quiet boot on the default kernel ($kernel), ~7 min =="
    fi
    python3 "$ROOT/scripts/test/tier1_boot.py" "${args[@]}" --baseline "$T1_BASELINE"
    rc=$?
    case "$rc" in
        0) verdict PASS "Tier 1 (all metrics)" "see table above" "" ;;
        1) verdict FAIL "Tier 1 (a metric failed)" "see table above" "" ;;
        2) verdict SKIP "Tier 1" "driver/build failure" "" "see log" ;;

        *) verdict SKIP "Tier 1" "NO-DATA" "" "see log" ;;
    esac
    return $rc
}

tier2_check() {
    echo "== Tier 2: pbench medians =="
    local bz="$1"
    local pbtag="${TAG}-pb"
    # SP-7 re-bank (stress-port r7): the pbench anchor column is now the
    # KVM debug class (x86-FIRST platform priority; TCG cells proved
    # load-hostage: the same kernel read p2 10.1-10.7 at load ~7 and
    # 28.2 at load 5-6 across host windows, while three KVM reps agree
    # within +-1%). Override back to the retired TCG class with
    # PB_ACCEL=tcg,thread=multi — but then the anchor below is the wrong
    # class (see the P2 provenance note in perf-gate-baseline.md).
    # PB_KERNEL overrides. The board runs the image the gate was given
    # (mandate of 2026-12-09: measure on the default RELEASE kernel).
    # Until 2026-12-15 a path with /release/ in it was swapped for the
    # debug image beside it, to match the debug-class anchor column
    # below; the unit suite overwrites that image with the unit-test
    # kernel, and a gate that ran the suite first measured it (one
    # table read +50 to +264 percent against a release image). The
    # anchor column is still the debug-class table: a release board
    # reads FAIL on the fast side of seven rows, as in the reports
    # since 2026-12-12, and a release board against a release board,
    # in one time window with equal null-call and clock rows, is the
    # comparison the reports make by hand.
    local pbz="${PB_KERNEL:-$bz}"
    [ -f "$pbz" ] || pbz="$bz"
    python3 "$ROOT/scripts/test/pbench_boot.py" --bzimage "$pbz" --tag "$pbtag" \
        --accel "${PB_ACCEL:-kvm}" \
        --timeout 1200 > "${RUN_BASE:-$ROOT/run}/perf-gate-$pbtag.log" 2>&1
    local rc=$?
    local res
    # pbench_boot.py writes the PBENCH rows into the boot's serial log
    # (work/pbench-<tag>-serial.log); there is no separate results file,
    # so globbing pbench-results* always missed them (false FAIL).
    res="$ROOT/work/pbench-${pbtag}-serial.log"
    if [ $rc -ne 0 ] || [ -z "$res" ]; then
        verdict FAIL "pbench run" "rc=$rc" "PBENCH DONE rc=0 required"
        return
    fi
    verdict PASS "pbench run" "DONE ($res)" "rc=0"
    # medians vs the anchor
    python3 - "$res" "${PB_BASELINE:-}" <<'EOF'
import re, sys
res, basefile = sys.argv[1], (sys.argv[2] if len(sys.argv) > 2 else "")
# SP-7 re-bank (stress-port r7, 2026-11-03): KVM debug-class anchor —
# median of THREE full boards (sp7pb-kvm1/2/3) on the round-7 kernel
# (main 91de1d04 + SP-7 mm fix), quiet windows (foreign_qemus<=2),
# every rep DONE rc=0; worst spread across reps: write_fsync +11%,
# everything else within a few percent. Supersedes the pb1 smoke
# column (ONE TCG boot, sanity anchor): TCG-class p2 cells were
# load-hostage (same kernel: 10.1-10.7 at load ~7 in r6, 28.2 at
# load 5-6 in r7) while the KVM family is +-1%. Full provenance in
# docs/development/perf-gate-baseline.md (P2_CTXSW ANCHOR
# PROVENANCE). Cross-class comparison (TCG run vs these cells)
# is meaningless. Pass --pbench-baseline <results file> to override.
ANCHOR = {
    "p1_null": 0.300, "p1_clock": 0.371, "p2_ctxsw": 1.242,
    "p3b_cow": 8.075, "p6_write_fsync": 8442.573,
    # key spelling must equal pbench's report_ticks() name (p6_mkdrmdir);
    # the b6 gate run silently skipped this row on the mismatch
    "p6_mkdrmdir": 216.733, "p6_unlink": 54.638,
    "p6_append": 5.189,
}
if basefile:
    for line in open(basefile, errors="replace"):
        f = line.split()
        if len(f) >= 2 and f[0] == "PBENCH" and "med=" in line:
            kv = dict(t.split("=", 1) for t in f if "=" in t)
            if "med" in kv:
                try: ANCHOR[f[1]] = float(kv["med"])
                except ValueError: pass
rows = {}
for line in open(res, errors="replace"):
    f = line.split()
    if len(f) >= 2 and f[0] == "PBENCH":
        kv = dict(t.split("=", 1) for t in f if "=" in t)
        if "med" in kv:
            try: rows[f[1]] = float(kv["med"])
            except ValueError: pass
fails = 0
for name, med in sorted(rows.items()):
    if name in ANCHOR and ANCHOR[name] > 0:
        ok = 0.8 * ANCHOR[name] <= med <= 1.2 * ANCHOR[name]
        if not ok: fails += 1
        print(("PASS" if ok else "FAIL"), "pbench %s" % name,
              "med=%.3f" % med, "anchor %.3f +-20%%" % ANCHOR[name])
    else:
        print("INFO pbench %s med=%.3f  no anchor (baseline cell PENDING)" % (name, med))
print("INFO pbench note: anchor is the SP-7 KVM debug-class re-bank"
      " (median of 3 boards, round-7 kernel) — treat FAIL as a lead,"
      " rerun before calling a regression")
EOF
}

# ---- preflight: sequential boots, at most this script's own QEMU ----
# pgrep -c prints 0 and exits 1 when it finds none: the former `|| echo 0`
# appended a second zero, and the comparison below read "0<newline>0".
foreign=$(pgrep -c qemu-system 2>/dev/null || true)
foreign=${foreign:-0}
if [ "$SKIP_BOOT" = "0" ] && [ "${foreign:-0}" -ge "${GATE_MAX_FOREIGN:-2}" ]; then
    echo "refusing to boot: $foreign foreign QEMUs already running (host capacity)" >&2
    exit 3
fi

# ---- kernel defaults -------------------------------------------------
if [ -z "$KERNEL" ] && [ "$SKIP_BOOT" = "0" ]; then
    KERNEL="$ROOT/target/x86_64-unknown-none/release/bzImage"
    [ -f "$KERNEL" ] || KERNEL="$ROOT/target/x86_64-unknown-none/debug/bzImage"
fi

echo "perf-gate: tiers=[$TIERS] tag=$TAG kernel=${KERNEL:-none} settle=${SETTLE:-default}"
RC=0

if [[ ",$TIERS," == *,1,* ]]; then
    if [ "$SKIP_BOOT" = "0" ] && [ ! -f "$KERNEL" ]; then
        echo "no kernel at $KERNEL (build with: make build-x86-release)" >&2
        exit 3
    fi
    tier1_run "$KERNEL" "$LOG" > "${RUN_BASE:-$ROOT/run}/perf-gate-$TAG-tier1.log" 2>&1
    RC=$?
    cat "${RUN_BASE:-$ROOT/run}/perf-gate-$TAG-tier1.log"
    if [[ ",$TIERS," == *,3,* ]]; then
        echo "== Tier 3: IF=0 share (EFLAGS probe hooks) =="
        verdict SKIP "IF=0 share" "not measured" "release kernel: no standard interface reports it"
    fi
fi

if [[ ",$TIERS," == *,2,* ]] && [ "$SKIP_BOOT" = "0" ]; then
    tier2_check "$KERNEL"
fi

echo
echo "perf-gate done: see verdicts above (PASS/FAIL/SKIP/INFO per metric)."
echo "FAIL does not auto-block: apply the rerun-once rule, then weigh against"
echo "docs/development/perf-gate-baseline.md and perf-gate-tier1.json."
if [ "$RC" -eq 3 ] || [ "$SKIP" -gt 0 ]; then exit 3; fi
exit $([ "$FAIL" -gt 0 ] && echo 1 || echo 0)
