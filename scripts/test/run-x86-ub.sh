#!/bin/bash
# run-x86-ub.sh — boot the Ubuntu amd64 image on the x86_64 kernel (q35).
#
# The x86 mirror of the riscv64 `make ubuntu-run` flow: same rootfs layout
# (work/ubuntu-x86.img, /sbin/init -> udesk-init), same device set
# (virtio-blk rootfs + virtio-gpu + virtio-keyboard/tablet + virtio-net),
# serial console on ttyS0.
#
# KERNEL IDENTITY (glibc loader ABI gate): the kernel booted here must
# carry the Ubuntu-compat uname identity, which `make ubuntu-run`
# selects automatically (RUX_CONFIG_FRAGMENTS=kernel/configs/ubuntu.toml
# -> sysname=Linux, release=6.8.0-rux). glibc's dynamic loader reads
# uname(2) at startup and aborts EVERY dynamically-linked binary with
# "FATAL: kernel too old" before main unless sysname is Linux and the
# release parses at or above the binaries' .note.ABI-tag floor (the
# ub2404 glibc 2.39 reads Linux 3.2.0). A plain-identity kernel
# (sysname=Rux from Kernel.toml [general]) boots the image fine and then
# nothing on it runs — build through make ubuntu-run, or add the
# fragment yourself.
#
# Usage: ./scripts/test/run-x86-ub.sh [console|gui|debug]
#   console - headless serial run, exits at kernel stop (default)
#   gui     - native SDL window + serial in this terminal (login: root/rux)
#   debug   - like console but -S -s (GDB attach line printed)
#
# Environment overrides:
#   ROOTFS=path/to/img   image to boot (default work/ubuntu-x86.img)
#   SMP=8                CPUs (unified rig 2026-11-14: KVM SMP8 8G)
#   MEM=8G               guest RAM (unified rig). The old 2G cap and the
#                       ">=3G PCI-hole BAR" warning are STALE: the hole
#                       0xc0000000..4GB is megapage-mapped (mmu_init.rs
#                       setup_device_mappings); verified booting 8G SMP8
#                       KVM to the GNOME stage with zero virtio faults.
#   QEMU=qemu-system-x86_64
#   PROFILE=debug|release
#                       which cargo profile the booted kernel comes from
#                       (default debug). `make ubuntu-run` builds the
#                       RELEASE kernel itself and passes the release
#                       paths in explicitly (KERNEL_ELF/BZIMAGE).
#   KERNEL_ELF / BZIMAGE
#                       explicit kernel paths (override PROFILE)
#   NOBUILD=1            skip the kernel build step
#   QMP=unix:path,server,nowait
#                       a machine-protocol socket (default: none), as
#                       run-oh.sh takes it: scripts read the screen and
#                       inject input through it while the VM runs.
# The script prints the identity of the kernel it boots (path, size,
# mtime) and warns when that binary is OLDER than the kernel sources —
# a stale bzImage is indistinguishable from a fresh one at runtime, and
# a boot that "still shows the old bug" is usually exactly that (ttydev
# lane, 2026-11-16: an x86 bzImage built before the uevent/netlink merge
# was booted with the post-merge tree checked out, and the
# dev-ttyS0.device timeout was blamed on the tree).
set -euo pipefail

cd "$(dirname "$0")"
WT="$PWD"
while [ ! -f "$WT/Cargo.toml" ] || [ ! -d "$WT/kernel" ]; do
    WT="$(dirname "$WT")"
done
cd "$WT"

MODE="${1:-console}"
ROOTFS="${ROOTFS:-work/ubuntu-x86.img}"
SMP="${SMP:-8}"
MEM="${MEM:-8G}"
QEMU="${QEMU:-qemu-system-x86_64}"
PROFILE="${PROFILE:-debug}"
KERNEL_ELF="${KERNEL_ELF:-target/x86_64-unknown-none/$PROFILE/rux}"
BZIMAGE="${BZIMAGE:-target/x86_64-unknown-none/$PROFILE/bzImage}"

if [ ! -f "$ROOTFS" ]; then
    echo "rootfs image missing: $ROOTFS" >&2
    echo "build it with: bash scripts/test/ubuntu-x86/build-img.sh" >&2
    exit 1
fi

