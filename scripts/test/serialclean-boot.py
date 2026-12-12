#!/usr/bin/env python3
# MIT License
# Copyright (c) 2026 Fei Wang

"""serialclean-boot.py — scripted serial-log boot check (serial-clean agent).

Boots the worktree kernel on the minimal rootfs with a fixed shell command
sequence (ls /proc, cat /proc/loadavg, sync) and captures the serial log,
so the structured boot table and the /proc pid listing can be audited
without an interactive console.

Host-discipline: -smp 2 -m 1G, -snapshot + file.locking=off on the shared
rootfs image; only the QEMU process started here is terminated.

Environment:
  RUX_KERNEL     kernel ELF (default: worktree target/.../debug/rux)
  RUX_ROOTFS     rootfs image (default: test/rootfs.img if present, else
                 the main repo's shared copy)
  RUX_TRANSPORT  "pci" (default) or "mmio" virtio-blk transport
  RUX_APPEND     extra kernel cmdline (e.g. "dfx=schedtrace")

Usage: serialclean-boot.py <log-path> [extra-append-args...]

Exit status: 0 when the kernel came up, the shell answered the commands
and the log carries no panic; 1 otherwise.
"""
import os
import re
import subprocess
import sys
import time

from ruxroot import repo_root

WORKTREE = repo_root(__file__)
KERNEL = os.environ.get(
    "RUX_KERNEL",
    os.path.join(WORKTREE, "target/riscv64gc-unknown-none-elf/debug/rux"),
)

MAIN_REPO_ROOTFS = "/home/william/workspace/Rux/test/rootfs.img"


def _default_rootfs():
    local = os.path.join(WORKTREE, "test/rootfs.img")
    if os.path.exists(local):
        return local
    return MAIN_REPO_ROOTFS


ROOTFS = os.environ.get("RUX_ROOTFS") or _default_rootfs()

# Shell commands fed to the booted mrsh, one per interval.
SCRIPT = [b"ls /proc\n", b"cat /proc/loadavg\n", b"sync\n"]

PANIC_MARKS = (b"panicked at", b"Kernel panic", b"end Kernel panic")
# The shell's prompt carries colours: root:/# arrives as
# ESC[1;32mroot ESC[0m: ESC[1;34m/ ESC[0m#. Every text check reads the
# log without them.
ANSI = re.compile(rb"\x1b\[[0-9;]*m")


def plain(data):
    return ANSI.sub(b"", data)


def verdict(log_path):
    """(passed, reason): the kernel banner, the shell prompt after each
    command, the /proc listing and the loadavg line are in the log, and
    no panic mark is. A log the guest never wrote (QEMU failed to start)
    fails here instead of passing because the script reached its end."""
    try:
        with open(log_path, "rb") as f:
            data = plain(f.read())
    except OSError as e:
        return False, f"log unreadable: {e}"
    for mark in PANIC_MARKS:
        if mark in data:
            return False, mark.decode() + " in the log"
    if b"POSIX Compatible" not in data:
        return False, "no kernel banner in the log"
    # The shared rootfs's shell prints a prompt (root:/# ) and no banner:
    # one prompt for the start and one after each of the three commands.
    if data.count(b"root:/#") < 4:
        return False, "the shell prompt does not follow the three commands"
    if b"loadavg" not in data or b"meminfo" not in data:
        return False, "no listing of /proc in the log"
    if not re.search(rb"\d+\.\d+ \d+\.\d+ \d+\.\d+ \d+/\d+ \d+", data):
        return False, "no loadavg output in the log"
    return True, ""


def main():
    log_path = sys.argv[1]
    extra = " ".join([os.environ.get("RUX_APPEND", "")] + sys.argv[2:]).strip()
    append = f"root=/dev/vda rw init=/bin/sh console=ttyS0 {extra}".strip()

    transport = os.environ.get("RUX_TRANSPORT", "pci")
    if transport == "mmio":
        blk_arg = "virtio-blk-device,drive=rootfs"
    else:
        blk_arg = "virtio-blk-pci,disable-legacy=on,drive=rootfs"

    cmd = [
        "qemu-system-riscv64",
        "-M", "virt",
        "-accel", "tcg,thread=multi",
        "-cpu", "rv64,zbb=true,zba=true,zbs=true",
        "-m", "1G",
        "-smp", "2",
        "-display", "none",
        "-serial", "stdio",
        "-monitor", "none",
        "-snapshot",
        "-drive", f"file={ROOTFS},if=none,id=rootfs,format=raw,file.locking=off",
        "-device", blk_arg,
        "-kernel", KERNEL,
        "-append", append,
    ]
    print("CMD:", " ".join(cmd), flush=True)
    with open(log_path, "wb") as log:
        proc = subprocess.Popen(
            cmd, stdin=subprocess.PIPE, stdout=log, stderr=subprocess.STDOUT,
            cwd=WORKTREE,
        )
        # Wait for the shell banner, then settle before feeding commands.
        deadline = time.time() + 120
        while time.time() < deadline:
            if proc.poll() is not None:
                print("qemu exited early", flush=True)
                break
            try:
                with open(log_path, "rb") as f:
                    data = plain(f.read())
            except OSError:
                data = b""
            if b"root:/#" in data[-600:]:
                break
            time.sleep(2)
        time.sleep(8)
        for s in SCRIPT:
            try:
                proc.stdin.write(s)
                proc.stdin.flush()
            except BrokenPipeError:
                break
            time.sleep(6)
        time.sleep(4)
        proc.terminate()
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
    ok, why = verdict(log_path)
    print(f"log written to {log_path} ({'PASS' if ok else 'FAIL: ' + why})", flush=True)
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
