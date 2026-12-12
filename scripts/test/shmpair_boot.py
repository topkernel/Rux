#!/usr/bin/env python3
# MIT License
# Copyright (c) 2026 Fei Wang

"""shmpair_boot.py: two attachments of one System V shared memory segment
must not disturb each other (the LTP shm_test failure of 2026-12-13, as a
test case).

Two threads attach one segment at adjacent addresses. A kernel that merges
the two attachments into one mapping record removes both at the first
shmdt() of the pair, and the other thread dies with SIGSEGV one page before
the end of its segment. The probe attaches one segment twice, right behind
each other, and checks the second attachment page by page after the first
is detached; a second pair, two segments apart, is the control.

The second failure: threads that attach without naming an address were
handed the same gap (chosen under a read hold, inserted under a later
write hold) and the second attach failed with ENOMEM. The last part of
the probe runs eight threads that attach and detach a small segment
2000 times each; every call must succeed.

The image is a private ext4 filesystem (work/shmpair/shmpair.img, built
here when missing) whose init is the probe.

  SHMPAIR PASS, no fault, then PROBE-DONE          -> rc 0
  SHMPAIR FAIL, a fault of the probe, a panic      -> rc 1
  no verdict before the timeout                    -> rc 3
  the image or the probe could not be built        -> rc 2
  test/shmpair.c is missing (run userspace/probes/extract.sh) -> rc 4

Usage: python3 scripts/test/shmpair_boot.py [--kernel BZIMAGE] [--mem 1G]
                       [--smp 2] [--timeout 120] [--accel kvm|tcg]
                       [--rebuild] [--log FILE]
"""
import argparse
import os
import queue
import shutil
import subprocess
import sys
import threading
import time
from ruxroot import repo_root

WT = repo_root(__file__)
MKFS = "/usr/sbin/mkfs.ext4"
BZIMAGE = os.path.join(WT, "target/x86_64-unknown-none/release/bzImage")
SRC = os.path.join(WT, "test", "shmpair.c")
WORK = os.path.join(WT, "work", "shmpair")
IMG = os.path.join(WORK, "shmpair.img")
FAIL_MARKS = ("Kernel panic", "panicked at", "KERNPANIC", "PANIC:", "segfault at")


def build_image():
    """The probe (static, with the host's C library) and the image, made
    from a staging tree."""
    if not os.path.isfile(SRC):
        print("[build] %s is missing: userspace/probes/extract.sh restores it" % SRC)
        return False
    os.makedirs(WORK, exist_ok=True)
    probe = os.path.join(WORK, "shmpair")
    r = subprocess.run(["gcc", "-static", "-O1", "-pthread", "-Wall", "-o", probe, SRC],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print("[build] compile failed: %s" % r.stderr)
        return False
    staging = os.path.join(WORK, "stage")
    if os.path.exists(staging):
        shutil.rmtree(staging)
    for d in ("test", "proc", "sys", "dev"):
        os.makedirs(os.path.join(staging, d))
    shutil.copyfile(probe, os.path.join(staging, "test", "probe"))
    os.chmod(os.path.join(staging, "test", "probe"), 0o755)
    if os.path.exists(IMG):
        os.unlink(IMG)
    r = subprocess.run([MKFS, "-q", "-F", "-O", "^metadata_csum,^64bit,^flex_bg",
                        "-d", staging, IMG, "16M"],
                       capture_output=True, text=True)
    shutil.rmtree(staging)
    if r.returncode != 0:
        print("[build] mkfs failed: %s" % r.stderr)
        return False
    return True


def boot(kern, mem, smp, timeout, accel, log):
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
    out = bytearray()
    done = False
    with open(log, "wb") as logf:
        while time.time() - start < timeout:
            try:
                line = lines.get(timeout=1)
            except queue.Empty:
                continue
            if not line:
                break
            out += line
            logf.write(line)
            logf.flush()
            if line.strip().startswith(b"PROBE-DONE"):
                done = True
                time.sleep(1)
                break
    if p.poll() is None:
        p.kill()
    p.wait()
    return out.decode(errors="replace"), done


def verdict(text, done):
    """(passed, reason)."""
    faults = [ln.strip() for ln in text.splitlines() if "segfault at" in ln]
    if faults:
        return False, "the probe faulted: %s" % faults[0][:160]
    if any(mark in text for mark in FAIL_MARKS):
        return False, "a panic is in the log"
    if not done:
        return False, "the probe did not reach PROBE-DONE"
    last = [ln.strip() for ln in text.splitlines() if ln.strip().startswith("SHMPAIR FAIL") or ln.strip() == "SHMPAIR PASS"]
    if not last:
        return False, "no SHMPAIR verdict line"
    if last[-1] != "SHMPAIR PASS":
        return False, last[-1][:200]
    return True, "two attachments of one segment, the second whole after the first is detached"


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--kernel", default=BZIMAGE)
    ap.add_argument("--mem", default="1G")
    ap.add_argument("--smp", type=int, default=2)
    ap.add_argument("--timeout", type=int, default=120)
    ap.add_argument("--accel", default="kvm", choices=("kvm", "tcg"))
    ap.add_argument("--rebuild", action="store_true", help="build the image again")
    ap.add_argument("--log", default=os.path.join(WORK, "serial.log"))
    a = ap.parse_args()
    if not os.path.isfile(a.kernel):
        print("SHMPAIR BOOT: no kernel at %s" % a.kernel)
        return 2
    if a.rebuild or not os.path.isfile(IMG):
        if not build_image():
            print("SHMPAIR BOOT: the image could not be built")
            return 2
    os.makedirs(WORK, exist_ok=True)
    text, done = boot(a.kernel, a.mem, a.smp, a.timeout, a.accel, a.log)
    ok, why = verdict(text, done)
    if not done:
        print("SHMPAIR BOOT: TIMEOUT (%s)" % why)
        return 3
    print("SHMPAIR BOOT: %s (%s)  kernel=%s  log=%s" % (
        "PASS" if ok else "FAIL", why, a.kernel, a.log))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
