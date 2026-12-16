#!/usr/bin/env python3
"""dioplace_boot.py - boot the x86_64 Rux kernel with the placement
probe (test/dioplace.c) as init: each worker writes units of a file
with O_DIRECT and says, page by page, where the bytes are wrong on disk
(buffered reads), in one direct read per unit, and in one direct read
per page (a read that is not a full page, by code).

  DP PROBE RESULT: DONE   -> rc 0   (the probe prints a "DP t..." line per failure)
  kernel panic            -> rc 2
  timeout                 -> rc 3

Usage: ./dioplace_boot.py [--smp 8] [--mem 1G] [--timeout 300]
                          [--kernel bzImage] [--units 8] [--unit 8388608]
                          [--threads 4] [--procs 0]
"""
import argparse
import os
import select
import shutil
import subprocess
import sys
import time
from ruxroot import repo_root

HERE = os.path.dirname(os.path.abspath(__file__))
WT = repo_root(__file__)
QEMU = "/usr/bin/qemu-system-x86_64"
CC = "gcc"
MKFS = "/usr/sbin/mkfs.ext4"
DEFAULT_KERNEL = os.path.join(
    WT, "target/x86_64-unknown-none/release/bzImage")
MARKER = b"DP PROBE RESULT:"


def build_image(img):
    staging = os.path.join(WT, "work", "dioplace_root")
    if os.path.exists(staging):
        shutil.rmtree(staging)
    os.makedirs(os.path.join(staging, "test"))
    probe = os.path.join(WT, "work", "dioplace")
    r = subprocess.run([CC, "-static", "-O2", "-pthread", "-Wall", "-Wextra",
                        "-o", probe, os.path.join(WT, "test", "dioplace.c")],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print("[build] compile failed: %s" % r.stderr)
        return False
    if r.stderr.strip():
        print("[build] compiler warnings:\n%s" % r.stderr)
    shutil.copyfile(probe, os.path.join(staging, "test", "dp"))
    os.chmod(os.path.join(staging, "test", "dp"), 0o755)
    r = subprocess.run([MKFS, "-q", "-F", "-O", "^metadata_csum,^flex_bg",
                        "-d", staging, img, "2G"],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print("[img] mkfs failed: %s" % r.stderr)
        return False
    return True


def boot_once(kernel, img, smp, mem, timeout, log, params):
    units, unit, threads, procs = params
    append = ("root=/dev/vda rw init=/test/dp console=ttyS0 dp_units=%d dp_unit=%d"
              " dp_threads=%d dp_procs=%d" % (units, unit, threads, procs))
    cmd = [QEMU, "-M", "q35", "-accel", "kvm", "-m", mem, "-smp", str(smp),
           "-display", "none", "-serial", "stdio",
           "-drive", "file=%s,if=none,id=rootfs,format=raw" % img,
           "-device", "virtio-blk-pci,drive=rootfs",
           "-kernel", kernel, "-append", append]
    print("[boot] smp=%d mem=%s" % (smp, mem))
    proc = subprocess.Popen(cmd, stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    buf = bytearray()
    t0 = time.time()
    verdict = None
    rc = 3
    try:
        while time.time() - t0 < timeout:
            r, _, _ = select.select([proc.stdout], [], [], 1.0)
            if r:
                chunk = os.read(proc.stdout.fileno(), 65536)
                if not chunk:
                    break
                buf.extend(chunk)
                log.write(chunk)
                log.flush()
                text = bytes(buf[-32768:])
                if b"panicked" in text or b"Kernel panic" in text:
                    print("[boot] KERNEL PANIC detected")
                    rc = 2
                    break
                # Only a complete line is a verdict: the workers print
                # their lines under the same two letters before it.
                for line in text.split(b"\n")[:-1]:
                    if line.startswith(MARKER):
                        verdict = line.decode(errors="replace").strip()
                        print("[boot] %s" % verdict)
                        rc = 0 if b"RESULT: DONE" in line else 1
                if verdict:
                    break
            if proc.poll() is not None:
                break
    finally:
        proc.kill()
        proc.wait()
    text = bytes(buf)
    lines = [ln for ln in text.split(b"\n") if ln.startswith(b"DP ")]
    for ln in lines[:60]:
        print("[boot] %s" % ln.decode(errors="replace"))
    kern = [ln.decode(errors="replace") for ln in text.split(b"\n")
            if b"journal aborted" in ln or b"I/O error" in ln]
    for ln in kern[:10]:
        print("[boot] kernel: %s" % ln.strip())
    if rc == 3:
        print("[boot] TIMEOUT waiting for verdict")
    return rc, verdict


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--smp", type=int, default=8)
    ap.add_argument("--timeout", type=int, default=300)
    ap.add_argument("--mem", default="1G")
    ap.add_argument("--kernel", default=DEFAULT_KERNEL)
    ap.add_argument("--units", type=int, default=8, help="units per worker")
    ap.add_argument("--unit", type=int, default=8388608, help="bytes per unit")
    ap.add_argument("--threads", type=int, default=4, help="workers")
    ap.add_argument("--procs", type=int, default=0,
                    help="1: every worker is its own process")
    args = ap.parse_args()

    if not os.path.exists(args.kernel):
        print("[boot] kernel missing: %s" % args.kernel)
        return 2
    os.makedirs(os.path.join(WT, "work"), exist_ok=True)
    img = os.path.join(WT, "work", "dioplace.img")
    if not build_image(img):
        return 2

    log = open(os.path.join(WT, "work", "dioplace_serial.log"), "wb")
    try:
        rc, _ = boot_once(args.kernel, img, args.smp, args.mem, args.timeout, log,
                          (args.units, args.unit, args.threads, args.procs))
    finally:
        log.close()
    return rc


if __name__ == "__main__":
    sys.exit(main())
