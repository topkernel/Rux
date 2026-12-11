#!/bin/bash
# pa-boot.sh — perf-audit measurement boot: quiet OH boot with
#   - syscost=1 kernel instrumentation (syscall cost table + tick-mode
#     accounting + kernel-rip histogram, dumped every 60 s), and
#   - host-side serial timestamping (run/patstamp.py) for the
#     wall-clock phase timeline.
#
# Modeled on oh-boot-w.sh. Shared read-only images ride snapshot=on +
# file.locking=off; userdata is a private reflink copy (never the
# shared original).
#
# Usage: pa-boot.sh <tag> [kernel] [secs]
# Env: SMP=2 ACCEL=kvm APPEND_EXTRA="syscost=1 ..."
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
SCRIPTDIR="$(cd "$(dirname "$0")" && pwd)"
# Central image store (user rule 2026-10-30): images live outside
# every repo/worktree; reference by path, boot with snapshot+locking-off.
IMGDIR="${IMGDIR:-/home/william/rux-images/oh}"
TAG="${1:?usage: pa-boot.sh <tag> [kernel] [secs]}"
KERNEL="${2:-$ROOT/target/x86_64-unknown-none/debug/bzImage}"
SECS="${3:-1560}"
# Gate outputs are scratch: /tmp by default, never the repo root.
RUN="${RUN_BASE:-/tmp/perf-gate}"
mkdir -p "$RUN"
SERIAL="$RUN/pa-$TAG-serial.log"
STAMPED="$RUN/pa-$TAG-stamped.log"
MON="$RUN/pa-$TAG-mon.sock"
PIDFILE="$RUN/pa-$TAG-qemu.pid"
STAMPID="$RUN/pa-$TAG-stamp.pid"

# Userdata: private reflink copy of the source image (first use only).
# The old tok master (userdata-tok.img) was lost in the 2026-10-30 disk
# cleanup, but the lineage survived in this worktree: every historical
# pa-boot copied the master fresh per tag, so each run/pa-<tag>-
# userdata.img is tok + exactly one boot. The lane asset is
# run/oh-userdata-tok109.img (renamed from pa-pa109dbg-userdata.img —
# the last accepted Tier-1 debug census boot, Oct 29, rc=0).
# A re-cook from the central-store SEED was tried and is a dead end:
# the raw seed dies at ~49 s (storage_manager critical-crash reboot,
# oh-launcher lane) and the cooked resume boot parks forever at
# StorageDaemon HandleFileCrypt init_main_user with userspace idle
# (~74K syscalls/780s) — see run/evidence/2026-10-30-pa110-tier1-
# lineage.txt. Default to the tok109 asset, else the seed.
UD_DEFAULT="$IMGDIR/userdata.img"
[ -f "$RUN/oh-userdata-tok109.img" ] && UD_DEFAULT="$RUN/oh-userdata-tok109.img"
UD_SRC="${UD_SRC:-$UD_DEFAULT}"
# The writable copy goes to tmpfs when the host offers it: the boot's
# metadata writes are the guest's dominant I/O, and a host-disk
# writeback stall (load 7-9, disk at 91%, several sessions' QEMUs at
# once) surfaces inside the guest as a lost virtio completion — the
# 10 s timeout abandons the request, the flush chain reports EIO, and
# the boot's mkdir/param writes fail in a ~3 s storm (device-side
# truth: QEMU popped the chains, inuse=2, used-idx frozen — captured
# via x-query-virtio-queue-status, 2026-12-11). tmpfs decouples the
# run from host writeback entirely; only touched pages materialize
# (~1-3 GB of the 16 GB sparse volume). UD_TMPFS=0 restores the
# disk-copy behavior.
UD="$RUN/pa-$TAG-userdata.img"
if [ "${UD_TMPFS:-1}" = 1 ] && [ -d /dev/shm ] && [ -w /dev/shm ]; then
    UD="/dev/shm/pa-$TAG-userdata.img"
fi
if [ ! -f "$UD" ]; then
    cp --sparse=always "$UD_SRC" "$UD" 2>/dev/null \
        || cp --reflink=auto "$UD_SRC" "$UD" 2>/dev/null \
        || cp "$UD_SRC" "$UD"
fi

rm -f "$SERIAL" "$STAMPED" "$MON" "$PIDFILE" "$SERIAL.done"

