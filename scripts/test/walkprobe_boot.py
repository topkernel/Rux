#!/usr/bin/env python3
# MIT License
# Copyright (c) 2026 Fei Wang

"""walkprobe_boot.py: a directory walk must not be able to exhaust the
kernel heap (the stock OH boot's failure of 2026-12-11, as a test case).

init's restorecon walk leaves one dentry and one cached inode per file it
looks up. A kernel that never frees them fills its heap after about
150,000 files, and the next allocation kills the walker. The probe walks
a tree of that size the way that walk does (fts, fstatat on every entry,
lgetxattr on every file), three times, and checks every entry against the
inode numbers of the first pass. Between the passes it creates files in a
tmpfs (memory that stays), and at the end it asks for kernel buffers of
64 KiB to 4 MiB, which need one free block each.

The image is a private ext4 filesystem (work/walkprobe/walkprobe.img,
built here when missing) whose init is the probe: /tree carries 4000
directories of 100 files, every file with one extended attribute. The
tree is made on the host; a kernel without dentry reclaim cannot make it.

  WALKPROBE result: ... stat_err=0 mismatch=0 content_bad=0 xattr_err=0
  large_failed=0, then PROBE-DONE, no allocation failure      -> rc 0
  any of those counts nonzero, or an allocation failure line  -> rc 1
  no verdict before the timeout                                -> rc 3
  the image or the probe could not be built                   -> rc 2
  test/walkprobe.c is missing (run userspace/probes/extract.sh) -> rc 4

Usage: python3 scripts/test/walkprobe_boot.py [--kernel BZIMAGE] [--mem 2G]
                       [--smp 2] [--mt SECS] [--timeout 480] [--accel kvm|tcg]
                       [--rebuild] [--log FILE]

--mt N runs, after the first pass, N seconds of lookups under reclaim:
seven threads look paths up at random (stat, the attribute, the content
of every 200th file, names that do not exist) while one thread makes,
renames and removes names in a tmpfs; the heap sits at its watermarks
throughout. Every lookup is checked the same way.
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
SRC = os.path.join(WT, "test", "walkprobe.c")
WORK = os.path.join(WT, "work", "walkprobe")
IMG = os.path.join(WORK, "walkprobe.img")
DIRS, FILES, STEP = 4000, 100, 200
# Entries one pass sees: the files and the directories.
ENTRIES = DIRS * (FILES + 1)
FAIL_MARKS = ("ALLOCTHROW", "Kernel panic", "panicked at", "KERNPANIC", "PANIC:")


def build_image():
    """The probe (static, with the host's C library: the walk is fts) and
    the image, made from a staging tree."""
    if not os.path.isfile(SRC):
        print("[build] %s is missing: userspace/probes/extract.sh restores it" % SRC)
        return False
    os.makedirs(WORK, exist_ok=True)
    probe = os.path.join(WORK, "walkprobe")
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
    # The probe makes the tree itself when the mark is missing; the host
    # made it, so the mark is there from the first boot.
    with open(os.path.join(staging, "test", "made"), "w") as fh:
        fh.write("1\n")
    t0 = time.time()
    for d in range(DIRS):
        dd = os.path.join(staging, "tree", "d%04d" % d)
        os.makedirs(dd)
        for f in range(FILES):
            p = os.path.join(dd, "f%03d" % f)
            if f % STEP == 0:
                with open(p, "w") as fh:
                    fh.write("%d\n" % (d * FILES + f))
            else:
                os.close(os.open(p, os.O_CREAT | os.O_WRONLY, 0o644))
            os.setxattr(p, "user.probe", b"u:object_r:data_file:s0")
    if os.path.exists(IMG):
        os.unlink(IMG)
    r = subprocess.run([MKFS, "-q", "-F", "-O", "^metadata_csum,^64bit,^flex_bg",
                        "-N", "600000", "-d", staging, IMG, "640M"],
                       capture_output=True, text=True)
    shutil.rmtree(staging)
    if r.returncode != 0:
        print("[build] mkfs failed: %s" % r.stderr)
        return False
    print("[build] %s: %d directories x %d files in %d s" % (
        os.path.relpath(IMG, WT), DIRS, FILES, round(time.time() - t0)))
    return True


def boot(kern, mem, smp, mt, timeout, accel, log):
    cmd = ["qemu-system-x86_64", "-M", "q35",
           "-accel", "kvm" if accel == "kvm" else "tcg,thread=multi",
           "-cpu", "max", "-m", mem, "-smp", str(smp), "-display", "none",
           "-serial", "stdio", "-monitor", "none", "-no-reboot", "-snapshot",
           "-drive", "file=%s,if=none,id=rootfs,format=raw,file.locking=off" % IMG,
           "-device", "virtio-blk-pci,disable-legacy=on,drive=rootfs",
           "-kernel", kern,
           "-append", "root=/dev/vda rw init=/test/probe console=ttyS0"
                      + (" probe.mt=%d" % mt if mt else "")]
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
            t = line.strip()
            if t.startswith(b"PROBE-DONE"):
                done = True
            if t.startswith(b"PROBE-DONE") or b"ALLOCTHROW ->" in t:
                # The verdict is in; the rest of the window is idle time.
                time.sleep(1)
                break
    if p.poll() is None:
        p.kill()
    p.wait()
    return out.decode(errors="replace"), done


def verdict(text, done, mt):
    """(passed, reason)."""
    if any(mark in text for mark in FAIL_MARKS):
        return False, "an allocation failure or a panic is in the log"
    if not done:
        return False, "the probe did not reach PROBE-DONE"
    results = [ln.strip() for ln in text.splitlines() if ln.strip().startswith("WALKPROBE result:")]
    if not results:
        return False, "no WALKPROBE result line"
    fields = dict((k, int(v)) for k, v in (
        w.split("=") for w in results[-1].split()[2:] if "=" in w))
    zero = ("stat_err", "mismatch", "content_bad", "xattr_err", "large_failed")
    bad = [k for k in zero if fields.get(k, 1) != 0]
    if fields.get("entries") != ENTRIES:
        bad.append("entries=%s (%d expected)" % (fields.get("entries"), ENTRIES))
    if bad:
        return False, "nonzero: " + ", ".join(bad)
    if mt:
        # Seven walker lines, one maker line and the summary, every count
        # of a failed check zero.
        mt_lines = [t for t in (ln.strip() for ln in text.splitlines())
                    if t.startswith("WALKPROBE mt ") or t.startswith("WALKPROBE mt:")]
        walkers = [ln for ln in mt_lines if ln.startswith("WALKPROBE mt thread=")]
        makers = [ln for ln in mt_lines if ln.startswith("WALKPROBE mt maker:")]
        summary = [ln for ln in mt_lines if ln.startswith("WALKPROBE mt:")]
        if len(walkers) != 7 or len(makers) != 1 or len(summary) != 1:
            return False, "the concurrent phase printed %d walker, %d maker and %d summary lines (7, 1, 1 expected)" % (
                len(walkers), len(makers), len(summary))
        for ln in walkers + makers:
            counts = dict((k, int(v)) for k, v in (
                w.split("=", 1) for w in ln.split() if "=" in w))
            nz = [k for k in ("mismatch", "err", "xattr_bad", "content_bad", "bad", "fails")
                  if counts.get(k, 0) != 0]
            if nz:
                return False, "the concurrent phase, nonzero: %s (%s)" % (", ".join(nz), ln[:120])
    return True, results[-1][:200]


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--kernel", default=BZIMAGE)
    ap.add_argument("--mem", default="2G")
    ap.add_argument("--smp", type=int, default=2)
    ap.add_argument("--mt", type=int, default=0,
                    help="seconds of lookups under reclaim after the first pass")
    ap.add_argument("--timeout", type=int, default=480)
    ap.add_argument("--accel", default="kvm", choices=("kvm", "tcg"))
    ap.add_argument("--rebuild", action="store_true", help="build the image again")
    ap.add_argument("--log", default=os.path.join(WORK, "serial.log"))
    a = ap.parse_args()
    if a.rebuild or not os.path.exists(IMG):
        if not build_image():
            return 4 if not os.path.isfile(SRC) else 2
    os.makedirs(os.path.dirname(a.log), exist_ok=True)
    text, done = boot(a.kernel, a.mem, a.smp, a.mt, a.timeout, a.accel, a.log)
    for ln in text.splitlines():
        t = ln.strip()
        if t.startswith("WALKPROBE") or any(m in t for m in FAIL_MARKS):
            print("   ", t[:230])
    ok, why = verdict(text, done, a.mt)
    print("WALKPROBE BOOT: %s (%s)  kernel=%s mem=%s smp=%d mt=%d  log=%s" % (
        "PASS" if ok else "FAIL", why, a.kernel, a.mem, a.smp, a.mt, a.log))
    if not ok and not done:
        return 3
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
