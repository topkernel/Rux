#!/usr/bin/env python3
"""diopress_boot.py - boot the x86_64 Rux kernel with the direct readers
against the journal (test/diopress.c) as init: threads read a file with
O_DIRECT while processes write and fsync; every call must succeed and
the file system must still take a new file.

  DPR PROBE RESULT: PASS   -> rc 0
  DPR PROBE RESULT: FAIL   -> rc 1
  kernel panic            -> rc 2
  timeout                 -> rc 3

Usage: ./diopress_boot.py [--smp 2] [--mem 1G] [--timeout 120]
                          [--kernel bzImage] [--secs 20] [--readers 4]
                          [--writers 4]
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
MARKER = b"DPR PROBE RESULT:"


def build_image(img):
    staging = os.path.join(WT, "work", "diopress_root")
    if os.path.exists(staging):
        shutil.rmtree(staging)
    os.makedirs(os.path.join(staging, "test"))
    probe = os.path.join(WT, "work", "diopress")
    r = subprocess.run([CC, "-static", "-O2", "-pthread", "-Wall", "-Wextra",
                        "-o", probe, os.path.join(WT, "test", "diopress.c")],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print("[build] compile failed: %s" % r.stderr)
        return False
    if r.stderr.strip():
        print("[build] compiler warnings:\n%s" % r.stderr)
    shutil.copyfile(probe, os.path.join(staging, "test", "dp"))
    os.chmod(os.path.join(staging, "test", "dp"), 0o755)
    r = subprocess.run([MKFS, "-q", "-F", "-O", "^metadata_csum,^flex_bg",
                        "-d", staging, img, "512M"],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print("[img] mkfs failed: %s" % r.stderr)
        return False
    return True


def boot_once(kernel, img, smp, mem, timeout, log, params):
    secs, readers, writers, matrix = params
    append = ("root=/dev/vda rw init=/test/dp console=ttyS0 dp_secs=%d dp_readers=%d"
              " dp_writers=%d%s" % (secs, readers, writers, " dp_matrix=1" if matrix else ""))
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
                # Only a complete line is a verdict.
                for line in text.split(b"\n")[:-1]:
                    if MARKER in line:
                        verdict = line.decode(errors="replace").strip()
                        print("[boot] %s" % verdict)
                        rc = 0 if b"RESULT: PASS" in line else 1
                if verdict:
                    break
            if proc.poll() is not None:
                break
    finally:
        proc.kill()
        proc.wait()
    text = bytes(buf)
    lines = [ln for ln in text.split(b"\n") if ln.startswith(b"DPR ")]
    for ln in lines[:40]:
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
    ap.add_argument("--smp", type=int, default=2)
    ap.add_argument("--timeout", type=int, default=120)
    ap.add_argument("--mem", default="1G")
    ap.add_argument("--kernel", default=DEFAULT_KERNEL)
    ap.add_argument("--secs", type=int, default=20, help="seconds of load")
    ap.add_argument("--readers", type=int, default=4, help="direct reader threads")
    ap.add_argument("--writers", type=int, default=4, help="writer processes")
    ap.add_argument("--matrix", action="store_true",
                    help="one read per line over a table of offsets and lengths")
    args = ap.parse_args()

    if not os.path.exists(args.kernel):
        print("[boot] kernel missing: %s" % args.kernel)
        return 2
    os.makedirs(os.path.join(WT, "work"), exist_ok=True)
    img = os.path.join(WT, "work", "diopress.img")
    if not build_image(img):
        return 2

    log = open(os.path.join(WT, "work", "diopress_serial.log"), "wb")
    try:
        rc, _ = boot_once(args.kernel, img, args.smp, args.mem, args.timeout, log,
                          (args.secs, args.readers, args.writers, args.matrix))
    finally:
        log.close()
    return rc


if __name__ == "__main__":
    sys.exit(main())
