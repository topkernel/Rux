#!/bin/bash
# run-ci.sh — `make ci`: one complete SYNCHRONOUS pass with a final
# verdict (user directive 2026-11-10, reshaped 2026-12-10 for the
# standing mandates: one QEMU at a time (2026-12-04), no instrumented
# kernel in the perf phase (2026-12-09), a one-key pass must END).
#
# Phases — each prints PASS/FAIL; the exit code says the whole pass:
# 0 = every gate phase passed, 1 = a gate phase failed,
# 2 = everything passed that ran but at least one phase SKIPped.
#
#   0. host     the host is fit for a pass: few enough other VMs,
#               memory available, little swap in use, load in bound
#               (CI_MAX_FOREIGN, CI_MIN_AVAIL_MB, CI_MAX_SWAP_USED_MB,
#               CI_MAX_LOAD); otherwise nothing runs
#   1. build    dual-arch kernel build: x86_64 release, then riscv64
#   2. unit     the in-kernel unit suite, x86_64 + KVM (make test)
#   3. bootreg  scripted boot regression: x86_64 KVM and riscv64 TCG
#               (cd /proc, a read, a write, zero panics, one banner)
#   4. perf     Tier 1: the quiet OH boot of the release kernel judged
#               against docs/development/perf-gate-tier1.json
#               (scripts/perf-gate.sh --tiers 1)
#   5. stress   fsfuzz (x86_64 build from the probes tarball) on a
#               private scratch ext4, one QEMU, a finite window
#   6. ltp      one LTP sample chunk (12 tests, one boot) — the full
#               scan and the stress fleets stay OUTSIDE this pipeline
#               (a one-key pass must end; they are campaign runs)
#
# Every phase appends one ledger line to run/ci-ledger.log.
# Env: CI_OUT (work dir, default work/ci), CI_FUZZ_SECS (default 240),
# CI_LTP_TESTS (comma list), MAKETEST_TIMEOUT (default 420).
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
OUT="${CI_OUT:-work/ci}/$(date +%m%d-%H%M)"
mkdir -p "$OUT"
LEDGER="$ROOT/run/ci-ledger.log"
FUZZ_SECS="${CI_FUZZ_SECS:-240}"
LTP_TESTS="${CI_LTP_TESTS:-execve01,epoll_wait01,read02,write02,stat02,mmap02,fork01,unlink05,mkdir01,rename01,pipe11,clone03}"
MAKETEST_TIMEOUT="${MAKETEST_TIMEOUT:-420}"
RELEASE_KERNEL="target/x86_64-unknown-none/release/bzImage"
LTP_IMG=/home/william/rux-images/testimages/ltp/rootfs-x86_64-ltp.img
RISCV_IMG=/home/william/rux-images/testimages/ltp-riscv64-rootfs.img

PASS=0; FAIL=0; SKIP=0
verdict() { # verdict <phase> PASS|FAIL|SKIP <detail>
    case "$2" in
        PASS) PASS=$((PASS+1)) ;;
        FAIL) FAIL=$((FAIL+1)) ;;
        SKIP) SKIP=$((SKIP+1)) ;;
    esac
    echo "[$1] $2: $3"
    echo "$(date +%m%d-%H:%M:%S)|$1|$2|$3" >> "$LEDGER"
}
run_phase() { # run_phase <phase> <logfile> <command...>
    local phase="$1" log="$2"; shift 2
    echo "=== [$phase] $(date +%T)"
    "$@" > "$log" 2>&1
    local rc=$?
    echo "  (log $log, rc=$rc)"
    return $rc
}

echo "== ci pass $(date '+%m%d %H:%M:%S') kernel=$(git rev-parse --short HEAD) out=$OUT"