if [ "${NOBUILD:-0}" != "1" ]; then
    export PATH="$HOME/.cargo/bin:$PATH"
    if [ "$PROFILE" = "release" ]; then
        # The Makefile target owns the release profile (it also runs the
        # symbol pass); reuse it instead of rebuilding here.
        make -C build PLATFORM=x86_64 build-release
    else
        cargo build --target x86_64-unknown-none --no-default-features --features x86_64
    fi
    python3 build/mkbzimage.py "$KERNEL_ELF" "$BZIMAGE"
fi

if [ ! -f "$BZIMAGE" ]; then
    echo "kernel not built: $BZIMAGE" >&2
    exit 1
fi

echo "kernel: $BZIMAGE ($(stat -c '%s bytes, built %y' "$BZIMAGE"))"
if [ -n "$(find "$WT/kernel/src" "$WT/kernel/build.rs" "$WT/Cargo.toml" \
            -newer "$BZIMAGE" -print -quit 2>/dev/null)" ]; then
    echo "WARNING: $BZIMAGE is OLDER than the kernel sources — this is a" >&2
    echo "         STALE kernel binary; the boot will not show the current" >&2
    echo "         tree's behaviour. Rebuild it (make build-x86-release)." >&2
fi

EXTRA=()
DISPLAY_ARGS=(-display none)
SERIAL_ARGS=(-nographic -serial mon:stdio)
case "$MODE" in
    gui)
        # Plain `-serial stdio` (NOT mon:stdio): the chardev mux would
        # swallow Ctrl-A as its monitor-escape key, but udesk uses Ctrl-A
        # for About — same reason as the riscv64 ubuntu-run target.
        DISPLAY_ARGS=(-display sdl)
        SERIAL_ARGS=(-serial stdio -monitor none)
        ;;
    debug)
        EXTRA=(-S -s)
        echo "QEMU stopped at entry; attach with: gdb ${KERNEL_ELF} -ex 'target remote :1234'"
        ;;
    console) ;;
    *)
        echo "unknown mode: $MODE (console|gui|debug)" >&2
        exit 1
        ;;
esac

# Shared-discipline boot: -snapshot (writes go to a temp overlay) and
# file.locking=off so concurrent agents can boot the same image.
#
# virtio-gpu xres/yres pinned to 1280x800 — the pmode the riscv64 flow
# probes (QEMU's default on `virt`), so both arches present the same
# scanout to udesk. virtio-net-pci is claimed by the kernel's PCI net
# driver (eth0: firmware BARs + shared PIC INTx dispatch for completions);
# keyboard and tablet are polled through evdev like on riscv64.
#
# -vga none: without it QEMU adds its default std VGA next to the
# virtio-gpu, and that VGA is display console 0 — the one a display
# frontend opens first and a plain screendump reads. Nothing in the guest
# draws on it (the kernel has no VGA driver; the X server scans out
# through the virtio-gpu), so it stayed on the firmware's last line
# (2026-12-09). With this option the virtio-gpu is the only console.
#
# i8042=off: QEMU hands a key press to the first registered keyboard
# handler, which is the machine's own PS/2 keyboard (i8042) and not the
# virtio-keyboard below. The kernel has no driver for the PS/2
# controller, so the guest never saw a key (2026-12-09). With the
# controller off the key presses reach the virtio-keyboard.
exec "$QEMU" \
    -M q35,i8042=off -m "$MEM" -smp "$SMP" \
    -accel "${ACCEL:-kvm}" \
    -cpu max \
    -vga none \
    -snapshot \
    "${DISPLAY_ARGS[@]}" \
    "${SERIAL_ARGS[@]}" \
    "${EXTRA[@]}" \
    ${QMP:+-qmp "$QMP"} \
    -drive file="$ROOTFS",if=none,id=rootfs,format=raw,file.locking=off \
    -device virtio-blk-pci,disable-legacy=on,drive=rootfs \
    -netdev user,id=net0 \
    -device virtio-net-pci,disable-legacy=on,netdev=net0 \
    -device virtio-gpu-pci,xres=1280,yres=800 \
    -device virtio-keyboard-pci,disable-legacy=on \
    -device virtio-tablet-pci,disable-legacy=on \
    -kernel "$BZIMAGE" \
    -append "root=/dev/vda rw init=${INIT:-/sbin/init} console=ttyS0"
