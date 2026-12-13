#!/usr/bin/env python3
# MIT License
# Copyright (c) 2026 Fei Wang

"""iowait_boot.py: a task waiting for a direct read must not stall (the
boot stalls of 2026-12-11/13, as a test case).

The stock OH image stopped making progress for 10 s and 14.7 s at a
time: one task was asleep on a completed read until its 10 s deadline,
holding the filesystem's big lock, and everything that needed that lock
waited with it. Two defects in the completion path produced the stalls,
and both need a waiter that returns quickly while the completion walker
is still running on another CPU, which is what a direct read does: the
path allocates a heap array of completions per call and frees it at
return, and the device completes most reads while the waiter is still
in its polling window.

The probe (test/iowaitloop.c) is the init program of a private ext4
filesystem (work/iowait/iowait.img, built here when missing) with a
32 MiB data file: four tasks loop on O_DIRECT 4 KiB reads of random
blocks, about 140,000 reads per second with four tasks on the x86_64
KVM host. Every read that takes over 100 ms is printed.

  no stalled read, no drain overrun, no lockup or panic line, and
  every task past MIN_READS                          -> rc 0
  a stalled read, a drain overrun, a lockup or a
  panic line                                          -> rc 1
  no lockup or panic line and no task past MIN_READS  -> rc 3
  the image or the probe could not be built           -> rc 2
  test/iowaitloop.c is missing (run userspace/probes/extract.sh) -> rc 4

Measured (60 s window, four tasks, 8 CPUs): a kernel with both defects
prints 6 stalls (2 of 10.0 s, 4 of 14.7 s) and 4 drain overruns; with
only the wake fence 31 stalls, 20 overruns and a hard lockup; with only
the drain 8 stalls of 10 s; with both fixes none in 180 s.

Usage: python3 scripts/test/iowait_boot.py [--kernel BZIMAGE] [--secs 180]
                       [--smp 8] [--mem 2G] [--accel kvm|tcg]
                       [--limit-ms 100] [--rebuild] [--log FILE]
"""
import argparse
import os
import queue
import random
import re
import shutil
import subprocess
import sys
import threading
import time
from ruxroot import repo_root

WT = repo_root(__file__)
MKFS = "/usr/sbin/mkfs.ext4"
BZIMAGE = os.path.join(WT, "target/x86_64-unknown-none/release/bzImage")
SRC = os.path.join(WT, "test", "iowaitloop.c")
WORK = os.path.join(WT, "work", "iowait")
IMG = os.path.join(WORK, "iowait.img")
DATA_BYTES = 32 * 1024 * 1024
TASKS = 4
# Reads a task must have finished in the window for the run to count.
MIN_READS = 20000
FAIL_MARKS = ("Kernel panic", "panicked at", "KERNPANIC", "PANIC:",
              "DEADLOCK: spinlock stuck", "BUG: hard lockup", "BUG: soft lockup")
SLOW = re.compile(rb"IOWAIT-SLOW thread (\d+) read (\d+) took (\d+) us")
PROGRESS = re.compile(rb"IOWAIT thread (\d+) reads (\d+)")
OVERRUN = b"io_completion: delivery handoff overran spin budget"


