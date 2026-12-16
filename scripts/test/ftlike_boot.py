#!/usr/bin/env python3
"""ftlike_boot.py - boot the x86_64 Rux kernel with the ftest01 pattern
under step-by-step checks (test/ftlike.c) as init: children pick random
chunks of a file of their own; every chunk must read back as it was left,
and the size must follow the writes and truncates.

  FTL PROBE RESULT: PASS   -> rc 0
  FTL PROBE RESULT: FAIL   -> rc 1   (the lines above name the step)
  kernel panic             -> rc 2
  timeout                  -> rc 3

Usage: ./ftlike_boot.py [--smp 2] [--mem 1G] [--timeout 180]
                        [--kernel bzImage] [--children 5] [--iters 3]
                        [--csize 2048] [--max 1048576] [--misc 10]
                        [--seed 0]
Any other probe of one C file runs the same way:
                        [--src test/x.c] [--name x] [--append "k=v"]
                        [--marker "X PROBE RESULT:"]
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
MARKER = b"FTL PROBE RESULT:"
MAXLINES = 120


def build_image(img, src, name):
    staging = os.path.join(WT, "work", "ftlike_root")
    if os.path.exists(staging):
        shutil.rmtree(staging)
    os.makedirs(os.path.join(staging, "test"))
    probe = os.path.join(WT, "work", "ftlike-%s" % name)
    r = subprocess.run([CC, "-static", "-O2", "-Wall", "-Wextra",
                        "-o", probe, os.path.join(WT, src)],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print("[build] compile failed: %s" % r.stderr)
        return False
    if r.stderr.strip():
        print("[build] compiler warnings:\n%s" % r.stderr)
    shutil.copyfile(probe, os.path.join(staging, "test", name))
    os.chmod(os.path.join(staging, "test", name), 0o755)
    r = subprocess.run([MKFS, "-q", "-F", "-O", "^metadata_csum,^flex_bg",
                        "-d", staging, img, "512M"],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print("[img] mkfs failed: %s" % r.stderr)
        return False
    return True


def boot_once(kernel, img, smp, mem, timeout, log, params):
    children, iters, csize, mx, misc, seed, name, extra = params
    append = ("root=/dev/vda rw init=/test/%s console=ttyS0 ftl_child=%d"
              " ftl_iters=%d ftl_csize=%d ftl_max=%d ftl_misc=%d ftl_seed=%d %s"
              % (name, children, iters, csize, mx, misc, seed, extra))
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
    head = MARKER.split()[0] + b" "
    lines = [ln for ln in text.split(b"\n") if ln.startswith(head)]
    for ln in lines[:MAXLINES]:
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
    ap.add_argument("--timeout", type=int, default=180)
    ap.add_argument("--mem", default="1G")
    ap.add_argument("--kernel", default=DEFAULT_KERNEL)
    ap.add_argument("--children", type=int, default=5)
    ap.add_argument("--iters", type=int, default=3)
    ap.add_argument("--csize", type=int, default=2048)
    ap.add_argument("--max", type=int, default=1048576)
    ap.add_argument("--misc", type=int, default=10)
    ap.add_argument("--seed", type=int, default=0)
    ap.add_argument("--log", default=os.path.join(WT, "work", "ftlike_serial.log"))
    ap.add_argument("--src", default="test/ftlike.c")
    ap.add_argument("--name", default="ftl")
    ap.add_argument("--append", default="")
    ap.add_argument("--marker", default="FTL PROBE RESULT:")
    ap.add_argument("--lines", type=int, default=120)
    args = ap.parse_args()
    global MARKER, MAXLINES
    MARKER = args.marker.encode()
    MAXLINES = args.lines

    if not os.path.exists(args.kernel):
        print("[boot] kernel missing: %s" % args.kernel)
        return 2
    os.makedirs(os.path.join(WT, "work"), exist_ok=True)
    img = os.path.join(WT, "work", "ftlike.img")
    if not build_image(img, args.src if os.path.isabs(args.src) else os.path.join(WT, args.src),
                       args.name):
        return 2

    log = open(args.log, "wb")
    try:
        rc, _ = boot_once(args.kernel, img, args.smp, args.mem, args.timeout, log,
                          (args.children, args.iters, args.csize, args.max,
                           args.misc, args.seed, args.name, args.append))
    finally:
        log.close()
    return rc


if __name__ == "__main__":
    sys.exit(main())
