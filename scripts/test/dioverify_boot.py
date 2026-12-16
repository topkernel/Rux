#!/usr/bin/env python3
"""dioverify_boot.py - boot the x86_64 Rux kernel with the direct I/O
check (test/dioverify.c) as init: a file is written with O_DIRECT,
read back with O_DIRECT and compared block by block, and both files
are read back with buffered reads, iteration after iteration.

  DV PROBE RESULT: PASS   -> rc 0
  DV PROBE RESULT: FAIL   -> rc 1
  kernel panic            -> rc 2
  timeout                 -> rc 3

Usage: ./dioverify_boot.py [--smp 2] [--mem 1G] [--timeout 300]
                           [--kernel bzImage] [--iters 50] [--buf 8192]
                           [--blks 20] [--threads 1]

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
MARKER = "DV PROBE RESULT:"
GDB_PORT = 12399


def build_image(img):
    staging = os.path.join(WT, "work", "dioverify_root")
    if os.path.exists(staging):
        shutil.rmtree(staging)
    os.makedirs(os.path.join(staging, "test"))
    probe = os.path.join(WT, "work", "dioverify")
    r = subprocess.run([CC, "-static", "-O2", "-pthread", "-Wall", "-Wextra",
                        "-o", probe, os.path.join(WT, "test", "dioverify.c")],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print("[build] compile failed: %s" % r.stderr)
        return False
    if r.stderr.strip():
        print("[build] compiler warnings:\n%s" % r.stderr)
    shutil.copyfile(probe, os.path.join(staging, "test", "dv"))
    os.chmod(os.path.join(staging, "test", "dv"), 0o755)
    r = subprocess.run([MKFS, "-q", "-F", "-O", "^metadata_csum,^flex_bg",
                        "-d", staging, img, "2G"],
                       capture_output=True, text=True)
    if r.returncode != 0:
        print("[img] mkfs failed: %s" % r.stderr)
        return False
    return True


# gdb Python: the kernel stack of every task of TASKS (task address, pid,
# state) that is not on a CPU, from the pointer saved at its last switch
# (thread_info.kernel_sp, offset 8) to the end of the stack or of the
# readable memory; kernel-text words are printed with their symbols.
THREAD_STACKS = """
import gdb
inf = gdb.selected_inferior()
for taddr, pid, state in TASKS:
    if state == "RUNNING":
        continue
    try:
        top = int.from_bytes(inf.read_memory(taddr + 8, 8), "little")
    except gdb.MemoryError:
        continue
    if not 0xffffca0000000000 <= top < 0xffffca0001000000:
        print("== task pid=%s state=%s: no stack top at +8 (0x%x)" % (pid, state, top))
        continue
    print("== task pid=%s state=%s stack top=0x%x" % (pid, state, top))
    # The whole 16 KiB below the top, from the bottom up; the live
    # frames are the highest ones.
    a = top - 0x4000
    while a < top:
        try:
            word = int.from_bytes(inf.read_memory(a, 8), "little")
        except gdb.MemoryError:
            a += 8
            continue
        if 0xffffffff80000000 <= word < 0xffffffff81000000:
            sym = gdb.execute("info symbol 0x%x" % word, to_string=True).strip()
            if not sym.startswith("No symbol"):
                print("   0x%x: %s" % (a, sym))
        a += 8