def build_image():
    """The probe (static, the host's C library: pthread) and the image,
    made from a staging tree. The data file is incompressible random
    bytes: mkfs must give every block a real extent, or the reads would
    be served from holes without any I/O."""
    if not os.path.isfile(SRC):
        print("[build] %s is missing: userspace/probes/extract.sh restores it" % SRC)
        return False
    os.makedirs(WORK, exist_ok=True)
    probe = os.path.join(WORK, "iowaitloop")
    r = subprocess.run(["gcc", "-static", "-O1", "-pthread", "-Wall", "-o", probe, SRC],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print("[build] compile failed: %s" % r.stderr)
        return False
    staging = os.path.join(WORK, "stage")
    if os.path.exists(staging):
        shutil.rmtree(staging)
    for d in ("test", "proc", "dev"):
        os.makedirs(os.path.join(staging, d))
    shutil.copyfile(probe, os.path.join(staging, "test", "probe"))
    os.chmod(os.path.join(staging, "test", "probe"), 0o755)
    rng = random.Random(20261213)
    with open(os.path.join(staging, "data.bin"), "wb") as fh:
        fh.write(rng.randbytes(DATA_BYTES))
    if os.path.exists(IMG):
        os.unlink(IMG)
    r = subprocess.run([MKFS, "-q", "-F", "-O", "^metadata_csum,^64bit",
                        "-d", staging, IMG, "256M"],
                       capture_output=True, text=True)
    shutil.rmtree(staging)
    if r.returncode != 0:
        print("[build] mkfs failed: %s" % r.stderr)
        return False
    print("[build] %s: probe and a %d MiB data file" % (
        os.path.relpath(IMG, WT), DATA_BYTES >> 20))
    return True


def boot(kern, mem, smp, secs, accel, log):
    """Run the guest for `secs` after the probe's start line. Returns
    the serial text."""
    cmd = ["qemu-system-x86_64", "-M", "q35",
           "-accel", "kvm" if accel == "kvm" else "tcg,thread=multi",
           "-cpu", "max", "-m", mem, "-smp", str(smp), "-display", "none",
           "-serial", "stdio", "-monitor", "none", "-no-reboot", "-snapshot",
           "-drive", "file=%s,if=none,id=rootfs,format=raw,file.locking=off" % IMG,
           "-device", "virtio-blk-pci,disable-legacy=on,drive=rootfs",
           "-kernel", kern,
           "-append", "root=/dev/vda rw init=/test/probe console=ttyS0"]
    p = subprocess.Popen(cmd, stdin=subprocess.DEVNULL,
                         stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    lines = queue.Queue()

    def reader():
        for line in p.stdout:
            lines.put(line)
        lines.put(b"")

    threading.Thread(target=reader, daemon=True).start()
    start = time.time()
    began = None
    last_line = start
    out = bytearray()
    with open(log, "wb") as logf:
        while time.time() - start < secs + 120:
            try:
                line = lines.get(timeout=1)
            except queue.Empty:
                line = None
            if line:
                out += line
                logf.write(line)
                logf.flush()
                last_line = time.time()
                if line.startswith(b"IOWAIT start"):
                    began = time.time()
            elif line == b"":
                break  # the guest exited
            # A lockup or panic line followed by 15 s of silence: the
            # guest is gone, the window has nothing more to show.
            if (any(mark.encode() in out for mark in FAIL_MARKS)
                    and time.time() - last_line > 15):
                break
            if began and time.time() - began >= secs:
                break
    if p.poll() is None:
        p.kill()
    p.wait()
    return out.decode(errors="replace")


def verdict(text, limit_ms):
    """(passed, reason, ran). `ran`: every task finished MIN_READS reads,
    so the window really exercised the wait."""
    last = {}
    for m in PROGRESS.finditer(text.encode()):
        last[int(m.group(1))] = int(m.group(2))
    ran = all(last.get(t, 0) >= MIN_READS for t in range(TASKS))
    counts = "reads=%d per_task=%s" % (sum(last.values()), [last.get(t, 0) for t in range(TASKS)])
    for mark in FAIL_MARKS:
        if mark in text:
            line = next((ln.strip() for ln in text.splitlines() if mark in ln), "")
            return False, "the log has a lockup or panic line: %s; %s" % (line[:150], counts), ran
    overruns = text.count(OVERRUN.decode())
    stalls = [(int(m.group(1)), int(m.group(2)), int(m.group(3)))
              for m in SLOW.finditer(text.encode())]
    over = [s for s in stalls if s[2] > limit_ms * 1000]
    counts = "reads=%d stalls=%d overruns=%d per_task=%s" % (
        sum(last.values()), len(over), overruns, [last.get(t, 0) for t in range(TASKS)])
    if overruns:
        return False, "%d delivery drain overruns; %s" % (overruns, counts), ran
    if over:
        top = ", ".join("task %d read %d took %.3f s" % (t, n, us / 1e6)
                        for t, n, us in sorted(over, key=lambda s: -s[2])[:6])
        return False, "%d reads over %d ms (%s%s); %s" % (
            len(over), limit_ms, top, ", ..." if len(over) > 6 else "", counts), ran
    return True, "no read over %d ms; %s" % (limit_ms, counts), ran


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--kernel", default=BZIMAGE)
    ap.add_argument("--secs", type=int, default=180, help="window after the probe starts")
    ap.add_argument("--mem", default="2G")
    ap.add_argument("--smp", type=int, default=8)
    ap.add_argument("--accel", default="kvm", choices=("kvm", "tcg"))
    ap.add_argument("--limit-ms", type=int, default=100,
                    help="a read longer than this is a stall")
    ap.add_argument("--rebuild", action="store_true", help="build the image again")
    ap.add_argument("--log", default=os.path.join(WORK, "serial.log"))
    a = ap.parse_args()
    if a.rebuild or not os.path.exists(IMG):
        if not build_image():
            return 4 if not os.path.isfile(SRC) else 2
    os.makedirs(os.path.dirname(a.log), exist_ok=True)
    text = boot(a.kernel, a.mem, a.smp, a.secs, a.accel, a.log)
    for ln in text.splitlines():
        t = ln.strip()
        if t.startswith("IOWAIT-SLOW") or OVERRUN.decode() in t or any(m in t for m in FAIL_MARKS):
            print("   ", t[:200])
    ok, why, ran = verdict(text, a.limit_ms)
    print("IOWAIT BOOT: %s (%s)  kernel=%s mem=%s smp=%d secs=%d  log=%s" % (
        "PASS" if ok else "FAIL", why, a.kernel, a.mem, a.smp, a.secs, a.log))
    if not ran:
        return 3
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
