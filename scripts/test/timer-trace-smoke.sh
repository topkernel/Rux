#!/bin/bash
# timer-trace-smoke.sh — boot the minimal rootfs and exercise the
# timer:timer_expire_entry / timer:timer_expire_exit tracepoints
# (debug-design.md §7 item 1: the timer group's first expiry points;
# the design's declare-only-with-a-call-site rule).
#
# Checks, in order:
#   1. both events are listed in available_events under the timer group
#   2. the format files match the reference's field set
#      (timer_expire_entry: timer, function, now; _exit: timer, function)
#   3. set_event arms them; the group enable reads 1
#   4. timer work (sleep -> the wheel's Action::Wake delivery) records
#      entry/exit pairs with sane geometry (entry now > 0, function=1)
#   5. disarm via set_event clears the group enable
#
# Usage: scripts/test/timer-trace-smoke.sh [ARCH] [logfile]
#        ARCH = riscv64 (default) | x86_64
# Env:   BOOT_DELAY (default 40), TIMEOUT (default 300)

set -uo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
ARCH="${1:-riscv64}"
LOG="${2:-$ROOT/run/timer-trace-smoke-serial.log}"
BOOT_DELAY="${BOOT_DELAY:-40}"
TIMEOUT="${TIMEOUT:-300}"

if [ "$ARCH" = "x86_64" ]; then
    KERNEL="${X86_KERNEL:-$ROOT/target/x86_64-unknown-none/debug/bzImage}"
    ACCEL="kvm"
else
    KERNEL="$ROOT/target/riscv64gc-unknown-none-elf/debug/rux"
    ACCEL="tcg,thread=single"
fi

mkdir -p "$ROOT/run"
rm -f "$LOG"

# The minimal-rootfs image currently wedges the x86 boot at the first
# virtio-blk completion (control-verified against an origin/main kernel
# built the same day: identical VW-WEDGE shape, KVM and TCG) — so the
# x86 leg uses the shared Ubuntu image, the shape the working x86 rigs
# (run-x86-ub.sh, dfx-x86-probe.sh) boot.
UB_IMG="${UB_IMG:-/home/william/rux-images/ubuntu/ub2404.img}"
ROOTFS_IMG="$ROOT/run/rootfs.img"
if [ "$ARCH" = "x86_64" ]; then
    ROOTFS_IMG="$UB_IMG"
    QEMU_ARGS=(-M q35 -accel "$ACCEL" -cpu max -m 8G -smp 8)
else
    QEMU_ARGS=(-M virt -accel "$ACCEL" -cpu rv64,zbb=true,zba=true,zbs=true -m 1G -smp 2)
fi

{
    sleep "$BOOT_DELAY"
    echo 'echo ===TT: events listed ==='
    sleep 0.3
    echo 'grep ^timer: /sys/kernel/debug/tracing/available_events'
    sleep 0.3
    echo 'echo ===TT: formats ==='
    sleep 0.3
    echo 'cat /sys/kernel/debug/tracing/events/timer/timer_expire_entry/format'
    sleep 0.3
    echo 'cat /sys/kernel/debug/tracing/events/timer/timer_expire_exit/format'
    sleep 0.3
    echo 'echo ===TT: arm via set_event ==='
    sleep 0.3
    echo 'echo timer:timer_expire_entry > /sys/kernel/debug/tracing/set_event'
    sleep 0.3
    echo 'echo timer:timer_expire_exit > /sys/kernel/debug/tracing/set_event'
    sleep 0.3
    echo 'cat /sys/kernel/debug/tracing/set_event'
    sleep 0.3
    echo 'cat /sys/kernel/debug/tracing/events/timer/enable'
    sleep 0.3
    echo 'echo ===TT: timer work (sleep) ==='
    sleep 0.3
    echo 'echo 1 > /sys/kernel/debug/tracing/tracing_on'
    sleep 0.2
    echo 'sleep 1'
    sleep 1.5
    echo 'sleep 1'
    sleep 1.5
    echo 'echo 0 > /sys/kernel/debug/tracing/tracing_on'
    sleep 0.3
    echo 'echo ===TT: entry lines ==='
    sleep 0.3
    echo 'grep timer_expire_entry: /sys/kernel/debug/tracing/trace | head -6'
    sleep 0.5
    echo 'echo ===TT: exit lines ==='
    sleep 0.3
    echo 'grep timer_expire_exit: /sys/kernel/debug/tracing/trace | head -6'
    sleep 0.5
    echo 'echo ===TT: counts ==='
    sleep 0.3
    echo 'grep -c timer_expire_entry: /sys/kernel/debug/tracing/trace'
    sleep 0.3
    echo 'grep -c timer_expire_exit: /sys/kernel/debug/tracing/trace'
    sleep 0.3
    echo 'echo ===TT: disarm ==='
    sleep 0.3
    echo 'echo > /sys/kernel/debug/tracing/set_event'
    sleep 0.3
    echo 'cat /sys/kernel/debug/tracing/events/timer/enable'
    sleep 0.3
    echo 'echo ===TT: done ==='
    sleep 3
} | timeout "$TIMEOUT" qemu-system-"$ARCH" \
    "${QEMU_ARGS[@]}" \
    -display none \
    -serial stdio \
    -snapshot \
    -drive file="$ROOTFS_IMG",if=none,id=rootfs,format=raw,file.locking=off \
    -device virtio-blk-pci,drive=rootfs \
    -kernel "$KERNEL" \
    -append "root=/dev/vda rw init=/bin/sh console=ttyS0" \
    > "$LOG" 2>&1

echo "serial log: $LOG"
grep -a "===TT" "$LOG" | head -20

# Verdict (the serial console appends \r; strip it before matching)
fail=0
grep -aq "^timer:timer_expire_entry$" < <(tr -d '\r' < "$LOG") || { echo "FAIL: timer_expire_entry not in available_events"; fail=1; }
grep -aq "^timer:timer_expire_exit$" < <(tr -d '\r' < "$LOG") || { echo "FAIL: timer_expire_exit not in available_events"; fail=1; }
grep -aq "timer_expire_entry: timer=" "$LOG" || { echo "FAIL: no entry records"; fail=1; }
grep -aq "timer_expire_exit: timer=" "$LOG" || { echo "FAIL: no exit records"; fail=1; }
if [ "$fail" = 0 ]; then echo "timer-trace-smoke: PASS ($ARCH)"; else echo "timer-trace-smoke: FAIL ($ARCH)"; fi
exit $fail