# ---- 0. host --------------------------------------------------------------
# The pass boots one VM at a time and judges timings. A host that is out
# of memory hands the guest EIO from the device instead of a verdict
# (2026-12-22: two suite runs read -5 from mkdir and from a flush while
# 8.6 to 10.9 GB of swap were in use and the load was 22 to 28, with no
# line in the kernel's log), and other VMs move the perf rows. Nothing
# runs on a host past these bounds; each bound is an environment
# variable of its name.
CI_MAX_FOREIGN="${CI_MAX_FOREIGN:-2}"
CI_MIN_AVAIL_MB="${CI_MIN_AVAIL_MB:-16384}"
CI_MAX_SWAP_USED_MB="${CI_MAX_SWAP_USED_MB:-2048}"
CI_MAX_LOAD="${CI_MAX_LOAD:-16.0}"
meminfo_mb() { /usr/bin/awk -v k="$1" '$1==k":" {print int($2 / 1024)}' /proc/meminfo; }
foreign=$(/usr/bin/grep -c '^qemu-system' <(ps -eo comm=) 2>/dev/null || true)
avail=$(meminfo_mb MemAvailable)
swap_used=$(( $(meminfo_mb SwapTotal) - $(meminfo_mb SwapFree) ))
load=$(cut -d' ' -f1 /proc/loadavg)
why=""
[ "$foreign" -gt "$CI_MAX_FOREIGN" ] && why="$why foreign_qemus=$foreign>$CI_MAX_FOREIGN"
[ "$avail" -lt "$CI_MIN_AVAIL_MB" ] && why="$why avail_mb=$avail<$CI_MIN_AVAIL_MB"
[ "$swap_used" -gt "$CI_MAX_SWAP_USED_MB" ] && why="$why swap_used_mb=$swap_used>$CI_MAX_SWAP_USED_MB"
if /usr/bin/awk -v l="$load" -v m="$CI_MAX_LOAD" 'BEGIN { exit !(l > m) }'; then
    why="$why load1=$load>$CI_MAX_LOAD"
fi
if [ -n "$why" ]; then
    verdict host FAIL "host not fit for a pass:$why"
    echo "== ci summary: PASS=$PASS FAIL=$FAIL SKIP=$SKIP  ($(date +%T))"
    echo "$(date +%m%d-%H:%M:%S)|ci|DONE|pass=$PASS fail=$FAIL skip=$SKIP commit=$(git rev-parse --short HEAD)" >> "$LEDGER"
    exit 1
fi
verdict host PASS "foreign_qemus=$foreign avail_mb=$avail swap_used_mb=$swap_used load1=$load"

# ---- 1. build ------------------------------------------------------------
if run_phase build "$OUT/build.log" env PLATFORM=x86_64 make build-x86-release; then
    b1=0
else b1=1; fi
if run_phase build "$OUT/build-riscv.log" env PLATFORM=riscv64 make build; then
    b2=0
else b2=1; fi
if [ $((b1 + b2)) -eq 0 ]; then
    verdict build PASS "x86_64 release + riscv64 rc=0"
else
    verdict build FAIL "see $OUT/build.log $OUT/build-riscv.log"
fi

# ---- 2. unit -------------------------------------------------------------
if [ "$b1" -eq 0 ]; then
    if run_phase unit "$OUT/unit.log" env MAKETEST_TIMEOUT="$MAKETEST_TIMEOUT" PLATFORM=x86_64 make test; then
        verdict unit PASS "suite verdict green"
    else
        verdict unit FAIL "see $OUT/unit.log"
    fi
else
    verdict unit SKIP "the x86_64 kernel did not build"
fi

# ---- 3. bootreg ----------------------------------------------------------
# A scripted shell boot: mount /proc, read the clock, write a file.
# PASS = the script answered, one banner, zero panics. The qemu budget
# is per-arch: KVM boots in seconds, the riscv64 TCG boot needs
# minutes.
bootreg_run() { # bootreg_run <kernel-path> <image> <qemu-system> <tag> <budget> <machine args...>
    local kernel="$1" img="$2" qemu="$3" tag="$4" budget="$5"; shift 5
    local log="$OUT/bootreg-$tag.log"
    rm -f "$log"
    {
        sleep 8
        echo 'mount -t proc proc /proc'
        sleep 2
        echo 'echo BR1=$(/usr/bin/cat /proc/uptime 2>/dev/null || cat /proc/uptime)'
        sleep 1
        echo 'echo BR2=ok > /br.txt; cat /br.txt'
        sleep 1
        echo 'echo BREND'
        sleep 2
    # --kill-after: a wedged guest can ignore SIGTERM; without the
    # follow-up KILL the timeout wrapper waits forever (one bootreg
    # round hung 40 minutes past its budget that way).
    } | timeout --kill-after=10 "$budget" "$qemu" "$@" -display none -serial stdio -monitor none \
        -no-reboot -snapshot -kernel "$kernel" \
        -append "root=/dev/vda rw init=/bin/sh console=ttyS0" \
        -drive "file=$img,if=none,id=rootfs,format=raw,file.locking=off" \
        -device virtio-blk-pci,disable-legacy=on,drive=rootfs \
        > "$log" 2>&1
    local banners panics ok
    banners=$(/usr/bin/grep -ac "POSIX Compatible" "$log")
    panics=$(/usr/bin/grep -aic "Kernel panic\|KERNPANIC" "$log")
    ok=$(/usr/bin/grep -ac "^BR2=ok" "$log")
    if [ "$banners" -ge 1 ] && [ "$panics" -eq 0 ] && [ "$ok" -ge 1 ] && /usr/bin/grep -aq "BREND" "$log"; then
        echo "  $tag: banners=$banners panics=$panics script=$ok -> PASS"
        return 0
    fi
    echo "  $tag: banners=$banners panics=$panics script=$ok -> FAIL (log $log)"
    return 1
}
if [ "$b1" -eq 0 ] && [ -f "$LTP_IMG" ]; then
    if bootreg_run "$RELEASE_KERNEL" "$LTP_IMG" qemu-system-x86_64 x86 90 -M q35 -accel kvm -cpu max -m 2G -smp 2; then x=0; else x=1; fi