ro_drive() { # idx file (shared, read-only overlay)
    local idx=$1 file=$2
    [ -f "$file" ] || return 0
    printf ' -drive file=%s,if=none,id=ohd%d,format=raw,file.locking=off,snapshot=on -device virtio-blk-pci,drive=ohd%d' "$file" "$idx" "$idx"
}

APPEND="ip=dhcp loglevel=4 console=ttyS0,115200"
APPEND="$APPEND init=init root=/dev/ram0 rw"
APPEND="$APPEND ohos.boot.hardware=virt default_boot_device=10007000.virtio_mmio"
APPEND="$APPEND ohos.boot.sn=01234567890"
APPEND="$APPEND ohos.required_mount.system=/dev/block/vdb@/usr@ext4@ro,barrier=1@wait,required"
APPEND="$APPEND ohos.required_mount.vendor=/dev/block/vdc@/vendor@ext4@ro,barrier=1@wait,required"
# The touchscreen twin of the pointer (drivers/input/evdev.rs): the
# image's input stack reads a tablet as a touchscreen only through a
# device with touch capabilities, and the kernel makes that device only
# when this parameter is on the command line.
APPEND="$APPEND virtio_input.touch_twin=1"
# Default boot args: syscost instrumentation + the census token. The
# TERM-DESCHED / WAKE-REFUSED / WW heartbeat families moved behind
# dfx=wwcensus (serial-cleanliness mandate), so a census boot must pass
# the token explicitly or the Tier-1 census checks read zero.
APPEND="$APPEND ${APPEND_EXTRA:-syscost=1 trace_event=wwcensus}"

DISKS="$(ro_drive 0 "$IMGDIR/updater.img")$(ro_drive 1 "$IMGDIR/system.img")$(ro_drive 2 "$IMGDIR/vendor.img")$(ro_drive 3 "$IMGDIR/sys_prod.img")$(ro_drive 4 "$IMGDIR/chip_prod.img")"

RAMDISK="$IMGDIR/ramdisk-x64.img"
[ -f "$RAMDISK" ] || RAMDISK="$IMGDIR/ramdisk.img"

SMPN="${SMP:-2}"
ACCEL_ARGS="${ACCEL:-kvm}"

# Host-side timestamper (background; stopped at the end).
python3 "$SCRIPTDIR/patstamp.py" "$SERIAL" "$STAMPED" "$((SECS + 120))" &
echo $! > "$STAMPID"

# `|| rc=$?` keeps `set -e` from aborting at the horizon kill: timeout
# returns 124 when it TERMs QEMU at SECS, and the tail below (the .done
# marker + stamper kill) must still run — pa30smoke caught the script
# dying at the qemu line, leaving the stamper alive and no .done file.
rc=0
# shellcheck disable=SC2086
timeout --signal=TERM --kill-after=10 "${SECS}s" qemu-system-x86_64 \
    -M q35 -accel "$ACCEL_ARGS" -cpu max -m 4096M -smp "$SMPN" \
    -display none \
    -vga none \
    -device virtio-gpu-pci,id=ohgpu,xres=720,yres=1280 \
    -serial file:"$SERIAL" \
    -monitor unix:"$MON",server=on,wait=off \
    -pidfile "$PIDFILE" \
    -kernel "$KERNEL" -initrd "$RAMDISK" \
    -append "$APPEND" \
    $DISKS \
    -drive "if=none,id=ohd5,format=raw,file.locking=off,file=$UD" -device virtio-blk-pci,drive=ohd5 \
    -nic user,model=virtio-net-pci \
    -device virtio-keyboard-pci -device virtio-tablet-pci \
    || rc=$?

touch "$SERIAL.done"
sleep 2
if [ -f "$STAMPID" ]; then
    sp=$(cat "$STAMPID")
    kill "$sp" 2>/dev/null || true
    wait "$sp" 2>/dev/null || true
fi
# The tmpfs copy is disposable (it dies with the host anyway) and 7 GB+
# per boot; drop it unless the caller wants the post-mortem image.
if [ "$UD" != "${UD#/dev/shm/}" ] && [ "${UD_KEEP:-0}" != 1 ]; then
    rm -f "$UD"
fi
echo "pa-boot: qemu exited rc=$rc after ${SECS}s (raw: $SERIAL, stamped: $STAMPED)"
