#!/usr/bin/env python3
"""kstackdeep_boot.py - boot the x86_64 Rux kernel with the kernel stack
check (test/kstackdeep.c) as init.

The check runs, on one CPU, a task that opens files with O_TRUNC whose
dirty pages are flushed and allocated from inside the open (the deep
path of an OH boot's stack overflow, 2026-12-16), a writer that keeps
supplying dirty files, and a process whose children exit at once with
SIGCHLD watched through a signalfd in an epoll set. The kernel reports
a stack overflow with "KERNEL STACK OVERFLOW" on the console.

  probe reports DONE, no overflow line, no hang -> rc 0
  overflow line, or the probe reports FAIL -> rc 1
  kernel panic                                    -> rc 2
  timeout                                         -> rc 3

Usage: ./kstackdeep_boot.py [--smp 2] [--mem 512M] [--timeout 120]
                            [--kernel bzImage] [--secs 20] [--cpu 0]
                            [--kib 128]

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
BAD = (b"KERNEL STACK OVERFLOW", b"DOUBLE FAULT", b"DEADLOCK: ",
       b"KILLING TASK")


def build_image(img):
    staging = os.path.join(WT, "work", "kstackdeep_root")
    if os.path.exists(staging):
        shutil.rmtree(staging)
    os.makedirs(os.path.join(staging, "test"))
    probe = os.path.join(WT, "work", "kstackdeep")
    r = subprocess.run([CC, "-static", "-O2", "-pthread", "-Wall", "-Wextra",
                        "-o", probe, os.path.join(WT, "test", "kstackdeep.c")],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print("[build] compile failed: %s" % r.stderr)
        return False
    if r.stderr.strip():
        print("[build] compiler warnings:\n%s" % r.stderr)
    shutil.copyfile(probe, os.path.join(staging, "test", "kd"))
    os.chmod(os.path.join(staging, "test", "kd"), 0o755)
    r = subprocess.run([MKFS, "-q", "-F", "-O", "^metadata_csum,^flex_bg",
                        "-d", staging, img, "512M"],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print("[img] mkfs failed: %s" % r.stderr)
        return False
    return True


def boot_once(kernel, img, smp, mem, timeout, log, extra=()):
    # The probe reads its parameters from /proc/cmdline.
    append = ("root=/dev/vda rw init=/test/kd console=ttyS0 kd_secs=%d"
              " kd_cpu=%d kd_kib=%d kd_fork_us=%d" % extra)
    cmd = [QEMU,
           "-M", "q35", "-accel", "kvm",
           "-m", mem, "-smp", str(smp),
           "-display", "none", "-serial", "stdio",
           "-drive", "file=%s,if=none,id=rootfs,format=raw" % img,
           "-device", "virtio-blk-pci,drive=rootfs",
           "-kernel", kernel,
           "-append", append]
    print("[boot] smp=%d mem=%s secs=%d cpu=%d kib=%d fork_us=%d"
          % (smp, mem, extra[0], extra[1], extra[2], extra[3]))
    proc = subprocess.Popen(cmd, stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)

    buf = bytearray()
    t0 = time.time()
    verdict = None
    rc = 3
    overflowed = False
    hit_at = 0.0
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
                for mark in BAD:
                    if mark in text and not overflowed:
                        print("[boot] kernel line with %s" % mark.decode())
                        overflowed = True
                        hit_at = time.time()
                # Only a complete line is a verdict: the case processes
                # print other lines under the same marker on timeout.
                for line in text.split(b"\n")[:-1]:
                    if b"PROBE RESULT: DONE" in line or \
                            b"PROBE RESULT: FAIL" in line:
                        verdict = line.decode(errors="replace").strip()
                        print("[boot] %s" % verdict)
                        rc = 0 if "RESULT: DONE" in verdict else 1
                if verdict:
                    break
                # After the kernel's line the dump that explains it
                # follows: give it a few seconds.
                if overflowed and time.time() - hit_at > 5.0:
                    break
            if proc.poll() is not None:
                break
    finally:
        proc.kill()
        proc.wait()
    text = bytes(buf)
    lines = [ln for ln in text.split(b"\n") if ln.startswith(b"KD ")]
    for ln in lines[-12:]:
        print("[boot] %s" % ln.decode(errors="replace"))
    n_over = len([ln for ln in text.split(b"\n")
                  if b"KERNEL STACK OVERFLOW" in ln])
    print("[boot] kernel stack overflow lines: %d" % n_over)
    print("[boot] killed tasks: %d"
          % len([ln for ln in text.split(b"\n") if b"KILLING TASK" in ln]))
    if overflowed:
        rc = 1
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
    ap.add_argument("--cpu", type=int, default=0, help="the CPU everything is pinned to")
    ap.add_argument("--kib", type=int, default=128, help="size of each dirty file")
    ap.add_argument("--fork-us", type=int, default=500,
                    help="microseconds between two children of the exit storm")
    args = ap.parse_args()

    if not os.path.exists(args.kernel):
        print("[boot] kernel missing: %s" % args.kernel)
        return 2
    os.makedirs(os.path.join(WT, "work"), exist_ok=True)
    img = os.path.join(WT, "work", "kstackdeep.img")
    if not build_image(img):
        return 2

    log = open(os.path.join(WT, "work", "kstackdeep_serial.log"), "wb")
    try:
        rc, _ = boot_once(args.kernel, img, args.smp, args.mem,
                          args.timeout, log,
                          (args.secs, args.cpu, args.kib, args.fork_us))
    finally:
        log.close()
    return rc


if __name__ == "__main__":
    sys.exit(main())
