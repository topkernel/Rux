#!/usr/bin/env python3
"""Boot a small image whose init is test/dgramre.c and read its verdict.

The probe is a datagram sender connected to an abstract name whose peer
is closed and bound again. Before the fix in unix_send (the cached
peer's lock was taken in the condition of an `if let` and again inside
the block) the first such send never returned: the sender spun on the
lock it held, and the run ended with the watchdog's lockup lines or the
probe's own 5 s limit. With the fix the send returns and the new peer
receives the datagram.

  every round delivered, the closed-peer case ECONNREFUSED -> rc 0
  a send did not return, or a lockup or panic line          -> rc 1
  no DGRAMRE line at all                                   -> rc 3
  the image or the probe could not be built                -> rc 2
  test/dgramre.c is missing                                -> rc 4

Usage: python3 scripts/test/dgramre_boot.py [--kernel BZIMAGE] [--secs 60]
                       [--smp 2] [--mem 1G] [--accel kvm|tcg]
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
SRC = os.path.join(WT, "test", "dgramre.c")
WORK = os.path.join(WT, "work", "dgramre")
IMG = os.path.join(WORK, "dgramre.img")
FAIL_MARKS = ("Kernel panic", "panicked at", "KERNPANIC", "PANIC:",
              "DEADLOCK: spinlock stuck", "BUG: hard lockup", "BUG: soft lockup")


def build_image():
    """The probe (static, the host's C library) and the image, made from
    a staging tree."""
    if not os.path.isfile(SRC):
        print("[build] %s is missing: userspace/probes/extract.sh restores it" % SRC)
        return False
    os.makedirs(WORK, exist_ok=True)
    probe = os.path.join(WORK, "dgramre")
    r = subprocess.run(["gcc", "-static", "-O1", "-pthread", "-Wall", "-o", probe, SRC],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print("[build] compile failed: %s" % r.stderr)
        return False
    staging = os.path.join(WORK, "stage")
    if os.path.exists(staging):
        shutil.rmtree(staging)
    for d in ("test", "proc", "sys", "dev", "work"):
        os.makedirs(os.path.join(staging, d))
    shutil.copyfile(probe, os.path.join(staging, "test", "probe"))
    os.chmod(os.path.join(staging, "test", "probe"), 0o755)
    if os.path.exists(IMG):
        os.unlink(IMG)
    r = subprocess.run([MKFS, "-q", "-F", "-O", "^metadata_csum,^64bit",
                        "-d", staging, IMG, "64M"],
                       capture_output=True, text=True)
    shutil.rmtree(staging)
    if r.returncode != 0:
        print("[build] mkfs failed: %s" % r.stderr)
        return False
    print("[build] %s: the probe" % os.path.relpath(IMG, WT))
    return True


def boot(kern, mem, smp, accel, log):
    """Run the guest until the probe's verdict line, 40 s at most.
    Returns the serial text."""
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
    start = last_line = time.time()
    began = None
    out = bytearray()
    with open(log, "wb") as logf:
        while time.time() - start < 120:
            try:
                line = lines.get(timeout=1)
            except queue.Empty:
                line = None
            if line:
                out += line
                logf.write(line)
                logf.flush()
                last_line = time.time()
                if line.startswith(b"DGRAMRE start"):
                    began = time.time()
                if line.startswith(b"DGRAMRE PASS") or line.startswith(b"DGRAMRE FAIL"):
                    break
            elif line == b"":
                break  # the guest exited
            if (any(mark.encode() in out for mark in FAIL_MARKS)
                    and time.time() - last_line > 5):
                break
            if began and time.time() - began > 40:
                break
    if p.poll() is None:
        p.kill()
    p.wait()
    return out.decode(errors="replace")


def verdict(text):
    """(passed, reason, ran)."""
    lines = [ln.strip() for ln in text.splitlines() if ln.strip().startswith("DGRAMRE")]
    desc = "; ".join(lines)
    ran = "DGRAMRE start" in text
    for mark in FAIL_MARKS:
        if mark in text:
            line = next((ln.strip() for ln in text.splitlines() if mark in ln), "")
            return False, "the log has a lockup or panic line: %s; %s" % (line[:150], desc), ran
    if "DGRAMRE FAIL" in text:
        return False, desc, ran
    if "DGRAMRE PASS" not in text:
        return False, "no verdict line; %s" % desc, ran
    return True, desc, ran


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--kernel", default=BZIMAGE)
    ap.add_argument("--mem", default="2G")
    ap.add_argument("--smp", type=int, default=2)
    ap.add_argument("--accel", default="kvm", choices=("kvm", "tcg"))
    ap.add_argument("--rebuild", action="store_true", help="build the image again")
    ap.add_argument("--log", default=os.path.join(WORK, "serial.log"))
    a = ap.parse_args()
    if a.rebuild or not os.path.exists(IMG):
        if not build_image():
            return 4 if not os.path.isfile(SRC) else 2
    os.makedirs(os.path.dirname(a.log), exist_ok=True)
    text = boot(a.kernel, a.mem, a.smp, a.accel, a.log)
    for ln in text.splitlines():
        t = ln.strip()
        if t.startswith("DGRAMRE") or any(m in t for m in FAIL_MARKS):
            print("   ", t[:200])
    ok, why, ran = verdict(text)
    print("DGRAMRE BOOT: %s (%s)  kernel=%s mem=%s smp=%d  log=%s" % (
        "PASS" if ok else "FAIL", why, a.kernel, a.mem, a.smp, a.log))
    if not ran:
        return 3
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
