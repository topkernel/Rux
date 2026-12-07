#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""virtio_blk_stall_repro.py - boot the unit-test kernel once on a copy of a
test image behind a virtio-blk device whose WRITES are throttled, then check
that the copy's metadata blocks were not overwritten with other memory.
x86_64 + KVM.

Why this exists: a synchronous block request whose device chain did not
complete within its wait budget used to give its DMA memory back to the
allocator while the device still held the chain - the request's data
buffer, and the header/response block that names the sector. The stale
chains then wrote whatever that memory held by then, to whatever sector the
header named by then. On 2026-12-07 boots of that kernel left five to ten
blocks of a test image (superblock, group descriptors, block bitmap,
inode-table blocks) holding an unrelated buffer's content. Writes throttled
to 4 KiB/s make the synchronous writes outwait the budget, so the shape
reproduces in one boot: 4 of 4 boots damaged before the fix, none of 7
after.

Usage:
    virtio_blk_stall_repro.py [--kernel <suite bzImage>] [--image <rootfs image>]

    --kernel  the unit-test kernel (PLATFORM=x86_64 make test builds
              target/x86_64-unknown-none/debug/bzImage)
    --image   the test rootfs image (default test/rootfs.img); it is only
              read - the boot uses a copy next to it
    --keep    keep the copy and the serial log when the check passes too

A boot ends at the suite verdict: after about 20 s when the file tests fail
early, after a few minutes when the suite runs on at one write per second.

Exit status: 0 every checked block is intact, 1 a block was overwritten,
             2 the boot reached no suite verdict."""
import argparse
import os
import shutil
import struct
import subprocess
import sys
import time

BLOCK = 4096
VERDICT_MARKERS = (b"ALL TESTS PASSED", b"TESTS FAILED", b"Kernel panic")


def read_block(f, n):
    f.seek(n * BLOCK)
    return f.read(BLOCK)


def printable_ratio(b):
    return sum(1 for x in b if 32 <= x < 127 or x in (9, 10, 13)) / len(b)


def check(original, copy_path):
    """Compare the metadata blocks of the copy with what they must still be."""
    findings = []
    with open(copy_path, "rb") as c:
        sb = read_block(c, 0)
        # The superblock: its magic number (offset 1080) and a mostly zero
        # first block (an overwritten one was solid text).
        if sb[1080:1082] != b"\x53\xef":
            findings.append("block 0 (superblock): magic number gone")
        elif printable_ratio(sb) > 0.5:
            findings.append("block 0 (superblock): %.0f%% printable text" % (100 * printable_ratio(sb)))
        gdt = read_block(c, 1)
        bitmap, inode_bitmap, inode_table = struct.unpack_from("<III", gdt, 0)
        with open(original, "rb") as o:
            want = struct.unpack_from("<III", read_block(o, 1), 0)
        if (bitmap, inode_bitmap, inode_table) != want:
            findings.append(
                "block 1 (group descriptors): bitmap pointers %s, were %s"
                % ((bitmap, inode_bitmap, inode_table), want)
            )
        else:
            # The bitmap's first 64 blocks are the filesystem's own metadata
            # and are allocated in every state: solid 0xFF.
            bm = read_block(c, bitmap)
            if bm[:8] != b"\xff" * 8:
                findings.append("block %d (block bitmap): head %s" % (bitmap, bm[:8].hex()))
            it = read_block(c, inode_table)
            if printable_ratio(it) > 0.5:
                findings.append(
                    "block %d (first inode-table block): %.0f%% printable text"
                    % (inode_table, 100 * printable_ratio(it))
                )
    return findings


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--kernel", default="target/x86_64-unknown-none/debug/bzImage")
    ap.add_argument("--image", default="test/rootfs.img")
    ap.add_argument("--timeout", type=int, default=900, help="seconds to wait for the suite verdict")
    ap.add_argument("--memory", default="4G")
    ap.add_argument("--smp", default="4")
    ap.add_argument("--bps-write", type=int, default=4096, help="write throttle, bytes per second")
    ap.add_argument("--keep", action="store_true", help="keep the image copy and the serial log on success too")
    args = ap.parse_args()

    kernel = os.path.abspath(args.kernel)
    image = os.path.abspath(args.image)
    for p in (kernel, image):
        if not os.path.exists(p):
            print("missing: %s" % p, file=sys.stderr)
            return 2
    copy = image + ".stall-repro-copy"
    log = image + ".stall-repro-serial.log"
    shutil.copyfile(image, copy)

    cmd = [
        "qemu-system-x86_64", "-M", "q35", "-accel", "kvm", "-m", args.memory,
        "-smp", args.smp, "-display", "none", "-serial", "file:" + log, "-monitor", "none",
        "-object", "throttle-group,id=stall,x-bps-write=%d" % args.bps_write,
        "-blockdev", "driver=file,filename=%s,node-name=file0" % copy,
        "-blockdev", "driver=raw,file=file0,node-name=raw0",
        "-blockdev", "driver=throttle,throttle-group=stall,file=raw0,node-name=throttled0",
        "-device", "virtio-blk-pci,disable-legacy=on,drive=throttled0",
        "-kernel", kernel,
    ]
    try:
        vm = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    except OSError as e:
        print("cannot start qemu: %s" % e, file=sys.stderr)
        os.unlink(copy)
        return 2

    verdict = None
    deadline = time.time() + args.timeout
    while time.time() < deadline:
        if os.path.exists(log):
            with open(log, "rb") as f:
                tail = f.read()[-4096:]
            for m in VERDICT_MARKERS:
                if m in tail:
                    verdict = m.decode()
                    break
        if verdict or vm.poll() is not None:
            break
        time.sleep(2)
    if vm.poll() is None:
        vm.terminate()
        try:
            vm.wait(10)
        except subprocess.TimeoutExpired:
            vm.kill()
    if verdict is None:
        print("no suite verdict within %d s (serial log: %s)" % (args.timeout, log))
        return 2

    findings = check(image, copy)
    if findings:
        print("OVERWRITTEN after a boot with writes throttled to %d B/s (%s):" % (args.bps_write, verdict))
        for f in findings:
            print("  " + f)
        print("  image kept: %s" % copy)
        return 1
    if not args.keep:
        os.unlink(copy)
        os.unlink(log)
    print("intact: metadata blocks survived a boot with writes throttled to %d B/s (%s)" % (args.bps_write, verdict))
    return 0


if __name__ == "__main__":
    sys.exit(main())
