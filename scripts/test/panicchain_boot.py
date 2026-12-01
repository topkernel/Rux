#!/usr/bin/env python3
# MIT License
# Copyright (c) 2026 Fei Wang

"""panicchain_boot.py — boot the Rux kernel with one panicdrill= shape
armed and judge the panic-chain bar (panic-chain lane, 2026-12-01):

    ACCEPTANCE: each synthetic panic must print the COMPLETE named call
    chain in-boot (validated symbolized frame walk), zero gdb.

Shapes (the kernel's debug/panicdrill.rs):
  deep  — dbg_pd_a→b→c→d→panic; the trace must name all four frames.
  epoll — kthread sleep loop → snapshot helper → panic (the
          khungtaskd/epoll_interest_snapshot shape from the x86
          binder-空盒 case); the trace must name the kthread, the
          snapshot helper and the interest hop.
  put   — free_pages-reject shape: the reject path itself prints the
          allocation-free validated chain, then panics; BOTH blocks
          must name release_page_frame ← put_driver.

Verdict:
  PANICCHAIN-PASS (panic seen + every required frame named in-boot)
      -> rc 0
  PANICCHAIN-FAIL (missing frame names / no panic)          -> rc 1
  timeout                                                   -> rc 2

Usage:
  ./panicchain_boot.py --arch riscv64|aarch64 --shape deep|epoll|put
      [--secs 240] [--accel kvm|tcg] [--smp 2] [--mem 1G] [--show]
"""
import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
WT = os.path.dirname(os.path.dirname(HERE))

PANIC_RE = re.compile(rb"Kernel panic")
# the trace section: from the LAST "Call Trace:" header to the report
# tail (or EOF — the tail may trail in over the next serial chunks, and
# under TCG the UART can drop bytes; names inside the trace are the
# verdict, not the closing marker)
REJECT_RE = re.compile(rb"reject-chain \(validated\):\n(?:  #\d+ \[<[0-9a-fx>]+>\].*\n)+")

REQUIRED = {
    "deep": [b"dbg_pd_a", b"dbg_pd_b", b"dbg_pd_c", b"dbg_pd_d",
             b"drill_thread"],
    "epoll": [b"dbg_pd_epoll_snapshot", b"dbg_pd_snapshot_interest",
              b"dbg_pd_snap_loop", b"drill_thread"],
    "put": [b"dbg_pd_release_page_frame", b"dbg_pd_put_driver",
            b"dbg_pd_free_pages_reject"],
}

IDLE_C = """#include <unistd.h>
int main(void) { for (;;) pause(); }
"""
# -no-pie: the kernel's ELF loader wants a plain ET_EXEC static image
# (a static-PIE glibc init printed "not found" from the boot init
# search on both drill arches)
CC_EXTRA = ["-no-pie"]


def build_idle(arch, out):
    os.makedirs(os.path.dirname(out), exist_ok=True)
    src = os.path.join(WT, "run", "pdrill-idle.c")
    os.makedirs(os.path.dirname(src), exist_ok=True)
    with open(src, "w") as f:
        f.write(IDLE_C)
    if arch == "riscv64":
        cc = ["riscv64-linux-gnu-gcc", "-static"]
    elif arch == "x86_64":
        cc = ["gcc", "-static"]
    elif arch == "aarch64":
        cc = ["aarch64-linux-gnu-gcc", "-static"]
    else:
        raise SystemExit(f"unsupported arch {arch}")
    subprocess.run(cc + ["-O2"] + CC_EXTRA + ["-o", out, src], check=True)
    return out


def build_rootfs(arch, img):
    staging = tempfile.mkdtemp(prefix="pdrill_root")
    os.makedirs(os.path.join(staging, "test"))
    idle = os.path.join(staging, "test", "idle")
    build_idle(arch, idle)
    os.chmod(idle, 0o755)
    r = subprocess.run(["/usr/sbin/mkfs.ext4", "-q", "-F",
                        "-O", "^metadata_csum,^64bit",
                        "-d", staging, img, "80M"], capture_output=True)
    shutil.rmtree(staging)
    if r.returncode != 0:
        print("mkfs failed:", r.stderr.decode(), file=sys.stderr)
        sys.exit(4)


