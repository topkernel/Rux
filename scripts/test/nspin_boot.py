#!/usr/bin/env python3
"""nspin_boot.py - boot the x86_64 Rux kernel with the sleep-storm probe
(test/nspin.c) as init and report how far it got. The probe runs many
short timed sleeps across sixteen threads while a signaler interrupts
random ones and a churn thread forks short-lived children, then a
phase in which the remaining time of an interrupted sleep is written
into a file page not read before (a sleeping page fault inside the
interrupted nanosleep, after its wake timer was cancelled).

  NS PROBE RESULT: DONE -> rc 0
  kernel panic            -> rc 2; with --elf, the state of every CPU is
                             read with gdb (read-only, through QEMU's
                             gdbstub) before the machine is stopped, and
                             written to work/nspin_gdb.txt
  timeout                 -> rc 3

Usage: ./nspin_boot.py [--smp 8] [--mem 1G] [--timeout 300]
                       [--kernel bzImage] [--elf rux] [--storm 20]
                       [--coldsecs 5] [--cold 1]

"""
import argparse
import os
import re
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
MARKER = "NS PROBE RESULT:"
GDB_PORT = 12399


def build_image(img):
    staging = os.path.join(WT, "work", "nspin_root")
    if os.path.exists(staging):
        shutil.rmtree(staging)
    os.makedirs(os.path.join(staging, "test"))
    probe = os.path.join(WT, "work", "nspin")
    r = subprocess.run([CC, "-static", "-O2", "-pthread", "-Wall", "-Wextra",
                        "-o", probe, os.path.join(WT, "test", "nspin.c")],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print("[build] compile failed: %s" % r.stderr)
        return False
    if r.stderr.strip():
        print("[build] compiler warnings:\n%s" % r.stderr)
    shutil.copyfile(probe, os.path.join(staging, "test", "ns"))
    os.chmod(os.path.join(staging, "test", "ns"), 0o755)
    r = subprocess.run([MKFS, "-q", "-F", "-O", "^metadata_csum,^flex_bg",
                        "-d", staging, img, "512M"],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print("[img] mkfs failed: %s" % r.stderr)
        return False
    return True


def gdb_capture(elf, text, out_path):
    """Read-only look at a panicked machine through QEMU's gdbstub: the
    stack and registers of every CPU, the timer table's next id, and the
    fire record of the wake timer the panic names."""
    def sym(name):
        r = subprocess.run(["nm", elf], capture_output=True, text=True)
        for ln in r.stdout.splitlines():
            if name in ln:
                return ln.split()[0]
        return None

    m = re.search(rb"wake timer id=(\d+)", text)
    timer_id = int(m.group(1)) if m else 0
    cmds = ["set pagination off", "set confirm off", "target remote 127.0.0.1:%d" % GDB_PORT,
            "info threads", "thread apply all bt 40",
            "thread apply all info registers rip rsp rbp rbx r12 r13 r14 r15"]
    n = sym("timer13NEXT_TIMER_ID")
    f = sym("timer8FWHOW_ID")
    if n:
        cmds.append("x/gx 0x%s" % n)
    if f and timer_id:
        cmds.append("x/2gx 0x%x" % (int(f, 16) + 8 * (timer_id & 0x3FFF)))
    cmds += ["thread apply all x/128gx $rsp", "detach", "quit"]
    script = out_path + ".gdb"
    with open(script, "w") as fh:
        fh.write("\n".join(cmds) + "\n")
    with open(out_path, "w") as fh:
        fh.write("wake timer id: %d\n" % timer_id)
        subprocess.run(["timeout", "120", "gdb", "-batch", "-x", script, elf],
                       stdout=fh, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL)


def boot_once(kernel, img, smp, mem, timeout, log, extra=(), elf=None):
    # The probe reads its parameters from /proc/cmdline.
    append = ("root=/dev/vda rw init=/test/ns console=ttyS0 nspin_storm=%d nspin_coldsecs=%d"
              " nspin_cold=%d nspin_panic=%d" % extra)
    cmd = [QEMU,
           "-M", "q35", "-accel", "kvm",
           "-m", mem, "-smp", str(smp),
           "-display", "none", "-serial", "stdio",
           "-drive", "file=%s,if=none,id=rootfs,format=raw" % img,
           "-device", "virtio-blk-pci,drive=rootfs",
           "-kernel", kernel,
           "-append", append]
    if elf:
        # The gdbstub on a port of this driver's own (not -s: another
        # machine of the host may have :1234), for the read-only look at
        # a panic.
        cmd += ["-gdb", "tcp::%d" % GDB_PORT]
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
                    if b"PROBE RESULT: DONE" in line or \
                            b"PROBE RESULT: FAIL " in line:
                        verdict = line.decode(errors="replace").strip()
                        print("[boot] %s" % verdict)
                        rc = 0 if "RESULT: PASS" in verdict else 1
                if verdict:
                    break
            if proc.poll() is not None:
                break
    finally:
        if rc == 2 and elf:
            gdb_capture(elf, bytes(buf), os.path.join(WT, "work", "nspin_gdb.txt"))
        proc.kill()
        proc.wait()
    text = bytes(buf)
    lines = [ln for ln in text.split(b"\n") if ln.startswith(b"NS ")]
    for ln in lines[-4:]:
        print("[boot] %s" % ln.decode(errors="replace"))
    if os.path.exists(os.path.join(WT, "work", "nspin_gdb.txt")):
        print("[boot] gdb capture: %s" % os.path.join(WT, "work", "nspin_gdb.txt"))
    print("[boot] kernel NSLPARK-DEAD-TIMER lines: %d, futex-remove-miss lines: %d"
          % (text.count(b"NSLPARK-DEAD-TIMER"), text.count(b"futex-remove-miss")))
    if rc == 3:
        print("[boot] TIMEOUT waiting for verdict")
    return rc, verdict


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--smp", type=int, default=2)
    ap.add_argument("--timeout", type=int, default=180)
    ap.add_argument("--mem", default="1G")
    ap.add_argument("--kernel", default=DEFAULT_KERNEL)
    ap.add_argument("--storm", type=int, default=20, help="seconds of the storm phase")
    ap.add_argument("--coldsecs", type=int, default=5, help="seconds of the cold page phase")
    ap.add_argument("--cold", type=int, default=1, help="1: the cold page phase runs")
    ap.add_argument("--panic", type=int, default=0,
                    help="1: the probe asks for a kernel panic at its end (to try the gdb capture)")
    ap.add_argument("--elf", default=None,
                    help="the kernel's ELF, for gdb when the kernel panics (read-only)")
    args = ap.parse_args()

    if not os.path.exists(args.kernel):
        print("[boot] kernel missing: %s" % args.kernel)
        return 2
    os.makedirs(os.path.join(WT, "work"), exist_ok=True)
    img = os.path.join(WT, "work", "nspin.img")
    if not build_image(img):
        return 2

    log = open(os.path.join(WT, "work", "nspin_serial.log"), "wb")
    try:
        rc, _ = boot_once(args.kernel, img, args.smp, args.mem,
                          args.timeout, log,
                          (args.storm, args.coldsecs, args.cold, args.panic), args.elf)
    finally:
        log.close()
    return rc


if __name__ == "__main__":
    sys.exit(main())