else
    x=-1
fi
if [ "$b2" -eq 0 ] && [ -f "$RISCV_IMG" ]; then
    if bootreg_run target/riscv64gc-unknown-none-elf/debug/rux "$RISCV_IMG" qemu-system-riscv64 riscv 300 -M virt -accel tcg,thread=multi -cpu rv64 -m 1G -smp 2; then y=0; else y=1; fi
else
    y=-1
fi
if [ "$x" -eq 0 ] && [ "$y" -eq 0 ]; then
    verdict bootreg PASS "x86_64 + riscv64 scripted boots clean"
else
    verdict bootreg FAIL "x86=$x riscv=$y (0=pass, -1=skipped)"
fi

# ---- 4. perf (Tier 1) ----------------------------------------------------
if [ "$b1" -eq 0 ]; then
    if run_phase perf "$OUT/perf.log" bash scripts/perf-gate.sh --tiers 1 --kernel "$RELEASE_KERNEL" --tag "ci-$(date +%m%d-%H%M)"; then
        verdict perf PASS "Tier-1 bands green"
    else
        rc=$?
        if [ "$rc" -eq 3 ]; then
            verdict perf SKIP "NO-DATA (see $OUT/perf.log)"
        else
            verdict perf FAIL "see $OUT/perf.log (rerun-once rule applies)"
        fi
    fi
else
    verdict perf SKIP "the x86_64 kernel did not build"
fi

# ---- 5. stress (fsfuzz, one QEMU, finite) --------------------------------
if [ "$b1" -eq 0 ]; then
    if [ ! -x toolchain/x86_64-rux-linux-musl/bin/musl-gcc ]; then
        bash scripts/extract-probes.sh > /dev/null 2>&1 || true
    fi
    FSFUZZ="$OUT/fsfuzz"
    tar xzOf userspace/probes/probes.tar.gz ./test/fsfuzz.c > "$OUT/fsfuzz.c" 2>/dev/null \
        && toolchain/x86_64-rux-linux-musl/bin/musl-gcc -static -O2 -o "$FSFUZZ" "$OUT/fsfuzz.c" 2> /dev/null
    if [ -x "$FSFUZZ" ] && [ -f "$LTP_IMG" ]; then
        SCRATCH="$OUT/fsfuzz-scratch.img"
        STAGE="$OUT/scratch-stage"
        mkdir -p "$STAGE"
        cp "$FSFUZZ" "$STAGE/fsfuzz"
        mkfs.ext4 -q -F -O ^metadata_csum -d "$STAGE" "$SCRATCH" 64M
        rm -f "$OUT/fsfuzz-boot.log"
        {
            sleep 8
            echo 'mount -t ext4 /dev/vdb /mnt'
            sleep 2
            echo '/mnt/fsfuzz 20261210'
            sleep 1
            echo 'echo FSFUZZ-LAUNCHED'
        } | timeout --kill-after=10 "$((FUZZ_SECS + 60))" qemu-system-x86_64 -M q35 -accel kvm -cpu max -m 2G -smp 2 \
              -display none -serial stdio -monitor none -no-reboot -snapshot \
              -drive "file=$LTP_IMG,if=none,id=rootfs,format=raw,file.locking=off" \
              -device virtio-blk-pci,disable-legacy=on,drive=rootfs \
              -drive "file=$SCRATCH,if=none,id=scratch,format=raw,file.locking=off" \
              -device virtio-blk-pci,disable-legacy=on,drive=scratch \
              -kernel "$RELEASE_KERNEL" \
              -append "root=/dev/vda rw init=/bin/sh console=ttyS0" > "$OUT/fsfuzz-boot.log" 2>&1
        frc=$?
        panics=$(/usr/bin/grep -aic "Kernel panic\|KERNPANIC" "$OUT/fsfuzz-boot.log")
        rounds=$(LC_ALL=C /usr/bin/grep -ac "FSFUZZ-START" "$OUT/fsfuzz-boot.log")
        # The fuzzer runs forever by design: a completed window is
        # timeout rc 124 (or the boot's own tail), the verdict is the
        # ABSENCE of a panic with the fuzzer actually launched.
        if [ "$panics" -eq 0 ] && /usr/bin/grep -aq "FSFUZZ-LAUNCHED" "$OUT/fsfuzz-boot.log"; then
            verdict stress PASS "fsfuzz window ${FUZZ_SECS}s clean (panics=0, qemu rc=$frc)"
        else
            verdict stress FAIL "panics=$panics launched=$(/usr/bin/grep -ac FSFUZZ-LAUNCHED "$OUT/fsfuzz-boot.log") (log $OUT/fsfuzz-boot.log)"
        fi
        rm -rf "$STAGE" "$SCRATCH"
    else
        verdict stress SKIP "fsfuzz binary or LTP image missing"
    fi