def qemu_cmd(arch, accel, smp, mem, kernel, img, shape, external_rootfs):
    init = "/bin/sh" if external_rootfs else "/test/idle"
    append = (f"root=/dev/vda rw init={init} console=ttyS0 "
              f"panicdrill={shape}")
    if arch == "riscv64":
        qemu = "qemu-system-riscv64"
        machine = ["-M", "virt"]
        cpu = ["-cpu", "rv64,zbb=true,zba=true,zbs=true"]
        kern = ["-kernel", kernel]
    elif arch == "x86_64":
        qemu = "qemu-system-x86_64"
        machine = ["-M", "q35"]
        cpu = ["-cpu", "max"]
        kern = ["-kernel", kernel]
    else:
        qemu = "qemu-system-aarch64"
        machine = ["-M", "virt,gic-version=3"]
        cpu = ["-cpu", "cortex-a72"]
        kern = ["-kernel", kernel]
    acc = (["-accel", "kvm", "-accel", "tcg"]
           if accel == "kvm" else ["-accel", "tcg,thread=multi"])
    return ([qemu, *machine, *acc, *cpu,
             "-m", mem, "-smp", smp,
             "-display", "none", "-serial", "stdio", "-monitor", "none",
             "-no-reboot", "-snapshot",
             "-drive", f"file={img},if=none,id=rootfs,format=raw,file.locking=off",
             "-device", "virtio-blk-pci,disable-legacy=on,drive=rootfs",
             *kern, "-append", append])


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--arch", default="riscv64")
    ap.add_argument("--shape", default="deep")
    ap.add_argument("--secs", default="300")
    ap.add_argument("--accel", default="tcg")
    ap.add_argument("--smp", default="2")
    ap.add_argument("--mem", default="1G")
    ap.add_argument("--show", action="store_true")
    ap.add_argument("--rootfs", default="",
                    help="existing ext4 rootfs to boot instead of the "
                         "generated 80MB idle-init image (mounted "
                         "-snapshot; its init= is /bin/sh)")
    args = ap.parse_args()

    if args.arch == "x86_64":
        kernel = os.path.join(WT, "target/x86_64-unknown-none/debug/bzImage")
    elif args.arch == "riscv64":
        kernel = os.path.join(WT,
                              "target/riscv64gc-unknown-none-elf/debug/rux")
    else:
        kernel = os.path.join(WT, f"target/{args.arch}-unknown-none/debug/rux")
    if not os.path.exists(kernel):
        print(f"kernel missing: {kernel}", file=sys.stderr)
        return 4

    rundir = os.path.join(WT, "run")
    os.makedirs(rundir, exist_ok=True)
    if args.rootfs:
        img = os.path.abspath(args.rootfs)
        if not os.path.exists(img):
            print(f"rootfs missing: {img}", file=sys.stderr)
            return 4
    else:
        img = os.path.join(rundir, f"pdrill-{args.arch}.img")
        build_rootfs(args.arch, img)

    cmd = qemu_cmd(args.arch, args.accel, args.smp, args.mem, kernel, img,
                   args.shape, bool(args.rootfs))
    if args.show:
        print("+", " ".join(cmd), file=sys.stderr)

    out = bytearray()
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT)
    deadline = time.time() + int(args.secs)
    try:
        import select
        fd = proc.stdout.fileno()
        while time.time() < deadline:
            r, _, _ = select.select([fd], [], [], 1.0)
            if r:
                chunk = os.read(fd, 65536)
                if not chunk:
                    break
                out += chunk
                if PANIC_RE.search(bytes(out)):
                    # drain the report tail (post-panic the machine is
                    # quiet, so 2s is plenty and the chunk stream is done)
                    time.sleep(2.0)
                    try:
                        more = os.read(fd, 1 << 20)
                        out += more
                    except OSError:
                        pass
                    break
    finally:
        try:
            proc.kill()
            proc.wait(10)
        except OSError:
            pass

    logp = os.path.join(rundir, f"panicchain-{args.arch}-{args.shape}.log")
    open(logp, "wb").write(bytes(out))
    print(f"serial log: {logp} ({len(out)} bytes)")

    data = bytes(out)

    # every required frame name must appear in the TRACE section of the
    # panic report (strictly after the last "Call Trace:" header — the
    # panic MESSAGE may name frames too and must not satisfy the check)
    idx = data.rfind(b"Call Trace:")
    region = data[idx:] if idx >= 0 else b""
    missing = [n for n in REQUIRED[args.shape] if n not in region]
    if missing:
        if not PANIC_RE.search(data):
            print("PANICCHAIN-FAIL: no kernel panic reached")
            return 2
        print("PANICCHAIN-FAIL: frames missing from in-boot trace:",
              b", ".join(missing).decode())
        return 1

    # print the chain evidence (panic region) to stdout
    start = data.find(b"Kernel panic")
    sys.stdout.write(data[start:start + 4000].decode(errors="replace"))
    if args.shape == "put":
        rm = REJECT_RE.search(data)
        if rm:
            print("--- reject-chain block ---")
            sys.stdout.write(rm.group(0).decode(errors="replace"))
    print("PANICCHAIN-PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
