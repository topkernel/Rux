#!/usr/bin/env python3
# MIT License
# Copyright (c) 2026 Fei Wang

"""etedge_boot.py: an edge-triggered epoll entry reports the next event
(the lost events behind the boot stalls of 2026-12-13, as a test case).

epoll(7): with EPOLLET the descriptor is read until EAGAIN after a
report, and the next arrival is reported again. The kernel emulates
edge-triggered reporting with the mask it reported last time for the
entry; a producer that notifies the epoll registry clears it. A
producer that only wakes its own wait queue leaves the mask set: the
arrival that lands between one epoll_wait's report and the next call is
suppressed, and every later epoll_wait suppresses the descriptor again
because it stays ready and nobody reads it. On the stock OH image one
such event leaves a task asleep in epoll_wait for its whole timeout and
the boot with it: one boot was captured with every CPU idle and init
parked in the event-driven epoll wait at 5.3 s, the boot never leaving
that state.

The probe (test/etedge.c) is the init program of a private ext4
filesystem (work/etedge/etedge.img). One epoll instance per row, each
200 rounds of: make an event, epoll_wait (it must report), consume it.

  EPOLLIN | EPOLLET (EPOLLOUT | EPOLLET for the writable rows):
    pipe, inotify, uevent (a kobject event socket), sigfd, unix_r,
    unix_w, unix_l (a listening socket), timerfd, eventfd, pipe_w
  level-triggered, another thread changing the interest set while this
  one sleeps (the reference polls the descriptor at ADD and MOD and
  wakes a sleeper when it is ready for the new events):
    ctl_add, ctl_mod

On the reference kernel's descendants (the host) every row that runs
there reports 200 of 200 (the uevent row is skipped: no uevent file for
the host's disks).

Measured, 200 rounds per row (the number is the round of the loss):

  producers   pipe inotify uevent sigfd unix_r unix_w unix_l timerfd eventfd
  unfixed     200  2       2      2     200    200    200    200     200
  fixed       200  200     200    200   200    200    200    200     200

  producers   pipe_w ctl_add ctl_mod
  unfixed     200    200     200
  fixed       200    200     200

  every row that ran reports every round              -> rc 0
  a row reports a lost edge, or a lockup or panic line -> rc 1
  no ETEDGE line at all                               -> rc 3
  the image or the probe could not be built           -> rc 2
  test/etedge.c is missing                            -> rc 4

Usage: python3 scripts/test/etedge_boot.py [--kernel BZIMAGE] [--secs 60]
                       [--smp 2] [--mem 1G] [--accel kvm|tcg]
                       [--rebuild] [--log FILE]
"""
import argparse
import os
import queue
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
SRC = os.path.join(WT, "test", "etedge.c")
WORK = os.path.join(WT, "work", "etedge")
IMG = os.path.join(WORK, "etedge.img")
FAIL_MARKS = ("Kernel panic", "panicked at", "KERNPANIC", "PANIC:",
              "DEADLOCK: spinlock stuck", "BUG: hard lockup", "BUG: soft lockup")
ROW = re.compile(r"ETEDGE (\S+)\s+(?:skipped|rounds=(\d+) lost_at=(\S+))")


def build_image():
    """The probe (static, the host's C library) and the image, made from
    a staging tree."""
    if not os.path.isfile(SRC):
        print("[build] %s is missing: userspace/probes/extract.sh restores it" % SRC)
        return False
    os.makedirs(WORK, exist_ok=True)
    probe = os.path.join(WORK, "etedge")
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
    """Run the guest until the probe's verdict line, 90 s at most.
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
        while time.time() - start < 150:
            try:
                line = lines.get(timeout=1)
            except queue.Empty:
                line = None
            if line:
                out += line
                logf.write(line)
                logf.flush()
                last_line = time.time()
                if line.startswith(b"ETEDGE start"):
                    began = time.time()
                if line.startswith(b"ETEDGE PASS") or line.startswith(b"ETEDGE FAIL"):
                    break
            elif line == b"":
                break  # the guest exited
            if (any(mark.encode() in out for mark in FAIL_MARKS)
                    and time.time() - last_line > 10):
                break
            if began and time.time() - began > 90:
                break
    if p.poll() is None:
        p.kill()
    p.wait()
    return out.decode(errors="replace")


def verdict(text):
    """(passed, reason, ran)."""
    rows = [(m.group(1), m.group(2), m.group(3)) for m in ROW.finditer(text)]
    ran = bool(rows) or "ETEDGE start" in text
    desc = "; ".join("%s %s" % (name, "skipped" if rounds is None else "lost_at=%s" % lost)
                     for name, rounds, lost in rows)
    for mark in FAIL_MARKS:
        if mark in text:
            line = next((ln.strip() for ln in text.splitlines() if mark in ln), "")
            return False, "the log has a lockup or panic line: %s; %s" % (line[:150], desc), ran
    lost = [name for name, rounds, lost in rows if lost is not None and lost != "none"]
    if lost:
        return False, "a lost edge in: %s; %s" % (", ".join(lost), desc), ran
    if "ETEDGE PASS" not in text:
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
        if t.startswith("ETEDGE") or any(m in t for m in FAIL_MARKS):
            print("   ", t[:200])
    ok, why, ran = verdict(text)
    print("ETEDGE BOOT: %s (%s)  kernel=%s mem=%s smp=%d  log=%s" % (
        "PASS" if ok else "FAIL", why, a.kernel, a.mem, a.smp, a.log))
    if not ran:
        return 3
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
