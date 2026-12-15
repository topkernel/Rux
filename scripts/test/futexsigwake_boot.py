#!/usr/bin/env python3
"""futexsigwake_boot.py - boot the x86_64 Rux kernel with the lost-wake
probe (test/futexsigwake.c) as init and report the verdict. The probe
runs two phases on a futex word that never changes: the waiter's timer
fires and a FUTEX_WAKE follows within the first microseconds, and a
signal interrupts the waiter and a FUTEX_WAKE follows. A FUTEX_WAKE that
returned 1 must end the waiter's wait with 0; the probe counts the wakes
the waiter did not get (ETIMEDOUT, or EINTR and then a re-wait to
ETIMEDOUT). After the verdict this driver also reports how many
"futex-remove-miss" lines the kernel printed (the unlink that found the
waiter already taken).

  B11 PROBE RESULT: PASS lost=0 -> rc 0
  B11 PROBE RESULT: FAIL lost=N -> rc 1
  kernel panic                  -> rc 2
  timeout                       -> rc 3

Usage: ./futexsigwake_boot.py [--smp 2] [--mem 1G] [--timeout 180]
                              [--kernel bzImage]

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
MARKER = "B11 PROBE RESULT:"


def build_image(img):
    staging = os.path.join(WT, "work", "futexsigwake_root")
    if os.path.exists(staging):
        shutil.rmtree(staging)
    os.makedirs(os.path.join(staging, "test"))
    probe = os.path.join(WT, "work", "futexsigwake")
    r = subprocess.run([CC, "-static", "-O2", "-pthread", "-Wall", "-Wextra",
                        "-o", probe, os.path.join(WT, "test", "futexsigwake.c")],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print("[build] compile failed: %s" % r.stderr)
        return False
    if r.stderr.strip():
        print("[build] compiler warnings:\n%s" % r.stderr)
    shutil.copyfile(probe, os.path.join(staging, "test", "b11"))
    os.chmod(os.path.join(staging, "test", "b11"), 0o755)
    r = subprocess.run([MKFS, "-q", "-F", "-O", "^metadata_csum,^flex_bg",
                        "-d", staging, img, "32M"],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print("[img] mkfs failed: %s" % r.stderr)
        return False
    return True


def boot_once(kernel, img, smp, mem, timeout, log):
    append = "root=/dev/vda rw init=/test/b11 console=ttyS0"
    cmd = [QEMU,
           "-M", "q35", "-accel", "kvm",
           "-m", mem, "-smp", str(smp),
           "-display", "none", "-serial", "stdio",
           "-drive", "file=%s,if=none,id=rootfs,format=raw" % img,
           "-device", "virtio-blk-pci,drive=rootfs",
           "-kernel", kernel,
           "-append", append]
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
                # Only a complete line is a verdict: the case processes
                # print other lines under the same marker on timeout.
                for line in text.split(b"\n"):
                    if b"PROBE RESULT: PASS lost=" in line or \
                            b"PROBE RESULT: FAIL " in line:
                        verdict = line.decode(errors="replace").strip()
                        print("[boot] %s" % verdict)
                        rc = 0 if "RESULT: PASS" in verdict else 1
                if verdict:
                    break
            if proc.poll() is not None:
                break
    finally:
        proc.kill()
        proc.wait()
    prints = bytes(buf).count(b"futex-remove-miss")
    print("[boot] kernel futex-remove-miss prints: %d" % prints)
    if rc == 3:
        print("[boot] TIMEOUT waiting for verdict")
    return rc, verdict


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--smp", type=int, default=2)
    ap.add_argument("--timeout", type=int, default=180)
    ap.add_argument("--mem", default="1G")
    ap.add_argument("--kernel", default=DEFAULT_KERNEL)
    args = ap.parse_args()

    if not os.path.exists(args.kernel):
        print("[boot] kernel missing: %s" % args.kernel)
        return 2
    os.makedirs(os.path.join(WT, "work"), exist_ok=True)
    img = os.path.join(WT, "work", "futexsigwake.img")
    if not build_image(img):
        return 2

    log = open(os.path.join(WT, "work", "futexsigwake_serial.log"), "wb")
    try:
        rc, _ = boot_once(args.kernel, img, args.smp, args.mem,
                          args.timeout, log)
    finally:
        log.close()
    return rc


if __name__ == "__main__":
    sys.exit(main())
