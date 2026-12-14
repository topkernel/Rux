#!/usr/bin/env python3
"""binderoneread_boot.py - boot the x86_64 Rux kernel with the binder
one-read probe (test/binderoneread.c) as init and report the verdict.
The probe queues an oneway transaction and a synchronous one (then two
oneway ones and a synchronous one) for a service whose only reader comes
to read after both are queued, and checks that every read of the reader
carried exactly one transaction: the reference driver ends a read with
the transaction it delivered (BinderInvoker of OH's IPC library handles
the commands left in its input buffer inside the first handler's next
synchronous call, which nests the second transaction on the same thread).

  B7 PROBE RESULT: PASS -> rc 0
  B7 PROBE RESULT: FAIL -> rc 1
  kernel panic             -> rc 2
  timeout                  -> rc 3

Usage: ./binderoneread_boot.py [--smp 2] [--mem 1G] [--timeout 180]
                                      [--kernel bzImage] [--trace]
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
MARKER = "B7 PROBE RESULT:"


def build_image(img, trace):
    staging = os.path.join(WT, "work", "binderoneread_root")
    if os.path.exists(staging):
        shutil.rmtree(staging)
    os.makedirs(os.path.join(staging, "test"))
    probe = os.path.join(WT, "work", "binderoneread")
    r = subprocess.run([CC, "-static", "-O2", "-Wall", "-Wextra"]
                       + os.environ.get("B7_CFLAGS", "").split()
                       + ["-o", probe, os.path.join(WT, "test", "binderoneread.c")],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print("[build] compile failed: %s" % r.stderr)
        return False
    if r.stderr.strip():
        print("[build] compiler warnings:\n%s" % r.stderr)
    shutil.copyfile(probe, os.path.join(staging, "test", "b7"))
    if trace:
        open(os.path.join(staging, "test", "trace"), "w").close()
    os.chmod(os.path.join(staging, "test", "b7"), 0o755)
    r = subprocess.run([MKFS, "-q", "-F", "-O", "^metadata_csum,^flex_bg",
                        "-d", staging, img, "32M"],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print("[img] mkfs failed: %s" % r.stderr)
        return False
    return True


def boot_once(kernel, img, smp, mem, timeout, log):
    append = "root=/dev/vda rw init=/test/b7 console=ttyS0"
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
                # Only a complete line is a verdict.
                for line in text.split(b"\n"):
                    if b"PROBE RESULT: PASS" in line or \
                            b"PROBE RESULT: FAIL" in line:
                        verdict = line.decode(errors="replace").strip()
                        print("[boot] %s" % verdict)
                        rc = 0 if "RESULT: PASS" in verdict else 1
                    elif b"PROBE RESULT: TIMEOUT" in line:
                        print("[boot] %s" % line.decode(errors="replace").strip())
                        rc = 3
                if verdict:
                    break
            if proc.poll() is not None:
                break
    finally:
        proc.kill()
        proc.wait()
    if rc == 3:
        print("[boot] TIMEOUT waiting for verdict")
    return rc, verdict


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--smp", type=int, default=2)
    ap.add_argument("--timeout", type=int, default=180)
    ap.add_argument("--mem", default="1G")
    ap.add_argument("--kernel", default=DEFAULT_KERNEL)
    ap.add_argument("--trace", action="store_true",
                    help="print every event of the probe (the file "
                         "/test/trace in the image)")
    args = ap.parse_args()

    if not os.path.exists(args.kernel):
        print("[boot] kernel missing: %s" % args.kernel)
        return 2
    os.makedirs(os.path.join(WT, "work"), exist_ok=True)
    img = os.path.join(WT, "work", "binderoneread.img")
    if not build_image(img, args.trace):
        return 2

    log = open(os.path.join(WT, "work", "binderoneread_serial.log"), "wb")
    try:
        rc, _ = boot_once(args.kernel, img, args.smp, args.mem,
                          args.timeout, log)
    finally:
        log.close()
    return rc


if __name__ == "__main__":
    sys.exit(main())
