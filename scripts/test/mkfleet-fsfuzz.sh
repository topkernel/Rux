#!/bin/bash
# mkfleet-fsfuzz.sh — build the stress-fleet's fsfuzz image
# (run/fleet/images/fleet-fsfuzz-rootfs.img: a minimal ext4 whose
# init=/test/fsfuzz, the never-exiting random-syscall fuzzer).
#
# Same mkfs flag discipline as mkrootfs.sh (^metadata_csum,^flex_bg —
# the kernel refuses the host mkfs defaults) and the same musl-SDK
# compile recipe as scripts/test/probe-common.sh's leg_build_musl.
#
# Usage: scripts/test/mkfleet-fsfuzz.sh [size]
#   size defaults to 512M. Output: the protected image store
#   (/home/william/rux-images/testimages/) — never inside run/ (the
#   run/ cleanup passes wipe it; the image-store rule keeps images in
#   the protected store).

set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"

SIZE="${1:-512M}"
SDK="$ROOT/toolchain/riscv64-rux-linux-musl"
OUT_DIR="${FSFUZZ_OUT_DIR:-/home/william/rux-images/testimages}"
IMG="$OUT_DIR/fleet-fsfuzz-rootfs.img"
STAGING=$(mktemp -d /tmp/rux-fsfuzz.XXXXXX)
trap 'rm -rf "$STAGING"' EXIT

command -v riscv64-linux-gnu-gcc >/dev/null || { echo "need riscv64-linux-gnu-gcc" >&2; exit 1; }
[ -f "$SDK/lib/crt1.o" ] || { echo "need the riscv64 musl SDK (make sdk)" >&2; exit 1; }

mkdir -p "$OUT_DIR" "$STAGING/test" "$STAGING/tmp" "$STAGING/dev" "$STAGING/proc" "$STAGING/etc" "$STAGING/bin"
# Optional sysrq-t capture rig: toybox sh + an init script that parks
# the fuzzer in the background and dumps all task states (sysrq t) at
# the park timestamp. TOYBOX=1 enables it (boot init=/test/run.sh).
if [ "${TOYBOX:-0}" = "1" ] && [ -x "$ROOT/userspace/toybox/toybox/toybox" ]; then
    cp "$ROOT/userspace/toybox/toybox/toybox" "$STAGING/bin/sh"
    chmod +x "$STAGING/bin/sh"
    cat > "$STAGING/test/run.sh" <<'RUNSH'
#!/bin/sh
mount -t proc proc /proc 2>/dev/null
/test/fsfuzz &
sleep 100
echo t > /proc/sysrq-trigger
sleep 60
echo t > /proc/sysrq-trigger
while true; do sleep 10; done
RUNSH
    chmod +x "$STAGING/test/run.sh"
fi

riscv64-linux-gnu-gcc -march=rv64gc_zba_zbb_zbs -static -O1 -Wall \
    -nostdinc -isystem "$SDK/include" -nostdlib \
    -o "$STAGING/test/fsfuzz" "$ROOT/test/fsfuzz.c" \
    "$SDK/lib/crt1.o" "$SDK/lib/crti.o" "$SDK/lib/crtn.o" \
    -L"$SDK/lib" -lc \
    "$(riscv64-linux-gnu-gcc -march=rv64gc_zba_zbb_zbs -print-libgcc-file-name)"

rm -f "$IMG"
mkfs.ext4 -q -F -O ^metadata_csum,^flex_bg -d "$STAGING" -L fsfuzz "$IMG" "$SIZE"
echo "built: $IMG ($SIZE, init=/test/fsfuzz)"