"""


def gdb_capture(elf, text, out_path):
    """Read-only look at a panicked or hung machine through QEMU's
    gdbstub: the stack and registers of every CPU, the kernel stack of
    every task of the probe that is not on a CPU (their places come from
    the kernel's task dump, sysrq t, which the probe asks for at a
    stall), the timer table's next id, and the fire record of the wake
    timer a panic names."""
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
    tasks = re.findall(
        rb"task @0x([0-9a-f]+) pid=(\d+) tgid=\d+ state=([A-Z]+)\([a-z]+\).*?comm=dv ", text)
    if tasks:
        listing = ", ".join("(0x%x, %s, %r)" % (int(a, 16), p.decode(), s.decode())
                            for a, p, s in tasks)
        cmds.append("python\nTASKS = [%s]\n%s\nend" % (listing, THREAD_STACKS))
    n = sym("timer13NEXT_TIMER_ID")
    f = sym("timer8FWHOW_ID")
    if n:
        cmds.append("x/gx 0x%s" % n)
    if f and timer_id:
        cmds.append("x/2gx 0x%x" % (int(f, 16) + 8 * (timer_id & 0x3FFF)))
    cmds += ["detach", "quit"]
    script = out_path + ".gdb"
    with open(script, "w") as fh:
        fh.write("\n".join(cmds) + "\n")
    with open(out_path, "w") as fh:
        fh.write("wake timer id: %d\n" % timer_id)
        subprocess.run(["timeout", "120", "gdb", "-batch", "-x", script, elf],
                       stdout=fh, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL)


def qmp_capture(sock_path, out_path):
    """Read-only look at the device side of a hung or failed machine
    through QEMU's monitor: the block device's queue state (how many
    chains the device holds, its indices), the chain the device took
    last, and the descriptor, avail and used rings as the guest sees
    them (physical memory dumps)."""
    import json
    import socket

    path = "/machine/peripheral/rootblk/virtio-backend"
    try:
        s = socket.socket(socket.AF_UNIX)
        s.settimeout(20)
        s.connect(sock_path)
        f = s.makefile("rw", encoding="utf-8", newline="\n")

        def cmd(name, args=None):
            obj = {"execute": name}
            if args:
                obj["arguments"] = args
            f.write(json.dumps(obj) + "\n")
            f.flush()
            while True:
                line = f.readline()
                if not line:
                    return {"error": "monitor closed"}
                r = json.loads(line)
                if "return" in r or "error" in r:
                    return r

        with open(out_path, "w") as out:
            out.write("greeting: %s" % f.readline())
            out.write("capabilities: %s\n" % json.dumps(cmd("qmp_capabilities")))
            status = cmd("x-query-virtio-queue-status",
                         {"path": path, "queue": 0})
            out.write("queue status: %s\n" % json.dumps(status, indent=1))
            out.write("last element: %s\n" % json.dumps(
                cmd("x-query-virtio-queue-element",
                    {"path": path, "queue": 0}), indent=1))
            st = status.get("return") or {}
            addrs = st.get("vring-addrs") or {
                "desc": st.get("vring-desc"),
                "avail": st.get("vring-avail"),
                "used": st.get("vring-used"),
            }
            # 256 descriptors of 16 bytes are 512 quadwords.
            for name, count in (("desc", 512), ("avail", 24), ("used", 24)):
                base = addrs.get(name)
                if base is None:
                    continue
                # The monitor's physical-memory dump: count quadwords
                # from the ring's address.
                r = cmd("human-monitor-command", {
                    "command-line": "xp /%dgx 0x%x" % (count, base)})
                out.write("ring %s at 0x%x:\n%s\n" % (
                    name, base, (r.get("return") or json.dumps(r))))
            out.write("query-status: %s\n" % json.dumps(cmd("query-status")))
    except Exception as e:  # diagnostic only: never mask the verdict
        with open(out_path, "a") as out:
            out.write("qmp capture failed: %r\n" % (e,))


def boot_once(kernel, img, smp, mem, timeout, log, extra=(), elf=None):
    # The probe reads its parameters from /proc/cmdline.
    append = ("root=/dev/vda rw init=/test/dv console=ttyS0 dv_iters=%d dv_buf=%d"
              " dv_blks=%d dv_threads=%d" % extra)
    sock = os.path.join(WT, "work", "dioverify_qmp.sock")
    if os.path.exists(sock):
        os.unlink(sock)
    cmd = [QEMU,
           "-M", "q35", "-accel", "kvm",
           "-m", mem, "-smp", str(smp),
           "-display", "none", "-serial", "stdio",
           "-drive", "file=%s,if=none,id=rootfs,format=raw" % img,
           "-device", "virtio-blk-pci,drive=rootfs,id=rootblk",
           "-qmp", "unix:%s,server=on,wait=off" % sock,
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
    hang = False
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
                if b"DV HANG: no progress" in text:
                    hang = True
                # Only a complete line is a verdict.
                for line in text.split(b"\n")[:-1]:
                    if b"PROBE RESULT: PASS" in line or \
                            b"PROBE RESULT: FAIL " in line:
                        verdict = line.decode(errors="replace").strip()
                        print("[boot] %s" % verdict)
                        rc = 0 if "RESULT: PASS" in verdict else 1
                if verdict:
                    break
            if proc.poll() is not None:
                break
    finally:
        # A panic and a hang both get the read-only look: where every
        # CPU and every thread stands, and what the device holds.
        if elf and (rc in (2, 3) or hang):
            gdb_capture(elf, bytes(buf), os.path.join(WT, "work", "dioverify_gdb.txt"))
        if rc in (2, 3) or hang:
            qmp_capture(sock, os.path.join(WT, "work", "dioverify_qmp.txt"))
        proc.kill()
        proc.wait()
    text = bytes(buf)
    lines = [ln for ln in text.split(b"\n") if ln.startswith(b"DV ")]
    for ln in lines[:40]:
        print("[boot] %s" % ln.decode(errors="replace"))
    print("[boot] DV mismatch lines: %d" % len([ln for ln in lines if b"expected" in ln]))
    if os.path.exists(os.path.join(WT, "work", "dioverify_gdb.txt")):
        print("[boot] gdb capture: %s" % os.path.join(WT, "work", "dioverify_gdb.txt"))
    if os.path.exists(os.path.join(WT, "work", "dioverify_qmp.txt")):
        print("[boot] qmp capture: %s" % os.path.join(WT, "work", "dioverify_qmp.txt"))
    print("[boot] kernel lines with 'I/O error', 'EIO' or 'lost': %d"
          % len([ln for ln in text.split(b"\n")
                 if b"I/O error" in ln or b"EIO" in ln or b"lost" in ln]))
    if rc == 3:
        print("[boot] TIMEOUT waiting for verdict")
    return rc, verdict


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--smp", type=int, default=2)
    ap.add_argument("--timeout", type=int, default=180)
    ap.add_argument("--mem", default="1G")
    ap.add_argument("--kernel", default=DEFAULT_KERNEL)
    ap.add_argument("--iters", type=int, default=50, help="iterations of the check")
    ap.add_argument("--buf", type=int, default=8192, help="block size of the test file")
    ap.add_argument("--blks", type=int, default=20, help="blocks per test file")
    ap.add_argument("--threads", type=int, default=1,
                    help="threads checking files of their own at the same time")
    ap.add_argument("--elf", default=None,
                    help="the kernel's ELF, for gdb when the kernel panics (read-only)")
    args = ap.parse_args()

    if not os.path.exists(args.kernel):
        print("[boot] kernel missing: %s" % args.kernel)
        return 2
    os.makedirs(os.path.join(WT, "work"), exist_ok=True)
    img = os.path.join(WT, "work", "dioverify.img")
    if not build_image(img):
        return 2

    log = open(os.path.join(WT, "work", "dioverify_serial.log"), "wb")
    try:
        rc, _ = boot_once(args.kernel, img, args.smp, args.mem,
                          args.timeout, log,
                          (args.iters, args.buf, args.blks, args.threads), args.elf)
    finally:
        log.close()
    return rc


if __name__ == "__main__":
    sys.exit(main())
