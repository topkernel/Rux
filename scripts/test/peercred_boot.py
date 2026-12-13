"""Boot a small image whose init is test/peercred.c and read its verdict.

The probe makes and uses unix sockets from a worker thread and from a
forked child's worker thread, then asks SO_PEERCRED and SCM_CREDENTIALS
who the peer is. Both must name the peer's process id: the reference
stores task_tgid(current) for them (init_peercred, unix_maybe_add_creds),
so a server that looks the caller up by pid finds a process.

  every query named the process          -> rc 0
  a query named a thread id, failed, or a lockup or panic line
                                         -> rc 1
  no PEERCRED line at all                 -> rc 3
  the image or the probe could not be built -> rc 2
  test/peercred.c is missing              -> rc 4

Usage: python3 scripts/test/peercred_boot.py [--kernel BZIMAGE] [--secs 60]
                       [--smp 2] [--mem 2G] [--accel kvm|tcg]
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
SRC = os.path.join(WT, "test", "peercred.c")
WORK = os.path.join(WT, "work", "peercred")
IMG = os.path.join(WORK, "peercred.img")
FAIL_MARKS = ("Kernel panic", "panicked at", "KERNPANIC", "PANIC:",
              "DEADLOCK: spinlock stuck", "BUG: hard lockup", "BUG: soft lockup")


def build_image():
    """The probe (static, the host's C library) and the image, made from
    a staging tree."""
    if not os.path.isfile(SRC):
        print("[build] %s is missing: userspace/probes/extract.sh restores it" % SRC)
        return False
    os.makedirs(WORK, exist_ok=True)
    probe = os.path.join(WORK, "peercred")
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
    """Run the guest until the probe's verdict line, 60 s at most.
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
                if line.startswith(b"PEERCRED start"):
                    began = time.time()
                if line.startswith(b"PEERCRED PASS") or line.startswith(b"PEERCRED FAIL:"):
                    break
            elif line == b"":
                break  # the guest exited
            if (any(mark.encode() in out for mark in FAIL_MARKS)
                    and time.time() - last_line > 5):
                break
            if began and time.time() - began > 60:
                break
    if p.poll() is None:
        p.kill()
    p.wait()
    return out.decode(errors="replace")


def verdict(text):
    """(passed, reason, ran)."""
    lines = [ln.strip() for ln in text.splitlines() if ln.strip().startswith("PEERCRED")]
    desc = "; ".join(lines)
    ran = "PEERCRED start" in text
    for mark in FAIL_MARKS:
        if mark in text:
            line = next((ln.strip() for ln in text.splitlines() if mark in ln), "")
            return False, "the log has a lockup or panic line: %s; %s" % (line[:150], desc), ran
    if "PEERCRED FAIL" in text:
        return False, desc, ran
    if "PEERCRED PASS" not in text:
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
        if t.startswith("PEERCRED") or any(m in t for m in FAIL_MARKS):
            print("   ", t[:200])
    ok, why, ran = verdict(text)
    print("PEERCRED BOOT: %s (%s)  kernel=%s mem=%s smp=%d  log=%s" % (
        "PASS" if ok else "FAIL", why, a.kernel, a.mem, a.smp, a.log))
    if not ran:
        return 3
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
