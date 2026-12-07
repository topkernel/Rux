#!/bin/bash
# One-shot OH freeze capture: boot with a gdbstub, wait for a known
# freeze trigger, attach, dump the panic freeze snapshots + live cpu
# contexts.  Usage: oh-freeze-capture.sh [wait-seconds]
set -e
R=$(cd "$(dirname "$0")/../.." && pwd)
BZ=$R/target/x86_64-unknown-none/release/bzImage
ELF=$R/target/x86_64-unknown-none/release/rux
PORT=1269
IMGDIR=${OH_IMGDIR:-/home/william/rux-images/oh}
LOG=${1:-$R/run/oh-freeze.log}
WAIT=${2:-300}
cd "$R/run" || exit 1
APPEND="ip=dhcp loglevel=4 console=ttyS0,115200 printk.devkmsg=ratelimit init=init root=/dev/ram0 rw ohos.boot.hardware=virt default_boot_device=10007000.virtio_mmio ohos.boot.sn=01234567890 ohos.required_mount.system=/dev/block/vdb@/usr@ext4@ro,barrier=1@wait,required ohos.required_mount.vendor=/dev/block/vdc@/vendor@ext4@ro,barrier=1@wait,required ohos.required_mount.data=/dev/block/vdf@/data@ext4@rw,barrier=1@wait,required"
ARGS=(-M q35 -accel kvm -cpu max -m 8G -smp 4 -snapshot -display none
  -no-reboot
  -device virtio-gpu-pci,id=ohgpu,xres=720,yres=1280 -vga none
  -serial "file:$LOG" -monitor none -d cpu_reset,guest_errors -D "$LOG.qemu"
  -gdb tcp:127.0.0.1:$PORT
  -kernel "$BZ" -initrd "$IMGDIR/ramdisk.img" -append "$APPEND"
  -nic user,model=virtio-net-pci
  -device virtio-keyboard-pci -device virtio-tablet-pci)
idx=0
for img in updater.img system.img vendor.img sys_prod.img chip_prod.img userdata.img dbg.img; do
  [ -f "$IMGDIR/$img" ] || continue
  ARGS+=(-drive "file=$IMGDIR/$img,if=none,id=ohd$idx,format=raw,file.locking=off"
         -device "virtio-blk-pci,drive=ohd$idx")
  idx=$((idx + 1))
done
echo "freeze capture: pid=$$ wait=$WAIT s log=$LOG" > "$LOG.hdr"
setsid qemu-system-x86_64 "${ARGS[@]}" > /dev/null 2>&1 < /dev/null &
QPID=$!
trap 'kill "$QPID" 2>/dev/null' EXIT

# Wait for a known freeze trigger (a panic that parks the box).
n=0
until grep -qa -E "PICK-STRAND|Kernel panic|DEADLOCK|unrecoverable" "$LOG" 2>/dev/null; do
  sleep 8
  n=$((n + 1))
  [ $n -ge $WAIT ] && break
done
sleep 5   # let the panic path finish parking every cpu

gdb-multiarch -batch -q \
  -ex 'set pagination off' -ex 'set confirm off' \
  -ex "file $ELF" \
  -ex "target remote 127.0.0.1:$PORT" \
  -ex 'info threads' \
  -x "$R/scripts/debug/stop_state.gdb" \
  -ex 'thread 1' -ex 'info registers rip rsp' -ex 'x/3i $pc' \
  2>&1 | tee "$LOG.freeze"
kill "$QPID" 2>/dev/null
echo "capture complete: $LOG.freeze"