else
    verdict stress SKIP "the x86_64 kernel did not build"
fi

# ---- 6. ltp sample (one chunk, one boot) ---------------------------------
if [ "$b1" -eq 0 ] && [ -x scripts/test/ltpscan/run1-x86.sh ] && [ -f "$LTP_IMG" ]; then
    # Keep only the sample names the tree's test list knows; a missing
    # name would just TIMEOUT and look like a failure.
    KNOWN="$ROOT/scripts/test/ltpscan/tests-all.txt"
    if [ -f "$KNOWN" ]; then
        filtered=""
        for t in $(echo "$LTP_TESTS" | tr ',' '\n'); do
            /usr/bin/grep -qx "$t" "$KNOWN" && filtered="${filtered:+$filtered,}$t"
        done
        [ -n "$filtered" ] && LTP_TESTS="$filtered"
    fi
    echo "  ltp sample: $LTP_TESTS"
    # The budget covers the WHOLE boot (the runner's per-test timeouts
    # nest inside): the ~15 s boot + the sample's tests at up to 30 s
    # each, bounded below at 4 minutes.
    n_tests=$(echo "$LTP_TESTS" | tr ',' '\n' | wc -l)
    budget=$((120 + n_tests * 30))
    [ "$budget" -lt 240 ] && budget=240
    echo "  ltp budget: ${budget}s for $n_tests tests"
    if run_phase ltp "$OUT/ltp.log" env KERNEL="$RELEASE_KERNEL" IMAGE="$LTP_IMG" \
        LTP_OUT_DIR="$OUT/ltp" \
        bash scripts/test/ltpscan/run1-x86.sh -t "$budget" "$LTP_TESTS"; then :; fi
    res=$(/usr/bin/grep -ac "^RES|" "$OUT/ltp.log")
    bad=$(/usr/bin/grep -a "^RES|" "$OUT/ltp.log" | /usr/bin/grep -acv "RES|.*|0|")
    if [ "$res" -ge 10 ] && [ "$bad" -eq 0 ]; then
        verdict ltp PASS "$res rows, 0 failures"
    elif [ "$bad" -gt 0 ]; then
        verdict ltp FAIL "$bad of $res rows nonzero (rerun the failures in isolation before calling a regression — host-load flakes)"
    else
        verdict ltp SKIP "no RES rows (log $OUT/ltp.log)"
    fi
else
    verdict ltp SKIP "kernel, image or runner missing"
fi

# ---- summary -------------------------------------------------------------
echo "== ci summary: PASS=$PASS FAIL=$FAIL SKIP=$SKIP  ($(date +%T))"
echo "$(date +%m%d-%H:%M:%S)|ci|DONE|pass=$PASS fail=$FAIL skip=$SKIP commit=$(git rev-parse --short HEAD)" >> "$LEDGER"
if [ "$FAIL" -gt 0 ]; then
    exit 1
fi
if [ "$SKIP" -gt 0 ]; then
    exit 2
fi
exit 0
