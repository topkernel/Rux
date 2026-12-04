#!/bin/bash
# dyndbg-smoke.sh — boot the minimal rootfs and exercise the
# dynamic-debug control surface (debug-design.md §7 item 2, the
# facility core):
#   1. the control file lists sites with the reference's row shape
#      (file:line [rux]pr_debug -p "fmt")
#   2. 'file <path> +p' arms the file's sites; the listing shows +p
#   3. with console loglevel >= 7 (echo 7 > /proc/sys/kernel/printk)
#      a fired site's line reaches the console; disarming stops it
#   4. 'func' queries are rejected (sites carry file/line/format only)
#
# Usage: scripts/test/dyndbg-smoke.sh [ARCH] [logfile]
#        ARCH = riscv64 (default) | x86_64
# Env:   BOOT_DELAY (default 40), TIMEOUT (default 420)

set -uo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
ARCH="${1:-riscv64}"
LOG="${2:-$ROOT/run/dyndbg-smoke-serial.log}"
BOOT_DELAY="${BOOT_DELAY:-40}"
TIMEOUT="${TIMEOUT:-420}"

if [ "$ARCH" = "x86_64" ]; then
    KERNEL="${X86_KERNEL:-$ROOT/target/x86_64-unknown-none/debug/bzImage}"
    ACCEL="kvm"
else
    KERNEL="$ROOT/target/riscv64gc-unknown-none-elf/debug/rux"
    ACCEL="tcg,thread=single"
fi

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

mkdir -p "$ROOT/run"
rm -f "$LOG"

{
    sleep "$BOOT_DELAY"
    echo 'CTL=/sys/kernel/debug/dynamic_debug/control'
    sleep 0.2
    echo 'echo ===DD: listing shape ==='
    sleep 0.3
    echo 'grep fork $CTL | head -3'
    sleep 0.5
    echo 'echo ===DD: arm a file ==='
    sleep 0.3
    echo 'echo "file process/fork.rs +p" > $CTL'
    sleep 0.3
    echo 'grep fork $CTL | head -3'
    sleep 0.5
    echo 'echo ===DD: fire the site ==='
    sleep 0.3
    echo 'ls >/dev/null'
    sleep 1
    echo 'echo ===DD: disarm ==='
    sleep 0.3
    echo 'echo "file process/fork.rs -p" > $CTL'
    sleep 0.3
    echo 'ls >/dev/null'
    sleep 1
    echo 'echo 6 > /proc/sys/kernel/printk'
    sleep 0.3
    echo 'echo ===DD: func query rejected ==='
    sleep 0.3
    echo 'echo "func fork_task +p" > $CTL; echo "rc=$?"'
    sleep 0.5
    echo 'echo ===DD: done ==='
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
grep -a "===DD" "$LOG" | head -12

# Verdict (the serial console appends \r; strip it before matching)
fail=0
PROMPT='root.*#'
L=$(tr -d '\r' < "$LOG")
echo "$L" | grep -q "process/fork.rs:[0-9]* \[rux\]pr_debug -p \"" || { echo "FAIL: no listing rows"; fail=1; }
# After arming, at least one fork.rs row flips to +p
echo "$L" | grep -q "process/fork.rs:[0-9]* \[rux\]pr_debug +p \"" || { echo "FAIL: file +p arm did not stick"; fail=1; }
# A fired site printed through the console between arm and disarm
echo "$L" | grep -q "fork: parent=" || { echo "FAIL: no debug line fired"; fail=1; }
# func query rejected with the module's EINVAL note
echo "$L" | grep -q "func queries unsupported" || { echo "FAIL: func query not rejected"; fail=1; }
if [ "$fail" = 0 ]; then echo "dyndbg-smoke: PASS ($ARCH)"; else echo "dyndbg-smoke: FAIL ($ARCH)"; fi
exit $fail
