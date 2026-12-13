#!/usr/bin/env python3
# MIT License
# Copyright (c) 2026 Fei Wang

"""mntns_boot.py: the mount namespace probes of the dentry-tree mount model,
each as the init of a private ext4 filesystem.

  mntview   which mounts a task sees: its own, its ancestors', never a
            sibling's; mounts stacked by a child do not hide the parent's
  mntrel    a cwd-relative lookup inside a pivoted sandbox while a sibling
            namespace stacks mounts on the same skeleton directories
  setnscwd  setns(CLONE_NEWNS) makes the namespace root the root AND the
            cwd of the caller (the shape of OH init's mksandbox and of a
            service entering a sandbox)
  mntscan   the cost of crossing a mountpoint whose newest mount belongs
            to another namespace does not grow with the mount table

Each probe prints one "<MARK> ok|FAIL <step>" line per check and ends
with "PROBE-DONE fails=<n>".

  PROBE-DONE fails=0, no panic              -> rc 0
  PROBE-DONE fails=<n>, or a panic          -> rc 1
  no PROBE-DONE before the timeout          -> rc 3
  the image or the probe could not be built -> rc 2
  test/<probe>.c is missing (run userspace/probes/extract.sh) -> rc 4

Usage: python3 scripts/test/mntns_boot.py --probe {mntview,mntrel,setnscwd,mntscan}
                       [--kernel BZIMAGE] [--mem 2G] [--smp 2]
                       [--timeout 120] [--accel kvm|tcg] [--rebuild]
                       [--log FILE]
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
PROBES = ("mntview", "mntrel", "setnscwd", "mntscan")
WORK = os.path.join(WT, "work", "mntns")
FAIL_MARKS = ("Kernel panic", "panicked at", "KERNPANIC", "PANIC:", "ALLOCTHROW")


def build_image(probe):
    """The probe (static, with the host's C library) and the image, made
    from a staging tree."""
    src = os.path.join(WT, "test", probe + ".c")
    if not os.path.isfile(src):
        print("[build] %s is missing: userspace/probes/extract.sh restores it" % src)
        return False
    img = os.path.join(WORK, probe + ".img")
    os.makedirs(WORK, exist_ok=True)
    binary = os.path.join(WORK, probe)
    r = subprocess.run(["gcc", "-static", "-O1", "-Wall", "-o", binary, src],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print("[build] compile failed: %s" % r.stderr)
        return False
    staging = os.path.join(WORK, "stage")
    if os.path.exists(staging):
        shutil.rmtree(staging)
    for d in ("test", "proc", "sys", "dev", "mnt"):
        os.makedirs(os.path.join(staging, d))
    shutil.copyfile(binary, os.path.join(staging, "test", "probe"))
    os.chmod(os.path.join(staging, "test", "probe"), 0o755)
    if os.path.exists(img):
        os.unlink(img)
    # 128M: mntscan attaches 2000 bind mounts on the tmpfs it mounts.
    r = subprocess.run([MKFS, "-q", "-F", "-O", "^metadata_csum,^64bit,^flex_bg",
                        "-d", staging, img, "128M"],
                       capture_output=True, text=True)
    shutil.rmtree(staging)
    if r.returncode != 0:
        print("[build] mkfs failed: %s" % r.stderr)
        return False
    return True


def boot(kern, img, mem, smp, timeout, accel, log):
    cmd = ["qemu-system-x86_64", "-M", "q35",
           "-accel", "kvm" if accel == "kvm" else "tcg,thread=multi",
           "-cpu", "max", "-m", mem, "-smp", str(smp), "-display", "none",
           "-serial", "stdio", "-monitor", "none", "-no-reboot", "-snapshot",
           "-drive", "file=%s,if=none,id=rootfs,format=raw,file.locking=off" % img,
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
                break
    if p.poll() is None:
        p.kill()
    p.wait()
    return out.decode(errors="replace"), done


def verdict(text, done):
    """(passed, reason)."""
    panics = [ln.strip() for ln in text.splitlines()
              if any(mark in ln for mark in FAIL_MARKS)]
    if panics:
        return False, "a panic is in the log: %s" % panics[0][:160]
    if not done:
        return False, "the probe did not reach PROBE-DONE"
    fails = [ln.strip() for ln in text.splitlines() if " FAIL " in ln]
    last = [ln.strip() for ln in text.splitlines() if ln.strip().startswith("PROBE-DONE")]
    if not last:
        return False, "no PROBE-DONE line"
    if last[-1] != "PROBE-DONE fails=0":
        return False, "%s; %s" % (last[-1], fails[0][:160] if fails else "")
    return True, "every check passed"


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--probe", required=True, choices=PROBES)
    ap.add_argument("--kernel", default=BZIMAGE)
    ap.add_argument("--mem", default="2G")
    ap.add_argument("--smp", type=int, default=2)
    ap.add_argument("--timeout", type=int, default=120)
    ap.add_argument("--accel", default="kvm", choices=("kvm", "tcg"))
    ap.add_argument("--rebuild", action="store_true", help="build the image again")
    ap.add_argument("--log", default=None)
    a = ap.parse_args()
    if not os.path.isfile(a.kernel):
        print("MNTNS BOOT: no kernel at %s" % a.kernel)
        return 2
    img = os.path.join(WORK, a.probe + ".img")
    if not os.path.isfile(os.path.join(WT, "test", a.probe + ".c")):
        print("MNTNS BOOT: test/%s.c is missing: userspace/probes/extract.sh restores it"
              % a.probe)
        return 4
    if a.rebuild or not os.path.isfile(img):
        if not build_image(a.probe):
            print("MNTNS BOOT: the image could not be built")
            return 2
    log = a.log or os.path.join(WORK, a.probe + "-serial.log")
    text, done = boot(a.kernel, img, a.mem, a.smp, a.timeout, a.accel, log)
    ok, why = verdict(text, done)
    if not done:
        print("MNTNS BOOT (%s): TIMEOUT (%s)" % (a.probe, why))
        return 3
    print("MNTNS BOOT (%s): %s (%s)  kernel=%s  log=%s" % (
        a.probe, "PASS" if ok else "FAIL", why, a.kernel, log))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
